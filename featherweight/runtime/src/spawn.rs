//! Process control: spawn/wait/kill as the handle pattern
//! ([spec 09](https://github.com/StructFS/structfs/blob/main/isotope/spec/09-posix-closure.md)).
//!
//! One protocol serves two surfaces:
//!
//! - `iso/proc` for blocks whose definition grants `spawn: true`;
//! - [`crate::Runtime::management_store`], the runtime's own management
//!   surface (spec 08's "management API is StructFS").
//!
//! Writing a definition (or `{definition, grants}`) mints
//! `outstanding/{id}`. Reading the handle returns `{name, state, code}`;
//! reading `outstanding/{id}/wait` parks until the assembly's public
//! block is terminal — `wait(2)` is a blocking read. Operations on
//! `outstanding/{id}/store/...` route to the child's public store — the
//! handle is the parent's channel to its child. A Null write shuts the
//! assembly down and releases the handle — `kill(2)` is the release.
//!
//! # Grants
//!
//! A spawner may bind the child's declared imports to slices of its own
//! namespace: `{"definition": {...}, "grants": {"logger": "services/logs"}}`.
//! Each grant path must resolve inside the spawner's wiring — a block can
//! only delegate capabilities it holds, so grants attenuate, never widen.
//! A malformed `grants` (not a map, or a non-string grant) is
//! `InvalidArgument`.
//! The management surface has no namespace and accepts no grants.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::Duration;

use structfs_core_store::{path, DetachedFuture, Error, Path, Record, Value};
use structfs_service::handles::{
    CancelToken, HandleConfig, HandleCx, HandleProtocol, HandleStore, Opened,
};

use crate::assembly::AssemblyDef;
use crate::namespace::{GrantStore, HostInner, HostStore, WiringTable};
use crate::runtime::{AssemblyInstance, RuntimeInner, SpawnedChildren};

/// A spawn/management store: `HandleStore` over [`SpawnProtocol`].
pub type ProcStore = HandleStore<SpawnProtocol>;

/// The handle protocol for spawned assemblies.
pub struct SpawnProtocol {
    spawner: Arc<Spawner>,
    handle: tokio::runtime::Handle,
}

/// What an open needs to instantiate an assembly, shared with the open
/// future so the work runs when the store polls it.
struct Spawner {
    runtime: Weak<RuntimeInner>,
    base_dir: PathBuf,
    /// The spawner's wiring, for resolving grants. `None` for the
    /// management surface, which has no namespace to delegate from.
    spawner_wiring: Option<Arc<WiringTable>>,
    /// The spawning block's assembly's list of spawned children, so that
    /// assembly's shutdown deadline covers them. `None` for the management
    /// surface, whose handles belong to the host.
    registry: Option<SpawnedChildren>,
    /// The management surface (spec 16): its handles also serve `paused`,
    /// `blocks` and `endpoints`; an `iso/proc` handle answers them
    /// `not_found`.
    management: bool,
    /// Host imports the management surface offers every definition it
    /// spawns ([`crate::ManagementStore::with_imports`]).
    host_imports: std::sync::Mutex<HashMap<String, HostStore>>,
    /// The management surface's archive: restores read checkpoints, pages
    /// and blobs from it (spec 16, *Restoring*).
    archive: std::sync::Mutex<Option<Arc<crate::archive::Archive>>>,
    /// The transcripts a restore's `replay` may name
    /// ([`crate::ManagementStore::with_transcripts`]).
    transcripts: std::sync::Mutex<Option<Arc<crate::TranscriptProvider>>>,
}

impl SpawnProtocol {
    pub(crate) fn store(
        runtime: Weak<RuntimeInner>,
        base_dir: PathBuf,
        handle: tokio::runtime::Handle,
        spawner_wiring: Option<Arc<WiringTable>>,
        registry: Option<SpawnedChildren>,
    ) -> ProcStore {
        // The management surface is the one without a spawner's wiring.
        let management = spawner_wiring.is_none() && registry.is_none();
        HandleStore::with_config(
            Self {
                spawner: Arc::new(Spawner {
                    runtime,
                    base_dir,
                    spawner_wiring,
                    registry,
                    management,
                    host_imports: std::sync::Mutex::default(),
                    archive: std::sync::Mutex::default(),
                    transcripts: std::sync::Mutex::default(),
                }),
                handle,
            },
            // Every spawner (and the management surface) is one store and
            // one scope; each live handle is a whole assembly.
            HandleConfig::default()
                .with_handles(MAX_SPAWNED)
                .with_max_handles(MAX_SPAWNED),
        )
    }
}

