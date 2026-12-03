//! Host side of the core-wasm binding
//! ([spec 11](https://github.com/StructFS/structfs/blob/main/isotope/spec/11-core-wasm-binding.md)).
//!
//! Plain wasm core modules import `read` and `write` from the `structfs`
//! module — and, to move byte strings with no codec, `read_bytes` and
//! `write_bytes` (spec 11, *Byte payloads*) — and export `memory`,
//! `block_alloc`, `manifest`, and `run`.
//! No component tooling is involved: `cargo build --target
//! wasm32-unknown-unknown` output (or hand-written wat) runs directly.
//!
//! Result delivery: the host calls the guest's `block_alloc`, copies the
//! payload into the returned buffer, and stores `{ptr, len}` (two
//! little-endian u32s) at the caller-provided ret pointer. For the
//! `manifest` export the roles turn around: the host takes the record from
//! `block_alloc(8)` (which the binding requires to be 8-aligned) and the
//! guest fills it. Calls are stateless; the typed error taxonomy crosses
//! as negative status codes ([`crate::protocol::ErrorKind::status`]).
//!
//! There is one engine model: a [`CoreWasmEngine`] compiles and inspects
//! an artifact once ([`CoreWasmEngine::prepare`]), and every run of the
//! resulting [`CoreWasmBlock`] gets a fresh Wasmtime store. The import
//! bodies are written once (in `imports`) and instantiated for the
//! synchronous and the asynchronous linker. They are public
//! ([`add_to_linker`], [`add_to_linker_async`], over [`CoreImports`]), so
//! an adapter's driver can run this binding with its own run loop.
//!
//! Memory: a block's manifest may declare the most linear memory it needs
//! (`"memory": {"max": <bytes>}`, spec 11 *Declared memory*). It is
//! admitted against the engine's ceiling at preparation (a need above it
//! is a `resource_limit` error naming both) and against a run policy's
//! tighter ceiling at each run. An undeclared need gets 64 MiB, or the
//! engine's explicit limit when it has one ([`crate::adapter::MemoryBudget`]).

use std::sync::Arc;

use structfs_core_store::{
    AsyncReader, AsyncWriter, Codec, Error as StoreError, Format, NoCodec, Path, Reader, Record,
    Writer,
};
use structfs_service::handles::CancelToken;
use wasmtime::{Engine, Module, Store};

use crate::adapter;
use crate::error::{Result, RuntimeError};
use crate::protocol::status;
use crate::{ExecutionMeter, ExecutionOutcome, ExecutionPolicy, GrowthFailure};

mod imports;

pub use imports::{add_to_linker, add_to_linker_async, CoreImports};
use imports::{async_linker, checked_range, sync_linker, CoreState};

/// A no-op store for use during manifest retrieval.
///
/// Returns `None` for all reads and echoes the path back for writes.
/// The guest's `manifest()` function should not need store access.
/// Public for binding adapters, which face the same bootstrap: the
/// manifest is retrieved before any store bridge exists.
pub struct NoOpStore;

impl Reader for NoOpStore {
    fn read(&mut self, _path: &Path) -> std::result::Result<Option<Record>, StoreError> {
        Ok(None)
    }
}

impl Writer for NoOpStore {
    fn write(&mut self, path: &Path, _record: Record) -> std::result::Result<Path, StoreError> {
        Ok(path.clone())
    }
}

#[async_trait::async_trait]
impl AsyncReader for NoOpStore {
    async fn read_async(&mut self, path: &Path) -> std::result::Result<Option<Record>, StoreError> {
        self.read(path)
    }
}
#[async_trait::async_trait]
impl AsyncWriter for NoOpStore {
    async fn write_async(
        &mut self,
        path: &Path,
        record: Record,
    ) -> std::result::Result<Path, StoreError> {
        self.write(path, record)
    }
}

/// Shared compilation service for fresh guest stores. Create inside Tokio and
/// keep its executor alive until all prepared artifacts and runs finish: the
/// engine's epoch ticker, its compilations, and synchronous runs all use that
/// runtime. Artifact retention/eviction belongs to the embedding host.
pub struct CoreWasmEngine {
    engine: Engine,
    handle: tokio::runtime::Handle,
    _ticker: adapter::EpochTicker,
    compilation: Arc<tokio::sync::Semaphore>,
    /// The ceiling a block's declared memory (and a run policy) is
    /// admitted against, and the grant for a block that declares none.
    memory: adapter::MemoryBudget,
    sessions: Arc<tokio::sync::Semaphore>,
}

/// Reserves every guest slot needed by an assembly before any block starts.
/// Keep all artifacts bound to this reservation in a request-scoped runtime.
pub struct CoreWasmSession {
    engine: Arc<CoreWasmEngine>,
    slots: Arc<tokio::sync::Semaphore>,
    _reservation: tokio::sync::OwnedSemaphorePermit,
}

