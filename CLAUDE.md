# Claude Code Instructions for StructFS

## Project Overview

StructFS is a Rust workspace that provides a uniform interface for accessing data through read/write operations on paths. The core philosophy is "everything is a store" - all data access, including mount management, HTTP requests, and configuration, happens through the same read/write interface.

## Workspace Structure

Every workspace member, with a one-line summary:

```
packages/
├── ll-store/         # Low-level StructFS store traits - pure bytes, no semantics
├── path-validation/  # Shared path component validation rules for StructFS
├── path-macro/       # Compile-time validated path! macro for StructFS
├── core-store/       # Core StructFS store traits - Record, Value, Path, Format
├── serde-store/      # Serde integration for typed StructFS access
├── json_store/       # Durable stores: whole-file snapshots (`BackedStore`) and
│                     # append-only JSONL logs (`LogStore`)
├── service/          # Async substrate: `handles` (outstanding/{id} handle
│                     # stores, gates, cancellation, duplex streams; portable)
│                     # and `Page`; with `runtime`, scoped service routing,
│                     # owners/supervisors, adapters and call admission
├── state/            # Revisioned tree state, atomic batches, bounded
│                     # observation, and `profiles` (capability profiles,
│                     # headless interactive sessions)
├── http/             # HTTP client stores for StructFS
├── sys/              # OS primitives exposed through StructFS paths
├── net/              # The structfs.network profile: TCP/UDP as stores
│                     # (MemoryNetwork, Switch, Policy, Union, conformance;
│                     # host Edge with `edge`)
├── repl/             # Interactive REPL for StructFS (the `structfs` binary)
└── structfs/         # Feature-selectable library facade over the crates above

featherweight/        # Featherweight Isotope runtime CLI (`fw`): run assemblies
│                     # and the demo shell
├── runtime/          # Strawman Isotope runtime: blocks, assemblies, namespaces,
│                     # and the /iso store over StructFS (default features
│                     # `yaml`, `terminal`, `parallel-compilation`; without
│                     # them the lean set, still on Tokio; a sync host
│                     # uses `RuntimeConfig::standalone` + `ManagementStore::
│                     # blocking`, the runtime owning the executor)
├── component/        # WIT component-model binding adapter: run wasm components
│                     # as Isotope blocks
├── conformance/      # Conformance checks for Block authors: the
│                     # split-invariance check (`fw check split`)
├── guest/            # Guest SDK and reference block for the core-wasm Block ABI
│                     # binding (isotope/spec/11)
└── wasi/             # WASI-over-Isotope shim core: the syscall surface
                      # implemented over the Block ABI (isotope/spec/10)

namecode/             # Encode Unicode strings as valid programming language
                      # identifiers (independently versioned)
