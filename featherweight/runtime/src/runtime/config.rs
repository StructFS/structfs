//! [`RuntimeConfig`]: everything a runtime is configured with, and the
//! builder and registration methods that fill it in.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use super::loader::{ArtifactLoader, CoreWasmDriver, WasmBlockDriver};
use crate::core_wasm::{CoreWasmBlock, CoreWasmEngine};
use crate::determinism::Determinism;
use crate::iso::{LogSink, StderrLog};
use crate::metering::Metering;
use crate::namespace::HostStore;
use crate::native::NativeBlockFactory;
use crate::stdio::Stdio;
use crate::transcript::TranscriptMode;

/// Picks the stdio backend for a block by name; `None` falls through to
/// the block definition's `stdio` field.
pub type StdioProvider = dyn Fn(&str) -> Option<Arc<dyn Stdio>> + Send + Sync;

/// Everything a [`Runtime`] is configured with, fixed before it exists.
///
/// Build one with [`RuntimeConfig::new`] and the `with_*` methods, add
/// registrations with the `register_*` methods, then hand it to
/// [`Runtime::new`]. A running runtime cannot be reconfigured: every
/// block of every assembly it instantiates sees the same configuration.
///
/// [`Runtime`]: crate::Runtime
/// [`Runtime::new`]: crate::Runtime::new
pub struct RuntimeConfig {
    pub(super) handle: tokio::runtime::Handle,
    /// The executor a [`RuntimeConfig::standalone`] built, which the
    /// runtime owns (and shuts down when it is dropped).
    pub(super) executor: Option<OwnedExecutor>,
    pub(super) timeout: Duration,
    pub(super) call_budget: Arc<crate::admission::CallBudget>,
    pub(super) execution: Option<crate::execution::ExecutionScope>,
    pub(super) log: Arc<dyn LogSink>,
    pub(super) stdio_provider: Arc<StdioProvider>,
    pub(super) metering: Metering,
    pub(super) transcripts: TranscriptMode,
    pub(super) effect_payloads: bool,
    pub(super) determinism: Determinism,
    pub(super) session: Option<HostStore>,
    pub(super) observations: Option<HostStore>,
    pub(super) core_engine: Option<Arc<CoreWasmEngine>>,
    pub(super) builtins: HashMap<String, Arc<dyn NativeBlockFactory>>,
    pub(super) loaders: Vec<Arc<dyn ArtifactLoader>>,
    pub(super) artifacts: HashMap<String, Arc<dyn WasmBlockDriver>>,
    pub(super) landing_hook: Option<LandingHook>,
    pub(super) restore_hook: Option<LandingHook>,
}

/// A Tokio runtime a [`RuntimeConfig::standalone`] built and the
/// [`Runtime`](crate::Runtime) owns: shut down by
/// [`Runtime::shutdown_executor`](crate::Runtime::shutdown_executor) or when
/// dropped (waiting at most [`RuntimeConfig::STANDALONE_SHUTDOWN`]); never
/// waiting from a Tokio thread, where blocking is not allowed.
pub(crate) struct OwnedExecutor {
    executor: Option<tokio::runtime::Runtime>,
    /// Set before the executor shuts down: what management stores check
    /// (at no cost) to answer `cancelled` instead of calling into it.
    closed: Arc<AtomicBool>,
}

impl OwnedExecutor {
    /// The flag its shutdown sets.
    pub(crate) fn closed(&self) -> Arc<AtomicBool> {
        self.closed.clone()
    }

    /// Shut the executor down, waiting at most `timeout` for its tasks (none
    /// from a Tokio thread). Blocking-pool work still running then is not
    /// cancelled: it finishes on its own, detached thread.
    pub(crate) fn shutdown(&mut self, timeout: Duration) {
        self.closed.store(true, Ordering::SeqCst);
        if let Some(executor) = self.executor.take() {
            if tokio::runtime::Handle::try_current().is_ok() {
                executor.shutdown_background();
            } else {
                executor.shutdown_timeout(timeout);
            }
        }
    }
}