impl SpawnProtocol {
    /// Offer `imports` to every definition this (management) surface
    /// spawns.
    pub(crate) fn set_host_imports(&self, imports: HashMap<String, HostStore>) {
        *self
            .spawner
            .host_imports
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = imports;
    }

    /// The management surface's archive, which restores read.
    pub(crate) fn set_archive(&self, archive: Arc<crate::archive::Archive>) {
        *self
            .spawner
            .archive
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(archive);
    }

    /// The transcripts a restore's `replay` may name, by name.
    pub(crate) fn set_transcripts(&self, transcripts: Arc<crate::TranscriptProvider>) {
        *self
            .spawner
            .transcripts
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(transcripts);
    }
}

/// A spawn's or restore's `start`: `"running"` (also when absent) or
/// `"held"`; anything else is `InvalidArgument`, naming the value as JSON.
fn start_held(start: Option<&Value>) -> Result<bool, Error> {
    match start {
        None => Ok(false),
        Some(Value::String(start)) if start == "running" => Ok(false),
        Some(Value::String(start)) if start == "held" => Ok(true),
        Some(other) => {
            let shown = crate::checkpoint::canonical(other)
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_else(|_| format!("{other:?}"));
            Err(Error::invalid_argument(format!(
                "start is \"running\" or \"held\", not {shown}"
            )))
        }
    }
}

/// Live spawned assemblies one spawn store (one block's `iso/proc`, or the
/// management surface) may hold at once; spawning past it is `Overloaded`.
const MAX_SPAWNED: usize = 1024;

impl Spawner {
    /// Split a spawn request into its definition, its grant bindings, and
    /// whether the wrapped form asks to start `held`. `grants` must be a
    /// map of import name to path string (absent or Null is none); any
    /// other shape is `InvalidArgument`, never a child spawned with the
    /// import silently unbound. `start` (spec 16, *The Management Store*)
    /// is `"running"` (the default) or `"held"`; any other value is
    /// `InvalidArgument`.
    fn parse_spawn(request: &Value) -> Result<(Value, BTreeMap<String, String>, bool), Error> {
        if let Value::Map(map) = request {
            if let Some(definition) = map.get("definition") {
                // A misspelt key would change what the spawn does unseen
                // (a `strat: held` spawning running): refused.
                if let Some(key) = map
                    .keys()
                    .find(|key| !matches!(key.as_str(), "definition" | "grants" | "start"))
                {
                    return Err(Error::invalid_argument(format!(
                        "a spawn takes definition, grants and start, not '{key}'"
                    )));
                }
                let held = start_held(map.get("start"))?;
                let mut grants = BTreeMap::new();
                match map.get("grants") {
                    None | Some(Value::Null) => {}
                    Some(Value::Map(entries)) => {
                        for (name, path) in entries {
                            let Value::String(path) = path else {
                                return Err(Error::invalid_argument(format!(
                                    "spawn: grant '{name}' must be a path string"
                                )));
                            };
                            grants.insert(name.clone(), path.clone());
                        }
                    }
                    Some(_) => {
                        return Err(Error::invalid_argument(
                            "spawn: grants must be a map of import name to path",
                        ))
                    }
                }
                return Ok((definition.clone(), grants, held));
            }
        }
        // Bare definition, no grants.
        Ok((request.clone(), BTreeMap::new(), false))
    }

    fn resolve_grants(
        &self,
        runtime: &Arc<RuntimeInner>,
        grants: BTreeMap<String, String>,
    ) -> Result<HashMap<String, HostStore>, Error> {
        if grants.is_empty() {
            return Ok(HashMap::new());
        }
        let Some(wiring) = &self.spawner_wiring else {
            return Err(Error::permission_denied(
                "grants require a spawner namespace; the management surface has none",
            ));
        };
        let mut imports = HashMap::new();
        for (name, raw_path) in grants {
            let path = Path::parse(&raw_path)?;
            // A block can only delegate what it holds: the grant must
            // resolve inside its own wired namespace.
            let Some((target, rel, _prefix)) = wiring.resolve(&path) else {
                return Err(Error::permission_denied(format!(
                    "cannot grant '{raw_path}': path is not wired into the spawner's namespace"
                )));
            };
            imports.insert(
                name,
                HostStore::from_inner(HostInner::Grant(Arc::new(GrantStore::new(
                    runtime.ctx(),
                    target.clone(),
                    rel,
                )))),
            );
        }
        Ok(imports)
    }
}

