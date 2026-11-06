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
  `read_as`/`write_as`, `handle_for`; a principal is a scope plus an
  `OwnerKey`, the owner's unique, non-saturating identity from
  `OwnerHandle::key`), per-scope and global handle budgets (`handles`,
  `max_handles`; every owner in a scope shares the scope's budget), typed
  faults returned as values (`Opened::Fault`, readable and navigable until
  released or aged out, bounded per scope by `faults` and globally by
  `max_faults`, where a full table evicts from the scope holding the most),
  bounded defaults (`DEFAULT_HANDLES` 64 and `DEFAULT_FAULTS` 64 per scope,
  `DEFAULT_MAX_HANDLES` 1024 and `DEFAULT_MAX_FAULTS` 256 per store), a
  read-consistent listing (`outstanding_listing`: `{"items": [Reference]}`,
  typed by `HandleProtocol::handle_type`, shared with the HTTP brokers),
  random decimal `u64` ids from the OS CSPRNG
  (`with_random_ids`, via `getrandom`; refused on `wasm32-unknown-unknown`,
  which has no randomness source), and with
  `runtime` the call context in `HandleCx` (`caller.call()`: owner, deadline,
  cancellation; a provider grant via `Caller::with_grant`), handle and fault
  ageing (`max_age`, `HandleCx::expires`) and owner-supervised cleanup
  (`with_owner`, `cleanup_timeout`; the calling owner wins).
  `HandleCx::admit(bytes)` takes the budget slot and owner registration at the
  protocol's commit point. Also `HandleStore::{close, protocol}`,
  `HandleStore::join(timeout) -> JoinReport` (closes, then awaits the joins of
  unsupervised handles nobody else awaited: those the store closed itself and
  releases whose future was dropped), a `Service` impl for `HandleStore`,
  `conformance::check_handle_conventions_at` (custom mint path),
  `ResourceKind::Handle`.
- service: `Page<T, C = u64>`, the one page envelope (`items`, `next`,
  `done`), portable.
- http: `RedirectPolicy` (`none`, `same_origin`, `below(base)`,
  `with_max_hops`, pure `allows`), `BlockingReqwestExecutor::with_redirect_policy`,
  `AsyncReqwestExecutor::with_redirect_policy`, `executor::DEFAULT_TIMEOUT`.
- sys: `confine_path(root, raw)`, the rooted fs's path rule (symlinks
  resolved, dangling links and escapes `PermissionDenied`, loops and other
  failures propagated) for embedders that open files themselves; the
  REPL's confined mounts use it.
- repl: `ConfinedReplStoreFactory` (`new(root)`, `with_network`, `root`,
  `permits`) and `StoreContext::confined(factory)`: every mount type confined
  to one directory and, by default, off the network.
- http: `BrokerLimits`, `HttpBrokerStore::with_limits`,
  `BackgroundHttpBrokerStore::with_limits`, `HttpClientStore::{with_any_origin,
  base_url}`, `BlockingReqwestExecutor::with_max_body_bytes`,
  `AsyncReqwestExecutor::with_max_body_bytes`, `DEFAULT_MAX_BODY_BYTES`,
  `Error::BodyTooLarge`, `HttpResponse::{with_raw_body, text}`.
- http: `HttpRequest::url()`, `Method::{CONNECT, TRACE}`,
  `Error::{ClientBuild, Status}`, `SseFramer::{reconnection_time, last_event_id}`,
  `HttpResponse` builders.
- sys: `FsStore::rooted`/`SysStore::rooted` directory confinement (symlinks
  resolved), `fs/readdir`, real `fs/stat`, read caps (`DEFAULT_MAX_READ_LEN`),
  handle cap (`DEFAULT_MAX_HANDLES`), `MAX_SLEEP`, `read random/bytes/{n}`.