impl CoreWasmEngine {
    /// One engine and one 10 ms epoch ticker; at most `compile_parallelism`
    /// compilations run concurrently. No guest memory is shared.
    ///
    /// At most 10,000 runs hold a store at once; a run that finds every
    /// slot taken waits for one, cancellably and within its deadline —
    /// observe the pressure with [`CoreWasmEngine::available_sessions`].
    /// Each store gets the linear memory its block's manifest declares, up
    /// to a 4 GiB ceiling ([`adapter::DEFAULT_MEMORY_CEILING`]), or 64 MiB
    /// when it declares none ([`adapter::MemoryBudget::default`]). Use
    /// [`CoreWasmEngine::with_limits`] for other caps; a runtime's built-in
    /// `.wasm` loader uses these defaults unless given an engine with
    /// `RuntimeConfig::with_core_engine`.
    pub fn new(compile_parallelism: usize) -> Result<Arc<Self>> {
        Self::build(
            compile_parallelism,
            10_000,
            adapter::MemoryBudget::default(),
            adapter::DEFAULT_EPOCH_INTERVAL,
        )
    }

    /// Bound active stores and per-store linear memory with an explicit
    /// `memory_limit` ([`adapter::MemoryBudget::explicit`]): the most a
    /// block's manifest may declare (a block that declares more is refused
    /// at preparation) or a run policy may grant, and what a block that
    /// declares nothing gets. Waiting for a store slot is cancellable; the
    /// HTTP edge must separately bound admission.
    pub fn with_limits(
        compile_parallelism: usize,
        max_sessions: usize,
        memory_limit: usize,
    ) -> Result<Arc<Self>> {
        Self::with_epoch_interval(
            compile_parallelism,
            max_sessions,
            memory_limit,
            adapter::DEFAULT_EPOCH_INTERVAL,
        )
    }

    /// Engine-wide epoch cadence: how often a running guest observes
    /// cancellation and its deadline. Any positive interval is accepted.
    /// Per-run policy never changes the shared ticker. `memory_limit` is
    /// explicit, as in [`CoreWasmEngine::with_limits`].
    pub fn with_epoch_interval(
        compile_parallelism: usize,
        max_sessions: usize,
        memory_limit: usize,
        epoch_interval: std::time::Duration,
    ) -> Result<Arc<Self>> {
        Self::build(
            compile_parallelism,
            max_sessions,
            adapter::MemoryBudget::explicit(memory_limit),
            epoch_interval,
        )
    }

    /// Bound active stores and choose the memory budget outright: its
    /// ceiling for declared needs and its grant for undeclared blocks
    /// ([`adapter::MemoryBudget::new`]).
    pub fn with_memory_budget(
        compile_parallelism: usize,
        max_sessions: usize,
        memory: adapter::MemoryBudget,
    ) -> Result<Arc<Self>> {
        Self::build(
            compile_parallelism,
            max_sessions,
            memory,
            adapter::DEFAULT_EPOCH_INTERVAL,
        )
    }

    fn build(
        compile_parallelism: usize,
        max_sessions: usize,
        memory: adapter::MemoryBudget,
        epoch_interval: std::time::Duration,
    ) -> Result<Arc<Self>> {
        if max_sessions == 0 || memory.ceiling() == 0 || memory.undeclared() == 0 {
            return Err(RuntimeError::EngineConfig(
                "session and memory limits must be positive".into(),
            ));
        }
        if compile_parallelism == 0 {
            return Err(RuntimeError::EngineConfig(
                "compile parallelism must be positive".into(),
            ));
        }
        let mut config = wasmtime::Config::new();
        adapter::configure_engine(&mut config);
        let engine = Engine::new(&config).map_err(|e| RuntimeError::EngineConfig(e.to_string()))?;
        let ticker = adapter::start_ticker(&engine, epoch_interval)?;
        Ok(Arc::new(Self {
            engine,
            handle: tokio::runtime::Handle::current(),
            _ticker: ticker,
            compilation: Arc::new(tokio::sync::Semaphore::new(compile_parallelism)),
            memory,
            sessions: Arc::new(tokio::sync::Semaphore::new(max_sessions)),
        }))
    }

    /// Execution slots currently free. A run that starts when this is zero
    /// waits (cancellably, within its deadline) until another run ends.
    pub fn available_sessions(&self) -> usize {
        self.sessions.available_permits()
    }

