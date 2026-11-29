//! Handle state shared between a provider's store and its transport: the
//! listener backlog, the connection state machine over a [`DuplexStream`],
//! and the datagram queue. Locks are held only for the duration of a check;
//! every park goes through a [`Gate`], never with a lock held.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use structfs_core_store::{DetachedFuture, Error, Value};
use structfs_service::handles::{CancelToken, DuplexStream, Gate};

use crate::schema::{count, map, Endpoint};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// A hook run once when a handle closes (unbinding a port, stopping a task).
pub(crate) type Closer = Box<dyn FnOnce() + Send>;

/// Transport controls behind one connection (host socket options). Dropping
/// it releases the transport's side of the connection.
pub(crate) trait Control: Send + Sync {
    /// Apply a validated option.
    fn set_option(&self, key: &str, value: &Value) -> Result<(), Error>;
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
    pub gate: Gate,
    cancel: CancelToken,
    closer: Mutex<Option<Closer>>,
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
            cancel: CancelToken::new(),
            closer: Mutex::new(None),
        }
    }

    /// Run `closer` when the listener closes.
    pub fn on_close(&self, closer: Closer) {
        *lock(&self.closer) = Some(closer);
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
        self.gate.notify();
        Ok(())
    }

    /// Take the oldest pending connection.
    pub fn take(&self) -> Option<Incoming> {
        let taken = lock(&self.queue).pending.pop_front();
        if taken.is_some() {
            self.gate.notify();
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
        let pending = {
            let mut queue = lock(&self.queue);
            queue.closed = true;
            std::mem::take(&mut queue.pending)
        };
        drop(pending);
        self.cancel.cancel();
        self.gate.notify();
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
    control: Option<Arc<dyn Control>>,
}

/// One TCP connection: the state machine `connecting` → `open` | `failed`,
/// and, once open, the stream.
pub(crate) struct Conn {
    state: Mutex<ConnState>,
    gate: Gate,
    cancel: CancelToken,
}

impl Conn {
    /// A connection whose connect is in progress.
    pub fn connecting(remote: String, options: BTreeMap<String, Value>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(ConnState {
                phase: Phase::Connecting,
                local: None,
                remote,
                shut: false,
                closed: false,
                options,
                control: None,
            }),
            gate: Gate::new(),
            cancel: CancelToken::new(),
        })
    }

    /// An accepted connection.
    pub fn accepted(incoming: Incoming) -> Arc<Self> {
        let conn = Self::connecting(incoming.remote, crate::schema::default_options());
        conn.open(incoming.stream, incoming.local, None, incoming.control);
        conn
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
            for (key, value) in &state.options {
                // Options a transport cannot apply stay recorded.
                let _ = control.set_option(key, value);
            }
        }
        state.phase = Phase::Open(Arc::new(stream));
        state.local = Some(local);
        state.control = control;
        drop(state);
        self.gate.notify();
    }

    /// Fail a connect in progress.
    pub fn fail(&self, reason: Reason) {
        let mut state = lock(&self.state);
        if matches!(state.phase, Phase::Connecting) {
            state.phase = Phase::Failed(reason);
        }
        drop(state);
        self.gate.notify();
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
                let name = if r.reset {
                    "reset"
                } else if r.eof && state.shut {
                    "closed"
                } else if r.eof {
                    "peer_closed"
                } else if state.shut {
                    "half_closed"
                } else {
                    "open"
                };
                (name, r.readable_bytes, r.writable_bytes)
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
        let Some(stream) = self.stream()? else {
            return Ok(None);
        };
        stream
            .try_read(max)
            .map_err(|_| Error::conflict("connection reset"))
    }

    /// `tx`: the whole chunk or nothing.
    pub fn tx(&self, bytes: &[u8]) -> Result<(), Error> {
        if lock(&self.state).shut {
            return Err(Error::conflict("transmit after shutdown"));
        }
        let Some(stream) = self.stream()? else {
            return Err(Error::overloaded("connecting: no room yet"));
        };
        stream.try_write(bytes).map_err(|e| match e {
            Error::Overloaded { .. } => e,
            _ => Error::conflict("the peer closed the connection"),
        })
    }

    /// `shutdown`: half-close transmit. Idempotent once open.
    pub fn shutdown(&self) -> Result<(), Error> {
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

    /// Set a validated option, applying it to the transport when it can.
    pub fn set_option(&self, key: &str, value: Value) -> Result<(), Error> {
        let control = lock(&self.state).control.clone();
        if let Some(control) = control {
            control.set_option(key, &value)?;
        }
        lock(&self.state).options.insert(key.to_string(), value);
        Ok(())
    }

    /// Close and release: transmit finishes gracefully (the peer drains,
    /// then reads EOF), receive is discarded, parked readiness fails.
    pub fn close(&self) {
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
        self.gate.notify();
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
    closed: bool,
}

/// A bound UDP socket.
pub(crate) struct Socket {
    pub local: String,
    capacity: usize,
    inbox: Mutex<Inbox>,
    gate: Gate,
    cancel: CancelToken,
    pub sender: Arc<dyn Sender>,
    closer: Mutex<Option<Closer>>,
}

impl Socket {
    pub fn new(local: String, capacity: usize, sender: Arc<dyn Sender>) -> Self {
        Self {
            local,
            capacity: capacity.max(1),
            inbox: Mutex::new(Inbox {
                datagrams: VecDeque::new(),
                closed: false,
            }),
            gate: Gate::new(),
            cancel: CancelToken::new(),
            sender,
            closer: Mutex::new(None),
        }
    }

    pub fn on_close(&self, closer: Closer) {
        *lock(&self.closer) = Some(closer);
    }

    /// Queue a datagram; dropped (`false`) when the queue is full or closed.
    pub fn deliver(&self, datagram: Datagram) -> bool {
        let mut inbox = lock(&self.inbox);
        if inbox.closed || inbox.datagrams.len() >= self.capacity {
            return false;
        }
        inbox.datagrams.push_back(datagram);
        drop(inbox);
        self.gate.notify();
        true
    }

    pub fn recv(&self) -> Option<Datagram> {
        lock(&self.inbox).datagrams.pop_front()
    }

    pub fn pending(&self) -> usize {
        lock(&self.inbox).datagrams.len()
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
        {
            let mut inbox = lock(&self.inbox);
            inbox.closed = true;
            inbox.datagrams.clear();
        }
        self.cancel.cancel();
        self.gate.notify();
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
        let conn = Conn::connecting("b:2".into(), crate::schema::default_options());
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
        assert!(!lock(&control.0).is_empty(), "options applied on open");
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
        let socket = Socket::new("a:1".into(), 1, Arc::new(Quiet));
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
