//! Bounded, consuming byte streams: consumed bytes are reclaimed, and each
//! direction has an independent capacity and EOF state.
use super::{CancelToken, Gate};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, OnceLock, Weak},
};
use structfs_core_store::{
    DetachedFuture, DetachedReader, DetachedWriter, Error, Path, PathComponent, Record, Value,
};

struct State {
    bytes: VecDeque<u8>,
    closed: bool,
    released: bool,
}
/// Take the first `count` bytes of `bytes` as a vector: two slice copies,
/// not a byte-at-a-time drain.
fn take_front(bytes: &mut VecDeque<u8>, count: usize) -> Vec<u8> {
    let (head, tail) = bytes.as_slices();
    let mut taken = Vec::with_capacity(count);
    let from_head = count.min(head.len());
    taken.extend_from_slice(&head[..from_head]);
    taken.extend_from_slice(&tail[..count - from_head]);
    bytes.drain(..count);
    taken
}

/// Told whenever an observed endpoint's readiness may have changed
/// ([`DuplexStream::observe`]). Called after the stream's locks are
/// released; it must not park.
pub trait StreamObserver: Send + Sync {
    /// The endpoint's readiness may have changed.
    fn changed(&self);
}

impl StreamObserver for Gate {
    fn changed(&self) {
        self.notify();
    }
}

/// The side of a pipe an endpoint's observer watches it from.
const READER: usize = 0;
const WRITER: usize = 1;

type Observer = OnceLock<Weak<dyn StreamObserver>>;

struct Pipe {
    capacity: usize,
    state: Mutex<State>,
    gate: Gate,
    /// The observers of the endpoints reading and writing this pipe
    /// ([`DuplexStream::observe`]), told after the gate.
    observers: [Observer; 2],
}
impl Pipe {
    fn new(capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            capacity,
            state: Mutex::new(State {
                bytes: VecDeque::new(),
                closed: false,
                released: false,
            }),
            gate: Gate::new(),
            observers: [OnceLock::new(), OnceLock::new()],
        })
    }
    /// Wake parked operations and both endpoints' observers.
    fn notify(&self) {
        self.gate.notify();
        for observer in &self.observers {
            if let Some(observer) = observer.get().and_then(Weak::upgrade) {
                observer.changed();
            }
        }
    }
    fn close(&self, release: bool) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        if release {
            state.released = true;
            state.bytes.clear();
        }
        drop(state);
        self.notify();
    }
    async fn read(&self, max: usize, cancel: &CancelToken) -> Result<Vec<u8>, Error> {
        if max == 0 {
            return Err(Error::invalid_argument("read size must be positive"));
        }
        let result = self
            .gate
            .wait_until_cancellable(cancel, || {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.released {
                    return Some(Err(Error::cancelled("stream released")));
                }
                if !state.bytes.is_empty() || state.closed {
                    let count = max.min(state.bytes.len());
                    return Some(Ok(take_front(&mut state.bytes, count)));
                }
                None
            })
            .await
            .map_err(|e| e.into_error("stream read cancelled"))?;
        self.notify();
        result
    }
    async fn write(&self, bytes: &[u8], cancel: &CancelToken) -> Result<(), Error> {
        if bytes.len() > self.capacity {
            return Err(Error::resource_limit(
                "write exceeds stream capacity; chunk it",
            ));
        }
        let result = self
            .gate
            .wait_until_cancellable(cancel, || {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.closed {
                    return Some(Err(Error::cancelled("stream write side closed")));
                }
                if bytes.len() <= self.capacity - state.bytes.len() {
                    state.bytes.extend(bytes);
                    return Some(Ok(()));
                }
                None
            })
            .await
            .map_err(|e| e.into_error("stream write cancelled"))?;
        self.notify();
        result
    }
}

