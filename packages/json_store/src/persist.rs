//! Persistence with explicit acknowledgement and recovery boundaries.
//!
//! A [`Backing`] abstracts where a store's root `Value` lives at rest
//! (a file, a database row, browser storage, a remote blob), and
//! [`BackedStore`] pairs a [`MemoryStore`] with a backing: state is
//! loaded once at open and saved after every successful write. The public
//! documentation lives on those types; [`JsonFileBacking`] documents the
//! on-disk format.

use std::path::PathBuf;

use structfs_core_store::{
    Bytes, Codec, Error, Format, MemoryStore, Path, Reader, Record, Value, Writer,
};
use structfs_serde_store::{CodecProfile, Limits, ValueCodec};

/// Where a store's root `Value` is persisted.
pub trait Backing: Send + Sync {
    /// Load the persisted root, or `None` if nothing has been saved yet.
    fn load(&mut self) -> Result<Option<Value>, Error>;

    /// Save the root at this backing's documented acknowledgement level.
    /// An error may occur after replacement: it never implies disk rollback.
    fn save(&mut self, root: &Value) -> Result<(), Error>;

    /// Whether the most recent failed [`Backing::save`] may have changed the
    /// persisted state. [`BackedStore`] fences further writes until
    /// `recover` only when this is `true`.
    ///
    /// The default is the conservative `true`. A backing that can tell a
    /// failure *before* it touched storage (an encoding error, say) from one
    /// after should return `false` for the former, so such a failure leaves
    /// the store writable.
    fn last_failure_ambiguous(&self) -> bool {
        true
    }
}

/// Acknowledgement level for file backings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Durability {
    /// Writes reached the operating system; no power-loss guarantee.
    #[default]
    Buffered,
    /// Synchronize file contents and the parent directory before acknowledging
    /// (an append log syncs its parent directory once per backing instance
    /// and after the append that creates the file, the only times the
    /// file's entry changes). Missing parent directories are created and each new directory entry is
    /// synchronized too. Because directories found already existing may have
    /// been created by a process that crashed before syncing them, the first
    /// write through each backing instance also synchronizes the file's
    /// pre-existing ancestor chain (up to the filesystem root, relative paths
    /// made absolute) once, best effort: an ancestor this process may not
    /// open or sync (a traversable but unreadable directory, a read-only or
    /// sync-less filesystem) is skipped. Directories the backing creates are
    /// synchronized strictly, and a failed sync of one is retried in full by
    /// the next write.
    Synced,
}

/// A point inside a durable write, named so tests can inject a fault at
/// exactly one of them. Crate-private: the production path passes a
/// closure that ignores the stage and returns `Ok`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WriteStage {
    /// Before the payload bytes are written.
    Write,
    /// Before the file is synchronized.
    Sync,
    /// Before the temp file is renamed over the target.
    Rename,
    /// Before the parent directory is synchronized.
    DirectorySync,
    /// Before a newly created ancestor directory's entry is synchronized.
    ParentSync,
}

pub(crate) fn parent(path: &std::path::Path) -> &std::path::Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."))
}
pub(crate) fn sync_parent(path: &std::path::Path) -> std::io::Result<()> {
    std::fs::File::open(parent(path))?.sync_all()
}

/// Create the missing directories above `path`, in either durability mode.
///
/// Under [`Durability::Synced`] each directory on the way to the file is
/// synchronized into its own parent, so the route to the file survives a
/// crash with it. Two kinds of directory are synchronized:
///
/// - **Strictly**, every directory this backing created: `unsynced` is the
///   outermost one not yet known to be durable. It is set before any sync is
///   attempted and cleared only once every sync from it down to the file's
///   parent has succeeded, so a failed sync fails the write and is retried in
///   full by the next one even though the directories now exist.
/// - **Best effort**, once per backing instance (until `verified` is set),
///   the pre-existing ancestors up to the filesystem root: an earlier process
///   may have created them and died before syncing them. An ancestor this
///   process may not open or sync (no read permission on a traversable
///   directory, a read-only or sync-less filesystem) is skipped; other errors
///   fail the write and the chain is tried again next time.
///
/// The parent is made absolute first (lexically, without resolving
/// symlinks), so a relative path gets the same chain as an absolute one.
pub(crate) fn create_parents(
    path: &std::path::Path,
    durability: Durability,
    unsynced: &mut Option<PathBuf>,
    verified: &mut bool,
    before: &mut dyn FnMut(WriteStage) -> std::io::Result<()>,
) -> std::io::Result<()> {
    if durability != Durability::Synced {
        return std::fs::create_dir_all(parent(path));
    }
    let dir = std::path::absolute(parent(path))?;
    let mut outermost_missing = None;
    let mut cursor = dir.as_path();
    while !cursor.exists() {
        outermost_missing = Some(cursor.to_path_buf());
        match cursor.parent() {
            Some(up) => cursor = up,
            None => break,
        }
    }
    if let Some(created) = outermost_missing {
        // Keep whichever of the old and new pending roots is outermost.
        let keep_old = unsynced
            .as_ref()
            .is_some_and(|old| created.starts_with(old));
        if !keep_old {
            *unsynced = Some(created);
        }
    }
    std::fs::create_dir_all(&dir)?;
    // Outermost first: a directory's entry is durable once its parent is.
    // The root has no parent to sync into.
    let mut chain: Vec<&std::path::Path> =
        dir.ancestors().filter(|a| a.parent().is_some()).collect();
    chain.reverse();
    for ancestor in chain {
        let created = unsynced
            .as_ref()
            .is_some_and(|outermost| ancestor.starts_with(outermost));
        if !created && *verified {
            continue;
        }
        before(WriteStage::ParentSync)?;
        match sync_parent(ancestor) {
            Ok(()) => {}
            Err(error) if !created && best_effort_skip(&error) => {}
            Err(error) => return Err(error),
        }
    }
    *unsynced = None;
    *verified = true;
    Ok(())
}

/// Errors that mean this process cannot sync a pre-existing ancestor at all,
/// rather than that the sync failed: retrying would never succeed.
fn best_effort_skip(error: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    matches!(
        error.kind(),
        ErrorKind::PermissionDenied
            | ErrorKind::ReadOnlyFilesystem
            | ErrorKind::Unsupported
            | ErrorKind::InvalidInput
    )
}

/// Serialize one document in the on-disk form (StructFS Value JSON v1).
pub(crate) fn encode_document(value: &Value, limits: &Limits) -> Result<Vec<u8>, Error> {
    ValueCodec::new(CodecProfile::ValueJson)
        .with_limits(limits.clone())
        .encode(value, &Format::VALUE_JSON)
        .map(|bytes| bytes.to_vec())
}

