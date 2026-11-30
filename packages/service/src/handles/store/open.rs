//! Opening a handle: reserve an id, run the protocol's open, admit it (budget
//! slot and owner registration), and install the result — or undo all of it.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::task::{Context, Poll};

use structfs_core_store::{DetachedFuture, Error, Path, Value};

#[cfg(feature = "runtime")]
use crate::{OwnerHandle, Registration, ResourceKind};

use super::config::Deadline;
use super::handle_path;
use super::principal::{check_budget, Caller, Principal};
use super::protocol::{Admit, HandleCx, HandleProtocol, Opened};
use super::table::{CloseOnce, Inner, Live, Slot};
use crate::handles::gate::CancelToken;

/// What an owner's cleanup receives from the open it supervises.
#[cfg(feature = "runtime")]
enum Delivery<H> {
    /// The open produced this handle; close and join it when released.
    Opened(Arc<H>, Arc<CloseOnce>),
    /// The caller abandoned the open after admission. The owner drives the
    /// rest of it to completion, then closes and joins whatever it opened, so
    /// work the protocol already started is never orphaned.
    Abandoned(DetachedFuture<Opened<H>>),
}

struct PendingState<H> {
    admitted: bool,
    #[cfg(feature = "runtime")]
    registration: Option<Registration>,
    #[cfg(feature = "runtime")]
    deliver: Option<tokio::sync::oneshot::Sender<Delivery<H>>>,
    #[cfg(not(feature = "runtime"))]
    _handle: std::marker::PhantomData<fn() -> H>,
}

impl<H> PendingState<H> {
    fn new() -> Self {
        Self {
            admitted: false,
            #[cfg(feature = "runtime")]
            registration: None,
            #[cfg(feature = "runtime")]
            deliver: None,
            #[cfg(not(feature = "runtime"))]
            _handle: std::marker::PhantomData,
        }
    }
}

/// One open in progress: the admission hook handed to the protocol, and the
/// state the store needs to finish (or undo) the open.
struct Pending<P: HandleProtocol> {
    inner: Weak<Inner<P>>,
    id: u64,
    principal: Principal,
    /// When the handle ages out, fixed when the open began.
    expires: Option<Deadline>,
    #[cfg(feature = "runtime")]
    cancel: CancelToken,
    #[cfg(feature = "runtime")]
    owner: Option<OwnerHandle>,
    state: Mutex<PendingState<P::Handle>>,
    /// The protocol's open future, while it is still running. Held here (not
    /// on the mint future's stack) so an abandoned mint can hand the rest of
    /// the open to the owner. It holds this `Pending` through its
    /// `HandleCx`, so it must be taken out once it finishes or is handed off.
    open: Mutex<Option<DetachedFuture<Opened<P::Handle>>>>,
}

