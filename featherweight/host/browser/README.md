# The browser host

A strict-TypeScript host for the core-wasm binding
(`isotope/spec/11-core-wasm-binding.md`): the same guest binaries the
native runtime executes with wasmtime run here, in a browser or in
Node, with no runtime dependencies. Two imports (`read`, `write`) and
their byte-payload forms (`read_bytes`, `write_bytes`: a byte string as
its bytes, no codec; status 2 for a value that is not one, status 3 for
one the declared serialization cannot carry, in Value JSON v1, where a
plain `read` fails -9), `block_alloc` delivery, the typed error taxonomy
as status codes,
and the native guest-contract traps (the 64 MiB transfer cap, ranges
outside memory, the path checked before the data) — the binding's host
side, demonstrated portable. The bytes probe
(`test/fixtures/bytes-probe.wat`, a plain-JSON guest moving console bytes
through the byte imports) and the UDP probe (`udp-probe.wat`: a datagram
lost to a plain `read`'s -9, another answered to `read_bytes` with status
3) record here byte-identically to the native
`bytes-rust-recorded.jsonl` and `udp-rust-recorded.jsonl`, and both hosts'
recordings replay on both; `contract-probe.wat` pins the traps.

A guest's manifest declares its serialization: `application/json`,
`application/cbor` (StructFS CBOR v1, `cbor.ts`) or
`application/vnd.structfs.value+json;version=1` (`value-json.ts`). The
CBOR codec is a port of `structfs-serde-store`'s profile, byte for byte:
shortest heads, map keys in UTF-8 byte order, every float as binary64,
the native limits (16 MiB documents, depth 64, 65536 entries, 4 MiB
strings, 8 MiB byte strings) and the native codec failure kinds.
`test/fixtures/cbor-parity.json`, generated natively
(`cargo test -p featherweight --test browser_cbor -- --ignored
regenerate`), pins it: every value encodes to the native bytes and reads
back re-encoding them, and every malformed document is refused with the
native kind. The native runtime also speaks `application/x-flexbuffers`;
this host does not, and refuses a manifest declaring it (or any other
serialization it does not speak) as it is read, with a typed
`invalid_argument` naming the ones it speaks (`SERIALIZATIONS`) — never
reading the guest's bytes as JSON. A manifest naming none speaks the one
its definition declares (`serialization`, `application/json` by
default), as natively.

Transcripts (`isotope/spec/12-determinism.md`) are supported in the
same wire format the native runtime writes: a run recorded by `fw
run --record` replays here, and a run recorded here replays there.
The committed fixtures under `test/fixtures/` pin that contract in
both directions, digests included. Transcripts and session logs are
written as canonical JSON — object keys sorted recursively in UTF-8
byte order (the native `BTreeMap` order), no whitespace, exact
integers spliced verbatim — so the same answers are the same bytes on
either host: the seeded probe's recording here is byte-identical to
`seeded-recorded.jsonl`, which the native runtime recorded. A polling
block's idle stretches are recorded as repeat lines (spec 12, *Repeated
Operations*) by the native rule, decision for decision — the seeded
polling probe's recording here is byte-identical to `poll-recorded.jsonl`
— and every replay, seek, `preambleProfile` and session link expands them
as natively (`operations(lines)` expands a transcript).

Those fixtures are indexed as the host conformance kit
(`test/fixtures/kit.json`, spec 16 *Conformance*): each case names its
guest, run configuration and expected transcripts, checkpoints or
tables. `test/kit.test.ts` runs every `transcript` and `checkpoint` case
from the index alone, and checks that the index names every fixture and
that each table and guest file parses, as featherweight-runtime's
`tests/kit.rs` does natively. A third host runs the same index.

## The package

The host is the npm package `featherweight-browser-host`, versioned with the
workspace (0.6.0): ES modules in `dist/` with their `.d.ts` declarations, and
no runtime dependencies. It runs in a browser (a page or a worker) and in
Node 22 or later (`engines`). The built modules need about Node 19 (the
global Web Crypto) and nothing newer; 22 is the oldest maintained line.
CI runs the package check (`scripts/check-browser-package.sh`: pack,
install, the consumer) on Node 22.x and 24.x, and the full release check on
the pinned 25.9.0. The check itself needs 22.18+ or 23.6+, since it runs its
TypeScript consumer natively.
Importing the package root has no side effects, in a page or in a worker.

```sh
npm install featherweight-browser-host
```

| Entry point | What |
|---|---|
| `featherweight-browser-host` | The supported API (`index.ts`); anything it does not export is internal |
| `featherweight-browser-host/worker` | The resident Block's worker: give its URL to `WorkerHost.start`'s `createWorker` |
| `featherweight-browser-host/net-worker` | The page's network in a worker of its own, driven by `new RemoteNetwork(worker)` |

Both worker entries start serving as soon as they load in a worker, so they
are never imported, only started from their resolved URL:

```ts
const url = new URL(import.meta.resolve("featherweight-browser-host/worker"));
new Worker(url, { type: "module" });   // a page with an import map
new Worker(url);                       // Node (worker_threads)
```

Bundlers do not rewrite `import.meta.resolve` of a package specifier; use
the bundler's own worker or asset import instead (with Vite, `import url
from "featherweight-browser-host/worker?url"`). Only the import-map and Node
forms above are checked here. The entries' `node:worker_threads` imports
carry `webpackIgnore` and `@vite-ignore`, so bundlers leave them alone.

The declarations name the web platform's `WebAssembly` and `BufferSource`
types, so a TypeScript consumer compiles with the `dom` or `webworker` lib.
The package loads no `.wasm` of its own: guests are bytes the embedder passes.

### The management store, from JavaScript

The management store is the API, as natively: instances, holds, turns, steps,
breakpoints, checkpoints and observation are paths on one store (spec 16, *The
Management Store*), and every `read` and `write` returns a promise
(`transcript`, `close` and `guestView` are synchronous). `<inst>` is the path
a spawn or restore answers (`instances/outstanding/<i>`), `<b>` a Block's
transcript key as one component (`blockName("held/c")`).

```ts
import { blockName, ManagementStore } from "featherweight-browser-host";

