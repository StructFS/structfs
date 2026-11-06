# Migrating to 0.5

This guide covers upgrading from 0.4.0 to **0.5.0** (not yet published), and
`namecode` from 0.1.1 to **0.2.0**. 0.5 is a breaking cleanup of the 0.4
surface, driven by the
[2026-09-17 code audit](code-audit-2026-09-17.md). The
[CHANGELOG](../CHANGELOG.md) lists every change; this guide covers what callers
must edit. Most changes are mechanical renames that the compiler points at.

## Facade features and modules

Each item now has exactly one path. Feature-gated items live only in their
module, and module names no longer shadow common crates under `use structfs::*`.

| 0.4 feature / path | 0.5 feature / path |
| --- | --- |
| `serde`, `structfs::serde::X`, `structfs::X` | `typed`, `structfs::typed::X` |
| `json`, `structfs::json::{in_memory, value_utils, InMemoryStore}`, `structfs::InMemoryStore` | all removed; use `structfs::MemoryStore`. The durable stores are the new `persist` feature, `structfs::persist::X` |
| `http`, `structfs::http::X` | `net` (schema, portable) or `net-blocking` (stores), `structfs::net::X` |
| `http-streaming`, `structfs::{sse, streaming}` | `net-streaming`, `structfs::net::{sse, streaming}` (`sse` needs only `net`) |
| `sys`, `structfs::sys::X`, `structfs::SysStore` | `os`, `structfs::os::X` |
| `structfs::{LLPath, LLReader, ...}` | `structfs::ll::{...}` |
| `structfs::{PathPattern, matches_prefix_suffix}` | `structfs::pattern::{...}` |
| `structfs::{mount_store, overlay_store, path_trie}` modules | items at the root |
| `structfs::MountConfig` | `structfs_repl::MountConfig` |
| (none; handles were only reachable as `structfs-handles`) | `service` feature (portable), `structfs::service::handles::X` |
| `service`, `structfs::service::X` | `service-runtime` (native), `structfs::service::X` |
| `profiles`, `structfs::profiles::X` | `state`, `structfs::state::profiles::X` |

Feature implications changed too. `http-streaming` implied the blocking stores;
`net-streaming` implies only `net` and `async`, so add `net-blocking` if you
also use the brokers or `HttpClientStore`. `http` and `state` implied `serde`;
`net` and `state` no longer imply `typed`, so enable `typed` explicitly if you
use `structfs::typed`. `persist` still implies `typed`.

## Core store

- Match `Error::InvalidArgument` for requests malformed whatever the store
  holds (a zero page limit, a malformed config, a `_N_` component that spells
  no key, a reserved mount name), and `Error::Conflict` for requests that do
  not fit the current state (a page cursor past the end of the listing, a
  child set on a scalar, an array index out of bounds, a name already taken,
  a redirect cycle). Some of these were `Conflict`, `Error::Store` or
  `PathError::InvalidPath` in 0.4; `PathError::InvalidPath` is gone.
- Array elements have one address and keep it. `items/01` addresses nothing
  (0.4 read element 1 there, and a write to `items/00` overwrote element 0).
  Writing `Null` to an array element deletes it only if it is the last
  element; otherwise it is `Conflict` (0.4 removed it and shifted every later
  element down one index). To drop an inner element, read the array, remove
  it, and write the whole array back.
- `OverlayStore::{mount, mount_boxed}` return `Result<Option<StoreBox>, Error>`
  and `add_redirect` returns `Result<(), Error>`: add `?` (or `.unwrap()` on a
  fresh overlay). A store and a redirect at the same path, or two redirects,
  are `Conflict` instead of silently replacing each other, and `unmount` no
  longer removes a redirect. Reads of a path with mounts beneath it now list
  each mount point as `{"path": "<mount point>"}` (a `Reference`, relative to
  the overlay) in place of whatever the parent store had under that name; a
  mount point reads as `{}` rather than `None` when its store is empty, and a
  path with only mounts beneath it reads as a map of references rather than
  `NoRoute`. Redirects beneath a path are settled the same way: listed as a
  `Reference` when the redirect reads as present, removed from the parent
  store's listing when it does not. These route links are always
  overlay-relative (a store's own Reference under that name keeps only its
  type), so check them with `link_base` `""`; in the REPL, `ctx/help` topic
  links read `{"path": "ctx/help/{topic}"}`. A raw record at a path with routes
  beneath is `UnsupportedFormat`. A store cannot be mounted beneath a
  `WriteOnly` redirect (nor such a redirect added above a store), a redirect
  into its own subtree (`a` → `a/b`) is `InvalidArgument`, and resolution
  stops with `Conflict` after `MAX_REDIRECT_HOPS`. References returned by a
  mounted store are not rebased: check nested minting stores with their own
  `link_base`. `StoreBox` is `Box<dyn Store>`.
- `MountStore` refuses names in `ctx/mounts` or beneath `ctx/help`
  (`InvalidArgument`); mount such stores elsewhere. Reading the root or `ctx`
  of a `MountStore` lists `ctx`/`mounts`. `ctx/mounts/ctx/sys/type` now reads
  the config's `type` (0.5 pre-release: `None`). A `ctx/mounts/a/b/c` write
  is refused whenever a shorter prefix (`a/b` as well as `a`) is mounted.
- `ChildNames` reads `{offset}/{limit}/{target}` with the target as **one**
  component: `ChildNames::address(offset, limit, &target)`, i.e.
  `PathComponent::encode(&target.to_string())` (a single-component target is
  unchanged: `0/10/users`). Read the page's fields beneath it
  (`0/10/users/names`). `{offset}/{limit}` alone (the root) is
  `InvalidArgument`; use `address(.., &Path::parse("")?)`. Offsets and limits
  must be canonical decimals.
