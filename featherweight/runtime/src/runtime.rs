//! The Featherweight runtime: assembly instantiation, lazy block startup,
//! server-protocol routing, lifecycle, and shutdown.
//!
//! - [`config`]: [`RuntimeConfig`] and its builders and registrations.
//! - [`loader`]: the driver/loader traits and the built-in core-wasm loader.
//! - [`instantiate`]: assembly instantiation, transcript-key claims, rollback.
//! - [`start`]: lazy block startup, the block's run, and its outcome.
//! - [`request`]: server-protocol call paths and [`AssemblyRequest`].
//! - [`instance`]: the [`AssemblyInstance`] store surface.
//! - [`shutdown`]: one-deadline shutdown and [`ShutdownReport`].

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use crate::assembly::AssemblyDef;
use crate::block::{BlockId, ShutdownMode};
use crate::determinism::Determinism;
use crate::error::Result;
use crate::iso::LogSink;
use crate::metering::Metering;
use crate::namespace::HostStore;
use crate::native::NativeBlockFactory;
use crate::session::SessionLog;
use crate::spawn::SpawnProtocol;
use crate::transcript::TranscriptMode;
use crate::turnstile::Turnstile;

mod config;
mod instance;
mod instantiate;
mod loader;
mod request;
mod shutdown;
mod start;

#[doc(hidden)]
pub use config::LandingHook;
pub use config::{RuntimeConfig, StdioProvider};
pub use instance::AssemblyInstance;
pub(crate) use instance::{register_spawned, SpawnedChildren};
pub(crate) use instantiate::{determinism_value, same_determinism, Source};
pub use loader::{ArtifactLoader, WasmBlockDriver};
pub use request::AssemblyRequest;
pub use shutdown::ShutdownReport;
#[cfg(test)]
pub(crate) use shutdown::BETWEEN_CELLS_AND_HOLDS;

use loader::CoreWasmLoader;
use start::BlockRuntime;

/// Shared runtime context: the frozen configuration, the block registry,
/// and the deterministic scheduler when simulation is on.
pub(crate) struct RtCtx {
    handle: tokio::runtime::Handle,
    cleanup: Arc<structfs_service::CleanupSupervisor>,
    timeout: Duration,
    call_budget: Arc<crate::admission::CallBudget>,
    execution: Option<crate::execution::ExecutionScope>,
    log: Arc<dyn LogSink>,
    stdio_provider: Arc<StdioProvider>,
    metering: Metering,
    transcript_mode: TranscriptMode,
    /// Keep `effect` writes' payloads on recorded transcripts.
    effect_payloads: bool,
    determinism: Determinism,
    /// The session log (spec 12): the assembly-wide forensic witness,
    /// when one is attached.
    session: Option<Arc<SessionLog>>,
    /// The observation log (spec 16): observation turns' operations.
    observations: Option<Arc<SessionLog>>,
    /// Awaited before a replay lands (tests only).
    landing_hook: Option<config::LandingHook>,
    /// Awaited before a restored Block applies its checkpoint (tests only).
    restore_hook: Option<config::LandingHook>,
    /// The deterministic scheduler, when Determinism::Simulation is on.
    turnstile: Option<Arc<Turnstile>>,
    /// Ordered, so every walk of the registry (deadlock handling included)
    /// happens in an order that is a function of the assembly's shape.
    blocks: Mutex<BTreeMap<BlockId, Arc<BlockRuntime>>>,
    /// How many times each transcript key base has been claimed, for the
    /// `#n` suffix on reuse.
    transcript_keys: Mutex<HashMap<String, u64>>,
    runtime: Weak<RuntimeInner>,
}

/// Take the driver task handles out of removed registrations (blocks never
/// started have none).
fn take_tasks(blocks: &[Arc<BlockRuntime>]) -> Vec<tokio::task::JoinHandle<()>> {
    blocks
        .iter()
        .filter_map(|block| block.task.lock().unwrap_or_else(|e| e.into_inner()).take())
        .collect()
}

/// Provider owners for each assembly bound this many resources.
const PROVIDER_RESOURCES: usize = 65536;

impl RtCtx {
    /// Run a future to completion from a blocking thread (native blocks).
    pub(crate) fn block_on<T>(&self, fut: impl std::future::Future<Output = T>) -> T {
        self.handle.block_on(fut)
    }

