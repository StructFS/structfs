//! The store every socket-owning provider shares: path routing, handle
//! tables with bounded budgets and canonical decimal ids, and the protocol
//! rules. A provider supplies only its transport, as a [`Backend`].

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use structfs_core_store::{DetachedFuture, Error, Path, PathComponent, Value};

use crate::cells::{Conn, Interest, Listener, Mark, ReadySet, Sink, Socket};
use crate::observe::{Counts, Observation};
use crate::schema::{
    action_read, bytes_of, check_option, handle_of, links_policy, policy_write, read_static,
    ready_is_empty, ready_value, resolved, unserved, BindRequest, ConnectRequest, Kind, Lens,
    ListenRequest, Ready, SendRequest,
};

/// Bounds on one provider view: handle budgets (exhausted: `ResourceLimit`)
/// and buffer sizes.
///
/// A serde value: every field is optional (the default fills the rest),
/// and an unknown one is refused.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Limits {
    /// Live listeners.
    pub listeners: usize,
    /// Live outbound connections, connecting or open (a
    /// [`Policy`](crate::Policy) counts the ones it holds while a lookup
    /// runs too).
    pub conns: usize,
    /// Live accepted (inbound) connections: a budget of their own, so
    /// peers outside cannot spend the guest's outbound one. Beyond it, an
    /// `accept` is `ResourceLimit` (the connection stays pending).
    pub accepted: usize,
    /// Outbound connections still connecting at once: a target that never
    /// answers a SYN pins at most this many host sockets.
    pub connecting: usize,
    /// Bytes of buffers a view may hold, every handle's worst case: a
    /// connection's two stream directions (`2 * stream_capacity`) and the
    /// kernel buffers it asked for (`rcvbuf + sndbuf`), a socket's
    /// datagram queue (`datagram_bytes`), a listener's backlog of pending
    /// connections (`backlog * 2 * stream_capacity`), and a
    /// [`Policy`](crate::Policy)'s own queue for each ephemeral socket
    /// (`datagram_bytes`). A handle that would pass it is refused
    /// `ResourceLimit` when it is created (an option that would, when
    /// set). Layers given one [`BufferBudget`] share it.
    pub buffer_bytes: usize,
    /// Closed connections with unsent bytes a host edge keeps flushing to
    /// their peers at once (each up to its close drain, holding its socket
    /// and buffer). Such a close beyond it is abortive: the unsent bytes
    /// are discarded and the peer sees a reset. A close with nothing
    /// unsent holds no place and is always graceful.
    pub draining: usize,
    /// Closed connections with `linger` set whose close a host edge runs
    /// on a blocking thread at once. A close beyond it drops its linger
    /// (the kernel still delivers in the background).
    pub lingering: usize,
    /// Live UDP sockets.
    pub sockets: usize,
    /// The largest backlog a listen may ask for (and the default).
    pub backlog: usize,
    /// Bytes buffered per connection direction (what `room` starts at).
    pub stream_capacity: usize,
    /// Datagrams queued per socket; beyond it, arrivals are dropped.
    pub datagram_queue: usize,
    /// Bytes of datagrams queued per socket; beyond it, arrivals are
    /// dropped.
    pub datagram_bytes: usize,
    /// Name lookups a view has pending at once, whatever started them —
    /// a `resolve/{name}` read, its `ready`, a connect, a datagram to a
    /// name — on a host edge, and the connects a [`Policy`](crate::Policy)
    /// holds while their lookups run (exhausted: `ResourceLimit`).
    pub lookups: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            listeners: 64,
            conns: 1024,
            accepted: 1024,
            connecting: 64,
            buffer_bytes: 256 << 20,
            draining: 64,
            lingering: 16,
            sockets: 64,
            backlog: 128,
            stream_capacity: 64 * 1024,
            datagram_queue: 256,
            datagram_bytes: 1024 * 1024,
            lookups: 64,
        }
    }
}

impl Limits {
    /// Set [`listeners`](Self::listeners).
    #[must_use]
    pub fn with_listeners(mut self, n: usize) -> Self {
        self.listeners = n;
        self
    }
    /// Set [`conns`](Self::conns).
    #[must_use]
    pub fn with_conns(mut self, n: usize) -> Self {
        self.conns = n;
        self
    }
    /// Set [`accepted`](Self::accepted).
    #[must_use]
    pub fn with_accepted(mut self, n: usize) -> Self {
        self.accepted = n;
        self
    }
    /// Set [`connecting`](Self::connecting).
    #[must_use]
    pub fn with_connecting(mut self, n: usize) -> Self {
        self.connecting = n;
        self
    }
    /// Set [`buffer_bytes`](Self::buffer_bytes).
    #[must_use]
    pub fn with_buffer_bytes(mut self, n: usize) -> Self {
        self.buffer_bytes = n;
        self
    }
    /// Set [`draining`](Self::draining).
    #[must_use]
    pub fn with_draining(mut self, n: usize) -> Self {
        self.draining = n;
        self
    }
    /// Set [`lingering`](Self::lingering).
    #[must_use]
    pub fn with_lingering(mut self, n: usize) -> Self {
        self.lingering = n;
        self
    }
    /// Set [`sockets`](Self::sockets).
    #[must_use]
    pub fn with_sockets(mut self, n: usize) -> Self {
        self.sockets = n;
        self
    }
    /// Set [`backlog`](Self::backlog) (at least 1).
    #[must_use]
    pub fn with_backlog(mut self, n: usize) -> Self {
        self.backlog = n.max(1);
        self
    }
    /// Set [`stream_capacity`](Self::stream_capacity) (at least 1).
    #[must_use]
    pub fn with_stream_capacity(mut self, n: usize) -> Self {
        self.stream_capacity = n.max(1);
        self
    }
    /// Set [`datagram_queue`](Self::datagram_queue) (at least 1).
    #[must_use]
    pub fn with_datagram_queue(mut self, n: usize) -> Self {
        self.datagram_queue = n.max(1);
        self
    }
    /// Set [`datagram_bytes`](Self::datagram_bytes) (at least 1).
    #[must_use]
    pub fn with_datagram_bytes(mut self, n: usize) -> Self {
        self.datagram_bytes = n.max(1);
        self
    }
    /// Set [`lookups`](Self::lookups).
    #[must_use]
    pub fn with_lookups(mut self, n: usize) -> Self {
        self.lookups = n;
        self
    }
}

