//! The joins nobody else awaits: unsupervised handles' cleanup the store
//! closed by itself (or whose release future was dropped), kept, pruned,
//! and awaited by `HandleStore::join`.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{MutexGuard, Weak};
use std::task::{Context, Poll, Waker};

use structfs_core_store::{DetachedFuture, Error};

use super::protocol::HandleProtocol;
use super::table::{Inner, Released};

/// Joins of unsupervised handles the store closed but nobody awaited: the
/// store's own closes (`close`, ageing, external cancellation, a store
/// closed mid-open) and releases whose future was dropped before its join
/// finished. [`HandleStore::join`](super::HandleStore) awaits them.
#[derive(Default)]
pub(super) struct Unjoined {
    joins: Vec<DetachedFuture<()>>,
    failures: u64,
    /// When `joins` reaches this length, poll every kept join once and drop
    /// the finished ones, then double it: amortized constant work per join,
    /// and the list stays proportional to the joins still running.
    prune_at: usize,
    /// How many joins are out of `joins` being polled outside the lock (a
    /// new batch, or a prune), plus one per `close` still deferring the
    /// joins of the handles it drained. A `HandleStore::join` that sees this
    /// non-zero is not done (and counts it as remaining): the survivors come
    /// back, and wake it, when the polling or the close finishes.
    polling: usize,
    /// Joins taken by `HandleStore::join` calls in progress and not yet
    /// finished, so one `join` does not finish while another holds work.
    #[cfg(feature = "runtime")]
    held: usize,
    /// Waiting `HandleStore::join` calls, woken whenever a join is deferred
    /// or finishes, or an open in progress ends.
    wakers: Vec<Waker>,
}

impl Unjoined {
    fn wake(&mut self) {
        for waker in self.wakers.drain(..) {
            waker.wake();
        }
    }
}

/// The smallest [`Unjoined::prune_at`].
const MIN_PRUNE_AT: usize = 16;

/// Poll `join` once without a waker, folding a completed failure into
/// `failures`. `Some` while it is still running.
///
/// With `runtime`, a join deferred outside a Tokio runtime (a `close` on a
/// plain thread) is not polled here: a protocol's join may use Tokio timers,
/// which need one. It is kept, and first polled by `HandleStore::join`.
fn poll_once(mut join: DetachedFuture<()>, failures: &mut u64) -> Option<DetachedFuture<()>> {
    #[cfg(feature = "runtime")]
    if tokio::runtime::Handle::try_current().is_err() {
        return Some(join);
    }
    let mut cx = Context::from_waker(Waker::noop());
    match catch_unwind(AssertUnwindSafe(|| join.as_mut().poll(&mut cx))) {
        Ok(Poll::Pending) => Some(join),
        Ok(Poll::Ready(Ok(()))) => None,
        Ok(Poll::Ready(Err(_))) | Err(_) => {
            *failures += 1;
            None
        }
    }
}

/// Joins still running, and how many failed.
struct Polled {
    joins: Vec<DetachedFuture<()>>,
    failures: u64,
}

/// [`poll_once`] each of `joins`.
fn poll_all(joins: Vec<DetachedFuture<()>>) -> Polled {
    let mut failures = 0;
    let joins = joins
        .into_iter()
        .filter_map(|join| poll_once(join, &mut failures))
        .collect();
    Polled { joins, failures }
}

/// A `close` in progress, counted in [`Unjoined::polling`] until it ends
/// (however it ends, including a panic in protocol code), so a concurrent
/// `HandleStore::join` neither finishes nor reports quiescent before the
/// joins of the handles it drained arrive.
pub(super) struct Closing<'a, P: HandleProtocol>(&'a Inner<P>);

impl<P: HandleProtocol> Drop for Closing<'_, P> {
    fn drop(&mut self) {
        let mut unjoined = self.0.lock_unjoined();
        unjoined.polling -= 1;
        unjoined.wake();
    }
}