/// The tag that opens a StructFS Value JSON envelope.
const ENVELOPE_TAG: &str = "structfs-value";

/// `bytes` without a leading UTF-8 byte-order mark. Both document forms
/// ignore one, so an editor that adds a BOM changes nothing.
fn without_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes)
}

/// Whether `bytes` (BOM already removed) is a tagged document: a JSON array
/// whose first element is a string that *decodes* to `"structfs-value"`
/// (any escaped spelling counts), with JSON whitespace allowed around both.
/// Decided before decoding, so a document is decoded in exactly one form.
pub(crate) fn is_tagged_document(bytes: &[u8]) -> bool {
    let skip_ws = |b: &[u8]| -> usize {
        b.iter()
            .position(|c| !matches!(c, b' ' | b'\t' | b'\n' | b'\r'))
            .unwrap_or(b.len())
    };
    let rest = &bytes[skip_ws(bytes)..];
    let Some(rest) = rest.strip_prefix(b"[") else {
        return false;
    };
    let first = &rest[skip_ws(rest)..];
    if !first.starts_with(b"\"") {
        return false;
    }
    // Reads exactly one string token; whatever follows is the decoder's.
    let mut tokens = serde_json::Deserializer::from_slice(first);
    <String as serde::Deserialize>::deserialize(&mut tokens).is_ok_and(|tag| tag == ENVELOPE_TAG)
}

/// Prefix a codec error's message with `context`, keeping its kind,
/// operation and format so callers can still match on them.
pub(crate) fn with_context(error: Error, context: impl std::fmt::Display) -> Error {
    match error {
        Error::Codec {
            kind,
            operation,
            format,
            message,
        } => Error::Codec {
            kind,
            operation,
            format,
            message: format!("{context}: {message}"),
        },
        other => other,
    }
}

/// Parse one on-disk document: the tagged form when
/// [`is_tagged_document`] says so, otherwise the plain JSON written before
/// 0.5. Each form's own error is returned; there is no fallback between them.
/// A leading UTF-8 BOM is ignored in both forms.
pub(crate) fn decode_document(bytes: &[u8], limits: &Limits) -> Result<Value, Error> {
    use structfs_core_store::CodecErrorKind;
    let bytes = without_bom(bytes);
    let tagged = is_tagged_document(bytes);
    let (profile, format) = if tagged {
        (CodecProfile::ValueJson, Format::VALUE_JSON)
    } else {
        (CodecProfile::Json, Format::JSON)
    };
    let decoded = ValueCodec::new(profile)
        .with_limits(limits.clone())
        .decode(&Bytes::copy_from_slice(bytes), &format);
    match decoded {
        // A well-formed JSON array that is not a valid envelope may be a
        // pre-0.5 plain document that merely starts with the tag string; say
        // so, since the codec error alone does not explain why plain JSON was
        // not tried. Not for syntax errors (a truncated tagged file is the
        // likelier cause) nor for version and limit errors, which explain
        // themselves.
        Err(error @ Error::Codec { kind, .. })
            if tagged
                && !matches!(
                    kind,
                    CodecErrorKind::UnsupportedVersion
                        | CodecErrorKind::ResourceLimit
                        | CodecErrorKind::Syntax
                ) =>
        {
            Err(with_context(
                error,
                "the document starts with the \"structfs-value\" envelope tag but is not \
                 valid StructFS Value JSON v1 (a pre-0.5 plain JSON array starting with \
                 that string cannot be loaded; rewrite it in the tagged form)",
            ))
        }
        other => other,
    }
}

/// Whole-file persistence of a `Value` in StructFS Value JSON v1.
///
/// `save` writes atomically: the new contents go to a sibling temp file
/// which is renamed over the target. Buffered mode promises atomic replacement
/// during normal operation, not power-loss durability. Synced mode synchronizes
/// the temp file before replacement and the parent directory afterwards (including
/// new files). The replacement keeps an existing file's permissions (a new
/// file is created owner-only, `0600` on Unix; ownership is the saving
/// process's), and when the path is a symlink to an existing file the
/// link's target is replaced, in its own directory, so the link survives. A
/// failure after replacement is ambiguous: reopen to reconcile.
/// Separate writers require external serialization; this is not a transaction
/// coordinator. Filesystems must support atomic rename and the requested syncs.
///
/// # On-disk format
///
/// The file holds **StructFS Value JSON v1** — the `["structfs-value",1,…]`
/// envelope produced by [`structfs_serde_store::ValueJsonCodec`]. Plain
/// `serde_json` was used before 0.5 and is lossy: it turns `Value::Bytes`
/// into an array of numbers, and NaN/±inf into `null`. The tagged form
/// round-trips both.
///
/// Files written by 0.4 and earlier are still readable. `load` decides the
/// form from the document itself, then decodes it in that form only:
///
/// - A document that is a JSON array whose first element is a string
///   decoding to `structfs-value` (any escaped spelling, whitespace allowed
///   around both) is the tagged form.
///   It is decoded as tagged JSON and nothing else, so a damaged envelope, an
///   unsupported version (a file from a newer release: `UnsupportedVersion`)
///   or a document past the limits (`ResourceLimit`) is reported as that
///   error. It never falls back to plain JSON, which would load the envelope
///   itself as data and then save that over the file.
/// - Anything else is legacy plain JSON, decoded as plain JSON only, with its
///   own error on failure.
///
/// Once a legacy file is saved again it is in the new form, and older
/// versions of this crate can no longer read it — the format change is
/// one-way. A legacy plain-JSON document that is itself an array starting
/// with the string `"structfs-value"` is read as an envelope; unless it is a
/// valid one, it fails to load rather than loading as an array, and the
/// error says so (rewrite such a file in the tagged form). Load errors name
/// the file. A leading UTF-8 byte-order mark is ignored in both forms.
///
/// Both loads **and saves** are bounded by the backing's [`Limits`] —
/// [`Limits::default()`] (16 MiB, depth 64, 262144 nodes, 65536 entries per
/// collection) unless replaced with [`with_limits`](Self::with_limits). A
/// file past the bounds fails to load, and a tree that has outgrown them
/// fails to save; raise the limits for stores expected to be larger. A save
/// rejected by the bounds fails before the file is touched, so the store
/// stays writable and unchanged.
///
/// Depth has one bound the limits cannot raise: the tagged form carries at
/// most 84 levels of nesting (it spends up to three JSON levels per value
/// level, and the decoder's recursion ceiling is fixed). A legacy plain-JSON
/// file nested deeper than that still loads, with raised limits, but cannot
/// be saved again in the tagged form; the save fails cleanly.
pub struct JsonFileBacking {
    path: PathBuf,
    durability: Durability,
    limits: Limits,
    /// Set once a save reaches the rename that replaces the target file; a
    /// failure before that point left the persisted state untouched.
    replacing: bool,
    /// The outermost directory this backing created whose entry is not yet
    /// known to be durable (Synced only); see `create_parents`.
    unsynced_parent: Option<PathBuf>,
    /// Whether this instance has synchronized the file's whole ancestor
    /// chain once (Synced only); see `create_parents`.
    parents_verified: bool,
}

