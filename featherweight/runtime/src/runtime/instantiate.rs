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
use crate::namespace::{host_store, HostStore, Target, WiringTable};

/// Undoes a partial instantiation: every block registered (or started) in
/// this scope and its nested children is shut down and deregistered unless
/// the instantiation completes.
///
/// Driver tasks that already started are not abandoned: their handles are
/// joined on a task supervised by the runtime's cleanup supervisor, so they
/// stay visible (and a failed join is counted) in
/// `Runtime::cleanup_supervisor().reports()` until they end. Transcript-key
/// claims are released too, so a retried instantiation gets the same keys —
/// and therefore the same block identities — a first success would have.
struct Rollback {
    ctx: Arc<RtCtx>,
    cells: Vec<Arc<BlockCell>>,
    children: std::cell::RefCell<Vec<Arc<AssemblyInstance>>>,
    claims: std::cell::RefCell<Vec<KeyClaim>>,
    armed: bool,
}

/// One claim on a transcript key base: the `n`th use of `base`.
#[derive(Clone)]
pub(super) struct KeyClaim {
    base: String,
    n: u64,
}

impl Drop for Rollback {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut cells = self.cells.clone();
        let mut claims = self.claims.get_mut().clone();
        for child in self.children.get_mut().iter() {
            cells.extend(child.all_cells());
            claims.extend(child.claims.iter().cloned());
        }
        for cell in &cells {
            cell.request_shutdown(ShutdownMode::Immediate);
        }
        let started: Vec<tokio::task::JoinHandle<()>> = {
            let mut blocks = self.ctx.lock_blocks();
            cells
                .iter()
                .filter_map(|cell| blocks.remove(&cell.id))
                .filter_map(|block| block.task.lock().unwrap_or_else(|e| e.into_inner()).take())
                .collect()
        };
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
            .supervise("a failed instantiation's tasks", |_cancel| async move {
                for task in started {
                    task.await
                        .map_err(|e| Error::store("runtime", "rollback", e.to_string()))?;
                }
                Ok(())
            });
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
        let instance = self.instantiate_scoped(def, imports, base_dir, &def.name);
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
        let inner = self.clone();
        let def = def.clone();
        let base_dir = base_dir.to_path_buf();
        let task = self
            .ctx
            .handle
            .spawn_blocking(move || inner.instantiate(&def, imports, &base_dir));
        let mut pending = PendingInstantiation {
            ctx: self.ctx.clone(),
            task: Some(task),
        };
        let joined = pending.task.as_mut().expect("just set").await;
        // Finished either way: nothing is left for the drop guard to reap.
        pending.task = None;
        joined.map_err(|e| RuntimeError::task_failed("instantiation", e))?
    }

    fn instantiate_scoped(
        self: &Arc<Self>,
        def: &AssemblyDef,
        imports: HashMap<String, HostStore>,
        base_dir: &std::path::Path,
        scope: &str,
    ) -> Result<Arc<AssemblyInstance>> {
        for import in def.imports.keys() {
            if !imports.contains_key(import) {
                return Err(RuntimeError::assembly(format!(
                    "assembly '{}' requires import '${}': {}",
                    def.name, import, def.imports[import]
                )));
            }
        }

        let provider_owner = self
            .ctx
            .cleanup
            .owner(structfs_service::OwnerLimits::default().with_resources(PROVIDER_RESOURCES))
            .map_err(|e| RuntimeError::Admission(e.to_string()))?;
        let mut rollback = Rollback {
            ctx: self.ctx.clone(),
            cells: Vec::new(),
            children: std::cell::RefCell::new(Vec::new()),
            claims: std::cell::RefCell::new(Vec::new()),
            armed: true,
        };
        let mut cells: BTreeMap<String, Arc<BlockCell>> = BTreeMap::new();
        let mut drivers: BTreeMap<String, Driver> = BTreeMap::new();
        let mut keys: BTreeMap<String, String> = BTreeMap::new();

        // Claim a block's transcript key: assembly-scoped, `#n` on
        // reuse. The counter lives for the runtime, so the same
        // definition spawned twice gets `…/kv` then `…/kv#2` — in spawn
        // order, which a deterministic run makes stable. The key is also
        // the block's *identity*: `BlockId` derives from it, so
        // `iso/self/id` answers the same string on every run — an input
        // a seeded run may read without breaking the same-seed claim.
        let claim_key = |name: &str| -> String {
            let base = format!("{scope}/{name}");
            let mut keys = self
                .ctx
                .transcript_keys
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let uses = keys.entry(base.clone()).or_insert(0);
            *uses += 1;
            let n = *uses;
            rollback.claims.borrow_mut().push(KeyClaim {
                base: base.clone(),
                n,
            });
            match n {
                1 => base,
                n => format!("{base}#{n}"),
            }
        };
        let mut new_cell = |name: &str, driver: Driver| {
            let key = claim_key(name);
            let mut cell = BlockCell::keyed(name.to_string(), def.failure_policy(name), &key);
            if let Some(turnstile) = self.ctx.turnstile() {
                cell.attach_simulation(&key, turnstile.clone());
            }
            cells.insert(name.to_string(), Arc::new(cell));
            keys.insert(name.to_string(), key);
            drivers.insert(name.to_string(), driver);
        };

        // Create cells (or recurse for nested assemblies).
        let mut children = Vec::new();
        for (name, block_def) in &def.blocks {
            let artifact = block_def.artifact.as_str();
            let prepared = self.prepared.get(artifact).cloned();
            if let Some(builtin) = artifact.strip_prefix("builtin:") {
                let factory = self.builtins.get(builtin).cloned().ok_or_else(|| {
                    RuntimeError::assembly(format!("unknown builtin block '{builtin}'"))
                })?;
                new_cell(name, Driver::Native(factory));
            } else if prepared.is_some() || artifact.ends_with(".wasm") {
                let driver = match prepared {
                    Some(driver) => driver,
                    None => {
                        self.load_artifact(artifact, std::fs::read(base_dir.join(artifact))?)?
                    }
                };
                let format = wasm_format(&driver.manifest()?, block_def.serialization.as_str())?;
                new_cell(name, Driver::Wasm(driver, format));
            } else if artifact.ends_with(".json")
                || artifact.ends_with(".yaml")
                || artifact.ends_with(".yml")
            {
                // The fractal property: a nested assembly is a block. Its
                // public cell serves as this block's cell.
                let source = std::fs::read_to_string(base_dir.join(artifact))?;
                let child_def = AssemblyDef::from_str(&source)?;
                if !child_def.imports.is_empty() {
                    return Err(RuntimeError::assembly(format!(
                        "nested assembly '{}' declares imports; binding parent \
                         wiring to child imports is not supported in the strawman",
                        child_def.name
                    )));
                }
                // The child's scope is its position in the tree, not its
                // definition's name: two nestings of one definition must
                // not share transcript identities.
                let child_scope = format!("{scope}/{name}");
                let child =
                    self.instantiate_scoped(&child_def, HashMap::new(), base_dir, &child_scope)?;
                rollback.children.borrow_mut().push(child.clone());
                children.push((name.clone(), child));
            } else {
                return Err(RuntimeError::assembly(format!(
                    "unsupported artifact reference '{artifact}' \
                     (expected builtin:{{name}}, *.wasm, or a nested *.json/*.yaml)"
                )));
            }
        }
        for (name, child) in &children {
            cells.insert(name.clone(), child.public.clone());
        }
        let children: Vec<_> = children.into_iter().map(|(_, child)| child).collect();

        let public = cells
            .get(&def.public)
            .expect("validated by AssemblyDef")
            .clone();
        let siblings: Vec<Arc<BlockCell>> = cells.values().cloned().collect();
        let spawned: super::SpawnedChildren = Arc::default();
        // A definition built or edited in code skips the parser's checks;
        // overlapping mounts are refused here before anything registers.
        def.validate_wiring()?;

        // Build each startable block's wiring and register its runtime.
        for (name, driver) in drivers {
            let cell = cells[&name].clone();
            let block_def = &def.blocks[&name];
            let mut entries: Vec<(Path, Target)> = Vec::new();

            // Config appears read-only at /config (spec 02).
            if let Some(config) = def.config.get(&name) {
                let store = ReadOnly::new(MemoryStore::with_root(config.clone()));
                entries.push((path!("config"), Target::Store(host_store(store))));
            }
            for wire in def.wiring.iter().filter(|w| w.block == name) {
                let target = match &wire.target {
                    WireTarget::Block(target_name) => Target::Block(cells[target_name].clone()),
                    WireTarget::Import(import) => Target::Store(imports[import].clone()),
                };
                entries.push((wire.prefix.clone(), target));
            }

            rollback.cells.push(cell.clone());
            self.ctx.lock_blocks().insert(
                cell.id.clone(),
                Arc::new(BlockRuntime {
                    cell,
                    driver,
                    wiring: Arc::new(WiringTable::new(entries)),
                    provider_owner: provider_owner.handle(),
                    siblings: siblings.clone(),
                    env: Arc::new(block_def.env.clone()),
                    args: Arc::new(block_def.args.clone()),
                    stdio_kind: block_def.stdio.clone(),
                    spawn: block_def.spawn,
                    base_dir: base_dir.to_path_buf(),
                    spawned: spawned.clone(),
                    transcript_key: keys[&name].clone(),
                    task: Mutex::new(None),
                }),
            );
        }

        // The public block starts eagerly; everything else is lazy —
        // except under simulation, where every block starts at once:
        // autonomous blocks are what concurrency means, and the seeded
        // schedule needs them all in the runnable set from the top.
        self.ctx.ensure_started(&public)?;
        if self.ctx.turnstile().is_some() {
            // Under simulation every block starts (and enrolls) here,
            // in deterministic iteration order; the launch happens once,
            // at the top of the tree, after all enrollment.
            for cell in cells.values() {
                self.ctx.ensure_started(cell)?;
            }
        }
        rollback.armed = false;
        let mut claims = rollback.claims.take();
        for child in &children {
            claims.extend(child.claims.iter().cloned());
        }
        Ok(Arc::new(AssemblyInstance {
            shutdown_lock: tokio::sync::Mutex::new(()),
            provider_owner,
            name: def.name.clone(),
            ctx: self.ctx.clone(),
            cells,
            public,
            children,
            claims,
            spawned,
        }))
    }
}