impl Drop for OwnedExecutor {
    fn drop(&mut self) {
        self.shutdown(RuntimeConfig::STANDALONE_SHUTDOWN);
    }
}

/// Awaited by a replaying Block's driver once its replay reaches its
/// landing (its stamp there reported) and before it lands, with the
/// Block's transcript key: a test's way to act in that window.
#[doc(hidden)]
pub type LandingHook = Arc<
    dyn Fn(&str) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync,
>;

impl RuntimeConfig {
    /// Defaults: a 30 s per-operation deadline, an unbounded shared call
    /// budget, stderr logging, no transcripts, live determinism, no fuel
    /// cap, and no registrations. Blocks run on `handle`'s runtime.
    pub fn new(handle: tokio::runtime::Handle) -> Self {
        Self {
            handle,
            executor: None,
            timeout: Duration::from_secs(30),
            call_budget: crate::admission::CallBudget::shared(Default::default()),
            execution: None,
            log: Arc::new(StderrLog),
            stdio_provider: Arc::new(|_| None),
            metering: Metering::default(),
            transcripts: TranscriptMode::Off,
            effect_payloads: false,
            determinism: Determinism::Live,
            session: None,
            observations: None,
            core_engine: None,
            builtins: HashMap::new(),
            loaders: Vec::new(),
            artifacts: HashMap::new(),
            landing_hook: None,
            restore_hook: None,
        }
    }

    /// [`Self::new`]'s defaults over an executor the runtime owns: the
    /// entry point for a synchronous embedder, which never builds, enters
    /// or names a Tokio runtime. This builds a private multi-thread Tokio
    /// runtime (as many workers as cores, its blocking pool, timers) that
    /// the [`Runtime`](crate::Runtime) frozen from this configuration keeps.
    /// Drive it from plain threads with
    /// [`ManagementStore::blocking`](crate::ManagementStore::blocking).
    ///
    /// Shutting it down — [`Runtime::shutdown_executor`](crate::Runtime::shutdown_executor),
    /// or dropping the runtime, which waits up to
    /// [`Self::STANDALONE_SHUTDOWN`] — is not a graceful shutdown of its
    /// instances: their Blocks get no `iso/shutdown` request and their
    /// owners' cleanup no `close`/`join`; async tasks are dropped where they
    /// stand, and blocking-pool work still running at the deadline (a host
    /// store or native block stuck in a call) is not cancelled but left to
    /// finish on its own, detached thread. Release the instances first (a
    /// Null write to their handles). Afterwards the blocking facade answers
    /// `cancelled`.
    pub fn standalone() -> crate::Result<Self> {
        Self::standalone_with_workers(None)
    }

    /// [`Self::standalone`] with `workers` worker threads (`None`: as many
    /// as cores). The blocking pool is separate and grows on demand.
    pub fn standalone_with_workers(workers: Option<usize>) -> crate::Result<Self> {
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        if let Some(workers) = workers {
            builder.worker_threads(workers);
        }
        let executor = builder.thread_name("featherweight").enable_all().build()?;
        let mut config = Self::new(executor.handle().clone());
        config.executor = Some(OwnedExecutor {
            executor: Some(executor),
            closed: Arc::new(AtomicBool::new(false)),
        });
        Ok(config)
    }

    /// The Tokio executor the runtime frozen from this configuration runs
    /// on (a [standalone](Self::standalone) one's own), for host stores
    /// built before it ([`Runtime::handle`](crate::Runtime::handle) after).
    pub fn handle(&self) -> &tokio::runtime::Handle {
        &self.handle
    }

    /// How long dropping a [standalone](Self::standalone) runtime waits for
    /// its executor's tasks to finish.
    pub const STANDALONE_SHUTDOWN: Duration = Duration::from_secs(5);

    /// Await `hook` (with the Block's transcript key) before a restored
    /// Block's driver applies its checkpoint (tests only: it widens the
    /// window after the restore answers on purpose).
    #[doc(hidden)]
    pub fn with_restore_hook(mut self, hook: LandingHook) -> Self {
        self.restore_hook = Some(hook);
        self
    }

