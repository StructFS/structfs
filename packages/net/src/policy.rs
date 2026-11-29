//! [`Policy`]: authority over a network provider, in the spirit of Plan 9's
//! `cs` and of core-store's `Rooted`/`Masked` combinators.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use structfs_core_store::{
    DetachedFuture, DetachedReader, DetachedStore, DetachedWriter, Error, NoCodec, Path,
    PathComponent, Record, Value,
};

use crate::schema::{
    handle_of, is_local_host, resolved, BindRequest, ConnectRequest, Endpoint, Kind, ListenRequest,
    SendRequest, WILDCARD,
};

/// An allowlist entry: `host:port`, either part `*`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Pattern {
    host: Option<String>,
    port: Option<u16>,
}

impl Pattern {
    fn parse(text: &str) -> Result<Self, Error> {
        let invalid = || Error::invalid_argument(format!("malformed allow pattern '{text}'"));
        let (host, port) = text.rsplit_once(':').ok_or_else(invalid)?;
        let host = match host {
            "*" => None,
            host => {
                let host = host
                    .strip_prefix('[')
                    .and_then(|h| h.strip_suffix(']'))
                    .unwrap_or(host);
                crate::schema::check_host(host).map_err(|_| invalid())?;
                Some(host.to_string())
            }
        };
        let port = match port {
            "*" => None,
            port => Some(
                PathComponent::id_of(port)
                    .and_then(|p| u16::try_from(p).ok())
                    .ok_or_else(invalid)?,
            ),
        };
        Ok(Self { host, port })
    }

    /// Whether the pattern admits `to`. A wildcard host never matches a
    /// local host ([`is_local_host`]): only a rule naming one does.
    fn matches(&self, to: &Endpoint) -> bool {
        self.matches_host(&to.host) && self.port.is_none_or(|port| port == to.port)
    }

    fn matches_host(&self, host: &str) -> bool {
        match &self.host {
            Some(pattern) => *pattern == host,
            None => !is_local_host(host),
        }
    }
}

/// Recent destinations an ephemeral socket remembers sending to.
const SENT: usize = 64;

/// A UDP socket the policy opened on an ephemeral inner port because the
/// guest's port is not published: the port the guest asked for (when it
/// asked for one), and where it has sent — the only sources whose
/// datagrams it accepts.
#[derive(Default)]
struct Ephemeral {
    guest_port: Option<u16>,
    sent: std::collections::VecDeque<Endpoint>,
}

/// Whether two endpoints are the same destination: equal, or the same
/// address literal spelled differently.
fn same_endpoint(a: &Endpoint, b: &Endpoint) -> bool {
    a.port == b.port
        && (a.host == b.host
            || matches!(
                (a.host.parse::<std::net::IpAddr>(), b.host.parse::<std::net::IpAddr>()),
                (Ok(x), Ok(y)) if x == y
            ))
}

#[derive(Default)]
struct PolicyState {
    /// Inner socket id → its ephemeral binding.
    sockets: BTreeMap<u64, Ephemeral>,
}

#[derive(Clone, Debug, Default)]
struct Rules {
    links: BTreeMap<String, String>,
    allow: Vec<Pattern>,
    publish_tcp: BTreeMap<u16, Endpoint>,
    publish_udp: BTreeMap<u16, Endpoint>,
    listen_unpublished: bool,
    guest_addr: Option<String>,
}

fn denied(what: impl std::fmt::Display) -> Error {
    Error::permission_denied(format!("policy refuses {what}"))
}

impl Rules {
    /// The destination a guest's `to` reaches: a link's target, or `to`
    /// itself when the allowlist admits it.
    fn outbound(&self, to: &Endpoint) -> Result<Endpoint, Error> {
        if let Some(target) = self.links.get(&to.host) {
            return Ok(Endpoint::new(target.clone(), to.port));
        }
        if self.allow.iter().any(|pattern| pattern.matches(to)) {
            return Ok(to.clone());
        }
        Err(denied(format!("a connection to {to}")))
    }

