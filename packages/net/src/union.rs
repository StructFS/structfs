//! [`Union`]: two providers as one, the way Plan 9 unions directories.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use structfs_core_store::{
    DetachedFuture, DetachedReader, DetachedStore, DetachedWriter, Error, NoCodec, Path,
    PathComponent, Record, Value,
};

use crate::schema::{
    action_read, count, handle_of, is_local_host, read_static, BindRequest, ConnectRequest,
    Endpoint, Kind, ListenRequest, SendRequest,
};

/// A listener or socket opened on one or both sides.
#[derive(Clone, Copy, Debug, Default)]
struct Pair {
    a: Option<u64>,
    b: Option<u64>,
}

/// How many datagram sources a union socket remembers the side of.
const PEERS: usize = 64;

#[derive(Default)]
struct Pairs {
    listeners: BTreeMap<u64, Pair>,
    sockets: BTreeMap<u64, Pair>,
    /// Per socket: the side each recent datagram source arrived on, so a
    /// reply leaves the way the request came.
    peers: BTreeMap<u64, BTreeMap<String, Side>>,
    next_listener: u64,
    next_socket: u64,
}

impl Pairs {
    fn of(&mut self, kind: Kind) -> &mut BTreeMap<u64, Pair> {
        match kind {
            Kind::Socket => &mut self.sockets,
            _ => &mut self.listeners,
        }
    }

    /// The next id of `kind`'s collection: sequential per collection.
    fn mint(&mut self, kind: Kind) -> u64 {
        let next = match kind {
            Kind::Socket => &mut self.next_socket,
            _ => &mut self.next_listener,
        };
        let id = *next;
        *next += 1;
        id
    }
}

/// Two providers serving one interface: `A` first (the links: a
/// [`Switch`](crate::Switch) endpoint), then `B` (the edge).
///
/// - **connect / send** route by name resolution: to `A` when the host is
///   local ([`is_local_host`]: every loopback and unspecified spelling) or
///   `A` resolves it (`resolve/{host}` is present there), otherwise to `B`
///   — so loopback always stays on the link side. `resolve/{name}/ready`
///   goes the same way. A
///   send to an address a datagram recently came from (the last 64 sources
///   per socket) leaves by the side it arrived on, so replies find their way
///   back.
/// - **listen / bind** open on both sides, at the same port (a port-0
///   request takes the port `A` chose). A side refusing with
///   `PermissionDenied` (a [`Policy`](crate::Policy) edge without that
///   publication) leaves the handle on the other side alone; so does a
///   port-0 request whose port is taken on `B`. Any other failure on either
///   side fails the request and undoes the other side. `accept` and `recv`
///   take from `A` first; `ready` parks on both.
/// - **Listings** union both. Connection ids interleave (`2i` is `A`'s `i`,
///   `2i + 1` is `B`'s); listener and socket ids are the union's own,
///   sequential per collection.
///   `interfaces` and `resolve` merge, `A` winning a name both have.
#[derive(Clone)]
pub struct Union<A, B> {
    a: A,
    b: B,
    pairs: Arc<Mutex<Pairs>>,
}

