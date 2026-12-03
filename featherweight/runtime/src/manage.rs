//! The management store
//! ([spec 16](https://github.com/StructFS/structfs/blob/main/isotope/spec/16-turns-and-checkpoints.md),
//! *The Management Store*; spec 08: the management API is StructFS).
//!
//! ```text
//! <management store>/
//! ├── instances/                   the spawn HandleStore (spec 09)
//! │   └── outstanding/<i>/         one instance
//! │       ├── store/…              the public Block's store (not listed)
//! │       ├── wait                 park until terminal (not listed)
//! │       ├── paused               bool, or "pending": the management hold
//! │       ├── accept               mounts whose effects a fork accepts
//! │       ├── checkpoints          write {} → take one; read: id → Reference
//! │       ├── endpoints            {store: <path>}: unlisted paths, as strings
//! │       └── blocks/<b>/
//! │           ├── turn             {status, held, unit | run_driven, stamp?, turns, wake?,
//! │           │                     checkpointable, reason?, step?}
//! │           ├── step             write {"budget": n}: one turn
//! │           ├── endpoints        {observe: <path>}: unlisted paths, as strings
//! │           └── observe/…        observation reads (not listed)
//! ├── checkpoints/<c>              checkpoint values (`crate::archive`)
//! ├── pages/sha256_<hex>           memory pages
//! ├── blobs/sha256_<hex>           definitions and artifacts
//! └── meta                         path descriptors
//! ```
//!
//! `<b>` is the Block's transcript key as one component
//! (`PathComponent::encode`). References are relative to the store's root,
//! so they stay valid wherever it is mounted. Writing `{"from": …}` to
//! `instances` restores a checkpoint as a fresh instance; writing
//! `{"definition": …, "start": "held"}` spawns one held before its first
//! turn, released by `paused false`.
//!
//! A read of `blocks/<b>/observe/<path>` is an observation Request to the
//! Block (spec 16, *Observation*), answered in an unrecorded observation
//! turn: rolled back on a held instance, a live view on a running one.
//! Its reads have effects, so it is reachable only through the `endpoints`
//! string, never a listed Reference.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use structfs_core_store::{
    path, DetachedFuture, DetachedReader, DetachedWriter, Error, Path, PathComponent, Record,
    Reference, Value,
};

use crate::archive::Archive;
use crate::namespace::HostStore;
use crate::spawn::ProcStore;

/// Where the spawn collection is mounted.
pub(crate) const INSTANCES: &str = "instances";

/// The archive's three collections (spec 16, *The page and blob stores*).
const ARCHIVED: [&str; 3] = ["checkpoints", "pages", "blobs"];

/// What one management store serves: its instances and its archive.
pub(crate) struct Surface {
    instances: ProcStore,
    archive: Arc<Archive>,
}

/// The runtime's management store (`Runtime::management_store`): a
/// detached store whose `instances` collection spawns and drives
/// assemblies, and whose `checkpoints`, `pages` and `blobs` hold the
/// checkpoints taken of them. Clones share one store.
#[derive(Clone)]
pub struct ManagementStore {
    inner: Arc<Surface>,
    /// The runtime's executor, for [`Self::blocking`].
    handle: tokio::runtime::Handle,
    /// Set once a standalone runtime's own executor shuts down; `None` for
    /// an embedder's executor, which [`BlockingManagement`] probes instead
    /// (only when an operation fails).
    closed: Option<Arc<AtomicBool>>,
}

impl ManagementStore {
    pub(crate) fn new(
        instances: ProcStore,
        archive: Arc<Archive>,
        handle: tokio::runtime::Handle,
        closed: Option<Arc<AtomicBool>>,
    ) -> Self {
        Self {
            inner: Arc::new(Surface { instances, archive }),
            handle,
            closed,
        }
    }

    /// This store as a synchronous
    /// [`Reader`](structfs_core_store::Reader)/[`Writer`](structfs_core_store::Writer), for a host with
    /// no executor of its own: see [`BlockingManagement`].
    pub fn blocking(&self) -> BlockingManagement {
        BlockingManagement(self.clone())
    }

    /// Offer `imports` to every assembly spawned through this store: a
    /// definition that declares an import of one of these names is bound to
    /// it (the management surface has no namespace to grant from). To wire
    /// this store into its own instances, offer [`Self::host_store`].
    pub fn with_imports(self, imports: HashMap<String, HostStore>) -> Self {
        self.inner.instances.protocol().set_host_imports(imports);
        self
    }

    /// Bound the bytes the store's pages, blobs and checkpoint values (by
    /// their Value JSON encoding) hold together ([`Self::DEFAULT_QUOTA`],
    /// 16 GiB, by default). Writing an item or importing a checkpoint past
    /// it, or a capture that would, is `resource_limit` (spec 16, *The page
    /// and blob stores*).
    pub fn with_archive_quota(self, bytes: u64) -> Self {
        self.inner.archive.set_limits(|limits| limits.quota = bytes);
        self
    }

    /// Bound the checkpoints the store holds (1024 by default; pending and
    /// failed entries do not count). Taking or importing one past it is
    /// `resource_limit` (spec 16, *Retention*).
    pub fn with_max_checkpoints(self, checkpoints: usize) -> Self {
        self.inner
            .archive
            .set_limits(|limits| limits.max_checkpoints = checkpoints);
        self
    }

    /// Verification mode (spec 16, *Incremental capture and the trusted
    /// hint*): every capture also hashes every page and fails (`conflict`)
    /// when a Block's `written_pages` hint omitted a page that changed.
    /// It costs O(memory) per capture.
    pub fn with_verification(self, verify: bool) -> Self {
        self.inner.archive.set_verify(verify);
        self
    }

    /// This store as a [`HostStore`] for an assembly's imports. It holds the
    /// store weakly, so an instance spawned through the store can be wired
    /// to it without keeping it alive; once the store is dropped, its
    /// operations fail `overloaded`.
    pub fn host_store(&self) -> HostStore {
        let weak = Arc::downgrade(&self.inner);
        // A Block's writes on its own instance (a checkpoint, `paused`, a
        // step) are no effects a checkpoint lists (spec 16, *Sinks*).
        let own = weak.clone();
        crate::namespace::async_host_store(WeakManagement(weak))
            .with_sink_writes(Arc::new(move |path: &Path| own_instance(&own, path)))
    }

    /// The instance a handle path this store answered
    /// (`instances/outstanding/<i>`) names, while its handle is held: for
    /// a host that stops it the way it stops any assembly — a graceful
    /// shutdown request, a deadline, its public block's exit code — before
    /// releasing the handle.
    pub fn instance(&self, handle: &Path) -> Option<Arc<crate::AssemblyInstance>> {
        let rest = match handle.iter().next() {
            Some(INSTANCES) => handle.slice(1, handle.len()),
            _ => return None,
        };
        crate::spawn::handle_of(&self.inner.instances, &rest)
            .map(|spawned| spawned.instance().clone())
    }

    /// A page's size in bytes: every `pages/<h>` item is exactly this long.
    pub const PAGE_SIZE: u64 = crate::archive::PAGE_SIZE as u64;

    /// The default bound on one blob.
    pub const MAX_BLOB_BYTES: u64 = crate::archive::MAX_BLOB_BYTES;

    /// The bound on one checkpoint value's Value JSON encoding.
    pub const MAX_VALUE_BYTES: u64 = crate::archive::MAX_VALUE_BYTES;

    /// The default archive quota ([`Self::with_archive_quota`]).
    pub const DEFAULT_QUOTA: u64 = crate::archive::DEFAULT_QUOTA;

    /// The store paths (`pages/sha256_<hex>`, `blobs/sha256_<hex>`) of the
    /// items checkpoint `value` names — only its `definition`, each
    /// block's `artifact` and `memory.pages`, the fields an item's count
    /// covers — with its shape checked as an import checks it
    /// (`invalid_argument` otherwise). What exports and imports a
    /// checkpoint directory walks.
    pub fn checkpoint_items(value: &Value) -> Result<Vec<String>, Error> {
        Ok(crate::archive::checkpoint_items(value)?
            .into_iter()
            .map(|(kind, name)| format!("{}/{name}", kind.collection()))
            .collect())
    }

    /// The store path `bytes` has as an item of `collection` (`pages` or
    /// `blobs`): `<collection>/sha256_<hex>` of their SHA-256, the name a
    /// copy of the item must carry. `None` for another collection.
    pub fn item_path(collection: &str, bytes: &[u8]) -> Option<String> {
        matches!(collection, "pages" | "blobs")
            .then(|| format!("{collection}/{}", crate::archive::name_of(bytes)))
    }

    /// Whether `name` spells an item name: `sha256_` and 64 lowercase hex
    /// digits.
    pub fn item_name(name: &str) -> bool {
        crate::archive::is_item_name(name)
    }

    /// Import checkpoint `value` as id `id` (spec 16, *Checkpoints are
    /// values*), as a directory of checkpoints is read back: ids are minted
    /// in order, so one below the next id is `conflict`, and the ids taken
    /// after continue from it. Its items must be present.
    pub fn import_checkpoint(&self, id: u64, value: Value) -> Result<(), Error> {
        self.inner.archive.import_at(Some(id), value).map(|_| ())
    }

    /// Store an item read back from a directory of checkpoints, verified
    /// already ([`crate::VerifiedItem::new`] hashed it to its name): as
    /// a write of its bytes to its own path, without hashing them again.
    /// An import verifies its pages in parallel, then stores each once.
    /// Its store path.
    pub fn put_verified(&self, item: crate::VerifiedItem) -> Result<String, Error> {
        let collection = item.collection();
        let name = self.inner.archive.put_verified(item)?;
        Ok(format!("{collection}/{name}"))
    }

    /// Never mint checkpoint id `id`, or any below it: for an id a
    /// directory holds that could not be imported, so the store's own
    /// checkpoints never take it.
    pub fn skip_checkpoint_id(&self, id: u64) -> Result<(), Error> {
        self.inner.archive.skip_through(id)
    }

    /// Name the transcripts a restore's `replay` may read: `provider`
    /// answers the store a name in `replay` stands for (spec 16,
    /// *Restoring*).
    pub fn with_transcripts(self, provider: Arc<crate::TranscriptProvider>) -> Self {
        self.inner.instances.protocol().set_transcripts(provider);
        self
    }
}

fn ready<T: Send + 'static>(result: Result<T, Error>) -> DetachedFuture<T> {
    Box::pin(async move { result })
}