impl JsonFileBacking {
    /// Persist to the given file path. The file need not exist yet; missing
    /// parent directories are created on first save, in either durability
    /// mode.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            durability: Durability::Buffered,
            limits: Limits::default(),
            replacing: false,
            unsynced_parent: None,
            parents_verified: false,
        }
    }

    /// Set the acknowledgement level. Defaults to [`Durability::Buffered`].
    pub fn with_durability(mut self, durability: Durability) -> Self {
        self.durability = durability;
        self
    }

    /// Set the bounds applied to every load and save. Defaults to
    /// [`Limits::default()`]; see [the on-disk format](Self#on-disk-format).
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    fn save_with(
        &mut self,
        root: &Value,
        mut before: impl FnMut(WriteStage) -> std::io::Result<()>,
    ) -> Result<(), Error> {
        use std::io::Write;
        self.replacing = false;
        // Encode first: a value the limits reject fails before anything on
        // disk (even the parent directory) is created.
        let bytes = encode_document(root, &self.limits)?;
        create_parents(
            &self.path,
            self.durability,
            &mut self.unsynced_parent,
            &mut self.parents_verified,
            &mut before,
        )?;
        // Replace what the path names, not the name itself: through a
        // symlink, the link's target is rewritten and the link survives.
        let target = self.replace_target();
        let mut tmp = tempfile::NamedTempFile::new_in(parent(&target))?;
        // The replacement keeps the replaced file's permissions (tempfile
        // creates it owner-only).
        if let Ok(existing) = std::fs::metadata(&target) {
            tmp.as_file().set_permissions(existing.permissions())?;
        }
        before(WriteStage::Write)?;
        tmp.write_all(&bytes)?;
        if self.durability == Durability::Synced {
            before(WriteStage::Sync)?;
            tmp.as_file().sync_all()?;
        }
        before(WriteStage::Rename)?;
        self.replacing = true;
        tmp.persist(&target).map_err(|e| Error::Io(e.error))?;
        if self.durability == Durability::Synced {
            before(WriteStage::DirectorySync)?;
            sync_parent(&target)?;
        }
        Ok(())
    }

    /// The file a save replaces: the configured path, or, when it is a
    /// symlink whose target exists, that target (fully resolved). A
    /// dangling link is replaced itself.
    fn replace_target(&self) -> PathBuf {
        let is_link = std::fs::symlink_metadata(&self.path)
            .is_ok_and(|metadata| metadata.file_type().is_symlink());
        if is_link {
            if let Ok(resolved) = std::fs::canonicalize(&self.path) {
                return resolved;
            }
        }
        self.path.clone()
    }
}

impl Backing for JsonFileBacking {
    fn load(&mut self) -> Result<Option<Value>, Error> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::Io(e)),
        };
        decode_document(&bytes, &self.limits)
            .map(Some)
            .map_err(|error| with_context(error, format!("in {}", self.path.display())))
    }

    fn save(&mut self, root: &Value) -> Result<(), Error> {
        self.save_with(root, |_| Ok(()))
    }

    /// Failures before the rename (encoding, temp-file creation, writing or
    /// syncing the temp file) leave the target file as it was.
    fn last_failure_ambiguous(&self) -> bool {
        self.replacing
    }
}

/// Open a snapshot as a store. A persisted `Null` root is an empty store:
/// under the store conventions writing `Null` at the root *is* deleting
/// everything, so that is what an empty store saves as.
fn store_from(root: Option<Value>) -> MemoryStore {
    match root {
        Some(root) if !root.is_null() => MemoryStore::with_root(root),
        _ => MemoryStore::new(),
    }
}

/// A [`MemoryStore`] persisted through a [`Backing`].
///
/// Reads see the last acknowledged value. Writes stage a candidate, save it,
/// then publish it in memory. A save error that may already have changed disk
/// ([`Backing::last_failure_ambiguous`]) fences subsequent writes until
/// `recover` reloads the backing. Failures before disk is touched (limits,
/// encoding, temp-file creation) leave the store writable and unchanged.
/// Recovery explicitly adopts the backing's readable state, which can include an
/// unacknowledged write. Do not blindly retry a non-idempotent operation.
///
/// Store conventions (reading a prefix returns its children, `Null` deletes a
/// subtree, a map write replaces one) are exactly `MemoryStore`'s — this type
/// adds durability, not semantics.
///
/// # Example
///
/// ```rust,no_run
/// use structfs_json_store::{BackedStore, JsonFileBacking};
/// use structfs_core_store::{path, Reader, Writer, Record, Value};
///
/// let mut store = BackedStore::open(JsonFileBacking::new("config.json")).unwrap();
/// store.write(&path!("debug"), Record::parsed(Value::Bool(true))).unwrap();
/// // config.json now holds the Value JSON v1 encoding of {"debug": true}
/// ```
pub struct BackedStore<B: Backing> {
    inner: MemoryStore,
    backing: B,
    needs_recovery: bool,
}

impl<B: Backing> BackedStore<B> {
    /// Open a store, loading existing state from the backing.
    pub fn open(mut backing: B) -> Result<Self, Error> {
        let inner = store_from(backing.load()?);
        Ok(Self {
            inner,
            backing,
            needs_recovery: false,
        })
    }

    /// Reconcile an ambiguous save by loading the backing. A failed recovery
    /// retains the old readable value and keeps writes fenced.
    pub fn recover(&mut self) -> Result<(), Error> {
        self.needs_recovery = true;
        self.inner = store_from(self.backing.load()?);
        self.needs_recovery = false;
        Ok(())
    }

    /// Whether a save failed ambiguously and writes are fenced until
    /// [`BackedStore::recover`] succeeds.
    pub fn needs_recovery(&self) -> bool {
        self.needs_recovery
    }

