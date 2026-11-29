//! Runtime-free future helpers: the portable core races and drives futures
//! without an executor dependency.

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};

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

#[cfg(test)]
mod tests {
    use super::*;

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
