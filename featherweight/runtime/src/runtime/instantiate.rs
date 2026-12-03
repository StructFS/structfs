//! Assembly instantiation: artifact resolution, transcript-key claims,
//! wiring, registration, and the rollback that undoes a partial
//! instantiation.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use structfs_core_store::{path, Error, MemoryStore, Path, ReadOnly};

use super::loader::{wasm_format, WasmBlockDriver};
use super::start::{BlockRuntime, Driver};
use super::{AssemblyInstance, RtCtx, RuntimeInner, PROVIDER_RESOURCES};
use crate::assembly::{AssemblyDef, WireTarget};
use crate::block::{BlockCell, ShutdownMode};
use crate::error::{Result, RuntimeError};
use crate::namespace::{host_store, GrantStore, HostInner, HostStore, Target, WiringTable};

/// Where an instantiation's artifacts and Block states come from beyond
/// the definition and its directory: a restore's archive (artifacts named
/// `blobs/sha256_…`) and its plan (spec 16, *Restoring*).
#[derive(Clone, Default)]
pub(crate) struct Source {
    pub(crate) archive: Option<Arc<crate::archive::Archive>>,
    pub(crate) plan: Option<Arc<crate::checkpoint::RestorePlan>>,
    /// A restore that starts held: a mount that cannot go live then holds
    /// it; one that starts running is refused for such a mount instead.
    pub(crate) held: bool,
}

/// A checkpoint's `determinism` (spec 16, *What a checkpoint holds*):
/// `{"mode": "live"}`, or `{"mode": "seeded" | "simulation", "seed": n}`.
pub(crate) fn determinism_value(determinism: &crate::Determinism) -> structfs_core_store::Value {
    use structfs_core_store::Value;
    let (mode, seed) = match determinism {
        crate::Determinism::Live => ("live", None),
        crate::Determinism::Seeded { seed } => ("seeded", Some(*seed)),
        crate::Determinism::Simulation { seed } => ("simulation", Some(*seed)),
    };
    let mut map = BTreeMap::from([("mode".to_string(), Value::from(mode))]);
    if let Some(seed) = seed {
        map.insert("seed".to_string(), Value::Unsigned(seed));
    }
    Value::Map(map)
}

/// Whether a checkpoint's captured `determinism` names `determinism`.
///
/// Compared by meaning, not by `Value` shape: a checkpoint that crossed
/// Value JSON (an exported directory, the browser host) spells a seed as
/// `Integer`, while [`determinism_value`] spells it `Unsigned`.
pub(crate) fn same_determinism(
    captured: Option<&structfs_core_store::Value>,
    determinism: &crate::Determinism,
) -> bool {
    use structfs_core_store::Value;
    let Some(Value::Map(captured)) = captured else {
        return false;
    };
    let seed = match captured.get("seed") {
        None => None,
        Some(Value::Unsigned(seed)) => Some(*seed),
        Some(Value::Integer(seed)) => match u64::try_from(*seed) {
            Ok(seed) => Some(seed),
            Err(_) => return false,
        },
        Some(_) => return false,
    };
    let mode = match captured.get("mode") {
        Some(Value::String(mode)) => mode.as_str(),
        _ => return false,
    };
    if captured.len() != 1 + usize::from(seed.is_some()) {
        return false;
    }
    match (determinism, mode, seed) {
        (crate::Determinism::Live, "live", None) => true,
        (crate::Determinism::Seeded { seed: ours }, "seeded", Some(seed)) => *ours == seed,
        (crate::Determinism::Simulation { seed: ours }, "simulation", Some(seed)) => *ours == seed,
        _ => false,
    }
}

/// Undoes a partial instantiation: every block created (registered, or
/// started) anywhere in the tree being instantiated — nested assemblies
/// included — is shut down and deregistered unless the instantiation
/// completes.
///
/// Driver tasks that already started are not abandoned: their handles are
/// joined on a task supervised by the runtime's cleanup supervisor, so they
/// stay visible (and a failed join is counted) in
/// `Runtime::cleanup_supervisor().reports()` until they end. Transcript-key
/// claims are released too, so a retried instantiation gets the same keys —
/// and therefore the same block identities — a first success would have.
struct Rollback {
    ctx: Arc<RtCtx>,
    /// Every cell created in the tree, once each (a nested assembly's
    /// public cell is recorded by the child that created it).
    cells: Vec<Arc<BlockCell>>,
    claims: Vec<KeyClaim>,
    armed: bool,
}

/// One claim on a transcript key base: the `n`th use of `base`.
struct KeyClaim {
    base: String,
    n: u64,
}

