//! [`Edge`]: host TCP and UDP, terminated at the host.
//!
//! The split this rests on (the same as zaqaru's host edge): a connection
//! with one end outside is a *stream* the host terminates and hands across
//! as bytes. Each host socket is pumped by two Tokio tasks into a
//! [`DuplexStream`] pair; the guest's end is an ordinary connection of the
//! profile, so backpressure reaches the remote peer through the stream's
//! bounded buffers (the reader stops reading the socket while the guest's
//! receive buffer is full). No packets, no netstack.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use structfs_core_store::{DetachedFuture, Error, Value};
use structfs_service::handles::{CancelToken, DuplexStream};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::runtime::Handle;

use crate::cells::{Conn, Control, Datagram, Incoming, Listener, Reason, Sender, Socket};
use crate::engine::{engine_store, Backend, BufferBudget, Engine, Limits};
use crate::schema::{interface, BindRequest, ConnectRequest, Endpoint, ListenRequest};

/// How long an accept or receive loop backs off after a socket error.
const BACKOFF: Duration = Duration::from_millis(10);

/// Configuration for an [`Edge`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct EdgeConfig {
    /// Handle budgets and buffer sizes.
    pub limits: Limits,
    /// How long a connect may take, once its name resolved, before it
    /// fails `timeout`: one bound over every address it tries.
    pub connect_timeout: Duration,
    /// How long a name lookup may take before it is given up (absent),
    /// its wait for a lookup slot included.
    pub resolve_timeout: Duration,
    /// Statically known names, consulted before the host resolver
    /// (`localhost` by default).
    pub names: BTreeMap<String, Vec<String>>,
    /// What `interfaces` reports (loopback by default; the host's real
    /// interfaces are not enumerated).
    pub interfaces: BTreeMap<String, Vec<String>>,
    /// Whether outbound connections and datagrams may reach the host
    /// itself — its loopback or unspecified addresses ([`is_local_host`](crate::is_local_host))
    /// and the addresses of its own interfaces — after any name is
    /// resolved. On by default; a guest-facing edge turns it off
    /// ([`without_host_loopback`](Self::without_host_loopback)), so a
    /// guest's `127.0.0.1` can never be the host's, nor can the host's
    /// LAN address stand in for it.
    pub host_loopback: bool,
    /// Addresses of the host's own interfaces an edge without host
    /// loopback still reaches ([`admit_host_addr`](Self::admit_host_addr)).
    pub host_addrs: BTreeSet<IpAddr>,
    /// How long a closed connection may keep flushing what the guest sent
    /// to a peer that has stopped reading, before the host socket is
    /// dropped anyway — abortively when bytes were left unsent, so the
    /// peer is reset rather than reading a cut stream as complete.
    pub close_drain: Duration,
    /// Where the edge's host name lookups run: a bounded pool shared by
    /// every edge given it, fair between them. The default is the
    /// process-wide [`LookupPool::shared`].
    pub lookup_pool: LookupPool,
    /// The edge's account in its lookup pool (`None`: one of its own).
    /// Edges under one key share a share: a restarted guest's new edge
    /// counts what its last one left running.
    pub lookup_key: Option<String>,
    /// The buffer budget the edge charges (`None`: its own of
    /// [`Limits::buffer_bytes`]); share one across a guest's layers.
    pub buffer_budget: Option<BufferBudget>,
    /// Resolves names in place of the host resolver (tests).
    pub(crate) resolver_double: Option<ResolverDouble>,
}

/// A stand-in for the host resolver: called on a blocking thread, as
/// `getaddrinfo` is.
#[derive(Clone)]
#[allow(clippy::type_complexity)]
pub(crate) struct ResolverDouble(
    pub(crate) Arc<dyn Fn(&str) -> io::Result<Vec<SocketAddr>> + Send + Sync>,
);

impl std::fmt::Debug for ResolverDouble {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ResolverDouble")
    }
}

impl Default for EdgeConfig {
    fn default() -> Self {
        let loopback = vec!["127.0.0.1".to_string(), "::1".to_string()];
        Self {
            limits: Limits::default(),
            connect_timeout: Duration::from_secs(10),
            resolve_timeout: Duration::from_secs(5),
            names: BTreeMap::from([("localhost".to_string(), loopback.clone())]),
            interfaces: BTreeMap::from([("lo".to_string(), loopback)]),
            host_loopback: true,
            host_addrs: BTreeSet::new(),
            close_drain: Duration::from_secs(10),
            lookup_pool: LookupPool::shared(),
            lookup_key: None,
            buffer_budget: None,
            resolver_double: None,
        }
    }
}

impl EdgeConfig {
    /// Refuse outbound traffic to the host itself — its loopback,
    /// unspecified and own interface addresses: connects fail `denied`,
    /// sends are `PermissionDenied`. Whether an address is the host's own
    /// is asked of the host when it is used (it is bindable), remembered
    /// for a few seconds, so an address the host gains later is refused
    /// too.
    #[must_use]
    pub fn without_host_loopback(mut self) -> Self {
        self.host_loopback = false;
        self
    }
    /// Reach the host's own interface address `ip` even without host
    /// loopback: what a policy rule naming that very address grants
    /// (never a loopback or unspecified one).
    #[must_use]
    pub fn admit_host_addr(mut self, ip: IpAddr) -> Self {
        if !crate::schema::is_local_ip(ip) {
            self.host_addrs.insert(ip.to_canonical());
        }
        self
    }
    /// Run lookups in `pool` ([`lookup_pool`](Self::lookup_pool)).
    #[must_use]
    pub fn with_lookup_pool(mut self, pool: LookupPool) -> Self {
        self.lookup_pool = pool;
        self
    }
    /// Account the edge's lookups under `key` ([`lookup_key`](Self::lookup_key)).
    #[must_use]
    pub fn with_lookup_key(mut self, key: impl Into<String>) -> Self {
        self.lookup_key = Some(key.into());
        self
    }
    /// Charge buffers to `budget` ([`buffer_budget`](Self::buffer_budget)).
    #[must_use]
    pub fn with_buffer_budget(mut self, budget: BufferBudget) -> Self {
        self.buffer_budget = Some(budget);
        self
    }
    /// Set [`close_drain`](Self::close_drain).
    #[must_use]
    pub fn with_close_drain(mut self, drain: Duration) -> Self {
        self.close_drain = drain;
        self
    }
    /// Set [`limits`](Self::limits).
    #[must_use]
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }
    /// Set [`connect_timeout`](Self::connect_timeout).
    #[must_use]
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }
    /// Set [`resolve_timeout`](Self::resolve_timeout).
    #[must_use]
    pub fn with_resolve_timeout(mut self, timeout: Duration) -> Self {
        self.resolve_timeout = timeout;
        self
    }
    /// Add a static name.
    #[must_use]
    pub fn with_name<S: Into<String>>(
        mut self,
        name: impl Into<String>,
        addrs: impl IntoIterator<Item = S>,
    ) -> Self {
        self.names
            .insert(name.into(), addrs.into_iter().map(Into::into).collect());
        self
    }
    /// Remove every static name (lookups go to the host resolver).
    #[must_use]
    pub fn without_names(mut self) -> Self {
        self.names.clear();
        self
    }
    /// Report an interface.
    #[must_use]
    pub fn with_interface<S: Into<String>>(
        mut self,
        name: impl Into<String>,
        addrs: impl IntoIterator<Item = S>,
    ) -> Self {
        self.interfaces
            .insert(name.into(), addrs.into_iter().map(Into::into).collect());
        self
    }
}

/// Host TCP/UDP through Tokio sockets, terminated at the host.
///
/// Listening and binding take address literals (or `localhost`); a port
/// already bound is `Conflict`, an address not on this host
/// `InvalidArgument`, a privileged port the host refuses `PermissionDenied`.
/// Connects resolve through [`EdgeConfig::names`], then the host resolver,
/// and fail `refused`, `unreachable`, `timeout` or `denied`. Listeners are
/// `published` (they are host sockets). Every option (`nodelay`,
/// `keepalive`, `rcvbuf`, `sndbuf`, `linger`) is applied to the host socket;
/// a connection reads back the value it was given, which for buffer sizes
/// the host may have rounded.
///
/// An `Edge` grants whatever the host can reach: wrap it in a
/// [`Policy`](crate::Policy) before handing it to a guest. Its tasks run on
/// the given runtime; its reads and writes can be driven from any executor.
/// Clones share one view.
#[derive(Clone)]
pub struct Edge {
    engine: Arc<Engine>,
    /// The view's closes, for tests to hold a place in.
    #[cfg(test)]
    closing: Arc<Closing>,
}

impl Edge {
    /// An edge with the default configuration, running its socket tasks on
    /// `runtime`.
    pub fn new(runtime: Handle) -> Self {
        Self::with_config(runtime, EdgeConfig::default())
    }

    /// An edge configured by `config`.
    pub fn with_config(runtime: Handle, config: EdgeConfig) -> Self {
        let limits = config.limits.clone();
        let key = config
            .lookup_key
            .clone()
            .unwrap_or_else(|| format!("edge-{}", NEXT_VIEW.fetch_add(1, Ordering::Relaxed)));
        let resolver = Arc::new(Resolver {
            runtime: runtime.clone(),
            names: config.names.clone(),
            timeout: config.resolve_timeout,
            pool: config.lookup_pool.clone(),
            _registration: config.lookup_pool.register(&key),
            key,
            budget: limits.lookups,
            double: config.resolver_double.clone(),
            state: Mutex::default(),
        });
        let host = Arc::new(HostAddrs::new(
            !config.host_loopback,
            config.host_addrs.clone(),
        ));
        let closing = Closing::new(limits.draining, limits.lingering);
        let budget = config
            .buffer_budget
            .clone()
            .unwrap_or_else(|| BufferBudget::new(limits.buffer_bytes));
        Self {
            #[cfg(test)]
            closing: closing.clone(),
            engine: Engine::with_budget(
                EdgeBackend {
                    runtime,
                    config,
                    resolver,
                    host,
                    closing,
                },
                limits,
                budget,
            ),
        }
    }
}

engine_store!(Edge);

struct EdgeBackend {
    runtime: Handle,
    config: EdgeConfig,
    resolver: Arc<Resolver>,
    host: Arc<HostAddrs>,
    closing: Arc<Closing>,
}

/// Connections a process's edges flush after close at once, all views
/// together; beyond it a close is abortive.
const DRAINING_CAP: usize = 1024;
/// Lingering closes a process's edges run on blocking threads at once;
/// beyond it a close is abortive (linger 0).
const LINGERING_CAP: usize = 64;
/// Of the process-wide caps, the places reserved for every live view:
/// its first this many closes never wait on other views' (hostile views
/// share what is left after every view's reservation). The caps hold
/// over the reservations: with more views than the cap has room to
/// reserve for, a close finding the cap full is abortive all the same.
const DRAINING_RESERVED: usize = 4;
const LINGERING_RESERVED: usize = 1;

/// The process's closes (all of them, and those beyond the views'
/// reservations), and the views alive (each holding a reservation).
#[derive(Default)]
struct CloseCaps {
    views: usize,
    draining_held: usize,
    lingering_held: usize,
    draining_extra: usize,
    lingering_extra: usize,
}

static CLOSE_CAPS: Mutex<CloseCaps> = Mutex::new(CloseCaps {
    views: 0,
    draining_held: 0,
    lingering_held: 0,
    draining_extra: 0,
    lingering_extra: 0,
});

