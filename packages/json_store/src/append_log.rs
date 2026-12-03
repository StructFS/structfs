//! Append-only logs: ledgers, usage records, event journals.
//!
//! Whole-file persistence ([`crate::JsonFileBacking`]) rewrites everything
//! on every save — wrong for a ledger. An [`AppendBacking`] appends one entry
//! at a time (one line for the file form), and [`LogStore`] serves the log
//! as a store. The public documentation lives on those types.

use std::io::Write as _;
use std::num::NonZeroUsize;
use std::path::PathBuf;

use structfs_core_store::{Error, Path, PathComponent, Reader, Record, Reference, Value, Writer};
use structfs_serde_store::Limits;

use crate::persist::{
    create_parents, decode_document, encode_document, with_context, Durability, WriteStage,
};

/// How many entries one [`LogStore`] page carries unless
/// [`LogStore::with_page_size`] says otherwise.
pub const DEFAULT_LOG_PAGE_SIZE: NonZeroUsize = match NonZeroUsize::new(256) {
    Some(size) => size,
    None => unreachable!(),
};

/// Append-only persistence for a sequence of entries.
pub trait AppendBacking: Send + Sync {
    /// Load all previously appended entries, in order.
    fn load(&mut self) -> Result<Vec<Value>, Error>;

    /// Append at the backing's documented acknowledgement level. Errors may
    /// follow a partial or complete append; they do not imply rollback.
    fn append(&mut self, entry: &Value) -> Result<(), Error>;

    /// Whether the most recent failed [`AppendBacking::append`] may have
    /// changed the persisted log. [`LogStore`] fences further appends until
    /// `recover` only when this is `true`. The default is the conservative
    /// `true`; a backing that knows a failure preceded any write (an encoding
    /// error, say) should return `false`.
    fn last_failure_ambiguous(&self) -> bool {
        true
    }
}

/// JSON-lines file persistence: one entry per newline-terminated record.
/// Buffered mode acknowledges OS writes; Synced mode synchronizes the file and
/// parent directory (including file creation). Both modes create missing
/// parent directories. Partial trailing records are rejected on load and before append;
/// repair requires an explicit operator decision, never silent truncation.
/// Use a single serialized writer. An error can leave an unacknowledged entry.
///
/// # On-disk format
///
/// Each line is one **StructFS Value JSON v1** document — the
/// `["structfs-value",1,…]` envelope. Plain `serde_json` was used before 0.5
/// and is lossy for `Value::Bytes` and non-finite floats; lines written in
/// that form are still read, but every new line is tagged, so a file that
/// has been appended to by 0.5 cannot be read by 0.4.
///
/// Each line is decoded in exactly one form, decided by the line itself: a
/// JSON array whose first element is a string decoding to `structfs-value`
/// (any escaped spelling) is a tagged line and is decoded only as such, so an
/// unsupported version, a damaged envelope or a line past the limits fails
/// replay with that error (its `CodecErrorKind` intact, the file and line
/// number in the message). Any other line is legacy plain JSON. A leading
/// UTF-8 byte-order mark is ignored.
///
/// Both replay **and appends** are bounded by the backing's `Limits`
/// (`Limits::default()` unless replaced with
/// [`with_limits`](Self::with_limits)); each line is one document. An entry
/// the bounds reject fails before the file is touched, so the log stays
/// writable.
pub struct JsonlFileBacking {
    path: PathBuf,
    durability: Durability,
    limits: Limits,
    /// Set once an append reaches the write into the log file; a failure
    /// before that point left the file untouched.
    writing: bool,
    /// The outermost directory this backing created whose entry is not yet
    /// known to be durable (Synced only).
    unsynced_parent: Option<PathBuf>,
    /// Whether this instance has synchronized the file's whole ancestor
    /// chain once (Synced only).
    parents_verified: bool,
    /// Whether this instance has made the log file's directory entry
    /// durable since it last created the file (Synced only).
    entry_synced: bool,
    /// A reader of a log another writer appends to
    /// ([`reading`](Self::reading)).
    reading: bool,
}

impl JsonlFileBacking {
    /// Persist to the given file path. The file need not exist yet; missing
    /// parent directories are created on first append, in either durability
    /// mode.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            durability: Durability::Buffered,
            limits: Limits::default(),
            writing: false,
            unsynced_parent: None,
            parents_verified: false,
            entry_synced: false,
            reading: false,
        }
    }

    /// A read-only view of the log at `path` while another writer may be
    /// appending to it: a load takes the complete lines written so far (a
    /// last line not yet ended by its newline, still being written, is left
    /// out rather than refused), and an append is `PermissionDenied`.
    pub fn reading(path: impl Into<PathBuf>) -> Self {
        Self {
            reading: true,
            ..Self::new(path)
        }
    }

    /// Set the acknowledgement level. Defaults to [`Durability::Buffered`].
    pub fn with_durability(mut self, durability: Durability) -> Self {
        self.durability = durability;
        self
    }

    /// Set the bounds applied to every replayed line and every append.
    /// Defaults to `Limits::default()`.
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }
}

impl AppendBacking for JsonlFileBacking {
    fn load(&mut self) -> Result<Vec<Value>, Error> {
        let mut bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(Error::Io(e)),
        };
        if self.reading {
            // What is written so far: up to the last complete line.
            let complete = bytes
                .iter()
                .rposition(|b| *b == b'\n')
                .map_or(0, |at| at + 1);
            bytes.truncate(complete);
        }
        let text = String::from_utf8(bytes)
            .map_err(|e| Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))?;
        if !text.is_empty() && !text.ends_with('\n') {
            return Err(Error::conflict(
                "incomplete JSONL tail; explicitly repair before reopening",
            ));
        }
        let mut entries = Vec::new();
        for (i, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let entry = decode_document(line.as_bytes(), &self.limits).map_err(|error| {
                with_context(
                    error,
                    format!("bad log entry on line {} of {}", i + 1, self.path.display()),
                )
            })?;
            entries.push(entry);
        }
        Ok(entries)
    }

    fn append(&mut self, entry: &Value) -> Result<(), Error> {
        if self.reading {
            self.writing = false;
            return Err(Error::permission_denied(format!(
                "{} is open for reading only",
                self.path.display()
            )));
        }
        self.append_with(entry, |_| Ok(()))
    }

    /// Failures before the line is written (encoding, opening the file, a
    /// rejected partial tail) leave the log as it was.
    fn last_failure_ambiguous(&self) -> bool {
        self.writing
    }
}