- `Masked` now redacts ancestors' reads too (the masked node appears as the
  mask), and paths beneath a masked node read the mask's own subtree (`None`
  for the default string mask) instead of the mask. It is a read-side
  redaction boundary for the paths it matches, and only those: a node the
  inner store also serves under another path (an overlay redirect alias,
  `MountStore`'s `ctx/help/<name>` → `<name>/docs`) is unmasked there, so add
  a pattern per path or wrap the owning store in `Masked` before mounting it.
  A store that returns raw records above a masked path must parse them
  first (`UnsupportedFormat`).
- `Cascade`: after any write at `p` the fallback is hidden at and beneath
  `p`, so `Null` deletes. Code that relied on a `Null` write "resetting to
  the default" must now write the default value instead. A `Null` write to
  an element of the shown array other than the last is `Conflict`. The
  sync `Writer` now needs the fallback to be a `Reader` and the primary a
  `Store`.
- `Reference::from_value` returns `None` for maps with entries beside `path`
  and `type` (they are data); `Reference::is_reference` is removed (use
  `from_value(v).is_some()`).
- `structfs_core_store::path_trie::{PathTrie, PathTrieIter}` are
  `structfs_core_store::{PathTrie, PathTrieIter}`; `overlay_store::Store` is
  gone (use `structfs_core_store::Store`); `Path::validate_component` is
  private (use `PathComponent::try_new`).
- `SharedReader::read` is `read_shared`; `SharedWriter::write` is
  `write_shared`.
- `OnlyReadable::new(s)` becomes `ReadOnly::new(s)` (writes now fail with
  `PermissionDenied`). `OnlyWritable` has no direct replacement: write a small
  wrapper, or mount the store and reach it through
  `OverlayStore::add_redirect(from, to, RedirectMode::WriteOnly, None)`, whose
  reads fail with `PermissionDenied` rather than returning `Ok(None)`.
  `SubStoreView::new(s, prefix)` becomes `Rooted::new(prefix, s)` — the
  argument order is swapped.
- `OverlayStore`: `add_layer(p, s)` → `mount(p, s)`;
  `add_read_only_layer(p, r)` → `mount(p, ReadOnly::new(r))`;
  `remove_layer` → `unmount`; `layer_count` → `store_count`.
  `add_write_only_layer` (see `OnlyWritable` above), `unmount_subtree`,
  `has_route`, `route_count` and `mounts` are removed, and `RouteTarget` is
  crate-private. `overlay_store::Store` is gone; use `structfs::Store`.
- A custom `StoreFactory` declares `type Config` and implements
  `config_from_value`/`config_to_value`; `create` takes `&Self::Config`.
- `MountStore::mount` rejects an existing name (after path normalization) with
  `Conflict` instead of replacing it; unmount first. `unmount` of a missing name
  is `NotFound`. `MountStore::list_mounts` returns
  `Vec<(String, Option<F::Config>)>`; `MountInfo` is gone.
- `LazyRecord::into_record` still returns `Record`; the state it could not
  convert (neither bytes nor a value) no longer exists.
- `Format`'s field is private: replace `Format(cow)` literals with the
  constants, `Format::new(s)`, `Format::from_static(s)` or `From`, and
  `format.0` with `format.as_str()`.
  `PathPattern`, `RedirectMode` and `CodecOperation` are `#[non_exhaustive]` too;
  add a wildcard arm to exhaustive matches.
- `PathComponent::encode` passes numeric strings through. Names written by 0.4
  as `_N_42` still decode to `"42"`; to migrate, list children, `decode` each,
  and rename to `PathComponent::encode(&decoded)` where they differ.

## Serde and persistence

- `Profile` is `CodecProfile`. `ValueCodec::canonical()` returns `Result`, and
  the `require_canonical` field is private: set it with `canonical()`, read it
  with `requires_canonical()`.
- `write_as*` is `write_typed*`; `read_json*`/`write_json*` are removed. For a
  `serde_json::Value`, `read_typed::<serde_json::Value>(path)` works on stores
  that return parsed records (it is parsed-only); for stores that may return
  raw bytes use `read_as::<serde_json::Value>(path, Arc::new(JsonCodec))`, or
  convert a `Value` with `value_to_json`. Pass codecs as `Arc<dyn Codec>`.
- serde-store no longer re-exports `PathError`, `Store`, `AsyncStore`,
  `DetachedStore`, `SyncToAsync`, `SyncToAsyncLL`, `AsyncLLReader`,
  `AsyncLLWriter`, `AsyncLLStore`, `AsyncCoreToLL` or `AsyncLLToCore`; import
  them from `structfs-core-store` (the last two are removed outright).
- Build `Limits` with `Limits::default().with_max_depth(n)` and friends.
- `InMemoryStore` and `value_utils` are removed; use `MemoryStore` and
  `Value::{get, set}`. `BackedStore::root()` returns `Option<&Value>`.
- File backings write the tagged Value JSON v1 envelope. 0.5 reads 0.4 files;
  0.4 silently misreads files 0.5 has written (it parses the
  `["structfs-value",1,…]` envelope as a plain 3-element array), so do not
  roll back a data directory to 0.4. Raise limits for large legacy files with
  `JsonFileBacking::new(path).with_limits(limits)`.
- `LogStore` rejects appending Null with `InvalidArgument`.
- A tagged file (or log line) that fails to decode is now an error carrying
  its real `CodecErrorKind` (`UnsupportedVersion`, `ResourceLimit`, …); 0.4
  semantics silently reloaded it as plain JSON. Fix or move such files rather
  than relying on the old fallback. Errors name the file (and, for a log,
  the line).
- **Legacy corner case:** a 0.4 plain-JSON file (or log line) whose whole
  document is an array beginning with the string `"structfs-value"` — e.g.
  `["structfs-value", "hello"]` — is now read as an envelope and fails to
  load, with an error saying it is not valid Value JSON v1. 0.5 cannot load
  it as plain data; rewrite it in the tagged form (for the example,
  `["structfs-value",1,["array",[["string","structfs-value"],["string","hello"]]]]`)
  before upgrading. Escaped spellings of the tag (`"structfs-value"`)
  count as the tag, and a leading UTF-8 BOM is ignored.
- `LogStore` reads changed shape:

  | 0.4 read | 0.5 read |
  | --- | --- |
  | `read ""` → every entry as an array | `{"len": n, "entries": {"path": "entries"}}`; page `entries/from/{n}` instead |
  | `entries/from/{n}` → `{items: <whole tail>, next: len, status: "open"}` | `{items: <at most page_size>, next: <after them>, done: false}` |
  | `entries/05` → entry 5 | `InvalidArgument`; use `entries/5` |
  | `entries/from/0/bogus` → `None` | `InvalidArgument` (a page has only `items`, `next`, `done`) |

  A consumer that read the whole log at once loops: start at cursor 0, read
  `entries/from/{cursor}`, take `items`, set `cursor = next`, and stop when
  `items` is empty. If a writer may be appending meanwhile, that loop may
  never end; for a bounded drain read `len` first and stop once
  `next >= len` instead (later appends may appear on the last page; nothing
  is skipped or repeated). `done` is always `false` (a log can always grow);
  do not wait for it. `LogStore::with_page_size(NonZeroUsize)` changes the
  page bound (default `DEFAULT_LOG_PAGE_SIZE`, 256, a `NonZeroUsize`).
- `structfs_json_store::{append_log, persist}::X` paths are gone; use
  `structfs_json_store::X`.
- `JsonFileBacking`/`JsonlFileBacking` with `Durability::Synced` now create
  missing parent directories instead of failing.
- `json_to_value(json)` returns `Result`; add `?`. Both it and
  `value_to_json` take `Limits::default()`; use `json_to_value_with_limits` /
  `value_to_json_with_limits` for other bounds.
- `ValueCodec`'s `profile` and `limits` fields are private: `codec.profile`
  is `codec.profile()`, `codec.limits` is `codec.limits()`.
- Typed reads and writes convert under `Limits::default()` even when the
  codec has raised limits; call the `_with_limits` variant
  (`read_as_with_limits(path, codec, &limits)`, `read_typed_with_limits`,
  `write_typed_with_limits`, and the `_async_`/`_detached_` forms) to raise
  them.
- namecode 0.2.0 (MSRV 1.96): `encode` is not idempotent, so never re-encode an
  encoded name; use `encode_forced` when a guaranteed `_N_` form is needed.
  `decode` is strict: it rejects uppercase digits and any non-canonical input
  (`DecodeError::NonCanonical`) that namecode 0.1.1 (used by 0.4) accepted.
  The `namecode decode` CLI answers a passthrough identifier with itself;
  scripts that relied on it failing for non-encoded input pass `--strict`
  (accepted in any position). The CLI now parses options: any other argument
  starting with `--` is a usage error (exit 2), where 0.1.1 encoded or decoded
  it as an input. To pass an input that starts with `--`, put `--` before it
  (`namecode encode -- --flag`); everything after `--` is an input.

## Handles, service, state, profiles

### Merged crates

`structfs-handles` is now the `handles` module of `structfs-service`, and
`structfs-profiles` the `profiles` module of `structfs-state`. Both crates
stop at their last published version, 0.4.0. Replace the dependencies:

```toml
# 0.4
structfs-handles = "0.4.0"                                   # portable use
structfs-profiles = { version = "0.4.0", default-features = false }
# 0.5
structfs-service = { version = "0.5.0", default-features = false }   # portable (was handles)
structfs-service = "0.5.0"              # native: default `runtime` feature
structfs-state = { version = "0.5.0", default-features = false }     # schemas (was profiles)
structfs-state = "0.5.0"                # provider and profile host: default `runtime`
```

| 0.4 path | 0.5 path |
| --- | --- |
| `structfs_handles::CancelToken` (and 0.4's `structfs_service::CancelToken`) | `structfs_service::handles::CancelToken` |
| `structfs_handles::Cancelled` | `structfs_service::handles::Cancelled` |
| `structfs_handles::Gate` | `structfs_service::handles::Gate` |
| `structfs_handles::DuplexStream` | `structfs_service::handles::DuplexStream` |
| `structfs_handles::StreamReadiness` | `structfs_service::handles::StreamReadiness` |
| `structfs_handles::StreamStore` | `structfs_service::handles::StreamStore` |
| `structfs_handles::HandleStore` | `structfs_service::handles::HandleStore` |
| `structfs_handles::HandleProtocol` | `structfs_service::handles::HandleProtocol` (new `open` signature, below) |
| `structfs_handles::HandleCx` | `structfs_service::handles::HandleCx` |
| `structfs_handles::conformance::X` | `structfs_service::handles::conformance::X` (the individual checks take a mint path) |
| `structfs_handles::{Error, Path, Record, Value, Detached*}` re-exports | `structfs_core_store::X` |
| (none) | `structfs_service::handles::{HandleConfig, Opened, Principal, OwnerKey, Caller, JoinReport, outstanding_listing}` |
| `structfs_service::{SupervisedProtocol, SupervisedHandle}` | removed: `HandleStore::with_config(p, HandleConfig::default().with_owner(owner).with_cleanup_timeout(t))` |
| `OwnerHandle::open(bytes, opener)`, `OwnedResource` | removed: a `HandleProtocol` whose `open` calls `cx.admit(bytes)` before its effect, served by `HandleStore::with_config(p, HandleConfig::default().with_owner(owner))`; the opener's release callback becomes the protocol's `close` + `join` (below) |
| `Principal::with_owner(u64)`, `Principal::owner() -> Option<u64>` | `with_owner(OwnerKey)` (from `OwnerHandle::key()`), `owner() -> Option<OwnerKey>` |
| `structfs_service::TailRead` | `structfs_service::Page<Vec<u8>>` |
| `structfs_profiles::{Profile, Implementation, Declaration}` | `structfs_state::profiles::{Profile, Implementation, Declaration}` |
| `structfs_profiles::{Input, InputEnvelope, SessionStatus}` | `structfs_state::profiles::{Input, InputEnvelope, SessionStatus}` |
| `structfs_profiles::{Phase, OperationStatus}` | `structfs_state::profiles::{Phase, OperationStatus}` |
| `structfs_profiles::{Durability, CommitAck, Approval, ProcessRequest}` | `structfs_state::profiles::{Durability, CommitAck, Approval, ProcessRequest}` |
| `structfs_profiles::{Profiled, HeadlessHost, Session, OperationHandle}` (`host` feature) | `structfs_state::profiles::{Profiled, HeadlessHost, Session, OperationHandle}` (`runtime` feature, default) |
| `structfs_state::ChangePage { items, next, done }` | `structfs_state::ChangePage` = `Page<Change, Token>` (same fields) |
| `structfs_state::SnapshotPage { token, items, next, done }` | `SnapshotPage { token, page: Page<Node> }`: read `page.page.items`, `page.page.next`, `page.page.done` |
| featherweight-guest `profiles` feature, `featherweight_guest::profiles` | `state` feature; `featherweight_guest::profiles` (= `structfs_state::profiles`) |
| facade `handles`, `structfs::handles::X` | facade `service`, `structfs::service::handles::X` |
| facade `service` | facade `service-runtime` (portable `service` holds only handles and `Page`) |
| facade `profiles`, `structfs::profiles::X` | facade `state`, `structfs::state::profiles::X` |

`Profiled` did not move into `structfs-service`: it validates `Declaration`s,
which live in `structfs-state`, and service does not depend on state.

### Handle protocols

`HandleProtocol::open` is asynchronous, gets the caller, and can answer with a
typed fault instead of an error:

```rust
// 0.4
fn open(&self, cx: HandleCx, request: Value) -> Result<Self::Handle, Error>;
// 0.5
fn open(&self, cx: HandleCx, request: Value) -> DetachedFuture<Opened<Self::Handle>>;
//   Box::pin(async move { Ok(Opened::Handle(handle)) })
//   Box::pin(async move { Ok(Opened::Fault(value)) })   // readable at the returned path
```

`cx.caller` names the `Principal` (and, with `runtime`, `cx.caller.call()` is
the `CallContext`: owner, deadline, cancellation); `cx.admit(bytes)` takes the
handle's budget slot and owner registration at your commit point (otherwise the
store admits when `open` returns). The open runs when the mint future is
polled, not when `write_detached` is called.

`close_wait`/`close_complete` are gone. Put the "wait for the producer" half of
cleanup in `HandleProtocol::join`. A store configured `with_owner` (or reached
by an owner-bound caller) registers `close` + `join` with that owner, which is
what `SupervisedProtocol` did; without an owner the release future awaits
`join` and the entry is removed immediately. `HandleStore` confines handles to
the principal that opened them: the detached store traits act as
`Principal::ANONYMOUS`; use `read_as`/`write_as` with a `Caller` to name one.
Budgets, faults, random ids, ageing and supervision come from `HandleConfig`.
Random ids come from the OS CSPRNG (`getrandom`); on `wasm32-unknown-unknown`
a store configured `with_random_ids` refuses to open handles, because that
target has no randomness source without embedder configuration. Opens
abandoned after `cx.admit` under an owner are finished by the owner, which
then closes and joins the handle; before admission, or without an owner, an
abandoned open future is simply dropped — so do the work that needs cleanup
inside the future, after `admit`.

This is the one owner-supervised asynchronous open; `OwnerHandle::open` and
`OwnedResource` are gone. Port an opener like this:

```rust
// 0.4 / early 0.5
let resource = owner.open(64, |_cancel| async move {
    let value = start_remote().await?;
    Ok((value, move || async move { stop_remote().await }))
}).await?;
// 0.5
impl HandleProtocol for Remote {
    type Handle = Started;
    fn open(&self, cx: HandleCx, _: Value) -> DetachedFuture<Opened<Started>> {
        Box::pin(async move {
            cx.admit(64)?;                              // registers cleanup first
            Ok(Opened::Handle(start_remote().await?))
        })
    }
    fn close(&self, h: Arc<Started>) { h.request_stop() }      // must not block
    fn join(&self, h: Arc<Started>) -> DetachedFuture<()> { Box::pin(h.stopped()) }
    // read / write serve the handle's sub-paths
}
let store = HandleStore::with_config(Remote, HandleConfig::default().with_owner(owner));
let handle = store.clone().write_detached(&path!(""), Record::parsed(Value::Null)).await?;
```

Budgets count per **scope** (a `Principal`'s scope, such as a state view),
shared by every owner in it; visibility and release stay per principal. A
scope over `faults` drops its own oldest fault, and a store over `max_faults`
drops the oldest fault of the scope holding the most (never from a scope
holding fewer than the inserting scope; the inserter's own on a tie).
`HandleConfig::default()`
is bounded (`DEFAULT_HANDLES` 64 and `DEFAULT_FAULTS` 64 per scope,
`DEFAULT_MAX_HANDLES` 1024 and `DEFAULT_MAX_FAULTS` 256 per store); a store that
relied on unbounded handles must set `with_handles`/`with_max_handles`
explicitly (`usize::MAX` lifts a bound).

Reading the root or `outstanding` returns `{"items": [Reference, …]}` (each a
`{"path": "outstanding/{id}", "type": …}` link typed by
`HandleProtocol::handle_type`, default `"handle"`), not bare path strings, and
`items/…` beneath either reads back. Under `outstanding`, a name that is not a
canonical id (`abc`, `05`) is `InvalidArgument`. A fault's sub-paths navigate
its value instead of returning the whole fault. A protocol's read of the handle
itself (`sub` empty) must answer `Some` for a live handle: the listing links
to it.

`HandleStore::join(timeout)` closes the store and then waits for the joins of
unsupervised handles nobody else awaited (handles the store closed itself,
releases whose future was dropped, and opens still in progress, including
joins deferred while it waits), returning a `JoinReport { remaining,
failures }`; `remaining` counts unfinished joins and opens. Call it on
shutdown of a store without an owner; supervised cleanup is joined through the
owner as before. A deferred join may first be polled once, with a no-op
waker, on the thread that closed its handle — never outside a Tokio runtime —
so a protocol's `join` future must tolerate being polled on whatever runtime
thread closed the handle.

### State wire changes

A state view's outstanding handles are a `HandleStore`:

| 0.4 | 0.5 |
| --- | --- |
| released/unknown/foreign `outstanding/{id}` reads `Reply::Error(Closed)` | reads absent (`None`); `StateClient` and the guest SDK still return `Fault::Closed` |
| release: write Null to `outstanding/{id}/release` | write Null to `outstanding/{id}` (the old path still accepts Null; any other value is `InvalidArgument`) |
| non-Null write to `outstanding/{id}` | `Conflict` |
| read `outstanding` | lists the view's live handles as `{"items": [{"path": "outstanding/{id}", "type": …}, …]}` (`Reference`s typed `state-handle`) |
| read a root `Capabilities` field (`version`), or `operations` | the field; `operations` reads as its write schema (both were `PermissionDenied`) |
| read `outstanding/{id}/status` (any reply field) | the field (was `NotFound`) |
| read any other unknown view path | absent (was `PermissionDenied`) |
| `snapshot/05`, `changes/007` | `InvalidArgument` (were cursor 5 and 7) |

Page wire forms are unchanged. Every page is `structfs_service::Page`:

```json
{"items": [ ... ], "next": <cursor>, "done": false}
```

with a `u64` cursor for `OwnedTail` reads and snapshot pages, and a `Token`
cursor for change pages. A snapshot page flattens its page beside the pinned
snapshot's token: `{"token": {"epoch": "…", "revision": 3}, "items": [ … ],
"next": 4, "done": true}`.

### Renames and constructors

| 0.4 | 0.5 |
| --- | --- |
| `Owner::cancel()` | `Owner::close()` |
| `Owner::close(t).await` | `Owner::join(t).await` |
| `Owner::join().await` | `Owner::join_indefinitely().await` |
| `OwnerHandle::{cancel, close(t)}` | `OwnerHandle::{close, join(t)}` |
| `Registration` `release`, `close(t)` | `close`, `join(t)` (`OwnedResource` is removed; see Handle protocols) |
| `OwnedTail::release` | `OwnedTail::close` |
| `CleanupSupervisor::close(t)` | `CleanupSupervisor::join(t)` |
| `BlockingStore::close().await` | `join(t).await` (closes, then waits; returns `bool`) |
| `DuplexStream::release`, `StreamReadiness::released` | `close`, `StreamReadiness::closed` |
| `Session`/`OperationHandle` `release` | `close`, then `join(t)` |
| `StateHandle::release` | `close().await` |
| `BudgetAdmission { budget, key: "k".into() }` | `BudgetAdmission::new(budget, "k")` |
| `Router::new(..)` returning `Arc` | `Router::shared(..)` (or `Arc::new(Router::new(..))`) |
| `CallBudget::new(..)` returning `Arc` | `CallBudget::shared(..)` |
| `State::new(..)` | `State::shared(..)` |
| `structfs_profiles::Token` | `structfs_state::Token` |
| `SyncBridge`, `sync-bridge` feature | removed; drive futures with your runtime |
| `TailLog`/`TailPage`, handles `ByteStream` | `service::OwnedTail`, `service::handles::DuplexStream` |

`close()` requests cleanup without blocking and `join(timeout)` waits, with
two exceptions: `StateHandle::close` is `async` and returns
`Result<(), ClientError>` (it writes the release to the provider) and there is
no `StateHandle::join`; `BlockingStore::join(t)` returns `bool` (whether
in-flight work finished) rather than a `CloseReport`; `HandleStore::join(t)`
returns a `JoinReport`. `DuplexStream::close` has nothing to join.

Constructors return `Self` (inside the same `Result`, where they are fallible)
instead of `Arc<Self>`: `Router::new`, `CallBudget::new`, `Profiled::new`,
`OperationHandle::start`, `HeadlessHost::open` (returns `Session`).
`DuplexStream::pair(capacity)` returns `Result<(Self, Self), Error>` (zero
capacity is `InvalidArgument`); wrap an endpoint in `Arc` to call `store()`,
which takes `self: &Arc<Self>`.

Construct `#[non_exhaustive]` limit and schema types with `Default` plus
`with_*` setters or their `new` constructors instead of struct literals.

Removed from service: `RetainedBytes` and `Lease::strong_count`. On the wire,
a released supervised handle reads `Ok(None)`, a `HandleStore` write to a path
that is not a handle path, below an unknown handle, or (non-Null) to an
unknown handle is `NotFound`, and `StreamReadiness` serializes `closed` instead
of `released`. A `StreamStore` root reads the readiness snapshot, unknown paths
read as absent (were `NotFound`), and `rx/{max}` takes a canonical decimal.

State handle ids are random decimal `u64`s and are visible only to the view and
owner that opened them. Give each block or tenant its own `state.view()` (or
bind clients with `owned_by`) for isolation.

`StateLimits::handles` is now a per-view budget, shared by every owner-bound
client of that view (and the view's fault bound); the new `max_handles`
(default 256) is the global ceiling. A deployment that used `with_handles(n)`
as a total cap should also set `with_max_handles(n)`. The crate's `service`
feature is renamed `runtime` (`features = ["runtime"]`, matching
`structfs-service`). `ClientError`, `Request` and `Projection` are
`#[non_exhaustive]`: add a wildcard arm when matching `ClientError`, and build
`Request` with `Request::new`.

`Client` no longer implements the async/detached reader traits; call its
inherent methods or use it as `SharedReader`/`SharedWriter`.

## HTTP

| 0.4 | 0.5 |
| --- | --- |
| `AsyncHttpBrokerStore` | `BackgroundHttpBrokerStore` |
| `HttpExecutor` (`Result<_, String>`) | `BlockingHttpExecutor` (`Result<_, Error>`) |
| `ReqwestExecutor` | `BlockingReqwestExecutor` |
| `Method::from(http::Method)` | `Method::try_from(http::Method)` |
| REPL mount `asynchttpbroker` | `backgroundhttpbroker` (old tag still accepted) |

Construct `HttpRequest`/`HttpResponse` with `new` and builders. `HttpRequest`
rejects unknown fields. `Error::Http` (the `reqwest::Error` variant) exists
only with the `blocking` or `streaming` feature; gate matches on it. Unknown
handles read `Ok(None)` in both brokers; a non-Null write to an unknown handle
is `NotFound`, while Null is an idempotent no-op. Broker root writes must parse
as an `HttpRequest`; one that does not is `InvalidArgument` (0.4: a JSON
decode `Codec` error). At an `HttpClientStore` root only, a map with a `method`
or `path` key is a request and anything else is POSTed; to POST a body that
has its own `method` or `path` key, wrap it:
`{"method":"POST","body":{...}}`.

Both brokers are read-consistent, which changes some reads:

| Read | 0.4 | 0.5 |
| --- | --- | --- |
| `docs/title` (any path below `docs`) | the whole docs map | that field; absent if unknown |
| `queue` | `InvalidArgument` | the queue action schema (= `meta/queue`) |
| `outstanding/items`, `meta/outstanding/items` | `InvalidArgument` | the listing's `items` |
| `outstanding/abc` | `Invalid path` | `Invalid handle ID` (`InvalidArgument`) |
| `outstanding/05` (a non-canonical id) | handle 5 | `Invalid handle ID` (`InvalidArgument`) |
| sync `outstanding/{id}/status` (any response field) | `InvalidArgument` | the field (executes once, like the handle) |
| `meta/outstanding/{id}` `response` link | `outstanding/{id}/response` | `meta/outstanding/{id}/response` (a description) |
| `meta/outstanding/{id}` `wait` link | `outstanding/{id}/response/wait` | `meta/outstanding/{id}/wait` (a description) |
| `meta/outstanding/{id}/state`, `/request` | absent | the state; the request link |
| background `outstanding/{id}/state` | `InvalidArgument` | the status field |
| background `outstanding/{id}/error` | `InvalidArgument` | the error message; absent unless failed |

`HttpClientStore` requests stay below the base URL. The base is a directory
(`https://api.test/v1` + `users` is `/v1/users`, not `/users`); a base that
is not http(s) or carries a query or fragment is refused. Absolute URLs,
scheme-relative `//host` (and `\\host`), `.`/`..` segments in any spelling,
and encoded `/` or `\` in a segment are `InvalidArgument` and nothing is
sent. To reach other URLs opt in with `with_any_origin()`; default headers
(`with_default_header`, e.g. `Authorization`) are then sent only to URLs
below the base. Writing Null to a client path sends `DELETE` (a 404 counts
as deleted) instead of POSTing `null`.

`HttpResponse` stores the body once: `body` is the parsed JSON and
`body_text` is absent, or `body` is Null and `body_text` holds the text
(lossy UTF-8; 0.4 decoded by charset and always filled `body_text`). Use
`HttpResponse::text()` for the text either way. The blocking executor caps
bodies at `DEFAULT_MAX_BODY_BYTES` (16 MiB; `with_max_body_bytes`),
enforced while reading: an oversized body is `Error::BodyTooLarge`
(`ResourceLimit`). The streaming executor takes the same opt-in cap.

The brokers are bounded by `BrokerLimits` (`max_handles` 256,
`max_in_flight` 16): a write past `max_handles` live handles is
`Overloaded`; build with `HttpBrokerStore::with_limits(executor, limits)` or
`BackgroundHttpBrokerStore::with_limits(executor, timeout, limits)`. The
background broker runs requests on a bounded blocking pool (0.4: one OS
thread per write), and releasing a handle abandons its request: a queued
one never runs, an executing one's result is discarded. Both executors
validate requests (headers included) when `execute` is called, with the
same errors; headers use insert semantics. SSE skips a leading UTF-8 BOM.

Redirects: `BlockingReqwestExecutor::new` and `AsyncReqwestExecutor::new`
follow only same-origin redirects (0.4: reqwest's default, up to ten hops
to any host, replaying custom headers); pass a `RedirectPolicy` to
`with_redirect_policy` for `none` or `below(base)`. `HttpClientStore::new`
follows only redirects below its base, so a server redirecting elsewhere
now yields a status error (the 3xx) where 0.4 returned the target's
response. The client store also refuses control characters in paths and
`Host`/`:authority`/hop-by-hop headers unless `with_any_origin`. A
background request whose executor panics is `failed`, not pending forever.

Code that followed the `response`/`wait` links out of `meta` should read
`outstanding/{id}/response` or `outstanding/{id}/response/wait` directly (the
description entries name them). `HttpClientStore` `docs/...` navigates too.

## Featherweight

- Build a runtime from configuration: `RuntimeConfig::new(handle)`, then
  `with_timeout`, `with_metering`, `with_transcripts`, `register_builtin`,
  `register_loader`, …, then `Runtime::new(config)`. `register_builtins` and
  `featherweight_component::register` take `&mut RuntimeConfig`.
- `HostStore` is async-only: `store.read(path).await`, `store.write(..).await`.
- Replace `BlockCell` access with `BlockView` getters (`state`, `last_error`,
  `exit_code`, `status_value`, `usage`, `wait_terminal`, …).
  `AssemblyInstance::cell(name)` returns `Option<BlockView>`;
  `public_cell()` and `Namespace::cell()` return `BlockView`.
- These are now crate-private: `BlockCell`, `BlockEvent`, `ServerRequest`,
  `GrantStore`, `SessionLog`, `Target`, `WiringTable`. `SessionBudgetSnapshot`
  and `SessionUsage` are removed along with `SessionBudget`.
- `Metering` has only fuel: `Metering::with_fuel(n)` (or
  `Metering::default()` for unbounded). The epoch interval belongs to the
  engine: `CoreWasmEngine::with_epoch_interval(compile_parallelism,
  max_sessions, memory_limit, interval) -> Result<Arc<CoreWasmEngine>>` and
  `ComponentEngine::with_epoch_interval(interval) -> Result<Arc<ComponentEngine>>`.
  Construct `ExecutionPolicy` with
  `ExecutionPolicy::default().with_fuel(..).with_deadline(..)`.
- Prepare core-wasm code with `engine.prepare(bytes).await?`
  (`prepare(self: &Arc<Self>, bytes: Vec<u8>)`); `CoreWasmBlock::from_file` is
  gone. `RuntimeConfig::register_core_artifact` takes an `Arc`:
  `config.register_core_artifact(name, Arc::new(engine.prepare(bytes).await?))`.
  `CoreWasmBlock::manifest()` returns `&[u8]` instead of `Result<Vec<u8>>`.
- The public `featherweight_component::WasmBlock` (with `new`, `from_file`,
  `manifest` and a sync `run`) is removed. Inspect a component with
  `ComponentEngine::new()?.prepare(&bytes)?.manifest()`.
- Run components by registering a loader:
  `featherweight_component::register(&mut config)`, or
  `config.register_loader(Arc::new(ComponentLoader::new()))` /
  `ComponentLoader::with_engine(engine)` to share a `ComponentEngine`.
  `ComponentLoader` is no longer a unit struct, so write
  `ComponentLoader::new()`. `ComponentEngine::prepare` returns a
  `PreparedComponent`, which exposes only `manifest()`.
- Match the new `RuntimeError` variants (`Admission`, `Policy`, `EngineConfig`,
  `AlreadyJoined`, `ExecutionLost`, `HostPanic`) instead of
  `Wasm { operation }` strings. A failed compile or component worker is now
  `HostPanic`/`ExecutionLost`, not `Wasm { operation: "compile task" }`.
- `ExecutionOwner::cancel()` is `close()`: it requests cleanup (cancelling
  the run) without blocking; `join()`/`wait(t)` wait and return the host.
  `ExecutionScope::cancel` and `AssemblyRequest::cancel` are unchanged — they
  cancel in-flight calls and own nothing to close.
- `AssemblyInstance` is `#[non_exhaustive]`; `featherweight_component::
  WasmBlockState` is private.
- wasi: build `OpenFlags` with
  `OpenFlags::default().with_write(true).with_create(true)` instead of a
  struct literal.
- Guests: status -10 is invalid argument (0.4 SDK guests see it as an unknown
  error); build the reference guest with `--features reference-guest`.
  `state::Handle::release()` is `close()`. `sdk::{ValueError, HostError,
  CodecDiagnostic}` and `state::Error` are `#[non_exhaustive]` (add wildcard
  arms; `HostError` comes from `HostError::from_diagnostic`).
- `shutdown(timeout)` is one deadline for the whole tree; pass a non-zero
  timeout if you expect children to finish gracefully. The tree now includes
  assemblies the instance's blocks spawned through `iso/proc`: their unjoined
  blocks appear in `ShutdownReport::remaining`, so budget the deadline for
  them. Assemblies spawned through `Runtime::management_store` remain the
  host's to release.
- From async code, call `runtime.instantiate_async(&def, imports, base_dir).await`
  instead of `runtime.instantiate(..)`: the synchronous form blocks the calling
  thread while it reads definition files and compiles wasm.
- Definitions that wire one prefix twice in the same block, or wire at or
  beneath `config` in a block that has `config`, are rejected (the parser and
  `instantiate` both run `AssemblyDef::validate_wiring`). Rename the mount.
- Adapters that block on namespace calls: replace
  `tokio::task::spawn_blocking(work)` with `featherweight_runtime::blocking(work)`
  (same `Result<T, JoinError>`), or simulated calls to peers time out.
- Component adapters and other Wasmtime-based adapters: drop your own
  `wasmtime` dependency and use `featherweight_runtime::adapter::wasmtime`;
  enable `featherweight-runtime`'s `component-model` feature for the
  component model (`bindgen!({.., wasmtime_crate: featherweight_runtime::adapter::wasmtime})`).
  Install `adapter::store_limits(..)` as your store limiter.
- `SessionEntry::cursors_at(&entries, seq)` returns
  `Result<HashMap<String, u64>, Error>`; it refuses a `seq` past a gap or the
  end of the log. Read whole logs with `transcript::read_log(&store).await`
  (the root of a `LogStore` is now `{len, entries}`, not an array).
- `protocol::err_response` is private: build error responses with
  `protocol::error_to_response(&error)`. Malformed responses now fail as codec
  errors (`ErrorKind::Codec`), not `Conflict`. `ErrorKind::from_wire` no longer
  maps `not_readable`/`not_writable` to `PermissionDenied`.
- Readers of `iso/time/now` get exactly `YYYY-MM-DDTHH:MM:SS.mmmZ` (no `+00:00`
  offset, no sub-millisecond digits) on every host; read `iso/time/now_unix_ns`
  for finer resolution.
- `fw run` exits with the public block's exit code (a code outside 0..=255
  exits 1) and never exits 0 after a non-quiescent shutdown. Scripts that
  relied on `fw` exiting 0 for a block that returned non-zero must check the
  code.
- featherweight-guest: replace `sdk::structfs_read(p)` with
  `sdk::read_typed(p).map_err(|e| e.message)` and `sdk::structfs_write(p, d)`
  with `sdk::write_typed(p, d).map_err(|e| e.message)` — or keep the typed
  `HostError` and match on its status.
- featherweight-wasi: each file is capped at 64 MiB by default; raise it with
  `WasiIso::with_max_file_size(n)` (and `MemFiles::with_max_file_size(n)`).
  Expect `EFBIG` (22) from `fd_write` past the cap, and `EOVERFLOW` (61)
  instead of `EINVAL` from an `fd_seek` that overflows.
- `iso/time/after/{ms}` refuses spans past 9223372036854 ms
  (`invalid_argument`); `iso/random/bytes/{n}` with an unparsably long `n`
  is `resource_limit`. `transcript::read_log_sync` reads a synchronous
  append-log store.
- Browser host: `iso/random/bytes/{n}` answers a `Uint8Array`; write payloads
  decode floats as `JsonFloat` (use `.value`) and large integers as `RawJson`;
  `PreambleProfile.clockTicks` is a `bigint`; `SeededSources.advanceAfter`
  and `fastForward` accept `bigint`.
- Browser host: `WorkerHost.request` rejects (with a `StoreError` whose code is
  `status.OVERLOADED`) once the guest is gone — handle the rejection. Live
  `iso/random/int` is a `RawJson` full-range i64, not a safe-integer number.
  Transcript and session JSONL lines are canonical (sorted keys).

## sys and REPL

- `write random/bytes` is now `read random/bytes/{n}` (returns bytes).
  `random/u64` and `time/monotonic` return unsigned integers.
- Env writes no longer change the process environment.
- Use `SysStore::rooted(dir)` / `FsStore::rooted(dir)` to confine filesystem
  access; `SysStore::new()` remains unconfined.
- Unknown open modes and encodings are `InvalidArgument`. Handle ids are
  numbered per store (0.4 shared one process-wide counter), and a store holds
  at most `DEFAULT_MAX_HANDLES` (256) open handles; beyond that `open` is
  `ResourceLimit`.
- `write fs/stat` (and the new `fs/readdir`) returns a `results/{id}` path;
  read it for the answer. 0.4's `stat` only checked the path existed and
  returned the request path. At most `DEFAULT_MAX_RESULTS` (256) answers are
  retained, oldest evicted first. `random/bytes/{n}` is capped at
  `MAX_RANDOM_BYTES` (1 MiB).
- env addresses variable `NAME` only at `PathComponent::encode(NAME)`
  (`read env` lists real names; `_`, `my-var` and `1X` read back at their
  spellings). A `_N_` component that spells no name reads as absent; writing
  one, an empty name, a name with `=` or NUL, or a value with NUL is
  `InvalidArgument`.
- **Rooted sys no longer exposes the host.** `SysStore::rooted(dir)` now
  serves an empty `env` (and `proc/self/env`, the same view), and
  `proc/self/cwd` reads `"/"` and refuses writes (`PermissionDenied`; 0.4
  changed the process cwd). Give a rooted store chosen variables with
  `SysStore::confined(FsStore::rooted(dir)?, EnvStore::allowlisted([..]))`
  or `EnvStore::from_vars(..)`. `pid`, `args`, `exe`, `time` and `random`
  are not confined. `SysStore::new()` is unchanged.
- `EnvStore::overrides()` returns an owned map; `ProcStore` is no longer a
  unit struct (`ProcStore::new()`).
- A rooted fs reports paths relative to its root (`handles/{id}/meta.path`
  is `/sub/f.txt`, not the host path).
- Confining a REPL: rooting `sys` alone leaves `local`/`log`/`recording`
  (host paths) and `http` mounts open. Use
  `StoreContext::confined(ConfinedReplStoreFactory::new(root)?)`, which
  roots `sys`, keeps file-backed mounts inside `root` (by
  `structfs_sys::confine_path`, the rooted fs's own rule: a path through a
  dangling symlink is refused), and refuses the network unless
  `with_network(true)`.
- Capturing an absent result (`@x read /missing`) no longer stores Null
  (which would now delete `@x`); the register is left unchanged.
- `recording` mounts refuse `a.jsonl` beside `a.transcript.jsonl`, skip
  symlinks, and report an unlistable directory as `InvalidArgument`.
- fs handle `position`, handle `meta` `size`, and the meta lens's
  `position` values are `Value::Unsigned` (0.4: `Integer`).
- Numeric path components are canonical (`PathComponent::id_of`): fs
  `at/05`, `len/03` are `InvalidArgument`; `random/bytes/05` reads absent.
- `FsStore::with_max_results(n)` sets how many `stat`/`readdir` answers are
  retained (default `DEFAULT_MAX_RESULTS`).
- `structfs_repl::run()` became `run(edit_mode: Option<EditMode>) ->
  Result<ExitReason, IoError>` (0.4: `run() -> std::io::Result<()>`).
- REPL registers follow Null-as-deletion: `write @x null` (or Null to
  `/ctx/registers/x`) deletes the register, and Null to `@x/sub` removes
  that node as `Value::remove` does (0.4 stored a Null). `@name` addresses
  the register by `PathComponent::encode(name)`, so `@my-reg` works.
- `ReplCore` is generic over the context's factory (default
  `CoreReplStoreFactory`); `ReplCore::with_context(ctx)` runs an existing
  `StoreContext`, e.g. one whose factory roots every `sys` mount.
  `StoreContext::mount_store(path, store)` mounts a pre-built store.
  `commands::execute` is generic the same way.
