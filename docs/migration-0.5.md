# Migrating to 0.5

This guide covers upgrading from 0.4.0 to **0.5.0** (not yet published), and
`namecode` from 0.1.1 to **0.2.0**. 0.5 is a breaking cleanup of the 0.4
surface, driven by the
[2026-09-17 code audit](code-audit-2026-09-17.md). The
[CHANGELOG](../CHANGELOG.md) lists every change; this guide says what callers
must edit for each breaking one, crate by crate in the CHANGELOG's order.
Most changes are mechanical renames that the compiler points at; the wire
and behaviour changes it cannot see are called out as such.

Two rules apply across the workspace:

- **`#[non_exhaustive]`.** Most public enums and configuration and data
  structs are now `#[non_exhaustive]`. Add a wildcard arm (`_ => …`) to
  exhaustive matches, and build structs with `Default` plus `with_*`
  setters or their `new` constructors instead of struct literals.
- **`InvalidArgument` vs `Conflict`.** `Error::InvalidArgument` is new: a
  request malformed whatever the store holds (a zero page limit, a
  malformed config, a non-canonical id, a `_N_` component that spells no
  key, a reserved name). `Error::Conflict` is a request that does not fit
  the current state (a page cursor past the end, a child set on a scalar,
  an array index out of bounds, a name already taken, a redirect cycle).
  Many 0.4 `Conflict`, `Error::Store` and `PathError::InvalidPath` cases
  moved; re-check code that matches on error variants.

## Dependencies

`structfs-handles` and `structfs-profiles` stop at 0.4.0: they are now the
`handles` module of `structfs-service` and the `profiles` module of
`structfs-state`. Replace the dependencies. Portable (including
`wasm32-unknown-unknown`) use:

```toml
# 0.4
[dependencies]
structfs-handles = "0.4.0"
structfs-profiles = { version = "0.4.0", default-features = false }
```

```toml
# 0.5
[dependencies]
structfs-service = { version = "0.5.0", default-features = false } # handles + Page
structfs-state = { version = "0.5.0", default-features = false }   # state and profile schemas
```

Native use (routing, owners, the state provider and the profile host — the
default `runtime` feature of both crates):

```toml
# 0.5
[dependencies]
structfs-service = "0.5.0"
structfs-state = "0.5.0"
```

| 0.4 feature | 0.5 feature |
| --- | --- |
| `structfs-profiles` `host` (default) | `structfs-state` `runtime` (default) |
| `structfs-state` `service` (default) | `structfs-state` `runtime` (default) |
| `structfs-handles` `sync-bridge` | removed; drive futures with your runtime |
| `featherweight-guest` `profiles` | `featherweight-guest` `state` |
| `featherweight-guest` default `reference-guest` | not default: build the reference guest with `--features reference-guest` |

Until 0.5.0 is published, depend on the workspace by path or git (see the
root README); the version requirements above are what to write afterwards.

## The `structfs` facade

Each item now has exactly one path. Feature-gated items live only in their
module, and module names no longer shadow common crates under
`use structfs::*`.

| 0.4 feature / path | 0.5 feature / path |
| --- | --- |
| `serde`; `structfs::serde::X` and `structfs::X` | `typed`; `structfs::typed::X` |
| `json`; `structfs::json::{in_memory, value_utils, InMemoryStore}`, `structfs::InMemoryStore` | removed; use `structfs::MemoryStore`. The new `persist` feature is the durable stores, `structfs::persist::X` |
| `http`; `structfs::http::X` and `structfs::{HttpClientStore, …}` | `net` (portable schema) or `net-blocking` (stores and executors); `structfs::net::X` |
| `structfs::http::{error, executor, handle, types}` modules | not re-exported; use the items in `structfs::net`, or depend on `structfs-http` |
| `http-streaming`; `structfs::{sse, streaming}` | `net-streaming`; `structfs::net::{sse, streaming}` (`sse` needs only `net`) |
| `sys`; `structfs::sys::X`, `structfs::SysStore` | `os`; `structfs::os::X` |
| `structfs::{LLPath, LLReader, LLWriter, LLStore, LLError, CoreToLL}` | `structfs::ll::X` |
| `structfs::{PathPattern, matches_prefix_suffix}` | `structfs::pattern::X` |
| `structfs::{mount_store, overlay_store, path_trie}` modules | their items at the root (`MountStore`, `StoreFactory`, `OverlayStore`, `RedirectMode`, `StoreBox`, `PathTrie`, `PathTrieIter`) |
| `structfs::{MountConfig, MountInfo}` | `structfs_repl::MountConfig`; `MountInfo` removed |
| `structfs::{OnlyReadable, OnlyWritable, SubStoreView, RouteTarget, LLToCore}` | removed (see core-store) |
| (none: handles were only `structfs-handles`) | `service` (portable), `structfs::service::handles::X` |
| `service`; `structfs::service::X` | `service-runtime` (native), `structfs::service::X`; the portable `service` holds only `handles` and `Page` |
| `profiles`; `structfs::profiles::X` | `state`; `structfs::state::profiles::X` |

Feature implications changed too:

| 0.4 | 0.5 |
| --- | --- |
| `http-streaming` implied the blocking stores | `net-streaming` implies only `net` and `async`; add `net-blocking` for the brokers or `HttpClientStore` |
| `http` and `state` implied `serde` | `net` and `state` do not imply `typed`; enable `typed` for `structfs::typed` |
| `state` implied `service` | `state` implies `service-runtime` |
| `json` implied `serde` | `persist` implies `typed` |

## core-store

### Renames and removals

| 0.4 | 0.5 |
| --- | --- |
| `SharedReader::read(path)` | `SharedReader::read_shared(path)` |
| `SharedWriter::write(path, record)` | `SharedWriter::write_shared(path, record)` |
| `OnlyReadable::new(s)` | `ReadOnly::new(s)` (writes fail with `PermissionDenied`) |
| `OnlyWritable` | no direct replacement: write a small wrapper, or mount the store and reach it through `OverlayStore::add_redirect(from, to, RedirectMode::WriteOnly, None)`, whose reads fail with `PermissionDenied` rather than returning `Ok(None)` |
| `SubStoreView::new(s, prefix)` | `Rooted::new(prefix, s)` (argument order swapped) |
| `OverlayStore::add_layer(p, s)` | `mount(p, s)?` |
| `OverlayStore::add_read_only_layer(p, r)` | `mount(p, ReadOnly::new(r))?` |
| `OverlayStore::remove_layer`, `layer_count` | `unmount`, `store_count` |
| `OverlayStore::{add_write_only_layer, unmount_subtree, has_route, route_count, mounts}`, `RouteTarget` | removed (`RouteTarget` is crate-private) |
| `overlay_store::Store` | `structfs_core_store::Store` |
| `path_trie::{PathTrie, PathTrieIter}` | `structfs_core_store::{PathTrie, PathTrieIter}` |
| `Path::validate_component(s)` | `PathComponent::try_new(s)` |
| `path.to_ll_path()` | `path.as_ll().clone()` or `path.into_ll()` |
| `Path::try_from_ll_path(&components)`, `Path::from_ll_unchecked(ll)` | `Path::validate(ll)` (an `LLPath`; `from_ll_unchecked` skipped validation in a safe function and was unsound) |
| `Path::from_validated_components`, `PathComponent::validated_str` | `Path::try_from_components` (or `from_components`, which panics on an invalid component), `PathComponent::as_str` |
| `format.is_json()`, `is_protobuf()`, `is_value()` | compare: `format == Format::JSON`, `Format::PROTOBUF`, `Format::VALUE` |
| `Format(cow)` literal, `format.0` | `Format::new(s)`, `Format::from_static(s)`, the constants or `From`; `format.as_str()` |
| `LLToCore`, `AsyncLLToCore`, `AsyncCoreToLL` | removed; `CoreToLL` (and `SyncToAsyncLL` in ll-store) remain |
| `Reference::is_reference(v)` | `Reference::from_value(v).is_some()` |
| `PathError::InvalidPath` | removed; malformed paths are the other `PathError` variants, store refusals `Error::InvalidArgument` |
| `MountInfo`, `list_mounts() -> Vec<MountInfo>` | `list_mounts() -> Vec<(String, Option<F::Config>)>` |
| `core_store::MountConfig` | `structfs_repl::MountConfig` |
| `StoreBox = Box<dyn Store + Send + Sync>` | `Box<dyn Store>` (the same bound; `Store` implies `Send + Sync`) |

