# Changelog

## Unreleased (0.6.0)

In this checkout every workspace crate is versioned 0.6.0; none is published
yet. `namecode` has no changes since 0.2.0 and stays at that version. The
[migration guide](docs/migration-0.6.md) covers each breaking change below.
Entries are grouped by crate in the 0.5.0 section's order, and **Breaking**
marks changes that need caller edits or change observable behaviour.

### Added

- featherweight-runtime, featherweight-browser-host,
  featherweight-conformance: declared caches (spec 16, *Declared
  caches*). A manifest's `caches`, a list of `{first, pages}` page ranges,
  names memory whose contents may differ between a split and a straight
  run without changing what the Block does (an engine's decoded-block
  cache, traces, dead stack frames: zaqaru's ported guest differed in 18
  to 48 such pages and nowhere else). Both hosts check it at load
  (`invalid_argument`: malformed, overlapping, past the Block's memory, or
  covering all of it) and list it in the Block's `turn`; the split check
  leaves those pages out of the memory it compares, and nothing else, and
  reports them (`Report::cache_pages`), so a cache that changes behaviour
  is still caught where that shows, and undeclared memory stays strict.
- featherweight-runtime: `Runtime::handle()` and `RuntimeConfig::handle()`,
  the Tokio executor a runtime's Blocks run on (a standalone runtime's
  own). A synchronous embedder on `RuntimeConfig::standalone()` hands it
  to host stores that need an executor, such as
  `NetworkGrant::import`, instead of owning a Tokio runtime beside the
  runtime's.
- json_store: `JsonlFileBacking::reading(path)`, a read-only view of a
  JSONL log another writer may be appending to: a load takes the
  complete lines written so far (a last line not yet ended by its
  newline is left out, not refused) and an append is
  `PermissionDenied`. `fw` reads a recording still being written through
  it.
- featherweight-runtime: `instanced_host_store_in` and `ImportInstance`:
  an instanced import told each block's assembly instance (`instance`,
  the same for every block of a tree, unique in the process) beside its
  name and key, so a provider can scope by instance rather than by a
  key's per-block `#n` count. `instanced_host_store` keeps its
  two-argument closure (`ImportInstancer`'s change is under *Changed*).
- featherweight-conformance (new crate), fw: the split-invariance check
  for Block authors (spec 16, *The split check*; open question 7
  resolved). `SplitCheck` runs a turn-driven guest seeded through a
  management store: a reference run under a huge host quantum, held and
  checkpointed at a horizon (by default the last count short of its end
  at which it works) and one count before its end; runs under other host
  quanta (its own, one less, one making about seven turns, and the
  largest prime at or below a sixtieth of the horizon); and runs split
  before the
  last hold at every count where it does work in each declared unit
  (bounded), near a few of them, at a seeded sample (64 by default),
  past the horizon and at explicit points, through breakpoints and
  through steps, in interleaved batches of up to 62 and one dense batch
  of consecutive work counts, plus close pairs of stops and a few points
  split alone. Each is compared with the reference by operations and
  stamps (turn lines aside), the checkpoints at both holds (memory by
  page name, globals, `/iso`, counters) and the end; a run that does not
  finish in ten times the longer of the straight and reference runs'
  time diverges; a diverging run is bisected and the `Divergence` names
  the unit and count (or a minimal sub-batch, every point needed), the
  operation and what differed. Only points actually split count as
  checked; the rest are reported skipped; what is not covered is
  documented. Every run re-runs the guest and takes a full capture at
  each hold, released with its pages once its names are read (for 1 GiB,
  about 1 GiB hashed per capture, at peak about twice the guest's memory).
  `fw check split
  ARTIFACT` runs it (exit 0, 1 with the divergence, 2 when it cannot
  run).

- featherweight-runtime: `RuntimeConfig::with_turn_quantum` (and
  `Metering::turn_quantum`) gives every ordinary turn of a turn-driven
  core-wasm Block the host's budget in place of its manifest's
  `turn.quantum` (spec 16, *The manifest*: the host chooses each
  budget).

- featherweight-runtime, browser host: the reference counters
  (`turn-counter.wat`, `turn-counter-units.wat`) read `iso/turn/woke` only
  in a turn that does not continue the last, as spec 16's fixture
  description says: they kept a stepped continuation's `woke` in memory,
  which split invariance forbids. Every fixture built from them is
  regenerated on both hosts (the variant binaries, the checkpoint and
  `until` exports); their transcripts are unchanged.

- featherweight-runtime, browser host: the host conformance kit (zaqaru's
  ask 8; spec 16, *The host conformance kit*). `tests/fixtures/kit.json`,
  in featherweight-runtime's package and mirrored in the browser host,
  indexes the cross-host fixtures as cases: `transcript` (a guest, its
  Block key, args, determinism and console, a recording every host must
  make byte for byte, recordings every host must replay, the exit code),
  `checkpoint` (exports a fresh store imports, restores and answers as
  recorded), and `table` and `guest` entries naming the suites that check
  them. `tests/kit.rs` and the browser host's `test/kit.test.ts` run
  every case from the index alone and assert it names every fixture; a
  third host runs the same index.

- featherweight-runtime, browser host: a management spawn can start held
  (spec 16, *The Management Store*). `write instances {"definition": …,
  "start": "held"}` takes the instance's management hold before any Block
  starts, so breakpoints set then are in force from its first turn and
  nothing runs until `paused false`; `start` is `"running"` (the default)
  or `"held"`, anything else (or another key beside `definition` and
  `grants`) `invalid_argument`, and an instance with a run-driven Block,
  or one that will replay, `conflict`. `iso/proc` refuses `"held"`. Before, a wrapped spawn ignored `start` and ran at once, so a
  breakpoint could only be set racing the first turn.

- browser host: a publishable npm package, `featherweight-browser-host`
  0.6.0 (zaqaru ask 7). `index.ts` is its public entry point: the
  management store (instances, holds, turns, steps, breakpoints,
  checkpoints, observation), `prepareBlock`, `WorkerHost`, transcripts,
  the session log, the console, the network, and the value and error
  types; anything it does not export is internal. `npm pack` builds ES
  modules and `.d.ts` declarations into `dist/` (`tsconfig.build.json`,
  run by `prepack`, which cleans it first), with an `exports` map whose
  `worker` and `net-worker` subpaths are the worker entry points; the
  root import has no side effects (`RemoteNetwork` moved to
  `net-remote.ts`; `net-worker.ts` is only the entry that serves). The
  exported API carries JSDoc into its declarations (`IsoStore`'s host
  plumbing is internal); `engines` is Node >= 22, and CI runs the package
  check on Node 22.x and 24.x beside the pinned 25.9.0. The browser README maps each Rust
  management-store operation to its JavaScript call and names the
  Rust-only ones. `scripts/check-browser-package.sh`, run by
  `check-release.sh`, builds visibly, checks the packed file list,
  installs the tarball into a fresh directory, checks that importing the
  root in a worker scope registers nothing, and runs
  `tests/browser-host-consumer` against it under Node (turns, a step, an
  observation, a checkpoint, a restore, an export and import into a fresh
  store, and a resident Block in the package's worker);
  the release driver publishes it after the crates (see the release
  tooling entry below).

- browser host: the `application/cbor` serialization (zaqaru prototype,
  problem 6). `cbor.ts` ports `structfs-serde-store`'s StructFS CBOR v1
  profile byte for byte (shortest heads, keys in UTF-8 byte order,
  binary64 floats, the default limits and codec failure kinds;
  `encodeCbor`, `decodeCbor` and `CBOR` are exported). A new conformance
  kit table, `cbor-parity.json` with the `cbor-probe` guest, generated by
  featherweight's `tests/browser_cbor.rs` (`-- --ignored regenerate`),
  holds the two hosts to the same bytes. **Breaking:** a manifest
  declaring a serialization the host does not speak, FlexBuffers
  included, is refused as the manifest is read with a typed
  `invalid_argument` naming the ones it speaks (`SERIALIZATIONS`). Before,
  any serialization but Value JSON was silently treated as plain JSON, so
  a CBOR guest's every write failed and its reads arrived as JSON text.
  A manifest naming no serialization speaks its definition's (as
  natively). A `RawJson` value is lowered as the native JSON codec reads
  its text (`1.0` a float, integers exact) in both CBOR and Value JSON,
  no longer through `JSON.parse`; CBOR text keeps a leading U+FEFF.

- browser host: a live instance keeps Node alive (zaqaru prototype,
  problem 6). An instance held, stopped, or idle with no timer pending
  waited on a promise alone, so a script whose only work was an instance
  exited under it. Each instance now holds an interval that never fires
  until its run ends (its finish or failure, its release, or
  `ManagementStore.close()`, the documented way to end a script's
  instances).

- browser host: `ManagementOptions.output(block, stream, bytes)` and
  `log(block, level, value)` (zaqaru prototype, problem 6), the
  counterparts of `RuntimeConfig::with_stdio_provider` and
  `with_log_sink`: every instance's `iso/stdio/stdout`/`stderr` writes and
  console `tx`/`err` bytes (unless its Block has a `console`), each write
  as it comes, and its log lines. Before, an instance's output was
  discarded.

- browser host: transcripts persist outside memory (zaqaru prototype,
  problem 6). `ManagementOptions.transcriptSink(key)` (with `record`)
  returns a sink per instance that `RecordingStore` (`RecordingOptions.
  sink`) gives each line once final, in `fw --record`'s tagged format: a
  repeat line still growing goes once it ends or the run does, so a sink
  always holds the recording's prefix in whole lines. `ManagementOptions.transcripts`
  may answer a promise, so a restore's `replay` loads a transcript back
  from storage. A sink that throws (on any line, the first and the run's
  last included) stops the recording as spec 12 and the native recorder
  do: the operation that needed the line and every later recorded one
  fail with its error, the in-memory recording keeps the lines it took,
  and the instance fails with an error naming the sink.

- browser host: less memory for checkpoints and forks (zaqaru prototype,
  problem 6: 2–2.8 GB for one instance, a checkpoint and a fork). A
  capture copied every page it hashed and held the copies to its end, a
  whole memory per capture even when it stored nothing; it now copies
  only a page it stores new, storing exactly the bytes it hashed (a page
  with no stored predecessor is copied, then hashed; one hashed in place
  and found new is copied and hashed again), and hashes the rest in
  place. A restore filled the whole fresh memory with zeros, committing
  every page; it now zeroes only what is not zero below the memory as
  instantiated, never touching the pages it grows. `isZero` reads 32-bit
  words, no longer allocating a BigInt per word. On a synthetic 688 MiB
  image (`test/memory-bench.ts`), an instance, a checkpoint, a held fork
  and a second checkpoint went from 2985 to 2181 MiB of RSS.

- browser host: published host ports are the first instance's (zaqaru
  prototype, problem 6; spec 16, *Restoring*, the native rule). In
  `instanceNetwork`, a later instance (its key carrying `#n`: a fork
  beside its original, or another spawn) is granted what `grant` gives
  its key without the count, less every publication and pass-through, its
  links to Blocks of its own assembly (the peer named in any case)
  rewritten to the peer key's instance with the same count (`#n`), so it
  never reaches the first instance; `grant(key, {count})` is told the
  count, and a peer named with a count of its own is kept; its
  listeners listen on its own endpoint (`published: false`) and never
  contend for host ports, so a running fork no longer reads `lost` where
  its original holds the port. **Breaking:** a later instance publishes
  nothing even when the port is free, and `grant` is asked with the key
  without its count; a fork the page must reach is restored in a
  `ManagementStore` of its own.

- browser host: several turn units, targets in any unit, breakpoints
  and the `time` unit (spec 16), ported from the reference runtime with
  the same records byte for byte. Load checks `turn.units`/`turn.primary`
  and each counter and `turn_limit` against the module's exports, read
  from its binary (`wasm-module.ts` `moduleExports`), with the native
  refusals (a repeated unit name found in the manifest's text). Turn
  lines carry `limits`, turned lines, entries and repeat lines stamp maps
  and per-unit progressions, the compat record `units` (a mismatch
  refused before start); a replay arms each recorded limit and refuses
  one outside the declared units. A seek (`seekStamp: {unit, at}`) lands
  in any declared unit, or in `time` under seeded sources (inside an
  idle stretch included); the split check is `< N`, the remainder
  computed from the counters. Instances serve `step {"budget", "unit"}`,
  `turn`'s `units`, stamp map, `time`, `hit` and `missed`, and
  `blocks/<b>/breakpoints` with the native lifecycle (taking effect at
  the boundary, missed when passed, trims as budgets and limits, stop
  holds idle on an idle return, the rest a trimmed turn owes run at the
  release, none for a step, an idle return ending it; `time` ones a
  time wake that only bounds the idle wait); checkpoints hold `units`,
  the stamp map, `breakpoints` and a `remainder` map, and an import is
  checked as natively. `turns-units-recorded.jsonl` replays here and is
  recorded here byte for byte; a checkpoint with breakpoints and a stamp
  map (`checkpoint-units-recorded.json`, by the native ignored
  `regenerate_units_checkpoint_fixture`) crosses hosts both ways. A
  restore's `replay` entry takes `{"transcript", "until"}` as natively:
  `{"operations": n}`, `{"stamp": n}` or `{"unit": u, "at": n}` (`time`
  under seeded sources), refused at the restore write as natively (no
  cursor, before the cursor or stamp, past the end, an operation horizon
  inside a recorded turn naming its nearest boundaries, an undeclared
  unit; a prefix's peer write fails the Block instead, when its
  transcript is first read). A held fork (plain or at its `until`) is
  captured with the arms it waits to arm, its restored ids taken at once,
  and a cancel it writes in a step before going live withdraws one;
  a `time` landing's idle-stretch window leaves out the checkpoint's
  pending advance, so two checkpoints of one run land alike; breakpoints
  written while a held fork replays take effect at its release. A held
  fork replays to it while held and lands there, no longer
  counting as replaying once its stamp is readable; a running one goes
  live there. The landing fast-forwards seeded sources past what was
  replayed (a pending clock advance counted once), keeps the prefix's
  wake set, timers, watches and ids, holds its cursor for a chained
  `until` (none inside a split turn, none after a live turn), judges
  replayed management writes by handle against the checkpoint's
  `instance`, and lets breakpoints written meanwhile take effect (those
  passed missed). A restore `until` in a second unit lands at the native
  runtime's stamp map and image (`until-units-recorded.json`, by the
  native ignored `regenerate_until_fixture`). Restoring with `replay`
  now refuses a checkpoint holding no cursor (`conflict`), as natively,
  where it replayed from operation 0.
- featherweight-runtime, fw: the `time` unit (spec 16, *The `time`
  unit*), the Block's virtual `iso/time/monotonic` in nanoseconds, under
  `Seeded` and `Simulation`. `turn` reads `time` (peeked) there. A seek
  (`fw --at BLOCK@time=N`) and a restore's `until` in `time` land at the
  first boundary at which the clock reads the point or past it, or at the
  point itself inside an idle stretch (after an idle return, before the
  next line, whose `advance_ns` covers it): the Block idle with its wake
  set, the clock there and the advance pending (a checkpoint holds it in
  `sources.advance_ns`). A `time` breakpoint is hit at the first boundary
  past it or, inside an idle stretch, at its instant: under `Seeded` it is
  a time wake of the runtime's own in the idle wait (it only bounds the
  wait: an input wake before it advances the clock as without it, and one
  deleted meanwhile wakes nothing), under `Simulation` an instant of the
  scheduler's step 4, holding its instance before anything of the
  instance due then fires — every idle Block's due `time` breakpoints are
  applied first, and no timer of a held instance fires (it fires at the
  release). A Block not started yet takes one (its clock starts at 0). A
  target or breakpoint in `time` under `Live` is `conflict`, a step in it
  `invalid_argument`. Spec 16 tests 37 and 46.
- featherweight-runtime: breakpoints (spec 16, *Breakpoints*) at
  `<inst>/blocks/<b>/breakpoints`. Writing `{"at": n, "unit"?: u}` (a
  declared unit, `time`, or the primary when left out) mints an id and
  answers its path at once, holding nothing, from inside the instance too;
  the collection lists id → `Reference`, each reads `{unit, at}`, Null
  deletes one or every one, and `meta` describes both paths
  (`breakpoints/{bp}`). A breakpoint takes effect at the Block's next
  boundary — at once when no turn of it is in flight (a serve turn
  included), at its handoff while it replays (a restored fork's where it
  goes live) — and one its counters already reached then is missed
  (`turn.missed`, `{id, unit, at, stamp}`, the 64 most recent, until the
  next release); none the counters passed is ever in force. A turn is in
  flight from the moment its trim is decided, and "already reached" is
  judged where the Block stood at its last boundary (its stamp reported
  before any stop hold is visible, its clock where the turn began). Each
  live ordinary turn, a step included, is trimmed toward the nearest
  breakpoint in each unit (the primary's lowers the budget, another's arms
  `turn_limit`); after it, every one reached is hit (`turn.hit`): the
  Block takes its stop hold (idle after a `1`, one hold with a `3`,
  dropped with a `2`), released only by `{"resume": true}`, and the rest
  of the turn it trimmed runs at the release as a continuation (a trimmed
  step owes none, and one taken while a rest is owed leaves it owed; an
  idle return, a step's included, ends it, the next turn a wake turn; under
  `Simulation` the stop gives up the grant and the re-grant takes no draw,
  an empty rest drawing for the next turn). An `at` already reached is
  `conflict`, so are a run-driven or finished Block and `time` under
  `Live`; an undeclared unit is `invalid_argument`; a 65th is
  `resource_limit`; a non-Null write to an existing id is `conflict`, to an
  absent one `not_found`. Checkpoints hold them (`{set, next, hit?}`, the
  set what is in force once every written one took effect) and the rest a
  trimming stop owes (`remainder`, which a restore runs at the release),
  a fork mints past `next` and is held from its instantiation when
  captured at a hit, and imports check them (none in force at or below
  the stamp). Spec 16 tests 35, 36, 38, 39, 42, 44, 45 and 49.