- Hosts outside the crate build input with `InputLine::new(line)` and
  prompts with `PromptConfig::new(mounts, path)`.
- Removed: the `help` mount type (`{"type": "help"}` is `InvalidArgument`;
  `/ctx/help` is built in), `MountConfig::Help`, `HelpStore::handle`
  (use `HelpStore::with_shared_state`), `DocsIndex::list_topics` /
  `list_topics_full`, `RegisterStore::get`/`set`/`list` (use the store's
  `read`/`write`, or `StoreContext::get_register`/`set_register`/
  `list_registers`), and the public `store_context::parse_register_path`.
- Mount factory errors are the stores' own typed errors (0.4 wrapped the
  broker constructors in `Error::Store`); a `recording` path that is not a
  directory, holds no logs, has a top-level `docs`, or a name that is both
  a log and a directory is `InvalidArgument`.
- `recording` mounts address directory and log names by their
  `PathComponent::encode` spelling (so `fw-demo` recordings mount; 0.4
  refused them). `read /rec` maps each name to a Reference (type `log` or
  `recording-directory`) instead of a description string, and a log's
  root links (`entries`) are rebased onto its path in the recording.
- `cd` is no longer capturable (`@r cd /x` is not a capture); `cd @reg`
  now enters the register (every path command resolves `@reg`, `*@reg`
  and relative paths with one function).