/// Per-handle state: one spawned assembly.
pub struct SpawnedAssembly {
    instance: Arc<AssemblyInstance>,
    cancel: CancelToken,
    /// The handle's id, for the References its reads mint.
    id: u64,
}

impl SpawnedAssembly {
    /// Start the instance (the management surface spawns it unstarted, and
    /// starts it once its handle is published). Nothing, the second time.
    pub(crate) fn start(&self) {
        self.instance.start_deferred();
    }

    /// The holds on the instance: who its turns are (`instances/self`).
    pub(crate) fn holds(&self) -> &Arc<crate::hold::Holds> {
        &self.instance.holds
    }

    /// The spawned instance.
    pub(crate) fn instance(&self) -> &Arc<AssemblyInstance> {
        &self.instance
    }

    /// Fires when the handle is released.
    pub(crate) fn cancel(&self) -> &CancelToken {
        &self.cancel
    }
}

/// The spawned instance a handle path (`outstanding/<i>`) names.
pub(crate) fn handle_of(store: &ProcStore, at: &Path) -> Option<Arc<SpawnedAssembly>> {
    let (id, _) = structfs_service::handles::parse_handle_path(at)?;
    store.get_handle(id)
}

/// The management paths, which only the management surface serves.
fn management_path(sub: &Path) -> bool {
    matches!(
        sub.iter().next(),
        Some("paused" | "blocks" | "endpoints" | "accept" | "checkpoints")
    )
}

impl HandleProtocol for SpawnProtocol {
    type Handle = SpawnedAssembly;

    fn open(&self, cx: HandleCx, request: Value) -> DetachedFuture<Opened<Self::Handle>> {
        // Instantiation's blocking work (definition files, parsing, artifact
        // compilation) runs on the blocking pool when the store polls the
        // open, never on the async worker serving it.
        let spawner = self.spawner.clone();
        Box::pin(async move { spawner.spawn(cx, request).await.map(Opened::Handle) })
    }

    fn read(&self, handle: Arc<Self::Handle>, sub: Path) -> DetachedFuture<Option<Record>> {
        let management = self.spawner.management;
        Box::pin(async move {
            // Status: {name, state, code}; on the management surface also
            // paused, blocks and endpoints (spec 16).
            let status = || {
                let status = handle.instance.public_cell().status_value();
                match management {
                    true => crate::manage::handle_value(status, &handle.instance.holds, handle.id),
                    false => status,
                }
            };
            if sub.is_empty() {
                return Ok(Some(Record::parsed(status())));
            }
            if &sub[0] == "store" {
                // The parent's channel to its child: route to the
                // child's public store.
                let rel = sub.slice(1, sub.len());
                return handle
                    .instance
                    .read(rel)
                    .await
                    .map(|v| v.map(Record::parsed));
            }
            if sub.len() == 1 && &sub[0] == "wait" {
                // wait(2): park until terminal; released handles interrupt.
                let public = handle.instance.public_cell().clone();
                tokio::select! {
                    _ = public.wait_terminal() => {}
                    _ = handle.cancel.cancelled() => {
                        return Err(Error::cancelled("spawn handle released"));
                    }
                }
                return Ok(Some(Record::parsed(public.status_value())));
            }
            if management && sub.len() >= 3 && &sub[0] == "blocks" && &sub[2] == "observe" {
                // An observation Request (spec 16, *The observation path*):
                // a read with effects, so never listed, only named.
                let Some(key) = structfs_core_store::PathComponent::key_of(&sub[1]) else {
                    return Err(Error::not_found(sub));
                };
                return handle
                    .instance
                    .holds
                    .observe(&key, sub.slice(3, sub.len()), &handle.cancel)
                    .await
                    .map(|found| found.map(Record::parsed));
            }
            if management {
                if let Some(found) =
                    crate::manage::read_handle(&handle.instance.holds, handle.id, &sub)
                {
                    return Ok(found.map(Record::parsed));
                }
            } else if management_path(&sub) {
                return Err(Error::not_found(sub));
            }
            // The status's own fields read back.
            Ok(status().get(&sub).cloned().map(Record::parsed))
        })
    }