fn lock_caps(caps: &'static Mutex<CloseCaps>) -> std::sync::MutexGuard<'static, CloseCaps> {
    caps.lock().unwrap_or_else(|e| e.into_inner())
}

/// A view's closes still running: connections flushing to their peers and
/// lingering closes, each bounded per view ([`Limits::draining`],
/// [`Limits::lingering`]) and per process, the process's caps less a
/// reservation for every live view.
struct Closing {
    /// The caps it counts against: the process's ([`CLOSE_CAPS`]), or a
    /// test's own, out of reach of the views other tests run at once.
    caps: &'static Mutex<CloseCaps>,
    draining: AtomicUsize,
    lingering: AtomicUsize,
    draining_limit: usize,
    lingering_limit: usize,
}

/// A place among a view's and the process's closes; freed on drop.
struct CloseSlot {
    view: Arc<Closing>,
    draining: bool,
    /// Taken beyond the view's reservation, from the shared remainder.
    extra: bool,
}

impl Closing {
    fn new(draining_limit: usize, lingering_limit: usize) -> Arc<Self> {
        Self::with_caps(&CLOSE_CAPS, draining_limit, lingering_limit)
    }

    fn with_caps(
        caps: &'static Mutex<CloseCaps>,
        draining_limit: usize,
        lingering_limit: usize,
    ) -> Arc<Self> {
        lock_caps(caps).views += 1;
        Arc::new(Self {
            caps,
            draining: AtomicUsize::new(0),
            lingering: AtomicUsize::new(0),
            draining_limit,
            lingering_limit,
        })
    }

    fn take(self: &Arc<Self>, draining: bool) -> Option<CloseSlot> {
        let mut caps = lock_caps(self.caps);
        let views = caps.views;
        let caps = &mut *caps;
        let (view, limit, total, extra, cap, reserved) = if draining {
            (
                &self.draining,
                self.draining_limit,
                &mut caps.draining_held,
                &mut caps.draining_extra,
                DRAINING_CAP,
                DRAINING_RESERVED,
            )
        } else {
            (
                &self.lingering,
                self.lingering_limit,
                &mut caps.lingering_held,
                &mut caps.lingering_extra,
                LINGERING_CAP,
                LINGERING_RESERVED,
            )
        };
        let held = view.load(Ordering::SeqCst);
        if held >= limit || *total >= cap {
            return None;
        }
        let beyond = held >= reserved;
        if beyond {
            if *extra >= cap.saturating_sub(reserved.saturating_mul(views)) {
                return None;
            }
            *extra += 1;
        }
        *total += 1;
        view.fetch_add(1, Ordering::SeqCst);
        Some(CloseSlot {
            view: self.clone(),
            draining,
            extra: beyond,
        })
    }
}

impl Drop for Closing {
    fn drop(&mut self) {
        let mut caps = lock_caps(self.caps);
        caps.views = caps.views.saturating_sub(1);
    }
}

impl Drop for CloseSlot {
    fn drop(&mut self) {
        let mut caps = lock_caps(self.view.caps);
        let caps = &mut *caps;
        let (view, total, extra) = if self.draining {
            (
                &self.view.draining,
                &mut caps.draining_held,
                &mut caps.draining_extra,
            )
        } else {
            (
                &self.view.lingering,
                &mut caps.lingering_held,
                &mut caps.lingering_extra,
            )
        };
        view.fetch_sub(1, Ordering::SeqCst);
        *total = total.saturating_sub(1);
        if self.extra {
            *extra = extra.saturating_sub(1);
        }
    }
}

/// Each edge's default key in a [`LookupPool`].
static NEXT_VIEW: AtomicU64 = AtomicU64::new(0);

// ── Lookup pool ─────────────────────────────────────────────────────

/// A bounded pool of concurrent host name lookups, shared by the edges
/// given it and fair between them. A lookup holds a slot (and a blocking
/// thread) until the host resolver returns. Each edge is accounted by its
/// key ([`EdgeConfig::with_lookup_key`]: `fw` keys a block's edge by the
/// block's path, so a restarted block's view shares the account of
/// lookups its last view left running):
///
/// - one key holds at most `per_view` slots at once;
/// - every live key (an edge holding it) has one slot reserved: a key
///   already holding slots takes another only while a slot stays free for
///   each live key holding none, so hostile edges share what is left
///   after the reservations and an idle edge's first lookup runs at once;
/// - a freed slot goes to the keys waiting round-robin.
///
/// So one guest's lookup flood queues behind its own share and never
/// starves another's lookups, nor the runtime's blocking pool.
///
/// Clones share the pool.
#[derive(Clone)]
pub struct LookupPool(Arc<PoolInner>);

struct PoolInner {
    capacity: usize,
    per_view: usize,
    state: Mutex<PoolState>,
}

#[derive(Default)]
struct PoolState {
    running: usize,
    /// Slots held, by key.
    held: HashMap<String, usize>,
    /// Edges alive, by key.
    live: HashMap<String, usize>,
    waiting: BTreeMap<String, VecDeque<tokio::sync::oneshot::Sender<Permit>>>,
    /// The key served last, for round-robin.
    cursor: String,
}

impl PoolState {
    fn held(&self, key: &str) -> usize {
        self.held.get(key).copied().unwrap_or(0)
    }

    /// Whether `key` may take a slot now: one is free, its share has room,
    /// and — beyond its first — a slot stays free for every other live key
    /// holding none.
    fn may_take(&self, key: &str, capacity: usize, per_view: usize) -> bool {
        let held = self.held(key);
        if self.running >= capacity || held >= per_view {
            return false;
        }
        if held == 0 {
            return true;
        }
        let reserved = self
            .live
            .keys()
            .filter(|other| other.as_str() != key && self.held(other) == 0)
            .count();
        self.running + 1 + reserved <= capacity
    }

    fn take(&mut self, key: &str) {
        self.running += 1;
        *self.held.entry(key.to_string()).or_default() += 1;
    }

    fn give_back(&mut self, key: &str) {
        self.running = self.running.saturating_sub(1);
        if let Some(held) = self.held.get_mut(key) {
            *held = held.saturating_sub(1);
            if *held == 0 {
                self.held.remove(key);
            }
        }
    }
}

/// A slot of a [`LookupPool`]; dropping it frees the slot.
struct Permit {
    pool: LookupPool,
    key: String,
    live: bool,
}

/// An edge's presence in a [`LookupPool`] under its key: while it lives,
/// the key has a slot reserved.
struct Registration {
    pool: LookupPool,
    key: String,
}

impl Drop for Registration {
    fn drop(&mut self) {
        {
            let mut state = self.pool.lock();
            if let Some(live) = state.live.get_mut(&self.key) {
                *live -= 1;
                if *live == 0 {
                    state.live.remove(&self.key);
                }
            }
        }
        // A reservation freed may let another key take a slot.
        self.pool.dispatch();
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        if self.live {
            self.pool.release(&self.key);
        }
    }
}

impl std::fmt::Debug for LookupPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LookupPool")
            .field("capacity", &self.0.capacity)
            .field("per_view", &self.0.per_view)
            .finish()
    }
}

impl LookupPool {
    /// A pool of `capacity` concurrent lookups (at least 1), at most
    /// `per_view` of them for one edge (at least 1, at most `capacity`).
    pub fn new(capacity: usize, per_view: usize) -> Self {
        let capacity = capacity.max(1);
        Self(Arc::new(PoolInner {
            capacity,
            per_view: per_view.clamp(1, capacity),
            state: Mutex::default(),
        }))
    }

    /// The process-wide pool every edge uses by default: 32 concurrent
    /// lookups, 8 per edge.
    pub fn shared() -> Self {
        static SHARED: std::sync::OnceLock<LookupPool> = std::sync::OnceLock::new();
        SHARED.get_or_init(|| Self::new(32, 8)).clone()
    }

