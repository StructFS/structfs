//! [`Resume`]: a guest's handle ids, kept meaningful across a seek handoff.
//!
//! A seek replays a block's recorded prefix and then hands it to a live
//! world that never saw that prefix: the guest holds `tcp/conns/3` and
//! `tcp/listeners/0`, and the live provider holds nothing. `Resume` sits
//! between them. It translates every handle id the guest sees, so it can
//! keep the prefix's ids alive after the handoff:
//!
//! - while the prefix replays, the embedder shows it each operation the
//!   block made ([`observe_read`](Resume::observe_read),
//!   [`observe_write`](Resume::observe_write)) — enough to know which
//!   handles the block believes are open, and what it asked for;
//! - at the handoff, [`resume`](Resume::resume) reconciles: every listener
//!   and socket is re-bound on the live provider with its original request
//!   (at the port the guest saw, when it saw one) and keeps its guest id;
//!   one the provider refuses reads `state: lost`. Every connection reads
//!   `state: reset` — a byte stream cannot be reconstructed;
//! - afterwards, ids keep counting up from the prefix's, so a new handle
//!   never reuses an id the guest still holds.
//!
//! A `reset` connection reads its last known node with `state: reset`,
//! `readable` and `room` 0; its `ready` paths answer at once; `rx`, `tx`,
//! `shutdown` and option writes are `Conflict` (I/O on a reset
//! connection). A `lost` listener or socket reads `{state: lost, local,
//! published: false, pending: 0}`; its `ready` paths answer at once and
//! `accept`, `recv` and `send` are `Conflict`. A null write releases
//! either, as for any handle.
//!
//! Without a seek `Resume` only renumbers: ids are its own, minted
//! sequentially from 0 per collection, in the order the guest first sees
//! each handle.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};

use structfs_service::handles::Gate;

use structfs_core_store::{
    DetachedFuture, DetachedReader, DetachedStore, DetachedWriter, Error, NoCodec, Path,
    PathComponent, Record, Value,
};

use crate::observe::{Observation, Observe, WeakObservation};
use crate::schema::{
    action_read, count, default_options, handle_of, map, ready_is_empty, ready_value, unserved,
    BindRequest, ConnectRequest, Endpoint, Kind, Lens, ListenRequest, Ready,
};
use crate::util::Held;

/// What a guest id names.
#[derive(Clone, Debug)]
enum Slot {
    /// A live handle of the inner provider.
    Live(u64),
    /// Seen in a replayed prefix, not yet reconciled: the request that
    /// opened it (listeners and sockets) and the last node the guest read.
    Prior {
        request: Option<Value>,
        node: Option<Value>,
    },
    /// After a handoff: held by the guest, not by the live world. The node
    /// it reads as (`state: reset` or `state: lost`).
    Gone(Value),
}

#[derive(Default)]
struct Ids {
    slots: BTreeMap<u64, Slot>,
    /// Inner id → guest id, for live handles.
    guest_of: BTreeMap<u64, u64>,
    next: u64,
    /// The request that opened each listener and socket the guest holds
    /// live, by guest id: what a checkpoint re-binds with ([`Resume::export`]).
    requests: BTreeMap<u64, Value>,
}

impl Ids {
    /// The guest id for inner handle `inner`, minting one on first sight:
    /// `resource_limit` once the id space is exhausted (never a wrap onto
    /// an id held).
    fn guest(&mut self, inner: u64) -> Result<u64, Error> {
        if let Some(guest) = self.guest_of.get(&inner) {
            return Ok(*guest);
        }
        let guest = self.next;
        self.next = self
            .next
            .checked_add(1)
            .ok_or_else(|| Error::resource_limit("the view's handle ids are exhausted"))?;
        self.guest_of.insert(inner, guest);
        self.slots.insert(guest, Slot::Live(inner));
        Ok(guest)
    }

    /// Whether another id can be minted.
    fn can_mint(&self) -> Result<(), Error> {
        match self.next.checked_add(1) {
            Some(_) => Ok(()),
            None => Err(Error::resource_limit("the view's handle ids are exhausted")),
        }
    }

    fn release(&mut self, guest: u64) {
        self.requests.remove(&guest);
        if let Some(Slot::Live(inner)) = self.slots.remove(&guest) {
            self.guest_of.remove(&inner);
        }
    }

    /// Note a handle the replayed prefix opened.
    fn prior(&mut self, guest: u64, request: Option<Value>) {
        self.slots.insert(
            guest,
            Slot::Prior {
                request,
                node: None,
            },
        );
        self.next = self.next.max(guest.saturating_add(1));
    }
}

#[derive(Default)]
struct Table {
    listeners: Ids,
    conns: Ids,
    sockets: Ids,
    /// Counts changes to the handles the live world does not hold (a
    /// reconcile, a close, an interest): a parked wait re-reads on one.
    generation: u64,
    /// Gone handles closed (by the guest, or forgotten by a release): the
    /// live world never held them, so its totals do not count them.
    closed_gone: u64,
}

impl Table {
    fn of(&mut self, kind: Kind) -> &mut Ids {
        match kind {
            Kind::Listener => &mut self.listeners,
            Kind::Conn => &mut self.conns,
            Kind::Socket => &mut self.sockets,
        }
    }
}

/// Stable handle ids across a seek handoff, over any provider `N` (see the
/// module docs). Clones share one view.
///
/// The aggregate lenses list the inner provider's ready handles under the
/// guest's ids, and every `reset` connection and `lost` listener or socket
/// too (their `ready` paths answer at once, so `*/ready/wait` does).
pub struct Resume<N> {
    inner: Arc<N>,
    table: Arc<Mutex<Table>>,
    /// Notified on every change to the table's generation.
    gate: Arc<Gate>,
}

impl<N> Clone for Resume<N> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            table: self.table.clone(),
            gate: self.gate.clone(),
        }
    }
}

/// A resume as its in-flight operations hold it: the provider weakly.
struct View<N> {
    inner: Held<N>,
    table: Arc<Mutex<Table>>,
    gate: Arc<Gate>,
}

/// Note a change to the gone handles, and wake a parked wait.
fn touch(table: &Mutex<Table>, gate: &Gate) {
    table.lock().unwrap_or_else(|e| e.into_inner()).generation += 1;
    gate.notify();
}

impl<N> View<N> {
    fn lock(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Resolves once the table changes after generation `seen`.
    fn changed(&self, seen: u64) -> DetachedFuture<Option<Record>> {
        let (gate, table) = (self.gate.clone(), self.table.clone());
        Box::pin(async move {
            gate.wait_until(|| {
                let generation = table.lock().unwrap_or_else(|e| e.into_inner()).generation;
                (generation != seen).then_some(())
            })
            .await;
            Ok(Some(Record::parsed(Value::Null)))
        })
    }
}

impl<N> Resume<N> {
    /// Translate `inner`'s handles.
    pub fn new(inner: N) -> Self {
        Self {
            inner: Arc::new(inner),
            table: Arc::default(),
            gate: Arc::default(),
        }
    }

    /// The wrapped provider.
    pub fn inner(&self) -> &N {
        &self.inner
    }