impl<P: HandleProtocol> Inner<P> {
    fn lock_unjoined(&self) -> MutexGuard<'_, Unjoined> {
        self.unjoined.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Count a close in progress until the returned guard drops.
    pub(super) fn begin_closing(&self) -> Closing<'_, P> {
        self.lock_unjoined().polling += 1;
        Closing(self)
    }

    /// How many deferred joins the store keeps, for tests.
    #[cfg(all(test, feature = "runtime"))]
    pub(super) fn unjoined_len(&self) -> usize {
        self.lock_unjoined().joins.len()
    }

    /// Wake every waiting `HandleStore::join`.
    pub(super) fn wake_joiners(&self) {
        self.lock_unjoined().wake();
    }

    /// The protocol's `join` for an unsupervised handle, failing if its
    /// `close` panicked.
    ///
    /// Building the future is protocol code too: a panic there becomes a
    /// failed join (reported in `JoinReport::failures`) instead of unwinding
    /// through a close, release, sweep or discard.
    pub(super) fn join_future(&self, released: Released<P::Handle>) -> DetachedFuture<()> {
        let panicked = released.close.panicked();
        let handle = released.handle;
        let wait = match catch_unwind(AssertUnwindSafe(|| self.protocol.join(handle))) {
            Ok(wait) => wait,
            Err(_) => {
                return Box::pin(async {
                    Err(Error::store("handle", "join", "protocol join panicked"))
                })
            }
        };
        Box::pin(async move {
            wait.await?;
            if panicked {
                return Err(Error::store("handle", "close", "shutdown hook panicked"));
            }
            Ok(())
        })
    }

    /// Keep unsupervised joins that nobody is awaiting, for
    /// `HandleStore::join`. Each is polled once first, and kept only if it is
    /// still running; the kept list is pruned the same way whenever it
    /// doubles, so it stays proportional to the joins still running.
    pub(super) fn defer_joins(&self, joins: Vec<DetachedFuture<()>>) {
        if joins.is_empty() {
            return;
        }
        // Protocol code is polled outside the lock; `polling` counts the
        // joins being polled, so a concurrent `HandleStore::join` neither
        // finishes nor reports them missing in the meantime.
        let batch = joins.len();
        self.lock_unjoined().polling += batch;
        let prune = {
            let mut running = poll_all(joins);
            let mut unjoined = self.lock_unjoined();
            unjoined.failures += running.failures;
            unjoined.joins.append(&mut running.joins);
            unjoined.polling -= batch;
            if unjoined.joins.len() < unjoined.prune_at.max(MIN_PRUNE_AT) {
                unjoined.wake();
                return;
            }
            // Prune: poll every kept join once (counted in `polling`).
            // Raising the threshold meanwhile keeps a concurrent defer from
            // starting a second prune.
            unjoined.prune_at = usize::MAX;
            let prune = std::mem::take(&mut unjoined.joins);
            unjoined.polling += prune.len();
            prune
        };
        let pruned = prune.len();
        let mut running = poll_all(prune);
        let mut unjoined = self.lock_unjoined();
        unjoined.failures += running.failures;
        unjoined.joins.append(&mut running.joins);
        unjoined.prune_at = (unjoined.joins.len() * 2).max(MIN_PRUNE_AT);
        unjoined.polling -= pruned;
        unjoined.wake();
    }

    /// Wait at most `timeout` until every deferred join has finished and no
    /// open is in progress, for `HandleStore::join` (which closes the store
    /// first, so opens in progress can only end, deferring their joins).
    ///
    /// Every poll re-takes what was deferred since the last one, so joins
    /// deferred while waiting — an open installing into the closed store, a
    /// release future dropped meanwhile, a prune in progress — are waited for
    /// too. Returns `(remaining, failures)`: `failures` are those this call
    /// saw, and `remaining` is every unfinished join the store knows of — held here,
    /// held by a concurrent `join`, deferred and not yet taken, or being
    /// polled by a defer — plus the opens still in progress. What is
    /// unfinished, and on a dropped wait also the failures, goes back to
    /// the store.
    #[cfg(feature = "runtime")]
    pub(super) async fn join_unjoined(&self, timeout: std::time::Duration) -> (usize, u64) {
        let mut joining = Joining {
            inner: self,
            joins: Vec::new(),
            failures: 0,
            opening: 0,
        };
        let waiting = std::future::poll_fn(|cx| self.poll_joining(&mut joining, cx));
        let finished = tokio::time::timeout(timeout, waiting).await.is_ok();
        // A wait that finished saw nothing left; only a timeout counts what
        // is still outstanding (a concurrent close may count itself after).
        let remaining = if finished {
            0
        } else {
            let unjoined = self.lock_unjoined();
            // `held` includes this call's own joins.
            unjoined.held + unjoined.joins.len() + unjoined.polling + joining.opening
        };
        // Reported here, so not handed back.
        (remaining, std::mem::take(&mut joining.failures))
    }

    #[cfg(feature = "runtime")]
    fn poll_joining(&self, joining: &mut Joining<'_, P>, cx: &mut Context<'_>) -> Poll<()> {
        use super::table::Slot;
        // Register before looking, so an end that races the look wakes us.
        {
            let mut unjoined = self.lock_unjoined();
            if !unjoined.wakers.iter().any(|w| w.will_wake(cx.waker())) {
                unjoined.wakers.push(cx.waker().clone());
            }
        }
        // The table before the deferred joins: an open defers its join
        // before it frees its slot (see `unreserve`), so an open seen gone
        // here has already deferred what it produced.
        joining.opening = self
            .lock()
            .slots
            .values()
            .filter(|slot| matches!(slot, Slot::Reserved | Slot::Opening(_)))
            .count();
        {
            let mut unjoined = self.lock_unjoined();
            unjoined.held += unjoined.joins.len();
            joining.joins.append(&mut unjoined.joins);
            joining.failures += std::mem::take(&mut unjoined.failures);
            // The list is empty now; prune by what is kept from here on.
            unjoined.prune_at = MIN_PRUNE_AT;
        }
        let before = joining.joins.len();
        joining.joins.retain_mut(|join| {
            match catch_unwind(AssertUnwindSafe(|| join.as_mut().poll(cx))) {
                Ok(Poll::Pending) => true,
                Ok(Poll::Ready(Ok(()))) => false,
                Ok(Poll::Ready(Err(_))) | Err(_) => {
                    joining.failures += 1;
                    false
                }
            }
        });
        let mut unjoined = self.lock_unjoined();
        let finished = before - joining.joins.len();
        unjoined.held -= finished;
        if finished > 0 {
            // A concurrent `join` may be waiting only on what finished here.
            unjoined.wake();
        }
        // Done when nothing is left anywhere: not here, not deferred since,
        // not being polled by a defer, and not held by a concurrent `join`.
        if unjoined.held == 0
            && unjoined.joins.is_empty()
            && unjoined.polling == 0
            && joining.opening == 0
        {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

/// The joins (and failures) one `HandleStore::join` has taken from the
/// store. Whatever it still holds when dropped — on a timeout, or when the
/// wait itself is dropped — goes back to the store for a later `join`.
#[cfg(feature = "runtime")]
struct Joining<'a, P: HandleProtocol> {
    inner: &'a Inner<P>,
    joins: Vec<DetachedFuture<()>>,
    failures: u64,
    /// Opens in progress at the last look.
    opening: usize,
}

#[cfg(feature = "runtime")]
impl<P: HandleProtocol> Drop for Joining<'_, P> {
    fn drop(&mut self) {
        let mut unjoined = self.inner.lock_unjoined();
        unjoined.failures += std::mem::take(&mut self.failures);
        unjoined.held -= self.joins.len();
        unjoined.joins.append(&mut self.joins);
        let kept = unjoined.joins.len();
        unjoined.prune_at = (kept * 2).max(MIN_PRUNE_AT);
        // Another `join` may be waiting on what this one held.
        unjoined.wake();
    }
}

/// Hands an unsupervised release's join to the store if the release future
/// is dropped before the join finishes.
pub(super) struct DeferOnDrop<P: HandleProtocol> {
    pub(super) inner: Weak<Inner<P>>,
    pub(super) join: Option<DetachedFuture<()>>,
}

impl<P: HandleProtocol> Drop for DeferOnDrop<P> {
    fn drop(&mut self) {
        if let (Some(join), Some(inner)) = (self.join.take(), self.inner.upgrade()) {
            inner.defer_joins(vec![join]);
        }
    }
}