/// In-memory backing: an ephemeral log (and the test double).
#[derive(Default)]
pub struct MemoryAppendBacking {
    entries: Vec<Value>,
}

impl MemoryAppendBacking {
    /// An empty in-memory log. Appends always succeed and are lost with the
    /// backing; `load` returns everything appended so far.
    pub fn new() -> Self {
        Self::default()
    }
}

impl AppendBacking for MemoryAppendBacking {
    fn load(&mut self) -> Result<Vec<Value>, Error> {
        Ok(self.entries.clone())
    }

    fn append(&mut self, entry: &Value) -> Result<(), Error> {
        self.entries.push(entry.clone());
        Ok(())
    }
}

/// An append-only log served as a store.
///
/// Entries are held in memory and appended through the backing before
/// the write returns. Everything except `append` is read-only.
///
/// | Path | Operation | Result |
/// |------|-----------|--------|
/// | `write append <value>` | Append an entry | Returns `entries/{n}` |
/// | `write append null` | — | `InvalidArgument` (see below) |
/// | `write <anything else>` | — | `PermissionDenied`: the log is append-only |
/// | `read ` (root) | What the log holds | `{"len": n, "entries": {"path": "entries"}}` |
/// | `read len` | Entry count | `Value::Integer` |
/// | `read entries` | The first page | Same as `entries/from/0` |
/// | `read entries/{n}` | One entry | The entry, or `None` past the end |
/// | `read entries/{n}/{rest}` | Inside one entry | The entry's value at `rest`, or `None` |
/// | `read entries/from/{n}` | One page from a cursor | `{items, next, done}`; `Conflict` when `n > len` |
/// | `read entries/from/{n}/{rest}` | Inside a page | The page's value at `rest` (`items/0`, `next`, …) |
/// | `read entries/{items,next,done}/…` | Inside the first page | As for `entries/from/0/…` |
/// | `read entries/{x}`, `entries/from/{x}` | Not a canonical index | `InvalidArgument` |
/// | `read entries/{n}`, `entries/from/{n}` | `{n}` past `u64::MAX` | `InvalidArgument` ("out of range") |
/// | `read entries/from/{n}/{x}` | `{x}` not `items`, `next` or `done` | `InvalidArgument` |
/// | `read <anything else>` | — | `None` |
///
/// Indices and cursors are canonical decimal
/// ([`PathComponent::id_of`]): entry `n` has exactly one address, so
/// `entries/05`, `entries/+5` and `entries/1e3` are argument errors rather
/// than aliases of entry 5 or missing children — they are not names this
/// store could ever have produced, and reporting them as absent would hide a
/// caller bug behind an empty read. The same rule holds below a page: its
/// only names are `items`, `next` and `done`, whether the page is read as
/// `entries` or as `entries/from/{n}`.
///
/// Every read is consistent with the reads of its children (the root's
/// `entries` is a [`Reference`] to the `entries` page; every key of a page or
/// an entry reads back at its path), as
/// `structfs_core_store::conformance::check_read_consistency` certifies.
///
/// **`Null` is rejected on append**, which makes the log the one place in
/// this crate where writing `Null` is not a deletion — deletion is
/// meaningless for an append-only log, and a stored `Null` entry would read
/// back exactly like an absent one, so it has no representation here.
///
/// # Paging
///
/// A page is the shared StructFS page wire form `{items, next, done}`, the
/// same shape `structfs_service::Page` serializes to: at most
/// [`page_size`](Self::page_size) entries ([`DEFAULT_LOG_PAGE_SIZE`] unless
/// set with [`with_page_size`](Self::with_page_size)) starting at the
/// cursor, `next` the cursor just after the last returned entry, and `done`.
///
/// A log is live: an append can always follow, so **`done` is always
/// `false`**. A page shorter than the page size (in particular an empty one,
/// with `next` equal to `len`) means the reader has caught up *for now*. A
/// cursor past the end (`> len`) is `Conflict`, never clamped: it does not
/// fit this log, and a clamped `next` would move the reader backwards onto
/// entries it would take for new. Entries never move, so following `next` visits each entry exactly
/// once however appends interleave with the reads.
///
/// - **Follow** a log by reading `entries/from/{next}` again and again from
///   the last `next`.
/// - **Drain** a log that has no concurrent writer by reading
///   `entries/from/{next}` until `items` is empty.
/// - **Drain a live log in bounded time** by reading `len` first, then
///   paging from 0 and stopping once `next >= len`. Waiting for an empty page
///   instead may never finish if a writer keeps appending; the bound takes a
///   snapshot of what existed when the drain began (entries appended later
///   may appear on the last page, and nothing is skipped or repeated).
///
/// ```rust
/// use std::num::NonZeroUsize;
/// use structfs_json_store::{LogStore, MemoryAppendBacking};
/// use structfs_core_store::{path, Reader, Record, Value, Writer};
///
/// let two = NonZeroUsize::new(2).unwrap();
/// let mut log = LogStore::open(MemoryAppendBacking::new())?.with_page_size(two);
/// for n in 0..3i64 {
///     log.write(&path!("append"), Record::parsed(Value::from(n)))?;
/// }
/// let page = log.read(&path!("entries/from/0"))?.unwrap();
/// let page = page.as_value().unwrap();
/// assert_eq!(page.get(&path!("items")).unwrap(), &Value::Array(vec![0i64.into(), 1i64.into()]));
/// assert_eq!(page.get(&path!("next")), Some(&Value::from(2i64)));
/// assert_eq!(page.get(&path!("done")), Some(&Value::Bool(false)));
/// # Ok::<(), structfs_core_store::Error>(())
/// ```
pub struct LogStore<B: AppendBacking> {
    entries: Vec<Value>,
    backing: B,
    needs_recovery: bool,
    page_size: NonZeroUsize,
}

