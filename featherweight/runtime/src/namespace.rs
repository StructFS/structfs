//! Per-block namespaces
//! ([spec 03](https://github.com/StructFS/structfs/blob/main/isotope/spec/03-namespaces.md)).
//!
//! A block's namespace is its complete view of the world: `iso/` is the
//! runtime, everything else is wired by the assembly. Paths are rewritten
//! component-wise at mount boundaries in both directions — targets see
//! paths relative to their root, and write result paths come back
//! expressed in the caller's namespace.

use std::sync::Arc;

use structfs_core_store::{path, Error, Path, Reader, Record, Shared, Store, Value, Writer};

use crate::block::{BlockCell, BlockView};
use crate::iso::IsoSurface;
use crate::meta::{Class, MetaLens};
use crate::runtime::RtCtx;
use crate::session::SessionLog;
use crate::transcript::BlockTranscript;

/// One block's line into the session log: the log plus the identity
/// entries are witnessed under.
pub(crate) struct SessionWitness {
    pub(crate) log: Arc<SessionLog>,
    pub(crate) block: String,
}

/// A shared host-side store (config, imports, transcripts, session logs).
///
/// Construct one with [`host_store`], [`async_host_store`], or
/// [`service_host_store`]. The runtime only ever drives it asynchronously:
/// synchronous providers run on the blocking pool, detached providers
/// release their lock before awaiting, and services are called directly.
///
/// `meta` is a convention, not a reserved name: a store may hold a user key
/// called `meta`, or turn every read into real I/O. So the runtime reads a
/// store's descriptors (its meta lens, `docs/patterns/meta.md`) only when
/// the host says the store serves one ([`HostStore::with_meta_lens`]); a
/// store without the flag declares nothing — its operations are recorded
/// whole, and it offers no watch targets.
#[derive(Clone)]
pub struct HostStore {
    pub(crate) inner: HostInner,
    /// The host vouches that `meta` and `meta/{path}` are this store's
    /// descriptors.
    pub(crate) meta_lens: bool,
    /// Which writes through it are not effects a checkpoint lists (spec
    /// 16, *Sinks*): a management store's writes on the writer's own
    /// instance. Asked with the path beneath the mount, from the writing
    /// Block's task.
    pub(crate) sink_writes: Option<SinkWrites>,
}

/// Whether a write to a path beneath a host mount is a sink write.
pub(crate) type SinkWrites = Arc<dyn Fn(&Path) -> bool + Send + Sync>;

impl HostStore {
    pub(crate) fn from_inner(inner: HostInner) -> Self {
        Self {
            inner,
            meta_lens: false,
            sink_writes: None,
        }
    }

    /// The same store, whose writes `sink` picks are no effects.
    pub(crate) fn with_sink_writes(mut self, sink: SinkWrites) -> Self {
        self.sink_writes = Some(sink);
        self
    }

    /// Declare that this store serves a meta lens: `meta` reads as a map of
    /// descriptors and `meta/{path}` as the descriptor of `path`. The
    /// runtime then obeys those descriptors — a path declaring `blocking`
    /// and not `consuming` is a watch target (spec 09), and a path's `class`
    /// decides how a transcript records it (spec 12). For an instanced
    /// import, every instance it makes inherits the flag.
    pub fn with_meta_lens(mut self) -> Self {
        self.meta_lens = true;
        self
    }
}

#[derive(Clone)]
pub(crate) enum HostInner {
    /// Context-aware native service, dispatched by the shared router.
    Service(Arc<dyn structfs_service::Service>),
    /// Synchronous providers execute on the blocking pool per operation.
    Sync(Shared<Box<dyn Store>>),
    /// Detached providers release their lock before awaiting I/O.
    Async(Arc<std::sync::Mutex<Box<dyn structfs_core_store::DetachedStore>>>),
    /// Delegation routes asynchronously, including grants of grants.
    Grant(Arc<GrantStore>),
    /// A detached provider that carries a block across a seek handoff.
    Resumable(DetachedHost, Arc<dyn SeekResume>),
    /// An import made per block: instanced when it is wired, never called.
    Instanced(Arc<ImportInstancer>),
}

type DetachedHost = Arc<std::sync::Mutex<Box<dyn structfs_core_store::DetachedStore>>>;

/// Makes one block's instance of an instanced import
/// ([`instanced_host_store_in`]).
pub type ImportInstancer =
    dyn Fn(&ImportInstance<'_>) -> std::result::Result<HostStore, Error> + Send + Sync;

/// The block an instanced import is asked to make a view for.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct ImportInstance<'a> {
    /// The block's name in its assembly.
    pub block: &'a str,
    /// Its assembly-scoped transcript key (`app/svc/web`, `app/web#2` for
    /// a later instantiation of the same block).
    pub key: &'a str,
    /// The assembly instance (a root instantiation, its nested assemblies
    /// included) the block belongs to: the same for every block of it,
    /// unique in the process, minted in instantiation order. Unlike a
    /// key's `#n` count, which counts each block apart, it names one
    /// instance.
    pub instance: u64,
}

