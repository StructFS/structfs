# The browser host

A strict-TypeScript host for the core-wasm binding
(`isotope/spec/11-core-wasm-binding.md`): the same guest binaries the
native runtime executes with wasmtime run here, in a browser or in
Node, with no runtime dependencies. Two imports, `block_alloc`
delivery, the typed error taxonomy as status codes — the binding's
host side, demonstrated portable.

Transcripts (`isotope/spec/12-determinism.md`) are supported in the
same wire format the native runtime writes: a run recorded by `fw
run --record` replays here, and a run recorded here replays there.
The committed fixtures under `test/fixtures/` pin that contract in
both directions, digests included. Transcripts and session logs are
written as canonical JSON — object keys sorted recursively in UTF-8
byte order (the native `BTreeMap` order), no whitespace, exact
integers spliced verbatim — so the same answers are the same bytes on
either host: the seeded probe's recording here is byte-identical to
`seeded-recorded.jsonl`, which the native runtime recorded.

## Pieces

| File | What |
|------|------|
| `structfs-host.ts` | The binding host: `instantiate(wasmBytes, store)` → `{manifest, run}`; validates guest paths (status -7) before any store sees them, as the native binding does; `canonicalText` (the canonical JSON rendering); malformed write payloads become `codec` failures delivered as the native diagnostic envelope |
| `errors.ts` | The typed error taxonomy (status, wire type, transcript label per kind), pinned to the native runtime's table by `test/fixtures/error-kinds.json` |
| `hash.ts` | FNV-1a 64 and splitmix64 — the digest and entropy primitives both hosts share |
| `iso-store.ts` | A minimal `/iso` surface answering as the native one does: mailbox, responses, `self`/`self/id`/`self/args`, env, stdio, logs, time, randomness, shutdown. Unknown paths within `iso/` are absent; unwritable `iso/` paths are refused; paths outside `iso/` are denied as unwired |
| `determinism.ts` | Seeded time and entropy (spec 12), bit-identical to the native runtime — the committed seeded fixture holds both hosts to one derivation |
| `transcript.ts` | Spec 12 transcripts: `RecordingStore`/`ReplayingStore` wrapping any store, canonical JSONL to/from the native runtime's format (plain spec 12 lines, or `fw --record`'s tagged lines); class records, effect payloads on request; `preambleProfile` sizes a seek's fast-forward |
| `block-store.ts` | `createBlockStore`: composes a block's boundary — its namespace (`IsoStore`, granted mounts), meta lens, transcript wrapper, session tap — and fast-forwards seeded sources past a seek's replayed prefix |
| `namespace.ts` | A block's namespace: `/iso` and its granted mounts; anything else unwired |
| `meta-lens.ts` | Descriptors read from a mount's `meta` and pinned (the native meta lens): watchability and determinism classes, class records |
| `value-json.ts` | StructFS Value JSON v1, the tagged profile (`C1`, byte-identical to the native encoder): a guest serialization, the network channel's, `fw --record`'s line format |
| `net-store.ts` | The network profile (spec 15): a port of structfs-net's engine, handle cells, `MemoryNetwork`, `Switch` |
| `net-schema.ts` | Generated from structfs-net: templates, descriptors, docs, default limits |
| `net-grant.ts` | `BrowserNetwork` (one switch for the page's blocks, each block's granted view, the page edge) and `NetServer` (serves a worker) |
| `net-client.ts` | The worker's network store: operations posted to the main thread, answers read from a ring |
| `byte-ring.ts` | A bounded SPSC byte ring over SharedArrayBuffer: a parked consumer, a never-blocking producer |
| `session.ts` | The session log (spec 12): an arrival-order forensic timeline across every block the page runs; `tap()` wraps any store transparently |
| `channel.ts` | One-slot SharedArrayBuffer channel — a parked mailbox read via `Atomics.wait` |
| `worker.ts` / `worker-host.ts` | Resident-server mode: the guest's synchronous `run()` lives in a worker, parked between requests; `record`/`replay`/`seek` options wrap its store. Requests to a guest that exited or failed reject with `overloaded` ("store temporarily unavailable"), never hang |
| `profiles.ts` | The headless interactive v1 session model (input envelopes, validation), browser-compatible |
| `web-globals.d.ts` | The few web globals the host touches, declared minimally |
| `index.html` + `serve.ts` | The demo: wasm-kv resident in a worker, driven by buttons |
| `test/` | Node tests (`node --test`, TypeScript run natively), the cross-host fixtures, `record-fixture.ts` (regenerates `js-recorded.jsonl` and `iso-parity.jsonl`) and `parity.ts` (the parity op list) |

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
  as the native runtime (`proc` aside, which this host never grants), and
  every one reads as a map (or, for `capabilities`, an array) — values
  where reading has no effect, the native child descriptions otherwise.
  Three answers are per-host data and differ from native by design:
  `capabilities` is `[]` (this host wires no mounts); `execution/budget` is
  `{"scope":"instance"}` (no call/event/reply budgets, no fuel metering);
  and `meta` describes only the paths this host serves — the native lens
  minus `server/requests/pending`, `server/cancelled/{token}`,
  `self/last_error`, `timers`, `timers/{id}` and `proc`, which this host
  does not have (`timers` reads as an empty listing; arming one is refused
  as not writable). `capabilities` lists the granted mounts
  (`["services/network"]` with the network, `[]` without).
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
  on the main thread and fires into the mailbox channel; a cancel that
  comes first wins; a wait that fails delivers the spec 07 error map
  (`{type, message, retryable}`) as natively. The mailbox delivers a
  timed watch whose deadline has passed before any request, and otherwise
  parks no longer than the next deadline. No event budget is kept, so an
  arm is never `unavailable`.