const mgmt = new ManagementStore({ determinism: { mode: "seeded", seed: 7 } });
const artifact = await mgmt.write("blobs", wasmBytes);
const inst = await mgmt.write("instances", {
  assembly: "held", blocks: { c: { artifact, args: ["100000"] } }, public: "c",
});
const block = `${inst}/blocks/${blockName("held/c")}`;
await mgmt.write(`${inst}/paused`, true);
await mgmt.write(`${block}/step`, { budget: 1000 });
const count = await mgmt.read(`${block}/observe/count`);
const taken = await mgmt.write(`${inst}/checkpoints`, {});
const fork = await mgmt.write("instances", { from: { path: taken }, start: "held" });
```

| Rust (`featherweight-runtime`) | JavaScript (`featherweight-browser-host`) |
|---|---|
| `Runtime::management_store(dir)` | `new ManagementStore(options)` (the archive lives in memory) |
| `.with_imports(map)` | `options.imports` |
| `.with_archive_quota(bytes)` | `options.quota` (`BROWSER_QUOTA`, 1 GiB, by default; `quotaFromMemory` opts in to growth) |
| `.with_max_checkpoints(n)` | `options.maxCheckpoints` |
| `.with_verification(true)` | `options.verify` |
| `.with_transcripts(provider)` | `options.transcripts` (name → JSONL, or a promise of it: a loader from storage) |
| `RuntimeConfig::with_observation_log(store)` | `options.observationLog` |
| `RuntimeConfig::with_stdio_provider(provider)` | `options.output(block, stream, bytes)` |
| `RuntimeConfig::with_log_sink(sink)` | `options.log(block, level, value)` |
| `RuntimeConfig` determinism | `options.determinism` (`live` or `seeded`) |
| `host_store()` read / write | `mgmt.read(path)` / `mgmt.write(path, value)` |
| write `instances` a definition (spawn) | `mgmt.write("instances", definition)`: one Block, its artifact a blob |
| write `instances` `{"from": …}` (restore; `start`, `accept`, `replay`) | `mgmt.write("instances", {from: {path: "checkpoints/<c>"}, …})` |
| read `<inst>` / `<inst>/wait` | `mgmt.read(inst)` / ``mgmt.read(`${inst}/wait`)`` |
| write `<inst>` Null (release, shuts the instance down) | `mgmt.write(inst, null)`; `mgmt.close()` releases every one (a live instance keeps Node alive until then) |
| `<inst>/paused` | ``mgmt.write(`${inst}/paused`, true)``; `false` releases |
| `<inst>/accept` (a list of mounts) | ``mgmt.write(`${inst}/accept`, ["services/out"])`` |
| write `<inst>/checkpoints` `{}` (capture) | ``mgmt.write(`${inst}/checkpoints`, {})`` → `checkpoints/<c>` |
| read `<inst>/store/…` (the public Block's store) | ``mgmt.read(`${inst}/store/count`)`` |
| read `<inst>/blocks/<b>/turn`; write `{"resume": true}` | ``mgmt.read(`${block}/turn`)``; ``mgmt.write(`${block}/turn`, {resume: true})`` |
| write `<inst>/blocks/<b>/step` `{"budget", "unit"?}` | ``mgmt.write(`${block}/step`, {budget: 1000})`` (resolves once the turn ran) |
| `<inst>/blocks/<b>/breakpoints` | ``mgmt.write(`${block}/breakpoints`, {at: 3000})`` → `…/breakpoints/<id>`; Null there deletes it |
| read `<inst>/blocks/<b>/observe/<path>` | ``mgmt.read(`${block}/observe/count`)`` |
| read `checkpoints/<c>`, `pages/…`, `blobs/…`, `meta` | `mgmt.read("checkpoints/<c>")`, … |
| write `blobs` bytes; `put_verified(item)` | `mgmt.write("blobs", bytes)`; `mgmt.write("pages/sha256_<hex>", bytes)` (the name checked) |
| `import_checkpoint(id, value)` | each item written first, then `mgmt.write("checkpoints", value)`: an import at a **fresh** id (ids are not kept; `checkpoints/<n>` is not writable) |
| `ManagementStore::checkpoint_items(value)` | `checkpointItemPaths(value)` |
| a Block's own view (`instances/self`) | `options.manageImport`; `mgmt.guestView(id)` |
| `fw run --record` transcript | `options.record`, then `mgmt.transcript(key)` |
| `fw run --record DIR` (a file per Block, appended as it records) | `options.transcriptSink(key)` → a sink given each final line in `fw --record`'s tagged format |

Rust-only, with no JavaScript counterpart: `skip_checkpoint_id` (ids are
never chosen here), `item_path` and `item_name` (the names are SHA-256 of
the bytes; a write with a wrong one is refused), and the constants
`PAGE_SIZE`, `MAX_BLOB_BYTES`, `MAX_VALUE_BYTES` and `DEFAULT_QUOTA` (here
`BROWSER_QUOTA` is the default). `ManagementStore::instance(handle)` has an
internal counterpart only: reach an instance through its paths.

Outside an instance, `prepareBlock` runs one Block in a batch run (turns
driven to the end) and `WorkerHost` runs one resident in a worker; the rest of
the entry point is the pieces those take (`IsoStore`, transcripts, the session
log, the console, the network) and the value and error types every answer
uses (`StoreError`, `status`, `RawJson`, `JsonFloat`).

`scripts/check-browser-package.sh` packs the package, installs the tarball
into a fresh directory and runs `tests/browser-host-consumer` against it (see
`docs/releasing.md`); the release driver, `scripts/release.sh`, publishes
that tested tarball after the crates.

## Pieces

| File | What |
|------|------|
| `index.ts` | The package's public entry point: the supported API, re-exported from the modules below |
| `structfs-host.ts` | The binding host: `instantiate(wasmBytes, store, {memoryCeiling})` → `{manifest, run}`; the `structfs` imports `read`, `write`, `read_bytes` and `write_bytes` (spec 11, *Byte payloads*); `manifest()` admits the guest's declared `memory.max` against the ceiling (4 GiB by default) and its initial memory, a typed `resource_limit` otherwise (spec 11; a browser cannot cap growth, so this is admission only); a `block_alloc` answering 0 traps the call (`GuestContractError`); validates guest paths (status -7) before any store sees them, as the native binding does; `canonicalText` (the canonical JSON rendering); malformed write payloads become `codec` failures delivered as the native diagnostic envelope |
| `cbor.ts` | StructFS CBOR v1 (`application/cbor`): `encodeCbor`/`decodeCbor`, a byte-for-byte port of the native profile with its limits and failure kinds, pinned by `test/fixtures/cbor-parity.json` |
| `errors.ts` | The typed error taxonomy (status, wire type, transcript label per kind), pinned to the native runtime's table by `test/fixtures/error-kinds.json` |
| `hash.ts` | FNV-1a 64 and splitmix64 — the digest and entropy primitives both hosts share |
| `iso-store.ts` | A minimal `/iso` surface answering as the native one does: mailbox, responses, `self`/`self/id`/`self/args`, env, stdio, logs, time, randomness, shutdown. A section it does not serve (`iso/net/...`), or a path off a fixed-shape section's `meta` templates (`iso/console/stderr`), is refused at routing (`no_route`; `proc`, never granted here, `permission_denied`) for reads, writes and watches; an open section (`env`, `timers`, `watches`) answers absent for a name it does not hold; unwritable `iso/` paths are refused; paths outside `iso/` are denied as unwired |
| `determinism.ts` | Seeded time and entropy (spec 12), bit-identical to the native runtime — the committed seeded fixture holds both hosts to one derivation |
| `transcript.ts` | Spec 12 transcripts: `RecordingStore`/`ReplayingStore` wrapping any store, canonical JSONL to/from the native runtime's format (spec 12 interchange lines — plain, a line holding a byte string tagged so its bytes replay as bytes — or `fw --record`'s tagged lines); class records, repeat lines, effect payloads on request; `preambleProfile` sizes a seek's fast-forward |
| `turns.ts` | Turn-driven Blocks (spec 16): the manifest's `turn` (one unit, or several with `turn.units`, their counters and `turn_limit` checked against the exports) and `replay_key`, turn targets (`TurnBudget`: a budget and limits), wake sets, the turn state `iso/turn` serves, and `driveTurns`, the native driving loop |
| `stamp.ts` | A Block's stamp (an integer, or a map of every declared unit's counter) and repeat lines' stamp progressions, as natively |
| `breakpoint.ts` | A Block's breakpoints (spec 16, *Breakpoints*; the native `breakpoint.rs`): pending, in force, hit and missed, trims, captures |
| `manage.ts` | `ManagementStore` (spec 16, *The Management Store*): `instances` (spawn, restore, handles with `paused`, `accept`, `checkpoints`, `blocks/<b>/{turn, step, endpoints, observe}`, `store`, `wait`), `checkpoints`, `pages`, `blobs` and `meta`, every operation asynchronous; `guestView`, the store as a Block of an instance sees it (`instances/self`) |
| `instance.ts` | `Instance`: one turn-driven Block driven between turns on its thread, with counted holds (management, stop, step, capture, unaccepted effects), steps, captures, restores, its network view, and observation turns (in place, or live views) |
| `observe.ts` | `Observations`: a Block's observation Requests (spec 16, the native `block/observe.rs`), taken only in observation turns |
| `archive.ts` | The checkpoints, pages and blobs: SHA-256 names by SubtleCrypto, reference counts and provisional references, strict import, quota and bounds (a port of the native `archive.rs`) |
| `checkpoint.ts` | Capture (incremental, with the `written_pages` hint and verification), mutable globals, guest-chosen values held encoded, and restore into a fresh instance |
| `wasm-module.ts` | A module's shape read from its binary: its exported mutable globals and their types, and why it is not checkpointable; `pinnable`, the module rewritten so an observation turn can pin its memory |
| `run-block.ts` | `prepareBlock`: instantiate, read the manifest, compose the boundary, check the replay key, and run — through `run`, or in turns |
| `block-store.ts` | `createBlockStore`: composes a block's boundary — its namespace (`IsoStore`, granted mounts), meta lens, transcript wrapper, session tap — and fast-forwards seeded sources past a seek's replayed prefix |
| `namespace.ts` | A block's namespace: `/iso` and its granted mounts; anything else unwired |
| `meta-lens.ts` | Descriptors read from a mount's `meta` and pinned (the native meta lens): watchability and determinism classes, class records |
| `value-json.ts` | StructFS Value JSON v1, the tagged profile (`C1`, byte-identical to the native encoder): a guest serialization, the network channel's, `fw --record`'s line format |
| `net-store.ts` | The network profile (spec 15): a port of structfs-net's engine, handle cells, `MemoryNetwork`, `Switch` |
| `net-schema.ts` | Generated from structfs-net: templates, descriptors, docs, default limits |
| `net-grant.ts` | `BrowserNetwork` (one switch for the page's blocks, each block's granted view, the page edge) and `NetServer` (serves a worker) |
| `net-client.ts` | The worker's network store: operations posted to the network's thread, answers read from a ring, the park bounded |
| `namecode.ts` | Namecode and StructFS key addressing (`PathComponent::encode`/`key_of`), ported and pinned to the crate |
| `net-resume.ts` | `ResumeView`: the guest's handle ids across a seek handoff (the crate's `Resume`) |
| `net-remote.ts` | The network in a worker of its own (`serveNetwork`) and the page's handle on it (`RemoteNetwork`); importing it runs nothing |
| `net-worker.ts` | The network worker's entry: started as a worker, it serves (`serveNetwork`); never imported |
| `byte-ring.ts` | A bounded SPSC byte ring over SharedArrayBuffer: a parked consumer, a never-blocking producer |
| `console.ts` | The console (spec 09): `BrowserConsole`, the page's terminal (input, one-shot EOF, resize, mode, output stream, replayed output), `CookedLine` (an optional cooked line discipline), and the guest's side (`GuestConsole`; `NullConsole` when none is attached) |
| `session.ts` | The session log (spec 12): an arrival-order forensic timeline across every block the page runs; `tap()` wraps any store transparently |
| `channel.ts` | One-slot SharedArrayBuffer channel — a parked mailbox read via `Atomics.wait` |
| `worker.ts` / `worker-host.ts` | Resident-server mode: the guest's synchronous `run()` lives in a worker, parked between requests; `record`/`replay`/`seek` options wrap its store. Requests to a guest that exited or failed reject with `overloaded` ("store temporarily unavailable"), never hang |
| `profiles.ts` | The headless interactive v1 session model (input envelopes, validation), browser-compatible |
| `web-globals.d.ts` | The few web globals the host touches, declared minimally |
| `index.html` + `serve.ts` | The demo: wasm-kv resident in a worker, driven by buttons |
| `test/` | Node tests (`node --test`, TypeScript run natively), the cross-host fixtures, `record-fixture.ts` (regenerates `js-recorded.jsonl`, `iso-parity.jsonl`, `net-js-recorded.jsonl`, `console-js-recorded.jsonl`, `turns-js-recorded.jsonl` and `turns-waited-js-recorded.jsonl`), `parity.ts` (the parity op list) and `kernel.test.ts` (the `kernel` example, built by `scripts/browser_host_test.sh`, run unchanged) |

## The `/iso` surface

- `iso/self/id` answers `block:{key}` — the block's stable key
  (`IsoStoreOptions.block`, or `WorkerHost`'s `block` /
  `determinism.block`), as the native runtime derives it from the
  transcript key. `iso/self` is the map `{id, args, state, interface?}`.
- `iso/time/now` is millisecond ISO 8601 UTC with a `Z`
  (`2000-01-01T00:00:00.251Z`), live and seeded, on both hosts.
- `iso/time/after/{ms}` really sleeps when live (`Atomics.wait` inside
  the import; a busy wait where waiting is forbidden) and answers `ms`;
  under seeded sources it advances the virtual clock `ms` ticks at once.
- `iso/random/int` covers the full signed 64-bit range (eight random
  bytes, little-endian), delivered exactly as `RawJson`.
- `iso/log/{level}` accepts `debug`, `info`, `warn`, `error`. Any other
  write within `iso/` is `permission_denied` "iso path is not writable:
  iso/…"; anything outside `iso/` is `permission_denied` "path is not
  wired into this namespace: …" — the native messages. Unknown reads
  within `iso/` are absent.
- `read iso` lists the same thirteen sections, with the same descriptions,
  as the native runtime (`proc` aside, which this host never grants), plus
  `console` where one is attached (as natively), and
  every one reads as a map (or, for `capabilities`, an array) — values
  where reading has no effect, the native child descriptions otherwise.
  Three answers are per-host data and differ from native by design:
  `capabilities` lists only the mounts this host can grant
  (`config` and `services/network` when given, `[]` without);
  `execution/budget` is `{"scope":"instance"}` (no call/event/reply
  budgets, no fuel metering); and `meta` describes only the paths this
  host serves — the native lens minus `proc`, which this host never
  grants. Mailbox timers (`iso/timers`) arm, fire, list, cancel and
  re-arm after a seek as natively; a cancel withdraws a timer whose event
  the block has not read yet. No event budget is kept, so an arm is never
  `unavailable` (natively, past 256 pending events per block).
  `server/cancelled/{token}`
  answers as natively (false while the request is queued or delivered and
  unanswered, true otherwise); `self/last_error` is served and absent, as
  this host records no last error.
- `iso/server/requests/pending` drains the mailbox without parking, as
  natively: ready watches and whatever requests have arrived, never the
  shutdown (a null it takes is the next parked read's answer).
- Mailbox order is native order. The page stamps each event it sends
  (`channel.ts`, on the clock both threads share), and a timer or timed
  watch that fell due before an event was sent is delivered ahead of it,
  as natively, where it was queued when it fell due. Once the shutdown is
  delivered, nothing armed fires and every later read answers null at
  once, as natively, where nothing is delivered after shutdown is
  requested.
- `config` (`WorkerHost.start({config})`) is the block's configuration,
  read-only, as an assembly's `config` entry is natively.
- `iso/console` (spec 09): see *The console* below.
- `iso/watches` (spec 09) is served as natively — arm with `{path, tag}`
  (`iso/watches/{id}`), list and read back `{path, tag}`, cancel with Null
  (idempotent, canonical ids only), one-shot `{"op":"ready", path, tag}`
  events from `iso/server/requests`, the same refusal messages. Targets:
  `iso/time/after/{ms}` (wall-clock, seeded or not, as natively), and,
  with the network granted, its watchable paths. A target is watchable
  when its descriptor says `blocking` and not `consuming` — this host's
  own `iso/meta` for `iso/`, the mount's `meta` lens (read and pinned,
  `meta-lens.ts`) beneath a mount; others are `invalid_argument` naming
  the reason, unmounted paths `permission_denied`. A network watch waits
  on the network's thread and fires into the mailbox channel; a cancel
  wins until the block reads the event; a wait that fails delivers the
  spec 07 error map (`{type, message, retryable}`) as natively. The
  mailbox parks no longer than the next deadline. No event budget is
  kept, so an arm is never `unavailable`. Console targets (`iso/console/ready`,
  `tx/ready`, `tty/size/changed/{rev}`) are judged before each mailbox
  park, and the page's console wakes the mailbox when one may be ready.
- The network (spec 15): see *The network* below.
- A malformed write payload is a codec error whose message names the
  failure class exactly as the native codec does — `Syntax`,
  `DuplicateKey` (a repeated object key, which `JSON.parse` would accept),
  `InvalidUnicode` (a lone surrogate), `OutOfRange` — never the JS
  parser's own position text.
- `iso/random/bytes/{n}` answers a `Uint8Array` (a byte string: a
  plain-JSON guest's `read` gets a codec `unsupported_value`, and its
  `read_bytes` the bytes, as natively); `n` past 1 MiB is
  `resource_limit`. `iso/time/after/{ms}` past 9223372036854 ms is
  `invalid_argument`; the virtual clock saturates at i64::MAX ns.
- Numbers keep their kind: a payload's `1.0` decodes to a `JsonFloat`
  and renders back as `1.0`, floats render exactly as serde_json does
  (spec 12), integers past 2^53 stay exact (`RawJson`), and numbers no
  Value can hold are codec `out_of_range` — the native JSON codec's rules.

The shared parity fixture — `test/fixtures/iso-parity-ops.json` (the
operation list, with write payloads as JSON text) and `iso-parity.jsonl`
(the recorded answers), mirrored into the native runtime's fixtures —
covers identity, entropy, the virtual clock and its saturation, the root
and every host-independent section listing (all but `meta` and
`execution/budget`), refusals of every kind including malformed
payloads, float renderings, and the console of a block with none
attached (every section and lens, malformed sizes and revisions, bad
modes and payloads, a chunk past 64 KiB, raw without a terminal, console
watches). Each host
runs the op list through its own boundary decoder and surface and must
reproduce the transcript byte for byte.

## The network

A guest that uses `services/network` natively runs unchanged here. The
page owns one network; each resident block is granted a view of it.
Run the network in a worker of its own — recommended: the page's own
work (layout, an iframe's scripts) then never delays a guest's answers,
and a guest's traffic never janks the page:

```ts
import { RemoteNetwork } from "./net-remote.ts";  // the package root exports it too