/// [`instanced_host_store`], told each block's instance too
/// ([`ImportInstance`]).
pub fn instanced_host_store_in(
    instance: impl Fn(&ImportInstance<'_>) -> std::result::Result<HostStore, Error>
        + Send
        + Sync
        + 'static,
) -> HostStore {
    HostStore::from_inner(HostInner::Instanced(Arc::new(instance)))
}

/// An import instanced per block ([`instanced_host_store`]): each block
/// wired to it — in this assembly or, through import bindings, in a nested
/// one — gets the store `instance(name, key)` makes for it, so a provider
/// can give every block its own view (its own handles, its own name) of
/// one shared resource. A block wired to it at several prefixes gets one
/// instance, mounted at each. A block wired to an instanced import starts
/// eagerly with its assembly: peers may reach it through the provider,
/// which the runtime's lazy startup cannot see.
///
/// Spawn-time grants of such a mount hand the child a slice of the
/// spawner's own instance.
pub fn instanced_host_store(
    instance: impl Fn(&str, &str) -> std::result::Result<HostStore, Error> + Send + Sync + 'static,
) -> HostStore {
    instanced_host_store_in(move |made: &ImportInstance<'_>| instance(made.block, made.key))
}

/// One operation a seek's replayed prefix made beneath a resumable mount,
/// with the path relative to the mount and the answer the transcript gave
/// (a write's acknowledgement relative to the mount too, as the provider
/// answered it; an error only as its message).
#[non_exhaustive]
pub enum Replayed<'a> {
    /// A read and its answer.
    Read {
        path: &'a Path,
        answer: &'a std::result::Result<Option<Record>, Error>,
    },
    /// A write, the payload the block wrote, and its acknowledgement.
    Write {
        path: &'a Path,
        data: &'a Record,
        answer: &'a std::result::Result<Path, Error>,
    },
}

/// A provider that can carry a block across a seek handoff
/// ([spec 12](https://github.com/StructFS/structfs/blob/main/isotope/spec/12-determinism.md)).
///
/// A seek refuses a prefix that wrote into a wired peer: the live world
/// would lack the effect. A resumable mount is the exception — its
/// provider takes responsibility for the gap. While the prefix replays it
/// is shown every operation the block made beneath the mount
/// ([`replayed`](Self::replayed)), payloads included (the transcript holds
/// only digests, but the replaying block writes them again); at the handoff,
/// before the block's first live operation, [`resume`](Self::resume)
/// reconciles the live provider with what the block believes. Under a
/// whole-run replay neither is called.
pub trait SeekResume: Send + Sync {
    /// One replayed operation beneath the mount, in order.
    fn replayed(&self, operation: Replayed<'_>);
    /// The prefix is done: reconcile before the block runs live. An error
    /// is logged; the block continues live either way.
    fn resume(&self) -> structfs_core_store::DetachedFuture<()>;
    /// The block this mount was instanced for ([`instanced_host_store`])
    /// stopped: release what it holds (its listeners, its host ports),
    /// whoever still holds the store. Called each time the block's run
    /// ends — live, replayed or sought — and only for an instance made for
    /// that block. A restarted block gets the same, emptied, store.
    fn stopped(&self) {}

    /// What a checkpoint holds of this mount (spec 16, *What a checkpoint
    /// holds*, `providers`), at a boundary of a held instance: a Value the
    /// provider defines — `{"profile": …, "state": …}` by convention — or
    /// `None` when it keeps nothing (the default).
    fn export(&self) -> structfs_core_store::DetachedFuture<Option<Value>> {
        Box::pin(async { Ok(None) })
    }

    /// A restored Block's mount takes back what [`Self::export`] captured,
    /// before the Block's first operation; [`Self::resume`] then reconciles
    /// it with the live world when the restored instance goes live. A
    /// provider that keeps nothing refuses (`conflict`), the default.
    fn import(&self, state: &Value) -> Result<(), Error> {
        let _ = state;
        Err(Error::conflict(
            "this resumable mount cannot take back a checkpoint's state",
        ))
    }

    /// Whether a restored Block wired to this mount can go live through
    /// it, whether or not it took a checkpoint's state back
    /// ([`Self::import`]): `true` (the
    /// default) for a provider that reconciles it with the live world. A
    /// mount that only holds the state for inspection answers `false`
    /// (spec 16, *Restoring*): its fork restores held and can be observed,
    /// stepped and checkpointed, but the mount holds it for good (listed
    /// at `<inst>/inert`): `paused false` is `conflict` naming the mount,
    /// other releases leave it held, and restoring it `running` is that
    /// `conflict`, before anything registers. Such a mount still keeps
    /// what [`Self::replayed`] shows it, so its [`Self::export`] is true
    /// to a fork that replayed.
    fn goes_live(&self) -> bool {
        true
    }
}

/// Mount a detached provider (as [`async_host_store`]) that resumes across
/// seek handoffs through `resume`.
pub fn resumable_host_store(
    store: impl structfs_core_store::DetachedStore + 'static,
    resume: Arc<dyn SeekResume>,
) -> HostStore {
    HostStore::from_inner(HostInner::Resumable(
        Arc::new(std::sync::Mutex::new(Box::new(store))),
        resume,
    ))
}

impl HostStore {
    /// This import as `block` (keyed `key`) mounts it: an instanced import
    /// makes the block's own instance (with the import's meta-lens flag, if
    /// it has one), any other store is itself.
    pub(crate) fn instance_for(
        &self,
        block: &str,
        key: &str,
        instance_id: u64,
    ) -> Result<(HostStore, bool), Error> {
        match &self.inner {
            HostInner::Instanced(instance) => {
                let mut made = instance(&ImportInstance {
                    block,
                    key,
                    instance: instance_id,
                })?;
                made.meta_lens |= self.meta_lens;
                Ok((made, true))
            }
            _ => Ok((self.clone(), false)),
        }
    }
}

impl HostStore {
    /// Read through the provider without blocking the calling task.
    pub async fn read(&self, from: &Path) -> Result<Option<Record>, Error> {
        let operation = structfs_service::Operation::Read(from.clone());
        match dispatch(self.inner.clone(), Default::default(), operation).await? {
            structfs_service::Response::Read(found) => Ok(found),
            _ => Err(Error::store("host", "read", "response kind mismatch")),
        }
    }

    /// Write through the provider without blocking the calling task.
    pub async fn write(&self, to: &Path, data: Record) -> Result<Path, Error> {
        let operation = structfs_service::Operation::Write(to.clone(), data);
        match dispatch(self.inner.clone(), Default::default(), operation).await? {
            structfs_service::Response::Written(path) => Ok(path),
            _ => Err(Error::store("host", "write", "response kind mismatch")),
        }
    }
}

/// One operation against a host provider — the single dispatch both
/// [`HostStore`]'s own methods and routed wiring use. Services are called
/// directly; synchronous providers run on the blocking pool as the calling
/// block (`crate::blocking`); detached providers release their lock
/// before awaiting; grants route through their delegated slice.
async fn dispatch(
    store: HostInner,
    context: structfs_service::CallContext,
    operation: structfs_service::Operation,
) -> Result<structfs_service::Response, Error> {
    use structfs_service::{Operation, Response};
    match store {
        HostInner::Service(service) => service.call(context, operation).await,
        HostInner::Sync(mut store) => crate::turnstile::blocking(move || {
            context.ensure_active()?;
            let _context = context;
            match operation {
                Operation::Read(p) => store.read(&p).map(Response::Read),
                Operation::Write(p, d) => store.write(&p, d).map(Response::Written),
                _ => Err(unsupported_operation()),
            }
        })
        .await
        .map_err(|e| Error::store("host", "blocking", e.to_string()))?,
        HostInner::Async(store) | HostInner::Resumable(store, _) => match operation {
            Operation::Read(p) => {
                let future = store
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .read_detached(&p);
                future.await.map(Response::Read)
            }
            Operation::Write(p, d) => {
                let future = store
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .write_detached(&p, d);
                future.await.map(Response::Written)
            }
            _ => Err(unsupported_operation()),
        },
        HostInner::Grant(grant) => match operation {
            Operation::Read(p) => grant.client().read(&p).await.map(Response::Read),
            Operation::Write(p, d) => grant.client().write(&p, d).await.map(Response::Written),
            _ => Err(unsupported_operation()),
        },
        HostInner::Instanced(_) => Err(Error::permission_denied(
            "an instanced import serves only the blocks it is wired into",
        )),
    }
}

/// Mount a concurrent async provider without holding its mutex across I/O.
/// Detached methods must return promptly; their futures do the waiting.
pub fn async_host_store(store: impl structfs_core_store::DetachedStore + 'static) -> HostStore {
    HostStore::from_inner(HostInner::Async(Arc::new(std::sync::Mutex::new(Box::new(
        store,
    )))))
}

/// Wrap a synchronous store as a [`HostStore`]. Its operations run on the
/// blocking pool, one at a time.
pub fn host_store(store: impl Store + 'static) -> HostStore {
    HostStore::from_inner(HostInner::Sync(Shared::new(
        Box::new(store) as Box<dyn Store>
    )))
}

/// Register a native service without implementing a Wasm driver.
pub fn service_host_store(service: Arc<dyn structfs_service::Service>) -> HostStore {
    HostStore::from_inner(HostInner::Service(service))
}

struct RoutedTarget {
    execution: Arc<RtCtx>,
    admission: Arc<RtCtx>,
    key: crate::block::BlockId,
    target: Target,
}
impl structfs_service::Admission for RoutedTarget {
    fn acquire(
        &self,
        path: &Path,
        data: Option<&Record>,
    ) -> Result<structfs_service::Lease, Error> {
        self.admission.admit_route(&self.key, path, data)
    }
}
impl structfs_service::Service for RoutedTarget {
    fn call(
        &self,
        context: structfs_service::CallContext,
        operation: structfs_service::Operation,
    ) -> structfs_core_store::DetachedFuture<structfs_service::Response> {
        use structfs_service::{Operation, Response};
        let target = self.target.clone();
        let ctx = self.execution.clone();
        Box::pin(async move {
            let _lease = context.lease();
            match target {
                Target::Block(cell) => match operation {
                    Operation::Read(p) => crate::protocol::decode_read_response(
                        ctx.call(&cell, "read", p, Value::Null, Some(context.lease()))
                            .await?,
                    )
                    .map(|r| Response::Read(r.map(Record::parsed))),
                    Operation::Write(p, r) => crate::protocol::decode_write_response(
                        ctx.call(
                            &cell,
                            "write",
                            p,
                            r.into_value(&structfs_core_store::NoCodec)?,
                            Some(context.lease()),
                        )
                        .await?,
                    )
                    .map(Response::Written),
                    _ => Err(unsupported_operation()),
                },
                // Grants were flattened by `routed_mount`; every host
                // provider shares the one dispatch.
                Target::Store(HostStore { inner, .. }) => dispatch(inner, context, operation).await,
            }
        })
    }
}
/// `structfs_service::Operation` is `#[non_exhaustive]`; a kind this runtime
/// has no wiring for is refused rather than silently mapped onto read/write.
fn unsupported_operation() -> Error {
    Error::invalid_argument("unsupported service operation kind")
}

/// What an observation turn may not do (spec 16, *Confined*).
fn not_observable() -> Error {
    Error::permission_denied("operation not permitted in an observation turn")
}
pub(crate) fn routed_mount(
    admission: Arc<RtCtx>,
    prefix: Path,
    mut base: Path,
    mut target: Target,
) -> structfs_service::Mount {
    let mut execution = admission.clone();
    while let Target::Store(HostStore {
        inner: HostInner::Grant(grant),
        ..
    }) = &target
    {
        base = grant.base.join(&base);
        execution = grant.ctx.clone();
        target = grant.target.clone();
    }
    let key = match &target {
        Target::Block(cell) => cell.admission_id.clone(),
        _ => crate::block::BlockId::new(),
    };
    let target = Arc::new(RoutedTarget {
        execution,
        admission,
        key,
        target,
    });
    structfs_service::Mount::new(prefix, base, target.clone(), target)
}

/// A wiring target: another block (via the server protocol) or a
/// host-side store.
#[derive(Clone)]
pub(crate) enum Target {
    /// Operations become server-protocol requests to this block.
    Block(Arc<BlockCell>),
    /// Operations go directly to a host store.
    Store(HostStore),
}

/// Longest-prefix, component-wise wiring table.
pub(crate) struct WiringTable {
    entries: structfs_service::RouteTable<Target>,
    /// The instances this block was made of instanced imports: its own,
    /// released when it stops.
    owned: Vec<HostStore>,
}
impl WiringTable {
    pub(crate) fn new(entries: Vec<(Path, Target)>) -> Self {
        Self {
            entries: structfs_service::RouteTable::new(entries),
            owned: Vec::new(),
        }
    }

    /// The same table, owning `instances` (made for this block alone).
    pub(crate) fn owning(mut self, instances: Vec<HostStore>) -> Self {
        self.owned = instances;
        self
    }

    /// The block stopped: tell every resumable instance it owned
    /// ([`SeekResume::stopped`]), so the provider releases what the block
    /// held — whoever still holds the store or a parked read on it.
    pub(crate) fn stopped(&self) {
        for store in &self.owned {
            if let HostInner::Resumable(_, resume) = &store.inner {
                resume.stopped();
            }
        }
    }
    pub(crate) fn resolve<'t>(&'t self, path: &Path) -> Option<(&'t Target, Path, &'t Path)> {
        self.entries.resolve(path)
    }
    pub(crate) fn prefixes(&self) -> impl Iterator<Item = &Path> {
        self.entries.prefixes()
    }

    /// The resumable mount `path` routes to, the path beneath it, and the
    /// mount's prefix.
    pub(crate) fn resumable(&self, path: &Path) -> Option<(Arc<dyn SeekResume>, Path, Path)> {
        match self.resolve(path)? {
            (
                Target::Store(HostStore {
                    inner: HostInner::Resumable(_, resume),
                    ..
                }),
                rest,
                prefix,
            ) => Some((resume.clone(), rest, prefix.clone())),
            _ => None,
        }
    }

    /// Whether a replayed write to `path` leaves the live world nothing
    /// missing at a seek's handoff: it went through a resumable mount
    /// (whose provider reconciles), or to a path its mount says is a sink
    /// (a management store's writes on the writer's own instance, spec 16,
    /// *Sinks*: "a seek past such a write is not refused for it").
    pub(crate) fn replay_safe(&self, path: &Path) -> bool {
        if self.resumable(path).is_some() {
            return true;
        }
        let Some(route) = self.lens_route(path) else {
            return false;
        };
        let Target::Store(host) = &route.target else {
            return false;
        };
        host.sink_writes
            .as_ref()
            .is_some_and(|sink| sink(&route.rest))
    }

    /// Where `path`'s descriptor lives: the store it finally reaches
    /// through any grants, and its path there (each grant's base joined
    /// in front), so the lens is read at `meta/<base>/<rest>` on that
    /// store — not at `<base>/meta/<rest>`, which a sub-tree grant's
    /// routing would produce.
    pub(crate) fn lens_route(&self, path: &Path) -> Option<LensRoute> {
        let (mut target, local, prefix) = self.resolve(path)?;
        let mut rest = local.clone();
        let mut execution = None;
        while let Target::Store(HostStore {
            inner: HostInner::Grant(grant),
            ..
        }) = target
        {
            rest = grant.base.join(&rest);
            execution = Some(grant.ctx.clone());
            target = &grant.target;
        }
        Some(LensRoute {
            prefix: prefix.clone(),
            target: target.clone(),
            local,
            rest,
            execution,
        })
    }

    /// Every resumable mount by the first prefix it is wired at, once each.
    pub(crate) fn resumable_mounts(&self) -> Vec<(Path, Arc<dyn SeekResume>)> {
        let mut found: Vec<(Path, Arc<dyn SeekResume>)> = Vec::new();
        for (prefix, target) in self.entries.entries() {
            if let Target::Store(HostStore {
                inner: HostInner::Resumable(_, resume),
                ..
            }) = target
            {
                if !found.iter().any(|(_, seen)| Arc::ptr_eq(seen, resume)) {
                    found.push((prefix.clone(), resume.clone()));
                }
            }
        }
        found
    }

    /// Every resumable mount, once each.
    fn resumes(&self) -> Vec<Arc<dyn SeekResume>> {
        let mut found: Vec<Arc<dyn SeekResume>> = Vec::new();
        for (_, target) in self.entries.entries() {
            if let Target::Store(HostStore {
                inner: HostInner::Resumable(_, resume),
                ..
            }) = target
            {
                if !found.iter().any(|seen| Arc::ptr_eq(seen, resume)) {
                    found.push(resume.clone());
                }
            }
        }
        found
    }
}

/// The store a namespace path finally reaches, for reading its meta lens
/// ([`WiringTable::lens_route`]).
pub(crate) struct LensRoute {
    /// The namespace mount the path is beneath.
    pub(crate) prefix: Path,
    /// The final target, past any grants.
    pub(crate) target: Target,
    /// The path beneath the namespace mount.
    pub(crate) local: Path,
    /// The path on the final target: `local` with every grant's base in
    /// front.
    pub(crate) rest: Path,
    /// The last grant's runtime context, if the route crossed one.
    pub(crate) execution: Option<Arc<RtCtx>>,
}

impl LensRoute {
    /// Whether the target serves a meta lens: a host store the host opted
    /// in ([`HostStore::with_meta_lens`]), or another block, which declares
    /// its own paths.
    pub(crate) fn lensed(&self) -> bool {
        match &self.target {
            Target::Block(_) => true,
            Target::Store(store) => store.meta_lens,
        }
    }

    /// Whether the target is a host store (not another block).
    pub(crate) fn to_host(&self) -> bool {
        matches!(self.target, Target::Store(_))
    }

    /// A client straight to the target, unrooted: `meta/...` is read at the
    /// store's own root.
    pub(crate) fn client(&self, admission: &Arc<RtCtx>) -> structfs_service::Client {
        let ctx = self.execution.clone().unwrap_or_else(|| admission.clone());
        structfs_service::Router::shared(vec![routed_mount(
            ctx,
            path!(""),
            path!(""),
            self.target.clone(),
        )])
        .expect("one route")
        .client()
    }
}

/// A slice of a namespace, packaged as a host store.
///
/// Operations join `base` and route to the captured target. This is how
/// spawn-time grants hand a child an attenuation of the spawner's
/// capabilities: the child mounts this store wherever its own definition
/// says, and can never see outside `base`.
pub(crate) struct GrantStore {
    ctx: Arc<RtCtx>,
    target: Target,
    base: Path,
}

impl GrantStore {
    pub(crate) fn new(ctx: Arc<RtCtx>, target: Target, base: Path) -> Self {
        Self { ctx, target, base }
    }

    fn client(&self) -> structfs_service::Client {
        structfs_service::Router::shared(vec![routed_mount(
            self.ctx.clone(),
            path!(""),
            self.base.clone(),
            self.target.clone(),
        )])
        .expect("one grant")
        .client()
    }
}

/// The call context every routed operation of a block carries: the
/// instance execution scope's deadline and cancellation, if any.
fn route_context(ctx: &RtCtx) -> structfs_service::CallContext {
    let mut context = structfs_service::CallContext::default();
    if let Some(scope) = ctx.execution_scope() {
        context.deadline = Some(scope.deadline());
        context.cancellation = scope.cancellation();
    }
    context
}

/// A held Block's one wake under `Simulation`: a shutdown request (which
/// releases every hold). It has no instant, so time never advances for it.
/// When a held Block may go on: a hold released, a step or a serve turn
/// due, a shutdown.
type HoldCheck = Arc<dyn Fn() -> bool + Send + Sync>;

/// A Block parked on a hold under `Simulation` (spec 16, *Turns Under
/// Determinism*, 6): what lets it go on is a management action, so it is
/// granted without a draw.
struct HoldWake(HoldCheck);

impl crate::turnstile::IdleWakes for HoldWake {
    fn urgent(&self) -> bool {
        (self.0)()
    }

    fn evaluate(&self) -> bool {
        false
    }

    fn next_span(&self) -> Option<i64> {
        // Held: the Block's timers and deadline are disarmed.
        None
    }

    fn fire_due(&self) {}
}

/// An idle Block's wakes under `Simulation`, and its instance becoming
/// held, which disarms them: that is a management action, granted without
/// a draw, checked before the wakes are.
struct IdleOrHeld {
    wakes: Arc<crate::iso::SimIdle>,
    held: HoldCheck,
}

impl crate::turnstile::IdleWakes for IdleOrHeld {
    fn urgent(&self) -> bool {
        (self.held)()
    }

    fn evaluate(&self) -> bool {
        self.wakes.evaluate()
    }

    fn next_span(&self) -> Option<i64> {
        self.wakes.next_span()
    }

    fn fire_due(&self) {
        self.wakes.fire_due()
    }
}

/// Where a turn-driven Block's next turn comes from.
pub(crate) enum NextTurn {
    /// Live: the host chooses the budget, and `woke` follows from the
    /// Block's scheduling state.
    Live,
    /// Replayed: the recorded turn line's budget, limits and `woke`.
    Recorded(crate::transcript::TurnInputs),
    /// The replayed transcript ends here, at a boundary: so did the
    /// recorded run.
    Ended,
}

/// A block's namespace. Async operations suspend without owning a thread.
///
/// A write may carry a raw record (`Record::raw(bytes, format)`): the
/// namespace decodes it in the format it names with the standard
/// transports (JSON, CBOR, FlexBuffers, tagged Value JSON) before any
/// store sees it. Any other format is `UnsupportedFormat`; bytes that do
/// not decode are the codec's decode error.
///
/// The synchronous [`Reader`]/[`Writer`] facade exists for native blocks,
/// which the runtime runs on the blocking pool; calling it from async code
/// panics, as any blocking bridge would.
pub struct Namespace {
    ctx: Arc<RtCtx>,
    iso: Arc<IsoSurface>,
    wiring: Arc<WiringTable>,
    routed: structfs_service::Client,
    /// The mounts' meta lenses, shared with the iso surface's watches.
    meta: Arc<MetaLens>,
    cell: Arc<BlockCell>,
    /// Transcripts (spec 12): every operation through this namespace is
    /// recorded to, or answered from, the block's transcript — by its
    /// path's determinism class.
    transcript: Option<BlockTranscript>,
    /// The session log (spec 12): a forensic witness of every
    /// operation's arrival order across the assembly. Observation-class:
    /// it answers nothing and never fails an operation.
    session: Option<SessionWitness>,
    /// A seek's prefix: the timers and watches it leaves armed, re-armed
    /// live at the handoff.
    prefix_arms: Option<crate::iso::PrefixArms>,
    /// A turn-driven Block's turn state (spec 16), shared with its `/iso`
    /// surface and its driver.
    turns: Option<Arc<crate::turn::Turns>>,
    /// The Block's `turn_stamp` at its latest import, set by the core
    /// binding (spec 16, *The stamp*).
    stamp: Arc<crate::turn::StampSlot>,
    /// The host mounts the Block has written through since its run began
    /// that are not resumable: a checkpoint's `effects` (spec 16, *What a
    /// checkpoint holds*), less those every write of which went to a sink.
    /// `None`: an effect for certain; otherwise the paths written that may
    /// be sinks, judged by their descriptors when a checkpoint is taken
    /// (an untranscribed run reads no meta of its own).
    written: std::collections::BTreeMap<Path, Option<std::collections::BTreeSet<Path>>>,
    /// A restored Block's mounts, timers and watches, taken back when it
    /// goes live ([`Self::go_live`]).
    restored: Option<Restored>,
    /// A restored Block's checkpoint state, until its driver applies it.
    plan: Option<RestoreOf>,
    /// The observation log (spec 16, *A separate witness*): what the
    /// Block's observation turns did, on its own timeline.
    observation_log: Option<SessionWitness>,
    /// A restored Block whose replay handed off at its `until`: its place
    /// in the transcript there, which a checkpoint taken before it runs a
    /// live turn holds as `cursor`. `None` once it has (its state is then
    /// no point of the transcript), or when the landing split a turn.
    landed_cursor: Option<u64>,
    /// [`Self::land`] decided `landed_cursor` already.
    landing_known: bool,
    /// The handle id of the instance whose recording a restored Block
    /// replays (its checkpoint's `instance`): a recorded management write
    /// by that handle was its own. `None` when not known (a seek), so no
    /// write by handle is.
    recorded_instance: Option<u64>,
    /// The clock advance a restored Block's checkpoint held pending, in
    /// ticks: the first replayed line carries it too, so a fast-forward
    /// past the replay counts it once, not twice.
    forward_credit: u64,
}

/// A restore, and one Block's state in it.
pub(crate) type RestoreOf = (
    Arc<crate::checkpoint::RestorePlan>,
    Arc<crate::checkpoint::BlockPlan>,
);

/// What a restored Block takes back when it goes live (spec 16,
/// *Restoring*, 4).
pub(crate) struct Restored {
    /// Each resumable mount's captured state, by its prefix.
    pub(crate) providers: Vec<(Path, Value)>,
    /// Its timers, watches, ids and terminal mode.
    pub(crate) arms: crate::iso::PrefixArms,
    /// It replayed on from its checkpoint and handed off (a restore's
    /// `replay` with `until`): every resumable mount reconciles with what
    /// the replay showed it, as at a seek's handoff, not only those the
    /// checkpoint held state of.
    pub(crate) replayed: bool,
}

/// What a checkpoint holds of a Block beyond its memory and globals.
pub(crate) struct NamespaceCapture {
    pub(crate) iso: Value,
    pub(crate) cursor: Option<u64>,
    pub(crate) providers: std::collections::BTreeMap<String, Value>,
    pub(crate) effects: Vec<String>,
}

impl Namespace {
    pub(crate) fn new(
        ctx: Arc<RtCtx>,
        iso: Arc<IsoSurface>,
        wiring: Arc<WiringTable>,
        provider_owner: structfs_service::OwnerHandle,
        cell: Arc<BlockCell>,
        transcript: Option<BlockTranscript>,
        session: Option<SessionWitness>,
    ) -> Self {
        let mut seen = std::collections::BTreeSet::new();
        let mounts = wiring
            .entries
            .entries()
            .filter(|(p, _)| seen.insert((*p).clone()))
            .map(|(p, t)| {
                let mut mount = routed_mount(ctx.clone(), p.clone(), path!(""), t.clone());
                mount.service = provider_owner.service(mount.service);
                mount
            })
            .collect();
        let routed = structfs_service::Router::shared(mounts)
            .expect("deduplicated wiring")
            .client();
        // Watches read through this same routing (spec 09): a watch has
        // exactly the authority a direct read of its path would. Meta
        // lenses are read through it too.
        let mode = match &transcript {
            Some(BlockTranscript::Recording { .. }) => crate::meta::Mode::Recording,
            Some(BlockTranscript::Replaying { .. }) => crate::meta::Mode::Replaying,
            _ => crate::meta::Mode::Live,
        };
        let meta = Arc::new(MetaLens::new(
            ctx.clone(),
            routed.clone(),
            route_context(&ctx),
            wiring.clone(),
            mode,
        ));
        iso.attach_watch_route(meta.clone());
        let prefix_arms = transcript
            .as_ref()
            .is_some_and(BlockTranscript::hands_off)
            .then(crate::iso::PrefixArms::default);
        let turns = iso.turns().cloned();
        Self {
            ctx,
            iso,
            wiring,
            routed,
            meta,
            cell,
            transcript,
            session,
            prefix_arms,
            turns,
            stamp: Arc::default(),
            written: std::collections::BTreeMap::new(),
            restored: None,
            plan: None,
            observation_log: None,
            landed_cursor: None,
            landing_known: false,
            recorded_instance: None,
            forward_credit: 0,
        }
    }

    /// Witness the Block's observation turns in `log` (spec 16, *A
    /// separate witness*).
    pub(crate) fn set_observation_log(&mut self, log: Option<SessionWitness>) {
        self.observation_log = log;
    }

    /// The Block returned idle: its wake set's time wakes are measured from
    /// now (fixed at once under the virtual clock).
    pub(crate) fn idle_returned(&self) {
        if let Some(turns) = &self.turns {
            turns.rearm_wake();
            self.iso.fix_wake(turns);
        }
    }

    /// This Block is restored from a checkpoint: its driver applies `plan`
    /// before its first turn.
    pub(crate) fn set_plan(&mut self, plan: RestoreOf) {
        self.plan = Some(plan);
    }

    /// The checkpoint state this Block is restored from, once.
    pub(crate) fn take_plan(&mut self) -> Option<RestoreOf> {
        self.plan.take()
    }

    /// A restored Block is about to apply its checkpoint: the runtime's
    /// test hook, when one is set, is awaited first.
    pub(crate) async fn before_restore(&self) {
        if let (Some(hook), true) = (self.ctx.restore_hook(), self.plan.is_some()) {
            let key = match self.cell.holds() {
                Some((_, key)) => key.clone(),
                None => self.cell.name.clone(),
            };
            hook(&key).await;
        }
    }

    /// What a checkpoint holds of this Block's namespace and `/iso`
    /// surface, read at a boundary of its held instance; nothing changes.
    pub(crate) async fn capture(&mut self) -> Result<NamespaceCapture, Error> {
        let pending = self
            .transcript
            .as_ref()
            .map_or(0, BlockTranscript::pending_advance);
        // Arms not armed yet are the Block's all the same: a held fork's,
        // waiting for it to go live, and a seek's prefix, waiting for its
        // handoff.
        let waiting: Vec<&crate::iso::PrefixArms> = self
            .restored
            .as_ref()
            .map(|restored| &restored.arms)
            .into_iter()
            .chain(self.prefix_arms.as_ref())
            .collect();
        let iso = self.iso.capture(pending, &waiting)?;
        let mut providers = std::collections::BTreeMap::new();
        for (prefix, resume) in self.wiring.resumable_mounts() {
            if let Some(state) = resume.export().await? {
                providers.insert(prefix.to_string(), state);
            }
        }
        Ok(NamespaceCapture {
            iso,
            cursor: self
                .transcript
                .as_ref()
                .and_then(BlockTranscript::cursor)
                .or(self.landed_cursor),
            providers,
            effects: self.effects().await,
        })
    }

    /// A restored Block starts from its checkpoint (spec 16, *Restoring*):
    /// its `/iso` state, the effects it had made, and its wake set now;
    /// its mounts and arms when it goes live.
    pub(crate) fn restore(&mut self, block: &crate::checkpoint::BlockPlan) -> Result<(), Error> {
        let arms = self.iso.restore(&block.iso)?;
        // Its clock reads the checkpoint's instant now: `turn` reads the
        // clock again.
        if let Some((holds, key)) = self.cell.holds() {
            holds.set_restored_time(key, None);
        }
        for effect in &block.effects {
            if let Ok(at) = Path::parse(effect) {
                self.written.insert(at, None);
            }
        }
        if let (Some(turns), Some(wake)) = (&self.turns, &block.wake) {
            turns.set_wake(crate::turn::WakeSet::parse(wake).ok());
            turns.set_fixed_afters(block.wake_after.clone());
        }
        // Each mount takes back its state now (its ids known before the
        // Block's first operation); it reconciles when the Block goes live.
        let mut providers = Vec::new();
        for (prefix, state) in &block.providers {
            let at = Path::parse(prefix)?;
            match self.wiring.resumable(&at) {
                Some((resume, rest, _)) if rest.is_empty() => {
                    resume.import(state)?;
                    providers.push((at, state.clone()));
                }
                _ => {
                    return Err(Error::conflict(format!(
                        "the checkpoint holds the state of the resumable mount '{prefix}', \
                         which the restored namespace does not wire"
                    )))
                }
            }
        }
        // A replay that hands off (`until`) goes on from the checkpoint's
        // arms: what it replays fires, cancels or adds to them, and what is
        // left is armed when the Block goes live. Its seeded sources go on
        // from the checkpoint's, past the operations it will replay.
        let arms = match &mut self.prefix_arms {
            Some(prefix) => {
                *prefix = arms;
                // The advance the checkpoint held pending is in its clock
                // already, and the first replayed line carries it again:
                // the fast-forward counts it once.
                let pending = self.iso.take_unrecorded_passage();
                self.forward_credit = u64::try_from(pending).unwrap_or(0)
                    / crate::determinism::TICK_NS.unsigned_abs();
                crate::iso::PrefixArms::default()
            }
            None => arms,
        };
        if let Some((words, ticks)) = self
            .transcript
            .as_mut()
            .and_then(BlockTranscript::take_forward)
        {
            self.iso
                .fast_forward(words, ticks.saturating_sub(self.forward_credit));
        }
        self.restored = Some(Restored {
            providers,
            arms,
            replayed: false,
        });
        self.recorded_instance = block.instance;
        Ok(())
    }

    /// A restored Block goes live (spec 16, *Restoring*, 4): its resumable
    /// mounts reconcile, then its timers and watches are armed with their
    /// remaining spans. Once; nothing for a Block that was not restored.
    pub(crate) async fn go_live(&mut self) {
        let Some(restored) = self.restored.take() else {
            return;
        };
        // A restored replay that reached its `until` hands off here: the
        // breakpoints written during it take effect.
        if restored.replayed {
            if let Some((holds, key)) = self.cell.holds() {
                holds.handed_off(key);
            }
        }
        let mounts: Vec<_> = match restored.replayed {
            true => self.wiring.resumes(),
            false => restored
                .providers
                .iter()
                .filter_map(|(prefix, _)| self.wiring.resumable(prefix).map(|(r, _, _)| r))
                .collect(),
        };
        for resume in mounts {
            if let Err(error) = resume.resume().await {
                tracing::warn!(block = %self.cell.name, %error, "a restored mount failed to reconcile");
            }
        }
        self.iso.rearm(restored.arms);
    }

    /// Note a live write through `to` that succeeded, of determinism class
    /// `class`: a
    /// host mount that is not resumable and not a sink is an effect a
    /// checkpoint lists (spec 16, *Sinks*). A sink is a write-only
    /// `observation` path, or a write the mount says is one (a management
    /// store's on the writer's own instance). Writes to another Block are
    /// inside the instance, and `/iso` is captured.
    fn note_effect(&mut self, to: &Path, class: Option<Class>) {
        if to.is_empty() || &to[0] == "iso" {
            return;
        }
        let Some(route) = self.wiring.lens_route(to) else {
            return;
        };
        let Target::Store(host) = &route.target else {
            return;
        };
        if matches!(host.inner, HostInner::Resumable(..)) {
            return;
        }
        if host
            .sink_writes
            .as_ref()
            .is_some_and(|sink| sink(&route.rest))
        {
            return;
        }
        // A write a transcript classified other than `observation` is an
        // effect; any other may be a sink's, which its descriptor decides
        // when a checkpoint is taken. Past a bound, the mount is taken to
        // have been written through.
        const CANDIDATES: usize = 64;
        let maybe_sink = matches!(class, None | Some(Class::Observation));
        let entry = self
            .written
            .entry(route.prefix.clone())
            .or_insert_with(|| Some(std::collections::BTreeSet::new()));
        match entry {
            Some(paths) if maybe_sink && (paths.len() < CANDIDATES || paths.contains(to)) => {
                paths.insert(to.clone());
            }
            _ => *entry = None,
        }
    }

    /// The mounts a checkpoint lists in `effects`: every mount written
    /// through, but those whose every write went to a sink (a write-only
    /// `observation` path, by its descriptor).
    async fn effects(&self) -> Vec<String> {
        let mut effects = Vec::new();
        for (prefix, written) in &self.written {
            let effect = match written {
                None => true,
                Some(paths) => {
                    let mut any = false;
                    for at in paths {
                        let sink = matches!(
                            self.meta.describe(at).await,
                            crate::meta::Described::Found { descriptor, .. }
                                if descriptor.class == Some(Class::Observation)
                                    && descriptor.readable == Some(false)
                        );
                        if !sink {
                            any = true;
                            break;
                        }
                    }
                    any
                }
            };
            if effect {
                effects.push(prefix.to_string());
            }
        }
        effects
    }

    /// The Block's turn state, when it is turn-driven.
    pub(crate) fn turns(&self) -> Option<Arc<crate::turn::Turns>> {
        self.turns.clone()
    }

    /// Where the core binding keeps the Block's `turn_stamp`.
    pub(crate) fn stamp_slot(&self) -> Arc<crate::turn::StampSlot> {
        self.stamp.clone()
    }

    /// The owning Block's cell.
    pub(crate) fn block_cell(&self) -> Arc<BlockCell> {
        self.cell.clone()
    }

    /// Where the next turn's budget and `woke` come from (spec 16,
    /// *Budgets are inputs*).
    pub(crate) async fn next_turn(&mut self) -> Result<NextTurn, Error> {
        // A seek whose prefix ended at this boundary goes live here.
        self.hand_off_if_ready().await;
        let hands_off = self
            .transcript
            .as_ref()
            .is_some_and(BlockTranscript::hands_off);
        let Some(transcript) = self.transcript.as_mut().filter(|t| t.is_replaying()) else {
            return Ok(NextTurn::Live);
        };
        for pin in transcript.take_pins() {
            self.meta.adopt(pin);
        }
        transcript.set_shutting_down(self.cell.shutdown_requested());
        let unit = transcript.stamp_horizon().is_some();
        match transcript.replay_turn()? {
            Some(inputs) => Ok(NextTurn::Recorded(inputs)),
            // A seek to a unit that runs out has not landed: the driver
            // refuses it.
            None if hands_off && !unit => {
                self.hand_off().await;
                Ok(NextTurn::Live)
            }
            None => Ok(NextTurn::Ended),
        }
    }

    /// A turn is about to be called with `inputs` (its budget, limits and
    /// `woke`): its turn line, recorded (a replay consumed it already) and
    /// witnessed.
    pub(crate) async fn begin_turn(
        &mut self,
        inputs: &crate::transcript::TurnInputs,
    ) -> Result<(), Error> {
        // A live turn moves the Block off the transcript's landing point.
        if matches!(self.transcript, Some(BlockTranscript::HandedOff)) {
            self.landed_cursor = None;
        }
        self.record_passage().await?;
        let entry = match &mut self.transcript {
            Some(transcript) if transcript.is_replaying() => transcript.last_line(),
            Some(transcript) => transcript.record_turn(inputs).await?,
            None => None,
        };
        self.witness("turn", &path!("iso/turn"), "turn".to_string(), entry)
            .await;
        Ok(())
    }

    /// The turn returned `result`, at `stamp`: its turned line, recorded,
    /// or checked against the transcript (a different result diverges),
    /// and witnessed.
    pub(crate) async fn end_turn(
        &mut self,
        result: i32,
        stamp: Option<&crate::transcript::Stamp>,
    ) -> Result<(), Error> {
        // A seek's prefix that ends inside a turn went live at its last
        // operation; one that ends just before this line goes live here.
        self.hand_off_if_ready().await;
        self.record_passage().await?;
        let entry = match &mut self.transcript {
            Some(transcript) if transcript.is_replaying() => {
                transcript.set_shutting_down(self.cell.shutdown_requested());
                transcript.replay_turned(result, stamp)?;
                transcript.last_line()
            }
            Some(transcript) => transcript.record_turned(result, stamp).await?,
            None => None,
        };
        self.witness(
            "turned",
            &path!("iso/turn"),
            format!("turned:{result}"),
            entry,
        )
        .await;
        Ok(())
    }

    /// The point a seek to a unit lands this Block at, until it lands.
    pub(crate) fn stamp_horizon(&self) -> Option<crate::transcript::UnitPoint> {
        self.transcript
            .as_ref()
            .and_then(BlockTranscript::stamp_horizon)
            .cloned()
    }

    /// The Block's virtual clock as a seek's fast-forward would put it
    /// now, `iso/time/monotonic`'s nanoseconds: the clock before the replay
    /// plus what the operations replayed so far stand for (spec 16, *The
    /// `time` unit*). `None` when time is live.
    pub(crate) fn replay_clock_ns(&self) -> Option<i64> {
        let base = self.iso.peek_monotonic()?;
        let ticks = self
            .transcript
            .as_ref()
            .map_or(0, BlockTranscript::replayed_ticks)
            .saturating_sub(self.forward_credit);
        let ns = i64::try_from(ticks)
            .unwrap_or(i64::MAX)
            .saturating_mul(crate::determinism::TICK_NS);
        Some(base.saturating_add(ns))
    }

    /// The clock advance the next recorded operation line carries, less
    /// what of it the clock holds already: a restored Block's checkpoint
    /// held an advance pending, which its clock counts and the first
    /// replayed line carries again (the forward credit, until the replay
    /// has absorbed it). So the idle stretch it spans is the recorded
    /// run's whichever checkpoint the replay began from.
    pub(crate) fn next_advance_ns(&self) -> u64 {
        let Some(transcript) = &self.transcript else {
            return 0;
        };
        let unabsorbed = self
            .forward_credit
            .saturating_sub(transcript.replayed_ticks());
        transcript
            .next_advance()
            .saturating_sub(unabsorbed.saturating_mul(crate::determinism::TICK_NS.unsigned_abs()))
    }

    /// The Block's virtual `iso/time/monotonic` now, peeked (`None` when
    /// time is live).
    pub(crate) fn clock_ns(&self) -> Option<i64> {
        self.iso.peek_monotonic()
    }

    /// The stamp the recorded turn being replayed ended at (its turned
    /// line's), when it has one.
    pub(crate) fn recorded_turn_end(&self) -> Option<crate::transcript::Stamp> {
        self.transcript
            .as_ref()
            .and_then(BlockTranscript::recorded_turn_end)
    }

    /// A seek to a unit reached its landing point (spec 16, *Seek to a
    /// unit*): the replayed prefix ends here. As a seek by operation count
    /// does before the Block starts, a prefix that wrote to a wired peer
    /// (other than through a resumable mount) is refused, seeded sources
    /// are fast-forwarded past it, and the Block hands off to live
    /// execution.
    /// Answers whether the Block is to wait here, held, before it hands off
    /// ([`Self::finish_landing`]): its driver waits, answering what the
    /// management side asks of it meanwhile (a capture).
    ///
    /// `split`: the landing split a recorded turn, so the Block stands
    /// inside it, at no boundary of the transcript.
    ///
    /// `idle`: the Block landed after an idle return, so its wake set's
    /// time wakes are fixed again from the fast-forwarded clock. `inside`:
    /// a `time` point inside the idle stretch that follows: the clock moves
    /// on to it, an advance no line carries yet (spec 16, *The `time`
    /// unit*).
    pub(crate) async fn land(
        &mut self,
        split: bool,
        idle: bool,
        inside: Option<i64>,
    ) -> Result<bool, Error> {
        let Some(transcript) = &mut self.transcript else {
            return Ok(false);
        };
        // A restored Block's place in the transcript, for a checkpoint
        // taken here: none inside a split turn (a replay cannot continue
        // from inside a turn).
        if self.restored.is_some() {
            self.landed_cursor = match split {
                true => None,
                false => transcript.position(),
            };
            self.landing_known = true;
        }
        let wiring = self.wiring.clone();
        let pause = transcript.pauses();
        // Judged as the recording instance's operations: its recorded
        // writes on that instance are sinks (spec 16, *Sinks*), whatever
        // instance holds that handle id now.
        let recorded = self.recorded_instance;
        let profile =
            crate::hold::judging_replay(recorded, || transcript.land(|at| wiring.replay_safe(at)));
        if let Some((index, at)) = profile.peer_write {
            return Err(Error::conflict(format!(
                "cannot land the seek past entry {index}: the prefix writes to '{at}', an \
                 effect the live world will not hold"
            )));
        }
        self.iso.fast_forward(
            profile.entropy_words,
            profile.clock_ticks.saturating_sub(self.forward_credit),
        );
        // The wake set the prefix left is the Block's at the landing, before
        // it hands off (a held landing reads, and a checkpoint holds, it).
        if let (Some(turns), Some(Some(wake))) = (
            &self.turns,
            self.prefix_arms
                .as_ref()
                .map(crate::iso::PrefixArms::wake_set),
        ) {
            let wake = wake.and_then(|wake| crate::turn::WakeSet::parse(&wake).ok());
            if turns.wake() != wake {
                turns.set_wake(wake);
            }
        }
        if let (true, Some(turns)) = (idle, &self.turns) {
            self.iso.refix_wake(turns);
        }
        if let Some(at) = inside {
            self.iso.advance_clock_to(at);
        }
        if pause {
            // Held at the landing point: the instance's management hold was
            // taken when it was instantiated (so no other Block runs a live
            // turn first), and the Block hands off live when the last hold
            // is released (`paused false`) — or at its shutdown, which
            // releases every hold. An instance that cannot be held (it has
            // a run-driven Block) keeps the pre-hold rule: only shutdown.
            match self
                .cell
                .holds()
                .cloned()
                .filter(|(holds, _)| holds.can_hold())
            {
                Some((holds, key)) => {
                    tracing::info!(block = %self.cell.name, "seek landed; held until released");
                    // Landed: it replays nothing more, so it does not stand
                    // in the way of a `paused true` (or a capture) while it
                    // waits — which its driver does.
                    holds.set_replaying(&key, false);
                    return Ok(true);
                }
                None => self.wait_hold_release().await,
            }
        }
        self.hand_off().await;
        Ok(false)
    }

    /// A pausing seek's held wait is over: hand off live.
    pub(crate) async fn finish_landing(&mut self) {
        self.hand_off().await;
    }

    /// A split turn returned at its landing, its counters `landing`: check
    /// that it made every recorded operation stamped below them
    /// (`BlockTranscript::check_split`).
    pub(crate) fn check_split(&mut self, landing: &crate::transcript::Stamp) -> Result<(), Error> {
        match &mut self.transcript {
            Some(transcript) => transcript.check_split(landing),
            None => Ok(()),
        }
    }

    /// Whether a replay to an operation horizon reached it: the Block
    /// hands off at its next turn.
    pub(crate) fn replay_handoff_ready(&self) -> bool {
        self.transcript
            .as_ref()
            .is_some_and(BlockTranscript::handoff_ready)
    }

    /// A replay reached its landing, reported there: the runtime's test
    /// hook, when one is set, is awaited before it lands.
    pub(crate) async fn before_landing(&self) {
        if let Some(hook) = self.ctx.landing_hook() {
            let key = match self.cell.holds() {
                Some((_, key)) => key.clone(),
                None => self.cell.name.clone(),
            };
            hook(&key).await;
        }
    }

    /// Whether turns are answered from a transcript, so no wake is
    /// evaluated and no hold waited on.
    pub(crate) fn replays_turns(&self) -> bool {
        self.transcript
            .as_ref()
            .is_some_and(BlockTranscript::is_replaying)
    }

    /// An idle turn-driven Block's wait for its wake set (spec 16). Under
    /// `Simulation` the Block parks with the scheduler, which evaluates its
    /// wakes at scheduling points and grants its next turn (*Turns Under
    /// Determinism*).
    pub(crate) async fn idle_wait(&self) -> Result<crate::turn::IdleExit, Error> {
        let Some(turns) = &self.turns else {
            return Err(Error::conflict("not a turn-driven block"));
        };
        let Some((key, turnstile)) = self.cell.sim() else {
            return self.iso.idle_wait(turns).await;
        };
        let wakes = self.iso.simulated_idle(turns);
        turnstile.park_idle(key, wakes.clone());
        turnstile.wait_turn(key).await;
        wakes
            .take_woke()
            .map(crate::turn::IdleExit::Woke)
            .ok_or_else(|| Error::cancelled("idle wait ended: the block left the schedule"))
    }

    /// The wakes a `step` of the idle held Block begins with, found without
    /// waiting: under a virtual clock it moves to the Block's earliest time
    /// wake first (spec 16, *Controlling turns*).
    pub(crate) async fn step_wakes(&self) -> Result<crate::turn::IdleExit, Error> {
        let Some(turns) = &self.turns else {
            return Err(Error::conflict("not a turn-driven block"));
        };
        self.iso.step_wakes(turns).await
    }

    /// The idle Block's wake set, if it has fired already: an idle wait
    /// polled once, never parked. `None` while it has not, and under
    /// `Simulation` (whose wakes the scheduler grants). An observation
    /// batch at an idle boundary yields to a wake due (spec 16).
    pub(crate) fn idle_due(&self) -> Option<Result<crate::turn::IdleExit, Error>> {
        let turns = self.turns.as_ref()?;
        if self.cell.sim().is_some() {
            return None;
        }
        let mut wait = std::pin::pin!(self.iso.idle_wait(turns));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        match std::future::Future::poll(wait.as_mut(), &mut cx) {
            std::task::Poll::Ready(woke) => Some(woke),
            std::task::Poll::Pending => None,
        }
    }

    /// [`Self::idle_wait`] that also ends — answering `None` — when `held`
    /// holds: the instance became held, which disarms the wake set (spec 16,
    /// *Holds*). Under `Simulation` that is a management action, granted
    /// without a draw; otherwise the hold is raced against the wait, the
    /// hold first, so a virtual clock is not advanced to a deadline the hold
    /// disarmed.
    pub(crate) async fn idle_wait_or_held(
        &self,
        held: HoldCheck,
    ) -> Result<Option<crate::turn::IdleExit>, Error> {
        let Some(turns) = &self.turns else {
            return Err(Error::conflict("not a turn-driven block"));
        };
        if held() {
            return Ok(None);
        }
        let Some((key, turnstile)) = self.cell.sim() else {
            let cell = self.cell.clone();
            return tokio::select! {
                biased;
                waited = cell.wait_gate(|| held().then_some(())) => waited.map(|()| None),
                woke = self.iso.idle_wait(turns) => woke.map(Some),
            };
        };
        let wakes = self.iso.simulated_idle(turns);
        turnstile.park_idle(
            key,
            Arc::new(IdleOrHeld {
                wakes: wakes.clone(),
                held,
            }),
        );
        turnstile.wait_turn(key).await;
        Ok(wakes.take_woke().map(crate::turn::IdleExit::Woke))
    }

    /// Wait while held, until `go_on` holds: a hold released, a step or a
    /// serve turn due, a shutdown (spec 16, *Holds*). Under `Simulation` the
    /// scheduler grant is released first, so the other Blocks keep running
    /// (*Turns Under Determinism*, 5: a hold never creates a deadlock), and
    /// taken again — without a draw, at a scheduling point (6) — before the
    /// Block goes on. Immediate shutdown ends the wait `cancelled`.
    pub(crate) async fn wait_hold(&self, go_on: HoldCheck) -> Result<(), Error> {
        if go_on() {
            return Ok(());
        }
        let Some((key, turnstile)) = self.cell.sim() else {
            return self.cell.wait_gate(|| go_on().then_some(())).await;
        };
        turnstile.park_idle(key, Arc::new(HoldWake(go_on)));
        turnstile.wait_turn(key).await;
        if self.cell.cancel.is_cancelled() {
            return Err(Error::cancelled("block shutdown (immediate)"));
        }
        Ok(())
    }

    /// Wait until a stop or a paused seek that no instance hold covers is
    /// released: only a shutdown releases it ([`Self::wait_hold`]).
    pub(crate) async fn wait_hold_release(&self) {
        let cell = self.cell.clone();
        let _ = self
            .wait_hold(Arc::new(move || cell.shutdown_requested()))
            .await;
    }

    /// Between two ordinary turns under `Simulation`: the grant ends, and
    /// the next turn begins only with a fresh one (spec 16, *Turns Under
    /// Determinism*, 1). A no-op otherwise.
    pub(crate) async fn end_grant(&self) {
        if let Some((key, turnstile)) = self.cell.sim() {
            let (key, turnstile) = (key.clone(), turnstile.clone());
            turnstile.yield_now(&key).await;
        }
    }

    /// A read-only view of the owning block (identity, state, shutdown).
    pub fn cell(&self) -> BlockView {
        BlockView(self.cell.clone())
    }

    /// Native/adapter cancellation token for a request served by this block.
    /// Use it to cancel the request's provider waits without stopping the block.
    pub fn request_cancellation(
        &self,
        response: &Path,
    ) -> Result<structfs_service::handles::CancelToken, Error> {
        let parts: Vec<_> = response.iter().collect();
        match parts.as_slice() {
            ["iso", "server", "responses", token] => {
                let token = crate::iso::response_token(token)?;
                Ok(self.cell.request_cancellation(token))
            }
            _ => Err(Error::permission_denied(
                "not a response path in this block",
            )),
        }
    }

    fn route_context(&self) -> structfs_service::CallContext {
        route_context(&self.ctx)
    }

    fn root_listing(&self) -> Value {
        let mut map = std::collections::BTreeMap::new();
        map.insert("iso".to_string(), Value::from("Isotope system services"));
        for prefix in self.wiring.prefixes() {
            if !prefix.is_empty() {
                map.insert(prefix[0].to_string(), Value::from("wired"));
            }
        }
        Value::Map(map)
    }
}

impl Namespace {
    async fn read_live(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        if from.is_empty() {
            return Ok(Some(Record::parsed(self.root_listing())));
        }
        let in_turn = self.turns.as_ref().is_some_and(|turns| turns.in_turn());
        if &from[0] == "iso" {
            let rel = from.slice(1, from.len());
            if in_turn && self.iso.declares_blocking(&rel) {
                return self.iso.read_without_waiting(&rel).await;
            }
            return self.iso.read(&rel).await;
        }
        if in_turn {
            if let Some(answer) = self.read_in_turn(from).await {
                return answer;
            }
        }
        self.routed
            .with_context(self.route_context())
            .read(from)
            .await
    }

    /// A read of a wired path inside a turn (spec 16, *A turn never waits
    /// on a declared wait*), when its descriptor declares it `blocking`:
    /// another Block's is not sent and answers its expired answer at once
    /// (the Block waits for it through its wake set instead); a host
    /// store's is tried once. `None` — an ordinary call, awaited — for
    /// every other path, and for a host store with no meta lens.
    async fn read_in_turn(&mut self, from: &Path) -> Option<Result<Option<Record>, Error>> {
        let crate::meta::Described::Found { descriptor, .. } = self.meta.describe(from).await
        else {
            return None;
        };
        if descriptor.blocking != Some(true) {
            return None;
        }
        let peer = self
            .wiring
            .lens_route(from)
            .is_some_and(|route| !route.to_host());
        if peer {
            return Some(descriptor.expired_answer(from));
        }
        let client = self.routed.with_context(self.route_context());
        let read = client.read(from);
        Some(crate::turn::poll_once(read).unwrap_or_else(|| descriptor.expired_answer(from)))
    }

    /// A read in an observation turn (spec 16, *The observation path*):
    /// outside the run, so recorded, replayed and witnessed by no
    /// transcript or session log — only the observation log. Confined:
    /// `iso/turn/*`, the observation Requests (`iso/server/observe`,
    /// `observe/pending`) and host-store paths whose descriptors declare
    /// class `observation` are served; everything else is refused
    /// `permission_denied`, peer calls included.
    async fn observe_read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        let parts: Vec<&str> = from.iter().collect();
        let result = match parts.as_slice() {
            ["iso", "turn", ..]
            | ["iso", "server", "observe"]
            | ["iso", "server", "observe", "pending"] => {
                self.iso.read(&from.slice(1, from.len())).await
            }
            [first, ..] if *first != "iso" => match self.observable(from).await {
                Some(blocking) => {
                    let client = self.routed.with_context(self.route_context());
                    let read = client.read(from);
                    match blocking {
                        // Tried once, as in any turn: an observation turn
                        // never waits.
                        true => crate::turn::poll_once(read).unwrap_or(Ok(None)),
                        false => match self.ctx.execution_scope() {
                            Some(scope) => scope.run(read).await,
                            None => read.await,
                        },
                    }
                }
                None => Err(not_observable()),
            },
            _ => Err(not_observable()),
        };
        self.witness_observing("read", from, crate::session::read_outcome(&result))
            .await;
        result
    }

    /// A write in an observation turn: only an answer to an observation
    /// token; everything else is refused `permission_denied`.
    async fn observe_write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
        let parts: Vec<&str> = to.iter().collect();
        let result = match parts.as_slice() {
            ["iso", "server", "observe", "responses", _] => self.write_live(to, data).await,
            _ => Err(not_observable()),
        };
        self.witness_observing("write", to, crate::session::write_outcome(&result))
            .await;
        result
    }

    /// Whether an observation turn may read `at`: a host-store path whose
    /// descriptor declares class `observation` (and does not say it is
    /// write-only), and whether its descriptor says it parks. The
    /// descriptor is read without pinning it, so a viewer never changes
    /// what a recording pins.
    async fn observable(&self, at: &Path) -> Option<bool> {
        let route = self.wiring.lens_route(at)?;
        if !route.to_host() {
            return None;
        }
        let descriptor = self.meta.peek(at).await?;
        (descriptor.class == Some(Class::Observation) && descriptor.readable != Some(false))
            .then_some(descriptor.blocking == Some(true))
    }

    /// Witness one operation of an observation turn in the observation log.
    async fn witness_observing(&self, op: &str, at: &Path, outcome: String) {
        if let Some(log) = &self.observation_log {
            log.log.witness(&log.block, op, at, outcome, None).await;
        }
    }

    async fn write_live(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
        if to.is_empty() {
            return Err(Error::permission_denied("namespace root is not writable"));
        }
        if &to[0] == "iso" {
            let rel = to.slice(1, to.len());
            let value = data.into_value(&structfs_core_store::NoCodec)?;
            let result = self.iso.write(&rel, value).await?;
            return Ok(path!("iso").join(&result));
        }
        self.routed
            .with_context(self.route_context())
            .write(to, data)
            .await
    }
}