impl<B: AppendBacking> LogStore<B> {
    /// Open a log, loading existing entries from the backing. Pages carry
    /// [`DEFAULT_LOG_PAGE_SIZE`] entries.
    pub fn open(mut backing: B) -> Result<Self, Error> {
        let entries = backing.load()?;
        Ok(Self {
            entries,
            backing,
            needs_recovery: false,
            page_size: DEFAULT_LOG_PAGE_SIZE,
        })
    }

    /// Set the most entries one page (`entries`, `entries/from/{n}`)
    /// carries. Non-zero by type: a page that could hold nothing would never
    /// advance its cursor.
    #[must_use]
    pub fn with_page_size(mut self, page_size: NonZeroUsize) -> Self {
        self.page_size = page_size;
        self
    }

    /// The most entries one page carries.
    pub fn page_size(&self) -> NonZeroUsize {
        self.page_size
    }

    /// Adopt readable backing state after an ambiguous append. This may include
    /// unacknowledged entries; callers must reconcile their own operation IDs.
    pub fn recover(&mut self) -> Result<(), Error> {
        self.needs_recovery = true;
        self.entries = self.backing.load()?;
        self.needs_recovery = false;
        Ok(())
    }

    /// Whether an append failed ambiguously
    /// ([`AppendBacking::last_failure_ambiguous`]), so that further appends
    /// are refused with `Conflict` until [`LogStore::recover`] succeeds.
    /// Reads keep serving the acknowledged entries meanwhile.
    pub fn needs_recovery(&self) -> bool {
        self.needs_recovery
    }

    /// Number of entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the log is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The root: the entry count and a link to the first page.
    fn root(&self) -> Value {
        Value::Map(
            [
                ("len".to_string(), self.len_value()),
                ("entries".to_string(), Reference::new("entries").to_value()),
            ]
            .into(),
        )
    }

    fn len_value(&self) -> Value {
        Value::from(self.entries.len() as u64)
    }

    /// One page in the shared `{items, next, done}` wire form: at most
    /// `page_size` entries from `cursor`, `next` just after them, and `done`
    /// false because a live log can always grow. A cursor past the end
    /// (`> len`) is `Conflict`: it does not fit this log, and answering
    /// `next = len` would move the reader backwards.
    fn page(&self, cursor: u64) -> Result<Value, Error> {
        let len = self.entries.len();
        let start = usize::try_from(cursor)
            .ok()
            .filter(|&start| start <= len)
            .ok_or_else(|| {
                Error::conflict(format!(
                    "log tail cursor {cursor} is past the end of the log ({len} entries)"
                ))
            })?;
        let end = start.saturating_add(self.page_size.get()).min(len);
        Ok(Value::Map(
            [
                (
                    "items".to_string(),
                    Value::Array(self.entries[start..end].to_vec()),
                ),
                ("next".to_string(), Value::from(end as u64)),
                ("done".to_string(), Value::Bool(false)),
            ]
            .into(),
        ))
    }

    /// Everything below `entries`: an entry by canonical index, a page by
    /// cursor, or (any other first component) the first page's own keys.
    fn read_entries(&self, rest: &Path) -> Result<Option<Value>, Error> {
        let below = |n: usize| rest.slice(n, rest.len());
        let mut components = rest.iter();
        match (components.next(), components.next()) {
            (Some("from"), None) => Err(Error::invalid_argument(
                "a log tail read needs a cursor: entries/from/{n}",
            )),
            (Some("from"), Some(cursor)) => {
                let cursor = parse_index(cursor, "log tail cursor")?;
                self.page(cursor)?.read_listing(&below(2), not_a_page_key)
            }
            (Some(first), _) if first.bytes().all(|b| b.is_ascii_digit()) => {
                let index = parse_index(first, "log entry index")?;
                let entry = usize::try_from(index)
                    .ok()
                    .and_then(|index| self.entries.get(index));
                Ok(entry.and_then(|entry| entry.get(&below(1)).cloned()))
            }
            _ => self.page(0)?.read_listing(rest, |name| {
                Error::invalid_argument(format!(
                    "log entry index must be a canonical decimal index, or one of \
                     items/next/done: '{name}'"
                ))
            }),
        }
    }
}

/// The error for a name below a page that is not one of its keys.
fn not_a_page_key(name: &str) -> Error {
    Error::invalid_argument(format!(
        "a log page has only items, next and done: '{name}'"
    ))
}

/// A canonical decimal index (`PathComponent::id_of`), or an argument error
/// saying whether `component` is out of `u64` range or not canonical.
fn parse_index(component: &str, what: &str) -> Result<u64, Error> {
    if let Some(index) = PathComponent::id_of(component) {
        return Ok(index);
    }
    let canonical_digits = !component.is_empty()
        && component.bytes().all(|b| b.is_ascii_digit())
        && !(component.len() > 1 && component.starts_with('0'));
    Err(Error::invalid_argument(if canonical_digits {
        format!("{what} out of range: '{component}'")
    } else {
        format!("{what} must be a canonical decimal index: '{component}'")
    }))
}

impl<B: AppendBacking> Reader for LogStore<B> {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        let value = match from.iter().next() {
            None => Some(self.root()),
            Some("len") => self.len_value().get(&from.slice(1, from.len())).cloned(),
            Some("entries") => self.read_entries(&from.slice(1, from.len()))?,
            Some(_) => None,
        };
        Ok(value.map(Record::parsed))
    }
}

