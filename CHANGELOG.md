# Changelog

## Unreleased (0.5.0)

0.5 is a breaking release guided by the
[2026-09-17 code audit](docs/code-audit-2026-09-17.md). See
[migration](docs/migration-0.5.md) for rename tables.

In this checkout every workspace crate is versioned 0.5.0 and `namecode` is
versioned 0.2.0 (its strict decode, non-idempotent encode and MSRV 1.96 are
breaking); none is published yet. `structfs-handles` and `structfs-profiles`
end at 0.4.0: they are merged into `structfs-service` (`handles`) and
`structfs-state` (`profiles`) and are no longer released.

### Added

- core-store: `Error::InvalidArgument` for caller mistakes, distinct from
  `Conflict` (state conflicts) and `ResourceLimit` (capacity).
- core-store: `OverlayStore` and `MountStore` forward `read_children` and
  `read_children_page`; conformance checks paging and raw-record writes.
- core-store: `conformance::check_read_consistency(store, root, max_depth)`
  (and `check_read_consistency_with` + `ReadConsistency` for a read budget
  and reference-resolution scope) certifies the read-consistency rule: every
  key or index a read lists reads back beneath it, equal or abbreviated by a
  `Reference` whose target reads the same; `read_children` names are single
  readable components. `conformance::check_non_component_keys` (part of
  `check_conventions`) certifies key addressing. `PathComponent::key_of`
  inverts `PathComponent::encode`.
- core-store: `Value::read_listing(rest, invalid)`, the shared rule for
  reading beneath an id-keyed collection's listing: listing keys (resolved
  with `key_of`) navigate it, any other first component is the caller's
  `invalid(id)` error. The sys fs store and the HTTP brokers use it (sys
  previously matched listing keys by raw name, not by `key_of`).
- core-store: `PathComponent::id_of`, the one canonical id parser (id `n`
  is addressed only by `n.to_string()`; `05`/`+5` address nothing).
  `HandleStore` routing, the HTTP brokers and the sys fs store use it, so
  `outstanding/05` no longer answers as handle 5; handles conformance gains
  `check_ids_have_one_spelling` (part of `check_handle_conventions`).
- core-store: `ChildPage::new`, `TypeInfo::with_schema`, `CodecOperation::as_str`,
  `FromStr` for `CodecErrorKind`/`CodecOperation`, `MountStore::factory()`.
- namecode: `encode_forced`, `is_encoded`, `DecodeError::NonCanonical`.
- serde-store: `Limits::with_max_*` setters, `CodecProfile::has_canonical_form`,
  `write_typed_async`, `Debug` for `MultiCodec`.
- json_store: `with_limits` on `JsonFileBacking`/`JsonlFileBacking`;
  `last_failure_ambiguous()` on both backing traits.
- service/state (including the merged handles and profiles): `join(timeout)`
  on every owned resource with cleanup to wait for;
  `OwnerHandle::register_with_cancellation`; `with_*` setters on
  `OwnerLimits`, `CallLimits`, `StateLimits` (incl. `max_faults`),
  `ReadLimits`, `HandleConfig`; `new` constructors for the request and input
  types callers build (`Mount`, `Request`, `Node`, `Token`, `Declaration`,
  `InputEnvelope`, `Approval`, `CommitAck`, `ProcessRequest`, `HandleCx`,
  `Page`, `SnapshotPage`, …). Response and report types (`CloseReport`,
  `Descriptor`, `SessionStatus`, …) are read-only.
- service `handles`: features every `HandleProtocol` gets from `HandleStore`,
  configured by `HandleConfig` — per-`Principal` confinement (`Caller`,
  `read_as`/`write_as`, `handle_for`), per-principal and global handle budgets
  (`handles`, `max_handles`), typed faults returned as values
  (`Opened::Fault`, readable until released or aged out, bounded by `faults`
  and `max_faults`), random decimal `u64` ids from the OS CSPRNG
  (`with_random_ids`, via `getrandom`; refused on `wasm32-unknown-unknown`,
  which has no randomness source), and with
  `runtime` the call context in `HandleCx` (`caller.call()`: owner, deadline,
  cancellation; a provider grant via `Caller::with_grant`), handle and fault
  ageing (`max_age`, `HandleCx::expires`) and owner-supervised cleanup
  (`with_owner`, `cleanup_timeout`; the calling owner wins).
  `HandleCx::admit(bytes)` takes the budget slot and owner registration at the
  protocol's commit point. Also `HandleStore::{close, protocol}`, a `Service`
  impl for `HandleStore`, `conformance::check_handle_conventions_at` (custom
  mint path), `ResourceKind::Handle`.