/// Prefix every Reference in `value` with `instances/`: the spawn
/// collection mints them relative to its own root.
fn rebase(value: &mut Value) {
    if let Some(mut link) = Reference::from_value(value) {
        link.path = format!("{INSTANCES}/{}", link.path);
        *value = link.to_value();
        return;
    }
    match value {
        Value::Map(map) => map.values_mut().for_each(rebase),
        Value::Array(items) => items.iter_mut().for_each(rebase),
        _ => {}
    }
}

/// Whether `at` is beneath a handle's `store/`: working traffic, passed
/// through untouched.
fn working(at: &Path) -> bool {
    at.len() >= 3 && &at[0] == "outstanding" && &at[2] == "store"
}

/// `self/…` beneath `instances`, from a turn of an instance spawned through
/// this store: the same path beneath that instance's own handle,
/// `outstanding/<i>/…` (spec 16, *The Management Store*). Every other path
/// is itself; `None` when `self` names no instance (the caller is no turn
/// of one).
fn resolve_self(instances: &ProcStore, rest: Path) -> Option<Path> {
    if rest.iter().next() != Some(SELF) {
        return Some(rest);
    }
    let (holds, _) = crate::hold::caller()?;
    let id = instances.handle_ids().into_iter().find(|id| {
        instances
            .get_handle(*id)
            .is_some_and(|handle| Arc::ptr_eq(handle.holds(), &holds))
    })?;
    Some(ProcStore::handle_path(id).join(&rest.slice(1, rest.len())))
}

/// A Block's name for its own instance beneath `instances`.
pub(crate) const SELF: &str = "self";

/// `outstanding/<i>/checkpoints/…` (relative to `instances`): the handle id
/// and what follows `checkpoints`.
fn taken_path(rest: &Path) -> Option<(u64, Path)> {
    let parts: Vec<&str> = rest.iter().collect();
    match parts.as_slice() {
        ["outstanding", id, "checkpoints", ..] => {
            Some((PathComponent::id_of(id)?, rest.slice(3, rest.len())))
        }
        _ => None,
    }
}

/// A checkpoint request's payload: a map whose only key is an optional
/// `label` (a string of at most 256 bytes).
fn checkpoint_label(value: &Value) -> Result<Option<String>, Error> {
    let Value::Map(map) = value else {
        return Err(Error::invalid_argument(
            "a checkpoint is taken with a map: {} or {\"label\": …}",
        ));
    };
    if let Some(key) = map.keys().find(|key| *key != "label") {
        return Err(Error::invalid_argument(format!(
            "a checkpoint request takes only a label, not '{key}'"
        )));
    }
    match map.get("label") {
        None => Ok(None),
        Some(Value::String(label)) if label.len() <= 256 => Ok(Some(label.clone())),
        Some(_) => Err(Error::invalid_argument(
            "a checkpoint's label is a string of at most 256 bytes",
        )),
    }
}

/// A list of mounts (`accept`): strings, each a path.
pub(crate) fn mounts(value: &Value) -> Result<std::collections::BTreeSet<String>, Error> {
    let Value::Array(items) = value else {
        return Err(Error::invalid_argument("accept takes a list of mounts"));
    };
    items
        .iter()
        .map(|item| match item {
            Value::String(mount) if Path::parse(mount).is_ok() => Ok(mount.clone()),
            _ => Err(Error::invalid_argument(
                "accept takes a list of mount paths",
            )),
        })
        .collect()
}

/// Whether a write through a management store at `path` (beneath its root)
/// is on the writing Block's own instance: a sink write, not an effect
/// (spec 16, *Sinks*). By handle (`instances/outstanding/<id>/…`) it is
/// when that handle is the caller's instance — or, judging a replayed
/// prefix at a landing, when it is the handle of the instance that
/// recorded it (a restore's checkpoint names it). A replay whose recording
/// instance is not known writes by handle on no instance of its own: what
/// holds that id now, or whether anything does, says nothing about it.
fn own_instance(surface: &Weak<Surface>, path: &Path) -> bool {
    let parts: Vec<&str> = path.iter().collect();
    match parts.as_slice() {
        [INSTANCES, SELF, ..] => true,
        [INSTANCES, "outstanding", id, ..] => {
            let Some(id) = PathComponent::id_of(id) else {
                return false;
            };
            if let Some(recorded) = crate::hold::replayed() {
                return recorded == Some(id);
            }
            let Some(surface) = surface.upgrade() else {
                return false;
            };
            let (Some(handle), Some((holds, _))) =
                (surface.instances.get_handle(id), crate::hold::caller())
            else {
                return false;
            };
            Arc::ptr_eq(handle.holds(), &holds)
        }
        _ => false,
    }
}

fn read(surface: &Surface, from: &Path) -> DetachedFuture<Option<Record>> {
    let instances = &surface.instances;
    let Some(first) = from.iter().next() else {
        return ready(Ok(Some(Record::parsed(root()))));
    };
    let rest = from.slice(1, from.len());
    match first {
        first if ARCHIVED.contains(&first) => ready(
            crate::archive::read(&surface.archive, first, &rest)
                .map(|found| found.map(Record::parsed)),
        ),
        INSTANCES => {
            let Some(rest) = resolve_self(instances, rest) else {
                return ready(Ok(None));
            };
            // `<inst>/checkpoints`: the checkpoints taken from the instance
            // and still held, each a Reference to the store's own.
            if let Some((id, tail)) = taken_path(&rest) {
                if crate::spawn::handle_of(instances, &rest).is_none() {
                    return ready(Ok(None));
                }
                let listing = Value::Map(
                    surface
                        .archive
                        .taken_from(id)
                        .into_iter()
                        .map(|c| {
                            let link = Reference::new(format!("checkpoints/{c}")).to_value();
                            (c.to_string(), link)
                        })
                        .collect(),
                );
                let parts: Vec<&str> = tail.iter().collect();
                return ready(Ok(navigate(listing, &parts).map(Record::parsed)));
            }
            let pass = working(&rest);
            let read = instances.read_as(&Default::default(), &rest);
            // A Reference's own `path`, read on its own, is rebased too.
            let parent = (!pass && rest.len() > 1 && &rest[rest.len() - 1] == "path")
                .then(|| instances.read_as(&Default::default(), &rest.slice(0, rest.len() - 1)));
            Box::pin(async move {
                Ok(match read.await? {
                    Some(Record::Parsed(mut value)) if !pass => {
                        let link = match parent {
                            Some(parent) => parent
                                .await?
                                .and_then(|r| r.as_value().and_then(Reference::from_value)),
                            None => None,
                        };
                        match (link, &value) {
                            (Some(link), Value::String(path)) if *path == link.path => {
                                value = Value::String(format!("{INSTANCES}/{path}"));
                            }
                            _ => rebase(&mut value),
                        }
                        Some(Record::Parsed(value))
                    }
                    other => other,
                })
            })
        }
        "meta" => ready(Ok(read_meta(&rest).map(Record::parsed))),
        _ => ready(Ok(None)),
    }
}

fn write(surface: &Surface, to: &Path, data: Record) -> DetachedFuture<Path> {
    let instances = &surface.instances;
    match to.iter().next() {
        Some(first) if ARCHIVED.contains(&first) => {
            let written = data
                .into_value(&structfs_core_store::NoCodec)
                .and_then(|value| {
                    crate::archive::write(&surface.archive, first, &to.slice(1, to.len()), value)
                });
            ready(written)
        }
        Some(INSTANCES) => {
            let Some(rest) = resolve_self(instances, to.slice(1, to.len())) else {
                return ready(Err(Error::not_found(to.clone())));
            };
            // `write <inst>/checkpoints {…}`: take one; answered with the
            // store's own `checkpoints/<c>` (spec 16, *Taking a checkpoint*).
            if let Some((id, tail)) = taken_path(&rest) {
                let Some(handle) = crate::spawn::handle_of(instances, &rest) else {
                    return ready(Err(Error::not_found(to.clone())));
                };
                if !tail.is_empty() {
                    return ready(Err(Error::conflict(
                        "a checkpoint value is immutable; release it at checkpoints/<c>",
                    )));
                }
                let label = data
                    .into_value(&structfs_core_store::NoCodec)
                    .and_then(|value| checkpoint_label(&value));
                let archive = surface.archive.clone();
                return Box::pin(async move {
                    let spec = crate::hold::CaptureSpec {
                        archive,
                        from: id,
                        label: label?,
                    };
                    let minted = handle
                        .holds()
                        .request_checkpoint(spec, handle.cancel())
                        .await?;
                    Ok(Path::from_components(vec![
                        "checkpoints".to_string(),
                        minted.to_string(),
                    ]))
                });
            }
            let spawn = rest.is_empty();
            let write = instances.write_as(&Default::default(), &rest, data);
            let instances = instances.clone();
            Box::pin(async move {
                let written = write.await?;
                // A spawned instance starts once its handle is published:
                // its Blocks' first turns can name it.
                if spawn {
                    if let Some(handle) = crate::spawn::handle_of(&instances, &written) {
                        handle.start();
                    }
                }
                Ok(path!("instances").join(&written))
            })
        }
        Some("meta") => ready(Err(Error::permission_denied("meta is read-only"))),
        Some(_) => ready(Err(Error::not_found(to.clone()))),
        None => ready(Err(Error::permission_denied(
            "the management store's root is not writable; spawn through 'instances'",
        ))),
    }
}

/// The root: its children, as References (a page is never inlined).
fn root() -> Value {
    Value::Map(
        [INSTANCES, "meta"]
            .into_iter()
            .chain(ARCHIVED)
            .map(|child| (child.to_string(), Reference::new(child).to_value()))
            .collect(),
    )
}

impl DetachedReader for ManagementStore {
    fn read_detached(&mut self, from: &Path) -> DetachedFuture<Option<Record>> {
        read(&self.inner, from)
    }
}

impl DetachedWriter for ManagementStore {
    fn write_detached(&mut self, to: &Path, data: Record) -> DetachedFuture<Path> {
        write(&self.inner, to, data)
    }
}