// The transcript interposes at the trait impls so that every operation a block
// makes — iso, wired services, even the root listing — crosses it
// uniformly (spec 12). Under replay the live world is consulted only for
// the operations a recorded class record pinned as `observation` (served
// live by definition); everything else — no iso surface, no wiring
// targets, no effects, and no store's meta lens — comes from the
// transcript.
impl Namespace {
    /// Witness one completed operation in the session log, if one is
    /// attached. `entry` is the transcript index the operation occupied
    /// or consumed; forensics never fails the operation it observes.
    async fn witness(&self, op: &str, at: &Path, outcome: String, entry: Option<u64>) {
        if let Some(session) = &self.session {
            session
                .log
                .witness(&session.block, op, at, outcome, entry)
                .await;
        }
    }

    /// The determinism class (spec 12) that governs how the transcript
    /// treats an operation on `at`, when one is declared: the spec 12
    /// defaults beneath `iso/`; beneath a host-store mount the host opted
    /// in ([`HostStore::with_meta_lens`]), the `class` its descriptor
    /// declares — read live and pinned while recording, taken from the
    /// transcript's pins alone while replaying. `None` — record whole, as
    /// an input — when no transcript classifies (none is kept, or a seek
    /// handed off), when the path routes to another block or an un-opted
    /// store, or when nothing pinned declares a class there.
    ///
    /// `Some(class)` when decided without reading a store; `None` when
    /// only the live lens can say (recording, an unpinned path on an
    /// opted-in host store).
    fn known_class(&self, at: &Path) -> Option<Option<Class>> {
        let classifies = self
            .transcript
            .as_ref()
            .is_some_and(BlockTranscript::classifies);
        if !classifies || at.is_empty() {
            return Some(None);
        }
        if &at[0] == "iso" {
            return Some(crate::meta::iso_class(&at.slice(1, at.len())));
        }
        self.meta.known_class(at)
    }