- service: `Page<T, C = u64>`, the one page envelope (`items`, `next`,
  `done`), portable.
- http: `HttpRequest::url()`, `Method::{CONNECT, TRACE}`,
  `Error::{ClientBuild, Status}`, `SseFramer::{reconnection_time, last_event_id}`,
  `HttpResponse` builders.
- sys: `FsStore::rooted`/`SysStore::rooted` directory confinement (symlinks
  resolved), `fs/readdir`, real `fs/stat`, read caps (`DEFAULT_MAX_READ_LEN`),
  handle cap (`DEFAULT_MAX_HANDLES`), `MAX_SLEEP`, `read random/bytes/{n}`.
- repl: `mounts` and `ls` commands; `{"type":"local"}` (persisted JSON file) and
  `{"type":"http"}` (`HttpClientStore`) mounts; nested register writes
  (`write @reg/child v`); `EditMode` with flag > `STRUCTFS_EDIT_MODE` >
  vi-family `EDITOR`/`VISUAL` > inputrc > emacs precedence.
- structfs facade: portable `service` feature (handles and `Page`) beside the
  native `service-runtime`; portable `net` feature (no reqwest).
- featherweight: frozen `RuntimeConfig` (`RuntimeConfig::new(handle)`,
  `with_*`, `register_*`, then `Runtime::new(config)`), including
  `with_core_engine` to share one engine across runtimes; read-only
  `BlockView`; `protocol::ErrorKind` as the single error taxonomy
  (`from_status`, `table_json`, committed `error-kinds.json` for other hosts);
  `RuntimeError::{Admission, Policy, EngineConfig, AlreadyJoined,
  ExecutionLost, HostPanic}`; `CoreWasmEngine::available_sessions()`;
  `ComponentEngine`/`PreparedComponent`; guest `sdk::status` constants;
  `RuntimeError::task_failed` (a panicked runtime task is `HostPanic`, a
  cancelled one `ExecutionLost`).
- state: `StateLimits::max_handles` / `with_max_handles` (global live-handle
  ceiling, default 256). service: `BudgetAdmission::new`. wasi:
  `OpenFlags::with_{read,write,create,truncate,append}`. core-store:
  `From<Shared<T>> for SyncToAsync<T>`. serde-store re-exports `path!`.

### Changed

- **Substrate consolidation.** `structfs-handles` is merged into
  `structfs-service` as the module `structfs_service::handles` (every item
  keeps its name), and `structfs-profiles` into `structfs-state` as
  `structfs_state::profiles`. Both merged crates' last published version is
  0.4.0; they will not be published again. `structfs-service` gains a default
  `runtime` feature holding everything that needs Tokio `rt`/`time`; with
  default features disabled it (handles and `Page`) builds for
  `wasm32-unknown-unknown`, as `structfs-handles` did. The profile host pieces
  (`Profiled`, `HeadlessHost`, `Session`, `OperationHandle`) sit behind
  state's `service` feature (0.4: profiles' `host`); `Profiled` stays beside
  the `Declaration` schema it validates rather than moving to service. The
  guest SDK's `profiles` feature is folded into `state`.
- **Handle protocol.** `HandleProtocol::open(cx, request)` is asynchronous and
  returns `Opened::Handle(h)` or `Opened::Fault(value)`; opens run when the
  mint future is polled (dropping it unpolled opens nothing). `close_wait` and
  `close_complete` are replaced by `join`, and `SupervisedProtocol` by
  `HandleConfig::with_owner`: owner-supervised cleanup is built into
  `HandleStore`. An unsupervised release removes the entry at once (no
  tombstone). A non-Null write to an unknown handle is `NotFound` (was
  `Conflict`).
- **One page envelope.** `service::TailRead` is `service::Page<Vec<u8>>`;
  state's `ChangePage` is `Page<Change, Token>` and `SnapshotPage` is
  `{ token, page: Page<Node> }`. Wire forms are unchanged: `items`/`next`/
  `done` at the top level, and a snapshot page's `token` beside them.
- **Facade layout.** Every item has one path. Features and modules renamed so
  `use structfs::*` no longer shadows the `serde`/`http` crates: `serde`→`typed`,
  `json`→`persist`, `http`→`net-blocking` (new `net` is schema only),
  `http-streaming`→`net-streaming`, `sys`→`os`. Byte-layer types moved to
  `structfs::ll`; `PathPattern`/`matches_prefix_suffix` to `structfs::pattern`.
  Handles are `structfs::service::handles` under the portable `service`
  feature; routing and ownership need `service-runtime`; capability profiles
  are `structfs::state::profiles` under `state` (no `handles` or `profiles`
  feature).