impl<P: HandleProtocol> Pending<P> {
    fn lock(&self) -> MutexGuard<'_, PendingState<P::Handle>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn open_slot(&self) -> MutexGuard<'_, Option<DetachedFuture<Opened<P::Handle>>>> {
        self.open.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Poll the protocol's open future held in `open`.
    fn poll_open(&self, cx: &mut Context<'_>) -> Poll<Result<Opened<P::Handle>, Error>> {
        let mut slot = self.open_slot();
        let Some(open) = slot.as_mut() else {
            return Poll::Ready(Err(Error::cancelled("handle open abandoned")));
        };
        let polled = match catch_unwind(AssertUnwindSafe(|| open.as_mut().poll(cx))) {
            Ok(polled) => polled,
            Err(panic) => {
                // A future that panicked must never be polled again, so the
                // unwinding mint's undo must not hand it to the owner.
                *slot = None;
                drop(slot);
                std::panic::resume_unwind(panic);
            }
        };
        if polled.is_ready() {
            *slot = None;
        }
        polled
    }

    fn is_admitted(&self) -> bool {
        self.lock().admitted
    }

    /// Hand the opened handle to its supervisor (if any) and return the
    /// registration the table entry keeps.
    #[cfg(feature = "runtime")]
    fn deliver(&self, handle: &Arc<P::Handle>, close: &Arc<CloseOnce>) -> Option<Registration> {
        let mut state = self.lock();
        if let Some(deliver) = state.deliver.take() {
            let _ = deliver.send(Delivery::Opened(handle.clone(), close.clone()));
        }
        state.registration.take()
    }

    /// Tell the supervisor (if any) that the open produced nothing to clean
    /// up: dropping the sender and the registration ends its cleanup.
    fn forget_supervision(&self) {
        #[cfg(feature = "runtime")]
        {
            let mut state = self.lock();
            drop(state.deliver.take());
            drop(state.registration.take());
        }
    }

    /// Undo an open that did not produce a live handle and free its id.
    ///
    /// If the open was admitted under an owner and is still running (the
    /// caller dropped the mint future mid-open), the rest of it goes to the
    /// owner's cleanup, which finishes it and closes and joins its handle.
    /// Otherwise the supervisor sees no delivery and has nothing to do.
    fn undo(&self) {
        let rest = self.open_slot().take();
        #[cfg(feature = "runtime")]
        {
            let (deliver, registration) = {
                let mut state = self.lock();
                (state.deliver.take(), state.registration.take())
            };
            if let (Some(deliver), Some(rest)) = (deliver, rest) {
                let _ = deliver.send(Delivery::Abandoned(rest));
            }
            // Dropping the registration closes it, which starts the cleanup.
            drop(registration);
        }
        #[cfg(not(feature = "runtime"))]
        drop(rest);
        if let Some(inner) = self.inner.upgrade() {
            inner.unreserve(self.id);
        }
    }

    /// Admission, step one: charge the reserved id to the principal's scope.
    fn claim_slot(&self, inner: &Inner<P>) -> Result<(), Error> {
        let mut table = inner.lock();
        if table.closed {
            return Err(Error::cancelled("handle store closed"));
        }
        check_budget(&inner.config, &table, &self.principal)?;
        match table.slots.get_mut(&self.id) {
            Some(slot @ Slot::Reserved) => *slot = Slot::Opening(self.principal),
            _ => return Err(Error::cancelled("handle store closed")),
        }
        Ok(())
    }

    /// Give a claimed slot back after a later admission step failed.
    #[cfg(feature = "runtime")]
    fn unclaim_slot(&self, inner: &Inner<P>) {
        if let Some(slot @ Slot::Opening(_)) = inner.lock().slots.get_mut(&self.id) {
            *slot = Slot::Reserved;
        }
    }

    /// Admission, step two: register the handle's cleanup with the owner,
    /// charging `bytes`, before anything it cleans up can exist.
    #[cfg(feature = "runtime")]
    fn register(
        &self,
        inner: &Inner<P>,
        owner: &OwnerHandle,
        bytes: usize,
        state: &mut PendingState<P::Handle>,
    ) -> Result<(), Error> {
        let (deliver, delivered) = tokio::sync::oneshot::channel::<Delivery<P::Handle>>();
        let protocol = inner.protocol.clone();
        // The registration shares the handle's cancel token, so the store
        // and the owner always agree whether the handle is gone: an owner
        // close during open leaves an entry that is already invisible.
        let registration = owner.register_with_cancellation(
            ResourceKind::Handle,
            bytes,
            self.cancel.clone(),
            move || supervised_cleanup(protocol, delivered),
        )?;
        state.registration = Some(registration);
        state.deliver = Some(deliver);
        Ok(())
    }
}

impl<P: HandleProtocol> Admit for Pending<P> {
    fn admit(&self, bytes: usize) -> Result<(), Error> {
        let mut state = self.lock();
        if state.admitted {
            return Err(Error::invalid_argument("handle already admitted"));
        }
        let inner = self
            .inner
            .upgrade()
            .ok_or_else(|| Error::cancelled("handle store dropped"))?;
        self.claim_slot(&inner)?;
        #[cfg(feature = "runtime")]
        if let Some(owner) = &self.owner {
            if let Err(error) = self.register(&inner, owner, bytes, &mut state) {
                self.unclaim_slot(&inner);
                return Err(error);
            }
        }
        #[cfg(not(feature = "runtime"))]
        let _ = bytes;
        state.admitted = true;
        Ok(())
    }
}

/// The cleanup an owner runs for one supervised handle: wait for the open to
/// deliver (finishing it if it was abandoned), then close and join what it
/// opened.
#[cfg(feature = "runtime")]
async fn supervised_cleanup<P: HandleProtocol>(
    protocol: Arc<P>,
    delivered: tokio::sync::oneshot::Receiver<Delivery<P::Handle>>,
) -> Result<(), Error> {
    let (handle, close) = match delivered.await {
        Ok(Delivery::Opened(handle, close)) => (handle, close),
        // Finish an abandoned open here, on the owner's runtime, and clean
        // up whatever it opened.
        Ok(Delivery::Abandoned(rest)) => match rest.await {
            Ok(Opened::Handle(handle)) => (Arc::new(handle), Arc::new(CloseOnce::new())),
            // A fault or an error opened nothing.
            _ => return Ok(()),
        },
        // An open that never delivers (error, fault) has nothing to clean up.
        Err(_) => return Ok(()),
    };
    close.run(|| protocol.close(handle.clone()));
    // A shutdown-hook panic must not skip joining accepted work, and must not
    // be swallowed if that join also fails.
    let joined = protocol.join(handle).await;
    match (close.panicked(), joined) {
        (true, Err(error)) => Err(Error::store(
            "handle",
            "close",
            format!("shutdown hook panicked and cleanup failed: {error}"),
        )),
        (true, Ok(())) => Err(Error::store(
            "handle",
            "close",
            "shutdown hook panicked after cleanup joined",
        )),
        (false, joined) => joined,
    }
}

/// Undoes an open unless it completed.
struct OpenGuard<P: HandleProtocol> {
    pending: Arc<Pending<P>>,
    armed: bool,
}

impl<P: HandleProtocol> OpenGuard<P> {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl<P: HandleProtocol> Drop for OpenGuard<P> {
    fn drop(&mut self) {
        if self.armed {
            self.pending.undo();
        }
    }
}

/// Open a handle for `caller`'s `request`, returning its path.
///
/// The steps: reserve an id ([`begin`]), run the protocol's open
/// ([`Pending::poll_open`]), then either record a fault ([`record_fault`])
/// or admit the handle if the protocol did not ([`admit_opened`]) and
/// install it ([`install`]). The [`OpenGuard`] undoes everything if the
/// caller drops the future first.
pub(super) fn open<P: HandleProtocol>(
    inner: Arc<Inner<P>>,
    caller: Caller,
    request: Value,
) -> DetachedFuture<Path> {
    Box::pin(async move {
        let (mut guard, cx) = begin(&inner, caller)?;
        let pending = guard.pending.clone();
        let (id, cancel) = (cx.id, cx.cancel.clone());
        *pending.open_slot() = Some(inner.protocol.open(cx, request));
        let opened = std::future::poll_fn(|cx| pending.poll_open(cx)).await?;
        let handle = match opened {
            Opened::Fault(fault) => return Ok(record_fault(&inner, &mut guard, fault)),
            Opened::Handle(handle) => Arc::new(handle),
        };
        let close = Arc::new(CloseOnce::new());
        admit_opened(&inner, &pending, &handle, &close).await?;
        install(&inner, &mut guard, id, cancel, handle, close)
    })
}

/// Sweep, reserve an id, and build the pending open and the context the
/// protocol gets.
fn begin<P: HandleProtocol>(
    inner: &Arc<Inner<P>>,
    caller: Caller,
) -> Result<(OpenGuard<P>, HandleCx), Error> {
    // Reclaim anything released or aged out before taking this on.
    inner.sweep();
    let id = inner.reserve()?;
    let cancel = CancelToken::new();
    let expires = inner.config.expiry();
    #[cfg(feature = "runtime")]
    let owner = caller.owner().or(inner.config.owner.as_ref()).cloned();
    let pending = Arc::new(Pending {
        inner: Arc::downgrade(inner),
        id,
        principal: caller.principal,
        expires,
        #[cfg(feature = "runtime")]
        cancel: cancel.clone(),
        #[cfg(feature = "runtime")]
        owner,
        state: Mutex::new(PendingState::new()),
        open: Mutex::new(None),
    });
    let cx = HandleCx {
        id,
        cancel,
        caller,
        admission: Some(pending.clone()),
        #[cfg(feature = "runtime")]
        expires,
    };
    let guard = OpenGuard {
        pending,
        armed: true,
    };
    Ok((guard, cx))
}

/// Record a fault under the open's id, atomically with freeing its slot, so
/// no concurrent open can take the id.
fn record_fault<P: HandleProtocol>(
    inner: &Inner<P>,
    guard: &mut OpenGuard<P>,
    fault: Value,
) -> Path {
    guard.disarm();
    let pending = &guard.pending;
    pending.forget_supervision();
    {
        let mut table = inner.lock();
        table.slots.remove(&pending.id);
        if !table.closed {
            // Stamp the fault's age under the table lock, at insertion, so
            // the table's insertion order is also its expiry order.
            let expires = inner.config.expiry();
            table.faults.insert(
                pending.id,
                pending.principal,
                fault,
                expires,
                inner.config.faults,
                inner.config.max_faults,
            );
        }
    }
    // The open is over: a `HandleStore::join` may be waiting on it.
    inner.wake_joiners();
    handle_path(pending.id)
}

/// Admit an opened handle the protocol did not admit itself. If that is
/// refused, shut the handle down and wait for it, as a release would.
async fn admit_opened<P: HandleProtocol>(
    inner: &Inner<P>,
    pending: &Pending<P>,
    handle: &Arc<P::Handle>,
    close: &CloseOnce,
) -> Result<(), Error> {
    if pending.is_admitted() {
        return Ok(());
    }
    let Err(error) = pending.admit(0) else {
        return Ok(());
    };
    close.run(|| inner.protocol.close(handle.clone()));
    let joined = inner.protocol.join(handle.clone()).await;
    Err(match (close.panicked(), joined) {
        (false, Ok(())) => error,
        (true, Ok(())) => {
            Error::store("handle", "open", format!("{error}; shutdown hook panicked"))
        }
        (panicked, Err(cleanup)) => Error::store(
            "handle",
            "open",
            format!(
                "{error}; {}cleanup failed: {cleanup}",
                if panicked {
                    "shutdown hook panicked and "
                } else {
                    ""
                }
            ),
        ),
    })
}

/// Hand the admitted handle to its supervisor and make it live — unless the
/// store closed meanwhile, in which case close it instead.
fn install<P: HandleProtocol>(
    inner: &Inner<P>,
    guard: &mut OpenGuard<P>,
    id: u64,
    cancel: CancelToken,
    handle: Arc<P::Handle>,
    close: Arc<CloseOnce>,
) -> Result<Path, Error> {
    let pending = &guard.pending;
    #[cfg(feature = "runtime")]
    let registration = pending.deliver(&handle, &close).map(Arc::new);
    let live = Live {
        principal: pending.principal,
        handle,
        cancel,
        close,
        expires: pending.expires,
        #[cfg(feature = "runtime")]
        registration,
    };
    let refused = {
        let mut table = inner.lock();
        if table.closed {
            Some(live)
        } else {
            table.slots.insert(id, Slot::Live(live));
            None
        }
    };
    guard.disarm();
    if let Some(live) = refused {
        // Close it and defer its join first, and only then free the slot, so
        // a `HandleStore::join` waiting on this open sees the deferred join.
        inner.discard(live);
        inner.unreserve(id);
        return Err(Error::cancelled("handle store closed"));
    }
    Ok(handle_path(id))
}