    /// Whether the guest may look `name` up through the inner provider: a
    /// name some allow rule's host pattern admits (links resolve anyway).
    fn may_resolve(&self, name: &str) -> bool {
        self.allow.iter().any(|pattern| pattern.matches_host(name))
    }

    /// The guest's view of a local address.
    fn local(&self, published: &BTreeMap<u16, Endpoint>, addr: &str) -> String {
        let Ok(local) = Endpoint::parse(addr) else {
            return addr.to_string();
        };
        let guest = self.guest_addr.as_deref();
        let publication = published.iter().find(|(_, host)| {
            host.port == local.port
                && (host.host == local.host || WILDCARD.contains(&host.host.as_str()))
        });
        match (publication, guest) {
            (Some((port, _)), guest) => {
                Endpoint::new(guest.unwrap_or("0.0.0.0"), *port).to_string()
            }
            (None, Some(guest)) => Endpoint::new(guest, local.port).to_string(),
            (None, None) => addr.to_string(),
        }
    }

    /// The guest's view of a remote address: a link's target reads as its
    /// name.
    fn remote(&self, addr: &str) -> String {
        let Ok(remote) = Endpoint::parse(addr) else {
            return addr.to_string();
        };
        match self
            .links
            .iter()
            .find(|(_, target)| **target == remote.host)
        {
            Some((name, _)) => Endpoint::new(name.clone(), remote.port).to_string(),
            None => addr.to_string(),
        }
    }

    /// Rewrite the address fields of a handle node (or a datagram). An
    /// ephemeral socket's `local` reads with the port the guest asked for.
    fn rewrite(&self, kind: Kind, guest_port: Option<u16>, mut node: Value) -> Value {
        let published = match kind {
            Kind::Socket => &self.publish_udp,
            _ => &self.publish_tcp,
        };
        if let Value::Map(map) = &mut node {
            if let Some(Value::String(local)) = map.get_mut("local") {
                *local = match guest_port {
                    Some(port) => {
                        Endpoint::new(self.guest_addr.as_deref().unwrap_or("0.0.0.0"), port)
                            .to_string()
                    }
                    None => self.local(published, local),
                };
            }
            for field in ["remote", "from"] {
                if let Some(Value::String(remote)) = map.get_mut(field) {
                    *remote = self.remote(remote);
                }
            }
        }
        node
    }
}

/// Authority over a network provider `N`: what a guest may reach, what it
/// may publish, and what it sees.
///
/// - **Links** ([`link`](Self::link)): a name table, `db` → `10.0.0.5`.
///   Connecting or sending to a linked name reaches its target (same port)
///   and is always allowed; `resolve/db` reads the target's resolution;
///   remote addresses of the target read back as the name.
/// - **Outbound allowlist** ([`allow`](Self::allow)): `host:port` patterns,
///   either part `*`. Anything else is `PermissionDenied`, so a fresh policy
///   allows only its links. A wildcard host never matches a local host
///   ([`is_local_host`]): only a rule naming one does.
/// - **Resolution**: `resolve/{name}` (and its `ready`) reaches the inner
///   provider only for a name some allow rule's host pattern admits — a
///   lookup is itself traffic; other names are `PermissionDenied`, and the
///   `resolve` listing shows only admitted names. Links always resolve.
/// - **Publication** ([`publish`](Self::publish), [`publish_udp`](Self::publish_udp)):
///   guest port 80 → host `127.0.0.1:8080`, one host address per guest
///   port (publishing a port twice is `InvalidArgument`). A listen on 80
///   opens the inner listener at the host address, while the guest sees
///   local port 80.
/// - **Listen rules**: a listen on an unpublished port is `PermissionDenied`
///   unless [`allow_unpublished`](Self::allow_unpublished) (the switch side
///   of a [`Union`](crate::Union) allows it; an edge does not). A UDP bind
///   to an unpublished port (port 0 included) opens an *ephemeral* inner
///   socket instead: any free inner port, shown to the guest as the port it
///   asked for, accepting datagrams only from destinations it has sent to
///   (the last 64) — a client socket, as a NAT would keep it.
/// - **Address view** ([`guest_addr`](Self::guest_addr)): every `local`
///   address reads with the guest's own address (published ports as the
///   guest port), so the guest never sees the host's. A `remote` is not
///   rewritten (but for links): an inbound connection on a published port
///   shows the real client's address, as a published container port does.
///
/// Everything else passes through unchanged.
#[derive(Clone)]
pub struct Policy<N> {
    inner: N,
    rules: Arc<Rules>,
    state: Arc<Mutex<PolicyState>>,
}