- repl: `mounts` and `ls` commands; `{"type":"local"}` (persisted JSON file) and
  `{"type":"http"}` (`HttpClientStore`) mounts; nested register writes
  (`write @reg/child v`); `EditMode` with flag > `STRUCTFS_EDIT_MODE` >
  inputrc `set editing-mode` > vi-family `EDITOR`/`VISUAL` > emacs
  precedence; `ReplCore::with_context` (and `ReplCore<F>` generic over the
  context's factory) so embedders run their own `StoreContext`, e.g. one
  whose `sys` mounts are rooted; `StoreContext::mount_store`;
  `InputLine::new` and `PromptConfig::new`, so `IoHost` can be implemented
  outside the crate.
- sys: `EnvStore::{isolated, from_vars, allowlisted, share, vars, var,
  reads_process_environment}`, `ProcStore::rooted(env)`,
  `SysStore::confined(fs, env)`, `FsStore::with_max_results`.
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
- featherweight: `featherweight_runtime::blocking(work)`, the documented way
  for adapters to block — it carries the block's identity to the blocking
  worker so simulated calls to peers park through the deterministic
  scheduler (spec 13, *Blocking in adapters*); `Runtime::instantiate_async`
  (definition files and artifact compilation on the blocking pool;
  cancel-safe); `AssemblyDef::validate_wiring`; `transcript::read_log` (drains
  an append log's `entries/from/{n}` pages); the `component-model` feature and
  the `adapter::{store_limits, DEFAULT_MEMORY_LIMIT}` hooks;
  `ComponentEngine::with_limits` (per-memory cap, default 64 MiB).
- featherweight: every section of `iso/` reads as a map (`iso/self` →
  `{id, state, args, interface?, last_error?}`, `iso/shutdown` → `{requested,
  mode?}`, descriptions for `time`/`random`/`log`/`stdio`, armed ids for
  `timers`); the shared `iso-parity.jsonl` fixture holds both hosts' `/iso`
  surfaces to byte-identical answers.
- featherweight-wasi: per-file size cap `DEFAULT_MAX_FILE_SIZE` (64 MiB),
  configurable with `WasiIso::with_max_file_size` / `MemFiles::with_max_file_size`;
  `errno::FBIG` (22) and `errno::OVERFLOW` (61).
- featherweight browser host: `block-store.ts` (`createBlockStore`, the
  store construction the worker uses), `preambleProfile`, `canonicalText`;
  `iso/self`, `iso/self/{id,state,interface}` and `iso/env/{name}`.
- state: `StateLimits::max_handles` / `with_max_handles` (global live-handle
  ceiling, default 256). service: `BudgetAdmission::new`. wasi:
  `OpenFlags::with_{read,write,create,truncate,append}`. core-store:
  `From<Shared<T>> for SyncToAsync<T>`. serde-store re-exports `path!`.
- serde-store: a `_with_limits` form of every typed operation in every
  flavour (`read_as_with_limits`, `read_typed_with_limits`,
  `read_children_typed_with_limits`, `write_typed_with_limits`, the
  `_async_with_limits` and `_detached_with_limits` counterparts), so raised
  `Limits` reach the Value ⇄ Rust conversion; `value_to_json_with_limits` and
  `json_to_value_with_limits`; `ValueCodec::{profile, limits}` accessors.
- json_store: `LogStore::with_page_size(NonZeroUsize)`/`page_size` and
  `DEFAULT_LOG_PAGE_SIZE` (256, a `NonZeroUsize`).
- namecode CLI: `decode --strict` (the library's `decode` behaviour),
  accepted in any position; any other `--option` is a usage error (exit 2)
  and `--` ends options.
- release: `scripts/check-release.sh` fails if any publishable crate's package
  lists `site/`, `node_modules/` or `package.json`.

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
  state's `runtime` feature (0.4: profiles' `host`; named after, and
  enabling, service's `runtime`); `Profiled` stays beside
  the `Declaration` schema it validates rather than moving to service. The
  guest SDK's `profiles` feature is folded into `state`.
- **Handle protocol.** `HandleProtocol::open(cx, request)` is asynchronous and
  returns `Opened::Handle(h)` or `Opened::Fault(value)`; opens run when the
  mint future is polled (dropping it unpolled opens nothing). `close_wait` and
  `close_complete` are replaced by `join`, and `SupervisedProtocol` by
  `HandleConfig::with_owner`: owner-supervised cleanup is built into
  `HandleStore`. An unsupervised release removes the entry at once (no
  tombstone). A non-Null write to an unknown handle is `NotFound` (was
  `Conflict`). The root and `outstanding` list handles as `{"items":
  [Reference]}` (were bare path strings), and `items/...` beneath either reads
  back; under `outstanding`, a name that is not a canonical id is
  `InvalidArgument` (`outstanding/05`, `outstanding/abc`; were absent). A
  fault's sub-paths navigate its value (were the whole fault at any depth).
  `HandleConfig::default()` is bounded (was unbounded handles). Asynchronous
  owner-supervised opens have one implementation, `HandleStore`:
  `OwnerHandle::open` and `OwnedResource` are removed (see migration).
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
- **Persistence decoding has no fallback.** A document (or log line) that is
  an array whose first element decodes to the string `structfs-value` (any
  escaped spelling) is decoded only as tagged JSON; anything else only as
  plain JSON. A leading UTF-8 BOM is ignored. A file from a newer release
  now fails with `UnsupportedVersion`, a tagged file past tightened limits
  with `ResourceLimit`, and a damaged envelope with its codec error, instead
  of loading the envelope as a plain array (and saving that back over the
  file). A pre-0.5 plain array that starts with the tag string fails with a
  hint to rewrite it. Load errors keep their `CodecErrorKind` (log replay
  errors were rewrapped as `Syntax`) and name the file (and line).
- **LogStore read surface.** The root reads `{"len": n, "entries":
  {"path": "entries"}}` (was every entry as one array); `entries` reads the
  first page; `entries/{n}/…` and `entries/from/{n}/…` navigate into an entry
  or a page; indices and cursors must be canonical decimal (`entries/05` is
  `InvalidArgument`, was entry 5; digits past `u64` are "out of range"), and
  a page's only names are `items`, `next` and `done` (others are
  `InvalidArgument` under `entries` and `entries/from/{n}` alike). Tail pages
  use the shared page form `{items, next, done}` (was `{items, next, status:
  "open"}`), are bounded by the page size (were the whole tail), and `next` is
  the cursor after the returned items; `done` is always `false` for a live
  log (drain a live log in bounded time by reading `len` first and stopping
  at `next >= len`). The store passes `conformance::check_read_consistency`.
- json_store: `append_log` and `persist` are private modules; every item is
  at the crate root only. Both durability modes create missing parent
  directories (`Synced` used to fail). `Synced` synchronizes each directory
  it creates (strictly, retrying them all on the next write if a sync failed)
  and, best effort, the file's pre-existing ancestor chain on each backing
  instance's first write (directories found existing may be left over from a
  crash before their sync; ancestors it may not open or sync are skipped).
- serde-store: `json_to_value` returns `Result<Value, Error>` and is bounded
  by `Limits::default()`, like `value_to_json`, which now enforces all of its
  limits (nodes, entries, strings), not only depth. `ValueCodec`'s `profile`
  and `limits` fields are private: read them with `profile()`/`limits()`, set
  limits with `with_limits`.
- namecode CLI: `decode` answers a string `encode` passes through with
  itself, so `namecode encode | namecode decode` is the identity (it used to
  exit 1 on passthroughs). The published package excludes the website
  (`site/`). SPEC.md no longer claims a frozen 1.0 format.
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
- **core-store.** `LazyRecord` can no longer hold neither bytes nor a value
  (an enum representation), so `into_record` returns `Record` with no error
  case and `value` fails only with the codec's error. `Format`'s field is
  private (build it with the constants, `Format::new` or
  `Format::from_static`, not a `Format(cow)` literal; read it with
  `as_str`); `PathPattern`, `RedirectMode` and `CodecOperation` need
  wildcard match arms. `OverlayStore::{mount, mount_boxed}` return
  `Result<Option<StoreBox>, Error>` and `add_redirect` returns
  `Result<(), Error>`; `StoreBox` is `Box<dyn Store>` (`Store` already
  implies `Send + Sync`).
- **Shared client traits.** `SharedReader::read`→`read_shared`,
  `SharedWriter::write`→`write_shared`.
- **Stop verbs.** `close()` requests cleanup without blocking; `join(timeout)`
  waits and reports. Renamed on `Owner` (`cancel`→`close`, `close(t)`→`join(t)`,
  `join()`→`join_indefinitely()`), `OwnerHandle`, `Registration`,
  `OwnedTail`, `CleanupSupervisor`, `BlockingStore`,
  `DuplexStream` (`release`→`close`), `StateHandle`, `Session`,
  `OperationHandle`; `HandleStore` gains `join(t)`. Exceptions:
  `StateHandle::close` is `async` and returns `Result<(), ClientError>`, with
  no `join`; `BlockingStore::join(t)` closes first and returns `bool`;
  `HandleStore::join(t)` returns a `JoinReport`; `DuplexStream` has only
  `close`. Featherweight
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
  registration; faults and live handles are each bounded per view — shared by
  every owner bound to it, so a view cannot multiply its share by spreading
  calls over owners (`handles`) — and globally (`max_faults`, `max_handles`;
  a full fault table evicts from the view holding the most, never from one
  holding fewer than the inserter, and from the inserter on a tie), so one
  view holding its whole budget neither makes every other view `Overloaded`
  nor evicts the faults of a view holding fewer. Batches cost three round
  trips; `changes`
  checks the epoch locally. The view is read-consistent: the root's
  `Capabilities` fields read back (`read version` was `PermissionDenied`),
  `operations` reads as its write schema (was `PermissionDenied`), a handle's
  reply navigates (`outstanding/{id}/status` was `NotFound`), and other
  unknown paths read as absent (were `PermissionDenied`). Snapshot offsets and
  change revisions must be canonical decimals (`snapshot/05` is
  `InvalidArgument`). The `outstanding/{id}/release` alias accepts only Null
  (`InvalidArgument` otherwise). The unreachable read-only-receipt release
  check is removed (a read-only view cannot commit, so it holds no receipt).
  `ResourceKind::Retained` (was `Registration`) charges an
  `OperationHandle`'s result capacity. state's `service` feature is renamed
  `runtime`.
- **Wire changes.** `StreamReadiness` key `released`→`closed`. A
  `StreamStore` root reads the readiness snapshot and unknown paths read as
  absent (were `NotFound`); `rx/{max}` takes a canonical decimal. A released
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
  `retry` persist per the WHATWG spec, and a leading UTF-8 BOM is skipped.
  `HttpClientStore` confines requests to its base URL (a directory: `v1` +
  `users` is `v1/users`): absolute and scheme-relative URLs, dot segments
  and encoded separators are `InvalidArgument`; `with_any_origin()` opts in
  to other URLs but never sends default headers outside the base. A Null
  write sends `DELETE`. `HttpResponse` holds the body once (`body` JSON, or
  `body_text`; `text()` reads either); the blocking executor caps bodies at
  `DEFAULT_MAX_BODY_BYTES` (16 MiB) while reading (`ResourceLimit`). The
  brokers are bounded by `BrokerLimits` (256 handles → `Overloaded`; 16
  requests in flight); the background broker uses a bounded blocking pool
  instead of a thread per request, and releasing a handle abandons its
  request. One request builder serves both executors. **Redirects follow an
  explicit policy**: the reqwest executors follow only same-origin redirects
  (was reqwest's default, ten hops anywhere), and `HttpClientStore::new`
  follows only redirects that stay below its base URL; a refused redirect's
  3xx is the response (a status error at the client store). The client store
  treats servlet path parameters as their segment (`..;x` is `..`) when
  confining paths and redirects, and refuses control characters in paths
  and `Host`, `:authority` and
  hop-by-hop headers (request or default) unless `with_any_origin`. A
  panicking executor fails its background request instead of leaving it
  pending.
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
  roots list children. env addresses variable `NAME` only at
  `PathComponent::encode(NAME)` (via `key_of`), so listed names such as `_`
  read back; impossible names and NUL-bearing values are `InvalidArgument`.
  **`SysStore::rooted` no longer exposes the host**: its `env` and
  `proc/self/env` (one shared view) start empty, and `proc/self/cwd` reads
  `"/"` and refuses writes (`PermissionDenied`) instead of changing the
  process cwd. fs handle `position`/`size` are `Value::Unsigned`; numeric
  components (`at/{offset}`, `len/{n}`, `random/bytes/{n}`) are canonical
  (`PathComponent::id_of`). A rooted fs reports root-relative paths
  (`handles/{id}/meta.path`, `meta/handles/{id}/state/file`: `/sub/f.txt`)
  instead of host paths. `EnvStore::overrides()` returns an owned map;
  `ProcStore` is no longer a unit struct.
- **repl.** `asynchttpbroker` mount type is `backgroundhttpbroker` (old tag
  accepted); `run()` became `run(edit_mode: Option<EditMode>) ->
  Result<ExitReason, IoError>`; help index caches per mount; `--vi`/`--emacs`
  beat `STRUCTFS_EDIT_MODE`, the inputrc and `EDITOR`/`VISUAL`; an explicit
  inputrc `set editing-mode` beats the `EDITOR` heuristic, and an
  unrecognised `STRUCTFS_EDIT_MODE` is reported. Registers follow
  Null-as-deletion (`write @x null` deletes the register; Null to `@x/sub`
  removes that node as `Value::remove` does), and `@name` addresses the
  register at `PathComponent::encode(name)`. `read`, `write`, `ls` and `cd`
  share one path resolution (`cd @reg` works); `cd` is not capturable. The
  help renderer renders what the docs stores serve (command records,
  aliases, rules, types, example command lists, sys subsystems, `children`
  as `help` commands) by shape, instead of keys no store produced.
  `recording` mounts spell directory and log names with
  `PathComponent::encode` (`fw-demo` recordings mount) and list them as
  `{name: Reference}` (was description strings). Mount factory errors keep
  the store's typed error (was `Store` for the brokers). Emacs-mode Ctrl-D
  on an empty line exits. Capturing an absent result (`@x read /missing`)
  leaves the register unchanged and says nothing was captured. `recording`
  mounts refuse two logs with one name (`a.jsonl` + `a.transcript.jsonl`),
  never follow symlinks, and report an unlistable directory as
  `InvalidArgument` naming it. The highlighter splits a `write` value where
  `write` parses it, and highlighter and completer understand the `@reg `
  capture prefix.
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
- **featherweight `/iso` surface.** Live `iso/random/{int,bytes/{n},uuid}`
  draw from the OS CSPRNG (was uuid v4 bytes, six fixed bits per sixteen);
  live `random/int` covers all of i64 on both hosts. `iso/time/now` is
  `YYYY-MM-DDTHH:MM:SS.mmmZ` live as well as seeded, on both hosts (was
  RFC 3339 with nanoseconds natively). The browser host's live
  `time/after/{ms}` sleeps (was immediate absent), it serves `iso/self/id`,
  accepts only `debug|info|warn|error` under `iso/log`, labels a malformed
  write payload `codec` (was `other`) and delivers the native
  `{"structfs_error":1,…}` diagnostic, and uses the native refusal messages.
- **featherweight time and entropy bounds.** `iso/time/after/{ms}` past
  `determinism::MAX_AFTER_MS` (9223372036854 ms) is `invalid_argument`
  ("time/after: duration exceeds 9223372036854 ms") on both hosts; the
  virtual clock, seek fast-forward and preamble profile saturate instead of
  overflowing (`now_unix_ns` tops out at i64::MAX). `iso/random/bytes/{n}`
  with an `n` too long to parse is `resource_limit` (was `invalid_argument`
  natively). The browser host's `random/bytes` answers a `Uint8Array` (a
  byte string, as natively: plain-JSON guests get a codec
  `unsupported_value`), and it serves every `/iso` section as a map.
- **featherweight canonical numbers (spec 12).** Floats in transcripts,
  session logs and digests render exactly as serde_json (ryu) renders them,
  on both hosts; the browser keeps float-ness through decoding (`JsonFloat`)
  and integers past 2^53 exact, refuses out-of-range numbers as codec
  `out_of_range` like the native JSON codec, and digests every payload. The
  parity fixture gains `iso-parity-ops.json` (ops with payloads) and covers
  floats, saturation and every section listing.
- **featherweight transcripts.** Both hosts write the interchange form as
  canonical JSON (keys sorted by UTF-8 bytes); a seeded recording of the
  cross-host probe is byte-identical across hosts (raw comparison in both
  test suites). A seek fast-forwards the virtual clock past
  `time/after/{ms}` spans as well as clock reads, natively and (newly) in
  the browser host's worker. Transcripts and session logs are read through
  `entries/from/{n}` pages until empty (`LogStore` pages). The session log
  consumes a `seq` even when an append fails, so a dropped entry is a
  visible gap; `SessionEntry::cursors_at` returns `Result` and refuses a seek
  across a gap or past the log's end (`fw --at` reports it as a usage error).
- **featherweight runtime.** Malformed server-protocol responses decode as
  codec errors (was `Conflict` or `Store`); `protocol::err_response` is
  private (responses derive type and retryability from `ErrorKind`);
  `ErrorKind::from_wire` no longer accepts `not_readable`/`not_writable`.
  `iso/proc` spawns and the management store instantiate on the blocking
  pool. A shutdown covers the assemblies the instance's blocks spawned
  through `iso/proc` (reported in `ShutdownReport::remaining`), is
  cancel-safe (an abandoned shutdown keeps every task joinable), and lists a
  nested child's public cell once. Instantiation refuses a block wiring the
  same prefix twice, or wiring at or beneath `config` when it has config. A
  shutdown requested while a block is starting is no longer overwritten by
  `Running`. Native blocks decode raw records (a raw mailbox record was read
  as Null — shutdown — and a raw kv value served as Null). The component
  adapter builds on the runtime's re-exported Wasmtime (its own `wasmtime`
  dependency and Wasmtime default features are gone), installs the core
  binding's store limiter, and blocks through `featherweight_runtime::blocking`.