    fn lock(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A replayed read the guest made: `found` is the answer it was given
    /// (`None` for absent or an error). Accepted connections and the nodes
    /// the guest saw are what matter.
    pub fn observe_read(&self, path: &Path, found: Option<&Value>) {
        let (Some((kind, Some(id), rest)), Some(found)) = (handle_of(path), found) else {
            return;
        };
        let sub: Vec<&str> = rest.iter().collect();
        let mut table = self.lock();
        match (kind, sub.as_slice()) {
            (Kind::Listener, ["accept"]) => {
                if let Some(conn) = Kind::Conn.id_of_link(found) {
                    table.conns.prior(conn, None);
                }
            }
            // The node, or a `ready` read (which answers the node).
            (_, []) | (_, ["ready", ..]) => {
                if let Some(Slot::Prior { node, .. }) = table.of(kind).slots.get_mut(&id) {
                    *node = Some(found.clone());
                }
            }
            // One field of the node (`local`, `remote`, `state`, ...): what
            // the guest saw of it, merged into what it saw of the node.
            (_, [field]) if !matches!(*field, "accept" | "recv" | "tx" | "shutdown") => {
                if let Some(Slot::Prior { node, .. }) = table.of(kind).slots.get_mut(&id) {
                    let mut merged = match node.take() {
                        Some(Value::Map(map)) => map,
                        _ => BTreeMap::new(),
                    };
                    merged.insert((*field).to_string(), found.clone());
                    *node = Some(Value::Map(merged));
                }
            }
            _ => {}
        }
    }

    /// A replayed write the guest made: the payload it wrote and, when the
    /// write succeeded, the path it was answered.
    pub fn observe_write(&self, path: &Path, request: &Value, written: Option<&Path>) {
        let Some(written) = written else {
            return;
        };
        let parts: Vec<&str> = path.iter().collect();
        let opened = match parts.as_slice() {
            ["tcp", "listen"] => Some(Kind::Listener),
            ["tcp", "connect"] => Some(Kind::Conn),
            ["udp", "bind"] => Some(Kind::Socket),
            _ => None,
        };
        let mut table = self.lock();
        if let Some(kind) = opened {
            if let Some(id) = kind.id_of_path(written) {
                table.of(kind).prior(id, Some(request.clone()));
            }
            return;
        }
        if let Some((kind, Some(id), rest)) = handle_of(path) {
            if rest.is_empty() && request.is_null() {
                table.of(kind).slots.remove(&id);
            }
        }
    }
}

/// The node a handle the live world does not hold reads as.
fn gone_node(kind: Kind, request: Option<&Value>, seen: Option<&Value>) -> Value {
    let field = |key: &str| match seen {
        Some(Value::Map(node)) => node.get(key).cloned(),
        _ => None,
    };
    match kind {
        Kind::Conn => {
            let remote = field("remote").or_else(|| {
                request
                    .and_then(|r| ConnectRequest::from_value(r).ok())
                    .map(|r| Value::from(r.to.to_string()))
            });
            let mut node = BTreeMap::from([
                ("state".to_string(), Value::from("reset")),
                ("readable".to_string(), count(0)),
                ("room".to_string(), count(0)),
                (
                    "options".to_string(),
                    field("options").unwrap_or_else(|| Value::Map(default_options())),
                ),
                (
                    "interest".to_string(),
                    field("interest").unwrap_or_else(|| Value::from("read")),
                ),
            ]);
            for (key, value) in [("remote", remote), ("local", field("local"))] {
                if let Some(value) = value {
                    node.insert(key.to_string(), value);
                }
            }
            Value::Map(node)
        }
        Kind::Listener | Kind::Socket => {
            let local = field("local").unwrap_or_else(|| {
                let (port, addr) = request_port(kind, request);
                Value::from(Endpoint::new(addr.unwrap_or("0.0.0.0".into()), port).to_string())
            });
            let mut node = map([
                ("state", Value::from("lost")),
                ("local", local),
                ("pending", count(0)),
            ]);
            if kind == Kind::Listener {
                if let Value::Map(node) = &mut node {
                    node.insert("published".into(), Value::Bool(false));
                }
            }
            node
        }
    }
}

fn request_port(kind: Kind, request: Option<&Value>) -> (u16, Option<String>) {
    let Some(request) = request else {
        return (0, None);
    };
    match kind {
        Kind::Listener => ListenRequest::from_value(request)
            .map(|r| (r.port, r.addr))
            .unwrap_or((0, None)),
        _ => BindRequest::from_value(request)
            .map(|r| (r.port, r.addr))
            .unwrap_or((0, None)),
    }
}

/// The request to re-bind with: the original, at the port the guest saw
/// when it asked for any port.
fn rebind_request(kind: Kind, request: &Value, seen: Option<&Value>) -> Option<Value> {
    let seen_port = match seen {
        Some(Value::Map(node)) => match node.get("local") {
            Some(Value::String(local)) => Endpoint::parse(local).ok().map(|e| e.port),
            _ => None,
        },
        _ => None,
    };
    match kind {
        Kind::Listener => {
            let mut request = ListenRequest::from_value(request).ok()?;
            if request.port == 0 {
                request.port = seen_port.unwrap_or(0);
            }
            Some(request.to_value())
        }
        _ => {
            let mut request = BindRequest::from_value(request).ok()?;
            if request.port == 0 {
                request.port = seen_port.unwrap_or(0);
            }
            Some(request.to_value())
        }
    }
}

/// The aggregate lens entry of a handle the live world does not hold.
///
/// In the shapes the live entries have: a connection's `{state, readable,
/// room}`, a listener's `{state, pending}`, a socket's `{pending}`. A
/// connection whose interest is `none` is not listed.
fn gone_entry(kind: Kind, node: &Value) -> Option<Value> {
    let field = |key: &str| node.get(&Path::parse(key).expect("valid")).cloned();
    let state = field("state").unwrap_or_else(|| Value::from("lost"));
    Some(match kind {
        Kind::Conn if field("interest") == Some(Value::from("none")) => return None,
        Kind::Conn => map([("state", state), ("readable", count(0)), ("room", count(0))]),
        Kind::Listener => map([("state", state), ("pending", count(0))]),
        Kind::Socket => map([("pending", count(0))]),
    })
}

/// Whether `rest` is the single component `name`.
fn sub_is(rest: &Path, name: &str) -> bool {
    rest.len() == 1 && rest.iter().next() == Some(name)
}

#[cfg(test)]
async fn read_value<S: DetachedReader>(s: &mut S, path: &Path) -> Result<Option<Value>, Error> {
    Ok(match s.read_detached(path).await? {
        Some(record) => Some(record.into_value(&NoCodec)?),
        None => None,
    })
}

impl<N: DetachedStore + Clone + Sync + 'static> Resume<N> {
    /// Reconcile the handles the replayed prefix opened with the live
    /// provider (see the module docs). Run once, at the handoff; a second
    /// run finds nothing to do.
    pub fn resume(&self) -> impl Future<Output = ()> + Send + 'static {
        let this = self.clone();
        async move {
            for kind in [Kind::Listener, Kind::Socket, Kind::Conn] {
                let prior: Vec<(u64, Option<Value>, Option<Value>)> = {
                    let mut table = this.lock();
                    let ids = table.of(kind);
                    let prior = ids
                        .slots
                        .iter()
                        .filter_map(|(id, slot)| match slot {
                            Slot::Prior { request, node } => {
                                Some((*id, request.clone(), node.clone()))
                            }
                            _ => None,
                        })
                        .collect();
                    prior
                };
                for (guest, request, seen) in prior {
                    let action = match kind {
                        Kind::Listener => Some("tcp/listen"),
                        Kind::Socket => Some("udp/bind"),
                        Kind::Conn => None,
                    };
                    let rebound = match (action, &request) {
                        (Some(action), Some(request)) => {
                            match rebind_request(kind, request, seen.as_ref()) {
                                Some(request) => N::clone(&this.inner)
                                    .write_detached(
                                        &Path::parse(action).expect("valid"),
                                        Record::parsed(request),
                                    )
                                    .await
                                    .ok()
                                    .and_then(|path| kind.id_of_path(&path)),
                                None => None,
                            }
                        }
                        _ => None,
                    };
                    let mut table = this.lock();
                    let ids = table.of(kind);
                    match rebound {
                        Some(inner) => {
                            ids.slots.insert(guest, Slot::Live(inner));
                            ids.guest_of.insert(inner, guest);
                            if let Some(request) = request {
                                ids.requests.insert(guest, request);
                            }
                        }
                        None => {
                            let node = gone_node(kind, request.as_ref(), seen.as_ref());
                            ids.slots.insert(guest, Slot::Gone(node));
                            // A lost handle keeps the request that opened
                            // it: an export holds it, and the next restore
                            // tries the re-bind again.
                            if let Some(request) = request {
                                ids.requests.insert(guest, request);
                            }
                        }
                    }
                }
            }
            touch(&this.table, &this.gate);
        }
    }

