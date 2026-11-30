# structfs-json-store

Durable StructFS stores: a whole-file snapshot and an append-only log.

The in-memory semantics come from `structfs_core_store::MemoryStore`. This
crate adds *where the bytes live* and *when a write is acknowledged* — not new
store conventions.

| Type | Shape | Use |
|------|-------|-----|
| `BackedStore<B: Backing>` | Tree, rewritten whole on every write | Config, small state |
| `LogStore<B: AppendBacking>` | Append-only sequence | Ledgers, journals, transcripts |

Each is generic over its persistence trait, so the medium is swappable:

```rust
pub trait Backing: Send + Sync {
    fn load(&mut self) -> Result<Option<Value>, Error>;
    fn save(&mut self, root: &Value) -> Result<(), Error>;
    /// Whether the last failed save may have changed storage (default: true).
    fn last_failure_ambiguous(&self) -> bool { true }
}

pub trait AppendBacking: Send + Sync {
    fn load(&mut self) -> Result<Vec<Value>, Error>;
    fn append(&mut self, entry: &Value) -> Result<(), Error>;
    /// Whether the last failed append may have changed storage (default: true).
    fn last_failure_ambiguous(&self) -> bool { true }
}
```

Implementations shipped here: `JsonFileBacking` (a snapshot file),
`JsonlFileBacking` (a log file) and `MemoryAppendBacking` (an ephemeral log,
and the test double). Every item is at the crate root
(`structfs_json_store::LogStore`); there are no public modules.

## Snapshots

```rust
use structfs_json_store::{BackedStore, Durability, JsonFileBacking};
use structfs_core_store::{path, Reader, Record, Value, Writer};

let mut store = BackedStore::open(
    JsonFileBacking::new("config.json").with_durability(Durability::Synced),
)?;
store.write(&path!("server/port"), Record::parsed(Value::from(8080i64)))?;
let port = store.read(&path!("server/port"))?.unwrap();
```

`BackedStore::root() -> Option<&Value>` borrows the in-memory tree; `None` is
an empty store.

## Append-only logs

`LogStore` serves a log as a store. Everything but `append` is read-only:

| Path | Operation | Result |
|------|-----------|--------|
| `write append <value>` | Append an entry | Returns `entries/{n}` |
| `write append null` | — | `InvalidArgument` (see below) |
| `write <anything else>` | — | `PermissionDenied` |
| `read ` (root) | What the log holds | `{"len": n, "entries": {"path": "entries"}}` |
| `read len` | Entry count | `Value::Integer` |
| `read entries` | The first page | Same as `entries/from/0` |
| `read entries/{n}` | One entry | The entry, or `None` past the end |
| `read entries/{n}/{rest}` | Inside one entry | The value at `rest`, or `None` |
| `read entries/from/{n}` | One page from a cursor | `{items, next, done}`; `Conflict` when `n > len` |
| `read entries/from/{n}/{rest}` | Inside a page | `items/0`, `next`, `done`, … |
| `read entries/{x}`, `entries/from/{x}` | `{x}` not a canonical index (`05`, `nope`) | `InvalidArgument` |

Every listed key reads back at its path, and each entry has exactly one
address (`entries/5`, never `entries/05`).

```rust
use structfs_json_store::{JsonlFileBacking, LogStore};
use structfs_core_store::{path, Reader, Record, Value, Writer};

let mut log = LogStore::open(JsonlFileBacking::new("ledger.jsonl"))?;
let at = log.write(&path!("append"), Record::parsed(Value::from("started")))?;
// at == entries/0
let page = log.read(&path!("entries/from/0"))?.unwrap();
// {"items": ["started"], "next": 1, "done": false}
```