impl<N> Policy<N> {
    /// A policy over `inner` that refuses everything but what it is told.
    pub fn new(inner: N) -> Self {
        Self {
            inner,
            rules: Arc::default(),
            state: Arc::default(),
        }
    }

    fn rules(&mut self) -> &mut Rules {
        Arc::make_mut(&mut self.rules)
    }

    /// Link `name` to `target`, a host (name or address literal).
    pub fn link(mut self, name: &str, target: &str) -> Result<Self, Error> {
        crate::schema::check_host(name)?;
        crate::schema::check_host(target)?;
        self.rules().links.insert(name.into(), target.into());
        Ok(self)
    }

    /// Allow outbound connections and datagrams matching `pattern`
    /// (`*:*`, `*:443`, `example.com:*`, `[::1]:80`).
    pub fn allow(mut self, pattern: &str) -> Result<Self, Error> {
        let pattern = Pattern::parse(pattern)?;
        self.rules().allow.push(pattern);
        Ok(self)
    }

    /// Publish guest TCP port `guest` at host address `host` (`addr:port`,
    /// port nonzero).
    pub fn publish(mut self, guest: u16, host: &str) -> Result<Self, Error> {
        let host = publication(guest, host)?;
        if self.rules().publish_tcp.insert(guest, host).is_some() {
            return Err(Error::invalid_argument(format!(
                "guest TCP port {guest} is already published"
            )));
        }
        Ok(self)
    }

    /// Publish guest UDP port `guest` at host address `host`.
    pub fn publish_udp(mut self, guest: u16, host: &str) -> Result<Self, Error> {
        let host = publication(guest, host)?;
        if self.rules().publish_udp.insert(guest, host).is_some() {
            return Err(Error::invalid_argument(format!(
                "guest UDP port {guest} is already published"
            )));
        }
        Ok(self)
    }

    /// Whether listens and binds on unpublished ports pass through.
    #[must_use]
    pub fn allow_unpublished(mut self, allow: bool) -> Self {
        self.rules().listen_unpublished = allow;
        self
    }

    /// The address the guest sees as its own in every `local` field.
    pub fn guest_addr(mut self, addr: &str) -> Result<Self, Error> {
        crate::schema::check_host(addr)?;
        self.rules().guest_addr = Some(addr.into());
        Ok(self)
    }

    /// The wrapped provider.
    pub fn inner(&self) -> &N {
        &self.inner
    }
}

fn publication(guest: u16, host: &str) -> Result<Endpoint, Error> {
    let host = Endpoint::parse(host)?;
    if guest == 0 || host.port == 0 {
        return Err(Error::invalid_argument("published ports must be nonzero"));
    }
    Ok(host)
}

async fn read_value<S: DetachedReader>(inner: &mut S, path: &Path) -> Result<Option<Value>, Error> {
    Ok(match inner.read_detached(path).await? {
        Some(record) => Some(record.into_value(&NoCodec)?),
        None => None,
    })
}

impl Rules {
    async fn resolve_link<S: DetachedReader>(
        &self,
        inner: &mut S,
        target: &str,
    ) -> Result<Value, Error> {
        let at = Path::from_components(vec![
            "resolve".into(),
            PathComponent::encode(target).into_string(),
        ]);
        Ok(read_value(inner, &at)
            .await?
            .unwrap_or_else(|| resolved(&[target.to_string()])))
    }

