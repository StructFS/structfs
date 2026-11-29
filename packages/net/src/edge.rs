//! [`Edge`]: host TCP and UDP, terminated at the host.
//!
//! The split this rests on (the same as zaqaru's host edge): a connection
//! with one end outside is a *stream* the host terminates and hands across
//! as bytes. Each host socket is pumped by two Tokio tasks into a
//! [`DuplexStream`] pair; the guest's end is an ordinary connection of the
//! profile, so backpressure reaches the remote peer through the stream's
//! bounded buffers (the reader stops reading the socket while the guest's
//! receive buffer is full). No packets, no netstack.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use structfs_core_store::{DetachedFuture, Error, Value};
use structfs_service::handles::{CancelToken, DuplexStream};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::runtime::Handle;

use crate::cells::{Conn, Control, Datagram, Incoming, Listener, Reason, Sender, Socket};
use crate::engine::{engine_store, Backend, Engine, Limits};
use crate::schema::{
    interface, is_local_host, BindRequest, ConnectRequest, Endpoint, ListenRequest,
};

/// How long an accept or receive loop backs off after a socket error.
const BACKOFF: Duration = Duration::from_millis(10);

/// Configuration for an [`Edge`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct EdgeConfig {
    /// Handle budgets and buffer sizes.
    pub limits: Limits,
    /// How long a connect may take before it fails `timeout`.
    pub connect_timeout: Duration,
    /// How long a name lookup may take before it is given up (absent).
    pub resolve_timeout: Duration,
    /// Statically known names, consulted before the host resolver
    /// (`localhost` by default).
    pub names: BTreeMap<String, Vec<String>>,
    /// What `interfaces` reports (loopback by default; the host's real
    /// interfaces are not enumerated).
    pub interfaces: BTreeMap<String, Vec<String>>,
    /// Whether outbound connections and datagrams may reach the host's own
    /// loopback or unspecified addresses ([`is_local_host`]), after any
    /// name is resolved. On by default; a guest-facing edge turns it off
    /// ([`without_host_loopback`](Self::without_host_loopback)), so a
    /// guest's `127.0.0.1` can never be the host's.
    pub host_loopback: bool,
    /// How long a closed connection may keep flushing what the guest sent
    /// to a peer that has stopped reading, before the host socket is
    /// dropped anyway.
    pub close_drain: Duration,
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
            close_drain: Duration::from_secs(10),
        }
    }
}

impl EdgeConfig {
    /// Refuse outbound traffic to the host's loopback and unspecified
    /// addresses: connects fail `denied`, sends are `PermissionDenied`.
    #[must_use]
    pub fn without_host_loopback(mut self) -> Self {
        self.host_loopback = false;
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
        let resolver = Arc::new(Resolver {
            runtime: runtime.clone(),
            names: config.names.clone(),
            timeout: config.resolve_timeout,
            state: Mutex::default(),
        });
        Self {
            engine: Engine::new(
                EdgeBackend {
                    runtime,
                    config,
                    resolver,
                },
                limits,
            ),
        }
    }
}

engine_store!(Edge);

struct EdgeBackend {
    runtime: Handle,
    config: EdgeConfig,
    resolver: Arc<Resolver>,
}

/// Names the resolver remembers (answers and unknowns alike), oldest
/// forgotten first.
const RESOLVE_CACHE: usize = 256;
/// How long a remembered answer stands.
const RESOLVE_TTL: Duration = Duration::from_secs(60);

/// Host name lookups that never park a reader: `resolve/{name}` answers
/// what is known now and starts a lookup otherwise; `resolve/{name}/ready`
/// parks until it is done. Answers are cached, bounded.
struct Resolver {
    runtime: Handle,
    names: BTreeMap<String, Vec<String>>,
    timeout: Duration,
    state: Mutex<ResolverState>,
}

#[derive(Default)]
struct ResolverState {
    /// Name → when looked up, and the addresses (empty: unknown).
    done: HashMap<String, (Instant, Vec<String>)>,
    order: VecDeque<String>,
    pending: HashMap<String, tokio::sync::watch::Receiver<bool>>,
}

impl Resolver {
    fn lock(&self) -> std::sync::MutexGuard<'_, ResolverState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The answer, when one is known without a lookup: static names,
    /// literals, and fresh cache entries.
    fn known(&self, name: &str) -> Option<Option<Vec<String>>> {
        if let Some(addrs) = self.names.get(name) {
            return Some(Some(addrs.clone()));
        }
        if name.parse::<IpAddr>().is_ok() {
            return Some(Some(vec![name.to_string()]));
        }
        let state = self.lock();
        let (at, addrs) = state.done.get(name)?;
        (at.elapsed() < RESOLVE_TTL).then(|| (!addrs.is_empty()).then(|| addrs.clone()))
    }