    /// Borrow the in-memory root. `None` is an empty store, matching
    /// [`MemoryStore::root`].
    pub fn root(&self) -> Option<&Value> {
        self.inner.root()
    }
}

impl<B: Backing> Reader for BackedStore<B> {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        self.inner.read(from)
    }

    fn read_children(&mut self, from: &Path) -> Result<Option<Vec<String>>, Error> {
        self.inner.read_children(from)
    }

    fn read_children_page(
        &mut self,
        from: &Path,
        offset: usize,
        limit: usize,
    ) -> Result<Option<structfs_core_store::ChildPage>, Error> {
        self.inner.read_children_page(from, offset, limit)
    }
}

impl<B: Backing> Writer for BackedStore<B> {
    fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
        if self.needs_recovery {
            return Err(Error::conflict(
                "save failed; recover backing before writing",
            ));
        }
        let mut candidate = match self.inner.root() {
            Some(root) => MemoryStore::with_root(root.clone()),
            None => MemoryStore::new(),
        };
        let result = candidate.write(to, data)?;
        // Fenced for the duration of the save (so a panic inside it leaves the
        // store fenced), then unfenced again if the backing reports that the
        // failure happened before storage was touched.
        self.needs_recovery = true;
        if let Err(error) = self.backing.save(candidate.root().unwrap_or(&Value::Null)) {
            self.needs_recovery = self.backing.last_failure_ambiguous();
            return Err(error);
        }
        self.inner = candidate;
        self.needs_recovery = false;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use structfs_core_store::path;

    #[test]
    fn persists_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("store.json");

        {
            let mut store = BackedStore::open(JsonFileBacking::new(&file)).unwrap();
            store
                .write(&path!("users/alice"), Record::parsed(Value::from("Alice")))
                .unwrap();
        }

