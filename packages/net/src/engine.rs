//! The store every socket-owning provider shares: path routing, handle
//! tables with bounded budgets and canonical decimal ids, and the protocol
//! rules. A provider supplies only its transport, as a [`Backend`].

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use structfs_core_store::{DetachedFuture, Error, Path, PathComponent, Value};

use crate::cells::{Conn, Listener, Socket};
use crate::schema::{
    action_read, bytes_of, check_option, handle_of, read_static, resolved, template_of,
    BindRequest, ConnectRequest, Kind, ListenRequest, SendRequest,
};

/// Bounds on one provider view: handle budgets (exhausted: `ResourceLimit`)
/// and buffer sizes.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Limits {
    /// Live listeners.
    pub listeners: usize,
    /// Live connections, connecting, open or accepted.
    pub conns: usize,
    /// Live UDP sockets.
    pub sockets: usize,
    /// The largest backlog a listen may ask for (and the default).
    pub backlog: usize,
    /// Bytes buffered per connection direction (what `room` starts at).
    pub stream_capacity: usize,
    /// Datagrams queued per socket; beyond it, arrivals are dropped.
    pub datagram_queue: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            listeners: 64,
            conns: 1024,
            sockets: 64,
            backlog: 128,
            stream_capacity: 64 * 1024,
            datagram_queue: 256,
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
    /// lookup is pending (a backend that looks names up starts one).
    fn resolve(&self, name: &str) -> Option<Vec<String>>;
    /// Park until a lookup of `name` is done, starting one if none is
    /// pending. Backends that know every name at once never park.
    fn resolve_ready(&self, _name: &str) -> DetachedFuture<()> {
        Box::pin(async { Ok(()) })
    }
    /// Open a listener with the given (clamped) backlog.
    fn listen(
        &self,
        request: &ListenRequest,
        backlog: usize,
        limits: &Limits,
    ) -> Result<Arc<Listener>, Error>;
    /// Start a connect; the backend drives `conn` to open or failed.
    fn connect(&self, request: &ConnectRequest, conn: Arc<Conn>, limits: &Limits);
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
}

/// One provider view: a backend plus its handle tables.
pub(crate) struct Engine {
    backend: Box<dyn Backend>,
    limits: Limits,
    tables: Mutex<Tables>,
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
        Arc::new(Self {
            backend: Box::new(backend),
            limits,
            tables: Mutex::new(Tables::default()),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Tables> {
        self.tables.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Close every handle of this view (see [`Release`]). Ids keep
    /// counting: a later handle never reuses a released one's.
    pub fn release(&self) {
        let (listeners, conns, sockets) = {
            let mut tables = self.lock();
            (
                std::mem::take(&mut tables.listeners.items),
                std::mem::take(&mut tables.conns.items),
                std::mem::take(&mut tables.sockets.items),
            )
        };
        listeners.values().for_each(|l| l.close());
        conns.values().for_each(|c| c.close());
        sockets.values().for_each(|s| s.close());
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

    fn accept(&self, listener: &Listener) -> Result<Option<Value>, Error> {
        let mut tables = self.lock();
        if listener.pending() == 0 {
            return Ok(None);
        }
        tables.conns.room(self.limits.conns, "connection")?;
        let Some(incoming) = listener.take() else {
            return Ok(None);
        };
        let id = tables.conns.insert(Conn::accepted(incoming));
        Ok(Some(Kind::Conn.link(id)))
    }

    /// Serve a read. Parks only beneath `ready`, and then without holding
    /// the engine: a dropped provider closes its handles, failing the park.
    pub async fn read(self: Arc<Self>, path: Path) -> Result<Option<Value>, Error> {
        if let Some(value) = read_static(&path) {
            return Ok(value);
        }
        let parts: Vec<&str> = path.iter().collect();
        let rest = |n: usize| path.slice(n, path.len());
        match parts.as_slice() {
            ["interfaces", ..] => return Ok(self.backend.interfaces().get(&rest(1)).cloned()),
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
                done.await?;
                let addrs = engine
                    .upgrade()
                    .and_then(|engine| engine.backend.resolve(&name))
                    .unwrap_or_default();
                return Ok(Some(resolved(&addrs)));
            }
            ["resolve", name, ..] => {
                let Some(name) = PathComponent::key_of(name) else {
                    return Ok(None);
                };
                return Ok(self
                    .backend
                    .resolve(&name)
                    .and_then(|addrs| resolved(&addrs).get(&rest(2)).cloned()));
            }
            _ => {}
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
                let listener = self.backend.listen(&request, backlog, &self.limits)?;
                return Ok(Kind::Listener.path(tables.listeners.insert(listener)));
            }
            ["tcp", "connect"] => {
                let request = ConnectRequest::from_value(&value)?;
                let conn = Conn::connecting(request.to.to_string(), request.options.clone());
                let id = {
                    let mut tables = self.lock();
                    tables.conns.room(self.limits.conns, "connection")?;
                    tables.conns.insert(conn.clone())
                };
                self.backend.connect(&request, conn, &self.limits);
                return Ok(Kind::Conn.path(id));
            }
            ["udp", "bind"] => {
                let request = BindRequest::from_value(&value)?;
                let mut tables = self.lock();
                tables.sockets.room(self.limits.sockets, "socket")?;
                let socket = self.backend.bind(&request, &self.limits)?;
                return Ok(Kind::Socket.path(tables.sockets.insert(socket)));
            }
            _ => {}
        }
        let Some((kind, Some(id), rest)) = handle_of(&path) else {
            return Err(match template_of(&path) {
                Some(_) => read_only(&path),
                None => Error::not_found(path),
            });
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
                        conn.set_option(&key, check_option(&key, &value)?)?
                    }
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
                socket.sender.send(request.to, request.bytes).await?;
            }
            Kind::Listener => {
                self.listener(id)
                    .ok_or_else(|| Error::not_found(path.clone()))?;
                return Err(self.refuse(&path));
            }
        }
        Ok(path)
    }

    fn refuse(&self, path: &Path) -> Error {
        match template_of(path) {
            Some(_) => read_only(path),
            None => Error::not_found(path.clone()),
        }
    }

    /// A write to a handle itself: Null closes (unknown: a no-op), anything
    /// else is a `Conflict` (handles are not overwritten) or `NotFound`.
    fn write_handle(&self, kind: Kind, id: u64, path: Path, value: Value) -> Result<Path, Error> {
        let mut tables = self.lock();
        if value.is_null() {
            match kind {
                Kind::Listener => {
                    if let Some(l) = tables.listeners.items.remove(&id) {
                        drop(tables);
                        l.close();
                    }
                }
                Kind::Conn => {
                    if let Some(c) = tables.conns.items.remove(&id) {
                        drop(tables);
                        c.close();
                    }
                }
                Kind::Socket => {
                    if let Some(s) = tables.sockets.items.remove(&id) {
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
            (format!("{conn}/nope"), "missing"),
            (format!("{socket}/nope"), "missing"),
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