    fn resolve(self: &Arc<Self>, name: &str) -> Option<Vec<String>> {
        match self.known(name) {
            Some(answer) => answer,
            None => {
                self.start(name);
                None
            }
        }
    }

    fn ready(self: &Arc<Self>, name: &str) -> DetachedFuture<()> {
        if self.known(name).is_some() {
            return Box::pin(async { Ok(()) });
        }
        let mut done = self.start(name);
        Box::pin(async move {
            // A dropped sender (the runtime shut down) ends the wait too.
            let _ = done.wait_for(|done| *done).await;
            Ok(())
        })
    }

    /// Start a lookup of `name` unless one is pending; its completion.
    fn start(self: &Arc<Self>, name: &str) -> tokio::sync::watch::Receiver<bool> {
        let mut state = self.lock();
        if let Some(pending) = state.pending.get(name) {
            return pending.clone();
        }
        let (done, receiver) = tokio::sync::watch::channel(false);
        state.pending.insert(name.to_string(), receiver.clone());
        drop(state);
        let (this, name) = (self.clone(), name.to_string());
        self.runtime.spawn(async move {
            let query = (name.clone(), 0u16);
            let mut found: Vec<String> = Vec::new();
            if let Ok(Ok(addrs)) =
                tokio::time::timeout(this.timeout, tokio::net::lookup_host(query)).await
            {
                for addr in addrs {
                    let ip = addr.ip().to_string();
                    if !found.contains(&ip) {
                        found.push(ip);
                    }
                }
            }
            let mut state = this.lock();
            state.pending.remove(&name);
            if state
                .done
                .insert(name.clone(), (Instant::now(), found))
                .is_none()
            {
                state.order.push_back(name);
            }
            while state.order.len() > RESOLVE_CACHE {
                if let Some(oldest) = state.order.pop_front() {
                    state.done.remove(&oldest);
                }
            }
            drop(state);
            let _ = done.send(true);
        });
        receiver
    }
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

/// Resolve `host` (static names, literals, then the host resolver on
/// `runtime`), bounded by `timeout`. Empty when unknown.
async fn lookup(
    runtime: &Handle,
    names: &BTreeMap<String, Vec<String>>,
    host: &str,
    timeout: Duration,
) -> Vec<IpAddr> {
    if let Some(addrs) = names.get(host) {
        return addrs.iter().filter_map(|a| a.parse().ok()).collect();
    }
    if let Ok(ip) = host.parse() {
        return vec![ip];
    }
    let query = (host.to_string(), 0u16);
    let task = runtime
        .spawn(async move { tokio::time::timeout(timeout, tokio::net::lookup_host(query)).await });
    let mut found = Vec::new();
    if let Ok(Ok(Ok(addrs))) = task.await {
        for addr in addrs {
            if !found.contains(&addr.ip()) {
                found.push(addr.ip());
            }
        }
    }
    found
}

/// The host's end of a pumped connection: finished (not reset) when both
/// pump tasks are done, so the guest still drains what arrived.
struct HostEnd(DuplexStream);

impl Drop for HostEnd {
    fn drop(&mut self) {
        self.0.finish();
    }
}

/// A host socket's controls; dropping it stops the socket's reader.
struct EdgeControl {
    socket: std::net::TcpStream,
    stop: CancelToken,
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
    /// refuses fails the write.
    fn set_option(&self, key: &str, value: &Value) -> Result<(), Error> {
        let socket = socket2::SockRef::from(&self.socket);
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
            ("linger", Value::Null) => socket.set_linger(None),
            ("linger", value) => {
                let seconds = count(value)
                    .ok_or_else(|| Error::invalid_argument("linger: not a number of seconds"))?;
                socket.set_linger(Some(Duration::from_secs(seconds)))
            }
            _ => return Err(Error::invalid_argument(format!("unknown option '{key}'"))),
        }
        .map_err(Error::Io)
    }
}