/// Phase one of instantiation for one assembly level: keys claimed and
/// cells created — nested assemblies recursively — with nothing
/// registered or started. Building every cell of the tree first is what
/// lets a nested assembly's imports bind to any sibling cell (another
/// nested assembly's public cell included) whatever the declaration
/// order, cycles included.
struct Prepared {
    def: AssemblyDef,
    /// `def` resolved: artifacts by blob, nested definitions inline.
    resolved: structfs_core_store::Value,
    /// This level's restored Blocks' checkpoint state, by name.
    restores: BTreeMap<String, crate::namespace::RestoreOf>,
    cells: BTreeMap<String, Arc<BlockCell>>,
    /// Drivers of this level's own (non-nested) blocks; taken when they
    /// register.
    drivers: BTreeMap<String, Driver>,
    keys: BTreeMap<String, String>,
    /// Nested assemblies, by the block name they nest under, in block
    /// order.
    children: Vec<(String, Prepared)>,
    public: Arc<BlockCell>,
    /// This level's blocks wired to an instanced import: they start with
    /// the assembly (filled in by `register`).
    eager: Vec<Arc<BlockCell>>,
    provider_owner: structfs_service::Owner,
    spawned: super::SpawnedChildren,
    /// The instance's holds, shared by every level of the tree.
    holds: Arc<crate::hold::Holds>,
    /// A restore starting running: a mount holding checkpoint state it
    /// cannot take live refuses it (spec 16, *Restoring*).
    refuse_inert: bool,
}

impl Prepared {
    /// The finished instance (after registration and startup succeeded).
    fn into_instance(self, ctx: &Arc<RtCtx>) -> Arc<AssemblyInstance> {
        Arc::new(AssemblyInstance {
            shutdown_lock: tokio::sync::Mutex::new(()),
            provider_owner: self.provider_owner,
            name: self.def.name,
            ctx: ctx.clone(),
            cells: self.cells,
            public: self.public,
            children: self
                .children
                .into_iter()
                .map(|(_, child)| child.into_instance(ctx))
                .collect(),
            spawned: self.spawned,
            holds: self.holds,
            deferred_start: std::sync::Mutex::new(Vec::new()),
        })
    }
}

/// Check `block`, which nests `child`, in `def`: it sets none of the
/// per-block fields a nested assembly cannot take, each wire on it binds
/// one of the child's declared imports (its prefix is exactly that import's
/// name), and every import the child declares is bound.
fn check_bindings(def: &AssemblyDef, block: &str, child: &AssemblyDef) -> Result<()> {
    // `BlockDef` does not record presence, so "set" means non-default: an
    // explicit `spawn: false`, `stdio: "null"`, `serialization:
    // application/json` or empty `env`/`args` is indistinguishable from
    // absence (and as harmless). `config` and `failure` entries are
    // recorded only when written, so any one is refused. A parent's
    // failure policy cannot simply move to the child's public cell: a
    // policy acts on the failed block's siblings, and the public cell's
    // siblings are the child's blocks, not the parent's.
    let block_def = &def.blocks[block];
    for (field, set) in [
        ("config", def.config.contains_key(block)),
        ("failure", def.failure.contains_key(block)),
        (
            "serialization",
            block_def.serialization != "application/json",
        ),
        ("hash", block_def.hash.is_some()),
        ("env", !block_def.env.is_empty()),
        ("args", !block_def.args.is_empty()),
        ("stdio", block_def.stdio != "null"),
        ("spawn", block_def.spawn),
    ] {
        if set {
            return Err(RuntimeError::assembly(format!(
                "block '{block}' of assembly '{}' is the nested assembly '{}' and \
                 cannot take '{field}': the nested assembly's own definition \
                 configures its blocks",
                def.name, child.name
            )));
        }
    }
    for wire in def.wiring.iter().filter(|w| w.block == block) {
        let declared = wire.prefix.len() == 1 && child.imports.contains_key(&wire.prefix[0]);
        if !declared {
            return Err(RuntimeError::assembly(format!(
                "block '{block}' of assembly '{}' is the nested assembly '{}', so its \
                 wire '{block}:/{}' must bind one of its declared imports by name \
                 (declared: {})",
                def.name,
                child.name,
                wire.prefix,
                declared_imports(child),
            )));
        }
    }
    for (import, description) in &child.imports {
        let bound = def
            .wiring
            .iter()
            .any(|w| w.block == block && w.prefix.len() == 1 && &w.prefix[0] == import);
        if !bound {
            return Err(RuntimeError::assembly(format!(
                "nested assembly '{}' (block '{block}' of assembly '{}') requires \
                 import '${import}': {description}; bind it with a wire \
                 '{block}:/{import} -> <block or $import>'",
                child.name, def.name
            )));
        }
    }
    Ok(())
}