const network = new RemoteNetwork(
  new Worker(new URL("./net-worker.ts", import.meta.url), { type: "module" }),
  { roster: ["web", "db"] },              // every block name of the page
);
const web = await WorkerHost.start({
  createWorker, wasm, block: "web",
  network: { network, grant: { publish: [{ guest: 80, host: "127.0.0.1:8080" }] } },
});
// The page is the host: wait for the block to listen, then connect to
// the published address; the block accepts on its listener for port 80.
await network.whenListening(8080);
const conn = await network.connect(8080); // {readable, writable, local, remote, close}
// ... and always end it: await conn.close() (or conn.reset()).
```

For simplicity the network can also live on the main thread: pass a
`BrowserNetwork` (net-grant.ts) instead — the same options, the same
grant, `connect` and `whenListening` answered synchronously.

One network is one switch **scope**: its blocks reach each other by
name, as one `fw` assembly instance's do. Every name it has handed a
view, and every name of its `roster`, is reserved on every endpoint, live
or not — as `fw` reserves every block name of an assembly — so a connect
to a peer not started yet (or stopped) fails `refused`, whatever the
start order, and the name never reaches anything else. Each view is
bounded by `fw`'s `block_limits()` (`net-schema.ts` `BLOCK_LIMITS`: 64
listeners of backlog at most 32, 512 outbound and 512 accepted
connections, 32 connecting, 64 sockets, 64 MiB of buffers, ...),
overridden by the network's `limits` and then each grant's (fields of
`structfs_net::Limits`; an unknown one is refused).

- **The store** (`net-store.ts`) is a port of structfs-net's engine,
  handle cells and in-process fabric: the same paths, values, error kinds
  and messages, descriptors (`net-schema.ts`, generated from the crate),
  budgets and default `Limits`. Every block of the page shares one
  `Switch`: a block reaches another by name (`db:5432`) and by its links,
  and itself over loopback.
- **The grant** (`NetworkGrant`, the `structfs_net::PolicyConfig` JSON
  shape: `publish`, `expose`, `links`, `reserved`, `allow_unpublished`,
  `limits`) behaves as `fw`'s `Resume(Union(switch endpoint,
  Policy(Edge)))` with no outbound rules: what the switch names stays on
  it; any other destination is the policy's, which admits none —
  `forbidden` "policy refuses a connection to …", and "policy refuses
  resolving '…'" for a lookup. `policy` reads as the native union merges
  it; a listener on a published port reads `published: true`.
  Publications compare as parsed addresses (`localhost` is `127.0.0.1`, a
  mapped IPv6 address its IPv4, a wildcard claims its port on every
  address), as `fw` checks them. `allow_unpublished` lets unpublished
  listens through to the page too, bound as the edge binds them: at the
  listen's own address (every address when it names none; an address the
  page does not hold, or a name, is refused as natively), on the guest's
  port, and refused `conflict` when another block's publication or
  pass-through already holds an overlapping address; a declared `expose`
  still bounds them. A grant's `reserved` names are its own block's (as a
  `PolicyConfig`'s are its policy's); block names and the roster are
  every block's. `limits` are `structfs_net::Limits` fields as natively
  deserialized (non-negative integers, zero accepted as natively; an
  unknown field refused). `allow` must be empty: there is no outbound
  edge (no sockets, no fetch fallback).
- **The page edge** (`connect`) is the publication direction: the page
  connects to a published host address, the block accepts (`remote` the
  page client's `127.0.0.1:{port}`, `local` `{block}:{port}`, as `fw`'s
  policy shows a host client), and the page reads and writes WHATWG
  streams — standard, transferable (to a service worker, as zaqaru's
  virtual iframe needs), with backpressure: a `write` resolves only once
  the block's receive buffer took the bytes. Closing `writable`
  half-closes; cancelling `readable` shuts the receive side only;
  `close()` ends both gracefully and ends a pending read cleanly; the
  block's close is `readable`'s end. **Always call `close()`** (or abort
  `writable`): a connection holds a backlog place and buffers until it
  ends. Pending I/O keeps a connection alive, as a fetch or a socket
  does: a fire-and-forget `for await` reader (or a `pipeTo`, or
  `new Response(readable)`) runs to EOF whatever else holds it. Only an
  idle connection the page abandoned — nothing read or written pending;
  `readable` pulls only when read — is reset when collected (a
  FinalizationRegistry backstop only). `whenListening(address, signal?)` resolves once a
  connect would reach a listener (rejects for an address no grant
  publishes, or on abort).
- **The channel.** The guest's worker is parked in `Atomics.wait` and so
  can process no `postMessage`. Each operation is posted to the network's
  thread (`net-client.ts`: through the main thread, or straight to a
  network worker over a MessagePort) and answered, as tagged Value JSON
  framed in a `byte-ring.ts` ring, by `NetServer`; the worker parks on the
  ring, so a `ready` read parks exactly as long as natively and nothing
  else parks. The park is bounded (below); a server that fails
  frames an error, and a closed channel (the view released) reads
  `overloaded` "store temporarily unavailable" — a guest never waits on a
  lost server. Watch firings go into the mailbox channel. A stopped
  block's view is released; a whole-run replay creates none.
- **Waits are indexed** as the crate's are: a handle's `ready` read parks
  on its handle's own gate, an aggregate `*/ready/wait` on its view's
  ready set (which every handle's mark notifies), so a change re-checks
  only the waits it can concern.
- **Seek** is the native `Resume` (`net-resume.ts`): a seek's prefix may
  hold network writes; the prefix's operations are shown to the view,
  and at the horizon connections read `reset` (I/O `conflict`, `ready`
  at once), listeners and sockets are re-bound with their requests at the
  ports the block saw, under the ids it holds (`lost` where refused), and
  the prefix's watches are re-armed. A seek of block X takes X's place on
  the switch: with a live X still running on the same network its view is
  refused (`conflict`, "the switch already has an endpoint 'X'") — stop
  the live X first, or seek on a network of its own.
- **Remote page connections** cross from the network worker over one
  MessagePort each, in order: one chunk per pull, and a write
  acknowledged once the block's receive buffer took it — so a remote
  `write()` resolves exactly when a local one would. `close()` (a
  Promise, local and remote alike) comes in band after every write: every
  byte whose write resolved is delivered, the block reads EOF, receive
  ends, and it resolves `"closed"`; `reset()` is immediate. Remotely,
  close waits for the block to take every queued byte — a block that
  stopped reading never does — so bound it: `close({deadlineMs})` or
  `close({signal})` resets instead when that fires first, and resolves
  `"reset"`. Both work whoever holds
  the streams' locks. Nothing depends on transferable streams, so every
  platform behaves alike. If the network worker dies, every pending call
  is refused, live connections' streams error, and every block's channel
  is closed (its guest reads `unavailable`).
- **Names** are addressed as natively: a key that is not a plain path
  component is reached at its Namecode spelling (`namecode.ts`, a port of
  the `namecode` crate and `PathComponent::encode`/`key_of`, pinned by
  `namecode-parity.json`) — `meta`'s template keys, `docs/paths`, and
  names like `db.internal` in `resolve/{name}`.
- **The bounded park is exactly once**: each operation is claimed
  through one shared word holding `(seq << 2) | state` (seq wrapping at
  2^30), so every compare-and-swap names its operation — a server late to
  one can never claim the next. The server marks it running before it
  executes anything, and a client whose answer has not come within
  `network.answerMs` (on `WorkerHost.start`, 30 s by default) marks it
  abandoned. An abandoned operation never runs and answers `overloaded`
  having done nothing (no duplicated `tx`, no orphan listener, no lost
  `rx`); one the server already started (a parked `ready` read) is waited
  for however long it takes. A server that fails after claiming one
  answers `cancelled` "operation cancelled": it may have run, so its
  outcome is unknown (as natively when a scope cancels in-flight work),
  and it is not the retryable `overloaded`. Answers carry sequence
  numbers, so nothing stale is read. Only a closed channel makes every
  later operation unavailable.
- **Bytes need a byte-capable codec, or the byte imports**: `rx` answers
  Bytes, which plain JSON cannot carry: a plain-JSON `read` fails with a
  codec `unsupported_value`, as natively, and a consumed value is lost. A
  networked guest moves TCP payloads with `read_bytes`/`write_bytes`
  (spec 11, *Byte payloads*); UDP's `recv` (a `{from, bytes}` map)
  reaches a plain-JSON guest's `read_bytes` with status 3, and `send`
  takes a string `bytes`. A guest sending datagrams
  that are not UTF-8 declares
  `application/vnd.structfs.value+json;version=1` (`value-json.ts`), as
  `net-probe.wat` does.
- Not here: a host edge or outbound connections to the page, and UDP to
  the page.

`test/fixtures/net-parity.jsonl` is a 290-operation script run against
the crate's `Switch` and `MemoryNetwork`, and `net-scenarios.jsonl` a
script of parked waits (wakeups, "listener closed", "the network view was
released"), teardown (a listener closed with connections pending, an
endpoint dropped mid-connection), ephemeral-port and buffer-budget
exhaustion, and views built exactly as `fw` builds them (merged policy,
publication, refusals against budgets, resolution, a host client accepted
through a published port); `test/net-store.test.ts` runs both against the
port and must reproduce them byte for byte. `net-probe.wat`, a networked
guest, is recorded natively under `fw`'s own grant
(`net-rust-recorded.jsonl`, tagged lines) and replayed here — and recorded
here in the same format byte-identically — while this host's recording
(`net-js-recorded.jsonl`, the interchange form: its `rx` answers are
tagged lines) replays natively; both hosts seek either
recording past its `tcp/listen` (and past its connect) and must exit the
same way.

## The console

A guest that uses `iso/console` natively — the `kernel` example, a
zaqaru-shaped kernel holding its terminal raw — runs unchanged here. The
page is the terminal (an xterm.js, say):

```ts
import { BrowserConsole, CookedLine } from "./console.ts";