impl Drop for EdgeControl {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// Pump a host socket into a stream pair; the guest's end, its local
/// address and its controls. Must run inside the runtime.
fn terminate(
    tcp: TcpStream,
    capacity: usize,
    drain: Duration,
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

    // Socket → guest. Parks on the guest's room (backpressure), stops when
    // the guest closes (the control drops) or the peer finishes.
    let (to_guest, until) = (host.clone(), stop.clone());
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
    });
    // Guest → socket. Drains everything the guest sent, then the write
    // half drops, sending FIN. Once the guest closes (the control drops),
    // the drain is bounded: a peer that stopped reading cannot hold the
    // task, and the socket, forever.
    let closed = stop.clone();
    tokio::spawn(async move {
        let never = CancelToken::new();
        let deadline = async {
            closed.cancelled().await;
            tokio::time::sleep(drain).await;
        };
        tokio::pin!(deadline);
        loop {
            let bytes = tokio::select! {
                _ = &mut deadline => break,
                read = host.0.read(chunk, &never) => match read {
                    Ok(bytes) if bytes.is_empty() => break,
                    Ok(bytes) => bytes,
                    Err(_) => break,
                },
            };
            let written = tokio::select! {
                _ = &mut deadline => break,
                written = tx.write_all(&bytes) => written,
            };
            if written.is_err() {
                host.0.close();
                break;
            }
        }
    });
    Ok((
        guest,
        local,
        Arc::new(EdgeControl {
            socket: control,
            stop,
        }),
    ))
}

async fn accept_loop(
    listener: tokio::net::TcpListener,
    cell: Weak<Listener>,
    capacity: usize,
    drain: Duration,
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
        if let Ok((stream, local, control)) = terminate(tcp, capacity, drain) {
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

    fn resolve(&self, name: &str) -> Option<Vec<String>> {
        self.resolver.resolve(name)
    }

    fn resolve_ready(&self, name: &str) -> DetachedFuture<()> {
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
        ));
        cell.on_close(Box::new(move || task.abort()));
        Ok(cell)
    }

    fn connect(&self, request: &ConnectRequest, conn: Arc<Conn>, limits: &Limits) {
        let (runtime, names, to) = (
            self.runtime.clone(),
            self.config.names.clone(),
            request.to.clone(),
        );
        let (connect_timeout, resolve_timeout) =
            (self.config.connect_timeout, self.config.resolve_timeout);
        let capacity = limits.stream_capacity;
        let (host_loopback, drain) = (self.config.host_loopback, self.config.close_drain);
        self.runtime.spawn(async move {
            let mut addrs = lookup(&runtime, &names, &to.host, resolve_timeout).await;
            let mut failure = Reason::Unreachable;
            if !host_loopback {
                let before = addrs.len();
                addrs.retain(|ip| !is_local_host(&ip.to_string()));
                if addrs.len() < before {
                    failure = Reason::Denied;
                }
            }
            for ip in addrs {
                let attempt =
                    tokio::time::timeout(connect_timeout, TcpStream::connect((ip, to.port))).await;
                match attempt {
                    Err(_) => failure = Reason::Timeout,
                    Ok(Err(e)) => failure = reason(&e),
                    Ok(Ok(tcp)) => match terminate(tcp, capacity, drain) {
                        Ok((stream, local, control)) => {
                            let remote = SocketAddr::new(ip, to.port).to_string();
                            return conn.open(stream, local, Some(remote), Some(control));
                        }
                        Err(e) => failure = reason(&e),
                    },
                }
            }
            conn.fail(failure);
        });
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
            host_loopback: self.config.host_loopback,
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
    host_loopback: bool,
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
        if !self.host_loopback && ip.is_some_and(|ip| is_local_host(&ip.to_string())) {
            return Err(Error::permission_denied(format!(
                "send to {host}: the host's loopback is not reachable"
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
        let control = EdgeControl {
            socket: socket.try_clone().unwrap(),
            stop: CancelToken::new(),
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
    /// the drain, then the host socket goes: the peer sees the end.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_close_drains_for_a_bounded_time() {
        let mut edge = Edge::with_config(
            Handle::current(),
            EdgeConfig::default().with_close_drain(Duration::from_millis(100)),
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
        // Fill the guest's buffer and the host's socket buffers: the peer
        // never reads.
        let chunk = vec![7u8; 16 * 1024];
        let start = std::time::Instant::now();
        let mut sent = 0usize;
        while start.elapsed() < Duration::from_millis(500) && sent < (16 << 20) {
            match write(
                &mut edge,
                &format!("{conn}/tx"),
                Value::Bytes(chunk.clone()),
            )
            .await
            {
                Ok(_) => sent += chunk.len(),
                Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        }
        write(&mut edge, &conn.to_string(), Value::Null)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        // The writer gave up: the peer reads what was flushed, then the end.
        let mut peer = peer;
        let mut drained = Vec::new();
        // (A reset ends the read as well as a FIN does.)
        let _ = tokio::time::timeout(Duration::from_secs(10), peer.read_to_end(&mut drained))
            .await
            .expect("the host socket was dropped after the drain");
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
}
