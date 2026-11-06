//! Budgets, id scheme, ageing and supervision for a handle store, plus the
//! clock and id sources they need.

#[cfg(feature = "runtime")]
use std::time::Duration;

use structfs_core_store::Error;

#[cfg(feature = "runtime")]
use crate::OwnerHandle;

// ── Clock ───────────────────────────────────────────────────────────────

/// A point in time for handle and fault ageing. Ageing needs Tokio's clock,
/// so without the `runtime` feature there are no deadlines at all.
#[cfg(feature = "runtime")]
pub(in crate::handles) type Deadline = tokio::time::Instant;
#[cfg(not(feature = "runtime"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::handles) enum Deadline {}

pub(super) fn now() -> Option<Deadline> {
    #[cfg(feature = "runtime")]
    {
        Some(tokio::time::Instant::now())
    }
    #[cfg(not(feature = "runtime"))]
    {
        None
    }
}

pub(in crate::handles) fn is_expired(at: Option<Deadline>, now: Option<Deadline>) -> bool {
    matches!((at, now), (Some(at), Some(now)) if at <= now)
}

/// A random handle id from the operating system's CSPRNG.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub(super) fn random_id() -> Result<u64, Error> {
    getrandom::u64().map_err(|e| Error::store("handle", "id", format!("no randomness: {e}")))
}

/// `wasm32-unknown-unknown` has no platform randomness source that works
/// without embedder configuration, so a store configured for random ids
/// refuses to open handles there rather than mint guessable ones.
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub(super) fn random_id() -> Result<u64, Error> {
    Err(Error::store(
        "handle",
        "id",
        "random handle ids need a platform randomness source, which wasm32-unknown-unknown lacks",
    ))
}

// ── Configuration ───────────────────────────────────────────────────────

/// Default for [`HandleConfig::handles`].
pub const DEFAULT_HANDLES: usize = 64;
/// Default for [`HandleConfig::max_handles`].
pub const DEFAULT_MAX_HANDLES: usize = 1024;
/// Default for [`HandleConfig::faults`].
pub const DEFAULT_FAULTS: usize = 64;
/// Default for [`HandleConfig::max_faults`].
pub const DEFAULT_MAX_FAULTS: usize = 256;

/// Budgets, id scheme and supervision for a [`HandleStore`](super::HandleStore).
///
/// Budgets are counted per **scope** — a [`Principal`](super::Principal)'s
/// scope, such as one state view — across every owner bound to it, so one
/// grant shared by many owners holds no more than one grant's budget.
/// Visibility and release stay per principal (scope plus owner).
///
/// Every store is bounded: the defaults are [`DEFAULT_HANDLES`] live handles
/// per scope, [`DEFAULT_MAX_HANDLES`] across the store, [`DEFAULT_FAULTS`]
/// faults per scope and [`DEFAULT_MAX_FAULTS`] across the store. Pass
/// `usize::MAX` to a setter to lift a bound deliberately.
///
/// `#[non_exhaustive]`: start from [`HandleConfig::default`] and narrow it
/// with the `with_*` setters.
#[derive(Clone)]
#[non_exhaustive]
pub struct HandleConfig {
    /// Live handles one scope may hold, across all of its owners. Default:
    /// [`DEFAULT_HANDLES`].
    pub handles: usize,
    /// Live handles across every scope together. Default:
    /// [`DEFAULT_MAX_HANDLES`].
    pub max_handles: usize,
    /// Faults one scope may hold; past this the scope's own oldest is
    /// dropped. Default: [`DEFAULT_FAULTS`].
    pub faults: usize,
    /// Faults across every scope; past this the oldest fault of the scope
    /// holding the most is dropped — never one from a scope holding fewer
    /// than the inserting scope, and the inserting scope's own on a tie.
    /// Default: [`DEFAULT_MAX_FAULTS`].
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
            handles: DEFAULT_HANDLES,
            max_handles: DEFAULT_MAX_HANDLES,
            faults: DEFAULT_FAULTS,
            max_faults: DEFAULT_MAX_FAULTS,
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
    /// Live handles admitted at once for one scope, across its owners.
    pub fn with_handles(mut self, handles: usize) -> Self {
        self.handles = handles;
        self
    }
    /// Live handles admitted at once across all scopes.
    pub fn with_max_handles(mut self, handles: usize) -> Self {
        self.max_handles = handles;
        self
    }
    /// Faults retained for one scope, across its owners.
    pub fn with_faults(mut self, faults: usize) -> Self {
        self.faults = faults;
        self
    }
    /// Faults retained across all scopes.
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

    /// When something stamped now ages out, if this store ages handles.
    pub(super) fn expiry(&self) -> Option<Deadline> {
        #[cfg(feature = "runtime")]
        {
            self.max_age
                .and_then(|age| tokio::time::Instant::now().checked_add(age))
        }
        #[cfg(not(feature = "runtime"))]
        {
            None
        }
    }
}