        let mut reopened = BackedStore::open(JsonFileBacking::new(&file)).unwrap();
        let record = reopened.read(&path!("users/alice")).unwrap().unwrap();
        assert_eq!(record.as_value(), Some(&Value::from("Alice")));
    }

    #[test]
    fn missing_file_opens_empty() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("nonexistent.json");

        let mut store = BackedStore::open(JsonFileBacking::new(&file)).unwrap();
        assert!(store.read(&path!("anything")).unwrap().is_none());
        assert_eq!(store.root(), None);
    }

    #[test]
    fn creates_parent_directories() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("nested/deeper/store.json");

        let mut store = BackedStore::open(JsonFileBacking::new(&file)).unwrap();
        store
            .write(&path!("key"), Record::parsed(Value::from(1i64)))
            .unwrap();
        assert!(file.exists());
    }

    #[test]
    fn a_persisted_cascade_restarts_with_its_overrides_and_deletes() {
        use structfs_core_store::Cascade;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("state/overrides.json");
        let saved = || {
            BackedStore::open(JsonFileBacking::new(&file).with_durability(Durability::Synced))
                .unwrap()
        };
        let defaults = || {
            let mut store = MemoryStore::new();
            for (at, value) in [("theme", "dark"), ("font", "mono"), ("lang", "en")] {
                store
                    .write(
                        &Path::parse(at).unwrap(),
                        Record::parsed(Value::from(value)),
                    )
                    .unwrap();
            }
            store
        };
        let read = |cascade: &mut Cascade<MemoryStore>, at: &str| {
            cascade
                .read(&Path::parse(at).unwrap())
                .unwrap()
                .map(|record| record.as_value().unwrap().clone())
        };
        let at = path!("layers/config");
        let layer = {
            let mut config = Cascade::persisted(defaults(), saved(), at.clone()).unwrap();
            for (to, value) in [
                ("theme", Value::from("light")),
                ("font", Value::Null),
                // A delete beneath a path the defaults lack yet.
                ("plugins/foo", Value::Null),
                ("blob", Value::Bytes(vec![0, 255])),
            ] {
                config
                    .write(&Path::parse(to).unwrap(), Record::parsed(value))
                    .unwrap();
            }
            config.layer().clone()
        };
        // The file holds the layer's value, beside anything else.
        let mut reopened = saved();
        reopened
            .write(&path!("other"), Record::parsed(Value::from(1i64)))
            .unwrap();
        assert_eq!(
            reopened.read(&at).unwrap().unwrap().as_value(),
            Some(&layer.to_value())
        );

        let mut lower = defaults();
        lower
            .write(&path!("plugins/foo"), Record::parsed(Value::from("on")))
            .unwrap();
        let mut config = Cascade::persisted(lower, reopened, at.clone()).unwrap();
        assert_eq!(config.layer(), &layer);
        assert_eq!(read(&mut config, "theme"), Some(Value::from("light")));
        assert_eq!(read(&mut config, "font"), None);
        assert_eq!(read(&mut config, "lang"), Some(Value::from("en")));
        assert_eq!(read(&mut config, "plugins"), Some(Value::map()));
        assert_eq!(read(&mut config, "blob"), Some(Value::Bytes(vec![0, 255])));
        // Reverting is persisted too; an emptied layer deletes its value.
        assert!(config.revert(&path!("")).unwrap());
        drop(config);
        let mut reopened = saved();
        assert!(reopened.read(&at).unwrap().is_none());
        assert!(reopened.read(&path!("other")).unwrap().is_some());
    }

    /// A backing whose save reaches "disk" and then, while `fail`, errors
    /// (an fsync failing after the rename).
    #[derive(Clone, Default)]
    struct SavesThenFails {
        disk: std::sync::Arc<std::sync::Mutex<Option<Value>>>,
        fail: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl Backing for SavesThenFails {
        fn load(&mut self) -> Result<Option<Value>, Error> {
            Ok(self.disk.lock().unwrap().clone())
        }
        fn save(&mut self, root: &Value) -> Result<(), Error> {
            *self.disk.lock().unwrap() = Some(root.clone());
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(Error::Io(std::io::Error::other("fsync failed")));
            }
            Ok(())
        }
    }

    #[test]
    fn a_persisted_cascade_reconciles_after_an_ambiguous_save() {
        use structfs_core_store::Cascade;
        let backing = SavesThenFails::default();
        let defaults = || {
            let mut store = MemoryStore::new();
            store
                .write(&path!("font"), Record::parsed(Value::from("mono")))
                .unwrap();
            store
        };
        let font = |cascade: &mut Cascade<MemoryStore>| {
            cascade
                .read(&path!("font"))
                .unwrap()
                .map(|record| record.as_value().unwrap().clone())
        };
        let at = path!("layers/config");
        let open = || BackedStore::open(backing.clone()).unwrap();
        let mut config = Cascade::persisted(defaults(), open(), at.clone()).unwrap();
        backing
            .fail
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(config
            .write(&path!("font"), Record::parsed(Value::Null))
            .is_err());
        // The cascade reads as before, but the delete reached the disk and
        // the fenced store refuses further writes.
        assert_eq!(font(&mut config), Some(Value::from("mono")));
        backing
            .fail
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let fenced = config.write(&path!("lang"), Record::parsed(Value::from("fr")));
        assert!(matches!(fenced, Err(Error::Conflict { .. })), "{fenced:?}");
        // Reading the store alone cannot tell: it serves the acknowledged
        // layer until recovered.
        config.reload().unwrap();
        assert_eq!(font(&mut config), Some(Value::from("mono")));

        // Reconcile: recover the store, then adopt what it holds.
        assert!(config.store_mut::<MemoryStore>().is_none());
        let store = config.store_mut::<BackedStore<SavesThenFails>>().unwrap();
        assert!(store.needs_recovery());
        store.recover().unwrap();
        config.reload().unwrap();
        assert_eq!(font(&mut config), None);
        config
            .write(&path!("lang"), Record::parsed(Value::from("fr")))
            .unwrap();
        let layer = config.layer().clone();
        drop(config);
        // A restart agrees with the cascade.
        let mut restarted = Cascade::persisted(defaults(), open(), at).unwrap();
        assert_eq!(restarted.layer(), &layer);
        assert_eq!(font(&mut restarted), None);
    }

    #[test]
    fn null_delete_is_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("store.json");

        {
            let mut store = BackedStore::open(JsonFileBacking::new(&file)).unwrap();
            store
                .write(&path!("temp"), Record::parsed(Value::from("x")))
                .unwrap();
            store
                .write(&path!("temp"), Record::parsed(Value::Null))
                .unwrap();
        }

        let mut reopened = BackedStore::open(JsonFileBacking::new(&file)).unwrap();
        assert!(reopened.read(&path!("temp")).unwrap().is_none());
    }

    #[test]
    fn corrupt_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("store.json");
        std::fs::write(&file, b"not json {{{").unwrap();

        assert!(BackedStore::open(JsonFileBacking::new(&file)).is_err());
    }

    #[test]
    fn children_are_enumerated_through_the_backing() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = BackedStore::open(JsonFileBacking::new(dir.path().join("s"))).unwrap();
        store
            .write(&path!("a/one"), Record::parsed(Value::from(1i64)))
            .unwrap();
        store
            .write(&path!("a/two"), Record::parsed(Value::from(2i64)))
            .unwrap();

        assert_eq!(
            store.read_children(&path!("a")).unwrap().unwrap(),
            vec!["one".to_string(), "two".to_string()]
        );
        let page = store
            .read_children_page(&path!("a"), 0, 1)
            .unwrap()
            .unwrap();
        assert_eq!(page.names, vec!["one".to_string()]);
        assert_eq!(page.next, Some(1));
    }

    /// The reason the format changed: plain JSON cannot carry these.
    #[test]
    fn bytes_and_non_finite_floats_survive_a_save_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("lossless.json");

        {
            let mut store = BackedStore::open(JsonFileBacking::new(&file)).unwrap();
            store
                .write(
                    &path!("blob"),
                    Record::parsed(Value::Bytes(vec![0, 159, 146, 150])),
                )
                .unwrap();
            store
                .write(&path!("inf"), Record::parsed(Value::Float(f64::INFINITY)))
                .unwrap();
            store
                .write(
                    &path!("neg_inf"),
                    Record::parsed(Value::Float(f64::NEG_INFINITY)),
                )
                .unwrap();
            store
                .write(&path!("nan"), Record::parsed(Value::Float(f64::NAN)))
                .unwrap();
            store
                .write(&path!("big"), Record::parsed(Value::Unsigned(u64::MAX)))
                .unwrap();
        }

        let mut reopened = BackedStore::open(JsonFileBacking::new(&file)).unwrap();
        assert_eq!(
            reopened.read(&path!("blob")).unwrap().unwrap().as_value(),
            Some(&Value::Bytes(vec![0, 159, 146, 150]))
        );
        assert_eq!(
            reopened.read(&path!("inf")).unwrap().unwrap().as_value(),
            Some(&Value::Float(f64::INFINITY))
        );
        assert_eq!(
            reopened
                .read(&path!("neg_inf"))
                .unwrap()
                .unwrap()
                .as_value(),
            Some(&Value::Float(f64::NEG_INFINITY))
        );
        match reopened.read(&path!("nan")).unwrap().unwrap().as_value() {
            Some(Value::Float(f)) => assert!(f.is_nan()),
            other => panic!("expected a NaN float, got {other:?}"),
        }
        assert_eq!(
            reopened.read(&path!("big")).unwrap().unwrap().as_value(),
            Some(&Value::Unsigned(u64::MAX))
        );
    }

    /// Files written by 0.4 and earlier hold plain JSON; they still load.
    #[test]
    fn legacy_plain_json_files_still_load() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("legacy.json");
        std::fs::write(
            &file,
            b"{\n  \"users\": {\n    \"alice\": \"Alice\"\n  }\n}",
        )
        .unwrap();

        let mut store = BackedStore::open(JsonFileBacking::new(&file)).unwrap();
        assert_eq!(
            store
                .read(&path!("users/alice"))
                .unwrap()
                .unwrap()
                .as_value(),
            Some(&Value::from("Alice"))
        );

        // Saving migrates the file to the tagged form.
        store
            .write(&path!("users/bob"), Record::parsed(Value::from("Bob")))
            .unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(
            text.starts_with("[\"structfs-value\",1,"),
            "expected the tagged form, got {text}"
        );
    }

    fn nested(depth: usize) -> Value {
        let mut value = Value::from(1i64);
        for _ in 0..depth {
            value = Value::Map([("k".to_string(), value)].into_iter().collect());
        }
        value
    }

    fn legacy_nested(depth: usize) -> String {
        let mut legacy = String::from("1");
        for _ in 0..depth {
            legacy = format!("{{\"k\":{legacy}}}");
        }
        legacy
    }

    /// A 0.4 file deeper than the default bounds loads once they are raised,
    /// and saves and reloads under the same bounds.
    #[test]
    fn limits_govern_loading_and_can_be_raised() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("deep.json");
        std::fs::write(&file, legacy_nested(80)).unwrap();

        assert!(BackedStore::open(JsonFileBacking::new(&file)).is_err());

        let raised =
            || JsonFileBacking::new(&file).with_limits(Limits::default().with_max_depth(200));
        let mut store = BackedStore::open(raised()).unwrap();
        assert_eq!(store.root(), Some(&nested(80)));
        store
            .write(&path!("other"), Record::parsed(Value::from(2i64)))
            .unwrap();
        let reopened = BackedStore::open(raised()).unwrap();
        assert_eq!(reopened.root(), store.root());
    }

    /// A 0.4 file deeper than the tagged form can carry still loads, but a
    /// save of it is refused cleanly rather than writing a file that could
    /// not be read back.
    #[test]
    fn legacy_file_deeper_than_the_tagged_ceiling_loads_but_cannot_be_resaved() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("deeper.json");
        std::fs::write(&file, legacy_nested(100)).unwrap();
        let before = std::fs::read(&file).unwrap();

        let mut store = BackedStore::open(
            JsonFileBacking::new(&file).with_limits(Limits::default().with_max_depth(200)),
        )
        .unwrap();
        assert_eq!(store.root(), Some(&nested(100)));
        assert!(store
            .write(&path!("other"), Record::parsed(Value::from(2i64)))
            .is_err());
        assert!(!store.needs_recovery());
        assert_eq!(std::fs::read(&file).unwrap(), before);
    }

    /// A save the bounds reject fails before touching disk: the store keeps
    /// its acknowledged state and stays writable.
    #[test]
    fn save_rejected_by_limits_leaves_store_writable_and_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("bounded.json");
        let backing =
            || JsonFileBacking::new(&file).with_limits(Limits::default().with_max_depth(4));
        let mut store = BackedStore::open(backing()).unwrap();
        store
            .write(&path!("ok"), Record::parsed(Value::from(1i64)))
            .unwrap();
        let before = std::fs::read(&file).unwrap();

        assert!(store
            .write(&path!("deep"), Record::parsed(nested(10)))
            .is_err());
        assert!(!store.needs_recovery());
        assert!(store.read(&path!("deep")).unwrap().is_none());
        assert_eq!(std::fs::read(&file).unwrap(), before);

        store
            .write(&path!("after"), Record::parsed(Value::from(2i64)))
            .unwrap();
        let mut reopened = BackedStore::open(backing()).unwrap();
        assert!(reopened.read(&path!("after")).unwrap().is_some());
    }

    /// Deleting the root persists `null`; that reopens as an empty store,
    /// not as a store holding a Null value.
    #[test]
    fn persisted_null_root_reopens_empty() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("null.json");
        {
            let mut store = BackedStore::open(JsonFileBacking::new(&file)).unwrap();
            store
                .write(&path!("x"), Record::parsed(Value::from(1i64)))
                .unwrap();
            store
                .write(&path!(""), Record::parsed(Value::Null))
                .unwrap();
        }
        let mut reopened = BackedStore::open(JsonFileBacking::new(&file)).unwrap();
        assert_eq!(reopened.root(), None);
        assert!(reopened.read(&path!("")).unwrap().is_none());
        reopened.recover().unwrap();
        assert_eq!(reopened.root(), None);
    }

    /// A save replaces the file's contents, not its mode or a symlink to it.
    #[cfg(unix)]
    #[test]
    fn a_save_keeps_the_file_mode_and_a_symlink_to_it() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let real_dir = dir.path().join("real");
        std::fs::create_dir(&real_dir).unwrap();
        let target = real_dir.join("config.json");
        std::fs::write(&target, "{}").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        let link = dir.path().join("config.json");
        symlink(&target, &link).unwrap();

        for durability in [Durability::Buffered, Durability::Synced] {
            let mut store =
                BackedStore::open(JsonFileBacking::new(&link).with_durability(durability)).unwrap();
            store
                .write(&path!("k"), Record::parsed(Value::from(1i64)))
                .unwrap();
            assert!(std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink());
            let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o644, "{durability:?}");
            let mut reopened = BackedStore::open(JsonFileBacking::new(&target)).unwrap();
            assert_eq!(
                reopened
                    .read(&path!("k"))
                    .unwrap()
                    .unwrap()
                    .into_value(&structfs_core_store::NoCodec)
                    .unwrap(),
                Value::from(1i64)
            );
        }
        // No temp file is left in either directory.
        assert_eq!(std::fs::read_dir(&real_dir).unwrap().count(), 1);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}

