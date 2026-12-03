//! The store-specific half of a handle store: [`HandleProtocol`], and what a
//! protocol is handed when a handle opens.

use std::sync::Arc;

use structfs_core_store::{DetachedFuture, Error, Path, Record, Value};

use super::principal::Caller;
use crate::handles::gate::CancelToken;

/// Admission hook behind [`HandleCx::admit`].
pub(super) trait Admit: Send + Sync {
    fn admit(&self, bytes: usize) -> Result<(), Error>;
}

/// Context handed to a protocol when a handle is opened.
///
/// `#[non_exhaustive]`: build one with [`HandleCx::new`] (for wrappers and
/// tests); later releases can hand protocols more context.
#[non_exhaustive]
pub struct HandleCx {
    /// The minted handle id.
    pub id: u64,
    /// Cancelled when the handle is released, ages out, or its owner closes.
    ///
    /// Protocol *reads* that park should park cancellably on this token.
    /// Protocol *writes* must not: release is a request to tear the handle
    /// down, and a teardown write (a final "done" marker, an
    /// acknowledgement, a flush) still has to land after the token fires.
    /// Cancellation therefore fails parked reads and leaves writes open.
    pub cancel: CancelToken,
    /// Who is opening the handle, through which grant, and (with `runtime`)
    /// in which call.
    pub caller: Caller,
    pub(super) admission: Option<Arc<dyn Admit>>,
    #[cfg(feature = "runtime")]
    pub(super) expires: Option<tokio::time::Instant>,
}

impl HandleCx {
    /// A context for handle `id` whose parked reads fail when `cancel` fires,
    /// opened by an anonymous caller. [`HandleCx::admit`] on such a context
    /// admits unconditionally.
    pub fn new(id: u64, cancel: CancelToken) -> Self {
        Self {
            id,
            cancel,
            caller: Caller::default(),
            admission: None,
            #[cfg(feature = "runtime")]
            expires: None,
        }
    }

    /// Admit the handle being opened: take its scope's budget slot and, when
    /// an owner applies, register its cleanup with that owner, charging
    /// `bytes` of retained payload.
    ///
    /// Call this at the protocol's commit point — after validation, before
    /// any effect that must not happen for a refused handle. A protocol that
    /// never calls it is admitted with zero bytes when `open` returns a
    /// handle. Calling it before doing the work that `close`/`join` clean up
    /// makes that cleanup owner-retained even if the open is abandoned.
    /// Admitting twice is `InvalidArgument`.
    ///
    /// Once admitted under an owner, an open whose caller goes away keeps
    /// running: the owner finishes it and then closes and joins its handle.
    /// Such abandoned opens no longer hold a slot in the store's handle
    /// budget; they are bounded by the owner's `OwnerLimits` (each holds one
    /// of its `resources` and charges `bytes` to its `retained_bytes`) until
    /// the owner's cleanup completes.
    pub fn admit(&self, bytes: usize) -> Result<(), Error> {
        match &self.admission {
            Some(admission) => admission.admit(bytes),
            None => Ok(()),
        }
    }

    /// When the handle will age out, if the store ages handles, as a
    /// `std::time::Instant` (the store keeps time on Tokio's clock, which
    /// differs from it only while a test has paused that clock).
    #[cfg(feature = "runtime")]
    pub fn expires(&self) -> Option<std::time::Instant> {
        self.expires.map(tokio::time::Instant::into_std)
    }
}

/// What opening a handle produced.
#[non_exhaustive]
pub enum Opened<H> {
    /// A live handle.
    Handle(H),
    /// A typed refusal, returned as a value rather than an error: the store
    /// records it under the minted id, where its principal can read it
    /// (repeatably, navigating into it like any value) until releasing it or
    /// it ages out. Faults never occupy a handle slot or an owner
    /// registration.
    Fault(Value),
}

/// The store-specific half of a handle store.
///
/// Implementations define per-handle state and the meaning of sub-paths
/// under `outstanding/{id}`. All routing and lifecycle is handled by
/// [`HandleStore`](super::HandleStore).
///
/// A read of `outstanding/{id}` itself must answer `Some` for a live handle:
/// the store's listing links to it, and listed links never dangle.
pub trait HandleProtocol: Send + Sync + 'static {
    /// Per-handle state. Stored behind an `Arc` so detached futures can
    /// hold it without borrowing the store.
    type Handle: Send + Sync + 'static;

    /// Open a handle for a request written to the store root.
    ///
    /// The store calls this when the mint future is first polled. Do the work
    /// inside the returned future, not in this method's body, so that an
    /// open is only as eager as its caller.
    ///
    /// If the caller drops the mint future before `open` completes, the
    /// store undoes the open. Before [`HandleCx::admit`] that simply drops
    /// the future, so do nothing there that needs cleanup. After admission
    /// under an owner, the owner drives the rest of the future to completion
    /// and then closes and joins the handle it produced; without an owner the
    /// future is dropped. Keep `cx.cancel` if parked reads need to fail on
    /// release.
    fn open(&self, cx: HandleCx, request: Value) -> DetachedFuture<Opened<Self::Handle>>;

    /// Serve a read below the handle. `sub` is relative to the handle
    /// (empty for a read of `outstanding/{id}` itself).
    fn read(&self, handle: Arc<Self::Handle>, sub: Path) -> DetachedFuture<Option<Record>>;

    /// Serve a write below the handle. The returned path is relative to
    /// the handle; [`HandleStore`](super::HandleStore) prefixes
    /// `outstanding/{id}` so callers always see paths in their own namespace.
    fn write(&self, handle: Arc<Self::Handle>, sub: Path, data: Record) -> DetachedFuture<Path>;

    /// Request shutdown of the handle's work. Called exactly once, after
    /// cancellation, when the handle is released, ages out, its owner closes
    /// or the store is closed or dropped. Must not block; a panic here is
    /// caught and reported as a cleanup failure.
    fn close(&self, handle: Arc<Self::Handle>) {
        let _ = handle;
    }

    /// Wait for the work `close` asked to stop. Must be repeatable and safe to
    /// abandon. For a supervised handle the owner awaits it (so it completes
    /// even if every release future is dropped); otherwise the release future
    /// awaits it, or `HandleStore::join` (with `runtime`) does for handles
    /// the store closed itself. Such a deferred join is polled once, with a
    /// no-op waker, on the thread that closed the handle (with `runtime`,
    /// only inside a Tokio runtime; otherwise it waits for
    /// `HandleStore::join`); without `runtime` it must therefore not rely on
    /// Tokio timers. The default is for protocols whose
    /// `close` finishes cleanup synchronously.
    fn join(&self, handle: Arc<Self::Handle>) -> DetachedFuture<()> {
        let _ = handle;
        Box::pin(async { Ok(()) })
    }

    /// The `type` of the `Reference` each live handle is listed as at
    /// `outstanding`. Default: `"handle"`.
    fn handle_type(&self) -> &str {
        "handle"
    }

    /// Optional documentation served at `docs`.
    fn docs(&self) -> Option<Value> {
        None
    }
}