/// A [`ManagementStore`] as a synchronous
/// [`Reader`](structfs_core_store::Reader)/[`Writer`](structfs_core_store::Writer)
/// ([`ManagementStore::blocking`]): each operation runs to completion on
/// the runtime's own Tokio runtime, blocking the calling thread — the
/// embedding for a host that spawns, steps, checkpoints and observes from
/// plain synchronous code. With a runtime built from
/// [`RuntimeConfig::standalone`](crate::RuntimeConfig::standalone) the host
/// never touches Tokio at all.
///
/// - The calling thread must not be one of a Tokio runtime's: an operation
///   from inside one is `conflict` (blocking there would stall the
///   executor the operation needs; use the detached operations there).
/// - The runtime's executor must be multi-thread: over a current-thread one
///   every operation is `invalid_argument`. Blocks run whether or not an
///   operation is in progress, and `Handle::block_on` never drives a
///   current-thread runtime's timers, so its Blocks' `iso/time/after`,
///   deadlines and timeouts would never fire.
/// - Once a standalone runtime's executor has shut down (the runtime
///   dropped, or [`Runtime::shutdown_executor`](crate::Runtime::shutdown_executor)),
///   every operation is `cancelled`, checked at no cost. Over an embedder's
///   executor that has shut down, an operation that fails for it is
///   `cancelled` (probed only then: the success path costs nothing extra).
///
/// Clones share one store.
#[derive(Clone)]
pub struct BlockingManagement(ManagementStore);

impl BlockingManagement {
    /// The store this one blocks on.
    pub fn store(&self) -> &ManagementStore {
        &self.0
    }

    fn block_on<T>(&self, operation: DetachedFuture<T>) -> Result<T, Error> {
        let handle = &self.0.handle;
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(Error::conflict(
                "a blocking management operation from inside a Tokio runtime \
                 (use the ManagementStore's detached operations there, or call \
                 from a plain thread)",
            ));
        }
        if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::CurrentThread {
            return Err(Error::invalid_argument(
                "blocking management needs a multi-thread Tokio runtime: a \
                 current-thread one fires no timers while only Handle::block_on \
                 drives it (RuntimeConfig::standalone builds one)",
            ));
        }
        // Without an executor an operation could only fail some other,
        // untyped way. A standalone runtime's executor says so at no cost
        // (its shutdown sets the flag first), before the operation and if it
        // fails; an embedder's is probed only when an operation failed.
        let gone = || Error::cancelled("the runtime's executor has shut down");
        let closed = &self.0.closed;
        let is_closed = || match closed {
            Some(flag) => flag.load(Ordering::SeqCst),
            None => executor_gone(handle),
        };
        if closed
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
        {
            return Err(gone());
        }
        handle
            .block_on(operation)
            .map_err(|error| if is_closed() { gone() } else { error })
    }
}

/// Whether `handle`'s executor has shut down: a task spawned on one is
/// cancelled at once. It needs a free worker, so it is asked only on the
/// error path.
fn executor_gone(handle: &tokio::runtime::Handle) -> bool {
    let probe = handle.clone();
    handle.block_on(async move { probe.spawn(async {}).await.is_err() })
}

impl structfs_core_store::Reader for BlockingManagement {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        self.block_on(read(&self.0.inner, from))
    }
}

impl structfs_core_store::Writer for BlockingManagement {
    fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
        self.block_on(write(&self.0.inner, to, data))
    }
}

/// [`ManagementStore::host_store`]: the store, held weakly.
struct WeakManagement(Weak<Surface>);

impl WeakManagement {
    fn upgrade(&self) -> Result<Arc<Surface>, Error> {
        self.0
            .upgrade()
            .ok_or_else(|| Error::overloaded("the management store is gone"))
    }
}

impl DetachedReader for WeakManagement {
    fn read_detached(&mut self, from: &Path) -> DetachedFuture<Option<Record>> {
        match self.upgrade() {
            Ok(surface) => read(&surface, from),
            Err(error) => ready(Err(error)),
        }
    }
}

impl DetachedWriter for WeakManagement {
    fn write_detached(&mut self, to: &Path, data: Record) -> DetachedFuture<Path> {
        match self.upgrade() {
            Ok(surface) => write(&surface, to, data),
            Err(error) => ready(Err(error)),
        }
    }
}

// === An instance's management paths ===

/// A step's payload, also what `blocks/<b>/step` reads as (a write-only
/// path reads as its schema).
const STEP_ACCEPTS: &str = "{\"budget\": n, \"unit\"?: u}: one ordinary turn of n units (a \
                            positive integer) of the primary unit, or of the declared unit u";

/// A Block's name beneath `blocks`: its transcript key as one component.
pub(crate) fn block_name(key: &str) -> String {
    PathComponent::encode(key).to_string()
}

/// The handle's own read, `outstanding/<id>` relative to the spawn
/// collection: its status (`{name, state, code}`), `error` once its public
/// Block failed, `paused`, `accept`, `inert`, `blocks`, `checkpoints` and
/// `endpoints`.
pub(crate) fn handle_value(
    status: Value,
    error: Option<Value>,
    holds: &crate::hold::Holds,
    id: u64,
) -> Value {
    let Value::Map(mut map) = status else {
        return status;
    };
    // A failed public Block: why (`{kind, message}`).
    if let Some(error) = error {
        map.insert("error".to_string(), error);
    }
    map.insert("paused".to_string(), holds.paused_value());
    map.insert("accept".to_string(), holds.accept_value());
    map.insert("inert".to_string(), holds.inert_value());
    map.insert(
        "blocks".to_string(),
        Reference::new(format!("outstanding/{id}/blocks")).to_value(),
    );
    map.insert(
        "checkpoints".to_string(),
        Reference::new(format!("outstanding/{id}/checkpoints")).to_value(),
    );
    // Reads with effects are never listed as References: named as strings.
    map.insert(
        "endpoints".to_string(),
        Value::Map(BTreeMap::from([(
            "store".to_string(),
            Value::String(format!("{INSTANCES}/outstanding/{id}/store")),
        )])),
    );
    Value::Map(map)
}

/// A read beneath a handle on the management surface (`sub` relative to
/// the handle, not `store/…` or `wait`): `None` when `sub` names no
/// management path, so the caller navigates the handle's value.
pub(crate) fn read_handle(
    holds: &crate::hold::Holds,
    id: u64,
    sub: &Path,
) -> Option<Option<Value>> {
    let parts: Vec<&str> = sub.iter().collect();
    match parts.as_slice() {
        ["paused", rest @ ..] => Some(navigate(holds.paused_value(), rest)),
        ["accept", rest @ ..] => Some(navigate(holds.accept_value(), rest)),
        ["inert", rest @ ..] => Some(navigate(holds.inert_value(), rest)),
        ["blocks"] => Some(Some(Value::Map(
            holds
                .block_keys()
                .iter()
                .map(|key| {
                    let name = block_name(key);
                    let link = Reference::new(format!("outstanding/{id}/blocks/{name}"));
                    (name, link.to_value())
                })
                .collect(),
        ))),
        ["blocks", name, rest @ ..] => {
            let key = PathComponent::key_of(name)?.into_owned();
            let turn = holds.turn_value(&key)?;
            let at = format!("outstanding/{id}/blocks/{name}");
            // `observe` reads run observation turns: named as a string,
            // never listed as a Reference (spec 16, *No side-effecting
            // References*).
            let endpoints = Value::Map(BTreeMap::from([(
                "observe".to_string(),
                Value::String(format!("{INSTANCES}/{at}/observe")),
            )]));
            // Breakpoints (spec 16, *Breakpoints*): id → Reference, each
            // `{unit, at}`; reading them has no effect.
            let breakpoints = || {
                Value::Map(
                    holds
                        .breakpoint_ids(&key)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|bid| {
                            let link = Reference::new(format!("{at}/breakpoints/{bid}"));
                            (bid.to_string(), link.to_value())
                        })
                        .collect(),
                )
            };
            Some(match rest {
                [] => Some(Value::Map(BTreeMap::from([
                    (
                        "turn".to_string(),
                        Reference::new(format!("{at}/turn")).to_value(),
                    ),
                    (
                        "step".to_string(),
                        Reference::new(format!("{at}/step")).to_value(),
                    ),
                    (
                        "breakpoints".to_string(),
                        Reference::new(format!("{at}/breakpoints")).to_value(),
                    ),
                    ("endpoints".to_string(), endpoints),
                ]))),
                ["turn", rest @ ..] => navigate(turn, rest),
                ["step", rest @ ..] => navigate(step_schema(), rest),
                ["breakpoints"] => Some(breakpoints()),
                ["breakpoints", bid, rest @ ..] => PathComponent::id_of(bid)
                    .and_then(|bid| holds.breakpoint(&key, bid))
                    .and_then(|breakpoint| navigate(breakpoint, rest)),
                ["endpoints", rest @ ..] => navigate(endpoints, rest),
                _ => None,
            })
        }
        _ => None,
    }
}

fn navigate(value: Value, rest: &[&str]) -> Option<Value> {
    if rest.is_empty() {
        return Some(value);
    }
    let at = Path::from_components(rest.iter().map(|c| c.to_string()).collect());
    value.get(&at).cloned()
}

/// A write beneath a handle on the management surface. `None` when `sub`
/// names no management path.
pub(crate) async fn write_handle(
    holds: &Arc<crate::hold::Holds>,
    sub: &Path,
    value: Value,
    cancel: &structfs_service::handles::CancelToken,
) -> Option<Result<Path, Error>> {
    let parts: Vec<&str> = sub.iter().collect();
    Some(match parts.as_slice() {
        ["paused"] => match value {
            Value::Bool(paused) => holds.set_paused(paused, cancel).await.map(|()| sub.clone()),
            // Null deletes: the management hold is released.
            Value::Null => holds.set_paused(false, cancel).await.map(|()| sub.clone()),
            other => Err(Error::invalid_argument(format!(
                "paused takes a boolean, not {other:?}"
            ))),
        },
        // A fork's effects, accepted for its release (spec 16, *Restoring*).
        ["accept"] => mounts(&value).map(|accepted| {
            holds.accept(accepted.into_iter().collect());
            sub.clone()
        }),
        // Observation is read-only (spec 16): whatever a write did would be
        // rolled back on a held instance, and must change nothing on a
        // running one.
        ["blocks", name, "observe", ..] => {
            match PathComponent::key_of(name).and_then(|key| holds.turn_value(&key)) {
                None => Err(Error::not_found(sub.clone())),
                Some(_) => Err(Error::permission_denied(
                    "observation is read-only: a write to observe/... is refused",
                )),
            }
        }
        // Breakpoints (spec 16, *Breakpoints*): no hold is taken, so a
        // write is answered at once from anywhere.
        ["blocks", name, "breakpoints", rest @ ..] => {
            let Some(key) = PathComponent::key_of(name)
                .map(|key| key.into_owned())
                .filter(|key| holds.turn_value(key).is_some())
            else {
                return Some(Err(Error::not_found(sub.clone())));
            };
            match (rest, value) {
                ([], Value::Null) => holds.delete_breakpoint(&key, None).map(|()| sub.clone()),
                ([], value) => holds.set_breakpoint(&key, &value).map(|id| {
                    Path::from_components(vec![
                        "blocks".to_string(),
                        name.to_string(),
                        "breakpoints".to_string(),
                        id.to_string(),
                    ])
                }),
                ([bid, more @ ..], value) => {
                    let id = PathComponent::id_of(bid);
                    let exists = id.and_then(|id| holds.breakpoint(&key, id)).is_some();
                    match (id, more.is_empty(), value) {
                        (Some(id), true, Value::Null) => holds
                            .delete_breakpoint(&key, Some(id))
                            .map(|()| sub.clone()),
                        // A breakpoint is replaced by deleting it and setting
                        // another; ids are minted only by the collection.
                        _ if exists => Err(Error::conflict(
                            "a breakpoint is immutable: delete it and set another",
                        )),
                        _ => Err(Error::not_found(sub.clone())),
                    }
                }
            }
        }
        ["blocks", name, verb @ ("turn" | "step")] => {
            let Some(key) = PathComponent::key_of(name).map(|key| key.into_owned()) else {
                return Some(Err(Error::invalid_argument(format!(
                    "'{name}' spells no block name"
                ))));
            };
            if holds.turn_value(&key).is_none() {
                return Some(Err(Error::not_found(sub.clone())));
            }
            let turn = Path::from_components(vec![
                "blocks".to_string(),
                name.to_string(),
                "turn".to_string(),
            ]);
            match *verb {
                "turn" => match resume_request(&value) {
                    Ok(()) => holds.resume(&key).map(|()| turn),
                    Err(error) => Err(error),
                },
                _ => match step_budget(&value) {
                    Ok((budget, unit)) => holds
                        .request_step(&key, budget, unit.as_deref())
                        .await
                        .map(|()| turn),
                    Err(error) => Err(error),
                },
            }
        }
        _ => return None,
    })
}