    fn lock_blocks(&self) -> std::sync::MutexGuard<'_, BTreeMap<BlockId, Arc<BlockRuntime>>> {
        self.blocks.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Remove `cells`' registrations and return them. The caller drops them
    /// after the registry lock is released (it is, on return): a
    /// registration may hold the last reference to another assembly — an
    /// import holding its instance — whose own drop takes the lock.
    fn deregister(&self, cells: &[Arc<crate::block::BlockCell>]) -> Vec<Arc<BlockRuntime>> {
        let mut blocks = self.lock_blocks();
        cells
            .iter()
            .filter_map(|cell| blocks.remove(&cell.id))
            .collect()
    }

    /// Join driver tasks nobody else will await, under the cleanup
    /// supervisor (a failed join is counted in its reports).
    fn supervise_joins(&self, what: &'static str, tasks: Vec<tokio::task::JoinHandle<()>>) {
        self.supervise(what, |_cancel| async move {
            for task in tasks {
                task.await.map_err(|e| {
                    structfs_core_store::Error::store("runtime", "join", e.to_string())
                })?;
            }
            Ok(())
        });
    }

    pub(crate) fn execution_scope(&self) -> Option<crate::execution::ExecutionScope> {
        self.execution.clone()
    }

    pub(crate) fn turnstile(&self) -> Option<&Arc<Turnstile>> {
        self.turnstile.as_ref()
    }

    pub(crate) fn determinism(&self) -> &Determinism {
        &self.determinism
    }

    /// The test hook awaited before a replay lands, if one is set.
    pub(crate) fn landing_hook(&self) -> Option<&config::LandingHook> {
        self.landing_hook.as_ref()
    }

    /// The test hook awaited before a restored Block applies its
    /// checkpoint, if one is set.
    pub(crate) fn restore_hook(&self) -> Option<&config::LandingHook> {
        self.restore_hook.as_ref()
    }