/// An advisory snapshot of one endpoint: the byte counts each direction can
/// move now, and how each direction has ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct StreamReadiness {
    /// Bytes a read would return now (`rx/{max}` returns at most this many).
    pub readable_bytes: usize,
    /// Bytes a write would accept now without parking; 0 once transmit is
    /// closed.
    pub writable_bytes: usize,
    /// The peer finished transmitting and every queued byte has been read.
    /// Unset after a [`reset`](Self::reset), whose bytes were discarded.
    pub eof: bool,
    /// This end's transmit is closed (by `shutdown_write`, `finish` or a close).
    pub write_closed: bool,
    /// Set once either end has been closed outright (rather than half-closed).
    pub closed: bool,
    /// This end's receive was torn down by a close at either end: queued
    /// bytes were discarded and no more will arrive. A peer that
    /// [`finish`](DuplexStream::finish)es leaves it unset, so its last bytes
    /// and EOF still arrive.
    pub reset: bool,
}
/// An endpoint owns both half-streams. Share it with Arc; dropping the last
/// owner closes the stream, discarding buffers and waking both ends (unless
/// the endpoint [`finish`](Self::finish)ed). A cancelled operation transfers
/// no bytes; a successful write transfers the entire chunk atomically.
pub struct DuplexStream {
    rx: Arc<Pipe>,
    tx: Arc<Pipe>,
    finished: std::sync::atomic::AtomicBool,
}
impl DuplexStream {
    /// Two connected endpoints, each with `capacity_per_direction` bytes of
    /// buffer in each direction. Wrap them in `Arc` to share an endpoint.
    pub fn pair(capacity_per_direction: usize) -> Result<(Self, Self), Error> {
        if capacity_per_direction == 0 {
            return Err(Error::invalid_argument("stream capacity must be positive"));
        }
        let a = Pipe::new(capacity_per_direction);
        let b = Pipe::new(capacity_per_direction);
        let endpoint = |rx, tx| Self {
            rx,
            tx,
            finished: std::sync::atomic::AtomicBool::new(false),
        };
        Ok((endpoint(a.clone(), b.clone()), endpoint(b, a)))
    }
    pub async fn read(&self, max: usize, cancel: &CancelToken) -> Result<Vec<u8>, Error> {
        self.rx.read(max, cancel).await
    }
    pub async fn write(&self, bytes: &[u8], cancel: &CancelToken) -> Result<(), Error> {
        self.tx.write(bytes, cancel).await
    }
    /// Read without parking: `Ok(None)` when nothing has arrived yet,
    /// `Ok(Some(bytes))` with at most `max` bytes, and `Ok(Some(empty))`
    /// exactly at EOF. A zero `max` is `InvalidArgument`; a torn-down
    /// receive is `Cancelled`, as for [`read`](Self::read).
    pub fn try_read(&self, max: usize) -> Result<Option<Vec<u8>>, Error> {
        if max == 0 {
            return Err(Error::invalid_argument("read size must be positive"));
        }
        let mut state = self.rx.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.released {
            return Err(Error::cancelled("stream released"));
        }
        if state.bytes.is_empty() && !state.closed {
            return Ok(None);
        }
        let count = max.min(state.bytes.len());
        let bytes = take_front(&mut state.bytes, count);
        drop(state);
        self.rx.notify();
        Ok(Some(bytes))
    }
    /// Write without parking: the whole chunk or nothing. A chunk larger
    /// than the room available now (`writable_bytes`) is `Overloaded`, even
    /// one larger than the capacity; a closed transmit is `Cancelled`, as for
    /// [`write`](Self::write). An empty chunk is accepted and moves nothing.
    pub fn try_write(&self, bytes: &[u8]) -> Result<(), Error> {
        let mut state = self.tx.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return Err(Error::cancelled("stream write side closed"));
        }
        let room = self.tx.capacity - state.bytes.len();
        if bytes.len() > room {
            return Err(Error::overloaded(format!(
                "write of {} bytes exceeds the {room} bytes of room",
                bytes.len()
            )));
        }
        state.bytes.extend(bytes);
        drop(state);
        self.tx.notify();
        Ok(())
    }
    /// Also tell `observer` whenever this endpoint's readiness may have
    /// changed: bytes arrive or are taken in either direction, or either
    /// direction ends. One [`Gate`] can observe many endpoints, so a caller
    /// parks on it once for all of them; an observer per endpoint can mark
    /// which one changed. Held weakly; set once per endpoint — a later call
    /// is ignored.
    pub fn observe<O: StreamObserver + 'static>(&self, observer: &Arc<O>) {
        let weak =
            || -> Weak<dyn StreamObserver> { Arc::downgrade(observer) as Weak<dyn StreamObserver> };
        let _ = self.rx.observers[READER].set(weak());
        let _ = self.tx.observers[WRITER].set(weak());
    }
    /// Half-close: the peer drains queued bytes, then reads EOF. Receive stays open.
    pub fn shutdown_write(&self) {
        self.tx.close(false);
    }
    /// Graceful close, the counterpart of a socket `close`: transmit ends
    /// like [`shutdown_write`](Self::shutdown_write), so the peer still
    /// drains what was queued and then reads EOF, while receive is torn down
    /// (its queue discarded, the peer's further writes failing). Dropping a
    /// finished endpoint no longer discards the peer's unread bytes.
    /// Idempotent.
    pub fn finish(&self) {
        self.finished
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.tx.close(false);
        self.rx.close(true);
    }
    /// Request teardown: discard queues and fail all parked operations, at
    /// both ends. Non-blocking and idempotent; there is nothing left to join.
    pub fn close(&self) {
        self.rx.close(true);
        self.tx.close(true);
    }
    /// Advisory snapshot; another consumer may change readiness before an operation.
    pub fn readiness(&self) -> StreamReadiness {
        // Never hold both mutexes: the peer observes these pipes in reverse order.
        let (readable_bytes, eof, reset) = {
            let state = self.rx.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                state.bytes.len(),
                // A reset discarded the queue: not a graceful end.
                state.closed && state.bytes.is_empty() && !state.released,
                state.released,
            )
        };
        let state = self.tx.state.lock().unwrap_or_else(|e| e.into_inner());
        StreamReadiness {
            readable_bytes,
            eof,
            reset,
            closed: reset || state.released,
            write_closed: state.closed,
            writable_bytes: if state.closed {
                0
            } else {
                self.tx.capacity - state.bytes.len()
            },
        }
    }
    /// Wait for receive data/EOF or transmit capacity. Specify only interests
    /// needed by the caller; writable sockets usually become ready immediately.
    pub async fn ready(
        &self,
        read: bool,
        write: bool,
        cancel: &CancelToken,
    ) -> Result<StreamReadiness, Error> {
        if !read && !write {
            return Err(Error::invalid_argument("readiness needs an interest"));
        }
        let check = || {
            let r = self.readiness();
            (r.closed
                || (read && (r.readable_bytes > 0 || r.eof))
                || (write && (r.writable_bytes > 0 || r.write_closed)))
                .then_some(r)
        };
        tokio::select! {
            r = self.rx.gate.wait_until_cancellable(cancel, check) => r,
            r = self.tx.gate.wait_until_cancellable(cancel, check) => r,
        }
        .map_err(|e| e.into_error("stream readiness cancelled"))
    }
    /// Mount this endpoint through the standard consuming stream protocol.
    pub fn store(self: &Arc<Self>) -> StreamStore {
        StreamStore(self.clone())
    }
}
impl Drop for DuplexStream {
    fn drop(&mut self) {
        // A finished endpoint already ended both halves; closing again
        // would discard the bytes it left for the peer to drain.
        if !self.finished.load(std::sync::atomic::Ordering::SeqCst) {
            self.close();
        }
    }
}