const terminal = new BrowserConsole({
  tty: { rows: 24, cols: 80 },            // omit for a pipe: no tty, no raw
  onMode: (mode) => xterm.options.convertEol = mode === "cooked",
});
const block = await WorkerHost.start({ createWorker, wasm, block: "kernel", console: terminal });
// Cooked mode has no host line discipline here: CookedLine is one (echo,
// erase, Enter sends the line, Ctrl-D is EOF); raw keystrokes pass through.
const line = new CookedLine(terminal, (echo) => xterm.write(echo));
xterm.onData((data) => line.input(data));
xterm.onResize(({ rows, cols }) => terminal.resize(rows, cols));
// Read the next chunk only once xterm has rendered this one: the block's
// output then waits for the terminal, as a host's waits for a slow tty.
for await (const { bytes } of terminal.output) {
  await new Promise<void>((done) => xterm.write(bytes, done));
}
```

- **Input**: `write(bytes | string)` resolves once the block's 64 KiB
  input queue took all of it (a full queue backs input up into the page,
  as the native pump stops reading stdin) and rejects if the block stops
  (or the console closes) first; `eof()` is a terminal's one-shot EOF
  (one read answers it, input continues after); `end()` ends input for
  good, as a pipe's end. They reach the block in the order they were
  asked for. `iso/stdio/stdin` lines and `iso/console/rx/{max}` bytes read
  the one queue.
- **No line discipline**: natively, a terminal in cooked mode echoes,
  edits and sends whole lines; a page has no terminal driver, so whatever
  it writes reaches the block as written, cooked or raw. `CookedLine`
  is that discipline, for a page that wants one: printable characters
  echoed and kept, Backspace (DEL or BS) and Ctrl-U erase, Enter (CR or
  LF) echoes `\r\n` and sends the line with `\n`, Ctrl-D sends a partial
  line as it stands or, on an empty line, is `eof()`, Ctrl-C discards the
  line (there are no signals); in raw mode keystrokes pass through as
  typed.
- **Output**: `output` is a ReadableStream of `{stream: "tx" | "err",
  bytes, replayed?}`, pulled only as it is read: `tx` is whole or
  `overloaded`, and `tx/room` is the queue's free space — 64 KiB minus
  what the page has not read yet; `tx/ready` (watchable) waits for the
  page to read. Standard error is delivered behind the stdout written
  before it, while at most 64 KiB of it waits; past that it comes out at
  once, ahead, and past another 64 KiB of that unread it is counted
  (`droppedErrBytes`) and dropped. `iso/stdio/stdout` lines go through the
  same queue (parking for room, never cancelled); `iso/stdio/stderr`, and
  `iso/log/{level}` lines (`[level] block: text`, `\r\n` while raw, as
  natively), take stderr's lane. With a console attached a log line
  therefore appears twice to a page that renders both: once on `onLog`
  (the structured value) and once on the console's stderr (the text).
- **A closed terminal**: cancelling `output` discards the block's output
  from then on — `tx` always has room, a stdout line never stays parked —
  as natively a failed terminal write is not the block's concern.
  `close()` ends the stream once what is queued is read (then discards
  likewise), abandons input not yet taken, and attaches the console to no
  further block.
- **The terminal**: `resize(rows, cols)` takes the next revision (the same
  size is no change); `onMode` is told every mode the block applies —
  every `tty/mode` write, never skipped — and `"cooked"` when a block that
  held it raw stops; `mode` and `size` read the state.
- **Crossing**: the block's worker parks in `Atomics.wait`, so input,
  output and stderr cross in `byte-ring.ts` rings beside a control block
  (one-shot EOF marks, size and revision under a sequence lock, mode);
  every page event bumps one epoch word, after the state it changes, that
  the guest's waits (`ready`, `tty/size/changed/{rev}`, `tx/ready`, a
  stdin line, a parked stdout line) park on, so none is lost; the guest
  bumps an output epoch the page waits on (one waiter at a time). A block
  with console watches armed says so, and the page then nudges its mailbox
  (one nudge in flight), so the watch fires as natively.
- **One block at a time**: a second `WorkerHost.start` with the same
  console is refused until the first stops. `shutdown()` is graceful, as
  natively: the block finishes what it is doing; `shutdown({immediate:
  true})` also ends a console wait it is parked in (`cancelled`, "console
  wait interrupted by shutdown") — never a parked stdout line.
- **Without a console** a block reads EOF, `{tty: false, mode:
  "cooked"}`; `cooked` is accepted, `raw` and `size/changed/{rev}` are
  `conflict`; `tx`/`err` go to `onStdio` (always room).
- **Transcripts**: `rx`, `ready`, `tty` and `tx/room` are inputs, `tx` and
  `err` effects; a whole-run replay never touches the console; a seek
  applies the prefix's last `tty/mode` to the live console at the handoff
  (one it cannot take — raw without a terminal — is logged as a warning,
  as natively) and re-arms its console watches. Bytes need a byte-capable
  codec, and a recording that keeps them needs `transcriptFormat:
  "value-json"`.
- **Replayed output** (a time-travel terminal): a run recorded with
  `recordEffects: true` keeps its `tx`/`err` (and `stdio/stdout`/`stderr`)
  payloads; replaying it with `console` given — a whole run, or a seek's
  prefix — delivers them on `output` as chunks flagged `replayed: true`,
  ahead of any live output (up to `REPLAY_BUFFER`, 16 MiB, unread; past
  that `droppedReplayedBytes` counts them). The console is not attached
  for a whole-run replay, only shown its output.

`console-probe.wat` (generated from featherweight-runtime's
`tests/console.rs`, which records `console-rust-recorded.jsonl` against a
scripted terminal) runs the whole surface and checks each answer; here it
replays, is recorded byte-identically, and its recording here
(`console-js-recorded.jsonl`) replays natively; both hosts seek either past
the raw-mode write and a `ready` arm. The parity fixture pins the console
of a block with none attached, refusals included.

## Two drive modes

**Batch** (any thread, no SAB): queue requests on the `IsoStore`, call
`run()`. The drained mailbox reads `null` — the shutdown signal — so
the guest serves everything queued, writes `iso/shutdown/complete`,
and exits.

**Resident** (worker + SharedArrayBuffer): the mailbox read parks in
`Atomics.wait` while the main thread stays live. The block keeps its
state between requests, exactly as under the native runtime; responses
and stdio stream out via `postMessage`. Browsers require
cross-origin-isolation for SharedArrayBuffer, hence `serve.ts`'s
COOP/COEP headers.

## Transcripts

Wrap any store to record; replay needs no store at all:

```ts
import { RecordingStore, ReplayingStore, fromJsonl } from "./transcript.ts";