    async fn read<S: DetachedReader>(
        &self,
        state: &Mutex<PolicyState>,
        inner: &mut S,
        path: Path,
    ) -> Result<Option<Value>, Error> {
        let parts: Vec<&str> = path.iter().collect();
        match parts.as_slice() {
            ["resolve"] => {
                // What the guest may look up, and the links.
                let mut names = match read_value(inner, &path).await? {
                    Some(Value::Map(names)) => names,
                    _ => BTreeMap::new(),
                };
                names.retain(|name, _| self.may_resolve(name));
                for (name, target) in &self.links {
                    names.insert(name.clone(), self.resolve_link(inner, target).await?);
                }
                return Ok(Some(Value::Map(names)));
            }
            ["resolve", name, ..] => {
                if let Some(name) = PathComponent::key_of(name) {
                    if let Some(target) = self.links.get(name.as_ref()) {
                        let node = self.resolve_link(inner, target).await?;
                        // A link is known at once: its `ready` answers now.
                        if parts.len() == 3 && parts[2] == "ready" {
                            return Ok(Some(node));
                        }
                        return Ok(node.get(&path.slice(2, path.len())).cloned());
                    }
                    // No name lookups the allowlist does not cover: a
                    // lookup is itself traffic the host makes.
                    if !self.may_resolve(&name) {
                        return Err(denied(format!("resolving '{name}'")));
                    }
                }
            }
            _ => {}
        }
        let Some((kind, Some(id), rest)) = handle_of(&path) else {
            return read_value(inner, &path).await;
        };
        let (guest_port, filtered) = match kind {
            Kind::Socket => match lock(state).sockets.get(&id) {
                Some(socket) => (socket.guest_port, true),
                None => (None, false),
            },
            _ => (None, false),
        };
        let sub: Vec<&str> = rest.iter().collect();
        match sub.as_slice() {
            // The node and its address fields: read the node, rewrite, navigate.
            [] | ["local"] | ["remote"] => {
                let node = read_value(inner, &path.slice(0, 3)).await?;
                Ok(node.and_then(|node| self.rewrite(kind, guest_port, node).get(&rest).cloned()))
            }
            // An ephemeral socket takes datagrams only from where it sent.
            ["recv"] if filtered => loop {
                let Some(datagram) = read_value(inner, &path).await? else {
                    return Ok(None);
                };
                let from = match datagram.get(&Path::parse("from").expect("valid")) {
                    Some(Value::String(from)) => Endpoint::parse(from).ok(),
                    _ => None,
                };
                let known = from.is_some_and(|from| {
                    lock(state)
                        .sockets
                        .get(&id)
                        .is_some_and(|socket| socket.sent.iter().any(|to| same_endpoint(to, &from)))
                });
                if known {
                    return Ok(Some(self.rewrite(kind, guest_port, datagram)));
                }
            },
            // Reads answering a whole node or datagram: rewrite the answer.
            ["ready", ..] | ["recv"] => Ok(read_value(inner, &path)
                .await?
                .map(|value| self.rewrite(kind, guest_port, value))),
            _ => read_value(inner, &path).await,
        }
    }