    /// Await `hook` between a replay's landing being reported and the
    /// landing itself (tests only: it widens that window on purpose).
    #[doc(hidden)]
    pub fn with_landing_hook(mut self, hook: LandingHook) -> Self {
        self.landing_hook = Some(hook);
        self
    }

    /// Set the per-operation deadline for routed calls (default 30s).
    ///
    /// A parked handle read can legitimately outlast this; callers of such
    /// paths should use handles rather than long synchronous calls.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Share a live call budget across request runtimes; saturated calls
    /// fail immediately as Overloaded. For per-request limits, pass a child
    /// of the shared tenant/global budget. Update limits on the retained
    /// budget handle rather than replacing it.
    pub fn with_call_budget(mut self, budget: Arc<crate::admission::CallBudget>) -> Self {
        self.call_budget = budget;
        self
    }

    /// Apply one absolute deadline/cancellation scope to all blocks, routed
    /// calls and providers in this runtime. Use a fresh runtime per request.
    pub fn with_execution_scope(mut self, scope: crate::execution::ExecutionScope) -> Self {
        self.execution = Some(scope);
        self
    }

    /// Replace the log sink (default: stderr).
    pub fn with_log_sink(mut self, log: Arc<dyn LogSink>) -> Self {
        self.log = log;
        self
    }

    /// Override stdio selection by block name (checked before the block
    /// definition's `stdio` field). Used by tests and embedders.
    pub fn with_stdio_provider(mut self, provider: Arc<StdioProvider>) -> Self {
        self.stdio_provider = provider;
        self
    }

    /// Set per-run guest metering (the fuel cap) for wasm blocks. Epoch
    /// interruption is an engine concern and always on.
    pub fn with_metering(mut self, metering: Metering) -> Self {
        self.metering = metering;
        self
    }

    /// Give every ordinary turn of a turn-driven core-wasm Block a budget
    /// of `quantum` in its primary unit, in place of its manifest's
    /// `turn.quantum` (spec 16, *The manifest*: the host chooses each
    /// budget). The rest of the metering is kept.
    pub fn with_turn_quantum(mut self, quantum: u64) -> Self {
        self.metering = self.metering.with_turn_quantum(quantum);
        self
    }

    /// Set the transcript mode (spec 12; default: [`TranscriptMode::Off`]).
    ///
    /// `Record` executes live and appends every boundary answer to each
    /// block's transcript store; `Replay` answers every boundary operation
    /// from the transcript and never consults the live world. Transcripts are
    /// per-block, keyed by block name through the mode's provider.
    /// Orthogonal to [`RuntimeConfig::with_determinism`] — mix and match.
    ///
    /// What is recorded follows each path's determinism class (spec 12),
    /// as a store opted in with [`HostStore::with_meta_lens`] declares it
    /// in its meta lens (`class`), pinned into the transcript as it is
    /// learned (a replay classifies from those pins alone): an
    /// `observation` operation stays off the transcript and is served live
    /// even under replay; an `effect` write records its acknowledgement and
    /// payload digest (the payload too with
    /// [`RuntimeConfig::with_effect_payloads`]); an `input`, or a path that
    /// declares no class, has its reads recorded whole and its writes as
    /// acknowledgement and payload digest.
    pub fn with_transcripts(mut self, transcripts: TranscriptMode) -> Self {
        self.transcripts = transcripts;
        self
    }

    /// Keep `effect` writes' payloads on recorded transcripts, for
    /// inspection (default: off — an effect's payload is an output of the
    /// run, and replay needs only its acknowledgement and digest). Applies
    /// to the `/iso` effects of spec 12 (stdout, stderr, logs, responses,
    /// the declared interface, shutdown completion) and to every wired
    /// path whose store declares `class: effect`. Replay ignores kept
    /// payloads.
    pub fn with_effect_payloads(mut self, keep: bool) -> Self {
        self.effect_payloads = keep;
        self
    }