    fn write(&self, handle: Arc<Self::Handle>, sub: Path, data: Record) -> DetachedFuture<Path> {
        let management = self.spawner.management;
        handle.start();
        Box::pin(async move {
            if !sub.is_empty() && &sub[0] == "store" {
                let rel = sub.slice(1, sub.len());
                let value = data.into_value(&structfs_core_store::NoCodec)?;
                let result = handle.instance.write(rel, value).await?;
                // Result paths come back in the handle's namespace.
                return Ok(path!("store").join(&result));
            }
            if management {
                let value = data.into_value(&structfs_core_store::NoCodec)?;
                let holds = &handle.instance.holds;
                if let Some(result) =
                    crate::manage::write_handle(holds, &sub, value, &handle.cancel).await
                {
                    return result;
                }
            } else if management_path(&sub) {
                return Err(Error::not_found(sub));
            }
            Err(Error::permission_denied(format!(
                "spawn handles accept writes only under 'store/': {sub}"
            )))
        })
    }

    fn close(&self, handle: Arc<Self::Handle>) {
        self.shut_down(handle);
    }
}

impl Spawner {
    /// Instantiate the requested assembly.
    async fn spawn(&self, cx: HandleCx, request: Value) -> Result<SpawnedAssembly, Error> {
        let runtime = self
            .runtime
            .upgrade()
            .ok_or_else(|| Error::overloaded("runtime is shutting down"))?;
        if let Value::Map(map) = &request {
            if map.contains_key("from") {
                return self.restore(cx, &runtime, map).await;
            }
        }
        let (definition, grants, held) = Self::parse_spawn(&request)?;
        // Only the management surface can release a hold: a held child of
        // `iso/proc` could never run.
        if held && !self.management {
            return Err(Error::invalid_argument(
                "start \"held\" is the management surface's; iso/proc spawns running",
            ));
        }
        let def = AssemblyDef::from_value(&definition)
            .map_err(|e| Error::invalid_argument(e.to_string()))?;
        let mut imports = self.resolve_grants(&runtime, grants)?;
        // The management surface's host imports, for what grants left
        // unbound.
        for (name, store) in self
            .host_imports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            imports.entry(name.clone()).or_insert_with(|| store.clone());
        }
        // The management surface starts the instance only once its handle
        // is published ([`SpawnedAssembly::start`]), so a Block's first turn
        // can already name its own instance (`instances/self`).
        let instance = runtime
            .instantiate_async_starting(
                &def,
                imports,
                &self.base_dir,
                !self.management,
                crate::runtime::Source::default(),
            )
            .await
            .map_err(|e| match e {
                crate::RuntimeError::Store(error) => error,
                crate::RuntimeError::Assembly(message) => Error::invalid_argument(message),
                other => Error::store("proc", "spawn", other.to_string()),
            })?;
        // Held from before its first turn: nothing has started yet (the
        // management surface starts it once its handle is published).
        if held {
            if let Err(e) = instance.holds.hold_at_start() {
                instance.request_shutdown();
                return Err(e);
            }
        }
        if let Some(registry) = &self.registry {
            crate::runtime::register_spawned(registry, &instance);
        }
        // In-place observation keeps its rollback base in the management
        // store's page store (spec 16).
        if let Some(archive) = self
            .archive
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            instance.holds.set_archive(archive);
        }
        Ok(SpawnedAssembly {
            instance,
            cancel: cx.cancel,
            id: cx.id,
        })
    }
}