#[cfg(test)]
mod failure_tests {
    use super::*;
    use structfs_core_store::path;

    #[test]
    fn failures_before_and_after_replacement_have_explicit_reopen_state() {
        for stage in [
            WriteStage::Write,
            WriteStage::Sync,
            WriteStage::Rename,
            WriteStage::DirectorySync,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut backing =
                JsonFileBacking::new(dir.path().join("state")).with_durability(Durability::Synced);
            backing.save(&Value::Integer(1)).unwrap();
            let mut order = Vec::new();
            assert!(backing
                .save_with(&Value::Integer(2), |point| {
                    order.push(point);
                    if point == stage {
                        Err(std::io::Error::other("injected"))
                    } else {
                        Ok(())
                    }
                })
                .is_err());
            assert_eq!(order.last(), Some(&stage));
            // Only a failure after the rename began can have changed the file.
            assert_eq!(
                backing.last_failure_ambiguous(),
                stage == WriteStage::DirectorySync
            );
            assert_eq!(
                backing.load().unwrap(),
                Some(Value::Integer(if stage == WriteStage::DirectorySync {
                    2
                } else {
                    1
                }))
            );
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn failed_save_keeps_acknowledged_memory_and_fences_retry_until_recovery() {
        struct Ambiguous {
            root: Value,
        }
        impl Backing for Ambiguous {
            fn load(&mut self) -> Result<Option<Value>, Error> {
                Ok(Some(self.root.clone()))
            }
            fn save(&mut self, root: &Value) -> Result<(), Error> {
                self.root = root.clone();
                Err(Error::Io(std::io::Error::other("after replacement")))
            }
        }
        let mut store = BackedStore::open(Ambiguous {
            root: Value::Integer(1),
        })
        .unwrap();
        assert!(store
            .write(&path!(""), Record::parsed(Value::Integer(2)))
            .is_err());
        assert_eq!(store.root(), Some(&Value::Integer(1)));
        assert!(store.needs_recovery());
        assert!(store
            .write(&path!(""), Record::parsed(Value::Integer(3)))
            .is_err());
        store.recover().unwrap();
        assert_eq!(store.root(), Some(&Value::Integer(2)));
        assert!(!store.needs_recovery());
    }

    /// A failed sync of a newly created directory is retried in full by the
    /// next save, although the directories exist by then; once every sync
    /// has succeeded, later saves sync no ancestors.
    #[test]
    fn failed_parent_sync_is_retried_from_the_outermost_created_directory() {
        let dir = tempfile::tempdir().unwrap();
        let mut backing =
            JsonFileBacking::new(dir.path().join("a/b/state")).with_durability(Durability::Synced);
        // As if the pre-existing chain had already been synchronized by this
        // instance, to isolate the newly created directories.
        backing.parents_verified = true;
        let mut first = Vec::new();
        assert!(backing
            .save_with(&Value::Integer(1), |stage| {
                first.push(stage);
                if stage == WriteStage::ParentSync {
                    Err(std::io::Error::other("injected"))
                } else {
                    Ok(())
                }
            })
            .is_err());
        assert_eq!(first, vec![WriteStage::ParentSync]);
        assert!(dir.path().join("a/b").is_dir());
        assert_eq!(backing.unsynced_parent, Some(dir.path().join("a")));
        assert!(!backing.last_failure_ambiguous());

        let mut retry = Vec::new();
        backing
            .save_with(&Value::Integer(2), |stage| {
                retry.push(stage);
                Ok(())
            })
            .unwrap();
        let parent_syncs = retry
            .iter()
            .filter(|s| **s == WriteStage::ParentSync)
            .count();
        assert_eq!(parent_syncs, 2, "a and a/b are both re-synced: {retry:?}");
        assert_eq!(backing.unsynced_parent, None);

        let mut after = Vec::new();
        backing
            .save_with(&Value::Integer(3), |stage| {
                after.push(stage);
                Ok(())
            })
            .unwrap();
        assert!(!after.contains(&WriteStage::ParentSync), "{after:?}");
        assert_eq!(backing.load().unwrap(), Some(Value::Integer(3)));
    }

    /// A pre-existing ancestor that is traversable but not readable (0311,
    /// as for shared service directories) cannot be opened to sync; that is
    /// skipped, while the directories the backing creates are still synced
    /// strictly. Root bypasses permissions, so the test checks the mode bites
    /// before relying on it.
    #[cfg(unix)]
    #[test]
    fn unreadable_existing_ancestor_does_not_block_synced_saves() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir_all(locked.join("inner")).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o311)).unwrap();
        let enforced = std::fs::File::open(&locked).is_err();
        let file = locked.join("inner/new/state");
        let result = (|| {
            let mut backing = JsonFileBacking::new(&file).with_durability(Durability::Synced);
            backing.save(&Value::Integer(1))?;
            let verified = backing.parents_verified;
            backing.save(&Value::Integer(2))?;
            Ok::<_, Error>((verified, backing.load()?))
        })();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        if !enforced {
            return; // running as root: permissions are not enforced
        }
        let (verified, loaded) = result.unwrap();
        assert!(verified);
        assert_eq!(loaded, Some(Value::Integer(2)));
    }

    fn parent_syncs(stages: &[WriteStage]) -> usize {
        stages
            .iter()
            .filter(|s| **s == WriteStage::ParentSync)
            .count()
    }

    /// The directories syncing the whole chain of `file` touches: every
    /// ancestor of its parent that has a parent of its own.
    fn chain_len(file: &std::path::Path) -> usize {
        parent(file)
            .ancestors()
            .filter(|a| !a.as_os_str().is_empty() && a.parent().is_some())
            .count()
    }

    /// Directories that already exist may have been created by a process
    /// that died before syncing them, so a fresh Synced backing syncs the
    /// file's whole ancestor chain on its first save, and never again; a
    /// failure there is retried in full.
    #[test]
    fn a_fresh_backing_syncs_the_existing_ancestor_chain_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("p/q")).unwrap();
        let file = dir.path().join("p/q/state");
        let expected = chain_len(&file);
        assert!(expected >= 3, "{}", file.display());

        let mut backing = JsonFileBacking::new(&file).with_durability(Durability::Synced);
        let mut failed = Vec::new();
        assert!(backing
            .save_with(&Value::Integer(1), |stage| {
                failed.push(stage);
                if stage == WriteStage::ParentSync && parent_syncs(&failed) == 2 {
                    Err(std::io::Error::other("injected"))
                } else {
                    Ok(())
                }
            })
            .is_err());
        assert!(!backing.parents_verified);

        let mut first = Vec::new();
        backing
            .save_with(&Value::Integer(1), |stage| {
                first.push(stage);
                Ok(())
            })
            .unwrap();
        assert_eq!(parent_syncs(&first), expected, "{first:?}");
        assert!(backing.parents_verified);

        let mut second = Vec::new();
        backing
            .save_with(&Value::Integer(2), |stage| {
                second.push(stage);
                Ok(())
            })
            .unwrap();
        assert_eq!(parent_syncs(&second), 0, "{second:?}");

        // Buffered backings never sync ancestors.
        let mut buffered = JsonFileBacking::new(&file);
        let mut stages = Vec::new();
        buffered
            .save_with(&Value::Integer(3), |stage| {
                stages.push(stage);
                Ok(())
            })
            .unwrap();
        assert_eq!(parent_syncs(&stages), 0);
    }

    /// Both durability modes create missing parents, so the documented
    /// behaviour does not depend on the mode.
    #[test]
    fn synchronized_creation_reopens_and_creates_missing_parents() {
        let dir = tempfile::tempdir().unwrap();
        let mut backing =
            JsonFileBacking::new(dir.path().join("new")).with_durability(Durability::Synced);
        backing.save(&Value::Null).unwrap();
        assert_eq!(backing.load().unwrap(), Some(Value::Null));
        for durability in [Durability::Synced, Durability::Buffered] {
            let file = dir.path().join(format!("{durability:?}/deeper/new"));
            let mut nested = JsonFileBacking::new(&file).with_durability(durability);
            nested.save(&Value::Integer(1)).unwrap();
            assert_eq!(nested.load().unwrap(), Some(Value::Integer(1)));
        }
    }
}