`PathPattern`, `RedirectMode`, `CodecOperation`, `ChildPage`, `TypeInfo`,
`Reference` and `ReadConsistency` are `#[non_exhaustive]`.
`LazyRecord::into_record` still returns `Record`; the state it could not
convert (neither bytes nor a value) no longer exists.

### Mount stores and factories

A custom `StoreFactory` declares its config type:

```rust
// 0.4
impl StoreFactory for MyFactory {
    fn create(&self, config: &MountConfig) -> Result<StoreBox, Error> { todo!() }
}
// 0.5
impl StoreFactory for MyFactory {
    type Config = MyConfig;
    fn create(&self, config: &MyConfig) -> Result<StoreBox, Error> { todo!() }
    fn config_from_value(&self, value: Value) -> Result<MyConfig, Error> { todo!() }
    fn config_to_value(&self, config: &MyConfig) -> Result<Value, Error> { todo!() }
}
```

| 0.4 behaviour | 0.5 behaviour |
| --- | --- |
| `MountStore::mount` of an existing name replaced it | `Conflict` (after path normalization); unmount first |
| `unmount` of a missing name succeeded | `NotFound` |
| `read ctx/mounts` → array of `{path, config}` | map from mount name to config; iterate its entries |
| `ctx/mounts/{name}` with `name` like `ctx/sys` | read at `PathComponent::encode(name)`; `ctx/mounts/ctx/sys` still works and navigates into the config (`ctx/mounts/ctx/sys/type`) |
| a `ctx/mounts/a/b/c` write with `a` or `a/b` mounted | `InvalidArgument` (it addresses that mount's config); names starting `_N_` are refused |
| mounting at `ctx/mounts` or beneath `ctx/help` | `InvalidArgument`; mount such stores elsewhere |
| reading the root or `ctx` | also lists `ctx`/`mounts` as References |

Every mount gets a help redirect at `ctx/help/{encode(name)}` (none for a
name whose address would be `meta` or `search`);
`MountStore::help_redirect(name)` finds it.

### Key addressing and arrays (behaviour)

- `Value::get`/`get_mut`/`set`/`remove` and `MemoryStore` address map key
  `k` only by `PathComponent::encode(k)`. A literal key that starts with
  `_N_` is no longer reached by that literal component (use `encode`), a
  `_N_` component that is no key's spelling addresses nothing (`set`
  rejects it with `InvalidArgument`), and `read_children` (so
  `read_children_typed`, and the REPL's `ls`) returns spellings, not raw
  keys: recover a key with `PathComponent::key_of(name)`.
- `PathComponent::encode` passes numeric strings through (`"42"`, where 0.4
  gave `_N_42`). Names written by 0.4 as `_N_42` still decode to `"42"`; to
  migrate, list children, `decode` each, and rename to
  `PathComponent::encode(&decoded)` where they differ.
- Array elements have one address and keep it. `items/01` addresses nothing
  (0.4 read element 1 there, and a write to `items/00` overwrote element 0).
  Writing `Null` to an array element deletes it only if it is the last
  element; otherwise it is `Conflict` (0.4 removed it and shifted every later
  element down one index). To drop an inner element, read the array, remove
  it, and write the whole array back.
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

### Overlay, `ChildNames`, `Masked`, `Cascade`, `Reference` (behaviour)

- `OverlayStore::{mount, mount_boxed}` return
  `Result<Option<StoreBox>, Error>` and `add_redirect` returns
  `Result<(), Error>`: add `?` (or `.unwrap()` on a fresh overlay). A store
  and a redirect at the same path, or two redirects, are `Conflict` instead
  of silently replacing each other, and `unmount` no longer removes a
  redirect. Reads of a path with mounts beneath it list each mount point as
  `{"path": "<mount point>"}` (a `Reference`, relative to the overlay) in
  place of whatever the parent store had under that name; a mount point
  reads as `{}` rather than `None` when its store is empty, and a path with
  only mounts beneath it reads as a map of references rather than
  `NoRoute`. Redirects beneath a path are listed as a `Reference` when the
  redirect reads as present and removed from the parent store's listing
  when not. Check these links with `ReadConsistency`'s `link_base` `""`; in
  the REPL, `ctx/help` topic links read `{"path": "ctx/help/{topic}"}`. A raw
  record at a path with routes beneath is `UnsupportedFormat`. A store
  cannot be mounted beneath a `WriteOnly` redirect (nor such a redirect
  added above a store), a redirect into its own subtree (`a` → `a/b`) is
  `InvalidArgument`, and resolution stops with `Conflict` after
  `MAX_REDIRECT_HOPS` (64). References returned by a mounted store are not
  rebased: check nested minting stores with their own `link_base`.
- `ChildNames` reads `{offset}/{limit}/{target}` with the target as **one**
  component: `ChildNames::address(offset, limit, &target)`, i.e.
  `PathComponent::encode(&target.to_string())` (a single-component target is
  unchanged: `0/10/users`). Read the page's fields beneath it
  (`0/10/users/names`). `{offset}/{limit}` alone (the root) is
  `InvalidArgument`; use `ChildNames::address(offset, limit, &Path::parse("")?)`.
  Offsets and limits must be canonical decimals.
- `Masked` now redacts ancestors' reads too (the masked node appears as the
  mask), and paths beneath a masked node read the mask's own subtree (`None`
  for the default string mask) instead of the mask. It masks only the
  paths it matches: a node the inner store also serves under another path
  (an overlay redirect alias, `MountStore`'s `ctx/help/<name>` →
  `<name>/docs`) is unmasked there, so add a pattern per path or wrap the
  owning store in `Masked` before mounting it. A store that returns raw
  records above a masked path must parse them first (`UnsupportedFormat`).
- `Cascade`: after any write at `p` the fallback is hidden at and beneath
  `p`, so `Null` deletes. Code that relied on a `Null` write "resetting to
  the default" must now write the default value instead. A `Null` write to
  an element of the shown array other than the last is `Conflict`. The sync
  `Writer` impl needs `Cascade<A, B>` with `A: Store` and `B: Reader` (0.4:
  `A: Writer`, `B: Send + Sync`).
- `Cascade` merges maps: where both layers hold a map at `p`, `read(p)` is
  the fallback's map (less hidden paths) overlaid per key by the primary's,
  recursively, and listings agree; in 0.4 the primary's map won whole, so a
  deep write hid the fallback's sibling keys. Code that wanted the old
  replacement should write the whole map. The `DetachedWriter` impl needs a
  `DetachedShared` fallback (`Cascade<A, DetachedShared<B>>`,
  `B: DetachedReader`), which it probes after the write so tombstones are
  recorded only where the fallback has data.
- `Reference::from_value` returns `None` for maps with entries beside `path`
  and `type` (they are data).
- `conformance::check_conventions` now also runs
  `check_non_component_keys`, `check_array_elements` and
  `check_read_consistency`: a custom store that passed in 0.4 may fail
  until it follows the read-consistency rule (every key a read lists reads
  back beneath it; `read_children` of a non-container is empty).

## ll-store and the path crates