- The network (spec 15): see *The network* below.
- A malformed write payload is a codec error whose message names the
  failure class exactly as the native codec does — `Syntax`,
  `DuplicateKey` (a repeated object key, which `JSON.parse` would accept),
  `InvalidUnicode` (a lone surrogate), `OutOfRange` — never the JS
  parser's own position text.
- `iso/random/bytes/{n}` answers a `Uint8Array` (a byte string: plain-JSON
  guests get a codec `unsupported_value`, as natively); `n` past 1 MiB is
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
payloads, and float renderings. Each host
runs the op list through its own boundary decoder and surface and must
reproduce the transcript byte for byte.

## The network

A guest that uses `services/network` natively runs unchanged here. The
page owns one `BrowserNetwork`; each resident block is granted a view of
it:

```ts
import { BrowserNetwork } from "./net-grant.ts";

const network = new BrowserNetwork();
const web = await WorkerHost.start({
  createWorker, wasm, block: "web",
  network: { network, grant: { publish: [{ guest: 80, host: "127.0.0.1:8080" }] } },
});
// The page is the host: connect to the published address; the block
// accepts on its listener for port 80.
const conn = network.connect(8080);   // {readable, writable, local, remote, close}
```

- **The store** (`net-store.ts`) is a port of structfs-net's engine,
  handle cells and in-process fabric: the same paths, values, error kinds
  and messages, descriptors (`net-schema.ts`, generated from the crate),
  budgets and default `Limits`. Every block of the page shares one
  `Switch`: a block reaches another by name (`db:5432`) and by its links,
  and itself over loopback.
- **The grant** (`NetworkGrant`, the `structfs_net::PolicyConfig` JSON
  shape: `publish`, `expose`, `links`, `reserved`) behaves as `fw`'s
  `Union(switch endpoint, Policy(Edge))` with no outbound rules: what the
  switch names stays on it; any other destination is the policy's, which
  admits none — `forbidden` "policy refuses a connection to …", and
  "policy refuses resolving '…'" for a lookup. `policy` reads as the
  native union merges it; a listener on a published port reads
  `published: true`. `allow` must be empty: there is no outbound edge (no
  sockets, no fetch fallback).
