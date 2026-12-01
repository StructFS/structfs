//! Handle state shared between a provider's store and its transport: the
//! listener backlog, the connection state machine over a [`DuplexStream`],
//! and the datagram queue. Locks are held only for the duration of a check;
//! every park goes through a [`Gate`], never with a lock held.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};

use structfs_core_store::{DetachedFuture, Error, Value};
use structfs_service::handles::{CancelToken, DuplexStream, Gate, StreamObserver, StreamReadiness};

use crate::observe::Counts;
use crate::schema::{count, map, Endpoint, Kind};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// A view's readiness bookkeeping, for the aggregate lenses: the handles
/// that changed since they were last found to have nothing to do (the
/// candidates), and the gate a parked `*/ready/wait` re-checks on. A lens
/// examines only the candidates, so its cost follows what changed, not
/// how many handles the view holds.
#[derive(Default)]
pub(crate) struct ReadySet {
    pub gate: Gate,
    candidates: Mutex<BTreeSet<(Kind, u64)>>,
}

impl ReadySet {
    /// Handle `id` of `kind` changed: a candidate until examined.
    pub fn mark(&self, kind: Kind, id: u64) {
        lock(&self.candidates).insert((kind, id));
        self.gate.notify();
    }

    /// The candidates, to examine (and prune) under the lock: a change
    /// arriving meanwhile waits and re-marks after.
    pub fn candidates(&self) -> MutexGuard<'_, BTreeSet<(Kind, u64)>> {
        lock(&self.candidates)
    }

    /// Handle `id` of `kind` is closed: no longer a candidate.
    pub fn forget(&self, kind: Kind, id: u64) {
        lock(&self.candidates).remove(&(kind, id));
    }

    /// Every handle is closed (a release).
    pub fn clear(&self) {
        lock(&self.candidates).clear();
    }
}

/// What a handle (and its stream) tells of every change: its own entry in
/// its view's [`ReadySet`]. Held by the handle; the set weakly. Retired
/// when the handle closes, so what a closed handle's stream still does
/// (a peer's last writes, a parked read ending) marks nothing.
pub(crate) struct Mark {
    set: Weak<ReadySet>,
    kind: Kind,
    id: u64,
    retired: std::sync::atomic::AtomicBool,
}