    /// Fail fast if the complete assembly cannot be admitted. Include lazy
    /// dependencies in `blocks`; dynamic spawning needs a separate reservation.
    pub fn reserve_session(self: &Arc<Self>, blocks: usize) -> Result<Arc<CoreWasmSession>> {
        let blocks = u32::try_from(blocks)
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| RuntimeError::Admission("invalid assembly block count".into()))?;
        let reservation = self
            .sessions
            .clone()
            .try_acquire_many_owned(blocks)
            .map_err(|_| RuntimeError::Admission("assembly capacity exhausted".into()))?;
        Ok(Arc::new(CoreWasmSession {
            engine: self.clone(),
            slots: Arc::new(tokio::sync::Semaphore::new(blocks as usize)),
            _reservation: reservation,
        }))
    }

    fn store_limits(&self, memory: usize, growth: GrowthFailure) -> adapter::BlockLimiter {
        adapter::BlockLimiter::new(memory, growth == GrowthFailure::Trap).single_instance()
    }

    /// Compile host-resolved bytes and inspect the manifest once using the same
    /// module. Callers verify artifact identity before preparation and cache the
    /// returned block under that identity. Each execution gets a fresh store.
    pub async fn prepare(self: &Arc<Self>, bytes: Vec<u8>) -> Result<CoreWasmBlock> {
        let permit = self
            .compilation
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| RuntimeError::Admission(e.to_string()))?;
        let engine = self.clone();
        self.handle
            .spawn_blocking(move || {
                let _permit = permit;
                engine.prepare_blocking(&bytes)
            })
            .await
            .map_err(|e| RuntimeError::task_failed("compile task", e))?
    }

    /// Compile and inspect on the calling thread. The runtime's built-in
    /// loader uses this; embedders use [`CoreWasmEngine::prepare`].
    pub(crate) fn prepare_blocking(self: &Arc<Self>, bytes: &[u8]) -> Result<CoreWasmBlock> {
        let module =
            Module::new(&self.engine, bytes).map_err(|e| RuntimeError::wasm("module", e))?;
        let initial = adapter::InitialMemory::of(&module.resources_required());
        // A memory that cannot start under the ceiling is refused before
        // anything runs.
        initial.check(self.memory.ceiling())?;
        let instantiation = adapter::instantiation_fuel(bytes);
        let (manifest, started, exports_turn) = self.inspect(&module, &initial, instantiation)?;
        // A need above the ceiling, or an initial memory above what the
        // block is admitted, is refused here, before any block of the
        // assembly starts.
        let declared_memory = adapter::declared_memory(&manifest)?;
        adapter::admit_initial(started, self.memory.admit(declared_memory)?)?;
        let turn = Self::turn_declaration(&manifest, exports_turn)?;
        // Declared caches against the memory they lie in: within what it
        // may grow to (the declared need, or the memory once instantiated),
        // leaving some of the memory present compared (spec 16, *Declared
        // caches*).
        let caches = crate::turn::manifest_caches(&manifest).unwrap_or_default();
        let pages = |bytes: usize| (bytes / crate::archive::PAGE_SIZE) as u64;
        let limit = pages(declared_memory.unwrap_or(started));
        crate::turn::check_caches(&caches, limit, pages(started)).map_err(|message| {
            RuntimeError::Store(StoreError::invalid_argument(format!("manifest: {message}")))
        })?;
        if let Some(turn) = &turn {
            Self::check_counters(&module, turn)?;
        }
        // Decided once, at load (spec 16, *Checkpointable modules*): only a
        // turn-driven Block can be held, so only its checkpoints are asked.
        let checkpointable = match &turn {
            Some(_) => checkpointable::decide(bytes),
            None => Err("it is run-driven".to_string()),
        };
        // Checked by `turn_declaration`.
        let arena = crate::turn::manifest_arena(&manifest).ok().flatten();
        Ok(CoreWasmBlock {
            engine: self.clone(),
            module,
            manifest,
            declared_memory,
            initial,
            turn,
            arena,
            checkpointable,
            instantiation,
            bytes: Arc::from(bytes),
            session: None,
        })
    }

    /// A turn-driven module's declaration (spec 16, *The manifest*): a
    /// module that exports `turn` must declare `turn.unit`, and a manifest
    /// that declares `turn` must belong to a module that exports it — each
    /// mismatch is refused at load (`invalid_argument`). A malformed
    /// `replay_key` is refused too.
    fn turn_declaration(
        manifest: &[u8],
        exports_turn: bool,
    ) -> Result<Option<crate::turn::TurnSpec>> {
        let invalid = |message: String| {
            RuntimeError::Store(StoreError::invalid_argument(format!("manifest: {message}")))
        };
        crate::turn::manifest_replay_key(manifest).map_err(invalid)?;
        crate::turn::manifest_arena(manifest).map_err(invalid)?;
        crate::turn::manifest_caches(manifest).map_err(invalid)?;
        match (
            crate::turn::manifest_turn(manifest).map_err(invalid)?,
            exports_turn,
        ) {
            (Some(turn), true) => Ok(Some(turn)),
            (None, false) => Ok(None),
            (None, true) => Err(invalid(
                "the module exports `turn` but the manifest declares no `turn.unit`".into(),
            )),
            (Some(_), false) => Err(invalid(
                "the manifest declares `turn` but the module does not export it".into(),
            )),
        }
    }

    /// A turn-driven module's units against its exports (spec 16, *The
    /// manifest*, *Validation*): each counter `turn.units` names is an
    /// exported mutable `i64` global; a module that declares several units
    /// exports `turn_limit` as `(i32, i64) -> ()`, and one that exports it
    /// anyway exports it with that signature. Each refusal is
    /// `invalid_argument`, naming the field.
    fn check_counters(module: &Module, turn: &crate::turn::TurnSpec) -> Result<()> {
        use wasmtime::{ExternType, Mutability, ValType};
        let invalid = |message: String| {
            RuntimeError::Store(StoreError::invalid_argument(format!("manifest: {message}")))
        };
        if !turn.legacy {
            for unit in &turn.units {
                let field = format!("`turn.units.{}`", unit.name);
                match module.get_export(&unit.counter) {
                    None => {
                        return Err(invalid(format!(
                            "{field} names `{}`, which the module does not export",
                            unit.counter
                        )))
                    }
                    Some(ExternType::Global(global)) => {
                        if global.mutability() != Mutability::Var
                            || !matches!(global.content(), ValType::I64)
                        {
                            return Err(invalid(format!(
                                "{field} names `{}`, which is not a mutable i64 global",
                                unit.counter
                            )));
                        }
                    }
                    Some(_) => {
                        return Err(invalid(format!(
                            "{field} names `{}`, an export that is not a global",
                            unit.counter
                        )))
                    }
                }
            }
        }
        let limit = match module.get_export("turn_limit") {
            None => None,
            Some(ExternType::Func(func)) => Some(
                func.params().collect::<Vec<_>>().len() == 2
                    && matches!(func.params().next(), Some(ValType::I32))
                    && matches!(func.params().nth(1), Some(ValType::I64))
                    && func.results().len() == 0,
            ),
            Some(_) => Some(false),
        };
        match (limit, turn.multi()) {
            (Some(false), _) => Err(invalid(
                "`turn_limit` must be exported as (i32, i64) -> ()".into(),
            )),
            (None, true) => Err(invalid(
                "`turn.units` declares several units, but the module does not export \
                 `turn_limit` (i32, i64) -> ()"
                    .into(),
            )),
            _ => Ok(()),
        }
    }

    /// Instantiate once over a no-op store and call the guest's `manifest`
    /// export (spec 01), fuel-bounded: its `start` function, `block_alloc`
    /// and `manifest` on [`adapter::MANIFEST_FUEL`], the data copy on its
    /// `allowance` ([`adapter::instantiation_fuel`]). Also
    /// checks the module exports `run` or `turn` (spec 16).
    /// What the block declares is not known until its manifest is read, so
    /// the instance gets the module's initial memory plus the undeclared
    /// grant as headroom ([`adapter::MemoryBudget::inspection`]). Returns
    /// the manifest, the bytes the memory started with, as measured, and
    /// whether the module exports `turn`.
    /// A failure keeps its cause (`{e:#}`): a limiter's refusal names the
    /// numbers.
    ///
    /// The host takes the ret record's 8 bytes from the guest's
    /// `block_alloc` (8-aligned, spec 11); the guest fills it, pointing at
    /// manifest bytes of its own.
    fn inspect(
        &self,
        module: &Module,
        initial: &adapter::InitialMemory,
        allowance: u64,
    ) -> Result<(Vec<u8>, usize, bool)> {
        let cause = |operation: &'static str| {
            move |e: wasmtime::Error| RuntimeError::wasm(operation, format!("{e:#}"))
        };
        let linker = sync_linker::<NoOpStore, NoCodec>(&self.engine)?;
        let mut store = Store::new(
            &self.engine,
            CoreState {
                imports: CoreImports::new(NoOpStore, NoCodec, Format::OCTET_STREAM),
                limits: self.store_limits(self.memory.inspection(initial), GrowthFailure::Trap),
                memory: None,
            },
        );
        store.limiter(|state| &mut state.limits);
        store.set_epoch_deadline(u64::MAX / 2);
        // The manifest's fuel bounds the guest's own work (its `start`
        // function, `block_alloc` and `manifest`); the data copy has its
        // own allowance.
        store
            .set_fuel(adapter::MANIFEST_FUEL)
            .map_err(|e| RuntimeError::wasm("fuel", e))?;
        let held = adapter::begin_instantiation(&mut store, allowance)?;
        let instance = linker
            .instantiate(&mut store, module)
            .map_err(cause("instantiate"))?;
        adapter::end_instantiation(&mut store, held, allowance)?;
        let started = store.data().limits.memory_used();
        // A turn-driven module (spec 16) may export `turn` beside, or
        // instead of, `run`; either export has its own signature.
        let exports_turn = instance.get_func(&mut store, "turn").is_some();
        if exports_turn {
            instance
                .get_typed_func::<i64, i32>(&mut store, "turn")
                .map_err(|e| RuntimeError::wasm("turn export", e))?;
        }
        if instance.get_func(&mut store, "run").is_some() || !exports_turn {
            instance
                .get_typed_func::<(), i32>(&mut store, "run")
                .map_err(|e| RuntimeError::wasm("run export", e))?;
        }
        let alloc = instance
            .get_typed_func::<i32, i32>(&mut store, "block_alloc")
            .map_err(|e| RuntimeError::wasm("block_alloc", e))?;
        let ret = alloc.call(&mut store, 8).map_err(cause("block_alloc"))?;
        if ret == 0 {
            // Spec 11: a null block_alloc is a guest-contract violation.
            return Err(RuntimeError::wasm(
                "block_alloc",
                "guest block_alloc returned 0 for the 8-byte manifest ret record",
            ));
        }
        let code = instance
            .get_typed_func::<i32, i32>(&mut store, "manifest")
            .map_err(|e| RuntimeError::wasm("manifest export", e))?
            .call(&mut store, ret)
            .map_err(cause("manifest"))?;
        if code != status::OK {
            return Err(RuntimeError::Manifest(format!(
                "guest manifest returned status {code}"
            )));
        }
        let memory = instance
            .get_memory(&mut store, "memory")
            .ok_or_else(|| RuntimeError::wasm("memory", "guest exports no memory"))?;
        let mut record = [0u8; 8];
        memory
            .read(&store, ret as u32 as usize, &mut record)
            .map_err(|e| RuntimeError::wasm("ret", e))?;
        let [p0, p1, p2, p3, l0, l1, l2, l3] = record;
        let range = checked_range(
            u32::from_le_bytes([p0, p1, p2, p3]) as usize,
            u32::from_le_bytes([l0, l1, l2, l3]) as usize,
            memory.data_size(&store),
        )
        .map_err(|e| RuntimeError::wasm("ret", e))?;
        let manifest = memory.data(&store)[range].to_vec();
        serde_json::from_slice::<serde_json::Value>(&manifest)
            .map_err(|e| RuntimeError::Manifest(e.to_string()))?;
        Ok((manifest, started, exports_turn))
    }
}