impl<A, B> Union<A, B> {
    /// Union `a` (consulted first) and `b`.
    pub fn new(a: A, b: B) -> Self {
        Self {
            a,
            b,
            pairs: Arc::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Pairs> {
        self.pairs.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn pair(&self, kind: Kind, id: u64) -> Option<Pair> {
        self.lock().of(kind).get(&id).copied()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    A = 0,
    B = 1,
}

fn union_conn(side: Side, inner: u64) -> Option<u64> {
    inner.checked_mul(2)?.checked_add(side as u64)
}

fn split_conn(id: u64) -> (Side, u64) {
    let side = if id.is_multiple_of(2) {
        Side::A
    } else {
        Side::B
    };
    (side, id / 2)
}

fn handle_path(kind: Kind, id: u64, rest: &Path) -> Path {
    kind.path(id).join(rest)
}

async fn read_value<S: DetachedReader>(s: &mut S, path: &Path) -> Result<Option<Value>, Error> {
    Ok(match s.read_detached(path).await? {
        Some(record) => Some(record.into_value(&NoCodec)?),
        None => None,
    })
}

async fn write_value<S: DetachedWriter>(
    s: &mut S,
    path: &Path,
    value: Value,
) -> Result<Path, Error> {
    s.write_detached(path, Record::parsed(value)).await
}

fn merge(a: Option<Value>, b: Option<Value>) -> Value {
    let mut merged = match b {
        Some(Value::Map(b)) => b,
        _ => BTreeMap::new(),
    };
    if let Some(Value::Map(a)) = a {
        merged.extend(a);
    }
    Value::Map(merged)
}

fn field<'v>(node: &'v Option<Value>, key: &str) -> Option<&'v Value> {
    match node {
        Some(Value::Map(map)) => map.get(key),
        _ => None,
    }
}

fn pending(node: &Option<Value>) -> u64 {
    match field(node, "pending") {
        Some(Value::Integer(n)) => (*n).max(0) as u64,
        Some(Value::Unsigned(n)) => *n,
        _ => 0,
    }
}

impl<A: DetachedStore + Clone + 'static, B: DetachedStore + Clone + 'static> Union<A, B> {
    async fn read_side(&mut self, side: Side, path: &Path) -> Result<Option<Value>, Error> {
        match side {
            Side::A => read_value(&mut self.a, path).await,
            Side::B => read_value(&mut self.b, path).await,
        }
    }

    async fn write_side(&mut self, side: Side, path: &Path, value: Value) -> Result<Path, Error> {
        match side {
            Side::A => write_value(&mut self.a, path, value).await,
            Side::B => write_value(&mut self.b, path, value).await,
        }
    }

    /// The side a host routes to. Local hosts — loopback and unspecified
    /// spellings of every kind ([`is_local_host`]) — are always `A`'s.
    async fn route(&mut self, host: &str) -> Result<Side, Error> {
        if is_local_host(host) {
            return Ok(Side::A);
        }
        let at = Path::from_components(vec![
            "resolve".into(),
            PathComponent::encode(host).into_string(),
        ]);
        // A name `A` refuses to resolve is not `A`'s.
        Ok(match read_value(&mut self.a, &at).await {
            Ok(Some(_)) => Side::A,
            _ => Side::B,
        })
    }

    /// The nodes of both halves of a pair.
    async fn halves(
        &mut self,
        kind: Kind,
        pair: Pair,
    ) -> Result<(Option<Value>, Option<Value>), Error> {
        let empty = Path::parse("").expect("the empty path");
        let a = match pair.a {
            Some(id) => {
                self.read_side(Side::A, &handle_path(kind, id, &empty))
                    .await?
            }
            None => None,
        };
        let b = match pair.b {
            Some(id) => {
                self.read_side(Side::B, &handle_path(kind, id, &empty))
                    .await?
            }
            None => None,
        };
        Ok((a, b))
    }

    /// A pair's merged node: `A`'s fields, `B`'s where `A` has none,
    /// `pending` summed and `published` if either side is.
    async fn pair_node(&mut self, kind: Kind, pair: Pair) -> Result<Option<Value>, Error> {
        let (a, b) = self.halves(kind, pair).await?;
        if a.is_none() && b.is_none() {
            return Ok(None);
        }
        let total = pending(&a) + pending(&b);
        let published = [&a, &b]
            .iter()
            .any(|node| field(node, "published") == Some(&Value::Bool(true)));
        let Value::Map(mut node) = merge(a, b) else {
            unreachable!("merge builds a map")
        };
        node.insert("pending".into(), count(total as usize));
        if kind == Kind::Listener {
            node.insert("published".into(), Value::Bool(published));
        }
        Ok(Some(Value::Map(node)))
    }

    /// Race a `ready` read on both halves.
    async fn pair_ready(&mut self, kind: Kind, pair: Pair, rest: &Path) -> Result<(), Error> {
        let a = pair
            .a
            .map(|id| self.a.read_detached(&handle_path(kind, id, rest)));
        let b = pair
            .b
            .map(|id| self.b.read_detached(&handle_path(kind, id, rest)));
        match (a, b) {
            (Some(a), Some(b)) => crate::util::first(a, b).await?,
            (Some(only), None) | (None, Some(only)) => only.await?,
            (None, None) => None,
        };
        Ok(())
    }

    /// Take from `A`'s half, then `B`'s.
    async fn pair_take(
        &mut self,
        kind: Kind,
        pair: Pair,
        rest: &Path,
    ) -> Result<Option<(Side, Value)>, Error> {
        for (side, id) in [(Side::A, pair.a), (Side::B, pair.b)] {
            if let Some(id) = id {
                if let Some(value) = self.read_side(side, &handle_path(kind, id, rest)).await? {
                    return Ok(Some((side, value)));
                }
            }
        }
        Ok(None)
    }

    async fn conn_listing(&mut self) -> Result<Value, Error> {
        let mut ids = Vec::new();
        for side in [Side::A, Side::B] {
            let listing = self
                .read_side(side, &Path::parse("tcp/conns").expect("valid"))
                .await?;
            if let Some(Value::Map(map)) = listing {
                ids.extend(
                    map.keys()
                        .filter_map(|id| PathComponent::id_of(id))
                        .filter_map(|id| union_conn(side, id)),
                );
            }
        }
        Ok(Kind::Conn.listing(ids))
    }

    async fn read(mut self, path: Path) -> Result<Option<Value>, Error> {
        if let Some(value) = read_static(&path) {
            return Ok(value);
        }
        let parts: Vec<&str> = path.iter().collect();
        match parts.as_slice() {
            ["interfaces", ..] | ["resolve"] => {
                let section = path.slice(0, 1);
                let a = self.read_side(Side::A, &section).await?;
                let b = self.read_side(Side::B, &section).await?;
                return Ok(merge(a, b).get(&path.slice(1, path.len())).cloned());
            }
            // A lookup's readiness is the side that would answer it.
            ["resolve", name, "ready"] => {
                let side = match PathComponent::key_of(name) {
                    Some(name) => self.route(&name).await?,
                    None => Side::A,
                };
                return self.read_side(side, &path).await;
            }
            ["resolve", ..] => {
                return match self.read_side(Side::A, &path).await? {
                    Some(value) => Ok(Some(value)),
                    None => self.read_side(Side::B, &path).await,
                };
            }
            _ => {}
        }
        let Some((kind, id, rest)) = handle_of(&path) else {
            return Ok(None);
        };
        let Some(id) = id else {
            return Ok(Some(match kind {
                Kind::Conn => self.conn_listing().await?,
                _ => kind.listing(self.lock().of(kind).keys().copied()),
            }));
        };
        if kind == Kind::Conn {
            let (side, inner) = split_conn(id);
            return self.read_side(side, &handle_path(kind, inner, &rest)).await;
        }
        let Some(pair) = self.pair(kind, id) else {
            return Ok(None);
        };
        let sub: Vec<&str> = rest.iter().collect();
        match (kind, sub.as_slice()) {
            (Kind::Listener, ["accept"]) => Ok(self
                .pair_take(kind, pair, &rest)
                .await?
                .and_then(|(side, link)| {
                    Kind::Conn
                        .id_of_link(&link)
                        .and_then(|id| union_conn(side, id))
                })
                .map(|id| Kind::Conn.link(id))),
            (Kind::Socket, ["recv"]) => {
                let Some((side, datagram)) = self.pair_take(kind, pair, &rest).await? else {
                    return Ok(None);
                };
                if let Some(Value::String(from)) = field(&Some(datagram.clone()), "from") {
                    let mut pairs = self.lock();
                    let peers = pairs.peers.entry(id).or_default();
                    if peers.len() >= PEERS && !peers.contains_key(from) {
                        peers.pop_first();
                    }
                    peers.insert(from.clone(), side);
                }
                Ok(Some(datagram))
            }
            (Kind::Socket, ["send", ..]) => Ok(action_read(
                "udp/sockets/{id}/send",
                &rest.slice(1, rest.len()),
            )),
            (Kind::Listener, ["ready"]) | (Kind::Socket, ["ready", "read" | "write"]) => {
                self.pair_ready(kind, pair, &rest).await?;
                self.pair_node(kind, pair).await
            }
            _ => Ok(self
                .pair_node(kind, pair)
                .await?
                .and_then(|node| node.get(&rest).cloned())),
        }
    }

    /// Open a listener or socket on both sides (see the type docs).
    async fn open_pair(
        &mut self,
        kind: Kind,
        action: &Path,
        port: u16,
        request: impl Fn(u16) -> Value,
    ) -> Result<Path, Error> {
        let refused = |e: &Error| matches!(e, Error::PermissionDenied { .. });
        let pair = match self.write_side(Side::A, action, request(port)).await {
            Ok(path) => {
                let a = kind.id_of_path(&path);
                let chosen = if port != 0 {
                    port
                } else {
                    let local = path.join(&Path::parse("local").expect("valid"));
                    match read_value(&mut self.a, &local).await? {
                        Some(Value::String(local)) => Endpoint::parse(&local)?.port,
                        _ => 0,
                    }
                };
                match self.write_side(Side::B, action, request(chosen)).await {
                    Ok(path) => Pair {
                        a,
                        b: kind.id_of_path(&path),
                    },
                    // Refused there, or the port `A` happened to pick is
                    // taken there: `A` alone.
                    Err(e) if refused(&e) || (port == 0 && matches!(e, Error::Conflict { .. })) => {
                        Pair { a, b: None }
                    }
                    Err(e) => {
                        let _ = self.write_side(Side::A, &path, Value::Null).await;
                        return Err(e);
                    }
                }
            }
            Err(e) if refused(&e) => {
                let path = self.write_side(Side::B, action, request(port)).await?;
                Pair {
                    a: None,
                    b: kind.id_of_path(&path),
                }
            }
            Err(e) => return Err(e),
        };
        let mut pairs = self.lock();
        let id = pairs.mint(kind);
        pairs.of(kind).insert(id, pair);
        Ok(kind.path(id))
    }

    async fn close_pair(&mut self, kind: Kind, id: u64) -> Result<(), Error> {
        let pair = {
            let mut pairs = self.lock();
            pairs.peers.remove(&id);
            pairs.of(kind).remove(&id)
        };
        let Some(pair) = pair else {
            return Ok(());
        };
        let empty = Path::parse("").expect("valid");
        if let Some(a) = pair.a {
            self.write_side(Side::A, &handle_path(kind, a, &empty), Value::Null)
                .await?;
        }
        if let Some(b) = pair.b {
            self.write_side(Side::B, &handle_path(kind, b, &empty), Value::Null)
                .await?;
        }
        Ok(())
    }

    async fn write(mut self, path: Path, value: Value) -> Result<Path, Error> {
        let parts: Vec<&str> = path.iter().collect();
        match parts.as_slice() {
            ["tcp", "connect"] => {
                let request = ConnectRequest::from_value(&value)?;
                let side = self.route(&request.to.host).await?;
                let inner = self.write_side(side, &path, value).await?;
                let id = Kind::Conn
                    .id_of_path(&inner)
                    .and_then(|id| union_conn(side, id))
                    .ok_or_else(|| Error::resource_limit("connection id space exhausted"))?;
                return Ok(Kind::Conn.path(id));
            }
            ["tcp", "listen"] => {
                let request = ListenRequest::from_value(&value)?;
                return self
                    .open_pair(Kind::Listener, &path, request.port, |port| {
                        ListenRequest {
                            port,
                            ..request.clone()
                        }
                        .to_value()
                    })
                    .await;
            }
            ["udp", "bind"] => {
                let request = BindRequest::from_value(&value)?;
                return self
                    .open_pair(Kind::Socket, &path, request.port, |port| {
                        BindRequest {
                            port,
                            ..request.clone()
                        }
                        .to_value()
                    })
                    .await;
            }
            _ => {}
        }
        let Some((kind, Some(id), rest)) = handle_of(&path) else {
            // Read-only and unknown paths: `A` answers with the error.
            return self.write_side(Side::A, &path, value).await;
        };
        if kind == Kind::Conn {
            let (side, inner) = split_conn(id);
            self.write_side(side, &handle_path(kind, inner, &rest), value)
                .await?;
            return Ok(path);
        }
        let Some(pair) = self.pair(kind, id) else {
            if rest.is_empty() && value.is_null() {
                return Ok(path);
            }
            return Err(Error::not_found(path));
        };
        let sub: Vec<&str> = rest.iter().collect();
        match sub.as_slice() {
            [] if value.is_null() => self.close_pair(kind, id).await?,
            [] => {
                return Err(Error::conflict(format!(
                    "{path} is a live handle; write null to close it"
                )))
            }
            ["send"] if kind == Kind::Socket => {
                let request = SendRequest::from_value(value)?;
                let seen = self
                    .lock()
                    .peers
                    .get(&id)
                    .and_then(|peers| peers.get(&request.to.to_string()).copied());
                let preferred = match seen {
                    Some(side) => side,
                    None => self.route(&request.to.host).await?,
                };
                let (side, id) = match (preferred, pair.a, pair.b) {
                    (Side::A, Some(a), _) | (Side::B, Some(a), None) => (Side::A, a),
                    (_, _, Some(b)) => (Side::B, b),
                    (_, None, None) => return Err(Error::not_found(path)),
                };
                self.write_side(side, &handle_path(kind, id, &rest), request.to_value())
                    .await?;
            }
            // Anything else is refused by whichever side holds the handle.
            _ => {
                let (side, id) = match (pair.a, pair.b) {
                    (Some(a), _) => (Side::A, a),
                    (None, Some(b)) => (Side::B, b),
                    (None, None) => return Err(Error::not_found(path)),
                };
                self.write_side(side, &handle_path(kind, id, &rest), value)
                    .await?;
            }
        }
        Ok(path)
    }
}

impl<A: crate::Release, B: crate::Release> crate::Release for Union<A, B> {
    fn release(&self) {
        self.a.release();
        self.b.release();
        let mut pairs = self.lock();
        pairs.listeners.clear();
        pairs.sockets.clear();
        pairs.peers.clear();
    }
}

impl<A: DetachedStore + Clone + 'static, B: DetachedStore + Clone + 'static> DetachedReader
    for Union<A, B>
{
    fn read_detached(&mut self, from: &Path) -> DetachedFuture<Option<Record>> {
        let (this, path) = (self.clone(), from.clone());
        Box::pin(async move { Ok(this.read(path).await?.map(Record::parsed)) })
    }
}

impl<A: DetachedStore + Clone + 'static, B: DetachedStore + Clone + 'static> DetachedWriter
    for Union<A, B>
{
    fn write_detached(&mut self, to: &Path, data: Record) -> DetachedFuture<Path> {
        let (this, path) = (self.clone(), to.clone());
        Box::pin(async move {
            let value = data.into_value(&NoCodec)?;
            this.write(path, value).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::map;
    use crate::{MemoryNetwork, Policy, Switch};

    async fn write<S: DetachedWriter>(s: &mut S, p: &str, v: Value) -> Result<Path, Error> {
        write_value(s, &Path::parse(p).unwrap(), v).await
    }

    async fn read<S: DetachedReader>(s: &mut S, p: &str) -> Option<Value> {
        read_value(s, &Path::parse(p).unwrap()).await.unwrap()
    }

    fn port(n: i64) -> Value {
        map([("port", Value::from(n))])
    }

    #[tokio::test]
    async fn a_refusing_side_leaves_the_other_alone() {
        let switch = Switch::new();
        // B (a policy with no publications) refuses fixed ports.
        let mut union = Union::new(
            switch.endpoint("web").unwrap(),
            Policy::new(MemoryNetwork::new()),
        );
        let listener = write(&mut union, "tcp/listen", port(80)).await.unwrap();
        assert_eq!(
            read(&mut union, &format!("{listener}/published")).await,
            Some(Value::Bool(false))
        );
        let mut client = switch.endpoint("client").unwrap();
        write(
            &mut client,
            "tcp/connect",
            map([("to", Value::from("web:80"))]),
        )
        .await
        .unwrap();
        read(&mut union, &format!("{listener}/ready"))
            .await
            .unwrap();
        assert!(read(&mut union, &format!("{listener}/accept"))
            .await
            .is_some());
        // Ids count per collection.
        let socket = write(&mut union, "udp/bind", port(53)).await.unwrap();
        assert_eq!(socket, Path::parse("udp/sockets/0").unwrap());
        // B's policy binds the unpublished port ephemerally, so a send to a
        // host only B could reach goes there — and its policy decides.
        assert!(matches!(
            write(
                &mut union,
                &format!("{socket}/send"),
                map([
                    ("to", Value::from("elsewhere:1")),
                    ("bytes", Value::from("x")),
                ]),
            )
            .await,
            Err(Error::PermissionDenied { .. })
        ));
        // A loopback alias never routes to B.
        for alias in ["127.0.0.2:7", "0.0.0.0:7", "[::ffff:127.0.0.1]:7", "[::]:7"] {
            let conn = write(&mut union, "tcp/connect", map([("to", Value::from(alias))]))
                .await
                .unwrap();
            assert_eq!(PathComponent::id_of(&conn[2]).unwrap() % 2, 0, "{alias}");
        }
        assert_eq!(
            read(&mut union, &format!("{socket}/pending")).await,
            Some(Value::Integer(0))
        );

        // A (the policy) refuses: B alone, and B answers what is refused.
        let mut flipped = Union::new(
            Policy::new(MemoryNetwork::new()),
            switch.endpoint("db").unwrap(),
        );
        let only_b = write(&mut flipped, "tcp/listen", port(5432)).await.unwrap();
        assert_eq!(
            read(&mut flipped, &format!("{only_b}/local")).await,
            Some(Value::from("0.0.0.0:5432"))
        );
        assert!(matches!(
            write(&mut flipped, &format!("{only_b}/accept"), Value::Null).await,
            Err(Error::PermissionDenied { .. })
        ));
        let sock_b = write(&mut flipped, "udp/bind", port(9)).await.unwrap();
        write(
            &mut flipped,
            &format!("{sock_b}/send"),
            map([("to", Value::from("db:9")), ("bytes", Value::from("loop"))]),
        )
        .await
        .unwrap();
        read(&mut flipped, &format!("{sock_b}/ready/read"))
            .await
            .unwrap();
        assert!(read(&mut flipped, &format!("{sock_b}/recv"))
            .await
            .is_some());
        // A connect A cannot resolve goes to B; an odd id says so.
        let conn = write(
            &mut flipped,
            "tcp/connect",
            map([("to", Value::from("db:5432"))]),
        )
        .await
        .unwrap();
        assert_eq!(PathComponent::id_of(&conn[2]).unwrap() % 2, 1);
        assert_eq!(
            read(&mut flipped, &format!("{conn}/state")).await,
            Some(Value::from("open"))
        );
        // Both refusing is refused.
        let mut neither = Union::new(
            Policy::new(MemoryNetwork::new()),
            Policy::new(MemoryNetwork::new()),
        );
        assert!(matches!(
            write(&mut neither, "tcp/listen", port(1)).await,
            Err(Error::PermissionDenied { .. })
        ));
    }

    /// UDP reaches the far side: a port-0 bind opens on both (the policy
    /// side on an ephemeral port, shown as the switch's), sends beyond the
    /// switch leave by the policy, and replies come back — only from where
    /// the socket sent.
    #[tokio::test]
    async fn datagrams_reach_the_far_side_and_replies_return() {
        let far = MemoryNetwork::new().with_interface("eth0", ["192.0.2.1"]);
        let mut server = far.clone();
        let served = write(&mut server, "udp/bind", port(53)).await.unwrap();
        let stranger = write(&mut server, "udp/bind", port(54)).await.unwrap();
        let switch = Switch::new();
        let mut union = Union::new(
            switch.endpoint("web").unwrap(),
            Policy::new(far).allow("192.0.2.1:53").unwrap(),
        );
        let socket = write(&mut union, "udp/bind", port(0)).await.unwrap();
        let local = read(&mut union, &format!("{socket}/local")).await.unwrap();
        assert_eq!(local, Value::from("0.0.0.0:49152"), "the switch's port");
        write(
            &mut union,
            &format!("{socket}/send"),
            map([
                ("to", Value::from("192.0.2.1:53")),
                ("bytes", Value::from("q")),
            ]),
        )
        .await
        .unwrap();
        let request = read(&mut server, &format!("{served}/recv")).await.unwrap();
        let from = request.get(&Path::parse("from").unwrap()).cloned().unwrap();
        // A stranger's datagram is dropped; the server's reply arrives.
        write(
            &mut server,
            &format!("{stranger}/send"),
            map([("to", from.clone()), ("bytes", Value::from("x"))]),
        )
        .await
        .unwrap();
        write(
            &mut server,
            &format!("{served}/send"),
            map([("to", from), ("bytes", Value::from("a"))]),
        )
        .await
        .unwrap();
        read(&mut union, &format!("{socket}/ready/read"))
            .await
            .unwrap();
        let reply = read(&mut union, &format!("{socket}/recv")).await.unwrap();
        assert_eq!(
            reply.get(&Path::parse("bytes").unwrap()),
            Some(&Value::Bytes(b"a".to_vec()))
        );
        assert!(read(&mut union, &format!("{socket}/recv")).await.is_none());
        // A fixed-port bind works the same way.
        let fixed = write(&mut union, "udp/bind", port(5000)).await.unwrap();
        assert_eq!(fixed, Path::parse("udp/sockets/1").unwrap());
        // Resolution readiness follows the route: the switch's names at
        // once, others by the far side (here refused by its policy).
        assert!(read(&mut union, "resolve/web/ready").await.is_some());
        assert!(matches!(
            read_value(&mut union, &Path::parse("resolve/elsewhere/ready").unwrap()).await,
            Err(Error::PermissionDenied { .. })
        ));
    }

    #[tokio::test]
    async fn failures_undo_the_other_side() {
        let (mut a, mut b) = (MemoryNetwork::new(), MemoryNetwork::new());
        write(&mut b, "tcp/listen", port(80)).await.unwrap();
        let mut union = Union::new(a.clone(), b.clone());
        assert!(matches!(
            write(&mut union, "tcp/listen", port(80)).await,
            Err(Error::Conflict { .. })
        ));
        // A's listener was undone: the port is free there again.
        write(&mut a, "tcp/listen", port(80)).await.unwrap();
        assert!(matches!(
            write(&mut union, "tcp/listen", port(80)).await,
            Err(Error::Conflict { .. })
        ));

        // A port-0 request whose port is taken on B stays on A.
        write(&mut b, "tcp/listen", port(49_152)).await.unwrap();
        let listener = write(&mut union, "tcp/listen", port(0)).await.unwrap();
        assert_eq!(
            read(&mut union, &format!("{listener}/local")).await,
            Some(Value::from("0.0.0.0:49152"))
        );
        assert!(read(&mut union, &format!("{listener}/accept"))
            .await
            .is_none());

        // Handle writes: no overwrite, unknown ones NotFound or a no-op.
        assert!(matches!(
            write(&mut union, &listener.to_string(), Value::from(1i64)).await,
            Err(Error::Conflict { .. })
        ));
        assert!(matches!(
            write(&mut union, "tcp/listeners/99/accept", Value::Null).await,
            Err(Error::NotFound { .. })
        ));
        write(&mut union, "tcp/listeners/99", Value::Null)
            .await
            .unwrap();
        assert!(read(&mut union, "tcp/listeners/99").await.is_none());
        assert!(read(&mut union, "tcp/listeners/99/ready").await.is_none());
        write(&mut union, &listener.to_string(), Value::Null)
            .await
            .unwrap();
        assert!(read(&mut union, &listener.to_string()).await.is_none());
    }

    #[tokio::test]
    async fn names_and_interfaces_merge_with_a_first() {
        let a = MemoryNetwork::new().with_name("db", ["10.0.0.1"]);
        let b = MemoryNetwork::new()
            .with_name("db", ["10.0.0.2"])
            .with_name("cache", ["10.0.0.3"])
            .with_interface("eth0", ["10.0.0.9"]);
        let mut union = Union::new(a, b);
        assert_eq!(
            read(&mut union, "resolve/db/addrs/0").await,
            Some(Value::from("10.0.0.1"))
        );
        assert_eq!(
            read(&mut union, "resolve/cache/addrs/0").await,
            Some(Value::from("10.0.0.3"))
        );
        assert!(read(&mut union, "resolve/nothing").await.is_none());
        let Some(Value::Map(names)) = read(&mut union, "resolve").await else {
            panic!("resolve is a map")
        };
        assert_eq!(
            names["db"].get(&Path::parse("addrs/0").unwrap()),
            Some(&Value::from("10.0.0.1"))
        );
        assert!(read(&mut union, "interfaces/eth0").await.is_some());
        assert!(read(&mut union, "interfaces/lo").await.is_some());
        assert!(read(&mut union, "nowhere").await.is_none());
        assert!(matches!(
            write(&mut union, "interfaces", Value::Null).await,
            Err(Error::PermissionDenied { .. })
        ));
        assert_eq!(
            merge(Some(Value::from(1i64)), None),
            Value::Map(BTreeMap::new())
        );
        assert_eq!(pending(&Some(map([("pending", Value::Unsigned(3))]))), 3);
        assert_eq!(pending(&Some(map([("pending", Value::from("x"))]))), 0);
        assert_eq!(union_conn(Side::B, u64::MAX), None);
    }
}
