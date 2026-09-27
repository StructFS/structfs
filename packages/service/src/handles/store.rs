//! `HandleStore`: generic `outstanding/{id}` handle scaffolding.
//!
//! The deferred-operation pattern — write a request, get back an
//! `outstanding/{id}` handle path, then read the handle for results — recurs
//! in every broker-shaped store. This module owns the mechanics so a store
//! author only implements the protocol: what a handle *is* and how its
//! sub-paths respond.
//!
//! # Protocol rules (enforced here)
//!
//! - A write to the store root **opens** a handle and returns
//!   `outstanding/{id}`. The protocol may instead answer with a typed fault
//!   ([`Opened::Fault`]): the fault value is readable at the returned path
//!   until it is released or ages out, and never occupies a handle slot.
//! - A non-Null write directly to a live handle (or fault) is a
//!   **conflict** — handles cannot be overwritten. The same write to an
//!   unknown handle is `NotFound`.
//! - A Null write to `outstanding/{id}` **releases** the handle: its cancel
//!   token fires (failing parked reads, but *not* protocol writes, so
//!   teardown writes can still land), [`HandleProtocol::close`] runs once,
//!   and the handle is inaccessible immediately. Acknowledgement awaits
//!   [`HandleProtocol::join`] — directly, or through the owner for supervised
//!   handles. Releasing an unknown handle is a no-op.
//! - Reads and writes below a released or unknown handle see `None` /
//!   `NotFound`.
//! - Reading the root (or `outstanding`) lists the caller's live handles.
//!
//! # Features every protocol gets
//!
//! - **Confinement.** Every handle and fault belongs to the [`Principal`]
//!   that opened it. Another principal's handle reads, writes and releases
//!   exactly like an unknown one (a release is a silent no-op), so probing
//!   ids reveals nothing. The detached store traits act as
//!   [`Principal::ANONYMOUS`]; [`HandleStore::read_as`] and
//!   [`HandleStore::write_as`] name the caller.
//! - **Budgets.** [`HandleConfig`] bounds live handles per principal and
//!   globally, and faults per principal and globally (evicting the oldest).
//! - **Ids.** Sequential by default; [`HandleConfig::with_random_ids`] draws
//!   decimal `u64` ids from the operating system's CSPRNG (`getrandom`),
//!   collision-checked against live handles and faults. On
//!   `wasm32-unknown-unknown`, which has no randomness source without
//!   embedder configuration, a random-id store refuses to open handles.
//! - **Call context** (`runtime`): [`HandleCx`] carries the caller, including
//!   its `CallContext` (owner, deadline, cancellation), and lets the
//!   protocol [`admit`](HandleCx::admit) the handle — take its budget slot
//!   and owner registration — at its own commit point.
//! - **Ageing** (`runtime`): handles and faults older than
//!   `HandleConfig::max_age` read as absent and are reclaimed.
//! - **Supervised cleanup** (`runtime`): a handle opened by a caller bound to
//!   an owner (or in a store configured `HandleConfig::with_owner`) registers
//!   its cleanup with that owner before it is exposed. The owner runs
//!   [`HandleProtocol::close`] and joins [`HandleProtocol::join`] even when
//!   release futures or the store itself are dropped, and an owner close
//!   releases the handle. An open abandoned after admission is driven to
//!   completion by the owner, which then closes and joins what it opened.

use std::any::Any;
use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once, Weak};
#[cfg(feature = "runtime")]
use std::time::Duration;

use structfs_core_store::{
    DetachedFuture, DetachedReader, DetachedWriter, Error, NoCodec, Path, PathComponent, Record,
    Value,
};

use super::faults::Faults;
use super::gate::CancelToken;
#[cfg(feature = "runtime")]
use crate::{CallContext, Operation, OwnerHandle, Registration, ResourceKind, Response};

// ── Clock ───────────────────────────────────────────────────────────────

/// A point in time for handle and fault ageing. Ageing needs Tokio's clock,
/// so without the `runtime` feature there are no deadlines at all.
#[cfg(feature = "runtime")]
pub(super) type Deadline = tokio::time::Instant;
#[cfg(not(feature = "runtime"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Deadline {}

fn now() -> Option<Deadline> {
    #[cfg(feature = "runtime")]
    {
        Some(tokio::time::Instant::now())
    }
    #[cfg(not(feature = "runtime"))]
    {
        None
    }
}

pub(super) fn is_expired(at: Option<Deadline>, now: Option<Deadline>) -> bool {
    matches!((at, now), (Some(at), Some(now)) if at <= now)
}

/// A random handle id from the operating system's CSPRNG.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
fn random_id() -> Result<u64, Error> {
    getrandom::u64().map_err(|e| Error::store("handle", "id", format!("no randomness: {e}")))
}