/// Whether wasm bytes are a component (layer 1) rather than a core
/// module — used to pick between this binding and the component one.
pub fn is_component(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && &bytes[..4] == b"\0asm" && bytes[6] == 0x01
}

/// A prepared block in the core-wasm binding: compiled code plus its
/// manifest, bound to the engine that compiled it. Start runs with
/// [`CoreWasmBlock::start_sync`] / [`CoreWasmBlock::start_async`], or
/// register it with [`crate::RuntimeConfig::register_core_artifact`].
#[derive(Clone)]
pub struct CoreWasmBlock {
    engine: Arc<CoreWasmEngine>,
    module: Module,
    manifest: Vec<u8>,
    /// The manifest's `memory.max`, admitted against the engine ceiling.
    declared_memory: Option<usize>,
    /// What the module's memory needs to instantiate.
    initial: adapter::InitialMemory,
    /// A turn-driven module's declared unit and quantum (spec 16).
    turn: Option<crate::turn::TurnSpec>,
    /// Its declared observation arena, as a byte range (spec 16).
    arena: Option<std::ops::Range<usize>>,
    /// Whether its checkpoints can be taken, and if not, why (spec 16,
    /// *Checkpointable modules*).
    checkpointable: std::result::Result<(), String>,
    /// The fuel its data copy may spend at instantiation, charged to no
    /// run ([`adapter::instantiation_fuel`]).
    instantiation: u64,
    /// The artifact's bytes, as loaded: a checkpoint names them by blob.
    bytes: Arc<[u8]>,
    session: Option<Arc<CoreWasmSession>>,
}

