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
//!   (and navigable below it) until it is released or ages out, and never
//!   occupies a handle slot.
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
//! - Reading the root (or `outstanding`) lists the caller's live handles as
//!   `{"items": [Reference, ...]}` ([`outstanding_listing`]), and the listing
//!   is read-consistent: `items/0` reads the first `Reference`, whose target
//!   `outstanding/{id}` reads the handle.
//!
//! # Features every protocol gets
//!
//! - **Confinement.** Every handle and fault belongs to the [`Principal`]
//!   that opened it. Another principal's handle reads, writes and releases
//!   exactly like an unknown one (a release is a silent no-op), so probing
//!   ids reveals nothing. The detached store traits act as
//!   [`Principal::ANONYMOUS`]; [`HandleStore::read_as`] and
//!   [`HandleStore::write_as`] name the caller.
//! - **Budgets.** [`HandleConfig`] bounds live handles and faults per scope
//!   (across all of the scope's owners) and globally. Every store is bounded
//!   by default.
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
//! - **Joined shutdown** (`runtime`): an unsupervised handle's join belongs to
//!   its release future; `HandleStore::join` closes the store and awaits the
//!   joins nobody else awaited (handles the store closed itself, and
//!   releases whose future was dropped).
//!
//! # Layout
//!
//! `config` (budgets, ids, clock), `principal` (callers and the scope
//! budget), `protocol` (the trait and its open context), `table` (slots,
//! sweeping, release, draining), `joins` (the deferred joins nobody else
//! awaits, and `HandleStore::join`'s wait on them), `open` (reserve, open,
//! admit, install) and `routing` (paths to listing, docs, handles and
//! faults).

mod config;
mod joins;
mod open;
mod principal;
mod protocol;
mod routing;
mod table;

use std::sync::Arc;
#[cfg(feature = "runtime")]
use std::time::Duration;

use structfs_core_store::Path;

pub(super) use config::{is_expired, Deadline};
pub use config::{
    HandleConfig, DEFAULT_FAULTS, DEFAULT_HANDLES, DEFAULT_MAX_FAULTS, DEFAULT_MAX_HANDLES,
};
pub use principal::{Caller, OwnerKey, Principal};
pub use protocol::{HandleCx, HandleProtocol, Opened};
pub use routing::{outstanding_listing, parse_handle_path};

use config::now;
use table::{Inner, Slot, Visible};

const OUTSTANDING: &str = "outstanding";

/// The handle path for an id: `outstanding/{id}`.
fn handle_path(id: u64) -> Path {
    Path::from_components(vec![OUTSTANDING.to_string(), id.to_string()])
}

/// What [`HandleStore::join`] saw of the cleanup it waited for.
#[cfg(feature = "runtime")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct JoinReport {
    /// Unsupervised joins still running, plus opens still in progress, when
    /// the timeout passed. They stay with the store; a later `join` waits for
    /// them again.
    pub remaining: usize,
    /// Unsupervised joins that failed (or whose `close` panicked) since the
    /// last `join` reported them.
    pub failures: u64,
}

#[cfg(feature = "runtime")]
impl JoinReport {
    /// Every join finished, and none failed.
    pub fn is_quiescent(&self) -> bool {
        self.remaining == 0 && self.failures == 0
    }
}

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

impl<P: HandleProtocol> HandleStore<P> {
    /// A handle store over `protocol` with the default [`HandleConfig`]:
    /// sequential ids, the default budgets, no ageing, no supervising owner.
    pub fn new(protocol: P) -> Self {
        Self::with_config(protocol, HandleConfig::default())
    }

    /// A handle store over `protocol` with explicit budgets, ids and
    /// supervision.
    pub fn with_config(protocol: P, config: HandleConfig) -> Self {
        Self {
            inner: Arc::new(Inner::new(protocol, config)),
        }
    }

    /// The handle path for an id: `outstanding/{id}`.
    pub fn handle_path(id: u64) -> Path {
        handle_path(id)
    }

    /// The protocol this store serves.
    pub fn protocol(&self) -> &P {
        &self.inner.protocol
    }

    /// Number of live handles, across every principal.
    pub fn live_handles(&self) -> usize {
        self.handle_ids().len()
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
    /// Non-blocking: parked reads cancel and each protocol `close` runs now.
    /// Supervised cleanup is joined by its owner; the joins of unsupervised
    /// handles are kept for `HandleStore::join` (with `runtime`).
    pub fn close(&self) {
        self.inner.close_all();
    }

    /// [`HandleStore::close`], then wait at most `timeout` for the joins of
    /// unsupervised handles the store closed but nobody awaited: those it
    /// closed itself (on `close`, ageing or external cancellation), those
    /// whose release future was dropped before the join finished, and those
    /// of opens still in progress, which can only end now (refused, or
    /// installed into the closed store and closed at once).
    ///
    /// Joins deferred while this waits are waited for too. A release future
    /// still being awaited elsewhere is its awaiter's to finish; if it is
    /// dropped after this returns, a later `join` picks its join up.
    /// Supervised handles are joined by their owner (see `OwnerHandle::join`).
    /// A timeout, or dropping this future, leaves the unfinished joins — and,
    /// for a dropped future, the failures it had seen — with the store for a
    /// later `join`.
    #[cfg(feature = "runtime")]
    pub async fn join(&self, timeout: Duration) -> JoinReport {
        self.close();
        let (remaining, failures) = self.inner.join_unjoined(timeout).await;
        JoinReport {
            remaining,
            failures,
        }
    }
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
