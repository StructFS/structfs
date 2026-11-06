//! The handle table: slots, sweeping, release, and the joins nobody else
//! awaits.

use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once, Weak};
use std::task::{Context, Poll, Waker};

use structfs_core_store::{DetachedFuture, Error, Value};

#[cfg(feature = "runtime")]
use crate::Registration;

use super::config::{is_expired, now, random_id, Deadline, HandleConfig};
use super::principal::Principal;
use super::protocol::HandleProtocol;
use crate::handles::faults::Faults;
use crate::handles::gate::CancelToken;

/// Runs a protocol's `close` exactly once and remembers whether it panicked.
pub(super) struct CloseOnce {
    once: Once,
    panicked: AtomicBool,
}

impl CloseOnce {
    pub(super) fn new() -> Self {
        Self {
            once: Once::new(),
            panicked: AtomicBool::new(false),
        }
    }

    pub(super) fn run(&self, close: impl FnOnce()) {
        self.once.call_once(|| {
            if catch_unwind(AssertUnwindSafe(close)).is_err() {
                self.panicked.store(true, Ordering::SeqCst);
            }
        });
    }

    pub(super) fn panicked(&self) -> bool {
        self.panicked.load(Ordering::SeqCst)
    }

    fn has_run(&self) -> bool {
        self.once.is_completed()
    }
}

pub(super) struct Live<H> {
    pub(super) principal: Principal,
    pub(super) handle: Arc<H>,
    pub(super) cancel: CancelToken,
    pub(super) close: Arc<CloseOnce>,
    pub(super) expires: Option<Deadline>,
    #[cfg(feature = "runtime")]
    pub(super) registration: Option<Arc<Registration>>,
}

impl<H> Live<H> {
    pub(super) fn is_live(&self, now: Option<Deadline>) -> bool {
        !self.cancel.is_cancelled() && !is_expired(self.expires, now)
    }

    fn is_supervised(&self) -> bool {
        #[cfg(feature = "runtime")]
        {
            self.registration.is_some()
        }
        #[cfg(not(feature = "runtime"))]
        {
            false
        }
    }

    /// Whether a released entry's cleanup has finished, so it can be reaped.
    fn cleanup_complete(&self) -> bool {
        #[cfg(feature = "runtime")]
        {
            self.registration.as_ref().is_none_or(|r| r.is_complete())
        }
        #[cfg(not(feature = "runtime"))]
        {
            true
        }
    }
}

pub(super) enum Slot<H> {
    /// An id held for an open in progress, not yet admitted: invisible and
    /// not charged to any budget.
    Reserved,
    /// An admitted open in progress: invisible, charged to its scope.
    Opening(Principal),
    Live(Live<H>),
}

pub(super) struct Table<H> {
    pub(super) slots: BTreeMap<u64, Slot<H>>,
    pub(super) faults: Faults,
    pub(super) closed: bool,
}

impl<H> Table<H> {
    pub(super) fn new(closed: bool) -> Self {
        Self {
            slots: BTreeMap::new(),
            faults: Faults::default(),
            closed,
        }
    }
}

/// Joins of unsupervised handles the store closed but nobody awaited: the
/// store's own closes (`close`, ageing, external cancellation, a store
/// closed mid-open) and releases whose future was dropped before its join
/// finished. [`HandleStore::join`](super::HandleStore) awaits them.
#[derive(Default)]
struct Unjoined {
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

pub(super) struct Inner<P: HandleProtocol> {
    pub(super) protocol: Arc<P>,
    pub(super) config: HandleConfig,
    pub(super) next_id: AtomicU64,
    pub(super) table: Mutex<Table<P::Handle>>,
    unjoined: Mutex<Unjoined>,
}

/// Something that turned out to be at a handle path.
pub(super) enum Visible<H> {
    Handle(Arc<H>),
    Fault(Value),
}

/// A released handle and what its release future waits on.
pub(super) struct Released<H> {
    handle: Arc<H>,
    close: Arc<CloseOnce>,
    #[cfg(feature = "runtime")]
    registration: Option<Arc<Registration>>,
}

impl<H> Released<H> {
    fn of(live: &Live<H>) -> Self {
        Self {
            handle: live.handle.clone(),
            close: live.close.clone(),
            #[cfg(feature = "runtime")]
            registration: live.registration.clone(),
        }
    }