/// A budget of buffer bytes ([`Limits::buffer_bytes`]) that several
/// layers of one guest's view share — its switch endpoint, its edge, its
/// policy's own queues — so the guest's buffers are bounded once, not per
/// layer. Each layer charges a handle's worst case when the handle is
/// created and refunds it when the handle closes. A provider given none
/// keeps its own of `Limits::buffer_bytes`.
///
/// Clones share the budget.
#[derive(Clone)]
pub struct BufferBudget(Arc<BudgetInner>);

struct BudgetInner {
    capacity: usize,
    used: Mutex<usize>,
}

impl std::fmt::Debug for BufferBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BufferBudget")
            .field("capacity", &self.0.capacity)
            .field("used", &self.used())
            .finish()
    }
}

impl BufferBudget {
    /// A budget of `bytes`.
    pub fn new(bytes: usize) -> Self {
        Self(Arc::new(BudgetInner {
            capacity: bytes,
            used: Mutex::new(0),
        }))
    }

    /// The bytes it holds in all.
    pub fn capacity(&self) -> usize {
        self.0.capacity
    }

    /// The bytes charged now.
    pub fn used(&self) -> usize {
        *self.0.used.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn exhausted(&self) -> Error {
        Error::resource_limit(format!(
            "buffer budget of {} bytes exhausted",
            self.0.capacity
        ))
    }

    /// Charge `bytes`, refunded when the charge drops; `ResourceLimit`
    /// when they would pass the budget.
    pub(crate) fn charge(&self, bytes: usize) -> Result<Charge, Error> {
        let mut used = self.0.used.lock().unwrap_or_else(|e| e.into_inner());
        if used.saturating_add(bytes) > self.0.capacity {
            return Err(self.exhausted());
        }
        *used += bytes;
        Ok(Charge {
            budget: self.clone(),
            bytes,
        })
    }
}

/// Bytes charged to a [`BufferBudget`]; refunded on drop.
pub(crate) struct Charge {
    budget: BufferBudget,
    bytes: usize,
}

impl Charge {
    /// Charge `bytes` in place of what it holds (refused, and unchanged,
    /// beyond the budget).
    pub(crate) fn resize(&mut self, bytes: usize) -> Result<(), Error> {
        let mut used = self.budget.0.used.lock().unwrap_or_else(|e| e.into_inner());
        let others = used.saturating_sub(self.bytes);
        if bytes > self.bytes && others.saturating_add(bytes) > self.budget.0.capacity {
            return Err(self.budget.exhausted());
        }
        *used = others + bytes;
        self.bytes = bytes;
        Ok(())
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        let mut used = self.budget.0.used.lock().unwrap_or_else(|e| e.into_inner());
        *used = used.saturating_sub(self.bytes);
    }
}

/// Release everything a provider view holds: close every listener,
/// connection and socket (graceful, as a null write would), so host ports
/// are freed and parked `ready` reads fail — whoever still holds the view
/// or a parked read on it. The view stays usable for new handles.
///
/// An embedder calls it when the guest that owned the view stops (`fw`
/// does, for each block's network view). Combinators pass it through.
pub trait Release {
    /// Close every handle of this view.
    fn release(&self);
}

/// A provider's transport.
pub(crate) trait Backend: Send + Sync + 'static {
    /// The `interfaces` node.
    fn interfaces(&self) -> Value;
    /// The statically known names (`resolve`).
    fn names(&self) -> BTreeMap<String, Vec<String>>;
    /// Resolve one name without parking: `None` when unknown, or while a
    /// lookup is pending (a backend that looks names up starts one; its
    /// lookup budget spent, `ResourceLimit`).
    fn resolve(&self, name: &str) -> Result<Option<Vec<String>>, Error>;
    /// Park until a lookup of `name` is done, starting one if none is
    /// pending; the addresses it found when the backend says (`None`: ask
    /// [`resolve`](Self::resolve)). Backends that know every name at once
    /// never park.
    fn resolve_ready(&self, _name: &str) -> DetachedFuture<Option<Vec<String>>> {
        Box::pin(async { Ok(None) })
    }
    /// The link names the view's `policy` lists (a switch endpoint's
    /// links); a backend imposes nothing else.
    fn links(&self) -> Vec<String> {
        Vec::new()
    }
    /// Open a listener with the given (clamped) backlog.
    fn listen(
        &self,
        request: &ListenRequest,
        backlog: usize,
        limits: &Limits,
    ) -> Result<Arc<Listener>, Error>;
    /// Start a connect; the backend drives `conn` to open or failed, and
    /// abandons it (dropping any host socket) once `conn` is closed. An
    /// error refuses the connect (no handle is opened).
    fn connect(
        &self,
        request: &ConnectRequest,
        conn: Arc<Conn>,
        limits: &Limits,
    ) -> Result<(), Error>;
    /// Bind a datagram socket.
    fn bind(&self, request: &BindRequest, limits: &Limits) -> Result<Arc<Socket>, Error>;
}

struct Table<T> {
    items: BTreeMap<u64, Arc<T>>,
    next: u64,
}

impl<T> Default for Table<T> {
    fn default() -> Self {
        Self {
            items: BTreeMap::new(),
            next: 0,
        }
    }
}

impl<T> Table<T> {
    fn room(&self, limit: usize, what: &str) -> Result<(), Error> {
        if self.items.len() >= limit {
            return Err(Error::resource_limit(format!(
                "{what} budget of {limit} exhausted"
            )));
        }
        Ok(())
    }

    fn insert(&mut self, item: Arc<T>) -> u64 {
        let id = self.next;
        self.next += 1;
        self.items.insert(id, item);
        id
    }
}

#[derive(Default)]
struct Tables {
    listeners: Table<Listener>,
    conns: Table<Conn>,
    sockets: Table<Socket>,
    /// What each live handle holds of the buffer budget.
    charges: BTreeMap<(Kind, u64), Charge>,
}

/// One provider view: a backend plus its handle tables.
pub(crate) struct Engine {
    backend: Box<dyn Backend>,
    limits: Limits,
    budget: BufferBudget,
    tables: Mutex<Tables>,
    /// Marked by every handle of the view on any change: the aggregate
    /// lenses examine its candidates, and `{tcp,udp}/ready/wait` parks on
    /// its gate.
    ready: Arc<ReadySet>,
    /// Counts releases, so a parked aggregate wait fails on one.
    releases: AtomicU64,
    /// What the view's closed handles moved, for the host's observer (a
    /// retired handle's later moves land here too).
    retired: Sink,
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.release();
    }
}

fn read_only(path: &Path) -> Error {
    Error::permission_denied(format!("{path} is not writable"))
}