- **Mount configuration.** `MountConfig` moved from core-store to
  `structfs_repl::MountConfig`. `StoreFactory` gains `type Config` plus
  `config_from_value`/`config_to_value`; `MountStore<F>` stores `F::Config`.
  Mount names are normalized paths; a duplicate name is `Conflict`; `unmount` of
  a missing name is `NotFound`; `ctx/mounts` lists names from `read_children`.
  `MountStore::list_mounts` returns `Vec<(String, Option<F::Config>)>`.
- **Persistence format.** `JsonFileBacking`/`JsonlFileBacking` write the tagged
  StructFS Value JSON v1 envelope, so bytes, non-finite floats and `u64` survive.
  0.4 plain-JSON files still load; 0.4 silently misreads files written by 0.5
  (it parses the `["structfs-value",1,…]` envelope as a plain 3-element
  array). Loads and saves are bounded by `Limits`; tagged values nest at most
  84 levels. Only failures that may have touched disk fence a store until
  `recover`. `BackedStore::root()` returns `Option<&Value>`. `LogStore`
  rejects appending Null with `InvalidArgument`.
- **namecode.** `encode("")` is `"_N_"`; every `_N_`-prefixed input is encoded,
  so `encode` is no longer idempotent; `decode` rejects uppercase digits and
  non-canonical input. MSRV 1.96.
- **PathComponent.** `encode` passes numeric strings through (`"42"` stays
  `"42"`; 0.4 gave `_N_42`) and never yields an invalid component
  (`encode("_")` is `_N__`, `encode("")` is `_N_`). `decode` still accepts
  `_N_42`, so stored names can be migrated by decoding and re-encoding.
- **serde-store.** `Profile`→`CodecProfile`; `ValueCodec::canonical()` returns
  `Result`; `ValueCodec::require_canonical` is private (set it with
  `canonical()`, read it with `requires_canonical()`); codec-taking typed
  methods take `Arc<dyn Codec>`; `Limits`, `CodecProfile`, `ValueCodec` are
  `#[non_exhaustive]`.
- **core-store.** `LazyRecord::into_record` returns `Result`. `Format` is
  `#[non_exhaustive]` (build it with the constants, `Format::new` or
  `Format::from_static`, not a `Format(cow)` literal); `PathPattern`,
  `RedirectMode` and `CodecOperation` need wildcard match arms.
- **Shared client traits.** `SharedReader::read`→`read_shared`,
  `SharedWriter::write`→`write_shared`.
- **Stop verbs.** `close()` requests cleanup without blocking; `join(timeout)`
  waits and reports. Renamed on `Owner` (`cancel`→`close`, `close(t)`→`join(t)`,
  `join()`→`join_indefinitely()`), `OwnerHandle`, `Registration`,
  `OwnedResource`, `OwnedTail`, `CleanupSupervisor`, `BlockingStore`,
  `DuplexStream` (`release`→`close`), `StateHandle`, `Session`,
  `OperationHandle`. Exceptions: `StateHandle::close` is `async` and returns
  `Result<(), ClientError>`, with no `join`; `BlockingStore::join(t)` closes
  first and returns `bool`; `DuplexStream` has only `close`. Featherweight
  `ExecutionOwner::cancel`→`close` (`join`/`wait` already wait); guest SDK
  `state::Handle::release`→`close`. `ExecutionScope::cancel` and
  `AssemblyRequest::cancel` keep their name: they cancel in-flight calls and
  own no resources to clean up.
- **Constructors** return `Self` (within `Result` where fallible) instead of
  `Arc<Self>`: `Router::new`, `CallBudget::new`, `Profiled::new`,
  `OperationHandle::start`, `HeadlessHost::open`;
  `Router::shared`/`CallBudget::shared` wrap in `Arc`. `DuplexStream::pair`
  returns `Result<(Self, Self), Error>`, and `DuplexStream::store` takes
  `self: &Arc<Self>`. `State::shared` is the only `State` constructor.
- **State provider.** The outstanding handles are a `HandleStore` (and a view
  passes the handle conformance suite, minting at `operations`). Handle ids
  are random decimal `u64`; handles and faults are scoped to the opening view
  and owner (clients sharing a view without an owner share it); foreign
  releases are silent no-ops. Rejected commands take no handle slot or owner
  registration; faults and live handles are each bounded per principal
  (`handles`) and globally (`max_faults`, `max_handles`), so one view or owner
  holding its whole budget no longer makes every other view `Overloaded`.
  Batches cost three round trips; `changes` checks the epoch locally.