    /// How many lookups run at once.
    pub fn capacity(&self) -> usize {
        self.0.capacity
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PoolState> {
        self.0.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// How many slots one key may hold at once.
    pub fn per_view(&self) -> usize {
        self.0.per_view
    }

    /// Mark an edge under `key` alive (a slot reserved for it) until the
    /// registration drops.
    fn register(&self, key: &str) -> Registration {
        *self.lock().live.entry(key.to_string()).or_default() += 1;
        Registration {
            pool: self.clone(),
            key: key.to_string(),
        }
    }

    /// A slot for `key`: at once when it may take one and nothing of its
    /// own waits, else when one is handed to it.
    async fn acquire(&self, key: &str) -> Permit {
        let waiting = {
            let mut state = self.lock();
            let queued = state.waiting.get(key).is_some_and(|q| !q.is_empty());
            if !queued && state.may_take(key, self.0.capacity, self.0.per_view) {
                state.take(key);
                None
            } else {
                let (send, receive) = tokio::sync::oneshot::channel();
                state
                    .waiting
                    .entry(key.to_string())
                    .or_default()
                    .push_back(send);
                Some(receive)
            }
        };
        match waiting {
            None => Permit {
                pool: self.clone(),
                key: key.to_string(),
                live: true,
            },
            // The pool outlives every waiter it holds a sender for.
            Some(receive) => match receive.await {
                Ok(permit) => permit,
                Err(_) => std::future::pending().await,
            },
        }
    }

    fn release(&self, key: &str) {
        self.lock().give_back(key);
        self.dispatch();
    }

    /// Hand free slots to waiting keys, round-robin from the last served.
    fn dispatch(&self) {
        loop {
            let (key, send) = {
                let mut state = self.lock();
                let (capacity, per_view) = (self.0.capacity, self.0.per_view);
                let eligible = |state: &PoolState, key: &str| {
                    state.waiting.get(key).is_some_and(|q| !q.is_empty())
                        && state.may_take(key, capacity, per_view)
                };
                let after: Vec<String> = state
                    .waiting
                    .keys()
                    .filter(|key| key.as_str() > state.cursor.as_str())
                    .chain(
                        state
                            .waiting
                            .keys()
                            .filter(|key| key.as_str() <= state.cursor.as_str()),
                    )
                    .cloned()
                    .collect();
                let Some(key) = after.into_iter().find(|key| eligible(&state, key)) else {
                    return;
                };
                let queue = state.waiting.get_mut(&key).expect("eligible");
                let send = queue.pop_front().expect("eligible");
                if queue.is_empty() {
                    state.waiting.remove(&key);
                }
                state.cursor = key.clone();
                state.take(&key);
                (key, send)
            };
            let permit = Permit {
                pool: self.clone(),
                key: key.clone(),
                live: true,
            };
            if let Err(mut permit) = send.send(permit) {
                // The waiter gave up: the slot is free again.
                permit.live = false;
                self.lock().give_back(&key);
            }
        }
    }
}

// ── Resolver ────────────────────────────────────────────────────────

/// Names the resolver remembers, oldest forgotten first.
const RESOLVE_CACHE: usize = 256;
/// How long a remembered answer stands.
const RESOLVE_TTL: Duration = Duration::from_secs(60);
/// How long a definitive "no such name" (or an empty answer) stands. A
/// lookup that timed out or failed otherwise is never remembered.
const NEGATIVE_TTL: Duration = Duration::from_secs(5);

/// Host name lookups that never park a reader: `resolve/{name}` answers
/// what is known now and starts a lookup otherwise; `resolve/{name}/ready`
/// parks until it is done. At most `budget` are pending at once (beyond:
/// `ResourceLimit`), each run in the [`LookupPool`]. Answers are cached,
/// bounded.
struct Resolver {
    runtime: Handle,
    names: BTreeMap<String, Vec<String>>,
    timeout: Duration,
    pool: LookupPool,
    /// The edge's account in the pool, and its reservation there.
    key: String,
    _registration: Registration,
    budget: usize,
    /// What resolves a name in place of the host resolver (tests).
    double: Option<ResolverDouble>,
    state: Mutex<ResolverState>,
}

/// A pending lookup's outcome, once done: the addresses (empty: none).
type Outcome = tokio::sync::watch::Receiver<Option<Vec<String>>>;

#[derive(Default)]
struct ResolverState {
    /// Name → when it stops standing, and the addresses (empty: unknown).
    done: HashMap<String, (Instant, Vec<String>)>,
    order: VecDeque<String>,
    pending: HashMap<String, Outcome>,
}

/// Whether a host resolver's error says the name does not exist (or has
/// no address) — `EAI_NONAME`, `EAI_NODATA` — rather than that the lookup
/// failed. The standard library reports `getaddrinfo` errors by their
/// `gai_strerror` text only, so this reads it.
fn definitive_negative(e: &io::Error) -> bool {
    let text = e.to_string().to_ascii_lowercase();
    // glibc, BSD and macOS ("... not known", "No address associated with
    // hostname"), musl ("Name does not resolve"), Windows ("No such host").
    [
        "not known",
        "no address associated",
        "does not resolve",
        "no such host",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

impl Resolver {
    fn lock(&self) -> std::sync::MutexGuard<'_, ResolverState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The answer, when one is known without a lookup: static names,
    /// literals, and cache entries still standing.
    fn known(&self, name: &str) -> Option<Option<Vec<String>>> {
        if let Some(addrs) = self.names.get(name) {
            return Some(Some(addrs.clone()));
        }
        if name.parse::<IpAddr>().is_ok() {
            return Some(Some(vec![name.to_string()]));
        }
        let state = self.lock();
        let (until, addrs) = state.done.get(name)?;
        (Instant::now() < *until).then(|| (!addrs.is_empty()).then(|| addrs.clone()))
    }

    fn resolve(self: &Arc<Self>, name: &str) -> Result<Option<Vec<String>>, Error> {
        match self.known(name) {
            Some(answer) => Ok(answer),
            None => self.start(name).map(|_| None),
        }
    }

    fn ready(self: &Arc<Self>, name: &str) -> DetachedFuture<Option<Vec<String>>> {
        if let Some(answer) = self.known(name) {
            return Box::pin(async move { Ok(Some(answer.unwrap_or_default())) });
        }
        let started = self.start(name);
        Box::pin(async move {
            let mut outcome = started?;
            // A dropped sender (the runtime shut down) ends the wait too.
            let found = outcome
                .wait_for(Option::is_some)
                .await
                .ok()
                .and_then(|found| found.clone());
            Ok(Some(found.unwrap_or_default()))
        })
    }

    /// Start a lookup of `name` unless one is pending; its outcome.
    /// `ResourceLimit` when the budget of pending lookups is spent.
    fn start(self: &Arc<Self>, name: &str) -> Result<Outcome, Error> {
        let mut state = self.lock();
        if let Some(pending) = state.pending.get(name) {
            return Ok(pending.clone());
        }
        if state.pending.len() >= self.budget {
            return Err(Error::resource_limit(format!(
                "lookup budget of {} exhausted",
                self.budget
            )));
        }
        let (done, receiver) = tokio::sync::watch::channel(None);
        state.pending.insert(name.to_string(), receiver.clone());
        drop(state);
        let (this, name) = (self.clone(), name.to_string());
        self.runtime.spawn(async move {
            let found = this.look_up(&name).await;
            let mut state = this.lock();
            state.pending.remove(&name);
            let addrs = match found {
                Some(addrs) => {
                    let ttl = if addrs.is_empty() {
                        NEGATIVE_TTL
                    } else {
                        RESOLVE_TTL
                    };
                    if state
                        .done
                        .insert(name.clone(), (Instant::now() + ttl, addrs.clone()))
                        .is_none()
                    {
                        state.order.push_back(name);
                    }
                    while state.order.len() > RESOLVE_CACHE {
                        if let Some(oldest) = state.order.pop_front() {
                            state.done.remove(&oldest);
                        }
                    }
                    addrs
                }
                // Timed out or failed: answered empty, never remembered.
                None => Vec::new(),
            };
            drop(state);
            let _ = done.send(Some(addrs));
        });
        Ok(receiver)
    }

    /// One host lookup through the pool: the addresses, empty for a name
    /// that definitively does not exist, `None` when it timed out or
    /// failed. The pool slot is held until the host resolver returns, so
    /// a lookup that outlives its timeout still counts.
    async fn look_up(&self, name: &str) -> Option<Vec<String>> {
        // One deadline for the wait on a pool slot and the lookup itself.
        let deadline = tokio::time::Instant::now() + self.timeout;
        let permit = tokio::time::timeout_at(deadline, self.pool.acquire(&self.key))
            .await
            .ok()?;
        let query = name.to_string();
        let double = self.double.clone();
        let task = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            match double {
                Some(double) => (double.0)(&query),
                None => std::net::ToSocketAddrs::to_socket_addrs(&(query.as_str(), 0u16))
                    .map(|addrs| addrs.collect::<Vec<_>>()),
            }
        });
        match tokio::time::timeout_at(deadline, task).await {
            Ok(Ok(Ok(addrs))) => {
                let mut found: Vec<String> = Vec::new();
                for addr in addrs {
                    let ip = addr.ip().to_string();
                    if !found.contains(&ip) {
                        found.push(ip);
                    }
                }
                Some(found)
            }
            Ok(Ok(Err(e))) if definitive_negative(&e) => Some(Vec::new()),
            _ => None,
        }
    }

    /// Resolve `host` for a connect: at once when known, else through a
    /// started lookup (`ResourceLimit` beyond the budget).
    fn connect_target(self: &Arc<Self>, host: &str) -> Result<Target, Error> {
        let addrs = |names: Vec<String>| names.iter().filter_map(|a| a.parse().ok()).collect();
        match self.known(host) {
            Some(answer) => Ok(Target::Known(addrs(answer.unwrap_or_default()))),
            None => Ok(Target::Pending(self.start(host)?)),
        }
    }
}

/// Where a connect goes: addresses known now, or a lookup's outcome.
enum Target {
    Known(Vec<IpAddr>),
    Pending(Outcome),
}

impl Target {
    async fn addrs(self) -> Vec<IpAddr> {
        match self {
            Target::Known(addrs) => addrs,
            Target::Pending(mut outcome) => outcome
                .wait_for(Option::is_some)
                .await
                .ok()
                .and_then(|found| found.clone())
                .unwrap_or_default()
                .iter()
                .filter_map(|a| a.parse().ok())
                .collect(),
        }
    }
}

// ── The host's own addresses ────────────────────────────────────────

/// How long the edge remembers whether an address is the host's own.
const HOST_ADDR_TTL: Duration = Duration::from_secs(5);

/// What an edge without host loopback refuses: loopback, unspecified, and
/// the host's own interface addresses, in every form embedding them
/// (IPv4-mapped, -compatible, NAT64, 6to4). Whether an address is the
/// host's own is asked of the host when used — it is when a socket can
/// bind it — and remembered briefly; on a host that binds addresses it
/// does not hold (Linux's `ip_nonlocal_bind`, detected per family when the
/// edge is built by binding a documentation address of each), the host's
/// interfaces are enumerated instead, as often. Residual: in that mode an
/// address the host answers only through a local route (Linux AnyIP,
/// `ip route add local ...`), with no interface address, is not seen as
/// the host's (reading the local routing table needs netlink); without
/// non-local bind such an address binds, and is refused.
struct HostAddrs {
    enabled: bool,
    admitted: BTreeSet<IpAddr>,
    /// Binding says nothing for this family (IPv4, IPv6): enumerate.
    nonlocal_bind: (bool, bool),
    seen: Mutex<HashMap<IpAddr, (Instant, bool)>>,
    interfaces: Mutex<Option<(Instant, BTreeSet<IpAddr>)>>,
}

impl HostAddrs {
    fn new(enabled: bool, admitted: BTreeSet<IpAddr>) -> Self {
        // Each family has its own switch (`net.ipv4.ip_nonlocal_bind`,
        // `net.ipv6.ip_nonlocal_bind`): probe a documentation address of
        // each, which no host holds.
        let binds =
            |ip: IpAddr| enabled && std::net::UdpSocket::bind(SocketAddr::new(ip, 0)).is_ok();
        let nonlocal_bind = (
            binds(IpAddr::from([192, 0, 2, 1])),
            binds(IpAddr::from([0x2001, 0xdb8, 0, 0, 0, 0, 0, 1])),
        );
        Self {
            enabled,
            admitted,
            nonlocal_bind,
            seen: Mutex::default(),
            interfaces: Mutex::default(),
        }
    }

    /// Whether an outbound packet to `ip` would reach the host itself.
    fn refuses(&self, ip: IpAddr) -> bool {
        if !self.enabled {
            return false;
        }
        if crate::schema::is_local_ip(ip) {
            return true;
        }
        let ip = ip.to_canonical();
        let mut forms = vec![ip];
        if let IpAddr::V6(v6) = ip {
            forms.extend(crate::schema::embedded_v4(v6).map(IpAddr::V4));
        }
        forms
            .into_iter()
            .any(|ip| !self.admitted.contains(&ip) && self.is_own(ip))
    }

    fn is_own(&self, ip: IpAddr) -> bool {
        let enumerate = match ip {
            IpAddr::V4(_) => self.nonlocal_bind.0,
            IpAddr::V6(_) => self.nonlocal_bind.1,
        };
        if enumerate {
            let mut interfaces = self.interfaces.lock().unwrap_or_else(|e| e.into_inner());
            let fresh = interfaces
                .as_ref()
                .is_some_and(|(at, _)| at.elapsed() < HOST_ADDR_TTL);
            if !fresh {
                *interfaces = Some((Instant::now(), interface_addrs()));
            }
            return interfaces
                .as_ref()
                .is_some_and(|(_, addrs)| addrs.contains(&ip));
        }
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, own)) = seen.get(&ip) {
            if at.elapsed() < HOST_ADDR_TTL {
                return *own;
            }
        }
        let own = std::net::UdpSocket::bind(SocketAddr::new(ip, 0)).is_ok();
        if seen.len() >= RESOLVE_CACHE {
            seen.clear();
        }
        seen.insert(ip, (Instant::now(), own));
        own
    }
}

/// The addresses of the host's interfaces (`getifaddrs`).
#[cfg(unix)]
fn interface_addrs() -> BTreeSet<IpAddr> {
    let mut found = BTreeSet::new();
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `getifaddrs` fills `head` with a list `freeifaddrs` frees.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return found;
    }
    let mut at = head;
    while !at.is_null() {
        // SAFETY: `at` is a node of the list `getifaddrs` returned, alive
        // until `freeifaddrs`; its address, when set, is a `sockaddr` of
        // the family it names.
        unsafe {
            let ifa = &*at;
            if !ifa.ifa_addr.is_null() {
                match i32::from((*ifa.ifa_addr).sa_family) {
                    libc::AF_INET => {
                        let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                        found.insert(IpAddr::V4(std::net::Ipv4Addr::from(u32::from_be(
                            sin.sin_addr.s_addr,
                        ))));
                    }
                    libc::AF_INET6 => {
                        let sin6 = &*(ifa.ifa_addr as *const libc::sockaddr_in6);
                        found.insert(IpAddr::V6(std::net::Ipv6Addr::from(sin6.sin6_addr.s6_addr)));
                    }
                    _ => {}
                }
            }
            at = ifa.ifa_next;
        }
    }
    // SAFETY: `head` came from a successful `getifaddrs`.
    unsafe { libc::freeifaddrs(head) };
    found
}

/// The host's interface addresses, where they cannot be enumerated: none
/// (binding decides).
#[cfg(not(unix))]
fn interface_addrs() -> BTreeSet<IpAddr> {
    BTreeSet::new()
}

fn io_error(e: io::Error) -> Error {
    match e.kind() {
        io::ErrorKind::AddrInUse => Error::conflict(e.to_string()),
        io::ErrorKind::AddrNotAvailable => Error::invalid_argument(e.to_string()),
        io::ErrorKind::PermissionDenied => Error::permission_denied(e.to_string()),
        io::ErrorKind::WouldBlock => Error::overloaded(e.to_string()),
        _ => Error::Io(e),
    }
}

fn reason(e: &io::Error) -> Reason {
    match e.kind() {
        io::ErrorKind::ConnectionRefused => Reason::Refused,
        io::ErrorKind::TimedOut => Reason::Timeout,
        io::ErrorKind::PermissionDenied => Reason::Denied,
        _ => Reason::Unreachable,
    }
}

/// The socket address to bind: an address literal (or `localhost`, or
/// every address when absent).
fn bind_addr(addr: &Option<String>, port: u16) -> Result<SocketAddr, Error> {
    let ip = match addr.as_deref() {
        None => IpAddr::from([0, 0, 0, 0]),
        Some("localhost") => IpAddr::from([127, 0, 0, 1]),
        Some(addr) => addr.parse().map_err(|_| {
            Error::invalid_argument(format!("'{addr}' is not a local address literal"))
        })?,
    };
    Ok(SocketAddr::new(ip, port))
}

/// The host's end of a pumped connection: finished (not reset) when both
/// pump tasks are done, so the guest still drains what arrived.
struct HostEnd(DuplexStream);

impl Drop for HostEnd {
    fn drop(&mut self) {
        self.0.finish();
    }
}

/// What a host socket's descriptors (the control's, the two pump
/// halves') share.
struct SocketState {
    /// `linger` is positive: the socket's last close may block.
    lingering: AtomicBool,
    /// The guest closed the connection.
    closed: AtomicBool,
    /// The close found no drain place: abortive (linger 0), the writer
    /// stops at once.
    abort: AtomicBool,
    /// The places among the view's (and process's) closes the close holds,
    /// freed when the last descriptor goes.
    slots: Mutex<Vec<CloseSlot>>,
    closing: Arc<Closing>,
    /// The host's end of the guest's stream: what it holds the guest sent
    /// and the writer has not yet taken.
    pipe: Weak<HostEnd>,
    /// The writer holds a chunk it has not finished writing.
    in_flight: AtomicBool,
    runtime: Handle,
    /// The socket's local address, and whether its drain was cut off: the
    /// state goes when the socket's last descriptor has, so its drop
    /// records the cut (`CUT_DRAINS`).
    #[cfg(test)]
    local: Option<SocketAddr>,
    #[cfg(test)]
    cut: AtomicBool,
}

#[cfg(test)]
impl Drop for SocketState {
    fn drop(&mut self) {
        if let (true, Some(local)) = (self.cut.load(Ordering::SeqCst), self.local) {
            CUT_DRAINS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(local);
        }
    }
}

impl SocketState {
    /// Whether the guest sent bytes not yet handed to the host socket.
    fn unsent(&self) -> bool {
        self.in_flight.load(Ordering::SeqCst)
            || self
                .pipe
                .upgrade()
                .is_some_and(|pipe| pipe.0.readiness().readable_bytes > 0)
    }
}

/// A host socket's controls; dropping it stops the socket's reader.
struct EdgeControl {
    socket: Option<std::net::TcpStream>,
    stop: CancelToken,
    state: Arc<SocketState>,
}