    /// What a checkpoint holds of this view (Isotope spec 16, *What a
    /// checkpoint holds*, `providers`): every handle the guest holds, by
    /// collection and guest id — the request that opened it (listeners and
    /// sockets) and its node as the guest would read it now — and the next
    /// id of each collection. [`Resume::import`] takes it back, and
    /// [`Resume::resume`] then reconciles it as a seek's handoff does:
    /// connections `reset`, listeners and sockets re-bound at the ports the
    /// guest saw or `lost`, new ids past the held ones.
    pub fn export(&self) -> impl Future<Output = Result<Value, Error>> + Send + 'static {
        let this = self.clone();
        async move {
            let mut out = BTreeMap::new();
            let mut next = BTreeMap::new();
            for kind in [Kind::Listener, Kind::Conn, Kind::Socket] {
                let (held, ids_next): (Vec<(u64, Slot, Option<Value>)>, u64) = {
                    let mut table = this.lock();
                    let ids = table.of(kind);
                    (
                        ids.slots
                            .iter()
                            .map(|(id, slot)| (*id, slot.clone(), ids.requests.get(id).cloned()))
                            .collect(),
                        ids.next,
                    )
                };
                let mut section = BTreeMap::new();
                for (guest, slot, request) in held {
                    let (request, node) = match slot {
                        Slot::Live(inner) => {
                            let read = N::clone(&this.inner)
                                .read_detached(&kind.path(inner))
                                .await?;
                            let node =
                                read.map(|record| record.into_value(&NoCodec)).transpose()?;
                            (request, node)
                        }
                        Slot::Prior { request, node } => (request, node),
                        Slot::Gone(node) => (request, Some(node)),
                    };
                    let mut entry = BTreeMap::new();
                    if let Some(request) = request {
                        entry.insert("request".to_string(), request);
                    }
                    if let Some(node) = node {
                        entry.insert("node".to_string(), node);
                    }
                    section.insert(guest.to_string(), Value::Map(entry));
                }
                out.insert(kind.section().to_string(), Value::Map(section));
                next.insert(
                    kind.section().to_string(),
                    Value::Integer(i64::try_from(ids_next).unwrap_or(i64::MAX)),
                );
            }
            out.insert("next".to_string(), Value::Map(next));
            Ok(Value::Map(out))
        }
    }

    /// Take back what [`Resume::export`] captured, as a seek's replayed
    /// prefix would have shown it: every handle is held by the guest and
    /// not yet by the live world, until [`Resume::resume`] reconciles.
    ///
    /// Strict and atomic: `state` must be an export's shape exactly — the
    /// three collections and `next`, nothing else; canonical ids; each
    /// entry a map of `request` (required for listeners and sockets) and an
    /// optional `node`; each `next` a non-negative
    /// integer past every id held — or nothing is imported
    /// (`InvalidArgument`). A view that already holds a handle, or has
    /// minted an id, refuses it (`Conflict`): an import is a fresh view's.
    pub fn import(&self, state: &Value) -> Result<(), Error> {
        let bad = |what: String| Err(Error::invalid_argument(format!("a network state's {what}")));
        let Value::Map(state) = state else {
            return bad("shape: it is a map".into());
        };
        let kinds = [Kind::Listener, Kind::Conn, Kind::Socket];
        if let Some(key) = state
            .keys()
            .find(|key| *key != "next" && !kinds.iter().any(|kind| kind.section() == key.as_str()))
        {
            return bad(format!(
                "'{key}': it holds {{listeners, conns, sockets, next}}"
            ));
        }
        let Some(Value::Map(nexts)) = state.get("next") else {
            return bad("next: a map".into());
        };
        /// A held handle: its id, request and node.
        type Held = (u64, Option<Value>, Option<Value>);
        let mut parsed: Vec<(Kind, Vec<Held>, u64)> = Vec::new();
        for kind in kinds {
            let name = kind.section();
            let Some(Value::Map(section)) = state.get(name) else {
                return bad(format!("{name}: a map"));
            };
            let mut held = Vec::new();
            for (id, entry) in section {
                let Some(id) = PathComponent::id_of(id) else {
                    return bad(format!("{name} id '{id}'"));
                };
                let Value::Map(entry) = entry else {
                    return bad(format!("{name}/{id}: a map"));
                };
                if let Some(key) = entry.keys().find(|key| *key != "request" && *key != "node") {
                    return bad(format!("{name}/{id}/{key}: it holds request and node"));
                }
                let request = entry.get("request").cloned();
                if request.is_none() && !matches!(kind, Kind::Conn) {
                    return bad(format!(
                        "{name}/{id}: a listener or socket holds the request that opened it"
                    ));
                }
                held.push((id, request, entry.get("node").cloned()));
            }
            // An export writes `next` as a non-negative i64: anything past
            // it would not round-trip, and could exhaust the ids at once.
            let next = match nexts.get(name) {
                Some(Value::Integer(n)) => u64::try_from(*n).ok(),
                Some(Value::Unsigned(n)) if i64::try_from(*n).is_ok() => Some(*n),
                _ => None,
            };
            let Some(next) = next.filter(|next| held.iter().all(|(id, ..)| id < next)) else {
                return bad(format!(
                    "next/{name}: an integer past every {name} id held, at most {}",
                    i64::MAX
                ));
            };
            parsed.push((kind, held, next));
        }
        if nexts.len() != kinds.len() {
            return bad("next: it holds listeners, conns and sockets".into());
        }
        let mut table = self.lock();
        if kinds
            .iter()
            .any(|kind| table.of(*kind).next > 0 || !table.of(*kind).slots.is_empty())
        {
            return Err(Error::conflict(
                "the view holds handles already: a network state is imported into a fresh one",
            ));
        }
        for (kind, held, next) in parsed {
            let ids = table.of(kind);
            for (id, request, node) in held {
                ids.prior(id, request);
                if let Some(Slot::Prior { node: at, .. }) = ids.slots.get_mut(&id) {
                    *at = node;
                }
            }
            ids.next = ids.next.max(next);
        }
        Ok(())
    }

    fn view(&self) -> View<N> {
        View {
            inner: Held::of(&self.inner, &crate::util::Pinned::default()),
            table: self.table.clone(),
            gate: self.gate.clone(),
        }
    }
}