    /// Run cleanup work that must outlive its caller — joining a failed
    /// instantiation's tasks, escalating a released spawn handle's
    /// shutdown — under the runtime's cleanup supervisor, so it is joined
    /// and a failure is counted in `Runtime::cleanup_supervisor().reports()`.
    /// When the supervisor is full the work still runs, unsupervised.
    pub(crate) fn supervise<F, Fut>(&self, what: &'static str, work: F)
    where
        F: FnOnce(structfs_service::handles::CancelToken) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = std::result::Result<(), structfs_core_store::Error>>
            + Send
            + 'static,
    {
        match self
            .cleanup
            .owner(structfs_service::OwnerLimits::default().with_resources(1))
        {
            // Dropping the owner closes its admissions; the supervisor keeps
            // the work and its outcome until it finishes.
            Ok(owner) => {
                if let Err(error) = owner.handle().spawn(work) {
                    tracing::warn!(%error, what, "could not supervise cleanup work");
                }
            }
            Err(error) => {
                tracing::warn!(%error, what, "cleanup supervisor full; running unsupervised");
                self.handle.spawn(async move {
                    let _ = work(structfs_service::handles::CancelToken::new()).await;
                });
            }
        }
    }
}

/// The shared core of a [`Runtime`], referenced by spawn/management
/// stores so blocks can instantiate assemblies through the store surface.
pub(crate) struct RuntimeInner {
    ctx: Arc<RtCtx>,
    builtins: HashMap<String, Arc<dyn NativeBlockFactory>>,
    loaders: Vec<Arc<dyn ArtifactLoader>>,
    prepared: HashMap<String, Arc<dyn WasmBlockDriver>>,
}

impl RuntimeInner {
    /// The shared runtime context (for grant stores and spawn surfaces).
    pub(crate) fn ctx(&self) -> Arc<RtCtx> {
        self.ctx.clone()
    }
}

/// The Featherweight runtime.
///
/// Holds the frozen [`RuntimeConfig`], the block registry, and the shared
/// context. Blocks run as async tasks on the configured Tokio runtime;
/// native blocks use its blocking pool.
pub struct Runtime {
    inner: Arc<RuntimeInner>,
    /// A [standalone](RuntimeConfig::standalone) runtime's own executor.
    /// Declared after `inner`, so the registry goes first and the executor
    /// shuts down last.
    executor: Option<config::OwnedExecutor>,
}

impl Runtime {
    /// Freeze `config` into a runtime.
    pub fn new(config: RuntimeConfig) -> Self {
        let RuntimeConfig {
            handle,
            executor,
            timeout,
            call_budget,
            execution,
            log,
            stdio_provider,
            metering,
            transcripts,
            effect_payloads,
            determinism,
            session,
            observations,
            core_engine,
            builtins,
            mut loaders,
            artifacts,
            landing_hook,
            restore_hook,
        } = config;
        // The built-in core-wasm loader is consulted last.
        let core = CoreWasmLoader {
            engine: std::sync::OnceLock::new(),
        };
        if let Some(engine) = core_engine {
            let _ = core.engine.set(engine);
        }
        loaders.push(Arc::new(core));
        let inner = Arc::new_cyclic(|weak: &Weak<RuntimeInner>| {
            let turnstile = determinism.simulation_seed().map(|seed| {
                let turnstile = Turnstile::with_handle(seed, Some(handle.clone()));
                let runtime = weak.clone();
                // A wedged schedule can never recover on its own (all wakes
                // happen on turns), so shut the assembly down loudly — in
                // registry order, which under simulation is key order.
                turnstile.set_deadlock_handler(move || {
                    if let Some(runtime) = runtime.upgrade() {
                        let blocks: Vec<_> = runtime.ctx.lock_blocks().values().cloned().collect();
                        // Every Block's shutdown first, so none of a held
                        // instance wakes to its holds' end before its own
                        // request (spec 16: it ends at its gate, a stop).
                        for block in &blocks {
                            block.cell.request_shutdown(ShutdownMode::Immediate);
                        }
                        for block in blocks {
                            // Every instance is shut down: its holds go too.
                            if let Some((holds, _)) = block.cell.holds() {
                                holds.shut_down();
                            }
                            // Free any caller stuck awaiting this block: the
                            // cycle means its response is never coming.
                            block.cell.fail_in_flight();
                        }
                    }
                });
                turnstile
            });
            RuntimeInner {
                ctx: Arc::new(RtCtx {
                    cleanup: Arc::new(structfs_service::CleanupSupervisor::with_handle(
                        PROVIDER_RESOURCES,
                        handle.clone(),
                    )),
                    handle,
                    timeout,
                    call_budget,
                    execution,
                    log,
                    stdio_provider,
                    metering,
                    transcript_mode: transcripts,
                    effect_payloads,
                    determinism,
                    session: session.map(SessionLog::new),
                    observations: observations.map(SessionLog::new),
                    landing_hook,
                    restore_hook,
                    turnstile,
                    blocks: Mutex::new(BTreeMap::new()),
                    transcript_keys: Mutex::new(HashMap::new()),
                    runtime: weak.clone(),
                }),
                builtins,
                loaders,
                prepared: artifacts,
            }
        });
        Self { inner, executor }
    }

    /// Drop the runtime, then shut down the executor it owns (a
    /// [standalone](RuntimeConfig::standalone) runtime's), waiting at most
    /// `timeout` for its tasks — what dropping it does with
    /// [`RuntimeConfig::STANDALONE_SHUTDOWN`], with a bound of the host's
    /// choosing. From a Tokio thread it does not wait. A runtime over an
    /// embedder's executor ([`RuntimeConfig::new`]) leaves it running.
    ///
    /// This is not a graceful shutdown of the instances: release them first
    /// (or `AssemblyInstance::shutdown` them). Async tasks are dropped where
    /// they stand; blocking-pool work still running at `timeout` (a host
    /// store or native block stuck in a call) is not cancelled but left to
    /// finish on its own, detached thread. Afterwards a blocking management
    /// store answers `cancelled`.
    pub fn shutdown_executor(self, timeout: std::time::Duration) {
        let Self { inner, executor } = self;
        drop(inner);
        if let Some(mut executor) = executor {
            executor.shutdown(timeout);
        }
    }