/// Lingering closes run on a blocking thread, and closes beyond the
/// bounds are abortive (counted for tests).
#[cfg(test)]
static OFF_WORKER_DROPS: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
static ABORTIVE_CLOSES: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
static LINGER_TURNED_OFF: AtomicUsize = AtomicUsize::new(0);
/// The local addresses of host sockets whose drain was cut off, recorded
/// once the socket's last descriptor went (so a test waits for exactly
/// its own socket, whatever else runs).
#[cfg(test)]
static CUT_DRAINS: Mutex<Vec<SocketAddr>> = Mutex::new(Vec::new());

/// Drop `held` — a descriptor of a host socket — where a lingering close
/// cannot block a runtime worker: on a blocking thread once the guest
/// closed it with `linger` set (before, the control's descriptor is still
/// open, so this one is not the last).
fn drop_socket<T: Send + 'static>(held: T, state: &Arc<SocketState>) {
    if state.closed.load(Ordering::SeqCst) && state.lingering.load(Ordering::SeqCst) {
        let keep = state.clone();
        state.runtime.spawn_blocking(move || {
            #[cfg(test)]
            OFF_WORKER_DROPS.fetch_add(1, Ordering::SeqCst);
            drop(held);
            drop(keep);
        });
    } else {
        drop(held);
    }
}

/// A validated non-negative integer option value.
fn count(value: &Value) -> Option<u64> {
    match value {
        Value::Integer(n) => u64::try_from(*n).ok(),
        Value::Unsigned(n) => Some(*n),
        _ => None,
    }
}

impl Control for EdgeControl {
    /// Every option the profile defines is applied to the host socket:
    /// `nodelay` (`TCP_NODELAY`), `keepalive` (`SO_KEEPALIVE`), `rcvbuf`
    /// and `sndbuf` (`SO_RCVBUF`/`SO_SNDBUF`, which the host may round or
    /// double), `linger` (`SO_LINGER`; Null turns it off). A value the host
    /// refuses fails the write. A connect's options at their defaults are
    /// not applied ([`Conn::open`](crate::cells::Conn::open)), so default
    /// buffers stay autotuned.
    fn set_option(&self, key: &str, value: &Value) -> Result<(), Error> {
        let Some(socket) = &self.socket else {
            return Ok(());
        };
        let socket = socket2::SockRef::from(socket);
        let size = |value: &Value| {
            count(value)
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| Error::invalid_argument(format!("{key}: not a byte count")))
        };
        match (key, value) {
            ("nodelay", Value::Bool(on)) => socket.set_tcp_nodelay(*on),
            ("keepalive", Value::Bool(on)) => socket.set_keepalive(*on),
            ("rcvbuf", value) => socket.set_recv_buffer_size(size(value)?),
            ("sndbuf", value) => socket.set_send_buffer_size(size(value)?),
            ("linger", Value::Null) => {
                let set = socket.set_linger(None);
                self.state.lingering.store(false, Ordering::SeqCst);
                set
            }
            ("linger", value) => {
                let seconds = count(value)
                    .filter(|s| *s <= crate::schema::MAX_LINGER)
                    .ok_or_else(|| {
                        Error::invalid_argument(format!(
                            "linger: not a number of seconds in 0..={}",
                            crate::schema::MAX_LINGER
                        ))
                    })?;
                // Marked before it applies: a close racing this is off
                // the worker either way.
                self.state.lingering.store(seconds > 0, Ordering::SeqCst);
                socket.set_linger(Some(Duration::from_secs(seconds)))
            }
            _ => return Err(Error::invalid_argument(format!("unknown option '{key}'"))),
        }
        .map_err(Error::Io)
    }
}