    /// Before each operation: hand off if a seek is due, adopt the class
    /// records that precede the operation in a replayed transcript, and
    /// classify it ([`Self::known_class`]). Whatever is known without a
    /// store — the `/iso` defaults, the pins — is decided at once, as a
    /// replay decides it; only a live lens read runs inside the execution
    /// scope, as the operation itself does. A scope that ends before or
    /// during that read leaves the operation unclassified and pins
    /// nothing, so its replay (which finds no pin) agrees; the operation
    /// then fails in the same scope, and that failure is recorded like any
    /// answer.
    async fn prepare(&mut self, at: &Path) -> Option<Class> {
        self.hand_off_if_ready().await;
        if let Some(transcript) = &mut self.transcript {
            for pin in transcript.take_pins() {
                self.meta.adopt(pin);
            }
            // The stamp the operation is recorded, or checked, with.
            transcript.set_stamp(self.stamp.get());
        }
        if let Some(known) = self.known_class(at) {
            return known;
        }
        match self.ctx.execution_scope() {
            Some(scope) => scope
                .run(async { Ok(self.meta.read_class(at).await) })
                .await
                .unwrap_or(None),
            None => self.meta.read_class(at).await,
        }
    }

    /// Hand the clock's advances since the last line that no operation
    /// accounts for (the scheduler's passages under `Simulation`, a virtual
    /// wake-set deadline) to the recorded transcript: the operation line
    /// that follows carries them, and a seek adds them back to the clock
    /// (spec 16, *Clock advances*).
    async fn record_passage(&mut self) -> Result<(), Error> {
        let passed = self.iso.take_unrecorded_passage();
        if let Some(transcript) = &mut self.transcript {
            transcript.record_clock(passed);
        }
        Ok(())
    }