impl std::fmt::Debug for CoreWasmBlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoreWasmBlock")
            .field("manifest", &String::from_utf8_lossy(&self.manifest))
            .field("session", &self.session.is_some())
            .finish_non_exhaustive()
    }
}

/// Everything one run needs besides the prepared code.
pub(crate) struct HostRun<S, C> {
    pub(crate) host: S,
    pub(crate) codec: C,
    pub(crate) format: Format,
    pub(crate) policy: ExecutionPolicy,
    pub(crate) cancel: CancelToken,
    /// Samples land here during the run, so an instance meter shows live
    /// usage; it is finished when the run ends.
    pub(crate) meter: ExecutionMeter,
    /// Where the guest's `turn_stamp` is kept at each import (a Block's
    /// namespace stamps its transcript entries from it).
    pub(crate) stamp: Option<Arc<crate::turn::StampSlot>>,
    /// The host's ordinary-turn budget, in place of the manifest's quantum
    /// ([`crate::Metering::turn_quantum`]).
    pub(crate) quantum: Option<u64>,
}

impl CoreWasmBlock {
    /// Bind shared code to an assembly's pre-reserved capacity. Guest memory
    /// remains fresh. The reservation must belong to the code's engine.
    pub fn in_session(&self, session: Arc<CoreWasmSession>) -> Result<Arc<Self>> {
        if !Arc::ptr_eq(&self.engine, &session.engine) {
            return Err(RuntimeError::Admission(
                "reservation belongs to a different engine".into(),
            ));
        }
        Ok(Arc::new(Self {
            session: Some(session),
            ..self.clone()
        }))
    }