| 0.4 | 0.5 |
| --- | --- |
| `ll_path(&[b"a", b"b"])` | `LLPath::from_components(vec![Bytes::from_static(b"a"), Bytes::from_static(b"b")])` (or `collect()` an iterator of `Bytes`) |
| `ll_path_from_strs(&["a", "b"])` | `["a", "b"].iter().map(\|s\| Bytes::copy_from_slice(s.as_bytes())).collect::<LLPath>()` |
| `SyncToAsyncLL` after a panic: `LLError::Protocol` code 100 | the poisoned lock is recovered and the operation runs |

`structfs-path-macro` 0.5 expands to `Path::from_components` and
`PathComponent::as_str`, so keep `structfs-path-macro` and
`structfs-core-store` on the same minor version (the facade does this for
you).

## serde-store

| 0.4 | 0.5 |
| --- | --- |
| `Profile` | `CodecProfile` |
| `ValueCodec::canonical()` → `ValueCodec` | → `Result<ValueCodec, Error>` |
| `ValueCodec { profile, limits, .. }` literal | `ValueCodec::new(profile).with_limits(limits)` |
| exhaustive `match` on `Profile` | add a wildcard arm (`CodecProfile` is `#[non_exhaustive]`) |
| `codec.require_canonical`, `codec.profile`, `codec.limits` fields | `codec.requires_canonical()`, `codec.profile()`, `codec.limits()`; set with `canonical()` / `with_limits(..)` |
| `read_as(path, &JsonCodec)` (`&dyn Codec`) | `read_as(path, Arc::new(JsonCodec))` (`Arc<dyn Codec>`) |
| `write_as*(path, &v)` | `write_typed*(path, &v)` |
| `read_json*`, `write_json*` | removed; see below |
| `validate_value(&value, &limits)` | removed; conversions enforce limits (`value_to_json_with_limits(&v, &limits)?` checks a value) |
| `MultiCodec::with_json()` | `MultiCodec::standard()` (or `MultiCodec::new()` and register codecs) |
| `json_to_value(json)` → `Value` | → `Result<Value, Error>`; add `?` |
| `Limits { max_depth: n, ..Default::default() }` | `Limits::default().with_max_depth(n)` |
| re-exports `PathError`, `Store`, `AsyncStore`, `DetachedStore`, `SyncToAsync`, `SyncToAsyncLL`, `AsyncLLReader`, `AsyncLLWriter`, `AsyncLLStore` | import from `structfs-core-store` |
| re-exports `AsyncCoreToLL`, `AsyncLLToCore` | removed outright |

For a `serde_json::Value`, `read_typed::<serde_json::Value>(path)` works on
stores that return parsed records (it is parsed-only); for stores that may
return raw bytes use `read_as::<serde_json::Value>(path, Arc::new(JsonCodec))`,
or convert a `Value` with `value_to_json`. Write with
`write_typed(path, &json_value)`.

Typed reads and writes convert under `Limits::default()` even when the codec
has raised limits, and `value_to_json` now enforces every limit (nodes,
entries, strings), not only depth. Call the `_with_limits` variant
(`read_as_with_limits(path, codec, &limits)`, `read_typed_with_limits`,
`write_typed_with_limits`, `json_to_value_with_limits`,
`value_to_json_with_limits`, and the `_async_`/`_detached_` forms) to raise
them. `Limits`, `CodecProfile` and `ValueCodec` are `#[non_exhaustive]`.

## json_store

| 0.4 | 0.5 |
| --- | --- |
| `InMemoryStore`, `in_memory`, `value_utils` | `MemoryStore` and `Value::{get, set}` |
| `structfs_json_store::{append_log, persist}::X` | `structfs_json_store::X` |
| `BackedStore::root()` → `&Value` | → `Option<&Value>` |
| `LogStore` append of Null | `InvalidArgument` |
| `Durability::Synced` with a missing parent directory | creates it (and syncs it) |

**File format.** File backings write the tagged Value JSON v1 envelope. 0.5
reads 0.4 files; 0.4 silently misreads files 0.5 has written (it parses the
`["structfs-value",1,…]` envelope as a plain 3-element array), so do not
roll back a data directory to 0.4. Raise limits for large legacy files with
`JsonFileBacking::new(path).with_limits(limits)`.

**No decode fallback.** A tagged file (or log line) that fails to decode is
an error carrying its real `CodecErrorKind` (`UnsupportedVersion`,
`ResourceLimit`, …) where 0.4 silently reloaded it as plain JSON. Fix or
move such files rather than relying on the old fallback. Errors name the
file (and, for a log, the line). **Legacy corner case:** a 0.4 plain-JSON
file (or log line) whose whole document is an array beginning with the
string `"structfs-value"` — e.g. `["structfs-value", "hello"]` — is now read
as an envelope and fails to load, with an error saying it is not valid
Value JSON v1. Rewrite it in the tagged form (for the example,
`["structfs-value",1,["array",[["string","structfs-value"],["string","hello"]]]]`)
before upgrading. Escaped spellings of the tag count as the tag, and a
leading UTF-8 BOM is ignored.

**`LogStore` reads changed shape:**

| 0.4 read | 0.5 read |
| --- | --- |
| `""` → every entry as an array | `{"len": n, "entries": {"path": "entries"}}`; page `entries/from/{n}` instead |
| `entries/from/{n}` → `{items: <whole tail>, next: len, status: "open"}` | `{items: <at most page_size>, next: <after them>, done: false}` |
| `entries/05` → entry 5 | `InvalidArgument`; use `entries/5` |
| `entries/from/0/bogus` → `None` | `InvalidArgument` (a page has only `items`, `next`, `done`) |
| `entries/from/{n}`, `n > len` → empty tail, `next: len` | `Conflict` (the cursor is past the end) |

A consumer that read the whole log at once loops: start at cursor 0, read
`entries/from/{cursor}`, take `items`, set `cursor = next`, and stop when
`items` is empty. If a writer may be appending meanwhile, that loop may
never end; for a bounded drain read `len` first and stop once `next >= len`
instead. `done` is always `false` (a log can always grow); do not wait for
it. `LogStore::with_page_size(NonZeroUsize)` changes the page bound
(default `DEFAULT_LOG_PAGE_SIZE`, 256).

## service (and the merged `structfs-handles`)

### Paths

