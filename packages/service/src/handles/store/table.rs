//! The handle table: slots, sweeping, release and draining. The joins
//! nobody else awaits are kept in [`joins`](super::joins).

use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once};

use structfs_core_store::{DetachedFuture, Error, Value};

#[cfg(feature = "runtime")]
use crate::Registration;

use super::config::{is_expired, now, random_id, Deadline, HandleConfig};
use super::joins::{DeferOnDrop, Unjoined};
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

pub(super) struct Inner<P: HandleProtocol> {
    pub(super) protocol: Arc<P>,
    pub(super) config: HandleConfig,
    pub(super) next_id: AtomicU64,
    pub(super) table: Mutex<Table<P::Handle>>,
    pub(super) unjoined: Mutex<Unjoined>,
}

/// Something that turned out to be at a handle path.
pub(super) enum Visible<H> {
    Handle(Arc<H>),
    Fault(Value),
}

/// A released handle and what its release future waits on.
pub(super) struct Released<H> {
    pub(super) handle: Arc<H>,
    pub(super) close: Arc<CloseOnce>,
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
        let _closing = self.begin_closing();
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