const recording = new RecordingStore(new IsoStore());
(await instantiate(wasm, recording)).run();
const jsonl = recording.jsonl();          // the native format

const replay = new ReplayingStore(fromJsonl(jsonl));
(await instantiate(wasm, replay)).run();  // the world never consulted
```

Operations beneath a granted mount are classified by its descriptors as
natively (spec 12): each descriptor learned is pinned and written as a
class record just before the operation it served; `recordEffects: true`
keeps `effect` writes' payloads; `transcriptFormat: "value-json"` writes
`fw --record`'s tagged lines, and `fromJsonl` reads either form.

A recording outlives the page through a sink: `RecordingOptions.sink`
(for an instance, `ManagementOptions.transcriptSink(key)`) is given each
line once it is final, in order, as one tagged Value JSON document —
`fw --record`'s own line, so the lines joined with `\n` are the file
`fw --record` writes and `fw --replay` reads. Every line goes as it is
recorded but a repeat line still growing, which goes once it ends or
the recording does (an instance's finish, failure or release), so what a
sink holds is always the recording's prefix in whole lines (a seek or a
restore's `until` within it replays). A sink that throws stops the
recording, as spec 12 says of a failed append and as natively: the
operation that needed the line fails, and so does every later recorded
one, with the sink's error; the in-memory recording keeps only the lines
the sink took; and the instance fails with an error naming the sink (a
run that would have finished fails when its last lines cannot be given,
as natively a recording that cannot be finished fails its run). `ManagementOptions.
transcripts` may answer a promise, so a restore's `replay` loads one back
from storage (IndexedDB, a file).

Resident mode takes `record: true` / `replay: jsonl` on
`WorkerHost.start`, plus `session: log, block: name` to witness every
operation into a shared `SessionLog` — several workers sharing one log
get a cross-block timeline, `seq` assigned in main-thread arrival
order. Under replay nothing parks — the channel is never waited on. Divergence (a different question, the same write with
different data, or a transcript that runs out) fails loudly with the
entry index, and fails the run (spec 12): every later operation fails
with the same error, and `finished()`/`shutdown()` reject with
`DivergedRun` whatever the guest returned. A transcript that runs out
after `shutdown()` was asked answers `cancelled` instead. Replay of a
transcript recorded by the native runtime preserves nanosecond
integers exactly (JSON.parse source access → `RawJson`). A seek
(`replay` + `seek`) under `determinism` fast-forwards the live seeded
sources past what the replayed prefix drew — the native preamble
rules: uuid 2 entropy words, int 1, `bytes/{n}` ceil(n/8); `now`,
`now_unix_ns`, `monotonic` 1 clock tick, `after/{ms}` `ms` ticks — so
the continuation answers exactly what a straight run would have.

## Turn-driven Blocks

A module that exports `turn(budget: i64) -> i32` (spec 16, *Turns*) is
driven in turns, never through `run`; `prepareBlock` (`run-block.ts`)
reads its manifest (`turn.unit` required with the export, `turn.quantum`
the budget, 1 000 000 by default) and composes its boundary, in a batch
run or in a worker:

```ts
import { prepareBlock } from "./run-block.ts";