- featherweight-runtime, fw: several turn units (spec 16, *The manifest*,
  *In any unit*). A manifest may declare `"turn": {"units": {name:
  counter}, "primary": name}` (each counter an exported mutable `i64`
  global, the primary's `turn_stamp`; at most 8, names of 1 to 64 bytes
  with no `@`, `=`, `/` or control character); a module with several
  exports `turn_limit(unit, budget)`. Every refusal is `invalid_argument`
  at load, a repeated name (the manifest is parsed refusing duplicate
  keys) and a unit named `time` included — `turn.unit: "time"` too, which
  was accepted. The runtime reads every counter at each import and after
  each turn: such a Block's entries and turned lines carry a stamp map, its
  repeat lines a progression per unit, its turn lines the `limits` it was
  given (`turn_limit` is called before the turn, in ascending unit index,
  and a trap there fails the Block as a trap in a turn does), and its
  compat record `units`; the driver counters report the primary as `stamp`
  and every other unit as `stamp:<unit>`, beside `turns`. Replay calls
  `turn_limit` for the recorded limits (a turn line limiting the primary
  or an undeclared unit, or to 0, diverges; a checkpoint `remainder` that
  does, or whose `unit` is not `units[0]`, is refused at import),
  compares stamp maps unit by unit, and refuses a transcript (or
  checkpoint) whose unit declaration differs from the artifact's
  (`RuntimeError::UnitsMismatch`, `conflict`) before the Block starts. A
  seek, a restore's `until` (`{"unit": u, "at": n}`) and a `step
  {"budget", "unit"}` take a point or a budget in any declared unit: a seek
  or `until` lands at the first stopping point at which the unit's counter
  is at least the point, the recorded turn that crosses it split with a
  limit, and the rest (its budget and limits less what was spent, by the
  counters) is the continuation's — a checkpoint there holds it as
  `remainder: {budget, limits}`. Checkpoints and `turn` reads carry `units`
  and a stamp map. An undeclared unit is `invalid_argument`. `fw --at
  BLOCK@UNIT=N` names the unit (`BLOCK` what precedes the last `@`, `UNIT`
  what precedes the first `=` after it; a unit the recording does not
  declare is a usage error, `invalid_argument`, before anything runs). A
  seek needing a stamp that a negative counter withholds says so. A
  single-unit Block's lines,
  checkpoints and `turn` reads are unchanged. The fixture
  `turn-counter-units` stands in for zaqaru's board; it, its
  `-limittrap` variant and the cross-host recording
  `turns-units-recorded.jsonl` (breakpoints, steps in `beats`, idle
  phases) are mirrored into the browser host's fixtures for its port
  (`turns_cross_host.rs`'s ignored `regenerate_turns_fixture` writes
  them). Spec 16 tests 33, 34, 40, 41, 43, 47 and 48.
- featherweight-runtime: a restore's `replay` takes `until` (spec 16,
  *Restoring*). A `replay` entry may be `{"transcript": name, "until":
  {"operations": n} | {"stamp": n}}` as well as a bare name: the restored
  Block replays from its checkpoint's cursor to that operation horizon
  (counted from the transcript's start) or stamp (landed at as a seek to
  a unit lands, a recorded turn that crosses it split), then hands off
  live, its seeded sources fast-forwarded past what it replayed. A fork
  restored `held` stays held at the landing, reconciling and arming
  nothing until released, so it is observable in place there; a
  `running` one goes live. Any other entry or `until` shape is
  `invalid_argument`; an `until` before the checkpoint's cursor or stamp,
  past the transcript's end, for a Block without checkpoint state, or (an
  operation horizon) inside a recorded turn is `conflict` at the restore
  write, the last naming the turn boundaries around it. A prefix that
  writes to a wired peer fails the Block (`conflict`), at load or at the
  landing. A checkpoint of a landed fork holds its transcript cursor, so
  `until`s chain; a `replay` of a Block whose checkpoint holds no cursor
  (its instance was not recorded, or it ran live after a landing) is
  `conflict`, since its state is no point of any transcript.
- browser host: observation (spec 16, *Observation*), for instances, as
  natively. A read of `<inst>/blocks/<b>/observe/<path>` is an
  observation Request (`observe.ts`), taken only in an unrecorded
  observation turn at `iso/server/observe` or `observe/pending` and
  answered at `iso/server/observe/responses/{token}` (now in `iso/meta`);
  `blocks/<b>` names it in `endpoints`, `meta` describes it (class
  `observation`), writes are `permission_denied`, and a Block's own read
  of it is refused. One batch per boundary of a running Block; served as
  they come where it waits, an idle wait resumed, not restarted.
  Confined (`observationStore`) and confined to the manifest's
  `observation_arena` (checked at load); `memory.grow` pinned to -1 by
  running a checkpointable module rewritten (`pinnable`: each grow calls
  an appended function gated on an appended global, `PIN_GLOBAL`, whose
  name begins with NUL; a module that grows a 64-bit memory, exports that
  name, or whose rewrite does not compile runs as given and is not
  checkpointable, with the reason). A restore sets only the module's own
  mutable globals: a checkpoint naming any other is refused, as natively.
  Globals and the arena put back; on a held instance the turn rolled back
  from a rollback base (base-owned pages deleted when it goes), verified
  against the hint under `verify`; on a running one a trap, or a verified
  write outside the arena, fails the Block. Off the transcript and the
  session log (`ManagementOptions.session`), witnessed in
  `observationLog`. Spec tests 11, 12, 27 and 28 and the observe halves
  of 24 and 25 are ported (`test/observation.test.ts`), with the native
  review's cases.
- browser host: the network for instances (spec 15; spec 16,
  `providers`). `ManagementOptions.network` (`instanceNetwork(browserNetwork,
  grant?)`) is an instanced import, as fw's `$net`: each Block wiring it
  (`net` by default) gets a `ResumeView` of its own, a resumable mount
  whose watches wait on the view and post into the Block's mailbox. A
  checkpoint holds its handles as `providers` (`ResumeView.export`, the
  native `Resume::export` shape), a restore imports them before the
  Block's first operation and reconciles them when the fork goes live
  (connections `reset`, listeners re-bound at the ports seen, or `lost`),
  and the page reaches a Block's published port with
  `BrowserNetwork.connect`. Restoring a checkpoint with `providers` was
  refused here; now only a state no mount takes is. A `providers` entry is
  fw's `$net` envelope, `{profile: "structfs.network", state}` (anything
  else is `invalid_argument`), so a checkpoint fw writes restores here and
  the reverse (fw's own `$net` view imports both hosts' fixture state and
  exports it unchanged: `the_cross_host_network_checkpoints_are_fws_shape`). An instance's host port is claimed when its listener binds
  (`view(…, {claimAtBind: true})`): a fork granted the port its live
  original holds runs, and its listener reads `lost`, as natively. View
  ids are bounded (`resource_limit` before anything opens, as natively),
  and each Block's endpoint name is its key's, one to one
  (`endpointName`: `held/c` is `held_2fc`). Spec test 16 is ported, and a
  network checkpoint (`checkpoint-net-recorded.json`,
  `checkpoint-net-js.json`) is byte-identical on both hosts and restores
  on each.
- structfs-net: a `Resume` handle lost at a restore keeps the request
  that opened it, so the fork's export holds it, imports, and the next
  restore tries the re-bind again (an export of a fork whose listener was
  `lost` was refused at its import). The browser host's `ResumeView` does
  the same.
- featherweight-runtime: observation (spec 16 stage 3, *Observation*). A
  read of `<inst>/blocks/<b>/observe/<path>` on the management store is an
  observation Request to the Block (writes there are `permission_denied`;
  `blocks/<b>` names the path in `endpoints`, never as a Reference, and
  `meta` describes it, class `observation`). The Block takes it only in an
  **observation turn** — `turn(0)`, `woke` `observe`, run at its next
  boundary (between turns, replayed ones included; idle, without waking
  it; held; at a pausing seek) — at `iso/server/observe` or
  `observe/pending`, and answers at `iso/server/observe/responses/{token}`
  (all three in `iso/meta`); a Request its turn leaves unanswered fails
  `deadline_exceeded` when the turn ends. Observation turns are outside
  the run: on no transcript and no session log
  (`RuntimeConfig::with_observation_log` witnesses them apart), confined
  (`permission_denied` but `iso/turn/*`, the Requests and host paths
  declaring class `observation`; peer calls refused), with memory pinned
  (`memory.grow` returns -1) and every ret record and `block_alloc`
  result inside the manifest's new `observation_arena` (`{first, pages}`,
  checked at load); mutable globals and the arena are put back after
  each. On a held instance the turn is rolled back from a rollback base
  (an unminted incremental capture; a full one for an instance never
  captured; a fork's checkpoint), restoring what `written_pages`
  reports, the arena and the host's writes (every page compared without
  a hint), and verification fails an observation whose hint
  under-reported (`conflict`); it needs a checkpointable Block. On a
  running instance it is a live view: a trap, or (verified) a write
  outside the arena, fails the Block. A Block is refused observation
  (`permission_denied`, the observation turn's own reads included); a
  run-driven, unstarted, ended or non-checkpointable one is refused
  (`conflict`), live views included. A running Block's boundary serves
  one batch, the Requests pending as it began; one posted meanwhile waits
  for the Block's next turn, so viewers that post without pause cannot
  starve it. A Request a turn did not take is offered again within its
  batch while turns make progress. An idle wait an observation breaks
  keeps its instants (Seeded counts from where it began; Live fixes
  `time/after` instants at the idle return), so a viewer never delays a
  wake; a Live deadline already past answers at once. The observation
  turn's `turn_stamp` is put back. A page a rollback base stored is
  deleted once no base names it (two Blocks' bases sharing it included);
  one uploaded with `write pages`, before or after, stays. Measured in release
  (`observation_cost_at_one_gib`, ignored): in-place observation of a
  held 1 GiB instance about 8–9 ms (5 pages rolled back per
  observation), a fork of a 1 GiB checkpoint, grown from 2 pages, ready
  to observe in about 180 ms. The `turn-counter` fixture serves `count`,
  `hash`, `pages` and `probe` from its arena, page 6.
- featherweight-runtime (spec 16, *Holds*; holds are new in this
  release): shutting down an instance that is held — a host's shutdown, `write <inst> null`, a
  stopping signal to `fw` — runs nothing more. Its Blocks end where they
  stand, at their gates, without an ordinary turn and without going live
  (a held fork, a pausing seek, a stopped Block), `Stopped` (each one's
  shutdown is requested before the holds end), and serve no observation
  pending then (`conflict`). Holds still end with
  the instance (`paused` reads `false`); release a hold (`paused false`,
  `turn {"resume": true}`) to let a held instance run.
  `AssemblyInstance::shutdown` now ends the instance's holds as
  `request_shutdown` does.
- featherweight: `fw run|restore|shell --control SOCKET` serves the run's
  management store on a Unix-domain socket (spec 16, *Through `fw`*;
  open questions 6 and 14 resolved), so another process can release a
  `--pause`, step, set breakpoints, take checkpoints and observe while
  the run goes on. The socket is created mode 0600, refused when the
  path exists, and removed on exit. The protocol is a store over a
  socket (`featherweight::control`): one JSON request per line
  (`{"op": "read"|"write", "path", "value"?}`), one reply per line
  (`{"ok": V}`, `{"ok": null}` when absent, or `{"error": {"kind",
  "message"}}`), values as StructFS Value JSON v1. `fw ctl SOCKET read
  PATH` and `fw ctl SOCKET write PATH VALUE` are its client (`--timeout
  SECS`: by default 30 s for a read, none for a write; run flags
  refused). A half-closed connection is answered, a fully closed one
  abandons its operation, a SOCKET too long for a socket address is
  refused up front, an unended request line is refused unperformed, and a
  reply past 64 MiB is refused `resource_limit`. A checkpoint
  a client takes is written to `--checkpoints DIR` at once
  (`featherweight::checkpoints::export_checkpoint`), and the write is
  refused with the reason when it cannot be. `fw shell` wires the
  store to the demo shell at `/ctx/manage`. Unix only; elsewhere
  `--control` and `fw ctl` are usage errors.
- featherweight: `fw restore DIR ID --observe [BLOCK=]PATH` (repeatable)
  inspects a checkpoint instead of running it: restored held, each path
  read on the Block's observation path, one JSON line printed per read
  (`{"path", "present": false}` when absent), the fork shut down held, so
  nothing runs. A stopping signal ends the reads at once; an empty PATH,
  or `--checkpoints` with it, is a usage error. `fw --record DIR` also
  writes the observation log, `DIR/observation.jsonl`. An ignored
  release benchmark, `a_cold_restore_of_one_gib`, measures a second `fw`
  restoring a 1 GiB checkpoint from its directory (about 7.3 s).
- Browser host: holds, the management store and checkpoints (spec 16,
  stage 2 for the browser host). `ManagementStore` (`manage.ts`) serves
  `instances` (spawn, restore, handles with `paused`, `accept`,
  `checkpoints`, `blocks/<b>/{turn, step}`, `store`, `wait`, and
  `instances/self` through a Block's `guestView`), `checkpoints`,
  `pages`, `blobs` and `meta`, as natively. An instance (`instance.ts`)
  is one turn-driven Block driven between turns, with counted holds,
  steps and stop holds; its clock stands still and its wake set is
  disarmed while held. Checkpoints (`archive.ts`, `checkpoint.ts`) name
  pages and blobs by SubtleCrypto's SHA-256, capture incrementally with
  the `written_pages` hint (and verification), and restore as a fresh
  instance, continuing the clock, seeded sources, timers, watches,
  unread events and, with `replay`, a transcript from the checkpoint's
  cursor. A checkpoint taken here is byte-identical to the native one of
  the same seeded run, and each host restores the other's
  (`checkpoint-recorded.json`, `checkpoint-js.json`, from
  featherweight-runtime's `tests/checkpoints_cross_host.rs` and the
  browser host's `test/record-fixture.ts`). Spec tests 6, 7, 8, 9, 10,
  18, 21, 22 and 29 are ported (`test/checkpoints.test.ts`). The turn
  driver is also exposed a turn at a time (`TurnDriver`), the idle wait
  as a poll (`IsoStore.beginIdle`), and class records mark sinks
  `readable: false`, as natively. A held instance's timers and timed
  watches run on its own clock, which stands still while held; a step
  whose turn traps fails the Block; checkpointability is decided from
  decoded code with the native reasons (`checkpointable-cases.json`);
  unread events keep the mailbox's order; a checkpoint holding provider
  state is refused; the default archive quota is 1 GiB, raised by a
  declared memory only when the embedder opts in (`quotaFromMemory`, up
  to its ceiling); shutting down a held instance runs no turn and refuses
  its queued steps and captures; instances yield without `setTimeout`, compile
  each artifact once, and poll an idle wait only for console and routed
  watches.
- featherweight-runtime: checkpoints (spec 16 stage 2b, *Checkpoints*).
  The management store serves `checkpoints`, `pages` and `blobs` beside
  `instances`: pages and blobs are content-addressed (`sha256_<hex>`),
  write-once and counted by the checkpoints (and captures, imports and
  restores in progress) that name them, and only an unreferenced item can
  be deleted; `ManagementStore::with_archive_quota` and
  `with_max_checkpoints` bound the store. `write <inst>/checkpoints {}`
  holds the instance and captures every turn-driven Block at a common
  boundary — memory as pages, mutable globals, `/iso` state (timers with
  their remaining spans, watches, clock, seeded sources and the clock
  advance not yet on the transcript), status, stamp, turns, wake set,
  transcript cursor, resumable mounts' state (`SeekResume::export`, with
  `import` to take it back; both default to keeping nothing) and the
  mounts written through as `effects` (sinks — write-only `observation`
  paths — and a Block's writes on its own instance excepted); the
  resolved definition and the artifacts are blobs. From a turn of the
  instance itself the write answers at once with a pending checkpoint. A
  module exporting `written_pages` makes captures incremental (the pages
  replies were written into count too, and a failed capture loses no
  report); `ManagementStore::with_verification` checks the hint.
  Checkpointability is decided at load (`turn` reads `checkpointable` and
  `reason`; `CoreWasmBlock::checkpointable`), and a run-driven,
  uncheckpointable, replaying or finished Block, or a live `iso/proc`
  child, refuses a checkpoint with `conflict`. `write instances {"from":
  …, "start"?, "accept"?, "replay"?}` restores a fresh instance (its
  artifacts from their blobs, memory zeroed then filled, time, entropy and
  the scheduler's draws continued); a running restore of a checkpoint
  listing `effects` needs them in `accept`, and a fork restored held
  releases only once they are accepted (`<inst>/accept`); Blocks named in
  `replay` continue from their cursor through transcripts the host names
  (`ManagementStore::with_transcripts`). A checkpoint value, its pages and
  its blobs read and write as plain values, so it moves between stores and
  processes. `AssemblyDef::to_value` gives a definition's Value, and a
  block's `artifact` may be a nested definition inline (`BlockDef::inline`).
  `WasmBlockDriver::checkpointable` and `artifact_bytes` (defaulted) say
  what a binding takes. The `turn-counter` fixture exports `written_pages`.
  What a Block owes crosses too: timer and watch events delivered but
  unread (re-delivered), time wakes' instants (`wake_after`; under
  `Simulation`, time watches' `due_ns`), a split turn's `remainder`, and
  the scheduler's draws (read when the hold is established, restored only
  into a scheduler serving nothing else). A capture is answered wherever
  a held Block waits (a landed pausing seek, a finished serve turn), and
  fails `conflict` when its Block ends or its instance shuts down; actions
  requested in one turn run in order. A fork's unaccepted effects are a
  hold of their own. Guest-chosen values shaped like References (tags,
  the interface, wake sets, provider state) are held encoded
  (`{"encoded": …}`), and a checkpoint's only References are its
  definition, artifacts and pages: an import checks the whole value
  strictly (`invalid_argument`), a restore loads each artifact from its
  blob and refuses a definition naming another (`conflict`) and a
  replay-key mismatch. Checkpoint values count toward the archive quota;
  at most 64 pending and failed entries per instance and 1024 per store
  (`overloaded` past either); an import allowlists block fields, and a
  restore's definition names only the checkpoint's Blocks; a module
  with a mutable reference-typed global is not checkpointable.
  `ManagementStore` gains `instance`, `checkpoint_items`, `item_path`,
  `import_checkpoint`, `skip_checkpoint_id` and the bounds as constants.
- structfs-net: `Resume::export` and `Resume::import` carry a view's
  handles (with the requests that opened them) across a checkpoint; a
  restore's `resume` reconciles them as a seek's handoff does. An import
  is strict and atomic, and only into a fresh view (`conflict`).
- featherweight (fw): `fw run --checkpoints DIR` runs an assembly through a
  management store (wired to a definition importing `$manage`) and writes
  the checkpoints taken, with their pages and blobs, to DIR when the run
  ends; `fw restore DIR ID [--accept MOUNT]` restores one in a fresh
  process; `--verify-pages` turns on capture verification, and
  `--checkpoint-quota BYTES` bounds the store (default 4 times
  `--memory-limit`, else 1 GiB); both are refused without a management
  store. A run's ids continue past the highest id in DIR (reading none
  of its checkpoints), a restore imports only the checkpoint it names,
  and nothing in DIR is overwritten, even by concurrent exports (files
  are published by hard link, which never replaces). A restore reads
  only verified items inside DIR (regular files, size-bounded, never
  through a symlink or waiting on a FIFO). Files are written
  crash-consistently (temporary name, sync, publish), a damaged item is
  written again, a killed export's temporary files are removed, and
  failed captures are reported and released. One writer per DIR: a run
  or restore writing to it locks `DIR/.lock` at start-up, and a second
  refuses at once (exit 2). Where the filesystem has no hard links,
  files are published by an existence check and a rename. Checkpoint
  ids never overflow (`resource_limit`), and names in DIR past
  `i64::MAX` are ignored. A managed run stops on signals as any run
  does.
- featherweight-runtime: holds, steps and the management store (spec 16
  stage 2a: *Holds*, *The Management Store*, *Controlling turns*).
  **Breaking:** `Runtime::management_store` answers a `ManagementStore`
  whose root lists `instances` and `meta`: spawn by writing to `instances`
  (handles at `instances/outstanding/{id}`); References are relative to the
  store's root. Each handle adds `paused` (the management hold: `true`,
  `false`, or `"pending"`), `blocks/<b>/turn` (`{status, held, unit,
  stamp?, turns, wake?, step?}`; `{"resume": true}` releases the Block's
  stop hold), `blocks/<b>/step` (`{"budget": n}` runs one ordinary turn,
  reason `step`, once the hold is established) and `endpoints.store`;
  `meta` describes every path, and an `iso/proc` handle answers these
  `not_found`. Holds are counted per instance (nested assemblies share
  one): the management hold, each Block's stop hold — **Breaking:** a
  `stopped` Block now holds its instance until resumed instead of waiting
  for its shutdown — and each step. While held, ordinary turns stop
  instance-wide, an idle Block's wake set is disarmed, and a Block that a
  turn of its own instance is calling gets one recorded serve turn
  (`turn(0)`, `woke` `serve`, never changing its scheduling state); a
  Request left unanswered by it fails `conflict` at once. A hold-taking
  write from a turn of the same instance answers at once and takes effect
  when the caller's turn returns. A run-driven Block makes its instance
  unholdable (`conflict`); there a `stopped` Block stops alone, as
  before. A pausing seek holds its instance from instantiation (the other
  Blocks round their horizons up to their next turned line) and hands off
  when the hold is released (in `fw`, by a `--control` client: `--pause`
  needs `--control`). The instance's shutdown (not one
  Block's) releases every hold, after which `paused true` and `step` are
  `conflict`. A Block stopped alone serves, in serve turns, the calls its
  instance's Blocks make of it, run-driven ones included. A spawned
  instance starts once its handle is published, and its Blocks name it at
  `instances/self`. Under
  `Determinism::Simulation` a held Block parks with the scheduler (its
  grant given up), and what a hold lets it do (a step, a serve turn, the
  release, a step's end) is granted at a scheduling point without a draw,
  so a hold neither wedges nor perturbs the seeded draws, and a held
  instance's virtual clocks skip the scheduler's passages of time. `ManagementStore::
  with_imports` offers host imports to spawned definitions, and
  `ManagementStore::host_store` wires the store into its own instances.
  The `turn-counter` fixture takes a first breakpoint as `args[2]`, and a
  `turn-caller` variant calls a peer. Checkpoints, pages, blobs, restore,
  `accept`, `checkpointable` and observation are stage 2b.
- featherweight-runtime: time stands still while an instance is held (spec
  16, *Holds*). `iso/time/monotonic` does not move while a hold is
  established, an `iso/timers` timer keeps its remaining span across a hold
  and fires only after the release, and an `iso/watches` event is posted
  only once the instance is released. Wall-clock reads still move.
- service: `handles::conformance::check_listing` certifies that
  `outstanding` lists a minted handle by a Reference that reads back at its
  address and whose target reads, and that a released handle is no longer
  listed.
- featherweight-runtime: `ConsoleOutput::write_parked`, an async write that
  waits its turn on the caller's task instead of parking a thread; a write
  dropped before its turn gives the turn up.
- featherweight-runtime: turn-driven Blocks (spec 16, *Turns*). A core
  module that exports `turn(budget)` is driven in bounded turns with the
  manifest's `turn.quantum` (`turn.unit` is required, and checked against
  the export at load). Inside a turn no declared-blocking read waits (the
  `/iso` waits answer absent; a host store's blocking path is polled once
  and answers its descriptor's new `expired` answer; a peer's is not
  sent). An idle Block (`1`) waits on the wake set it wrote to
  `iso/turn/wake` — watches checked as `iso/watches` arms, a deadline on
  its monotonic clock (completed at once by advancing the virtual clock
  under `Seeded`), its mailbox and a shutdown request — and reads why at
  `iso/turn/woke`. `turn_stamp` is reported as the `stamp` driver counter
  in the declared unit, beside `turns`, and a run's fuel limit is a
  per-turn backstop, reported as the new
  `ExecutionUsage::wasm_fuel_turn_backstop` (`wasm_fuel_limit` is then
  `None`; `wasm_fuel_consumed` counts the whole run). `WasmBlockDriver::turn_unit` (default `None`) and
  `CoreWasmBlock::turn_unit` say whether a block is turn-driven. Holds,
  stepping and the Simulation admissions are later stages: a `stopped`
  Block waits for its shutdown, and a turn-driven Block is refused under
  `Determinism::Simulation`.
- featherweight-runtime: turn-driven Blocks run under
  `Determinism::Simulation` (spec 16, *Turns Under Determinism*), where
  they were refused. Each turn begins with a fresh grant from the seeded
  scheduler, and the operations inside it do not yield. An idle Block parks
  with the scheduler, which evaluates its wakes at every scheduling point,
  in ascending transcript-key order before the draw: its mailbox, a
  shutdown request, its wake set's watches (polled) and deadline, and
  its armed `iso/watches`. Such a Block is admitted `iso/timers` and
  `iso/watches` (a run-driven Block is still refused them, `conflict`),
  fired by the scheduler rather than by background tasks; a wait on a
  peer-served path is refused `conflict`. Virtual time advances only when
  no Block can run: by the smallest span to an idle Block's earliest
  deadline, timer or `iso/time/after/{ms}` watch, on every Block's clock at
  once. Inside a turn, `iso/time/after/{ms}` answers absent under
  `Simulation`. A replayed turn-driven Block evaluates no wakes: each turn
  follows the last with its next grant. A held Block (a `stopped` return,
  a paused seek) gives up the grant while held, so the others run on. A
  wait on a target keeps one pending read, polled with a waker that asks
  the scheduler for a scheduling point (decided on the runtime, never on
  the waking thread, and merged while one is pending), so live input (the
  console, a host socket) wakes an idle Block even when nothing else runs,
  and a timer that came due while its Block was busy fires as the Block
  goes idle.
  Every simulated instance of a runtime shares one virtual time.
- browser host: turn-driven Blocks (spec 16, *Turns* and *Transcript
  Additions*, stage B1). A module exporting `turn(budget)` is driven in
  turns (`turns.ts` `driveTurns`, `run-block.ts` `prepareBlock`, batch or
  resident in a worker) with its manifest's `turn.quantum`; `turn.unit`
  is checked against the export at load. Inside a turn no
  declared-blocking read waits: the `/iso` waits answer absent (a seeded
  `time/after` completes at once), and a granted store's blocking path is
  tried once (`NetClient.tryRead`, a `once` read the network server
  answers without parking) or answers its descriptor's `expired` answer.
  `iso/turn` serves `unit`, `wake` and `woke` (refused `not_found` to a
  run-driven Block); an idle Block waits on its wake set — `iso/watches`
  targets, routed watches, a deadline, its mailbox and a shutdown request
  (`IsoStore.requestShutdown`, a worker's shutdown word, or a batch run's
  hold release), which `iso/shutdown/requested` reads. Under seeded
  sources it follows the native Seeded idle rule (`seededIdleUntil`): a
  ready input moves no time, a time wake waited out in wall time moves the
  clock to its instant, an input sooner by the wall time waited, recorded
  as `advance_ns` on the next operation line. Transcripts carry turn and
  turned lines, stamps on entries, stamp progressions on repeat lines,
  `advance_ns`, the compat record (a mismatched replay key is refused
  before the Block starts, `ReplayKeyMismatch`), and seeks to a unit
  (`seekStamp`, split turns, `pause` held until shutdown); a seek adds
  back every advance in its prefix. Seeded `turn-counter` runs recorded
  here are byte-identical to the native `turns-recorded.jsonl` and
  `turns-waited-recorded.jsonl` (regenerated by featherweight-runtime's
  ignored `regenerate_turns_fixture`), and each host's recordings replay
  on the other. Holds, checkpoints and observation are later stages.
- featherweight-runtime: clock records on transcripts (spec 16, *Clock
  records*). Under `Determinism::Simulation`, a transcribed Block's
  recording gains `{"op": "clock", "advance_ns": n}` lines for the virtual
  time the scheduler passed on its clock, each written before the
  Block's next operation line. They are not operations (operation counts
  and seek horizons skip them; `transcript::is_clock_record` names them);
  a seek adds its prefix's clock records to the clock it fast-forwards,
  so a seek into a simulated run reads the instants the straight run read,
  and the scheduler's passages skip a Block's clock while it replays. The
  browser host's transcript reader passes over them. (Recordings now carry
  these advances on operation lines instead; see *Fixed*, clock advances.)
- featherweight-runtime: turn lines and stamps on transcripts (spec 16,
  *Transcript Additions*). A transcribed turn-driven Block records a
  `{"op": "turn", "budget", "woke"}` line before each turn and a
  `{"op": "turned", "result", "stamp"?}` line after it; both are
  operations, witnessed in the session log as `turn` and `turned:<result>`.
  A replay calls each turn with its recorded budget, answers
  `iso/turn/woke` from the turn line (it is never an entry), evaluates no
  wake, and diverges at a turned line whose result or stamp differs. Every
  entry of
  a Block that exports `turn_stamp` carries the stamp it called the import
  at (`TranscriptEntry::stamp`), compared on replay. Stamps are left out of
  repeat-line identity: a repeat line holds them as `"stamp": {"first",
  "step"}` and is extended only while they fit, so expanded it is exactly
  the lines it replaced.
- featherweight-runtime: the replay key (spec 16, *The replay key*). A
  manifest may declare `replay_key` (a string of at most 256 bytes, any
  Block); a recording then opens with a `{"op": "compat", "replay_key"}`
  record (not an operation; `transcript::is_compat_record`), and a replay
  or seek whose transcript's key differs from the artifact's — a key on
  one side only included — fails before the Block starts with the new
  `RuntimeError::ReplayKeyMismatch` ("conflict: replay key mismatch:
  recorded `<a>`, artifact declares `<b>`"), answering no operation. A
  host matches on the variant through the new `BlockView::last_failure`,
  which also carries a wasm driver's typed error (a trap, an exhausted
  backstop, a refused seek) and a replay's divergence, whichever block
  diverged, as a typed `conflict`; `last_error` stays its message, so a
  divergence now reads `store error: conflict: replay diverged …` for
  every block.
- featherweight-runtime, featherweight: seek to a unit (spec 16, *Seek to
  a unit*). `TranscriptMode::SeekStamp` replays a turn-driven block turn
  by turn until its `turn_stamp` first reads the stamp, splitting the
  turn that crosses it (called with just the budget that reaches it), and
  hands off there — the prefix checked and seeded sources fast-forwarded
  at the landing; a run that never reaches the stamp, or a block with no
  `turn_stamp`, refuses the seek (`conflict`). Other blocks seek to the
  operation counts it is given; `transcript::unit_horizon` counts the
  target's operations before its landing, which `fw --seek DIR --at
  BLOCK@N` turns into every other block's horizon through the session
  log. `--pause` (with `pause: true`) holds the target at the landing
  point; holds are not built yet, so its shutdown releases it. A target
  inside the assembly being instantiated that names none of its blocks is
  refused at instantiation (`invalid_argument`).

#### Isotope spec: turns, checkpoints and inspection (draft)

- **Spec 16 drafted** (`isotope/spec/16-turns-and-checkpoints.md`, status
  Draft, nothing implemented). It proposes an optional core-binding
  `turn(budget)` export with a declared unit, never-parking turns and a
  wake set at `iso/turn/wake`. Simulation admits watches and timers for
  turn-driven Blocks. Counted holds make an instance quiescent, and serve
  turns keep peer calls from wedging. Checkpoints become values in the
  management store. They carry the time base and entropy state, and
  reference memory pages and the definition and artifacts by content hash,
  so a checkpoint restores in a new process. Restores always create fresh
  instances. Inspection uses a dedicated `iso/server/observe` path served
  in unrecorded observation turns, rolled back on a held instance. Live
  views use the same path, with globals and a declared observation arena
  restored after each turn, and write-only telemetry sinks never block a
  checkpoint. Serve and observation turns never change a Block's
  scheduling state. Transcripts gain `turn` and `turned` lines, block-supplied
  `stamp`s for seeking by unit, and a manifest `replay_key` checked before
  replay. Specs 08, 11, 12 and 13 cross-reference it, and spec 13's
  "Resumable execution and inspection" points to it.
- **Spec 16: several units, targets in any unit, and breakpoints**
  (specified, not yet implemented; resolves its open question 15). A
  manifest may declare `"turn": {"units": {name: counter global, …},
  "primary": name}` (the single `turn.unit` stays valid and means what it
  did, except that no unit may be named `time`), validated at load; a
  Block with several units exports `turn_limit(unit, budget)`, limiting
  its next turn in any unit, while `turn`'s budget stays in the primary.
  Every budget and limit, the primary's included, is met at the first
  stopping point that reaches it, which tightens `turn(budget)` and
  relaxes the split check to operations stamped below the target; split
  invariance holds in every unit. Turn lines record `limits`, and turned
  lines, entries and repeat lines stamp every unit as a map, while
  single-unit transcripts keep their shape; the compat record and
  checkpoints carry `units`. Seeks (`fw --at BLOCK@UNIT=N`), restore
  `until`s and steps take a unit, landing exactly by split turns.
  Breakpoints are runtime state at `<inst>/blocks/<b>/breakpoints`,
  written while held, Null-deleted, in force from the Block's next
  boundary (one already passed then is reported in `turn.missed`),
  evaluated at every boundary, captured in checkpoints and dormant under
  replay; the guest stops at the first one by its own count, and the
  Block then takes an ordinary stop hold, as for result `3`. A built-in
  `time` unit, under `Seeded` and `Simulation`, lands inside idle
  stretches. zaqaru's 12 board-time seeks are now acceptance checks.

#### Featherweight

- **The core binding's imports are public.**
  `core_wasm::add_to_linker` / `add_to_linker_async` add the
  `structfs.read`/`structfs.write` imports (spec 11) to an adapter's own
  Wasmtime linker, over a `core_wasm::CoreImports` (store, codec, format;
  optionally `metered` and `governed`) found in the store data by a
  function the adapter passes. A `WasmBlockDriver` that runs the core
  binding with its own loop (turns rather than one `run()` call) keeps the
  runtime's range checks, 64 MiB transfer cap, `block_alloc` delivery,
  typed status codes, meter samples and cancellation check instead of
  rewriting them. A driver that grants fuel per turn reports each grant
  with `CoreImports::refueled`; metered imports on an engine without fuel
  trap rather than report nothing consumed. The driver applies the block's
  declared memory with `adapter::BlockLimiter::for_manifest` as its store's
  limiter. Like the `adapter` hooks, the API names the re-exported
  Wasmtime's types.
- featherweight-runtime: **Breaking** (only for `default-features =
  false`) **a lean runtime.** The heavy parts are features, all on by
  default: `yaml` (YAML assembly definitions, `serde_norway`), `terminal`
  (the host terminal behind `iso/console/tty`, `crossterm`) and
  `parallel-compilation` (Wasmtime's, `rayon`). `default-features =
  false` keeps the core binding, `Namespace`, the `/iso` surface,
  assemblies from JSON or Values, turns, checkpoints, observation and the
  management store, and the crate's whole test suite passes in it. `chrono`
  and `uuid` are gone from every build (`iso/time/now` and uuids are the
  runtime's own arithmetic, the same text for any host clock in
  1677–2262; outside it the live clock saturates, see the migration
  guide). `RuntimeConfig::standalone()` (or `standalone_with_workers`)
  builds a private multi-thread executor the `Runtime` owns, shut down by
  `Runtime::shutdown_executor(timeout)` or on drop (up to 5 s; not a
  graceful shutdown of the instances, and blocking-pool calls still
  running are left to finish on their own threads), and
  `ManagementStore::blocking()` is a synchronous `Reader`/`Writer`
  (`BlockingManagement`) that blocks the calling thread on it: a host
  with no Tokio dependency and no async code. The facade answers
  `conflict` from inside a Tokio runtime, `invalid_argument` over a
  current-thread executor (whose timers it would never fire), and
  `cancelled` once the executor has shut down (a flag for a standalone
  executor, a probe on the error path for an embedder's: no per-operation
  cost). Tokio stays inside: it is
  the scheduler (README, *Features and the lean set*). featherweight-component
  takes the runtime with `default-features = false`, so adding the WIT
  adapter keeps a host lean. `cargo tree -e normal`: 132 crates before,
  127 by default, 113 lean; `tests/applications/lean-host` is the
  independent lean consumer, and the quality and release gates build and
  test the lean set alone (zaqaru ask 7, Rust half).
- featherweight-runtime, structfs-service: **Breaking** deadlines in
  public signatures are `std::time::Instant`, not `tokio::time::Instant`:
  `ExecutionPolicy::deadline`/`with_deadline`, `ExecutionScope::deadline`,
  `CallContext::deadline` and `HandleCx::expires`. They stay on Tokio's
  clock: `structfs_service::now()` (Tokio's now as a `std::time::Instant`)
  is what the crates build and check every deadline with, so a test that
  pauses Tokio's time sees deadlines on its virtual clock as before.
  featherweight-runtime re-exports it as `featherweight_runtime::now`, so a
  host builds `ExecutionPolicy` deadlines without depending on
  structfs-service; `fw` builds its stop deadline with it.

#### Featherweight: byte payloads without a codec (spec 11)

- **`structfs.read_bytes` and `structfs.write_bytes`** (spec 11, *Byte
  payloads*): the core binding's `read` and `write` with a byte-string
  payload no codec touches, whatever the block declares, so a plain-JSON
  block moves console, entropy and TCP bytes without encoding them.
  `write_bytes` writes `Value::Bytes(data)`; `read_bytes` answers a byte
  string as its bytes (status 0, empty included; a store's opaque
  octet-stream record too), absent as status 1, and any other value as the
  new status **2** (`protocol::status::NOT_BYTES`) with that value in the
  declared serialization — never lost to a refusal because it is not a
  byte string. Stores and transcripts see ordinary reads and writes of
  Values. Both reference hosts implement them (the native `core_wasm`
  linkers, sync and async, and the browser host's `structfs-host.ts`); the
  cross-host bytes probe (`bytes-probe.wat`, generated by
  featherweight-runtime's `tests/console.rs`) records byte-identical
  transcripts on both, and each replays both. Adapters do not expose them.
  UDP payloads are maps (`{from, bytes}`), not byte strings: see status 3.
- **Status 3: a value the declared serialization cannot carry** (spec 11,
  *Values the serialization cannot carry*; `protocol::status::TAGGED`).
  A `read_bytes` whose answer the block's format has no form for (plain
  JSON and a byte string or non-finite float inside a value, a UDP
  datagram, a mailbox event carrying bytes; natively also a CBOR or
  FlexBuffers refusal) answers it in Value JSON v1 with status 3, so a
  consuming read (`recv`, the mailbox) never drops its value for a codec
  error. A plain `read` is unchanged: it still fails `-9`, and on a
  consuming path the value is lost — read such paths with `read_bytes`.
  On both hosts; the cross-host UDP probe (`udp-probe.wat`) shows both as
  a plain-JSON block and records byte-identical transcripts on both.
- **Transcripts: a line holding a byte string is tagged in the interchange
  form** (spec 12). The browser host's default `spec12` lines rendered
  byte strings as arrays, which replayed as arrays (a `read_bytes` replay
  answered status 2, silently); such lines are now written as tagged
  Value JSON lines (detected by their `["structfs-value"` prefix), the
  rest stay plain.
- browser host: the binding now traps where the native one does — a
  transfer over 64 MiB, a `block_alloc` buffer or ret record outside
  memory — and checks a write's path before its data range
  (`contract-probe.wat` runs the same cases on both hosts).
- featherweight-guest: `sdk::read_bytes` (a `RawRead`: `Bytes`, `Encoded`
  for status 2, `Tagged` for status 3; `RawRead::decode` and, with
  `value-codecs`, `sdk::read_bytes_value` turn any of them into a Value)
  and `sdk::write_bytes`, `sdk::status::NOT_BYTES` and `TAGGED`; and the
  `bytes_echo` example,
  a lean guest echoing the console byte for byte. With default features
  off the SDK depends on nothing: the `bytes_echo` release build for
  wasm32 is 30,850 bytes, against 127,303 with the default
  `codec-diagnostics` feature (serde and serde_json).
  `scripts/check-featherweight-release.sh` builds the lean SDK and the
  example and fails if the lean SDK has any dependency for wasm32 (or if
  listing them fails). The AssemblyScript SDK gains `readBytes` and
  `writeBytes`, and every refusal it throws is a `HostError` carrying its
  status.
- release tooling: `scripts/release.sh` releases the browser host's npm
  package, `featherweight-browser-host`, with the crates' guarantees
  instead of a manual `npm publish`. The plan lists it after the crates
  and refuses a `package.json` version other than the workspace's;
  `--crate`/`--exclude` (metavar `PACKAGE`) select it by that name.
  Preflight reads the npm registry's document for the exact version,
  past the registry's CDN cache (only a 404 means unpublished; any other
  failure stops), and stops on a deprecated version or one unpublished
  from npm (its version cannot be reused).
  `scripts/check-browser-package.sh` checks the packed tarball's own file
  list and keeps that tarball when `BROWSER_PACKAGE_OUT` names a
  directory: the dry run passes it to `npm publish --dry-run --access
  public`, and publication publishes that same file with `--access
  public`, after every crate succeeded, from the clean tree at HEAD, using
  the user's own npm login (`npm whoami` before the gates and again before
  the upload; the driver never handles credentials). `whoami` and both
  publishes name `https://registry.npmjs.org/`, the registry preflight
  reads. It waits for the exact version under `--propagation-delay` and
  for the registry's `dist.integrity` to equal the tested tarball's sha512,
  then creates the annotated tag `featherweight-browser-host/v<version>`.
  A rerun finding the version published but untagged rebuilds and tests
  the (reproducible) tarball and tags only when the integrities match;
  published and tagged, it skips. `--skip-gates` still runs the package
  check, which builds the tarball. `--status` records the npm package
  beside the crates, with each package's registry, and distinguishes
  `deprecated` and `removed` npm versions.

### Changed

- **Breaking —** featherweight-runtime: `ImportInstancer` is now
  `Fn(&ImportInstance) -> Result<HostStore, Error>` (the block, its key
  and its assembly instance), not `Fn(&str, &str)`. Code that names the
  type changes its closure's parameter; `instanced_host_store` still
  takes the two-argument closure, and `instanced_host_store_in` the new
  one.
- featherweight-guest: **Breaking** `serde` and `serde_json` are optional,
  behind the new default feature `codec-diagnostics` (implied by
  `value-codecs`, and so by `state`; `reference-guest` takes `serde_json`
  alone). A crate depending on the SDK with `default-features = false` and
  neither feature no longer parses the host's codec diagnostic envelope:
  `HostError::codec` is `None` and `message` is the envelope's text.
  `sdk::status::name(2)` is `not_bytes` and `name(3)` is `tagged` (both
  were `unknown`).
- featherweight: **Breaking** `fw --pause` without `--control SOCKET` is a
  usage error (exit 2): nothing could release the pause, so the run held
  until it was killed. So is `fw restore` of a checkpoint that restores a
  stopped Block (at a breakpoint or its own `stopped` return) without
  `--control`, and `--control` beside `fw restore --observe`. `fw shell`
  now runs its demo through a management store, wired to the shell at
  `/ctx/manage`, and `--verify-pages`/`--checkpoint-quota` apply to it
  and to any `--control` run.
- featherweight-runtime, browser host: `read iso/server` names every
  child `iso/meta` describes beneath it: `observe` (the observation path,
  spec 16) and `cancelled` join `requests` and `responses`, each with a
  description, on both hosts. Resolves spec 16 open question 17; the
  shared `iso-parity.jsonl` fixture is regenerated.
- featherweight-runtime: **Breaking** a split for a seek or an `until`
  checks only that the operations stamped below its point preceded it
  (spec 16, *Seek to a unit*): one stamped exactly at the point may follow
  the landing, since every budget is met at its first stopping point. It
  checked that every operation stamped at or before the point preceded it.
  `TranscriptEntry::stamp` is a `transcript::Stamp` (an integer, or a map
  for a Block with several units), and `TranscriptMode::SeekStamp` gains
  `unit` (`None`: the primary). `transcript::unit_horizon_in` and
  `declared_units` are new.
- browser host: **Breaking** an idle instance is woken, never polled. It
  polled every 20 ms while its wake set (or an armed watch) named its
  console or a granted store, since neither reached an instance driven on
  the page's thread; zaqaru's containers always wait on both.
  `ManagementOptions.console`'s provider is now handed a `wake` (`(key,
  wake) => …`), and **must pass it to the page's console as its nudge**
  (`new GuestConsole(browserConsole.attach(wake), …)`): a provider that
  ignores it (`attach(() => {})`, as every one did) still type-checks, but
  its instance is no longer woken by console input. A network watch posts
  its firing and wakes the instance, and a wakeup that comes while it is
  busy is kept for its next wait. `IdleWait.polled` is removed.
- browser host: **Breaking** a restored running Block goes live while its
  stop hold holds it, as natively: a fork restored running from a
  checkpoint captured stopped reconciles its network and arms its timers
  and watches at once (they wait for its release no more). Only the
  management hold, or a held restore's holds, keep a fork from going
  live.
- browser host: **Breaking** a stopped Block shut down outside an
  instance ends at its gate. `driveTurns` (a worker's or batch run's
  turn-driven Block) released a stop hold, and a pausing seek's landing,
  into one more turn when the Block was shut down; now it waits there for
  the shutdown and ends the Block where it stands, `Stopped`, code 0,
  with no further turn and no hand-off, as the reference runtime does
  (spec 16, *Driving*, *Shutdown*; `a_stopped_block_shut_down_ends_at_its_gate`).
  Spec 16 no longer lists it as a known divergence.

#### conformance: the split check reaches guests that never finish

- **`fw check split --until` (`SplitCheck::until`) checks a guest that
  never finishes.** The probe run went on to the guest's end whatever the
  horizon, so a server (every zaqaru image) timed out before anything was
  compared. Every run, the probe included, now stops held at the horizon
  (the probe takes no checkpoint there), and operations are compared up
  to it. Without a horizon, a probe that does not finish within the
  timeout is refused with the new `CheckError::Unfinished`, whose message
  names `--until` (exit 2), rather than a bare timeout. Spec 16, *The
  split check*, and the conformance README say so;
  `a_guest_that_never_finishes_is_checked_up_to_until` (the crate's and
  fw's tests) checks an endless counter.

#### featherweight-runtime and browser host: a held spawn can be stepped

- **A step of a Block not started yet runs its first turn.** A Block
  spawned `start: "held"` reads `created`, and `blocks/<b>/step` on it
  was `conflict` ("it has not started"), so a debugger had to set a
  breakpoint and release to reach a count. The step now runs the Block's
  first turn under the step's budget, its `woke` `{"reason": "start"}`,
  on both hosts (spec 16, *Controlling turns*;
  `a_step_of_a_held_spawn_runs_its_first_turn` and its browser twin). A
  peer whose run has not begun (started lazily, on its first call) is
  still `conflict`: nothing would take its step. A peer started by its
  caller's step steps from its own `start` turn.
- **A step that is the first turn after a running restore reads
  `restore`.** It read `step` on both hosts; natively the next ordinary
  turn then read `restore`, and in the browser `budget`. Both now give
  the step `restore` and the turn after it none.
- **A Block that fails to start before its driver runs reads `failed`.**
  natively it kept reading `created`, and a step of it waited under a
  hold nothing took; it is now ended in its instance's holds and refused
  a step (`conflict`), as is any Block whose run is not in progress.

#### fw: stopping under a supervisor, documented

- **The README says how a supervisor stops `fw`.** `fw` does not watch
  its parent: on Unix `cargo run` replaces itself with `fw`, so `timeout
  … cargo run …` signals `fw` directly; an `fw` outlives a supervisor
  whose signal never reaches it (an outer `timeout` does not reach the
  process group an inner `timeout` makes).
  A parent-death signal (`PR_SET_PDEATHSIG`) was not added: it would stop
  `fw` under `(fw run … &)` and `setsid`, and not reach that case.

#### fw: exporting checkpoints flushes the drive once, not twice per page

- **A checkpoint directory's pages and blobs are made durable by one
  barrier per export.** `fw run --checkpoints DIR` wrote every page and
  blob to a temporary file, fully synced it, hard-linked it to its name
  and fully synced its directory: on macOS, where a full sync is
  `F_FULLFSYNC`, two drive-cache flushes per 64 KiB page, about 140 s to
  export 1 GiB. Items are now written straight to their names (an item
  there already that verifies is kept; one that does not is replaced
  through a synced temporary file, as before) and made durable together
  before the first checkpoint file is published: one `syncfs` on Linux
  and Android (a full sync of every item and directory where it fails);
  on Apple platforms a plain `fsync` per item and directory, the single
  `F_FULLFSYNC` being the first checkpoint file's own full sync, before
  its link; elsewhere a full sync per item and of the directories. The
  platform primitives live in `checkpoints/sync.rs` (std and libc only,
  checked for Linux, Android, Windows and iOS on their own); the
  `syncfs` caveats (FUSE before Linux 5.14, kernels before 5.8, a
  collection on another filesystem) are documented. Checkpoint files are still
  synced and published with a no-replace hard link, so a checkpoint file
  is never durable before every item it names; a crash or a killed
  export can leave an item torn under its name, which every reader
  refuses by its hash. An export reads and verifies, on a few threads,
  only the items its own checkpoints name (keeping intact ones, replacing
  torn ones), never the directory's other items, so its cost follows
  what it exports; a torn file nothing it exports names stays a harmless
  orphan. On a 1 GiB checkpoint on macOS (APFS), `fw
  run --checkpoints` went from 137.8 s to 4.4 s (the export itself
  1.8 s); `featherweight/tests/checkpoint_cost.rs` measures it.

#### fw: a cold restore hashes each page once, on a few threads

- **A restore hashes each page once, on a few threads.** `fw restore`
  verified each page file against its name, then the management store
  hashed it again as it stored it, all on one thread. Items are now read
  and verified on up to eight threads and stored as verified: the runtime
  exports `VerifiedItem` (made only by hashing bytes to an item path) and
  `ManagementStore::put_verified`, which stores one without hashing it
  again and refuses exactly what a write of the bytes to that path
  refuses. `VerifiedItem::new` takes `impl Into<Arc<[u8]>>`, and the
  store keeps that very buffer: `fw` reads each item file straight into
  an `Arc<[u8]>`, so an import copies no page after reading it. The
  threads run from the async runtime's blocking pool (`spawn_blocking`),
  so `checkpoints::import` holds no runtime worker, and they stop at the
  first item that fails. A cold restore of 1 GiB went from 7.2 s to 0.7 s.

#### net: a read EOF leaves the readiness lens

- **A connection whose EOF the guest has read is no longer listed for
  reading by `tcp/ready`.** The level-triggered lens listed a connection
  for as long as it had something to read, its EOF included, so after a
  guest read EOF every `tcp/ready/wait` returned at once until it wrote
  `interest: "none"` — a busy loop by default. Now, once an `rx` answers
  EOF (empty), the read side lists nothing more; the write side still
  counts per the `interest`, writing `interest` works as before, and the
  connection's own `ready/read` still answers at EOF. Every provider (and
  the browser host's port) follows; `conformance::check_network`
  certifies that a guest that read EOF and waits on `tcp/ready/wait`
  parks. Spec 15 and the parity fixtures are updated.

#### net: reads and writes outside the profile are refused

- **Breaking — a read or write of a path the `structfs.network` profile
  does not serve is `InvalidArgument`**, on every provider
  (`MemoryNetwork`, `Switch` endpoints, `Edge`, `Policy`, `Union`,
  `Resume`) and the browser host's ports. Reads were absent and writes
  `NotFound`. A guest that read `tcp/ready/wait/{ms}` (not a template)
  got absent from every provider, read it as "nothing ready", and spun.
  Refused now:
  - a child of a node of a fixed shape (`structfs_net::FIXED_NODES`: the
    root, `tcp`, `udp`, the handle collections, a connection's `options`,
    `tcp/ready`, `udp/ready`, a connection, listener or socket, and
    `resolve/{name}`) that is neither a template nor one of the node's
    fields, which catches misspellings (`tcp/ready/waits`,
    `tcp/listeners/3/accpet`);
  - anything beneath a parking or consuming path (`tcp/ready/wait/100`,
    `tcp/listeners/3/accept/x`, `udp/sockets/3/recv/from`);
  - a path that starts a template without completing it
    (`tcp/conns/3/rx`, `tcp/conns/3/ready`).

  Absent stays the answer on served paths: beneath a field, beneath any
  other node (`tcp/ready/conns/9`, `tcp/conns/3/state`, `interfaces/x`),
  and for unknown or non-canonical ids. A write there is
  `PermissionDenied` (read-only), and `NotFound` is kept only for a write
  beneath an unknown handle. `structfs_net::unserved` is the rule.
  `meta` lists every template, not every path. `conformance::check_network`
  now certifies self-description (`check_self_description`): `meta`
  describes every template by key and by concrete path, with the
  `blocking`, `consuming` and `class` spec 15 declares (pinned in the
  suite), and reads and writes of paths derived as outside the profile
  (`conformance::outside_paths`) are refused. A unit test holds
  `TEMPLATES` to spec 15's path table.

#### core-store

- **Breaking — `Cascade` is an overlay mount.** `Cascade<A, B>` (a writable
  primary over a fallback, with an in-memory set of hidden fallback paths)
  is replaced by `Cascade<L>`: a live lower `Reader` that is never written,
  under a copy-on-write `Layer` the cascade holds. The layer is a tree of
  `LayerNode`s (`Set` for atomic values, `Delete` whiteouts, opaque or
  transparent `Map`s, and `Whiteouts` maps that only hold deletes) and is a
  value (`Layer::to_value`/`Layer::from_value`, a documented stable
  encoding, and serde). `Cascade::persisted(lower, store, at)` keeps it at
  a path in any store: restored from there, and written there by every
  write or `revert` that changes it before the cascade adopts it (a failed
  store write fails the call and leaves the cascade as it was; when the
  store may have taken it anyway, `Cascade::store_mut` reaches the store
  to `recover` it and `Cascade::reload` adopts what it holds), so overrides *and*
  deletes survive a restart, durably over a `BackedStore` with
  `Durability::Synced`. In 0.5.0 the hidden set was never persisted, and a
  deleted default came back when the cascade was rebuilt. A delete holds even beneath a parent the
  lower store lacks, so a path deleted before the lower store has it stays
  deleted once it does; such a delete still reads as `MemoryStore`'s (no
  parent appears). A whole-map write
  is opaque (keys the lower store gains beneath it later stay hidden), a
  deep write is transparent (they show), and a write through an atomic
  lower value (an array element) copies that value into the layer first.
  Lower links whose target the layer touches are inlined in merged
  listings. `Layer::apply` squashes a layer onto a snapshot,
  `Layer::write_to` commits it into a store, and `Cascade::revert` drops
  the layer's edits beneath a path (it returns `Result<bool, Error>`, since
  a persisted revert can fail). The detached impls over a
  `DetachedShared` fallback are gone; wrap the cascade in `Shared` for
  detached access (`DetachedShared` itself stays).

  ```rust
  // 0.5.0: writes went to a primary store; deletes lived in memory only.
  let mut config = Cascade::new(MemoryStore::new(), defaults);
  config.write(&path!("font"), Record::parsed(Value::Null))?;
  let (overrides, defaults) = config.into_inner();

  // Now: the layer holds sets and deletes, and persists in a store.
  let saved = BackedStore::open(
      JsonFileBacking::new("overrides.json").with_durability(Durability::Synced),
  )?;
  let mut config = Cascade::persisted(defaults, saved, path!("layers/config"))?;
  config.write(&path!("font"), Record::parsed(Value::Null))?; // synced first
  ```

  A primary store holding existing overrides migrates by writing each of
  its leaf values through the new cascade at its path; writing a whole map
  would be opaque and hide the defaults beneath it.

#### json_store

- **Breaking —** a `LogStore` tail cursor past the end is `Conflict` (was
  clamped to `next = len`).
- `JsonFileBacking` saves keep the replaced file's permissions (were reset
  to the temp file's `0600`) and rewrite a symlink's target instead of
  replacing the link with a regular file. `JsonlFileBacking` writes each
  record with its newline in one write, and under `Synced` syncs the
  parent directory once per instance and on file creation instead of on
  every append.

#### service

- **Breaking — stream reads.** `StreamReadiness`'s `eof` stays unset after a
  reset. A `StreamStore`'s write-only `tx` and `shutdown` read as their
  action schema.
- **Breaking —** an `OwnedTail` cursor before the retained range or past its
  end is `Conflict` in both `acknowledge` and bounded reads (was
  `InvalidArgument`; it depends on the tail's state); a zero-item page stays
  `InvalidArgument`.
- **Breaking —** `handles::conformance::check_handle_conventions` and
  `check_handle_conventions_at` also run `check_listing`, so a store whose
  `outstanding` listing omits a live handle, keeps a released one, or links
  one by a Reference that does not read back now fails the suite.

#### state

- **Breaking — reads.** A page kind the handle does not serve
  (`changes/{n}` on a snapshot handle, `snapshot/{n}` on a watch) reads as
  absent (was `PermissionDenied`). An empty batch and a zero-item page
  are `Fault::Invalid` (were
  `Fault::ResourceLimit`). Reads of a `Session`'s or `OperationHandle`'s
  write-only controls (`input`, `processed`, `presented`, `release`;
  `cancel`, `release`) return their action schema, `status` navigates, and
  unknown paths read as absent (all were `PermissionDenied`).

#### http

- **Breaking — `HttpClientStore` paths, bodies and default headers.** A
  read of a non-JSON body returns its text as a string (was Null). Store
  path components name URL segments by key (`PathComponent::key_of`,
  percent-encoded): `items.json` is reached through its encoded component
  (was sent as the literal `_N_…` spelling); a spelling of no name, `.`,
  `..` or a name holding a separator is `InvalidArgument`. Default headers
  match request headers ignoring case (`with_default_header` too): a
  request's `authorization` overrides a default `Authorization`.
- **Breaking — one header, one spelling, in every executor.**
  `HttpRequest::prepare`, the request builder every executor shares (the
  sync and background brokers, `HttpClientStore` and the streaming
  executor), refuses a request naming one header twice in different cases
  (`Accept` and `accept`) with `InvalidArgument` (the new
  `Error::DuplicateHeader`); it sent one of them, chosen by hash order.
- **Breaking —** `SseFramer::finish` returns no frames: an event the stream
  ended inside (no terminating blank line) is discarded instead of
  dispatched, and a stream ending partway into a BOM no longer yields
  `InvalidUtf8`.

#### sys

- **Breaking — rooted `proc/self`.** `ProcStore::rooted(env)` now also
  serves args `[]` and no `exe` (cwd was already `/`), so no host path
  leaks through `proc/self`.
- **Breaking — fs handles check their mode and keep their cursor.** A
  write to a `read` handle is `PermissionDenied` and an `at/{offset}` write
  to an `append` handle is `Conflict` (O_APPEND would silently append it),
  both before any I/O; a handle read that fails (`ResourceLimit`, invalid
  UTF-8) leaves the cursor where it was.
- **Breaking —** fs `handles/{id}/close` reads as its schema (was
  `PermissionDenied`).

#### net

- **Breaking — policy links and held connections.** `Policy` links match a
  name by `host_key` in route and resolve (`DB.:5432` reaches the link
  `db`; was the exact written name), and linking a name replaces any link
  that compares equal to it. A policy-held connection reads paths beneath
  `ready` other than `ready/{read,write,both}` as absent (was its `Failed`
  answer, or parked while resolving). An option write to a failed
  connection is `Conflict`.
- **Breaking — address classes and templates.** Only `3fff::/20` classes as
  documentation (was all of `3ff0::/12`), so wildcard and name rules admit
  global addresses such as `3ffe::1`. A `{name}` template component matches
  descriptor field names except where it ends the template, so
  `resolve/type/ready` has a descriptor and is watchable.

#### Featherweight

- **Breaking —** featherweight-runtime: a spawn request whose `grants` is
  not a map, or holds a value that is not a string, is `InvalidArgument`
  (the field or value was ignored and the child spawned with the import
  unbound). Absent or Null grants still mean none.
- **Breaking —** featherweight-runtime: `server/responses/{token}`,
  `server/cancelled/{token}` and `Namespace::request_cancellation` take a
  token only as its canonical decimal; `01` is `InvalidArgument` (it
  addressed request 1). The browser host's response write matches.
- **Breaking —** featherweight-runtime: `iso/stdio/stdout` and `stderr`
  print a non-string value as its canonical JSON (was Rust `Debug`, such as
  `Integer(5)`), as does `StderrLog` for log messages; strings print as
  themselves. The browser host prints the same (was `String(value)`).
- **Breaking —** featherweight-wasi: `path_open` refuses a path segment
  that is a byte-stream operation word (`append`, `at`, `closed`, `len`;
  `RESERVED_NAMES`) with `ENOTCAPABLE`. It passed them through, so
  `logs/append` with create appended to a new file `logs` instead.
- **Breaking —** `fw --replay` with `-p` or `--allow-connect` is a usage
  error (the replayed network is unmounted).
- **Breaking —** `fw` refuses two blocks whose keys map to one transcript
  file (`a b` and `a_b`, or `Web` and `web`, compared case-insensitively)
  with a `Conflict` naming both; their logs interleaved in one file.
- **Breaking —** `fw --allow-connect` judges a network inside an
  IPv4-embedding IPv6 range (`::ffff:0:0/96`, NAT64, compatible, 6to4) by
  the IPv4 network it embeds, so `[::ffff:127.0.0.0/104]:*` and its other
  spellings are refused as loopback, like `127.0.0.0/8` (they were
  accepted and could admit nothing).
- **Breaking —** featherweight-runtime: an `iso/` path the surface does
  not serve is refused, not absent. A read, write or watch beneath a
  section the runtime does not serve (`iso/net/events`), or inside a
  fixed-shape section off its `meta` templates (`iso/console/stderr`,
  `iso/time/never`), fails with `NoRoute` (`no_route`, status -1, carrying
  the whole path); reads answered absent, so a guest probing for a
  capability, or reading a renamed path, could not tell "unserved" from
  "nothing yet". An ungranted `iso/proc` is `PermissionDenied` for reads
  and watches, as its writes already were. The open sections (`env`,
  `timers`, `watches`, a granted `proc`) still answer absent for a name
  they do not hold. The browser host's `/iso` surface answers the same,
  and the shared parity fixture pins it (spec 04, *Routing*). Recordings
  made before this change replay unchanged, absent answers included; the
  new answer appears only live, as past a `--seek` horizon.
- featherweight-runtime docs: spec 04 says where a JSON Block's
  `iso/random/bytes/{n}` codec error arises. A Block declaring
  `application/json` gets the `unsupported_value` codec error (status -9)
  spec 04 names; this is unchanged, and an end-to-end test holds the
  runtime to it, recorded and replayed. The binding raises it while
  encoding the surface's answer, so a transcript records that read as
  `found` with the bytes, which had read as the runtime contradicting the
  spec.
- browser host: `iso/server/cancelled/{token}` is served as natively
  (false while the request is queued or delivered and unanswered, true
  otherwise; a non-canonical token is `InvalidArgument`), and
  `self/last_error` is served and absent. Both were `no_route` under the
  `iso` routing rule (and absent before it), so a guest's cancellation
  checks depended on the host. The iso parity fixture covers both.
- featherweight-runtime and browser host: `iso/timers/{id}` reads as its
  `iso/timers` listing value ("armed: write Null to cancel") while the
  timer is pending, and absent once fired or cancelled, or at a
  non-canonical id; its `meta` descriptor says readable. It read absent
  while the listing named it, which broke read consistency. Both hosts'
  read-consistency walks now cover `timers`.
- featherweight-runtime and browser host: cancel wins exactly. Cancelling
  a timer or watch after it fired, while its event is still queued,
  withdraws the event and refunds its reservation; the event used to be
  delivered anyway. A seek's prefix reduction drops a timer at its
  cancel and credits a fired event to the shortest same-tagged timer.
  With the old behaviour it credited the cancelled timer's event to a
  pending sibling and lost that sibling on re-arm.
- browser host: mailbox order and shutdown match native. The page stamps
  each event it sends (`channel.ts`, on a clock both threads share). A
  timer or timed watch that fell due before an event was sent is
  delivered ahead of it, and one that fell due after comes after it; it
  used to jump ahead of everything waiting. Once the shutdown is
  delivered, nothing armed fires and every later read answers null at
  once. Before, timers due after it were delivered and reads parked.
  `server/cancelled/{token}` takes any u64 token, as natively (it
  refused 10^15 and above), and a timer span past u64::MAX is refused.
  A timed watch past its deadline has fired, so it leaves the
  `iso/watches` listing and its `watches/{id}` read, as natively; a cancel
  still withdraws its event. A routed watch's firing held behind an
  earlier timer is withdrawn by a
  cancel too. The iso parity op list gains set-up ops covering this
  order: `enqueue` sends a request, and `settle` waits until the armed
  timers have fired. Waiting for that state, not for a span of wall
  time, keeps both hosts deterministic when a thread wakes late.
- browser host: mailbox timers (`iso/timers`) are served as natively. A
  `{ms, tag}` write arms one and answers `iso/timers/{id}`, and it fires
  `{"op": "timer", tag}` into the mailbox after `ms`. `iso/timers` lists
  the pending ones, a Null write to `timers/{id}` cancels (idempotent; a
  canonical id only), and the refusals carry the native messages. Under
  simulation (the new `IsoStoreOptions.simulated`), timers and watches are
  refused as `Conflict`. A seek re-arms the timers its prefix left, as it
  does watches. `PrefixArms` also reads `server/requests/pending` drains,
  and ids continue past every id the prefix minted. Before this, an arm
  was refused as not writable, so a guest that armed a timer behaved
  differently on the two hosts.
- featherweight-runtime and browser host: lens nodes. A path beneath
  `self/args`, `self/interface`, `capabilities`, `execution/budget` or
  `meta` reads that node's key or index (`iso/self/args/0`,
  `iso/self/interface/x`); a key the node does not hold reads absent.
  Under the `iso` routing rule these paths were `no_route`, though the
  parent lists them, which broke read consistency. A path beneath a
  scalar, parking or consuming template stays `no_route`. A test runs
  core-store's `check_read_consistency` over the surface's value lenses.

### Fixed

- featherweight-runtime, featherweight-browser-host: a held Block idle on
  a time wake could not be stepped forward: time stands still while held,
  so a step found nothing due and returned `idle` with a clock-following
  unit (zaqaru's `board_ps`) unmoved. A step of an idle Block now begins
  with the wakes due, and under `Seeded` first moves the Block's clock to
  its earliest time wake, as its idle wait would (a `time` breakpoint
  before it stops the Block there, with no turn); its `woke` reads
  `{"reason": "step"}` plus the wakes that fired. Under `Live`, and under
  `Simulation` (whose clocks move together, only at the scheduler's
  passages), no clock is moved. Cross-host fixtures
  (`turns-step-watch-recorded.jsonl`, `turns-step-deadline-recorded.jsonl`,
  the `turn-clocker` guest) pin a step to a watch wake, a step to a
  deadline and a step stopped by a `time` breakpoint, recorded byte for
  byte the same on both hosts. `time` stays no step budget; spec 16
  (*Stepping an idle Block*, open question 21) says why, and its
  `board_ms` step example now says what one step does.
- featherweight-runtime: in-place observation of an instance never
  captured paid a full image hash at every pause (about 3 s for zaqaru's
  688 MiB), because each rollback base was dropped when the Block ran on
  and the next started from nothing. The last base is now kept until the
  next is taken (or a capture drops it), and the next is incremental
  against it. Measured on a held 1 GiB instance never captured
  (`observation_cost_never_captured`, release): 2.2–5.1 s per observation
  before, 2.8 s for the first and 20–24 ms for each later one after. A
  new driver counter, `observation_base_pages_hashed`, counts the pages
  the bases hashed. The kept base holds up to a whole image in the page
  store, against its quota, while the Block runs; when the next base or a
  capture does not fit the quota beside it, it is dropped and the base or
  capture taken again (a failed base's pages go with it).
- featherweight-runtime, featherweight-browser-host: a failed Block was
  invisible through the management store: its `blocks/<b>/turn` read
  `status: "finished"`, with no reason, and its instance `{state: "failed", code: 1}`; the message
  was reachable only from Rust (`BlockView::last_error`). Its `turn` now
  reads `status: "failed"` with `error: {kind, message}` (the store
  error's label, else `other`), and the instance's handle the same
  `error` when its public Block failed, on both hosts (spec 16,
  *Controlling turns*). A Block shut down still reads `finished`.
- featherweight-runtime, fw: a declared `memory.max` above the memory
  ceiling is still refused (a guest may rely on growing to what it
  declares, so capping it would move the failure to a later
  `memory.grow`), but the `resource_limit` error now names the ceiling
  that admits it, in no host's terms (`adapter::refused_need` finds the
  need in it), and fw adds the flag: `pass --memory-limit 4G or more, or
  omit --memory-limit`, noting that the flag is also the undeclared
  grant. fw's README says a declaring block needs no `--memory-limit`,
  and that one passed must be at least its `memory.max`.
- featherweight-runtime, featherweight-component: a module whose data
  segments hold more than about 10 MB could not load on macOS (`wasm trap:
  all fuel consumed by WebAssembly` at `instantiate`). Without a
  copy-on-write memory image (macOS has no memfd for a module compiled in
  memory) Wasmtime copies active segments in a startup function that
  charges about one unit of fuel per byte, and the loader instantiated
  under the manifest's 10 million. The data copy now has its own
  allowance, `adapter::instantiation_fuel(binary)` (what Wasmtime copies,
  from the module's data segments, plus slack; new
  `adapter::begin_instantiation`/`end_instantiation`), at load and in
  every run, restore and fork, in the core binding and the component
  adapter. What instantiation spends beyond it, the module's `start`
  function, is charged to the manifest's fuel at load and to the run's
  fuel in a run, and counted, so a spinning `start` stops at a cap. The
  data copy no longer counts against a run's fuel on any platform; a
  module with a `start` function can still count differently by up to
  the allowance, which is free `start` work where the data is mapped from
  a copy-on-write image (Linux) and spent on the copy where it is copied
  (macOS).
- featherweight-runtime: a held instance shut down could still run one
  ordinary turn of a Block that had just passed its gate's held-shutdown
  check (back from an observation turn, say) when the shutdown was
  requested, or had the holds end, later in the same pass: the gate's
  shutdown wake, and the holds' own gate once the holds had ended,
  released it into a turn. Both now decide under the holds' lock (the
  holds' gate answers `Ended` for an instance held when it was shut
  down), so the Block ends at its gate wherever the shutdown lands.
- featherweight (`fw`): a control socket's staging directory name came
  from a process-wide counter read on every try, so binds on other
  threads could make one skip the only free name of the 100 and fail
  "File exists". The counter now picks only where a bind starts, and
  each bind tries every name once.
- featherweight-runtime: a breakpoint hit was readable at its boundary
  (the Block's `turn` showing `held`, `hit`, the new stamp and status)
  before the boundary's `turns` count and `wake` set were reported, so a
  reader could see the previous turn's count and wake set beside the hold,
  and a moment later the boundary's own: a turn that seemed to run while
  held. The hit now records the count and wake set with the stamp, under
  the same lock, before the stop hold is visible.
- browser host: a Seeded idle Block's wait judged a `time` breakpoint and
  its own deadline on two readings of the clock, so a thread stalled
  between them (a loaded machine) found the breakpoint not yet reached and
  then the deadline past: the Block was woken at its deadline and held
  there, its clock past the breakpoint. One poll now judges both at one
  reading (`turns.test.ts` stalls a poll between them).
- featherweight (`fw`): the network grant refused every fork made in the
  run that took the checkpoint (`block 'c#2' was not among the blocks the
  network grant was checked for`), so `write instances {"from": …}` of an
  assembly importing `$net` failed through `--control`, `fw shell` and
  any embedder using `NetworkGrant::import`. A later instance's Blocks
  are now looked up by path without the `#n` count; each instance's
  endpoints are scoped on the switch by the runtime's instance identity
  (the new `instanced_host_store_in` and `ImportInstance`, below), so one
  instance's Blocks share a scope whatever their keys' counts, its views
  observed by each block's key from the top assembly (`web#2`); and only
  the first instance publishes, so a
  running fork's listeners stay on its own scope and never contend for
  the original's host ports — also once the original has ended, and for
  a definition spawned again, which now publishes nothing rather than
  being refused (spec 16, *Restoring*, *Networked forks and published
  ports*). zaqaru prototype report, problem 2.
- featherweight (`fw`): a `--control` run's management store read no
  transcripts, so a restore with `replay` and `until` was refused
  (`permission_denied`) from outside `fw`. An `fw run`'s store now reads
  its own `--record`, `--seek` or `--replay` DIR, and the new
  `--transcripts DIR` names a recording (`fw restore` reads only the one
  it names; a usage error where nothing can issue a restore), by
  transcript key, read only and as far as it has been written (a line
  still being written left out; a point past it is `conflict` until the
  run writes it). zaqaru prototype report, problem 3.
- **Breaking —** featherweight-runtime, featherweight: a checkpoint
  holding a network provider's state could not be restored beside
  `network::unmounted()`, held or not (`the checkpoint holds the state of
  the resumable mount 'services/network', which the restored namespace
  does not wire`), so a host with no live network could not inspect it.
  `unmounted()` is now a resumable mount over a `Resume` handle table no
  live network backs: it takes the state back, and a restore's `replay`
  shows it what the replayed stretch opens and closes, so the fork's
  checkpoints hold the handles its guest believes in. The new
  `SeekResume::goes_live` (default `true`) lets it say it cannot go live:
  the fork restores held, is listed in the new `<inst>/inert`, and can be
  observed, stepped (its network operations `permission_denied`) and
  checkpointed; `paused false` is `conflict` naming the mount (other
  releases leave it held), and a `running` restore is that `conflict`
  before anything registers, its keys not consumed (spec 16,
  *Restoring*). Under `fw --replay` its denials now read `the network is
  not mounted (a replay, or a host that only inspects checkpoints)`.
  zaqaru prototype report, problem 5.
- featherweight-runtime: a `time` `until` restored from a checkpoint
  taken with a clock advance pending counted that advance twice when
  judging whether its point lies inside the idle stretch that follows (the
  restored clock holds it, and the first replayed line carries it again),
  so it could land inside a stretch the recorded run had already left:
  two checkpoints of one run landed the same `until` at different states.
  The stretch's advance is now taken less the credit the replay has not
  yet absorbed.
- featherweight-runtime: a restore's `until` with an operation horizon
  judged the replayed prefix's writes by handle without the checkpoint's
  `instance`, so it refused a write on the recording instance that spec
  16 *Sinks* counts as the Block's own (a `{"stamp": n}` horizon accepted
  it). Both horizons now judge the prefix as the recording instance's.
- featherweight-runtime: under `Seeded` and `Simulation`, a fork's `turn`
  read `time` 0 until its Block's driver had applied the checkpoint, so a
  read (or a `time` breakpoint judged) straight after the restore answered
  saw the wrong instant. It now reads the checkpoint's instant from the
  moment the restore answers.
- featherweight-runtime: a seek's or a restore's `until` landing was
  reported (its `turn` reading the stamp there) while the Block still
  counted as replaying, so a capture or `paused true` ordered by whoever
  saw it could be refused `conflict` ("is being replayed"). The Block now
  stops counting as replaying before the boundary where its replay ends
  is reported — at a turn boundary, inside a split turn, and in `time`
  inside an idle stretch.
- featherweight-runtime: a pausing seek (or a held restore's `until`) that
  lands after a replayed idle return holds the wake set the prefix left,
  its `iso/time/after/{ms}` instants fixed from the fast-forwarded clock:
  its `turn` reads it and a checkpoint there holds it. It was installed only
  at the handoff, with instants fixed from the clock before the replay.
- featherweight-runtime: a seek, or a restore's `until`, past a Block's
  write to its own instance's management store (`instances/self/…`, or,
  for a restore, `instances/outstanding/<id>/…` naming the handle of the
  instance its checkpoint was taken of) is no longer refused as a write to
  a peer: such a write is a sink's (spec 16, *Sinks*), so the live world
  misses nothing at the handoff. A write by any other handle — a seek
  knows no recording instance — stays a peer's, whatever holds that id
  now.
- featherweight-runtime: a checkpoint of a held fork that had not gone live
  lost the timers, watches and unread events it was restored with (they
  wait to be armed until it goes live, and the capture read only the
  armed ones), and so did a pausing seek's capture at its landing. They
  are now captured as armed, the waiting unread events first in mailbox
  order, so a fork of that checkpoint behaves as the first fork did. A
  restore also takes its restored timer and watch ids at once, so one
  armed by a step before the fork goes live cannot reuse them, and a
  step's cancel of a timer or watch still waiting to be armed cancels it
  (before, it acknowledged the cancel and the timer fired anyway).
- **fw: the "stopping" line is never lost at exit.** A stopping signal's
  line (`fw: SIGTERM: stopping, …`) is written by a logger thread after
  the blocks' output, and a run the stop ended could exit before that
  thread wrote it (seen on Linux). The line is now counted before the
  stop reaches the run, and `fw` waits for it (at most 3 s) before it
  exits.
- **featherweight-guest: the binding's imports and exports exist only on
  wasm32.** Natively the SDK declared its `structfs` imports as plain
  `read` and `write`, which linked to the C library's (newer rustc rejects
  the declaration: `invalid_runtime_symbol_definitions`), and
  exported unmangled `block_alloc`, `manifest` and `run`, so a native
  `--all-features --all-targets` build linked the reference guest's
  `manifest`/`run` beside the `kernel` example's (`rust-lld: duplicate
  symbol`). A native build now keeps the API with no unmangled exports,
  and `read_typed`/`write_typed` refuse every operation with
  `PERMISSION_DENIED` ("no Isotope host"). wasm32 builds are unchanged.

- **fw: re-exporting a captured checkpoint into its directory no longer
  fails as "another checkpoint".** `featherweight::checkpoints::export`
  compared a checkpoint file already under the id with the store's value
  by Rust equality, and a captured value's `Unsigned` fields read back
  from Value JSON as `Integer`; a second export of the same store, or a
  retry after one that failed partway, refused the identical file. It now
  compares by Value v1 equality (`Value::semantic_eq`).

- **Breaking — featherweight-runtime: a `Seeded` idle waits in wall time
  for its time wakes, and clock advances ride on operation lines** (spec
  16, *Turns Under Determinism*, *Clock advances*). Under `Seeded` a
  turn-driven Block's wake-set `deadline` and `iso/time/after/{ms}`
  watches are time wakes on its virtual clock: an input already ready
  wakes it at once with no advance; otherwise it waits in wall time for
  at most the span to the earliest time wake, then advances the clock to
  the first whole tick at or after that instant (a wait that lasted the
  span fires the time wake even if an input ended it), or, when an input
  wakes it sooner, by the wall time waited (in whole ticks, below the
  instant). The deadline used to
  complete at once, so a Block that always set one spun through virtual
  time; a `time/after` watch used to sleep in wall time and leave the
  clock behind. `iso/watches` arms and `iso/timers` are unchanged (wall
  time, no advance). A seek into a `Seeded` run landed with its clock
  behind the straight run's whenever an idle turn's wake-set deadline had
  advanced it, because nothing recorded that advance; and under
  `Simulation` each `{"op": "clock"}` record ended the repeat line in
  progress, so an idle loop that passed time never compressed. Both
  advances are now recorded as `advance_ns` on the Block's next operation
  line (an entry, a turn or turned line; `TranscriptEntry::advance_ns`),
  part of its repeat-line identity: a seek adds each line's advance once
  per operation it answers, a replay ignores it, and an idle loop that
  passes the same time every round is one repeat line. Recordings no
  longer write clock records; transcripts holding them still replay and
  seek as before, on both hosts (the browser host's preamble profile now
  counts both forms, and both hosts refuse an `advance_ns` that is not a
  u64). Idle turns compress only on an unchanged relative wake set with
  no clock read in the idle turn.
- core-store: `PathTrie::remove` left emptied nodes behind, so overlay
  mount/unmount and redirect churn grew the route trie for good; it prunes
  them.
- core-store: `OverlayStore` accepted a mount or redirect at a `_N_`
  component that spells no key (`_N_x`), routed but never listed in its
  parent; `MountStore` accepted such names (`a/_N_x`) and spellings of
  non-normalized names (`ctx/mounts/` + the spelling of `a//b`), which
  mounted `a/b` at an address that then read as nothing. All are
  `InvalidArgument`.
- core-store: `OverlayStore::read_children` and `read_children_page` at a
  path with routes beneath did a full routed read (cloning a root-mounted
  store's whole tree) and projected names from it; they merge the routed
  store's own names with the routes' presence instead, reading values
  only for a listing of ids (which may be an array).
- core-store: `Rooted` passed References in read values through unrebased,
  so links the inner store minted dangled through it and showed its root;
  they are rebased onto the root, and a read holding a link outside the
  root is `PermissionDenied`, like an escaping write result.
- path-macro: a literal forwarded to `path!` through a `macro_rules!`
  `$x:expr` fragment was type-checked as a `PathComponent` expression and
  failed to compile; it is validated as a literal.
- service: a fault's expiry was stamped before taking the handle table
  lock, so concurrent faults could enter the table out of expiry order and
  one stay readable past `max_age`; it is stamped under the lock.
- service: `check_mint_returns_handle_path` and `check_overwrite_conflicts`
  left their handles live, so a store with a small handle budget failed a
  later check with a misattributed `Overloaded`; every conformance check
  releases what it opens.
- net: `Conn::set_option` released the state lock between reading the
  control and recording the value, so a connect completing in between
  applied the old value; it applies and records under one hold.
- net: a view's reserved drain and linger places skipped `Edge`'s
  process-wide close caps, so the total grew past `DRAINING_CAP` and
  `LINGERING_CAP` with the number of views; the caps count every place.
  A drain that gives up with bytes unsent resets the
  peer instead of sending a FIN. A connect's options at their defaults are
  no longer applied (pinning `SO_RCVBUF`/`SO_SNDBUF` turned off kernel
  autotuning). `connect_timeout` and `resolve_timeout` are each one
  deadline (were per address, and up to twice for a lookup).
- net: `Union` left a pair's late-opening second half open when the id was
  closed or released during the open (the open is now `Cancelled` and the
  half closed); its observed closed total counted a pair twice; its reply
  routing evicted the lexicographically smallest datagram source instead
  of the least recent of the last 64. `Resume` counts the handles it
  closes or forgets on release.
- repl: command paths resolve `.` and `..` anywhere (`cd ../..`,
  `read ./x`, `a/../b` were refused), and the paths docs say a slash-less
  path is relative, not the same path. Help links, search results and
  `help <topic>` reach topics under `meta/` or `search/` at their spelled
  address instead of the help lenses (`help_store::topic_address`). `help`
  lists the default mounts its context made, describing a confined REPL's
  `/ctx/sys` as rooted. `ConfinedReplStoreFactory` matches every mount type
  exhaustively, so a new type cannot fall through unconfined.
- structfs facade: `net` re-exports `RedirectPolicy` and (with
  `net-blocking`) `BrokerLimits`, and `os` re-exports `confine_path`; the
  facade's own constructors take or return them.
- featherweight-runtime: while recording, a path an opted-in mount's meta
  lens left undescribed was asked about again on every operation, doubling
  the store's load; `MetaLens` remembers such paths (up to 1024 per mount)
  and permanent refusals.
- featherweight-runtime: a `stdio/stdout` write through a bounded output
  (`HostStdio`, `ScriptedStdio`) parked the Tokio worker polling the block,
  beyond shutdown and deadlines; it waits on the block's task
  (`ConsoleOutput::write_parked`), cancellable with the block.
- featherweight-runtime: timers reserved their mailbox event by the bare
  tag; they reserve the `{op: timer, tag}` envelope the block reads, so the
  event budget's byte accounting covers it.
- browser host: a grant refused for a link or reserved name left its switch
  endpoint registered, so a corrected grant for the same block failed with
  "the switch already has an endpoint"; reserved names are checked first
  and a refused link drops the endpoint.

#### featherweight (`fw`): signals stop the assembly gracefully

- **Breaking —** SIGTERM, SIGINT and SIGHUP now request a graceful assembly shutdown:
  every block reads `iso/shutdown/requested` true, and `fw` exits with the
  public block's exit code (what it wrote to `iso/shutdown/complete`).
  Before, `fw` flushed, cooked the terminal and died of the signal without
  asking the assembly to stop, so a guest never saw the request. Repeated
  signals do not escalate — a supervisor resending SIGTERM no longer risks
  a kill — and only log how long the stop has left. The new
  `--stop-timeout SECS` (default 10, as for `docker stop`) is the only
  escalation: past it the assembly is shut down immediately and `fw` dies
  of the signal; should the run not exit within 5 s of that, a watchdog
  ends the process (it stands down once the run has finished). A timeout
  too large for a deadline means none. SIGQUIT still ends `fw` at once,
  and `fw`'s diagnostics never panic on a closed or vanished stderr, so
  the signal thread keeps serving signals. Output is flushed and the
  terminal cooked on every path; signals ignored at startup stay
  ignored. When the public block ends just before the deadline, the rest
  of the assembly still gets at least 1 s to shut down.
- A graceful shutdown request ends a block's input (spec 09): what is
  queued is still delivered — a partial line as a last line, without its
  newline — and then the end is latched for good: `stdio/stdin` answers
  null, `console/rx/{max}` empty (instead of absent) and `console/ready`
  `{eof: true}`, whatever arrives later. A read waiting for input when
  the request comes ends so, which lets the demo shell, waiting for a
  line, exit 0 at once on Ctrl-C or SIGTERM. An immediate shutdown still
  fails a waiting read as `cancelled`. A block that parks elsewhere and
  never looks at the request ends at the stop timeout.

#### featherweight (`fw`): `fw run`'s public block prints by default

- The public block of the assembly `fw run` runs now gets the host's
  stdio (`stdio: host`) when its definition leaves `stdio` out. With the
  runtime's `null` default, a one-block assembly whose block wrote
  `iso/console/tx` or `iso/stdio/stdout` printed nothing and exited 0.
  An explicit `stdio: "null"` is honoured; other blocks, `fw shell`, a
  public block that is a nested assembly, and the runtime library's own
  `null` default are unchanged. Such a block now also reads `fw`'s real
  stdin rather than EOF.

#### Isotope spec 11 (block_alloc alignment, the manifest's ret record)

- **`block_alloc(8)` is 8-aligned, and the `manifest` ret record is the
  host's to provide and the guest's to fill.** Spec 11 said nothing about
  alignment, while both reference hosts pass `block_alloc(8)` to
  `manifest` as a 4-aligned ret record; and its prose had the host fill
  every ret record, while `manifest` has the guest fill it. The binding
  now requires `block_alloc(8)` to return an 8-aligned pointer (hosts rely
  on nothing else; payloads are copied byte-wise, and other buffers need
  only byte alignment) and states who provides and fills each record.
  `featherweight-guest`'s `block_alloc` allocated everything with
  alignment 1 (8 only by its allocator's habit); it now allocates 8-byte
  requests with alignment 8, and other buffers as before, so received
  payloads still become their `Vec<u8>` without a copy.

#### Featherweight (raw records)

- **A namespace decodes raw records.** `Namespace::write` with
  `Record::raw(bytes, application/cbor)` failed with
  `UnsupportedFormat(application/cbor)` on `iso/` paths, although the
  standard transports read CBOR. The namespace now decodes a raw record in
  the format it names with `MultiCodec::standard()` (JSON, CBOR,
  FlexBuffers, tagged Value JSON) before the transcript or any store sees
  it. Another format is `UnsupportedFormat` naming it; bytes that do not
  decode are the codec's decode error.

#### Featherweight (declared memory)

- **A block declares its linear memory.** A manifest may declare
  `"memory": {"max": BYTES}` (spec 11, *Declared memory*). Both bindings
  admit it at preparation — a need above the ceiling refuses
  instantiation with a typed `resource_limit` error naming both numbers —
  and cap the block's memories at it. Without an explicit limit
  (`CoreWasmEngine::new`, `ComponentEngine::new`, bare `fw`) a declared
  need is admitted up to 4 GiB and an undeclared block keeps 64 MiB, so a
  block whose initial memory exceeds 64 MiB (a container) starts under
  `fw`'s defaults once it declares its need, beside small blocks that keep
  64 MiB. An explicit limit (`with_limits`, `fw --memory-limit`) keeps its
  0.5 meaning — every undeclared block's limit — and is also the ceiling
  for declared needs, so every 0.5 command line runs as before;
  `with_memory_budget` (both engines) sets the ceiling and the grant
  apart. `memory.max` is the block's total: a component's core memories
  share it (`adapter::BlockLimiter` sums them). Initial memory above what
  the block is admitted (a component's memories summed, as measured) is
  refused at preparation, typed and naming both numbers, rather than
  failing at instantiation; manifest inspection runs under the initial
  memory plus the undeclared grant, not the ceiling, and its failures
  keep their cause; a component whose memories each fit the ceiling but
  together exceed it gets the same typed refusal
  (`BlockLimiter::refusal`). `ExecutionPolicy::with_memory_bytes` only tightens: it is the
  run's ceiling for a declared need and caps an undeclared block's grant.
  `CoreWasmBlock::declared_memory` reports the declaration;
  `adapter::declared_memory`, `adapter::MemoryBudget`,
  `adapter::InitialMemory` and `adapter::BlockLimiter` (with
  `for_manifest`, for drivers) are the shared rule for adapters. The
  browser host's `instantiate` admits a declared need against its
  `memoryCeiling` (4 GiB by default) and the guest's initial memory.

#### Spec 11: a null `block_alloc`

- **A `block_alloc` that returns 0 traps the call.** Both reference hosts
  wrote a payload through a null `block_alloc` (overwriting guest bytes
  from address 0), and the Rust SDK would then build a `Vec` from null.
  Spec 11 now says a guest that cannot allocate traps, and a host traps the
  call (or fails `manifest`) on a 0. The native and browser hosts do; the
  browser host also reads addresses as unsigned. `featherweight-guest`'s
  `block_alloc` aborts on allocation failure, and its `take` refuses a null
  buffer.

## 0.5.0 — published

0.5 is a breaking release guided by the
[2026-09-17 code audit](docs/code-audit-2026-09-17.md). The
[migration guide](docs/migration-0.5.md) has before/after tables for every
breaking change below.

Every workspace crate was published at 0.5.0 and `namecode` at 0.2.0, as
verified against the registry on 2026-11-30 (see
[registry status](docs/release-status.md)). Two crates are retired at
their published 0.4.0: `structfs-handles` and
`structfs-profiles` (see *service* and *state* under Changed).

Entries are grouped by crate in the same order in every section: core-store,
ll-store and the path crates, serde-store, json_store, service, state, http,
sys, net, repl, the `structfs` facade, Featherweight (runtime, component, wasi,
guest, `fw`), the browser host, the Isotope spec and wire, namecode, and
tooling. In *Changed*, **Breaking** marks changes that need caller edits or
change observable behaviour.

### Added

- core-store: `Error::InvalidArgument` for caller mistakes, distinct from
  `Conflict` (state conflicts) and `ResourceLimit` (capacity).
- core-store: read-consistency certification.
  `conformance::check_read_consistency(store, root, max_depth)` (and
  `check_read_consistency_with` + `ReadConsistency` for a read budget, a
  reference-resolution scope and a `link_base`, since References are
  relative to the store that minted them) certifies that every key or index
  a read lists reads back beneath it, equal or abbreviated by a `Reference`
  whose target reads the same, and that `read_children` names are single
  readable components. `conformance::check_non_component_keys` certifies key
  addressing and `conformance::check_array_elements` the array rule (both
  part of `check_conventions`).
- core-store: `PathComponent::key_of` (inverts `PathComponent::encode`) and
  `PathComponent::id_of`, the one canonical id parser (id `n` is addressed
  only by `n.to_string()`; `05`/`+5` address nothing). `HandleStore`, the
  HTTP brokers and the sys stores use it.
- core-store: `Value::read_listing(rest, invalid)`, the shared rule for
  reading beneath an id-keyed collection's listing: listing keys (resolved
  with `key_of`) navigate it, any other first component is the caller's
  `invalid(id)` error. The sys fs store and the HTTP brokers use it.
- core-store: `ChildPage::new`, `ChildNames::address`, `TypeInfo::with_schema`,
  `CodecOperation::as_str`, `FromStr` for `CodecErrorKind`/`CodecOperation`,
  `MountStore::{factory, help_redirect, mount_name_of}`,
  `overlay_store::MAX_REDIRECT_HOPS` (64), `From<Shared<T>> for
  SyncToAsync<T>`. `OverlayStore` and `MountStore` forward `read_children`
  and `read_children_page`; conformance checks paging and raw-record writes.
- serde-store: `Limits::with_max_*` setters, `CodecProfile::has_canonical_form`,
  `write_typed_async`, `Debug` for `MultiCodec`, `ValueCodec::{profile,
  limits}` accessors, a re-export of `path!`, and a `_with_limits` form of
  every typed operation in every flavour (`read_as_with_limits`,
  `read_typed_with_limits`, `read_children_typed_with_limits`,
  `write_typed_with_limits`, the `_async_with_limits` and
  `_detached_with_limits` counterparts) plus `value_to_json_with_limits` and
  `json_to_value_with_limits`, so raised `Limits` reach the Value ⇄ Rust
  conversion.
- json_store: `with_limits` on `JsonFileBacking`/`JsonlFileBacking`;
  `last_failure_ambiguous()` on both backing traits;
  `LogStore::with_page_size(NonZeroUsize)`/`page_size` and
  `DEFAULT_LOG_PAGE_SIZE` (256, a `NonZeroUsize`).
- service: `Page<T, C = u64>`, the one page envelope (`items`, `next`,
  `done`), portable; `BudgetAdmission::new`; `join(timeout)` on every owned
  resource with cleanup to wait for; `OwnerHandle::{key,
  register_with_cancellation}`; `with_*` setters on `OwnerLimits`,
  `CallLimits` and `HandleConfig`; `new` constructors for the request and
  input types callers build (`Mount`, `HandleCx`, `Page`, …);
  `ResourceKind::Handle`.
- service `handles`: features every `HandleProtocol` gets from
  `HandleStore`, configured by `HandleConfig` — per-`Principal` confinement
  (`Caller`, `read_as`/`write_as`, `handle_for`; a principal is a scope plus
  an `OwnerKey`, the owner's unique, non-saturating identity from
  `OwnerHandle::key`), per-scope and global handle budgets (`handles`,
  `max_handles`; every owner in a scope shares the scope's budget), typed
  faults returned as values (`Opened::Fault`, readable and navigable until
  released or aged out, bounded per scope by `faults` and globally by
  `max_faults`), bounded defaults (`DEFAULT_HANDLES` 64 and `DEFAULT_FAULTS`
  64 per scope, `DEFAULT_MAX_HANDLES` 1024 and `DEFAULT_MAX_FAULTS` 256 per
  store), a read-consistent listing (`outstanding_listing`, shared with the
  HTTP brokers), random decimal `u64` ids from the OS CSPRNG
  (`with_random_ids`, via `getrandom`; refused on `wasm32-unknown-unknown`,
  which has no randomness source), and with `runtime` the call context in
  `HandleCx` (`caller.call()` returns `Option<&CallContext>`: owner, deadline,
  cancellation; a provider grant via `Caller::with_grant`), handle and fault
  ageing (`max_age`, `HandleCx::expires`) and owner-supervised cleanup
  (`with_owner`, `with_cleanup_timeout`; the calling owner wins).
  `HandleCx::admit(bytes)` takes the budget slot and owner registration at
  the protocol's commit point. Also `HandleStore::{close, protocol}`,
  `HandleStore::join(timeout) -> JoinReport` (closes, then awaits the joins
  of unsupervised handles nobody else awaited), a `Service` impl for
  `HandleStore`, `conformance::check_handle_conventions_at` (custom mint
  path) and `conformance::check_ids_have_one_spelling` (part of
  `check_handle_conventions`). `handles::parse_handle_path` splits
  `outstanding/{id}[/sub]` (canonical ids only) for every store that serves
  handles; `HandleStore` and both HTTP brokers use it.
- service `handles`: `DuplexStream::{try_read, try_write}` (never park),
  `finish` (the graceful close a socket wants), `observe` with
  `StreamObserver` (told of every change; a `Gate` is one), and
  `StreamReadiness::reset` (a field of the now `#[non_exhaustive]`
  readiness snapshot, and a `reset` key in its value; see *Changed*);
  reads copy slices.
- state: `StateLimits::max_handles`/`with_max_handles` (global live-handle
  ceiling, default 256), `with_*` setters on `StateLimits` (incl.
  `max_faults`) and `ReadLimits`, and `new` constructors for request and
  input types (`Request`, `Node`, `Token`, `SnapshotPage`, and in `profiles`
  `Declaration`, `InputEnvelope`, `Approval`, `CommitAck`, `ProcessRequest`,
  …). Response and report types (`CloseReport`, `Descriptor`,
  `SessionStatus`, …) are read-only.
- http: `RedirectPolicy` (`none`, `same_origin`, `below(base)`,
  `with_max_hops`, pure `allows`) and `with_redirect_policy` on both reqwest
  executors; `BrokerLimits` with `HttpBrokerStore::with_limits` and
  `BackgroundHttpBrokerStore::with_limits`; `HttpClientStore::{with_any_origin,
  base_url}`; `with_max_body_bytes` on both reqwest executors,
  `DEFAULT_MAX_BODY_BYTES`, `executor::DEFAULT_TIMEOUT`;
  `Error::{BodyTooLarge, ClientBuild, Status}`; `HttpRequest::url()`;
  `Method::{CONNECT, TRACE}`; `SseFramer::{reconnection_time,
  last_event_id}`; `HttpResponse` builders, `with_raw_body` and `text()`.
- sys: `FsStore::rooted`/`SysStore::rooted` directory confinement (symlinks
  resolved) and `confine_path(root, raw)`, the rooted fs's path rule
  (dangling links and escapes `PermissionDenied`, loops and other failures
  propagated) for embedders that open files themselves; `fs/readdir`; a real
  `fs/stat`; `read random/bytes/{n}`; caps `DEFAULT_MAX_READ_LEN`,
  `DEFAULT_MAX_HANDLES`, `DEFAULT_MAX_RESULTS`, `MAX_RANDOM_BYTES`,
  `MAX_SLEEP`; `EnvStore::{isolated, from_vars, allowlisted, share, vars,
  var, reads_process_environment}`, `ProcStore::rooted(env)`,
  `SysStore::confined(fs, env)`, `FsStore::with_max_results`.
- net (new crate `structfs-net`): the `structfs.network` profile (Isotope
  spec 15), TCP and UDP as a granted store. Handle paths come back from
  `tcp/listen`, `tcp/connect` and `udp/bind` (`tcp/listeners/{id}`,
  `tcp/conns/{id}` with `rx/{max}`, `tx`, `shutdown`, `ready/*`,
  `options/*` and `interest`, `udp/sockets/{id}` with `recv`, `send`,
  `ready/*`); `interfaces`, `resolve`, `policy`, `docs` and `meta` complete
  it (`TEMPLATES`, `template_of`, `read_meta`; every descriptor carries
  `class` and `template`). Nothing parks except readiness:
  `resolve/{name}` is absent while a lookup runs and
  `resolve/{name}/ready` is watchable; the aggregate lenses `tcp/ready`
  and `udp/ready` list every handle with something to do (a connection
  by its `interest`: `read`, `write`, `both`, `none`), and their
  watchable `*/ready/wait` parks once for all of them, at a cost
  following what changed. `Limits` (serde) bounds every table, buffer
  and queue (`ResourceLimit` beyond); `is_local_host` and `parse_ip`
  recognise every loopback and unspecified spelling a resolver accepts.
  Portable without the `edge` feature (builds for wasm32).
- net: providers and combinators, all `DetachedStore`s implementing
  `Release` and `Observe`. `MemoryNetwork` (the deterministic reference);
  `Switch` (one network for an assembly: `scoped_endpoint` keys are
  unique and scoped per assembly instance, `SwitchEndpoint::link` names
  a peer, `reserve` keeps a name the switch's while no endpoint answers,
  `ephemeral_ports` lends ports as `PortLease`s, `check_endpoint_name` is
  the name rule); `Edge`/`EdgeConfig` (feature `edge`: host sockets
  through Tokio, every option applied through `socket2`, lookups cached
  and bounded, `without_host_loopback`, `with_close_drain`); `Policy`
  (links, an outbound allowlist, TCP and UDP publication
  (`publish_udp_allowlisted` limits a server socket's replies), listen
  rules, declared needs `declare_connect`/`expose`, `reserve`,
  `guest_addr`, `ephemeral_ports`, `limits`; it resolves the names it
  admits and checks the address found, holds a `connecting` handle while
  a lookup runs, and budgets connections and lookups; an unpublished UDP
  bind is an ephemeral socket answering only where it sent); `Union`
  (links and local hosts on the first side, then the other) and `Resume`
  (stable ids across a seek handoff: connections read `reset`, listeners
  and sockets re-bind or read `lost`). `conformance::check_network`
  certifies any provider (`check_policy`, `check_aggregate_readiness`,
  `Target::with_refused_port` among its parts).
- net: authority and state as values. `PolicyConfig` (serde, unknown
  fields refused: `links`, `allow`, `connect`, `publish`, `publish_udp`
  with `replies: any | allowlisted`, `expose`, `allow_unpublished`,
  `guest_addr`, `limits`, `reserved`) with `Policy::from_config` and
  `Policy::config`, which round-trip exactly; declared `connect` and
  `expose` narrow the grant, never widen it. Every provider serves the
  guest's effective policy at `policy`, read-only, in the guest's terms
  (never a host address or port). The host reads live handles, both
  address views, `interest` and byte counters of views registered by
  name through an `Observer` (`Observation`, `WeakObservation`; class
  `observation`, never in a guest namespace), whose totals count every
  byte once, closes included. `featherweight/tests/net_bench.rs` is an
  ignored echo benchmark through the whole stack.
- net: address classes and hardened budgets. `AddressClass` classifies
  every address (global, private, documentation, link-local, metadata,
  multicast, broadcast, reserved, local; embedded IPv4 as what it
  embeds), and a `Policy` admits by it, on literals and on what names
  resolve to: `*` and the new `*.example.com` label wildcard (names
  beneath it only) and exact name rules (and links to names) admit
  global addresses only — a private address a name resolves to needs an
  address or CIDR rule for the port too, and the refusal names it; the
  new CIDR rules (`10.0.0.0/8:5432`, `[fd00::/8]:*`) admit private and
  documentation addresses too; link-local, cloud metadata, multicast,
  broadcast and reserved addresses only a rule naming that address.
  Declarations meet grants under the classes, and the guest's `policy`
  lists each rule as `{rule, admits: [class]}`, leaving out rules that
  admit nothing. `Limits` gains `accepted` (inbound connections, budgeted
  apart from outbound `conns`), `connecting` (connects in flight),
  `draining` and `lingering` (closes still flushing unsent bytes, or
  lingering; beyond either, or beyond process-wide caps that keep a few
  places for every live view, a close with unsent bytes is abortive and
  a lingering one drops its linger; a close with nothing unsent is always
  graceful) and
  `buffer_bytes` (every handle's worst-case buffers, kernel buffers
  included, refused at creation); `BufferBudget` shares one budget across
  a guest's layers (`Switch::budgeted_endpoint`,
  `EdgeConfig::with_buffer_budget`, `Policy::buffer_budget`). An edge
  budgets every lookup (`resolve/{name}`, its `ready`, datagrams and
  connects to names) against `lookups`, runs them in a `LookupPool`
  shared and fair between edges (`EdgeConfig::with_lookup_pool`,
  `with_lookup_key`; one slot reserved per live key; `LookupPool::shared`
  by default), and never remembers a lookup that timed out or failed (a
  definitive "no such name" for 5 seconds); closing a connection
  mid-connect drops its host socket; `without_host_loopback` also
  refuses the host's own interface addresses in every embedding form
  (enumerated where the host binds addresses it does not hold), worded
  as a policy refusal, but those admitted by `EdgeConfig::admit_host_addr`.
  The `linger` option is capped at `MAX_LINGER` (5 seconds), `rcvbuf` and
  `sndbuf` at `MAX_SOCKET_BUFFER` (4 MiB), and a lingering socket is
  closed on a blocking thread. A switch compares
  names as a resolver does (case, trailing dots) and owns each
  endpoint's own name; a publication's host is an address literal
  (`localhost` is `127.0.0.1`).
- repl: `mounts` and `ls` commands; `{"type":"local"}` (persisted JSON file)
  and `{"type":"http"}` (`HttpClientStore`) mounts; nested register writes
  (`write @reg/child v`); `EditMode`, chosen by flag > `STRUCTFS_EDIT_MODE` >
  inputrc `set editing-mode` > vi-family `EDITOR`/`VISUAL` > emacs;
  `ReplCore::with_context` (and `ReplCore<F>` generic over the context's
  factory) so embedders run their own `StoreContext`;
  `StoreContext::mount_store`; `ConfinedReplStoreFactory` (`new(root)`,
  `with_network`, `root`, `permits`) and `StoreContext::confined(factory)`:
  every mount type confined to one directory and, by default, off the
  network; `InputLine::new` and `PromptConfig::new`, so `IoHost` can be
  implemented outside the crate.
- repl: the `{"type": "network"}` mount (`NetworkStore`, `NetworkConfig`):
  the `structfs.network` profile over an in-memory `MemoryNetwork`
  (optional `interfaces`, `names`), or with `"edge": true` over host
  TCP/UDP behind a `Policy` whose fields are a `PolicyConfig`'s (`allow`,
  `publish` with `structfs_net::Publication`, `publish_udp`, `links`,
  `allow_unpublished`), its socket tasks on a runtime the mount owns.
  Unknown fields are refused. Every network mount also serves `observe`,
  the host's `Observer` of its own view (endpoint `self`). A sync facade
  drives each detached operation on the calling thread; an in-memory
  `ready` read that is not ready at once is `Conflict` (nothing could
  wake it), an edge one blocks the command for at most `wait_ms` (default
  30000), then fails `DeadlineExceeded`. Its `docs` join the help index.
  Unmounting releases the view, then waits at most 1 s in all for the
  socket tasks to finish (connections drain) before stopping them
  (without waiting when dropped inside an async context), so a published
  host port can be bound again at once. The edge keeps the host's
  loopback reachable to a rule naming it; a wildcard never admits a
  loopback host, nor a name that resolves to one.
  `ConfinedReplStoreFactory` refuses the edge variant unless
  `with_network`; the in-memory one holds no host resources.
- repl: `*@reg` dereferences a register holding a Reference: captured
  from a read, its `path` is rebased on the mount point of the store it
  was read from (following docs redirects), resolved and frozen at
  capture; a link the overlay listed for an entry with a mount or
  redirect at or beneath it (read out of a captured listing, `@t read
  @l/odd`) stays root-relative, as does a hand-written one. Which entries
  were overlay links is judged by the mounts when the listing was
  captured, through copies and reads out of registers. Copying a
  register (`write @b @a`) keeps its origin
  (`StoreContext::{set_register_from, write_from, dereference}`). String
  registers are unchanged.
- structfs facade: the portable `service` feature (handles and `Page`)
  beside the native `service-runtime`, and the portable `net` feature (HTTP
  schema, no reqwest); `network` (`structfs-net`, portable) and
  `network-edge` (with the host edge).
- featherweight-runtime: frozen `RuntimeConfig` (`RuntimeConfig::new(handle)`,
  `with_*`, `register_*`, then `Runtime::new(config)`), including
  `with_core_engine` to share one engine across runtimes; read-only
  `BlockView`; `protocol::ErrorKind` as the single error taxonomy
  (`from_status`, `table_json`, and a committed `error-kinds.json` fixture
  for other hosts); `RuntimeError::{Admission, Policy, EngineConfig,
  AlreadyJoined, ExecutionLost, HostPanic}` and `RuntimeError::task_failed`
  (a panicked runtime task is `HostPanic`, a cancelled one `ExecutionLost`);
  `CoreWasmEngine::available_sessions()`; `featherweight_runtime::blocking(work)`,
  the documented way for adapters to block (it carries the block's identity
  to the blocking worker so simulated calls to peers park through the
  deterministic scheduler; spec 13, *Blocking in adapters*);
  `Runtime::instantiate_async` (definition files and artifact compilation on
  the blocking pool; cancel-safe); `AssemblyDef::validate_wiring`;
  `transcript::read_log` and `read_log_sync` (drain an append log's
  `entries/from/{n}` pages); the `component-model` feature and the
  `#[doc(hidden)]` `adapter` hooks (`store_limits`, `DEFAULT_MEMORY_LIMIT`).