    fn is_supervised(&self) -> bool {
        #[cfg(feature = "runtime")]
        {
            self.registration.is_some()
        }
        #[cfg(not(feature = "runtime"))]
        {
            false
        }
    }
}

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

impl<P: HandleProtocol> Inner<P> {
    pub(super) fn new(protocol: P, config: HandleConfig) -> Self {
        Self {
            protocol: Arc::new(protocol),
            config,
            next_id: AtomicU64::new(0),
            table: Mutex::new(Table::new(false)),
            unjoined: Mutex::new(Unjoined::default()),
        }
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, Table<P::Handle>> {
        self.table.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_unjoined(&self) -> MutexGuard<'_, Unjoined> {
        self.unjoined.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Pick an unused id and hold it for an open in progress.
    pub(super) fn reserve(&self) -> Result<u64, Error> {
        let mut table = self.lock();
        if table.closed {
            return Err(Error::cancelled("handle store closed"));
        }
        loop {
            let id = if self.config.random_ids {
                random_id()?
            } else {
                self.next_id.fetch_add(1, Ordering::SeqCst)
            };
            if !table.slots.contains_key(&id) && !table.faults.contains(id) {
                table.slots.insert(id, Slot::Reserved);
                return Ok(id);
            }
        }
    }

    /// Drop an id's in-progress slot, if it is still one.
    ///
    /// An open in progress keeps `HandleStore::join` waiting, so its end
    /// wakes the waiters. Call this only after deferring any join the open
    /// produced: `join` checks the table before the deferred joins.
    pub(super) fn unreserve(&self, id: u64) {
        {
            let mut table = self.lock();
            if matches!(
                table.slots.get(&id),
                Some(Slot::Reserved | Slot::Opening(_))
            ) {
                table.slots.remove(&id);
            }
        }
        self.wake_joiners();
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

    /// The handle or fault `id`, if `principal` may see it.
    pub(super) fn visible(&self, principal: &Principal, id: u64) -> Option<Visible<P::Handle>> {
        let now = now();
        let aged_out = {
            let mut table = self.lock();
            table.faults.expire(now);
            if let Some(fault) = table.faults.get(id, principal) {
                return Some(Visible::Fault(fault.clone()));
            }
            match table.slots.get(&id) {
                Some(Slot::Live(live)) if &live.principal == principal && live.is_live(now) => {
                    return Some(Visible::Handle(live.handle.clone()));
                }
                Some(Slot::Live(live)) => {
                    !live.cancel.is_cancelled() && is_expired(live.expires, now)
                }
                _ => false,
            }
        };
        // Touching a handle that aged out closes it now, rather than at the
        // next open or release.
        if aged_out {
            self.sweep();
        }
        None
    }

    /// The ids of `principal`'s live handles, ascending.
    pub(super) fn live_ids(&self, principal: &Principal) -> Vec<u64> {
        let now = now();
        self.lock()
            .slots
            .iter()
            .filter(|(_, slot)| {
                matches!(slot, Slot::Live(live) if &live.principal == principal && live.is_live(now))
            })
            .map(|(id, _)| *id)
            .collect()
    }

    // ── Closing ─────────────────────────────────────────────────────────

    /// Run the protocol's `close` for a released handle (once).
    fn close(&self, released: &Released<P::Handle>) {
        released
            .close
            .run(|| self.protocol.close(released.handle.clone()));
    }

    /// The protocol's `join` for an unsupervised handle, failing if its
    /// `close` panicked.
    ///
    /// Building the future is protocol code too: a panic there becomes a
    /// failed join (reported in `JoinReport::failures`) instead of unwinding
    /// through a close, release, sweep or discard.
    fn join_future(&self, released: Released<P::Handle>) -> DetachedFuture<()> {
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

    /// Close a handle the store released by itself. An unsupervised handle's
    /// join is returned for [`Inner::defer_joins`]; a supervised handle's
    /// registration hands its join to the owner.
    fn close_released(&self, released: Released<P::Handle>) -> Option<DetachedFuture<()>> {
        self.close(&released);
        #[cfg(feature = "runtime")]
        if let Some(registration) = &released.registration {
            registration.close();
            return None;
        }
        Some(self.join_future(released))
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

    // ── Sweeping ────────────────────────────────────────────────────────

    /// Close and reclaim handles that were cancelled from outside (an owner
    /// close, a protocol cancelling its own token) or aged out, and expire
    /// faults.
    ///
    /// Every open and every release sweeps, which bounds the table by the
    /// live handles plus those whose supervised cleanup is still running (or
    /// failed and awaits acknowledgement). `close` is protocol code and may
    /// take the protocol's own locks, so it never runs under the table lock.
    pub(super) fn sweep(&self) {
        let candidates = self.sweep_candidates();
        if candidates.is_empty() {
            return;
        }
        let mut ids = Vec::with_capacity(candidates.len());
        let mut joins = Vec::new();
        for (id, released) in candidates {
            // A supervised entry stays in the table (inaccessible) until its
            // owner finishes the cleanup, so later sweeps offer it again;
            // `close` runs once and the registration close is idempotent. An
            // unsupervised entry is reaped below, so its join is deferred
            // only on its first offer (a racing sweep may defer it twice,
            // which `join`'s repeatability allows).
            let first = !released.close.has_run();
            if first || released.is_supervised() {
                joins.extend(self.close_released(released));
            }
            ids.push(id);
        }
        self.defer_joins(joins);
        self.reap(ids);
    }

    /// Live entries that are no longer live, cancelled under the table lock.
    fn sweep_candidates(&self) -> Vec<(u64, Released<P::Handle>)> {
        let now = now();
        let mut table = self.lock();
        table.faults.expire(now);
        table
            .slots
            .iter()
            .filter_map(|(id, slot)| match slot {
                Slot::Live(live) if !live.is_live(now) => {
                    live.cancel.cancel();
                    Some((*id, Released::of(live)))
                }
                _ => None,
            })
            .collect()
    }

    /// Remove released entries whose cleanup has completed.
    fn reap(&self, ids: Vec<u64>) {
        let mut reaped = Vec::new();
        {
            let mut table = self.lock();
            for id in ids {
                // Re-check under the lock: another thread may have raced a
                // release between the two critical sections.
                if matches!(table.slots.get(&id), Some(Slot::Live(live)) if live.cancel.is_cancelled() && live.cleanup_complete())
                {
                    reaped.extend(table.slots.remove(&id));
                }
            }
        }
        // A reaped entry may hold the last `Arc` of its handle (and its
        // registration); drop them outside the table lock, so `Drop` impls
        // of protocol state never run while it is held.
        drop(reaped);
    }

    // ── Releasing ───────────────────────────────────────────────────────

    /// Release `principal`'s handle or fault `id`: cancel it, run `close`,
    /// and return a future for its cleanup. Unknown, still-opening and
    /// foreign ids are a silent no-op.
    pub(super) fn release(self: &Arc<Self>, principal: &Principal, id: u64) -> DetachedFuture<()> {
        // Reclaim anything released or aged out before taking this on.
        self.sweep();
        let Some(released) = self.take_for_release(principal, id) else {
            return Box::pin(async { Ok(()) });
        };
        self.close(&released);
        #[cfg(feature = "runtime")]
        if let Some(registration) = released.registration {
            return self.await_supervised(registration);
        }
        // Unsupervised cleanup belongs to this release; if its future is
        // dropped before the join finishes, the store keeps the join.
        let mut pending = DeferOnDrop {
            inner: Arc::downgrade(self),
            join: Some(self.join_future(released)),
        };
        Box::pin(async move {
            let result = match pending.join.as_mut() {
                Some(join) => join.await,
                None => Ok(()),
            };
            // Finished: nothing for `DeferOnDrop` to hand over.
            pending.join.take();
            result
        })
    }

    /// Cancel `principal`'s entry `id` for release, or release its fault.
    /// `None` when there is nothing (more) to clean up.
    fn take_for_release(&self, principal: &Principal, id: u64) -> Option<Released<P::Handle>> {
        let mut table = self.lock();
        if table.faults.release(id, principal) {
            return None;
        }
        let Some(Slot::Live(live)) = table.slots.get(&id) else {
            return None;
        };
        if &live.principal != principal {
            return None;
        }
        live.cancel.cancel();
        let released = Released::of(live);
        // Unsupervised cleanup belongs to this release: the entry goes now.
        // A supervised entry stays (inaccessible) until its owner reports the
        // cleanup finished, so repeated and concurrent releases wait for the
        // same cleanup.
        if !live.is_supervised() {
            table.slots.remove(&id);
        }
        Some(released)
    }

    /// Wait (up to `cleanup_timeout`) for a supervised handle's owner to
    /// finish its cleanup.
    #[cfg(feature = "runtime")]
    fn await_supervised(self: &Arc<Self>, registration: Arc<Registration>) -> DetachedFuture<()> {
        registration.close();
        let timeout = self.config.cleanup_timeout;
        let inner = Arc::downgrade(self);
        Box::pin(async move {
            let report = registration.join(timeout).await;
            match report.remaining.iter().find(|r| r.id == registration.id()) {
                Some(r) if r.failed => Err(Error::store(
                    "handle",
                    "close",
                    "handle cleanup failed; inspect the owner's report",
                )),
                Some(_) => Err(Error::deadline_exceeded(
                    "handle cleanup remains supervised",
                )),
                None => {
                    if let Some(inner) = inner.upgrade() {
                        inner.sweep();
                    }
                    Ok(())
                }
            }
        })
    }

    // ── Draining ────────────────────────────────────────────────────────

    /// Cancel and forget every handle and fault, returning the live handles
    /// for [`Inner::finish_drain`].
    pub(super) fn drain(table: &mut Table<P::Handle>) -> Vec<Released<P::Handle>> {
        table.faults.clear();
        let ids: Vec<u64> = table
            .slots
            .iter()
            .filter(|(_, slot)| matches!(slot, Slot::Live(_)))
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter()
            .filter_map(|id| match table.slots.remove(&id) {
                Some(Slot::Live(live)) => {
                    live.cancel.cancel();
                    Some(Released::of(&live))
                }
                _ => None,
            })
            .collect()
    }

    /// Close the store: refuse further opens and release every handle and
    /// fault, keeping unsupervised joins for `HandleStore::join`.
    ///
    /// The drained handles leave the table before their joins are deferred,
    /// so the close counts itself in `polling` across that gap: a concurrent
    /// `join` neither finishes nor reports quiescent before they arrive.
    pub(super) fn close_all(&self) {
        /// Ends the close's count in `polling` however the close ends,
        /// including a panic in protocol code.
        struct Closing<'a, P: HandleProtocol>(&'a Inner<P>);
        impl<P: HandleProtocol> Drop for Closing<'_, P> {
            fn drop(&mut self) {
                let mut unjoined = self.0.lock_unjoined();
                unjoined.polling -= 1;
                unjoined.wake();
            }
        }
        self.lock_unjoined().polling += 1;
        let _closing = Closing(self);
        let drained = {
            let mut table = self.lock();
            table.closed = true;
            Self::drain(&mut table)
        };
        self.finish_drain(drained);
    }

    /// Close every drained handle, keeping unsupervised joins for
    /// `HandleStore::join`.
    pub(super) fn finish_drain(&self, drained: Vec<Released<P::Handle>>) {
        let joins = drained
            .into_iter()
            .filter_map(|released| self.close_released(released))
            .collect();
        self.defer_joins(joins);
    }

    /// Close a handle the store could not insert because it closed during
    /// the open.
    pub(super) fn discard(&self, live: Live<P::Handle>) {
        live.cancel.cancel();
        let joins = self.close_released(Released::of(&live));
        self.defer_joins(joins.into_iter().collect());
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
struct DeferOnDrop<P: HandleProtocol> {
    inner: Weak<Inner<P>>,
    join: Option<DetachedFuture<()>>,
}

impl<P: HandleProtocol> Drop for DeferOnDrop<P> {
    fn drop(&mut self) {
        if let (Some(join), Some(inner)) = (self.join.take(), self.inner.upgrade()) {
            inner.defer_joins(vec![join]);
        }
    }
}

impl<P: HandleProtocol> Drop for Inner<P> {
    /// Dropping the last clone of a handle store releases every live
    /// handle: parked reads cancel and the protocol's `close` runs. A
    /// handle must never outlive its store — the RAII rule that keeps
    /// abandoned owners (a dropped response future, a dead spawner block)
    /// from leaking their handles forever. Supervised cleanup stays with the
    /// owner, which joins it; unsupervised joins are dropped with the store
    /// (call `HandleStore::join` first to await them).
    fn drop(&mut self) {
        let mut table = std::mem::replace(
            self.table.get_mut().unwrap_or_else(|e| e.into_inner()),
            Table::new(true),
        );
        for released in Self::drain(&mut table) {
            self.close(&released);
            #[cfg(feature = "runtime")]
            if let Some(registration) = &released.registration {
                registration.close();
            }
        }
    }
}