    /// The block's JSON manifest (spec 01), captured at preparation.
    pub fn manifest(&self) -> &[u8] {
        &self.manifest
    }

    /// The linear memory the block's manifest declares it needs
    /// (`memory.max`, spec 11), if any.
    pub fn declared_memory(&self) -> Option<usize> {
        self.declared_memory
    }

    /// The unit a turn-driven block (one exporting `turn`, spec 16)
    /// declares for its budget; `None` for a run-driven block.
    pub fn turn_unit(&self) -> Option<&str> {
        self.turn.as_ref().map(|turn| turn.unit.as_str())
    }

    /// Whether checkpoints of this block can be taken (spec 16,
    /// *Checkpointable modules*): `Err` says why not. A run-driven block
    /// never is.
    pub fn checkpointable(&self) -> std::result::Result<(), &str> {
        self.checkpointable
            .as_ref()
            .map(|_| ())
            .map_err(String::as_str)
    }

    /// The artifact's bytes, as loaded (a checkpoint names them by blob).
    pub(crate) fn artifact_bytes(&self) -> Arc<[u8]> {
        self.bytes.clone()
    }

    /// The run's linear-memory limit. The engine's budget decides: a
    /// declared need gets what it declares, an undeclared one the engine's
    /// undeclared grant. A policy's `memory_bytes` (positive, within the
    /// engine ceiling) only tightens: it is the run's ceiling for a declared
    /// need (one above it is a `resource_limit` error) and caps an
    /// undeclared block's grant. An initial memory above the result is a
    /// `resource_limit` error too.
    fn run_memory(&self, policy: &ExecutionPolicy) -> Result<usize> {
        let budget = self.engine.memory;
        let memory = match (self.declared_memory, policy.memory_bytes) {
            (_, Some(bytes)) if bytes == 0 || bytes > budget.ceiling() => {
                return Err(RuntimeError::Policy(
                    "memory limit must be positive and cannot exceed engine ceiling".into(),
                ))
            }
            (None, Some(bytes)) => bytes.min(budget.undeclared()),
            (declared, Some(bytes)) => adapter::MemoryBudget::explicit(bytes).admit(declared)?,
            (declared, None) => budget.admit(declared)?,
        };
        self.initial.check(memory)?;
        Ok(memory)
    }

    /// Wait for an execution slot (the session's, or the engine's) and
    /// validate the policy. Returns the slot and the memory limit.
    async fn admit(
        &self,
        policy: &ExecutionPolicy,
        cancel: &CancelToken,
    ) -> Result<(tokio::sync::OwnedSemaphorePermit, usize)> {
        policy.ensure_active(cancel)?;
        let memory = self.run_memory(policy)?;
        let slots = match &self.session {
            // Session reservations are already owned; use the session's
            // local slots.
            Some(session) => session.slots.clone(),
            None => self.engine.sessions.clone(),
        };
        let deadline = async {
            match policy.deadline {
                Some(deadline) => {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await
                }
                None => std::future::pending::<()>().await,
            }
        };
        let permit = tokio::select! { biased;
            _ = cancel.cancelled() => return Err(StoreError::cancelled("execution admission cancelled").into()),
            _ = deadline => return Err(StoreError::deadline_exceeded("execution admission deadline").into()),
            permit = slots.acquire_owned() => permit.map_err(|e| RuntimeError::Admission(e.to_string()))?,
        };
        policy.ensure_active(cancel)?;
        Ok((permit, memory))
    }