- **Wire changes.** `StreamReadiness` key `released`→`closed`. A released
  supervised handle reads `Ok(None)`. Error reclassifications to
  `InvalidArgument` across core-store, handles, service, state, profiles, http,
  sys; a `HandleStore` write to a non-handle path, below an unknown handle, or
  (non-Null) to an unknown handle is `NotFound`. State: a released, aged-out,
  unknown or foreign handle reads as absent (0.4: `Reply::Error(Closed)`;
  `StateClient` and the guest SDK still report `Fault::Closed`); release is a
  Null write to `outstanding/{id}` (the 0.4 `outstanding/{id}/release` write is
  still accepted); a non-Null write to a handle is `Conflict`; reading
  `outstanding` lists the view's live handles.
- **http.** Renames: `AsyncHttpBrokerStore`→`BackgroundHttpBrokerStore`,
  `HttpExecutor`→`BlockingHttpExecutor` (returns `crate::Error`),
  `ReqwestExecutor`→`BlockingReqwestExecutor`; `From<http::Method>` is
  `TryFrom`. `Error::Http` exists only with the `blocking` or `streaming`
  feature. Errors are typed: transport timeout → `DeadlineExceeded`; a
  connect failure whose source is an io `ConnectionRefused`/`ConnectionReset`
  → `Overloaded` (other connect failures such as DNS or TLS stay `Store`);
  bad URL, method or header → `InvalidArgument`. Response statuses become
  errors only in `HttpClientStore`: 401/403 → `PermissionDenied`, 404 →
  `NotFound` (on writes; a 404 read is `Ok(None)`), 408/504 →
  `DeadlineExceeded`, 429/503 → `Overloaded`, other non-2xx → `Store`. The
  brokers return non-2xx responses as ordinary `Ok` responses.
  `HttpRequest` rejects unknown fields. At an `HttpClientStore` root, a map
  with a `method` or `path` key is a request and anything else is POSTed;
  broker root writes must parse as an `HttpRequest`. Unknown handles and meta
  paths read `Ok(None)` in both brokers; a non-Null write to an unknown
  handle is `NotFound`, a Null write is a silent no-op. A broker root write
  that is not an `HttpRequest` is `InvalidArgument` (was a JSON `Codec`
  decode error).
  The brokers and `HttpClientStore` are read-consistent (certified with
  `check_read_consistency`): `docs/...` navigates the docs (was the whole
  docs map at any depth); `queue` reads as the queue action schema (was
  `Invalid path`); `outstanding/items/...` and `meta/outstanding/items/...`
  navigate the listings, and any other name that is not an id in canonical
  decimal spelling (`abc`, and `05`, which used to address handle 5) is
  `InvalidArgument` (`Invalid handle ID`); the sync broker's
  `outstanding/{id}/{field}` navigates the response (was `Unknown
  sub-path`), executing once like the handle, and refuses other sub-paths
  before sending anything; `meta/outstanding/{id}` links
  `response` and `wait` to description entries at
  `meta/outstanding/{id}/{response,wait}` (was data links that read absent
  while pending or executed the sync request), keeps `request` as a data
  link, and serves `state`, `request` and `delete` below it; the background
  broker's `outstanding/{id}/state` and `/error` read the status fields.
  `StreamingResponse` no longer exposes reqwest/http types. SSE ids and
  `retry` persist per the WHATWG spec.
- **sys.** `random/u64` and `time/monotonic` return `Value::Unsigned`; env
  writes go to an in-process overlay (the process environment is never
  mutated); unknown open modes/encodings are `InvalidArgument`; `create_new`
  accepted (`createnew` alias); handle ids are per store, capped at
  `DEFAULT_MAX_HANDLES` open handles (`ResourceLimit` beyond); handle and
  result ids have one spelling (`handles/05` is `InvalidArgument`, not
  handle 5); writing Null to
  `fs/handles/{id}` closes it; `write fs/stat` returns a `results/{id}` path
  holding the metadata (0.4 returned the request path), as does the new
  `fs/readdir`, with at most `DEFAULT_MAX_RESULTS` answers retained;
  `random/bytes/{n}` is capped at `MAX_RANDOM_BYTES`; root and sub-store
  roots list children.
- **repl.** `asynchttpbroker` mount type is `backgroundhttpbroker` (old tag
  accepted); `run()` became `run(edit_mode: Option<EditMode>) ->
  Result<ExitReason, IoError>`; help index caches per mount; `--vi`/`--emacs`
  beat `STRUCTFS_EDIT_MODE`, `EDITOR`/`VISUAL` and the inputrc.
