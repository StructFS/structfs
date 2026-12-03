//! Calls, providers and scoped routing (the `runtime` feature).
use crate::handles::CancelToken;
use crate::{CallBudget, OwnerHandle, Registration, ResourceKind};
use std::time::Instant;
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use structfs_core_store::{DetachedFuture, Error, Path, Record};
use tracing::Instrument;

/// Now, on Tokio's clock, as a `std::time::Instant`: the clock every public
/// deadline (`CallContext::deadline`, the runtime's `ExecutionPolicy` and
/// `ExecutionScope`) is built and checked on, and waited for. It is
/// `std::time::Instant::now()` unless a test has paused Tokio's clock
/// (`test-util`), when it is the virtual now — so a deadline built, checked
/// and slept on stays on one clock either way.
pub fn now() -> Instant {
    tokio::time::Instant::now().into_std()
}

/// A shared reservation. Work that outlives the caller must retain a clone.
///
/// The payload is never read: the whole point is that the reservation's
/// `Drop` does not run while any clone of this lease is alive.
#[derive(Clone)]
pub struct Lease(#[allow(dead_code)] Arc<dyn Send + Sync>);
impl Lease {
    pub fn new<T: Send + Sync + 'static>(reservation: T) -> Self {
        Self(Arc::new(reservation))
    }
}
impl Default for Lease {
    fn default() -> Self {
        Self::new(())
    }
}
/// Diagnostic identities for calls, owners and owner resources.
///
/// One counter serves every space deliberately: ids are never compared across
/// spaces, and a single sequence makes a call id and the resource ids it
/// created sort together in a log. None is authority — owner identity for
/// handle confinement and client binding is [`OwnerHandle::key`], which has
/// its own non-saturating counter.
static NEXT: AtomicU64 = AtomicU64::new(1);
pub(crate) fn next_id() -> u64 {
    // Saturating rather than panicking: an exhausted diagnostic counter is not
    // a reason to kill a running host. At 2^64 ids the only consequence is
    // that later ids repeat the last value in traces.
    NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
        Some(n.saturating_add(1))
    })
    .unwrap_or(u64::MAX)
}

/// Cancel a call's token unless the guard is defused first.
///
/// Dropping a pending call must signal cancellation so the provider can stop.
/// Completing one must not: a provider that hands back a handle whose
/// lifetime outlives the call would see it revoked the instant the call
/// returned.
struct CancelOnDrop {
    token: CancelToken,
    armed: bool,
}
impl CancelOnDrop {
    fn new(token: CancelToken) -> Self {
        Self { token, armed: true }
    }
    /// The call produced a result; cancellation is no longer warranted.
    fn defuse(mut self) {
        self.armed = false;
    }
}
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.token.cancel();
        }
    }
}

/// A future that resolves when `deadline` passes, or never if there is none.
async fn expire_at(deadline: Option<Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(tokio::time::Instant::from_std(d)).await,
        None => std::future::pending().await,
    }
}