    async fn write<S: DetachedWriter>(
        &self,
        state: &Mutex<PolicyState>,
        inner: &mut S,
        path: Path,
        value: Value,
    ) -> Result<Path, Error> {
        let parts: Vec<&str> = path.iter().collect();
        let value = match parts.as_slice() {
            ["tcp", "connect"] => {
                let mut request = ConnectRequest::from_value(&value)?;
                request.to = self.outbound(&request.to)?;
                request.to_value()
            }
            ["tcp", "listen"] => {
                let mut request = ListenRequest::from_value(&value)?;
                match self.publish_tcp.get(&request.port) {
                    Some(host) => {
                        request.port = host.port;
                        request.addr = Some(host.host.clone());
                    }
                    None if self.listen_unpublished => {}
                    None => return Err(denied(format!("a listen on port {}", request.port))),
                }
                request.to_value()
            }
            ["udp", "bind"] => {
                let mut request = BindRequest::from_value(&value)?;
                match self.publish_udp.get(&request.port) {
                    Some(host) => {
                        request.port = host.port;
                        request.addr = Some(host.host.clone());
                    }
                    None if self.listen_unpublished => {}
                    // Unpublished: an ephemeral inner port, shown to the
                    // guest as the port it asked for, answering only
                    // where it sends.
                    None => {
                        let guest_port = (request.port != 0).then_some(request.port);
                        let ephemeral = BindRequest {
                            port: 0,
                            addr: None,
                        };
                        let opened = inner
                            .write_detached(&path, Record::parsed(ephemeral.to_value()))
                            .await?;
                        if let Some(id) = Kind::Socket.id_of_path(&opened) {
                            lock(state).sockets.insert(
                                id,
                                Ephemeral {
                                    guest_port,
                                    ..Ephemeral::default()
                                },
                            );
                        }
                        return Ok(opened);
                    }
                }
                request.to_value()
            }
            ["udp", "sockets", id, "send"] => {
                let mut request = SendRequest::from_value(value)?;
                request.to = self.outbound(&request.to)?;
                if let Some(socket) =
                    PathComponent::id_of(id).and_then(|id| lock(state).sockets.get(&id).map(|_| id))
                {
                    let to = request.to.clone();
                    let written = inner
                        .write_detached(&path, Record::parsed(request.to_value()))
                        .await?;
                    if let Some(ephemeral) = lock(state).sockets.get_mut(&socket) {
                        if !ephemeral.sent.iter().any(|seen| same_endpoint(seen, &to)) {
                            if ephemeral.sent.len() >= SENT {
                                ephemeral.sent.pop_front();
                            }
                            ephemeral.sent.push_back(to);
                        }
                    }
                    return Ok(written);
                }
                request.to_value()
            }
            ["udp", "sockets", id] if value.is_null() => {
                let written = inner.write_detached(&path, Record::parsed(value)).await?;
                if let Some(id) = PathComponent::id_of(id) {
                    lock(state).sockets.remove(&id);
                }
                return Ok(written);
            }
            _ => value,
        };
        inner.write_detached(&path, Record::parsed(value)).await
    }
}

fn lock(state: &Mutex<PolicyState>) -> std::sync::MutexGuard<'_, PolicyState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

impl<N: crate::Release> crate::Release for Policy<N> {
    fn release(&self) {
        self.inner.release();
        lock(&self.state).sockets.clear();
    }
}

impl<N: DetachedStore + Clone + 'static> DetachedReader for Policy<N> {
    fn read_detached(&mut self, from: &Path) -> DetachedFuture<Option<Record>> {
        let (mut inner, rules, state, path) = (
            self.inner.clone(),
            self.rules.clone(),
            self.state.clone(),
            from.clone(),
        );
        Box::pin(async move {
            Ok(rules
                .read(&state, &mut inner, path)
                .await?
                .map(Record::parsed))
        })
    }
}