impl Spawner {
    /// `write instances {"from": …, "start"?, "accept"?, "replay"?}`: a
    /// fresh instance from a checkpoint (spec 16, *Restoring*), always a
    /// new instantiation of its definition, its artifacts from their blobs.
    /// Each `replay` entry is a transcript name, or `{"transcript": name,
    /// "until": {"operations": n} | {"stamp": n}}` to hand off live there.
    async fn restore(
        &self,
        cx: HandleCx,
        runtime: &Arc<RuntimeInner>,
        request: &BTreeMap<String, Value>,
    ) -> Result<SpawnedAssembly, Error> {
        use crate::archive::{item_of, Kind, Provisional};
        let archive = self
            .archive
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| {
                Error::permission_denied("only the management store restores checkpoints")
            })?;
        if let Some(key) = request
            .keys()
            .find(|key| !matches!(key.as_str(), "from" | "start" | "accept" | "replay"))
        {
            return Err(Error::invalid_argument(format!(
                "a restore takes from, start, accept and replay, not '{key}'"
            )));
        }
        let id = request
            .get("from")
            .and_then(structfs_core_store::Reference::from_value)
            .and_then(|link| {
                link.path
                    .strip_prefix("checkpoints/")
                    .and_then(structfs_core_store::PathComponent::id_of)
            })
            .ok_or_else(|| {
                Error::invalid_argument("from is a Reference to checkpoints/<c> in this store")
            })?;
        let held = start_held(request.get("start"))?;
        let accept = match request.get("accept") {
            None => std::collections::BTreeSet::new(),
            Some(value) => crate::manage::mounts(value)?,
        };
        // The value and its items' provisional references under one lock.
        let mut guard = Provisional::new(&archive);
        let value = archive.checkpoint_selected(id, &mut guard)?;
        // A seeded continuation is only the original's under the same seed.
        let mode = crate::runtime::determinism_value(runtime.ctx().determinism());
        let captured = value.get(&path!("determinism")).cloned();
        if !crate::runtime::same_determinism(captured.as_ref(), runtime.ctx().determinism()) {
            return Err(Error::conflict(format!(
                "the checkpoint was taken under determinism {captured:?}, and this runtime's \
                 is {mode:?}"
            )));
        }
        let mut effects = std::collections::BTreeSet::new();
        if let Some(Value::Map(blocks)) = value.get(&path!("blocks")) {
            for block in blocks.values() {
                if let Some(Value::Array(listed)) = block.get(&path!("effects")) {
                    effects.extend(listed.iter().filter_map(|effect| match effect {
                        Value::String(effect) => Some(effect.clone()),
                        _ => None,
                    }));
                }
            }
        }
        if !held {
            if let Some(mount) = effects.iter().find(|mount| !accept.contains(*mount)) {
                return Err(Error::conflict(format!(
                    "the checkpoint lists the effect '{mount}', which the restore does not \
                     accept: a running fork would believe in an effect the live world does not \
                     hold (restore it held, or accept it)"
                )));
            }
        }
        let definition = value
            .get(&path!("definition"))
            .and_then(structfs_core_store::Reference::from_value)
            .and_then(|link| item_of(&link.path))
            .filter(|(kind, _)| *kind == Kind::Blob)
            .and_then(|(_, name)| archive.get(Kind::Blob, &name))
            .ok_or_else(|| Error::invalid_argument("the checkpoint's definition is no blob"))?;
        let definition: serde_json::Value = serde_json::from_slice(&definition)
            .map_err(|e| Error::invalid_argument(format!("the checkpoint's definition: {e}")))?;
        let def = AssemblyDef::from_value(&structfs_serde_store::json_to_value(definition)?)
            .map_err(|e| Error::invalid_argument(e.to_string()))?;
        let mut replay = BTreeMap::new();
        if let Some(named) = request.get("replay") {
            let Value::Map(named) = named else {
                return Err(Error::invalid_argument(
                    "replay maps block transcript keys to transcript names",
                ));
            };
            // Every entry's shape first: a malformed one is refused before
            // any transcript is opened.
            let named = named
                .iter()
                .map(|(key, entry)| {
                    crate::checkpoint::Replay::parse(key, entry)
                        .map(|(name, until)| (key, name, until))
                })
                .collect::<Result<Vec<_>, Error>>()?;
            let provider = self
                .transcripts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .ok_or_else(|| {
                    Error::permission_denied(
                        "this management store reads no transcripts (ManagementStore::\
                         with_transcripts)",
                    )
                })?;
            for (key, name, until) in named {
                let transcript = provider(&name)?;
                replay.insert(key.clone(), crate::checkpoint::Replay { transcript, until });
            }
        }
        let plan = Arc::new(crate::checkpoint::RestorePlan::new(
            &value,
            archive.clone(),
            guard,
            replay,
        )?);
        // An `until` before the Block's checkpoint state, or past its
        // transcript's end, is refused now, before anything runs.
        let live = value.get(&structfs_core_store::path!("determinism/mode"))
            == Some(&Value::from("live"));
        for (key, entry) in &plan.replay {
            entry.check(key, plan.block(key).as_deref(), live).await?;
        }
        // The scheduler continues from the checkpoint's draws only when it
        // serves nothing else: its draws are the whole runtime's, and
        // rewinding them would rewind every other instance's (spec 16,
        // *Restoring*). Decided now, applied once the fork exists.
        let rewind = match (
            runtime.ctx().turnstile(),
            value.get(&path!("scheduler/rng")),
        ) {
            (Some(turnstile), Some(Value::Unsigned(rng))) => Some((turnstile.clone(), *rng)),
            _ => None,
        };
        let mut imports = HashMap::new();
        for (name, store) in self
            .host_imports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            imports.insert(name.clone(), store.clone());
        }
        let instance = runtime
            .instantiate_async_starting(
                &def,
                imports,
                &self.base_dir,
                false,
                crate::runtime::Source {
                    archive: Some(archive.clone()),
                    plan: Some(plan),
                },
            )
            .await
            .map_err(|e| match e {
                crate::RuntimeError::Store(error) => error,
                crate::RuntimeError::Assembly(message) => Error::invalid_argument(message),
                mismatch @ (crate::RuntimeError::ReplayKeyMismatch { .. }
                | crate::RuntimeError::UnitsMismatch { .. }) => {
                    Error::conflict(mismatch.to_string())
                }
                other => Error::store("proc", "restore", other.to_string()),
            })?;
        instance.holds.set_archive(archive);
        // A running fork would go live at once: refused where a mount
        // holds state it cannot take live (it restores held only).
        if let Some(mount) = instance.holds.inert_mount().filter(|_| !held) {
            instance.shutdown(std::time::Duration::ZERO).await;
            return Err(crate::hold::inert_refusal(&mount));
        }
        // A held fork starts with its management hold taken, and acts on
        // nothing until it is released with its effects accepted.
        if held {
            instance.holds.pause_now();
            instance.holds.set_restored_held();
        }
        instance.holds.set_unaccepted(effects, accept);
        // Instantiated, nothing started yet (its Blocks enroll when the
        // handle starts them): the draws continue, if nothing else draws.
        if let Some((turnstile, rng)) = rewind {
            turnstile.set_rng_if_alone(rng);
        }
        Ok(SpawnedAssembly {
            instance,
            cancel: cx.cancel,
            id: cx.id,
        })
    }
}