    fn new_store<S, C>(
        &self,
        memory: usize,
        run: HostRun<S, C>,
    ) -> (Store<CoreState<S, C>>, ExecutionMeter) {
        let HostRun {
            host,
            codec,
            format,
            policy,
            cancel,
            meter,
            stamp,
            quantum: _,
        } = run;
        meter.configure_wasm(policy.fuel, Some(memory));
        let limits = self.engine.store_limits(memory, policy.growth_failure);
        let fuel = policy.fuel.unwrap_or(u64::MAX);
        let state = CoreState {
            imports: CoreImports::new(host, codec, format)
                .metered(meter.clone(), fuel)
                .governed(policy, cancel)
                .stamped(stamp),
            limits,
            memory: None,
        };
        (Store::new(&self.engine.engine, state), meter)
    }

    fn arm<S: 'static, C: 'static>(
        store: &mut Store<CoreState<S, C>>,
        asynchronous: bool,
    ) -> Result<()> {
        store.limiter(|state| &mut state.limits);
        let (policy, cancel) = store
            .data()
            .imports
            .execution
            .clone()
            .ok_or_else(|| RuntimeError::Policy("store has no execution policy".into()))?;
        policy.ensure_active(&cancel)?;
        let fuel = policy.fuel;
        adapter::arm_store(store, fuel, asynchronous, move || {
            policy.ensure_active(&cancel).map_err(|e| e.to_string())
        })
    }