- Edit mode: an inputrc `set editing-mode` now beats a vi-family `EDITOR`;
  an unrecognised `STRUCTFS_EDIT_MODE` is reported on stderr. Emacs-mode
  Ctrl-D exits on an empty line (0.4 cleared the line).
- `{"type":"structfs"}` mounts are removed; `local` takes a JSON file path.
- repl's public data types (`DefaultMount`, `DocsManifest`, `RedirectInfo`,
  `HelpStoreState`, `CommandSpec`, `InputLine`, `Output`, `PromptConfig`) and
  enums (`CommandResult`, `ContextError`) are `#[non_exhaustive]`.
- Lens stores follow the read-consistency rule (every key a read lists reads
  back beneath it; see `conformance::check_read_consistency`). Paths that
  moved or changed shape:
  - fs `meta/handles/{id}`: `at` links to `meta/handles/{id}/at` (0.4:
    `handles/{id}/at`, which was never readable); new `meta` link; the
    `encoding` link now resolves to a described entry.
  - fs action paths (`open`, `stat`, `readdir`, `mkdir`, `rmdir`, `unlink`,
    `rename`) now read as their schema instead of `None`.
  - fs reads of an unknown handle id (`handles/{id}...`,
    `meta/handles/{id}...`) are absent instead of `NotFound`; a malformed
    `results/{name}` is `InvalidArgument` instead of absent (writes are
    unchanged).
  - sys `docs` gains `children` (the subsystem names).
  - `read /ctx/registers` is a map from register name to a Reference
    (`{"alpha": {"path": "alpha", "type": {"name": "register"}}}`) instead of
    an array of names. Take the keys (`StoreContext::list_registers` does);
    `ls` and `read_children` are unchanged for plain names.
  - `read /ctx/help` is a map from topic to a Reference to the topic's
    address, `PathComponent::encode(topic)` (`{"ctx/sys": {"path":
    "_N_…", "type": {"name": "help-topic"}}}`) instead of an array of topic
    names. Both `/ctx/help/{spelling}` and `/ctx/help/ctx/sys` read the
    docs through redirects (an unmounted `HelpStore` answers the spelled
    address with a `{title, description?, path}` summary). A mount whose
    help address would be `meta` or `search` gets no redirect and is no
    topic; `HelpStoreState::index_docs`/`register_redirect` return
    `Result` and refuse those names. Writes to the register store refuse a
    register named `docs`.
  - `read /ctx/mounts` is a map from mount name to config instead of an
    array of `{path, config}`: iterate the map's entries. A name like
    `ctx/sys` is keyed and listed by name but read at its spelling
    (`/ctx/mounts/{encode("ctx/sys")}`; `/ctx/mounts/ctx/sys` still works);
    `ls /ctx/mounts` shows `ctx/sys (_N_…)`. Writes resolve names the same
    way (`MountStore::mount_name_of`): when `data` is mounted,
    `write /ctx/mounts/data/x …` is `InvalidArgument` (write the spelling of
    `data/x` instead), and mount names starting with `_N_` are refused.
  - `read /ctx/help/meta` is redirect info keyed by topic instead of an
    array; one topic is `meta/{encode(topic)}[/field]` (`meta/{n}` and
    0.4's first-component lookup are gone).
  - help `search` (no query) reads as a usage string instead of an
    `{error, usage}` map. `search/{query}` takes one component; later
    components navigate the result (`search/time/count`), so 0.4's
    `search/ctx/sys` (query `ctx/sys`) is now `search/{encoded}` with the
    query spelled by `PathComponent::encode`.
- Key addressing: `Value::get`/`set`/`remove`/`get_mut` and `MemoryStore`
  address map key `k` only by `PathComponent::encode(k)`. A literal key that
  starts with `_N_` is no longer reached by that literal component (use
  `encode`), a `_N_` component that is no key's spelling addresses nothing
  (`set` rejects it), and `read_children` (so `read_children_typed`, and
  `ls`'s capture) returns spellings, not raw keys: recover a key with
  `PathComponent::key_of(name)`.
- **Persisted trees with literal `_N_…` keys.** In 0.4 a write through an
  encoded component (`files/_N_my_file__…`, as featherweight-wasi file names
  are spelled) stored the spelling itself as the key. In 0.5 the same path
  addresses the *decoded* key (`my-file`), so a tree persisted by 0.4
  (`JsonFileBacking`, `local` mounts, snapshots) is no longer reached by the
  paths that wrote it. Decode the keys once, before first use:

  ```rust
  use structfs_core_store::{PathComponent, Value};

  fn decode_keys(value: Value) -> Value {
      match value {
          Value::Map(map) => Value::Map(
              map.into_iter()
                  .map(|(key, child)| {
                      let key = PathComponent::key_of(&key)
                          .map(|k| k.into_owned())
                          .unwrap_or(key);
                      (key, decode_keys(child))
                  })
                  .collect(),
          ),
          Value::Array(items) => Value::Array(items.into_iter().map(decode_keys).collect()),
          other => other,
      }
  }
  ```

  Keys that were plain components are unchanged by this.