impl<B: AppendBacking> Writer for LogStore<B> {
    fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
        if to.len() == 1 && &to[0] == "append" {
            let entry = data.into_value(&structfs_core_store::NoCodec)?;
            // The one place in this crate where Null is not a deletion: an
            // append-only log has nothing to delete, and a stored Null entry
            // would read back indistinguishably from an absent one.
            if entry.is_null() {
                return Err(Error::invalid_argument(
                    "cannot append Null: a log entry must be a value",
                ));
            }
            if self.needs_recovery {
                return Err(Error::conflict(
                    "append failed; recover backing before writing",
                ));
            }
            // Acknowledged before visible, at the backing's declared level.
            // Fenced for the duration of the append, then unfenced again if
            // the backing reports the failure preceded any write.
            self.needs_recovery = true;
            if let Err(error) = self.backing.append(&entry) {
                self.needs_recovery = self.backing.last_failure_ambiguous();
                return Err(error);
            }
            self.needs_recovery = false;
            let index = self.entries.len();
            self.entries.push(entry);
            return Ok(Path::from_components(vec![
                "entries".to_string(),
                index.to_string(),
            ]));
        }
        Err(Error::permission_denied(format!(
            "log is append-only: write to 'append', not '{}'",
            to
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use structfs_core_store::path;

    fn entry(n: i64) -> Record {
        Record::parsed(Value::Integer(n))
    }

    #[test]
    fn append_and_read_back() {
        let mut log = LogStore::open(MemoryAppendBacking::new()).unwrap();
        assert_eq!(
            log.write(&path!("append"), entry(1)).unwrap(),
            path!("entries/0")
        );
        assert_eq!(
            log.write(&path!("append"), entry(2)).unwrap(),
            path!("entries/1")
        );

        let root = log.read(&path!("")).unwrap().unwrap();
        assert_eq!(
            root.as_value(),
            Some(&Value::Map(
                [
                    ("len".to_string(), Value::Integer(2)),
                    ("entries".to_string(), Reference::new("entries").to_value()),
                ]
                .into()
            ))
        );
        assert_eq!(
            log.read(&path!("len")).unwrap().unwrap().as_value(),
            Some(&Value::Integer(2))
        );
        assert_eq!(
            log.read(&path!("entries/1")).unwrap().unwrap().as_value(),
            Some(&Value::Integer(2))
        );
        assert!(log.read(&path!("entries/9")).unwrap().is_none());
    }

    fn page(items: std::ops::Range<i64>, next: i64) -> Value {
        Value::Map(
            [
                (
                    "items".to_string(),
                    Value::Array(items.map(Value::Integer).collect()),
                ),
                ("next".to_string(), Value::Integer(next)),
                ("done".to_string(), Value::Bool(false)),
            ]
            .into(),
        )
    }

    fn read(log: &mut LogStore<MemoryAppendBacking>, at: &str) -> Option<Value> {
        log.read(&Path::parse(at).unwrap())
            .unwrap()
            .map(|record| record.as_value().unwrap().clone())
    }

    fn size(n: usize) -> NonZeroUsize {
        NonZeroUsize::new(n).unwrap()
    }

    /// One page read: its items and its `next`.
    fn page_at(log: &mut LogStore<MemoryAppendBacking>, cursor: i64) -> (Vec<Value>, i64) {
        let Some(Value::Map(map)) = read(log, &format!("entries/from/{cursor}")) else {
            panic!("expected a page");
        };
        let (Some(Value::Array(items)), Some(Value::Integer(next))) =
            (map.get("items"), map.get("next"))
        else {
            panic!("expected items and next in {map:?}");
        };
        (items.clone(), *next)
    }

    /// Following `next` while a writer appends between page reads sees every
    /// entry exactly once, in order.
    #[test]
    fn appends_between_page_reads_are_neither_skipped_nor_repeated() {
        let mut log = LogStore::open(MemoryAppendBacking::new())
            .unwrap()
            .with_page_size(size(2));
        for n in 0..3 {
            log.write(&path!("append"), entry(n)).unwrap();
        }
        let (mut cursor, mut seen, mut written) = (0i64, Vec::new(), 3i64);
        loop {
            let (items, next) = page_at(&mut log, cursor);
            if items.is_empty() && written >= 9 {
                break;
            }
            seen.extend(items);
            cursor = next;
            // The writer races the reader: append after every page read.
            if written < 9 {
                log.write(&path!("append"), entry(written)).unwrap();
                written += 1;
            }
        }
        assert_eq!(seen, (0..9).map(Value::Integer).collect::<Vec<_>>());
    }

    /// The bounded drain (read `len`, page until `next >= len`) finishes even
    /// though a writer appends after every page, and covers everything that
    /// existed when it began.
    #[test]
    fn bounded_drain_finishes_under_a_live_writer() {
        let mut log = LogStore::open(MemoryAppendBacking::new())
            .unwrap()
            .with_page_size(size(2));
        for n in 0..5 {
            log.write(&path!("append"), entry(n)).unwrap();
        }
        let Some(Value::Integer(end)) = read(&mut log, "len") else {
            panic!("expected len");
        };
        let (mut cursor, mut seen, mut reads) = (0i64, Vec::new(), 0);
        while cursor < end {
            let (items, next) = page_at(&mut log, cursor);
            seen.extend(items);
            cursor = next;
            reads += 1;
            log.write(&path!("append"), entry(100 + reads)).unwrap();
        }
        assert_eq!(reads, 3, "ceil(5 / 2) pages, however many appends follow");
        // Everything that existed at the start, in order; appends that landed
        // on the last page may follow, nothing is repeated.
        assert_eq!(seen[..5], (0..5).map(Value::Integer).collect::<Vec<_>>());
        assert!(seen.len() <= 6, "{seen:?}");
    }

    #[test]
    fn cursor_tail_pages_are_bounded_and_advance() {
        let mut log = LogStore::open(MemoryAppendBacking::new())
            .unwrap()
            .with_page_size(size(2));
        assert_eq!(log.page_size(), size(2));
        for n in 0..5 {
            log.write(&path!("append"), entry(n)).unwrap();
        }

        // Each page holds at most page_size entries; next is the cursor just
        // after them; a live log is never done.
        assert_eq!(read(&mut log, "entries/from/0"), Some(page(0..2, 2)));
        assert_eq!(read(&mut log, "entries/from/2"), Some(page(2..4, 4)));
        assert_eq!(read(&mut log, "entries/from/4"), Some(page(4..5, 5)));
        // Caught up: an empty page whose next is len. A cursor past the end
        // does not fit the log: Conflict, never a clamped next.
        assert_eq!(read(&mut log, "entries/from/5"), Some(page(5..5, 5)));
        for ahead in ["entries/from/6", "entries/from/99", "entries/from/99/next"] {
            let err = log.read(&Path::parse(ahead).unwrap()).unwrap_err();
            assert!(matches!(err, Error::Conflict { .. }), "{ahead}: {err:?}");
        }
        // `entries` is the first page.
        assert_eq!(read(&mut log, "entries"), Some(page(0..2, 2)));

        // Draining by following next visits every entry exactly once.
        let (mut cursor, mut seen) = (0i64, Vec::new());
        loop {
            let Some(Value::Map(map)) = read(&mut log, &format!("entries/from/{cursor}")) else {
                panic!("expected a page");
            };
            let Some(Value::Array(items)) = map.get("items") else {
                panic!("expected items");
            };
            if items.is_empty() {
                break;
            }
            seen.extend(items.iter().cloned());
            let Some(Value::Integer(next)) = map.get("next") else {
                panic!("expected next");
            };
            cursor = *next;
        }
        assert_eq!(seen, (0..5).map(Value::Integer).collect::<Vec<_>>());
    }

    #[test]
    fn default_page_size_bounds_a_large_log() {
        let mut log = LogStore::open(MemoryAppendBacking::new()).unwrap();
        let default = DEFAULT_LOG_PAGE_SIZE.get() as i64;
        assert_eq!(default, 256);
        assert_eq!(log.page_size(), DEFAULT_LOG_PAGE_SIZE);
        for n in 0..(default + 10) {
            log.write(&path!("append"), entry(n)).unwrap();
        }
        assert_eq!(
            read(&mut log, "entries/from/0"),
            Some(page(0..default, default))
        );
    }

    /// Every path below a page or an entry reads the value at that path, so
    /// a listing's keys always read back.
    #[test]
    fn pages_and_entries_are_navigable() {
        let mut log = LogStore::open(MemoryAppendBacking::new())
            .unwrap()
            .with_page_size(size(2));
        log.write(&path!("append"), entry(0)).unwrap();
        let record = Value::Map([("who".to_string(), Value::from("ada"))].into());
        log.write(&path!("append"), Record::parsed(record.clone()))
            .unwrap();

        assert_eq!(read(&mut log, "entries/1"), Some(record));
        assert_eq!(read(&mut log, "entries/1/who"), Some(Value::from("ada")));
        assert_eq!(read(&mut log, "entries/1/nobody"), None);
        assert_eq!(read(&mut log, "entries/0/deeper"), None);
        assert_eq!(
            read(&mut log, "entries/from/0/next"),
            Some(Value::Integer(2))
        );
        assert_eq!(
            read(&mut log, "entries/from/0/done"),
            Some(Value::Bool(false))
        );
        assert_eq!(
            read(&mut log, "entries/from/1/items/0/who"),
            Some(Value::from("ada"))
        );
        assert_eq!(read(&mut log, "entries/items/0"), Some(Value::Integer(0)));
        assert_eq!(read(&mut log, "entries/next"), Some(Value::Integer(2)));
        assert_eq!(read(&mut log, "len/deeper"), None);
    }

    #[test]
    fn log_reads_are_consistent() {
        for page_size in [size(1), size(2), DEFAULT_LOG_PAGE_SIZE] {
            let mut log = LogStore::open(MemoryAppendBacking::new())
                .unwrap()
                .with_page_size(page_size);
            structfs_core_store::conformance::check_read_consistency(&mut log, &path!(""), 6);
            for n in 0..3 {
                log.write(&path!("append"), entry(n)).unwrap();
            }
            log.write(
                &path!("append"),
                Record::parsed(Value::Map(
                    [("a-b".to_string(), Value::Array(vec![Value::Null]))].into(),
                )),
            )
            .unwrap();
            structfs_core_store::conformance::check_read_consistency(&mut log, &path!(""), 6);
            structfs_core_store::conformance::check_read_consistency(
                &mut log,
                &path!("entries/from/1"),
                4,
            );
            structfs_core_store::conformance::check_read_consistency(
                &mut log,
                &path!("entries/3"),
                4,
            );
        }
    }

    #[test]
    fn non_append_writes_denied() {
        let mut log = LogStore::open(MemoryAppendBacking::new()).unwrap();
        let err = log.write(&path!("entries/0"), entry(9)).unwrap_err();
        assert!(matches!(err, Error::PermissionDenied { .. }));
    }

    fn nested(depth: usize) -> Value {
        let mut value = Value::from(1i64);
        for _ in 0..depth {
            value = Value::Array(vec![value]);
        }
        value
    }

    /// An entry the bounds reject fails before the file is touched: the log
    /// is unchanged and still accepts appends. Raising the bounds admits it.
    #[test]
    fn limits_bound_appends_and_replay_without_fencing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("bounded.jsonl");
        let backing = |depth| {
            JsonlFileBacking::new(&file).with_limits(Limits::default().with_max_depth(depth))
        };

        let mut log = LogStore::open(backing(4)).unwrap();
        log.write(&path!("append"), entry(1)).unwrap();
        let before = std::fs::read(&file).unwrap();

        assert!(log
            .write(&path!("append"), Record::parsed(nested(10)))
            .is_err());
        assert!(!log.needs_recovery());
        assert_eq!(log.len(), 1);
        assert_eq!(std::fs::read(&file).unwrap(), before);
        log.write(&path!("append"), entry(2)).unwrap();

        let mut raised = LogStore::open(backing(64)).unwrap();
        raised
            .write(&path!("append"), Record::parsed(nested(10)))
            .unwrap();
        // The default-bounded replay of that deeper line needs the raised
        // bounds too.
        assert!(LogStore::open(backing(4)).is_err());
        assert_eq!(LogStore::open(backing(64)).unwrap().len(), 3);
    }

    /// A reader of a log still being written takes its complete lines and
    /// leaves a line still being written out (a writer's own load refuses
    /// it), and never appends.
    #[test]
    fn a_reading_backing_stops_at_the_last_complete_line() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("log.jsonl");
        let mut writer = LogStore::open(JsonlFileBacking::new(&file)).unwrap();
        writer.write(&path!("append"), entry(1)).unwrap();
        writer.write(&path!("append"), entry(2)).unwrap();
        let mut text = std::fs::read(&file).unwrap();
        // Half of a third line, mid-character.
        text.extend_from_slice(
            "[\"structfs-value\",1,\"é"
                .as_bytes()
                .split_last()
                .unwrap()
                .1,
        );
        std::fs::write(&file, &text).unwrap();
        assert!(LogStore::open(JsonlFileBacking::new(&file)).is_err());
        let mut reader = LogStore::open(JsonlFileBacking::reading(&file)).unwrap();
        assert_eq!(reader.len(), 2);
        let refused = reader.write(&path!("append"), entry(3)).unwrap_err();
        assert!(
            matches!(refused, Error::PermissionDenied { .. }),
            "{refused:?}"
        );
        assert_eq!(std::fs::read(&file).unwrap(), text);
        // Nothing written yet reads as an empty log.
        let none = LogStore::open(JsonlFileBacking::reading(dir.path().join("none"))).unwrap();
        assert!(none.is_empty());
    }

    #[test]
    fn appending_null_is_an_argument_error() {
        let mut log = LogStore::open(MemoryAppendBacking::new()).unwrap();
        let err = log
            .write(&path!("append"), Record::parsed(Value::Null))
            .unwrap_err();
        assert!(
            matches!(err, Error::InvalidArgument { .. }),
            "expected InvalidArgument, got {err:?}"
        );
        assert!(log.is_empty());
    }

    #[test]
    fn malformed_indices_are_argument_errors_not_absences() {
        let mut log = LogStore::open(MemoryAppendBacking::new()).unwrap();
        log.write(&path!("append"), entry(1)).unwrap();

        for bad in [
            path!("entries/nope"),
            path!("entries/from/nope"),
            path!("entries/from"),
            // Not canonical: entry 0 and 1 have one address each.
            path!("entries/00"),
            path!("entries/01"),
            path!("entries/from/01"),
            path!("entries/nope/deeper"),
            // Below a page, whichever way it is read, only its keys exist.
            path!("entries/bogus"),
            path!("entries/from/0/bogus"),
            path!("entries/from/0/bogus/deeper"),
        ] {
            let err = log.read(&bad).unwrap_err();
            assert!(
                matches!(err, Error::InvalidArgument { .. }),
                "expected InvalidArgument for {bad}, got {err:?}"
            );
        }

        // Canonical digits past u64 are out of range, and say so.
        for huge in [
            "entries/99999999999999999999",
            "entries/from/99999999999999999999",
        ] {
            let err = log.read(&Path::parse(huge).unwrap()).unwrap_err();
            assert!(
                matches!(&err, Error::InvalidArgument { message } if message.contains("out of range")),
                "{huge}: {err:?}"
            );
        }
        // u64::MAX itself is a valid index and cursor: absent, and past
        // the end.
        assert!(log
            .read(&path!("entries/18446744073709551615"))
            .unwrap()
            .is_none());
        assert!(matches!(
            log.read(&path!("entries/from/18446744073709551615")),
            Err(Error::Conflict { .. })
        ));

        // An index past the end is genuinely absent, not an error.
        assert!(log.read(&path!("entries/9")).unwrap().is_none());
        // Unknown paths are absent too.
        assert!(log.read(&path!("whatever")).unwrap().is_none());
    }

    /// The reason the line format changed: plain JSON cannot carry these.
    #[test]
    fn bytes_and_non_finite_floats_survive_append_and_replay() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("lossless.jsonl");

        let originals = vec![
            Value::Bytes(vec![0, 159, 146, 150]),
            Value::Float(f64::INFINITY),
            Value::Float(f64::NEG_INFINITY),
            Value::Unsigned(u64::MAX),
        ];
        {
            let mut log = LogStore::open(JsonlFileBacking::new(&file)).unwrap();
            for value in &originals {
                log.write(&path!("append"), Record::parsed(value.clone()))
                    .unwrap();
            }
            log.write(&path!("append"), Record::parsed(Value::Float(f64::NAN)))
                .unwrap();
        }

        let mut replayed = LogStore::open(JsonlFileBacking::new(&file)).unwrap();
        assert_eq!(replayed.len(), originals.len() + 1);
        for (i, expected) in originals.iter().enumerate() {
            let path = Path::from_components(vec!["entries".to_string(), i.to_string()]);
            assert_eq!(
                replayed.read(&path).unwrap().unwrap().as_value(),
                Some(expected)
            );
        }
        match replayed
            .read(&path!("entries/4"))
            .unwrap()
            .unwrap()
            .as_value()
        {
            Some(Value::Float(f)) => assert!(f.is_nan()),
            other => panic!("expected a NaN float, got {other:?}"),
        }
    }