- featherweight-runtime: nested assemblies may declare imports. The parent
  binds each with a wire on the nesting block (`svc:/logger -> $logger`, or
  `-> sibling`, another nested assembly included), in any declaration order
  and through cycles; an unbound import, or a wire on a nested block that
  names no declared import, fails instantiation (spec 02, *Binding a Nested
  Assembly's Imports*). Previously such a definition was refused, and wires
  on a nested block were silently ignored. A nested block's non-default
  `config`, `failure`, `serialization`, `hash`, `env`, `args`, `stdio` or
  `spawn`, also ignored before, is now refused.
- featherweight-runtime: `iso/watches` (spec 09, *Watches*). `write
  iso/watches {path, tag}` arms a one-shot watch on any path whose own
  descriptor says `blocking: true` and `consuming: false` — the `/iso`
  surface's `meta` for `iso/` paths (`iso/time/after/{ms}`, proc waits and
  a child's `store`), otherwise the meta lens of the store the path
  reaches, at `meta/<path there>` (through sub-tree grants too), cached
  per mount by a descriptor's `template` — never by the path's name. Only
  host stores opted in with `HostStore::with_meta_lens` (and other
  blocks) are asked; a target with no lens, no descriptor, or one that
  does not declare it watchable is `InvalidArgument` naming the reason.
  Proc targets are read in the execution scope. The watch reads through the
  block's own namespace; when the read returns the mailbox delivers
  `{"op": "ready", tag, path}` (`BlockEvent::Ready`,
  `protocol::EventEnvelope::Ready`), with `error` if it failed. Arming
  reserves an event (`Overloaded` past the budget); `write
  iso/watches/{id} null` cancels and refunds; shutdown and the end of the
  run cancel. Refused under `Determinism::Simulation`, like timers; under
  replay events come from the transcript. A target that reads absent
  fails the watch `not_found`; the reservation covers a bounded error
  envelope (`{type, message, retryable}`, message truncated to 256 bytes).
  Every `iso/meta` descriptor gains `consuming`, and `timers` now reads as
  `readable`.
- featherweight-runtime: instanced imports (`instanced_host_store`,
  `ImportInstancer`): each block wired to the import — through nested
  assemblies' bindings too — gets its own store, made for it by block name
  and transcript key (once, however many prefixes the block wires it at),
  and starts eagerly with its assembly (spec 05, *Lazy Startup*). Resumable mounts (`resumable_host_store`, `SeekResume`,
  `Replayed`): a seek's prefix may write into one — the provider is shown
  every replayed operation beneath it, payloads included, and reconciles at
  the handoff — where any other peer write still refuses the seek (spec 12,
  *Seek*); `SeekResume::stopped` releases an instanced resumable mount
  when its block stops. A seek's handoff re-arms every timer and watch its
  prefix left armed (neither fired, its event read, nor cancelled) under
  the ids the block holds, after resumable mounts reconcile, and numbers
  new ones past the prefix's; previously they were silently lost, and new
  ids restarted at 0.
- featherweight-runtime: determinism classes are load-bearing (spec 12,
  *Classes Declared by Stores*). A transcribed block's operations on a
  host store opted in with `HostStore::with_meta_lens` are recorded by
  the `class` its meta lens declares (one `meta` probe per mount, a
  permanent refusal remembered; descriptors cached by `template`, at most
  256 per mount; classification runs in the operation's execution
  scope). Each learned descriptor is pinned into the transcript as a
  compact class record (`{"op": "class", "path", "template", "class"?,
  "watch"?, "host"?}`; `transcript::is_class_record`), with a mount
  marker only for a mount another wired mount encloses; a replay
  classifies from those records only, never from live meta, and
  classification decided by pins happens outside the execution scope.
  Seek horizons count operations; session-log `entry` links, divergence
  reports and seek refusals name the physical line in the transcript.
  An arm whose descriptor cannot be pinned (past 256 per mount) is
  `ResourceLimit`. A replay that ends on its own with
  operation entries unconsumed now fails the block (one the runtime shut
  down only traces). `observation` is off the transcript
  and served live under replay too (session-log entries carry
  `observation: true`, and seek horizons skip them); `effect` writes
  record their acknowledgement and digest, and their payload
  (`TranscriptEntry::payload`) only with
  `RuntimeConfig::with_effect_payloads` — which also keeps the `/iso`
  effects' payloads (stdout, logs, responses); `input` or no class is
  recorded whole. Operations routed to another block, and `/iso`, keep
  the spec 12 defaults. Untranscribed runs read no descriptors.
- featherweight-runtime: repeat lines (spec 12, *Repeated Operations*). A
  recording writes a stretch of identical operations — one repeated, or a
  cycle of up to 64 (`transcript::MAX_REPEAT_PERIOD`) — as one line,
  `{"op": "repeat", "period": k, "count": m}`: the `m` operations that
  follow, each identical to the one `k` before it. A run starts once two
  whole cycles are written and ends at the first operation off it, at a
  class record, when it reaches 4096 operations
  (`transcript::RECORDED_REPEAT_LIMIT`; written at once, the next
  operation opening another, so a recording cut short loses at most that
  many answered operations), or when the block's run ends (the line in
  progress is written then; a failure to write it fails the run). A failed
  append closes the recording: every later operation fails rather than
  write lines the encoder's count no longer matches. A seek horizon past
  the transcript's end is `Conflict`, never an early handoff. A polling block's
  recording grows with what happened, not with its compute time: the
  reference kernel's never-parking variant records a few dozen lines for
  thousands of operations. Seek horizons and `remaining` count
  operations (a seek may stop inside a repeat line); session-log `entry`
  links, divergence and running-out reports name the repeat line for
  every operation it stands for. `transcript::operations` expands a
  transcript's lines; `transcript::is_repeat_record` names the line.
  Replay expands lazily (a repeat line is never materialized), and a
  seek's entropy fast-forward is a jump (`splitmix64` skips in one
  multiply), so no count makes it spin.