- **fw CLI.** `fw run`/`fw shell` exit with the public block's exit code
  (outside 0..=255: 1) and report a non-quiescent shutdown on stderr (never
  exiting 0 after one).
- **featherweight-wasi (breaking).** `fd_seek` computes in u64 and returns
  `EOVERFLOW` when the result overflows (was `EINVAL` or a wrap through
  i64); a write past the file-size cap or overflowing is `EFBIG` before any
  allocation.
- **featherweight browser host.** `WorkerHost.request` rejects with
  `overloaded` ("store temporarily unavailable") once the guest exits,
  crashes or its worker fails (was a promise that never settled).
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
  spellings. `HelpStoreState::{index_docs, register_redirect}` return
  `Result`, refusing the reserved names `meta` and `search` (help topics),
  and register writes refuse `docs`, with `InvalidArgument`.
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
- core-store: **array elements have one address and keep it.** `Value`
  path methods (so `MemoryStore`) parse indices canonically
  (`PathComponent::id_of`'s rule): `items/01` reads nothing, and a write to
  `items/00` is refused instead of overwriting element 0. `Value::remove` /
  a `Null` write deletes only an array's **last** element; deleting any other
  is `Conflict` (it shifted later elements onto new indices, so `read(items/0)`
  returned the old `items/1`). Rewrite the array to drop an inner element.
  `conformance::check_array_elements` certifies it (part of
  `check_conventions`).
- core-store: **`InvalidArgument` vs `Conflict` follow one rule**: malformed
  whatever the store holds is `InvalidArgument`; does not fit current state is
  `Conflict`. Reclassified to `Conflict`: a page cursor past the end of the
  listing (`read_children_page`, `MemoryStore`, conformance), a child set on
  a scalar, an array index out of bounds or not canonical in a `Value::set`,
  a redirect cycle (was `Error::Store`), and a `ChildNames` provider cursor
  that fails to advance (was `Error::Store`).
- core-store: **`OverlayStore` routes and lists consistently.** A path holds
  one route: mounting a store over a redirect, or redirecting a path that
  holds a store or a redirect, is `Conflict` (both used to replace the other
  silently, so `MountStore::list_mounts` could disagree with routing);
  `unmount` no longer removes a redirect. A read of a path with mounts
  beneath it lists each mount point as a `Reference` to it (overlay-relative),
  replacing the parent store's own key (which the mount shadows), and a
  mount point always reads as present (an empty map for an empty store).
  `read_children`/`read_children_page` list the same names; a path with
  mounts beneath but no store of its own reads as a map of references
  instead of `NoRoute`. Redirects beneath a path are settled the same way:
  listed as a `Reference` when they read as present, removed from the
  routed store's listing when they do not. Every route link the overlay
  emits is overlay-relative (a `Reference` the store listed there keeps its
  type information, not its path), so a listing has one link base; the
  REPL's `ctx/help` topic links are therefore `ctx/help/{topic}`. Presence
  is probed by name (`read_children`), so listing a parent does not read a
  redirect target's value. A route that cannot be read is not listed,
  and a raw record with routes beneath is `UnsupportedFormat` instead of
  being dropped. A store cannot be mounted beneath a `WriteOnly` redirect,
  nor such a redirect added above a store (`Conflict`); a redirect into its
  own subtree is `InvalidArgument` (it looped forever); resolution stops
  with `Conflict` after `MAX_REDIRECT_HOPS` (64). References returned by
  mounted stores are not rebased (documented in `ReadConsistency::link_base`).
- core-store: **`MountStore` owns `ctx/mounts` and everything beneath
  `ctx/help`**: mounting there (by `mount`, `mount_store`, or a write to
  `ctx/mounts/...`) is `InvalidArgument`. The `ctx/mounts/ctx/sys` alias now
  navigates into the config (`ctx/mounts/ctx/sys/type`), with the shortest
  mounted prefix winning for reads and writes alike. Reads of the root and
  of `ctx` list `ctx`/`mounts` as References, so the mount table is
  discoverable and the whole tree is read-consistent from the root.
- core-store: **`ChildNames` addresses are `{offset}/{limit}/{target}`** with
  the target spelled as one component (`PathComponent::encode` of its
  string form; `ChildNames::address` builds it), and the page's own fields
  read beneath the address (`.../names/0`, `.../next`), so the projection is
  read-consistent. `offset`/`limit` are canonical decimals (`00/010/t` is
  `InvalidArgument`, was a second address). The bare `{offset}/{limit}` root
  form is gone: spell the root as `PathComponent::encode("")`.
- core-store: **`Masked` redacts every read that reaches a masked path**:
  ancestors show the mask in place of the content (they returned the
  unredacted subtree), descendants read as the mask's own subtree (`None`
  for the default scalar mask; they returned the mask), and
  `read_children`/`read_children_page` of a masked path list the mask's
  children (they listed the real ones). A raw record above a masked path is
  `UnsupportedFormat`. Matching is on the requested path: a node also
  served under another path (an overlay redirect alias) needs a pattern for
  that path too, or a `Masked` around the owning store before mounting.