    /// The Tokio executor this runtime's Blocks run on: the embedder's
    /// ([`RuntimeConfig::new`]) or the one a
    /// [standalone](RuntimeConfig::standalone) runtime owns. Hand it to
    /// host stores that need one, such as an async store bridged for a
    /// Block's imports (`featherweight::network::NetworkGrant::import`
    /// takes it), so a synchronous embedder never builds a Tokio runtime of
    /// its own. Once [`Runtime::shutdown_executor`] has run (or the
    /// runtime dropped), a standalone runtime's handle spawns nothing.
    pub fn handle(&self) -> tokio::runtime::Handle {
        self.inner.ctx.handle.clone()
    }

    /// Retain this supervisor through host shutdown to observe provider cleanup
    /// (and the shutdown of released spawn handles) even when an instance or its
    /// shutdown future is dropped.
    pub fn cleanup_supervisor(&self) -> Arc<structfs_service::CleanupSupervisor> {
        self.inner.ctx.cleanup.clone()
    }

    /// Number of retained block registrations, including lazy blocks.
    /// The deterministic scheduler, under `Simulation` (tests read its draw
    /// state).
    #[cfg(test)]
    pub(crate) fn turnstile(&self) -> Option<Arc<Turnstile>> {
        self.inner.ctx.turnstile().cloned()
    }

    pub fn registered_blocks(&self) -> usize {
        self.inner.ctx.lock_blocks().len()
    }

    /// Instantiate an assembly definition.
    ///
    /// `imports` provides stores for the definition's declared imports;
    /// `base_dir` resolves relative artifact paths (wasm files, nested
    /// definitions). On error nothing stays registered: blocks already
    /// created (nested assemblies included) are shut down and deregistered.
    ///
    /// This call blocks: it reads nested definition files, parses them,
    /// and loads and compiles wasm artifacts on the calling thread. From
    /// async code use [`Runtime::instantiate_async`], which does that work
    /// on the blocking pool instead of stalling an async worker.
    pub fn instantiate(
        &self,
        def: &AssemblyDef,
        imports: HashMap<String, HostStore>,
        base_dir: &std::path::Path,
    ) -> Result<Arc<AssemblyInstance>> {
        self.inner.instantiate(def, imports, base_dir)
    }

    /// [`Runtime::instantiate`] for async callers: file reads, parsing and
    /// artifact compilation run on the runtime's blocking pool, so other
    /// tasks — on a current-thread runtime, every other task — keep
    /// running meanwhile. Cancel-safe: dropping the future before it
    /// resolves shuts down whatever the instantiation produced, under the
    /// runtime's cleanup supervisor.
    pub async fn instantiate_async(
        &self,
        def: &AssemblyDef,
        imports: HashMap<String, HostStore>,
        base_dir: &std::path::Path,
    ) -> Result<Arc<AssemblyInstance>> {
        self.inner.instantiate_async(def, imports, base_dir).await
    }

    /// The runtime's management surface, as a store (spec 08: the
    /// management API is StructFS; spec 16, *The Management Store*).
    ///
    /// Its `instances` collection is the protocol blocks with the `spawn`
    /// grant see at `iso/proc`: writing an assembly definition (as a Value)
    /// to `instances` instantiates it and returns
    /// `instances/outstanding/{id}`; reading the handle returns status;
    /// reading `…/wait` parks until terminal; a Null write shuts the
    /// assembly down. Each handle also serves the instance's holds and
    /// turns: `paused`, and `blocks/<b>/{turn, step}`; its `checkpoints`
    /// takes checkpoints, which the store's `checkpoints`, `pages` and
    /// `blobs` hold, and writing `{"from": …}` to `instances` restores one.
    pub fn management_store(&self, base_dir: &std::path::Path) -> crate::ManagementStore {
        let archive = crate::archive::Archive::new();
        let instances = SpawnProtocol::store(
            Arc::downgrade(&self.inner),
            base_dir.to_path_buf(),
            self.inner.ctx.handle.clone(),
            // The host has no block namespace; grants are a spawner
            // concept.
            None,
            // The host owns these handles: no assembly's shutdown covers
            // them — release (or shut down) each one.
            None,
        );
        // Restores read their checkpoints, pages and blobs from it.
        instances.protocol().set_archive(archive.clone());
        crate::ManagementStore::new(
            instances,
            archive,
            self.inner.ctx.handle.clone(),
            self.executor.as_ref().map(config::OwnedExecutor::closed),
        )
    }
}