    /// Lines written by 0.4 and earlier hold plain JSON; they still replay.
    #[test]
    fn legacy_plain_json_lines_still_replay() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("legacy.jsonl");
        std::fs::write(&file, b"1\n\"second entry\"\n{\"k\":true}\n").unwrap();

        let mut log = LogStore::open(JsonlFileBacking::new(&file)).unwrap();
        assert_eq!(log.len(), 3);
        assert_eq!(
            log.read(&path!("entries/1")).unwrap().unwrap().as_value(),
            Some(&Value::from("second entry"))
        );

        // New entries are appended in the tagged form, beside the old lines.
        log.write(&path!("append"), entry(4)).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert_eq!(text.lines().count(), 4);
        assert_eq!(text.lines().next().unwrap(), "1");
        assert_eq!(
            text.lines().last().unwrap(),
            "[\"structfs-value\",1,[\"int\",\"4\"]]"
        );
    }

    #[test]
    fn jsonl_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ledger.jsonl");

        {
            let mut log = LogStore::open(JsonlFileBacking::new(&file)).unwrap();
            log.write(&path!("append"), entry(1)).unwrap();
            log.write(
                &path!("append"),
                Record::parsed(Value::from("second entry")),
            )
            .unwrap();
        }

        let mut reopened = LogStore::open(JsonlFileBacking::new(&file)).unwrap();
        assert_eq!(reopened.len(), 2);
        assert_eq!(
            reopened
                .read(&path!("entries/1"))
                .unwrap()
                .unwrap()
                .as_value(),
            Some(&Value::from("second entry"))
        );

        // The file really is one document per line, in the tagged form.
        let text = std::fs::read_to_string(&file).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert_eq!(
            text.lines().next().unwrap(),
            "[\"structfs-value\",1,[\"int\",\"1\"]]"
        );
    }

    /// A tagged line is decoded only as tagged: a future version, a damaged
    /// envelope or a line past the limits fails replay with its own codec
    /// kind (and the line number), never loading the envelope as plain data.
    #[test]
    fn replay_errors_keep_their_codec_kind() {
        use structfs_core_store::CodecErrorKind;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("log.jsonl");
        let ok = "[\"structfs-value\",1,[\"int\",\"1\"]]";
        for (line, limits, expected) in [
            (
                "[\"structfs-value\",2,[\"int\",\"1\"]]",
                Limits::default(),
                CodecErrorKind::UnsupportedVersion,
            ),
            (
                "[\"structfs-value\",1,[\"bogus\",\"1\"]]",
                Limits::default(),
                CodecErrorKind::InvalidNode,
            ),
            (
                "[\"structfs-value\",1,[\"array\",[[\"null\"],[\"null\"],[\"null\"]]]]",
                Limits::default().with_max_collection_entries(2),
                CodecErrorKind::ResourceLimit,
            ),
            ("{\"k\": tru}", Limits::default(), CodecErrorKind::Syntax),
        ] {
            std::fs::write(&file, format!("{ok}\n{line}\n")).unwrap();
            let Err(error) = LogStore::open(JsonlFileBacking::new(&file).with_limits(limits))
            else {
                panic!("{line} must not replay");
            };
            match &error {
                Error::Codec { kind, message, .. } => {
                    assert_eq!(*kind, expected, "{line}: {error:?}");
                    assert!(message.contains("line 2"), "{message}");
                }
                other => panic!("{line}: expected a codec error, got {other:?}"),
            }
        }
    }

    #[test]
    fn missing_jsonl_opens_empty() {
        let dir = tempfile::tempdir().unwrap();
        let log = LogStore::open(JsonlFileBacking::new(dir.path().join("nope.jsonl"))).unwrap();
        assert!(log.is_empty());
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    use crate::Durability;
    use structfs_core_store::path;
    #[test]
    fn partial_tail_is_never_silently_adopted_or_extended() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("log");
        let mut backing = JsonlFileBacking::new(&file).with_durability(Durability::Synced);
        backing.append(&Value::Integer(1)).unwrap();
        assert_eq!(backing.load().unwrap(), vec![Value::Integer(1)]);
        for tail in ["2", "{", "\"incomplete"] {
            std::fs::write(&file, format!("1\n{tail}")).unwrap();
            assert!(backing.load().is_err());
            assert!(backing.append(&Value::Null).is_err());
            assert_eq!(
                std::fs::read_to_string(&file).unwrap(),
                format!("1\n{tail}")
            );
        }
    }
    #[test]
    fn ambiguous_append_requires_reconciliation_without_duplicate_retry() {
        struct Ambiguous(Vec<Value>);
        impl AppendBacking for Ambiguous {
            fn load(&mut self) -> Result<Vec<Value>, Error> {
                Ok(self.0.clone())
            }
            fn append(&mut self, v: &Value) -> Result<(), Error> {
                self.0.push(v.clone());
                Err(Error::Io(std::io::Error::other("sync failed")))
            }
        }
        let mut log = LogStore::open(Ambiguous(vec![])).unwrap();
        assert!(log
            .write(&path!("append"), Record::parsed(Value::Integer(1)))
            .is_err());
        assert!(log.is_empty());
        assert!(log.needs_recovery());
        assert!(log
            .write(&path!("append"), Record::parsed(Value::Integer(1)))
            .is_err());
        log.recover().unwrap();
        assert_eq!(log.len(), 1);
    }
}