isotope/              # The Isotope virtual-OS specification (not a crate)
```

## Key Concepts

- **Stores**: Implement `Reader` and `Writer` traits for path-based data access
- **Value**: Core data type (Null, Bool, Integer, Unsigned(u64), Float, String,
  Bytes, Array, Map)
- **Record**: Wrapper for raw bytes or parsed Value
- **`path!` macro**: Proc macro validating literals at compile time; runtime
  components must be `PathComponent` values (`try_new` validates; `encode`
  makes any string valid via Namecode). It expands hygienically through
  renamed dependencies and the facade
- **Store conventions**: Reading a prefix returns a map of children; writing
  `Null` deletes the subtree; writing a map replaces the subtree; deep writes
  create intermediates. Array elements keep their addresses: `Null` deletes
  only an array's last element (deleting another is `Conflict`; rewrite the
  array instead). Certified by `core-store`'s `conformance` module
  (`check_conventions` ends with a read-consistency walk); `MemoryStore` is
  the reference implementation
- **Key addressing**: map key `k` has exactly one address, the component
  `PathComponent::encode(k)` (`k` itself when it is a plain component);
  `PathComponent::key_of` inverts it and every `Value` path method uses it,
  so reads, writes, deletes and `read_children` names agree. Array index `i`
  (and every numeric id) is addressed only by its canonical decimal
  (`PathComponent::id_of`: `1`, never `01`)
- **`InvalidArgument` vs `Conflict`**: malformed whatever the store holds
  (zero page limit, bad config, `_N_` spelling of no key, reserved name) is
  `InvalidArgument`; does not fit current state (cursor past the end, child
  set on a scalar, index out of bounds, name taken, redirect cycle) is
  `Conflict`
- **Read consistency** (every store, lenses included): if `read(p)` is a map
  (or array), each key `k` (index `i`) reads back: `read(p/k)` is `Some(v)`
  with `v == read(p)[k]`, or `read(p)[k]` is a link (a map of only `path`
  and optional `type`, i.e. a `Reference`) `{path: q}` abbreviating the
  child with `read(q) == v`. A Reference's `path` is relative to the root
  of the store that minted it (so it stays valid wherever that store is
  mounted). References never dangle; `read_children(p)` names are single
  readable components. Lens stores build the node, then `Value::get` the
  rest of the path. Listings keyed by name are maps (name → value or
  `Reference`), never arrays of names (`ctx/mounts`, `ctx/registers`,
  `ctx/help`); the one exception is a `HandleStore`'s handle listing (see
  *Handle protocol*). A second departure: `iso/server` (both Isotope hosts)
  lists every child `iso/meta` describes (`cancelled`, `observe`,
  `requests`, `responses`) with descriptions, not values, since reading
  `requests` parks and consumes and the others read absent at their own
  path (spec 16 open question 17, resolved). A name that would collide with a lens path is refused where
  the lens serves it: the help store refuses topics `meta`/`search` (a store
  mounted at `/meta` is fine, it just gets no help redirect or topic), and
  registers refuse `docs`. Write-only action paths read as
  their schema (fs `read open` == `read meta/open`). Certify with
  `conformance::check_read_consistency(store, root, depth)`; it reads
  reference targets, only inside `root` by default (`ReadConsistency`:
  `max_reads`, `resolve_outside_root`, and `link_base` — the minting
  store's mount point when checking through a mount tree)
- **`Reader::read_children`**: Enumerate child names at a prefix (defaulted
  from the map convention; stores can override; a non-container has none);
  `read_children_page` / `ChildNames` / `ChildPage` are the paged names-only
  projections (`ChildNames` reads `{offset}/{limit}/{target}`, the target
  spelled as one component, and the page's fields beneath it)
- **Combinators**: `ReadOnly`, `Cascade` (an overlay mount: a live, never-written lower `Reader` under a copy-on-write `Layer` of sets, deletes and opaque or transparent maps; `Cascade::persisted` writes the layer to a store path before adopting each change, so overrides and deletes persist), `Shared` (Arc<Mutex>
  handle), `Rooted` (subtree confinement; References it reads are rebased
  onto its root, and one outside the root is `PermissionDenied`), `Masked` (component-wise
  redaction of every read that reaches a masked path — the node, its
  descendants, and ancestor listings) in `core-store`
- **Append logs**: `LogStore` + `AppendBacking`/`JsonlFileBacking` in
  `json_store` — write to `append`, page with the `entries/from/{n}`
  cursor tail; `Durability::Synced` plus `recover` give explicit persistence
  acknowledgement. The REPL mounts them (`{"type": "log", "path": ...}`), and mounts a
  whole `fw --record` directory read-only (`{"type": "recording"}`):
  session timeline at `session`, block transcripts at their keys
- **PathPattern**: Component-wise Exact/Prefix/PrefixSuffix matching
- **Typed access**: `read_typed`/`write_typed` on any store (codec-free, in
  `serde-store`); `Path`/`Value`/`Record`/`Format` all implement serde
- **Typed errors**: Prefer `Error::NotFound`/`PermissionDenied`/`Conflict`/
  `InvalidArgument`/`Overloaded`/`DeadlineExceeded`/`ResourceLimit` over
  stringly `Error::Store`
- **MountStore**: Routes operations to different stores based on path
  prefixes; owns `ctx/mounts` and everything beneath `ctx/help` (mounting
  there is `InvalidArgument`)
- **OverlayStore**: Mounts stores at paths, creating a unified tree. One
  route per path (store vs redirect is `Conflict`); a parent's read lists
  each readable mount or redirect beneath it as a `Reference`
  (overlay-relative; mounted stores' own References are not rebased), and a
  mount point always reads as present
- **Broker pattern**: the sync HTTP broker (`HttpBrokerStore`) queues requests
  on write and executes on read; the background broker
  (`BackgroundHttpBrokerStore`, a sync facade over a `HandleStore`) starts
  them on write and parks on `response/wait`
- **Handle protocol** (`structfs_service::handles`, portable): generic
  `outstanding/{id}` scaffolding (`HandleStore` over a `HandleProtocol` whose
  async `open` gets a `HandleCx` and may return `Opened::Fault`), with
  per-`Principal` confinement, per-principal and global handle/fault budgets,
  and random ids via `HandleConfig`; with `runtime`, the call context, ageing
  and owner-supervised cleanup (`close` + `join` registered with the owner).
  Also bounded consuming byte streams (`DuplexStream`; `try_read`/`try_write`
  never park, `finish` is a graceful close), lost-wakeup-proof
  parking (`Gate`), and cancellation that fails reads but not writes
  (`CancelToken`); certified by `handles::conformance`. State's outstanding
  handles are a `HandleStore`. Its root and `outstanding` both read as
  `{"items": [Reference, ...]}` (`outstanding_listing`), not an id-keyed
  map: the root shares its names with `docs` and `outstanding`, and a
  handle lives at `outstanding/{id}`, never at `{id}` beneath the root, so
  ids cannot be the root listing's keys (structfs-net's own handle
  collections are id → `Reference` maps)
- **Network profile** (`structfs-net`, facade `network`/`network-edge`;
  isotope/spec/15; `structfs_net::TEMPLATES` is the path list): `tcp/listen`,
  `tcp/connect`, `udp/bind` return handle paths (`tcp/listeners/{id}`,
  `tcp/conns/{id}`, `udp/sockets/{id}`; listings id → `Reference`).
  Nothing parks except `ready` paths (`accept`, `rx/{max}`, `recv` answer
  absent; `tx` is the whole chunk or `Overloaded`); the aggregate lenses
  `tcp/ready`/`udp/ready` list every handle with something to do (a
  connection by its `interest`), and one watch on `tcp/ready/wait` serves
  a server. Providers (`DetachedStore`s over `DuplexStream`):
  `MemoryNetwork` (reference), `Switch` endpoints, `Edge` (host sockets),
  combinators `Policy<N>` (authority as a serde `PolicyConfig`; resolves
  names itself and checks the address found), `Union<A, B>` and
  `Resume<N>` (seek handoff); `conformance::check_network` certifies
  them, `meta` describing every template included. A read or write
  outside the profile (`unserved`: a misspelled child of a fixed-shape
  node, anything beneath a `ready`/consuming path) is `InvalidArgument`;
  beneath other nodes a read navigates the node's value. Every provider
  serves the guest's effective policy read-only at
  `policy`; the host's `Observer` (class `observation`) reads live handles
  and byte counters, never in a guest namespace. The browser host ports
  `Switch`/`MemoryNetwork`/`Resume` to TS (`featherweight/host/browser/net-store.ts`,
  `net-resume.ts`; grant and page edge in `net-grant.ts`, network worker in
  `net-worker.ts`); `featherweight/tests/browser_network.rs` generates its
  `net-schema.ts` and the parity, scenario and transcript fixtures — rerun
  its ignored `regenerate` after changing the crate's schema or answers.
  It serves `iso/console` too (`console.ts`: the page's `BrowserConsole`
  over SharedArrayBuffer rings); featherweight-runtime's `tests/console.rs`
  generates `console-probe.wat` and its native recording (ignored
  `regenerate_console_probe`)
- **Watches and classes** (featherweight-runtime, specs 09/12): a store
  declares per path, in its `meta` descriptors, whether a read parks
  (`blocking`), takes something away (`consuming`) and its determinism
  `class` (`input`/`effect`/`observation`), naming the `template` it
  covers. `iso/watches` arms only on `blocking` and non-`consuming`
  paths; transcripts record by `class`. Only host stores opted in with
  `HostStore::with_meta_lens` are asked for classes (peer blocks are
  asked for watch descriptors only); learned host-store descriptors are
  pinned into the transcript (at most 256 per mount), and a replay
  classifies from those pins alone
- **fw's network grant** (`featherweight::network`): `$net` is an
  *instanced* import (one view per wired block, which starts eagerly):
  `Resume(Union(switch endpoint, Policy(Edge)))`, one `Switch` per run,
  endpoints scoped per assembly instance. `-p/--publish
  [BLOCK=][ADDR:]HOST_PORT:GUEST_PORT` and `--allow-connect
  [BLOCK=]HOST:PORT` (`BLOCK` a path from the top assembly) build each
  block's policy, narrowed by its declared `network: {expose, connect,
  links}` (`BlockNeeds`); block and link names stay the switch's; loopback
  is always the block's own; rules admit by `AddressClass` (wildcards
  reach global addresses only), and each view is bounded by
  `network::block_limits`. Later instances (forks a management store
  restores in the run: keys `…#n`) are looked up without the count,
  scoped per instance on the switch by the runtime's instance identity
  (`instanced_host_store_in`, `ImportInstance`), observed by the
  block's key from the top assembly (`web#2`),
  and publish nothing (spec 16 *Restoring*: published ports are the
  first instance's). `--replay` mounts `network::unmounted()`, which
  also holds a restored fork's network state in a `Resume` table no live
  network backs, tracking a `replay` (`SeekResume::goes_live` false: the
  fork restores held, listed at `<inst>/inert`; `paused false` and a
  running restore are `conflict`); restores replay `--transcripts DIR`
  (an `fw run`'s default: its `--record`/`--seek`/`--replay` DIR) by
  transcript key, read with `JsonlFileBacking::reading`;
  `--record-effects` keeps effect payloads, `--seek` hands off through the
  resumable mount (conns `reset`, listeners re-bound or `lost`, watches
  re-armed); `--memory-limit BYTES` is both wasm bindings' memory limit:
  an undeclared block's grant and a declared `memory.max`'s ceiling
  (without it: 64 MiB undeclared, declared up to 4 GiB;
  `adapter::MemoryBudget`). A stopped block's view is released
- **Console** (`featherweight_runtime::console`, spec 09): `iso/console`
  is stdin as bytes, net-shaped — `rx/{max}` never parks, `ready` is
  watchable, `tx`/`err` write — plus `tty` (`mode` raw/cooked, `size`,
  watchable `size/changed/{rev}`). `stdio/stdin` lines share its one
  bounded queue (a terminal's Ctrl-D is a one-shot EOF). Backends supply
  it via `Stdio::console` (`HostStdio`'s lazy stdin pump and crossterm
  terminal; `ScriptedStdio::terminal` in tests). Raw is held per block
  (`Console::raise`/`lower`, counted): cooked again when the last hold
  ends; `fw` restores on exits, process-ending panics and signals.
  SIGHUP/SIGINT/SIGTERM request a graceful assembly shutdown (exit with
  the public block's code; repeats never escalate, `--stop-timeout`
  forces it, then `fw` dies of the signal); SIGQUIT dies at once; signals
  ignored at startup stay ignored. `featherweight/tests/tty.rs` drives
  `fw shell` on a pseudo-terminal, `featherweight/tests/signals.rs` the
  graceful stop
- **Page envelope**: `structfs_service::Page<T, C>` (`items`/`next`/`done`)
  for every paged read — `OwnedTail`, state snapshots and changes
- **Isotope runtime** (`featherweight/`): blocks serve stores via the
  server protocol (requests read from `iso/server/requests`), assemblies
  wire per-block capability namespaces, `fw shell` runs the demo. The
  Block ABI is a semantic contract (spec 10); the runtime core speaks
  only the core-wasm binding (spec 11, module `structfs`, no tooling —
  the SDK binding: `read`/`write` in the declared serialization, and
  `read_bytes`/`write_bytes`, a byte string with no codec — status 2
  when a `read_bytes` value is not one, in the declared serialization;
  status 3 when a `read_bytes` value is one that serialization cannot
  carry, in Value JSON v1 (a plain `read` still fails -9); both hosts trap the same contract breaks; fixtures
  `bytes-probe`, `udp-probe`, `contract-probe`; interchange transcript
  lines holding bytes are tagged; `featherweight-guest` with default
  features off depends on nothing). Other bindings are adapters via
  `RuntimeConfig::register_loader`: `featherweight-component` runs WIT
  component artifacts (the core has no WIT knowledge); WASI is a shim
  above the ABI (`featherweight-wasi`), never a runtime dep
- **Holds and the management store** (featherweight-runtime `hold.rs`,
  `manage.rs`; spec 16 stages 2a and 2b): `Runtime::management_store` is a
  `ManagementStore` (`instances` spawns or, given `{"from": …}`, restores;
  handles serve `paused`, `accept`, `checkpoints` and
  `blocks/<b>/{turn, step, breakpoints, endpoints}`; `observe/…` is
  named, never listed). Holds are counted per instance (management,
  stop holds, steps, captures); while held no ordinary turn starts, and a
  Block called by its own instance's turn gets one serve turn (`turn(0)`),
  its unanswered Request failing `conflict`. Writes from inside the
  instance answer at once (`"pending"`). A failed Block's `turn` reads
  `status: "failed"` with `error: {kind, message}` (the instance's
  handle too, for its public Block); a step of an idle Block begins with
  the wakes due, a Seeded clock first moved to its earliest time wake
  (spec 16, *Stepping an idle Block*); a step of a `created` Block (a
  spawn `start: "held"`) runs its first turn, woke `start`, under the
  step's budget (both hosts). `Runtime::handle()` is the
  executor for host stores that need one (`NetworkGrant::import`)
- **Turns and units** (`turn.rs`, `core_wasm/turns.rs`, `breakpoint.rs`;
  spec 16): a manifest declares `turn.unit`, or `turn.units` (unit →
  exported mutable `i64` counter, the primary's `turn_stamp`) with
  `turn.primary` and a `turn_limit(unit, budget)` export; `time` is the
  runtime's own unit (the virtual `iso/time/monotonic`, Seeded and
  Simulation only). Several units stamp with maps (`transcript::Stamp`),
  record `limits` on turn lines and `units` in the compat record and
  checkpoints; a single-unit Block's lines are unchanged. Seeks, `until`s
  (`transcript::UnitPoint`) and steps take any unit; a split's rest is
  computed from the counters (`hold::TurnBudget::rest`). Breakpoints are
  per-Block runtime state in `Holds`, taking effect at the next boundary
  (missed when passed), trimming ordinary turns, and holding the Block in
  its ordinary stop hold when hit. A manifest's `caches` (`[{first,
  pages}]`) names pages split invariance may leave different (an
  engine's caches): the split check (`featherweight-conformance`) leaves
  them out and nothing else. Instantiation's data copy has its own fuel
  allowance (`adapter::instantiation_fuel`); a `start` function's work
  beyond it is charged to the manifest's or the run's fuel
- **Checkpoints** (`checkpoint.rs`, `archive.rs`, spec 16 stage 2b):
  `write <inst>/checkpoints {}` captures every Block at its gate once the
  hold is established (memory as `pages/sha256_<hex>`, globals, `/iso`
  state with the pending clock advance, cursor, providers via
  `SeekResume::export`, effects); the definition and artifacts are
  `blobs`. Incremental with the `written_pages` hint (and the pages
  replies were written into); `with_verification` checks it.
  Checkpointability is decided at load (`core_wasm/checkpointable.rs`). A
  restore is always a fresh instance (artifacts from blobs; `start: held`
  forks release only with their `effects` accepted). A checkpoint's only
  References are its definition, artifacts and pages
  (`archive::checkpoint_items`, which an import checks strictly);
  guest-chosen values are held encoded (`checkpoint::guest_out`). `fw run
  --checkpoints DIR` / `fw restore DIR ID` carry them between processes
  (`featherweight::checkpoints`: ids kept, nothing overwritten, items
  verified)
- **fw's control socket** (`featherweight::control`; spec 16, *Through
  `fw`*): `fw run|restore|shell --control SOCKET` serves the run's
  management store on a Unix-domain socket (mode 0600, refused if the
  path exists, removed on exit), one JSON request and one reply per line,
  values as Value JSON v1, errors by kind label; `fw ctl SOCKET
  read|write` is the client (`--timeout`: 30 s reads, unlimited writes;
  run flags refused); a half-closed connection is answered, a hung-up one
  abandons its operation, an unended line is never performed, and a
  SOCKET past `sun_path` is refused.
  A checkpoint a client takes is exported to `--checkpoints DIR` at once
  (an export failure refuses the write). `--pause` without `--control` is a usage
  error, as is restoring a stopped Block without it (nothing else could
  release either). `fw shell` wires the store at `/ctx/manage`.
  `featherweight/tests/control.rs` drives a paused seek end to end
- **Observation** (spec 16 stage 3; `block/observe.rs`,
  `core_wasm/turns.rs`): `read <inst>/blocks/<b>/observe/<path>` posts an
  observation Request, taken only in an observation turn (`turn(0)`, woke
  `observe`) at `iso/server/observe[/pending]`, answered at
  `iso/server/observe/responses/{token}`. Its operations are on no
  transcript or session log (`RuntimeConfig::with_observation_log`; `fw
  --record`'s `observation.jsonl`) and confined (`permission_denied` but
  `iso/turn/*`, the Requests and observation-class host reads; memory
  pinned; ret records and `block_alloc` inside the manifest's
  `observation_arena`); globals, the stamp slot, arena and `woke` put
  back; the turn runs as its Block's (`hold::in_turn_of`). Held: rolled
  back from a base (`checkpoint::RollbackBase`; hint, arena, host writes;
  verification checks the hint byte-exactly; the base-owned pages no base
  names go with it, `Archive::release_base_owned`; uploads never; the
  last base is kept past the boundary until the next is taken against
  it, or a capture, so a never-captured instance hashes all once).
  Running: a live view (trap or, verified, a write outside the arena fails
  the Block). Refused from a Block, and for a non-checkpointable one.
  A running Block's boundary serves one batch, the Requests pending as it
  began (`observe_batch`); later ones wait for the next turn. Untaken
  Requests are offered again within the batch while turns make progress.
  An idle wait an observation breaks keeps its instants
  (`Turns::idle_started`, `live_after_instants`). A held instance shut
  down runs nothing: every cell's shutdown is requested, then its holds
  end (`Holds::ended_held`), and its Blocks end `Stopped` at their gates,
  serving no pending observation. `fw restore DIR ID
  --observe [BLOCK=]PATH` reads a checkpoint through a held fork
- **Conformance** (spec 16 *Conformance*): the host kit is
  featherweight-runtime's packaged `tests/fixtures/kit.json` (mirrored
  in the browser host), indexing every cross-host fixture as
  `transcript`/`checkpoint`/`table`/`guest` cases; `tests/kit.rs` and
  `test/kit.test.ts` run it from the index alone and assert it names
  every fixture, so a new fixture needs a case. The guest half is
  `featherweight-conformance`'s `SplitCheck` (`fw check split`): runs
  spawned `start: "held"`; a reference under a huge host quantum
  (`RuntimeConfig::with_turn_quantum`) held and checkpointed at a
  horizon (default: the last work count short of the end) and one count
  before the end; quantum runs; splits before the last hold at every
  work count per unit, near some, at a sample and past the horizon,
  through breakpoints and steps in interleaved batches plus a dense one,
  then close pairs and single points; compared by operations, stamps,
  checkpoints and ends, a diverging run bisected to a point or a minimal
  sub-batch, a hung run a divergence; default quanta include a small
  prime. Only points actually split are
  reported checked. Given `until`, every run (the probe too) stops held
  there, operations compared up to it, so a guest that never finishes is
  checkable; without it a probe that does not finish in the timeout is
  `CheckError::Unfinished`, naming `--until`. The reference counters read `woke` only in
  non-continuation turns, so they pass every way
- **Async**: `AsyncReader`/`AsyncWriter` (borrowed futures) plus
  `DetachedReader`/`DetachedWriter` (futures that don't borrow the store,
  for concurrent in-flight operations) and the erased `SharedReader`/
  `SharedWriter` client capabilities
- **Persistence**: `Backing` trait + `BackedStore`/`JsonFileBacking` in
  `json_store` (`Durability::Buffered` by default, `Synced` on request);
  both file backings write StructFS Value JSON v1 and still read pre-0.5
  plain JSON
- **Docs protocol**: Stores can provide documentation at a `docs` path

## Development Commands

These are the commands `scripts/quality_gates.sh` runs (the script adds
`--check` to fmt and `--quiet` to clippy):

```bash
# Run all quality checks: the standalone consumers' lockfiles (offline;
# online when the cache lacks a crate),
# fmt --check, clippy, tests, and a 90% region-coverage gate (coverage is
# skipped when cargo-llvm-cov is not installed)
./scripts/quality_gates.sh

# Individual commands
# Each standalone consumer's lockfile is current (any tests/*/Cargo.toml):
cargo metadata --locked --offline --format-version 1 --manifest-path tests/embedding/Cargo.toml >/dev/null
cargo fmt --all
cargo clippy --workspace --all-features --all-targets --locked -- -D warnings
cargo test --workspace --all-features --locked
# (featherweight/tests/kernel.rs builds a wasm guest, so the tests need
#  `rustup target add wasm32-unknown-unknown`; the gate checks for it)
# The lean runtime, which --all-features never builds:
cargo clippy -p featherweight-runtime --no-default-features --all-targets --locked -- -D warnings
cargo test -p featherweight-runtime --no-default-features --locked