A page is the shared StructFS page form `{items, next, done}`: at most
`page_size()` entries (`DEFAULT_LOG_PAGE_SIZE`, 256, unless set with
`LogStore::with_page_size(NonZeroUsize)`), `next` the cursor just after them.
A log is live, so `done` is always `false`; a page shorter than the page size
means the reader has caught up for now. To follow a log, keep reading from the
last `next`. To drain one with no concurrent writer, read `entries/from/{next}`
until `items` is empty; to drain a live log in bounded time, read `len` first
and stop once `next >= len`. Entries never move, so no entry is skipped or
repeated however appends interleave. A cursor equal to `len` reads the empty,
caught-up page; a cursor past the end (`> len`) is `Conflict`, never clamped,
so a reader ahead of the log is not moved backwards.

**Writing `Null` to `append` is rejected.** It is the one place in this crate
where `Null` does not mean deletion: an append-only log has nothing to delete,
and a stored `Null` entry would read back indistinguishably from an absent one.

## File acknowledgement and failed writes

`JsonFileBacking` and `JsonlFileBacking` default to `Durability::Buffered`: an
acknowledgement means OS writes completed, not power-loss durability. Select
`with_durability(Durability::Synced)` to synchronize file contents and the parent
directory before acknowledgement (a log's parent directory once per backing
instance and after the append that creates the file, the only times its entry
changes; each log record and its newline go out in one write). Both modes create missing parent directories;
Synced mode also makes the route to the file durable: directories the backing
creates are synchronized strictly (a failed sync fails the write and is retried
in full by the next one), and the first write through each backing instance
synchronizes the file's pre-existing ancestor chain once, best effort, since a
directory found existing may have been created by a process that crashed
before syncing it. Ancestors this process may not open or sync (traversable
but unreadable directories, read-only or sync-less filesystems) are skipped. Synced mode requires
filesystem support for these operations. Use one serialized writer.

A `JsonFileBacking` save writes a sibling temp file and renames it over the
target. The replacement keeps an existing file's permissions (a new file is
created owner-only, `0600` on Unix), and a path that is a symlink to an
existing file has its target replaced, so the link survives.

`BackedStore` and `LogStore` publish memory only after backing acknowledgement.
A backing error leaves the previous memory state readable. Only a failure that
may already have touched disk (`last_failure_ambiguous()`) fences further
writes; failures before that point (limits, encoding, temp file, a rejected
partial tail) leave the store writable. `needs_recovery()` reports the fence.
`recover()` explicitly reloads disk; it may adopt an unacknowledged write. Do
not blindly retry non-idempotent appends. The log file requires
newline-terminated records and rejects incomplete tails rather than silently
truncating them.

## On-disk format

Both file backings write **StructFS Value JSON v1** — the
`["structfs-value",1,…]` envelope from `structfs_serde_store::ValueJsonCodec` —
a whole document for a snapshot, one per line for a log.

Before 0.5 they wrote plain `serde_json`, which silently turns `Value::Bytes`
into an array of numbers and NaN/±inf into `null`. Reads accept both, and
decide which from the document itself: a JSON array whose first element decodes
to the string `structfs-value` (any escaped spelling) is the tagged form and is
decoded only as tagged; anything else is legacy plain JSON and is decoded only
as that. A leading UTF-8 BOM is ignored. There is no fallback between them, so
a file from a newer release fails with `UnsupportedVersion`, a tagged file past
tightened limits with `ResourceLimit`, and a damaged envelope with its own
codec error — instead of loading the envelope as data and saving that back over
the file. A pre-0.5 plain array that happens to start with the tag string
cannot be loaded; the error says so, and such a file must be rewritten in the
tagged form. Errors keep their `CodecErrorKind` and name the file (and, for a
log, the line). Writes are always tagged, so **a file this version has written
cannot be read back by 0.4**.

Loads **and saves** are bounded by the backing's `Limits` —
`Limits::default()` (16 MiB, depth 64, 65536 entries per collection) unless set
with `JsonFileBacking::with_limits` / `JsonlFileBacking::with_limits`. A save or
append the bounds reject fails before the file is touched, so the store stays
writable and unchanged (`Backing::last_failure_ambiguous` /
`AppendBacking::last_failure_ambiguous` tell the store whether a failure needs
`recover()`). The tagged form carries at most 84 levels of nesting whatever the
limits; a deeper legacy file loads, but cannot be saved again.