impl Engine {
    pub fn new(backend: impl Backend, limits: Limits) -> Arc<Self> {
        let budget = BufferBudget::new(limits.buffer_bytes);
        Self::with_budget(backend, limits, budget)
    }

    /// A view charging its buffers to `budget` (shared with other layers).
    pub fn with_budget(backend: impl Backend, limits: Limits, budget: BufferBudget) -> Arc<Self> {
        Arc::new(Self {
            backend: Box::new(backend),
            limits,
            budget,
            tables: Mutex::new(Tables::default()),
            ready: Arc::default(),
            releases: AtomicU64::new(0),
            retired: Sink::default(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Tables> {
        self.tables.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Count a closed listener (it moves no bytes).
    fn retire_listener(&self) {
        let mut retired = self.retired.lock().unwrap_or_else(|e| e.into_inner());
        *retired = retired.plus(Counts {
            closed: 1,
            ..Counts::default()
        });
    }

    /// The view's handles as the host observes them (see
    /// [`Observe`](crate::Observe)): reads state, changes nothing.
    pub fn observe(&self) -> Observation {
        let tables = self.lock();
        let mut observation = Observation {
            retired: *self.retired.lock().unwrap_or_else(|e| e.into_inner()),
            ..Observation::default()
        };
        observation.listeners = tables
            .listeners
            .items
            .iter()
            .map(|(id, listener)| (*id, listener.observed()))
            .collect();
        observation.conns = tables
            .conns
            .items
            .iter()
            .map(|(id, conn)| (*id, conn.observed()))
            .collect();
        observation.sockets = tables
            .sockets
            .items
            .iter()
            .map(|(id, socket)| (*id, socket.observed()))
            .collect();
        observation
    }

    /// Close every handle of this view (see [`Release`]). Ids keep
    /// counting: a later handle never reuses a released one's.
    pub fn release(&self) {
        let (listeners, conns, sockets) = {
            let mut tables = self.lock();
            let taken = (
                std::mem::take(&mut tables.listeners.items),
                std::mem::take(&mut tables.conns.items),
                std::mem::take(&mut tables.sockets.items),
            );
            // Counted with the tables held, before anything closes: an
            // observer sees each handle or its count, never neither.
            taken.0.values().for_each(|_| self.retire_listener());
            taken.1.values().for_each(|c| c.retire(&self.retired));
            taken.2.values().for_each(|s| s.retire(&self.retired));
            tables.charges.clear();
            taken
        };
        listeners.values().for_each(|l| l.close());
        conns.values().for_each(|c| c.close());
        sockets.values().for_each(|s| s.close());
        self.ready.clear();
        self.releases.fetch_add(1, Ordering::SeqCst);
        self.ready.gate.notify();
    }

    /// How many handles the ready set holds as candidates.
    #[cfg(test)]
    pub fn candidates(&self) -> usize {
        self.ready.candidates().len()
    }

    /// Examine the lens's candidates: drop those with nothing to do (they
    /// return when they next change) and gone ones; the entries of the rest
    /// when `build`, or as soon as one is found when not. Proportional to
    /// what changed, not to the handles held.
    fn scan(&self, lens: Lens, build: bool) -> (bool, Ready) {
        let tables = self.lock();
        let mut candidates = self.ready.candidates();
        let mut ready = lens.empty();
        let mut any = false;
        let mut stale = Vec::new();
        for &(kind, id) in candidates.iter() {
            if !lens.kinds().contains(&kind) {
                continue;
            }
            let (entry, met) = match kind {
                Kind::Conn => match tables.conns.items.get(&id) {
                    Some(conn) if build => {
                        let entry = conn.entry();
                        let met = entry.is_some();
                        (entry, met)
                    }
                    Some(conn) => (None, conn.is_ready()),
                    None => (None, false),
                },
                Kind::Listener => match tables.listeners.items.get(&id) {
                    Some(listener) if build => {
                        let entry = listener.entry();
                        let met = entry.is_some();
                        (entry, met)
                    }
                    Some(listener) => (None, listener.pending() > 0),
                    None => (None, false),
                },
                Kind::Socket => match tables.sockets.items.get(&id) {
                    Some(socket) if build => {
                        let entry = socket.entry();
                        let met = entry.is_some();
                        (entry, met)
                    }
                    Some(socket) => (None, socket.pending() > 0),
                    None => (None, false),
                },
            };
            if !met {
                stale.push((kind, id));
                continue;
            }
            any = true;
            match entry {
                Some(entry) => {
                    if let Some(section) = ready.get_mut(kind.section()) {
                        section.insert(id.to_string(), entry);
                    }
                }
                None => break,
            }
        }
        for gone in stale {
            candidates.remove(&gone);
        }
        (any, ready)
    }

    /// The aggregate lens: every handle of the lens's kinds with something
    /// to do (see [`Conn::entry`], [`Listener::entry`], [`Socket::entry`]).
    fn lens(&self, lens: Lens) -> Ready {
        self.scan(lens, true).1
    }

    /// Whether the lens would list anything, without building it: the
    /// check a parked wait re-runs on every change.
    fn any_ready(&self, lens: Lens) -> bool {
        self.scan(lens, false).0
    }

    /// Start observing a handle just entered in the tables: its mark is
    /// told at once, so a change it saw before (a peer that connected or
    /// sent between its registration and now) is examined too.
    fn mark(&self, kind: Kind, id: u64) -> Arc<Mark> {
        Mark::new(&self.ready, kind, id)
    }

    /// Park until the lens lists something, without holding the engine;
    /// answer it. A release, or the view dropped, fails the park.
    async fn wait(self: Arc<Self>, lens: Lens) -> Result<Option<Value>, Error> {
        let (set, releases) = (self.ready.clone(), self.releases.load(Ordering::SeqCst));
        let engine = Arc::downgrade(&self);
        drop(self);
        set.gate
            .wait_until(|| {
                let Some(engine) = engine.upgrade() else {
                    return Some(Err(Error::cancelled("the network view was dropped")));
                };
                if engine.releases.load(Ordering::SeqCst) != releases {
                    return Some(Err(Error::cancelled("the network view was released")));
                }
                if !engine.any_ready(lens) {
                    return None;
                }
                let ready = engine.lens(lens);
                (!ready_is_empty(&ready)).then(|| Ok(Some(ready_value(ready))))
            })
            .await
    }

    fn listener(&self, id: u64) -> Option<Arc<Listener>> {
        self.lock().listeners.items.get(&id).cloned()
    }

    fn conn(&self, id: u64) -> Option<Arc<Conn>> {
        self.lock().conns.items.get(&id).cloned()
    }

    fn socket(&self, id: u64) -> Option<Arc<Socket>> {
        self.lock().sockets.items.get(&id).cloned()
    }

    fn listing(&self, kind: Kind) -> Value {
        let tables = self.lock();
        match kind {
            Kind::Listener => kind.listing(tables.listeners.items.keys().copied()),
            Kind::Conn => kind.listing(tables.conns.items.keys().copied()),
            Kind::Socket => kind.listing(tables.sockets.items.keys().copied()),
        }
    }

    /// What a connection with `options` holds at worst: its two stream
    /// directions and the kernel buffers it asks for.
    fn conn_cost(&self, options: &BTreeMap<String, Value>) -> usize {
        let kernel = |key: &str| match options.get(key) {
            Some(Value::Integer(n)) => usize::try_from(*n).unwrap_or(usize::MAX),
            _ => 0,
        };
        self.limits
            .stream_capacity
            .saturating_mul(2)
            .saturating_add(kernel("rcvbuf"))
            .saturating_add(kernel("sndbuf"))
    }

    /// Charge connection `id` `cost` in place of what it holds.
    fn resize_conn(&self, id: u64, cost: usize) -> Result<(), Error> {
        match self.lock().charges.get_mut(&(Kind::Conn, id)) {
            Some(charge) => charge.resize(cost),
            None => Ok(()),
        }
    }

    /// A listener's backlog of pending connections, at worst.
    fn backlog_cost(&self, backlog: usize) -> usize {
        backlog
            .max(1)
            .saturating_mul(self.limits.stream_capacity.saturating_mul(2))
    }

    fn accept(&self, listener: &Listener) -> Result<Option<Value>, Error> {
        let mut tables = self.lock();
        if listener.pending() == 0 {
            return Ok(None);
        }
        let inbound = tables.conns.items.values().filter(|c| c.inbound()).count();
        if inbound >= self.limits.accepted {
            return Err(Error::resource_limit(format!(
                "accepted connection budget of {} exhausted",
                self.limits.accepted
            )));
        }
        let charge = self
            .budget
            .charge(self.conn_cost(&crate::schema::default_options()))?;
        let Some(incoming) = listener.take() else {
            return Ok(None);
        };
        let conn = Conn::accepted(incoming);
        let id = tables.conns.insert(conn.clone());
        tables.charges.insert((Kind::Conn, id), charge);
        conn.observe(self.mark(Kind::Conn, id));
        Ok(Some(Kind::Conn.link(id)))
    }

    /// Serve a read. Parks only beneath `ready`, and then without holding
    /// the engine: a dropped provider closes its handles, failing the park.
    pub async fn read(self: Arc<Self>, path: Path) -> Result<Option<Value>, Error> {
        if let Some(refused) = unserved(&path) {
            return Err(refused);
        }
        if let Some(value) = read_static(&path) {
            return Ok(value);
        }
        let parts: Vec<&str> = path.iter().collect();
        let rest = |n: usize| path.slice(n, path.len());
        match parts.as_slice() {
            ["interfaces", ..] => return Ok(self.backend.interfaces().get(&rest(1)).cloned()),
            ["policy", ..] => return Ok(links_policy(self.backend.links()).get(&rest(1)).cloned()),
            ["resolve"] => {
                return Ok(Some(Value::Map(
                    self.backend
                        .names()
                        .into_iter()
                        .map(|(name, addrs)| (name, resolved(&addrs)))
                        .collect(),
                )))
            }
            ["resolve", name, "ready"] => {
                let Some(name) = PathComponent::key_of(name) else {
                    return Ok(None);
                };
                // Parks without the engine; answers the lookup's outcome:
                // the node, or `{addrs: []}` for a name that is unknown.
                let done = self.backend.resolve_ready(&name);
                let engine = Arc::downgrade(&self);
                drop(self);
                let addrs = match done.await? {
                    Some(addrs) => addrs,
                    None => match engine.upgrade() {
                        Some(engine) => engine.backend.resolve(&name)?.unwrap_or_default(),
                        None => Vec::new(),
                    },
                };
                return Ok(Some(resolved(&addrs)));
            }
            ["resolve", name, ..] => {
                let Some(name) = PathComponent::key_of(name) else {
                    return Ok(None);
                };
                return Ok(self
                    .backend
                    .resolve(&name)?
                    .and_then(|addrs| resolved(&addrs).get(&rest(2)).cloned()));
            }
            _ => {}
        }
        if let Some((lens, rest)) = Lens::of(&path) {
            if Lens::is_wait(&rest) {
                return self.wait(lens).await;
            }
            return Ok(ready_value(self.lens(lens)).get(&rest).cloned());
        }
        let Some((kind, id, rest)) = handle_of(&path) else {
            return Ok(None);
        };
        let Some(id) = id else {
            return Ok(Some(self.listing(kind)));
        };
        let sub: Vec<&str> = rest.iter().collect();
        match kind {
            Kind::Listener => {
                let Some(listener) = self.listener(id) else {
                    return Ok(None);
                };
                match sub.as_slice() {
                    ["accept"] => self.accept(&listener),
                    ["ready"] => {
                        drop(self);
                        listener.ready().await?;
                        Ok(Some(listener.node()))
                    }
                    _ => Ok(listener.node().get(&rest).cloned()),
                }
            }
            Kind::Conn => {
                let Some(conn) = self.conn(id) else {
                    return Ok(None);
                };
                match sub.as_slice() {
                    ["rx", max] => {
                        let max = PathComponent::id_of(max)
                            .map(|max| usize::try_from(max).unwrap_or(usize::MAX))
                            .ok_or_else(|| {
                                Error::invalid_argument(format!("invalid read size '{max}'"))
                            })?;
                        Ok(conn.rx(max)?.map(Value::Bytes))
                    }
                    ["tx", ..] => Ok(action_read("tcp/conns/{id}/tx", &rest.slice(1, rest.len()))),
                    ["shutdown", ..] => Ok(action_read(
                        "tcp/conns/{id}/shutdown",
                        &rest.slice(1, rest.len()),
                    )),
                    ["ready", interest @ ("read" | "write" | "both")] => {
                        drop(self);
                        let read = *interest != "write";
                        let write = *interest != "read";
                        conn.ready(read, write).await.map(Some)
                    }
                    _ => Ok(conn.node().get(&rest).cloned()),
                }
            }
            Kind::Socket => {
                let Some(socket) = self.socket(id) else {
                    return Ok(None);
                };
                match sub.as_slice() {
                    ["recv"] => Ok(socket.recv().map(|datagram| {
                        crate::schema::map([
                            ("from", Value::from(datagram.from)),
                            ("bytes", Value::Bytes(datagram.bytes)),
                        ])
                    })),
                    ["send", ..] => Ok(action_read(
                        "udp/sockets/{id}/send",
                        &rest.slice(1, rest.len()),
                    )),
                    ["ready", "read"] => {
                        drop(self);
                        socket.ready_read().await?;
                        Ok(Some(socket.node()))
                    }
                    ["ready", "write"] => {
                        drop(self);
                        socket.ready_write().await?;
                        Ok(Some(socket.node()))
                    }
                    _ => Ok(socket.node().get(&rest).cloned()),
                }
            }
        }
    }

    /// Serve a write.
    pub async fn write(self: Arc<Self>, path: Path, value: Value) -> Result<Path, Error> {
        if let Some(refused) = unserved(&path).or_else(|| policy_write(&path)) {
            return Err(refused);
        }
        let parts: Vec<&str> = path.iter().collect();
        match parts.as_slice() {
            ["tcp", "listen"] => {
                let request = ListenRequest::from_value(&value)?;
                let backlog = request
                    .backlog
                    .unwrap_or(self.limits.backlog)
                    .min(self.limits.backlog);
                let mut tables = self.lock();
                tables.listeners.room(self.limits.listeners, "listener")?;
                let charge = self.budget.charge(self.backlog_cost(backlog))?;
                let listener = self.backend.listen(&request, backlog, &self.limits)?;
                // Registered (reachable) by the backend already: observed
                // now, its mark examines whatever arrived meanwhile.
                let id = tables.listeners.insert(listener.clone());
                tables.charges.insert((Kind::Listener, id), charge);
                listener.observe(self.mark(Kind::Listener, id));
                return Ok(Kind::Listener.path(id));
            }
            ["tcp", "connect"] => {
                let request = ConnectRequest::from_value(&value)?;
                let conn = Conn::connecting(request.to.to_string(), request.options.clone());
                let id = {
                    let mut tables = self.lock();
                    let (mut outbound, mut connecting) = (0, 0);
                    for held in tables.conns.items.values().filter(|c| !c.inbound()) {
                        outbound += 1;
                        connecting += usize::from(held.is_connecting());
                    }
                    if outbound >= self.limits.conns {
                        return Err(Error::resource_limit(format!(
                            "connection budget of {} exhausted",
                            self.limits.conns
                        )));
                    }
                    if connecting >= self.limits.connecting {
                        return Err(Error::resource_limit(format!(
                            "{} connections are connecting already",
                            self.limits.connecting
                        )));
                    }
                    let charge = self.budget.charge(self.conn_cost(&request.options))?;
                    let id = tables.conns.insert(conn.clone());
                    tables.charges.insert((Kind::Conn, id), charge);
                    id
                };
                conn.observe(self.mark(Kind::Conn, id));
                if let Err(e) = self.backend.connect(&request, conn.clone(), &self.limits) {
                    let mut tables = self.lock();
                    tables.conns.items.remove(&id);
                    tables.charges.remove(&(Kind::Conn, id));
                    drop(tables);
                    conn.close();
                    return Err(e);
                }
                return Ok(Kind::Conn.path(id));
            }
            ["udp", "bind"] => {
                let request = BindRequest::from_value(&value)?;
                let mut tables = self.lock();
                tables.sockets.room(self.limits.sockets, "socket")?;
                let charge = self.budget.charge(self.limits.datagram_bytes)?;
                let socket = self.backend.bind(&request, &self.limits)?;
                let id = tables.sockets.insert(socket.clone());
                tables.charges.insert((Kind::Socket, id), charge);
                socket.observe(self.mark(Kind::Socket, id));
                return Ok(Kind::Socket.path(id));
            }
            _ => {}
        }
        // Served (`unserved` passed) and not an action: read-only.
        let Some((kind, Some(id), rest)) = handle_of(&path) else {
            return Err(read_only(&path));
        };
        if rest.is_empty() {
            return self.write_handle(kind, id, path, value);
        }
        let sub: Vec<&str> = rest.iter().collect();
        match kind {
            Kind::Conn => {
                let conn = self
                    .conn(id)
                    .ok_or_else(|| Error::not_found(path.clone()))?;
                match sub.as_slice() {
                    ["tx"] => conn.tx(&bytes_of(value, "tx")?)?,
                    ["shutdown"] => {
                        if !value.is_null() {
                            return Err(Error::invalid_argument("shutdown expects null"));
                        }
                        conn.shutdown()?
                    }
                    ["options", key] => {
                        let key = PathComponent::key_of(key).unwrap_or_default();
                        let value = check_option(&key, &value)?;
                        if matches!(key.as_ref(), "rcvbuf" | "sndbuf") {
                            // Kernel buffers asked for are charged too.
                            let before = conn.options();
                            let mut after = before.clone();
                            after.insert(key.to_string(), value.clone());
                            self.resize_conn(id, self.conn_cost(&after))?;
                            if let Err(e) = conn.set_option(&key, value) {
                                let _ = self.resize_conn(id, self.conn_cost(&before));
                                return Err(e);
                            }
                        } else {
                            conn.set_option(&key, value)?
                        }
                    }
                    ["interest"] => conn.set_interest(Interest::from_value(&value)?),
                    _ => return Err(self.refuse(&path)),
                }
            }
            Kind::Socket => {
                let socket = self
                    .socket(id)
                    .ok_or_else(|| Error::not_found(path.clone()))?;
                let ["send"] = sub.as_slice() else {
                    return Err(self.refuse(&path));
                };
                let request = SendRequest::from_value(value)?;
                drop(self);
                let len = request.bytes.len();
                socket.sender.send(request.to, request.bytes).await?;
                socket.sent(len);
            }
            Kind::Listener => {
                self.listener(id)
                    .ok_or_else(|| Error::not_found(path.clone()))?;
                return Err(self.refuse(&path));
            }
        }
        Ok(path)
    }

    /// A write beneath a live handle that is not one of its actions: the
    /// path is served (`unserved` passed), so it is read-only.
    fn refuse(&self, path: &Path) -> Error {
        read_only(path)
    }

    /// A write to a handle itself: Null closes (unknown: a no-op), anything
    /// else is a `Conflict` (handles are not overwritten) or `NotFound`.
    fn write_handle(&self, kind: Kind, id: u64, path: Path, value: Value) -> Result<Path, Error> {
        let mut tables = self.lock();
        if value.is_null() {
            tables.charges.remove(&(kind, id));
            match kind {
                // Counted with the tables held, before the close: an
                // observer sees the handle or its count, never neither.
                Kind::Listener => {
                    if let Some(l) = tables.listeners.items.remove(&id) {
                        self.retire_listener();
                        drop(tables);
                        l.close();
                    }
                }
                Kind::Conn => {
                    if let Some(c) = tables.conns.items.remove(&id) {
                        c.retire(&self.retired);
                        drop(tables);
                        c.close();
                    }
                }
                Kind::Socket => {
                    if let Some(s) = tables.sockets.items.remove(&id) {
                        s.retire(&self.retired);
                        drop(tables);
                        s.close();
                    }
                }
            }
            return Ok(path);
        }
        let live = match kind {
            Kind::Listener => tables.listeners.items.contains_key(&id),
            Kind::Conn => tables.conns.items.contains_key(&id),
            Kind::Socket => tables.sockets.items.contains_key(&id),
        };
        if live {
            Err(Error::conflict(format!(
                "{path} is a live handle; write null to close it"
            )))
        } else {
            Err(Error::not_found(path))
        }
    }
}

/// Implement the detached store traits for a provider wrapping an
/// `engine: Arc<Engine>`.
macro_rules! engine_store {
    ($ty:ty) => {
        impl $crate::engine::Release for $ty {
            fn release(&self) {
                self.engine.release();
            }
        }
        impl $crate::observe::Observe for $ty {
            fn observe(&self) -> $crate::observe::Observation {
                self.engine.observe()
            }
            fn observe_weakly(&self) -> $crate::observe::WeakObservation {
                let engine = ::std::sync::Arc::downgrade(&self.engine);
                let alive = engine.clone();
                $crate::observe::WeakObservation::new(
                    move || engine.upgrade().map(|engine| engine.observe()),
                    move || alive.strong_count() > 0,
                )
            }
        }
        impl ::structfs_core_store::DetachedReader for $ty {
            fn read_detached(
                &mut self,
                from: &::structfs_core_store::Path,
            ) -> ::structfs_core_store::DetachedFuture<Option<::structfs_core_store::Record>> {
                let engine = self.engine.clone();
                let path = from.clone();
                Box::pin(async move {
                    Ok(engine
                        .read(path)
                        .await?
                        .map(::structfs_core_store::Record::parsed))
                })
            }
        }
        impl ::structfs_core_store::DetachedWriter for $ty {
            fn write_detached(
                &mut self,
                to: &::structfs_core_store::Path,
                data: ::structfs_core_store::Record,
            ) -> ::structfs_core_store::DetachedFuture<::structfs_core_store::Path> {
                let engine = self.engine.clone();
                let path = to.clone();
                Box::pin(async move {
                    let value = data.into_value(&::structfs_core_store::NoCodec)?;
                    engine.write(path, value).await
                })
            }
        }
    };
}
pub(crate) use engine_store;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_build_and_clamp() {
        let limits = Limits::default()
            .with_listeners(1)
            .with_conns(2)
            .with_sockets(3)
            .with_backlog(0)
            .with_stream_capacity(0)
            .with_datagram_queue(0);
        assert_eq!(
            (
                limits.listeners,
                limits.conns,
                limits.sockets,
                limits.backlog,
                limits.stream_capacity,
                limits.datagram_queue
            ),
            (1, 2, 3, 1, 1, 1)
        );
    }

    /// A parked aggregate wait fails when the view is released (as parked
    /// `ready` reads do) or dropped, rather than parking on forever; the
    /// view stays usable after a release.
    #[tokio::test]
    async fn release_and_drop_fail_a_parked_aggregate_wait() {
        use crate::{MemoryNetwork, Release};
        use structfs_core_store::{DetachedReader, DetachedWriter, Record};

        let mut net = MemoryNetwork::new();
        // The started read holds no handle of the view.
        let wait = |net: &MemoryNetwork, lens: &str| {
            let at = Path::parse(&format!("{lens}/wait")).unwrap();
            tokio::spawn(net.clone().read_detached(&at))
        };
        let parked = [wait(&net, "tcp/ready"), wait(&net, "udp/ready")];
        tokio::task::yield_now().await;
        assert!(parked.iter().all(|p| !p.is_finished()), "nothing is ready");
        net.release();
        for parked in parked {
            let ended = tokio::time::timeout(std::time::Duration::from_secs(5), parked)
                .await
                .expect("the release ended the wait")
                .unwrap();
            assert!(matches!(ended, Err(Error::Cancelled { .. })), "{ended:?}");
        }
        // Still usable: a socket with a datagram is ready at once.
        let socket = net
            .write_detached(
                &Path::parse("udp/bind").unwrap(),
                Record::parsed(crate::schema::map([("port", Value::from(9i64))])),
            )
            .await
            .unwrap();
        net.write_detached(
            &Path::parse(&format!("{socket}/send")).unwrap(),
            Record::parsed(crate::schema::map([
                ("to", Value::from("127.0.0.1:9")),
                ("bytes", Value::from("x")),
            ])),
        )
        .await
        .unwrap();
        assert!(net
            .read_detached(&Path::parse("udp/ready/wait").unwrap())
            .await
            .unwrap()
            .is_some());

        // Dropping every handle of the view ends a parked wait too.
        let quiet = MemoryNetwork::new();
        let parked = wait(&quiet, "tcp/ready");
        tokio::task::yield_now().await;
        drop(quiet);
        let ended = tokio::time::timeout(std::time::Duration::from_secs(5), parked)
            .await
            .expect("the drop ended the wait")
            .unwrap();
        assert!(matches!(ended, Err(Error::Cancelled { .. })), "{ended:?}");
    }

    /// A backend whose handles are reachable before the engine observes
    /// them: a peer connects (or sends) between registration and the
    /// engine's observing, as an edge's accept or receive task can.
    struct Eager;

    impl Backend for Eager {
        fn interfaces(&self) -> Value {
            Value::map()
        }
        fn names(&self) -> BTreeMap<String, Vec<String>> {
            BTreeMap::new()
        }
        fn resolve(&self, _: &str) -> Result<Option<Vec<String>>, Error> {
            Ok(None)
        }
        fn listen(
            &self,
            _: &ListenRequest,
            backlog: usize,
            _: &Limits,
        ) -> Result<Arc<Listener>, Error> {
            let listener = Arc::new(Listener::new("eager:1".into(), false, backlog));
            // The peer's end goes; the pending accept stays.
            let (stream, _peer) = structfs_service::handles::DuplexStream::pair(4).unwrap();
            let _ = listener.offer(crate::cells::Incoming {
                stream,
                local: "eager:1".into(),
                remote: "peer:2".into(),
                control: None,
            });
            Ok(listener)
        }
        fn connect(&self, _: &ConnectRequest, conn: Arc<Conn>, _: &Limits) -> Result<(), Error> {
            conn.fail(crate::cells::Reason::Refused);
            Ok(())
        }
        fn bind(&self, _: &BindRequest, limits: &Limits) -> Result<Arc<Socket>, Error> {
            struct Mute;
            impl crate::cells::Sender for Mute {
                fn send(&self, _: crate::schema::Endpoint, _: Vec<u8>) -> DetachedFuture<()> {
                    Box::pin(async { Ok(()) })
                }
                fn writable(&self) -> DetachedFuture<()> {
                    Box::pin(async { Ok(()) })
                }
            }
            let socket = Arc::new(Socket::new(
                "eager:1".into(),
                limits.datagram_queue,
                limits.datagram_bytes,
                Arc::new(Mute),
            ));
            socket.deliver(crate::cells::Datagram {
                from: "peer:2".into(),
                bytes: b"early".to_vec(),
            });
            Ok(socket)
        }
    }

    struct EagerNet {
        engine: Arc<Engine>,
    }
    engine_store!(EagerNet);

    /// What arrives before the engine observes a new handle still wakes a
    /// parked aggregate wait: the handle is marked when it is observed.
    #[tokio::test]
    async fn an_arrival_before_observing_wakes_a_parked_wait() {
        use structfs_core_store::{DetachedReader, DetachedWriter, Record};
        let mut net = EagerNet {
            engine: Engine::new(Eager, Limits::default()),
        };
        for (lens, open, section) in [
            ("tcp/ready/wait", "tcp/listen", "listeners"),
            ("udp/ready/wait", "udp/bind", "sockets"),
        ] {
            let parked = tokio::spawn(net.read_detached(&Path::parse(lens).unwrap()));
            tokio::task::yield_now().await;
            assert!(!parked.is_finished(), "{lens} parks with nothing open");
            let handle = net
                .write_detached(
                    &Path::parse(open).unwrap(),
                    Record::parsed(crate::schema::map([("port", Value::from(1i64))])),
                )
                .await
                .unwrap();
            let ready = tokio::time::timeout(std::time::Duration::from_secs(5), parked)
                .await
                .expect("the early arrival woke the wait")
                .unwrap()
                .unwrap()
                .unwrap();
            let entry = ready
                .as_value()
                .unwrap()
                .get(&Path::parse(&format!("{section}/{}", &handle[2])).unwrap())
                .cloned();
            assert!(entry.is_some(), "{lens}: {ready:?}");
        }
        // A connect failing before it is observed is listed too.
        let conn = net
            .write_detached(
                &Path::parse("tcp/connect").unwrap(),
                Record::parsed(crate::schema::map([("to", Value::from("peer:2"))])),
            )
            .await
            .unwrap();
        let state = net
            .read_detached(&Path::parse(&format!("tcp/ready/conns/{}/state", &conn[2])).unwrap())
            .await
            .unwrap();
        assert_eq!(
            state.and_then(|r| r.as_value().cloned()),
            Some(Value::from("failed"))
        );
        assert!(net
            .read_detached(&Path::parse("interfaces").unwrap())
            .await
            .is_ok());
    }

    /// Accepted connections have a budget of their own: peers outside
    /// fill it, never the guest's outbound one.
    #[tokio::test]
    async fn inbound_and_outbound_connections_are_budgeted_apart() {
        use crate::schema::map;
        use crate::Switch;
        use structfs_core_store::{DetachedReader, DetachedWriter, Record};
        let w = |p: &str| Path::parse(p).unwrap();
        let switch = Switch::with_limits(Limits::default().with_conns(1).with_accepted(1));
        let mut server = switch.endpoint("server").unwrap();
        let mut client = switch.endpoint("client").unwrap();
        for net in [&mut server, &mut client] {
            net.write_detached(
                &w("tcp/listen"),
                Record::parsed(map([("port", Value::from(80i64))])),
            )
            .await
            .unwrap();
        }
        // Two peers' connections wait; the server accepts one.
        let mut peers = (0..2)
            .map(|i| switch.endpoint(&format!("peer{i}")).unwrap())
            .collect::<Vec<_>>();
        for peer in &mut peers {
            peer.write_detached(
                &w("tcp/connect"),
                Record::parsed(map([("to", Value::from("server:80"))])),
            )
            .await
            .unwrap();
        }
        let accept = w("tcp/listeners/0/accept");
        assert!(server.read_detached(&accept).await.unwrap().is_some());
        assert!(matches!(
            server.read_detached(&accept).await,
            Err(Error::ResourceLimit { .. })
        ));
        // The outbound budget is untouched by what peers did.
        server
            .write_detached(
                &w("tcp/connect"),
                Record::parsed(map([("to", Value::from("client:80"))])),
            )
            .await
            .unwrap();
        assert!(matches!(
            server
                .write_detached(
                    &w("tcp/connect"),
                    Record::parsed(map([("to", Value::from("client:80"))])),
                )
                .await,
            Err(Error::ResourceLimit { .. })
        ));
    }

    /// Every handle's buffers count against the view's buffer budget when
    /// it is created: a listener's backlog, a connection's two
    /// directions, a socket's queue.
    #[tokio::test]
    async fn handles_are_refused_beyond_the_buffer_budget() {
        use crate::schema::map;
        use crate::MemoryNetwork;
        use structfs_core_store::{DetachedWriter, Record};
        let w = |p: &str| Path::parse(p).unwrap();
        let limits = Limits::default()
            .with_stream_capacity(1024)
            .with_backlog(2)
            .with_datagram_bytes(4096)
            .with_buffer_bytes(4096 + 2048 + 512 + 4096);
        let mut net = MemoryNetwork::with_limits(limits);
        let port = |n: i64| Record::parsed(map([("port", Value::from(n))]));
        let connect = |rcvbuf: i64| {
            Record::parsed(map([
                ("to", Value::from("localhost:1")),
                (
                    "options",
                    map([
                        ("rcvbuf", Value::Integer(rcvbuf)),
                        ("sndbuf", Value::Integer(256)),
                    ]),
                ),
            ]))
        };
        // A listener of backlog 2: 2 * 2 * 1024.
        net.write_detached(&w("tcp/listen"), port(1)).await.unwrap();
        // A connection: 2 * 1024, and the kernel buffers it asks for.
        let conn = net
            .write_detached(&w("tcp/connect"), connect(256))
            .await
            .unwrap();
        net.write_detached(&w("udp/bind"), port(2)).await.unwrap();
        // Asking for more kernel buffer than the budget has is refused.
        assert!(matches!(
            net.write_detached(
                &w(&format!("{conn}/options/rcvbuf")),
                Record::parsed(Value::Integer(4096)),
            )
            .await,
            Err(Error::ResourceLimit { .. })
        ));
        net.write_detached(
            &w(&format!("{conn}/options/rcvbuf")),
            Record::parsed(Value::Integer(128)),
        )
        .await
        .unwrap();
        for refused in [
            net.write_detached(&w("udp/bind"), port(3)).await,
            net.write_detached(&w("tcp/listen"), port(4)).await,
            net.write_detached(&w("tcp/connect"), connect(1)).await,
        ] {
            assert!(
                matches!(refused, Err(Error::ResourceLimit { .. })),
                "{refused:?}"
            );
        }
        // Closing a handle makes room.
        net.write_detached(&w("udp/sockets/0"), Record::parsed(Value::Null))
            .await
            .unwrap();
        net.write_detached(&w("udp/bind"), port(3)).await.unwrap();
    }

    /// Layers given one budget share it: what the switch endpoint holds
    /// leaves the policy less, and a close refunds both.
    #[tokio::test]
    async fn layers_share_one_buffer_budget() {
        use crate::schema::map;
        use crate::{MemoryNetwork, Policy, Switch};
        use structfs_core_store::{DetachedWriter, Record};
        let w = |p: &str| Path::parse(p).unwrap();
        let limits = Limits::default().with_datagram_bytes(1024);
        let budget = BufferBudget::new(2048);
        let switch = Switch::with_limits(limits.clone());
        let mut endpoint = switch.budgeted_endpoint("", "web", budget.clone()).unwrap();
        let mut policy = Policy::new(MemoryNetwork::new())
            .limits(limits)
            .buffer_budget(budget.clone());
        let bind = || Record::parsed(map([("port", Value::from(0i64))]));
        endpoint
            .write_detached(&w("udp/bind"), bind())
            .await
            .unwrap();
        policy.write_detached(&w("udp/bind"), bind()).await.unwrap();
        assert_eq!(budget.used(), 2048);
        for refused in [
            endpoint.write_detached(&w("udp/bind"), bind()).await,
            policy.write_detached(&w("udp/bind"), bind()).await,
        ] {
            assert!(
                matches!(refused, Err(Error::ResourceLimit { .. })),
                "{refused:?}"
            );
        }
        endpoint
            .write_detached(&w("udp/sockets/0"), Record::parsed(Value::Null))
            .await
            .unwrap();
        policy.write_detached(&w("udp/bind"), bind()).await.unwrap();
        assert_eq!(budget.capacity(), 2048);
    }

    #[tokio::test]
    async fn handle_writes_refuse_what_is_not_theirs() {
        use crate::schema::map;
        use crate::MemoryNetwork;
        use structfs_core_store::{DetachedReader, DetachedWriter, Record};

        let mut net = MemoryNetwork::new();
        let write = |p: &str, v: Value| {
            let mut net = net.clone();
            let p = Path::parse(p).unwrap();
            async move { net.write_detached(&p, Record::parsed(v)).await }
        };
        let kind = |r: Result<Path, Error>| match r {
            Err(Error::PermissionDenied { .. }) => "denied",
            Err(Error::NotFound { .. }) => "missing",
            Err(Error::Conflict { .. }) => "conflict",
            Err(Error::InvalidArgument { .. }) => "outside",
            Ok(_) => "ok",
            Err(_) => "other",
        };
        let port = |n: i64| map([("port", Value::from(n))]);
        let listener = write("tcp/listen", port(1)).await.unwrap();
        let socket = write("udp/bind", port(1)).await.unwrap();
        let conn = write("tcp/connect", map([("to", Value::from("localhost:1"))]))
            .await
            .unwrap();
        for (path, expected) in [
            (format!("{listener}/accept"), "denied"),
            (format!("{socket}/recv"), "denied"),
            (format!("{conn}/rx/4"), "denied"),
            (format!("{conn}/nope"), "outside"),
            (format!("{socket}/nope"), "outside"),
            (format!("{conn}/state"), "denied"),
            ("tcp/listeners/9/accept".into(), "missing"),
            ("udp/sockets/9/send".into(), "missing"),
            ("tcp/conns".into(), "denied"),
            ("tcp/listeners/9".into(), "missing"),
            ("udp/sockets/9".into(), "missing"),
        ] {
            assert_eq!(
                kind(write(&path, Value::from(1i64)).await),
                expected,
                "{path}"
            );
        }
        for live in [&listener, &socket] {
            assert_eq!(
                kind(write(&live.to_string(), Value::from(1i64)).await),
                "conflict"
            );
        }
        assert_eq!(
            net.read_detached(&Path::parse(&format!("{conn}/shutdown/accepts")).unwrap())
                .await
                .unwrap()
                .and_then(|r| r.as_value().cloned()),
            Some(Value::from("null"))
        );
        // Beneath a lens, what it does not list is absent.
        for absent in ["tcp/ready/conns/nope", "udp/ready/sockets/9"] {
            let read = net
                .read_detached(&Path::parse(absent).unwrap())
                .await
                .unwrap();
            assert!(read.is_none(), "{absent}");
        }
        // Beneath a parking path nothing is served: refused, never absent
        // (which a waiting guest would read as "nothing ready" forever).
        for refused in [
            "tcp/ready/wait/x",
            "tcp/ready/wait/100",
            "tcp/ready/nope",
            "nope",
            "tcp/nope",
        ] {
            assert!(
                matches!(
                    net.read_detached(&Path::parse(refused).unwrap()).await,
                    Err(Error::InvalidArgument { .. })
                ),
                "{refused}"
            );
        }
        // Unknown handles read as absent beneath their collections.
        for absent in [
            "tcp/listeners/9/ready",
            "tcp/conns/9/ready/read",
            "udp/sockets/9/recv",
        ] {
            let read = net
                .read_detached(&Path::parse(absent).unwrap())
                .await
                .unwrap();
            assert!(read.is_none(), "{absent}");
        }
    }
}