impl JsonlFileBacking {
    fn append_with(
        &mut self,
        entry: &Value,
        mut before: impl FnMut(WriteStage) -> std::io::Result<()>,
    ) -> Result<(), Error> {
        self.writing = false;
        // Encode first: an entry the limits reject fails before anything on
        // disk is created or opened.
        let line = encode_document(entry, &self.limits)?;
        create_parents(
            &self.path,
            self.durability,
            &mut self.unsynced_parent,
            &mut self.parents_verified,
            &mut before,
        )?;
        // The directory entry changes only when the file is created; an
        // append that creates it must make that entry durable again.
        if std::fs::symlink_metadata(&self.path).is_err() {
            self.entry_synced = false;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&self.path)?;
        use std::io::{Read, Seek, SeekFrom};
        if file.metadata()?.len() > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut last = [0];
            file.read_exact(&mut last)?;
            if last[0] != b'\n' {
                return Err(Error::conflict(
                    "incomplete JSONL tail; explicitly repair before append",
                ));
            }
        }
        // The record and its newline in one write: a crash cannot leave a
        // complete record without its terminator between two writes.
        let mut line = line;
        line.push(b'\n');
        before(WriteStage::Write)?;
        self.writing = true;
        file.write_all(&line)?;
        if self.durability == Durability::Synced {
            before(WriteStage::Sync)?;
            file.sync_all()?;
            // Once per instance (a previous process may have created the
            // file without syncing its entry) and after creating the file;
            // steady-state appends leave the directory unchanged.
            if !self.entry_synced {
                before(WriteStage::DirectorySync)?;
                crate::persist::sync_parent(&self.path)?;
                self.entry_synced = true;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod append_failures {
    use super::*;

    /// As for snapshots: a failed sync of a created directory is retried in
    /// full by the next append.
    #[test]
    fn failed_parent_sync_is_retried_by_the_next_append() {
        let dir = tempfile::tempdir().unwrap();
        let mut backing =
            JsonlFileBacking::new(dir.path().join("x/y/log")).with_durability(Durability::Synced);
        // Isolate the newly created directories from the one-time chain sync.
        backing.parents_verified = true;
        assert!(backing
            .append_with(&Value::Integer(1), |stage| {
                if stage == WriteStage::ParentSync {
                    Err(std::io::Error::other("injected"))
                } else {
                    Ok(())
                }
            })
            .is_err());
        assert!(!backing.last_failure_ambiguous());
        assert_eq!(backing.unsynced_parent, Some(dir.path().join("x")));
        let mut retry = Vec::new();
        backing
            .append_with(&Value::Integer(1), |stage| {
                retry.push(stage);
                Ok(())
            })
            .unwrap();
        assert_eq!(
            retry
                .iter()
                .filter(|s| **s == WriteStage::ParentSync)
                .count(),
            2,
            "{retry:?}"
        );
        assert_eq!(backing.unsynced_parent, None);
        assert_eq!(backing.load().unwrap(), vec![Value::Integer(1)]);
    }

    /// An unreadable (0311) pre-existing ancestor is skipped by the
    /// best-effort chain sync; appends still succeed and replay.
    #[cfg(unix)]
    #[test]
    fn unreadable_existing_ancestor_does_not_block_synced_appends() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir_all(locked.join("inner")).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o311)).unwrap();
        let enforced = std::fs::File::open(&locked).is_err();
        let file = locked.join("inner/new/log.jsonl");
        let result = (|| {
            let mut backing = JsonlFileBacking::new(&file).with_durability(Durability::Synced);
            backing.append(&Value::Integer(1))?;
            backing.append(&Value::Integer(2))?;
            backing.load()
        })();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        if !enforced {
            return; // running as root: permissions are not enforced
        }
        assert_eq!(result.unwrap(), vec![Value::Integer(1), Value::Integer(2)]);
    }