fn declared_imports(def: &AssemblyDef) -> String {
    if def.imports.is_empty() {
        return "none".to_string();
    }
    def.imports
        .keys()
        .map(|import| format!("'{import}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

impl Drop for Rollback {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let cells = std::mem::take(&mut self.cells);
        let claims = std::mem::take(&mut self.claims);
        for cell in &cells {
            cell.request_shutdown(ShutdownMode::Immediate);
        }
        let removed = self.ctx.deregister(&cells);
        let started = super::take_tasks(&removed);
        // Dropped outside the registry lock (see `RtCtx::deregister`).
        drop(removed);
        {
            // Release a claim only while it is still the latest use of its
            // base: a concurrent instantiation may have claimed after us.
            let mut keys = self
                .ctx
                .transcript_keys
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for claim in claims.iter().rev() {
                if keys.get(&claim.base) == Some(&claim.n) {
                    if claim.n <= 1 {
                        keys.remove(&claim.base);
                    } else {
                        keys.insert(claim.base.clone(), claim.n - 1);
                    }
                }
            }
        }
        if started.is_empty() {
            return;
        }
        self.ctx
            .supervise_joins("a failed instantiation's tasks", started);
    }
}

/// An asynchronous instantiation still running on the blocking pool. If
/// its future is dropped first, the instance it produces is shut down
/// under the cleanup supervisor instead of being leaked running.
struct PendingInstantiation {
    ctx: Arc<RtCtx>,
    task: Option<tokio::task::JoinHandle<Result<Arc<AssemblyInstance>>>>,
}

impl Drop for PendingInstantiation {
    fn drop(&mut self) {
        let Some(task) = self.task.take() else {
            return;
        };
        self.ctx
            .supervise("an abandoned instantiation", |_cancel| async move {
                let Ok(Ok(instance)) = task.await else {
                    // A failed instantiation already rolled itself back.
                    return Ok(());
                };
                let report = instance.shutdown(ABANDONED_SHUTDOWN_TIMEOUT).await;
                if report.complete() {
                    Ok(())
                } else {
                    Err(Error::deadline_exceeded(format!(
                        "abandoned assembly '{}' left {} blocks unjoined",
                        instance.name,
                        report.remaining.len()
                    )))
                }
            });
    }
}

/// How long an abandoned instantiation's assembly gets to stop.
const ABANDONED_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

impl RuntimeInner {
    /// Load a wasm artifact through the registered binding loaders.
    fn load_artifact(&self, artifact: &str, bytes: Vec<u8>) -> Result<Arc<dyn WasmBlockDriver>> {
        // Loaders may create engines and ticker tasks: enter the runtime so
        // synchronous callers outside it can instantiate.
        let _entered = self.ctx.handle.enter();
        match self.loaders.iter().find(|loader| loader.matches(&bytes)) {
            Some(loader) => loader.load(bytes),
            None => Err(RuntimeError::assembly(format!(
                "no registered artifact loader recognizes '{artifact}' \
                 (adapters add bindings via RuntimeConfig::register_loader)"
            ))),
        }
    }

    /// Instantiate an assembly definition. See [`Runtime::instantiate`].
    ///
    /// The transcript scope for a root instantiation — whether by the
    /// embedder or a spawner — is the definition's own name; nesting
    /// appends block names below it.
    ///
    /// [`Runtime::instantiate`]: crate::Runtime::instantiate
    pub(crate) fn instantiate(
        self: &Arc<Self>,
        def: &AssemblyDef,
        imports: HashMap<String, HostStore>,
        base_dir: &std::path::Path,
    ) -> Result<Arc<AssemblyInstance>> {
        self.instantiate_starting(def, imports, base_dir, true, Source::default())
    }

    /// [`Self::instantiate`]; with `start` false nothing starts until
    /// [`AssemblyInstance::start_deferred`] (the management surface publishes
    /// an instance's handle first, so its Blocks' first turns can name it).
    fn instantiate_starting(
        self: &Arc<Self>,
        def: &AssemblyDef,
        imports: HashMap<String, HostStore>,
        base_dir: &std::path::Path,
        start: bool,
        source: Source,
    ) -> Result<Arc<AssemblyInstance>> {
        let instance = self.instantiate_scoped(def, imports, base_dir, &def.name, start, &source);
        if !start {
            return instance;
        }
        // Simulation: the first scheduling decision waits until the
        // WHOLE tree — nested assemblies included — is enrolled, so the
        // schedule never races the host thread's remaining enrollment.
        // (A spawner instantiating mid-run holds the turn, so this is a
        // no-op there and the children start at its next yield.) A failed
        // instantiation launches too, so blocks it already enrolled get
        // the turns they need to observe their shutdown.
        if let Some(turnstile) = self.ctx.turnstile() {
            turnstile.launch();
        }
        instance
    }

    /// [`RuntimeInner::instantiate`] without blocking the calling task:
    /// definition files are read and parsed, artifacts loaded and compiled,
    /// on the blocking pool. Cancel-safe: if this future is dropped before
    /// the instantiation finishes, whatever it produced is shut down under
    /// the cleanup supervisor rather than left running unowned.
    pub(crate) async fn instantiate_async(
        self: &Arc<Self>,
        def: &AssemblyDef,
        imports: HashMap<String, HostStore>,
        base_dir: &std::path::Path,
    ) -> Result<Arc<AssemblyInstance>> {
        self.instantiate_async_starting(def, imports, base_dir, true, Source::default())
            .await
    }

    /// [`Self::instantiate_async`]; with `start` false, see
    /// [`Self::instantiate_starting`]. A restore names its `source`.
    pub(crate) async fn instantiate_async_starting(
        self: &Arc<Self>,
        def: &AssemblyDef,
        imports: HashMap<String, HostStore>,
        base_dir: &std::path::Path,
        start: bool,
        source: Source,
    ) -> Result<Arc<AssemblyInstance>> {
        let inner = self.clone();
        let def = def.clone();
        let base_dir = base_dir.to_path_buf();
        let task = self.ctx.handle.spawn_blocking(move || {
            inner.instantiate_starting(&def, imports, &base_dir, start, source)
        });
        let mut pending = PendingInstantiation {
            ctx: self.ctx.clone(),
            task: Some(task),
        };
        let joined = pending.task.as_mut().expect("just set").await;
        // Finished either way: nothing is left for the drop guard to reap.
        pending.task = None;
        joined.map_err(|e| RuntimeError::task_failed("instantiation", e))?
    }

    /// Instantiate a whole tree in three phases: [`Self::prepare`] creates
    /// every cell (nested assemblies included), [`Self::register`] wires
    /// and registers every block — binding nested assemblies' imports, now
    /// that every cell they may name exists — and [`Self::start`] starts
    /// the eager blocks. One [`Rollback`] covers the whole tree.
    fn instantiate_scoped(
        self: &Arc<Self>,
        def: &AssemblyDef,
        imports: HashMap<String, HostStore>,
        base_dir: &std::path::Path,
        scope: &str,
        start: bool,
        source: &Source,
    ) -> Result<Arc<AssemblyInstance>> {
        for import in def.imports.keys() {
            if !imports.contains_key(import) {
                return Err(RuntimeError::assembly(format!(
                    "assembly '{}' requires import '${}': {}",
                    def.name, import, def.imports[import]
                )));
            }
        }
        let mut rollback = Rollback {
            ctx: self.ctx.clone(),
            cells: Vec::new(),
            claims: Vec::new(),
            armed: true,
        };
        // One instance, one set of holds (spec 16): nested assemblies share
        // it; an assembly a block spawns is instantiated here as an
        // instance of its own.
        let holds = crate::hold::Holds::new();
        let mut prepared =
            self.prepare(def.clone(), base_dir, scope, &holds, &mut rollback, source)?;
        // What a checkpoint holds of the instance as a whole (spec 16).
        holds.set_instance(crate::hold::InstanceInfo {
            definition: prepared.resolved.clone(),
            determinism: determinism_value(&self.ctx.determinism),
            turnstile: self.ctx.turnstile().cloned(),
            scheduler_rng: None,
        });
        self.check_seek_target(scope)?;
        // A pausing seek whose target is a Block of this instance holds the
        // instance before anything starts (spec 16, *Seek to a unit*): every
        // other Block replays to its next boundary and waits there, so none
        // runs a live turn before the target lands.
        if let crate::TranscriptMode::SeekStamp {
            target,
            pause: true,
            ..
        } = &self.ctx.transcript_mode
        {
            if holds.contains(target) {
                holds.pause_now();
            }
        }
        self.register(&mut prepared, &imports, base_dir)?;
        let order = self.start_order(&prepared);
        if start {
            for cell in &order {
                self.ctx.ensure_started(cell)?;
            }
        }
        rollback.armed = false;
        let instance = prepared.into_instance(&self.ctx);
        if !start {
            *instance
                .deferred_start
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = order;
        }
        Ok(instance)
    }

    /// A seek to a unit names its target by transcript key
    /// ([`crate::TranscriptMode::SeekStamp`]). A target inside the
    /// assembly tree just prepared (its key begins with `scope`) whose
    /// block path no block of it claimed names no Block: refused
    /// (`invalid_argument`) before anything starts, rather than seeking
    /// every block by count. The `#n` instance count is not judged (a
    /// later instance may be spawned), nor is a target in another tree.
    fn check_seek_target(&self, scope: &str) -> Result<()> {
        let crate::TranscriptMode::SeekStamp { target, .. } = &self.ctx.transcript_mode else {
            return Ok(());
        };
        if target.split('/').next() != Some(scope) {
            return Ok(());
        }
        // Only the block path is judged, never the `#n` count: `…/c#2` is
        // the second instance of `…/c`, which a later instantiation (a
        // spawner's next spawn) may make.
        let base = target
            .rsplit_once('#')
            .map_or(target.as_str(), |(base, _)| base);
        let claimed = self
            .ctx
            .transcript_keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(base);
        if claimed {
            return Ok(());
        }
        Err(RuntimeError::Store(
            structfs_core_store::Error::invalid_argument(format!(
                "the seek's target '{target}' names no block of assembly '{scope}'"
            )),
        ))
    }

    /// Claim a block's transcript key: assembly-scoped, `#n` on reuse. The
    /// counter lives for the runtime, so the same definition spawned twice
    /// gets `…/kv` then `…/kv#2` — in spawn order, which a deterministic
    /// run makes stable. The key is also the block's *identity*: `BlockId`
    /// derives from it, so `iso/self/id` answers the same string on every
    /// run — an input a seeded run may read without breaking the same-seed
    /// claim.
    fn claim_key(&self, scope: &str, name: &str, rollback: &mut Rollback) -> String {
        let base = format!("{scope}/{name}");
        let mut keys = self
            .ctx
            .transcript_keys
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let uses = keys.entry(base.clone()).or_insert(0);
        *uses += 1;
        let n = *uses;
        rollback.claims.push(KeyClaim {
            base: base.clone(),
            n,
        });
        match n {
            1 => base,
            n => format!("{base}#{n}"),
        }
    }

    /// Phase one: resolve artifacts, claim keys and create cells for `def`
    /// and, recursively, its nested assemblies. Nothing is registered or
    /// started, so the order of declaration constrains nothing later.
    fn prepare(
        self: &Arc<Self>,
        def: AssemblyDef,
        base_dir: &std::path::Path,
        scope: &str,
        holds: &Arc<crate::hold::Holds>,
        rollback: &mut Rollback,
        source: &Source,
    ) -> Result<Prepared> {
        // A definition built or edited in code skips the parser's checks;
        // overlapping mounts are refused here before anything registers.
        def.validate_wiring()?;
        let provider_owner = self
            .ctx
            .cleanup
            .owner(structfs_service::OwnerLimits::default().with_resources(PROVIDER_RESOURCES))
            .map_err(|e| RuntimeError::Admission(e.to_string()))?;
        let mut cells: BTreeMap<String, Arc<BlockCell>> = BTreeMap::new();
        let mut drivers: BTreeMap<String, Driver> = BTreeMap::new();
        let mut keys: BTreeMap<String, String> = BTreeMap::new();
        let mut children = Vec::new();
        // The resolved definition a checkpoint holds (spec 16, *What a
        // checkpoint holds*): each artifact by its blob, nested
        // definitions inline.
        let mut resolved: BTreeMap<String, structfs_core_store::Value> = BTreeMap::new();
        let mut restores: BTreeMap<String, crate::namespace::RestoreOf> = BTreeMap::new();

        for (name, block_def) in &def.blocks {
            let artifact = block_def.artifact.as_str();
            if let Some(inline) = &block_def.inline {
                check_bindings(&def, name, inline)?;
                let child_scope = format!("{scope}/{name}");
                let child = self.prepare(
                    (**inline).clone(),
                    base_dir,
                    &child_scope,
                    holds,
                    rollback,
                    source,
                )?;
                resolved.insert(name.clone(), child.resolved.clone());
                cells.insert(name.clone(), child.public.clone());
                children.push((name.clone(), child));
                continue;
            }
            let prepared = self.prepared.get(artifact).cloned();
            // A restore's definition holds only the checkpoint's Blocks, each
            // of the kind it was captured as: a capture holds no builtin
            // (each Block has an artifact blob), so a `builtin:` Block can
            // neither be added nor stand in for a captured one (spec 16,
            // *Restoring*).
            if let Some(plan) = &source.plan {
                let base = format!("{scope}/{name}");
                let conflict = |why: &str| {
                    RuntimeError::Store(structfs_core_store::Error::conflict(format!(
                        "the checkpoint's definition names block '{base}' ('{artifact}'), {why}"
                    )))
                };
                if !plan.artifacts.contains_key(&base) {
                    return Err(conflict("which the checkpoint does not hold"));
                }
                if artifact.starts_with("builtin:") {
                    return Err(conflict(
                        "a builtin where the checkpoint holds a module's artifact",
                    ));
                }
            }
            let driver = if let Some(builtin) = artifact.strip_prefix("builtin:") {
                let factory = self.builtins.get(builtin).cloned().ok_or_else(|| {
                    RuntimeError::assembly(format!("unknown builtin block '{builtin}'"))
                })?;
                resolved.insert(name.clone(), structfs_core_store::Value::from(artifact));
                Driver::Native(factory)
            } else if let (Some(archive), Some(plan)) = (&source.archive, &source.plan) {
                // A restore: each Block's artifact comes from its blob in
                // the checkpoint, never from a path (spec 16, *Restoring*);
                // the definition must name that same blob.
                let conflict = |message: String| {
                    RuntimeError::Store(structfs_core_store::Error::conflict(message))
                };
                let base = format!("{scope}/{name}");
                let blob = plan.artifacts.get(&base).ok_or_else(|| {
                    conflict(format!(
                        "the checkpoint holds no artifact for block '{base}'"
                    ))
                })?;
                if crate::archive::item_of(artifact)
                    != Some((crate::archive::Kind::Blob, blob.clone()))
                {
                    return Err(conflict(format!(
                        "the checkpoint's definition names '{artifact}' for block '{base}', \
                         whose artifact is blobs/{blob}"
                    )));
                }
                let bytes = archive
                    .get(crate::archive::Kind::Blob, blob)
                    .ok_or_else(|| {
                        RuntimeError::Store(structfs_core_store::Error::not_found(
                            Path::from_components(vec!["blobs".to_string(), blob.clone()]),
                        ))
                    })?;
                let driver = self.load_artifact(artifact, bytes.to_vec())?;
                // The replay key the checkpoint recorded is the artifact's
                // (spec 16, *Restoring*, 1).
                let declared = crate::turn::manifest_replay_key(&driver.manifest()?)
                    .map_err(RuntimeError::Manifest)?;
                let recorded = plan.replay_keys.get(&base).cloned().flatten();
                if recorded != declared {
                    return Err(RuntimeError::ReplayKeyMismatch { recorded, declared });
                }
                // And its unit declaration, in the same way.
                let declared = crate::turn::manifest_units(&driver.manifest()?)
                    .map_err(RuntimeError::Manifest)?;
                let recorded = plan.units.get(&base).cloned().flatten();
                if recorded != declared {
                    return Err(RuntimeError::UnitsMismatch { recorded, declared });
                }
                resolved.insert(name.clone(), structfs_core_store::Value::from(artifact));
                let format = wasm_format(&driver.manifest()?, block_def.serialization.as_str())?;
                Driver::Wasm(driver, format)
            } else if prepared.is_some() || artifact.ends_with(".wasm") {
                let driver = match prepared {
                    Some(driver) => driver,
                    None => {
                        self.load_artifact(artifact, std::fs::read(base_dir.join(artifact))?)?
                    }
                };
                let by_blob = match driver.artifact_bytes() {
                    Some(bytes) => format!("blobs/{}", crate::archive::name_of(&bytes)),
                    None => artifact.to_string(),
                };
                resolved.insert(name.clone(), structfs_core_store::Value::from(by_blob));
                let format = wasm_format(&driver.manifest()?, block_def.serialization.as_str())?;
                Driver::Wasm(driver, format)
            } else if artifact.ends_with(".json")
                || artifact.ends_with(".yaml")
                || artifact.ends_with(".yml")
            {
                // The fractal property: a nested assembly is a block. Its
                // public cell serves as this block's cell, and the wires
                // on this block bind its imports.
                let text = std::fs::read_to_string(base_dir.join(artifact))?;
                let child_def = AssemblyDef::from_str(&text)?;
                check_bindings(&def, name, &child_def)?;
                // The child's scope is its position in the tree, not its
                // definition's name: two nestings of one definition must
                // not share transcript identities.
                let child_scope = format!("{scope}/{name}");
                let child =
                    self.prepare(child_def, base_dir, &child_scope, holds, rollback, source)?;
                resolved.insert(name.clone(), child.resolved.clone());
                cells.insert(name.clone(), child.public.clone());
                children.push((name.clone(), child));
                continue;
            } else {
                return Err(RuntimeError::assembly(format!(
                    "unsupported artifact reference '{artifact}' \
                     (expected builtin:{{name}}, *.wasm, or a nested *.json/*.yaml)"
                )));
            };
            let key = self.claim_key(scope, name, rollback);
            let mut cell = BlockCell::keyed(name.clone(), def.failure_policy(name), &key);
            if let Some(turnstile) = self.ctx.turnstile() {
                cell.attach_simulation(&key, turnstile.clone());
            }
            let cell = Arc::new(cell);
            // A native block, or a module without `turn`, is run-driven.
            let loaded = match &driver {
                Driver::Wasm(driver, _) => crate::hold::Loaded {
                    unit: driver.turn_unit(),
                    uncheckpointable: driver.checkpointable().err(),
                    artifact: driver.artifact_bytes(),
                    replay_key: driver
                        .manifest()
                        .ok()
                        .and_then(|manifest| crate::turn::manifest_replay_key(&manifest).ok())
                        .flatten(),
                    units: driver
                        .manifest()
                        .ok()
                        .and_then(|manifest| crate::turn::manifest_units(&manifest).ok())
                        .flatten(),
                    caches: driver
                        .manifest()
                        .ok()
                        .and_then(|manifest| crate::turn::manifest_caches(&manifest).ok())
                        .unwrap_or_default(),
                },
                Driver::Native(_) => crate::hold::Loaded {
                    uncheckpointable: Some("it is a native block".to_string()),
                    ..Default::default()
                },
            };
            // A Block that will replay a transcript is replaying from the
            // start (spec 16: `paused true` is refused while one replays).
            let replaying = matches!(
                self.ctx.transcript_mode,
                crate::TranscriptMode::Replay(_)
                    | crate::TranscriptMode::Seek { .. }
                    | crate::TranscriptMode::SeekStamp { .. }
            );
            // A restored Block: its checkpoint state, applied before its
            // first turn; its turns reported as captured, so a held fork
            // reads (and is captured) as it was.
            let restore = source
                .plan
                .as_ref()
                .and_then(|plan| plan.block(&key).map(|block| (plan.clone(), block)));
            let replaying = replaying
                || source.plan.as_ref().is_some_and(|plan| {
                    plan.replay.contains_key(crate::checkpoint::base_key(&key))
                });
            holds.register(&key, loaded, replaying, &cell);
            if let Some((_, block)) = &restore {
                let status = match block.status.as_str() {
                    "idle" => "idle",
                    "stopped" => "stopped",
                    _ => "running",
                };
                holds.report(
                    &key,
                    Some(status),
                    block.stamp.clone(),
                    block.turns,
                    block.wake.clone(),
                );
                // Under a virtual clock, its `time` is the checkpoint's
                // instant from now on, before its driver applies it.
                if !matches!(self.ctx.determinism(), crate::Determinism::Live) {
                    let time = block
                        .iso
                        .get(&structfs_core_store::path!("clock/monotonic_ns"))
                        .and_then(|ns| match ns {
                            structfs_core_store::Value::Integer(ns) => u64::try_from(*ns).ok(),
                            structfs_core_store::Value::Unsigned(ns) => Some(*ns),
                            _ => None,
                        });
                    holds.set_restored_time(&key, time);
                }
                // Its breakpoints, under the same ids (in force at its
                // handoff when it replays).
                let hit = block.breakpoints.as_ref().is_some_and(|breakpoints| {
                    holds.restore_breakpoints(&key, breakpoints, replaying)
                });
                // Captured stopped, or stopped at a breakpoint (idle
                // included): its stop hold is taken now, before anything
                // can release it (a replayed Block takes none).
                if (status == "stopped" || hit) && !replaying {
                    holds.stop(&key);
                }
                restores.insert(name.clone(), restore.clone().expect("present"));
            }
            cell.attach_holds(holds.clone(), key.clone());
            rollback.cells.push(cell.clone());
            cells.insert(name.clone(), cell);
            keys.insert(name.clone(), key);
            drivers.insert(name.clone(), driver);
        }

        let public = cells
            .get(&def.public)
            .expect("validated by AssemblyDef")
            .clone();
        let resolved = def.to_value_with(&|name, block| {
            resolved
                .get(name)
                .cloned()
                .unwrap_or_else(|| structfs_core_store::Value::from(block.artifact.as_str()))
        });
        Ok(Prepared {
            resolved,
            restores,
            def,
            cells,
            drivers,
            keys,
            children,
            public,
            eager: Vec::new(),
            provider_owner,
            spawned: Arc::default(),
            holds: holds.clone(),
            refuse_inert: source.plan.is_some() && !source.held,
        })
    }

    /// Phase two: build each block's wiring and register its runtime, for
    /// this level and (recursively) its nested assemblies, whose imports
    /// are bound here from the wires on their nesting block. Every cell of
    /// the tree exists by now, so a binding may name any sibling — another
    /// nested assembly's public cell included, in either direction.
    fn register(
        self: &Arc<Self>,
        prepared: &mut Prepared,
        imports: &HashMap<String, HostStore>,
        base_dir: &std::path::Path,
    ) -> Result<()> {
        let def = &prepared.def;
        let cells = &prepared.cells;
        let import = |name: &str| {
            imports.get(name).cloned().ok_or_else(|| {
                RuntimeError::assembly(format!(
                    "assembly '{}' wires undeclared import '${name}'",
                    def.name
                ))
            })
        };
        // Bind each nested assembly's imports: `block:/import -> target`
        // hands the child a store routed to the target, exactly as wiring
        // would — a sibling block (started lazily on first use) or one of
        // this level's own imports. `prepare` checked every wire names a
        // declared import and every import is bound. Children register
        // first, the order a depth-first walk gives.
        let mut bound = Vec::new();
        for (name, _) in &prepared.children {
            let mut child_imports = HashMap::new();
            for wire in def.wiring.iter().filter(|w| &w.block == name) {
                let store = match &wire.target {
                    WireTarget::Block(target) => {
                        HostStore::from_inner(HostInner::Grant(Arc::new(GrantStore::new(
                            self.ctx.clone(),
                            Target::Block(cells[target].clone()),
                            path!(""),
                        ))))
                    }
                    WireTarget::Import(name) => import(name)?,
                };
                child_imports.insert(wire.prefix[0].to_string(), store);
            }
            bound.push(child_imports);
        }
        for ((_, child), child_imports) in prepared.children.iter_mut().zip(bound) {
            self.register(child, &child_imports, base_dir)?;
        }

        let siblings: Vec<Arc<BlockCell>> = cells.values().cloned().collect();
        for (name, driver) in std::mem::take(&mut prepared.drivers) {
            let cell = cells[&name].clone();
            let block_def = &def.blocks[&name];
            let mut entries: Vec<(Path, Target)> = Vec::new();

            // Config appears read-only at /config (spec 02).
            if let Some(config) = def.config.get(&name) {
                let store = ReadOnly::new(MemoryStore::with_root(config.clone()));
                entries.push((path!("config"), Target::Store(host_store(store))));
            }
            let mut eager = false;
            // One instance per import per block: a block wired to an
            // instanced import at two prefixes holds one view at both.
            let mut instances: HashMap<&str, HostStore> = HashMap::new();
            let mut owned: Vec<HostStore> = Vec::new();
            for wire in def.wiring.iter().filter(|w| w.block == name) {
                let target = match &wire.target {
                    WireTarget::Block(target_name) => Target::Block(cells[target_name].clone()),
                    WireTarget::Import(import_name) => {
                        if let Some(store) = instances.get(import_name.as_str()) {
                            Target::Store(store.clone())
                        } else {
                            // An instanced import makes this block its own
                            // instance, and the block starts eagerly.
                            let instance = prepared.holds.instance_id();
                            let (store, instanced) = import(import_name)?
                                .instance_for(&name, &prepared.keys[&name], instance)
                                .map_err(|e| {
                                    RuntimeError::assembly(format!(
                                        "import '${import_name}' for block '{name}' of \
                                         assembly '{}': {e}",
                                        def.name
                                    ))
                                })?;
                            eager |= instanced;
                            if instanced {
                                owned.push(store.clone());
                            }
                            instances.insert(import_name, store.clone());
                            Target::Store(store)
                        }
                    }
                };
                entries.push((wire.prefix.clone(), target));
            }
            // A restored Block with state is running already: it starts
            // with its instance, never lazily.
            let restore = prepared.restores.remove(&name);
            if eager || restore.is_some() {
                prepared.eager.push(cell.clone());
            }
            let wiring = Arc::new(WiringTable::new(entries).owning(owned));
            // A mount the checkpoint holds state of that cannot take it
            // live holds the instance from here (spec 16, *Restoring*); a
            // restore starting running is refused for it, before anything
            // registers or starts (its keys released by the rollback).
            // Whether or not the checkpoint holds state of the mount: a
            // restored Block wired to one would go live into nothing.
            if let (Some(_), Some((holds, _))) = (&restore, cell.holds()) {
                for (prefix, resume) in wiring.resumable_mounts() {
                    if resume.goes_live() {
                        continue;
                    }
                    let prefix = prefix.to_string();
                    if prepared.refuse_inert {
                        return Err(RuntimeError::Store(crate::hold::inert_refusal(&prefix)));
                    }
                    holds.hold_inert(&prefix);
                }
            }

            self.ctx.lock_blocks().insert(
                cell.id.clone(),
                Arc::new(BlockRuntime {
                    cell,
                    driver,
                    wiring,
                    provider_owner: prepared.provider_owner.handle(),
                    siblings: siblings.clone(),
                    env: Arc::new(block_def.env.clone()),
                    args: Arc::new(block_def.args.clone()),
                    stdio_kind: block_def.stdio.clone(),
                    spawn: block_def.spawn,
                    base_dir: base_dir.to_path_buf(),
                    spawned: prepared.spawned.clone(),
                    transcript_key: prepared.keys[&name].clone(),
                    restore,
                    task: Mutex::new(None),
                }),
            );
        }
        Ok(())
    }

    /// Phase three: start the eager blocks, nested assemblies first, in
    /// the same deterministic order a depth-first walk of the definition
    /// gives.
    ///
    /// The public block starts eagerly, and so does every block wired to an
    /// instanced import; everything else is lazy — except
    /// under simulation, where every block starts at once: autonomous
    /// blocks are what concurrency means, and the seeded schedule needs
    /// them all in the runnable set from the top.
    /// The cells to start, in that order (starting one twice is nothing).
    fn start_order(self: &Arc<Self>, prepared: &Prepared) -> Vec<Arc<BlockCell>> {
        let mut order = Vec::new();
        for (_, child) in &prepared.children {
            order.extend(self.start_order(child));
        }
        // Blocks bound to an instanced import (a network) may be reached
        // through it, which lazy startup cannot see: they start first.
        order.extend(prepared.eager.iter().cloned());
        order.push(prepared.public.clone());
        if self.ctx.turnstile().is_some() {
            // Under simulation every block starts (and enrolls) here,
            // in deterministic iteration order; the launch happens once,
            // at the top of the tree, after all enrollment.
            order.extend(prepared.cells.values().cloned());
        }
        order
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Determinism;
    use structfs_core_store::Value;

    fn spelled(mode: &str, seed: Option<Value>) -> Value {
        let mut map = BTreeMap::from([("mode".to_string(), Value::from(mode))]);
        if let Some(seed) = seed {
            map.insert("seed".to_string(), seed);
        }
        Value::Map(map)
    }

    /// A checkpoint that crossed Value JSON spells its seed `Integer`; it
    /// still names the seeded runtime it was taken under.
    #[test]
    fn a_seed_spelled_either_way_names_the_same_determinism() {
        let seeded = Determinism::Seeded { seed: 7 };
        for seed in [Value::Unsigned(7), Value::Integer(7)] {
            let captured = spelled("seeded", Some(seed));
            assert!(same_determinism(Some(&captured), &seeded));
            let simulated = Determinism::Simulation { seed: 7 };
            assert!(!same_determinism(Some(&captured), &simulated));
        }
        assert!(same_determinism(Some(&determinism_value(&seeded)), &seeded));
        let other = spelled("seeded", Some(Value::Integer(8)));
        assert!(!same_determinism(Some(&other), &seeded));
        let negative = spelled("seeded", Some(Value::Integer(-7)));
        assert!(!same_determinism(Some(&negative), &seeded));
        let live = spelled("live", None);
        assert!(same_determinism(Some(&live), &Determinism::Live));
        assert!(!same_determinism(Some(&live), &seeded));
        let extra = spelled("live", Some(Value::Integer(0)));
        assert!(!same_determinism(Some(&extra), &Determinism::Live));
        assert!(!same_determinism(None, &Determinism::Live));
    }
}
