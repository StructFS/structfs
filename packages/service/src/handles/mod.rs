//! Handle stores and the primitives they are built from (formerly the
//! `structfs-handles` crate; every item keeps its name).
//!
//! The deferred-operation pattern — write a request, get an
//! `outstanding/{id}` handle path back, read the handle for results — is the
//! backbone of every broker-shaped StructFS store. This module makes it a
//! primitive instead of a convention:
//!
//! - [`HandleStore`] + [`HandleProtocol`]: generic `outstanding/{id}`
//!   scaffolding — id minting (sequential or random), routing, the
//!   no-overwrite rule, Null-write release with cancellation, a
//!   read-consistent listing ([`outstanding_listing`]) — plus the features
//!   every protocol gets for free: per-[`Principal`] confinement, per-scope
//!   and global handle and fault budgets (bounded by default), typed faults
//!   readable as values ([`Opened::Fault`]), and, with the `runtime` feature,
//!   the call context in [`HandleCx`], handle ageing, owner-supervised
//!   cleanup and `HandleStore::join`. See [`HandleConfig`].
//! - [`DuplexStream`]: a bounded, consuming byte transport with independent
//!   per-direction capacity and EOF state.
//! - [`Gate`] / [`CancelToken`]: park-until-predicate with the
//!   enable-before-check ordering baked in (no lost wakeups), and
//!   cancellation that fails parked reads while leaving writes open.
//! - [`conformance`]: certify any handle store against the protocol rules.
//!
//! Everything here is portable: it builds for `wasm32-unknown-unknown` with
//! the crate's default features disabled.

mod duplex;
mod faults;
mod gate;
mod store;

pub mod conformance;

pub use duplex::{DuplexStream, StreamObserver, StreamReadiness, StreamStore};
pub use gate::{CancelToken, Cancelled, Gate};
#[cfg(feature = "runtime")]
pub use store::JoinReport;
pub use store::{
    outstanding_listing, parse_handle_path, Caller, HandleConfig, HandleCx, HandleProtocol,
    HandleStore, Opened, OwnerKey, Principal, DEFAULT_FAULTS, DEFAULT_HANDLES, DEFAULT_MAX_FAULTS,
    DEFAULT_MAX_HANDLES,
};