impl<N: DetachedStore + Clone + Sync + 'static> View<N> {
    fn slot(&self, kind: Kind, guest: u64) -> Option<Slot> {
        self.lock().of(kind).slots.get(&guest).cloned()
    }

    /// A lens of the inner provider under the guest's ids, with every
    /// handle the live world does not hold (reset, lost) listed.
    async fn lens(&self, lens: Lens) -> Result<Ready, Error> {
        let at = Path::parse(lens.path()).expect("valid");
        let inner = lens.parse(self.inner.value(&at).await?);
        Ok(self.guest_lens(lens, &inner))
    }

    /// The inner provider's lens under the guest's ids, with the gone
    /// handles.
    fn guest_lens(&self, lens: Lens, inner: &Ready) -> Ready {
        let mut ready = lens.empty();
        let mut table = self.lock();
        for kind in lens.kinds() {
            let section = kind.section();
            let ids = table.of(*kind);
            let out = ready.get_mut(section).expect("the lens's sections");
            for (id, entry) in &inner[section] {
                // An entry no id is left for is not the guest's to see.
                if let Some(Ok(id)) = PathComponent::id_of(id).map(|id| ids.guest(id)) {
                    out.insert(id.to_string(), entry.clone());
                }
            }
            for (guest, slot) in &ids.slots {
                if let Some(entry) = match slot {
                    Slot::Gone(node) => gone_entry(*kind, node),
                    _ => None,
                } {
                    out.insert(guest.to_string(), entry);
                }
            }
        }
        ready
    }

    /// Answer at once when a listed gone handle is held (it is always
    /// ready — unless its interest silences it); otherwise park on the
    /// inner wait, and on the gone handles changing (an interest written, a
    /// close, a reconcile), and answer the guest's lens when it lists
    /// something.
    async fn wait(&self, lens: Lens) -> Result<Option<Value>, Error> {
        let at = Path::parse(&format!("{}/wait", lens.path())).expect("valid");
        let mut inner_serves = true;
        loop {
            let seen = self.lock().generation;
            let gone = self.guest_lens(lens, &lens.empty());
            if !ready_is_empty(&gone) {
                return Ok(Some(ready_value(self.lens(lens).await?)));
            }
            let changed = self.changed(seen);
            if !inner_serves {
                let held = {
                    let mut table = self.lock();
                    lens.kinds()
                        .iter()
                        .any(|kind| !table.of(*kind).slots.is_empty())
                };
                if !held {
                    return Ok(None);
                }
                changed.await?;
                continue;
            }
            let inner = self.inner.read(&at);
            let answer = match crate::util::first(async { inner.await.map(Some) }, async {
                changed.await.map(|_| None)
            })
            .await?
            {
                None => continue,
                Some(None) => {
                    inner_serves = false;
                    continue;
                }
                Some(Some(record)) => record.into_value(&NoCodec)?,
            };
            let ready = self.guest_lens(lens, &lens.parse(Some(answer)));
            if !ready_is_empty(&ready) {
                return Ok(Some(ready_value(ready)));
            }
            // Every inner entry maps, so only a malformed answer gets
            // here: never retry without letting other tasks run.
            crate::util::yield_now().await;
        }
    }

    async fn listing(&self, kind: Kind) -> Result<Value, Error> {
        let inner = self
            .inner
            .value(&Path::parse(kind.collection()).expect("valid"))
            .await?;
        let mut table = self.lock();
        let ids = table.of(kind);
        if let Some(Value::Map(inner)) = inner {
            for id in inner.keys().filter_map(|id| PathComponent::id_of(id)) {
                ids.guest(id)?;
            }
        }
        let held: Vec<u64> = ids
            .slots
            .iter()
            .filter(|(_, slot)| !matches!(slot, Slot::Prior { .. }))
            .map(|(id, _)| *id)
            .collect();
        Ok(kind.listing(held))
    }

    async fn read(self, path: Path) -> Result<Option<Value>, Error> {
        if let Some(refused) = unserved(&path) {
            return Err(refused);
        }
        if let Some((lens, rest)) = Lens::of(&path) {
            if Lens::is_wait(&rest) {
                return self.wait(lens).await;
            }
            return Ok(ready_value(self.lens(lens).await?).get(&rest).cloned());
        }
        let Some((kind, id, rest)) = handle_of(&path) else {
            return self.inner.value(&path).await;
        };
        let Some(guest) = id else {
            return self.listing(kind).await.map(Some);
        };
        let sub: Vec<&str> = rest.iter().collect();
        match self.slot(kind, guest) {
            Some(Slot::Live(inner)) => {
                let answer = self.inner.value(&kind.path(inner).join(&rest)).await?;
                if kind == Kind::Listener && sub == ["accept"] {
                    return match answer.as_ref().and_then(|link| Kind::Conn.id_of_link(link)) {
                        Some(conn) => Ok(Some(Kind::Conn.link(self.lock().conns.guest(conn)?))),
                        None => Ok(None),
                    };
                }
                Ok(answer)
            }
            Some(Slot::Gone(node)) => {
                let what = match kind {
                    Kind::Conn => "the connection was reset",
                    _ => "the handle was lost",
                };
                match (kind, sub.as_slice()) {
                    (_, ["ready", ..]) => Ok(Some(node)),
                    (Kind::Conn, ["rx", ..]) | (Kind::Listener, ["accept"]) => {
                        Err(Error::conflict(what))
                    }
                    (Kind::Socket, ["recv"]) => Err(Error::conflict(what)),
                    (Kind::Conn, ["tx", ..]) => {
                        Ok(action_read("tcp/conns/{id}/tx", &rest.slice(1, rest.len())))
                    }
                    (Kind::Conn, ["shutdown", ..]) => Ok(action_read(
                        "tcp/conns/{id}/shutdown",
                        &rest.slice(1, rest.len()),
                    )),
                    (Kind::Socket, ["send", ..]) => Ok(action_read(
                        "udp/sockets/{id}/send",
                        &rest.slice(1, rest.len()),
                    )),
                    _ => Ok(node.get(&rest).cloned()),
                }
            }
            Some(Slot::Prior { .. }) | None => Ok(None),
        }
    }

    async fn write(self, path: Path, value: Value) -> Result<Path, Error> {
        if let Some(refused) = unserved(&path) {
            return Err(refused);
        }
        let parts: Vec<&str> = path.iter().collect();
        let opens = match parts.as_slice() {
            ["tcp", "listen"] => Some(Kind::Listener),
            ["tcp", "connect"] => Some(Kind::Conn),
            ["udp", "bind"] => Some(Kind::Socket),
            _ => None,
        };
        if let Some(kind) = opens {
            // Nothing is opened that no id is left for.
            self.lock().of(kind).can_mint()?;
            let written = self.inner.write(&path, value.clone()).await?;
            return match kind.id_of_path(&written) {
                Some(inner) => {
                    let mut table = self.lock();
                    let ids = table.of(kind);
                    let guest = ids.guest(inner)?;
                    ids.requests.insert(guest, value);
                    Ok(kind.path(guest))
                }
                None => Ok(written),
            };
        }
        let Some((kind, Some(guest), rest)) = handle_of(&path) else {
            return self.inner.write(&path, value).await;
        };
        match self.slot(kind, guest) {
            Some(Slot::Live(inner)) => {
                let close = rest.is_empty() && value.is_null();
                self.inner
                    .write(&kind.path(inner).join(&rest), value)
                    .await?;
                if close {
                    self.lock().of(kind).release(guest);
                }
                Ok(path)
            }
            Some(Slot::Gone(_)) if rest.is_empty() && value.is_null() => {
                {
                    let mut table = self.lock();
                    table.of(kind).release(guest);
                    table.closed_gone = table.closed_gone.saturating_add(1);
                }
                touch(&self.table, &self.gate);
                Ok(path)
            }
            Some(Slot::Gone(_)) if rest.is_empty() => Err(Error::conflict(format!(
                "{path} is a live handle; write null to close it"
            ))),
            // A reset connection's interest is honored: `none` keeps it out
            // of the lens.
            Some(Slot::Gone(_)) if kind == Kind::Conn && sub_is(&rest, "interest") => {
                crate::cells::Interest::from_value(&value)?;
                if let Some(Slot::Gone(Value::Map(node))) =
                    self.lock().of(kind).slots.get_mut(&guest)
                {
                    node.insert("interest".into(), value);
                }
                touch(&self.table, &self.gate);
                Ok(path)
            }
            Some(Slot::Gone(_)) => Err(Error::conflict(match kind {
                Kind::Conn => "the connection was reset",
                _ => "the handle was lost",
            })),
            Some(Slot::Prior { .. }) | None if rest.is_empty() && value.is_null() => Ok(path),
            Some(Slot::Prior { .. }) | None => Err(Error::not_found(path)),
        }
    }
}