    /// Record final usage and hand the host back. The host is extracted
    /// before the Wasm store drops; memory then reads as reclaimed.
    fn finish<S, C>(
        mut store: Store<CoreState<S, C>>,
        mut result: Result<i32>,
        host_panicked: bool,
        meter: ExecutionMeter,
    ) -> ExecutionOutcome<S> {
        let accounted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if let Some((policy, cancel)) = &store.data().imports.execution {
                if !host_panicked {
                    if let Err(error) = policy.ensure_active(cancel) {
                        result = Err(error);
                    }
                }
            }
            let initial = store
                .data()
                .imports
                .meter
                .as_ref()
                .map_or(u64::MAX, |(_, fuel)| *fuel);
            // Fuel earlier grants used (a turn-driven run refuels per
            // turn, `CoreImports::refueled`), plus the current grant's.
            let fuel = store
                .data()
                .imports
                .fuel_spent
                .saturating_add(initial.saturating_sub(store.get_fuel().unwrap_or(0)));
            match store.data().memory {
                Some(memory) => meter.sample_wasm(fuel, memory.data_size(&store)),
                None => meter.sample_fuel(fuel),
            }
        }));
        let _ = &mut store;
        let host = store.into_data().imports.into_store();
        meter.finish();
        ExecutionOutcome {
            result,
            host,
            usage: meter.snapshot(),
            host_panicked: host_panicked || accounted.is_err(),
        }
    }

    fn refused<S>(host: S, error: RuntimeError, meter: ExecutionMeter) -> ExecutionOutcome<S> {
        meter.finish();
        ExecutionOutcome {
            result: Err(error),
            host,
            usage: meter.snapshot(),
            host_panicked: false,
        }
    }

    fn host_panic<T>(_: T) -> RuntimeError {
        RuntimeError::HostPanic("host state may be inconsistent".into())
    }

    /// Run on the engine's blocking pool with synchronous host effects.
    ///
    /// Returns `None` only when the host state itself was destroyed (a
    /// panic in the engine outside every guarded region); a run that never
    /// started, or whose host panicked, still returns the host.
    pub(crate) async fn run_host_sync<S, C>(
        self: &Arc<Self>,
        run: HostRun<S, C>,
    ) -> Option<ExecutionOutcome<S>>
    where
        S: Reader + Writer + Send + 'static,
        C: Codec + Send + Sync + 'static,
    {
        if self.turn.is_some() {
            return Some(Self::refused(run.host, turn_driven_elsewhere(), run.meter));
        }
        let (permit, memory) = match self.admit(&run.policy, &run.cancel).await {
            Ok(admitted) => admitted,
            Err(error) => return Some(Self::refused(run.host, error, run.meter)),
        };
        // The run parks in a slot until the worker takes it, so a worker
        // that never starts (its executor shut down) cannot lose the host.
        let slot = Arc::new(std::sync::Mutex::new(Some(run)));
        let pending = slot.clone();
        // Retain code, engine ticker, and assembly reservation while blocking.
        let block = self.clone();
        let joined = self
            .engine
            .handle
            .spawn_blocking(move || {
                let _permit = permit;
                let run = pending.lock().unwrap_or_else(|e| e.into_inner()).take()?;
                let (mut store, meter) = block.new_store(memory, run);
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    Self::arm(&mut store, false)?;
                    let linker = sync_linker::<S, C>(&block.engine.engine)?;
                    let fuel = adapter::begin_instantiation(&mut store, block.instantiation)?;
                    let instance = linker
                        .instantiate(&mut store, &block.module)
                        .map_err(|e| RuntimeError::wasm("instantiate", format!("{e:#}")))?;
                    adapter::end_instantiation(&mut store, fuel, block.instantiation)?;
                    store.data_mut().memory = instance.get_memory(&mut store, "memory");
                    instance
                        .get_typed_func::<(), i32>(&mut store, "run")
                        .map_err(|e| RuntimeError::wasm("run", e))?
                        .call(&mut store, ())
                        .map_err(|e| RuntimeError::wasm("run", format!("{e:#}")))
                }));
                let panicked = result.is_err();
                Some(Self::finish(
                    store,
                    result.unwrap_or_else(|e| Err(Self::host_panic(e))),
                    panicked,
                    meter,
                ))
            })
            .await;
        match joined {
            Ok(outcome) => outcome,
            Err(join) => {
                let run = slot.lock().unwrap_or_else(|e| e.into_inner()).take()?;
                let error = if join.is_panic() {
                    Self::host_panic(join)
                } else {
                    RuntimeError::ExecutionLost("the blocking worker never started".into())
                };
                let mut outcome = Self::refused(run.host, error, run.meter);
                outcome.host_panicked = matches!(outcome.result, Err(RuntimeError::HostPanic(_)));
                Some(outcome)
            }
        }
    }

    /// Run on the calling task with asynchronous host effects: imports
    /// suspend the Wasmtime fiber, so a parked guest owns no thread.
    pub(crate) async fn run_host_async<S, C>(
        self: &Arc<Self>,
        run: HostRun<S, C>,
    ) -> ExecutionOutcome<S>
    where
        S: AsyncReader + AsyncWriter + Send + 'static,
        C: Codec + Send + Sync + 'static,
    {
        if self.turn.is_some() {
            return Self::refused(run.host, turn_driven_elsewhere(), run.meter);
        }
        let (_permit, memory) = match self.admit(&run.policy, &run.cancel).await {
            Ok(admitted) => admitted,
            Err(error) => return Self::refused(run.host, error, run.meter),
        };
        let (mut store, meter) = self.new_store(memory, run);
        let result = catching(async {
            Self::arm(&mut store, true)?;
            let linker = async_linker::<S, C>(&self.engine.engine)?;
            let fuel = adapter::begin_instantiation(&mut store, self.instantiation)?;
            let instance = linker
                .instantiate_async(&mut store, &self.module)
                .await
                .map_err(|e| RuntimeError::wasm("instantiate", format!("{e:#}")))?;
            adapter::end_instantiation(&mut store, fuel, self.instantiation)?;
            store.data_mut().memory = instance.get_memory(&mut store, "memory");
            instance
                .get_typed_func::<(), i32>(&mut store, "run")
                .map_err(|e| RuntimeError::wasm("run", e))?
                .call_async(&mut store, ())
                .await
                .map_err(|e| RuntimeError::wasm("run", format!("{e:#}")))
        })
        .await;
        let panicked = result.is_err();
        Self::finish(
            store,
            result.unwrap_or_else(|e| Err(Self::host_panic(e))),
            panicked,
            meter,
        )
    }
}

/// Run `work`, catching host panics per poll, so the store (and the host
/// inside it) outlives them.
async fn catching<T>(
    work: impl std::future::Future<Output = T>,
) -> std::result::Result<T, Box<dyn std::any::Any + Send>> {
    let mut work = std::pin::pin!(work);
    std::future::poll_fn(|cx| {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            std::future::Future::poll(work.as_mut(), cx)
        })) {
            Ok(std::task::Poll::Pending) => std::task::Poll::Pending,
            Ok(std::task::Poll::Ready(result)) => std::task::Poll::Ready(Ok(result)),
            Err(panic) => std::task::Poll::Ready(Err(panic)),
        }
    })
    .await
}

/// A turn-driven module (spec 16) runs only where the runtime drives it,
/// over a Block's namespace: an owned execution calls `run`, which such a
/// module is never called through.
fn turn_driven_elsewhere() -> RuntimeError {
    RuntimeError::Store(StoreError::conflict(
        "a turn-driven block (it exports `turn`) runs only in a runtime's assembly",
    ))
}

mod checkpointable;
mod turns;
#[cfg(test)]
pub(crate) use turns::{GateSeam, GATE_SEAM};

#[cfg(test)]
mod tests;