impl Drop for EdgeControl {
    /// The guest closed. A close with bytes the guest sent still in its
    /// pipe takes a drain place among the view's and the process's; one
    /// that finds none is abortive — linger 0, the unsent bytes dropped,
    /// the peer reset. A close with nothing left to send closes as any
    /// socket does: the kernel delivers what it queued, then FIN, holding
    /// no place. A lingering close takes a lingering place; without one,
    /// linger is turned off (the kernel still delivers in the background)
    /// rather than holding another thread. So closes never hold more than
    /// the bounds, and a peer is reset only when bytes were dropped.
    fn drop(&mut self) {
        let socket = self.socket.take();
        if let Some(held) = &socket {
            let mut slots = self.state.slots.lock().unwrap_or_else(|e| e.into_inner());
            if self.state.lingering.load(Ordering::SeqCst) {
                match self.state.closing.take(false) {
                    Some(slot) => slots.push(slot),
                    None => {
                        let _ = socket2::SockRef::from(held).set_linger(None);
                        self.state.lingering.store(false, Ordering::SeqCst);
                        #[cfg(test)]
                        LINGER_TURNED_OFF.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
            if self.state.unsent() {
                match self.state.closing.take(true) {
                    Some(slot) => slots.push(slot),
                    None => {
                        self.state.abort.store(true, Ordering::SeqCst);
                        let _ = socket2::SockRef::from(held).set_linger(Some(Duration::ZERO));
                        self.state.lingering.store(false, Ordering::SeqCst);
                        #[cfg(test)]
                        ABORTIVE_CLOSES.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
        }
        self.state.closed.store(true, Ordering::SeqCst);
        self.stop.cancel();
        if let Some(socket) = socket {
            drop_socket(socket, &self.state);
        }
    }
}

/// Pump a host socket into a stream pair; the guest's end, its local
/// address and its controls. Must run inside the runtime.
fn terminate(
    tcp: TcpStream,
    capacity: usize,
    drain: Duration,
    closing: &Arc<Closing>,
) -> io::Result<(DuplexStream, String, Arc<dyn Control>)> {
    let local = tcp.local_addr()?.to_string();
    let socket = tcp.into_std()?;
    let control = socket.try_clone()?;
    let tcp = TcpStream::from_std(socket)?;
    let (guest, host) = DuplexStream::pair(capacity).map_err(io::Error::other)?;
    let stop = CancelToken::new();
    let host = Arc::new(HostEnd(host));
    let chunk = capacity.min(16 * 1024);
    let (mut rx, mut tx) = tcp.into_split();
    let state = Arc::new(SocketState {
        lingering: AtomicBool::new(false),
        closed: AtomicBool::new(false),
        abort: AtomicBool::new(false),
        slots: Mutex::default(),
        closing: closing.clone(),
        pipe: Arc::downgrade(&host),
        in_flight: AtomicBool::new(false),
        runtime: Handle::current(),
        #[cfg(test)]
        local: local.parse().ok(),
        #[cfg(test)]
        cut: AtomicBool::new(false),
    });

    // Socket → guest. Parks on the guest's room (backpressure), stops when
    // the guest closes (the control drops) or the peer finishes.
    let (to_guest, until) = (host.clone(), stop.clone());
    let shared = state.clone();
    tokio::spawn(async move {
        let mut buf = vec![0; chunk];
        let never = CancelToken::new();
        loop {
            tokio::select! {
                _ = until.cancelled() => break,
                read = rx.read(&mut buf) => match read {
                    Ok(0) => {
                        to_guest.0.shutdown_write();
                        break;
                    }
                    Ok(n) => {
                        if to_guest.0.write(&buf[..n], &never).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        to_guest.0.close();
                        break;
                    }
                },
            }
        }
        drop_socket(rx, &shared);
    });
    // Guest → socket. Drains everything the guest sent, then the write
    // half drops, sending FIN. Once the guest closes (the control drops),
    // the drain is bounded — in time (a peer that stopped reading cannot
    // hold the task, and the socket, forever) and in number (a close with
    // no drain place is abortive and stops at once). A drain cut off with
    // bytes unsent drops them, so it resets the peer (linger 0, and no
    // FIN): the peer never mistakes the cut stream for a whole one.
    let closed = stop.clone();
    let shared = state.clone();
    tokio::spawn(async move {
        let never = CancelToken::new();
        let deadline = async {
            closed.cancelled().await;
            if !shared.abort.load(Ordering::SeqCst) {
                tokio::time::sleep(drain).await;
            }
        };
        tokio::pin!(deadline);
        let mut cut = false;
        loop {
            let bytes = tokio::select! {
                _ = &mut deadline => {
                    cut = shared.unsent();
                    break;
                }
                read = host.0.read(chunk, &never) => match read {
                    Ok(bytes) if bytes.is_empty() => break,
                    Ok(bytes) => {
                        // Unsent until written: a close now drains it.
                        shared.in_flight.store(true, Ordering::SeqCst);
                        bytes
                    }
                    Err(_) => break,
                },
            };
            let written = tokio::select! {
                _ = &mut deadline => {
                    cut = true;
                    break;
                }
                written = tx.write_all(&bytes) => written,
            };
            shared.in_flight.store(false, Ordering::SeqCst);
            if written.is_err() {
                host.0.close();
                break;
            }
        }
        if cut {
            // Linger 0 makes the last close a reset; `forget` skips the
            // write half's shutdown (its FIN), closing with the read half.
            let _ = socket2::SockRef::from(tx.as_ref()).set_linger(Some(Duration::ZERO));
            shared.lingering.store(false, Ordering::SeqCst);
            #[cfg(test)]
            shared.cut.store(true, Ordering::SeqCst);
            tx.forget();
        } else {
            drop_socket(tx, &shared);
        }
    });
    Ok((
        guest,
        local,
        Arc::new(EdgeControl {
            socket: Some(control),
            stop,
            state,
        }),
    ))
}

async fn accept_loop(
    listener: tokio::net::TcpListener,
    cell: Weak<Listener>,
    capacity: usize,
    drain: Duration,
    closing: Arc<Closing>,
) {
    loop {
        let Some(live) = cell.upgrade() else { return };
        if !live.room().await {
            return;
        }
        drop(live);
        let (tcp, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(_) => {
                tokio::time::sleep(BACKOFF).await;
                continue;
            }
        };
        let Some(live) = cell.upgrade() else { return };
        if let Ok((stream, local, control)) = terminate(tcp, capacity, drain, &closing) {
            // A full or closed backlog drops it: the peer sees a reset.
            let _ = live.offer(Incoming {
                stream,
                local,
                remote: peer.to_string(),
                control: Some(control),
            });
        }
    }
}

impl Backend for EdgeBackend {
    fn interfaces(&self) -> Value {
        Value::Map(
            self.config
                .interfaces
                .iter()
                .map(|(name, addrs)| {
                    let mtu = if name == "lo" { 65_536 } else { 1_500 };
                    (name.clone(), interface(addrs, mtu, true))
                })
                .collect(),
        )
    }

    fn names(&self) -> BTreeMap<String, Vec<String>> {
        self.config.names.clone()
    }

    fn resolve(&self, name: &str) -> Result<Option<Vec<String>>, Error> {
        self.resolver.resolve(name)
    }

    fn resolve_ready(&self, name: &str) -> DetachedFuture<Option<Vec<String>>> {
        self.resolver.ready(name)
    }

    fn listen(
        &self,
        request: &ListenRequest,
        backlog: usize,
        limits: &Limits,
    ) -> Result<Arc<Listener>, Error> {
        let addr = bind_addr(&request.addr, request.port)?;
        let socket = std::net::TcpListener::bind(addr).map_err(io_error)?;
        socket.set_nonblocking(true).map_err(Error::Io)?;
        let local = socket.local_addr().map_err(Error::Io)?;
        let listener = {
            let _entered = self.runtime.enter();
            tokio::net::TcpListener::from_std(socket).map_err(Error::Io)?
        };
        let cell = Arc::new(Listener::new(local.to_string(), true, backlog));
        let task = self.runtime.spawn(accept_loop(
            listener,
            Arc::downgrade(&cell),
            limits.stream_capacity,
            self.config.close_drain,
            self.closing.clone(),
        ));
        cell.on_close(Box::new(move || task.abort()));
        Ok(cell)
    }

    /// The connect runs as a task that is abandoned — its host socket
    /// dropped — the moment the connection is closed, so a guest that
    /// connects and closes in a loop holds no host sockets beyond its
    /// [`Limits::connecting`] budget. A name that needs a lookup is
    /// refused at once beyond the lookup budget.
    fn connect(
        &self,
        request: &ConnectRequest,
        conn: Arc<Conn>,
        limits: &Limits,
    ) -> Result<(), Error> {
        let target = self.resolver.connect_target(&request.to.host)?;
        let to = request.to.clone();
        let connect_timeout = self.config.connect_timeout;
        let capacity = limits.stream_capacity;
        let (host, drain) = (self.host.clone(), self.config.close_drain);
        let closing = self.closing.clone();
        let closed = conn.closed();
        self.runtime.spawn(async move {
            let attempt = async {
                let mut addrs = target.addrs().await;
                let mut failure = Reason::Unreachable;
                let before = addrs.len();
                addrs.retain(|ip| !host.refuses(*ip));
                if addrs.len() < before {
                    failure = Reason::Denied;
                }
                // One deadline for every address tried: a name with many
                // black-holed addresses holds its connecting place no
                // longer than one.
                let deadline = tokio::time::Instant::now() + connect_timeout;
                for ip in addrs {
                    let attempt =
                        tokio::time::timeout_at(deadline, TcpStream::connect((ip, to.port))).await;
                    match attempt {
                        Err(_) => failure = Reason::Timeout,
                        Ok(Err(e)) => failure = reason(&e),
                        Ok(Ok(tcp)) => match terminate(tcp, capacity, drain, &closing) {
                            Ok((stream, local, control)) => {
                                let remote = SocketAddr::new(ip, to.port).to_string();
                                return conn.open(stream, local, Some(remote), Some(control));
                            }
                            Err(e) => failure = reason(&e),
                        },
                    }
                }
                conn.fail(failure);
            };
            // Closed first: the attempt (and its socket) is dropped.
            tokio::select! {
                biased;
                _ = closed.cancelled() => {}
                _ = attempt => {}
            }
        });
        Ok(())
    }

    fn bind(&self, request: &BindRequest, limits: &Limits) -> Result<Arc<Socket>, Error> {
        let addr = bind_addr(&request.addr, request.port)?;
        let socket = std::net::UdpSocket::bind(addr).map_err(io_error)?;
        socket.set_nonblocking(true).map_err(Error::Io)?;
        let local = socket.local_addr().map_err(Error::Io)?;
        // Sends go through a clone of the plain socket: a non-blocking send
        // is refused only when the host's buffer is full, whatever the
        // runtime has polled.
        let plain = socket.try_clone().map_err(Error::Io)?;
        let socket = {
            let _entered = self.runtime.enter();
            Arc::new(UdpSocket::from_std(socket).map_err(Error::Io)?)
        };
        let sender = Arc::new(EdgeSender {
            plain: Arc::new(plain),
            socket: socket.clone(),
            runtime: self.runtime.clone(),
            names: self.config.names.clone(),
            host: self.host.clone(),
        });
        let cell = Arc::new(Socket::new(
            local.to_string(),
            limits.datagram_queue,
            limits.datagram_bytes,
            sender,
        ));
        let weak = Arc::downgrade(&cell);
        let task = self.runtime.spawn(async move {
            let mut buf = vec![0; 65_536];
            loop {
                match socket.recv_from(&mut buf).await {
                    Ok((n, from)) => {
                        let Some(cell) = weak.upgrade() else { return };
                        cell.deliver(Datagram {
                            from: from.to_string(),
                            bytes: buf[..n].to_vec(),
                        });
                    }
                    Err(_) => tokio::time::sleep(BACKOFF).await,
                }
            }
        });
        cell.on_close(Box::new(move || task.abort()));
        Ok(cell)
    }
}

struct EdgeSender {
    plain: Arc<std::net::UdpSocket>,
    socket: Arc<UdpSocket>,
    runtime: Handle,
    names: BTreeMap<String, Vec<String>>,
    host: Arc<HostAddrs>,
}

impl EdgeSender {
    /// Where a datagram to `host` goes, without a lookup: an address
    /// literal or a static name. Anything else is `InvalidArgument` — a
    /// guest resolves first (`resolve/{name}`), as `sendto(2)` takes an
    /// address; a send never parks on DNS.
    fn destination(&self, host: &str) -> Result<Option<IpAddr>, Error> {
        let ip = match host.parse::<IpAddr>() {
            Ok(ip) => Some(ip),
            Err(_) => match self.names.get(host) {
                Some(addrs) => addrs.iter().find_map(|a| a.parse().ok()),
                None => {
                    return Err(Error::invalid_argument(format!(
                        "send to '{host}': a datagram goes to an address literal \
                         (resolve the name first)"
                    )))
                }
            },
        };
        if ip.is_some_and(|ip| self.host.refuses(ip)) {
            // Worded as any policy refusal: the guest learns no more of
            // the host's addresses than that this one is refused.
            return Err(Error::permission_denied(format!(
                "policy refuses a datagram to {host}"
            )));
        }
        Ok(ip)
    }
}

impl Sender for EdgeSender {
    fn send(&self, to: Endpoint, bytes: Vec<u8>) -> DetachedFuture<()> {
        let destination = self.destination(&to.host);
        let socket = self.plain.clone();
        Box::pin(async move {
            let Some(ip) = destination? else {
                return Ok(());
            };
            match socket.send_to(&bytes, SocketAddr::new(ip, to.port)) {
                Ok(_) => Ok(()),
                Err(e) => match io_error(e) {
                    e @ (Error::Overloaded { .. } | Error::PermissionDenied { .. }) => Err(e),
                    // Unreachable destinations drop, as UDP drops.
                    _ => Ok(()),
                },
            }
        })
    }

    fn writable(&self) -> DetachedFuture<()> {
        let socket = self.socket.clone();
        let task = self.runtime.spawn(async move { socket.writable().await });
        Box::pin(async move {
            task.await
                .map_err(|e| Error::cancelled(e.to_string()))?
                .map_err(Error::Io)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use structfs_core_store::{DetachedReader, DetachedWriter, Path, Record};

    async fn write<S: DetachedWriter>(s: &mut S, p: &str, v: Value) -> Result<Path, Error> {
        s.write_detached(&Path::parse(p).unwrap(), Record::parsed(v))
            .await
    }

    async fn read<S: DetachedReader>(s: &mut S, p: &str) -> Option<Value> {
        s.read_detached(&Path::parse(p).unwrap())
            .await
            .unwrap()
            .map(|r| r.as_value().unwrap().clone())
    }

    #[test]
    fn errors_map_to_the_taxonomy() {
        let kinds = [
            (io::ErrorKind::AddrInUse, "Conflict"),
            (io::ErrorKind::AddrNotAvailable, "InvalidArgument"),
            (io::ErrorKind::PermissionDenied, "PermissionDenied"),
            (io::ErrorKind::WouldBlock, "Overloaded"),
            (io::ErrorKind::Other, "Io"),
        ];
        for (kind, name) in kinds {
            let mapped = io_error(io::Error::from(kind));
            let got = match mapped {
                Error::Conflict { .. } => "Conflict",
                Error::InvalidArgument { .. } => "InvalidArgument",
                Error::PermissionDenied { .. } => "PermissionDenied",
                Error::Overloaded { .. } => "Overloaded",
                Error::Io(_) => "Io",
                _ => "other",
            };
            assert_eq!(got, name, "{kind:?}");
        }
        for (kind, expected) in [
            (io::ErrorKind::ConnectionRefused, Reason::Refused),
            (io::ErrorKind::TimedOut, Reason::Timeout),
            (io::ErrorKind::PermissionDenied, Reason::Denied),
            (io::ErrorKind::HostUnreachable, Reason::Unreachable),
        ] {
            assert_eq!(reason(&io::Error::from(kind)), expected);
        }
        assert!(bind_addr(&Some("web".into()), 1).is_err());
        assert_eq!(
            bind_addr(&Some("localhost".into()), 1).unwrap().to_string(),
            "127.0.0.1:1"
        );
        assert_eq!(bind_addr(&None, 2).unwrap().to_string(), "0.0.0.0:2");
    }

    /// Every option reaches the host socket: set through the control,
    /// read back from the socket itself on loopback.
    #[test]
    fn every_option_is_applied_to_the_host_socket() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let socket = std::net::TcpStream::connect(server.local_addr().unwrap()).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let control = EdgeControl {
            socket: Some(socket.try_clone().unwrap()),
            stop: CancelToken::new(),
            state: Arc::new(SocketState {
                lingering: AtomicBool::new(false),
                closed: AtomicBool::new(false),
                abort: AtomicBool::new(false),
                slots: Mutex::default(),
                closing: Closing::new(1, 1),
                pipe: Weak::new(),
                in_flight: AtomicBool::new(false),
                runtime: runtime.handle().clone(),
                local: None,
                cut: AtomicBool::new(false),
            }),
        };
        let host = socket2::SockRef::from(&socket);
        let set = |key: &str, value: Value| control.set_option(key, &value).unwrap();

        set("nodelay", Value::Bool(true));
        assert!(host.tcp_nodelay().unwrap());
        set("nodelay", Value::Bool(false));
        assert!(!host.tcp_nodelay().unwrap());
        set("keepalive", Value::Bool(true));
        assert!(host.keepalive().unwrap());
        set("keepalive", Value::Bool(false));
        assert!(!host.keepalive().unwrap());
        // Hosts round buffer sizes (Linux doubles them): at least what
        // was asked, and a change from a smaller request.
        set("rcvbuf", Value::Integer(4_096));
        let small = host.recv_buffer_size().unwrap();
        set("rcvbuf", Value::Unsigned(262_144));
        let large = host.recv_buffer_size().unwrap();
        assert!(large >= 262_144 && large > small, "{small} -> {large}");
        set("sndbuf", Value::Integer(4_096));
        let small = host.send_buffer_size().unwrap();
        set("sndbuf", Value::Integer(262_144));
        let large = host.send_buffer_size().unwrap();
        assert!(large >= 262_144 && large > small, "{small} -> {large}");
        set("linger", Value::Integer(3));
        assert_eq!(host.linger().unwrap(), Some(Duration::from_secs(3)));
        set("linger", Value::Null);
        assert_eq!(host.linger().unwrap(), None);

        for (key, value) in [
            ("rcvbuf", Value::Integer(-1)),
            ("sndbuf", Value::from("big")),
            ("linger", Value::Bool(true)),
            ("nodelay", Value::from(1i64)),
            ("ttl", Value::Integer(1)),
        ] {
            assert!(
                matches!(
                    control.set_option(key, &value),
                    Err(Error::InvalidArgument { .. })
                ),
                "{key}"
            );
        }
    }

    #[tokio::test]
    async fn names_literals_and_the_host_resolver() {
        let mut edge = Edge::with_config(
            Handle::current(),
            EdgeConfig::default()
                .with_name("db", ["127.0.0.1"])
                .with_interface("eth0", ["192.0.2.1"])
                .with_connect_timeout(Duration::from_secs(5))
                .with_resolve_timeout(Duration::from_secs(5))
                .with_limits(Limits::default()),
        );
        assert_eq!(
            read(&mut edge, "resolve/db/addrs/0").await,
            Some(Value::from("127.0.0.1"))
        );
        assert_eq!(
            read(&mut edge, "interfaces/eth0/mtu").await,
            Some(Value::Integer(1_500))
        );
        let literal = structfs_core_store::PathComponent::encode("::1");
        assert_eq!(
            read(&mut edge, &format!("resolve/{literal}/addrs/0")).await,
            Some(Value::from("::1"))
        );
        // Without static names, `localhost` goes to the host resolver.
        let mut bare = Edge::with_config(Handle::current(), EdgeConfig::default().without_names());
        let Some(Value::Map(names)) = read(&mut bare, "resolve").await else {
            panic!("resolve is a map")
        };
        assert!(names.is_empty());
        // A lookup never parks the read: absent while pending, then
        // `ready` parks until it is done, and the answer is cached.
        assert!(read(&mut bare, "resolve/localhost").await.is_none());
        let ready = read(&mut bare, "resolve/localhost/ready").await.unwrap();
        assert!(ready.get(&Path::parse("addrs/0").unwrap()).is_some());
        assert_eq!(read(&mut bare, "resolve/localhost").await, Some(ready));
        // An unknown name is done too: ready with no addresses, then absent.
        let unknown = structfs_core_store::PathComponent::encode("no-such-host.invalid");
        assert!(read(&mut bare, &format!("resolve/{unknown}"))
            .await
            .is_none());
        assert_eq!(
            read(&mut bare, &format!("resolve/{unknown}/ready")).await,
            Some(crate::schema::resolved(&[]))
        );
        assert!(read(&mut bare, &format!("resolve/{unknown}"))
            .await
            .is_none());
        // Known at once: no wait.
        let literal = structfs_core_store::PathComponent::encode("127.0.0.1");
        assert!(read(&mut bare, &format!("resolve/{literal}/ready"))
            .await
            .is_some());

        // Binding a non-literal or foreign address is refused.
        let bad = write(
            &mut edge,
            "tcp/listen",
            crate::schema::map([("port", Value::from(0i64)), ("addr", Value::from("web"))]),
        )
        .await;
        assert!(matches!(bad, Err(Error::InvalidArgument { .. })));
        let foreign = write(
            &mut edge,
            "udp/bind",
            crate::schema::map([
                ("port", Value::from(0i64)),
                ("addr", Value::from("192.0.2.1")),
            ]),
        )
        .await;
        assert!(matches!(foreign, Err(Error::InvalidArgument { .. })));
    }

    /// Datagrams go to literals or static names, never through DNS; an
    /// edge without host loopback refuses it for sends and connects.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sends_take_literals_and_host_loopback_can_be_shut() {
        let mut edge = Edge::with_config(
            Handle::current(),
            EdgeConfig::default().with_name("here", ["127.0.0.1"]),
        );
        let socket = write(
            &mut edge,
            "udp/bind",
            crate::schema::map([("port", Value::from(0i64))]),
        )
        .await
        .unwrap();
        let send =
            |to: &str| crate::schema::map([("to", Value::from(to)), ("bytes", Value::from("x"))]);
        assert!(matches!(
            write(&mut edge, &format!("{socket}/send"), send("example.com:53")).await,
            Err(Error::InvalidArgument { .. })
        ));
        write(&mut edge, &format!("{socket}/send"), send("here:9"))
            .await
            .unwrap();

        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let mut shut = Edge::with_config(
            Handle::current(),
            EdgeConfig::default().without_host_loopback(),
        );
        let socket = write(
            &mut shut,
            "udp/bind",
            crate::schema::map([("port", Value::from(0i64))]),
        )
        .await
        .unwrap();
        for to in [
            "127.0.0.1:9",
            "localhost:9",
            "[::ffff:127.0.0.1]:9",
            "0.0.0.0:9",
        ] {
            assert!(
                matches!(
                    write(&mut shut, &format!("{socket}/send"), send(to)).await,
                    Err(Error::PermissionDenied { .. })
                ),
                "{to}"
            );
        }
        for to in [format!("127.0.0.1:{port}"), format!("localhost:{port}")] {
            let conn = write(
                &mut shut,
                "tcp/connect",
                crate::schema::map([("to", Value::from(to.as_str()))]),
            )
            .await
            .unwrap();
            read(&mut shut, &format!("{conn}/ready/write"))
                .await
                .unwrap();
            assert_eq!(
                read(&mut shut, &format!("{conn}/reason")).await,
                Some(Value::from("denied")),
                "{to}"
            );
        }
    }

    /// A policy link whose target needs a host lookup behaves like a link
    /// to a literal for datagrams: once `resolve/{link}/ready` answers, a
    /// send reaches the address it resolved to (it used to be refused
    /// `InvalidArgument` by the edge), and the reply reads as the link.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn datagrams_to_a_link_needing_dns_reach_it() {
        let edge = Edge::with_config(Handle::current(), EdgeConfig::default().without_names());
        let mut guest = crate::Policy::new(edge)
            .allow_unpublished(true)
            .link("db", "localhost")
            .unwrap();
        let server = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let port = server.local_addr().unwrap().port();
        let socket = write(
            &mut guest,
            "udp/bind",
            crate::schema::map([("port", Value::from(0i64))]),
        )
        .await
        .unwrap();
        let resolved = read(&mut guest, "resolve/db/ready").await.unwrap();
        assert!(
            resolved
                .get(&Path::parse("addrs").unwrap())
                .is_some_and(|addrs| *addrs != Value::Array(vec![])),
            "{resolved:?}"
        );
        write(
            &mut guest,
            &format!("{socket}/send"),
            crate::schema::map([
                ("to", Value::from(format!("db:{port}"))),
                ("bytes", Value::from("q")),
            ]),
        )
        .await
        .unwrap();
        let mut buf = [0u8; 8];
        let (n, from) = server.recv_from(&mut buf).expect("the datagram arrived");
        assert_eq!(&buf[..n], b"q");
        server.send_to(b"a", from).unwrap();
        read(&mut guest, &format!("{socket}/ready/read"))
            .await
            .unwrap();
        let reply = read(&mut guest, &format!("{socket}/recv")).await.unwrap();
        assert_eq!(
            reply.get(&Path::parse("from").unwrap()),
            Some(&Value::from(format!("db:{port}")))
        );
    }

    /// A closed connection whose peer stopped reading flushes for at most
    /// the drain, then the host socket goes: the peer is reset, since the
    /// bytes left unsent were dropped (a FIN would pass the cut-off stream
    /// for a complete one).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_close_drains_for_a_bounded_time() {
        // The guest's stream holds far more than the host's socket buffers
        // can (a few hundred KiB here, a few MiB at most where autotuned),
        // so filling it leaves bytes unsent at the close however fast the
        // host takes what it can.
        const CAPACITY: usize = 32 << 20;
        let mut edge = Edge::with_config(
            Handle::current(),
            EdgeConfig::default()
                .with_close_drain(Duration::from_millis(100))
                .with_limits(
                    Limits::default()
                        .with_stream_capacity(CAPACITY)
                        .with_buffer_bytes(4 * CAPACITY),
                ),
        );
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        let small = crate::schema::map([
            ("rcvbuf", Value::Integer(4096)),
            ("sndbuf", Value::Integer(4096)),
        ]);
        let conn = write(
            &mut edge,
            "tcp/connect",
            crate::schema::map([
                ("to", Value::from(format!("127.0.0.1:{port}"))),
                ("options", small),
            ]),
        )
        .await
        .unwrap();
        let (peer, _) = server.accept().await.unwrap();
        socket2::SockRef::from(&peer)
            .set_recv_buffer_size(4096)
            .unwrap();
        read(&mut edge, &format!("{conn}/ready/write"))
            .await
            .unwrap();
        // Fill the guest's stream until it refuses more: the peer never
        // reads, so the host socket's buffers fill too, and what the guest
        // holds beyond them stays unsent.
        let chunk = vec![7u8; 1 << 20];
        let mut sent = 0usize;
        loop {
            match write(
                &mut edge,
                &format!("{conn}/tx"),
                Value::Bytes(chunk.clone()),
            )
            .await
            {
                Ok(_) => sent += chunk.len(),
                Err(Error::Overloaded { .. }) => break,
                Err(e) => panic!("tx: {e}"),
            }
            assert!(sent <= 2 * CAPACITY, "the stream never filled");
        }
        let host = peer.peer_addr().unwrap();
        write(&mut edge, &conn.to_string(), Value::Null)
            .await
            .unwrap();
        // The writer gives up once the drain ends, with bytes unsent: the
        // host socket is closed abortively (linger 0, no FIN). Wait for
        // exactly that, not for a time.
        let cut = async {
            while !CUT_DRAINS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&host)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), cut)
            .await
            .expect("the drain was cut off with bytes unsent");
        let reset = |e: &std::io::Error| e.kind() == std::io::ErrorKind::ConnectionReset;
        let mut peer = peer;
        let mut drained = Vec::new();
        // First the peer only reads. A FIN would end its reads cleanly
        // once the host's queued bytes are through (EOF); a reset ends them
        // with the reset, or, dropped, not at all: with the peer's window
        // shut, a RST past its next expected byte (after a window probe) is
        // out of window, and nothing resends it.
        let quiet =
            tokio::time::timeout(Duration::from_secs(2), peer.read_to_end(&mut drained)).await;
        if let Ok(ended) = quiet {
            assert!(
                ended.as_ref().err().is_some_and(reset),
                "a reset, not a FIN: {ended:?}"
            );
        } else {
            // The reset was dropped. Any segment the peer sends now draws a
            // fresh one, in window. A socket reports a reset once, to the
            // first call that meets it: should it arrive before the write,
            // the write (on Linux `sock_error` clears `sk_err`, and the
            // reads then end at the shutdown the reset left, as EOF);
            // otherwise the reads.
            let wrote = peer.write_all(b"x").await;
            let ended =
                tokio::time::timeout(Duration::from_secs(10), peer.read_to_end(&mut drained))
                    .await
                    .expect("the peer is reset");
            assert!(
                wrote.as_ref().err().is_some_and(reset) || ended.as_ref().err().is_some_and(reset),
                "a reset: the write {wrote:?}, the reads {ended:?}"
            );
        }
        // Without the bound, reading would unblock the writer and every
        // accepted byte would arrive.
        assert!(drained.len() < sent, "{} of {sent}", drained.len());
    }

    #[tokio::test]
    async fn a_connect_through_a_static_name_and_a_host_peer() {
        let mut edge = Edge::with_config(
            Handle::current(),
            EdgeConfig::default().with_name("here", ["127.0.0.1"]),
        );
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        let conn = write(
            &mut edge,
            "tcp/connect",
            crate::schema::map([
                ("to", Value::from(format!("here:{port}"))),
                (
                    "options",
                    crate::schema::map([
                        ("nodelay", Value::Bool(true)),
                        ("keepalive", Value::Bool(true)),
                        ("rcvbuf", Value::Integer(131_072)),
                        ("sndbuf", Value::Integer(131_072)),
                        ("linger", Value::Integer(1)),
                    ]),
                ),
            ]),
        )
        .await
        .unwrap();
        let (mut peer, _) = server.accept().await.unwrap();
        read(&mut edge, &format!("{conn}/ready/write"))
            .await
            .unwrap();
        assert_eq!(
            read(&mut edge, &format!("{conn}/state")).await,
            Some(Value::from("open"))
        );
        // Options set on an open connection apply too.
        write(&mut edge, &format!("{conn}/options/linger"), Value::Null)
            .await
            .unwrap();
        assert_eq!(
            read(&mut edge, &format!("{conn}/options/keepalive")).await,
            Some(Value::Bool(true))
        );
        // The peer resets: the guest sees `reset` once it notices.
        peer.write_all(b"x").await.unwrap();
        read(&mut edge, &format!("{conn}/ready/read"))
            .await
            .unwrap();
        assert_eq!(
            read(&mut edge, &format!("{conn}/rx/1")).await,
            Some(Value::Bytes(b"x".to_vec()))
        );
        drop(peer);
        read(&mut edge, &format!("{conn}/ready/read"))
            .await
            .unwrap();
        let state = read(&mut edge, &format!("{conn}/state")).await.unwrap();
        assert!(
            state == Value::from("peer_closed") || state == Value::from("reset"),
            "{state:?}"
        );
        write(&mut edge, &conn.to_string(), Value::Null)
            .await
            .unwrap();
        // A name with no addresses fails unreachable (no lookup leaves the host).
        let mut quick = Edge::with_config(
            Handle::current(),
            EdgeConfig::default().with_name("192.0.2.1.invalid", Vec::<String>::new()),
        );
        let nothing = write(
            &mut quick,
            "tcp/connect",
            crate::schema::map([("to", Value::from("192.0.2.1.invalid:1"))]),
        )
        .await
        .unwrap();
        read(&mut quick, &format!("{nothing}/ready/write"))
            .await
            .unwrap();
        assert_eq!(
            read(&mut quick, &format!("{nothing}/reason")).await,
            Some(Value::from("unreachable"))
        );
    }

    /// `connect_timeout` bounds the whole connect, not each address: a
    /// name with several addresses that never answer fails within one
    /// timeout. (Where these documentation addresses are refused at once
    /// instead, the connect fails sooner still.)
    #[tokio::test]
    async fn one_connect_timeout_covers_every_address() {
        let timeout = Duration::from_millis(400);
        let mut edge = Edge::with_config(
            Handle::current(),
            EdgeConfig::default()
                .with_connect_timeout(timeout)
                .with_name("silent", ["192.0.2.1", "192.0.2.2", "192.0.2.3"]),
        );
        let start = std::time::Instant::now();
        let conn = write(&mut edge, "tcp/connect", connect_to("silent:9"))
            .await
            .unwrap();
        read(&mut edge, &format!("{conn}/ready/write"))
            .await
            .unwrap();
        assert_eq!(
            read(&mut edge, &format!("{conn}/state")).await,
            Some(Value::from("failed"))
        );
        assert!(
            start.elapsed() < timeout * 2,
            "{:?} for three addresses",
            start.elapsed()
        );
    }

    async fn try_read<S: DetachedReader>(s: &mut S, p: &str) -> Result<Option<Value>, Error> {
        Ok(s.read_detached(&Path::parse(p).unwrap())
            .await?
            .map(|r| r.as_value().unwrap().clone()))
    }

    fn connect_to(to: &str) -> Value {
        crate::schema::map([("to", Value::from(to))])
    }

    fn resolve_at(name: &str) -> String {
        format!(
            "resolve/{}",
            structfs_core_store::PathComponent::encode(name).into_string()
        )
    }

    /// A loopback listener whose backlog is full and that never accepts:
    /// further connects to it hang (the host drops their SYNs).
    fn silent_listener() -> (socket2::Socket, u16, Vec<std::net::TcpStream>) {
        let sock =
            socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        sock.bind(&"127.0.0.1:0".parse::<SocketAddr>().unwrap().into())
            .unwrap();
        sock.listen(1).unwrap();
        let port = sock.local_addr().unwrap().as_socket().unwrap().port();
        let fillers = (0..8)
            .filter_map(|_| {
                std::net::TcpStream::connect_timeout(
                    &SocketAddr::from(([127, 0, 0, 1], port)),
                    Duration::from_millis(200),
                )
                .ok()
            })
            .collect();
        (sock, port, fillers)
    }

    /// Closing a connection while it connects abandons the connect: its
    /// task ends and its host socket goes, so connect-and-close in a loop
    /// holds nothing beyond the budget. (It used to keep every attempt's
    /// socket until the connect timed out.)
    #[test]
    fn closing_a_connecting_connection_drops_its_host_socket() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (sock, port, _fillers) = silent_listener();
            let mut edge = Edge::with_config(
                Handle::current(),
                EdgeConfig::default()
                    .with_connect_timeout(Duration::from_secs(30))
                    .with_limits(Limits::default().with_conns(16)),
            );
            let metrics = Handle::current().metrics();
            let base = metrics.num_alive_tasks();
            let to = format!("127.0.0.1:{port}");
            for _ in 0..600 {
                let conn = write(&mut edge, "tcp/connect", connect_to(&to))
                    .await
                    .unwrap();
                write(&mut edge, &conn.to_string(), Value::Null)
                    .await
                    .unwrap();
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            while metrics.num_alive_tasks() > base && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(
                metrics.num_alive_tasks() <= base,
                "{} tasks alive after 600 connect-and-close cycles (from {base})",
                metrics.num_alive_tasks()
            );

            // At most `connecting` connects are in flight at once.
            let mut capped = Edge::with_config(
                Handle::current(),
                EdgeConfig::default()
                    .with_connect_timeout(Duration::from_secs(30))
                    .with_limits(Limits::default().with_connecting(4)),
            );
            let mut held = Vec::new();
            for _ in 0..4 {
                held.push(
                    write(&mut capped, "tcp/connect", connect_to(&to))
                        .await
                        .unwrap(),
                );
            }
            let mut connecting = true;
            for conn in &held {
                connecting &= read(&mut capped, &format!("{conn}/state")).await
                    == Some(Value::from("connecting"));
            }
            let fifth = write(&mut capped, "tcp/connect", connect_to(&to)).await;
            if connecting {
                assert!(
                    matches!(fifth, Err(Error::ResourceLimit { .. })),
                    "{fifth:?}"
                );
                write(&mut capped, &held[0].to_string(), Value::Null)
                    .await
                    .unwrap();
                write(&mut capped, "tcp/connect", connect_to(&to))
                    .await
                    .unwrap();
            }
            drop(sock);
        });
    }

    /// Every way a guest starts a lookup — `resolve/{name}`, its `ready`
    /// (what a watch arms), a datagram to a name, a connect to one —
    /// counts against the view's lookup budget; beyond it, `ResourceLimit`.
    /// (Only connects used to be budgeted.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_lookup_counts_against_the_view_budget() {
        // Every lookup queues behind a held slot: none finishes.
        let pool = LookupPool::new(1, 1);
        let blocker = pool.acquire("blocker").await;
        let config = EdgeConfig::default()
            .without_names()
            .without_host_loopback()
            .with_lookup_pool(pool)
            .with_resolve_timeout(Duration::from_secs(30))
            .with_limits(Limits::default().with_lookups(3));
        let edge = Edge::with_config(Handle::current(), config.clone());
        let mut policy = crate::Policy::new(edge).allow("*:443").unwrap();
        for n in 0..3 {
            let at = resolve_at(&format!("n{n}.probe.invalid"));
            assert_eq!(try_read(&mut policy, &at).await.unwrap(), None, "{at}");
        }
        // The same name again starts nothing.
        assert!(try_read(&mut policy, &resolve_at("n0.probe.invalid"))
            .await
            .is_ok());
        for at in [
            resolve_at("n3.probe.invalid"),
            format!("{}/ready", resolve_at("n4.probe.invalid")),
        ] {
            assert!(
                matches!(
                    try_read(&mut policy, &at).await,
                    Err(Error::ResourceLimit { .. })
                ),
                "{at}"
            );
        }
        let socket = write(
            &mut policy,
            "udp/bind",
            crate::schema::map([("port", Value::from(0i64))]),
        )
        .await
        .unwrap();
        let send = crate::schema::map([
            ("to", Value::from("u.probe.invalid:443")),
            ("bytes", Value::from("x")),
        ]);
        assert!(matches!(
            write(&mut policy, &format!("{socket}/send"), send).await,
            Err(Error::ResourceLimit { .. })
        ));
        assert!(matches!(
            write(
                &mut policy,
                "tcp/connect",
                connect_to("c.probe.invalid:443")
            )
            .await,
            Err(Error::ResourceLimit { .. })
        ));
        // A bare edge's own connect to a name too, and no handle is left.
        let mut bare = Edge::with_config(Handle::current(), config);
        for n in 0..3 {
            try_read(&mut bare, &resolve_at(&format!("b{n}.probe.invalid")))
                .await
                .unwrap();
        }
        assert!(matches!(
            write(&mut bare, "tcp/connect", connect_to("c.probe.invalid:443")).await,
            Err(Error::ResourceLimit { .. })
        ));
        assert_eq!(
            read(&mut bare, "tcp/conns").await,
            Some(Value::Map(BTreeMap::new()))
        );
        drop(blocker);
    }