/// `{"resume": true}` (or Null: deleting the stop hold).
fn resume_request(value: &Value) -> Result<(), Error> {
    match value {
        Value::Null => Ok(()),
        Value::Map(map) if map.len() == 1 && map.get("resume") == Some(&Value::Bool(true)) => {
            Ok(())
        }
        other => Err(Error::invalid_argument(format!(
            "turn takes {{\"resume\": true}}, not {other:?}"
        ))),
    }
}

/// `{"budget": n, "unit"?: u}`, n a positive integer (only the runtime
/// calls `turn(0)`) and u a unit's name, which the Block's declaration
/// checks.
fn step_budget(value: &Value) -> Result<(u64, Option<String>), Error> {
    let malformed = || Error::invalid_argument(format!("step takes {STEP_ACCEPTS}; got {value:?}"));
    let Value::Map(map) = value else {
        return Err(malformed());
    };
    if map.keys().any(|key| key != "budget" && key != "unit") {
        return Err(malformed());
    }
    let budget = match map.get("budget") {
        Some(Value::Integer(n)) if *n > 0 => *n as u64,
        Some(Value::Unsigned(n)) if *n > 0 && i64::try_from(*n).is_ok() => *n,
        _ => return Err(malformed()),
    };
    let unit = match map.get("unit") {
        None => None,
        Some(Value::String(unit)) => Some(unit.clone()),
        Some(_) => return Err(malformed()),
    };
    Ok((budget, unit))
}

// === Self-description ===

/// One path template the store serves, and its descriptor.
struct Template {
    path: &'static str,
    readable: bool,
    writable: bool,
    blocking: bool,
    /// Declared only where reads and writes share it: a path whose writes
    /// must be recorded (a hold-taking write's acknowledgement) declares
    /// none, so its reads are recorded too.
    class: Option<&'static str>,
    description: &'static str,
    accepts: Option<&'static str>,
    returns: Option<&'static str>,
}

const fn node(
    path: &'static str,
    class: Option<&'static str>,
    description: &'static str,
) -> Template {
    Template {
        path,
        readable: true,
        writable: false,
        blocking: false,
        class,
        description,
        accepts: None,
        returns: None,
    }
}

const OBSERVATION: Option<&str> = Some("observation");

/// What `blocks/{name}/observe/…` does (spec 16, *Observation*).
const OBSERVE: &str = "Observation: a read of observe/<path> is an observation Request for \
     <path> to the Block, answered in an unrecorded observation turn at its next boundary \
     (rolled back on a held instance; a live view on a running one); writes are refused \
     permission_denied";

const TEMPLATES: &[Template] = &[
    Template {
        writable: true,
        accepts: Some(
            "an assembly definition, or {definition, grants?, start?: running|held}; or \
             {from: <Reference to \
             checkpoints/{id}>, start?: running|held, accept?: [mount], replay?: {key: \
             transcript}} to restore a checkpoint as a fresh instance",
        ),
        returns: Some("instances/outstanding/{id}"),
        ..node(
            "instances",
            None,
            "Spawned instances: write a definition to spawn one, or a checkpoint to restore \
             from; reads list them",
        )
    },
    node("instances/outstanding", OBSERVATION, "The live instances"),
    Template {
        writable: true,
        accepts: Some("null: shut the instance down and release the handle"),
        ..node(
            "instances/outstanding/{id}",
            None,
            "One instance: {name, state, code, error?, paused, accept, inert, blocks, \
             checkpoints, endpoints}; error ({kind, message}) says why a failed public Block \
             failed",
        )
    },
    Template {
        blocking: true,
        ..node(
            "instances/outstanding/{id}/wait",
            None,
            "Park until the instance's public Block is terminal; its status",
        )
    },
    Template {
        writable: true,
        ..node(
            "instances/outstanding/{id}/store",
            None,
            "The public Block's store: reads and writes are Requests to it",
        )
    },
    Template {
        writable: true,
        accepts: Some("true takes the management hold, false (or null) releases it"),
        ..node(
            "instances/outstanding/{id}/paused",
            None,
            "The management hold: true, false, or \"pending\" (requested from inside the \
             instance, taken when the caller's turn returns)",
        )
    },
    Template {
        writable: true,
        accepts: Some("a list of mounts: effects accepted for the fork's release"),
        ..node(
            "instances/outstanding/{id}/accept",
            None,
            "The mounts whose effects a fork accepts; releasing a fork's last hold with an \
             effect not accepted is conflict",
        )
    },
    node(
        "instances/outstanding/{id}/inert",
        None,
        "The mounts holding a fork for good: each holds checkpoint state it cannot take \
         live (a host that only inspects), so the fork is observed, stepped and \
         checkpointed held, and paused false is conflict naming the first",
    ),
    Template {
        writable: true,
        accepts: Some("{} or {\"label\": <string>}: take a checkpoint"),
        returns: Some("checkpoints/{id}"),
        ..node(
            "instances/outstanding/{id}/checkpoints",
            None,
            "The checkpoints taken from the instance and still held, id -> Reference; write \
             {} to take one (it answers once complete, or at once and pending from a turn of \
             the instance)",
        )
    },
    node(
        "instances/outstanding/{id}/checkpoints/{id}",
        OBSERVATION,
        "A checkpoint taken from the instance: a Reference to checkpoints/{id}",
    ),
    node(
        "instances/outstanding/{id}/endpoints",
        OBSERVATION,
        "Paths whose reads have effects, as strings: {store}",
    ),
    node(
        "instances/outstanding/{id}/blocks",
        OBSERVATION,
        "The instance's Blocks, by transcript key as one component",
    ),
    node(
        "instances/outstanding/{id}/blocks/{name}",
        OBSERVATION,
        "One Block: {turn, step, breakpoints, endpoints}",
    ),
    node(
        "instances/outstanding/{id}/blocks/{name}/endpoints",
        OBSERVATION,
        "Paths whose reads have effects, as strings: {observe}",
    ),
    node(
        "instances/outstanding/{id}/blocks/{name}/observe",
        OBSERVATION,
        OBSERVE,
    ),
    node(
        "instances/outstanding/{id}/blocks/{name}/observe/{path}",
        OBSERVATION,
        OBSERVE,
    ),
    Template {
        writable: true,
        accepts: Some("{\"resume\": true} (or null): release the Block's stop hold"),
        ..node(
            "instances/outstanding/{id}/blocks/{name}/turn",
            None,
            "The Block's turns: {status, held, unit, units?, stamp?, turns, wake?, \
             error?, checkpointable, reason?, caches?, step?, hit?, missed?}; status is created, \
             running, idle, stopped, finished or failed (error, {kind, message}, says why); held \
             while the instance holds any hold; units (the unit names in index order) and a \
             stamp map for a Block that declares several units; caches lists the page ranges its \
             manifest declares caches ({first, pages}); \
             hit lists the breakpoints it is stopped at and missed those it passed before they \
             took effect ({id, unit, at, stamp}), until its release; step is \"pending\" or \
             {failed} for a step requested from inside the instance; a run-driven Block reads \
             run_driven: true in place of unit",
        )
    },
    Template {
        writable: true,
        accepts: Some(STEP_ACCEPTS),
        returns: Some("instances/outstanding/{id}/blocks/{name}/turn"),
        ..node(
            "instances/outstanding/{id}/blocks/{name}/step",
            None,
            "Hold the instance, run one ordinary turn of the Block (reason step) once the hold \
             is established, and release; answers when the turn returns",
        )
    },
    Template {
        writable: true,
        accepts: Some(
            "{\"at\": n, \"unit\"?: u}: set a breakpoint at n in unit u (a declared unit, or \
             time; the primary when left out); null deletes every one",
        ),
        returns: Some("instances/outstanding/{id}/blocks/{name}/breakpoints/{bp}"),
        ..node(
            "instances/outstanding/{id}/blocks/{name}/breakpoints",
            None,
            "The Block's breakpoints, id -> Reference: each stops it exactly where its unit's \
             counter reaches at (taking effect at its next boundary; one already reached then \
             is missed), in its stop hold",
        )
    },
    Template {
        writable: true,
        accepts: Some("null: delete the breakpoint"),
        ..node(
            "instances/outstanding/{id}/blocks/{name}/breakpoints/{bp}",
            None,
            "One breakpoint: {unit, at}; immutable (delete it and set another)",
        )
    },
    Template {
        writable: true,
        accepts: Some("a checkpoint value: imports it (every page and blob it names present)"),
        returns: Some("checkpoints/{id}"),
        ..node(
            "checkpoints",
            None,
            "Checkpoint values by id (pending and failed entries included); write a value to \
             import it",
        )
    },
    Template {
        writable: true,
        accepts: Some("null: release the checkpoint (or a failed entry)"),
        ..node(
            "checkpoints/{id}",
            None,
            "A checkpoint value, {\"pending\": true}, or {\"failed\": <error>}; immutable",
        )
    },
    Template {
        writable: true,
        accepts: Some("65536 Bytes, not all zero"),
        returns: Some("pages/{hash}"),
        ..node(
            "pages",
            None,
            "Memory pages by SHA-256 (sha256_<hex>), content-addressed and write-once",
        )
    },
    Template {
        writable: true,
        accepts: Some(
            "its 65536 Bytes (whose hash is its name), or null to delete it unreferenced",
        ),
        returns: Some("pages/{hash}"),
        ..node("pages/{hash}", None, "One memory page: 65536 Bytes")
    },
    Template {
        writable: true,
        accepts: Some("Bytes, up to the host's blob limit"),
        returns: Some("blobs/{hash}"),
        ..node(
            "blobs",
            None,
            "Definitions and artifacts by SHA-256 (sha256_<hex>), content-addressed and \
             write-once",
        )
    },
    Template {
        writable: true,
        accepts: Some("its Bytes (whose hash is its name), or null to delete it unreferenced"),
        returns: Some("blobs/{hash}"),
        ..node("blobs/{hash}", None, "One definition or artifact: Bytes")
    },
    node(
        "meta",
        OBSERVATION,
        "Path descriptors: {readable, writable, blocking, consuming, class?, template, \
         description, accepts?, returns?}",
    ),
];