    /// A fresh Synced log syncs the file's whole (pre-existing) ancestor
    /// chain on its first append, and not on later ones.
    #[test]
    fn a_fresh_log_syncs_the_existing_ancestor_chain_once() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("log");
        let expected = crate::persist::parent(&file)
            .ancestors()
            .filter(|a| !a.as_os_str().is_empty() && a.parent().is_some())
            .count();
        let mut backing = JsonlFileBacking::new(&file).with_durability(Durability::Synced);
        for (n, syncs) in [(1, expected), (2, 0)] {
            let mut stages = Vec::new();
            backing
                .append_with(&Value::Integer(n), |stage| {
                    stages.push(stage);
                    Ok(())
                })
                .unwrap();
            let count = stages
                .iter()
                .filter(|s| **s == WriteStage::ParentSync)
                .count();
            assert_eq!(count, syncs, "append {n}: {stages:?}");
        }
    }
    /// The log file's directory entry is synced once per instance and
    /// after the append that creates the file, not on every append.
    #[test]
    fn the_directory_entry_is_synced_only_when_it_may_have_changed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("log");
        let directory_syncs = |backing: &mut JsonlFileBacking, n: i64| {
            let mut stages = Vec::new();
            backing
                .append_with(&Value::Integer(n), |stage| {
                    stages.push(stage);
                    Ok(())
                })
                .unwrap();
            stages
                .iter()
                .filter(|s| **s == WriteStage::DirectorySync)
                .count()
        };
        let mut backing = JsonlFileBacking::new(&file).with_durability(Durability::Synced);
        assert_eq!(directory_syncs(&mut backing, 1), 1, "creating the file");
        assert_eq!(directory_syncs(&mut backing, 2), 0, "steady state");
        // A new instance cannot know a previous one synced the entry.
        let mut reopened = JsonlFileBacking::new(&file).with_durability(Durability::Synced);
        assert_eq!(directory_syncs(&mut reopened, 3), 1, "first append");
        assert_eq!(directory_syncs(&mut reopened, 4), 0, "steady state");
        // Recreating the file changes the entry again.
        std::fs::remove_file(&file).unwrap();
        assert_eq!(directory_syncs(&mut reopened, 5), 1, "recreated");
        assert_eq!(reopened.load().unwrap(), vec![Value::Integer(5)]);
        // Every record ends with its newline.
        assert!(std::fs::read_to_string(&file).unwrap().ends_with('\n'));
    }

    #[test]
    fn write_and_sync_errors_expose_the_actual_reopen_boundary() {
        for stage in [
            WriteStage::Write,
            WriteStage::Sync,
            WriteStage::DirectorySync,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut backing =
                JsonlFileBacking::new(dir.path().join("log")).with_durability(Durability::Synced);
            let mut order = Vec::new();
            assert!(backing
                .append_with(&Value::Integer(1), |point| {
                    order.push(point);
                    if point == stage {
                        Err(std::io::Error::other("injected"))
                    } else {
                        Ok(())
                    }
                })
                .is_err());
            assert_eq!(order.last(), Some(&stage));
            assert_eq!(
                backing.last_failure_ambiguous(),
                stage != WriteStage::Write,
                "ambiguity at {stage:?}"
            );
            assert_eq!(
                backing.load().unwrap().len(),
                if stage == WriteStage::Write { 0 } else { 1 }
            );
        }
    }
}