# Run the REPL
cargo run -p structfs-repl

# Test coverage (requires cargo-llvm-cov; applies the gate's file exclusions)
./scripts/coverage.sh              # Summary with top 10 gaps
./scripts/coverage.sh gaps         # Files below 95%, sorted by missed regions
./scripts/coverage.sh file src/foo.rs  # Uncovered lines in a file
./scripts/coverage.sh html         # HTML report in browser
```

## Release fixtures

`tests/embedding`, `tests/portable` and `tests/applications/*` are standalone
Cargo projects (not workspace members) that consume the crates as an
independent user would. `scripts/check-release.sh` and
`scripts/check-featherweight-release.sh` build them against the workspace via
path dependencies and against extracted package archives; they are not run by
`cargo test --workspace`. The wasm-only `featherweight-guest` is natively
tested by `scripts/check-featherweight-release.sh`. See `docs/releasing.md`.

The browser host (`featherweight/host/browser`) is also the npm package
`featherweight-browser-host` (version = the workspace's): `index.ts` is its
public API (anything not exported there is internal), built to `dist/` by
`tsconfig.build.json` on `prepack`, with `worker` and `net-worker` subpath
entries (started, never imported; the root import has no side effects, so
the page's `RemoteNetwork` lives in `net-remote.ts`). `scripts/check-browser-package.sh` (run by `check-release.sh`) packs
it, installs the tarball into a temp dir and runs the Node consumer
`tests/browser-host-consumer` against it. `scripts/release.sh` publishes
that tested tarball after the crates (`docs/releasing.md`).
It speaks plain JSON, CBOR (`cbor.ts`, byte-identical to
`structfs-serde-store`'s profile: `featherweight/tests/browser_cbor.rs`
generates `cbor-parity.json` and `cbor-probe.wasm`, ignored
`regenerate`) and Value JSON, and refuses any other declared
serialization (FlexBuffers included) at load, `invalid_argument`. A live
instance keeps Node alive until its run ends (`ManagementStore.close()`
ends them); `ManagementOptions.output`/`log` see its output and
`transcriptSink` persists its recording line by line in `fw --record`'s
format. Simulation is not supported there.

## Code Style

- Keep solutions simple and focused - avoid over-engineering
- Prefer editing existing files over creating new ones
- Error types: `http`, `repl` and `featherweight-runtime` use `thiserror`;
  `core-store` and the other substrate crates hand-write `Display`/`Error`
  impls. Either is fine; match the crate you are in
- Use `serde` for serialization; JSON, CBOR, and FlexBuffers are
  equivalent-tier transports (`MultiCodec::standard()` in `serde-store`),
  with JSON the human-facing default

## Commit Messages

- Use conventional commits (`feat:`, `fix:`, `refactor:`, etc.)
- Describe what changed and why — never use subjective quality labels like "S-tier", "world-class", "best-in-class", "premium", etc.
- Keep the subject line under 72 characters; use the body for detail

## Architecture Decisions

1. **Three-layer architecture**:
   - `ll-store`: Pure bytes, no semantics
   - `core-store`: Record/Value abstraction, path routing
   - `serde-store`: Serde integration for typed access

2. **Provider interfaces**: Stores support synchronous, borrowed async, detached,
   and shared-client access with explicit concurrency contracts. The sync HTTP broker uses a deferred execution pattern (write queues, read executes).

3. **Path-based routing**: Paths are the universal addressing mechanism. The `Path` type normalizes trailing slashes and validates components.

4. **Mutable provider Reader/Writer traits**: Both `read()` and `write()` take `&mut self`.
   This is intentional—some stores (HTTP broker, filesystem) have state that
   changes on read. Using `&mut self` uniformly avoids the complexity of split
   traits or interior mutability. For concurrent access, wrap stores in
   `Arc<Mutex<_>>` explicitly.

5. **Default context mounts** (`DEFAULT_MOUNTS` in `repl/src/mounts.rs`): The
   REPL provides built-in stores at `/ctx/*`:
   - `/ctx/repl` - REPL documentation
   - `/ctx/http` - Background HTTP broker (`BackgroundHttpBrokerStore`)
   - `/ctx/http_sync` - Sync HTTP broker (blocks until complete)
   - `/ctx/sys` - OS primitives (env, time, proc, fs, random)
   - `/ctx/registers` - Registers (session-local named values)
   - `/ctx/help` - Documentation system

   Beyond these, `ctx/mounts` mounts the `network` type (the
   `structfs.network` profile, `repl/src/network_store.rs`): in-memory
   by default, or `"edge": true` for host TCP/UDP behind a `Policy`
   (the `PolicyConfig` subset `allow`, `publish`, `publish_udp`, `links`,
   `allow_unpublished`), which
   `ConfinedReplStoreFactory` refuses unless `with_network`; every network
   mount serves its host-side `observe`

## Common Patterns

### Adding a new store type

1. Implement `Reader` and `Writer` traits from `structfs_core_store`
2. To make it mountable in the REPL, add a variant to the REPL's
   `MountConfig` in `repl/src/mounts.rs` (serde-tagged by `type`; add it
   to `MountConfig::TYPES` too) and build it in `CoreReplStoreFactory::create`
   in the same file
3. Decide its confinement in `ConfinedReplStoreFactory` (same file): its
   `create` and `permits` match every variant exhaustively, so a new type
   does not compile until you decide. A type that opens host paths gets an
   arm resolving its path with `self.confine(path)?`; a network type joins
   the refused arm in `permits` (allowed only `with_network`); a type
   holding no host resources (like `memory`) joins the arm that delegates
   to `CoreReplStoreFactory`. Add the row to the confinement table in its
   doc comment

core-store's `MountStore<F: StoreFactory>` owns only the mechanism: the
factory names its `Config` type, decodes it from the `Value` written to
`ctx/mounts/<name>` (`config_from_value`), encodes it for the listing
(`config_to_value`), and builds the store (`create`). Other embedders
define their own factory and config type.

### The HTTP broker pattern

The sync broker at `/ctx/http_sync` queues on write and executes on read:

```bash
# Write queues the request, returns handle path
write /ctx/http_sync {"method": "GET", "path": "https://example.com"}
# Returns: /ctx/http_sync/outstanding/0

# Read from handle executes the request (blocks), then caches the response
read /ctx/http_sync/outstanding/0
# Returns: HttpResponse with status, headers, body
```

The background broker at `/ctx/http` starts the request on write. Reading the
handle returns its `RequestStatus` without waiting; read `response` (absent
while pending) or park on `response/wait`:

```bash
write /ctx/http {"method": "GET", "path": "https://example.com"}
# Returns: /ctx/http/outstanding/0
read /ctx/http/outstanding/0                 # RequestStatus
read /ctx/http/outstanding/0/response/wait   # HttpResponse, once ready
write /ctx/http/outstanding/0 null           # Release (abandons the request)
```

Both brokers are bounded by `BrokerLimits` (256 live handles, then
`Overloaded`; 16 requests in flight). An `http` mount (`HttpClientStore`)
stays below its base URL: absolute URLs, `//host` and `..` paths are
`InvalidArgument`, redirects out of the base are not followed
(`RedirectPolicy::below`), and a Null write sends `DELETE`.

### The sys store

OS primitives exposed through paths:

```bash
read /ctx/sys/env/HOME           # Environment variables
read /ctx/sys/time/now           # Current time (ISO 8601)
read /ctx/sys/random/uuid        # Random UUID v4
read /ctx/sys/proc/self/pid      # Process ID
write /ctx/sys/fs/open {"path": "/tmp/file", "mode": "write"}  # File handles
```

`SysStore::rooted(dir)` confines fs to `dir`, serves an empty `env`,
makes `proc/self/cwd` a read-only `"/"`, serves `proc/self/args` as `[]`
and does not serve `proc/self/exe` (both would name host paths, often the
root); `SysStore::confined(fs, env)` picks the env
(`EnvStore::allowlisted`). The pid, clocks and randomness are still the
real process's. Rooting `sys` alone does not confine a
REPL (`ctx/mounts` can still mount host paths and HTTP); for that use
`ReplCore::with_context(StoreContext::confined(ConfinedReplStoreFactory::new(root)?))`.

### REPL Registers

Registers store command output for later use:

```bash
@handle write /ctx/sys/fs/open {"path": "/tmp/test", "mode": "write", "encoding": "utf8"}
write *@handle "Hello"           # Dereference to use as path
read @handle                     # Read register contents
write *@handle/close null        # Close the handle
cd @handle                       # read/write/ls/cd resolve @reg alike
write @handle null               # Delete the register (null deletes)
```

(fs handles default to base64; `"encoding": "utf8"` makes the plain string
write work. `commands::tests::claude_md_register_example_writes_a_file`
runs the first four lines.)

`*@reg` also dereferences a register holding a Reference (`{"path": ...}`,
as `accept` returns): captured from a read, its path is rebased on the
mount point of the store it was read from (`StoreContext::dereference`);
otherwise it is root-relative.

## Testing

Unit tests live alongside code in `#[cfg(test)]` modules. Current coverage: ~94% region coverage (the gate measures regions, with the exclusions below).

### Testing Infrastructure

The codebase uses dependency injection to enable testing without external
dependencies. The two test doubles below are `#[cfg(test)]`, so they exist
only inside their own crate's unit tests; other crates and the release
fixtures cannot import them.

**TestHost** (`packages/repl/src/io/test_host.rs`, crate-internal): in-memory
`IoHost` for driving `ReplCore::run` without a terminal.
```rust
let mut host = TestHost::new();
host.queue_inputs(["read /ctx/sys/time/now", "exit"]);
ReplCore::new().run(&mut host)?;
let text = host.output_text();
let prompt = host.last_prompt();
```

**BlockingHttpExecutor / MockExecutor** (`packages/http/src/executor.rs`):
`BlockingHttpExecutor` is the public seam of the blocking stores;
`BlockingReqwestExecutor` is the real one (the async counterpart is
`streaming::AsyncHttpExecutor`). `executor::mock::MockExecutor` is crate-internal and returns canned
responses without network.
```rust
let executor = MockExecutor::new()
    .with_response("/api/data", MockExecutor::success_response(json!({"key": "value"})));
let store = HttpBrokerStore::with_executor(executor);
```
Outside the http crate, implement `BlockingHttpExecutor` yourself and pass it
to `HttpBrokerStore::with_executor`, `BackgroundHttpBrokerStore::with_executor`
or `HttpClientStore::with_executor`.

**StoreFactory injection**: `StoreContext` is generic over a `StoreFactory`
(`StoreContext::with_factory`), for testing with mock stores.

### Untestable Code

`scripts/quality_gates.sh` excludes these from the coverage gate, and
`scripts/coverage.sh` applies the same `EXCLUDED_FILES` list (keep the two
in sync):
- `repl/src/host/terminal.rs` - Real terminal I/O (reedline integration)
- `repl/src/lib.rs`, `repl/src/main.rs` - Entry points
- `featherweight/guest` - wasm-only guest SDK (tested by
  `scripts/check-featherweight-release.sh`)

## Files to Know

- `packages/core-store/src/path.rs` - Path parsing and validation
- `packages/core-store/src/mount_store.rs` - `MountStore<F: StoreFactory>` and the `StoreFactory` trait
- `packages/core-store/src/overlay_store.rs` - OverlayStore for composing stores
- `packages/http/src/client_store.rs` - `HttpClientStore` (read GET, write POST)
- `packages/http/src/sync_broker.rs`, `background_broker.rs`, `broker_common.rs` - the two HTTP brokers and their shared paths/docs
- `packages/http/src/executor.rs` - `BlockingHttpExecutor`, `BlockingReqwestExecutor`, and the test-only `mock::MockExecutor`
- `packages/sys/src/lib.rs` - SysStore with all sub-stores
- `packages/repl/src/mounts.rs` - REPL `MountConfig`, `CoreReplStoreFactory`, and `DEFAULT_MOUNTS`
- `packages/repl/src/store_context.rs` - `StoreContext`: mount/unmount and help indexing
- `packages/repl/src/help_store.rs` - Help system
- `packages/repl/src/commands.rs` - Command parsing, register handling, dereference syntax
- `packages/repl/src/io/test_host.rs` - TestHost for testing REPL without terminal
- `docs/releasing.md` - Release procedure; `docs/release-status.md` - generated registry state
- `docs/history/` - Dated validation/audit records and the completed `plans/` (not living docs)

## Contract boundaries (0.4, carried into 0.5)

Isotope exposed stores follow the Null-as-deletion convention; internal data
structures, snapshot construction and state batch operations may preserve Null.
Use `MemoryStore::from_entries` for explicit snapshot import. `SharedReader` and
`SharedWriter` are the erased shared client capabilities (0.5 renames their
methods to `read_shared`/`write_shared`). All implicit typed reads
(`read_typed`) are parsed-only; raw records need `read_as` with a codec. For
core-Wasm embedding, `CoreWasmEngine::prepare` the code, then
`start_sync`/`start_async` with an explicit `CleanupSupervisor`, and join the
`ExecutionOwner` to recover host state. See docs/migration-0.4.md,
docs/migration-0.5.md (the 0.5 breaking cleanup, including the
`close`/`join` stop verbs and the facade feature renames),
docs/migration-0.6.md (0.6's breaking changes, including the `Cascade`
overlay rewrite) and docs/history/plans/02-coherent-contracts.md.