impl<N: crate::Release> crate::Release for Resume<N> {
    /// Release the inner view and forget every guest id (held, lost or
    /// reset); new ids still count up past them.
    fn release(&self) {
        self.inner.release();
        {
            let mut table = self.lock();
            for kind in [Kind::Listener, Kind::Conn, Kind::Socket] {
                let ids = table.of(kind);
                let gone = ids
                    .slots
                    .values()
                    .filter(|slot| matches!(slot, Slot::Gone(_)))
                    .count() as u64;
                ids.slots.clear();
                ids.guest_of.clear();
                ids.requests.clear();
                table.closed_gone = table.closed_gone.saturating_add(gone);
            }
        }
        touch(&self.table, &self.gate);
    }
}

/// The inner observation under the guest's ids — only handles the guest
/// has an id for (observing mints none) — and every handle the live world
/// does not hold, as it reads. Its closed count adds the gone handles
/// closed, which the live world never held.
fn observe_resume(inner: Observation, table: &Table) -> Observation {
    let mut retired = inner.retired;
    retired.closed = retired.closed.saturating_add(table.closed_gone);
    let mut out = Observation {
        retired,
        ..Observation::default()
    };
    for (kind, ids, items) in [
        (Kind::Listener, &table.listeners, &inner.listeners),
        (Kind::Conn, &table.conns, &inner.conns),
        (Kind::Socket, &table.sockets, &inner.sockets),
    ] {
        let section = out.of(kind);
        for (id, node) in items {
            if let Some(guest) = ids.guest_of.get(id) {
                section.insert(*guest, node.clone());
            }
        }
        for (guest, slot) in &ids.slots {
            if let Slot::Gone(node) = slot {
                section.insert(*guest, node.clone());
            }
        }
    }
    out
}

impl<N: Observe> Observe for Resume<N> {
    fn observe(&self) -> Observation {
        let inner = self.inner.observe();
        observe_resume(inner, &self.lock())
    }

    fn observe_weakly(&self) -> WeakObservation {
        let (inner, table) = (Arc::downgrade(&self.inner), Arc::downgrade(&self.table));
        let alive = Arc::downgrade(&self.table);
        WeakObservation::new(
            move || {
                let (inner, table) = (inner.upgrade()?, table.upgrade()?);
                let observed = inner.observe();
                let table = table.lock().unwrap_or_else(|e| e.into_inner());
                Some(observe_resume(observed, &table))
            },
            move || alive.strong_count() > 0,
        )
    }
}

impl<N: DetachedStore + Clone + Sync + 'static> DetachedReader for Resume<N> {
    fn read_detached(&mut self, from: &Path) -> DetachedFuture<Option<Record>> {
        let (view, path) = (self.view(), from.clone());
        Box::pin(async move { Ok(view.read(path).await?.map(Record::parsed)) })
    }
}

