//! Who a handle answers to, and the budget its scope is charged against.

use std::any::Any;
use std::sync::Arc;

use structfs_core_store::Error;

#[cfg(feature = "runtime")]
use crate::{CallContext, OwnerHandle};

use super::config::{now, HandleConfig};
use super::table::{Slot, Table};

/// The identity of an owner, as a [`Principal`] carries it.
///
/// Unlike an owner's diagnostic `OwnerHandle::id`, a key is
/// authority: two owners never share one. Keys come from a dedicated counter
/// that refuses to wrap or saturate — minting fails (and so does creating the
/// owner) once it is exhausted — so a key can never alias another owner's.
/// Obtain one from `OwnerHandle::key` (with `runtime`); there is no other
/// public constructor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OwnerKey(u64);

/// Owners exist only with `runtime`; tests mint keys without one.
#[cfg(any(feature = "runtime", test))]
static NEXT_OWNER_KEY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[cfg(any(feature = "runtime", test))]
impl OwnerKey {
    /// A key no owner has had before.
    pub(crate) fn mint() -> Result<Self, Error> {
        use std::sync::atomic::Ordering;
        NEXT_OWNER_KEY
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map(Self)
            .map_err(|_| Error::resource_limit("owner identities exhausted"))
    }
}

/// Who a handle answers to.
///
/// A principal is a `scope` (for example a state view: one per grant) plus,
/// when the call was bound to an owner, that owner's [`OwnerKey`]. Two scopes
/// are different principals even when they grant the same subtree, and so
/// are two owners in one scope.
///
/// Visibility and release are per principal; budgets are per scope (see
/// [`HandleConfig`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Principal {
    scope: u64,
    owner: Option<OwnerKey>,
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

    /// The same scope, bound to the owner whose key is `owner`.
    pub const fn with_owner(self, owner: OwnerKey) -> Self {
        Self {
            scope: self.scope,
            owner: Some(owner),
        }
    }

    pub const fn scope(&self) -> u64 {
        self.scope
    }

    pub const fn owner(&self) -> Option<OwnerKey> {
        self.owner
    }
}

/// The caller of one handle-store operation: its [`Principal`], the grant it
/// arrived through, and (with `runtime`) its call context.
///
/// The grant is provider-defined — a state view puts its subtree and
/// permissions there — and reaches the protocol through
/// [`HandleCx::caller`](super::HandleCx::caller).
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
            principal = principal.with_owner(owner.key());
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
    pub(super) fn owner(&self) -> Option<&OwnerHandle> {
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

/// Refuse an admission that would exceed `principal`'s scope budget or the
/// store-wide live-handle budget.
///
/// Every owner in a scope draws on the scope's one budget, so a grant shared
/// by many owners cannot hold more than `handles`, nor crowd other scopes out
/// of `max_handles` beyond that. Opens in progress count; released, expired
/// and faulted ones do not.
pub(super) fn check_budget<H>(
    config: &HandleConfig,
    table: &Table<H>,
    principal: &Principal,
) -> Result<(), Error> {
    if config.handles == usize::MAX && config.max_handles == usize::MAX {
        return Ok(());
    }
    let now = now();
    let (mut scope, mut all) = (0usize, 0usize);
    for slot in table.slots.values() {
        let holder = match slot {
            Slot::Opening(p) => p,
            Slot::Live(live) if live.is_live(now) => &live.principal,
            _ => continue,
        };
        all += 1;
        if holder.scope == principal.scope {
            scope += 1;
        }
    }
    if scope >= config.handles {
        return Err(Error::overloaded("handle limit for this scope"));
    }
    if all >= config.max_handles {
        return Err(Error::overloaded("handle limit"));
    }
    Ok(())
}