/// The templates beneath one instance's handle.
const HANDLE: &str = "instances/outstanding/{id}";

/// Every template the store serves, by path: each one beneath a handle is
/// served beneath `instances/self` too, with the same descriptor (a watch
/// on `instances/self/wait` is a watch on a handle's `wait`).
fn templates() -> Vec<(String, &'static Template)> {
    let mut all = Vec::new();
    for template in TEMPLATES {
        all.push((template.path.to_string(), template));
        if let Some(rest) = template.path.strip_prefix(HANDLE) {
            all.push((format!("{INSTANCES}/{SELF}{rest}"), template));
        }
    }
    all
}

impl Template {
    /// The descriptor of this template served at `path`.
    fn descriptor_at(&self, path: &str) -> Value {
        let mut map = BTreeMap::from([
            ("readable".to_string(), Value::Bool(self.readable)),
            ("writable".to_string(), Value::Bool(self.writable)),
            ("blocking".to_string(), Value::Bool(self.blocking)),
            ("consuming".to_string(), Value::Bool(false)),
            ("template".to_string(), Value::from(path)),
            ("description".to_string(), Value::from(self.description)),
        ]);
        if let Some(class) = self.class {
            map.insert("class".to_string(), Value::from(class));
        }
        if let Some(accepts) = self.accepts {
            map.insert("accepts".to_string(), Value::from(accepts));
        }
        if let Some(returns) = self.returns {
            map.insert("returns".to_string(), Value::from(returns));
        }
        Value::Map(map)
    }

    /// The descriptor at the template's own path.
    fn descriptor(&self) -> Value {
        self.descriptor_at(self.path)
    }
}

/// Whether `parts` match the template `path`. A last `{path}` matches one
/// component or more (an observed path).
fn matches(path: &str, parts: &[&str]) -> bool {
    if path.is_empty() {
        return parts.is_empty();
    }
    let mut template: Vec<&str> = path.split('/').collect();
    if template.last() == Some(&"{path}") {
        template.pop();
        return parts.len() > template.len()
            && matches(&template.join("/"), &parts[..template.len()]);
    }
    template.len() == parts.len()
        && template.iter().zip(parts).all(|(t, p)| match *t {
            // An instance's id, or a breakpoint's beneath it.
            "{id}" | "{bp}" => PathComponent::id_of(p).is_some(),
            "{name}" => PathComponent::key_of(p).is_some(),
            "{hash}" => crate::archive::is_item_name(p),
            literal => literal == *p,
        })
}

/// What a step path reads as: its descriptor.
fn step_schema() -> Value {
    TEMPLATES
        .iter()
        .find(|t| t.path.ends_with("/step"))
        .expect("the step template")
        .descriptor()
}