- **featherweight runtime.** `HostStore` is opaque and async-only; transcript
  and session logging are async end to end. `BlockCell`, `BlockEvent`,
  `ServerRequest`, `GrantStore`, `SessionLog`, `Target`, `WiringTable` are
  crate-private; `AssemblyInstance::cell(name)` returns
  `Option<BlockView>`, and `public_cell()` and `Namespace::cell()` return
  `BlockView`. `Metering` carries only fuel; epoch interruption is per engine
  and the built-in loader shares one engine per runtime (default cap 10,000
  concurrent core-wasm runs). `CoreWasmBlock` is always prepared
  (`from_file` removed; use `engine.prepare(bytes)`), and
  `CoreWasmBlock::manifest()` returns `&[u8]`. `shutdown(timeout)` works
  to one deadline for the whole tree. Engine hooks moved to the
  `#[doc(hidden)]` `adapter` module, which re-exports `wasmtime`. A failed
  compile/component worker join is `HostPanic` or `ExecutionLost` (was
  `Wasm`); a store without an execution policy is `Policy` (was `Wasm`).
- **Isotope wire.** Spec 11 status -10 is invalid argument (was -9 other).
  Server-protocol errors add `no_route` and
  `invalid_argument` types plus optional `path`, `component`, `position`.
  Transcript and session-log kinds add `invalid_argument`, `invalid_path`,
  `codec`. Every core error variant keeps its kind across a block hop, and the
  browser host records and replays the same labels as the native host.
- **featherweight component/guest/CLI.** The component adapter's `WasmBlock`
  and its sync `run` are replaced by `ComponentEngine`/`PreparedComponent`
  (which exposes only `manifest()`; run components through
  `ComponentLoader`). `ComponentLoader` is no longer a unit struct: use
  `ComponentLoader::new()` or `ComponentLoader::with_engine(engine)`.
  `featherweight-guest` no longer enables `reference-guest` by default. The
  `fw` CLI uses clap; flags are unchanged.
- **Dependencies.** `wasmtime` is a caret requirement for libraries (only `fw`
  pins `=48.0.1`); `rand` 0.9; `serde_yaml` replaced by `serde_norway`;
  unused dependencies removed across the workspace.
- `#[non_exhaustive]` on public enums and configuration structs throughout,
  including state `ClientError`, `Request`, `Projection`; service
  `BudgetAdmission` (build with `BudgetAdmission::new`), `CallContext`;
  featherweight `AssemblyInstance`; wasi `OpenFlags` (build with `default()`
  plus `with_*`); guest `sdk::{ValueError, CodecDiagnostic, HostError}` and
  `state::Error`; repl `DefaultMount`, `DocsManifest`, `RedirectInfo`,
  `HelpStoreState`, `CommandSpec`, `InputLine`, `Output`, `PromptConfig`,
  `CommandResult`, `ContextError`. Deliberately exhaustive: guest `sdk::Ret`
  (a fixed `repr(C)` ABI record) and serde-store `ExplicitOption` (a newtype
  whose tuple constructor is the API).
- core-store: `SyncToAsync` is a thin view over `Shared` (one lock, one poison
  policy).
- core-store: **key addressing is a bijection.** `Value::get`/`get_mut`/
  `set`/`remove` (and so `MemoryStore` reads, writes, deep writes, Null
  deletes and `read_children`) address map key `k` by exactly
  `PathComponent::encode(k)`. A key that is not a path component (`a-b`,
  `""`, `a/b`) is reachable through its spelling; a `_N_` component is
  decoded only when it is exactly some key's spelling, and otherwise
  addresses nothing (`set` rejects it with `InvalidArgument`); a key
  literally named `_N_x` is addressed by `encode("_N_x")`, not `_N_x`.
  `read_children` returns spellings, not raw keys.