/// `wasm32-unknown-unknown` has no platform randomness source that works
/// without embedder configuration, so a store configured for random ids
/// refuses to open handles there rather than mint guessable ones.
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
fn random_id() -> Result<u64, Error> {
    Err(Error::store(
        "handle",
        "id",
        "random handle ids need a platform randomness source, which wasm32-unknown-unknown lacks",
    ))
}

// ── Callers ─────────────────────────────────────────────────────────────

/// Who a handle answers to.
///
/// A principal is a `scope` (for example a state view: one per grant) plus,
/// when the call was bound to an owner, that owner's id. Two scopes are
/// different principals even when they grant the same subtree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Principal {
    scope: u64,
    owner: Option<u64>,
}

impl Principal {
    /// The principal of every caller that does not name one — including all
    /// access through the detached store traits.
    pub const ANONYMOUS: Self = Self {
        scope: 0,
        owner: None,
    };

    /// The principal for `scope`, not bound to an owner.
    pub const fn new(scope: u64) -> Self {
        Self { scope, owner: None }
    }

    /// The same scope, bound to the owner with id `owner`.
    pub const fn with_owner(self, owner: u64) -> Self {
        Self {
            scope: self.scope,
            owner: Some(owner),
        }
    }

    pub const fn scope(&self) -> u64 {
        self.scope
    }

    pub const fn owner(&self) -> Option<u64> {
        self.owner
    }
}

/// The caller of one handle-store operation: its [`Principal`], the grant it
/// arrived through, and (with `runtime`) its call context.
///
/// The grant is provider-defined — a state view puts its subtree and
/// permissions there — and reaches the protocol through [`HandleCx::caller`].
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct Caller {
    pub principal: Principal,
    grant: Option<Arc<dyn Any + Send + Sync>>,
    #[cfg(feature = "runtime")]
    call: Option<CallContext>,
}

impl Caller {
    /// A caller acting as `principal`, with no grant and no call context.
    pub fn new(principal: Principal) -> Self {
        Self {
            principal,
            ..Self::default()
        }
    }

    /// A caller in `scope` for a routed call: bound to the call's owner, if
    /// it has one, and carrying the call context to the protocol.
    #[cfg(feature = "runtime")]
    pub fn from_call(scope: u64, call: CallContext) -> Self {
        let mut principal = Principal::new(scope);
        if let Some(owner) = call.owner() {
            principal = principal.with_owner(owner.id());
        }
        Self {
            principal,
            grant: None,
            call: Some(call),
        }
    }

    /// Attach the grant this call arrived through.
    pub fn with_grant(mut self, grant: Arc<dyn Any + Send + Sync>) -> Self {
        self.grant = Some(grant);
        self
    }

    /// The grant, if one of type `T` was attached.
    pub fn grant<T: Any>(&self) -> Option<&T> {
        self.grant.as_deref()?.downcast_ref()
    }

    /// The routed call this operation belongs to, if any.
    #[cfg(feature = "runtime")]
    pub fn call(&self) -> Option<&CallContext> {
        self.call.as_ref()
    }

    #[cfg(feature = "runtime")]
    fn owner(&self) -> Option<&OwnerHandle> {
        self.call.as_ref().and_then(CallContext::owner)
    }
}

impl std::fmt::Debug for Caller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Caller")
            .field("principal", &self.principal)
            .field("grant", &self.grant.is_some())
            .finish_non_exhaustive()
    }
}

// ── Protocol ────────────────────────────────────────────────────────────

/// Admission hook behind [`HandleCx::admit`].
trait Admit: Send + Sync {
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
    admission: Option<Arc<dyn Admit>>,
    #[cfg(feature = "runtime")]
    expires: Option<tokio::time::Instant>,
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

    /// Admit the handle being opened: take its principal's budget slot and,
    /// when an owner applies, register its cleanup with that owner, charging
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

    /// When the handle will age out, if the store ages handles.
    #[cfg(feature = "runtime")]
    pub fn expires(&self) -> Option<tokio::time::Instant> {
        self.expires
    }
}

/// What opening a handle produced.
#[non_exhaustive]
pub enum Opened<H> {
    /// A live handle.
    Handle(H),
    /// A typed refusal, returned as a value rather than an error: the store
    /// records it under the minted id, where its principal can read it
    /// (repeatably) until releasing it or it ages out. Faults never occupy a
    /// handle slot or an owner registration.
    Fault(Value),
}

