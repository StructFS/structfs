//! [`Union`]: two providers as one, the way Plan 9 unions directories.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use structfs_core_store::{
    DetachedFuture, DetachedReader, DetachedStore, DetachedWriter, Error, NoCodec, Path,
    PathComponent, Record, Value,
};

use crate::observe::{sum_into, Observation, Observe, WeakObservation};
use crate::schema::{
    action_read, count, handle_of, is_local_host, merge_policy, pending_of, policy_write,
    read_static, ready_is_empty, ready_value, unserved, BindRequest, ConnectRequest, Endpoint,
    Kind, Lens, ListenRequest, Ready, SendRequest,
};
use crate::util::{Held, Pinned};
use structfs_service::handles::Gate;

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
    /// reply leaves the way the request came; oldest source first.
    peers: BTreeMap<u64, VecDeque<(String, Side)>>,
    next_listener: u64,
    next_socket: u64,
    /// Counts changes to the pairs: a wait parked for one re-checks.
    generation: u64,
    /// Counts releases: a pair whose open spans one is not registered.
    releases: u64,
    /// Halves closed that are no union handle's close (a pair's second
    /// half, or a half undone before the guest saw it): the sides count
    /// each, so the union's `closed` subtracts these.
    uncounted: u64,
}

impl Pairs {
    /// Remember that a datagram from `from` arrived on `side`, as the
    /// newest of the last [`PEERS`] sources.
    fn remember_peer(&mut self, socket: u64, from: &str, side: Side) {
        let peers = self.peers.entry(socket).or_default();
        peers.retain(|(seen, _)| seen != from);
        if peers.len() >= PEERS {
            peers.pop_front();
        }
        peers.push_back((from.to_string(), side));
    }

    /// The side a recent datagram from `to` arrived on.
    fn peer_side(&self, socket: u64, to: &str) -> Option<Side> {
        self.peers
            .get(&socket)?
            .iter()
            .find(|(seen, _)| seen == to)
            .map(|(_, side)| *side)
    }