/// Metadata and cancellation for one request. Identity is diagnostic, not authority.
#[derive(Clone)]
#[non_exhaustive]
pub struct CallContext {
    pub request_id: u64,
    pub cancellation: CancelToken,
    /// Absolute deadline: a `std::time::Instant` on Tokio's clock (the same
    /// as `std`'s unless a test pauses it). Build one from [`now`].
    pub deadline: Option<Instant>,
    lease: Lease,
    owner: Option<OwnerHandle>,
}
impl Default for CallContext {
    fn default() -> Self {
        Self {
            request_id: next_id(),
            cancellation: CancelToken::new(),
            deadline: None,
            lease: Lease::default(),
            owner: None,
        }
    }
}
impl CallContext {
    /// The explicit owner selected by an owned provider boundary.
    pub fn owner(&self) -> Option<&OwnerHandle> {
        self.owner.as_ref()
    }
    pub fn with_timeout(mut self, timeout: Duration) -> Result<Self, Error> {
        self.deadline = Some(
            now()
                .checked_add(timeout)
                .ok_or_else(|| Error::deadline_exceeded("deadline cannot be represented"))?,
        );
        Ok(self)
    }
    /// Retain the call's accounting across a noninterruptible operation.
    pub fn lease(&self) -> Lease {
        self.lease.clone()
    }
    pub fn ensure_active(&self) -> Result<(), Error> {
        if self.cancellation.is_cancelled() {
            return Err(Error::cancelled("service call cancelled"));
        }
        if self.deadline.is_some_and(|d| d <= now()) {
            return Err(Error::deadline_exceeded("service call deadline"));
        }
        Ok(())
    }
}
/// Providers receive paths in their own namespace.
#[non_exhaustive]
pub enum Operation {
    Read(Path),
    Write(Path, Record),
}
impl Operation {
    pub fn path(&self) -> &Path {
        match self {
            Self::Read(p) | Self::Write(p, _) => p,
        }
    }
    pub fn data(&self) -> Option<&Record> {
        match self {
            Self::Read(_) => None,
            Self::Write(_, r) => Some(r),
        }
    }
}
#[non_exhaustive]
pub enum Response {
    Read(Option<Record>),
    Written(Path),
}
/// A native provider; dispatch constructs its future promptly without waiting for I/O.
pub trait Service: Send + Sync + 'static {
    fn call(&self, context: CallContext, operation: Operation) -> DetachedFuture<Response>;
}
/// Admission happens once before provider dispatch. Implementations may layer budgets.
pub trait Admission: Send + Sync + 'static {
    fn acquire(&self, path: &Path, data: Option<&Record>) -> Result<Lease, Error>;
}
/// Charge every call on a mount to one key of a shared [`CallBudget`].
#[non_exhaustive]
pub struct BudgetAdmission<I: Clone + Eq + std::hash::Hash + Send + Sync + 'static = String> {
    pub budget: Arc<CallBudget<I>>,
    pub key: I,
}
impl<I: Clone + Eq + std::hash::Hash + Send + Sync + 'static> BudgetAdmission<I> {
    pub fn new(budget: Arc<CallBudget<I>>, key: impl Into<I>) -> Self {
        Self {
            budget,
            key: key.into(),
        }
    }
}
impl<I: Clone + Eq + std::hash::Hash + Send + Sync + 'static> Admission for BudgetAdmission<I> {
    fn acquire(&self, p: &Path, d: Option<&Record>) -> Result<Lease, Error> {
        self.budget.acquire_record(&self.key, p, d)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Permissions {
    pub read: bool,
    pub write: bool,
}
impl Permissions {
    pub const READ_WRITE: Self = Self {
        read: true,
        write: true,
    };
    pub const READ_ONLY: Self = Self {
        read: true,
        write: false,
    };
    fn intersect(self, other: Self) -> Self {
        Self {
            read: self.read && other.read,
            write: self.write && other.write,
        }
    }
}
/// Immutable, longest-component-prefix routing, also used by Featherweight wiring.
pub struct RouteTable<T> {
    entries: Vec<(Path, T)>,
}
impl<T> RouteTable<T> {
    /// Equal prefixes retain input order; the first wins. Router rejects duplicates.
    pub fn new(mut entries: Vec<(Path, T)>) -> Self {
        entries.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
        Self { entries }
    }
    pub fn resolve(&self, path: &Path) -> Option<(&T, Path, &Path)> {
        self.entries
            .iter()
            .find_map(|(p, t)| path.strip_prefix(p).map(|r| (t, r, p)))
    }
    pub fn entries(&self) -> impl Iterator<Item = (&Path, &T)> {
        self.entries.iter().map(|(p, t)| (p, t))
    }
    pub fn prefixes(&self) -> impl Iterator<Item = &Path> {
        self.entries.iter().map(|(p, _)| p)
    }
}
/// One grant from a caller-visible prefix into a provider subtree.
#[non_exhaustive]
pub struct Mount {
    pub prefix: Path,
    pub base: Path,
    pub permissions: Permissions,
    pub service: Arc<dyn Service>,
    pub admission: Arc<dyn Admission>,
}
impl Mount {
    pub fn new(
        prefix: Path,
        base: Path,
        service: Arc<dyn Service>,
        admission: Arc<dyn Admission>,
    ) -> Self {
        Self {
            prefix,
            base,
            permissions: Permissions::READ_WRITE,
            service,
            admission,
        }
    }
}
pub struct Router {
    routes: std::sync::RwLock<RouteTable<Arc<Mount>>>,
}
impl Router {
    /// Wrap the result in `Arc` to obtain clients or register owned mounts.
    pub fn new(mounts: Vec<Mount>) -> Result<Self, Error> {
        let mut seen = std::collections::BTreeSet::new();
        for m in &mounts {
            if !seen.insert(m.prefix.clone()) {
                return Err(Error::conflict("duplicate service mount"));
            }
        }
        Ok(Self {
            routes: std::sync::RwLock::new(RouteTable::new(
                mounts
                    .into_iter()
                    .map(|m| (m.prefix.clone(), Arc::new(m)))
                    .collect(),
            )),
        })
    }
    /// [`Router::new`], already shared — the usual next step.
    pub fn shared(mounts: Vec<Mount>) -> Result<Arc<Self>, Error> {
        Self::new(mounts).map(Arc::new)
    }
    pub fn client(self: &Arc<Self>) -> Client {
        Client {
            router: self.clone(),
            base: structfs_core_store::path!(""),
            permissions: Permissions::READ_WRITE,
            context: None,
            owners: Vec::new(),
        }
    }
    /// Install an owned mount. Revocation is immediate; removal and cleanup are
    /// supervised. Equal prefixes must be removed before registering a replacement.
    pub fn register(
        self: &Arc<Self>,
        owner: &OwnerHandle,
        mut mount: Mount,
    ) -> Result<Registration, Error> {
        let mut routes = self.routes.write().unwrap_or_else(|e| e.into_inner());
        if routes.prefixes().any(|p| p == &mount.prefix) {
            return Err(Error::conflict("duplicate service mount"));
        }
        let router = Arc::downgrade(self);
        let prefix = mount.prefix.clone();
        let registration = owner.register(ResourceKind::Registration, 0, move || async move {
            if let Some(router) = router.upgrade() {
                router
                    .routes
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .entries
                    .retain(|(p, _)| p != &prefix);
            }
            Ok(())
        })?;
        mount.service = Arc::new(OwnedService {
            owner: owner.clone(),
            service: mount.service,
            revoked: registration.cancellation(),
        });
        routes.entries.push((mount.prefix.clone(), Arc::new(mount)));
        routes
            .entries
            .sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
        Ok(registration)
    }
}
/// Cloneable capability handle. Scoping and permissions can only be attenuated.
///
/// Calls are lazy, including through shared and detached traits: dropping an
/// unpolled future dispatches nothing. Polling resolves the route and acquires
/// admission before invoking the provider, whose contract defines acceptance.
/// Dropping a pending call signals its cancellation token and drops the provider
/// future; it does not roll back effects. Providers that retain work must retain
/// the context lease until that work finishes (as the blocking adapter does).
#[derive(Clone)]
pub struct Client {
    router: Arc<Router>,
    base: Path,
    permissions: Permissions,
    context: Option<CallContext>,
    owners: Vec<OwnerHandle>,
}
impl Client {
    /// Bind calls to an additional lifetime. Cloning, scoping, or replacing
    /// metadata cannot remove an existing owner constraint.
    pub fn owned_by(&self, owner: &OwnerHandle) -> Self {
        let mut client = self.clone();
        if !client.owners.iter().any(|o| o.key() == owner.key()) {
            client.owners.push(owner.clone());
        }
        client
    }
    pub fn scoped(&self, base: &Path, permissions: Permissions) -> Self {
        Self {
            base: self.base.join(base),
            permissions: self.permissions.intersect(permissions),
            ..self.clone()
        }
    }
    pub fn with_context(&self, context: CallContext) -> Self {
        Self {
            context: Some(context),
            ..self.clone()
        }
    }
    /// Read through the router. A provider that answers a read with a write
    /// response is broken; that is reported as a `Store` error here, the one
    /// place a read response is checked.
    pub async fn read(&self, path: &Path) -> Result<Option<Record>, Error> {
        match self.call(Operation::Read(path.clone())).await? {
            Response::Read(r) => Ok(r),
            _ => Err(Error::store(
                "service",
                "read",
                "provider returned a write response",
            )),
        }
    }
    /// Write through the router. A provider that answers a write with a read
    /// response is broken; that is reported as a `Store` error here, the one
    /// place a write response is checked.
    pub async fn write(&self, path: &Path, data: Record) -> Result<Path, Error> {
        match self.call(Operation::Write(path.clone(), data)).await? {
            Response::Written(p) => Ok(p),
            _ => Err(Error::store(
                "service",
                "write",
                "provider returned a read response",
            )),
        }
    }
    /// Resolve the route, check permissions and acquire admission. Everything
    /// before the provider sees the call.
    fn admit(&self, operation: &Operation) -> Result<Admitted, Error> {
        let is_read = matches!(operation, Operation::Read(_));
        let absolute = self.base.join(operation.path());
        let resolved = self
            .router
            .routes
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .resolve(&absolute)
            .map(|(m, r, p)| (m.clone(), r, p.clone()));
        let (mount, relative, prefix) = resolved.ok_or_else(|| {
            Error::permission_denied(format!(
                "path is not wired into this namespace: {}",
                operation.path()
            ))
        })?;
        let permissions = self.permissions.intersect(mount.permissions);
        if !(if is_read {
            permissions.read
        } else {
            permissions.write
        }) {
            return Err(Error::permission_denied("operation is not granted"));
        }
        let mapped = mount.base.join(&relative);
        let lease = mount.admission.acquire(&mapped, operation.data())?;
        Ok(Admitted {
            mount,
            prefix,
            mapped,
            lease,
            is_read,
        })
    }

    /// Translate a provider's write result back into this client's namespace,
    /// refusing anything that escaped either the grant or the client scope.
    fn project(&self, admitted: &Admitted, path: Path) -> Result<Path, Error> {
        let relative = path
            .strip_prefix(&admitted.mount.base)
            .ok_or_else(|| Error::permission_denied("provider result escaped grant"))?;
        admitted
            .prefix
            .join(&relative)
            .strip_prefix(&self.base)
            .ok_or_else(|| Error::permission_denied("provider result escaped client scope"))
    }

    async fn call(&self, operation: Operation) -> Result<Response, Error> {
        let parent = self.context.clone().unwrap_or_default();
        parent.ensure_active()?;
        for owner in &self.owners {
            owner.ensure_open()?;
        }
        let admitted = self.admit(&operation)?;
        parent.ensure_active()?;
        let cancellation = CancelToken::new();
        // Armed while the call is pending; defused once it produces a result,
        // so a handle the provider returns is not revoked on the way out.
        let guard = CancelOnDrop::new(cancellation.clone());
        let _reservation = admitted.lease.clone();
        let context = CallContext {
            cancellation,
            lease: admitted.lease.clone(),
            ..parent.clone()
        };
        let op = match operation {
            Operation::Read(_) => Operation::Read(admitted.mapped.clone()),
            Operation::Write(_, data) => Operation::Write(admitted.mapped.clone(), data),
        };
        let mut service = admitted.mount.service.clone();
        for owner in self.owners.iter().rev() {
            service = owner.service(service);
        }
        let future = service.call(context, op);
        let is_read = admitted.is_read;
        let span = tracing::info_span!(
            "structfs.call",
            request_id = parent.request_id,
            mount = %admitted.prefix,
            operation = if is_read { "read" } else { "write" },
        );
        // One timer for the whole call. `OwnedService` re-races the same
        // deadline for the owner's own reasons; this is the client's copy and
        // there is exactly one of it.
        let result = async {
            tokio::select! { biased;
                _ = parent.cancellation.cancelled() => Err(Error::cancelled("service call cancelled")),
                _ = expire_at(parent.deadline) => Err(Error::deadline_exceeded("service call deadline")),
                result = future => result,
            }
        }
        .instrument(span)
        .await?;
        guard.defuse();
        // Only a write's result is a path to project; `read`/`write` check
        // that the response kind matches the operation.
        match result {
            Response::Written(path) if !is_read => {
                Ok(Response::Written(self.project(&admitted, path)?))
            }
            response => Ok(response),
        }
    }
}
/// A routed, permitted, admitted call, one step before dispatch.
struct Admitted {
    mount: Arc<Mount>,
    prefix: Path,
    mapped: Path,
    lease: Lease,
    is_read: bool,
}

/// Apply an explicit lifetime to a provider, including Featherweight imports
/// passed through `service_host_store`. In-flight blocking work retains both
/// admission and ownership through the context lease.
struct OwnedService {
    owner: OwnerHandle,
    service: Arc<dyn Service>,
    revoked: CancelToken,
}
impl OwnerHandle {
    pub fn service(&self, service: Arc<dyn Service>) -> Arc<dyn Service> {
        Arc::new(OwnedService {
            owner: self.clone(),
            service,
            revoked: CancelToken::new(),
        })
    }
}
impl Service for OwnedService {
    fn call(&self, mut context: CallContext, operation: Operation) -> DetachedFuture<Response> {
        let owner = self.owner.clone();
        let service = self.service.clone();
        let revoked = self.revoked.clone();
        Box::pin(async move {
            if revoked.is_cancelled() {
                return Err(Error::cancelled("registration revoked"));
            }
            context.ensure_active()?;
            let reservation = owner.track(ResourceKind::Provider, 0)?;
            context.lease = Lease::new((context.lease(), reservation));
            if context.owner.is_none() {
                context.owner = Some(owner.clone());
            }
            let _lease = context.lease();
            let cancellation = owner.cancellation();
            let parent_cancel = context.cancellation.clone();
            let call_cancel = CancelToken::new();
            context.cancellation = call_cancel.clone();
            let deadline = context.deadline;
            let guard = CancelOnDrop::new(call_cancel);
            owner.ensure_open()?;
            let future = service.call(context, operation);
            let result = tokio::select! { biased;
                _ = revoked.cancelled() => Err(Error::cancelled("registration revoked")),
                _ = cancellation.cancelled() => Err(Error::cancelled("owner closed")),
                _ = parent_cancel.cancelled() => Err(Error::cancelled("service call cancelled")),
                _ = expire_at(deadline) => Err(Error::deadline_exceeded("service call deadline")),
                result = future => result,
            };
            if result.is_ok() {
                guard.defuse();
            }
            result
        })
    }
}

impl structfs_core_store::SharedReader for Client {
    fn read_shared(&self, path: Path) -> structfs_core_store::DetachedFuture<Option<Record>> {
        let client = self.clone();
        Box::pin(async move { Client::read(&client, &path).await })
    }
}
impl structfs_core_store::SharedWriter for Client {
    fn write_shared(
        &self,
        path: Path,
        record: Record,
    ) -> structfs_core_store::DetachedFuture<Path> {
        let client = self.clone();
        Box::pin(async move { Client::write(&client, &path, record).await })
    }
}