    /// A lookup that timed out is answered empty and never remembered:
    /// the next one asks the host again. (Timeouts used to stand for a
    /// minute, so a flood could blank a name.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lookup_that_times_out_is_not_remembered() {
        let pool = LookupPool::new(1, 1);
        let blocker = pool.acquire("blocker").await;
        let mut edge = Edge::with_config(
            Handle::current(),
            EdgeConfig::default()
                .without_names()
                .with_lookup_pool(pool)
                .with_resolve_timeout(Duration::from_millis(200)),
        );
        assert_eq!(
            read(&mut edge, "resolve/localhost/ready").await,
            Some(crate::schema::resolved(&[]))
        );
        drop(blocker);
        let ready = read(&mut edge, "resolve/localhost/ready").await.unwrap();
        assert!(
            ready.get(&Path::parse("addrs/0").unwrap()).is_some(),
            "{ready:?}"
        );
    }

    /// One edge's lookups never take the whole pool: each holds at most
    /// its share, another edge is served at once, and freed slots go
    /// round-robin to the edges waiting.
    #[tokio::test]
    async fn the_lookup_pool_is_fair_between_edges() {
        let pool = LookupPool::new(4, 2);
        assert_eq!(pool.capacity(), 4);
        let a1 = pool.acquire("1").await;
        let _a2 = pool.acquire("1").await;
        let waiting = |view: &str| {
            let (pool, view) = (pool.clone(), view.to_string());
            tokio::spawn(async move { pool.acquire(&view).await })
        };
        let a3 = waiting("1");
        tokio::task::yield_now().await;
        assert!(!a3.is_finished(), "view 1's share is spent");
        let b1 = tokio::time::timeout(Duration::from_secs(1), pool.acquire("2"))
            .await
            .expect("another view is not starved");
        let _b2 = pool.acquire("2").await;
        let c = waiting("3");
        tokio::task::yield_now().await;
        assert!(!c.is_finished(), "the pool is full");
        // A freed slot goes to the view with share left, not to view 1.
        drop(b1);
        let _c = tokio::time::timeout(Duration::from_secs(1), c)
            .await
            .expect("view 3 is served")
            .unwrap();
        assert!(!a3.is_finished());
        drop(a1);
        tokio::time::timeout(Duration::from_secs(1), a3)
            .await
            .expect("view 1 is served once it has share")
            .unwrap();
        // A waiter that gives up frees its turn.
        let gone = waiting("5");
        tokio::task::yield_now().await;
        gone.abort();
        let _ = gone.await;
        drop(_b2);
        tokio::time::timeout(Duration::from_secs(1), pool.acquire("6"))
            .await
            .expect("the abandoned turn was handed on");
    }

    /// A resolver that holds names containing `slow` for `hold`, the
    /// others answered at once with 192.0.2.1.
    fn tarpit(hold: Duration) -> ResolverDouble {
        ResolverDouble(Arc::new(move |name: &str| {
            if name.contains("slow") {
                std::thread::sleep(hold);
            }
            Ok(vec![SocketAddr::from(([192, 0, 2, 1], 0))])
        }))
    }

    fn tarpitted(pool: &LookupPool, key: &str) -> Edge {
        let mut config = EdgeConfig::default()
            .without_names()
            .with_lookup_pool(pool.clone())
            .with_lookup_key(key)
            .with_resolve_timeout(Duration::from_secs(30));
        config.resolver_double = Some(tarpit(Duration::from_secs(3)));
        Edge::with_config(Handle::current(), config)
    }

    /// Hostile edges that each spend their share on lookups that never
    /// return cannot starve another live edge: one slot stays reserved
    /// for every live edge holding none. A restarted edge under the same
    /// key shares the account its last one left running.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_edges_keep_a_lookup_slot_and_restarts_share_their_account() {
        let pool = LookupPool::new(8, 4);
        let mut victim = tarpitted(&pool, "victim");
        let mut hostile: Vec<Edge> = (0..4)
            .map(|i| tarpitted(&pool, &format!("hostile{i}")))
            .collect();
        for (i, edge) in hostile.iter_mut().enumerate() {
            for n in 0..16 {
                let _ = try_read(edge, &resolve_at(&format!("h{i}n{n}.slow.example"))).await;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        // Seven running, one reserved for the victim.
        let started = Instant::now();
        let answer = tokio::time::timeout(
            Duration::from_secs(2),
            read(
                &mut victim,
                &format!("{}/ready", resolve_at("fast.example")),
            ),
        )
        .await
        .expect("the victim's lookup was not starved");
        assert!(answer.is_some());
        assert!(started.elapsed() < Duration::from_secs(1));

        // A restart under the key of an edge holding its whole share waits
        // on that share; another key is served.
        let pool = LookupPool::new(8, 2);
        let mut first = tarpitted(&pool, "web");
        for n in 0..2 {
            let _ = try_read(&mut first, &resolve_at(&format!("w{n}.slow.example"))).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(first);
        let mut restarted = tarpitted(&pool, "web");
        let waited = tokio::time::timeout(
            Duration::from_millis(500),
            read(
                &mut restarted,
                &format!("{}/ready", resolve_at("fast.example")),
            ),
        )
        .await;
        assert!(waited.is_err(), "the restart did not get a fresh share");
        let mut other = tarpitted(&pool, "db");
        assert!(tokio::time::timeout(
            Duration::from_secs(1),
            read(&mut other, &format!("{}/ready", resolve_at("fast.example"))),
        )
        .await
        .is_ok());
    }

    /// The host's LAN address, when it has one.
    fn host_lan_addr() -> Option<IpAddr> {
        let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
        socket.connect("8.8.8.8:53").ok()?;
        let ip = socket.local_addr().ok()?.ip();
        (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
    }

    /// An edge without host loopback refuses the host's own interface
    /// addresses as it refuses its loopback, unless admitted by address.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_edge_without_host_loopback_refuses_the_hosts_own_addresses() {
        let Some(ip) = host_lan_addr() else {
            return;
        };
        let server = std::net::TcpListener::bind((ip, 0)).unwrap();
        let to = SocketAddr::new(ip, server.local_addr().unwrap().port()).to_string();
        let mut shut = Edge::with_config(
            Handle::current(),
            EdgeConfig::default().without_host_loopback(),
        );
        let conn = write(&mut shut, "tcp/connect", connect_to(&to))
            .await
            .unwrap();
        read(&mut shut, &format!("{conn}/ready/write"))
            .await
            .unwrap();
        assert_eq!(
            read(&mut shut, &format!("{conn}/reason")).await,
            Some(Value::from("denied"))
        );
        let socket = write(
            &mut shut,
            "udp/bind",
            crate::schema::map([("port", Value::from(0i64))]),
        )
        .await
        .unwrap();
        let send = crate::schema::map([
            ("to", Value::from(SocketAddr::new(ip, 9).to_string())),
            ("bytes", Value::from("x")),
        ]);
        assert!(matches!(
            write(&mut shut, &format!("{socket}/send"), send).await,
            Err(Error::PermissionDenied { .. })
        ));
        let mut admitted = Edge::with_config(
            Handle::current(),
            EdgeConfig::default()
                .without_host_loopback()
                .admit_host_addr(ip),
        );
        let conn = write(&mut admitted, "tcp/connect", connect_to(&to))
            .await
            .unwrap();
        read(&mut admitted, &format!("{conn}/ready/write"))
            .await
            .unwrap();
        assert_eq!(
            read(&mut admitted, &format!("{conn}/state")).await,
            Some(Value::from("open"))
        );
    }

    /// Linger is capped at five seconds, and a socket closed with linger
    /// set is dropped on a blocking thread, never on a runtime worker.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lingering_close_runs_off_the_worker() {
        let mut edge = Edge::new(Handle::current());
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let to = server.local_addr().unwrap().to_string();
        let with_linger = |seconds: i64| {
            crate::schema::map([
                ("to", Value::from(to.as_str())),
                (
                    "options",
                    crate::schema::map([("linger", Value::Integer(seconds))]),
                ),
            ])
        };
        assert!(matches!(
            write(&mut edge, "tcp/connect", with_linger(6)).await,
            Err(Error::InvalidArgument { .. })
        ));
        let before = OFF_WORKER_DROPS.load(Ordering::SeqCst);
        let conn = write(&mut edge, "tcp/connect", with_linger(2))
            .await
            .unwrap();
        let (_peer, _) = server.accept().await.unwrap();
        read(&mut edge, &format!("{conn}/ready/write"))
            .await
            .unwrap();
        assert!(matches!(
            write(
                &mut edge,
                &format!("{conn}/options/linger"),
                Value::Integer(6)
            )
            .await,
            Err(Error::InvalidArgument { .. })
        ));
        write(&mut edge, &conn.to_string(), Value::Null)
            .await
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while OFF_WORKER_DROPS.load(Ordering::SeqCst) == before && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(OFF_WORKER_DROPS.load(Ordering::SeqCst) > before);
    }

    /// A peer that accepts everything and never reads.
    fn sink_peer() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for socket in listener.incoming().flatten() {
                let _ = socket2::SockRef::from(&socket).set_recv_buffer_size(1024);
                held.push(socket);
            }
        });
        port
    }

    /// Closed connections still flushing to a peer that stopped reading
    /// are bounded per view (`Limits::draining`): a close beyond it is
    /// abortive, so connect/fill/close in a loop holds no more host
    /// sockets than the budgets. (Each used to hold its socket and buffer
    /// for the whole close drain, outside every budget.)
    #[test]
    fn draining_closes_are_bounded() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let port = sink_peer();
            let to = format!("127.0.0.1:{port}");
            let mut edge = Edge::with_config(
                Handle::current(),
                EdgeConfig::default().with_limits(
                    Limits::default()
                        .with_conns(8)
                        .with_draining(4)
                        .with_stream_capacity(16 * 1024),
                ),
            );
            let metrics = Handle::current().metrics();
            let base = metrics.num_alive_tasks();
            let aborted = ABORTIVE_CLOSES.load(Ordering::SeqCst);
            let chunk = Value::Bytes(vec![7u8; 16 * 1024]);
            for _ in 0..40 {
                let small = crate::schema::map([("sndbuf", Value::Integer(1024))]);
                let conn = write(
                    &mut edge,
                    "tcp/connect",
                    crate::schema::map([("to", Value::from(to.as_str())), ("options", small)]),
                )
                .await
                .unwrap();
                read(&mut edge, &format!("{conn}/ready/write"))
                    .await
                    .unwrap();
                for _ in 0..8 {
                    let _ = write(&mut edge, &format!("{conn}/tx"), chunk.clone()).await;
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                write(&mut edge, &conn.to_string(), Value::Null)
                    .await
                    .unwrap();
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            // At most the drain budget's pumps outlive their close (each
            // connection has two).
            let alive = metrics.num_alive_tasks().saturating_sub(base);
            assert!(alive <= 2 * 4 + 2, "{alive} tasks alive after 40 closes");
            assert!(ABORTIVE_CLOSES.load(Ordering::SeqCst) > aborted);
        });
    }

    /// Lingering closes are bounded per view (`Limits::lingering`): a
    /// close beyond it turns linger off (the kernel still delivers in the
    /// background) rather than holding another blocking thread for up to
    /// five seconds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lingering_closes_are_bounded() {
        let port = sink_peer();
        let mut edge = Edge::with_config(
            Handle::current(),
            EdgeConfig::default().with_limits(Limits::default().with_lingering(1)),
        );
        let mut conns = Vec::new();
        for _ in 0..3 {
            let conn = write(
                &mut edge,
                "tcp/connect",
                crate::schema::map([
                    ("to", Value::from(format!("127.0.0.1:{port}"))),
                    (
                        "options",
                        crate::schema::map([("linger", Value::Integer(5))]),
                    ),
                ]),
            )
            .await
            .unwrap();
            read(&mut edge, &format!("{conn}/ready/write"))
                .await
                .unwrap();
            conns.push(conn);
        }
        // Hold the view's one lingering place, as a close still lingering
        // does. (A close with nothing unsent lingers for no time, so the
        // place a real one took may be free again before the next close:
        // what the bound promises is only that no more are held at once.)
        let held = edge.closing.take(false).expect("the place is free");
        let turned_off = LINGER_TURNED_OFF.load(Ordering::SeqCst);
        for conn in conns {
            write(&mut edge, &conn.to_string(), Value::Null)
                .await
                .unwrap();
        }
        assert_eq!(
            edge.closing.lingering.load(Ordering::SeqCst),
            1,
            "no close took a place beyond the bound"
        );
        assert!(LINGER_TURNED_OFF.load(Ordering::SeqCst) >= turned_off + 3);
        drop(held);
        assert!(
            edge.closing.take(false).is_some(),
            "a freed place is taken again"
        );
    }

    /// The close places count exactly: a view takes at most its limit, a
    /// freed place is free again, and the process's totals follow.
    #[test]
    fn close_places_are_counted() {
        let closing = Closing::new(2, 1);
        let lingering = closing.take(false).expect("a lingering place");
        assert!(closing.take(false).is_none(), "beyond the view's limit");
        let a = closing.take(true).expect("a draining place");
        let b = closing.take(true).expect("a second draining place");
        assert!(closing.take(true).is_none(), "beyond the view's limit");
        assert_eq!(closing.draining.load(Ordering::SeqCst), 2);
        drop(a);
        assert_eq!(closing.draining.load(Ordering::SeqCst), 1);
        let c = closing.take(true).expect("the freed place");
        drop((b, c, lingering));
        assert_eq!(closing.draining.load(Ordering::SeqCst), 0);
        assert_eq!(closing.lingering.load(Ordering::SeqCst), 0);
        assert!(closing.take(false).is_some());
    }

    /// A peer that reads everything to its end and reports what it got and
    /// whether it ended in EOF (not a reset).
    async fn reading_peer(listener: tokio::net::TcpListener, conns: usize) -> Vec<(usize, bool)> {
        let mut readers = Vec::new();
        for _ in 0..conns {
            let (mut socket, _) = listener.accept().await.unwrap();
            readers.push(tokio::spawn(async move {
                let mut got = Vec::new();
                let ended = socket.read_to_end(&mut got).await.is_ok();
                (got.len(), ended)
            }));
        }
        let mut out = Vec::new();
        for reader in readers {
            out.push(reader.await.unwrap());
        }
        out
    }

    /// A close with nothing left to send is graceful whatever the drain
    /// budget: the peer reads every byte, then EOF — never a reset. Only a
    /// close that drops unsent bytes is abortive. (Every close past the
    /// drain budget used to reset its peer.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn closes_with_nothing_unsent_are_graceful_past_the_drain_budget() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let to = listener.local_addr().unwrap().to_string();
        let peers = tokio::spawn(reading_peer(listener, 20));
        let mut edge = Edge::with_config(
            Handle::current(),
            EdgeConfig::default().with_limits(Limits::default().with_draining(0)),
        );
        let mut conns = Vec::new();
        for _ in 0..20 {
            let conn = write(&mut edge, "tcp/connect", connect_to(&to))
                .await
                .unwrap();
            read(&mut edge, &format!("{conn}/ready/write"))
                .await
                .unwrap();
            write(
                &mut edge,
                &format!("{conn}/tx"),
                Value::Bytes(vec![1u8; 1000]),
            )
            .await
            .unwrap();
            conns.push(conn);
        }
        // Flushed: the pipes are empty before anything closes.
        for conn in &conns {
            let deadline = Instant::now() + Duration::from_secs(5);
            while read(&mut edge, &format!("{conn}/room")).await
                != Some(crate::schema::count(Limits::default().stream_capacity))
                && Instant::now() < deadline
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        for conn in conns {
            write(&mut edge, &conn.to_string(), Value::Null)
                .await
                .unwrap();
        }
        let seen = tokio::time::timeout(Duration::from_secs(10), peers)
            .await
            .expect("every peer saw its end")
            .unwrap();
        assert!(
            seen.iter().all(|(got, eof)| *got == 1000 && *eof),
            "{seen:?}"
        );
    }

    /// Close caps of a test's own: the process's are shared with every
    /// view the other tests run at once, whose places and reservations
    /// would decide what is left.
    fn private_close_caps() -> &'static Mutex<CloseCaps> {
        Box::leak(Box::new(Mutex::new(CloseCaps::default())))
    }

    /// Every live view keeps a few places of the process's close caps:
    /// a hostile view filling the rest leaves another its reservation.
    /// The caps hold over a view that arrives once they are full: no place
    /// is taken back from the hostile view for it.
    #[test]
    fn every_view_keeps_a_share_of_the_close_caps() {
        let caps = private_close_caps();
        let hostile = Closing::with_caps(caps, usize::MAX, usize::MAX);
        // Live while the hostile view fills the caps: its places are kept.
        let victim = Closing::with_caps(caps, usize::MAX, usize::MAX);
        let mut held = Vec::new();
        while let Some(slot) = hostile.take(true) {
            held.push(slot);
            assert!(held.len() <= DRAINING_CAP, "the cap holds");
        }
        let mut lingering = Vec::new();
        while let Some(slot) = hostile.take(false) {
            lingering.push(slot);
            assert!(lingering.len() <= LINGERING_CAP, "the cap holds");
        }
        assert_eq!(held.len(), DRAINING_CAP - DRAINING_RESERVED);
        assert_eq!(lingering.len(), LINGERING_CAP - LINGERING_RESERVED);
        let reserved: Vec<_> = (0..DRAINING_RESERVED)
            .map(|_| victim.take(true).expect("the victim's reservation"))
            .collect();
        let lingers = victim.take(false).expect("the victim's reservation");
        assert!(victim.take(true).is_none(), "nothing beyond it is left");
        assert!(victim.take(false).is_none(), "nothing beyond it is left");
        let late = Closing::with_caps(caps, usize::MAX, usize::MAX);
        assert!(late.take(true).is_none(), "the cap holds over a late view");
        assert!(late.take(false).is_none(), "the cap holds over a late view");
        drop((held, lingering, reserved, lingers));
        let caps = lock_caps(caps);
        assert_eq!((caps.draining_held, caps.lingering_held), (0, 0));
    }

    /// The process-wide caps hold however many views there are: with more
    /// views than the cap can reserve a place for, the reserved places
    /// stop at the cap too.
    #[test]
    fn the_close_caps_hold_across_more_views_than_they_reserve_for() {
        let caps = private_close_caps();
        let views: Vec<_> = (0..=LINGERING_CAP)
            .map(|_| Closing::with_caps(caps, usize::MAX, usize::MAX))
            .collect();
        let held: Vec<_> = views.iter().filter_map(|view| view.take(false)).collect();
        assert_eq!(held.len(), LINGERING_CAP, "{} lingering", held.len());
        assert_eq!(lock_caps(caps).lingering_held, LINGERING_CAP);
    }

    /// Host-own refusals see through embedded forms: the host's address
    /// inside NAT64 or 6to4 is the host's.
    #[test]
    fn embedded_forms_of_host_addresses_are_the_hosts() {
        let Some(IpAddr::V4(ip)) = host_lan_addr() else {
            return;
        };
        let host = HostAddrs::new(true, BTreeSet::new());
        let [a, b, c, d] = ip.octets();
        let nat64 = std::net::Ipv6Addr::new(
            0x64,
            0xff9b,
            0,
            0,
            0,
            0,
            u16::from_be_bytes([a, b]),
            u16::from_be_bytes([c, d]),
        );
        let six_to_four = std::net::Ipv6Addr::new(
            0x2002,
            u16::from_be_bytes([a, b]),
            u16::from_be_bytes([c, d]),
            0,
            0,
            0,
            0,
            1,
        );
        for form in [IpAddr::V4(ip), IpAddr::V6(nat64), IpAddr::V6(six_to_four)] {
            assert!(host.refuses(form), "{form}");
        }
        assert!(!host.refuses("1.1.1.1".parse().unwrap()));
        // The host's interfaces enumerate (what a host binding addresses
        // it does not hold falls back to).
        #[cfg(unix)]
        assert!(interface_addrs().contains(&IpAddr::V4(ip)));
        assert!(definitive_negative(&io::Error::other(
            "failed to lookup address information: Name does not resolve"
        )));
    }
}