    /// Set the determinism mode (spec 12; default: [`Determinism::Live`]).
    ///
    /// Three levels, chosen per run:
    ///
    /// - `Live` — the performance mode: real clock and entropy, blocks
    ///   fully parallel, no scheduler, and the determinism hooks cost a
    ///   `None` check.
    /// - `Seeded` — deterministic sources: two runs with one seed see
    ///   the same `/iso/time` and `/iso/random` answers; blocks still
    ///   run in parallel at full speed.
    /// - `Simulation` — Antithesis-style: `Seeded` plus the seeded
    ///   deterministic scheduler, so cross-block interleaving — racy
    ///   assemblies included — is one reproducible run per seed, with
    ///   deadlocks detected. Blocks run one turn at a time: this trades
    ///   throughput for reproducibility, which is why it is a mode and
    ///   not the default. Deadlock detection exists only in this mode.
    ///
    /// Orthogonal to [`RuntimeConfig::with_transcripts`] — mix and match: a
    /// seeded run can be recorded, and recording a live run is a record
    /// of what happened, not a promise it can be reproduced.
    pub fn with_determinism(mut self, determinism: Determinism) -> Self {
        self.determinism = determinism;
        self
    }

    /// Attach a session log (spec 12): an assembly-wide, arrival-order
    /// forensic witness of every block's boundary operations, written to
    /// `store` with the append-log convention. Observation-class — it
    /// answers nothing, replay never reads it, and it works in every
    /// mode: live (a flight recorder with no transcripts), recording
    /// (entries link into the transcripts), and replay (the re-run's own
    /// timeline). Orthogonal to transcripts and determinism — mix freely.
    pub fn with_session_log(mut self, store: HostStore) -> Self {
        self.session = Some(store);
        self
    }

    /// Attach an observation log (spec 16, *A separate witness*): every
    /// operation of every Block's observation turns, which no transcript
    /// and no session log sees, witnessed in the session log's entry shape
    /// on its own timeline (its own `seq`). Attaching a viewer, or not,
    /// leaves the session log and every transcript byte-identical.
    pub fn with_observation_log(mut self, store: HostStore) -> Self {
        self.observations = Some(store);
        self
    }

    /// Share one core-wasm engine with the built-in `.wasm` loader (and
    /// with other runtimes). Without this, the runtime creates one engine
    /// on first use (`CoreWasmEngine::new(1)`: at most 10,000 concurrent
    /// core-wasm runs and 64 MiB per store) and shares it across every
    /// artifact it loads. A block that starts when every slot is taken
    /// waits, within its execution scope, until one frees.
    pub fn with_core_engine(mut self, engine: Arc<CoreWasmEngine>) -> Self {
        self.core_engine = Some(engine);
        self
    }

    /// Register a native block under `builtin:{name}`.
    pub fn register_builtin(
        &mut self,
        name: impl Into<String>,
        factory: Arc<dyn NativeBlockFactory>,
    ) {
        self.builtins.insert(name.into(), factory);
    }

    /// Register a binding adapter's artifact loader. Registered loaders
    /// are consulted before the built-in core-wasm loader, most recently
    /// registered first.
    pub fn register_loader(&mut self, loader: Arc<dyn ArtifactLoader>) {
        self.loaders.insert(0, loader);
    }

    /// Register an already-prepared artifact from any external adapter
    /// under an assembly artifact identifier. The host controls
    /// preparation concurrency, caching and artifact identity.
    pub fn register_artifact(&mut self, name: impl Into<String>, driver: Arc<dyn WasmBlockDriver>) {
        self.artifacts.insert(name.into(), driver);
    }

    /// Register host-resolved core code under an assembly artifact identifier.
    /// Share a prepared block across fresh session runtimes with this method.
    pub fn register_core_artifact(&mut self, name: impl Into<String>, block: Arc<CoreWasmBlock>) {
        self.register_artifact(name, Arc::new(CoreWasmDriver(block)));
    }
}