impl SpawnProtocol {
    fn shut_down(&self, handle: Arc<SpawnedAssembly>) {
        // kill(2): release triggers shutdown. Request graceful shutdown
        // synchronously — parked blocks unblock even if the runtime is
        // torn down before the escalation task runs — then escalate
        // off-thread (close itself is synchronous). The escalation is
        // supervised by the runtime's cleanup supervisor, so it is joined
        // and an unclean shutdown is counted as a failure there
        // (`Runtime::cleanup_supervisor().reports()`), not dropped.
        handle.instance.request_shutdown();
        let instance = handle.instance.clone();
        let escalate = move |_cancel| async move {
            let report = instance.shutdown(SPAWNED_SHUTDOWN_TIMEOUT).await;
            if report.complete() {
                return Ok(());
            }
            tracing::warn!(
                assembly = %instance.name,
                remaining = report.remaining.len(),
                "a released spawn handle's assembly did not stop cleanly"
            );
            Err(Error::deadline_exceeded(format!(
                "spawned assembly '{}' left {} blocks unjoined",
                instance.name,
                report.remaining.len()
            )))
        };
        match self.spawner.runtime.upgrade() {
            Some(runtime) => runtime
                .ctx()
                .supervise("a released spawn handle's shutdown", escalate),
            None => {
                // The runtime is gone; nothing is left to report to.
                self.handle.spawn(async move {
                    let _ = escalate(CancelToken::new()).await;
                });
            }
        }
    }
}

/// How long a released spawn handle's assembly gets to stop.
const SPAWNED_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(test)]
mod tests {
    use super::*;

    fn request(grants: Value) -> Value {
        Value::Map(BTreeMap::from([
            ("definition".to_string(), Value::Map(BTreeMap::new())),
            ("grants".to_string(), grants),
        ]))
    }

    #[test]
    fn malformed_grants_are_refused_not_dropped() {
        let list = request(Value::Map(BTreeMap::from([(
            "logger".to_string(),
            Value::Array(vec![Value::from("services/logs")]),
        )])));
        let bare = request(Value::from("services/logs"));
        for malformed in [list, bare] {
            let err = Spawner::parse_spawn(&malformed).unwrap_err();
            assert!(matches!(err, Error::InvalidArgument { .. }), "{err}");
        }
        let (_, grants, held) = Spawner::parse_spawn(&request(Value::Map(BTreeMap::from([(
            "logger".to_string(),
            Value::from("services/logs"),
        )]))))
        .unwrap();
        assert_eq!(
            grants.get("logger").map(String::as_str),
            Some("services/logs")
        );
        assert!(!held);
        let (_, grants, _) = Spawner::parse_spawn(&request(Value::Null)).unwrap();
        assert!(grants.is_empty());
    }
}
