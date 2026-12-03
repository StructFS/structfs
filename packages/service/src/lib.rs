//! # structfs-service
//!
//! The StructFS async substrate: handle stores and parking primitives,
//! native async services with scoped routing, explicit ownership with
//! supervised cleanup, and shared call admission.
//!
//! # Layout: one path per item
//!
//! - [`handles`]: the handle protocol and its primitives —
//!   [`handles::HandleStore`]/[`handles::HandleProtocol`] (`outstanding/{id}`
//!   scaffolding with per-principal confinement, budgets, typed faults,
//!   ageing and owner-supervised cleanup), [`handles::Gate`] and
//!   [`handles::CancelToken`] (lost-wakeup-proof parking and cancellation),
//!   [`handles::DuplexStream`] (bounded byte streams) and
//!   [`handles::conformance`]. Every item that lived in the former
//!   `structfs-handles` crate lives here, under the same name.
//! - [`Page`]: the one page envelope for cursor-paged reads, at the root.
//! - The root also holds the service layer (the `runtime` feature):
//!   `Service`, `Router`, `Client`, `CallContext`; ownership
//!   (`CleanupSupervisor`, `Owner`, `OwnerHandle`, `Registration`);
//!   admission (`CallBudget`); adapters (`BlockingStore`,
//!   `DetachedProvider`, `ImmediateStore`); and `OwnedTail`.
//!
//! # Features
//!
//! - `runtime` (default): everything that needs Tokio's `rt` or `time` —
//!   routing, call contexts, owners, supervisors, adapters, owned tails, and
//!   the handle-store features built on them (call context in
//!   [`handles::HandleCx`], handle ageing, owner-supervised cleanup, the
//!   `Service` impl for [`handles::HandleStore`]).
//! - With `default-features = false` the crate is portable: [`handles`] and
//!   [`Page`] build for `wasm32-unknown-unknown` with only Tokio's `sync`
//!   primitives.
//!
//! Provider futures must be detached and dispatch must return promptly. Use
//! `BlockingStore` for blocking I/O and `ImmediateStore` only for short local
//! work.
//!
//! # Conventions
//!
//! **Constructors return `Self`.** `Router::new`, `CallBudget::new`,
//! `CleanupSupervisor::new`, `HandleStore::new` and the rest all yield an
//! owned value; callers that need shared ownership wrap it in `Arc`
//! themselves. `Router` and `CallBudget`, whose own methods require shared
//! ownership, additionally offer `shared()`, which is exactly
//! `Arc::new(Self::new(..))` and nothing more. The one exception is
//! `structfs_state::State`, whose only constructor `State::shared` returns an
//! `Arc` because it registers the state's teardown with its owner.
//!
//! **Stop verbs.** `close()` requests cleanup and never blocks;
//! `join(timeout)` waits at most `timeout` for that cleanup:
//!
//! - `Owner`, `OwnerHandle`, `Registration` and `OwnedTail` have both;
//!   `join` returns the owner's `CloseReport`.
//! - `CleanupSupervisor` has both; `join` returns every owner's report.
//! - `BlockingStore` has both; `join` returns whether in-flight work
//!   finished within the timeout.
//! - [`handles::HandleStore`] has both; `join` (with `runtime`) awaits the
//!   joins of unsupervised handles nobody else awaited and returns a
//!   `handles::JoinReport` (supervised cleanup is joined through its owner).
//! - [`handles::DuplexStream`] has only `close()`: it discards its buffers
//!   synchronously, so there is nothing to join.
//!
//! Asynchronous, owner-supervised handle opens have one implementation:
//! [`handles::HandleStore`] (configured `with_owner`, or reached by an
//! owner-bound call). It registers cleanup at the protocol's admission point
//! and finishes, closes and joins an open its caller abandoned.
//!
//! [`handles::HandleProtocol::close`] and [`handles::HandleProtocol::join`]
//! are the protocol-level spellings of the same two steps. `cancel` is
//! reserved for [`handles::CancelToken`], which signals rather than reclaims.
//!
//! **Error taxonomy.** A caller mistake — a malformed cursor, a zero-sized
//! page, an unsupported record kind — is `Error::InvalidArgument`; a
//! well-formed cursor that does not fit current state (an `OwnedTail` cursor
//! before its retained range or past its end) is `Error::Conflict`.
//! `Overloaded` and `ResourceLimit` mean capacity, and `PermissionDenied`
//! means authority. None of the three doubles as an argument check.

pub mod handles;
mod page;
pub use page::Page;

#[cfg(feature = "runtime")]
mod adapters;
#[cfg(feature = "runtime")]
mod admission;
#[cfg(feature = "runtime")]
mod owner;
#[cfg(feature = "runtime")]
mod retained;
#[cfg(feature = "runtime")]
mod routing;

#[cfg(feature = "runtime")]
pub use adapters::{BlockingStore, DetachedProvider, ImmediateStore};
#[cfg(feature = "runtime")]
pub use admission::{CallBudget, CallBudgetSnapshot, CallLimits, CallMetrics, CallUsage};
#[cfg(feature = "runtime")]
pub use owner::{
    CleanupSupervisor, CloseReport, Owner, OwnerHandle, OwnerLimits, Registration,
    RemainingResource, Reservation, ResourceId, ResourceKind,
};
#[cfg(feature = "runtime")]
pub use retained::OwnedTail;
#[cfg(feature = "runtime")]
pub(crate) use routing::next_id;
#[cfg(feature = "runtime")]
pub use routing::{
    now, Admission, BudgetAdmission, CallContext, Client, Lease, Mount, Operation, Permissions,
    Response, RouteTable, Router, Service,
};