#[cfg(test)]
mod format_tests {
    use super::*;
    use structfs_core_store::{path, CodecErrorKind};

    fn codec_kind(error: &Error) -> Option<CodecErrorKind> {
        match error {
            Error::Codec { kind, .. } => Some(*kind),
            _ => None,
        }
    }

    fn open_error(file: &std::path::Path, backing: JsonFileBacking) -> Error {
        let before = std::fs::read(file).unwrap();
        let Err(error) = BackedStore::open(backing) else {
            panic!("{} must not open", file.display());
        };
        assert_eq!(std::fs::read(file).unwrap(), before, "a failed load wrote");
        error
    }

    /// A file from a newer release is refused with its real reason, and
    /// never loaded as a plain-JSON array (which a later save would write
    /// back over it).
    #[test]
    fn future_version_is_unsupported_not_plain_json() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("future.json");
        std::fs::write(&file, b"[\"structfs-value\",2,[\"int\",\"1\"]]").unwrap();
        let error = open_error(&file, JsonFileBacking::new(&file));
        assert_eq!(
            codec_kind(&error),
            Some(CodecErrorKind::UnsupportedVersion),
            "{error:?}"
        );
    }

    /// A tagged file past tightened limits fails on the limit, not by
    /// falling back to plain JSON.
    #[test]
    fn tagged_file_past_the_limits_is_a_resource_limit() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("big.json");
        let mut store = BackedStore::open(JsonFileBacking::new(&file)).unwrap();
        for key in ["a", "b", "c"] {
            store
                .write(
                    &Path::parse(key).unwrap(),
                    Record::parsed(Value::from(1i64)),
                )
                .unwrap();
        }
        let tight = Limits::default().with_max_collection_entries(2);
        let error = open_error(&file, JsonFileBacking::new(&file).with_limits(tight));
        assert_eq!(
            codec_kind(&error),
            Some(CodecErrorKind::ResourceLimit),
            "{error:?}"
        );
    }

    /// A damaged envelope is an error, never the envelope loaded as data.
    #[test]
    fn damaged_envelopes_fail_in_the_tagged_form() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("damaged.json");
        for damaged in [
            "[\"structfs-value\",1,[\"bogus\",\"x\"]]",
            "[\"structfs-value\",1]",
            "[\"structfs-value\",\"1\",[\"null\"]]",
            "[ \"structfs-value\" , 1, [\"int\"",
        ] {
            std::fs::write(&file, damaged).unwrap();
            let error = open_error(&file, JsonFileBacking::new(&file));
            assert!(
                matches!(error, Error::Codec { ref format, .. } if *format == Format::VALUE_JSON),
                "{damaged}: {error:?}"
            );
        }
    }

    /// Classification decodes the first string, so an escaped spelling of
    /// the tag is still an envelope: it loads as the value it encodes, and a
    /// save writes it back as a single envelope (no double wrapping).
    #[test]
    fn escaped_tag_spelling_is_still_an_envelope() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("escaped.json");
        std::fs::write(&file, b"[\"structfs\\u002dvalue\",1,[\"int\",\"1\"]]").unwrap();
        let mut store = BackedStore::open(JsonFileBacking::new(&file)).unwrap();
        assert_eq!(store.root(), Some(&Value::from(1i64)));
        store
            .write(&path!(""), Record::parsed(Value::from(2i64)))
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "[\"structfs-value\",1,[\"int\",\"2\"]]"
        );
    }

    /// A leading UTF-8 BOM is ignored for both forms.
    #[test]
    fn a_leading_bom_is_ignored_in_both_forms() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("bom.json");
        std::fs::write(&file, b"\xEF\xBB\xBF[\"structfs-value\",1,[\"int\",\"1\"]]").unwrap();
        let store = BackedStore::open(JsonFileBacking::new(&file)).unwrap();
        assert_eq!(store.root(), Some(&Value::from(1i64)));
        std::fs::write(&file, b"\xEF\xBB\xBF{\"a\":1}").unwrap();
        let store = BackedStore::open(JsonFileBacking::new(&file)).unwrap();
        assert_eq!(
            store.root(),
            Some(&Value::Map([("a".to_string(), Value::from(1i64))].into()))
        );
    }

    /// A pre-0.5 plain array that happens to start with the tag string fails
    /// with an error that says why and names the file.
    #[test]
    fn envelope_like_legacy_document_gets_an_actionable_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("legacy-array.json");
        for legacy in [
            "[\"structfs-value\",\"hello\"]",
            "[\"structfs-value\", 1, 2, 3]",
        ] {
            std::fs::write(&file, legacy).unwrap();
            let error = open_error(&file, JsonFileBacking::new(&file));
            let Error::Codec { message, .. } = &error else {
                panic!("expected a codec error, got {error:?}");
            };
            assert!(message.contains("pre-0.5 plain JSON array"), "{message}");
            assert!(message.contains(&file.display().to_string()), "{message}");
        }
        // UnsupportedVersion and ResourceLimit are explanation enough.
        std::fs::write(&file, b"[\"structfs-value\",2,[\"null\"]]").unwrap();
        let error = open_error(&file, JsonFileBacking::new(&file));
        assert!(!error.to_string().contains("pre-0.5"), "{error}");
        assert!(error.to_string().contains(&file.display().to_string()));
    }

    /// Whitespace does not hide an envelope: a pretty-printed tagged file is
    /// read as tagged.
    #[test]
    fn whitespace_around_the_envelope_is_still_tagged() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pretty.json");
        std::fs::write(
            &file,
            b"\n [\n  \"structfs-value\",\n  1,\n  [\"map\", [[\"k\", [\"int\", \"7\"]]]]\n]\n",
        )
        .unwrap();
        let mut store = BackedStore::open(JsonFileBacking::new(&file)).unwrap();
        assert_eq!(
            store.read(&path!("k")).unwrap().unwrap().as_value(),
            Some(&Value::from(7i64))
        );
    }

    /// A document that is not an envelope is decoded only as plain JSON and
    /// fails with the plain decoder's error.
    #[test]
    fn plain_json_errors_are_reported_as_plain_json() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("plain.json");
        std::fs::write(&file, b"{\"k\": [1, 2,]}").unwrap();
        let error = open_error(&file, JsonFileBacking::new(&file));
        assert!(
            matches!(error, Error::Codec { ref format, .. } if *format == Format::JSON),
            "{error:?}"
        );
        // A plain array whose first element is some other string is plain.
        std::fs::write(&file, b"[\"structfs\", 1]").unwrap();
        let store = BackedStore::open(JsonFileBacking::new(&file)).unwrap();
        assert_eq!(
            store.root(),
            Some(&Value::Array(vec![
                Value::from("structfs"),
                Value::from(1i64)
            ]))
        );
    }

    #[test]
    fn backed_store_meets_the_store_conventions() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = BackedStore::open(JsonFileBacking::new(dir.path().join("c.json"))).unwrap();
        structfs_core_store::conformance::check_conventions(&mut store);
        structfs_core_store::conformance::check_read_consistency(&mut store, &path!(""), 8);
    }
}