| 0.4 path | 0.5 path |
| --- | --- |
| `structfs_handles::CancelToken` (and 0.4's `structfs_service::CancelToken`) | `structfs_service::handles::CancelToken` |
| `structfs_handles::{Cancelled, Gate}` | `structfs_service::handles::{Cancelled, Gate}` |
| `structfs_handles::{DuplexStream, StreamReadiness, StreamStore}` | `structfs_service::handles::{DuplexStream, StreamReadiness, StreamStore}` |
| `structfs_handles::{HandleStore, HandleProtocol, HandleCx}` | `structfs_service::handles::{HandleStore, HandleProtocol, HandleCx}` (new `open`, below) |
| `structfs_handles::conformance::X` | `structfs_service::handles::conformance::X` (the individual checks take a mint path) |
| `structfs_handles::{Error, Path, Record, Value, Detached*}` re-exports | `structfs_core_store::X` |
| `structfs_handles::{TailLog, TailPage}`, `ByteStream`, `ByteChunk` | `structfs_service::OwnedTail`, `structfs_service::handles::DuplexStream` |
| `structfs_handles::SyncBridge` | removed; drive futures with your runtime |
| `structfs_service::TailRead` | `structfs_service::Page<Vec<u8>>` |
| `structfs_service::{SupervisedProtocol, SupervisedHandle}` | `HandleStore::with_config(p, HandleConfig::default().with_owner(owner).with_cleanup_timeout(t))` |
| `OwnerHandle::open(bytes, opener)`, `OwnedResource` | a `HandleProtocol` served `with_owner` (below) |
| `RetainedBytes`, `Lease::strong_count` | removed |
| `Principal::with_owner(u64)`, `owner() -> Option<u64>` | `with_owner(OwnerKey)` (from `OwnerHandle::key()`), `owner() -> Option<OwnerKey>` |
| `BudgetAdmission { budget, key: "k".into() }` | `BudgetAdmission::new(budget, "k")` |
| `CallContext` (private fields) | `#[non_exhaustive]` as well; build it as before with `CallContext::default()`, setting the public fields or calling `with_timeout(t)?` |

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

`cx.caller` is the `Caller`: its `principal`, a provider grant
(`cx.caller.grant::<T>()`), and, with `runtime`, `cx.caller.call()`, which
returns `Option<&CallContext>` (the routed call's owner, deadline and
cancellation, when there is one). `cx.admit(bytes)` takes the handle's
budget slot and owner registration at your commit point (otherwise the store
admits when `open` returns). The open runs when the mint future is polled,
not when `write_detached` is called.

`close_wait`/`close_complete` are gone. Put the "wait for the producer" half of
cleanup in `HandleProtocol::join`. A store configured `with_owner` (or reached
by an owner-bound caller) registers `close` + `join` with that owner, which is
what `SupervisedProtocol` did; without an owner the release future awaits
`join` and the entry is removed immediately. `HandleStore` confines handles to
the principal that opened them: the detached store traits act as
`Principal::ANONYMOUS`; use `read_as`/`write_as` with a `Caller` to name one.
Budgets, faults, random ids, ageing and supervision come from `HandleConfig`.
Random ids come from the OS CSPRNG (`getrandom`); on `wasm32-unknown-unknown`
a store configured `with_random_ids` refuses to open handles. Opens
abandoned after `cx.admit` under an owner are finished by the owner, which
then closes and joins the handle; before admission, or without an owner, an
abandoned open future is simply dropped — so do the work that needs cleanup
inside the future, after `admit`.

`OwnerHandle::open` and `OwnedResource` are gone; port an opener to a
protocol:

```rust
// 0.4
let resource = owner.open(64, |_cancel| async move {
    let value = start_remote().await?;
    Ok((value, move || async move { stop_remote().await }))
}).await?;

// 0.5
struct Remote;
impl HandleProtocol for Remote {
    type Handle = Started;
    fn open(&self, cx: HandleCx, _request: Value) -> DetachedFuture<Opened<Started>> {
        Box::pin(async move {
            cx.admit(64)?; // registers cleanup with the owner first
            Ok(Opened::Handle(start_remote().await?))
        })
    }
    fn close(&self, handle: Arc<Started>) {
        handle.request_stop(); // must not block
    }
    fn join(&self, handle: Arc<Started>) -> DetachedFuture<()> {
        Box::pin(async move {
            handle.stopped().await;
            Ok(())
        })
    }
    fn read(&self, handle: Arc<Started>, sub: Path) -> DetachedFuture<Option<Record>> {
        todo!("serve reads below outstanding/{{id}}")
    }
    fn write(&self, handle: Arc<Started>, sub: Path, data: Record) -> DetachedFuture<Path> {
        todo!("serve writes below outstanding/{{id}}")
    }
}

let store = HandleStore::with_config(Remote, HandleConfig::default().with_owner(owner));
let handle = store.clone().write_detached(&path!(""), Record::parsed(Value::Null)).await?;
```

### Budgets and wire

Budgets count per **scope** (a `Principal`'s scope, such as a state view),
shared by every owner in it; visibility and release stay per principal. A
scope over `faults` drops its own oldest fault, and a store over `max_faults`
drops the oldest fault of the scope holding the most (never from a scope
holding fewer than the inserting scope; the inserter's own on a tie).
`HandleConfig::default()` is bounded (`DEFAULT_HANDLES` 64 and
`DEFAULT_FAULTS` 64 per scope, `DEFAULT_MAX_HANDLES` 1024 and
`DEFAULT_MAX_FAULTS` 256 per store); a store that relied on unbounded handles
must set `with_handles`/`with_max_handles` explicitly (`usize::MAX` lifts a
bound).

| 0.4 | 0.5 |
| --- | --- |
| root / `outstanding` → bare path strings | `{"items": [{"path": "outstanding/{id}", "type": …}, …]}` (typed by `HandleProtocol::handle_type`, default `"handle"`); `items/…` reads back |
| `outstanding/abc`, `outstanding/05` → absent | `InvalidArgument` |
| a fault's sub-paths → the whole fault | navigate the fault's value |
| non-Null write to an unknown handle → `Conflict` | `NotFound` (as are writes to non-handle paths and below unknown handles) |
| released supervised handle | reads `Ok(None)` |
| `StreamReadiness` field `released` | `closed` |
| `StreamStore` root, unknown paths → `NotFound` | root reads the readiness snapshot; unknown paths read absent; `rx/{max}` takes a canonical decimal |

A protocol's read of the handle itself (`sub` empty) must answer `Some` for a
live handle: the listing links to it.

`HandleStore::join(timeout)` closes the store and then waits for the joins of
unsupervised handles nobody else awaited (handles the store closed itself,
releases whose future was dropped, and opens still in progress), returning a
`JoinReport { remaining, failures }`. Call it on shutdown of a store without
an owner; supervised cleanup is joined through the owner. A deferred join may
first be polled once, with a no-op waker, on the thread that closed its
handle (never outside a Tokio runtime), so a protocol's `join` future must
tolerate that.

### Stop verbs and constructors

`close()` requests cleanup without blocking; `join(timeout)` waits and
reports.

| 0.4 | 0.5 |
| --- | --- |
| `Owner::cancel()` | `Owner::close()` |
| `Owner::close(t).await` | `Owner::join(t).await` |
| `Owner::join().await` | `Owner::join_indefinitely().await` |
| `OwnerHandle::{cancel, close(t)}` | `OwnerHandle::{close, join(t)}` |
| `Registration::{release, close(t)}` | `Registration::{close, join(t)}` |
| `OwnedTail::release` | `OwnedTail::close` (and `join(t)`) |
| `CleanupSupervisor::close(t)` | `CleanupSupervisor::join(t)` |
| `BlockingStore::close().await` | `close()`, then `join(t).await` (closes first; returns `bool`: whether in-flight work finished) |
| `DuplexStream::release` | `DuplexStream::close` (nothing to join) |
| `DuplexStream::pair(n)` → `(Self, Self)` | → `Result<(Self, Self), Error>` (zero capacity is `InvalidArgument`); `store()` takes `self: &Arc<Self>` |
| `Router::new(..)` → `Arc<Router>` | `Router::shared(..)` (or `Arc::new(Router::new(..))`) |
| `CallBudget::new(..)` → `Arc<CallBudget>` | `CallBudget::shared(..)` |

`HandleStore::join(t)` returns a `JoinReport`. `Client` no longer implements
the async/detached reader and writer traits; call its inherent methods or use
it as `SharedReader`/`SharedWriter`. `Client::owned_by` deduplicates owners
by `OwnerKey`.

## state (and the merged `structfs-profiles`)

| 0.4 | 0.5 |
| --- | --- |
| `structfs_profiles::{Profile, Implementation, Declaration}` | `structfs_state::profiles::{Profile, Implementation, Declaration}` |
| `structfs_profiles::{Input, InputEnvelope, SessionStatus, Phase, OperationStatus}` | `structfs_state::profiles::X` |
| `structfs_profiles::{Durability, CommitAck, Approval, ProcessRequest}` | `structfs_state::profiles::X` |
| `structfs_profiles::{Profiled, HeadlessHost, Session, OperationHandle}` (`host`) | `structfs_state::profiles::X` (`runtime`, default) |
| `structfs_profiles::Token` | `structfs_state::Token` |
| `ChangePage { items, next, done }` | `ChangePage` = `Page<Change, Token>` (same fields) |
| `SnapshotPage { token, items, next, done }` | `SnapshotPage { token, page: Page<Node> }`: read `snapshot.page.items` |
| `State::new(..)` | `State::shared(..)` |
| `Profiled::new`, `OperationHandle::start`, `HeadlessHost::open` → `Arc<_>` | → `Self` (`HeadlessHost::open` → `Session`), inside the same `Result` |
| `StateHandle::release().await` | `StateHandle::close().await` (`Result<(), ClientError>`; no `join`) |
| `Session::release()` | `Session::close()`, then `join(t).await` |
| `OperationHandle::release()` | `OperationHandle::close()`, then `join(t).await`; `cancel()` is unchanged |
| `ResourceKind::Registration` for an operation's result | `ResourceKind::Retained` |
| `Request { .. }` literal | `Request::new(command)` |

`Profiled` did not move into `structfs-service`: it validates `Declaration`s,
which live in `structfs-state`, and service does not depend on state.
`ClientError`, `Request`, `Projection` and the profile schema types are
`#[non_exhaustive]`. `Projection::from_nodes` is crate-private: get
projections from `StateClient` snapshots.

**Budgets.** `StateLimits::handles` is a per-view budget, shared by every
owner-bound client of that view (and the view's fault bound); the new
`max_handles` (default 256) is the global ceiling. A deployment that used
`with_handles(n)` as a total cap should also set `with_max_handles(n)`.
State handle ids are random decimal `u64`s, visible only to the view and
owner that opened them. Give each block or tenant its own `state.view()` (or
bind clients with `owned_by`) for isolation.

**Wire.** A view's outstanding handles are a `HandleStore`:

| 0.4 | 0.5 |
| --- | --- |
| released/unknown/foreign `outstanding/{id}` reads `Reply::Error(Closed)` | reads absent (`None`); `StateClient` and the guest SDK still return `Fault::Closed` |
| release: write Null to `outstanding/{id}/release` | write Null to `outstanding/{id}` (the old path still accepts Null; any other value is `InvalidArgument`) |
| non-Null write to `outstanding/{id}` | `Conflict` |
| read `outstanding` | `{"items": [{"path": "outstanding/{id}", "type": "state-handle"}, …]}` |
| read a root `Capabilities` field (`version`), or `operations` | the field; `operations` reads as its write schema (both were `PermissionDenied`) |
| read `outstanding/{id}/status` (any reply field) | the field (was `NotFound`) |
| read any other unknown view path | absent (was `PermissionDenied`) |
| `snapshot/05`, `changes/007` | `InvalidArgument` (were cursor 5 and 7) |

Page wire forms are unchanged. Every page is `structfs_service::Page`:

```json
{"items": [], "next": 0, "done": false}
```

with a `u64` cursor for `OwnedTail` reads and snapshot pages, and a `Token`
cursor for change pages. A snapshot page flattens its page beside the pinned
snapshot's token: `{"token": {"epoch": "…", "revision": 3}, "items": [ … ],
"next": 4, "done": true}`.

## http

| 0.4 | 0.5 |
| --- | --- |
| `AsyncHttpBrokerStore` | `BackgroundHttpBrokerStore` |
| `HttpExecutor::execute(&self, &HttpRequest) -> Result<HttpResponse, String>` | `BlockingHttpExecutor::execute(..) -> Result<HttpResponse, Error>` |
| `ReqwestExecutor` | `BlockingReqwestExecutor` |
| `Method::from(http::Method)` | `Method::try_from(http::Method)?` |
| `SerializableReference`, `SerializableTypeInfo` | `structfs_core_store::{Reference, TypeInfo}` (same wire form) |
| `Error::Http` always present | only with the `blocking` or `streaming` feature; gate matches on it |
| `HttpRequest { .. }` / `HttpResponse { .. }` literals | `new` and builders (`HttpRequest::post(path).with_json_body(..)`, …); `#[non_exhaustive]` |
| `response.body_text` always filled | `response.text()` (see below) |
| REPL mount `asynchttpbroker` | `backgroundhttpbroker` (old tag still accepted) |

**Typed errors.** Match on core error kinds instead of `Store` strings:

| Cause | 0.5 error |
| --- | --- |
| transport timeout | `DeadlineExceeded` |
| connect failure from io `ConnectionRefused`/`ConnectionReset` | `Overloaded` (other connect failures, e.g. DNS or TLS, stay `Store`) |
| bad URL, method or header | `InvalidArgument` |
| body over the cap | `Error::BodyTooLarge` (`ResourceLimit`) |
| `HttpClientStore` status 401/403 | `PermissionDenied` |
| `HttpClientStore` status 404 | `NotFound` on writes; a 404 read is `Ok(None)` |
| `HttpClientStore` status 408/504 | `DeadlineExceeded` |
| `HttpClientStore` status 429/503 | `Overloaded` |
| `HttpClientStore` other non-2xx | `Store` |

The brokers return non-2xx responses as ordinary `Ok` responses.

**Requests and handles.** `HttpRequest` rejects unknown fields. Broker root
writes must parse as an `HttpRequest`; one that does not is
`InvalidArgument` (0.4: a JSON decode `Codec` error). Unknown handles read
`Ok(None)` in both brokers; a non-Null write to an unknown handle is
`NotFound`, while Null is an idempotent no-op. At an `HttpClientStore` root
only, a map with a `method` or `path` key is a request and anything else is
POSTed; to POST a body that has its own `method` or `path` key, wrap it:
`{"method":"POST","body":{...}}`.

**Read consistency.** Both brokers are read-consistent, which changes some
reads:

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

Code that followed the `response`/`wait` links out of `meta` should read
`outstanding/{id}/response` or `outstanding/{id}/response/wait` directly (the
description entries name them). `HttpClientStore` `docs/...` navigates too.

**`HttpClientStore` confinement.** Requests stay below the base URL. The base
is a directory (`https://api.test/v1` + `users` is `/v1/users`, not
`/users`); a base that is not http(s) or carries a query or fragment is
refused. Absolute URLs, scheme-relative `//host` (and `\\host`), `.`/`..`
segments in any spelling (including servlet path parameters, `..;x`),
encoded `/` or `\` in a segment and control characters are
`InvalidArgument` and nothing is sent; `Host`, `:authority` and hop-by-hop
headers are refused. To reach other URLs opt in with `with_any_origin()`;
default headers (`with_default_header`, e.g. `Authorization`) are then sent
only to URLs below the base. Writing Null to a client path sends `DELETE`
(a 404 counts as deleted) instead of POSTing `null`.

**Redirects.** `BlockingReqwestExecutor::new` and `AsyncReqwestExecutor::new`
follow only same-origin redirects (0.4: reqwest's default, up to ten hops to
any host, replaying custom headers); construct with
`with_redirect_policy(timeout, policy)` for `RedirectPolicy::none()` or
`RedirectPolicy::below(base)`. `HttpClientStore::new` follows only redirects
below its base, so a server redirecting elsewhere now yields a status error
(the 3xx) where 0.4 returned the target's response.

**Bodies and bounds.** `HttpResponse` stores the body once: `body` is the
parsed JSON and `body_text` is absent, or `body` is Null and `body_text`
holds the text (lossy UTF-8; 0.4 decoded by charset and always filled
`body_text`). Use `HttpResponse::text()` for the text either way. The
blocking executor caps bodies at `DEFAULT_MAX_BODY_BYTES` (16 MiB;
`with_max_body_bytes`), enforced while reading; the streaming executor
takes the same opt-in cap. The brokers are bounded by `BrokerLimits`
(`max_handles` 256, `max_in_flight` 16): a write past `max_handles` live
handles is `Overloaded`; build with
`HttpBrokerStore::with_limits(executor, limits)` or
`BackgroundHttpBrokerStore::with_limits(executor, timeout, limits)`. The
background broker runs requests on a bounded blocking pool (0.4: one OS
thread per write), and releasing a handle abandons its request: a queued
one never runs, an executing one's result is discarded. A background
request whose executor panics is `failed`, not pending forever. Both
executors validate requests (headers included) when `execute` is called;
headers use insert semantics. SSE skips a leading UTF-8 BOM.

## sys

| 0.4 | 0.5 |
| --- | --- |
| `write random/bytes` | `read random/bytes/{n}` (returns bytes; capped at `MAX_RANDOM_BYTES`, 1 MiB) |
| `random/u64`, `time/monotonic`, fs handle `position`, handle `meta` `size` → `Integer` | `Value::Unsigned` |
| env writes change the process environment | an in-process overlay; the process environment is never mutated |
| `EnvStore::overrides()` → borrowed map | an owned map |
| `ProcStore` unit struct | `ProcStore::new()` (or `ProcStore::rooted(env)`) |
| unknown open modes and encodings | `InvalidArgument` (`create_new`, alias `createnew`, is accepted) |
| process-wide handle ids, unbounded | per-store ids, at most `DEFAULT_MAX_HANDLES` (256) open (`ResourceLimit` beyond) |
| `write fs/stat` → the request path | a `results/{id}` path holding the metadata (as does the new `fs/readdir`); at most `DEFAULT_MAX_RESULTS` (256) retained, oldest evicted (`FsStore::with_max_results(n)`) |
| `handles/05`, `at/05`, `len/03` | `InvalidArgument` (`random/bytes/05` reads absent) |
| env variable `NAME` at `env/NAME` | at `env/{PathComponent::encode(NAME)}` (`_`, `my-var`, `1X` read back at their spellings); an empty name, a name with `=` or NUL, or a value with NUL is `InvalidArgument` |

**`SysStore::rooted` no longer exposes the host.** It now serves an empty
`env` (and `proc/self/env`, the same view), and `proc/self/cwd` reads `"/"`
and refuses writes (`PermissionDenied`; 0.4 changed the process cwd). Give a
rooted store chosen variables with
`SysStore::confined(FsStore::rooted(dir)?, EnvStore::allowlisted(["HOME"]))`
or `EnvStore::from_vars(..)`. `pid`, `args`, `exe`, `time` and `random` are
not confined. A rooted fs reports paths relative to its root
(`handles/{id}/meta.path` is `/sub/f.txt`, not the host path).
`SysStore::new()` is unchanged and unconfined.

**Read consistency.** fs action paths (`open`, `stat`, `readdir`, `mkdir`,
`rmdir`, `unlink`, `rename`) read as their schema instead of `None`; fs
`meta/handles/{id}` links `at` to `meta/handles/{id}/at` (0.4:
`handles/{id}/at`, never readable) and gains a `meta` link; reads of an
unknown handle id (`handles/{id}...`, `meta/handles/{id}...`) are absent
instead of `NotFound`; a malformed `results/{name}` is `InvalidArgument`
instead of absent. `docs` gains `children` (the subsystem names).

## repl

| 0.4 | 0.5 |
| --- | --- |
| `structfs_repl::run() -> std::io::Result<()>` | `run(edit_mode: Option<EditMode>) -> Result<ExitReason, IoError>` |
| `structfs_core_store::MountConfig` | `structfs_repl::MountConfig` |
| `StoreContext::read_as_json(&path)` | `ctx.read(&path)` (an `Option<Value>`), converted with serde-store's `value_to_json` |
| `StoreContext::write_json(&path, json)` | `ctx.write(&path, value)` with `value` from serde-store's `json_to_value(json)` |
| `{"type": "structfs"}`, `{"type": "help"}`, `MountConfig::Help` | removed (`{"type": "help"}` is `InvalidArgument`; `/ctx/help` is built in; `local` takes a JSON file path) |
| `ContextError::Http` | removed; broker errors are the stores' own typed errors |
| `HelpStore::handle` | `HelpStore::with_shared_state` |
| `DocsIndex::{list_topics, list_topics_full}`, `RegisterStore::{get, set, list}`, `store_context::parse_register_path` | the stores' `read`/`write`, or `StoreContext::{get_register, set_register, list_registers}` |
| `HelpStoreState::{index_docs, register_redirect}` → `()` | → `Result<(), Error>` (refuse `meta` and `search`) |
| `ReplCore` (fixed factory) | `ReplCore<F>` (default `CoreReplStoreFactory`); `ReplCore::with_context(ctx)` runs an existing `StoreContext`; `commands::execute` is generic the same way |
| `InputLine`/`PromptConfig` literals | `InputLine::new(line)`, `PromptConfig::new(mounts, path)` |

`DefaultMount`, `DocsManifest`, `RedirectInfo`, `HelpStoreState`,
`CommandSpec`, `InputLine`, `Output`, `PromptConfig`, `CommandResult` and
`ContextError` are `#[non_exhaustive]`. `StoreContext::mount_store(path,
store)` mounts a pre-built store.

**Confining a REPL.** Rooting `sys` alone leaves `local`/`log`/`recording`
(host paths) and `http` mounts open. Use
`StoreContext::confined(ConfinedReplStoreFactory::new(root)?)`, which roots
`sys`, keeps file-backed mounts inside `root` (by
`structfs_sys::confine_path`, the rooted fs's own rule: a path through a
dangling symlink is refused), and refuses the network unless
`with_network(true)`.

**Registers** follow Null-as-deletion: `write @x null` (or Null to
`/ctx/registers/x`) deletes the register, and Null to `@x/sub` removes that
node as `Value::remove` does (0.4 stored a Null). `@name` addresses the
register by `PathComponent::encode(name)`, so `@my-reg` works. Capturing an
absent result (`@x read /missing`) leaves the register unchanged (it would
otherwise now delete `@x`). A register named `docs` is refused. `cd` is no
longer capturable (`@r cd /x` is not a capture); `cd @reg` now enters the
register (every path command resolves `@reg`, `*@reg` and relative paths
with one function).

**Listings changed shape:**

| Read | 0.4 | 0.5 |
| --- | --- | --- |
| `/ctx/registers` | array of names | `{"alpha": {"path": "alpha", "type": {"name": "register"}}}`; take the keys (`StoreContext::list_registers` does) |
| `/ctx/help` | array of topic names | `{"ctx/sys": {"path": "ctx/help/_N_…", "type": {"name": "help-topic"}}}`: topic → Reference to `ctx/help/{encode(topic)}` |
| `/ctx/help/meta` | array | redirect info keyed by topic; one topic at `meta/{encode(topic)}[/field]` (`meta/{n}` is gone) |
| `/ctx/help/search` | `{error, usage}` map | a usage string |
| `/ctx/help/search/ctx/sys` | query `ctx/sys` | query `ctx`, navigating `sys` in the result; spell multi-segment queries with `PathComponent::encode` |
| `/ctx/mounts` | array of `{path, config}` | map name → config (see core-store); `ls /ctx/mounts` shows `ctx/sys (_N_…)` |
| `/rec` (a `recording` mount) | name → description string | name → Reference (type `log` or `recording-directory`); a log's root links are rebased onto its path |

Both `/ctx/help/{spelling}` and `/ctx/help/ctx/sys` read the docs through
redirects. A mount whose help address would be `meta` or `search` gets no
redirect and is no topic.

**`recording` mounts** address directory and log names by their
`PathComponent::encode` spelling (so `fw-demo` recordings mount; 0.4 refused
them). They refuse `a.jsonl` beside `a.transcript.jsonl`, skip symlinks, and
report an unlistable directory, a path that is not a directory, one with no
logs or a top-level `docs`, or a name that is both a log and a directory as
`InvalidArgument`.

**Edit mode.** `--vi`/`--emacs` beat `STRUCTFS_EDIT_MODE`; an inputrc `set
editing-mode` now beats a vi-family `EDITOR`/`VISUAL`; an unrecognised
`STRUCTFS_EDIT_MODE` is reported on stderr. Emacs-mode Ctrl-D exits on an
empty line (0.4 cleared the line).

## net (new in 0.5)

`structfs-net` is new, so nothing migrates from 0.4; for code written
against earlier 0.5 snapshots of it:

| Before | After |
|---|---|
| `Policy<N>`, `Union<A, B>`, `Resume<N>` served any `DetachedStore + Clone` | their providers must also be `Sync` (an operation holds them weakly once started) |
| a combinator's parked read kept its providers alive | it holds them strongly only until its first inner operation starts; dropping the view's last handle then closes its handles and fails the read `Cancelled` (an operation created while the view lives never fails for being polled late) |
| `Policy` showed outbound `local` ports from a built-in counter | ports are rewritten only with `Policy::ephemeral_ports` |
| a connecting connection's `interest` was `both` | `write` until first used, then `read` (unless set) |
| `Policy` handed names to the inner provider | it resolves them (inner `resolve`), checks the address, and hands over the address; a connect whose lookup is pending returns an odd id the policy holds; inner connection `i` reads as `2i` |
| `EphemeralPorts::next() -> Option<u16>` | `-> Option<PortLease>` (`lease.port()`; dropping frees a switch reservation) |
| `DuplexStream::observe(&Arc<Gate>)` | `observe(&Arc<O>)` for any `O: StreamObserver` (a `Gate` is one) |
| `Socket` datagram queues bounded by count | also by bytes: `Limits::datagram_bytes` (1 MiB) |
| `Policy` connects were unbudgeted by the policy | counted against `Limits::conns` (opened and held) and `Limits::lookups` (64 concurrent): `ResourceLimit` beyond |

## Featherweight

### Runtime construction

```rust
// 0.4
let mut runtime = Runtime::with_handle(handle)
    .with_timeout(timeout)
    .with_metering(metering);
register_builtins(&mut runtime);
featherweight_component::register(&mut runtime);

// 0.5
let mut config = RuntimeConfig::new(handle)
    .with_timeout(timeout)
    .with_metering(metering);
register_builtins(&mut config);
featherweight_component::register(&mut config);
let runtime = Runtime::new(config);
```

| 0.4 | 0.5 |
| --- | --- |
| `Runtime::new()`, `Default for Runtime`, `Runtime::with_handle(h)` | `Runtime::new(RuntimeConfig::new(h))` |
| `Runtime::with_*` / `register_*` | `RuntimeConfig::with_*` / `register_*` (`register_builtin`, `register_loader`, `register_artifact`, `register_core_artifact`) |
| `Runtime::with_provider_limits(limits)` | removed |
| (a loader engine per artifact) | `RuntimeConfig::with_core_engine(engine)` shares one `CoreWasmEngine` |
| `runtime.instantiate(&def, imports, base_dir)` from async code | `runtime.instantiate_async(&def, imports, base_dir).await` (the sync form blocks the thread while it reads files and compiles wasm) |

### Engines, blocks and adapters

| 0.4 | 0.5 |
| --- | --- |
| `Metering { fuel, epoch_interval }`, `Metering::disabled()` | `Metering::with_fuel(n)` or `Metering::default()` (unbounded); the epoch interval belongs to the engine |
| `CoreWasmEngine::epoch_interval` | `CoreWasmEngine::with_epoch_interval(compile_parallelism, max_sessions, memory_limit, interval) -> Result<Arc<CoreWasmEngine>>`; `ComponentEngine::with_epoch_interval(interval)` |
| `Metering::{configure_engine, arm_store, start_ticker}` | `#[doc(hidden)]` `featherweight_runtime::adapter` hooks |
| `CoreWasmBlock::from_file(path)` | `engine.prepare(bytes).await?` (`prepare(self: &Arc<Self>, bytes: Vec<u8>)`) |
| `register_core_artifact(name, block)` | `config.register_core_artifact(name, Arc::new(engine.prepare(bytes).await?))` |
| `CoreWasmBlock::manifest()` → `Result<Vec<u8>>` | → `&[u8]` |
| `ExecutionPolicy { .. }` literal | `ExecutionPolicy::default().with_fuel(..).with_deadline(..)` |
| `featherweight_component::WasmBlock` (`new`, `from_file`, `manifest`, sync `run`) | `ComponentEngine::new()?.prepare(&bytes)?.manifest()` to inspect; run through a loader |
| `ComponentLoader` (unit struct) | `ComponentLoader::new()` or `ComponentLoader::with_engine(engine)`; `featherweight_component::register(&mut config)` |
| `WasmBlockState` | private |
| adapter `tokio::task::spawn_blocking(work)` | `featherweight_runtime::blocking(work)` (same `Result<T, JoinError>`), or simulated calls to peers time out |
| an adapter's own `wasmtime` dependency | `featherweight_runtime::adapter::wasmtime`; enable `featherweight-runtime`'s `component-model` feature for the component model (`bindgen!({.., wasmtime_crate: featherweight_runtime::adapter::wasmtime})`); install `adapter::store_limits(..)` as the store limiter |

### State, errors and lifecycle

| 0.4 | 0.5 |
| --- | --- |
| `HostStore` sync `Reader`/`Writer` | async only: `store.read(path).await`, `store.write(path, data).await` |
| `Arc<BlockCell>` from `cell`, `public_cell`, `Namespace::cell` | `BlockView` (`state`, `last_error`, `exit_code`, `status_value`, `usage`, `wait_terminal`, …); `cell(name)` → `Option<BlockView>` |
| `BlockCell`, `BlockEvent`, `ServerRequest`, `GrantStore`, `SessionLog`, `Target`, `WiringTable` | crate-private |
| `SessionBudget`, `SessionPermit`, `SessionLimits`, `SessionBudgetSnapshot`, `SessionUsage` | removed |
| `DriverCapabilities`, `DriverControl`, `AssemblyInstance::{driver_control, provider_owner}` | removed |
| `RuntimeError::Wasm { operation }` for compile/worker failures and missing policies | `HostPanic`/`ExecutionLost`, `Policy`; also new `Admission`, `EngineConfig`, `AlreadyJoined` |
| `ExecutionOwner::cancel()` | `ExecutionOwner::close()` (requests cleanup without blocking; `join()`/`wait(t)` wait and return the host) |
| `protocol::err_response(..)` | `protocol::error_to_response(&error)` |
| malformed server responses → `Conflict`/`Store` | codec errors (`ErrorKind::Codec`) |
| malformed request/event envelopes (`RequestEnvelope`/`EventEnvelope::from_value`) → `Store` | `InvalidArgument` |
| `iso/timers` under simulation → `Store` | `Conflict` |
| `timers/01` cancels timer 1 | only the canonical `timers/1` names it; a padded id cancels nothing |
| dropping the last `Arc<AssemblyInstance>` left its blocks running | requests an immediate shutdown (joined in the background); still call `shutdown(timeout)` to wait and get the report |
| `ErrorKind::from_wire("not_readable" / "not_writable")` → `PermissionDenied` | no longer mapped |
| `SessionEntry::cursors_at(&entries, seq)` → `HashMap<String, u64>` | → `Result<HashMap<String, u64>, Error>`; refuses a `seq` past a gap or the end of the log |
| reading a transcript/session log root as an array | `transcript::read_log(&store).await` (or `read_log_sync` for a synchronous store); the root is `{len, entries}` |
| `HostStdio` wrote stdout synchronously | stdout and stderr go through one queue a `fw-stdout` thread writes, in order: call `console::flush_host_output(timeout)` before the process exits, and `console::host_err` for host diagnostics (`fw` flushes on every exit and on a fatal panic) |
| a guest written against the earlier `iso/console/{stdin,stdout,stderr}` shape (zaqaru's kernel; spec 09, *Migrating*) | `rx/{max}`, `tx` and `err`, with no aliases. `rx/{max}` never parks: absent is *nothing yet* (it was EOF), and EOF is an empty `Bytes`; instead of parking on `stdin`, watch (or read) `iso/console/ready`, then read `rx/{max}` until it answers absent. A `tx` write is at most 64 KiB (`InvalidArgument` beyond) and moves whole or answers `Overloaded`; read `tx/room`, watch `tx/ready` |
| `HostStdio`/`ScriptedStdio` `iso/stdio/stdin`: a line with invalid UTF-8 ended stdin | it reads with U+FFFD replacements (lossy); a line longer than 64 KiB is answered in 64 KiB pieces; `ScriptedStdio::with_input` queues each line with a `\n` after it and reads back by splitting on `\n`, so a given line containing `\n` reads as several lines |
| a diverged replay failed the operation (a block could swallow it and exit 0) | the run fails with the divergence, and every later operation fails with it; a transcript that runs out after shutdown was requested answers `Cancelled` |
| a seek horizon past a transcript's end handed off to the live run early | refused as `Conflict` ("cannot seek to operation N: the transcript holds only M operations") |

`ExecutionScope::cancel` and `AssemblyRequest::cancel` are unchanged — they
cancel in-flight calls and own nothing to close. `AssemblyInstance` is
`#[non_exhaustive]`.

`shutdown(timeout)` is one deadline for the whole tree; pass a non-zero
timeout if you expect children to finish gracefully. The tree now includes
assemblies the instance's blocks spawned through `iso/proc`: their unjoined
blocks appear in `ShutdownReport::remaining`, so budget the deadline for
them. Assemblies spawned through `Runtime::management_store` remain the
host's to release.

Definitions that wire one prefix twice in the same block, or wire at or
beneath `config` in a block that has `config`, are rejected (the parser and
`instantiate` both run `AssemblyDef::validate_wiring`). Rename the mount.

### wasi, guest and `fw`

- wasi: build `OpenFlags` with
  `OpenFlags::default().with_write(true).with_create(true)` instead of a
  struct literal. Each file is capped at 64 MiB by default; raise it with
  `WasiIso::with_max_file_size(n)` (and `MemFiles::with_max_file_size(n)`).
  Expect `EFBIG` (22) from `fd_write` past the cap, and `EOVERFLOW` (61)
  instead of `EINVAL` from an `fd_seek` that overflows. `errno_from_error`
  maps `ResourceLimit` to `ENOSPC` (51; was `EIO`), and `MemFiles` refuses
  a non-byte payload or a Null append/positioned write as `InvalidArgument`
  (`EINVAL`; was `EIO`).
- guest: replace `sdk::structfs_read(p)` with
  `sdk::read_typed(p).map_err(|e| e.message)` and `sdk::structfs_write(p, d)`
  with `sdk::write_typed(p, d).map_err(|e| e.message)` — or keep the typed
  `HostError` and match on its status (`sdk::status`). `state::Handle::release()`
  is `close()`. `sdk::{ValueError, HostError, CodecDiagnostic}` and
  `state::Error` are `#[non_exhaustive]` (add wildcard arms; build a
  `HostError` with `HostError::from_diagnostic`). Build the reference guest
  with `--features reference-guest`; the `profiles` feature is `state`.
- `fw run` and `fw shell` exit with the public block's exit code (a code
  outside 0..=255 exits 1) and never exit 0 after a non-quiescent shutdown.
  Scripts that relied on `fw` exiting 0 for a block that returned non-zero
  must check the code.

## Browser host

- `WorkerHost.request` rejects (with a `StoreError` whose code is
  `status.OVERLOADED`) once the guest is gone — handle the rejection.
- `iso/random/bytes/{n}` answers a `Uint8Array`. Write payloads decode
  floats as `JsonFloat` (use `.value`) and large integers as `RawJson`;
  live `iso/random/int` is a `RawJson` full-range i64, not a safe-integer
  number. `PreambleProfile.clockTicks` is a `bigint`;
  `SeededSources.advanceAfter` and `fastForward` accept `bigint`.
- Transcript and session JSONL lines are canonical (sorted keys).
- `preambleProfile(lines, until?)` takes the whole transcript and a horizon
  in operations, not a line prefix (`preambleProfile(lines.slice(0, n))`
  becomes `preambleProfile(lines, n)`). `PreambleProfile.entropyWords` is a
  `bigint`; `SeededSources.fastForward` accepts one. `operations(lines)` is
  an iterator (`[...operations(lines)]` for an array). A `ReplayingStore`
  whose `until` is past the transcript's end throws `CONFLICT`. A
  `Positioned` passed to `tapStore` may implement `linked()`, read after
  each operation.
- A replay divergence fails the run: `WorkerHost.finished()` and
  `shutdown()` reject with `DivergedRun` (they resolved with whatever exit
  code the guest returned) and `divergence()` holds it; every later
  operation fails with the same error. A transcript that runs out after
  `shutdown()` was asked answers `cancelled` instead. Handle the rejection.
- With a console attached, `iso/log/{level}` lines also go onto its
  stderr (`[level] block: text`, `\r\n` while raw), behind earlier stdout;
  `onLog` is still told, so a page rendering both shows each line twice.

## Isotope spec and wire

| 0.4 | 0.5 |
| --- | --- |
| Block ABI status -9 for an invalid argument | -10 (0.4 SDK guests see it as an unknown error; rebuild against the 0.5 SDK) |
| server-protocol error types | add `no_route` and `invalid_argument`, plus optional `path`, `component`, `position` fields |
| transcript/session-log error kinds | add `invalid_argument`, `invalid_path`, `codec` |
| `iso/self`, `iso/shutdown`, `time`, `random`, `log`, `stdio`, `timers` read absent or partial | every section reads as a map (`iso/self` → `{id, state, args, interface?, last_error?}`, `iso/shutdown` → `{requested, mode?}`) |
| `iso/time/now` RFC 3339 with nanoseconds (native, live) | exactly `YYYY-MM-DDTHH:MM:SS.mmmZ` on every host; read `iso/time/now_unix_ns` for finer resolution |
| `iso/time/after/{ms}` any span | spans past 9223372036854 ms are `invalid_argument` |
| `iso/random/bytes/{n}` with an unparsably long `n` → `invalid_argument` (native) | `resource_limit` |
| transcript floats and key order host-specific | floats render as serde_json (ryu) renders them; keys sorted by UTF-8 bytes |
| one transcript line per operation (besides class records) | a repeat line `{"op": "repeat", "period": k, "count": m}` stands for `m` operations, each the one `k` before it (spec 12, *Repeated Operations*); count and walk operations with `transcript::operations(&lines)?` (it returns `Result`; browser: `operations(lines)`), not by lines; every operation a repeat line stands for links it in the session log |

Readers of transcripts written by 0.4 hosts should not expect byte-identical
re-recordings.

## namecode 0.2.0

- MSRV 1.96. `encode` is not idempotent (`encode("")` is `"_N_"`, and every
  `_N_`-prefixed input is encoded), so never re-encode an encoded name; use
  `encode_forced` when a guaranteed `_N_` form is needed and `is_encoded` to
  test for one. `decode` is strict: it rejects uppercase digits and any
  non-canonical input (`DecodeError::NonCanonical`) that 0.1.1 accepted;
  add a wildcard arm to `DecodeError` matches.
- The `namecode decode` CLI answers a passthrough identifier with itself;
  scripts that relied on it failing for non-encoded input pass `--strict`
  (accepted in any position). Any other argument starting with `--` is a
  usage error (exit 2), where 0.1.1 encoded or decoded it as an input. To
  pass an input that starts with `--`, put `--` before it
  (`namecode encode -- --flag`).