impl StreamReadiness {
    /// The readiness as the stream store serves it: a map of its fields.
    fn to_value(self) -> Value {
        let count = |n: usize| Value::Integer(i64::try_from(n).unwrap_or(i64::MAX));
        Value::Map(std::collections::BTreeMap::from([
            ("readable_bytes".into(), count(self.readable_bytes)),
            ("writable_bytes".into(), count(self.writable_bytes)),
            ("eof".into(), Value::Bool(self.eof)),
            ("write_closed".into(), Value::Bool(self.write_closed)),
            ("closed".into(), Value::Bool(self.closed)),
            ("reset".into(), Value::Bool(self.reset)),
        ]))
    }
}

/// The schema a write-only action path reads as: a `write` accepting
/// `accepts` (`"bytes"` or `"null"`).
fn action_schema(accepts: &str) -> Value {
    let text = |s: &str| Value::String(s.into());
    Value::Map(std::collections::BTreeMap::from([
        (
            "type".into(),
            Value::Map(std::collections::BTreeMap::from([(
                "name".into(),
                text("action"),
            )])),
        ),
        ("method".into(), text("write")),
        ("accepts".into(), text(accepts)),
        ("returns".into(), text("void")),
    ]))
}

/// Paths relative to an explicitly granted stream handle:
/// read `rx/{max}` -> Bytes (empty means EOF; `max` is a canonical decimal),
/// write `tx` -> Bytes; read `ready/{read|write|both}` parks; write Null to
/// `shutdown` half-closes, write Null to the root closes.
///
/// Reading the root returns the advisory [`StreamReadiness`] snapshot, without
/// parking, and each of its fields reads back beneath it
/// (`readable_bytes`, ...). The write-only actions `tx` and `shutdown` read
/// as their schema (`method: write`, `accepts: bytes` or `null`). Any other
/// path reads as absent. No transport
/// creates ambient network authority.
#[derive(Clone)]
pub struct StreamStore(Arc<DuplexStream>);
impl DetachedReader for StreamStore {
    fn read_detached(&mut self, path: &Path) -> DetachedFuture<Option<Record>> {
        let stream = self.0.clone();
        let path = path.clone();
        Box::pin(async move {
            let parts: Vec<_> = path.iter().collect();
            let cancel = CancelToken::new();
            let value = match parts.as_slice() {
                ["rx", max] => {
                    let max = PathComponent::id_of(max)
                        .and_then(|max| usize::try_from(max).ok())
                        .ok_or_else(|| {
                            Error::invalid_argument(format!("invalid read size '{max}'"))
                        })?;
                    Value::Bytes(stream.read(max, &cancel).await?)
                }
                ["ready", interest @ ("read" | "write" | "both")] => stream
                    .ready(*interest != "write", *interest != "read", &cancel)
                    .await?
                    .to_value(),
                // Write-only actions read as their schema, navigable beneath.
                [action @ ("tx" | "shutdown"), ..] => {
                    let accepts = if *action == "tx" { "bytes" } else { "null" };
                    return Ok(action_schema(accepts)
                        .get(&path.slice(1, path.len()))
                        .cloned()
                        .map(Record::parsed));
                }
                // The root and its fields: a non-parking readiness snapshot.
                _ => {
                    return Ok(stream
                        .readiness()
                        .to_value()
                        .get(&path)
                        .cloned()
                        .map(Record::parsed))
                }
            };
            Ok(Some(Record::parsed(value)))
        })
    }
}
impl DetachedWriter for StreamStore {
    fn write_detached(&mut self, path: &Path, data: Record) -> DetachedFuture<Path> {
        let stream = self.0.clone();
        let path = path.clone();
        Box::pin(async move {
            let value = data.into_value(&structfs_core_store::NoCodec)?;
            if path.is_empty() && value.is_null() {
                stream.close();
            } else if path.to_string() == "shutdown" && value.is_null() {
                stream.shutdown_write();
            } else if path.to_string() == "tx" {
                let Value::Bytes(bytes) = value else {
                    return Err(Error::invalid_argument("tx expects Bytes"));
                };
                stream.write(&bytes, &CancelToken::new()).await?;
            } else {
                return Err(Error::not_found(path.clone()));
            }
            Ok(path)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Assert a future has not resolved, by polling it exactly once. Unlike a
    /// short `timeout`, this cannot pass or fail on scheduler luck.
    async fn assert_pending<F: std::future::Future + Unpin>(future: &mut F) {
        std::future::poll_fn(|cx| {
            assert!(std::pin::Pin::new(&mut *future).poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
    }

    #[tokio::test]
    async fn backpressure_half_close_and_reverse_traffic() {
        let (a, b) = DuplexStream::pair(4).unwrap();
        let cancel = CancelToken::new();
        a.write(b"abcd", &cancel).await.unwrap();
        assert_eq!(a.readiness().writable_bytes, 0);
        assert!(a.write(b"large", &cancel).await.is_err());
        let write = a.write(b"ef", &cancel);
        tokio::pin!(write);
        assert_pending(&mut write).await;
        assert_eq!(b.read(2, &cancel).await.unwrap(), b"ab");
        write.await.unwrap();
        a.shutdown_write();
        assert_eq!(b.read(4, &cancel).await.unwrap(), b"cdef");
        assert!(b.read(1, &cancel).await.unwrap().is_empty());
        b.write(b"back", &cancel).await.unwrap();
        assert_eq!(a.read(4, &cancel).await.unwrap(), b"back");
    }
    #[tokio::test]
    async fn cancel_and_close_wake_without_transferring_bytes() {
        let (a, b) = DuplexStream::pair(1).unwrap();
        let cancel = CancelToken::new();
        a.write(b"a", &cancel).await.unwrap();
        cancel.cancel();
        assert!(a.write(b"b", &cancel).await.is_err());
        assert_eq!(b.read(1, &CancelToken::new()).await.unwrap(), b"a");
        let token = CancelToken::new();
        let waiting = b.ready(true, false, &token);
        // Drop closes the endpoint, including waking a peer with no data.
        drop(a);
        assert!(waiting.await.unwrap().closed);
        assert!(b.read(1, &CancelToken::new()).await.is_err());
    }

    #[tokio::test]
    async fn the_store_root_is_readiness_and_unknown_paths_are_absent() {
        use structfs_core_store::path;
        let (a, b) = DuplexStream::pair(4).unwrap();
        let (a, b) = (Arc::new(a), Arc::new(b));
        b.write(b"ab", &CancelToken::new()).await.unwrap();
        let mut store = a.store();
        let read = |p: Path| {
            let mut store = store.clone();
            async move {
                store
                    .read_detached(&p)
                    .await
                    .map(|r| r.map(|r| r.as_value().unwrap().clone()))
            }
        };
        let root = read(path!("")).await.unwrap().unwrap();
        assert_eq!(root, a.readiness().to_value());
        // Each listed field reads back beneath the root.
        let Value::Map(fields) = &root else {
            panic!("readiness is a map")
        };
        for (key, value) in fields {
            let at = Path::parse(key).unwrap();
            assert_eq!(read(at).await.unwrap().as_ref(), Some(value));
        }
        for absent in [
            path!("nope"),
            path!("rx"),
            path!("ready/sideways"),
            path!("tx/more"),
        ] {
            assert_eq!(read(absent).await.unwrap(), None);
        }
        // Write-only actions read as their schema.
        for (action, accepts) in [(path!("tx"), "bytes"), (path!("shutdown"), "null")] {
            let schema = read(action.clone()).await.unwrap().expect("action schema");
            assert_eq!(schema.get(&path!("method")), Some(&Value::from("write")));
            assert_eq!(schema.get(&path!("accepts")), Some(&Value::from(accepts)));
            let field = action.join(&path!("accepts"));
            assert_eq!(read(field).await.unwrap(), Some(Value::from(accepts)));
        }
        // One spelling per read size.
        for size in ["05", "007", "x"] {
            let at = path!("rx").join(&Path::parse(size).unwrap());
            assert!(matches!(read(at).await, Err(Error::InvalidArgument { .. })));
        }
        let bytes = store.read_detached(&path!("rx/2")).await.unwrap().unwrap();
        assert_eq!(bytes.as_value(), Some(&Value::Bytes(b"ab".to_vec())));
    }

    #[test]
    fn try_read_and_try_write_never_park() {
        let (a, b) = DuplexStream::pair(4).unwrap();
        assert_eq!(b.try_read(4).unwrap(), None, "nothing yet");
        assert!(matches!(b.try_read(0), Err(Error::InvalidArgument { .. })));
        a.try_write(b"").unwrap();
        a.try_write(b"abc").unwrap();
        assert_eq!(a.readiness().writable_bytes, 1);
        // Larger than the room now, and larger than the capacity: both
        // Overloaded, and nothing moves.
        for chunk in [&b"de"[..], b"toolong"] {
            assert!(matches!(a.try_write(chunk), Err(Error::Overloaded { .. })));
        }
        assert_eq!(b.readiness().readable_bytes, 3);
        assert_eq!(b.try_read(2).unwrap().unwrap(), b"ab");
        a.shutdown_write();
        assert!(matches!(a.try_write(b"x"), Err(Error::Cancelled { .. })));
        assert_eq!(b.try_read(4).unwrap().unwrap(), b"c");
        assert_eq!(b.try_read(4).unwrap().unwrap(), b"", "EOF");
        assert!(b.readiness().eof);
        a.close();
        let r = b.readiness();
        assert!(r.reset && r.closed, "{r:?}");
        assert!(!r.eof, "a reset is not a graceful end: {r:?}");
        assert!(matches!(b.try_read(1), Err(Error::Cancelled { .. })));
    }

    #[test]
    fn finish_leaves_the_peer_its_bytes_and_eof() {
        let (a, b) = DuplexStream::pair(8).unwrap();
        a.try_write(b"bye").unwrap();
        b.try_write(b"lost").unwrap();
        a.finish();
        a.finish();
        drop(a);
        let r = b.readiness();
        assert!(!r.reset && r.closed && !r.eof && r.readable_bytes == 3);
        assert_eq!(b.try_read(8).unwrap().unwrap(), b"bye");
        assert!(b.readiness().eof);
        assert_eq!(b.try_read(8).unwrap().unwrap(), b"");
        // The finished end no longer receives.
        assert!(matches!(b.try_write(b"x"), Err(Error::Cancelled { .. })));
    }

    #[tokio::test]
    async fn zero_sized_arguments_are_invalid_not_capacity_failures() {
        assert!(matches!(
            DuplexStream::pair(0),
            Err(Error::InvalidArgument { .. })
        ));
        let (a, _b) = DuplexStream::pair(1).unwrap();
        let cancel = CancelToken::new();
        assert!(matches!(
            a.read(0, &cancel).await,
            Err(Error::InvalidArgument { .. })
        ));
        assert!(matches!(
            a.ready(false, false, &cancel).await,
            Err(Error::InvalidArgument { .. })
        ));
        // Capacity failures stay capacity failures.
        assert!(matches!(
            a.write(b"too long", &cancel).await,
            Err(Error::ResourceLimit { .. })
        ));
    }

    /// Reads take bytes in order across the ring buffer's wrap.
    #[test]
    fn reads_take_bytes_in_order_across_the_wrap() {
        let mut ring: VecDeque<u8> = VecDeque::with_capacity(4);
        ring.extend(b"abcd");
        assert_eq!(take_front(&mut ring, 3), b"abc");
        ring.extend(b"efg");
        assert!(!ring.as_slices().1.is_empty(), "the ring wrapped");
        assert_eq!(take_front(&mut ring, 3), b"def");
        assert_eq!(take_front(&mut ring, 1), b"g");
        let (a, b) = DuplexStream::pair(4).unwrap();
        for _ in 0..3 {
            b.try_write(b"xyz").unwrap();
            assert_eq!(a.try_read(2).unwrap().unwrap(), b"xy");
            assert_eq!(a.try_read(8).unwrap().unwrap(), b"z");
        }
    }

    /// One observer gate wakes for every change to the endpoints it
    /// observes, whichever end makes it: arrivals, room freed, ends.
    #[tokio::test]
    async fn an_observer_wakes_for_either_direction_of_many_endpoints() {
        let observer = Arc::new(Gate::new());
        let (a, b) = DuplexStream::pair(4).unwrap();
        let (c, d) = DuplexStream::pair(4).unwrap();
        a.observe(&observer);
        c.observe(&observer);
        // A second observer for the same endpoint is ignored.
        a.observe(&Arc::new(Gate::new()));
        // Arrival at `a` (b writes), a's own write, room at `a` (b reads),
        // and `c`'s end.
        let changes: [Box<dyn Fn()>; 4] = [
            Box::new(|| b.try_write(b"x").unwrap()),
            Box::new(|| a.try_write(b"y").unwrap()),
            Box::new(|| drop(b.try_read(1).unwrap())),
            Box::new(|| d.shutdown_write()),
        ];
        for change in changes {
            // Parks once (its first check fails), then wakes on a notify.
            let parked = {
                let observer = observer.clone();
                tokio::spawn(async move {
                    let mut first = true;
                    observer
                        .wait_until(|| (!std::mem::replace(&mut first, false)).then_some(()))
                        .await
                })
            };
            tokio::task::yield_now().await;
            assert!(!parked.is_finished());
            change();
            tokio::time::timeout(std::time::Duration::from_secs(5), parked)
                .await
                .expect("the observer woke")
                .unwrap();
        }
        assert!(c.readiness().eof);
        drop(observer);
        // A dropped observer is skipped.
        b.try_write(b"z").unwrap();
    }
}