const block = await prepareBlock(wasm, { record: true, args: ["12000"] });
block.run();                              // drives turns until `2`
block.built.recording?.jsonl();           // turn lines, stamps, compat record
```

- **The driver** (`turns.ts` `driveTurns`) is the native loop: the turn
  line is recorded before each turn (budget and `woke`), the turned line
  after it (result and `turn_stamp`); `0` continues with `woke`
  `{"reason":"budget"}`, `1` waits on the wake set, `2` ends the run, `3`
  takes the stop hold. Outside an instance (below), a stop hold and a
  pausing seek's landing hold the Block until its shutdown (the `release`
  hook; a worker parks until `shutdown()`, a batch run shuts down at
  once), which runs nothing more: the Block ends at its gate, `Stopped`,
  code 0, with no further turn and never handed off — as natively a held
  instance shut down ends where it stands. `TurnDriver` is the same loop
  one turn at a time, for a caller that waits between turns.
- **A turn never waits**: `iso/server/requests` (Null once shutdown is
  requested), `iso/stdio/stdin` (always, without a console),
  `iso/time/after/{ms}` (seeded: the virtual clock advances and it
  answers), `iso/console/ready`, `tx/ready` and `tty/size/changed/{rev}`
  answer absent unless they would answer at once. A granted store's
  `blocking` path is tried once — the network's `NetClient.tryRead`, which
  its server answers without parking — or answers the descriptor's
  `expired` answer (absent, or `deadline_exceeded`).
- **`iso/turn`** is `{unit, wake?, woke}`, in `iso` and `iso/meta`; a
  run-driven Block is refused it `not_found`. `iso/turn/woke` is served
  from the turn state in every mode: recorded nowhere, replayed from
  nothing, witnessed by no one.
- **The wake set**: `write iso/turn/wake {watches?, deadline?}` is checked
  as `iso/watches` arms are (at most 64; a refused one leaves the last in
  place). An idle Block wakes on its mailbox (a request, a fired timer or
  watch), a shutdown request (`IsoStore.requestShutdown`, a worker's
  shutdown, or — in a batch run — nothing left to wait for), a watch (a
  console target judged before each park and nudged by the page, a
  routed one waited on by the network under an id of its own, a refused
  one at once), or its deadline on `iso/time/monotonic`. `woke` lists
  every wake found.
- **Seeded idle waits** (spec 16, *Turns Under Determinism*), as
  natively (`determinism.ts` `seededIdleUntil`): the deadline and the
  `time/after/{ms}` watches are time wakes on the virtual clock. An input
  already ready (a routed target is tried once, `NetClient.tryRead`)
  wakes the Block at once and moves nothing; otherwise it
  waits in wall time for at most the span to its earliest time wake —
  lasting it fires that wake, the clock reaching its instant (rounded up
  to a tick); an input sooner advances the clock by the wall time waited,
  in whole ticks, below the instant. The advance is recorded as
  `advance_ns` on the next operation line, and a seek adds it back. A
  turn's own `time/after/{ms}` read still advances the clock at once by
  its span.
- **Transcripts**: entries carry `stamp`; repeat lines hold stamps as
  `{first, step}`; a recording whose manifest declares `replay_key` opens
  with the `compat` record, and a replay whose key differs is refused
  before the Block starts (`ReplayKeyMismatch`, a `conflict`). A seek to a
  unit (`seekStamp: {stamp, pause?}` on `createBlockStore`, `prepareBlock`
  or `WorkerHost.start`) replays turn by turn, splits the turn that
  crosses the stamp, fast-forwards seeded sources at the landing, and
  hands off live. A line's `advance_ns`, and an older native recording's
  clock records (lines that are not operations), are added to a seek's
  fast-forward.
- **Several units** (spec 16, *The manifest*): `"turn": {"units": {name:
  counter global}, "primary": name}` is checked at load as natively (at
  most 8, names without `@`, `=`, `/` or controls, never `time`, a repeat
  refused from the manifest's text; each counter an exported mutable
  `i64`, the primary's `turn_stamp`; `turn_limit (i32, i64) -> ()`
  exported), the module's exports read from its binary. Such a Block's
  stamps are maps (`{"beats": n, "ticks": n}`) on entries and turned
  lines, its repeat lines hold a progression per unit, its turn lines
  record `limits` (armed with `turn_limit` in ascending unit index before
  `turn`, and armed again from the line under replay; a limit outside
  the declared units is a divergence), and its compat record holds
  `units` — a replay of another declaration is refused before start
  (`UnitsMismatch`, a `conflict`). The driver meters `stamp` (the
  primary) and `stamp:<unit>`. A seek lands in any unit: `seekStamp:
  {unit, at, pause?}` (a declared unit, or `time` under seeded sources,
  landing inside an idle stretch when its next line's advance covers the
  point); a recorded turn that reaches the point is split by a limit, its
  remainder (the recorded targets less what the short turn spent, by the
  counters) the continuation's first turn, and a split is checked `< N`.
  A unit the Block does not declare is `invalid_argument`; `time` under
  live time is `conflict`.
- **Shutdown**: a turn-driven Block reads `iso/shutdown/requested` true
  once its shutdown is asked for — the worker's shutdown word (set by
  `WorkerHost.shutdown()`, before the mailbox's Null is taken), or
  `IsoStore.requestShutdown()`. A run-driven Block still reads `false`
  here, as the parity fixtures pin; natively it reads the real flag.
- **The batch rule**: in a batch run an idle Block with nothing left to
  wait for (no deadline, timer or timed watch) is told its shutdown is
  requested, as a drained mailbox ends a run-driven Block — even with
  console or routed wake watches armed, which a batch run cannot see fire.
- **Edges against native**: a store mounted without `tryRead` gets its
  expired answer in a turn without being asked (natively every store's
  read is polled once; only the network mount declares blocking paths
  today, and it tries); a blocking path whose descriptor cannot be read
  is an ordinary read, which may wait (as natively). A `turn.quantum`
  past 2^53 is read as the nearest double (the manifest is plain JSON).
  The `turn` export's `(i64) -> i32` signature is not checked at load (a
  browser cannot reflect it); a wrong one traps or misbehaves when
  called.
- **Not here**: `Determinism::Simulation` (this host has no seeded
  scheduler). Observation is an instance's (below).

`turn-counter.wat` (spec 16's fixture guest, mirrored from the native
fixtures with its binary) is recorded seeded by featherweight-runtime's
`tests/turns_cross_host.rs` twice: with no console (`turns-recorded.jsonl`:
its console watch is ready at once, so no virtual time passes) and with a
console nobody types into (`turns-waited-recorded.jsonl`: each idle phase
waits out its deadline, recorded as `advance_ns`). Here each replays, is
recorded byte-identically, and this host's recordings
(`turns-js-recorded.jsonl`, `turns-waited-js-recorded.jsonl`) replay
natively. `turn-stopper.wat` (a guest that stops, and would finish once
its shutdown is requested) is published with them: shut down while
stopped it ends at its gate after its one turn, on both hosts.
`turn-counter-units.wat` (two units, `ticks` and a coarse `beats`) and
its `-limittrap` variant are mirrored from the native fixtures with
`turns-units-recorded.jsonl` (breakpoints, steps in `beats`, idle phases):
it replays here, and this host records the same run byte for byte
(`test/breakpoints.test.ts`); `checkpoint-units-recorded.json` (by the
native ignored `regenerate_units_checkpoint_fixture`) is a checkpoint
with breakpoints, a hit, a stamp map and an owed rest, which this host
restores and exports byte for byte. `test/units.test.ts` and
`test/breakpoints.test.ts` port spec tests 33–47 and 49.

## Instances, holds and checkpoints

Spec 16's *Holds*, *The Management Store* and *Checkpoints*, through
paths only, as natively:

```ts
import { ManagementStore } from "./manage.ts";