/// `meta`: every template's descriptor, by template (one component each);
/// `meta/<path>`: the descriptor of the template `path` matches, navigable.
fn read_meta(rest: &Path) -> Option<Value> {
    let all = templates();
    if rest.is_empty() {
        return Some(Value::Map(
            all.iter()
                .map(|(path, t)| (path.clone(), t.descriptor_at(path)))
                .collect(),
        ));
    }
    let parts: Vec<&str> = rest.iter().collect();
    // The longest prefix that is a served path names the descriptor; what
    // follows navigates it.
    for k in (1..=parts.len()).rev() {
        if let Some((path, template)) = all.iter().find(|(path, _)| matches(path, &parts[..k])) {
            return navigate(template.descriptor_at(path), &parts[k..]);
        }
    }
    // A key of the `meta` listing itself: the template, one component.
    let key = PathComponent::key_of(parts[0])?;
    let (path, template) = all.iter().find(|(path, _)| *path == key)?;
    navigate(template.descriptor_at(path), &parts[1..])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A turn-driven Block (no imports) whose first turn returns 3
    /// (stopped) and every later one 0 (running).
    const STOPPER: &str = r#"(module
      (memory (export "memory") 1)
      (global $turns (export "turns") (mut i32) (i32.const 0))
      (data (i32.const 1024) "{\22turn\22:{\22unit\22:\22ticks\22}}")
      (func (export "block_alloc") (param i32) (result i32) (i32.const 4096))
      (func (export "manifest") (param $ret i32) (result i32)
        (i32.store (local.get $ret) (i32.const 1024))
        (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 25))
        (i32.const 0))
      (func (export "turn") (param i64) (result i32)
        (global.set $turns (i32.add (global.get $turns) (i32.const 1)))
        (select (i32.const 3) (i32.const 0) (i32.eq (global.get $turns) (i32.const 1)))))"#;

    async fn put(mgmt: &mut ManagementStore, at: &str, value: Value) -> Result<Path, Error> {
        mgmt.write_detached(&Path::parse(at).unwrap(), Record::parsed(value))
            .await
    }

    async fn get(mgmt: &mut ManagementStore, at: &str) -> Option<Value> {
        mgmt.read_detached(&Path::parse(at).unwrap())
            .await
            .unwrap()
            .map(|record| record.as_value().unwrap().clone())
    }

    /// Spawn `STOPPER` as `s` of assembly `one` and wait until it stopped,
    /// its stop hold taken.
    async fn stopped(
        determinism: crate::Determinism,
    ) -> (crate::Runtime, ManagementStore, tempfile::TempDir, String) {
        stopped_as(determinism, "one").await
    }

    /// [`stopped`], as assembly `assembly` (its transcript key is
    /// `<assembly>/s`).
    async fn stopped_as(
        determinism: crate::Determinism,
        assembly: &str,
    ) -> (crate::Runtime, ManagementStore, tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("s.wasm"), wat::parse_str(STOPPER).unwrap()).unwrap();
        let runtime = crate::Runtime::new(
            crate::RuntimeConfig::new(tokio::runtime::Handle::current())
                .with_determinism(determinism),
        );
        let mut mgmt = runtime.management_store(dir.path());
        let def = structfs_serde_store::json_to_value(serde_json::json!({
            "assembly": assembly, "blocks": {"s": "s.wasm"}, "public": "s"
        }))
        .unwrap();
        put(&mut mgmt, "instances", def).await.unwrap();
        let turn = format!(
            "instances/outstanding/0/blocks/{}/turn",
            block_name(&format!("{assembly}/s"))
        );
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            // The status is reported before the stop hold is visible (spec
            // 16): wait for both.
            let turn = get(&mut mgmt, &turn).await;
            let field = |at: Path| turn.as_ref().and_then(|t| t.get(&at).cloned());
            if field(path!("status")) == Some(Value::from("stopped"))
                && field(path!("held")) == Some(Value::Bool(true))
            {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "never stopped");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        (runtime, mgmt, dir, turn)
    }

    /// Spec 16, *The Management Store*: `{"definition", "start": "held"}`
    /// spawns with the management hold taken before any Block starts, so
    /// nothing runs until `paused false`; a breakpoint set meanwhile is in
    /// force from the first turn. `start` is `"running"` or `"held"`, and
    /// an instance that cannot be held is refused (`conflict`), as `paused
    /// true` would be.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_spawn_started_held_runs_nothing_until_released() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("s.wasm"), wat::parse_str(STOPPER).unwrap()).unwrap();
        std::fs::write(
            dir.path().join("r.wasm"),
            wat::parse_str(
                r#"(module (memory (export "memory") 1)
                  (data (i32.const 1024) "{}")
                  (func (export "block_alloc") (param i32) (result i32) (i32.const 4096))
                  (func (export "manifest") (param $ret i32) (result i32)
                    (i32.store (local.get $ret) (i32.const 1024))
                    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 2))
                    (i32.const 0))
                  (func (export "run") (result i32) (i32.const 0)))"#,
            )
            .unwrap(),
        )
        .unwrap();
        let runtime =
            crate::Runtime::new(crate::RuntimeConfig::new(tokio::runtime::Handle::current()));
        let mut mgmt = runtime.management_store(dir.path());
        let spawn = |block: &str, start: serde_json::Value| {
            structfs_serde_store::json_to_value(serde_json::json!({
                "definition": {"assembly": "one", "blocks": {"s": block}, "public": "s"},
                "start": start,
            }))
            .unwrap()
        };
        let handle = put(&mut mgmt, "instances", spawn("s.wasm", "held".into()))
            .await
            .unwrap()
            .to_string();
        let turn = format!("{handle}/blocks/{}/turn", block_name("one/s"));
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(
            get(&mut mgmt, &format!("{handle}/paused")).await,
            Some(Value::Bool(true))
        );
        let now = get(&mut mgmt, &turn).await.unwrap();
        assert_eq!(now.get(&path!("status")), Some(&Value::from("created")));
        assert_eq!(now.get(&path!("turns")), Some(&Value::Unsigned(0)));
        put(&mut mgmt, &format!("{handle}/paused"), Value::Bool(false))
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while get(&mut mgmt, &turn)
            .await
            .and_then(|t| t.get(&path!("status")).cloned())
            != Some(Value::from("stopped"))
        {
            assert!(tokio::time::Instant::now() < deadline, "never ran");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        put(&mut mgmt, &handle, Value::Null).await.unwrap();

        let err = put(&mut mgmt, "instances", spawn("s.wasm", "later".into()))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::InvalidArgument { .. }), "{err}");
        assert!(err.to_string().contains("not \"later\""), "{err}");
        // A misspelt key is refused, never a running spawn.
        let misspelt = structfs_serde_store::json_to_value(serde_json::json!({
            "definition": {"assembly": "one", "blocks": {"s": "s.wasm"}, "public": "s"},
            "strat": "held",
        }))
        .unwrap();
        let err = put(&mut mgmt, "instances", misspelt).await.unwrap_err();
        assert!(
            matches!(&err, Error::InvalidArgument { .. }) && err.to_string().contains("'strat'"),
            "{err}"
        );
        let err = put(&mut mgmt, "instances", spawn("r.wasm", "held".into()))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, Error::Conflict { .. }) && err.to_string().contains("run-driven"),
            "{err}"
        );
        // Running is the default, and may be said.
        let handle = put(&mut mgmt, "instances", spawn("s.wasm", "running".into()))
            .await
            .unwrap();
        put(&mut mgmt, &handle.to_string(), Value::Null)
            .await
            .unwrap();
    }

    /// The blocking facade spawns, steps and checkpoints from a plain
    /// thread, as the detached store does from a task; from inside a Tokio
    /// runtime it refuses (`conflict`) rather than stall the executor.
    #[test]
    fn the_blocking_facade_drives_instances_from_plain_threads() {
        use structfs_core_store::{Reader as _, Writer as _};
        let executor = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("s.wasm"), wat::parse_str(STOPPER).unwrap()).unwrap();
        let runtime = crate::Runtime::new(crate::RuntimeConfig::new(executor.handle().clone()));
        let mut mgmt = runtime.management_store(dir.path()).blocking();
        let at = |text: &str| Path::parse(text).unwrap();
        let def = structfs_serde_store::json_to_value(serde_json::json!({
            "assembly": "one", "blocks": {"s": "s.wasm"}, "public": "s"
        }))
        .unwrap();
        let handle = mgmt.write(&at("instances"), Record::parsed(def)).unwrap();
        assert_eq!(handle, at("instances/outstanding/0"));
        let turn = at(&format!("{handle}/blocks/{}/turn", block_name("one/s")));
        let status = |mgmt: &mut BlockingManagement| {
            mgmt.read(&turn)
                .unwrap()
                .and_then(|t| t.as_value().unwrap().get(&path!("status")).cloned())
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while status(&mut mgmt) != Some(Value::from("stopped")) {
            assert!(std::time::Instant::now() < deadline, "never stopped");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let taken = mgmt
            .write(
                &at(&format!("{handle}/checkpoints")),
                Record::parsed(Value::Map(BTreeMap::new())),
            )
            .unwrap();
        let checkpoint = mgmt.read(&taken).unwrap().expect("the checkpoint");
        assert!(checkpoint
            .as_value()
            .unwrap()
            .get(&path!("blocks"))
            .is_some());

        // From a task, the facade refuses; the detached store serves.
        let inside = mgmt.clone();
        let refused = executor.block_on(async move {
            let mut inside = inside;
            let refused = inside.read(&path!("instances")).unwrap_err();
            let served = inside
                .store()
                .clone()
                .read_detached(&path!("instances"))
                .await;
            (refused, served.unwrap().is_some())
        });
        assert!(matches!(refused.0, Error::Conflict { .. }), "{}", refused.0);
        assert!(refused.1, "the detached store served nothing");

        mgmt.write(&handle, Record::parsed(Value::Null)).unwrap();
        drop((mgmt, runtime));
        executor.shutdown_timeout(std::time::Duration::from_secs(5));
    }

    /// A run-driven Block that parks on `iso/time/after/50`, then writes
    /// `services/out/done`.
    const TIMER: &str = r#"(module
      (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
      (import "structfs" "write" (func $write (param i32 i32 i32 i32 i32) (result i32)))
      (memory (export "memory") 1)
      (data (i32.const 1024) "iso/time/after/50")
      (data (i32.const 1100) "services/out/done")
      (data (i32.const 1200) "1")
      (data (i32.const 1400) "{}")
      (func (export "block_alloc") (param i32) (result i32) (i32.const 4096))
      (func (export "manifest") (param $ret i32) (result i32)
        (i32.store (local.get $ret) (i32.const 1400))
        (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 2))
        (i32.const 0))
      (func (export "run") (result i32)
        (drop (call $read (i32.const 1024) (i32.const 17) (i32.const 1300)))
        (drop (call $write (i32.const 1100) (i32.const 17) (i32.const 1200) (i32.const 1)
          (i32.const 1300)))
        (i32.const 0)))"#;

    /// `TIMER` spawned through `runtime`'s blocking facade, its `out`
    /// import a memory store: the facade and the store.
    fn spawn_timer(
        runtime: &crate::Runtime,
        dir: &std::path::Path,
    ) -> (
        Result<Path, Error>,
        BlockingManagement,
        structfs_core_store::Shared<structfs_core_store::MemoryStore>,
    ) {
        use structfs_core_store::Writer as _;
        std::fs::write(dir.join("t.wasm"), wat::parse_str(TIMER).unwrap()).unwrap();
        let out = structfs_core_store::Shared::new(structfs_core_store::MemoryStore::new());
        let mut mgmt = runtime
            .management_store(dir)
            .with_imports(HashMap::from([(
                "out".to_string(),
                crate::host_store(out.clone()),
            )]))
            .blocking();
        let def = structfs_serde_store::json_to_value(serde_json::json!({
            "assembly": "timer", "blocks": {"t": "t.wasm"}, "public": "t",
            "imports": {"out": "a sink"}, "wiring": ["t:/services/out -> $out"]
        }))
        .unwrap();
        let spawned = mgmt.write(&path!("instances"), Record::parsed(def));
        (spawned, mgmt, out)
    }

    /// Review finding 1: over a current-thread executor a parked Block's
    /// timer never fires while only `Handle::block_on` drives it, so the
    /// facade refuses one (`invalid_argument`) rather than stall silently.
    #[test]
    fn the_blocking_facade_refuses_a_current_thread_executor() {
        use structfs_core_store::Reader as _;
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let runtime = crate::Runtime::new(crate::RuntimeConfig::new(executor.handle().clone()));
        let (spawned, _mgmt, out) = spawn_timer(&runtime, dir.path());
        let refused = spawned.unwrap_err();
        assert!(
            matches!(refused, Error::InvalidArgument { .. }),
            "{refused}"
        );
        assert!(out.clone().read(&path!("done")).unwrap().is_none());
    }

    /// A standalone runtime owns its executor: a Block's timer fires with
    /// no executor in the host's code, and once the runtime is dropped
    /// (its executor shut down) the facade answers `cancelled` (review
    /// findings 1, 2 and 4).
    #[test]
    fn a_standalone_runtime_fires_timers_and_ends_with_its_executor() {
        use structfs_core_store::Reader as _;
        let dir = tempfile::tempdir().unwrap();
        let runtime = crate::Runtime::new(crate::RuntimeConfig::standalone().unwrap());
        let (spawned, mut mgmt, out) = spawn_timer(&runtime, dir.path());
        spawned.unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while out.clone().read(&path!("done")).unwrap().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "the timer never fired"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        drop(runtime);
        let ended = mgmt.read(&path!("instances")).unwrap_err();
        assert!(matches!(ended, Error::Cancelled { .. }), "{ended}");
    }

    /// `Runtime::shutdown_executor` bounds the wait by the host's timeout
    /// even with a host store stuck in a call on the blocking pool (that
    /// call is left to finish on its own thread), and the facade answers
    /// `cancelled` from the flag the shutdown set (review 2, findings 2, 3).
    #[test]
    fn shutdown_executor_is_bounded_by_its_timeout() {
        use structfs_core_store::{Reader, Writer};
        struct Stuck;
        impl Reader for Stuck {
            fn read(&mut self, _: &Path) -> Result<Option<Record>, Error> {
                std::thread::sleep(std::time::Duration::from_secs(3));
                Ok(None)
            }
        }
        impl Writer for Stuck {
            fn write(&mut self, to: &Path, _: Record) -> Result<Path, Error> {
                Ok(to.clone())
            }
        }
        const CALLER: &str = r#"(module
          (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
          (memory (export "memory") 1)
          (data (i32.const 1024) "services/out/x")
          (data (i32.const 1400) "{}")
          (func (export "block_alloc") (param i32) (result i32) (i32.const 4096))
          (func (export "manifest") (param $ret i32) (result i32)
            (i32.store (local.get $ret) (i32.const 1400))
            (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 2))
            (i32.const 0))
          (func (export "run") (result i32)
            (drop (call $read (i32.const 1024) (i32.const 14) (i32.const 1300)))
            (i32.const 0)))"#;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("c.wasm"), wat::parse_str(CALLER).unwrap()).unwrap();
        let runtime =
            crate::Runtime::new(crate::RuntimeConfig::standalone_with_workers(Some(2)).unwrap());
        let mut mgmt = runtime
            .management_store(dir.path())
            .with_imports(HashMap::from([(
                "out".to_string(),
                crate::host_store(Stuck),
            )]))
            .blocking();
        let def = structfs_serde_store::json_to_value(serde_json::json!({
            "assembly": "stuck", "blocks": {"c": "c.wasm"}, "public": "c",
            "imports": {"out": "a stuck store"}, "wiring": ["c:/services/out -> $out"]
        }))
        .unwrap();
        mgmt.write(&path!("instances"), Record::parsed(def))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        let started = std::time::Instant::now();
        runtime.shutdown_executor(std::time::Duration::from_millis(100));
        let took = started.elapsed();
        assert!(took < std::time::Duration::from_secs(2), "{took:?}");
        let ended = mgmt.read(&path!("instances")).unwrap_err();
        assert!(matches!(ended, Error::Cancelled { .. }), "{ended}");
    }

    /// An embedder's executor shut down under the facade: `cancelled`, not
    /// a stringly `store` error (review finding 4).
    #[test]
    fn the_blocking_facade_answers_cancelled_after_the_executor_shut_down() {
        let executor = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let runtime = crate::Runtime::new(crate::RuntimeConfig::new(executor.handle().clone()));
        executor.shutdown_timeout(std::time::Duration::from_secs(5));
        let (spawned, _mgmt, _out) = spawn_timer(&runtime, dir.path());
        let ended = spawned.unwrap_err();
        assert!(matches!(ended, Error::Cancelled { .. }), "{ended}");
    }

    /// Spec 16, *Turns Under Determinism*, 6: a step takes no draw — not to
    /// begin (it is granted without one), and not to end: a held Block
    /// whose step returned `running` parks without a draw. Its next
    /// ordinary turn, once released, is drawn for as usual.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_step_draws_nothing_under_simulation() {
        let (runtime, mut mgmt, _dir, turn) =
            stopped(crate::Determinism::Simulation { seed: 9 }).await;
        let turnstile = runtime.turnstile().expect("a simulation");
        let step = turn.replace("/turn", "/step");
        let budget = || Value::Map(BTreeMap::from([("budget".to_string(), Value::Integer(5))]));
        let before = turnstile.rng();
        put(&mut mgmt, &step, budget()).await.unwrap();
        put(&mut mgmt, &step, budget()).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(turnstile.rng(), before, "a step drew");
        let resume = Value::Map(BTreeMap::from([("resume".to_string(), Value::Bool(true))]));
        put(&mut mgmt, &turn, resume).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_ne!(
            turnstile.rng(),
            before,
            "the released block's turns drew nothing"
        );
        put(&mut mgmt, "instances/outstanding/0", Value::Null)
            .await
            .unwrap();
    }

    /// Spec 16 test 26, `simulation_holds_draw_nothing`: under `Simulation`
    /// a checkpoint — its hold, its capture at the Blocks' gates — takes no
    /// draw, and the checkpoint holds the draw state it left. (The half
    /// with a call-parked caller is not covered here.)
    #[tokio::test(flavor = "multi_thread")]
    async fn simulation_holds_draw_nothing() {
        let (runtime, mut mgmt, _dir, _turn) =
            stopped(crate::Determinism::Simulation { seed: 9 }).await;
        let turnstile = runtime.turnstile().expect("a simulation");
        let before = turnstile.rng();
        let taken = put(
            &mut mgmt,
            "instances/outstanding/0/checkpoints",
            Value::Map(BTreeMap::new()),
        )
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(turnstile.rng(), before, "a checkpoint drew");
        let value = get(&mut mgmt, &taken.to_string()).await.unwrap();
        assert_eq!(
            value.get(&path!("scheduler/rng")),
            Some(&Value::Unsigned(before))
        );
        assert_eq!(
            value.get(&path!("determinism/mode")),
            Some(&Value::from("simulation"))
        );
        put(&mut mgmt, "instances/outstanding/0", Value::Null)
            .await
            .unwrap();
    }

    /// Spec 16 (semantics F4): a restore continues the checkpoint's draw
    /// state only in a scheduler that serves nothing else (a fresh runtime);
    /// in one that serves other instances it leaves their draws alone.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_restore_continues_the_draws_only_in_a_scheduler_of_its_own() {
        use structfs_service::handles::{CancelToken, HandleCx, HandleProtocol, Opened};
        let (runtime, mut mgmt, dir, _turn) =
            stopped(crate::Determinism::Simulation { seed: 9 }).await;
        let taken = put(
            &mut mgmt,
            "instances/outstanding/0/checkpoints",
            Value::Map(BTreeMap::new()),
        )
        .await
        .unwrap();
        let value = get(&mut mgmt, &taken.to_string()).await.unwrap();
        let Some(Value::Unsigned(captured)) = value.get(&path!("scheduler/rng")).cloned() else {
            panic!("no draw state: {value:?}")
        };
        let request = Value::Map(BTreeMap::from([(
            "from".to_string(),
            Reference::new("checkpoints/0").to_value(),
        )]));
        let open = |mgmt: &ManagementStore| {
            let protocol = mgmt.inner.instances.protocol();
            protocol.open(HandleCx::new(9, CancelToken::new()), request.clone())
        };
        // A fresh runtime, with the checkpoint and its items imported.
        let fresh = crate::Runtime::new(
            crate::RuntimeConfig::new(tokio::runtime::Handle::current())
                .with_determinism(crate::Determinism::Simulation { seed: 9 }),
        );
        let other = fresh.management_store(dir.path());
        for (kind, name) in crate::archive::checkpoint_items(&value).unwrap() {
            let bytes = mgmt.inner.archive.get(kind, &name).unwrap();
            other.inner.archive.put(kind, &bytes, None).unwrap();
        }
        other.inner.archive.import(value.clone()).unwrap();
        let initial = fresh.turnstile().unwrap().rng();
        assert_ne!(initial, captured);
        let Opened::Handle(fork) = open(&other).await.unwrap() else {
            panic!("no fork")
        };
        assert_eq!(fresh.turnstile().unwrap().rng(), captured);
        fork.instance().request_shutdown();
        // The original runtime serves the original instance: its draws stay.
        let turnstile = runtime.turnstile().unwrap();
        let before = turnstile.rng();
        let Opened::Handle(fork) = open(&mgmt).await.unwrap() else {
            panic!("no fork")
        };
        assert_eq!(turnstile.rng(), before);
        fork.instance().request_shutdown();
        put(&mut mgmt, "instances/outstanding/0", Value::Null)
            .await
            .unwrap();
    }

    /// Spec 16, *The Management Store*: a spawn's instance starts only once
    /// its handle is published, so a Block's first turn can already name
    /// its own instance (`instances/self`).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_spawned_instance_starts_after_its_handle_is_published() {
        use structfs_service::handles::{CancelToken, HandleCx, HandleProtocol, Opened};
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("s.wasm"), wat::parse_str(STOPPER).unwrap()).unwrap();
        let runtime =
            crate::Runtime::new(crate::RuntimeConfig::new(tokio::runtime::Handle::current()));
        let mgmt = runtime.management_store(dir.path());
        let def = structfs_serde_store::json_to_value(serde_json::json!({
            "assembly": "one", "blocks": {"s": "s.wasm"}, "public": "s"
        }))
        .unwrap();
        let opened = mgmt
            .inner
            .instances
            .protocol()
            .open(HandleCx::new(0, CancelToken::new()), def)
            .await
            .unwrap();
        let Opened::Handle(handle) = opened else {
            panic!("no handle")
        };
        let public = handle.instance().public_cell();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            public.state(),
            crate::BlockState::Created,
            "started before published"
        );
        handle.start();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while public.state() == crate::BlockState::Created {
            assert!(tokio::time::Instant::now() < deadline, "never started");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        handle.instance().request_shutdown();
    }

    /// Spec 16, *Holds*: a Block that will replay is registered replaying
    /// when it is instantiated, before it ever runs, so a `paused true` sent
    /// right after the spawn is refused while it replays.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_block_that_will_replay_is_registered_replaying() {
        use structfs_service::handles::{CancelToken, HandleCx, HandleProtocol, Opened};
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("s.wasm"), wat::parse_str(STOPPER).unwrap()).unwrap();
        let provider: Arc<crate::TranscriptProvider> =
            Arc::new(|_: &str| Ok(crate::host_store(structfs_core_store::MemoryStore::new())));
        let runtime = crate::Runtime::new(
            crate::RuntimeConfig::new(tokio::runtime::Handle::current())
                .with_transcripts(crate::TranscriptMode::Replay(provider)),
        );
        let mgmt = runtime.management_store(dir.path());
        let def = structfs_serde_store::json_to_value(serde_json::json!({
            "assembly": "one", "blocks": {"s": "s.wasm"}, "public": "s"
        }))
        .unwrap();
        let opened = mgmt
            .inner
            .instances
            .protocol()
            .open(HandleCx::new(0, CancelToken::new()), def)
            .await
            .unwrap();
        let Opened::Handle(handle) = opened else {
            panic!("no handle")
        };
        assert!(handle.holds().replaying("one/s"));
        handle.instance().request_shutdown();
    }

    /// Spec 16, *Holds*: the instance's shutdown releases every hold, and
    /// after it nothing is held again: `paused true` and `step` are
    /// `conflict`.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_instance_shutdown_releases_its_holds_for_good() {
        let (_runtime, mut mgmt, _dir, turn) = stopped(crate::Determinism::Live).await;
        put(
            &mut mgmt,
            "instances/outstanding/0/paused",
            Value::Bool(true),
        )
        .await
        .unwrap();
        let handle = crate::spawn::handle_of(&mgmt.inner.instances, &path!("outstanding/0"))
            .expect("the handle");
        handle.instance().request_shutdown();
        assert_eq!(
            get(&mut mgmt, "instances/outstanding/0/paused").await,
            Some(Value::Bool(false))
        );
        let refused = put(
            &mut mgmt,
            "instances/outstanding/0/paused",
            Value::Bool(true),
        )
        .await
        .unwrap_err();
        assert!(matches!(refused, Error::Conflict { .. }), "{refused}");
        let budget = Value::Map(BTreeMap::from([("budget".to_string(), Value::Integer(1))]));
        let refused = put(&mut mgmt, &turn.replace("/turn", "/step"), budget)
            .await
            .unwrap_err();
        assert!(matches!(refused, Error::Conflict { .. }), "{refused}");
        put(&mut mgmt, "instances/outstanding/0", Value::Null)
            .await
            .unwrap();
    }

    /// Review R2-S1: an instance's shutdown requests every Block's shutdown
    /// before it ends the instance's holds, so a held Block that wakes to
    /// the holds' end finds its own shutdown requested, and stops. The seam
    /// widens the window between the two: a Block ending in it would be
    /// terminal before its request, which then never comes.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_held_shutdown_requests_every_block_before_ending_the_holds() {
        let (_runtime, mut mgmt, _dir, _turn) = stopped(crate::Determinism::Live).await;
        let handle = crate::spawn::handle_of(&mgmt.inner.instances, &path!("outstanding/0"))
            .expect("the handle");
        let cell = handle.instance().public_cell();
        let window = std::time::Duration::from_millis(300);
        crate::runtime::BETWEEN_CELLS_AND_HOLDS.with(|seam| seam.set(window));
        handle.instance().request_shutdown();
        crate::runtime::BETWEEN_CELLS_AND_HOLDS.with(|seam| seam.set(Default::default()));
        tokio::time::timeout(std::time::Duration::from_secs(10), cell.wait_terminal())
            .await
            .expect("the block never ended");
        assert_eq!(
            cell.state(),
            crate::BlockState::Stopped,
            "{:?}",
            cell.last_error()
        );
        assert!(
            cell.shutdown_requested(),
            "the block ended before its shutdown was requested"
        );
        put(&mut mgmt, "instances/outstanding/0", Value::Null)
            .await
            .unwrap();
    }

    /// A held Block that passed its gate's held-shutdown check (here, back
    /// from an observation) and then saw its shutdown requested ends at the
    /// gate, wherever in the pass the shutdown lands: before the shutdown
    /// wake (`Wake`), or after it and before the holds decide (`Gate`, by
    /// when the holds may already have ended). The seam widens the window
    /// at that point; each case is an assembly of its own, so no other
    /// test's Block pauses there.
    async fn a_shutdown_inside_a_held_gate_runs_no_turn(
        assembly: &str,
        at: crate::core_wasm::GateSeam,
    ) {
        let (_runtime, mut mgmt, _dir, turn) = stopped_as(crate::Determinism::Live, assembly).await;
        let handle = crate::spawn::handle_of(&mgmt.inner.instances, &path!("outstanding/0"))
            .expect("the handle");
        let cell = handle.instance().public_cell();
        let turns = || cell.usage().counters.get("turns").map_or(0, |c| c.value);
        let before = turns();
        let key = format!("{assembly}/s");
        let pause = std::time::Duration::from_millis(300);
        crate::core_wasm::GATE_SEAM
            .lock()
            .unwrap()
            .push((key.clone(), at, pause));
        // The observation wakes the held Block; once it is answered the
        // Block passes its gate again, into the seam.
        let observe = turn.replace("/turn", "/observe/count");
        let _ = mgmt.read_detached(&Path::parse(&observe).unwrap()).await;
        handle.instance().request_shutdown();
        let ended =
            tokio::time::timeout(std::time::Duration::from_secs(10), cell.wait_terminal()).await;
        crate::core_wasm::GATE_SEAM
            .lock()
            .unwrap()
            .retain(|(seam, _, _)| *seam != key);
        ended.expect("the block never ended");
        assert_eq!(turns(), before, "a held Block ran a turn at its shutdown");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_shutdown_before_the_wake_in_a_held_gate_runs_no_turn() {
        a_shutdown_inside_a_held_gate_runs_no_turn("seamwake", crate::core_wasm::GateSeam::Wake)
            .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_shutdown_before_the_holds_decide_runs_no_turn() {
        a_shutdown_inside_a_held_gate_runs_no_turn("seamgate", crate::core_wasm::GateSeam::Gate)
            .await;
    }

    /// Review R2-S1: a Block that ends at its gate because its held
    /// instance's holds ended stopped, even when its own shutdown was never
    /// requested (here the holds end alone).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_block_ended_at_its_gate_by_a_held_shutdown_stopped() {
        let (_runtime, mut mgmt, _dir, _turn) = stopped(crate::Determinism::Live).await;
        let handle = crate::spawn::handle_of(&mgmt.inner.instances, &path!("outstanding/0"))
            .expect("the handle");
        let cell = handle.instance().public_cell();
        handle.holds().shut_down();
        tokio::time::timeout(std::time::Duration::from_secs(10), cell.wait_terminal())
            .await
            .expect("the block never ended");
        assert!(!cell.shutdown_requested());
        assert_eq!(
            cell.state(),
            crate::BlockState::Stopped,
            "{:?}",
            cell.last_error()
        );
        put(&mut mgmt, "instances/outstanding/0", Value::Null)
            .await
            .unwrap();
    }

    /// Review R3-N1 (spec 16, *One batch per boundary*): an idle boundary
    /// whose wake fell due while it served its batch runs the Block before
    /// it serves a Request posted during that batch. The `turn-counter`
    /// idles with a 300 ms Live deadline; its observation turn spins far
    /// longer, so the deadline is past when the batch ends. The second
    /// Request, posted while the first's turn runs, then sees the count of
    /// a later turn. Served before the due wake (no `Namespace::idle_due`),
    /// or with the wake not seen as due on its first poll (the Live
    /// past-deadline answer in `IsoStore::idle_wait`), it reads the same
    /// count as the first.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_idle_wake_due_after_a_batch_runs_before_the_next_one() {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/turn-counter.wat");
        let wat = std::fs::read_to_string(fixture).unwrap();
        let slow = "(func $observe (result i32)\n    (local $p i32) (local $end i32) (local $path i32) (local $pn i32) (local $tok i32)";
        assert!(wat.contains(slow));
        let wat = wat.replace(
            slow,
            &format!(
                "{slow}\n    (block $spun (loop $spin (br_if $spun (i32.ge_u (local.get $p) \
                 (i32.const 1500000000))) (local.set $p (i32.add (local.get $p) (i32.const 1))) \
                 (br $spin)))\n    (local.set $p (i32.const 0))"
            ),
        );
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("c.wasm"), wat::parse_str(&wat).unwrap()).unwrap();
        // An interactive console: its `iso/console/ready` watch stays
        // quiet, so only the deadline ends the counter's idle waits.
        let stdio = crate::ScriptedStdio::interactive();
        let runtime = crate::Runtime::new(
            crate::RuntimeConfig::new(tokio::runtime::Handle::current()).with_stdio_provider(
                Arc::new(move |_: &str| Some(Arc::new(stdio.clone()) as Arc<dyn crate::Stdio>)),
            ),
        );
        let mut mgmt = runtime.management_store(dir.path());
        let def = structfs_serde_store::json_to_value(serde_json::json!({
            "assembly": "one",
            "blocks": {"c": {"artifact": "c.wasm", "args": ["1000000000", "300"]}},
            "public": "c",
        }))
        .unwrap();
        put(&mut mgmt, "instances", def).await.unwrap();
        let block = format!("instances/outstanding/0/blocks/{}", block_name("one/c"));
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        // A fresh idle: one seen at a stamp after the first idle seen, so
        // its 300 ms wait has only just begun.
        let mut first_idle = None;
        loop {
            let turn = get(&mut mgmt, &format!("{block}/turn")).await.unwrap();
            if turn.get(&path!("status")) == Some(&Value::from("idle")) {
                let stamp = turn.get(&path!("stamp")).cloned();
                match &first_idle {
                    None => first_idle = Some(stamp),
                    Some(seen) if *seen != stamp => break,
                    Some(_) => {}
                }
            }
            assert!(tokio::time::Instant::now() < deadline, "never idle");
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        let observe = |mgmt: &ManagementStore| {
            let (mut mgmt, at) = (mgmt.clone(), format!("{block}/observe/count"));
            tokio::spawn(async move { get(&mut mgmt, &at).await })
        };
        let first = observe(&mgmt);
        // The first Request's batch is being served.
        let handle = crate::spawn::handle_of(&mgmt.inner.instances, &path!("outstanding/0"))
            .expect("the handle");
        let cell = handle.instance().public_cell().0;
        while !cell.observing() {
            assert!(tokio::time::Instant::now() < deadline, "never observed");
            tokio::task::yield_now().await;
        }
        let second = observe(&mgmt);
        let count = |answer: Option<Value>| match answer {
            Some(Value::Integer(n)) => n,
            other => panic!("not a count: {other:?}"),
        };
        let first = count(first.await.unwrap());
        let second = count(second.await.unwrap());
        assert!(
            second > first,
            "served before the due wake: {first} then {second}"
        );
        put(&mut mgmt, "instances/outstanding/0", Value::Null)
            .await
            .unwrap();
    }

    #[test]
    fn every_template_describes_itself_and_matches_its_paths() {
        let meta = read_meta(&path!("")).unwrap();
        let Value::Map(map) = &meta else {
            panic!("meta is a map")
        };
        assert_eq!(map.len(), templates().len());
        // Beneath `instances/self`, every handle path is described as it is
        // beneath a handle (`wait` is watchable there too).
        for (handle, own) in [
            ("instances/outstanding/3", "instances/self"),
            ("instances/outstanding/3/wait", "instances/self/wait"),
            ("instances/outstanding/3/paused", "instances/self/paused"),
            (
                "instances/outstanding/3/blocks/c/turn",
                "instances/self/blocks/c/turn",
            ),
        ] {
            let mut by_handle = read_meta(&Path::parse(handle).unwrap()).unwrap();
            let mut by_self = read_meta(&Path::parse(own).unwrap()).unwrap();
            for descriptor in [&mut by_handle, &mut by_self] {
                if let Value::Map(map) = descriptor {
                    map.remove("template");
                }
            }
            assert_eq!(by_handle, by_self, "{own}");
        }
        assert_eq!(
            read_meta(&path!("instances/self/wait/blocking")),
            Some(Value::Bool(true))
        );
        let step = read_meta(&path!("instances/outstanding/3/blocks/c/step")).unwrap();
        assert_eq!(step, step_schema());
        assert_eq!(
            read_meta(&path!("instances/outstanding/3/paused/writable")),
            Some(Value::Bool(true))
        );
        // Not canonical: no handle.
        assert_eq!(
            read_meta(&path!("instances/outstanding/03/paused/writable")),
            None
        );
        // Each listed key reads back.
        for (key, descriptor) in map {
            let at = Path::from_components(vec![PathComponent::encode(key).to_string()]);
            assert_eq!(read_meta(&at).as_ref(), Some(descriptor), "{key}");
        }
    }

    #[test]
    fn payloads_are_shape_checked() {
        let budget =
            |n: Value| step_budget(&Value::Map(BTreeMap::from([("budget".to_string(), n)])));
        assert_eq!(budget(Value::Integer(5)).unwrap(), (5, None));
        for bad in [Value::Integer(0), Value::Integer(-1), Value::from("5")] {
            assert!(matches!(budget(bad), Err(Error::InvalidArgument { .. })));
        }
        assert!(step_budget(&Value::Null).is_err());
        // A step in another unit names it; any other key, or a unit that
        // is not a string, is malformed.
        let with = |unit: Value, extra: Option<(&str, Value)>| {
            let mut map = BTreeMap::from([
                ("budget".to_string(), Value::Integer(7)),
                ("unit".to_string(), unit),
            ]);
            if let Some((key, value)) = extra {
                map.insert(key.to_string(), value);
            }
            step_budget(&Value::Map(map))
        };
        assert_eq!(
            with(Value::from("beats"), None).unwrap(),
            (7, Some("beats".to_string()))
        );
        assert!(with(Value::Integer(1), None).is_err());
        assert!(with(Value::from("beats"), Some(("x", Value::Null))).is_err());
        assert!(resume_request(&Value::Null).is_ok());
        let resume =
            |v: Value| resume_request(&Value::Map(BTreeMap::from([("resume".to_string(), v)])));
        assert!(resume(Value::Bool(true)).is_ok());
        assert!(matches!(
            resume(Value::Bool(false)),
            Err(Error::InvalidArgument { .. })
        ));
    }

    #[test]
    fn references_are_rebased_onto_the_instances_mount() {
        let mut value = Value::Map(BTreeMap::from([(
            "items".to_string(),
            Value::Array(vec![Reference::new("outstanding/0").to_value()]),
        )]));
        rebase(&mut value);
        assert_eq!(
            value.get(&path!("items/0/path")),
            Some(&Value::from("instances/outstanding/0"))
        );
        assert!(working(&path!("outstanding/0/store/x")));
        assert!(!working(&path!("outstanding/0/blocks")));
    }
}