impl<N: DetachedStore + Clone + Sync + 'static> DetachedWriter for Resume<N> {
    fn write_detached(&mut self, to: &Path, data: Record) -> DetachedFuture<Path> {
        let (view, path) = (self.view(), to.clone());
        Box::pin(async move {
            let value = data.into_value(&NoCodec)?;
            view.write(path, value).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MemoryNetwork, Policy};

    fn p(text: &str) -> Path {
        Path::parse(text).unwrap()
    }

    async fn write<S: DetachedWriter>(s: &mut S, at: &str, v: Value) -> Result<Path, Error> {
        s.write_detached(&p(at), Record::parsed(v)).await
    }

    async fn read<S: DetachedReader>(s: &mut S, at: &str) -> Result<Option<Value>, Error> {
        read_value(s, &p(at)).await
    }

    fn port(n: i64) -> Value {
        map([("port", Value::from(n))])
    }

    fn to(target: &str) -> Value {
        map([("to", Value::from(target))])
    }

    /// The prefix a recorded run made: a listener on 80, a listener on a
    /// port the provider chose, a connect, an accept, a socket, and a
    /// connection it closed again.
    fn replay_prefix<N>(resume: &Resume<N>) {
        resume.observe_write(&p("tcp/listen"), &port(80), Some(&p("tcp/listeners/0")));
        resume.observe_write(&p("tcp/listen"), &port(0), Some(&p("tcp/listeners/1")));
        resume.observe_read(
            &p("tcp/listeners/1"),
            Some(&map([("local", Value::from("0.0.0.0:49200"))])),
        );
        resume.observe_write(
            &p("tcp/connect"),
            &to("127.0.0.1:80"),
            Some(&p("tcp/conns/0")),
        );
        resume.observe_read(&p("tcp/listeners/0/accept"), Some(&Kind::Conn.link(1)));
        resume.observe_read(
            &p("tcp/conns/1"),
            Some(&map([
                ("remote", Value::from("127.0.0.1:49152")),
                ("local", Value::from("127.0.0.1:80")),
            ])),
        );
        resume.observe_write(
            &p("tcp/connect"),
            &to("127.0.0.1:80"),
            Some(&p("tcp/conns/2")),
        );
        resume.observe_write(&p("tcp/conns/2"), &Value::Null, Some(&p("tcp/conns/2")));
        resume.observe_write(&p("udp/bind"), &port(53), Some(&p("udp/sockets/4")));
        // Failed writes and unrelated answers change nothing.
        resume.observe_write(&p("tcp/listen"), &port(81), None);
        resume.observe_write(
            &p("tcp/conns/0/tx"),
            &Value::from("x"),
            Some(&p("tcp/conns/0/tx")),
        );
        resume.observe_read(&p("tcp/conns/0/rx/10"), Some(&Value::Bytes(vec![1])));
        resume.observe_read(&p("resolve/web"), Some(&Value::Null));
        resume.observe_read(&p("tcp/listeners/0/accept"), None);
    }

    #[tokio::test]
    async fn handoff_rebinds_listeners_and_resets_connections() {
        let mut resume = Resume::new(MemoryNetwork::new());
        replay_prefix(&resume);
        resume.resume().await;

        // Listeners are live again, at their ports; the chosen port is kept.
        for (listener, local) in [("0", "0.0.0.0:80"), ("1", "0.0.0.0:49200")] {
            let node = read(&mut resume, &format!("tcp/listeners/{listener}"))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(node.get(&p("state")), Some(&Value::from("listening")));
            assert_eq!(node.get(&p("local")), Some(&Value::from(local)));
        }
        assert!(read(&mut resume, "udp/sockets/4/local")
            .await
            .unwrap()
            .is_some());

        // Connections read reset, with what the guest last saw of them.
        let conn = read(&mut resume, "tcp/conns/1").await.unwrap().unwrap();
        assert_eq!(conn.get(&p("state")), Some(&Value::from("reset")));
        assert_eq!(conn.get(&p("local")), Some(&Value::from("127.0.0.1:80")));
        let conn = read(&mut resume, "tcp/conns/0").await.unwrap().unwrap();
        assert_eq!(conn.get(&p("remote")), Some(&Value::from("127.0.0.1:80")));
        assert_eq!(conn.get(&p("readable")), Some(&Value::Integer(0)));
        assert_eq!(
            read(&mut resume, "tcp/conns/0/ready/read").await.unwrap(),
            Some(conn.clone())
        );
        assert!(matches!(
            read(&mut resume, "tcp/conns/0/rx/10").await,
            Err(Error::Conflict { .. })
        ));
        for (at, v) in [
            ("tcp/conns/0/tx", Value::from("x")),
            ("tcp/conns/0/shutdown", Value::Null),
            ("tcp/conns/0", Value::from(1i64)),
        ] {
            assert!(matches!(
                write(&mut resume, at, v).await,
                Err(Error::Conflict { .. })
            ));
        }
        assert!(read(&mut resume, "tcp/conns/0/tx").await.unwrap().is_some());
        assert!(read(&mut resume, "tcp/conns/0/shutdown")
            .await
            .unwrap()
            .is_some());
        // The closed connection stays closed.
        assert!(read(&mut resume, "tcp/conns/2").await.unwrap().is_none());
        // Reset connections are always ready: the lens lists them, and its
        // wait answers at once.
        let ready = read(&mut resume, "tcp/ready/wait").await.unwrap().unwrap();
        for conn in ["0", "1"] {
            assert_eq!(
                ready.get(&p(&format!("conns/{conn}/state"))),
                Some(&Value::from("reset")),
                "{ready:?}"
            );
        }
        assert_eq!(
            read(&mut resume, "tcp/ready/conns/0/readable")
                .await
                .unwrap(),
            Some(Value::Integer(0))
        );
        assert_eq!(
            read(&mut resume, "tcp/conns/0/interest").await.unwrap(),
            Some(Value::from("read"))
        );
        // ...and honor their interest: `none` keeps one out of the lens.
        write(&mut resume, "tcp/conns/0/interest", Value::from("none"))
            .await
            .unwrap();
        assert_eq!(
            read(&mut resume, "tcp/conns/0/interest").await.unwrap(),
            Some(Value::from("none"))
        );
        assert!(read(&mut resume, "tcp/ready/conns/0")
            .await
            .unwrap()
            .is_none());
        assert!(read(&mut resume, "tcp/ready/conns/1")
            .await
            .unwrap()
            .is_some());
        assert!(matches!(
            write(&mut resume, "tcp/conns/0/interest", Value::from("all")).await,
            Err(Error::InvalidArgument { .. })
        ));

        // New handles never reuse a held id.
        let fresh = write(&mut resume, "tcp/connect", to("127.0.0.1:80"))
            .await
            .unwrap();
        assert_eq!(fresh, p("tcp/conns/3"));
        read(&mut resume, "tcp/listeners/0/ready").await.unwrap();
        let accepted = read(&mut resume, "tcp/listeners/0/accept")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(Kind::Conn.id_of_link(&accepted), Some(4));
        let Some(Value::Map(conns)) = read(&mut resume, "tcp/conns").await.unwrap() else {
            panic!("a listing");
        };
        assert_eq!(
            conns.keys().cloned().collect::<Vec<_>>(),
            ["0", "1", "3", "4"]
        );

        // Releasing a reset connection forgets it, and the totals count
        // it closed (the live world never held it); unknown ids are no-ops.
        let gone_closed = |resume: &Resume<MemoryNetwork>| {
            resume.observe().retired.closed - resume.inner.observe().retired.closed
        };
        assert_eq!(gone_closed(&resume), 0);
        write(&mut resume, "tcp/conns/0", Value::Null)
            .await
            .unwrap();
        assert!(read(&mut resume, "tcp/conns/0").await.unwrap().is_none());
        assert_eq!(gone_closed(&resume), 1);
        write(&mut resume, "tcp/conns/99", Value::Null)
            .await
            .unwrap();
        assert!(matches!(
            write(&mut resume, "tcp/conns/99/tx", Value::from("x")).await,
            Err(Error::NotFound { .. })
        ));
        // A second resume has nothing left to do.
        resume.resume().await;
        assert!(read(&mut resume, "tcp/conns/1").await.unwrap().is_some());
        // A release counts the reset connection it forgets, too.
        crate::Release::release(&resume);
        assert_eq!(gone_closed(&resume), 2);
    }

    /// Isotope spec 16, *Restoring*: a view's export, imported into a view
    /// of another world, reconciles as a seek's handoff does — listeners
    /// re-bound at the ports the guest saw, connections reset, new ids past
    /// the held ones.
    #[tokio::test]
    async fn an_export_imports_and_reconciles_elsewhere() {
        let mut live = Resume::new(MemoryNetwork::new());
        write(&mut live, "tcp/listen", port(0)).await.unwrap();
        let local = read(&mut live, "tcp/listeners/0/local")
            .await
            .unwrap()
            .unwrap();
        let Value::String(target) = &local else {
            panic!("a local address: {local:?}")
        };
        write(&mut live, "tcp/connect", to(target)).await.unwrap();
        write(&mut live, "udp/bind", port(53)).await.unwrap();
        let state = live.export().await.unwrap();
        assert!(state.get(&p("listeners/0/request")).is_some(), "{state:?}");
        assert!(state.get(&p("conns/0/node")).is_some(), "{state:?}");

        let mut fork = Resume::new(MemoryNetwork::new());
        fork.import(&state).unwrap();
        // Held, not yet reconciled: nothing reads.
        assert!(read(&mut fork, "tcp/listeners/0").await.unwrap().is_none());
        fork.resume().await;
        assert_eq!(
            read(&mut fork, "tcp/listeners/0/local").await.unwrap(),
            Some(local)
        );
        assert_eq!(
            read(&mut fork, "tcp/conns/0/state").await.unwrap(),
            Some(Value::from("reset"))
        );
        assert_eq!(
            read(&mut fork, "udp/sockets/0/local").await.unwrap(),
            Some(Value::from("0.0.0.0:53"))
        );
        let next = write(&mut fork, "tcp/connect", to("127.0.0.1:9"))
            .await
            .unwrap();
        assert_eq!(next, p("tcp/conns/1"));
        // The fork exports what it holds now, requests included.
        let again = fork.export().await.unwrap();
        assert!(again.get(&p("listeners/0/request")).is_some(), "{again:?}");
        assert!(fork.import(&Value::Null).is_err());
    }

    /// An id released before the export is never minted again in the
    /// fork: `next` crosses, not only the ids still held.
    #[tokio::test]
    async fn a_released_id_is_not_reused_after_an_import() {
        let mut live = Resume::new(MemoryNetwork::new());
        write(&mut live, "tcp/listen", port(0)).await.unwrap();
        let Some(Value::String(target)) = read(&mut live, "tcp/listeners/0/local").await.unwrap()
        else {
            panic!("no local address")
        };
        for _ in 0..3 {
            write(&mut live, "tcp/connect", to(&target)).await.unwrap();
        }
        write(&mut live, "tcp/conns/2", Value::Null).await.unwrap();
        let state = live.export().await.unwrap();
        assert!(state.get(&p("conns/2")).is_none(), "{state:?}");
        let mut fork = Resume::new(MemoryNetwork::new());
        fork.import(&state).unwrap();
        fork.resume().await;
        let next = write(&mut fork, "tcp/connect", to("127.0.0.1:9"))
            .await
            .unwrap();
        assert_eq!(next, p("tcp/conns/3"));
    }

    /// A listener lost at a restore keeps the request that opened it: the
    /// fork's export holds it, imports, and the next restore re-binds.
    #[tokio::test]
    async fn a_lost_listener_exports_and_imports_again() {
        let mut live = Resume::new(MemoryNetwork::new());
        write(&mut live, "tcp/listen", port(80)).await.unwrap();
        let state = live.export().await.unwrap();
        // Nothing may listen here: the re-bind fails, the listener is lost.
        let refusing = Policy::new(MemoryNetwork::new())
            .publish_udp(53, "127.0.0.1:5353")
            .unwrap();
        let mut fork = Resume::new(refusing);
        fork.import(&state).unwrap();
        fork.resume().await;
        assert_eq!(
            read(&mut fork, "tcp/listeners/0/state").await.unwrap(),
            Some(Value::from("lost"))
        );
        let again = fork.export().await.unwrap();
        assert_eq!(
            again.get(&p("listeners/0/request")),
            state.get(&p("listeners/0/request")),
            "{again:?}"
        );
        let mut next = Resume::new(MemoryNetwork::new());
        next.import(&again).unwrap();
        next.resume().await;
        assert_eq!(
            read(&mut next, "tcp/listeners/0/state").await.unwrap(),
            Some(Value::from("listening"))
        );
        // Closed, a lost handle's request goes with it.
        write(&mut fork, "tcp/listeners/0", Value::Null)
            .await
            .unwrap();
        let closed = fork.export().await.unwrap();
        assert!(closed.get(&p("listeners/0")).is_none(), "{closed:?}");
    }

    /// Archive R2-S2: a crafted `next` cannot overflow the ids — one past
    /// what an export writes is refused — and an exhausted id space is
    /// `resource_limit`, never a panic or a wrap onto a held id.
    #[tokio::test]
    async fn handle_ids_never_overflow() {
        let live = Resume::new(MemoryNetwork::new());
        let good = live.export().await.unwrap();
        let next = |n: Value| {
            let mut state = good.clone();
            if let Value::Map(map) = &mut state {
                if let Some(Value::Map(next)) = map.get_mut("next") {
                    next.insert("conns".into(), n);
                }
            }
            state
        };
        for refused in [
            Value::Unsigned(u64::MAX),
            Value::Unsigned(i64::MAX as u64 + 1),
        ] {
            let fork = Resume::new(MemoryNetwork::new());
            assert!(
                matches!(
                    fork.import(&next(refused.clone())),
                    Err(Error::InvalidArgument { .. })
                ),
                "{refused:?}"
            );
        }
        // The largest an export writes: the next connection takes it.
        let mut fork = Resume::new(MemoryNetwork::new());
        fork.import(&next(Value::Integer(i64::MAX))).unwrap();
        fork.resume().await;
        write(&mut fork, "tcp/listen", port(0)).await.unwrap();
        let Some(Value::String(target)) = read(&mut fork, "tcp/listeners/0/local").await.unwrap()
        else {
            panic!("no local address")
        };
        let at = write(&mut fork, "tcp/connect", to(&target)).await.unwrap();
        assert_eq!(at.to_string(), format!("tcp/conns/{}", i64::MAX));
        // Exhausted: refused, nothing opened.
        fork.lock().conns.next = u64::MAX;
        assert!(matches!(
            write(&mut fork, "tcp/connect", to(&target)).await,
            Err(Error::ResourceLimit { .. })
        ));
        assert_eq!(fork.lock().conns.next, u64::MAX);
        // Nothing was opened inside that the guest could not be given.
        read(&mut fork, "tcp/conns").await.unwrap();
    }

    /// An import is strict and atomic, into a fresh view only.
    #[tokio::test]
    async fn an_import_is_strict_atomic_and_fresh() {
        let mut live = Resume::new(MemoryNetwork::new());
        write(&mut live, "tcp/listen", port(0)).await.unwrap();
        write(&mut live, "udp/bind", port(53)).await.unwrap();
        let good = live.export().await.unwrap();
        let with = |at: &str, to: Option<Value>| {
            let mut state = good.clone();
            let path = p(at);
            let parts: Vec<&str> = path.iter().collect();
            let mut node = &mut state;
            for part in &parts[..parts.len() - 1] {
                let Value::Map(map) = node else {
                    panic!("{at}")
                };
                node = map.get_mut(*part).unwrap();
            }
            let Value::Map(map) = node else {
                panic!("{at}")
            };
            match to {
                Some(to) => map.insert(parts[parts.len() - 1].to_string(), to),
                None => map.remove(parts[parts.len() - 1]),
            };
            state
        };
        let refused = [
            with("extra", Some(Value::Map(BTreeMap::new()))),
            with("conns", None),
            with("next", None),
            with("next/conns", Some(Value::from("x"))),
            with("next/listeners", Some(Value::Integer(0))),
            with("listeners/0/request", None),
            with("listeners/0/other", Some(Value::Null)),
            with("sockets/0/request", None),
            with("sockets/0", Some(Value::from(7))),
            // A bad id after a good collection: nothing is applied.
            with("sockets/01", Some(map([("request", Value::Null)]))),
        ];
        for state in refused {
            let fork = Resume::new(MemoryNetwork::new());
            assert!(
                matches!(fork.import(&state), Err(Error::InvalidArgument { .. })),
                "{state:?}"
            );
            // Atomic: the refused import left the view fresh.
            fork.import(&good).unwrap();
        }
        // A view that holds anything refuses an import.
        let fork = Resume::new(MemoryNetwork::new());
        fork.import(&good).unwrap();
        assert!(matches!(fork.import(&good), Err(Error::Conflict { .. })));
        assert!(matches!(live.import(&good), Err(Error::Conflict { .. })));
    }

    #[tokio::test]
    async fn a_listener_the_policy_refuses_is_lost() {
        // Only port 53 (UDP) may be bound now; nothing may listen.
        let live = Policy::new(MemoryNetwork::new())
            .publish_udp(53, "127.0.0.1:5353")
            .unwrap();
        let mut resume = Resume::new(live);
        replay_prefix(&resume);
        resume.resume().await;
        let node = read(&mut resume, "tcp/listeners/0").await.unwrap().unwrap();
        assert_eq!(
            node,
            map([
                ("state", Value::from("lost")),
                ("local", Value::from("0.0.0.0:80")),
                ("published", Value::Bool(false)),
                ("pending", Value::Integer(0)),
            ])
        );
        assert_eq!(
            read(&mut resume, "tcp/listeners/1/local").await.unwrap(),
            Some(Value::from("0.0.0.0:49200"))
        );
        assert_eq!(
            read(&mut resume, "tcp/listeners/0/ready").await.unwrap(),
            Some(node)
        );
        assert!(matches!(
            read(&mut resume, "tcp/listeners/0/accept").await,
            Err(Error::Conflict { .. })
        ));
        // A lost listener is listed as ready, so a watching guest learns.
        assert_eq!(
            read(&mut resume, "tcp/ready/listeners/0").await.unwrap(),
            Some(map([
                ("state", Value::from("lost")),
                ("pending", Value::Integer(0)),
            ]))
        );
        // The socket re-bound (published: the guest sees its own port), and
        // the listing holds the lost listeners.
        assert_eq!(
            read(&mut resume, "udp/sockets/4/local").await.unwrap(),
            Some(Value::from("0.0.0.0:53"))
        );
        let Some(Value::Map(listeners)) = read(&mut resume, "tcp/listeners").await.unwrap() else {
            panic!("a listing");
        };
        assert_eq!(listeners.len(), 2);
        write(&mut resume, "tcp/listeners/0", Value::Null)
            .await
            .unwrap();
        assert!(read(&mut resume, "tcp/listeners/0")
            .await
            .unwrap()
            .is_none());
    }

    /// A port the guest learned from a field read (not the whole node) is
    /// the one re-bound; a `ready` read's node counts too.
    #[tokio::test]
    async fn field_reads_teach_the_port_to_rebind() {
        let mut resume = Resume::new(MemoryNetwork::new());
        resume.observe_write(&p("tcp/listen"), &port(0), Some(&p("tcp/listeners/0")));
        resume.observe_read(
            &p("tcp/listeners/0/local"),
            Some(&Value::from("0.0.0.0:50000")),
        );
        resume.observe_write(&p("udp/bind"), &port(0), Some(&p("udp/sockets/0")));
        resume.observe_read(
            &p("udp/sockets/0/ready/write"),
            Some(&map([("local", Value::from("0.0.0.0:50001"))])),
        );
        resume.observe_write(
            &p("tcp/connect"),
            &to("10.0.0.1:1"),
            Some(&p("tcp/conns/0")),
        );
        resume.observe_read(&p("tcp/conns/0/local"), Some(&Value::from("10.0.0.2:4")));
        resume.observe_read(&p("tcp/conns/0/remote"), Some(&Value::from("10.0.0.1:1")));
        resume.resume().await;
        assert_eq!(
            read(&mut resume, "tcp/listeners/0/local").await.unwrap(),
            Some(Value::from("0.0.0.0:50000"))
        );
        assert_eq!(
            read(&mut resume, "udp/sockets/0/local").await.unwrap(),
            Some(Value::from("0.0.0.0:50001"))
        );
        assert_eq!(
            read(&mut resume, "tcp/conns/0/local").await.unwrap(),
            Some(Value::from("10.0.0.2:4"))
        );
    }

    /// Release closes the inner view's handles and forgets every guest id;
    /// new ids count on.
    #[tokio::test]
    async fn release_closes_everything_and_ids_count_on() {
        use crate::Release;
        let mut resume = Resume::new(crate::Union::new(
            crate::Switch::new().endpoint("web").unwrap(),
            Policy::new(MemoryNetwork::new()),
        ));
        replay_prefix(&resume);
        resume.resume().await;
        let listener = write(&mut resume, "tcp/listen", port(7)).await.unwrap();
        let parked = {
            let mut resume = resume.clone();
            let at = format!("{listener}/ready");
            tokio::spawn(async move { read(&mut resume, &at).await })
        };
        resume.release();
        // The parked read ends (its listener is closed) rather than
        // holding the view.
        // (Failed if it had parked; absent if it arrived after the release.)
        let ended = tokio::time::timeout(std::time::Duration::from_secs(5), parked)
            .await
            .expect("the parked ready read ended")
            .unwrap();
        assert!(!matches!(ended, Ok(Some(_))), "{ended:?}");
        for collection in ["tcp/listeners", "tcp/conns", "udp/sockets"] {
            assert_eq!(
                read(&mut resume, collection).await.unwrap(),
                Some(Value::map()),
                "{collection}"
            );
        }
        // The port is free again, and the next id is past every old one.
        let again = write(&mut resume, "tcp/listen", port(7)).await.unwrap();
        assert_eq!(again, p("tcp/listeners/3"));
    }

    /// A parked read holds the combinators' providers weakly: dropping
    /// every handle of the view ends it (the view's handles close, freeing
    /// the switch endpoint), where a strong clone would pin the view and
    /// park on forever.
    #[tokio::test]
    async fn a_parked_read_does_not_keep_the_view_alive() {
        let switch = crate::Switch::new();
        let mut view = Resume::new(crate::Union::new(
            switch.endpoint("web").unwrap(),
            Policy::new(MemoryNetwork::new()).allow_unpublished(true),
        ));
        let listener = write(&mut view, "tcp/listen", port(7)).await.unwrap();
        let socket = write(&mut view, "udp/bind", port(7)).await.unwrap();
        let parked: Vec<_> = [
            format!("{listener}/ready"),
            format!("{socket}/ready/read"),
            "tcp/ready/wait".to_string(),
            "udp/ready/wait".to_string(),
        ]
        .iter()
        .map(|at| tokio::spawn(view.clone().read_detached(&p(at))))
        .collect();
        tokio::task::yield_now().await;
        assert!(parked.iter().all(|read| !read.is_finished()));
        drop(view);
        for read in parked {
            let ended = tokio::time::timeout(std::time::Duration::from_secs(5), read)
                .await
                .expect("the parked read ended with its view")
                .unwrap();
            assert!(ended.is_err(), "{ended:?}");
        }
        assert!(switch.endpoints().is_empty(), "the endpoint was freed");
    }

    /// After a seek, reset connections the guest silenced (`interest:
    /// none`) do not make the wait answer an empty lens: it parks, and
    /// wakes when an interest changes again.
    #[tokio::test]
    async fn silenced_reset_connections_park_the_wait() {
        let mut resume = Resume::new(MemoryNetwork::new());
        replay_prefix(&resume);
        resume.resume().await;
        for conn in ["tcp/conns/0", "tcp/conns/1"] {
            write(
                &mut resume,
                &format!("{conn}/interest"),
                Value::from("none"),
            )
            .await
            .unwrap();
        }
        let parked = tokio::spawn(resume.clone().read_detached(&p("tcp/ready/wait")));
        tokio::task::yield_now().await;
        assert!(!parked.is_finished(), "nothing listed: it parks");
        write(&mut resume, "tcp/conns/0/interest", Value::from("read"))
            .await
            .unwrap();
        let ready = tokio::time::timeout(std::time::Duration::from_secs(5), parked)
            .await
            .expect("the interest change woke the wait")
            .unwrap()
            .unwrap()
            .unwrap()
            .into_value(&NoCodec)
            .unwrap();
        assert!(ready.get(&p("conns/0")).is_some(), "{ready:?}");
        assert!(ready.get(&p("conns/1")).is_none(), "{ready:?}");
    }

    /// Over a provider that serves no lens, the lens is empty and its wait
    /// absent.
    #[tokio::test]
    async fn lenses_over_a_provider_without_them() {
        let mut resume = Resume::new(crate::util::Absent);
        assert_eq!(read(&mut resume, "tcp/ready/wait").await.unwrap(), None);
        assert_eq!(
            read(&mut resume, "udp/ready/sockets").await.unwrap(),
            Some(Value::map())
        );
    }

    #[tokio::test]
    async fn lost_sockets_refuse_io() {
        // Someone else holds port 53 now: the re-bind conflicts.
        let mut live = MemoryNetwork::new();
        write(&mut live, "udp/bind", port(53)).await.unwrap();
        let mut resume = Resume::new(live);
        resume.observe_write(&p("udp/bind"), &port(53), Some(&p("udp/sockets/0")));
        resume.resume().await;
        assert_eq!(
            read(&mut resume, "udp/sockets/0/state").await.unwrap(),
            Some(Value::from("lost"))
        );
        // A socket has no `published` field, lost or not.
        assert!(matches!(
            read(&mut resume, "udp/sockets/0/published").await,
            Err(Error::InvalidArgument { .. })
        ));
        assert!(matches!(
            read(&mut resume, "udp/sockets/0/recv").await,
            Err(Error::Conflict { .. })
        ));
        assert!(read(&mut resume, "udp/sockets/0/send")
            .await
            .unwrap()
            .is_some());
        assert!(read(&mut resume, "udp/sockets/0/ready/read")
            .await
            .unwrap()
            .is_some());
        // Listed as the profile shapes a socket's entry: `{pending}`.
        assert_eq!(
            read(&mut resume, "udp/ready/sockets/0").await.unwrap(),
            Some(map([("pending", Value::Integer(0))]))
        );
        // A socket has no `interest` (nor `nothing`): outside the profile.
        assert!(matches!(
            write(&mut resume, "udp/sockets/0/interest", Value::from("none")).await,
            Err(Error::InvalidArgument { .. })
        ));
        assert!(matches!(
            read(&mut resume, "udp/sockets/0/nothing").await,
            Err(Error::InvalidArgument { .. })
        ));
        assert!(matches!(
            write(&mut resume, "udp/sockets/0/send", Value::Null).await,
            Err(Error::Conflict { .. })
        ));
        assert!(matches!(
            write(&mut resume, "udp/sockets/0/send", Value::Null).await,
            Err(Error::Conflict { .. })
        ));
        // Without any request, a gone node still has a well-formed shape.
        assert_eq!(
            gone_node(Kind::Socket, None, None).get(&p("local")),
            Some(&Value::from("0.0.0.0:0"))
        );
        assert!(rebind_request(Kind::Socket, &Value::Null, None).is_none());
    }

    #[tokio::test]
    async fn without_a_seek_ids_are_renumbered_and_everything_passes_through() {
        let mut resume = Resume::new(MemoryNetwork::new());
        assert!(read(&mut resume, "tcp").await.unwrap().is_some());
        let listener = write(&mut resume, "tcp/listen", port(7)).await.unwrap();
        assert_eq!(listener, p("tcp/listeners/0"));
        assert!(matches!(
            write(&mut resume, "interfaces", Value::Null).await,
            Err(Error::PermissionDenied { .. })
        ));
        write(&mut resume, "tcp/listeners/0", Value::Null)
            .await
            .unwrap();
        assert!(read(&mut resume, "tcp/listeners/0")
            .await
            .unwrap()
            .is_none());
        let mut inner = resume.inner().clone();
        assert_eq!(
            read(&mut inner, "tcp/listeners").await.unwrap(),
            Some(Value::map())
        );
    }
}