const mgmt = new ManagementStore({ determinism: { mode: "seeded", seed: 7 } });
const artifact = await mgmt.write("blobs", wasmBytes);       // blobs/sha256_…
const inst = await mgmt.write("instances", {
  assembly: "held", blocks: { c: { artifact, args: ["100000"] } }, public: "c",
});                                                            // instances/outstanding/0
await mgmt.write(`${inst}/paused`, true);
const taken = await mgmt.write(`${inst}/checkpoints`, {});    // checkpoints/0
const value = await mgmt.read(taken);                         // plain data, with its pages and blobs
const fork = await mgmt.write("instances", { from: { path: taken }, start: "held" });
```

- **The instance model**: one turn-driven Block per instance, driven on
  the thread that holds the store (a page's worker, or Node), yielding
  between turns. The management side acts only between turns, so a hold
  taken from outside is established at once, and no serve turn is ever
  owed (no other Block of the instance can be mid-call). A definition
  names exactly one Block, its artifact a blob already in `blobs` (a page
  has no files); its wires reach the store's `imports` only
  (`"c:/services/out -> $out"`), and `manageImport` names the store
  itself. A run-driven Block, `spawn: true` and grants are refused.
- **Holds** are counted: `paused`, the stop hold, each queued or running
  step and capture, and a held fork's unaccepted effects. While held the
  live `iso/time/monotonic` stands still, the wake set is disarmed (a
  Seeded wait ends without moving the clock), and timers and timed
  watches keep their remaining spans. A step is one ordinary turn
  (`woke` `step`); on an idle Block it begins with the wakes due, and
  under seeded sources the clock first moves to the Block's earliest time
  wake (or a `time` breakpoint before it, where it stops with no turn),
  as natively (spec 16, *Stepping an idle Block*). On a Block not started
  yet (`created`, a spawn `start: "held"`) a step runs its first turn,
  `woke` `start`, under the step's budget. `{"resume": true}`
  releases the stop hold. A failed Block's `turn` reads `status:
  "failed"` with `error: {kind, message}`, and so does the instance's
  handle; a manifest's `caches` are checked at load and listed in
  `turn`. That check reads the manifest's numbers from its text through
  ES2025 `JSON.parse` source access (Node 22+, current browsers), so a
  page number written `7.0` is refused as natively; an engine without it
  accepts such a number as `7`. From the
  Block's own turn (its `guestView`, `instances/self`), `paused true`, a
  checkpoint and a step answer at once (`"pending"`, `{"pending": true}`,
  `"step": "pending"`) and take effect when the turn returns; those
  writes are sink writes, never `effects`.
- **Checkpoints** are the native values, byte for byte: the resolved
  definition (the native rendering) and the artifact as blobs, pages
  named by SubtleCrypto's SHA-256, `globals` type-tagged, `iso` (pending
  timers by remaining span, watches, unread events, next ids, terminal
  mode, interface, clock, seeded sources), `wake`/`wake_after`,
  `cursor` (with `record`), `effects` (mounts written through, but sinks:
  write-only `observation` paths, judged by the mount's `meta`, and class
  records now carry `readable: false` for them, as natively). Capture is
  incremental with `written_pages` plus the pages this host wrote replies
  into; `verify` hashes every page and checks the hint; a capture that
  fails keeps its dirty pages. A restore is always a fresh instance:
  memory grown and zeroed, pages copied, globals set, the live clock
  continued from the captured instant (seeded sources imported), unread
  events posted first, timers and watches re-armed when it goes live;
  `start: "held"`, `accept` and `replay` (from the checkpoint's cursor,
  through `transcripts`) as natively.
- **Time while held**: timers and timed watches are armed and judged on
  the Block's own clock, which stands still while the instance is held: a
  step sees the clock as it stopped (nothing falls due during a pause), a
  timer armed in a held step is due its whole span after the release, and
  a checkpoint's `remaining_ms` is measured on that clock. Unread events
  are captured in exactly the order the mailbox delivers them (by
  deadline; a watch before a timer on a tie, then the lower id; a routed
  firing already taken from the mailbox after what fell due before it was
  sent) and posted again in that order.
- **The network** (spec 15) is an instanced import, as fw's `$net`:
  `ManagementOptions.network` (`instanceNetwork(browserNetwork, grant?)`
  in `net-grant.ts`, or any `{view(key), drop?(key)}`) gives each Block
  that wires its import (`net` by default: `"imports": {"net": …}`,
  `"c:/services/network -> $net"`) a `ResumeView` of its own, a
  resumable mount: its writes are no `effects`, its wake-set and
  `iso/watches` watches wait on the view and post their firings to the
  Block's mailbox, and a checkpoint holds its handles as `providers`
  in fw's `$net` envelope, `{profile: "structfs.network", state}`
  (`state` is `ResumeView.export`, the native `Resume::export` shape: each
  listener, connection and socket by guest id with the request that opened
  it — a lost one's too — and its node, and the next ids), so fw's
  checkpoints restore here and the reverse. A restore imports that state before the
  Block's first operation and reconciles it when the fork goes live
  (connections `reset`, listeners and sockets re-bound at the ports the
  Block saw, or `lost`; new ids past the held ones) — a running restore
  at once (a stop hold does not keep it from going live, as natively), a
  held one once its last hold is released, so a held fork listens on
  nothing. A `providers` entry no mount of the restored namespace takes
  is refused (`conflict`, naming it), and one not in the envelope
  (`invalid_argument`). The page reaches a Block's published port
  (`grant(key)`'s `publish`) with `browserNetwork.connect(port)` and
  `whenListening(port)`, a restored Block's once it is live. As natively,
  **published host ports are the first instance's** (spec 16,
  *Restoring*): a later instance — a fork restored beside it, or another
  spawn, its key carrying `#n` — is granted what `grant` gives its key
  without the count, less every publication and pass-through, so its
  listeners, re-bound at restore or opened later, listen on its own
  endpoint (`published: false`) and never contend for host ports nor read
  `lost` for them. A host port is claimed while a first instance's
  listener is bound on it (another first instance's listen there answers
  `conflict`). A fork the page must reach is restored in a
  `ManagementStore` of its own, where it is the first instance. A later
  instance's links to Blocks of its own assembly (the peer's endpoint
  name in any case) reach the peer key's instance **with the same count**
  (`held/web#2`'s `db` is `held/db#2`): an instance here holds one Block,
  so a page that forks a group restores its Blocks together, their counts
  lining up; with no such instance the link reaches nothing.
  `grant(key, {count})` is told the key without its count and the count,
  so a page can name another peer instead (a peer spelled with a count of
  its own, `endpointName("held/db#3")`, is kept). Each Block's endpoint is named for its transcript key, one to one
  (`endpointName`: letters and digits as they are, any other byte as `_`
  and two hex digits, so `held/c#2` is `held_2fc_232`), and dropped from
  the switch when it stops. Guest ids are minted up to
  `Number.MAX_SAFE_INTEGER` and then refused (`resource_limit`, before
  anything opens); an imported `next` past that is `invalid_argument`
  here, where natively it may reach `i64::MAX`.
- **Endpoint names**: an instance's Block is on the switch under its
  transcript key, spelled one to one (`net-grant.ts` `endpointName`):
  lowercase ASCII letters and digits stay as they are, and every other
  byte of the key's UTF-8 — `/`, `#`, `-`, `_`, uppercase, anything
  non-ASCII — becomes `_` and two lowercase hex digits. So:

  | Transcript key | Endpoint name |
  |---|---|
  | `held/c` | `held_2fc` |
  | `held/c#2` | `held_2fc_232` |
  | `held/c-2` | `held_2fc_2d2` |
  | `Web/api` | `_57eb_2fapi` |

  It is the name a peer dials to reach the Block, and the host part of
  `PageConnection.local` (`held_2fc_232:80`). No two keys share a name,
  even compared case-blind, and a key (always `<assembly>/<block>`) never
  spells an address or `localhost`.
- **Steps and breakpoints in any unit** (spec 16, *Controlling turns*,
  *Breakpoints*): `step {"budget": n, "unit"?: u}` runs `turn_limit(u, n)`
  with `turn(i64::MAX)` for another declared unit (`time` and undeclared
  units `invalid_argument`); `turn` reads `units`, a stamp map, `time`
  (seeded), `hit` and `missed`. `blocks/<b>/breakpoints` takes `{"at": n,
  "unit"?: u}` (answered at once, from the Block's own turn too; listed
  id → Reference, each `{unit, at}`, deleted with Null, at most 64), as
  natively: a write takes effect at the Block's next boundary (its own,
  from inside its turn, when that turn returns), one passed there is
  missed; every live ordinary turn and step is trimmed toward the nearest
  in each unit and stops exactly at it, taking the stop hold (idle on an
  idle return; one hold where the Block returns `3`; none on `2`); the
  rest of a trimmed ordinary turn runs at the release (a step owes none,
  an idle return ends it); a `time` one is hit at the boundary a turn's
  clock reads pass it, or inside an idle stretch, a time wake of the
  runtime's own that only bounds the wait. A Block replaying (a restore
  with `replay`) takes none until it hands off at its `until`, where
  those the replay passed are missed. Checkpoints hold `units`, the stamp
  map, `breakpoints` (`{set, next, hit?}`) and the owed rest as
  `remainder`, and a fork takes them back under the same ids.
