//! Runtime-free future helpers: the portable core races and drives futures
//! without an executor dependency.

use std::future::Future;
use std::pin::pin;
use std::sync::{Arc, Weak};
use std::task::{Context, Poll, Wake, Waker};

use structfs_core_store::{DetachedFuture, DetachedStore, Error, NoCodec, Path, Record, Value};

/// A combinator's wrapped provider as its in-flight operations hold it:
/// weakly, so a parked read never keeps the view (and its host sockets)
/// alive. Each operation clones the provider — a handle of `Arc`s — only
/// long enough to start; the started future borrows nothing.
///
/// The providers of one operation are held strongly ([`Pinned`]) from the
/// moment it is created (`read_detached`, `write_detached`) until its first
/// inner operation starts, so an operation created while the view is alive
/// never fails for the view being dropped before it was first polled.
pub(crate) struct Held<N> {
    weak: Weak<N>,
    pinned: Pinned,
}

/// What one operation holds strongly until its first inner operation
/// starts (then every provider it holds is released at once).
#[derive(Clone, Default)]
pub(crate) struct Pinned(Arc<std::sync::Mutex<Vec<Arc<dyn std::any::Any + Send + Sync>>>>);

impl Pinned {
    fn release(&self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

impl<N> Clone for Held<N> {
    fn clone(&self) -> Self {
        Self {
            weak: self.weak.clone(),
            pinned: self.pinned.clone(),
        }
    }
}

/// The error an operation on a dropped view fails with.
fn dropped() -> Error {
    Error::cancelled("the network view was dropped")
}

impl<N: DetachedStore + Clone + Sync + 'static> Held<N> {
    /// Hold `inner` for one operation, pinned by `pinned` until it starts.
    pub fn of(inner: &Arc<N>, pinned: &Pinned) -> Self {
        pinned
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(inner.clone());
        Self {
            weak: Arc::downgrade(inner),
            pinned: pinned.clone(),
        }
    }

    /// The provider, if it is still alive; the operation's pins are
    /// released (it has started).
    fn get(&self) -> Option<N> {
        let inner = self.weak.upgrade().map(|inner| N::clone(&inner));
        self.pinned.release();
        inner
    }

    /// Start a read.
    pub fn read(&self, path: &Path) -> DetachedFuture<Option<Record>> {
        match self.get() {
            Some(mut inner) => inner.read_detached(path),
            None => Box::pin(async { Err(dropped()) }),
        }
    }

    /// Read a value.
    pub async fn value(&self, path: &Path) -> Result<Option<Value>, Error> {
        match self.read(path).await? {
            Some(record) => record.into_value(&NoCodec).map(Some),
            None => Ok(None),
        }
    }

    /// Start a write of a value.
    pub fn write(&self, path: &Path, value: Value) -> DetachedFuture<Path> {
        match self.get() {
            Some(mut inner) => inner.write_detached(path, Record::parsed(value)),
            None => Box::pin(async { Err(dropped()) }),
        }
    }
}

/// Yield once to the executor: pending once (waking itself), then ready.
/// A loop that must retry without anything to park on yields, so it never
/// starves other tasks on a single-threaded executor.
pub(crate) async fn yield_now() {
    let mut yielded = false;
    std::future::poll_fn(|cx| {
        if yielded {
            return Poll::Ready(());
        }
        yielded = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await
}

/// Resolve with the first of `futures` to finish (the lowest index wins a
/// tie): its index and output. Pending forever for none.
pub(crate) async fn any<T>(mut futures: Vec<DetachedFuture<T>>) -> (usize, Result<T, Error>) {
    std::future::poll_fn(|cx| {
        for (i, future) in futures.iter_mut().enumerate() {
            if let Poll::Ready(output) = future.as_mut().poll(cx) {
                return Poll::Ready((i, output));
            }
        }
        Poll::Pending
    })
    .await
}

/// Resolve with whichever future finishes first (`a` wins a tie); the other
/// is dropped.
pub(crate) async fn first<T>(a: impl Future<Output = T>, b: impl Future<Output = T>) -> T {
    let mut a = pin!(a);
    let mut b = pin!(b);
    std::future::poll_fn(|cx| {
        if let Poll::Ready(value) = a.as_mut().poll(cx) {
            return Poll::Ready(value);
        }
        b.as_mut().poll(cx)
    })
    .await
}

/// Poll a future exactly once, with a waker that does nothing.
pub fn poll_once<F: Future>(future: F) -> Poll<F::Output> {
    let mut future = pin!(future);
    future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
}

struct Unpark(std::thread::Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Drive a future to completion on the current thread, parking it between
/// polls. For futures that need no executor (every non-parking read of this
/// crate's providers completes on its first poll).
pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut cx) {
            return value;
        }
        std::thread::park();
    }
}

/// A provider that serves nothing: every read absent, every write
/// refused. For testing combinators over a side that does not serve a
/// path.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct Absent;

#[cfg(test)]
impl structfs_core_store::DetachedReader for Absent {
    fn read_detached(&mut self, _: &Path) -> DetachedFuture<Option<Record>> {
        Box::pin(async { Ok(None) })
    }
}

#[cfg(test)]
impl structfs_core_store::DetachedWriter for Absent {
    fn write_detached(&mut self, to: &Path, _: Record) -> DetachedFuture<Path> {
        let to = to.clone();
        Box::pin(async move { Err(Error::not_found(to)) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A held provider that is gone fails what is started on it.
    #[test]
    fn a_dropped_provider_fails_held_operations() {
        // Pinned until the operation's first start: dropping the view
        // before it does not fail it.
        let inner = Arc::new(Absent);
        let held = Held::of(&inner, &Pinned::default());
        drop(inner);
        assert!(block_on(held.value(&Path::parse("x").unwrap()))
            .unwrap()
            .is_none());
        // Started, it is held weakly: the view is gone now.
        assert!(matches!(
            block_on(held.clone().read(&Path::parse("x").unwrap())),
            Err(Error::Cancelled { .. })
        ));
        assert!(matches!(
            block_on(held.write(&Path::parse("x").unwrap(), Value::Null)),
            Err(Error::Cancelled { .. })
        ));
    }

    #[test]
    fn first_prefers_a_and_falls_back_to_b() {
        assert_eq!(block_on(first(async { 1 }, async { 2 })), 1);
        assert_eq!(block_on(first(std::future::pending(), async { 2 })), 2);
        assert!(
            poll_once(first(std::future::pending::<()>(), std::future::pending())).is_pending()
        );
    }

    #[test]
    fn block_on_waits_for_a_wake_from_another_thread() {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let gate = Arc::new(structfs_service::handles::Gate::new());
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (g, f) = (gate.clone(), flag.clone());
        let waker = std::thread::spawn(move || {
            rx.recv().unwrap();
            f.store(true, std::sync::atomic::Ordering::SeqCst);
            g.notify();
        });
        let value = block_on(async {
            tx.send(()).unwrap();
            gate.wait_until(|| flag.load(std::sync::atomic::Ordering::SeqCst).then_some(7))
                .await
        });
        assert_eq!(value, 7);
        waker.join().unwrap();
    }
}