    /// Write the descriptors pinned since the last call into the recorded
    /// transcript, ahead of the operation entry that follows.
    async fn flush_pins(&mut self) -> Result<(), Error> {
        let pins = self.meta.take_pending();
        match &mut self.transcript {
            Some(transcript) if !pins.is_empty() => transcript.record_pins(pins).await,
            _ => Ok(()),
        }
    }

    /// An `observation` operation's witness: on the session timeline, on
    /// no transcript.
    async fn witness_observation(&self, op: &str, at: &Path, outcome: String) {
        if let Some(session) = &self.session {
            session
                .log
                .witness_observation(&session.block, op, at, outcome)
                .await;
        }
    }

    /// Under simulation, every boundary operation of a run-driven block
    /// is a seeded interleaving point: yield the turn and let the schedule
    /// decide who runs next. A turn-driven block's operations do not yield
    /// (spec 16, *Turns Under Determinism*, 1): its turns do. A no-op
    /// outside simulation — the performance path pays one None check.
    async fn sim_yield(&self) {
        if self.turns.is_some() {
            return;
        }
        if let Some((key, turnstile)) = self.cell.sim() {
            let turnstile = turnstile.clone();
            let key = key.clone();
            turnstile.yield_now(&key).await;
        }
    }

    /// A seek whose replay reached its horizon hands off here: the
    /// transcript goes inert, every resumable mount reconciles with what
    /// the prefix did, and every subsequent operation runs live.
    async fn hand_off_if_ready(&mut self) {
        if self
            .transcript
            .as_ref()
            .is_some_and(BlockTranscript::handoff_ready)
        {
            self.hand_off().await;
        }
    }