- **The page edge** (`BrowserNetwork.connect`) is the publication
  direction: the page connects to a published host address, the block
  accepts (`remote` the page client's `127.0.0.1:{port}`, `local`
  `{block}:{port}`), and the page reads and writes WHATWG streams —
  standard, transferable (to a service worker, as zaqaru's virtual iframe
  needs), with backpressure: a `write` resolves only once the block's
  receive buffer took the bytes. Closing `writable` half-closes; the
  block's close is `readable`'s end.
- **The channel.** The guest's worker is parked in `Atomics.wait` and so
  can process no `postMessage`; the network lives on the main thread with
  the page. Each operation is posted to the main thread (`net-client.ts`)
  and answered, as tagged Value JSON framed in a `byte-ring.ts` ring, by
  `NetServer`; the worker parks on the ring, so a `ready` read parks
  exactly as long as natively and nothing else parks. Watch firings go
  into the mailbox channel. A stopped block's view is released.
- **Bytes need a byte-capable codec**: `rx` answers Bytes, which plain
  JSON cannot carry (a codec `unsupported_value`, as natively); a
  networked guest declares `application/vnd.structfs.value+json;version=1`
  (`value-json.ts`), as `net-probe.wat` does.
- Not here: a host edge or outbound connections to the page, UDP to the
  page, Namecode-spelled names (`_N_…` components address nothing), and
  `Resume` (a seek past a network write is refused, as before).

`test/fixtures/net-parity.jsonl` is a 290-operation script run against
the crate's `Switch` and `MemoryNetwork`; `test/net-store.test.ts` runs it
against the port and must reproduce it byte for byte.
`net-probe.wat`, a networked guest, is recorded natively under `fw`'s own
grant (`net-rust-recorded.jsonl`, tagged lines) and replayed here — and
recorded here in the same format byte-identically — while this host's
recording (`net-js-recorded.jsonl`) replays natively.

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

Resident mode takes `record: true` / `replay: jsonl` on
`WorkerHost.start`, plus `session: log, block: name` to witness every
operation into a shared `SessionLog` — several workers sharing one log
get a cross-block timeline, `seq` assigned in main-thread arrival
order. Under replay nothing parks — the channel is never waited on. Divergence (a different question, or the same write with
different data) fails loudly with the entry index; replay of a
transcript recorded by the native runtime preserves nanosecond
integers exactly (JSON.parse source access → `RawJson`). A seek
(`replay` + `seek`) under `determinism` fast-forwards the live seeded
sources past what the replayed prefix drew — the native preamble
rules: uuid 2 entropy words, int 1, `bytes/{n}` ceil(n/8); `now`,
`now_unix_ns`, `monotonic` 1 clock tick, `after/{ms}` `ms` ticks — so
the continuation answers exactly what a straight run would have.

## Run it

```bash
npm install          # dev-only: typescript
npm run check        # tsc --noEmit, strict
npm test             # node --test (Node ≥ 23.6 runs the .ts directly)
npm run build        # emit dist/ for the browser demo
node serve.ts        # then open http://localhost:8787

# Or everything, after building the kv guest:
../../../scripts/browser_host_test.sh
```

To regenerate the cross-host fixtures after changing the probe or the
wire format, run on the native side, in order,
`cargo test -p featherweight-runtime --test transcript -- --ignored --exact regenerate_rust_fixture`
and `... --exact regenerate_seeded_fixture`, then `node test/record-fixture.ts`
here (it writes `js-recorded.jsonl`, `iso-parity.jsonl` and
`net-js-recorded.jsonl`). The network's schema module, parity script and
native probe recording are regenerated by
`cargo test -p featherweight --test browser_network -- --ignored regenerate`
(run it before `record-fixture.ts`). Each writes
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