- Lens stores follow the read-consistency rule (see
  [migration](docs/migration-0.5.md#sys-and-repl)). sys fs: write-only action
  paths (`open`, `stat`, ...) read as their schema, the node the root's
  References point at; `meta/handles/{id}` links `at` to
  `meta/handles/{id}/at` and adds a `meta` link; an unknown handle id reads as
  absent (was `NotFound`) and a malformed `results/{id}` is `InvalidArgument`
  (was absent). sys `docs` lists its topics under `children`.
- repl: **name-keyed listings are maps.** `read /ctx/registers` is
  `{name: Reference}` (was an array of names); `read /ctx/help` is
  `{topic: Reference to encode(topic)}` (was an array of topic names);
  `read /ctx/help/meta` is redirect info keyed by topic (was an array), read
  per topic at `meta/{encode(topic)}`. Bare `search` reads as a usage string;
  `search/{query}` takes one component (its `PathComponent::key_of`) and
  navigates the result beneath it. `ls` shows decoded names beside their
  spellings. `HelpStoreState::{index_docs, register_redirect}` and
  `RegisterStore::set` return `Result`, refusing the reserved names `meta`,
  `search` (help topics) and `docs` (registers) with `InvalidArgument`.
- core-store: **`MountStore`'s `ctx/mounts` is a map** from mount name to
  config (was an array of `{path, config}`); each name is read at its
  `PathComponent::encode` spelling (`ctx/mounts/ctx/sys` stays an unlisted
  alias) and `read_children` lists spellings. Every mount now also gets a
  help redirect at `ctx/help/{encode(name)}` (the topic's listed address),
  none at an address under `HELP_RESERVED` (`meta`, `search`);
  `MountStore::help_redirect(name)` finds it. `Reader::read_children`'s
  multi-segment-name exception is gone. `MountStore::mount_name_of(path)`
  names the mount a `ctx/mounts/...` write addresses; a multi-segment write
  whose first component is an existing mount is `InvalidArgument` (it
  addresses that mount's config, as reads do), and names spelled like
  encodings (`_N_…`) are refused.
- core-store: `ReadConsistency::link_base` (References are relative to the
  store that minted them; set the base to its mount point when checking a
  mount tree).

### Removed

- core-store: `Path::{from_ll_unchecked, to_ll_path, try_from_ll_path,
  from_validated_components}`, `PathComponent::validated_str`,
  `Format::{is_json, is_protobuf, is_value}`, `LLToCore`, `AsyncLLToCore`,
  `AsyncCoreToLL`, `OnlyReadable`, `OnlyWritable`, `SubStoreView`, nine
  `OverlayStore` methods and deprecated shims, `MountInfo`,
  `PathError::InvalidPath`, the duplicate `overlay_store::Store` trait
  (`overlay_store::Store` is now a re-export of the root `Store`). ll-store:
  `ll_path`, `ll_path_from_strs`.
- serde-store: `read_json*`, `write_json*`, `write_as*` (use `write_typed*`),
  `validate_value`, `MultiCodec::with_json`, and the re-exports `PathError`,
  `Store`, `AsyncStore`, `DetachedStore`, `SyncToAsync`, `SyncToAsyncLL`,
  `AsyncLLReader`, `AsyncLLWriter`, `AsyncLLStore`, `AsyncCoreToLL`,
  `AsyncLLToCore` (import the survivors from core-store).
- json_store: `InMemoryStore`, `in_memory`, `value_utils` (use `MemoryStore`).
- The `structfs-handles` and `structfs-profiles` crates (merged into
  `structfs-service` and `structfs-state`; last published as 0.4.0).
- handles: `SyncBridge` and the `sync-bridge` feature, `TailLog`, `TailPage`,
  `ByteStream`, `ByteChunk`, `HandleProtocol::{close_wait, close_complete}`,
  and the re-exports of core types (`Error`, `Path`, `Record`, `Value`,
  `Detached*`; import them from core-store). service: `RetainedBytes`,
  `Lease::strong_count`, `SupervisedProtocol`/`SupervisedHandle` (use
  `HandleConfig::with_owner`), `TailRead` (use `Page`), the `CancelToken`
  re-export at the crate root (use `structfs_service::handles::CancelToken`),
  the `AsyncReader`/`AsyncWriter`/`DetachedReader`/`DetachedWriter` impls on
  `Client`. profiles: `Token` re-export (use `structfs_state::Token`).
  structfs facade: the `handles` and `profiles` features and modules.
- http: `SerializableReference`, `SerializableTypeInfo` (core `Reference` now
  derives serde with the same wire form).
- repl: `{"type":"structfs"}` mount (never implemented), `ContextError::Http`,
  `read_as_json`, `write_json`. sys: `write random/bytes`.
- featherweight: `Runtime::with_handle`, argument-less `Runtime::new`,
  `Default for Runtime`, the `Runtime::with_*`/`register_*` builders (moved to
  `RuntimeConfig`), `SessionBudget`/`SessionPermit`/`SessionLimits`/
  `SessionBudgetSnapshot`/`SessionUsage`,
  `DriverCapabilities`, `DriverControl`, `AssemblyInstance::{driver_control,
  provider_owner}`, `Runtime::with_provider_limits`,
  `CoreWasmEngine::epoch_interval`, `Metering::disabled`, sync `Reader`/`Writer`
  impls on `HostStore` and `GrantStore`. featherweight-component:
  `WasmBlockState` is private (it was reachable only as unused public API).
- Unused dependencies: core-store `unicode-ident`, service `async-trait`.

### Fixed

- Unsound safe `Path::from_ll_unchecked` removed.
- `HandleStore` no longer leaks a tombstone per abandoned release, and reaps
  owner-cancelled and aged-out handles; supervised handles no longer linger as
  zombies after an owner closes during open; a panicking protocol `close` is
  reported as a cleanup failure instead of unwinding through the release.
- State provider: validation no longer re-encodes the whole tree per mutation
  under its lock; faults cannot exhaust handle slots or be read, released or
  evicted by other views.
- `CancelOnDrop` no longer cancels a call that completed.
- `HttpClientStore` root writes of arbitrary maps POST instead of silently
  sending a GET; a mistyped request never becomes a POST.
- sys: unbounded `len/{n}` allocation, negative sleep/seek wrap-around, and
  `random/bytes` failures on `/+=` encodings.
- repl: `mounts`/`ls` were advertised but unimplemented; prompt mount count;
  inputrc comments no longer switch to vi.
- namecode: non-canonical inputs broke round-trips (debug panic).
- Tagged JSON encoder could write values deeper than its decoder accepts.
- Persisted Null root reopens as an empty store.
- featherweight: a wasm block with an async or service session/transcript
  store no longer panics on `block_on` inside a runtime.
- featherweight: owned execution (`start_sync`/`start_async` and
  `ExecutionOwner::join`) no longer panics. A run whose worker never started
  returns the host with `ExecutionLost`; a host that panicked is returned with
  `host_panicked` set. The host is lost only if the engine panics outside
  every guarded region, which `join` reports as `HostPanic`.
- featherweight: a failed `instantiate` deregisters every block it created
  (nested included), joins started driver tasks under the cleanup supervisor,
  and releases transcript-key claims so retries keep their identities.
- featherweight: released spawn handles shut children down under supervision;
  driver task handles are stored atomically with spawning; `iso/stdio/stdin`
  runs on the blocking pool and honours shutdown; timers end with the block;
  `iso/meta` lists every served path; simulation handles deadlocks in a
  deterministic order.
- featherweight: `serde_yaml` (archived, RUSTSEC-2024-0320) replaced by
  `serde_norway`.
- State provider: one principal holding `limits.handles` live handles no
  longer starves every other view of handles.
- featherweight site: `build.sh` compiles the TypeScript browser host
  (`npm run build`) and serves its `.js` output; it copied `.mjs` files that
  no longer exist.
- repl help: the docs redirect example is `/ctx/help/ctx/sys`; the "Make HTTP
  request" example uses the execute-on-read `/ctx/http_sync` broker.
- Listed keys that did not read back: sys fs `meta/type`,
  `meta/handles/{type,items}` and `handles/items` (`InvalidArgument`),
  `results/items`, `meta/handles/{id}/state`, and the dangling
  `meta/handles/{id}` `encoding` and `at` References; sys docs `docs/title`
  and every `docs/{topic}/{key}`; sys proc `self/args/0`, `self/env/{name}`;
  repl `docs/title` and `docs/{section}/{key}`; help `meta/{topic}/{field}`
  (returned the whole redirect), array indices of the topic and redirect
  lists (now maps), and multi-component topics (now addressed by
  `PathComponent::encode`); registers `docs/{key}` (returned the whole
  document) and array indices of the name list (now a map).
- core-store: `MemoryStore` could hold a key with no address (`a-b` written
  inside a map value), and a `_N_` component could reach a plain key a second
  way; writing through a spelling inserted a shadowing literal key.
- tests/embedding exercises owned execution (`start_async` under a
  `CleanupSupervisor`, `ExecutionOwner::close`/`join`) as an outside
  consumer, replacing the deleted copy of the runtime's own suite.

## 0.4.0 — published

Published for all workspace crates on 2026-09-16; see the generated
[registry status](docs/release-status.md). Paired with the Isotope 2026-09-14
specification snapshot. Historical validation records in
[docs/history](docs/history/) do not certify this revision.

### Added

- Recoverable prepared execution for synchronous and asynchronous host stores,
  with explicit execution owners, joined state recovery, supervisor retention,
  engine-wide epoch cadence, and configurable growth-denial behavior.
- Shared reader/writer capabilities (`SharedReader`/`SharedWriter`) and
  allocation-free normalized suffix matching (`matches_prefix_suffix`).
- Names-only child projections: `ChildNames`, `ChildPage` and
  `Reader::read_children_page` beside the existing `read_children`.
- Explicit file durability (`Durability::Buffered`/`Durability::Synced`) and
  failed-save recovery (`recover`) for the JSON and JSONL file backings.
- Supervised handle release (`SupervisedProtocol`), streaming HTTP and bounded
  SSE framing, structured guest codec diagnostics, and atomic retained-tail
  batches from the Ox supplement.
- Flat-entry `MemoryStore::from_entries` snapshots preserving Null and empty
  containers; optional roots distinguish imported Null from an empty store.

### Fixed

- Handle cleanup joins across opening races and shutdown-hook panics:
  `SupervisedProtocol::open` hands the opened handle to its cleanup task
  through a oneshot channel, so an owner close that starts before `open`
  returns still joins the handle, and a panicking close hook no longer skips
  the join.
- Corrected lazy-decode and masking contracts.

### Changed

- `path!` expands hygienically through renamed dependencies and facade
  re-exports; a direct `structfs-core-store` dependency is no longer required.
- Ordinary Null writes delete. Conventional state assignment translates Null
  to the internal Delete operation.
- Implicit typed reads are parsed-only; explicit server responses have
  canonical presence.
- Legacy driver bridges and public unowned core-Wasm run entry points removed.

See [migration](docs/migration-0.4.md) and
[design decisions](docs/design/2026-09-14-coherent-contracts.md).

## 0.3.0 — published

### Added

- Detached typed reads/writes and detached ReadOnly, Rooted, Masked and Cascade
  composition. `DetachedShared` retains fallback ownership without eager reads.
- Opt-in component-array Serde adapters for Path and Option<Path>, and explicit
  minimum-middle suffix patterns with documented Serde representations.
- Independent browser/native consumer and an executable HTTP disconnect example
  covering late allocation replies, aliased handles, joined cleanup, retained
  capacity and nonzero guest exit; exercised against package archives.

### Fixed

- Path macro expressions require PathComponent; the public hidden constructor
  validates in release builds as well as debug builds.
- Assembly standard fields reject wrong types, unknown fields and unknown block
  references. Only `x-` fields are ignored extensions; config payloads stay open.
- Serde custom diagnostics retain bounded text and nested field/index locations
  alongside the structured error category.
- Workspace dependencies no longer inject a native Tokio executor into portable
  code. HTTP's blocking feature and handles' SyncBridge feature are explicit.

### Migration

`PathPattern` has a new public variant. HTTP without default features now exposes
portable types without native stores. See [0.3 migration](docs/migration-0.3.md)
and [platform support](docs/platforms.md). Registry availability was verified on
2026-09-14; the previous unreleased wording was stale.

## 0.2.0 — published

This coordinated StructFS and Featherweight candidate implements the Isotope
2026-09-12 specification snapshot, Value v1, and optional capability profiles v1.
The StructFS 0.2.0 entry was verified as published and not yanked in Cargo’s
sparse registry index on 2026-09-13.
Namecode remains independently versioned at 0.1.1.

### Added

- Exact unsigned Values and bounded, checked Serde conversion; canonical tagged
  JSON and native JSON/CBOR/FlexBuffers fidelity contracts.
- Shared async service routing, scoped clients, owned registrations and supervised
  provider cleanup in `structfs-service`.
- Revisioned state, atomic batches, snapshots and bounded observation in
  `structfs-state`.
- Optional discovery, interactive-session and operation contracts in
  `structfs-profiles`; corresponding guest SDK features.
- Prepared artifacts, reusable execution drivers, fresh and persistent instances,
  bounded consuming streams, admission policies and inspectable runtime accounting.
- Independent packaged embedding, reactive-screen, streaming-gateway and
  conversation-service consumers, including actual Wasm guest calls.

### Fixed

- Cleanup supervisor admission no longer scans every live owner for each new
  scope. Reclamation runs at capacity and retains unfinished or failed cleanup.
- The large-session harness reserves nested routed-call capacity explicitly,
  reports early request failures, and verifies complete shutdown and zero charges.
- Release tooling handles publication settings, exact registry versions and
  macOS's default Bash; documentation gates cover every archive.

### Changed / migration required

- `Value::Unsigned` extends the public enum; exhaustive matches must handle it.
- `value_to_json` returns `Result`; plain JSON rejects bytes and non-finite floats.
  Typed conversions reject implicit numeric coercions and ambiguous null options.
- Shutdown returns ownership/cleanup reports. Incomplete cleanup retains charges;
  hosts must retain and join the cleanup owner.
- Timer and signal delivery report admission failures; raw unowned enqueue is
  private. Malformed non-array assembly wiring is rejected.
- Explicit present Null is distinct from an absent server response. Use
  `ok_absent()` when a server intends absence.
- StructFS and Featherweight declare Rust 1.96 as their supported minimum.

See [migration](docs/migration-0.2.md), [release procedure](docs/releasing.md), and
[the specification compatibility matrix](isotope/RELEASE.md) for details and limits.