impl Mark {
    pub fn new(set: &Arc<ReadySet>, kind: Kind, id: u64) -> Arc<Self> {
        Arc::new(Self {
            set: Arc::downgrade(set),
            kind,
            id,
            retired: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// The handle closed: mark nothing more, and leave the candidates.
    fn retire(&self) {
        self.retired
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(set) = self.set.upgrade() {
            set.forget(self.kind, self.id);
        }
    }
}

impl StreamObserver for Mark {
    fn changed(&self) {
        if self.retired.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        if let Some(set) = self.set.upgrade() {
            set.mark(self.kind, self.id);
        }
    }
}

/// A handle's [`Mark`], once its view observes it.
#[derive(Default)]
struct Observer(OnceLock<Arc<Mark>>);

impl Observer {
    /// Set the mark (once) and tell it: whatever changed before it was
    /// set is examined too.
    fn set(&self, mark: Arc<Mark>) {
        let _ = self.0.set(mark);
        self.notify();
    }

    fn mark(&self) -> Option<&Arc<Mark>> {
        self.0.get()
    }

    /// The handle closed (see [`Mark::retire`]).
    fn retire(&self) {
        if let Some(mark) = self.0.get() {
            mark.retire();
        }
    }

    fn notify(&self) {
        if let Some(mark) = self.0.get() {
            mark.changed();
        }
    }
}

/// What the aggregate lens reports a connection for (its `interest`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Interest {
    None,
    Read,
    Write,
    Both,
}

impl Interest {
    /// Parse an `interest` write: `read`, `write`, `both` or `none`.
    pub fn from_value(value: &Value) -> Result<Self, Error> {
        match value {
            Value::String(s) if s == "read" => Ok(Self::Read),
            Value::String(s) if s == "write" => Ok(Self::Write),
            Value::String(s) if s == "both" => Ok(Self::Both),
            Value::String(s) if s == "none" => Ok(Self::None),
            _ => Err(Error::invalid_argument(format!(
                "interest is read, write, both or none, not {value:?}"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Read => "read",
            Self::Write => "write",
            Self::Both => "both",
        }
    }

    fn read(self) -> bool {
        matches!(self, Self::Read | Self::Both)
    }

    fn write(self) -> bool {
        matches!(self, Self::Write | Self::Both)
    }
}

/// A hook run once when a handle closes (unbinding a port, stopping a task).
pub(crate) type Closer = Box<dyn FnOnce() + Send>;

/// Transport controls behind one connection (host socket options). Dropping
/// it releases the transport's side of the connection.
pub(crate) trait Control: Send + Sync {
    /// Apply a validated option.
    fn set_option(&self, key: &str, value: &Value) -> Result<(), Error>;
}

/// Where a view's closed handles' counts go: its totals.
pub(crate) type Sink = Arc<Mutex<Counts>>;

/// A handle's byte and datagram counters, for the host's
/// [`Observer`](crate::Observer): what the guest moved through it, bumped
/// where the data moves; never read by the guest's paths. Once the handle
/// is retired (closed and counted into its view's totals), what still
/// moves through it — an operation in flight when it closed — goes to the
/// totals directly, under the same lock, so the totals never lose a byte
/// nor count one twice. Counts saturate.
#[derive(Default)]
pub(crate) struct Traffic(Mutex<TrafficState>);

#[derive(Default)]
struct TrafficState {
    moved: Counts,
    sink: Option<Sink>,
}

impl Traffic {
    fn bump(&self, f: impl FnOnce(&mut Counts)) {
        let mut state = lock(&self.0);
        match &state.sink {
            Some(sink) => f(&mut lock(sink)),
            None => f(&mut state.moved),
        }
    }

    pub(crate) fn received(&self, bytes: usize) {
        self.bump(|c| c.rx_bytes = c.rx_bytes.saturating_add(bytes as u64));
    }

    pub(crate) fn sent(&self, bytes: usize) {
        self.bump(|c| c.tx_bytes = c.tx_bytes.saturating_add(bytes as u64));
    }

    fn datagram_in(&self, bytes: usize) {
        self.bump(|c| {
            c.rx_bytes = c.rx_bytes.saturating_add(bytes as u64);
            c.rx_datagrams = c.rx_datagrams.saturating_add(1);
        });
    }

    fn datagram_out(&self, bytes: usize) {
        self.bump(|c| {
            c.tx_bytes = c.tx_bytes.saturating_add(bytes as u64);
            c.tx_datagrams = c.tx_datagrams.saturating_add(1);
        });
    }

    /// Count the handle into `sink` (closed, with what it moved), once;
    /// from now on its moves go there.
    pub(crate) fn retire(&self, sink: &Sink) {
        let mut state = lock(&self.0);
        if state.sink.is_some() {
            return;
        }
        {
            let mut totals = lock(sink);
            *totals = totals.plus(Counts {
                closed: 1,
                ..state.moved
            });
        }
        state.sink = Some(sink.clone());
    }

    /// Insert the counters into an observed node; the datagram counts only
    /// for a socket.
    fn record(&self, node: &mut BTreeMap<String, Value>, datagrams: bool) {
        let moved = lock(&self.0).moved;
        node.insert("rx_bytes".into(), Value::Unsigned(moved.rx_bytes));
        node.insert("tx_bytes".into(), Value::Unsigned(moved.tx_bytes));
        if datagrams {
            node.insert("rx_datagrams".into(), Value::Unsigned(moved.rx_datagrams));
            node.insert("tx_datagrams".into(), Value::Unsigned(moved.tx_datagrams));
        }
    }
}

/// A node as the host observes it: the node, its address fields copied
/// under `host` (what a policy above leaves alone when it rewrites the
/// guest's view), and the counters.
fn observed(node: Value, traffic: Option<(&Traffic, bool)>) -> Value {
    let Value::Map(mut node) = node else {
        return node;
    };
    let host: BTreeMap<String, Value> = ["local", "remote"]
        .iter()
        .filter_map(|key| node.get(*key).map(|v| (key.to_string(), v.clone())))
        .collect();
    node.insert("host".into(), Value::Map(host));
    if let Some((traffic, datagrams)) = traffic {
        traffic.record(&mut node, datagrams);
    }
    Value::Map(node)
}

// ── Listeners ───────────────────────────────────────────────────────

/// A connection a listener holds for `accept`.
pub(crate) struct Incoming {
    pub stream: DuplexStream,
    pub local: String,
    pub remote: String,
    pub control: Option<Arc<dyn Control>>,
}

struct Backlog {
    pending: VecDeque<Incoming>,
    closed: bool,
}

/// A listening port: its address and its backlog of accepted connections.
pub(crate) struct Listener {
    pub local: String,
    pub published: bool,
    backlog: usize,
    queue: Mutex<Backlog>,
    gate: Gate,
    observer: Observer,
    cancel: CancelToken,
    closer: Mutex<Option<Closer>>,
    /// Connections accepted, for the host's observer.
    accepted: AtomicU64,
}

impl Listener {
    pub fn new(local: String, published: bool, backlog: usize) -> Self {
        Self {
            local,
            published,
            backlog: backlog.max(1),
            queue: Mutex::new(Backlog {
                pending: VecDeque::new(),
                closed: false,
            }),
            gate: Gate::new(),
            observer: Observer::default(),
            cancel: CancelToken::new(),
            closer: Mutex::new(None),
            accepted: AtomicU64::new(0),
        }
    }

    /// The node as the host observes it: with `host` and `accepted`.
    pub fn observed(&self) -> Value {
        let mut node = observed(self.node(), None);
        if let Value::Map(fields) = &mut node {
            fields.insert(
                "accepted".into(),
                Value::Unsigned(self.accepted.load(Ordering::Relaxed)),
            );
        }
        node
    }

    /// Run `closer` when the listener closes.
    pub fn on_close(&self, closer: Closer) {
        *lock(&self.closer) = Some(closer);
    }

    /// Notify `gate` of every change, as well as the listener's own.
    pub fn observe(&self, mark: Arc<Mark>) {
        self.observer.set(mark);
    }

    fn changed(&self) {
        self.gate.notify();
        self.observer.notify();
    }

    /// The aggregate lens entry: `{state, pending}` while an accept is
    /// pending.
    pub fn entry(&self) -> Option<Value> {
        let pending = self.pending();
        (pending > 0).then(|| {
            map([
                ("state", Value::from("listening")),
                ("pending", count(pending)),
            ])
        })
    }

    /// Queue a connection for `accept`; handed back when the backlog is
    /// full or the listener closed (the connector is refused).
    pub fn offer(&self, incoming: Incoming) -> Result<(), Incoming> {
        let mut queue = lock(&self.queue);
        if queue.closed || queue.pending.len() >= self.backlog {
            return Err(incoming);
        }
        queue.pending.push_back(incoming);
        drop(queue);
        self.changed();
        Ok(())
    }

    /// Take the oldest pending connection.
    pub fn take(&self) -> Option<Incoming> {
        let taken = lock(&self.queue).pending.pop_front();
        if taken.is_some() {
            self.accepted.fetch_add(1, Ordering::Relaxed);
            self.changed();
        }
        taken
    }

    pub fn pending(&self) -> usize {
        lock(&self.queue).pending.len()
    }

    /// Park until the backlog has room; `false` once the listener closed.
    #[cfg_attr(not(feature = "edge"), allow(dead_code))]
    pub async fn room(&self) -> bool {
        self.gate
            .wait_until(|| {
                let queue = lock(&self.queue);
                (queue.closed || queue.pending.len() < self.backlog).then_some(!queue.closed)
            })
            .await
    }

    /// Park until `accept` would succeed.
    pub async fn ready(&self) -> Result<(), Error> {
        self.gate
            .wait_until_cancellable(&self.cancel, || {
                (!lock(&self.queue).pending.is_empty()).then_some(())
            })
            .await
            .map_err(|e| e.into_error("listener closed"))
    }

    /// Close: refuse new connections, drop (reset) the pending ones, fail
    /// parked readiness, and run the closer. Idempotent.
    pub fn close(&self) {
        self.observer.retire();
        let pending = {
            let mut queue = lock(&self.queue);
            queue.closed = true;
            std::mem::take(&mut queue.pending)
        };
        drop(pending);
        self.cancel.cancel();
        self.changed();
        if let Some(closer) = lock(&self.closer).take() {
            closer();
        }
    }

    /// The listener node.
    pub fn node(&self) -> Value {
        map([
            ("state", Value::from("listening")),
            ("local", Value::from(self.local.as_str())),
            ("published", Value::Bool(self.published)),
            ("pending", count(self.pending())),
        ])
    }
}

// ── Connections ─────────────────────────────────────────────────────

/// Why a connect failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(feature = "edge"), allow(dead_code))]
pub(crate) enum Reason {
    Refused,
    Unreachable,
    Timeout,
    Denied,
}

impl Reason {
    fn as_str(self) -> &'static str {
        match self {
            Reason::Refused => "refused",
            Reason::Unreachable => "unreachable",
            Reason::Timeout => "timeout",
            Reason::Denied => "denied",
        }
    }
}

enum Phase {
    Connecting,
    Open(Arc<DuplexStream>),
    Failed(Reason),
}

struct ConnState {
    phase: Phase,
    local: Option<String>,
    remote: String,
    shut: bool,
    closed: bool,
    options: BTreeMap<String, Value>,
    /// Options the guest wrote while connecting: applied on open even at
    /// their default.
    written: std::collections::BTreeSet<String>,
    control: Option<Arc<dyn Control>>,
    interest: Interest,
    /// Whether the guest wrote the interest; until it does, a connecting
    /// connection's is `write`, and `read` once it is first used.
    explicit: bool,
    /// Whether an `rx` answered EOF (empty): the read side has nothing
    /// more to say, so the aggregate lens no longer lists it for reading.
    eof_read: bool,
}

impl ConnState {
    /// The connection was used (`rx`, `tx`, `shutdown`): an implicit
    /// connecting interest has served — its completion was seen.
    fn used(&mut self) {
        if !self.explicit && !matches!(self.phase, Phase::Connecting) {
            self.interest = Interest::Read;
        }
    }
}

/// One TCP connection: the state machine `connecting` → `open` | `failed`,
/// and, once open, the stream.
pub(crate) struct Conn {
    state: Mutex<ConnState>,
    gate: Gate,
    observer: Observer,
    cancel: CancelToken,
    traffic: Traffic,
    /// Accepted from a listener, not connected out.
    inbound: std::sync::atomic::AtomicBool,
}

/// The state an open connection's stream reads as.
fn open_state(r: &StreamReadiness, shut: bool) -> &'static str {
    if r.reset {
        "reset"
    } else if r.eof && shut {
        "closed"
    } else if r.eof {
        "peer_closed"
    } else if shut {
        "half_closed"
    } else {
        "open"
    }
}

/// A connection's aggregate lens entry.
fn conn_entry(state: &str, readable: usize, room: usize) -> Value {
    map([
        ("state", Value::from(state)),
        ("readable", count(readable)),
        ("room", count(room)),
    ])
}

impl Conn {
    /// A connection whose connect is in progress. Its interest is `write`
    /// until it is first used once open (then `read`), unless the guest
    /// sets one: the aggregate lens lists the connect's completion either
    /// way, once.
    pub fn connecting(remote: String, options: BTreeMap<String, Value>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(ConnState {
                phase: Phase::Connecting,
                local: None,
                remote,
                shut: false,
                closed: false,
                options,
                written: Default::default(),
                control: None,
                interest: Interest::Write,
                explicit: false,
                eof_read: false,
            }),
            gate: Gate::new(),
            observer: Observer::default(),
            cancel: CancelToken::new(),
            traffic: Traffic::default(),
            inbound: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Whether it was accepted (inbound).
    pub fn inbound(&self) -> bool {
        self.inbound.load(Ordering::Relaxed)
    }

    /// Whether its connect is still in progress.
    pub fn is_connecting(&self) -> bool {
        let state = lock(&self.state);
        !state.closed && matches!(state.phase, Phase::Connecting)
    }

    /// Fires when the connection is closed: a transport abandons a connect
    /// in progress on it.
    #[cfg_attr(not(feature = "edge"), allow(dead_code))]
    pub fn closed(&self) -> CancelToken {
        self.cancel.clone()
    }

    /// The node as the host observes it: with `host` and the byte
    /// counters.
    pub fn observed(&self) -> Value {
        observed(self.node(), Some((&self.traffic, false)))
    }

    /// Count the connection into its view's totals (see [`Traffic`]).
    pub fn retire(&self, sink: &Sink) {
        self.traffic.retire(sink);
    }

    /// An accepted connection; its interest is `read`.
    pub fn accepted(incoming: Incoming) -> Arc<Self> {
        let conn = Self::connecting(incoming.remote, crate::schema::default_options());
        lock(&conn.state).interest = Interest::Read;
        conn.inbound.store(true, Ordering::Relaxed);
        conn.open(incoming.stream, incoming.local, None, incoming.control);
        conn
    }

    /// Tell `mark` of every change, the stream's included, as well as the
    /// connection's own waiters.
    pub fn observe(&self, mark: Arc<Mark>) {
        // Set first: an `open` racing this sees the mark, or this sees the
        // open stream (observing twice is a no-op).
        self.observer.set(mark.clone());
        if let Phase::Open(stream) = &lock(&self.state).phase {
            stream.observe(&mark);
        }
    }

    fn changed(&self) {
        self.gate.notify();
        self.observer.notify();
    }

    /// Set what the aggregate lens reports this connection for.
    pub fn set_interest(&self, interest: Interest) {
        {
            let mut state = lock(&self.state);
            state.interest = interest;
            state.explicit = true;
        }
        self.changed();
    }

    /// Note a use; tell the view when it changed the interest.
    fn use_it(&self) {
        let changed = {
            let mut state = lock(&self.state);
            let before = state.interest;
            state.used();
            before != state.interest
        };
        if changed {
            self.observer.notify();
        }
    }

    /// The aggregate lens entry `{state, readable, room}`, when the
    /// connection's interest is met — as its `ready/{read,write,both}`
    /// would answer now, but for an EOF the guest has read: read for
    /// bytes, or an EOF or end not yet read; write for room, a closed
    /// transmit or an end; either for a failure or a reset. Once an `rx`
    /// answered EOF the read side lists nothing more, so a guest that read
    /// it and waits parks. A connection still connecting, or with interest
    /// `none`, has none.
    pub fn entry(&self) -> Option<Value> {
        self.met()
            .map(|(state, readable, room)| conn_entry(state, readable, room))
    }

    /// Whether the connection's interest is met (its [`entry`](Self::entry)
    /// would be listed), without building it.
    pub fn is_ready(&self) -> bool {
        self.met().is_some()
    }

    /// `(state, readable, room)` when the interest is met.
    fn met(&self) -> Option<(&'static str, usize, usize)> {
        let state = lock(&self.state);
        let (read, write) = (state.interest.read(), state.interest.write());
        if !read && !write {
            return None;
        }
        match &state.phase {
            Phase::Connecting => None,
            Phase::Failed(_) => Some(("failed", 0, 0)),
            Phase::Open(stream) => {
                let r = stream.readiness();
                let read = read && !state.eof_read;
                let met = r.reset
                    || (read && (r.readable_bytes > 0 || r.eof || r.closed))
                    || (write && (r.writable_bytes > 0 || r.write_closed || r.closed));
                met.then(|| {
                    (
                        open_state(&r, state.shut),
                        r.readable_bytes,
                        r.writable_bytes,
                    )
                })
            }
        }
    }

    /// Complete a connect, at `local`, to `remote` when the transport knows
    /// the address it reached (otherwise the requested one stays). A
    /// connection already closed drops the stream (and the control), which
    /// releases the transport.
    pub fn open(
        &self,
        stream: DuplexStream,
        local: String,
        remote: Option<String>,
        control: Option<Arc<dyn Control>>,
    ) {
        let mut state = lock(&self.state);
        if state.closed || !matches!(state.phase, Phase::Connecting) {
            return;
        }
        if let Some(remote) = remote {
            state.remote = remote;
        }
        if let Some(control) = &control {
            let defaults = crate::schema::default_options();
            for (key, value) in &state.options {
                // A default the guest did not write is the host's own:
                // pinning `rcvbuf`/`sndbuf` would turn off the kernel's
                // buffer autotuning.
                if defaults.get(key) == Some(value) && !state.written.contains(key) {
                    continue;
                }
                // Options a transport cannot apply stay recorded.
                let _ = control.set_option(key, value);
            }
        }
        if let Some(mark) = self.observer.mark() {
            stream.observe(mark);
        }
        state.phase = Phase::Open(Arc::new(stream));
        state.local = Some(local);
        state.control = control;
        drop(state);
        self.changed();
    }

    /// Fail a connect in progress.
    pub fn fail(&self, reason: Reason) {
        let mut state = lock(&self.state);
        if matches!(state.phase, Phase::Connecting) {
            state.phase = Phase::Failed(reason);
        }
        drop(state);
        self.changed();
    }

    fn stream(&self) -> Result<Option<Arc<DuplexStream>>, Error> {
        match &lock(&self.state).phase {
            Phase::Connecting => Ok(None),
            Phase::Open(stream) => Ok(Some(stream.clone())),
            Phase::Failed(reason) => Err(Error::conflict(format!(
                "connection failed: {}",
                reason.as_str()
            ))),
        }
    }

    /// The connection node.
    pub fn node(&self) -> Value {
        let state = lock(&self.state);
        let mut node = BTreeMap::from([
            ("remote".to_string(), Value::from(state.remote.as_str())),
            ("options".to_string(), Value::Map(state.options.clone())),
            ("interest".to_string(), Value::from(state.interest.as_str())),
        ]);
        if let Some(local) = &state.local {
            node.insert("local".into(), Value::from(local.as_str()));
        }
        let (name, readable, room) = match &state.phase {
            Phase::Connecting => ("connecting", 0, 0),
            Phase::Failed(reason) => {
                node.insert("reason".into(), Value::from(reason.as_str()));
                ("failed", 0, 0)
            }
            Phase::Open(stream) => {
                let r = stream.readiness();
                (
                    open_state(&r, state.shut),
                    r.readable_bytes,
                    r.writable_bytes,
                )
            }
        };
        node.insert("state".into(), Value::from(name));
        node.insert("readable".into(), count(readable));
        node.insert("room".into(), count(room));
        Value::Map(node)
    }

    /// `rx/{max}`: never parks.
    pub fn rx(&self, max: usize) -> Result<Option<Vec<u8>>, Error> {
        if max == 0 {
            return Err(Error::invalid_argument("read size must be positive"));
        }
        self.use_it();
        let Some(stream) = self.stream()? else {
            return Ok(None);
        };
        let read = stream
            .try_read(max)
            .map_err(|_| Error::conflict("connection reset"))?;
        if let Some(bytes) = &read {
            self.traffic.received(bytes.len());
            if bytes.is_empty() {
                // The guest has seen EOF: the lens stops listing it for
                // reading. No mark is needed: listed for its EOF, it is
                // still a candidate, which the next lens read examines and
                // prunes (and the read itself marked it).
                lock(&self.state).eof_read = true;
            }
        }
        Ok(read)
    }

    /// `tx`: the whole chunk or nothing.
    pub fn tx(&self, bytes: &[u8]) -> Result<(), Error> {
        self.use_it();
        if lock(&self.state).shut {
            return Err(Error::conflict("transmit after shutdown"));
        }
        let Some(stream) = self.stream()? else {
            return Err(Error::overloaded("connecting: no room yet"));
        };
        stream.try_write(bytes).map_err(|e| match e {
            Error::Overloaded { .. } => e,
            _ => Error::conflict("the peer closed the connection"),
        })?;
        self.traffic.sent(bytes.len());
        Ok(())
    }

    /// `shutdown`: half-close transmit. Idempotent once open.
    pub fn shutdown(&self) -> Result<(), Error> {
        self.use_it();
        let Some(stream) = self.stream()? else {
            return Err(Error::conflict(
                "cannot shut down a connection still connecting",
            ));
        };
        lock(&self.state).shut = true;
        stream.shutdown_write();
        Ok(())
    }

    #[cfg(test)]
    pub fn option(&self, key: &str) -> Option<Value> {
        lock(&self.state).options.get(key).cloned()
    }

    /// Its options now.
    pub fn options(&self) -> BTreeMap<String, Value> {
        lock(&self.state).options.clone()
    }

    /// Set a validated option, applying it to the transport when it can.
    /// `Conflict` on a failed connection, as on any failed or reset one.
    ///
    /// Applied and recorded under one hold of the state lock, the one
    /// [`open`](Self::open) applies the recorded options under, so a
    /// connect completing meanwhile never misses the value recorded.
    pub fn set_option(&self, key: &str, value: Value) -> Result<(), Error> {
        let mut guard = lock(&self.state);
        let state = &mut *guard;
        if matches!(state.phase, Phase::Failed(_)) {
            return Err(Error::conflict("connection failed"));
        }
        match &state.control {
            Some(control) => control.set_option(key, &value)?,
            None => {
                state.written.insert(key.to_string());
            }
        }
        state.options.insert(key.to_string(), value);
        Ok(())
    }

    /// Close and release: transmit finishes gracefully (the peer drains,
    /// then reads EOF), receive is discarded, parked readiness fails.
    pub fn close(&self) {
        self.observer.retire();
        let (stream, control) = {
            let mut state = lock(&self.state);
            state.closed = true;
            let stream = match &state.phase {
                Phase::Open(stream) => Some(stream.clone()),
                _ => None,
            };
            (stream, state.control.take())
        };
        if let Some(stream) = stream {
            stream.finish();
        }
        drop(control);
        self.cancel.cancel();
        self.changed();
    }

    /// Park until the connect completes, then for stream readiness.
    pub async fn ready(&self, read: bool, write: bool) -> Result<Value, Error> {
        let stream = self
            .gate
            .wait_until_cancellable(&self.cancel, || match &lock(&self.state).phase {
                Phase::Connecting => None,
                Phase::Open(stream) => Some(Some(stream.clone())),
                Phase::Failed(_) => Some(None),
            })
            .await
            .map_err(|e| e.into_error("connection closed"))?;
        if let Some(stream) = stream {
            stream
                .ready(read, write, &self.cancel)
                .await
                .map_err(|_| Error::cancelled("connection closed"))?;
        }
        Ok(self.node())
    }
}

// ── Datagram sockets ────────────────────────────────────────────────

/// A received datagram.
pub(crate) struct Datagram {
    pub from: String,
    pub bytes: Vec<u8>,
}

/// How a socket's datagrams leave.
pub(crate) trait Sender: Send + Sync {
    /// Send one datagram; dropped silently when the destination is
    /// unreachable, as UDP drops.
    fn send(&self, to: Endpoint, bytes: Vec<u8>) -> DetachedFuture<()>;
    /// Park until a send would not be refused for lack of room.
    fn writable(&self) -> DetachedFuture<()>;
}

struct Inbox {
    datagrams: VecDeque<Datagram>,
    bytes: usize,
    closed: bool,
}

/// A bound UDP socket.
pub(crate) struct Socket {
    pub local: String,
    capacity: usize,
    byte_capacity: usize,
    inbox: Mutex<Inbox>,
    gate: Gate,
    observer: Observer,
    cancel: CancelToken,
    pub sender: Arc<dyn Sender>,
    closer: Mutex<Option<Closer>>,
    traffic: Traffic,
}

impl Socket {
    /// A socket queueing at most `capacity` datagrams and `byte_capacity`
    /// bytes of them ([`Limits`](crate::Limits)).
    pub fn new(
        local: String,
        capacity: usize,
        byte_capacity: usize,
        sender: Arc<dyn Sender>,
    ) -> Self {
        Self {
            local,
            capacity: capacity.max(1),
            byte_capacity: byte_capacity.max(1),
            inbox: Mutex::new(Inbox {
                datagrams: VecDeque::new(),
                bytes: 0,
                closed: false,
            }),
            gate: Gate::new(),
            observer: Observer::default(),
            cancel: CancelToken::new(),
            sender,
            closer: Mutex::new(None),
            traffic: Traffic::default(),
        }
    }

    /// The guest sent a datagram of `bytes` through the socket.
    pub fn sent(&self, bytes: usize) {
        self.traffic.datagram_out(bytes);
    }

    /// The node as the host observes it: with `host` and the byte and
    /// datagram counters.
    pub fn observed(&self) -> Value {
        observed(self.node(), Some((&self.traffic, true)))
    }

    /// Count the socket into its view's totals (see [`Traffic`]).
    pub fn retire(&self, sink: &Sink) {
        self.traffic.retire(sink);
    }

    pub fn on_close(&self, closer: Closer) {
        *lock(&self.closer) = Some(closer);
    }

    /// Tell `mark` of every change, as well as the socket's own waiters.
    pub fn observe(&self, mark: Arc<Mark>) {
        self.observer.set(mark);
    }

    fn changed(&self) {
        self.gate.notify();
        self.observer.notify();
    }

    /// Queue a datagram; dropped (`false`) when the queue is full (by count
    /// or bytes) or closed.
    pub fn deliver(&self, datagram: Datagram) -> bool {
        let mut inbox = lock(&self.inbox);
        if inbox.closed
            || inbox.datagrams.len() >= self.capacity
            || inbox.bytes + datagram.bytes.len() > self.byte_capacity
        {
            return false;
        }
        inbox.bytes += datagram.bytes.len();
        inbox.datagrams.push_back(datagram);
        drop(inbox);
        self.changed();
        true
    }

    pub fn recv(&self) -> Option<Datagram> {
        let datagram = {
            let mut inbox = lock(&self.inbox);
            let datagram = inbox.datagrams.pop_front();
            if let Some(datagram) = &datagram {
                inbox.bytes -= datagram.bytes.len();
            }
            datagram
        };
        if let Some(datagram) = &datagram {
            self.traffic.datagram_in(datagram.bytes.len());
            self.observer.notify();
        }
        datagram
    }

    pub fn pending(&self) -> usize {
        lock(&self.inbox).datagrams.len()
    }

    /// The aggregate lens entry: `{pending}` while a datagram waits.
    pub fn entry(&self) -> Option<Value> {
        let pending = self.pending();
        (pending > 0).then(|| map([("pending", count(pending))]))
    }

    pub async fn ready_read(&self) -> Result<(), Error> {
        self.gate
            .wait_until_cancellable(&self.cancel, || {
                (!lock(&self.inbox).datagrams.is_empty()).then_some(())
            })
            .await
            .map_err(|e| e.into_error("socket closed"))
    }

    pub async fn ready_write(&self) -> Result<(), Error> {
        let writable = self.sender.writable();
        let cancelled = self.cancel.cancelled();
        match crate::util::first(async { Some(writable.await) }, async {
            cancelled.await;
            None
        })
        .await
        {
            Some(result) => result,
            None => Err(Error::cancelled("socket closed")),
        }
    }

    pub fn close(&self) {
        self.observer.retire();
        {
            let mut inbox = lock(&self.inbox);
            inbox.closed = true;
            inbox.datagrams.clear();
            inbox.bytes = 0;
        }
        self.cancel.cancel();
        self.changed();
        if let Some(closer) = lock(&self.closer).take() {
            closer();
        }
    }

    pub fn node(&self) -> Value {
        map([
            ("local", Value::from(self.local.as_str())),
            ("pending", count(self.pending())),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::poll_once;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn incoming(stream: DuplexStream) -> Incoming {
        Incoming {
            stream,
            local: "a:1".into(),
            remote: "b:2".into(),
            control: None,
        }
    }

    #[test]
    fn a_listener_refuses_beyond_its_backlog_and_after_close() {
        let listener = Listener::new("a:1".into(), false, 1);
        let closes = Arc::new(AtomicUsize::new(0));
        let counter = closes.clone();
        listener.on_close(Box::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }));
        let (a, _keep_a) = DuplexStream::pair(4).unwrap();
        let (b, _keep_b) = DuplexStream::pair(4).unwrap();
        assert!(listener.offer(incoming(a)).is_ok());
        assert!(listener.offer(incoming(b)).is_err(), "backlog of one");
        assert!(poll_once(listener.room()).is_pending());
        assert!(poll_once(listener.ready()).is_ready());
        assert!(listener.take().is_some());
        assert!(listener.take().is_none());
        assert_eq!(poll_once(listener.room()), std::task::Poll::Ready(true));
        listener.close();
        listener.close();
        assert_eq!(closes.load(Ordering::SeqCst), 1);
        assert_eq!(poll_once(listener.room()), std::task::Poll::Ready(false));
        assert!(matches!(
            poll_once(listener.ready()),
            std::task::Poll::Ready(Err(Error::Cancelled { .. }))
        ));
        let (c, _keep_c) = DuplexStream::pair(4).unwrap();
        assert!(listener.offer(incoming(c)).is_err());
    }

    struct Recording(Mutex<Vec<String>>);
    impl Control for Recording {
        fn set_option(&self, key: &str, _: &Value) -> Result<(), Error> {
            lock(&self.0).push(key.to_string());
            if key == "keepalive" {
                return Err(Error::invalid_argument("unsupported"));
            }
            Ok(())
        }
    }

    #[test]
    fn a_connection_walks_its_states() {
        let mut options = crate::schema::default_options();
        options.insert("rcvbuf".into(), Value::Integer(4096));
        let conn = Conn::connecting("b:2".into(), options);
        // Written while connecting, at its default: applied on open too.
        conn.set_option("linger", Value::Null).unwrap();
        let state = |c: &Conn| c.node().get(&structfs_core_store::path!("state")).cloned();
        assert_eq!(state(&conn), Some(Value::from("connecting")));
        assert_eq!(conn.rx(4).unwrap(), None);
        assert!(matches!(conn.tx(b"x"), Err(Error::Overloaded { .. })));
        assert!(matches!(conn.shutdown(), Err(Error::Conflict { .. })));
        let ready = poll_once(conn.ready(false, true));
        assert!(ready.is_pending());

        let (ours, theirs) = DuplexStream::pair(4).unwrap();
        let control = Arc::new(Recording(Mutex::new(Vec::new())));
        conn.open(
            ours,
            "a:1".into(),
            Some("b:3".into()),
            Some(control.clone()),
        );
        assert_eq!(
            conn.node().get(&structfs_core_store::path!("remote")),
            Some(&Value::from("b:3"))
        );
        // Only what differs from the defaults, or was written: a default
        // buffer size is left to the host (its autotuning).
        assert_eq!(
            *lock(&control.0),
            ["linger", "rcvbuf"],
            "options applied on open"
        );
        assert_eq!(state(&conn), Some(Value::from("open")));
        assert!(poll_once(conn.ready(false, true)).is_ready());
        conn.set_option("nodelay", Value::Bool(true)).unwrap();
        assert_eq!(conn.option("nodelay"), Some(Value::Bool(true)));
        assert!(conn.set_option("keepalive", Value::Bool(true)).is_err());
        assert_eq!(conn.option("keepalive"), Some(Value::Bool(false)));
        // Completing twice, or failing an open connection, changes nothing.
        let (again, _keep) = DuplexStream::pair(4).unwrap();
        conn.open(again, "x:9".into(), None, None);
        conn.fail(Reason::Refused);
        assert_eq!(state(&conn), Some(Value::from("open")));

        conn.tx(b"hi").unwrap();
        assert!(matches!(conn.tx(b"toolong"), Err(Error::Overloaded { .. })));
        conn.shutdown().unwrap();
        conn.shutdown().unwrap();
        assert_eq!(state(&conn), Some(Value::from("half_closed")));
        assert!(matches!(conn.tx(b"x"), Err(Error::Conflict { .. })));
        theirs.shutdown_write();
        assert_eq!(state(&conn), Some(Value::from("closed")));
        drop(theirs);
        assert_eq!(state(&conn), Some(Value::from("reset")));
        assert!(matches!(conn.rx(1), Err(Error::Conflict { .. })));
        conn.close();
        assert!(matches!(
            poll_once(conn.ready(true, false)),
            std::task::Poll::Ready(Err(Error::Cancelled { .. }))
        ));
    }

    /// An option write to a failed connection is `Conflict` and records
    /// nothing, as on a policy's failed slot or a reset handle.
    #[test]
    fn a_failed_connection_refuses_options() {
        let conn = Conn::connecting("b:2".into(), crate::schema::default_options());
        conn.set_option("nodelay", Value::Bool(true)).unwrap();
        conn.fail(Reason::Refused);
        assert!(matches!(
            conn.set_option("nodelay", Value::Bool(false)),
            Err(Error::Conflict { .. })
        ));
        assert_eq!(conn.option("nodelay"), Some(Value::Bool(true)));
    }

    /// A connection's lens entry follows its interest, as its
    /// `ready/{read,write,both}` would answer.
    #[test]
    fn lens_entries_follow_interest() {
        for (text, interest) in [
            ("read", Interest::Read),
            ("write", Interest::Write),
            ("both", Interest::Both),
            ("none", Interest::None),
        ] {
            assert_eq!(Interest::from_value(&Value::from(text)).unwrap(), interest);
            assert_eq!(interest.as_str(), text);
        }
        for bad in [Value::from("all"), Value::Null, Value::from(1i64)] {
            assert!(matches!(
                Interest::from_value(&bad),
                Err(Error::InvalidArgument { .. })
            ));
        }
        let set = Arc::new(ReadySet::default());
        let conn = Conn::connecting("b:2".into(), crate::schema::default_options());
        assert!(conn.entry().is_none(), "still connecting");
        conn.observe(Mark::new(&set, Kind::Conn, 0));
        set.candidates().clear();
        let (ours, theirs) = DuplexStream::pair(4).unwrap();
        conn.open(ours, "a:1".into(), None, None);
        assert!(
            set.candidates().contains(&(Kind::Conn, 0)),
            "opening marks it"
        );
        let field = |entry: &Option<Value>, key: &str| {
            entry
                .as_ref()
                .and_then(|e| e.get(&structfs_core_store::Path::parse(key).unwrap()))
                .cloned()
        };
        // A connect's implicit interest is write: its completion is listed
        // (room) until the connection is first used.
        assert_eq!(field(&conn.entry(), "room"), Some(Value::Integer(4)));
        assert_eq!(
            conn.node().get(&structfs_core_store::path!("interest")),
            Some(&Value::from("write"))
        );
        // The stream's changes mark it too.
        set.candidates().clear();
        theirs.try_write(b"!").unwrap();
        assert!(
            set.candidates().contains(&(Kind::Conn, 0)),
            "an arrival marks it"
        );
        assert_eq!(conn.rx(1).unwrap().unwrap(), b"!");
        assert_eq!(
            conn.node().get(&structfs_core_store::path!("interest")),
            Some(&Value::from("read")),
            "once used, read"
        );
        assert!(conn.entry().is_none());
        conn.set_interest(Interest::Read);
        assert!(conn.entry().is_none() && !conn.is_ready());
        theirs.try_write(b"hi").unwrap();
        assert_eq!(field(&conn.entry(), "readable"), Some(Value::Integer(2)));
        conn.set_interest(Interest::None);
        assert!(conn.entry().is_none());
        conn.set_interest(Interest::Write);
        assert_eq!(field(&conn.entry(), "state"), Some(Value::from("open")));
        assert_eq!(
            conn.node().get(&structfs_core_store::path!("interest")),
            Some(&Value::from("write"))
        );
        // A reset is listed whatever the interest (short of none).
        conn.set_interest(Interest::Read);
        assert!(conn.rx(8).unwrap().is_some());
        drop(theirs);
        assert_eq!(field(&conn.entry(), "state"), Some(Value::from("reset")));
        // A failed connect is listed; an explicit interest stays.
        let failed = Conn::connecting("b:2".into(), crate::schema::default_options());
        failed.set_interest(Interest::Both);
        failed.fail(Reason::Refused);
        assert_eq!(field(&failed.entry(), "state"), Some(Value::from("failed")));
        assert!(failed.rx(1).is_err());
        assert_eq!(
            failed.node().get(&structfs_core_store::path!("interest")),
            Some(&Value::from("both"))
        );

        // Listeners and sockets: listed while something waits; a mark set
        // late still sees what came before (it marks at once).
        let listener = Listener::new("a:1".into(), false, 4);
        assert!(listener.entry().is_none());
        let (a, _keep) = DuplexStream::pair(4).unwrap();
        assert!(listener.offer(incoming(a)).is_ok());
        set.candidates().clear();
        listener.observe(Mark::new(&set, Kind::Listener, 1));
        assert!(set.candidates().contains(&(Kind::Listener, 1)));
        assert_eq!(field(&listener.entry(), "pending"), Some(Value::Integer(1)));
        let socket = Socket::new("a:1".into(), 4, 2, Arc::new(Quiet));
        socket.observe(Mark::new(&set, Kind::Socket, 2));
        assert!(socket.entry().is_none());
        assert!(socket.deliver(Datagram {
            from: "b:2".into(),
            bytes: vec![1],
        }));
        assert!(
            !socket.deliver(Datagram {
                from: "b:2".into(),
                bytes: vec![1, 2],
            }),
            "beyond the byte bound"
        );
        assert_eq!(field(&socket.entry(), "pending"), Some(Value::Integer(1)));
        assert!(socket.recv().is_some() && socket.entry().is_none());
        // A mark whose set is gone does nothing.
        let orphan = Mark::new(&Arc::new(ReadySet::default()), Kind::Socket, 3);
        orphan.changed();
    }

    #[test]
    fn peers_see_eof_after_a_graceful_close() {
        let conn = Conn::connecting("b:2".into(), crate::schema::default_options());
        let (ours, theirs) = DuplexStream::pair(4).unwrap();
        conn.open(ours, "a:1".into(), None, None);
        theirs.try_write(b"x").unwrap();
        let peer = Conn::connecting("a:1".into(), crate::schema::default_options());
        peer.open(theirs, "b:2".into(), None, None);
        let state = |c: &Conn| c.node().get(&structfs_core_store::path!("state")).cloned();
        conn.tx(b"bye").unwrap();
        conn.close();
        // A closed connection's tx is refused by the stream.
        assert!(matches!(conn.tx(b"x"), Err(Error::Conflict { .. })));
        assert_eq!(
            state(&peer),
            Some(Value::from("open")),
            "bytes still queued"
        );
        assert_eq!(peer.rx(8).unwrap().unwrap(), b"bye");
        assert_eq!(state(&peer), Some(Value::from("peer_closed")));
        assert_eq!(peer.rx(8).unwrap().unwrap(), b"");
        assert!(matches!(peer.tx(b"x"), Err(Error::Conflict { .. })));
    }

    #[test]
    fn failures_and_late_completions() {
        let conn = Conn::connecting("b:2".into(), crate::schema::default_options());
        conn.fail(Reason::Unreachable);
        let node = conn.node();
        assert_eq!(
            node.get(&structfs_core_store::path!("reason")),
            Some(&Value::from("unreachable"))
        );
        assert!(matches!(conn.rx(1), Err(Error::Conflict { .. })));
        assert!(matches!(conn.tx(b"x"), Err(Error::Conflict { .. })));
        assert!(poll_once(conn.ready(true, true)).is_ready());
        for (reason, name) in [
            (Reason::Refused, "refused"),
            (Reason::Timeout, "timeout"),
            (Reason::Denied, "denied"),
        ] {
            assert_eq!(reason.as_str(), name);
        }
        // A connect completing after close is dropped.
        let late = Conn::connecting("b:2".into(), crate::schema::default_options());
        late.close();
        let (ours, theirs) = DuplexStream::pair(4).unwrap();
        late.open(ours, "a:1".into(), None, None);
        assert!(theirs.readiness().closed, "the late stream was released");
    }

    struct Quiet;
    impl Sender for Quiet {
        fn send(&self, _: Endpoint, _: Vec<u8>) -> DetachedFuture<()> {
            Box::pin(async { Ok(()) })
        }
        fn writable(&self) -> DetachedFuture<()> {
            Box::pin(std::future::pending())
        }
    }

    #[test]
    fn a_socket_queues_boundedly_and_closes() {
        let socket = Socket::new("a:1".into(), 1, 64, Arc::new(Quiet));
        let closed = Arc::new(AtomicUsize::new(0));
        let counter = closed.clone();
        socket.on_close(Box::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }));
        assert!(poll_once(socket.ready_read()).is_pending());
        let datagram = || Datagram {
            from: "b:2".into(),
            bytes: b"x".to_vec(),
        };
        assert!(socket.deliver(datagram()));
        assert!(!socket.deliver(datagram()), "queue of one");
        assert!(poll_once(socket.ready_read()).is_ready());
        assert_eq!(socket.recv().unwrap().bytes, b"x");
        assert!(socket.recv().is_none());
        assert!(poll_once(socket.ready_write()).is_pending());
        socket.close();
        socket.close();
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        assert!(!socket.deliver(datagram()));
        assert!(matches!(
            poll_once(socket.ready_write()),
            std::task::Poll::Ready(Err(Error::Cancelled { .. }))
        ));
        assert!(matches!(
            poll_once(socket.ready_read()),
            std::task::Poll::Ready(Err(Error::Cancelled { .. }))
        ));
    }
}