impl<N: DetachedStore + Clone + 'static> DetachedWriter for Policy<N> {
    fn write_detached(&mut self, to: &Path, data: Record) -> DetachedFuture<Path> {
        let (mut inner, rules, state, path) = (
            self.inner.clone(),
            self.rules.clone(),
            self.state.clone(),
            to.clone(),
        );
        Box::pin(async move {
            let value = data.into_value(&NoCodec)?;
            rules.write(&state, &mut inner, path, value).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::map;
    use crate::MemoryNetwork;

    async fn write<S: DetachedWriter>(s: &mut S, p: &str, v: Value) -> Result<Path, Error> {
        s.write_detached(&Path::parse(p).unwrap(), Record::parsed(v))
            .await
    }

    async fn read<S: DetachedReader>(s: &mut S, p: &str) -> Option<Value> {
        read_value(s, &Path::parse(p).unwrap()).await.unwrap()
    }

    #[test]
    fn patterns_parse_and_match() {
        let cases = [
            ("*:*", "a:1", true),
            ("*:443", "a:443", true),
            ("*:443", "a:80", false),
            ("a:*", "a:9", true),
            ("a:*", "b:9", false),
            ("[::1]:80", "[::1]:80", true),
        ];
        for (pattern, to, expected) in cases {
            let pattern = Pattern::parse(pattern).unwrap();
            assert_eq!(pattern.matches(&Endpoint::parse(to).unwrap()), expected);
        }
        for bad in ["*", "a:b", "a b:1", ":1", "a:70000"] {
            assert!(Pattern::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn builders_validate() {
        let policy = Policy::new(());
        assert!(policy.clone().link("a b", "x").is_err());
        assert!(policy.clone().publish(0, "127.0.0.1:1").is_err());
        assert!(policy.clone().publish(1, "127.0.0.1:0").is_err());
        assert!(policy.clone().publish_udp(1, "nope").is_err());
        assert!(policy.clone().guest_addr("").is_err());
        assert!(policy.allow("x").is_err());
    }

    #[test]
    fn addresses_rewrite_to_the_guest_view() {
        let rules = Rules {
            links: BTreeMap::from([("db".to_string(), "10.0.0.5".to_string())]),
            publish_tcp: BTreeMap::from([(80, Endpoint::parse("127.0.0.1:8080").unwrap())]),
            publish_udp: BTreeMap::from([(53, Endpoint::parse("0.0.0.0:5353").unwrap())]),
            guest_addr: Some("10.0.2.15".into()),
            ..Rules::default()
        };
        assert_eq!(
            rules.local(&rules.publish_tcp, "127.0.0.1:8080"),
            "10.0.2.15:80"
        );
        assert_eq!(
            rules.local(&rules.publish_udp, "192.168.1.4:5353"),
            "10.0.2.15:53"
        );
        assert_eq!(
            rules.local(&rules.publish_tcp, "192.168.1.4:40000"),
            "10.0.2.15:40000"
        );
        assert_eq!(rules.local(&rules.publish_tcp, "garbage"), "garbage");
        assert_eq!(rules.remote("10.0.0.5:5432"), "db:5432");
        assert_eq!(rules.remote("10.0.0.6:5432"), "10.0.0.6:5432");
        assert_eq!(rules.remote("garbage"), "garbage");
        let plain = Rules::default();
        assert_eq!(plain.local(&plain.publish_tcp, "1.2.3.4:5"), "1.2.3.4:5");
        assert_eq!(
            Rules {
                publish_tcp: rules.publish_tcp.clone(),
                ..Rules::default()
            }
            .local(&rules.publish_tcp, "127.0.0.1:8080"),
            "0.0.0.0:80"
        );
        assert_eq!(
            rules.rewrite(Kind::Conn, None, Value::from(1i64)),
            Value::from(1i64)
        );
    }

    #[tokio::test]
    async fn publication_links_and_refusals() {
        let memory = MemoryNetwork::new().with_name("dbhost", ["127.0.0.1"]);
        let mut guest = Policy::new(memory.clone())
            .publish(80, "127.0.0.1:8080")
            .unwrap()
            .publish_udp(53, "127.0.0.1:5353")
            .unwrap()
            .link("db", "127.0.0.1")
            .unwrap()
            .guest_addr("10.0.2.15")
            .unwrap();
        let mut host = memory;

        // Publication: the guest listens on 80, the inner network on 8080.
        let listener = write(
            &mut guest,
            "tcp/listen",
            map([("port", Value::from(80i64))]),
        )
        .await
        .unwrap();
        assert_eq!(
            read(&mut guest, &format!("{listener}/local")).await,
            Some(Value::from("10.0.2.15:80"))
        );
        assert_eq!(
            read(&mut host, &format!("{listener}/local")).await,
            Some(Value::from("127.0.0.1:8080"))
        );
        let from_host = write(
            &mut host,
            "tcp/connect",
            map([("to", Value::from("127.0.0.1:8080"))]),
        )
        .await
        .unwrap();
        read(&mut guest, &format!("{listener}/ready"))
            .await
            .unwrap();
        let accepted = read(&mut guest, &format!("{listener}/accept"))
            .await
            .unwrap();
        let conn = Kind::Conn.path(Kind::Conn.id_of_link(&accepted).unwrap());
        assert_eq!(
            read(&mut guest, &format!("{conn}/local")).await,
            Some(Value::from("10.0.2.15:80"))
        );
        let ready = read(&mut guest, &format!("{conn}/ready/write"))
            .await
            .unwrap();
        assert_eq!(
            ready.get(&Path::parse("local").unwrap()),
            Some(&Value::from("10.0.2.15:80"))
        );
        assert!(read(&mut host, &format!("{from_host}")).await.is_some());

        // Unpublished listens are refused; so are unlisted destinations.
        for (path, value) in [
            ("tcp/listen", map([("port", Value::from(81i64))])),
            ("tcp/connect", map([("to", Value::from("example.com:80"))])),
        ] {
            assert!(
                matches!(
                    write(&mut guest, path, value).await,
                    Err(Error::PermissionDenied { .. })
                ),
                "{path}"
            );
        }

        // Links: allowed, resolved through the target, named on the way back.
        let db = write(
            &mut guest,
            "tcp/connect",
            map([("to", Value::from("db:8080"))]),
        )
        .await
        .unwrap();
        assert_eq!(
            read(&mut guest, &format!("{db}/remote")).await,
            Some(Value::from("db:8080"))
        );
        assert_eq!(
            read(&mut guest, "resolve/db/addrs/0").await,
            Some(Value::from("127.0.0.1"))
        );
        let Some(Value::Map(names)) = read(&mut guest, "resolve").await else {
            panic!("resolve is a map")
        };
        // No allow rule covers `dbhost`: neither listed nor looked up.
        assert!(names.contains_key("db") && !names.contains_key("dbhost"));
        for name in ["dbhost", "nowhere"] {
            assert!(matches!(
                read_value(
                    &mut guest,
                    &Path::parse(&format!("resolve/{name}")).unwrap()
                )
                .await,
                Err(Error::PermissionDenied { .. })
            ));
        }
        // A link's readiness answers at once, with the link's node.
        assert_eq!(
            read(&mut guest, "resolve/db/ready").await,
            read(&mut guest, "resolve/db").await
        );

        // UDP: published binds, port-0 client binds, and checked sends.
        let server = write(&mut guest, "udp/bind", map([("port", Value::from(53i64))]))
            .await
            .unwrap();
        assert_eq!(
            read(&mut guest, &format!("{server}/local")).await,
            Some(Value::from("10.0.2.15:53"))
        );
        let client = write(&mut guest, "udp/bind", map([("port", Value::from(0i64))]))
            .await
            .unwrap();
        let send = format!("{client}/send");
        let refused = write(
            &mut guest,
            &send,
            map([
                ("to", Value::from("example.com:53")),
                ("bytes", Value::from("q")),
            ]),
        )
        .await;
        assert!(matches!(refused, Err(Error::PermissionDenied { .. })));
        write(
            &mut guest,
            &send,
            map([("to", Value::from("db:5353")), ("bytes", Value::from("q"))]),
        )
        .await
        .unwrap();
        let datagram = read(&mut guest, &format!("{server}/recv")).await.unwrap();
        assert_eq!(
            datagram.get(&Path::parse("bytes").unwrap()),
            Some(&Value::Bytes(b"q".to_vec()))
        );
        assert!(read(&mut guest, &format!("{server}/ready/write"))
            .await
            .is_some());
        // The unpublished client socket answers only where it sent: the
        // server's reply arrives, a stranger's datagram is dropped.
        let from = datagram
            .get(&Path::parse("from").unwrap())
            .cloned()
            .unwrap();
        let mut stranger = host.clone();
        let other = write(
            &mut stranger,
            "udp/bind",
            map([("port", Value::from(0i64))]),
        )
        .await
        .unwrap();
        let client_local = read(&mut host, &format!("{client}/local")).await.unwrap();
        let Value::String(client_local) = client_local else {
            panic!("an address")
        };
        let to_client = Endpoint::parse(&client_local).unwrap();
        let to_client = Endpoint::new("127.0.0.1", to_client.port).to_string();
        write(
            &mut stranger,
            &format!("{other}/send"),
            map([
                ("to", Value::from(to_client.as_str())),
                ("bytes", Value::from("x")),
            ]),
        )
        .await
        .unwrap();
        write(
            &mut guest,
            &format!("{server}/send"),
            map([("to", from), ("bytes", Value::from("a"))]),
        )
        .await
        .unwrap();
        let reply = read(&mut guest, &format!("{client}/recv")).await.unwrap();
        assert_eq!(
            reply.get(&Path::parse("bytes").unwrap()),
            Some(&Value::Bytes(b"a".to_vec()))
        );
        assert_eq!(read(&mut guest, &format!("{client}/recv")).await, None);
        // An unpublished fixed port binds an ephemeral inner port; the guest
        // sees its own; closing forgets it.
        let fixed = write(&mut guest, "udp/bind", map([("port", Value::from(54i64))]))
            .await
            .unwrap();
        assert_eq!(
            read(&mut guest, &format!("{fixed}/local")).await,
            Some(Value::from("10.0.2.15:54"))
        );
        assert_ne!(
            read(&mut host, &format!("{fixed}/local")).await,
            Some(Value::from("0.0.0.0:54"))
        );
        write(&mut guest, &fixed.to_string(), Value::Null)
            .await
            .unwrap();
        // Only the client's ephemeral binding remains.
        assert_eq!(lock(&guest.state).sockets.len(), 1);

        // Everything else passes through.
        assert!(read(&mut guest, "tcp/conns").await.is_some());
        assert!(read(&mut guest.inner().clone(), "tcp").await.is_some());
    }

    #[test]
    fn wildcards_never_admit_local_hosts_and_publications_are_unique() {
        let rules = Rules {
            allow: vec![
                Pattern::parse("*:*").unwrap(),
                Pattern::parse("[::1]:80").unwrap(),
            ],
            ..Rules::default()
        };
        for local in [
            "localhost:5432",
            "127.0.0.1:5432",
            "127.0.0.2:5432",
            "0.0.0.0:5432",
            "[::]:5432",
            "[::ffff:127.0.0.1]:5432",
            "a.localhost:1",
        ] {
            let to = Endpoint::parse(local).unwrap();
            assert!(rules.outbound(&to).is_err(), "{local}");
            assert!(!rules.may_resolve(&to.host), "{local}");
        }
        // Only a rule naming a local host admits it.
        assert!(rules
            .outbound(&Endpoint::parse("[::1]:80").unwrap())
            .is_ok());
        assert!(rules
            .outbound(&Endpoint::parse("10.0.0.1:1").unwrap())
            .is_ok());
        assert!(rules.may_resolve("example.com"));
        assert!(Policy::new(())
            .publish(80, "127.0.0.1:8080")
            .unwrap()
            .publish(80, "127.0.0.1:8081")
            .is_err());
        assert!(Policy::new(())
            .publish_udp(53, "127.0.0.1:53")
            .unwrap()
            .publish_udp(53, "127.0.0.1:54")
            .is_err());
        assert!(same_endpoint(
            &Endpoint::parse("[::1]:1").unwrap(),
            &Endpoint::parse("[0:0:0:0:0:0:0:1]:1").unwrap()
        ));
    }

    #[tokio::test]
    async fn unpublished_listens_pass_when_allowed() {
        let mut guest = Policy::new(MemoryNetwork::new())
            .allow_unpublished(true)
            .allow("localhost:81")
            .unwrap();
        let listener = write(
            &mut guest,
            "tcp/listen",
            map([("port", Value::from(81i64))]),
        )
        .await
        .unwrap();
        assert_eq!(
            read(&mut guest, &format!("{listener}/local")).await,
            Some(Value::from("0.0.0.0:81"))
        );
        write(&mut guest, "udp/bind", map([("port", Value::from(54i64))]))
            .await
            .unwrap();
        let conn = write(
            &mut guest,
            "tcp/connect",
            map([("to", Value::from("localhost:81"))]),
        )
        .await
        .unwrap();
        assert_eq!(
            read(&mut guest, &format!("{conn}/state")).await,
            Some(Value::from("open"))
        );
        // An empty inner resolve listing still lists links.
        assert!(read(&mut guest, "resolve").await.is_some());
    }
}