- **A restore's `until`** (spec 16, *Restoring*): `replay: {key:
  {"transcript": name, "until": {"operations": n} | {"stamp": n} |
  {"unit": u, "at": n}}}`, checked at the restore write as natively (a
  checkpoint without a cursor cannot replay at all; a prefix writing to a
  peer lets the write succeed and fails the Block when its transcript is
  first read). A held fork, or one at its `until`, is captured with the
  timers, watches and unread events it waits to arm, and its restored ids
  are taken at once. Breakpoints written while a held fork replays take
  effect at its release. The fork replays from
  its checkpoint's cursor — while held too: replayed turns pass no gate —
  and lands at the horizon, or at the first stopping point at the point,
  splitting the recorded turn that crosses it (`time` inside an idle
  stretch included); it stops counting as replaying before its landed
  stamp is readable, so a capture there is taken at once. There seeded
  sources are fast-forwarded past what it replayed (the checkpoint's
  pending advance counted once), the prefix's wake set, timers, watches
  and ids are its own, its network reconciles what the prefix opened, and
  a checkpoint holds `cursor` for a chained `until` (none inside a split
  turn or after a live turn). Held, it goes live at its release; running,
  at once. Replayed management writes by handle are its own only on the
  checkpoint's `instance`. `until-units-recorded.json` (by the native
  ignored `regenerate_until_fixture`) pins the landing of an `until` in a
  second unit on both hosts (`test/until.test.ts`).
- **Failures**: a step whose turn traps fails the Block, as any turn that
  traps does: the instance reads `failed`, and holds and checkpoints are
  refused (`conflict`).
- **Checkpointability** is decided as natively, from the code: every
  operator is decoded (`wasm-module.ts`; the core set and the bulk-memory,
  reference-type, SIMD, threads, tail-call, typed-reference and exception
  proposals), so a table change, `data.drop`, `elem.drop` and a start
  function reaching an import or calling indirectly are refused with the
  native reasons. An opcode it does not know (the GC proposal's) makes the
  module not checkpointable. `checkpointable-cases.json` holds both hosts
  to the same reason per case.
- **The quota**: pages, blobs and checkpoint values live in the page's
  heap, so the default quota is 1 GiB (`BROWSER_QUOTA`); `quota` sets it.
  A guest's manifest never raises it: only with `quotaFromMemory:
  {ceiling}` does it grow to 4 × the largest `memory.max` an instance
  declares, and never past the embedder's ceiling.
- **Memory**: what an instance, its checkpoints and forks hold is each
  live linear memory, one stored copy of every distinct nonzero page
  (shared by every checkpoint that names it), and the artifact (its blob,
  and the engine's compiled module). A capture copies only a page it
  stores new, and stores exactly the bytes it hashed (copied, then
  hashed), so a checkpoint of an unchanged memory copies nothing; a
  restore writes only the image's pages and zeroes only what is not zero
  below the memory as instantiated, never touching the pages it grows. `test/memory-bench.ts` measures it (`node
  --expose-gc test/memory-bench.ts`): for a 688 MiB memory with 7534
  nonzero pages and a 64 MiB data segment, an instance, a checkpoint, a
  held fork and a second checkpoint went from 2985 to 2181 MiB of RSS
  (Node 26, macOS). On macOS reading an untouched page commits it, so
  the first capture of a Block, which reads every page to find the zero
  ones, adds its zero pages to the RSS there.
- **Shutdown**: releasing a handle or `close()` shuts the instance down.
  A held one (paused, stopped, a held fork, an action queued) ends where
  it stands: every queued step and capture is refused (`conflict`), no
  turn runs, and it never goes live (no timers re-armed, no terminal mode
  set). It reads `stopped`, code 0, as a shut-down instance does
  natively.
- **Keeping the host alive**: a live instance keeps Node running, as a
  native `fw run` keeps its process — held, stopped, idle until a far
  deadline or waiting on input alike (one interval that never fires,
  cleared when its run ends). Its finish or failure, releasing its handle
  (Null at `<inst>`) or `mgmt.close()` ends it; **a script that leaves an
  instance live does not exit**, so call `close()` when done. In a page
  this changes nothing.
- **Output**: `ManagementOptions.output(block, stream, bytes)` receives
  every instance's `iso/stdio/stdout`/`stderr` writes and console
  `tx`/`err` bytes, each write as it comes (a Block given a `console`
  writes them there instead), and `log(block, level, value)` its log
  lines. Without them the output is discarded, whatever the definition's
  `stdio`.
- **Throughput**: an instance yields between turns through
  `scheduler.postTask`, `setImmediate` or a `MessageChannel`, never
  `setTimeout` (which browsers clamp to 4 ms). Each artifact is compiled
  once per store (`compilations` counts) and its shape read once, however
  many instances spawn or restore it. An idle instance sleeps until its
  next deadline or a wakeup — a Request, a hold, a step, a shutdown, its
  console's nudge, a network watch firing — and is never polled: the
  `console` option's provider is handed a `wake` to give the page's
  console as its nudge (`new GuestConsole(browserConsole.attach(wake),
  post)`) — a provider that does not is never woken by console input —
  and a network watch posts its firing to the Block's mailbox and wakes
  it. A wakeup that comes while the instance is busy is kept for its next
  wait.
- **Edges against native**: a float global reading NaN refuses the
  capture (`conflict`; JavaScript reads every NaN as the canonical one),
  and so does a mutable v128 global; the network is the only resumable
  mount (a `providers` entry for any other is refused, `conflict`); the
  guest view refuses what would
  wait (`store`, `wait`, spawning, restoring, writing items: hashing is
  asynchronous here); `pages` and `blobs` list whole (no paged child
  names); a released instance is shut down at its next boundary. Four
  checkpointability cases (`try_table`, atomics, a second memory, no
  exported memory) are not loaded by the native engine, so natively
  their reasons are checked by decoding them with wasmparser rather than
  by a spawn.

`checkpoint-recorded.json` (written by featherweight-runtime's
`tests/checkpoints_cross_host.rs`) is a seeded counter checkpointed idle
natively and exported as Value JSON with its pages, blobs and the answers
a fork gives; it restores here (`test/checkpoints.test.ts`), and this
host's export of the same run (`checkpoint-js.json`, by
`test/record-fixture.ts`) is byte-identical to it and restores natively.
`checkpoint-net-recorded.json` and `checkpoint-net-js.json` are the same
pair for a checkpoint with network state: `turn-net` holding a listener
and a connection on its own `MemoryNetwork`, byte-identical on both hosts
(`providers` included), each restored running on the other host and
reconciled as the original's fork was.
The guests the checkpoint and hold tests run (the counter's hint
variants, a data-segment zeroer, effects writers, a timer armer, a
trapping Block, one managing its own instance, a NaN global, a declared
memory, a network holder, and guests idle on their console or their
network alone) and the checkpointability cases with their native reasons
(`checkpointable-cases.json`, also checked natively) are published as
binaries by the same Rust test's ignored `regenerate_checkpoint_fixtures`.

## Observation

Spec 16's *Observation*, for instances, as natively:

```ts
const block = `${inst}/blocks/${encodeComponent("held/c")}`;
await mgmt.write(`${inst}/paused`, true);
await mgmt.read(`${block}/observe/count`);    // in place, rolled back; `endpoints.observe` names it
await mgmt.write(`${inst}/paused`, false);
await mgmt.read(`${block}/observe/count`);    // a live view, at the next boundary
```

- **The path**: a read of `<inst>/blocks/<b>/observe/<path>` is an
  observation Request (`observe.ts`, the native `block/observe.rs`). The
  Block takes it only in an **observation turn** — `turn(0)`, `woke`
  `observe`, unrecorded — at `iso/server/observe` or `observe/pending`,
  and answers at `iso/server/observe/responses/{token}` (all three in
  `iso/meta`; outside an observation turn the reads answer absent and a
  response is dropped). A Request taken and not answered fails
  `deadline_exceeded`; one not taken is offered again while turns make
  progress. Writes there are `permission_denied`; `blocks/<b>` names the
  path in `endpoints`, never as a Reference, and `meta` describes it,
  class `observation`. A Block's own read of any `observe/…` (through
  `manageImport`) is refused `permission_denied` at once; a Block not
  started, ended, finished or not checkpointable is refused `conflict`.
- **When**: at every boundary of a running Block one batch — the
  Requests pending as the boundary began (one posted meanwhile waits for
  the next turn), so tight viewers leave it its turns; where it waits
  anyway (idle with no wake due, held, stopped) as they come. An idle
  wait it breaks is resumed, not restarted, so a viewer never delays a
  wake. On a held instance an observation is an action of its own, in
  arrival order among steps and captures.
- **Confined** (block-store.ts `observationStore`): `iso/turn/*`, the
  Requests, and host paths whose `meta` declares class `observation`
  (read live, never pinned, tried once where they park); everything else
  `permission_denied`. Every import's ret record and `block_alloc` result
  must lie in the manifest's `observation_arena` (`{first, pages}`,
  checked at load), or the import is refused `permission_denied`, its
  answer undelivered. `memory.grow` returns -1: a browser cannot cap a
  module's own memory, so a checkpointable module that grows its memory
  runs rewritten (wasm-module.ts `pinnable`): each `memory.grow` calls an
  appended function that answers -1 while the appended exported global
  `PIN_GLOBAL` (a name beginning with NUL) is set. A module that grows a
  64-bit memory, already exports that name, or whose rewrite the engine
  refuses runs as given, not checkpointable, with the reason (its spawn
  never fails for it). Its artifact blob, and the globals a checkpoint
  holds and a restore sets, are the module's own: a checkpoint naming any
  other global is refused, as natively. None of an observation turn's
  operations reaches the transcript, the replayer or the session log
  (`ManagementOptions.session`); `observationLog` witnesses them apart,
  `iso/turn/woke` included.
- **Put back**: every mutable global and the arena after each turn. On a
  held instance the turn is rolled back from a **rollback base** (an
  unminted incremental capture into the page store: a full one for an
  instance never captured, a fork's checkpoint plus what changed since;
  reused at the same boundary, dropped — its base-owned pages deleted —
  when the Block runs again or is captured): the pages `written_pages`
  reports after the turn, the arena and the host's writes, or every page
  compared without a hint or after a trap. Verification (`verify`)
  compares every page and fails the observation `conflict` when the hint
  under-reported. On a running instance it is a live view: a trap fails
  the Block, and so does, verified, a write outside the arena.
- **Edges against native**: only instances observe (a worker's Block has
  no management store); a live view's verification compares a copy of
  memory, natively hashes. `read iso/server` lists `observe` beside
  `requests`, `responses` and `cancelled` on both hosts (spec 16 open
  question 17, resolved).

`test/observation.test.ts` ports spec tests 11, 12, 27 and 28, the observe
halves of 24 and 25, and the native review's cases (forks observing the
past, the arena put back held and live, the stamp left alone, bases
leaving no pages, tight viewers, a capture dropping the base). The
counter's observation variants (`turn-counter-badhint`, `-leaky`,
`-heapalloc`, `-arena-writer`, `-reporting`, `-stamper`) and
`turn-selfobserve` are published by `tests/checkpoints_cross_host.rs`.

## Run it

```bash
npm install          # dev-only: typescript
npm run check        # tsc --noEmit, strict
npm test             # node --test on the .ts sources (the dev suite's own floor: Node 22.18+ or 23.6+, for type stripping)
npm run build        # emit dist/ (the package, and the browser demo's modules)
npm pack --dry-run   # what `npm publish` would upload (prepack builds dist/)
node serve.ts        # then open http://localhost:8787

# Or everything, after building the kv guest:
../../../scripts/browser_host_test.sh
```

To regenerate the cross-host fixtures after changing the probe or the
wire format, run on the native side, in order,
`cargo test -p featherweight-runtime --test transcript -- --ignored --exact regenerate_rust_fixture`
and `... --exact regenerate_seeded_fixture` (and `... --exact
regenerate_poll_fixture` for the polling probe, and `... --exact
regenerate_repeat_cap_fixture` for `repeat-cap.jsonl`, the cycling
block's recording past the repeat limit), then `node test/record-fixture.ts`
here (it writes `js-recorded.jsonl`, `iso-parity.jsonl`,
`net-js-recorded.jsonl`, `console-js-recorded.jsonl`,
`turns-js-recorded.jsonl` and `turns-waited-js-recorded.jsonl`). The network's schema module, parity script and
native probe recording are regenerated by
`cargo test -p featherweight --test browser_network -- --ignored regenerate`,
and the console probe and its native recording by
`cargo test -p featherweight-runtime --test console -- --ignored regenerate_console_probe`,
and the turn counter's binary and native recording by
`cargo test -p featherweight-runtime --test turns_cross_host -- --ignored regenerate_turns_fixture`,
and the checkpoint guests and native export by
`cargo test -p featherweight-runtime --test checkpoints_cross_host -- --ignored regenerate_checkpoint_fixtures`,
and the units checkpoint by `... --ignored regenerate_units_checkpoint_fixture`
and the `until` landing by `... --ignored regenerate_until_fixture`
(run them before `record-fixture.ts`). Each writes
both fixture directories, which must stay byte-identical
(the native `the_cross_host_fixtures_are_mirrored` test checks). The error
table is regenerated with
`cargo test -p featherweight-runtime --lib -- --ignored regenerate_error_kinds`;
`test/errors.test.ts` then holds `errors.ts` to it.

## Hosting support boundary

The native core-Wasm recoverable-host API (`CoreWasmBlock::start_sync`/
`start_async`, introduced in 0.4) is not implemented by this host.
It does not advertise host-state recovery or arbitrary ExecutionPolicy support.
Its existing documented execution/teardown contract remains separate. Matching
core import signatures is not a claim that native scheduling and limit policies
are available here. Pin SDK/runtime pairs to the documented specification snapshot.