    /// Hand a seek off to live execution now.
    async fn hand_off(&mut self) {
        {
            // A restored Block's place in the transcript, where an operation
            // horizon handed it off (a stamp's landing decided it already).
            if self.restored.is_some() && !std::mem::take(&mut self.landing_known) {
                self.landed_cursor = self.transcript.as_ref().and_then(BlockTranscript::position);
            }
            self.transcript = Some(BlockTranscript::HandedOff);
            // The landing set the clock; the scheduler's time passes for
            // it again from here.
            self.iso.hold_passage(false);
            // Live from here: watches read descriptors live again (the
            // prefix's pins stay, and re-armed watches are judged by them).
            self.meta.set_mode(crate::meta::Mode::Live);
            // A restored Block's replay reached its `until` (spec 16,
            // *Restoring*): it goes live as a restored Block does, at its
            // gate once no hold is left ([`Self::go_live`]), so a held fork
            // reconciles and arms nothing at its landing.
            if let Some(restored) = &mut self.restored {
                if let Some(arms) = self.prefix_arms.take() {
                    // The ids the replay minted are taken now: a timer or
                    // watch a step arms before it goes live is numbered past
                    // them.
                    self.iso.reserve_ids(&arms);
                    restored.arms = arms;
                }
                restored.replayed = true;
                tracing::info!(block = %self.cell.name, "restored replay reached its until");
                return;
            }
            // Live now: breakpoints written during the replay take effect
            // (a restored Block's, where it goes live: [`Self::go_live`]).
            if let Some((holds, key)) = self.cell.holds() {
                holds.handed_off(key);
            }
            for resume in self.wiring.resumes() {
                if let Err(error) = resume.resume().await {
                    tracing::warn!(block = %self.cell.name, %error, "a mount failed to resume");
                }
            }
            // After the mounts reconcile, so a re-armed watch reads the
            // reconciled world (a reset connection is ready at once).
            if let Some(arms) = self.prefix_arms.take() {
                self.iso.rearm(arms);
            }
            tracing::info!(block = %self.cell.name, "seek reached its horizon; continuing live");
        }
    }