/// The store-specific half of a handle store.
///
/// Implementations define per-handle state and the meaning of sub-paths
/// under `outstanding/{id}`. All routing and lifecycle is handled by
/// [`HandleStore`].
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
    /// the handle; [`HandleStore`] prefixes `outstanding/{id}` so callers
    /// always see paths in their own namespace.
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
    /// awaits it. The default is for protocols whose `close` finishes cleanup
    /// synchronously.
    fn join(&self, handle: Arc<Self::Handle>) -> DetachedFuture<()> {
        let _ = handle;
        Box::pin(async { Ok(()) })
    }

    /// Optional documentation served at `docs`.
    fn docs(&self) -> Option<Value> {
        None
    }
}

// ── Configuration ───────────────────────────────────────────────────────

/// Budgets, id scheme and supervision for a [`HandleStore`].
///
/// `#[non_exhaustive]`: start from [`HandleConfig::default`] and narrow it
/// with the `with_*` setters.
#[derive(Clone)]
#[non_exhaustive]
pub struct HandleConfig {
    /// Live handles one principal may hold. Default: unbounded.
    pub handles: usize,
    /// Live handles across every principal together. Default: unbounded.
    pub max_handles: usize,
    /// Faults one principal may hold; past this its own oldest is dropped.
    /// Default: 64.
    pub faults: usize,
    /// Faults across every principal; past this the globally oldest is
    /// dropped. Default: 256.
    pub max_faults: usize,
    /// Draw random decimal `u64` ids instead of counting from zero.
    pub random_ids: bool,
    /// Handles and faults older than this read as absent and are reclaimed.
    #[cfg(feature = "runtime")]
    pub max_age: Option<Duration>,
    /// The owner that supervises handle cleanup when the opening call is not
    /// bound to one.
    #[cfg(feature = "runtime")]
    pub owner: Option<OwnerHandle>,
    /// How long a release of a supervised handle waits for its cleanup
    /// before reporting `DeadlineExceeded` (the cleanup keeps running under
    /// the owner). Default: 5 seconds.
    #[cfg(feature = "runtime")]
    pub cleanup_timeout: Duration,
}

impl Default for HandleConfig {
    fn default() -> Self {
        Self {
            handles: usize::MAX,
            max_handles: usize::MAX,
            faults: 64,
            max_faults: 256,
            random_ids: false,
            #[cfg(feature = "runtime")]
            max_age: None,
            #[cfg(feature = "runtime")]
            owner: None,
            #[cfg(feature = "runtime")]
            cleanup_timeout: Duration::from_secs(5),
        }
    }
}

impl HandleConfig {
    /// Live handles admitted at once for one principal.
    pub fn with_handles(mut self, handles: usize) -> Self {
        self.handles = handles;
        self
    }
    /// Live handles admitted at once across all principals.
    pub fn with_max_handles(mut self, handles: usize) -> Self {
        self.max_handles = handles;
        self
    }
    /// Faults retained for one principal.
    pub fn with_faults(mut self, faults: usize) -> Self {
        self.faults = faults;
        self
    }
    /// Faults retained across all principals.
    pub fn with_max_faults(mut self, faults: usize) -> Self {
        self.max_faults = faults;
        self
    }
    /// Mint random decimal `u64` ids from the OS CSPRNG (`getrandom`). On
    /// `wasm32-unknown-unknown`, which has no randomness source, such a store
    /// refuses every open with an error rather than mint guessable ids.
    pub fn with_random_ids(mut self) -> Self {
        self.random_ids = true;
        self
    }
    /// Age handles and faults out after `age`.
    #[cfg(feature = "runtime")]
    pub fn with_max_age(mut self, age: Duration) -> Self {
        self.max_age = Some(age);
        self
    }
    /// Supervise handle cleanup under `owner` when the opening call is not
    /// bound to an owner of its own.
    #[cfg(feature = "runtime")]
    pub fn with_owner(mut self, owner: OwnerHandle) -> Self {
        self.owner = Some(owner);
        self
    }
    /// How long a supervised release waits for its cleanup.
    #[cfg(feature = "runtime")]
    pub fn with_cleanup_timeout(mut self, timeout: Duration) -> Self {
        self.cleanup_timeout = timeout;
        self
    }
}

// ── The table ───────────────────────────────────────────────────────────

/// Runs a protocol's `close` exactly once and remembers whether it panicked.
struct CloseOnce {
    once: Once,
    panicked: AtomicBool,
}

impl CloseOnce {
    fn new() -> Self {
        Self {
            once: Once::new(),
            panicked: AtomicBool::new(false),
        }
    }

    fn run(&self, close: impl FnOnce()) {
        self.once.call_once(|| {
            if catch_unwind(AssertUnwindSafe(close)).is_err() {
                self.panicked.store(true, Ordering::SeqCst);
            }
        });
    }

    fn panicked(&self) -> bool {
        self.panicked.load(Ordering::SeqCst)
    }
}

struct Live<H> {
    principal: Principal,
    handle: Arc<H>,
    cancel: CancelToken,
    close: Arc<CloseOnce>,
    expires: Option<Deadline>,
    #[cfg(feature = "runtime")]
    registration: Option<Arc<Registration>>,
}