    /// Note a change to the pairs.
    fn touch(&mut self) {
        self.generation += 1;
    }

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
///   side fails the request and undoes the other side. A close of the
///   handle, or a release, while its second half opens wins: that half is
///   closed again and the request is `Cancelled`. `accept` and `recv`
///   take from `A` first; `ready` parks on both.
/// - **Listings** union both. Connection ids interleave (`2i` is `A`'s `i`,
///   `2i + 1` is `B`'s); listener and socket ids are the union's own,
///   sequential per collection.
///   `interfaces` and `resolve` merge, `A` winning a name both have.
///
/// The aggregate lenses (`tcp/ready`, `udp/ready`) union both sides' under
/// the union's ids — a listener or socket listed when either half is, its
/// `pending` summed — and `*/ready/wait` parks on both. Both sides are the
/// union's own: it lists every connection either side holds.
pub struct Union<A, B> {
    a: Arc<A>,
    b: Arc<B>,
    pairs: Arc<Mutex<Pairs>>,
    gate: Arc<Gate>,
}

impl<A, B> Clone for Union<A, B> {
    fn clone(&self) -> Self {
        Self {
            a: self.a.clone(),
            b: self.b.clone(),
            pairs: self.pairs.clone(),
            gate: self.gate.clone(),
        }
    }
}

impl<A, B> Union<A, B> {
    /// Union `a` (consulted first) and `b`.
    pub fn new(a: A, b: B) -> Self {
        Self {
            a: Arc::new(a),
            b: Arc::new(b),
            pairs: Arc::default(),
            gate: Arc::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Pairs> {
        self.pairs.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A union as its in-flight operations hold it: both sides weakly.
struct View<A, B> {
    a: Held<A>,
    b: Held<B>,
    pairs: Arc<Mutex<Pairs>>,
    /// Notified when the pairs change.
    gate: Arc<Gate>,
}

impl<A, B> View<A, B> {
    fn lock(&self) -> MutexGuard<'_, Pairs> {
        self.pairs.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Change the pairs, and wake what waits on them.
    fn change<T>(&self, f: impl FnOnce(&mut Pairs) -> T) -> T {
        let out = {
            let mut pairs = self.lock();
            let out = f(&mut pairs);
            pairs.touch();
            out
        };
        self.gate.notify();
        out
    }

    fn pair(&self, kind: Kind, id: u64) -> Option<Pair> {
        self.lock().of(kind).get(&id).copied()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
    pending_of(node.as_ref())
}

/// Await `a` and `b` together until one answers something: which side, and
/// its answer; `None` when both answer absent (a side that serves no such
/// path is left to the other).
async fn either(
    a: DetachedFuture<Option<Record>>,
    b: DetachedFuture<Option<Record>>,
) -> Result<Option<(Side, Record)>, Error> {
    let mut sides = [(Side::A, Some(a)), (Side::B, Some(b))];
    std::future::poll_fn(|cx| {
        for (side, slot) in sides.iter_mut() {
            if let Some(future) = slot {
                if let std::task::Poll::Ready(answer) = future.as_mut().poll(cx) {
                    match answer {
                        Ok(None) => *slot = None,
                        Ok(Some(record)) => {
                            return std::task::Poll::Ready(Ok(Some((*side, record))))
                        }
                        Err(e) => return std::task::Poll::Ready(Err(e)),
                    }
                }
            }
        }
        if sides.iter().all(|(_, slot)| slot.is_none()) {
            return std::task::Poll::Ready(Ok(None));
        }
        std::task::Poll::Pending
    })
    .await
}

impl<A, B> View<A, B>
where
    A: DetachedStore + Clone + Sync + 'static,
    B: DetachedStore + Clone + Sync + 'static,
{
    async fn read_side(&self, side: Side, path: &Path) -> Result<Option<Value>, Error> {
        match side {
            Side::A => self.a.value(path).await,
            Side::B => self.b.value(path).await,
        }
    }

    async fn write_side(&self, side: Side, path: &Path, value: Value) -> Result<Path, Error> {
        match side {
            Side::A => self.a.write(path, value).await,
            Side::B => self.b.write(path, value).await,
        }
    }

    /// The side a host routes to. Local hosts — loopback and unspecified
    /// spellings of every kind ([`is_local_host`]) — are always `A`'s.
    async fn route(&self, host: &str) -> Result<Side, Error> {
        if is_local_host(host) {
            return Ok(Side::A);
        }
        let at = Path::from_components(vec![
            "resolve".into(),
            PathComponent::encode(host).into_string(),
        ]);
        // A name `A` refuses to resolve is not `A`'s.
        Ok(match self.a.value(&at).await {
            Ok(Some(_)) => Side::A,
            _ => Side::B,
        })
    }

    /// A lens of both sides under the union's ids: `A`'s connection `i` as
    /// `2i`, `B`'s as `2i + 1`; a listener or socket pair listed when
    /// either half is, with its halves' `pending` summed.
    async fn lens(&self, lens: Lens) -> Result<Ready, Error> {
        let at = Path::parse(lens.path()).expect("valid");
        let a = lens.parse(self.a.value(&at).await?);
        let b = lens.parse(self.b.value(&at).await?);
        Ok(self.combine(lens, &a, &b))
    }

    /// Both sides' lenses as the union's.
    fn combine(&self, lens: Lens, a: &Ready, b: &Ready) -> Ready {
        let mut ready = lens.empty();
        let pairs = self.lock();
        for kind in lens.kinds() {
            let section = kind.section();
            let (a, b) = (&a[section], &b[section]);
            let out = ready.get_mut(section).expect("the lens's sections");
            if *kind == Kind::Conn {
                for (side, entries) in [(Side::A, a), (Side::B, b)] {
                    for (id, entry) in entries {
                        if let Some(id) =
                            PathComponent::id_of(id).and_then(|id| union_conn(side, id))
                        {
                            out.insert(id.to_string(), entry.clone());
                        }
                    }
                }
                continue;
            }
            let pairs = match kind {
                Kind::Socket => &pairs.sockets,
                _ => &pairs.listeners,
            };
            for (id, pair) in pairs {
                let halves = [
                    pair.a.and_then(|i| a.get(&i.to_string())),
                    pair.b.and_then(|i| b.get(&i.to_string())),
                ];
                let Some(Value::Map(first)) = halves.iter().flatten().next() else {
                    continue;
                };
                let mut entry = first.clone();
                let total: u64 = halves.iter().map(|half| pending_of(*half)).sum();
                entry.insert("pending".into(), count(total as usize));
                out.insert(id.to_string(), Value::Map(entry));
            }
        }
        ready
    }

    /// Park on both sides' waits until the union's lens lists something:
    /// the side that answers is taken at its answer, the other read now.
    async fn wait(&self, lens: Lens) -> Result<Option<Value>, Error> {
        let (at, wait) = (
            Path::parse(lens.path()).expect("valid"),
            Path::parse(&format!("{}/wait", lens.path())).expect("valid"),
        );
        loop {
            // Taken before the lenses are read: a pair registered after it
            // wakes the park below.
            let seen = self.lock().generation;
            // Both sides' waits, raced with the pairs changing (a pair
            // opened after this parked re-reads).
            let sides = async {
                either(self.a.read(&wait), self.b.read(&wait))
                    .await
                    .map(Some)
            };
            let changed = async { self.changed(seen).await.map(|_| None) };
            let (side, answer) = match crate::util::first(sides, changed).await? {
                None => continue,
                Some(None) => return Ok(None),
                Some(Some(answered)) => answered,
            };
            let answered = lens.parse(Some(answer.into_value(&NoCodec)?));
            let ready = match side {
                Side::A => {
                    let b = lens.parse(self.b.value(&at).await?);
                    self.combine(lens, &answered, &b)
                }
                Side::B => {
                    let a = lens.parse(self.a.value(&at).await?);
                    self.combine(lens, &a, &answered)
                }
            };
            if !ready_is_empty(&ready) {
                return Ok(Some(ready_value(ready)));
            }
            // The side answered only with handles the union does not map
            // (yet): asking it again would answer at once. Park instead on
            // the other side, or on the union's pairs changing (a pair
            // registered maps them).
            let other = match side {
                Side::A => self.b.read(&wait),
                Side::B => self.a.read(&wait),
            };
            let changed = self.changed(seen);
            if crate::util::first(other, changed).await?.is_none() {
                self.changed(seen).await?;
            }
        }
    }

    /// Resolves once the union's pairs change after generation `seen`.
    fn changed(&self, seen: u64) -> DetachedFuture<Option<Record>> {
        let (gate, pairs) = (self.gate.clone(), self.pairs.clone());
        Box::pin(async move {
            gate.wait_until(|| {
                let generation = pairs.lock().unwrap_or_else(|e| e.into_inner()).generation;
                (generation != seen).then_some(())
            })
            .await;
            Ok(Some(Record::parsed(Value::Null)))
        })
    }

    /// The nodes of both halves of a pair.
    async fn halves(
        &self,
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
    async fn pair_node(&self, kind: Kind, pair: Pair) -> Result<Option<Value>, Error> {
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
    async fn pair_ready(&self, kind: Kind, pair: Pair, rest: &Path) -> Result<(), Error> {
        let a = pair.a.map(|id| self.a.read(&handle_path(kind, id, rest)));
        let b = pair.b.map(|id| self.b.read(&handle_path(kind, id, rest)));
        match (a, b) {
            (Some(a), Some(b)) => crate::util::first(a, b).await?,
            (Some(only), None) | (None, Some(only)) => only.await?,
            (None, None) => None,
        };
        Ok(())
    }

    /// Take from `A`'s half, then `B`'s.
    async fn pair_take(
        &self,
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

    async fn conn_listing(&self) -> Result<Value, Error> {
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

    async fn read(self, path: Path) -> Result<Option<Value>, Error> {
        if let Some(refused) = unserved(&path) {
            return Err(refused);
        }
        if let Some(value) = read_static(&path) {
            return Ok(value);
        }
        if let Some((lens, rest)) = Lens::of(&path) {
            if Lens::is_wait(&rest) {
                return self.wait(lens).await;
            }
            return Ok(ready_value(self.lens(lens).await?).get(&rest).cloned());
        }
        let parts: Vec<&str> = path.iter().collect();
        match parts.as_slice() {
            ["interfaces", ..] | ["resolve"] => {
                let section = path.slice(0, 1);
                let a = self.read_side(Side::A, &section).await?;
                let b = self.read_side(Side::B, &section).await?;
                return Ok(merge(a, b).get(&path.slice(1, path.len())).cloned());
            }
            // Both sides' policies as one: the links of both, everything
            // else from whichever side imposes it.
            ["policy", ..] => {
                let section = path.slice(0, 1);
                let a = self.read_side(Side::A, &section).await?;
                let b = self.read_side(Side::B, &section).await?;
                return Ok(
                    merge_policy(a, b).and_then(|p| p.get(&path.slice(1, path.len())).cloned())
                );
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
                    self.lock().remember_peer(id, from, side);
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
        &self,
        kind: Kind,
        action: &Path,
        port: u16,
        request: impl Fn(u16) -> Value,
    ) -> Result<Path, Error> {
        // The pair is registered as soon as its first half exists (and
        // updated as the second opens), so a half's readiness is never one
        // the union cannot map. A release while a half opens, or a close of
        // the id while the second does, wins: the half opened meanwhile is
        // closed again and the open is `Cancelled`, so no host port stays
        // bound with no guest id.
        let refused = |e: &Error| matches!(e, Error::PermissionDenied { .. });
        let epoch = self.lock().releases;
        let register = |pair: Pair| {
            self.change(|pairs| {
                (pairs.releases == epoch).then(|| {
                    let id = pairs.mint(kind);
                    pairs.of(kind).insert(id, pair);
                    id
                })
            })
        };
        let (id, path) = match self.write_side(Side::A, action, request(port)).await {
            Ok(path) => {
                let a = kind.id_of_path(&path);
                let Some(id) = register(Pair { a, b: None }) else {
                    return Err(self.undo(Side::A, &path).await);
                };
                (id, path)
            }
            Err(e) if refused(&e) => {
                let path = self.write_side(Side::B, action, request(port)).await?;
                let Some(id) = register(Pair {
                    a: None,
                    b: kind.id_of_path(&path),
                }) else {
                    return Err(self.undo(Side::B, &path).await);
                };
                return Ok(kind.path(id));
            }
            Err(e) => return Err(e),
        };
        let a = kind.id_of_path(&path);
        let chosen = if port != 0 {
            port
        } else {
            let local = path.join(&Path::parse("local").expect("valid"));
            match self.a.value(&local).await {
                Ok(Some(Value::String(local))) => Endpoint::parse(&local).map_or(0, |e| e.port),
                _ => 0,
            }
        };
        match self.write_side(Side::B, action, request(chosen)).await {
            Ok(opened) => {
                let b = kind.id_of_path(&opened);
                let kept = self.change(|pairs| {
                    let live = pairs.releases == epoch;
                    match pairs.of(kind).get_mut(&id) {
                        Some(pair) if live && pair.a == a => {
                            pair.b = b;
                            true
                        }
                        _ => false,
                    }
                });
                if !kept {
                    return Err(self.undo(Side::B, &opened).await);
                }
            }
            // Refused there, or the port `A` happened to pick is taken
            // there: `A` alone.
            Err(e) if refused(&e) || (port == 0 && matches!(e, Error::Conflict { .. })) => {}
            Err(e) => {
                let _ = self.close_half(Side::A, &path).await;
                self.change(|pairs| pairs.of(kind).remove(&id));
                return Err(e);
            }
        }
        Ok(kind.path(id))
    }

    /// Close a half opened for a pair that was closed or released before
    /// it could join, and say so: the open is cancelled.
    async fn undo(&self, side: Side, half: &Path) -> Error {
        let _ = self.close_half(side, half).await;
        Error::cancelled("closed or released while it opened")
    }

    /// Close a half that is no union handle's close (one the guest never
    /// had, or a pair's second): when it was still open, its side counts
    /// it, and the union discounts it.
    async fn close_half(&self, side: Side, half: &Path) -> Result<(), Error> {
        let live = matches!(self.read_side(side, half).await, Ok(Some(_)));
        self.write_side(side, half, Value::Null).await?;
        if live {
            self.change(|pairs| pairs.uncounted = pairs.uncounted.saturating_add(1));
        }
        Ok(())
    }

    /// Close both halves, then forget the pair: while a half exists, the
    /// union can map its readiness. The sides count a closed half each; the
    /// union counts the pair once. A second half that joined while this
    /// closed is closed too.
    async fn close_pair(&self, kind: Kind, id: u64) -> Result<(), Error> {
        let Some(pair) = self.pair(kind, id) else {
            return Ok(());
        };
        let empty = Path::parse("").expect("valid");
        let a = match pair.a {
            Some(a) => {
                self.write_side(Side::A, &handle_path(kind, a, &empty), Value::Null)
                    .await
            }
            None => Ok(empty.clone()),
        };
        let b = match (pair.a, pair.b) {
            (Some(_), Some(b)) => {
                self.close_half(Side::B, &handle_path(kind, b, &empty))
                    .await
            }
            (None, Some(b)) => self
                .write_side(Side::B, &handle_path(kind, b, &empty), Value::Null)
                .await
                .map(|_| ()),
            (_, None) => Ok(()),
        };
        let joined = self.change(|pairs| {
            pairs.peers.remove(&id);
            pairs.of(kind).remove(&id)
        });
        if let Some(Pair { b: Some(b), .. }) = joined.filter(|_| pair.b.is_none()) {
            self.close_half(Side::B, &handle_path(kind, b, &empty))
                .await?;
        }
        a.map(|_| ()).and(b)
    }

    async fn write(self, path: Path, value: Value) -> Result<Path, Error> {
        if let Some(refused) = unserved(&path).or_else(|| policy_write(&path)) {
            return Err(refused);
        }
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
                let seen = self.lock().peer_side(id, &request.to.to_string());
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
        {
            let mut pairs = self.lock();
            // Each side counted its halves as it released them; the union
            // counts a pair once.
            let doubled = pairs
                .listeners
                .values()
                .chain(pairs.sockets.values())
                .filter(|pair| pair.a.is_some() && pair.b.is_some())
                .count() as u64;
            pairs.uncounted = pairs.uncounted.saturating_add(doubled);
            pairs.listeners.clear();
            pairs.sockets.clear();
            pairs.peers.clear();
            pairs.releases += 1;
            pairs.touch();
        }
        self.gate.notify();
    }
}

/// Both sides' observations under the union's ids: `A`'s connection `i`
/// as `2i`, `B`'s as `2i + 1`; a listener or socket pair as one node —
/// `A`'s fields over `B`'s, counters and `pending` summed, `published`
/// when either half is, and `host` the edge half's (`B`) when it has one.
/// `closed` counts the union's handles: a pair closed once, however many
/// halves its sides closed.
fn observe_union(a: Observation, b: Observation, pairs: &Pairs) -> Observation {
    let mut retired = a.retired.plus(b.retired);
    retired.closed = retired.closed.saturating_sub(pairs.uncounted);
    let mut out = Observation {
        retired,
        ..Observation::default()
    };
    for (side, observed) in [(Side::A, &a), (Side::B, &b)] {
        for (id, node) in &observed.conns {
            if let Some(id) = union_conn(side, *id) {
                out.conns.insert(id, node.clone());
            }
        }
    }
    for kind in [Kind::Listener, Kind::Socket] {
        let (a_items, b_items, table) = match kind {
            Kind::Socket => (&a.sockets, &b.sockets, &pairs.sockets),
            _ => (&a.listeners, &b.listeners, &pairs.listeners),
        };
        for (id, pair) in table {
            let halves = (
                pair.a.and_then(|i| a_items.get(&i)),
                pair.b.and_then(|i| b_items.get(&i)),
            );
            let node = match halves {
                (Some(Value::Map(a_node)), Some(b_node @ Value::Map(b_fields))) => {
                    let mut node = b_fields.clone();
                    node.extend(a_node.clone());
                    for key in ["rx_bytes", "tx_bytes", "rx_datagrams", "tx_datagrams"] {
                        node.remove(key);
                    }
                    node.remove("pending");
                    node.remove("accepted");
                    sum_into(&mut node, &Value::Map(a_node.clone()));
                    sum_into(&mut node, b_node);
                    if let Some(host) = b_fields.get("host") {
                        node.insert("host".into(), host.clone());
                    }
                    if kind == Kind::Listener {
                        let published = [a_node, b_fields]
                            .iter()
                            .any(|n| n.get("published") == Some(&Value::Bool(true)));
                        node.insert("published".into(), Value::Bool(published));
                    }
                    Value::Map(node)
                }
                (Some(only), None) | (None, Some(only)) => only.clone(),
                _ => continue,
            };
            out.of(kind).insert(*id, node);
        }
    }
    out
}

impl<A: Observe, B: Observe> Observe for Union<A, B> {
    fn observe(&self) -> Observation {
        observe_union(self.a.observe(), self.b.observe(), &self.lock())
    }

    fn observe_weakly(&self) -> WeakObservation {
        let (a, b, pairs) = (
            Arc::downgrade(&self.a),
            Arc::downgrade(&self.b),
            Arc::downgrade(&self.pairs),
        );
        let alive = Arc::downgrade(&self.pairs);
        WeakObservation::new(
            move || {
                let (a, b, pairs) = (a.upgrade()?, b.upgrade()?, pairs.upgrade()?);
                let (a, b) = (a.observe(), b.observe());
                let pairs = pairs.lock().unwrap_or_else(|e| e.into_inner());
                Some(observe_union(a, b, &pairs))
            },
            move || alive.strong_count() > 0,
        )
    }
}

impl<A, B> Union<A, B>
where
    A: DetachedStore + Clone + Sync + 'static,
    B: DetachedStore + Clone + Sync + 'static,
{
    fn view(&self) -> View<A, B> {
        let pinned = Pinned::default();
        View {
            a: Held::of(&self.a, &pinned),
            b: Held::of(&self.b, &pinned),
            pairs: self.pairs.clone(),
            gate: self.gate.clone(),
        }
    }
}

impl<A, B> DetachedReader for Union<A, B>
where
    A: DetachedStore + Clone + Sync + 'static,
    B: DetachedStore + Clone + Sync + 'static,
{
    fn read_detached(&mut self, from: &Path) -> DetachedFuture<Option<Record>> {
        let (view, path) = (self.view(), from.clone());
        Box::pin(async move { Ok(view.read(path).await?.map(Record::parsed)) })
    }
}

impl<A, B> DetachedWriter for Union<A, B>
where
    A: DetachedStore + Clone + Sync + 'static,
    B: DetachedStore + Clone + Sync + 'static,
{
    fn write_detached(&mut self, to: &Path, data: Record) -> DetachedFuture<Path> {
        let (view, path) = (self.view(), to.clone());
        Box::pin(async move {
            let value = data.into_value(&NoCodec)?;
            view.write(path, value).await
        })
    }
}

#[cfg(test)]
async fn read_value<S: DetachedReader>(s: &mut S, path: &Path) -> Result<Option<Value>, Error> {
    Ok(match s.read_detached(path).await? {
        Some(record) => Some(record.into_value(&NoCodec)?),
        None => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::map;
    use crate::{MemoryNetwork, Policy, Switch};

    async fn write<S: DetachedWriter>(s: &mut S, p: &str, v: Value) -> Result<Path, Error> {
        s.write_detached(&Path::parse(p).unwrap(), Record::parsed(v))
            .await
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
        // The stranger's datagram, which the policy drops, is counted
        // nowhere and makes nothing ready.
        let id = &socket[2];
        assert_eq!(
            read(&mut union, &format!("{socket}/pending")).await,
            Some(Value::Integer(0))
        );
        assert!(read(&mut union, &format!("udp/ready/sockets/{id}"))
            .await
            .is_none());
        for parks in [format!("{socket}/ready/read"), "udp/ready/wait".to_string()] {
            assert!(
                crate::util::poll_once(union.read_detached(&Path::parse(&parks).unwrap()))
                    .is_pending(),
                "{parks}"
            );
        }
        write(
            &mut server,
            &format!("{served}/send"),
            map([("to", from), ("bytes", Value::from("a"))]),
        )
        .await
        .unwrap();
        // The reply is.
        let ready = read(&mut union, "udp/ready/wait").await.unwrap();
        assert_eq!(
            ready.get(&Path::parse(&format!("sockets/{id}/pending")).unwrap()),
            Some(&Value::Integer(1))
        );
        assert_eq!(
            read(&mut union, &format!("{socket}/pending")).await,
            Some(Value::Integer(1))
        );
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

    /// A provider whose listens wait until `open` is set.
    #[derive(Clone)]
    struct HeldListens {
        inner: MemoryNetwork,
        open: Arc<(std::sync::atomic::AtomicBool, Gate)>,
    }

    impl HeldListens {
        fn new(inner: MemoryNetwork) -> Self {
            Self {
                inner,
                open: Arc::new((false.into(), Gate::new())),
            }
        }

        fn let_through(&self) {
            self.open.0.store(true, std::sync::atomic::Ordering::SeqCst);
            self.open.1.notify();
        }
    }

    impl DetachedReader for HeldListens {
        fn read_detached(&mut self, from: &Path) -> DetachedFuture<Option<Record>> {
            self.inner.read_detached(from)
        }
    }

    impl DetachedWriter for HeldListens {
        fn write_detached(&mut self, to: &Path, data: Record) -> DetachedFuture<Path> {
            if *to != Path::parse("tcp/listen").unwrap() {
                return self.inner.write_detached(to, data);
            }
            let (mut inner, open, to) = (self.inner.clone(), self.open.clone(), to.clone());
            Box::pin(async move {
                open.1
                    .wait_until(|| {
                        open.0
                            .load(std::sync::atomic::Ordering::SeqCst)
                            .then_some(())
                    })
                    .await;
                inner.write_detached(&to, data).await
            })
        }
    }

    impl crate::Release for HeldListens {
        fn release(&self) {
            self.inner.release();
        }
    }

    impl Observe for HeldListens {
        fn observe(&self) -> Observation {
            self.inner.observe()
        }

        fn observe_weakly(&self) -> WeakObservation {
            self.inner.observe_weakly()
        }
    }

    /// A listen whose second half opens after its id was closed, or after
    /// the union was released, closes that half again: no host port stays
    /// bound with no guest id.
    #[tokio::test]
    async fn a_pair_closed_while_it_opens_leaves_nothing_open() {
        for release in [false, true] {
            let (a, b) = (MemoryNetwork::new(), MemoryNetwork::new());
            let held = HeldListens::new(b.clone());
            let mut union = Union::new(a.clone(), held.clone());
            let listen = tokio::spawn(union.write_detached(
                &Path::parse("tcp/listen").unwrap(),
                Record::parsed(port(80)),
            ));
            // A's half is registered while B's waits.
            while union.lock().listeners.is_empty() {
                tokio::task::yield_now().await;
            }
            if release {
                crate::Release::release(&union);
            } else {
                write(&mut union, "tcp/listeners/0", Value::Null)
                    .await
                    .unwrap();
            }
            held.let_through();
            assert!(
                matches!(listen.await.unwrap(), Err(Error::Cancelled { .. })),
                "release: {release}"
            );
            for side in [&a, &b] {
                assert_eq!(
                    read(&mut side.clone(), "tcp/listeners").await,
                    Some(Value::Map(BTreeMap::new())),
                    "release: {release}"
                );
            }
            assert!(read(&mut union, "tcp/listeners/0").await.is_none());
            assert_eq!(union.observe().retired.closed, 1, "release: {release}");
        }
    }

    /// The totals count a union handle closed once, however many halves
    /// it had; halves undone before the guest saw them count nothing.
    #[tokio::test]
    async fn a_pair_closes_once_in_the_totals() {
        let (a, mut b) = (MemoryNetwork::new(), MemoryNetwork::new());
        let mut union = Union::new(a.clone(), b.clone());
        let listener = write(&mut union, "tcp/listen", port(80)).await.unwrap();
        let socket = write(&mut union, "udp/bind", port(53)).await.unwrap();
        for handle in [&listener, &socket] {
            write(&mut union, &handle.to_string(), Value::Null)
                .await
                .unwrap();
        }
        assert_eq!(union.observe().retired.closed, 2);
        // B refuses the port: A's half is undone, and no handle closed.
        write(&mut b, "tcp/listen", port(81)).await.unwrap();
        assert!(write(&mut union, "tcp/listen", port(81)).await.is_err());
        assert_eq!(union.observe().retired.closed, 2);
        // A release counts each pair once (and B's own listener on 81,
        // which the release of B closes too).
        write(&mut union, "tcp/listen", port(82)).await.unwrap();
        crate::Release::release(&union);
        assert_eq!(union.observe().retired.closed, 4);
    }

    /// Replies route by the last sources a socket heard from: the oldest
    /// is forgotten first, whatever its address.
    #[test]
    fn the_oldest_datagram_source_is_forgotten_first() {
        let mut pairs = Pairs::default();
        pairs.remember_peer(0, "0.0.0.1:1", Side::B);
        for n in 0..PEERS {
            pairs.remember_peer(0, &format!("9.9.9.9:{}", n + 1), Side::A);
            // Hearing from the low-sorting peer again keeps it recent.
            pairs.remember_peer(0, "0.0.0.1:1", Side::B);
        }
        assert_eq!(pairs.peer_side(0, "0.0.0.1:1"), Some(Side::B));
        assert_eq!(pairs.peer_side(0, "9.9.9.9:1"), None, "the oldest went");
        assert_eq!(
            pairs.peer_side(0, &format!("9.9.9.9:{PEERS}")),
            Some(Side::A)
        );
        assert_eq!(pairs.peers[&0].len(), PEERS);
    }

    /// The union's lenses carry its ids: listener pairs by the union's id
    /// with both halves' pending summed, connections interleaved; a side
    /// that serves no lens is left out, and with neither the wait is
    /// absent.
    #[tokio::test]
    async fn lenses_carry_the_unions_ids() {
        let (a, b) = (MemoryNetwork::new(), MemoryNetwork::new());
        let mut union = Union::new(a.clone(), b.clone());
        let listener = write(&mut union, "tcp/listen", port(80)).await.unwrap();
        for side in [&a, &b] {
            write(
                &mut side.clone(),
                "tcp/connect",
                map([("to", Value::from("127.0.0.1:80"))]),
            )
            .await
            .unwrap();
        }
        let ready = read(&mut union, "tcp/ready/wait").await.unwrap();
        assert_eq!(
            ready.get(&Path::parse(&format!("listeners/{}/pending", &listener[2])).unwrap()),
            Some(&Value::Integer(2))
        );
        // Both sides' outbound connections, at 2i and 2i + 1, are listed
        // (their connects completed; their interest is both).
        let Some(Value::Map(conns)) = ready.get(&Path::parse("conns").unwrap()).cloned() else {
            panic!("conns")
        };
        assert_eq!(conns.keys().collect::<Vec<_>>(), ["0", "1"]);

        let mut lopsided = Union::new(crate::util::Absent, a.clone());
        let ready = read(&mut lopsided, "tcp/ready/wait").await.unwrap();
        assert!(
            ready.get(&Path::parse("conns/1").unwrap()).is_some(),
            "{ready:?}"
        );
        let mut neither = Union::new(crate::util::Absent, crate::util::Absent);
        assert_eq!(read(&mut neither, "tcp/ready/wait").await, None);
        assert_eq!(
            read(&mut neither, "udp/ready").await,
            Some(Value::Map(BTreeMap::from([(
                "sockets".to_string(),
                Value::map()
            )])))
        );
    }

    /// A side whose lens lists only what the union does not map (here a
    /// listener of `A`'s own) does not spin the union's wait: it parks on
    /// the other side and on the pairs changing, so other tasks run — on a
    /// single-threaded executor — and their readiness reaches it.
    #[tokio::test(flavor = "current_thread")]
    async fn a_side_listing_only_unmapped_handles_parks_the_wait() {
        let (mut a, b) = (MemoryNetwork::new(), MemoryNetwork::new());
        write(&mut a, "tcp/listen", port(7)).await.unwrap();
        write(
            &mut a,
            "tcp/connect",
            map([("to", Value::from("127.0.0.1:7"))]),
        )
        .await
        .unwrap();
        let mut foreign = a.clone();
        let accepted = read(&mut foreign, "tcp/listeners/0/accept").await;
        assert!(accepted.is_some());
        // `A`'s own listener with an accept pending again: never the union's.
        write(
            &mut a,
            "tcp/connect",
            map([("to", Value::from("127.0.0.1:7"))]),
        )
        .await
        .unwrap();
        for conn in ["tcp/conns/0", "tcp/conns/1", "tcp/conns/2"] {
            write(&mut a, &format!("{conn}/interest"), Value::from("none"))
                .await
                .unwrap();
        }
        let mut union = Union::new(a, b.clone());
        let parked = tokio::spawn(union.read_detached(&Path::parse("tcp/ready/wait").unwrap()));
        tokio::task::yield_now().await;
        assert!(!parked.is_finished());
        // This task runs: the union listens, a peer connects on `B`.
        let listener = write(&mut union, "tcp/listen", port(80)).await.unwrap();
        write(
            &mut b.clone(),
            "tcp/connect",
            map([("to", Value::from("127.0.0.1:80"))]),
        )
        .await
        .unwrap();
        let ready = tokio::time::timeout(std::time::Duration::from_secs(5), parked)
            .await
            .expect("the wait parked rather than spun")
            .unwrap()
            .unwrap()
            .unwrap()
            .into_value(&NoCodec)
            .unwrap();
        assert!(
            ready
                .get(&Path::parse(&format!("listeners/{}", &listener[2])).unwrap())
                .is_some(),
            "{ready:?}"
        );
        // Closing a pair closes its halves before forgetting it.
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
        assert!(matches!(
            read_value(&mut union, &Path::parse("nowhere").unwrap()).await,
            Err(Error::InvalidArgument { .. })
        ));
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