    /// The resumable mount a seek's replayed operation on `path` is shown
    /// to, and the path beneath it (a whole-run replay never hands off, so
    /// shows nothing).
    fn replay_witness(&self, path: &Path) -> Option<(Arc<dyn SeekResume>, Path, Path)> {
        if !self
            .transcript
            .as_ref()
            .is_some_and(BlockTranscript::hands_off)
        {
            return None;
        }
        self.wiring.resumable(path)
    }
}

#[async_trait::async_trait]
impl structfs_core_store::AsyncReader for Namespace {
    async fn read_async(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        // `iso/turn/woke` is not an operation (spec 16): its answer is the
        // turn line's, so it is served from the turn state in every mode —
        // recorded nowhere, replayed from nothing, witnessed by no one.
        let parts: Vec<&str> = from.iter().take(3).collect();
        if self.turns.is_some() && parts == ["iso", "turn", "woke"] {
            let result = self.iso.read(&from.slice(1, from.len())).await;
            // An observation turn's every operation is on the observation
            // log, this one included.
            if self.cell.observing() {
                self.witness_observing("read", from, crate::session::read_outcome(&result))
                    .await;
            }
            return result;
        }
        // An observation turn's operations are outside the run (spec 16).
        if self.cell.observing() {
            return self.observe_read(from).await;
        }
        if self.prepare(from).await == Some(Class::Observation) {
            // Outside the recording: served live, recorded or replayed.
            self.flush_pins().await?;
            let result = match self.ctx.execution_scope() {
                Some(scope) => scope.run(self.read_live(from)).await,
                None => self.read_live(from).await,
            };
            self.witness_observation("read", from, crate::session::read_outcome(&result))
                .await;
            self.sim_yield().await;
            return result;
        }
        match &mut self.transcript {
            Some(transcript) if transcript.is_replaying() => {
                transcript.set_shutting_down(self.cell.shutdown_requested());
                let result = transcript.replay_read(from);
                // The session log links the line the replay consumed.
                let entry = transcript.last_line();
                if let Some(arms) = &mut self.prefix_arms {
                    arms.observe_read(from, &result);
                }
                if let Some((resume, path, _)) = self.replay_witness(from) {
                    resume.replayed(Replayed::Read {
                        path: &path,
                        answer: &result,
                    });
                }
                self.witness("read", from, crate::session::read_outcome(&result), entry)
                    .await;
                return result;
            }
            _ => {}
        }
        let result = match self.ctx.execution_scope() {
            Some(scope) => scope.run(self.read_live(from)).await,
            None => self.read_live(from).await,
        };
        self.flush_pins().await?;
        self.record_passage().await?;
        // The session log links the line the operation was recorded at.
        let entry = match &mut self.transcript {
            Some(transcript) => transcript.record_read(from, &result).await?,
            None => None,
        };
        self.witness("read", from, crate::session::read_outcome(&result), entry)
            .await;
        self.sim_yield().await;
        result
    }
}