- featherweight-runtime: `iso/console` (spec 09, *Console*): stdin as
  bytes and the terminal, shaped like a network connection so a
  single-threaded block can sleep on console, sockets and timers at once.
  `rx/{max}` (1..=65536, canonical decimal) takes bytes without parking
  (empty is EOF, absent is nothing yet; consuming); `ready` parks until it
  would answer and is watchable; `tx`/`err` write Bytes or a string
  whole; `tty` reads `{tty, mode, rows?, cols?}`, `tty/mode` is
  `"raw"`/`"cooked"` (`InvalidArgument` otherwise; raw without a
  terminal is `Conflict`), `tty/size` `{rows, cols, rev}` and a watchable
  `tty/size/changed/{rev}`. Lines (`stdio/stdin`) and bytes read one
  bounded queue (`CONSOLE_BUFFER`, 64 KiB), so neither duplicates nor
  reorders input. `Stdio::console` supplies the `Console`;
  `Stdio::write_out_bytes`/`write_err_bytes` carry byte output. `rx`,
  `ready` and `tty` reads and `tty/mode` writes are inputs, `tx`/`err`
  effects (`tx` and `err` read as their descriptions); a replay reads
  console bytes from the transcript, and a seek's handoff sets the live
  terminal to the mode its prefix left and re-arms its console watches.
  Raw mode is held: blocks sharing a terminal each hold it raw
  (`Console::raise`/`lower`), it is cooked again only when the last hold
  ends (a block's run ends its hold), and every mode write is applied to
  the terminal again rather than skipped on what was last applied. A
  terminal's EOF (Ctrl-D) is one-shot (`Console::push_eof`): one read
  consumes it and input continues; a pipe's or file's end is final.
  `HostStdio` shares one host console: a pump thread started on the
  first input read (bounded: it stops reading while the queue is full),
  raw mode and size through crossterm on unix — the size sampled on a
  `tty` read and polled every 250 ms only while a `size/changed/{rev}`
  read or watch waits (`Terminal::size`, `SIZE_POLL`); size revisions
  count from 0 per live terminal. `ScriptedStdio` gains
  `interactive`, `terminal(rows, cols)`, `push`, `push_eof`, `finish`,
  `resize`, `mode`, `cook_behind_the_console` and `output_bytes`.
  `read iso` lists `console` where a console is attached.
  `restore_host_terminal` puts the host terminal back to cooked (the
  blocks' holds stand, so a later raw write raises it again);
  `restore_host_terminal_on_fatal_panic(ends_process)` installs a panic
  hook that restores it only for a panic the predicate says ends the
  process, never for one a block's run catches — `fw` passes
  `panic_ends_process` (the main thread's), as its blocks run only on
  runtime workers. Ctrl-D pressed repeatedly stays that many one-shot
  EOFs; the host input ends for good on a read error, when stdin is no
  longer a terminal, or on a hang-up — two 0-byte reads running, past an
  EOF, that each returned within `HANGUP_WINDOW` (5 ms) of being issued,
  so nobody typed them.
  `StderrLog` ends its lines `\r\n` while a block holds the host
  terminal raw and stderr is a terminal.
- featherweight-runtime: bounded console output, shaped like a
  connection's transmit (spec 09, *Output is bounded too*): `console/tx`
  moves a whole chunk (at most 64 KiB; larger is `InvalidArgument`) or
  answers `Overloaded`, `console/tx/room` reads what fits and
  `console/tx/ready` parks until there is room (watchable) — so a slow
  stdout never parks a single-threaded block. `ConsoleOutput` is the
  queue (`try_write`, `write_blocking`, `write_err`, `ready`, `hold`,
  `drain`; a sink or a writer thread): `stdio/stdout` lines share it and
  park in turn (a parked line is never starved by `tx` writes), and
  stderr — `console/err`, `stdio/stderr` and `StderrLog` — is its own
  lane, so it does not overtake earlier stdout; past 64 KiB of it
  waiting behind a stuck stdout it goes straight out (out of order,
  never lost). A panicking sink cannot wedge parked writers.
  `Stdio::console_output` supplies it (see *Featherweight* under Changed
  for `HostStdio`'s asynchronous stdout). `ScriptedStdio::stall_output`/
  `resume_output` script a stalled terminal. `tx/room` and `tx/ready` are
  inputs.
- featherweight-guest: `mailbox` (`next_event`, `pending`,
  `shutdown_requested`, `respond_read`,
  `respond_write`, `respond_error`, `wire_type`), `watch` (`arm`,
  `cancel`), `stream` (`read`, `write`, `room`, `send`) and
  `sdk::status::name`, under
  `value-codecs`; `ValueError::host_status` and `Display`/`Error` for
  `ValueError`. The `kernel` example is a single-threaded event loop over
  them (a TCP line server, the console and a timer).
- featherweight-component: `ComponentEngine`/`PreparedComponent`, and
  `ComponentEngine::with_limits` (per-memory cap, default 64 MiB).
- featherweight-wasi: per-file size cap `DEFAULT_MAX_FILE_SIZE` (64 MiB),
  configurable with `WasiIso::with_max_file_size` /
  `MemFiles::with_max_file_size`; `errno::FBIG` (22), `errno::NOSPC` (51)
  and `errno::OVERFLOW` (61); `OpenFlags::with_{read,write,create,truncate,append}`.
- featherweight-guest: `sdk::status` constants.
- fw: the network (`featherweight::network`, spec 15). An assembly that
  imports `$net` (`net: ...` under `imports`, wired as
  `web:/services/network -> $net`) gets one switch for its blocks, each
  block's view `Resume(Union(switch endpoint, Policy(Edge)))`, keyed by
  the block's path and scoped to its assembly instance (same-named nested
  blocks stay apart). `-p/--publish [BLOCK=][ADDR:]HOST_PORT:GUEST_PORT`
  (ADDR defaults to 127.0.0.1, BLOCK to the top public block) and
  `--allow-connect [BLOCK=]HOST:PORT` set each block's policy; with
  neither, blocks reach only each other. `BLOCK=` is a path from the top
  assembly (`svc/web=`) and must name a block that receives `$net`
  (`network::networked_blocks`); a guest port published twice,
  overlapping host addresses and a loopback `--allow-connect` are usage
  errors. A block may declare `network: {expose, connect, links}`
  (`BlockDef::network` in the runtime, kept as a value; `BlockNeeds`
  parses it strictly): `-p` of an unexposed port is a usage error, a
  connect leaves the host only when both `--allow-connect` and the
  declared `connect` admit it, and a link names a peer of the same
  assembly with no grant. Every block and link name of a networked
  assembly stays the switch's while its block is down (refused, never the
  host's DNS) and is refused by the edge policy (`NetworkedBlock`); such
  names follow the switch's name rule. A block the grant was not checked
  for gets no network. The edge never reaches host loopback, every
  `local` reads with the block's own name, and a networked block that
  stops releases its view (its published ports free at once).
  `NetworkGrant::new(publish, allow)`, `check`, `policy_config` (each
  block's `PolicyConfig`), `import(runtime, &def, base_dir)` (checks,
  then returns the instanced `HostStore`) and `observer()` (the host's
  `structfs_net::Observer` of every block view, by block path).
  `--replay` mounts the network unmounted (`network::unmounted`: no
  sockets, no published ports, only the profile's `meta` descriptors);
  `$net` providers are opted in as serving a meta lens; `--record-effects`
  keeps effect payloads on the transcripts; `--seek` hands off with spec
  15's rule. `--memory-limit BYTES` (K/M/G suffixes) raises the per-store
  linear-memory ceiling of both wasm bindings from 64 MiB.
- fw: network hardening. `-p`'s `ADDR` is an IP address literal
  (`localhost` is `127.0.0.1`), and overlapping publications compare
  parsed addresses (`localhost:8080` and `127.0.0.1:8080` overlap).
  `--allow-connect` takes `*.example.com` label wildcards and CIDR
  networks, admitting by address class (spec 15); a network wholly in
  loopback is a usage error, and a rule naming one of the host's own
  addresses lets the edge reach it. A block's own name is reserved at
  the edge in every spelling. Each block's view is bounded by
  `network::block_limits` (backlog 32, 512 outbound and 512 accepted
  connections, 32 connecting, 32 lookups, 16 draining and 4 lingering
  closes, 64 MiB of buffers in one budget across the block's switch
  endpoint, edge and policy); a run's lookups share one pool
  (`network::LOOKUPS`), each block's share sized to the number of
  networked blocks (`network::lookup_share`) and accounted by its path
  across restarts. Recordings keep every byte read from the network
  and are unbounded; the README says how to bound them.
- fw: a run ended by SIGHUP, SIGINT, SIGQUIT or SIGTERM leaves the
  terminal cooked (unix; spec 09, *Console*). A `fw-signals` thread (signal-hook,
  independent of the async runtime, so busy workers cannot delay it)
  flushes the blocks' output for at most a second (a block's write still
  moving its pieces included: `ConsoleOutput::drain` now waits for a
  parked `write_blocking` to finish), cooks the terminal and then dies
  of the signal by its default action (`SIG_DFL`, unblocked, raised;
  `exit(128 + n)` only should `raise` return), so a parent still sees
  it killed by the signal — a shell
  loop stops on Ctrl-C, SIGQUIT dumps core where cores are on. A run
  the signal ends another way first (a vanished terminal's SIGHUP also
  ends the console's input) dies of it too. A signal `fw` was started
  ignoring (`nohup`, a non-interactive shell's `&`) is left ignored.
  `tests/tty.rs` runs `fw shell` on a pseudo-terminal (rustix): raw
  while held and cooked after a clean exit and after each signal, a
  Ctrl-C keypress (SIGINT when cooked, input when raw), output backed
  up behind an unread terminal out before the death, ignored signals
  ignored, `tty/size` from the window size and a `TIOCSWINSZ` change
  waking a parked `tty/size/changed/{rev}` read, cooked Ctrl-D as a
  one-shot EOF, a closed master as a hang-up, and a vanished
  controlling terminal's SIGHUP.
- fw: raises its soft open-file limit to the hard limit at startup (unix;
  at most `OPEN_MAX`, 10240, on macOS), never lowering it
  (`featherweight::raise_open_file_limit`). Every connection a block's
  network grant carries is a host socket, and a shell's default soft
  limit (256 on macOS) made a block serving a few dozen clients fail with
  "too many open files"; the hard limit stays the operator's bound.
- browser host: `block-store.ts` (`createBlockStore`, the store
  construction the worker uses), `preambleProfile`, `canonicalText`.
- browser host: `iso/watches` on `iso/time/after/{ms}` (the only target a
  host with nothing wired can wait on; other `ready` paths are unwired),
  with the native arm, listing, readback, cancel, one-shot `ready` events
  and refusal messages; the mailbox parks no longer than the next watch's
  deadline (`IsoStoreOptions.mailbox` takes an optional timeout,
  `ChannelReceiver.receive(timeoutMs)`). `consuming` on every `iso/meta`
  descriptor, matching the native surface; the parity fixture arms,
  reads back, refuses and cancels watches.
- browser host: the network profile. `net-store.ts` ports structfs-net's
  engine, cells, `MemoryNetwork`, `Switch` and `SwitchEndpoint`
  (`net-schema.ts`, generated from the crate, holds the templates,
  descriptors, docs and default limits); `net-grant.ts`'s
  `BrowserNetwork` gives every block the page runs a view of one switch,
  behaving as `fw`'s `Union(endpoint, Policy(Edge))` with no outbound
  rules (non-switch destinations `forbidden`, the merged `policy`), and a
  page edge — `connect(hostAddress)` reaches a block's listener on a port
  its grant (`NetworkGrant`, the `PolicyConfig` shape: `publish`,
  `expose`, `links`, `reserved`) publishes, as a duplex of WHATWG streams.
  `WorkerHost.start({network})` grants `services/network`; the worker
  reaches its view through `net-client.ts`, answers framed in a
  `byte-ring.ts` SharedArrayBuffer ring (reusable SPSC byte ring). Watches
  on a granted store's watchable paths (descriptor `blocking` and not
  `consuming`, read and pinned through `meta-lens.ts`) fire into the
  mailbox. Transcripts classify by the native rules: class records are
  pinned before the operation they served, `recordEffects` keeps effect
  payloads, `transcriptFormat: "value-json"` writes `fw --record`'s tagged
  lines (and `fromJsonl` reads them). Recordings write repeat lines by the
  native rules, decision for decision (operations compared by their
  tagged Value JSON), and replays, seeks, `preambleProfile(lines, until)`
  and session links expand them as natively; the committed polling
  fixture (`poll-probe.wat`, `poll-recorded.jsonl`) holds the two hosts
  to the same bytes. `operations(lines)` expands a transcript. Guests may declare
  `application/vnd.structfs.value+json;version=1` (`value-json.ts`).
  Views are `fw`'s `block_limits()` by default (`BLOCK_LIMITS`, grant
  overrides validated), reserve every block name of the network (and a
  `roster`) on every endpoint, wrap in a `Resume` port (`net-resume.ts`)
  so a seek past network writes hands off as natively (connections reset,
  listeners re-bound or lost, watches re-armed), and honour
  `allow_unpublished`; publications compare as parsed addresses. The
  network can run in its own worker (`net-worker.ts`: `serveNetwork`,
  `RemoteNetwork`); waits park on per-handle gates; the channel bounds a
  guest's park (an unanswered or closed channel is `unavailable`); page
  streams' cancel and close end cleanly, with `whenListening` and a
  FinalizationRegistry backstop; a whole-run replay creates no view.
  `byte-ring.ts` wakes its consumer on an epoch word (a `close` cannot be
  missed) and requires power-of-two capacities. Keys are addressed as
  natively (`namecode.ts`, pinned by `namecode-parity.json`); pass-through
  listens bind as an edge would (conflicts refused, addresses honoured);
  a grant's `reserved` is its block's; remote page connections end through
  the network worker (streams locked or not), fall back to a MessagePort
  where streams cannot transfer, and a dead network worker refuses pending
  calls and closes every block's channel; the channel's answers carry
  sequence numbers and each operation is claimed through one shared word
  holding `(seq << 2) | state` (seq wrapping at 2^30, so no transition can
  land on another operation's state), so a timeout (`network.answerMs`)
  fails only an operation the server never started, which then never
  runs, and a server failing after its claim answers `cancelled` (outcome
  unknown), never the retryable `overloaded`; `WorkerInit.netClaim` is
  required with `net`; remote page connections cross
  one ordered MessagePort each, so a resolved write is delivered and
  `close()` (now a Promise of `"closed"` or `"reset"`) ends in band —
  remotely it waits for the block to take every queued byte, so it takes
  a `signal` or `deadlineMs` that falls back to a reset. The collection
  backstop now reaches an idle abandoned connection, locally and
  remotely (what the duplex or the open port keeps for life is built
  outside the token's scope, and `readable` pulls only when read), while
  pending I/O keeps a connection alive, so a fire-and-forget reader runs
  to EOF.
  The scenario check retries only a bind that found its port in use,
  and reports any other difference at once. Pinned by
  `net-parity.jsonl` (a 290-operation script run against the crate),
  `net-scenarios.jsonl` (parked waits, teardown, exhaustion, and views
  built as `fw` builds them), the networked `net-probe.wat`'s native
  recording (replayed here, reproduced byte for byte, and sought) and its
  browser recording (replayed and sought natively) —
  featherweight/tests/browser_network.rs.
- browser host: `iso/console` (spec 09), served as natively. `console.ts`'s
  `BrowserConsole` is the page's terminal: `write` (resolves once the
  block's 64 KiB input queue took the bytes), `eof()` (a one-shot EOF),
  `end()`, `resize(rows, cols)` (the next revision), `onMode` (every raw
  or cooked the block applies, cooked again when it stops), and `output`, a
  ReadableStream of `{stream: "tx" | "err", bytes, replayed?}` read with
  backpressure (`tx` whole or `overloaded`, `tx/room` the queue's free
  space — 64 KiB minus what the page has not read — `tx/ready` watchable;
  stderr behind the stdout before it, up to 64 KiB, then ahead, then
  counted and dropped). Cancelling `output` (or `close()` once drained)
  closes the terminal: later output is discarded, so `tx` keeps its room
  and no stdout line stays parked; pending `write()`s reject when the
  block stops or the console closes. A replay (or a seek's prefix) of a
  run recorded with `recordEffects` shows its recorded output, flagged
  `replayed`, ahead of live output. `CookedLine` is an optional cooked
  line discipline (echo, erase, Enter sends the line, Ctrl-D is EOF): a
  page has no terminal driver.
  Input and output cross in SharedArrayBuffers (`byte-ring.ts` rings, which
  gain `peek`, `written`/`taken` and `waitData`, plus a control block of
  marks, size under a sequence lock, and mode); console watches fire into
  the mailbox, the page nudging it. `WorkerHost.start({console})` attaches one (one block at a
  time; a whole-run replay never touches it); without one a block reads
  EOF, `{tty: false, mode: "cooked"}`, raw refused `conflict`.
  `iso/stdio` reads and writes through an attached console; `read iso`
  lists `console` only where attached, as natively. A seek re-applies the
  prefix's last mode (logging a warning where the live console cannot take
  it) and re-arms its console watches. Also:
  `iso/server/requests/pending` (a non-parking drain, never carrying the
  shutdown), `WorkerHost.start({config})` (read-only at `config`), a
  linear-time canonical base64 decoder, and `console/tx`/`console/err` as
  `effect`. Pinned by the parity fixture (the console with none attached:
  every section, lens and refusal) and by `console-probe.wat`, generated
  from featherweight-runtime's tests/console.rs: recorded natively against
  a scripted terminal (`console-rust-recorded.jsonl`) it replays here and
  is recorded here byte-identically; the browser's recording
  (`console-js-recorded.jsonl`) replays natively; both hosts seek either
  past the raw-mode write and a `ready` arm. The `kernel` example runs
  unchanged in the browser host (`test/kernel.test.ts`; built by
  `scripts/browser_host_test.sh`): console, network and timer on one
  parked thread, recorded and replayed.
- Isotope spec: chapter 15, the network profile (paths, rules, states,
  errors, descriptors, providers and composition, Featherweight's grant,
  determinism classes, the seek rule); spec 12's *Classes Declared by
  Stores* (classes read from descriptors, pinned in the transcript) and
  its seek admits resumable mounts; spec 12's *Repeated Operations*
  (repeat lines, their counting rules and the recorders' detection rule)
  resolves its open question on repeated empty drains; spec 09's watches are declared by
  descriptors, and its *Byte Streams* names the two conventions —
  seekable (`docs/patterns/bytestream.md`) and consuming
  (`docs/patterns/duplex-stream.md`, spec 14's `binary_stream`, spec 15's
  connections); spec 13 points at the profile instead of prescribing no
  network manager; spec 05 starts blocks granted an instanced provider
  eagerly; `docs/patterns/meta.md` documents the descriptor `consuming`,
  `template` and `class` fields and the meta-lens opt-in. Spec 15 gains
  *The browser host* (the page's switch, grant and edge). Spec 09 gains
  *Console*: `iso/console` as stdin bytes (`rx/{max}`, never parking;
  absent is nothing yet, empty Bytes EOF) with watchable readiness
  (`ready`), bounded output (`tx` whole or unavailable, `tx/room`,
  watchable `tx/ready`; `err` behind earlier stdout), the terminal (`tty`,
  `mode` raw/cooked, `size`, `size/changed/{rev}`), shared raw holds,
  restoration on exits, panics and signals, determinism classes, the
  browser host, and migration from the earlier
  `iso/console/{stdin,stdout,stderr}` shape; spec 04 lists `console` in
  the `/iso` tree.
- namecode: `encode_forced`, `is_encoded`, `DecodeError::NonCanonical`; CLI
  `decode --strict` (the library's `decode` behaviour), accepted in any
  position, with `--` ending options.
- tooling: `scripts/check-release.sh` fails if any publishable crate's
  package lists `site/`, `node_modules/` or `package.json`.
- tooling: `scripts/quality_gates.sh` checks that the
  `wasm32-unknown-unknown` target is installed (`tests/kernel.rs` builds a
  wasm guest); `scripts/browser_host_test.sh` builds the `kernel` example
  into `featherweight/host/browser/kernel.wasm` and runs the Node tests
  with `--test-timeout=120000`; `scripts/check-featherweight-release.sh`
  builds the `kernel` example.

### Changed

#### core-store

- **Breaking — key addressing is a bijection.** `Value::get`/`get_mut`/
  `set`/`remove` (and so `MemoryStore` reads, writes, deep writes, Null
  deletes and `read_children`) address map key `k` by exactly
  `PathComponent::encode(k)`. A key that is not a path component (`a-b`,
  `""`, `a/b`) is reachable through its spelling; a `_N_` component is
  decoded only when it is exactly some key's spelling, and otherwise
  addresses nothing (`set` rejects it with `InvalidArgument`); a key
  literally named `_N_x` is addressed by `encode("_N_x")`, not `_N_x`.
  `read_children` returns spellings, not raw keys. `Reader::read_children`'s
  multi-segment-name exception is gone.
- **Breaking — array elements have one address and keep it.** `Value` path
  methods (so `MemoryStore`) parse indices canonically (`id_of`'s rule):
  `items/01` reads nothing, and a write to `items/00` is refused instead of
  overwriting element 0. `Value::remove` / a `Null` write deletes only an
  array's **last** element; deleting any other is `Conflict` (it shifted
  later elements onto new indices). Rewrite the array to drop an inner
  element.
- **Breaking — `InvalidArgument` vs `Conflict` follow one rule**, here and in
  every crate below: malformed whatever the store holds is
  `InvalidArgument` (many 0.4 `Conflict`, `Store` and
  `PathError::InvalidPath` cases); does not fit current state is `Conflict`.
  Reclassified to `Conflict`: a page cursor past the end of the listing
  (`read_children_page`, `MemoryStore`, conformance), a child set on a
  scalar, an array index out of bounds or not canonical in a `Value::set`,
  a redirect cycle (was `Error::Store`), and a `ChildNames` provider cursor
  that fails to advance (was `Error::Store`).
- **Breaking — `OverlayStore` routes and lists consistently.**
  `mount`/`mount_boxed` return `Result<Option<StoreBox>, Error>` and
  `add_redirect` returns `Result<(), Error>`. A path holds one route:
  mounting over a redirect, or redirecting a path that holds a store or a
  redirect, is `Conflict` (both silently replaced the other); `unmount` no
  longer removes a redirect. A read of a path with mounts beneath it lists
  each mount point as an overlay-relative `Reference`, replacing the parent
  store's own key, and a mount point always reads as present (`{}` for an
  empty store); a path with mounts beneath but no store of its own reads as
  a map of references instead of `NoRoute`. Redirects beneath a path are
  listed as a `Reference` when they read as present and removed from the
  routed store's listing when not (presence is probed with
  `read_children`). A route that cannot be read is not listed; a raw record
  with routes beneath is `UnsupportedFormat`. A store cannot be mounted
  beneath a `WriteOnly` redirect, nor such a redirect added above a store
  (`Conflict`); a redirect into its own subtree is `InvalidArgument`;
  resolution stops with `Conflict` after `MAX_REDIRECT_HOPS`. References
  returned by mounted stores are not rebased. `StoreBox` is
  `Box<dyn Store>` (`Store` already implies `Send + Sync`).
- **Breaking — mount configuration.** `MountConfig` moved to
  `structfs_repl::MountConfig`. `StoreFactory` gains `type Config` plus
  `config_from_value`/`config_to_value`, and `create` takes
  `&Self::Config`. Mount names are normalized paths; a duplicate name is
  `Conflict`; `unmount` of a missing name is `NotFound`;
  `MountStore::list_mounts` returns `Vec<(String, Option<F::Config>)>`.
- **Breaking — `MountStore`'s tree.** `ctx/mounts` is a map from mount name
  to config (was an array of `{path, config}`), each name read at its
  `PathComponent::encode` spelling (the `ctx/mounts/ctx/sys` alias still
  works and navigates into the config, shortest mounted prefix first, for
  reads and writes alike), and `read_children` lists spellings. A
  multi-segment `ctx/mounts/...` write whose prefix is a mounted name is
  `InvalidArgument`, and names spelled like encodings (`_N_…`) are refused.
  `MountStore` owns `ctx/mounts` and everything beneath `ctx/help`: mounting
  there is `InvalidArgument`. Every mount gets a help redirect at
  `ctx/help/{encode(name)}`, none at an address under `HELP_RESERVED`
  (`meta`, `search`). Reads of the root and of `ctx` list `ctx`/`mounts` as
  References, so the whole tree is read-consistent from the root.
- **Breaking — `ChildNames` addresses are `{offset}/{limit}/{target}`** with
  the target spelled as one component (`ChildNames::address` builds it),
  and the page's own fields read beneath the address (`.../names/0`,
  `.../next`). `offset`/`limit` are canonical decimals (`00/010/t` is
  `InvalidArgument`). The bare `{offset}/{limit}` root form is gone: spell
  the root as `PathComponent::encode("")`.
- **Breaking — `Masked` redacts every read that reaches a masked path**:
  ancestors show the mask in place of the content (they returned the
  unredacted subtree), descendants read as the mask's own subtree (`None`
  for the default scalar mask; they returned the mask), and
  `read_children`/`read_children_page` of a masked path list the mask's
  children. A raw record above a masked path is `UnsupportedFormat`.
  Matching is on the requested path: a node also served under another path
  (an overlay redirect alias) needs a pattern for that path too, or a
  `Masked` around the owning store before mounting.
- **Breaking — `Cascade` writes hide the fallback beneath them.** After a
  write at `p` (any value) the fallback is not consulted at or beneath `p`,
  so writing `Null` deletes instead of revealing the fallback's value, and
  a fallback-served parent no longer lists hidden children. The array rule
  holds for the array the cascade shows. The hidden set is an in-memory
  trie shared with detached operations; the fallback is assumed immutable.
  The sync `Writer` impl for `Cascade<A, B>` requires `A: Store` and
  `B: Reader` (was `A: Writer`, `B: Send + Sync`).
- **Breaking —** `Reference::from_value` accepts only the canonical link
  shape (a map of exactly `path` and an optional well-formed `type`); data
  that merely carries a `path` field is no longer a Reference. `Reference`
  derives serde (the wire form of http's former `SerializableReference`).
- **Breaking —** `LazyRecord` can no longer hold neither bytes nor a value
  (an enum representation), so `into_record` returns `Record` with no error
  case and `value` fails only with the codec's error. `Format`'s field is
  private (build it with the constants, `Format::new` or
  `Format::from_static`; read it with `as_str`).
- **Breaking —** `#[non_exhaustive]` on `PathPattern`, `RedirectMode`,
  `CodecOperation`, `ChildPage`, `TypeInfo`, `Reference`,
  `ReadConsistency` and other public enums and data structs (see the
  workspace-wide entry below).
- **Breaking —** `SharedReader::read`→`read_shared`,
  `SharedWriter::write`→`write_shared`.
- **Breaking —** `PathComponent::encode` passes numeric strings through
  (`"42"` stays `"42"`; 0.4 gave `_N_42`) and never yields an invalid
  component (`encode("_")` is `_N__`, `encode("")` is `_N_`). `decode` still
  accepts `_N_42`.
- `conformance::check_conventions` now also runs `check_non_component_keys`,
  `check_array_elements` and, last, `check_read_consistency` over the root
  (whose walk requires `read_children` of a non-container to be empty): a
  store that passed in 0.4 may fail.
- `SyncToAsync` is a thin view over `Shared` (one lock, one poison
  policy). `Path`'s `Debug` is its string form (`Path("ctx/sys")`);
  serializing a `Record` no longer clones its bytes or value.

#### ll-store and the path crates

- `SyncToAsyncLL` runs operations inline under its lock and recovers from a
  poisoned lock (0.4 failed every later operation with `LLError::Protocol`
  code 100).
- **Breaking —** `path!` (structfs-path-macro 0.5) expands to
  `Path::from_components` and `PathComponent::as_str`, so it needs
  structfs-core-store 0.5; the two are versioned together.

#### serde-store

- **Breaking —** `Profile`→`CodecProfile`; `ValueCodec::canonical()` returns
  `Result`; `ValueCodec`'s `require_canonical`, `profile` and `limits`
  fields are private (set with `canonical()`/`with_limits`, read with
  `requires_canonical()`/`profile()`/`limits()`); codec-taking typed
  methods take `Arc<dyn Codec>`; `Limits`, `CodecProfile` and `ValueCodec`
  are `#[non_exhaustive]`.
- **Breaking —** `json_to_value` returns `Result<Value, Error>` and is
  bounded by `Limits::default()`, like `value_to_json`, which now enforces
  all of its limits (nodes, entries, strings), not only depth. Typed
  operations convert under `Limits::default()` unless called through their
  `_with_limits` form.

#### json_store

- **Breaking — persistence format.** `JsonFileBacking`/`JsonlFileBacking`
  write the tagged StructFS Value JSON v1 envelope, so bytes, non-finite
  floats and `u64` survive. 0.4 plain-JSON files still load; 0.4 silently
  misreads files written by 0.5 (it parses the `["structfs-value",1,…]`
  envelope as a plain 3-element array). Loads and saves are bounded by
  `Limits`; tagged values nest at most 84 levels. Only failures that may
  have touched disk fence a store until `recover`. `BackedStore::root()`
  returns `Option<&Value>`.
- **Breaking — persistence decoding has no fallback.** A document (or log
  line) that is an array whose first element decodes to the string
  `structfs-value` (any escaped spelling) is decoded only as tagged JSON;
  anything else only as plain JSON. A leading UTF-8 BOM is ignored. A file
  from a newer release fails with `UnsupportedVersion`, a tagged file past
  tightened limits with `ResourceLimit`, and a damaged envelope with its
  codec error, instead of loading the envelope as a plain array (and saving
  that back over the file). A pre-0.5 plain array that starts with the tag
  string fails with a hint to rewrite it. Load errors keep their
  `CodecErrorKind` (log replay errors were rewrapped as `Syntax`) and name
  the file (and line).
- **Breaking — `LogStore` read surface.** The root reads `{"len": n,
  "entries": {"path": "entries"}}` (was every entry as one array); `entries`
  reads the first page; `entries/{n}/…` and `entries/from/{n}/…` navigate
  into an entry or a page; indices and cursors must be canonical decimal
  (`entries/05` is `InvalidArgument`, was entry 5), and a page's only names
  are `items`, `next` and `done`. Tail pages use the shared page form
  `{items, next, done}` (was `{items, next, status: "open"}`), are bounded by
  the page size (were the whole tail), and `next` is the cursor after the
  returned items; `done` is always `false` for a live log. `LogStore`
  rejects appending Null with `InvalidArgument`. The store passes
  `conformance::check_read_consistency`.
- **Breaking —** `append_log` and `persist` are private modules; every item
  is at the crate root only.
- Both durability modes create missing parent directories (`Synced` used to
  fail). `Synced` synchronizes each directory it creates (strictly,
  retrying them all on the next write if a sync failed) and, best effort,
  the file's pre-existing ancestor chain on each backing instance's first
  write.

#### service

- **Breaking — substrate consolidation.** `structfs-handles` is merged into
  `structfs-service` as `structfs_service::handles` (every item keeps its
  name); the crate will not be published again. `structfs-service` gains a
  default `runtime` feature holding everything that needs Tokio
  `rt`/`time`; with default features disabled it (handles and `Page`)
  builds for `wasm32-unknown-unknown`, as `structfs-handles` did.
- **Breaking — handle protocol.** `HandleProtocol::open(cx, request)` is
  asynchronous and returns `Opened::Handle(h)` or `Opened::Fault(value)`;
  opens run when the mint future is polled (dropping it unpolled opens
  nothing). `close_wait` and `close_complete` are replaced by `join`, and
  `SupervisedProtocol` by `HandleConfig::with_owner`: owner-supervised
  cleanup is built into `HandleStore`. An unsupervised release removes the
  entry at once (no tombstone). `HandleConfig::default()` is bounded (was
  unbounded handles). Handles are confined to the principal that opened
  them; the detached store traits act as `Principal::ANONYMOUS`.
- **Breaking — handle wire.** The root and `outstanding` list handles as
  `{"items": [Reference]}` (were bare path strings), typed by
  `HandleProtocol::handle_type`, and `items/...` beneath either reads back;
  under `outstanding`, a name that is not a canonical id is
  `InvalidArgument` (`outstanding/05`, `outstanding/abc`; were absent). A
  fault's sub-paths navigate its value (were the whole fault at any depth).
  A write to a non-handle path, below an unknown handle, or (non-Null) to an
  unknown handle is `NotFound` (was `Conflict`). A released supervised
  handle reads `Ok(None)`.
- **Breaking — streams.** `DuplexStream::release`→`close`;
  `StreamReadiness` key `released`→`closed`; it gains a `reset` field (the
  receive side was torn down and queued bytes lost) and is
  `#[non_exhaustive]`, and its value — what a `StreamStore` read of the
  readiness snapshot answers — carries a `reset` key. A `StreamStore` root reads the
  readiness snapshot and unknown paths read as absent (were `NotFound`);
  `rx/{max}` takes a canonical decimal. `DuplexStream::pair` returns
  `Result<(Self, Self), Error>` (zero capacity is `InvalidArgument`), and
  `DuplexStream::store` takes `self: &Arc<Self>`.
- **Breaking — one page envelope.** `TailRead` is removed, replaced by
  `Page<Vec<u8>>`.
- **Breaking — stop verbs.** `close()` requests cleanup without blocking;
  `join(timeout)` waits and reports. `Owner`: `cancel`→`close`,
  `close(t)`→`join(t)`, `join()`→`join_indefinitely()`. `OwnerHandle`:
  `cancel`→`close`, `close(t)`→`join(t)`. `Registration`: `release`→`close`,
  `close(t)`→`join(t)`. `OwnedTail`: `release`→`close`, plus `join(t)`.
  `CleanupSupervisor`: `close(t)`→`join(t)`. `BlockingStore`:
  `close().await`→`close()` plus `join(t) -> bool` (closes first).
- **Breaking — constructors** no longer return `Arc<Self>`:
  `Router::new` returns `Result<Self, Error>` (a duplicate mount prefix is
  `Conflict`) and `CallBudget::new` returns `Self`; `Router::shared` and
  `CallBudget::shared` wrap in `Arc` (`Router::shared` returning a `Result`
  too).
- **Breaking —** `Principal::with_owner` takes an `OwnerKey` and `owner()`
  returns `Option<OwnerKey>` (was the diagnostic owner id, which saturates
  and can repeat); `Client::owned_by` deduplicates by `OwnerKey` too.
- **Breaking —** `#[non_exhaustive]` on `CallContext` (build with
  `CallContext::default()`), `BudgetAdmission` (build with
  `BudgetAdmission::new`), `Operation`, `Response`, `CloseReport`,
  `OwnerLimits`, `CallLimits`, the handle types (`HandleCx`, `Caller`,
  `HandleConfig`, `Opened`, `JoinReport`) and `StreamReadiness`.

#### state

- **Breaking — substrate consolidation.** `structfs-profiles` is merged into
  `structfs-state` as `structfs_state::profiles`; the crate will not be
  published again. The profile host pieces (`Profiled`, `HeadlessHost`,
  `Session`, `OperationHandle`) sit behind state's `runtime` feature (0.4:
  profiles' `host`), which also replaces state's own `service` feature and
  enables service's `runtime`. `Profiled` stays beside the `Declaration`
  schema it validates.
- **Breaking — one page envelope.** `ChangePage` is `Page<Change, Token>`
  and `SnapshotPage` is `{ token, page: Page<Node> }`. Wire forms are
  unchanged: `items`/`next`/`done` at the top level, and a snapshot page's
  `token` beside them.
- **Breaking — the provider's outstanding handles are a `HandleStore`** (a
  view passes the handle conformance suite, minting at `operations`). Handle
  ids are random decimal `u64`; handles and faults are scoped to the opening
  view and owner (clients sharing a view without an owner share it). A
  released, aged-out, unknown or foreign handle reads as absent (0.4:
  `Reply::Error(Closed)`; `StateClient` and the guest SDK still report
  `Fault::Closed`); release is a Null write to `outstanding/{id}` (the 0.4
  `outstanding/{id}/release` alias accepts only Null; `InvalidArgument`
  otherwise); foreign releases are silent no-ops; a non-Null write to a
  handle is `Conflict`; reading `outstanding` lists the view's live
  handles. Rejected commands take no handle slot or owner registration.
- **Breaking — budgets.** Faults and live handles are each bounded per view
  (`StateLimits::handles`, shared by every owner bound to the view) and
  globally (`max_faults`, the new `max_handles`); a full fault table evicts
  from the view holding the most, never from one holding fewer than the
  inserter, and from the inserter on a tie.
- **Breaking — read consistency.** The root's `Capabilities` fields read
  back (`read version` was `PermissionDenied`), `operations` reads as its
  write schema (was `PermissionDenied`), a handle's reply navigates
  (`outstanding/{id}/status` was `NotFound`), and other unknown paths read
  as absent (were `PermissionDenied`). Snapshot offsets and change
  revisions must be canonical decimals (`snapshot/05` is
  `InvalidArgument`).
- **Breaking — stop verbs and constructors.** `StateHandle::release`→
  `close` (`async`, returns `Result<(), ClientError>`, no `join`).
  `Session::release`→`close`, plus `join(t)`. `OperationHandle::release`→
  `close`, plus `join(t)`; `OperationHandle::cancel` keeps its name (it
  cancels the operation's work). `Profiled::new`, `OperationHandle::start`
  and `HeadlessHost::open` return `Self`/`Session` instead of `Arc`.
  `State::shared` is the only `State` constructor.
- **Breaking —** `ResourceKind::Retained` (was `Registration`) charges an
  `OperationHandle`'s result capacity. `ClientError`, `Request`,
  `Projection` and the profile schema types are `#[non_exhaustive]`.
  `Client` no longer implements the async/detached reader and writer
  traits. `Projection::from_nodes` is crate-private (projections come from
  `StateClient` snapshots), and it addresses array elements by canonical
  index only (a snapshot node at `01` is `Fault::Invalid`).
- Batches cost three round trips; `changes` checks the epoch locally. The
  unreachable read-only-receipt release check is removed.

#### http

- **Breaking — renames.** `AsyncHttpBrokerStore`→`BackgroundHttpBrokerStore`,
  `HttpExecutor`→`BlockingHttpExecutor` (returns `crate::Error`, was
  `String`), `ReqwestExecutor`→`BlockingReqwestExecutor`;
  `From<http::Method>` is `TryFrom`. `Error::Http` exists only with the
  `blocking` or `streaming` feature. `StreamingResponse` no longer exposes
  reqwest/http types. `HttpRequest`, `HttpResponse`, `Method` and
  `BrokerLimits` are `#[non_exhaustive]`.
- **Breaking — typed errors.** Transport timeout → `DeadlineExceeded`; a
  connect failure whose source is an io `ConnectionRefused`/`ConnectionReset`
  → `Overloaded` (other connect failures such as DNS or TLS stay `Store`);
  bad URL, method or header → `InvalidArgument`. Response statuses become
  errors only in `HttpClientStore`: 401/403 → `PermissionDenied`, 404 →
  `NotFound` (on writes; a 404 read is `Ok(None)`), 408/504 →
  `DeadlineExceeded`, 429/503 → `Overloaded`, other non-2xx → `Store`. The
  brokers return non-2xx responses as ordinary `Ok` responses.
- **Breaking — broker requests and handles.** `HttpRequest` rejects unknown
  fields. Broker root writes must parse as an `HttpRequest`; one that does
  not is `InvalidArgument` (was a JSON `Codec` decode error). Unknown
  handles and meta paths read `Ok(None)` in both brokers; a non-Null write
  to an unknown handle is `NotFound`, a Null write a silent no-op.
- **Breaking — read consistency** (both brokers and `HttpClientStore`,
  certified with `check_read_consistency`): `docs/...` navigates the docs
  (was the whole docs map at any depth); `queue` reads as the queue action
  schema; `outstanding/items/...` and `meta/outstanding/items/...` navigate
  the listings, and any other name that is not a canonical id (`abc`, and
  `05`, which used to address handle 5) is `InvalidArgument`; the sync
  broker's `outstanding/{id}/{field}` navigates the response, executing
  once like the handle; `meta/outstanding/{id}` links `response` and `wait`
  to description entries at `meta/outstanding/{id}/{response,wait}`, keeps
  `request` as a data link, and serves `state`, `request` and `delete`
  below it; the background broker's `outstanding/{id}/state` and `/error`
  read the status fields.
- **Breaking — `HttpClientStore` confinement.** Requests stay below the base
  URL (a directory: `v1` + `users` is `v1/users`): absolute and
  scheme-relative URLs, dot segments (including servlet path parameters,
  `..;x`), encoded separators and control characters are `InvalidArgument`;
  `Host`, `:authority` and hop-by-hop headers are refused.
  `with_any_origin()` opts in to other URLs but never sends default headers
  outside the base. At the root, a map with a `method` or `path` key is a
  request and anything else is POSTed. A Null write sends `DELETE`.
- **Breaking — redirects follow an explicit policy**: the reqwest executors
  follow only same-origin redirects (was reqwest's default, ten hops
  anywhere), and `HttpClientStore::new` follows only redirects that stay
  below its base URL; a refused redirect's 3xx is the response (a status
  error at the client store).
- **Breaking — bounds and bodies.** `HttpResponse` holds the body once
  (`body` JSON, or `body_text`; `text()` reads either); the blocking
  executor caps bodies at `DEFAULT_MAX_BODY_BYTES` (16 MiB) while reading
  (`ResourceLimit`). The brokers are bounded by `BrokerLimits` (256 handles
  → `Overloaded`; 16 requests in flight); the background broker uses a
  bounded blocking pool instead of a thread per request, and releasing a
  handle abandons its request. One request builder serves both executors.
  SSE ids and `retry` persist per the WHATWG spec, and a leading UTF-8 BOM
  is skipped.

#### sys

- **Breaking —** `random/u64`, `time/monotonic` and fs handle
  `position`/`size` are `Value::Unsigned`; `write random/bytes` is replaced
  by `read random/bytes/{n}` (capped at `MAX_RANDOM_BYTES`); env writes go
  to an in-process overlay (the process environment is never mutated);
  unknown open modes/encodings are `InvalidArgument`; `create_new` accepted
  (`createnew` alias).
- **Breaking —** handle ids are per store, capped at `DEFAULT_MAX_HANDLES`
  open handles (`ResourceLimit` beyond); writing Null to `fs/handles/{id}`
  closes it; `write fs/stat` returns a `results/{id}` path holding the
  metadata (0.4 returned the request path), as does the new `fs/readdir`,
  with at most `DEFAULT_MAX_RESULTS` answers retained. Numeric components
  (`handles/{id}`, `results/{id}`, `at/{offset}`, `len/{n}`,
  `random/bytes/{n}`) are canonical (`PathComponent::id_of`).
- **Breaking —** env addresses variable `NAME` only at
  `PathComponent::encode(NAME)` (via `key_of`), so listed names such as `_`
  read back; impossible names and NUL-bearing values are
  `InvalidArgument`. `EnvStore::overrides()` returns an owned map;
  `ProcStore` is no longer a unit struct.
- **Breaking — `SysStore::rooted` no longer exposes the host**: its `env`
  and `proc/self/env` (one shared view) start empty, and `proc/self/cwd`
  reads `"/"` and refuses writes (`PermissionDenied`) instead of changing
  the process cwd. A rooted fs reports root-relative paths
  (`handles/{id}/meta.path`, `meta/handles/{id}/state/file`) instead of host
  paths.
- **Breaking — read consistency.** Root and sub-store roots list children;
  fs write-only action paths (`open`, `stat`, …) read as their schema;
  `meta/handles/{id}` links `at` to `meta/handles/{id}/at` and adds a `meta`
  link; an unknown handle id reads as absent (was `NotFound`) and a
  malformed `results/{id}` is `InvalidArgument` (was absent). `docs` lists
  its topics under `children`.

#### repl

- **Breaking —** `run()` became `run(edit_mode: Option<EditMode>) ->
  Result<ExitReason, IoError>`. The `asynchttpbroker` mount type is
  `backgroundhttpbroker` (old tag accepted). Mount factory errors keep the
  store's typed error (was `Store` for the brokers). `--vi`/`--emacs` beat
  `STRUCTFS_EDIT_MODE`, the inputrc and `EDITOR`/`VISUAL`; an explicit
  inputrc `set editing-mode` beats the `EDITOR` heuristic; an unrecognised
  `STRUCTFS_EDIT_MODE` is reported. Emacs-mode Ctrl-D on an empty line
  exits.
- **Breaking — registers** follow Null-as-deletion (`write @x null`
  deletes the register; Null to `@x/sub` removes that node as
  `Value::remove` does), and `@name` addresses the register at
  `PathComponent::encode(name)`. Capturing an absent result
  (`@x read /missing`) leaves the register unchanged. Register writes
  refuse the name `docs`. `read`, `write`, `ls` and `cd` share one path
  resolution (`cd @reg` works); `cd` is not capturable.
- **Breaking — name-keyed listings are maps.** `read /ctx/registers` is
  `{name: Reference}` (was an array of names); `read /ctx/help` is
  `{topic: Reference to ctx/help/{encode(topic)}}` (was an array of topic
  names); `read /ctx/help/meta` is redirect info keyed by topic, read per
  topic at `meta/{encode(topic)}`. Bare `search` reads as a usage string;
  `search/{query}` takes one component (its `key_of`) and navigates the
  result beneath it. `ls` shows decoded names beside their spellings.
  `HelpStoreState::{index_docs, register_redirect}` return `Result`,
  refusing the reserved topic names `meta` and `search`.
- **Breaking — `recording` mounts** spell directory and log names with
  `PathComponent::encode` (so `fw-demo` recordings mount) and list them as
  `{name: Reference}` (was description strings); they refuse two logs with
  one name (`a.jsonl` + `a.transcript.jsonl`), never follow symlinks, and
  report an unlistable directory as `InvalidArgument` naming it.
- **Breaking —** `#[non_exhaustive]` on `DefaultMount`, `DocsManifest`,
  `RedirectInfo`, `HelpStoreState`, `CommandSpec`, `InputLine`, `Output`,
  `PromptConfig`, `CommandResult`, `ContextError`.
- The help index caches per mount, and the help renderer renders what the
  docs stores serve (command records, aliases, rules, types, example
  command lists, sys subsystems, `children` as `help` commands) by shape.
  The highlighter splits a `write` value where `write` parses it, and
  highlighter and completer understand the `@reg ` capture prefix.

#### structfs facade

- **Breaking — one path per item.** Features and modules are renamed so
  `use structfs::*` no longer shadows the `serde`/`http` crates:
  `serde`→`typed`, `json`→`persist` (now the durable stores; 0.4's `json`
  held only the removed in-memory store), `http`→`net-blocking` (the new
  `net` is the portable schema), `http-streaming`→`net-streaming`,
  `sys`→`os`. Feature-gated items appear only in their module (no root
  re-exports such as `structfs::SysStore` or `structfs::HttpClientStore`).
  Byte-layer types moved to `structfs::ll`, `PathPattern` and
  `matches_prefix_suffix` to `structfs::pattern`; the `mount_store`,
  `overlay_store` and `path_trie` module re-exports are gone (their items
  are at the root). `net` no longer re-exports http's `error`, `executor`,
  `handle` and `types` modules. Handles are `structfs::service::handles`
  under the portable `service` feature; routing and ownership need
  `service-runtime`; capability profiles are `structfs::state::profiles`
  under `state`, which implies `service-runtime`. `net` and `state` no
  longer imply `typed`, and `net-streaming` no longer implies the blocking
  stores.

#### Featherweight

- **Breaking — stdin decoding.** `HostStdio` and `ScriptedStdio` read
  `iso/stdio/stdin` lines from their console's queue (see `iso/console`
  under Added): a line with invalid UTF-8 now reads with U+FFFD
  replacements instead of ending stdin, a line longer than 64 KiB is
  answered in 64 KiB pieces, and the host's stdin is read only once a
  block first reads input. A terminal's Ctrl-D is one EOF, after which
  stdin reads on (as before); a pipe's end stays final. Line reads split
  on `\n` only (a raw terminal's Enter is `\r`).
  `ScriptedStdio::with_input` queues each given line with a `\n` after it
  and reads lines back by splitting on `\n`, so a given line containing
  `\n` now reads as several lines.
- **Breaking — embedders.** `HostStdio` stdout is now asynchronous,
  written by one `fw-stdout` thread through the bounded console output
  (see `iso/console` under Added): call
  `console::flush_host_output(timeout)` before the process exits (`fw`
  does, on every exit path and on a fatal panic; `host_err` writes a
  diagnostic in order).
- **Breaking — replay divergence.** A replay that diverges fails its run
  (spec 12): the first divergence is sticky — every later operation fails
  with it — and the run ends failed with it whatever the block did with
  the error (was: only that operation failed, so a block could swallow it
  and exit 0). A transcript that runs out after the block's shutdown was
  requested answers `Cancelled` instead, as the live run would.
- **Breaking — seek.** A seek horizon past a transcript's end
  (`TranscriptMode::Seek`'s `to`, and so `fw --seek` over a transcript
  whose tail was lost) is refused as `Conflict` ("cannot seek to
  operation N: the transcript holds only M operations"), where it used to
  hand off to the live run early, at the end. A horizon at the end
  exactly still seeks the whole transcript.
- **Breaking — runtime construction.** Runtimes are built from a frozen
  `RuntimeConfig` (see Added); the `Runtime` builders are removed.
  `register_builtins` and `featherweight_component::register` take
  `&mut RuntimeConfig`.
- **Breaking — opaque runtime internals.** `HostStore` is opaque and
  async-only; transcript and session logging are async end to end.
  `BlockCell`, `BlockEvent`, `ServerRequest`, `GrantStore`, `SessionLog`,
  `Target`, `WiringTable` are crate-private; `AssemblyInstance::cell(name)`
  returns `Option<BlockView>`, and `public_cell()` and `Namespace::cell()`
  return `BlockView`. `AssemblyInstance` is `#[non_exhaustive]`.
- **Breaking — engines.** `Metering` carries only fuel; epoch interruption
  is per engine (`CoreWasmEngine::with_epoch_interval`,
  `ComponentEngine::with_epoch_interval`) and the built-in loader shares one
  engine per runtime (default cap 10,000 concurrent core-wasm runs).
  `CoreWasmBlock` is always prepared (`from_file` removed; use
  `engine.prepare(bytes)`), and `CoreWasmBlock::manifest()` returns
  `&[u8]`. Engine hooks moved to the `#[doc(hidden)]` `adapter` module,
  which re-exports `wasmtime`.
- **Breaking — errors.** A failed compile/component worker join is
  `HostPanic` or `ExecutionLost` (was `Wasm`); a store without an execution
  policy is `Policy` (was `Wasm`). Malformed server-protocol responses
  decode as codec errors (was `Conflict` or `Store`);
  `protocol::err_response` is private (use `error_to_response`);
  `ErrorKind::from_wire` no longer accepts `not_readable`/`not_writable`.
- **Breaking — lifecycle.** `ExecutionOwner::cancel`→`close`
  (`join`/`wait` already waited). `ExecutionScope::cancel` and
  `AssemblyRequest::cancel` keep their name: they cancel in-flight calls and
  own no resources to clean up. `shutdown(timeout)` works to one deadline
  for the whole tree, which now includes the assemblies the instance's
  blocks spawned through `iso/proc` (reported in
  `ShutdownReport::remaining`); it is cancel-safe and lists a nested child's
  public cell once. A shutdown requested while a block is starting is no
  longer overwritten by `Running`. Dropping the last `AssemblyInstance`
  handle requests an immediate shutdown of its blocks (nested and spawned
  assemblies included), releases their registrations and joins their tasks
  in the background under the cleanup supervisor; it does not wait (use
  `shutdown(timeout)` for that and the report). Before, a dropped instance's
  blocks ran on, and a native block parked on the blocking pool kept the
  Tokio runtime from ever dropping.
- **Breaking — typed errors.** A malformed server-protocol request or event
  envelope (`RequestEnvelope::from_value`, `EventEnvelope::from_value`) is
  `InvalidArgument` (was `Store`); `iso/timers` under deterministic
  simulation is refused as `Conflict` (was `Store`). A timer is cancelled
  only at its canonical id: `timers/01` no longer cancels timer 1.
- **Breaking — assembly validation.** Instantiation refuses a block wiring
  the same prefix twice, or wiring at or beneath `config` when it has
  config. `iso/proc` spawns and the management store instantiate on the
  blocking pool.
- **Breaking — sessions.** The session log consumes a `seq` even when an
  append fails, so a dropped entry is a visible gap;
  `SessionEntry::cursors_at` returns `Result` and refuses a seek across a
  gap or past the log's end (`fw --at` reports it as a usage error).
  Transcripts and session logs are read through `entries/from/{n}` pages.
- **Breaking — component adapter.** `WasmBlock` and its sync `run` are
  replaced by `ComponentEngine`/`PreparedComponent` (which exposes only
  `manifest()`; run components through `ComponentLoader`).
  `ComponentLoader` is no longer a unit struct: use `ComponentLoader::new()`
  or `ComponentLoader::with_engine(engine)`. The adapter builds on the
  runtime's re-exported Wasmtime (its own `wasmtime` dependency and
  Wasmtime default features are gone), installs the core binding's store
  limiter, and blocks through `featherweight_runtime::blocking`.
- **Breaking — wasi.** `fd_seek` computes in u64 and returns `EOVERFLOW`
  when the result overflows (was `EINVAL` or a wrap through i64); a write
  past the file-size cap or overflowing is `EFBIG` before any allocation.
  `errno_from_error` maps `ResourceLimit` to `ENOSPC` (was `EIO`; specs 09,
  10 and 11 updated), and `MemFiles` refuses a non-byte payload, or a Null
  append or positioned write, as `InvalidArgument` (`EINVAL`; was a `Store`
  error, `EIO`). `OpenFlags` is `#[non_exhaustive]` (build with `default()` plus
  `with_*`).
- **Breaking — guest.** `featherweight-guest` no longer enables
  `reference-guest` by default; its `profiles` feature is folded into
  `state`; `state::Handle::release`→`close`; `sdk::{ValueError,
  CodecDiagnostic, HostError}` and `state::Error` are `#[non_exhaustive]`
  (deliberately exhaustive: `sdk::Ret`, a fixed `repr(C)` ABI record).
- **Breaking — `fw`.** `fw run`/`fw shell` exit with the public block's
  exit code (outside 0..=255: 1) and report a non-quiescent shutdown on
  stderr (never exiting 0 after one). The CLI uses clap; flags are
  unchanged.
- Native blocks decode raw records (a raw mailbox record was read as
  Null — shutdown — and a raw kv value served as Null).

#### Browser host

- **Breaking —** `WorkerHost.request` rejects with `overloaded` ("store
  temporarily unavailable") once the guest exits, crashes or its worker
  fails (was a promise that never settled).
- **Breaking —** `iso/random/bytes/{n}` answers a `Uint8Array` (a byte
  string, as natively: plain-JSON guests get a codec `unsupported_value`);
  write payloads decode floats as `JsonFloat` and integers past 2^53 as
  `RawJson`; `PreambleProfile.clockTicks` is a `bigint`.
- Parity with the native host: live `time/after/{ms}` sleeps (was
  immediate absent); serves `iso/self`, `iso/self/{id,state,interface}` and
  `iso/env/{name}`; accepts only `debug|info|warn|error` under `iso/log`;
  labels a malformed write payload `codec` (was `other`) and delivers the
  native `{"structfs_error":1,…}` diagnostic; uses the native refusal
  messages; records and replays the native error labels; and a seek
  fast-forwards the virtual clock past `time/after/{ms}` spans in the
  worker.
- **Breaking —** a replay divergence fails the run (spec 12):
  `WorkerHost.finished()` and `shutdown()` reject with `DivergedRun`
  (was: resolved with whatever exit code the guest returned), and
  `divergence()` holds it. Every operation after the first divergence
  fails with that same error, with the native messages (`replay diverged:
  …`, running out included); `ReplayingStore.divergence()` exposes it. A
  transcript that runs out after `shutdown()` was asked answers
  `cancelled` instead.
- **Breaking —** `iso/log/{level}` lines go onto an attached console's
  stderr (`[level] block: text`, `\r\n` while raw), behind earlier stdout,
  as the native log sink writes them; `onLog` is still told.
- `WorkerHost.shutdown()` is graceful; `shutdown({immediate: true})` also
  ends a console wait the block is parked in.

#### Isotope spec and wire

- **Breaking —** spec 11 status -10 is invalid argument (was -9 other).
  Server-protocol errors add `no_route` and `invalid_argument` types plus
  optional `path`, `component`, `position`. Transcript and session-log
  kinds add `invalid_argument`, `invalid_path`, `codec`. Every core error
  variant keeps its kind across a block hop.
- **Breaking — `/iso` surface.** Every section reads as a map (`iso/self` →
  `{id, state, args, interface?, last_error?}`, `iso/shutdown` →
  `{requested, mode?}`, descriptions for `time`/`random`/`log`/`stdio`,
  armed ids for `timers`); the shared `iso-parity.jsonl` fixture holds both
  hosts' `/iso` surfaces to byte-identical answers. Live
  `iso/random/{int,bytes/{n},uuid}` draw from the OS CSPRNG (was uuid v4
  bytes, six fixed bits per sixteen); live `random/int` covers all of i64.
  `iso/time/now` is `YYYY-MM-DDTHH:MM:SS.mmmZ` live as well as seeded (was
  RFC 3339 with nanoseconds natively).
- **Breaking — time and entropy bounds.** `iso/time/after/{ms}` past
  `determinism::MAX_AFTER_MS` (9223372036854 ms) is `invalid_argument`; the
  virtual clock, seek fast-forward and preamble profile saturate instead of
  overflowing (`now_unix_ns` tops out at i64::MAX). `iso/random/bytes/{n}`
  with an `n` too long to parse is `resource_limit` (was
  `invalid_argument` natively).
- **Breaking — canonical numbers and transcripts (spec 12).** Floats in
  transcripts, session logs and digests render exactly as serde_json (ryu)
  renders them, on both hosts; the browser keeps float-ness through
  decoding and integers past 2^53 exact, refuses out-of-range numbers as
  codec `out_of_range`, and digests every payload. Both hosts write the
  interchange form as canonical JSON (keys sorted by UTF-8 bytes); a seeded
  recording of the cross-host probe is byte-identical across hosts. A seek
  fast-forwards the virtual clock past `time/after/{ms}` spans as well as
  clock reads. The parity fixture gains `iso-parity-ops.json`.
- **Breaking — repeat lines in transcripts (spec 12).** A transcript may
  hold `{"op": "repeat", "period", "count"}` lines, each standing for
  `count` operations; a reader must expand them (both hosts do, and still
  read transcripts without any). Counting a transcript's operations by its
  lines, or reading `entries/{n}` as one operation each, undercounts a
  polling block's; use `transcript::operations` (browser: `operations`).
  A pre-repeat reader refuses such a transcript at load (native) or
  diverges at the line (browser) rather than replaying it wrongly. The
  browser's `preambleProfile` takes the whole transcript and a horizon in
  operations (it was handed a line prefix), and its session tap links the
  line an operation took after it ran (`Positioned.linked`), so a replay
  that ran out links none, as natively. `transcript::operations` (browser:
  `operations`) is a lazy iterator, never materializing a count. The
  browser's `PreambleProfile.entropyWords` is a `bigint` (exact, saturating
  at 2^64 − 1 as natively), and a `ReplayingStore` whose `until` is past
  the transcript's end throws `CONFLICT`.

#### namecode (0.2.0)

- **Breaking —** `encode("")` is `"_N_"`; every `_N_`-prefixed input is
  encoded, so `encode` is no longer idempotent; `decode` rejects uppercase
  digits and non-canonical input. MSRV 1.96.
- **Breaking —** CLI: `decode` answers a string `encode` passes through
  with itself, so `namecode encode | namecode decode` is the identity (it
  used to exit 1 on passthroughs); any `--option` other than `--strict` is a
  usage error (exit 2). The published package excludes the website
  (`site/`). SPEC.md no longer claims a frozen 1.0 format.

#### Workspace-wide

- **Breaking —** `#[non_exhaustive]` on public enums and configuration and
  data structs throughout (named per crate above). Deliberately exhaustive:
  guest `sdk::Ret` and serde-store `ExplicitOption` (a newtype whose tuple
  constructor is the API).
- Dependencies: `wasmtime` is a caret requirement for libraries (only `fw`
  pins `=48.0.1`); `rand` 0.9; featherweight-runtime's `serde_yaml`
  (archived, RUSTSEC-2024-0320) replaced by `serde_norway`; unused
  dependencies removed (including core-store `unicode-ident`, service
  `async-trait`, path-macro `proc-macro2`). `collection_literals` is only a
  dev-dependency of core-store.

### Removed

- core-store: `Path::{from_ll_unchecked, to_ll_path, try_from_ll_path,
  from_validated_components}` (`from_ll_unchecked` was an unsound safe
  function; use `as_ll`/`into_ll`/`validate`), `PathComponent::validated_str`, public
  `Path::validate_component` (use `PathComponent::try_new`),
  `Format::{is_json, is_protobuf, is_value}`, `LLToCore`, `AsyncLLToCore`,
  `AsyncCoreToLL`, `OnlyReadable`, `OnlyWritable`, `SubStoreView`, nine
  `OverlayStore` methods (`add_layer`, `add_read_only_layer`,
  `add_write_only_layer`, `remove_layer`, `layer_count`, `unmount_subtree`,
  `has_route`, `route_count`, `mounts`) and the public `RouteTarget`,
  `MountInfo`, `PathError::InvalidPath`, the duplicate
  `overlay_store::Store` trait (use the root `Store`),
  `Reference::is_reference` (use `Reference::from_value(v).is_some()`), and
  the public `path_trie` module (`PathTrie` and `PathTrieIter` are at the
  crate root).
- ll-store: `ll_path`, `ll_path_from_strs`.
- serde-store: `read_json*`, `write_json*`, `write_as*` (use
  `write_typed*`), `validate_value`, `MultiCodec::with_json`, and the
  re-exports `PathError`, `Store`, `AsyncStore`, `DetachedStore`,
  `SyncToAsync`, `SyncToAsyncLL`, `AsyncLLReader`, `AsyncLLWriter`,
  `AsyncLLStore`, `AsyncCoreToLL`, `AsyncLLToCore` (import the survivors
  from core-store).
- json_store: `InMemoryStore`, `in_memory`, `value_utils` (use
  `MemoryStore`).
- service (including the merged handles crate): `SyncBridge` and the
  `sync-bridge` feature, `TailLog`, `TailPage`, `ByteStream`, `ByteChunk`,
  `HandleProtocol::{close_wait, close_complete}`, the handles re-exports of
  core types (`Error`, `Path`, `Record`, `Value`, `Detached*`),
  `RetainedBytes`, `Lease::strong_count`, `SupervisedProtocol`/
  `SupervisedHandle` (use `HandleConfig::with_owner`), `TailRead` (use
  `Page`), the `CancelToken` re-export at the crate root (use
  `structfs_service::handles::CancelToken`), the async/detached
  reader/writer impls on `Client`, and `OwnerHandle::open`/`OwnedResource`
  (open through a `HandleStore` configured `with_owner` instead).
- state: the profiles crate's `Token` re-export (use
  `structfs_state::Token`).
- http: `SerializableReference`, `SerializableTypeInfo` (core `Reference`
  derives serde with the same wire form).
- sys: `write random/bytes`.
- repl: the `{"type":"structfs"}` mount (never implemented), the `help`
  mount type and `MountConfig::Help` (it built an empty, never-indexed help
  store; `/ctx/help` is built in), `ContextError::Http`,
  `StoreContext::{read_as_json, write_json}`, and test-only public API:
  `HelpStore::handle`, `DocsIndex::{list_topics, list_topics_full}`,
  `RegisterStore::{get, set, list}`, `store_context::parse_register_path`.
- structfs facade: the `profiles` feature and module (use `state`), and the
  root re-exports listed under Changed.
- featherweight-runtime: `Runtime::with_handle`, argument-less
  `Runtime::new`, `Default for Runtime`, the `Runtime::with_*`/`register_*`
  builders (moved to `RuntimeConfig`), `Runtime::with_provider_limits`,
  `SessionBudget`/`SessionPermit`/`SessionLimits`/`SessionBudgetSnapshot`/
  `SessionUsage`, `DriverCapabilities`, `DriverControl`,
  `AssemblyInstance::{driver_control, provider_owner}`,
  `CoreWasmEngine::epoch_interval`, `Metering::disabled`,
  `CoreWasmBlock::from_file`, and the sync `Reader`/`Writer` impls on
  `HostStore` and `GrantStore`.
- featherweight-component: `WasmBlock`; `WasmBlockState` is private.
- featherweight-guest: `sdk::structfs_read` / `sdk::structfs_write` (use
  `sdk::read_typed` / `sdk::write_typed`, the one byte-level API).

### Fixed

- core-store: `MemoryStore` could hold a key with no address (`a-b`
  written inside a map value), a `_N_` component could reach a plain key a
  second way, and writing through a spelling inserted a shadowing literal
  key.
- json_store: the tagged JSON encoder could write values deeper than its
  decoder accepts; a persisted Null root reopens as an empty store.
- service: handle budgets were checked per (scope, owner), so one state
  view bound to many owners could hold `handles` per owner, and one
  principal holding its whole budget made every other view `Overloaded`;
  they are per scope with a global ceiling. A full fault table evicted the
  globally oldest fault, so a scope within its own bound could lose its
  faults to a noisy one. Unsupervised handle joins were never awaited when
  the store closed a handle itself or a release future was dropped;
  `HandleStore::join` awaits them, and a dropped `join` hands its
  unfinished joins back to the store. `HandleStore` no longer leaks a
  tombstone per abandoned release, reaps owner-cancelled and aged-out
  handles, no longer leaves supervised handles as zombies after an owner
  closes during open, and reports a panicking protocol `close` as a cleanup
  failure instead of unwinding through the release. `CancelOnDrop` no
  longer cancels a call that completed.
- state: validation no longer re-encodes the whole tree per mutation under
  its lock; faults cannot exhaust handle slots or be read, released or
  evicted by other views.
- http: `HttpClientStore` root writes of arbitrary maps POST instead of
  silently sending a GET, and a mistyped request never becomes a POST; a
  panicking executor fails its background request instead of leaving it
  pending.
- sys: unbounded `len/{n}` allocation, negative sleep/seek wrap-around,
  `random/bytes` failures on `/+=` encodings; listed environment variables
  whose names are not path components (`_`) did not read back;
  `SysStore::rooted`, recommended for less-trusted callers, exposed the
  whole process environment and let them change the process cwd; listed
  keys that did not read back (fs `meta/type`, `meta/handles/{type,items}`,
  `handles/items`, `results/items`, `meta/handles/{id}/state`, the dangling
  `meta/handles/{id}` `encoding` and `at` References; docs `docs/title` and
  `docs/{topic}/{key}`; proc `self/args/0`, `self/env/{name}`).
- repl: `mounts`/`ls` were advertised but unimplemented; the prompt's mount
  count; inputrc comments switched to vi; `help` ignored most of what the
  docs stores serve; `write @x null` stored a Null instead of deleting;
  `recording` mounts refused any directory with a name that is not a path
  component (every `fw-demo` recording), and their root listing did not
  read back; `IoHost` could not be implemented outside the crate; `cd @reg`
  failed; `write /x 42` highlighted `42` as part of the path; listed keys
  that did not read back (`docs/title`, `docs/{section}/{key}`, help
  `meta/{topic}/{field}`, registers `docs/{key}`); the help docs redirect
  example is `/ctx/help/ctx/sys`, and the "Make HTTP request" example uses
  the execute-on-read `/ctx/http_sync` broker.
- featherweight-runtime: a wasm block with an async or service
  session/transcript store no longer panics on `block_on` inside a runtime.
  Under `Determinism::Simulation`, a block whose driver panicked (or whose
  task was dropped) held the scheduler's turn forever and wedged every other
  block, and component blocks calling a peer held the turn and timed out;
  every way a run ends now leaves the schedule, and component blocks park.
  `iso/proc` spawned compiled artifacts and read definition files on an
  async worker, stalling other tasks. The `/iso` surface advertised
  sections that read absent; `iso/self` omitted `args`. A seeded seek past
  a `time/after/{ms}` wait resumed with the virtual clock behind a straight
  run. Owned execution (`start_sync`/`start_async` and
  `ExecutionOwner::join`) no longer panics: a run whose worker never started
  returns the host with `ExecutionLost`; a host that panicked is returned
  with `host_panicked` set; the host is lost only if the engine panics
  outside every guarded region, which `join` reports as `HostPanic`. A
  failed `instantiate` deregisters every block it created (nested
  included), joins started driver tasks under the cleanup supervisor, and
  releases transcript-key claims. Released spawn handles shut children down
  under supervision; driver task handles are stored atomically with
  spawning; `iso/stdio/stdin` runs on the blocking pool and honours
  shutdown; timers end with the block; `iso/meta` lists every served path;
  simulation handles deadlocks in a deterministic order.
- featherweight-wasi: a write after a huge seek grew the file without bound
  and offset arithmetic could overflow.
- featherweight site: `build.sh` compiles the TypeScript browser host
  (`npm run build`) and serves its `.js` output; it copied `.mjs` files
  that no longer exist.
- namecode: non-canonical inputs broke round-trips (debug panic).
- tooling: `tests/embedding` exercises owned execution (`start_async` under
  a `CleanupSupervisor`, `ExecutionOwner::close`/`join`) as an outside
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