- core-store: **`Cascade` writes hide the fallback beneath them.** After a
  write at `p` (any value) the fallback is not consulted at or beneath `p`,
  so writing `Null` deletes instead of revealing the fallback's value, and a
  fallback-served parent no longer lists hidden children. The array rule
  holds for the array the cascade shows (`Null` at a non-last element is
  `Conflict`; deleting the last hides every later fallback index). The
  hidden set is an in-memory trie (checks cost the path's depth), shared
  with detached operations; a sync write records a tombstone only when the
  fallback has something there and no tombstone above hides it, and a new
  tombstone absorbs narrower ones; detached writes hide exactly the written
  path. The fallback is assumed immutable (data it gains later may show
  through), and a value written at an index of a fallback-only array makes
  the primary hold a map there, which wins whole. **Breaking:** the sync
  `Writer` impl for `Cascade<A, B>` now requires `A: Store` and `B: Reader`
  (was `A: Writer`, `B: Send + Sync`).
- core-store: `Reference::from_value` accepts only the canonical link shape
  (a map of exactly `path` and an optional well-formed `type`), the same
  test `check_read_consistency` uses; data that merely carries a `path`
  field is no longer a Reference.
- core-store: `conformance::check_conventions` ends with
  `check_read_consistency` over the root, and the read-consistency walk
  requires `read_children` of a non-container to be empty.
- core-store: `Path`'s `Debug` is its string form (`Path("ctx/sys")`);
  serializing a `Record` no longer clones its bytes or value.

### Removed

- core-store: `Path::{from_ll_unchecked, to_ll_path, try_from_ll_path,
  from_validated_components}`, `PathComponent::validated_str`,
  `Format::{is_json, is_protobuf, is_value}`, `LLToCore`, `AsyncLLToCore`,
  `AsyncCoreToLL`, `OnlyReadable`, `OnlyWritable`, `SubStoreView`, nine
  `OverlayStore` methods and deprecated shims, `MountInfo`,
  `PathError::InvalidPath`, the duplicate `overlay_store::Store` trait and
  its re-export (use the root `Store`), `Reference::is_reference` (use
  `Reference::from_value(v).is_some()`), the public `path_trie` module
  (`PathTrie` and `PathTrieIter` are at the crate root), and public
  `Path::validate_component` (use `PathComponent::try_new`). ll-store:
  `ll_path`, `ll_path_from_strs`. `collection_literals` is only a
  dev-dependency of core-store.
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
  `Client`, and `OwnerHandle::open`/`OwnedResource` (a second owner-supervised
  async open beside `HandleStore`'s; open through a `HandleStore` configured
  `with_owner` instead). profiles: `Token` re-export (use
  `structfs_state::Token`). structfs facade: the `handles` and `profiles`
  features and modules.
- http: `SerializableReference`, `SerializableTypeInfo` (core `Reference` now
  derives serde with the same wire form).
- repl: `{"type":"structfs"}` mount (never implemented), `ContextError::Http`,
  `read_as_json`, `write_json`. sys: `write random/bytes`.
- repl: the `help` mount type and `MountConfig::Help` (it built an empty,
  never-indexed help store; `/ctx/help` is built in), and test-only public
  API: `HelpStore::handle`, `DocsIndex::{list_topics, list_topics_full}`,
  `RegisterStore::{get, set, list}`, `store_context::parse_register_path`.
- featherweight: `Runtime::with_handle`, argument-less `Runtime::new`,
  `Default for Runtime`, the `Runtime::with_*`/`register_*` builders (moved to
  `RuntimeConfig`), `SessionBudget`/`SessionPermit`/`SessionLimits`/
  `SessionBudgetSnapshot`/`SessionUsage`,
  `DriverCapabilities`, `DriverControl`, `AssemblyInstance::{driver_control,
  provider_owner}`, `Runtime::with_provider_limits`,
  `CoreWasmEngine::epoch_interval`, `Metering::disabled`, sync `Reader`/`Writer`
  impls on `HostStore` and `GrantStore`. featherweight-component:
  `WasmBlockState` is private (it was reachable only as unused public API).
- featherweight-guest: `sdk::structfs_read` / `sdk::structfs_write` (use
  `sdk::read_typed` / `sdk::write_typed`, the one byte-level API).
- Unused dependencies: core-store `unicode-ident`, service `async-trait`.

### Fixed

- Unsound safe `Path::from_ll_unchecked` removed.
- service: handle budgets were checked per (scope, owner), so one state view
  bound to many owners could hold `handles` per owner; they are per scope.
  A full fault table evicted the globally oldest fault, so a scope within its
  own bound could lose its faults to a noisy one; it now evicts from the
  scope holding the most (never one holding fewer than the inserter; the
  inserter on a tie). Owner identity in a `Principal` and in
  `Client::owned_by` deduplication was the diagnostic owner id, which
  saturates and can repeat; it is the unique `OwnerKey`. Unsupervised handle
  joins were never awaited when the store closed a handle itself or a release
  future was dropped; `HandleStore::join` awaits them, including those
  deferred while it waits (an open in progress when it closed the store, a
  release dropped meanwhile), and a dropped `join` hands its unfinished joins
  and seen failures back to the store.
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
- sys: listed environment variables whose names are not path components
  (`_`) did not read back; `SysStore::rooted`, recommended for less-trusted
  callers, exposed the whole process environment and let them change the
  process cwd.
- repl: `help` ignored most of what the docs stores serve (command lists,
  aliases, path rules, mount types, example commands, sys subsystems);
  `write @x null` stored a Null instead of deleting; `recording` mounts
  refused any directory with a name that is not a path component (every
  `fw-demo` recording), and their root listing did not read back; `IoHost`
  could not be implemented outside the crate (`InputLine` had no
  constructor); `cd @reg` failed; `write /x 42` highlighted `42` as part of
  the path.
- namecode: non-canonical inputs broke round-trips (debug panic).
- Tagged JSON encoder could write values deeper than its decoder accepts.
- Persisted Null root reopens as an empty store.
- featherweight: a wasm block with an async or service session/transcript
  store no longer panics on `block_on` inside a runtime.
- featherweight: under `Determinism::Simulation`, a block whose driver
  panicked (or whose task was dropped) held the scheduler's turn forever and
  wedged every other block; every way a run ends now leaves the schedule.
  Component blocks calling a peer under simulation held the turn and timed
  out (their blocking worker lost the block's identity); they now park.
- featherweight: `iso/proc` spawns compiled artifacts and read definition
  files on an async worker, stalling other tasks (on a current-thread
  runtime, all of them).
- featherweight: the `/iso` surface advertised sections that read absent
  (`time`, `random`, `log`, `stdio`, `timers`, `shutdown`); `iso/self`
  omitted `args`.
- featherweight: a seeded seek past a `time/after/{ms}` wait resumed with the
  virtual clock behind a straight run.
- featherweight-wasi: a write after a huge seek grew the file without bound
  and offset arithmetic could overflow.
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