/// Stores beneath a namespace take values, so a raw record written to it
/// is decoded first, in the format it names, with the standard transports
/// the core binding speaks (`MultiCodec::standard`: JSON, CBOR,
/// FlexBuffers, tagged Value JSON). A format none of them reads is
/// [`Error::UnsupportedFormat`]; bytes that do not decode are the codec's
/// own decode error. A parsed record passes through.
fn parsed(record: Record) -> Result<Record, Error> {
    if record.is_raw() {
        let codec = structfs_serde_store::MultiCodec::standard();
        Ok(Record::parsed(record.into_value(&codec)?))
    } else {
        Ok(record)
    }
}

#[async_trait::async_trait]
impl structfs_core_store::AsyncWriter for Namespace {
    async fn write_async(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
        // Decoded before anything else sees it: the transcript digests,
        // and every store receives, the same value whichever form the
        // writer chose.
        let data = parsed(data)?;
        // An observation turn's operations are outside the run (spec 16).
        if self.cell.observing() {
            return self.observe_write(to, data).await;
        }
        let class = self.prepare(to).await;
        if class == Some(Class::Observation) {
            // Outside the recording: served live, recorded or replayed.
            self.flush_pins().await?;
            let result = match self.ctx.execution_scope() {
                Some(scope) => scope.run(self.write_live(to, data)).await,
                None => self.write_live(to, data).await,
            };
            if result.is_ok() {
                self.note_effect(to, class);
            }
            self.witness_observation("write", to, crate::session::write_outcome(&result))
                .await;
            self.sim_yield().await;
            return result;
        }
        // The digest (and a kept effect payload) are taken before dispatch
        // (write_live consumes the record), and only when a transcript
        // will use them.
        let wrote = self
            .transcript
            .as_ref()
            .and_then(|_| crate::transcript::digest(&data));
        let payload = (class == Some(Class::Effect)
            && self
                .transcript
                .as_ref()
                .is_some_and(BlockTranscript::keeps_effect_payloads))
        .then(|| data.clone());
        match &mut self.transcript {
            Some(transcript) if transcript.is_replaying() => {
                transcript.set_shutting_down(self.cell.shutdown_requested());
                let result = transcript.replay_write(to, wrote);
                let entry = transcript.last_line();
                if let Some(arms) = &mut self.prefix_arms {
                    arms.observe_write(to, &data, &result);
                }
                if let Some((resume, path, prefix)) = self.replay_witness(to) {
                    // The acknowledgement in the mount's terms, as the
                    // provider answered it.
                    let answer = result
                        .as_ref()
                        .map(|at| at.strip_prefix(&prefix).unwrap_or_else(|| at.clone()))
                        .map_err(|e| Error::store("transcript", "replayed", e.to_string()));
                    resume.replayed(Replayed::Write {
                        path: &path,
                        data: &data,
                        answer: &answer,
                    });
                }
                self.witness("write", to, crate::session::write_outcome(&result), entry)
                    .await;
                return result;
            }
            _ => {}
        }
        let cancels = data.as_value().is_some_and(Value::is_null);
        let result = match self.ctx.execution_scope() {
            Some(scope) => scope.run(self.write_live(to, data)).await,
            None => self.write_live(to, data).await,
        };
        // A write the store refused changed nothing there: no effect.
        if result.is_ok() {
            self.note_effect(to, class);
            // A cancel before the Block went live (a step of a held fork)
            // cancels a restored timer or watch still waiting to be armed.
            if cancels {
                if let Some(restored) = &mut self.restored {
                    restored.arms.cancel(to);
                }
            }
        }
        // Pins an arm's watchability check learned, too.
        self.flush_pins().await?;
        self.record_passage().await?;
        let entry = match &mut self.transcript {
            Some(transcript) => transcript.record_write(to, wrote, payload, &result).await?,
            None => None,
        };
        self.witness("write", to, crate::session::write_outcome(&result), entry)
            .await;
        self.sim_yield().await;
        result
    }
}

impl Reader for Namespace {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        let ctx = self.ctx.clone();
        ctx.block_on(structfs_core_store::AsyncReader::read_async(self, from))
    }
}

impl Writer for Namespace {
    fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
        let ctx = self.ctx.clone();
        ctx.block_on(structfs_core_store::AsyncWriter::write_async(
            self, to, data,
        ))
    }
}

impl Drop for Namespace {
    /// A replayed block that ends with entries unconsumed stopped short of
    /// the recorded run: its run fails unless a shutdown ended it (see
    /// `BlockTranscript::remaining`); either way, a trace.
    fn drop(&mut self) {
        if let Some(transcript) = &self.transcript {
            let remaining = transcript.remaining();
            if remaining > 0 {
                tracing::warn!(
                    block = %self.cell.name,
                    remaining,
                    "replay ended with transcript entries unconsumed"
                );
            }
        }
    }
}

#[cfg(test)]
mod async_provider_tests {
    use super::*;
    use structfs_core_store::{path, DetachedFuture, DetachedReader, DetachedWriter};

    struct WaitingProvider {
        entered: Arc<tokio::sync::Notify>,
        released: Arc<tokio::sync::Notify>,
    }

    impl DetachedReader for WaitingProvider {
        fn read_detached(&mut self, _: &Path) -> DetachedFuture<Option<Record>> {
            let entered = self.entered.clone();
            let released = self.released.clone();
            Box::pin(async move {
                entered.notify_one();
                released.notified().await;
                Ok(Some(Record::parsed(Value::from("released"))))
            })
        }
    }

    impl DetachedWriter for WaitingProvider {
        fn write_detached(&mut self, to: &Path, _: Record) -> DetachedFuture<Path> {
            let to = to.clone();
            let released = self.released.clone();
            Box::pin(async move {
                released.notify_one();
                Ok(to)
            })
        }
    }

    #[tokio::test]
    async fn parked_provider_read_does_not_lock_out_the_releasing_write() {
        let entered = Arc::new(tokio::sync::Notify::new());
        let store = async_host_store(WaitingProvider {
            entered: entered.clone(),
            released: Arc::new(tokio::sync::Notify::new()),
        });
        let reader = store.clone();
        let read = tokio::spawn(async move { reader.read(&path!("waiting")).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            entered.notified().await;
            let written = store
                .write(&path!("release"), Record::parsed(Value::Null))
                .await
                .unwrap();
            assert_eq!(written, path!("release"));
            let answer = read.await.unwrap().unwrap().unwrap();
            assert_eq!(answer.as_value(), Some(&Value::from("released")));
        })
        .await
        .expect("provider lock was held across an await");
    }

    #[tokio::test]
    async fn service_host_stores_round_trip() {
        let store = service_host_store(Arc::new(structfs_service::ImmediateStore::new(
            structfs_core_store::MemoryStore::new(),
        )));
        assert_eq!(
            store
                .write(&path!("a/b"), Record::parsed(Value::from(3i64)))
                .await
                .unwrap(),
            path!("a/b")
        );
        let read = store.read(&path!("a/b")).await.unwrap().unwrap();
        assert_eq!(read.as_value(), Some(&Value::from(3i64)));
        assert!(store.read(&path!("missing")).await.unwrap().is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sync_host_stores_round_trip_on_the_blocking_pool() {
        let store = host_store(structfs_core_store::MemoryStore::new());
        store
            .write(&path!("k"), Record::parsed(Value::from("v")))
            .await
            .unwrap();
        let read = store.read(&path!("k")).await.unwrap().unwrap();
        assert_eq!(read.as_value(), Some(&Value::from("v")));
    }
}