impl<H> Live<H> {
    fn is_live(&self, now: Option<Deadline>) -> bool {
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

enum Slot<H> {
    /// An id held for an open in progress, not yet admitted: invisible and
    /// not charged to any budget.
    Reserved,
    /// An admitted open in progress: invisible, charged to its principal.
    Opening(Principal),
    Live(Live<H>),
}

struct Table<H> {
    slots: BTreeMap<u64, Slot<H>>,
    faults: Faults,
    closed: bool,
}

struct Inner<P: HandleProtocol> {
    protocol: Arc<P>,
    config: HandleConfig,
    next_id: AtomicU64,
    table: Mutex<Table<P::Handle>>,
}

/// Something that turned out to be at a handle path.
enum Visible<H> {
    Handle(Arc<H>),
    Fault(Value),
}

/// A released handle and what its release future waits on.
struct Released<H> {
    handle: Arc<H>,
    close: Arc<CloseOnce>,
    #[cfg(feature = "runtime")]
    registration: Option<Arc<Registration>>,
}

impl<P: HandleProtocol> Inner<P> {
    fn lock(&self) -> MutexGuard<'_, Table<P::Handle>> {
        self.table.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Pick an unused id and hold it for an open in progress.
    fn reserve(&self) -> Result<u64, Error> {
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

    /// Refuse an admission that would exceed the principal's or the global
    /// live-handle budget. Open handles in progress count; released, expired
    /// and faulted ones do not.
    fn check_budget(&self, table: &Table<P::Handle>, principal: &Principal) -> Result<(), Error> {
        let config = &self.config;
        if config.handles == usize::MAX && config.max_handles == usize::MAX {
            return Ok(());
        }
        let now = now();
        let (mut mine, mut all) = (0usize, 0usize);
        for slot in table.slots.values() {
            let holder = match slot {
                Slot::Opening(p) => p,
                Slot::Live(live) if live.is_live(now) => &live.principal,
                _ => continue,
            };
            all += 1;
            if holder == principal {
                mine += 1;
            }
        }
        if mine >= config.handles {
            return Err(Error::overloaded("handle limit for this principal"));
        }
        if all >= config.max_handles {
            return Err(Error::overloaded("handle limit"));
        }
        Ok(())
    }

    /// Drop an id's in-progress slot, if it is still one.
    fn unreserve(&self, id: u64) {
        let mut table = self.lock();
        if matches!(
            table.slots.get(&id),
            Some(Slot::Reserved | Slot::Opening(_))
        ) {
            table.slots.remove(&id);
        }
    }

    /// Close and reclaim handles that were cancelled from outside (an owner
    /// close, a protocol cancelling its own token) or aged out, and expire
    /// faults.
    ///
    /// Every open and every release sweeps, which bounds the table by the
    /// live handles plus those whose supervised cleanup is still running (or
    /// failed and awaits acknowledgement). `close` is protocol code and may
    /// take the protocol's own locks, so it never runs under the table lock.
    fn sweep(&self) {
        let now = now();
        let candidates: Vec<(u64, Released<P::Handle>)> = {
            let mut table = self.lock();
            table.faults.expire(now);
            table
                .slots
                .iter()
                .filter_map(|(id, slot)| match slot {
                    Slot::Live(live) if !live.is_live(now) => {
                        live.cancel.cancel();
                        Some((*id, Self::released(live)))
                    }
                    _ => None,
                })
                .collect()
        };
        if candidates.is_empty() {
            return;
        }
        let mut reclaimable = Vec::new();
        for (id, released) in candidates {
            released
                .close
                .run(|| self.protocol.close(released.handle.clone()));
            #[cfg(feature = "runtime")]
            if let Some(registration) = &released.registration {
                registration.close();
                if !registration.is_complete() {
                    continue;
                }
            }
            reclaimable.push(id);
        }
        if reclaimable.is_empty() {
            return;
        }
        let mut reaped = Vec::new();
        {
            let mut table = self.lock();
            for id in reclaimable {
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

    fn released(live: &Live<P::Handle>) -> Released<P::Handle> {
        Released {
            handle: live.handle.clone(),
            close: live.close.clone(),
            #[cfg(feature = "runtime")]
            registration: live.registration.clone(),
        }
    }

    /// The handle or fault `id`, if `principal` may see it.
    fn visible(&self, principal: &Principal, id: u64) -> Option<Visible<P::Handle>> {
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

    /// Cancel, close and forget every handle and fault.
    fn drain(&self, table: &mut Table<P::Handle>) -> Vec<Released<P::Handle>> {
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
                    Some(Self::released(&live))
                }
                _ => None,
            })
            .collect()
    }

    fn finish_drain(&self, drained: Vec<Released<P::Handle>>) {
        for released in drained {
            released
                .close
                .run(|| self.protocol.close(released.handle.clone()));
            // Dropping the last registration reference closes it, which
            // hands the join to the owner.
        }
    }
}

impl<P: HandleProtocol> Drop for Inner<P> {
    /// Dropping the last clone of a handle store releases every live
    /// handle: parked reads cancel and the protocol's `close` runs. A
    /// handle must never outlive its store — the RAII rule that keeps
    /// abandoned owners (a dropped response future, a dead spawner block)
    /// from leaking their handles forever. Supervised cleanup stays with the
    /// owner, which joins it.
    fn drop(&mut self) {
        let mut table = std::mem::replace(
            self.table.get_mut().unwrap_or_else(|e| e.into_inner()),
            Table {
                slots: BTreeMap::new(),
                faults: Faults::default(),
                closed: true,
            },
        );
        let drained = self.drain(&mut table);
        self.finish_drain(drained);
    }
}

// ── Opening ─────────────────────────────────────────────────────────────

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

/// One open in progress: the admission hook handed to the protocol, and the
/// state the store needs to finish (or undo) the open.
struct Pending<P: HandleProtocol> {
    inner: Weak<Inner<P>>,
    id: u64,
    principal: Principal,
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

    fn take_open(&self) -> Option<DetachedFuture<Opened<P::Handle>>> {
        self.open.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// Poll the protocol's open future held in `open`.
    fn poll_open(
        &self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<Opened<P::Handle>, Error>> {
        let mut slot = self.open.lock().unwrap_or_else(|e| e.into_inner());
        let Some(open) = slot.as_mut() else {
            return std::task::Poll::Ready(Err(Error::cancelled("handle open abandoned")));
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

    /// Undo an open that did not produce a live handle and free its id.
    ///
    /// If the open was admitted under an owner and is still running (the
    /// caller dropped the mint future mid-open), the rest of it goes to the
    /// owner's cleanup, which finishes it and closes and joins its handle.
    /// Otherwise the supervisor sees no delivery and has nothing to do.
    fn undo(&self) {
        let rest = self.take_open();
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
        {
            let mut table = inner.lock();
            if table.closed {
                return Err(Error::cancelled("handle store closed"));
            }
            inner.check_budget(&table, &self.principal)?;
            match table.slots.get_mut(&self.id) {
                Some(slot @ Slot::Reserved) => *slot = Slot::Opening(self.principal),
                _ => return Err(Error::cancelled("handle store closed")),
            }
        }
        #[cfg(feature = "runtime")]
        if let Some(owner) = &self.owner {
            let (deliver, opened) = tokio::sync::oneshot::channel::<Delivery<P::Handle>>();
            let protocol = inner.protocol.clone();
            // The registration shares the handle's cancel token, so the store
            // and the owner always agree whether the handle is gone: an owner
            // close during open leaves an entry that is already invisible.
            let registered = owner.register_with_cancellation(
                ResourceKind::Handle,
                bytes,
                self.cancel.clone(),
                move || async move {
                    let (handle, close) = match opened.await {
                        Ok(Delivery::Opened(handle, close)) => (handle, close),
                        // Finish an abandoned open here, on the owner's
                        // runtime, and clean up whatever it opened.
                        Ok(Delivery::Abandoned(rest)) => match rest.await {
                            Ok(Opened::Handle(handle)) => {
                                (Arc::new(handle), Arc::new(CloseOnce::new()))
                            }
                            // A fault or an error opened nothing.
                            _ => return Ok(()),
                        },
                        // An open that never delivers (error, fault) has
                        // nothing to clean up.
                        Err(_) => return Ok(()),
                    };
                    close.run(|| protocol.close(handle.clone()));
                    // A shutdown-hook panic must not skip joining accepted
                    // work, and must not be swallowed if that join also fails.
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
                },
            );
            match registered {
                Ok(registration) => {
                    state.registration = Some(registration);
                    state.deliver = Some(deliver);
                }
                Err(error) => {
                    let mut table = inner.lock();
                    if let Some(slot @ Slot::Opening(_)) = table.slots.get_mut(&self.id) {
                        *slot = Slot::Reserved;
                    }
                    return Err(error);
                }
            }
        }
        #[cfg(not(feature = "runtime"))]
        let _ = bytes;
        state.admitted = true;
        Ok(())
    }
}

/// Undoes an open unless it completed.
struct OpenGuard<P: HandleProtocol> {
    pending: Arc<Pending<P>>,
    armed: bool,
}

impl<P: HandleProtocol> Drop for OpenGuard<P> {
    fn drop(&mut self) {
        if self.armed {
            self.pending.undo();
        }
    }
}

// ── The store ───────────────────────────────────────────────────────────

/// Generic handle store over a [`HandleProtocol`].
///
/// Cloneable; clones share the handle table. Implements the detached async
/// store traits (as [`Principal::ANONYMOUS`]) and, with `runtime`,
/// `Service` (as the call's owner, if any, in scope 0).
pub struct HandleStore<P: HandleProtocol> {
    inner: Arc<Inner<P>>,
}

impl<P: HandleProtocol> Clone for HandleStore<P> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

const OUTSTANDING: &str = "outstanding";

fn ready<T: Send + 'static>(result: Result<T, Error>) -> DetachedFuture<T> {
    Box::pin(async move { result })
}

impl<P: HandleProtocol> HandleStore<P> {
    /// A handle store over `protocol` with the default [`HandleConfig`]:
    /// sequential ids, unbounded handles, no ageing, no supervising owner.
    pub fn new(protocol: P) -> Self {
        Self::with_config(protocol, HandleConfig::default())
    }

    /// A handle store over `protocol` with explicit budgets, ids and
    /// supervision.
    pub fn with_config(protocol: P, config: HandleConfig) -> Self {
        Self {
            inner: Arc::new(Inner {
                protocol: Arc::new(protocol),
                config,
                next_id: AtomicU64::new(0),
                table: Mutex::new(Table {
                    slots: BTreeMap::new(),
                    faults: Faults::default(),
                    closed: false,
                }),
            }),
        }
    }

    /// The handle path for an id: `outstanding/{id}`.
    pub fn handle_path(id: u64) -> Path {
        Path::from_components(vec![OUTSTANDING.to_string(), id.to_string()])
    }

    /// The protocol this store serves.
    pub fn protocol(&self) -> &P {
        &self.inner.protocol
    }

    /// Number of live handles, across every principal.
    pub fn live_handles(&self) -> usize {
        let now = now();
        self.inner
            .lock()
            .slots
            .values()
            .filter(|slot| matches!(slot, Slot::Live(live) if live.is_live(now)))
            .count()
    }

    /// The ids of all live handles, ascending, across every principal.
    ///
    /// For meta/introspection lenses layered over a handle store.
    pub fn handle_ids(&self) -> Vec<u64> {
        let now = now();
        self.inner
            .lock()
            .slots
            .iter()
            .filter(|(_, slot)| matches!(slot, Slot::Live(live) if live.is_live(now)))
            .map(|(id, _)| *id)
            .collect()
    }

    /// The protocol state of a live handle, whoever opened it.
    ///
    /// For meta/introspection lenses; regular operations should go through
    /// the store interface, which confines each handle to its principal.
    pub fn get_handle(&self, id: u64) -> Option<Arc<P::Handle>> {
        let now = now();
        match self.inner.lock().slots.get(&id) {
            Some(Slot::Live(live)) if live.is_live(now) => Some(live.handle.clone()),
            _ => None,
        }
    }

    /// The protocol state of live handle `id`, if `principal` opened it.
    pub fn handle_for(&self, principal: &Principal, id: u64) -> Option<Arc<P::Handle>> {
        match self.inner.visible(principal, id) {
            Some(Visible::Handle(handle)) => Some(handle),
            _ => None,
        }
    }

    /// Release every handle and fault and refuse further opens.
    ///
    /// Non-blocking: parked reads cancel and each protocol `close` runs now;
    /// supervised cleanup is joined by its owner.
    pub fn close(&self) {
        let drained = {
            let mut table = self.inner.lock();
            table.closed = true;
            self.inner.drain(&mut table)
        };
        self.inner.finish_drain(drained);
    }

    /// Read as `caller`: handles and faults of other principals are absent.
    pub fn read_as(&self, caller: &Caller, from: &Path) -> DetachedFuture<Option<Record>> {
        // Root and bare `outstanding` list the caller's live handles.
        if from.is_empty() || (from.len() == 1 && &from[0] == OUTSTANDING) {
            let listing = self.listing(&caller.principal);
            return ready(Ok(Some(Record::parsed(listing))));
        }
        if from.len() == 1 && &from[0] == "docs" {
            return ready(Ok(self.inner.protocol.docs().map(Record::parsed)));
        }
        let Some((id, sub)) = Self::parse_handle(from) else {
            return ready(Ok(None));
        };
        match self.inner.visible(&caller.principal, id) {
            Some(Visible::Handle(handle)) => self.inner.protocol.read(handle, sub),
            // A fault reads the same at every sub-path: it is the whole reply.
            Some(Visible::Fault(fault)) => ready(Ok(Some(Record::parsed(fault)))),
            // Unknown, released, expired or someone else's: absent.
            None => ready(Ok(None)),
        }
    }

    /// Write as `caller`: a root write opens a handle owned by the caller's
    /// principal; releases and handle writes reach only its own handles.
    pub fn write_as(&self, caller: &Caller, to: &Path, data: Record) -> DetachedFuture<Path> {
        if to.is_empty() {
            return match data.into_value(&NoCodec) {
                Ok(request) => self.open(caller.clone(), request),
                Err(error) => ready(Err(error)),
            };
        }
        let Some((id, sub)) = Self::parse_handle(to) else {
            return ready(Err(Error::not_found(to.clone())));
        };
        if sub.is_empty() {
            // Direct handle write: Null releases, anything else conflicts.
            return match data.into_value(&NoCodec) {
                Err(error) => ready(Err(error)),
                Ok(value) if value.is_null() => {
                    let wait = self.release(&caller.principal, id);
                    let path = to.clone();
                    Box::pin(async move {
                        wait.await?;
                        Ok(path)
                    })
                }
                Ok(_) => ready(match self.inner.visible(&caller.principal, id) {
                    Some(_) => Err(Error::conflict(format!(
                        "cannot overwrite outstanding handle {}; write Null to release it",
                        Self::handle_path(id)
                    ))),
                    None => Err(Error::not_found(to.clone())),
                }),
            };
        }
        let Some(Visible::Handle(handle)) = self.inner.visible(&caller.principal, id) else {
            return ready(Err(Error::not_found(to.clone())));
        };
        let fut = self.inner.protocol.write(handle, sub, data);
        // Protocol write results are handle-relative; express them in the
        // caller's namespace.
        Box::pin(async move {
            let rel = fut.await?;
            Ok(Self::handle_path(id).join(&rel))
        })
    }

    fn open(&self, caller: Caller, request: Value) -> DetachedFuture<Path> {
        let inner = self.inner.clone();
        Box::pin(async move {
            // Reclaim anything released or aged out before taking this on.
            inner.sweep();
            let id = inner.reserve()?;
            let cancel = CancelToken::new();
            let principal = caller.principal;
            #[cfg(feature = "runtime")]
            let owner = caller.owner().or(inner.config.owner.as_ref()).cloned();
            let pending = Arc::new(Pending {
                inner: Arc::downgrade(&inner),
                id,
                principal,
                #[cfg(feature = "runtime")]
                cancel: cancel.clone(),
                #[cfg(feature = "runtime")]
                owner,
                state: Mutex::new(PendingState {
                    admitted: false,
                    #[cfg(feature = "runtime")]
                    registration: None,
                    #[cfg(feature = "runtime")]
                    deliver: None,
                    #[cfg(not(feature = "runtime"))]
                    _handle: std::marker::PhantomData,
                }),
                open: Mutex::new(None),
            });
            let mut guard = OpenGuard {
                pending: pending.clone(),
                armed: true,
            };
            #[cfg(feature = "runtime")]
            let expires = inner
                .config
                .max_age
                .and_then(|age| tokio::time::Instant::now().checked_add(age));
            #[cfg(not(feature = "runtime"))]
            let expires: Option<Deadline> = None;
            let cx = HandleCx {
                id,
                cancel: cancel.clone(),
                caller,
                admission: Some(pending.clone()),
                #[cfg(feature = "runtime")]
                expires,
            };
            *pending.open.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(inner.protocol.open(cx, request));
            let opened = std::future::poll_fn(|cx| pending.poll_open(cx)).await?;
            let handle = match opened {
                Opened::Fault(fault) => {
                    // Stamp the fault's age at insertion, so the table's
                    // insertion order is also its expiry order.
                    #[cfg(feature = "runtime")]
                    let expires = inner
                        .config
                        .max_age
                        .and_then(|age| tokio::time::Instant::now().checked_add(age));
                    // Record the fault under the same id, atomically with
                    // freeing its slot, so no concurrent open can take it.
                    guard.armed = false;
                    #[cfg(feature = "runtime")]
                    {
                        let mut state = pending.lock();
                        drop(state.deliver.take());
                        drop(state.registration.take());
                    }
                    let mut table = inner.lock();
                    table.slots.remove(&id);
                    if !table.closed {
                        table.faults.insert(
                            id,
                            principal,
                            fault,
                            expires,
                            inner.config.faults,
                            inner.config.max_faults,
                        );
                    }
                    return Ok(Self::handle_path(id));
                }
                Opened::Handle(handle) => Arc::new(handle),
            };
            let close = Arc::new(CloseOnce::new());
            if !pending.is_admitted() {
                if let Err(error) = pending.admit(0) {
                    // Refused after the protocol already opened: shut it
                    // down and wait for it, as a release would.
                    close.run(|| inner.protocol.close(handle.clone()));
                    let joined = inner.protocol.join(handle).await;
                    return Err(match (close.panicked(), joined) {
                        (false, Ok(())) => error,
                        (true, Ok(())) => Error::store(
                            "handle",
                            "open",
                            format!("{error}; shutdown hook panicked"),
                        ),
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
                    });
                }
            }
            #[cfg(feature = "runtime")]
            let registration = pending.deliver(&handle, &close).map(Arc::new);
            let live = Live {
                principal,
                handle: handle.clone(),
                cancel: cancel.clone(),
                close: close.clone(),
                expires,
                #[cfg(feature = "runtime")]
                registration,
            };
            let inserted = {
                let mut table = inner.lock();
                if table.closed {
                    table.slots.remove(&id);
                    Err(live)
                } else {
                    table.slots.insert(id, Slot::Live(live));
                    Ok(())
                }
            };
            guard.armed = false;
            if let Err(live) = inserted {
                live.cancel.cancel();
                live.close.run(|| inner.protocol.close(live.handle.clone()));
                return Err(Error::cancelled("handle store closed"));
            }
            Ok(Self::handle_path(id))
        })
    }

    fn release(&self, principal: &Principal, id: u64) -> DetachedFuture<()> {
        // Reclaim anything released or aged out before taking this on.
        self.inner.sweep();
        let released = {
            let mut table = self.inner.lock();
            if table.faults.release(id, principal) {
                return ready(Ok(()));
            }
            match table.slots.get(&id) {
                Some(Slot::Live(live)) if &live.principal == principal => {
                    live.cancel.cancel();
                    let released = Inner::<P>::released(live);
                    // Unsupervised cleanup belongs to this release: the entry
                    // goes now. A supervised entry stays (inaccessible) until
                    // its owner reports the cleanup finished, so repeated and
                    // concurrent releases wait for the same cleanup.
                    if !live.is_supervised() {
                        table.slots.remove(&id);
                    }
                    released
                }
                // Unknown, still opening, or someone else's: a no-op.
                _ => return ready(Ok(())),
            }
        };
        let protocol = &self.inner.protocol;
        released
            .close
            .run(|| protocol.close(released.handle.clone()));
        #[cfg(feature = "runtime")]
        if let Some(registration) = released.registration {
            registration.close();
            let timeout = self.inner.config.cleanup_timeout;
            let inner = Arc::downgrade(&self.inner);
            return Box::pin(async move {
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
            });
        }
        let panicked = released.close.panicked();
        let wait = protocol.join(released.handle);
        Box::pin(async move {
            wait.await?;
            if panicked {
                return Err(Error::store("handle", "close", "shutdown hook panicked"));
            }
            Ok(())
        })
    }

    fn listing(&self, principal: &Principal) -> Value {
        let now = now();
        let items: Vec<Value> = self
            .inner
            .lock()
            .slots
            .iter()
            .filter(|(_, slot)| {
                matches!(slot, Slot::Live(live) if &live.principal == principal && live.is_live(now))
            })
            .map(|(id, _)| Value::String(Self::handle_path(*id).to_string()))
            .collect();
        let mut map = BTreeMap::new();
        map.insert("items".to_string(), Value::Array(items));
        Value::Map(map)
    }

    /// Parse `outstanding/{id}[/sub...]`; `None` if the path has another
    /// shape, including a non-canonical id spelling such as `05`.
    fn parse_handle(path: &Path) -> Option<(u64, Path)> {
        if path.len() < 2 || &path[0] != OUTSTANDING {
            return None;
        }
        let id = PathComponent::id_of(&path[1])?;
        Some((id, path.slice(2, path.len())))
    }
}

impl<P: HandleProtocol> DetachedReader for HandleStore<P> {
    fn read_detached(&mut self, from: &Path) -> DetachedFuture<Option<Record>> {
        self.read_as(&Caller::default(), from)
    }
}

impl<P: HandleProtocol> DetachedWriter for HandleStore<P> {
    fn write_detached(&mut self, to: &Path, data: Record) -> DetachedFuture<Path> {
        self.write_as(&Caller::default(), to, data)
    }
}

#[cfg(feature = "runtime")]
impl<P: HandleProtocol> crate::Service for HandleStore<P> {
    /// Serve a routed call in scope 0: callers bound to different owners are
    /// different principals, and every other caller shares the anonymous
    /// one.
    fn call(&self, context: CallContext, operation: Operation) -> DetachedFuture<Response> {
        let caller = Caller::from_call(0, context);
        match operation {
            Operation::Read(path) => {
                let read = self.read_as(&caller, &path);
                Box::pin(async move { read.await.map(Response::Read) })
            }
            Operation::Write(path, data) => {
                let write = self.write_as(&caller, &path, data);
                Box::pin(async move { write.await.map(Response::Written) })
            }
        }
    }
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
