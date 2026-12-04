# Turns, Checkpoints and Inspection

**Status: Draft — stages 1, 2a, 2b and 3 implemented in the reference runtime**
(stage 1: *Turns*, *Transcript Additions* and *Turns Under Determinism*;
stage 2a: *Holds*, step, *The Management Store* and the parts of
*Controlling turns* that need no checkpoint; stage 2b: *Checkpoints* —
taking, the page and blob stores, incremental capture, restoring,
`accept`, `checkpointable`, checkpoints as values, through `fw` too;
stage 3: *Observation* — the observation path, confined observation
turns, the arena, in-place rollback, forks and live views, with `fw
restore --observe` and `fw --record`'s observation log). The browser host
has stage 1 but *Turns Under Determinism*, holds, the management store,
checkpoints (network state included) and observation, one turn-driven
Block per instance; `Simulation` is later (*What Changes From Today*).
**Units** — several declared units (`turn.units`, `turn_limit`),
targets in any unit, breakpoints at `blocks/<b>/breakpoints`
and the built-in `time` unit — are implemented in the reference runtime
and `fw` (`--at BLOCK@UNIT=N`), and in the browser host (seeks by
`seekStamp`, and a restore's `until`; under its seeded sources for
`time`).

Spec 12 defines a checkpoint as "a memory image plus a transcript cursor,
taken at a quiescent point", and says a time-travel debugger follows from
that. Spec 13 says this release defines no interface for it. This chapter
supplies the interface, in three parts that depend on each other:

1. **Turns.** An optional core-binding export, `turn(budget)`, lets the
   runtime drive a Block in bounded steps. A turn never waits on a
   declared-blocking read, and the boundary between two turns is a
   quiescent point.
2. **Checkpoints.** When every Block of an instance is at a boundary, the
   runtime can capture the instance as a **value** in the management store
   (spec 08). Memory lives in a content-addressed page store, and the
   definition and artifacts live in a content-addressed blob store.
   Restoring a checkpoint creates a fresh instance, in this process or
   another one.
3. **Observation.** Requests on a dedicated observation path are served in
   unrecorded **observation turns**. On a paused instance, the runtime rolls
   back every page an observation turn wrote, so inspection costs the pages
   the turn touched. On a running instance, the same path serves **live
   views** such as a framebuffer, under the Block's observation obligation.
   Restoring a checkpoint as a paused fork inspects the past.

Transcripts (spec 12) gain two things: block-supplied **stamps** in the
Block's own units, so a seek can target "unit N" in any unit the Block
declares, and a declared **replay key**, so a replay with the wrong engine
is refused up front. A Block may declare several units, such as the
instructions it retires and the time of a machine it simulates, and the
management side can stop it exactly at a point named in any of them
(*The manifest*, *Seek to a unit*, *Breakpoints*).

Everything below is paths and values. There is no Rust checkpoint API and
no debugger ABI, following spec 08: "there is no separate management
API". A runtime MAY implement the paths with an in-process fast path, such
as page storage shared with the engine. Copying every page through store
Values is not required, as long as the paths answer as specified.

## Terminology

- **Turn**: one call of a Block's `turn` export. This is not the
  deterministic scheduler's turn token (spec 12; the reference
  `turnstile`). This chapter calls that token a **scheduler grant**.
- **Turn-driven Block**: a core-wasm Block that exports `turn`. A
  **run-driven Block** exports only `run`.
- **Unit**: a measure a turn-driven Block declares and counts, such as
  `x86-instructions`, `ticks` or the simulated time of a board it
  emulates. The Block defines and counts it. The runtime does not. A
  Block declares one unit or several (*The manifest*).
- **Primary unit**: the unit of `turn(budget)`, of the manifest's
  `quantum`, and of `turn_stamp`. A Block that declares one unit has only
  its primary unit.
- **Stopping point**: an instant inside a turn at which the Block could
  return `0` (between two of its own steps, such as two interpreted
  instructions). A unit's counter has a value at every stopping point.
- **The `time` unit**: the runtime's own measure, the Block's virtual
  `iso/time/monotonic` in nanoseconds (*The `time` unit*). It needs no
  declaration and is never a budget.
- **Breakpoint**: a point in some unit at which the runtime stops a
  Block, set by the management side (*Breakpoints*).
- **Boundary**: the instant between two turns of one Block, when no guest
  frame is on the stack and no operation is in flight.
- **Quiescent instance**: an instance in which no turn is in flight, so
  every Block is at a boundary.
- **Hold**: a counted request to keep an instance quiescent (*Holds*).
- **Fork**: an instance restored from a checkpoint.

## Turns

### The export

A core-wasm module (spec 11) MAY export, beside `run`:

```wat
(func (export "turn") (param $budget i64) (result i32))
;; 0 running (budget spent), 1 idle, 2 finished, 3 stopped
```

| result | name | meaning | what the runtime does next |
|---|---|---|---|
| `0` | running | The Block spent its budget and has more to do. | Calls `turn` again, unless the instance is held. |
| `1` | idle | Nothing to do until something in its wake set happens. | Arms the wake set and calls `turn` when a wake fires. |
| `2` | finished | The run is over. | Ends the run, as `run` returning would. The exit code is the one written to `iso/shutdown/complete`, or `0`. |
| `3` | stopped | The Block halted before spending its budget, at a point of its own choosing (a breakpoint, or a stop-at it was asked for). | Takes a hold on the instance (*Holds*). The Block gets no ordinary turns until the management side releases it. |

Any other result, or a trap, fails the Block as a trap in `run` does. A
negative budget is never passed.

`budget` is always in the Block's primary unit. A Block that declares
several units (*The manifest*) also exports a **limit** for the next turn
in any of them:

```wat
(func (export "turn_limit") (param $unit i32) (param $budget i64))
```

- **`turn_limit(unit, budget)`** arms a limit for the next turn only:
  that turn also returns `0` at the first stopping point at which unit
  number `unit`'s counter has advanced by `budget` since the turn began,
  if it gets there before its own budget is spent. Units are numbered by
  their index (*The manifest*), which the Block computes from its own
  declaration (the runtime serves no list of them). The runtime calls it
  at a boundary, at most once per unit before one turn, and never for
  the primary unit (index `0`), whose target is the turn's own budget.
  The Block keeps the limits until the next call of `turn` returns, then
  forgets them. A limit changes only where that turn ends.
- **A budget in another unit** is a limit with an unbounded primary
  budget: `turn_limit(u, b)` followed by `turn(i64::MAX)`. The fuel and
  epoch backstop bounds that turn as it bounds any other. A Block MUST
  treat a budget that would carry its primary counter past `i64::MAX` as
  unbounded (it saturates, never wraps).
- The runtime passes only declared unit numbers and positive budgets. It
  calls `turn_limit` only for management-side reasons: a seek or `until`
  landing in another unit, a `step` with a `unit`, and breakpoints
  (*Breakpoints*). Ordinary turns the host chooses on its own have no
  limits.
- Calling `turn_limit` is not a turn. It performs no operation, adds no
  transcript line of its own (the limits are recorded on the next turn
  line, *Turn lines*), and is part of the turn it limits: the observation
  rollback base and the `written_pages` union treat the pair as one call
  into the Block. A trap in `turn_limit` fails the Block as a trap in a
  turn does.

A module that exports both `run` and `turn` is driven by `turn`, and
`run` is never called. A module that exports only `run` behaves exactly
as spec 11 says. Nothing in this chapter applies to it except the replay
key, and an instance containing one cannot be held (*Holds*).

### The manifest

A turn-driven Block declares its unit, or units, in its manifest (spec
01):

```json
{
  "serialization": "application/cbor",
  "turn": {"unit": "x86-instructions", "quantum": 20000000},
  "replay_key": "zaqaru/accel-3"
}
```

- `turn.unit` (string, required when `turn` is exported and `turn.units`
  is not given): the name of the budget's unit, the Block's only unit. A
  module that exports `turn` without declaring `turn.unit` or
  `turn.units` is refused at load (`invalid_argument`). So is a manifest
  that declares `turn` for a module that does not export it.
- `turn.quantum` (positive integer, optional): the budget the Block
  suggests for an ordinary turn, in the primary unit. The host chooses
  each budget, and MAY replace every Block's quantum with one of its own.
  Without a quantum or host configuration, the reference runtime uses
  `1_000_000`. (The reference runtime's host setting is noted in the
  `featherweight-runtime` README.)
- `turn.units` and `turn.primary`: several units, below.
- `replay_key` (string, optional, any Block): see *The replay key*.
- `observation_arena` (`{first, pages}`, optional): see *The observation
  path*.
- `caches` (a list of `{first, pages}`, optional): memory whose contents
  may differ without changing what the Block does; see *Declared caches*.

**Several units.** A Block whose progress is measured in more than one
way declares each measure as a unit, mapping its name to the exported
global that counts it, and names the primary one:

```json
{
  "serialization": "application/cbor",
  "turn": {"units": {"instructions": "turn_stamp", "board_ms": "board_stamp"},
           "primary": "instructions", "quantum": 20000000},
  "replay_key": "zaqaru/accel-3"
}
```

- `turn.units` maps each unit's name to the name of an exported mutable
  `i64` global, its **counter** (*The stamp*). `turn.primary` names the
  primary unit, whose counter is `turn_stamp`. A manifest declares
  `turn.unit` or `turn.units`, never both. `{"unit": u}` means exactly
  `{"units": {u: "turn_stamp"}, "primary": u}` except that it does not
  require `turn_stamp` to be exported, so every manifest valid today
  (except one naming its unit `time`, below) stays valid and means what
  it meant.
- **Indexes.** Units are numbered for `turn_limit`: the primary unit is
  `0`, and the others follow in ascending order of their names' UTF-8
  bytes. (A JSON object's key order is not kept by StructFS Values or by
  the canonical interchange form, so the order the manifest happens to
  list them in cannot be the index.) The Block computes the same order
  from its own declaration. In the example, `instructions` is `0` and
  `board_ms` is `1`.
- **Names.** A unit name in `turn.units` is 1 to 64 bytes of UTF-8 with no
  `@`, `=`, `/` or control character. A legacy `turn.unit` keeps today's
  rule (any non-empty string). **No unit, `turn.unit` included, may be
  named `time`**, which names the runtime's built-in unit (*The `time`
  unit*). Refusing it is cleaner than renaming the built-in where a
  legacy unit holds the name: a unit name then has one meaning in every
  place it is written (a breakpoint's read, `hit`, a checkpoint, an
  import, a `step`), with nothing that depends on which Block wrote it.
  No known manifest uses it (the fixture declares `ticks`, zaqaru
  `x86-instructions`), and today's reference runtime, which accepts any
  non-empty `turn.unit`, gains that one refusal.
- **Validation**, at load, each a refusal `invalid_argument` naming the
  field:
  - `turn.units` is not a map of at least one and at most 8 units, or a
    name breaks the rules above (`turn.unit: "time"` included);
  - the manifest's JSON repeats a key in `turn.units` (the manifest is
    parsed refusing duplicate keys, as the boundary codec does, so a
    repeated name is never silently dropped);
  - a unit's counter is not a string, names no export, names an export
    that is not a global, or names a global that is not a mutable `i64`;
  - two units name the same global;
  - `turn.primary` is absent while `turn.units` has more than one unit
    (with exactly one, it defaults to that unit), names no unit of
    `turn.units`, or is given beside `turn.unit`;
  - the primary unit's counter is not `turn_stamp`;
  - `turn.units` has more than one unit and the module does not export
    `turn_limit` as `(i32, i64) -> ()`. A Block that declares several
    units but cannot be given a limit in them could be stopped in none
    but the primary, so it is refused rather than half served. A module
    with one unit MAY export it (the runtime never calls it, having no
    unit but the primary to limit); its signature is checked the same
    way.

### Declared metering

The budget is in the Block's unit, and the runtime cannot enforce a unit
it does not define. The budget is therefore **declared metering**:

- The Block MUST NOT spend more than `budget` units in one turn. It MAY
  spend fewer only when it returns `1`, `2` or `3`.
- **Every unit is met exactly, at the first stopping point.** For a
  budget or a limit of `b` in any declared unit, the primary included,
  the turn that returns `0` because of it stands at the **first**
  stopping point at which that unit's counter has advanced by at least
  `b`, never a later one. The primary unit advances by at most one
  between two stopping points, so there the counter has advanced by
  exactly `b`, as the rule above says; but a counter may stay at one
  value across several stopping points (a guest's bookkeeping after a
  slice, which spends no units), and the turn returns at the first of
  them, before that bookkeeping. Another unit may be **coarse**: a
  board's simulated time advances by each instruction's cycles, so its
  counter may step past `b`, and the turn stops at the first stopping
  point at or past it. A turn with several budgets in force (its own and
  its limits) returns `0` at whichever of them it reaches first.
- **Other results win.** At a stopping point where the Block would return
  `1`, `2` or `3`, it returns that result, whether or not a budget or
  limit is reached there too. The runtime treats a breakpoint reached at
  such a point by the counters it reads (*Breakpoints*), never by the
  result.
- This tightens `turn(budget)` for existing guests: before units, a
  guest that ran on through the count-`N` bookkeeping and returned `0`
  after it was conforming; now it returns `0` before it, and performs it
  as the first act of the continuation (*Seek to a unit*). Such a guest
  (zaqaru's kernel is one) records differently once it conforms, so its
  old transcripts do not replay against the new build: it changes its
  `replay_key` with the change, and the mismatch is refused before start
  rather than found as a divergence. A guest whose count-`N` work
  already preceded the stopping point (the fixture `turn-counter` does
  it inside the tick's iteration) records exactly what it did before.
- A zero-budget turn spends nothing in any unit: no declared counter
  moves in a `serve` or `observe` turn.
- The runtime enforces only what it does define. Its fuel and epoch
  limits (spec 13, *Budgets and observations*) remain as a **backstop**:
  a turn that exhausts the backstop traps (`resource_limit`, "the turn
  exceeded its backstop"). A host should set the backstop well above what
  an honest turn costs.
- The runtime records the Block's own count. When the module exports
  `turn_stamp` (below), the runtime reads it after every turn and reports
  it as a driver counter in the declared unit, next to a `turns` counter
  (`iso/execution/budget` `units`; the reference `DriverCounter`). A Block
  with several units has each counter reported the same way, in its unit.
  The counters' names are the runtime's, apart from every unit name: the
  reference names the primary's `stamp` and every other unit's
  `stamp:<unit>`, so a unit named `stamp` or `turns` is reported apart
  from the driver's own.

### Continuation and split invariance

A turn begins for one of these reasons, which the Block can read at
`iso/turn/woke` (*The wake set*):

| `reason` | the turn follows |
|---|---|
| `start` | instantiation; the first turn of a run (a management `step`'s too, on a Block not started yet) |
| `budget` | a `running` return |
| `step` | a `running`, `stopped` or `idle` return, run by a management `step` |
| `wake` | an `idle` return, after a wake fired |
| `serve` | anything; a zero-budget turn the runtime runs so the Block serves Requests (*Holds*) |
| `restore` | a restore of a Block captured `running` or `stopped` |
| `observe` | anything; an unrecorded zero-budget turn serving observation Requests (*Observation*) |

A turn whose reason is `budget`, or `step` after a `running` or `stopped`
return, is a **continuation**. A `step` after an `idle` return is an
ordinary turn that is not a continuation: the Block may drain its mailbox
and act on its wakes, as after `wake`. The Block tells the two kinds of
`step` apart by its own last return value, never by `woke`. A
continuation MUST behave as if the previous turn had not ended. It MUST
NOT perform an operation, or change state, that the Block would not have
performed or changed at the same unit count in one longer turn. In
particular, it MUST NOT serve Requests or poll its mailbox as its first
act, unless the longer turn would have done so at that point: work due at
the count where the previous turn stopped, which the previous turn left
by returning at the first stopping point (*Declared metering*), is the
continuation's first work. It MAY read `iso/turn/woke` (which is not an operation, and which a
Block needs to tell `serve` from `observe` at budget 0), but it MUST NOT
act differently because `woke` reads `budget` or `step`. The Block
performs operations only at
points its unit counts determine (for example "every 100 ticks", or
"every millisecond of board time"), or in
turns whose reason is `start`, `wake`, `serve` or `restore`, or `step`
after an `idle` return.

**Split invariance** follows. From any boundary state, `turn(a)` returning
`0`, followed by the continuation `turn(b)`, MUST reach the same memory
(outside its declared caches, below), the same mutable globals and the
same sequence of boundary operations as `turn(a + b)`. Turn lines are not compared, because they record the
runtime's calls. `iso/turn/woke` is not compared either, because it is not
an operation (*The wake set*). The runtime relies on split invariance when
it splits a recorded turn (*Seek to a unit*) and when it steps a Block. It
cannot check it in general. The fixture tests below check it for the
reference guest, and the split check (*Conformance*) checks it for any
guest, run by its author.

**Split invariance holds in every unit.** A turn is a run toward a
**target** in the primary unit (the counter at the turn's start plus the
budget), and a limit is a target in its own unit. Stopping on the way
MUST NOT change where the run goes: from any boundary state, a turn that
returns `0` at a target `T1` in any declared unit (by its budget or by a
limit), followed by continuations toward the remaining targets, MUST
reach the same memory, mutable globals, boundary operations and counters
as one turn toward those targets, at the same stopping point. A
continuation's budget and limits are the targets less the counters where
the previous turn stopped (for a coarse unit, that may be less than the
difference of the budgets, and when it is `0` or less that target is
already met). The runtime computes them from the counters it reads, never
from the budgets it passed.

**Declared caches.** An interpreter-like guest keeps state that depends on
where its turns end without changing what it does: a decoded-block cache,
an accelerator's traces, the dead frames of a shadow stack below its
stack pointer at a boundary. zaqaru's ported guest, split at seven counts
in 20 million instructions, reached the same counters, globals and guest
memory every time, and 18 to 48 pages of such caches differed. A Block
declares that memory in its manifest:

```json
{"turn": {"unit": "instructions"},
 "caches": [{"first": 1, "pages": 1}, {"first": 11563, "pages": 512}]}
```

- `caches` is a list of page ranges, each `{"first": p, "pages": n}` (64
  KiB wasm pages, `n` positive, within a 32-bit memory), as the
  observation arena is spelled. A malformed list is refused at load
  (`invalid_argument`), and so are ranges that overlap, ranges past the
  Block's memory (its declared `memory.max`, or its memory once
  instantiated when it declares none), and caches that cover every page
  of the memory present once instantiated (its `start` function's growth
  included), whatever `memory.max` allows: those would
  opt the Block out of the memory comparison altogether. Any smaller
  share is the Block's to declare, and the split check reports the pages
  it left out with its result. The Block's `turn` lists them (`caches`).
- The promise is the Block's: what those pages hold at a boundary may
  differ between a turn split and not split, and the difference changes
  nothing the Block does afterwards. Split invariance holds for every
  other page, for the mutable globals, operations and counters, exactly
  as before. A cache whose contents decide an operation, a counter, a
  global or another page breaks split invariance, and the difference
  shows there.
- Only split comparisons leave them out: the split check (*The split
  check*) and any other comparison of a split run's state with a
  straight one. Captures, restores, observations and verification treat
  them as any memory: a checkpoint holds them, a restore restores them,
  and an in-place observation rolls them back.
- Undeclared memory is compared strictly. There is nothing to declare
  page by page at run time: the ranges are fixed in the manifest, so a
  guest places its caches (and its stack) in ranges it reserves.

*Why the manifest.* The other options were an export the runtime calls
to learn the ranges (or a guest digest of its architectural state) at
each comparison. Either runs guest code at the boundary being compared,
which changes the state it reports on and is one more export every host
must call the same way; a digest would also make the check trust the
guest's notion of what matters for all of memory, rather than for the
pages it names. A manifest field is data the host reads once, checks at
load, and that any tool sees (it is the Block's own description, as its
units and observation arena are), and a page range is the unit a
checkpoint already names.

### The stamp

A turn-driven Block SHOULD export its running count as a mutable global:

```wat
(global (export "turn_stamp") (mut i64) (i64.const 0))
```

- `turn_stamp` is the number of units the Block has executed since its run
  began. It MUST NOT decrease.
- It MUST be current whenever the Block calls an import and whenever a
  turn returns. An interpreter that keeps the count in a local stores it
  to the global before each import call.
- The runtime reads the global and never writes it, except when it
  restores a checkpoint (as it restores every mutable global). Reading a
  global is not a call into the guest, so the runtime can stamp every
  boundary operation without breaking spec 11's reentrancy rule.
- A run-driven Block MAY export `turn_stamp` too. Its entries are stamped,
  but it has no turns to seek by.

**Every unit has a counter.** A Block that declares `turn.units` exports
each unit's counter, the global the manifest names for it (`turn_stamp`
for the primary). The rules above apply to each: the count of that unit
since the run began, never decreasing, current at every import and every
return, read and never written by the runtime outside a restore. A
coarse unit's counter is current at stopping points: between two of
them, it holds the value at the last. The runtime reads every counter
after every turn and at every import, so a Block's **stamp** is then the
set of its counters' values (*Stamps on entries*). With one unit, the
stamp is `turn_stamp` alone, as before.

### A turn never waits on a declared wait

Within a turn, the runtime guarantees:

- **Declared-blocking reads never wait.** A read whose path is described
  `blocking: true` (spec 09, *Blocking Paths Are Declared*) is tried once.
  If it would answer at once, it answers. Otherwise it answers as if its
  wait had timed out at once. The default answer is **absent**. A
  descriptor MAY say otherwise with an `expired` field, whose value is
  `"absent"` or `"deadline_exceeded"`:

  ```json
  {"readable": true, "blocking": true, "consuming": false,
   "expired": "deadline_exceeded", "template": "jobs/{id}/wait"}
  ```

  The `/iso` surface answers absent everywhere. That covers
  `iso/server/requests` with an empty mailbox (shutdown still answers
  Null), `iso/stdio/stdin` with no line waiting, `iso/time/after/{ms}`
  (which never sleeps in a turn), `iso/console/ready`, and the `proc`
  waits. Without a console, `iso/stdio/stdin` answers absent in a turn
  **always**: its line source cannot be tried once without taking the
  line, so a turn never reads it. With a console, stdin lines share the
  console's queue and are tried once like `rx`. A turn-driven Block that
  needs input reads `iso/console/rx/{max}` and waits on
  `iso/console/ready` through its wake set.
- **Descriptors known only from a pin.** `expired` is not part of a class
  record (spec 12, *Classes Declared by Stores*), because a replay
  performs no read and has no use for it. A descriptor the runtime learned
  live keeps its `expired`. One it knows only from a class record, which
  is the case after a seek's handoff for a path a pin covers, answers
  **absent** when it expires. A store whose blocking paths declare
  `deadline_exceeded` therefore answers absent for those paths in the
  continuation of a seek, until the runtime learns the descriptor live
  again (open question 13). A class record does keep `readable: false`
  for an `observation` path, so a continuation knows a sink (*Sinks*)
  from its record alone.
- **"Tried once"** means the runtime polls the store's future once and
  drops it if it is not ready (in Rust, with a no-op waker). A store MUST
  NOT take anything away, or change anything, on a poll that does not
  complete. A spurious "not ready" is allowed, because the wake set
  retries.
- **Every other operation is an awaited call.** Writes, reads of paths
  described non-blocking, and reads on host stores with no meta lens
  (spec 12, *Classes Declared by Stores*) are awaited. The turn is
  suspended in wall-clock time. As for any operation today, the wait is
  bounded by the execution scope's deadline when the host sets one
  (`deadline_exceeded`), and by the backstop. A call to a held callee ends
  after its serve turn (*Holds*).
- **Peer Blocks.** An operation routed to another Block is a call as
  above. A turn-driven callee serves it in its own turns, in a `serve`
  turn if necessary (*Holds*). A read of a peer path that the peer's
  descriptor declares `blocking` is not sent. It answers the expired
  answer at once, and the Block waits for it through its wake set instead.

A Block expresses waiting only through its wake set.

### The wake set

Before it returns `1`, a Block says what should wake it by writing its
**wake set** to `iso/turn/wake`:

```
write iso/turn/wake {
  "watches": [
    {"path": "services/network/tcp/ready/wait", "tag": "net"},
    {"path": "iso/console/ready", "tag": "tty"},
    {"path": "iso/console/tty/size/changed/7", "tag": "resize"}
  ],
  "deadline": {"monotonic_ns": 81234000000}
}
→ iso/turn/wake
```

- Each `watches` entry is exactly an `iso/watches` arm payload (spec 09,
  *Watches*): a path in the Block's own namespace, and a tag. The same
  descriptor rules apply: the path must be `blocking` and not `consuming`,
  described by its store's `meta`, and its template must be pinnable. They
  are checked at the write, with spec 09's arm-time refusals in spec 09's
  order (`forbidden`, `invalid_argument`, `resource_limit`). Under
  `Simulation`, a watch whose target is served by a peer Block is refused
  `conflict` ("a peer-served wait cannot be evaluated at a scheduling
  point"), after the routing check and before the peer is asked for its
  descriptor. The same refusal applies to an `iso/watches` arm of a
  turn-driven Block under `Simulation`. A refused wake set is the
  write's answer, and the previous wake set stays in place. At most 64
  watches are allowed; more is `invalid_argument`.
- `deadline.monotonic_ns` is an instant on the Block's own
  `iso/time/monotonic` scale. That scale is the virtual clock under
  determinism, and it continues across a restore (*Time and entropy*). A
  deadline at or before now fires at once.
- The wake set **persists** until it is rewritten, so an idle loop that
  waits on the same things need not write it again before each idle
  return. `write iso/turn/wake null` clears it.
- Two wakes are implicit and cannot be cleared: **a mailbox event** (any
  event on `iso/server/requests`) and **shutdown** being requested.
- `read iso/turn/wake` answers the current wake set, or absent when there
  is none.

When a turn returns `1`, the runtime arms the wake set. When any wake
fires, it disarms the rest and calls `turn`. A wake set takes no mailbox
event reservations, because its wakes are not events and nothing is
delivered.

`iso/turn/woke` says why the current turn began:

```
read iso/turn/woke
→ {"reason": "wake", "mailbox": false, "shutdown": false,
   "deadline": false, "watches": ["net"]}
```

`reason` is one of those in *Continuation and split invariance*.
`watches` lists the tags whose targets were ready when the runtime
checked, in wake-set order, and more than one may be listed. A watch
whose target read is refused or fails while the Block is idle (an
unwired path, a released handle, a store error) **counts as fired** and
is listed, just as a failed `iso/watches` watch delivers its `ready`
event with an error (spec 09). The Block learns the error by reading the
target itself. The value is
fixed when the turn begins and is recorded **on the turn's turn line**
(*Turn lines*). Reading it is therefore not a transcript operation. A
replay answers it from the turn line being replayed, and the remainder of
a split turn answers `{"reason": "budget"}`. A Block may ignore it and
probe everything itself with non-parking reads.

`iso/turn` reads as `{unit, wake?, woke}`, by spec 04's rule that every
section reads as a map. `unit` is the primary unit's name. The surface
adds nothing for further units: a Block knows its own declaration. The surface's `meta` describes `turn/unit`
(`readable`), `turn/wake` (`readable`, `writable`) and `turn/woke`
(`readable`). None is `blocking`. `turn/unit` and `turn/wake` reads are
class `input`, and `turn/wake` writes are recorded as acknowledgement plus
digest, like `iso/watches` arms. `turn/woke` is described class `input`,
but its answer is recorded on the turn line rather than as an entry. A
run-driven Block that reads or writes `iso/turn/*` is refused
`not_found`. Unknown `iso/` paths answer absent today. This chapter makes
`iso/turn` refuse explicitly, so that a run-driven Block cannot mistake
"no turn" for "no wake set".

### Driving

The runtime drives a turn-driven Block as follows:

```
status ← "start"                        # the scheduling state: last ordinary result
loop:
    while held and no serve, step or observation is due: wait
    if an interleaved turn is due:      # serve or observe; see below
        run it; apply its result by the interleaved-turn table; continue
    breakpoints written since the last boundary take effect (missed ones removed)
    budget, limits ← host's choice (quantum, step, a split seek, or the rest
                     of a trimmed turn), trimmed by the breakpoints in force
    record the turn line {budget, limits?, woke}  # woke derived from status
    turn_limit(u, l) for each limit; result ← turn(budget)
    record the turned line {result, stamp}
    hit ← every breakpoint in force whose counter has reached its at
    match result:
        0 running  → status ← running; if hit: status ← stopped; take the
                     Block's stop hold (Breakpoints)
        1 idle     → status ← idle; if hit: take the stop hold (idle; the
                     wake set is armed at the release, as under any hold);
                     arm wake set unless held; wait for a wake, shutdown,
                     an owed serve turn, a pending observation Request,
                     a step, or a hold (the loop's top runs whichever is due;
                     an interleaved turn leaves the Block idle and waiting)
        2 finished → drop hit; end the run
        3 stopped  → status ← stopped; take the Block's stop hold (one, hit or not)
```

- **Shutdown.** Graceful shutdown (spec 05) sets `iso/shutdown/requested`
  and wakes an idle Block. Holds end with the instance (*Holds*). An
  instance that is not held keeps having `turn` called until it returns
  `2` or the shutdown escalates. An instance that **is held** when it is
  shut down runs nothing more: each Block ends where it stands, at its
  gate, with no ordinary turn and without going live (so a held fork, a
  pausing seek or a stopped Block shut down acts on nothing, and serves
  no observation pending then: it fails `conflict`). Each Block's
  shutdown is requested before the holds end, and a Block that ends so
  is `Stopped`, never `Failed`. Immediate
  shutdown at a boundary drops the instance without calling into the
  guest. A turn in progress is interrupted by epoch, as a run is today.
- **Zero-budget turns.** `turn(0)` executes no units. The runtime calls it
  only as an interleaved turn (below). An ordinary turn always has a
  positive budget, so a `step {"budget": 0}` is refused
  `invalid_argument`. A Block SHOULD serve its pending
  Requests in a `serve` turn. A Block that does not makes in-instance calls
  to it fail `conflict` while the instance is held (*Holds*).
- **Lifecycle.** The Block is `Running` from its first turn (spec 05). A
  held Block stays `Running`. Holds are the management side's view, not a
  lifecycle state.

### Ordinary and interleaved turns

Turns are of two kinds:

- **Ordinary turns** have reasons `start`, `budget`, `step`, `wake` and
  `restore`. They advance the Block's computation, and their result sets
  its **scheduling state**: the last ordinary result (`running`, `idle` or
  `stopped`) together with the wake set in force.
- **Interleaved turns** are `serve` turns (*Holds*) and `observe` turns
  (*Observation*). Both are `turn(0)`, and the runtime inserts them at a
  boundary between two ordinary turns. **An interleaved turn never changes
  the Block's scheduling state.** A running Block stays runnable, an idle
  Block stays idle with its wake set, and a stopped Block stays stopped.
  The one exception is a serve turn that returns `2`: the Block is marked
  **finished**, and its run ends when the last hold is released. Until
  then its scheduling state is unchanged and it gets no further turns,
  interleaved or ordinary, so a Request a turn of its own instance makes
  of it meanwhile fails `conflict` at once, as one a serve turn left
  unanswered does (*Holds*).
- A Block started lazily by a call made while its instance is held may
  get a serve turn before its first ordinary turn (`start`). Its
  `turn.status` reads `created` until that ordinary turn returns.

An interleaved turn's result is applied as follows:

| result | from a `serve` turn | from an `observe` turn |
|---|---|---|
| `0` running | ignored | ignored |
| `1` idle | ignored | ignored |
| `2` finished | marks the Block finished; the run ends when the last hold is released (the exception above) | ignored (an observation turn cannot write `iso/shutdown/complete`) |
| `3` stopped | ignored (a zero-budget turn reaches no new breakpoint) | ignored |
| trap | fails the Block | fails the observation Request; see *The observation path* |

A Block therefore need not report `idle` correctly from a zero-budget
turn, and a running Block whose serve turn returns `1` is not stalled.

A `serve` turn is recorded (turn and turned lines, with its actual
result). Replay checks the result against the turned line like any
other, and applies it by this table. An `observe` turn is not recorded.

A wake-set write made in a serve turn replaces the wake set as any
wake-set write does. The runtime itself never arms, disarms or clears the
wake set because of an interleaved turn's result. While the instance is
held, the wake set is disarmed anyway (*Holds*), and it is re-armed from
whatever is in force when the last hold is released.

**`woke` after an interleaved turn.** An interleaved turn's own `woke` is
`{"reason": "serve"}` or `{"reason": "observe"}`, with no wakes listed.
The next **ordinary** turn's `woke` is derived from the scheduling state,
never from the interleaved turn:

- after `running`, it is `{"reason": "budget"}`, a continuation, however
  many interleaved turns came between, unless a step comes first;
- after `idle`, it is `{"reason": "wake", …}`, listing the wakes found when
  the runtime evaluated the wake set (a mailbox event already consumed by
  a serve turn is no longer pending, so it is not listed);
- after `stopped`, the next ordinary turn is a `step`, or a `budget` turn
  once the stop hold is released by `{"resume": true}`. The first ordinary
  turn after that release reads `{"reason": "budget"}`, a continuation,
  because a stopped Block's computation resumes where it halted;
- a management `step` reads `{"reason": "step"}`. It is a
  continuation after `running` or `stopped`, and an ordinary
  non-continuation turn after `idle` (*Continuation and split
  invariance*). A step of a Block not started yet (`created`) is its
  first turn, and reads `{"reason": "start"}`.

### Budgets are inputs

The budget is an argument to the guest. The host chooses it, not any
store, and the Block's computation depends on it. Under spec 12's thesis
it is an input like a read's answer, so it is recorded (spec 12, *Runtime
Obligations*, 5) **before** the turn runs. A replay calls each turn with
its recorded budget.

### Quiescence

A boundary is a quiescent point in spec 12's sense. The Block's state is
its linear memory, its mutable globals, and the runtime-side state listed
under *What a checkpoint holds*. At a boundary the runtime may take a
hold, capture, step, observe or shut down without the Block being able to
tell.

## Holds

Checkpoints, steps, observation on a paused instance, and the management
`paused` flag all need the instance quiescent. Each takes a **hold**.

- **Holds are counted.** The management `paused` flag is one hold, and a
  Block's `stopped` return is another (its **stop hold**), as is a
  breakpoint it reaches (*Breakpoints*), which takes the same stop hold. Each capture,
  step and paused observation in progress is one more. The instance runs
  ordinary turns only while it holds none. A `paused false` write releases
  only the management hold, so it cannot release an instance under a
  capture.
- **Taking a hold** makes the runtime stop starting ordinary turns
  anywhere in the instance. The hold is **established** once no turn is in
  flight. Turns already running finish normally.
- **Serve turns keep calls from wedging.** While a hold is pending or
  established, a Block that has a pending Request from a caller **inside
  the instance that is mid-turn** is given **one** `serve` turn for it. It
  gets another only when another such Request arrives. A serve turn's own
  calls to peers are served the same way, transitively. Serve turns are
  recorded turns with budget `0` (*Ordinary and interleaved turns*).
- **An unanswered serve fails the call at once.** When a callee's serve
  turn returns without having answered the Request it was given for, the
  caller's call fails **at once**, in every mode, with `conflict`
  ("callee is held or stopped and did not answer in its serve turn").
  Nothing else
  can answer it while the instance is held, so waiting would only wedge
  the hold. The rule needs no call deadline, and it is deterministic: the
  outcome depends only on what the serve turn did, which is recorded. The
  error is `conflict` because the call was well formed and failed only
  because of the instance's current state (held). `deadline_exceeded`
  would claim that time ran out, when no deadline elapsed and none may
  exist. `overloaded` would claim a capacity limit. The failure is the
  call's answer, recorded on the caller's transcript like any refusal.
  Nothing loops: the callee gets no more serve turns for that Request.
- **Deadlines are unchanged.** The only deadline a routed call carries is
  the instance execution scope's, a wall-clock host budget enforced by
  epoch (spec 13). This chapter neither makes it virtual nor adds a
  per-call deadline. Calls that wait on a Block that is not held are
  bounded by that scope deadline when the host sets one, as today.
- **How long establishing takes.** A hold is established when the turns in
  flight when it was taken have returned. A call waiting on a held callee
  ends after that callee's one serve turn, but a turn whose call failed
  continues and may call again, so the bound is the in-flight turns'
  remaining time, which the fuel and epoch backstop bounds. No turn is
  left waiting on a held Block.
- **Requested from inside the instance.** A hold-taking write (a
  checkpoint, `paused true`, a `step`) whose caller is a Block of the same
  instance is never awaited inside the caller's turn. The caller is itself
  a turn in flight, so the hold could not be established until the write
  returned. The write answers its handle **at once**, and the action takes
  effect at the next instance-wide boundary after the caller's turn
  returns. Until then the handle reads `pending`: a checkpoint's
  `checkpoints/<c>` reads `{"pending": true}` (then the checkpoint, or
  `{"failed": <error>}` until released), `paused` reads `"pending"`, and a
  step's `turn` reads `"step": "pending"` (then, if the step fails when it
  runs, `"step": {"failed": <error>}` until the next step is requested).
  A Block names its own instance at `instances/self` (*The Management
  Store*); an instance's Blocks start only once its handle exists, so
  even a first turn can. A caller in another instance, or a host, is
  awaited as usual. A breakpoint write takes no hold, so it is answered
  at once from anywhere (*Breakpoints*).
- **Requests from outside the instance** (a host, a parent's wiring) wait
  in the mailbox while the instance is held. They are served after the
  last hold is released, or they fail at their own deadline.
- **Actions are serialized per instance.** Captures, steps, observations
  and restore rollbacks are performed one at a time, in arrival order.
  Each runs while its own hold is established, so a capture never sees
  another action's turn. Holds themselves are not serialized, and any
  number can be outstanding.
- **Run-driven Blocks.** A hold needs every Block of the instance to be
  turn-driven. Whether each Block is turn-driven is known at
  instantiation, when artifacts are loaded. Taking any hold on an instance
  whose definition has a run-driven Block is `conflict`, naming the Block.
  So is a checkpoint, `paused true` or step on such an instance. In such
  an instance a turn-driven Block's `stopped` return takes no instance
  hold: that Block alone stops, until `turn {"resume": true}` or a
  shutdown, and its peers run on. While stopped alone it is given serve
  turns as a held Block is, one for each Request a Block of its instance
  makes of it, run-driven callers included (their calls are as much the
  instance's own as a turn's), and an unanswered one fails `conflict` at
  once, so no caller waits for its release. A run-driven caller that
  retries such a call in a loop gets a recorded serve turn for each try:
  that is a busy loop of the guest's own, recorded truthfully, and
  identical tries compress into repeat lines (spec 12). A pausing seek
  there holds nothing either: its target waits at the landing point for
  its shutdown.
- **A held instance cannot be paused while it replays.** Replayed turns
  never wait for a hold, so `paused true` is `conflict` while any Block
  of the instance replays, a Block that will replay included from its
  start. A Block never started (a lazy one nothing has called) or
  finished replays nothing and does not count; one started later, during
  a hold, replays its prefix and then waits at its gate. A seek's target
  (or a restore's `until`) stops counting once it lands — no later than
  its landing becomes readable: whoever reads the landing's stamp in its
  `turn` may pause or capture the instance at once, in any unit.
- **Holds end with the instance's shutdown**, for good: `paused` reads
  `false`, no stop hold is taken after it, and `paused true` and `step`
  are `conflict`. Ending a hold this way **releases nothing into a
  turn**: an instance held when it is shut down (by any means: a host's
  shutdown, `write <inst> null`, a stopping signal to `fw`) runs no
  ordinary turn and goes live into nothing. Each Block ends where it
  stands, at its gate; one mid-turn finishes that turn and then ends at
  its gate. One Block's shutdown (a failed sibling's, a nested
  assembly's) releases nothing either, and while its instance is held
  that Block also ends at its gate. Only `paused false`, `turn
  {"resume": true}`, a step, or accepting a fork's effects let a held
  instance run.
- **A capture is answered wherever a held Block waits**: at its next
  boundary, at a landed pausing seek, and after a serve turn that
  finished it. A capture waiting on a Block that ends (or on an instance
  that shuts down) fails `conflict` ("ended before it was captured")
  rather than waiting for an answer that cannot come; a capture
  requested from inside the instance, not yet run, fails then too, its
  `checkpoints/<c>` reading `{"failed": …}`. A Block a serve turn
  finished while held answers its capture `conflict` ("it has
  finished").
- **Actions requested in one turn run in the order written**: a step
  written before a checkpoint in the same turn runs before it.
- **Time stands still while held.** While a hold is established, the
  instance's monotonic clock stops (*Time and entropy*). Wake sets, armed
  timers and armed watches are **disarmed**. A timer keeps its remaining
  span. Each is re-armed when the last hold is released, before the next
  ordinary turn. Serve, step and observation turns see the clock as it
  stopped, except that a step of an idle Block under `Seeded` first
  moves it to the Block's earliest time wake (*Stepping an idle
  Block*). Wall-clock reads (`iso/time/now`, `now_unix_ns`) still move,
  because they are the world.
- **Under `Simulation`**, holds are taken, established and released only
  at scheduling points, and consume no draws. Serve turns consume no draws
  either: at a scheduling point, Blocks that owe a serve turn are given
  them in ascending transcript-key order before the next draw.
- **Holds can add lines.** A hold adds no transcript line of its own, but
  the serve turns it causes are recorded on the callees' transcripts. A
  Block can see a serve turn (its `woke` says `serve`). A checkpoint taken
  while no in-instance call is in flight adds nothing.

## Turns Under Determinism

Under `Determinism::Simulation` (spec 12; the reference `turnstile`), the
runtime owns every wake of a turn-driven Block, and no background task
delivers anything. Simulation therefore **admits** what it refuses today,
for turn-driven Blocks only:

- the wake set, deadlines included;
- `iso/watches` and `iso/timers`, whose events the runtime delivers at
  scheduling points (below) rather than from background tasks.

A run-driven Block under simulation is still refused timers and watches
(`conflict`), as spec 09 says.

The scheduler decides as follows. All of it is a function of the seed and
the run so far.

1. **A turn begins only with a fresh grant.** Operations inside a turn do
   not yield the grant. A call to a peer parks the grant as a call, as it
   does today, and the turn resumes under a later grant when the call is
   answered. No new turn begins until the Block is granted again.
2. **Wakes are evaluated at scheduling points.** When a grant ends (a turn
   returns, a call parks, a Block exits) and before the next draw, the
   runtime visits every idle turn-driven Block in ascending transcript-key
   order. It first fires the Block's `iso/timers` timers whose instants
   have passed (delivering their events to its mailbox), then checks, in
   order: its mailbox (non-empty), shutdown requested, each wake-set watch
   in wake-set order, its wake-set deadline (at or before its virtual now,
   read with the peek of step 4), and each armed `iso/watches` watch in
   arming order. A watch is checked by polling a read of its target
   through the Block's namespace, without waiting, as in *A turn never
   waits*; the one read is kept from the first evaluation that polls it
   until it completes. Peer-served targets were refused at the write, so
   every target is a host or `/iso` path. An
   `iso/time/after/{ms}` watch is not read: it is satisfied once the
   Block's virtual now reaches the instant `ms` after it was armed (for a
   wake-set watch, after the idle return that armed the wake set). A Block
   with any satisfied wake becomes runnable, and its `woke` is fixed then,
   listing every wake satisfied at that evaluation. An `iso/watches` watch
   found ready delivers its `ready` event to the mailbox at that point,
   so the same `woke` lists `mailbox: true`. These checks are the
   runtime's own reads: they are not recorded and not witnessed, as a
   watch's background read is not today (spec 12, *Class Defaults*, †).
3. **The seeded draw** picks among runnable Blocks, as today.
4. **Virtual time advances only when nothing else can happen.** When no
   Block is runnable, none holds the grant, and some idle Block has a
   deadline, an armed `iso/timers` timer, or an `iso/time/after/{ms}`
   watch, the scheduler computes each such Block's span from its virtual
   now to its earliest deadline. It reads every clock with a **peek** that
   does not tick (an ordinary virtual-clock read advances one tick, spec
   12). It takes the smallest span `d` and advances **every Block's**
   virtual clock by `d`, call-parked ones included (see *One time per
   scheduler*, below), except the clocks of an instance whose hold is
   established: time stands still while held (*Holds*). A clock that moves in whole ticks rounds `d` up to
   a whole tick, so the earliest instant is reached. It then fires
   everything whose span is now zero (timers deliver their events) and
   returns to step 2. Only idle Blocks' instants are considered: a timer
   or `iso/time/after/{ms}` watch of a Block that is runnable or parked on
   a call fires at the first evaluation after that Block is idle again,
   its instant having passed.
5. **Deadlock** is exactly as today (spec 12; the reference `turnstile`):
   no Block runnable, no grant held, no deadline pending, and some Block
   parked on a call. An idle Block with only watches that no turn can
   satisfy is quiet, not deadlocked. A hold never creates a deadlock: a
   call whose callee's serve turn returned without answering fails at
   once (*Holds*), so no caller stays parked on a held callee, and a held
   Block (one that returned `stopped`, or a seek paused at its landing)
   gives up its grant while it is held. A hold holds every Block of its
   instance, each parked at its gate (quiet, not call-parked), and the
   Blocks of other instances run on.
6. **Management actions** (holds, captures, steps, serve turns,
   observation turns) act only at scheduling points and consume no draws,
   so they do not perturb the seeded draw sequence. A hold can still add
   recorded serve turns (*Holds*), and those are part of the run. A step is
   a turn like any other for steps 1–5, except that it is granted without
   a draw and its end takes none: a Block whose step returned `running`
   gives up its grant at its gate, and is drawn for only when its next
   turn is an ordinary one.

**One time per scheduler.** Every Block a scheduler schedules shares one
virtual time: when it passes time (step 4), it advances every one of
their clocks by the same span. In the reference runtime one scheduler
serves every simulated instance of the runtime, so its instances share
one time, not only the Blocks of one instance. The reason is that one
scheduler serves them all. With a time per instance, step 4 would have
no single next instant: an instance whose Blocks wait on another
instance (a call into it, answered once that instance's deadline
passes) could be left waiting forever on a deadline measured on a clock
it does not share. With one time, step 4's smallest span is the next
instant anywhere in the runtime.

Wakes from live inputs, such as a host edge's sockets or host stdio,
remain outside the claim, as host-driven traffic is today: when they
arrive relative to the schedule is the host's, not the seed's. They are
never lost. A target's pending read is polled with a waker that asks the
scheduler for a scheduling point, so input that arrives while no Block
can run revives the schedule, and the Block's wake is found by the
evaluation that point makes. That scheduling point is made on the
runtime, never on the thread that woke the waker (which may be any
thread, with no runtime of its own), and requests made while one is
pending are merged into it.

Under `Live` and `Seeded`, a wake set's input watches (every watch but
`iso/time/after/{ms}`) are armed as background waits (the reference
reuses the watch machinery without the mailbox event). The first to
complete, the deadline, or a mailbox event wakes the Block, and the rest
are cancelled. Under `Live` the deadline and `time/after` watches wait in
wall time too.

Under `Seeded`, the wake set's `deadline` and its `iso/time/after/{ms}`
watches are **time wakes** on the Block's virtual clock: a `time/after`
watch is due `ms` after the idle return, the deadline at its instant. The
idle wait keeps them itself, so that virtual time never races ahead of
real input:

1. If an input is already ready when the Block goes idle (a mailbox
   event, a shutdown request, a ready watch), the Block wakes at once and
   the clock does not move.
2. Otherwise the Block waits in wall time for at most the virtual span to
   its earliest time wake. A wait that lasts the whole span is that time
   wake firing, even when an input ended it at the same moment: the clock
   advances to the first whole tick at or after the time wake's instant
   (exactly its instant when that is a whole tick, as every `time/after`
   instant is), so a loop on a regular timer advances by the same span
   every round.
3. If an input wakes the Block before the span has elapsed, the clock
   advances by the wall time actually waited, in whole ticks, which keeps
   it below the earliest time wake's instant.
4. A wake set with no time wake waits in wall time for its inputs, and the
   clock does not move.

A hold established during the wait disarms the wake set, as every hold
does (*Holds*, *Time stands still while held*): the wait ends without
moving the clock, and the next idle wait begins at the release. Its
`time/after` instants are the ones fixed at the idle return that armed
the wake set, not spans measured afresh (the clock stood still while
held, so a wake not yet due is due as far ahead as before, and one that
was already due fires at once): they are what a checkpoint holds as
`wake_after`. Serve and step turns run while
held see the clock as it stopped, so their lines carry no `advance_ns`
unless a wait that ended before the hold was established left one
unrecorded, which the first of them then carries. The one exception is a
step of an idle Block whose wake set holds a time wake: the clock first
moves to the earliest, as this wait would, and the step's line carries
that advance (*Controlling turns*, *Stepping an idle Block*).

`woke` lists every input found ready and every time wake whose instant
the clock reached. Either advance is recorded on the next turn line
(*Clock advances*), so a replay and a seek reproduce it exactly, though
the straight run's advance on an input wake came from wall time. A Seeded
Block therefore never spins: an idle Block that always sets a deadline
waits out each span in wall time. A run whose Blocks should wait on each
other in virtual time, rather than in wall time, uses `Simulation`.

The paths outside a turn keep their spec 09 and spec 12 behaviour under
`Seeded`: an `iso/watches` arm on `iso/time/after/{ms}` and an `iso/timers`
timer wait in wall time and never advance the virtual clock, and a direct
`iso/time/after/{ms}` read advances it at once by its span. A watch's or
timer's event reaches the mailbox from a background wait whenever it
fires, and its read is recorded as an answer like any other; no turn line
says how much virtual time it stood for, so moving the clock for it would
leave a seek nothing to add back.

**Units and breakpoints under determinism.** Every mode schedules in the
primary unit. The scheduler (and, under `Live` and `Seeded`, the host)
grants ordinary turns as `turn(budget)` with budgets of its own choosing
in the primary unit. Budgets and limits in other units are
**management-side only**: a split for a seek or an `until`, a `step` with
a `unit`, and breakpoints. They change where turns end, never which
Block is granted or what is drawn:

- **Under `Simulation`**, a breakpoint's trim splits the granted turn
  without a draw, and a breakpoint stop is exactly a stop hold, as after
  result `3`: the Block parks at its gate and gives up its grant while
  held (step 5), and at the release it is granted again without a draw
  (step 6; the reference `Namespace::wait_hold` parks a `HoldWake` whose
  `urgent` re-grant takes no draw). The **rest of the trimmed turn**
  (*Breakpoints*), unless it is empty, runs under that grant, and the
  scheduling point the untrimmed turn would have ended at follows it; a
  trimmed step owes no rest (*Breakpoints*). When the scheduler
  serves only the breakpoint's instance, nothing is runnable while it is
  held, so nothing is drawn, and the run differs from the run without the
  breakpoint only by the split turn lines (and by what steps taken while
  stopped did). When the scheduler serves other instances too, they run
  on while it is held, as they do for `paused` and result `3`.
- **A `time` breakpoint under `Simulation`** (*The `time` unit*) is an
  instant of step 4 like any other, and ties are no exception: when step
  4's smallest span reaches an instant at which an idle Block's `time`
  breakpoint falls, whether or not anything else is due at that instant,
  the scheduler advances every clock to it (rounded up to a whole tick)
  and, for that Block's instance only, takes the stop hold before it
  fires anything of that instance due then — any of its Blocks' timers,
  whatever their key order: every idle Block's due `time` breakpoints in
  the instance are applied first, and nothing of a held instance fires.
  What that instance has due fires at the release, as after any hold;
  other instances fire what is due at that instant as usual.
- **Under `Seeded` and `Live`**, a breakpoint's trim splits the host's
  turn, and the instance is held at the hit. The host chooses every
  budget, so after the release it may run the rest of the trimmed turn
  or any budget it likes; only `Simulation` requires the rest, because
  there it fixes the next scheduling point. Under `Seeded`, a `time`
  breakpoint is a time wake of the runtime's own: the idle wait waits in
  wall time for at most the span to it, as for any time wake, and when
  the wait lasts the whole span the clock advances to it, the stop hold
  is taken, and no turn is woken. It only bounds the wait: a wake that
  comes first advances the clock by the Block's own time wakes alone, as
  without the breakpoint, and one deleted meanwhile is no wake (the wait
  goes on, the clock untouched). `Live` has no `time` unit.

**Under replay**, no wake is evaluated. After an idle return, the runtime
calls the next recorded turn at once, with its recorded budget, and
answers `iso/turn/woke` from its turn line. Watches and deadlines are
never armed.

## Transcript Additions

### Turn lines

A transcribed turn-driven Block's transcript gains two lines per turn: a
**turn** line before the turn and a **turned** line after it.

```
{"op": "turn", "budget": 20000000, "woke": {"reason": "budget"}}
… the turn's operations …
{"op": "turned", "result": 0, "stamp": 1840000000}
```

- The turn line holds the budget and `woke`, which are the turn's inputs.
  It is written before the turn runs, so a turn that traps, or a recording
  cut short mid-turn, still has its budget on the transcript. A replay
  calls `turn` with that budget and reproduces the trap or reaches the
  cut.
- The turned line holds the result, and `stamp` (`turn_stamp` after the
  turn) when the module exports it. A trapped turn has no turned line,
  only the failure the run ended with. A replayed turn whose result
  differs from the turned line is a divergence at that line.
- Both lines are **operations**. They count in seek horizons and replay
  counts, and each has a session-log witness: `"op": "turn"` with
  `outcome` `"turn"`, and `"op": "turned"` with `outcome`
  `"turned:<result>"`, both with `"path": "iso/turn"`. Both take part in repeat lines. Two turn lines are
  identical when `budget`, `woke` and `advance_ns` (*Clock advances*) are
  equal. Two turned lines are identical when `result` and `advance_ns` are
  equal, and their stamps are handled as entry stamps are (below).
  300,000 identical idle turns, each passing the same virtual time or
  none, therefore record as one repeat line of period `k + 2`, where `k`
  is the operations each idle turn makes. Identical means what it says:
  idle turns compress when the wake set is relative (an unchanged
  `iso/time/after/{ms}` watch, written once or rewritten with the same
  payload) and the idle turn reads no clock, or when the wake set has no
  time wake at all (inputs only, so no time passes). A loop that reads
  `iso/time/now`, `iso/time/now_unix_ns` or `iso/time/monotonic`, or
  writes an absolute `deadline`, each round records a different answer or
  payload digest every round and does not compress.
- A serve turn and a step are recorded the same way, with their own
  budgets and reasons. Observation turns are not recorded (*Observation*).

**Several units.** A Block that declares several units records them on
the same lines:

```
{"op": "turn", "budget": 4000000, "limits": {"board_ms": 1500}, "woke": {"reason": "step"}}
… the turn's operations …
{"op": "turned", "result": 0, "stamp": {"board_ms": 81500, "instructions": 1843999120}}
```

- A turn line's `budget` is always in the primary unit. It records the
  limits the runtime armed with `turn_limit` as `limits`, a map from unit
  name to budget, when there were any (a step or target in another unit
  alone records `budget` `9223372036854775807`, `i64::MAX`, beside its
  limit). Limits are inputs, like the budget, and a replay calls
  `turn_limit` for each recorded limit, in ascending unit index, and then
  `turn` with the recorded budget.
- A turned line's `stamp` is a map from every declared unit's name to its
  counter after the turn. So is an entry's (*Stamps on entries*).
- Two turn lines are identical when `limits` are equal too.
- **A single-unit Block's lines keep today's shape**: no `limits` (it is
  never given any), and `stamp` an integer. A
  transcript recorded before units existed reads unchanged, and a
  single-unit Block records byte for byte what it recorded before. A
  reader takes an integer `stamp` as the primary unit's.

The interop format (spec 12, *The Interop Format*) gains `op: "turn"` and
`op: "turned"`. A reader that predates them refuses the transcript or
diverges at the line, as for repeat lines.

### Stamps on entries

When the module exports `turn_stamp`, every operation entry carries the
global's value at the moment the import was called:

```
{"op": "read", "path": "iso/random/int", "answer": {...}, "stamp": 1839999120}
```

- `stamp` is optional per entry. A replay compares it when both sides
  have one, and a mismatch is a divergence at the operation. Because the
  stamp is current at every import (*The stamp*), this answers spec 12's
  open question 4 (progress markers to bisect against) for Blocks that
  export a stamp.
- **Repeat lines stay lossless.** `stamp` is left out of entry identity,
  and a repeat line whose operations carry stamps holds them as an
  arithmetic progression: `{"op": "repeat", "period": 3, "count": 900,
  "stamp": {"first": 1839000000, "step": 1100}}`. The progression runs
  over the **stamped** operations the line stands for: operation entries
  and turned lines. Turn lines carry no stamp and are skipped. Expanded,
  the `i`th stamped operation (from 0) carries `first + i × step`, and
  every turn line carries none, exactly as recorded. A recorder
  extends or opens a repeat line only while the stamps fit the
  progression, and otherwise writes the operation as its own line. An
  idle cycle spends a constant number of units per operation (often `0`),
  so it still compresses. With this, spec 12's rule holds as written: a
  repeat line, expanded, is exactly the lines it replaced.
- **Several units.** A Block that declares several units stamps each
  entry with a map, `"stamp": {"board_ms": 81499, "instructions":
  1839999120}`, every declared unit's counter at the import. A replay
  compares the maps unit by unit, and a mismatch in any unit is a
  divergence at the operation. A repeat line holds one progression per
  unit, `"stamp": {"board_ms": {"first": 81000, "step": 0},
  "instructions": {"first": 1839000000, "step": 1100}}`, over the same
  stamped operations, and a recorder extends or opens it only while every
  unit's stamps fit their progression. A single-unit Block keeps an
  integer stamp and a single `{first, step}` progression, as above. (A
  progression map is told from a single-unit progression by its values,
  which are maps, so a unit may be named `first` or `step`.)

### Clock advances

Two things advance a Block's virtual clock without an operation of the
Block accounting for the time: under `Simulation`, the scheduler passing
time when nothing can run (*Turns Under Determinism*, 4); under `Seeded`,
an idle Block's wait, by the span to the time wake that came first or by
the wall time an input took to arrive (*Turns Under Determinism*, Under
`Seeded`). A transcribed Block records the advance on its next
operation line (an entry, a turn or turned line), as the field
`advance_ns`:

```json
{"op": "turn", "advance_ns": 10000000, "budget": 20000000, "woke": {...}}
```

- `advance_ns` is the virtual time, in nanoseconds, the Block's clock
  advanced since its previous line that no operation accounts for. It is
  absent when nothing advanced (it is never `0`). It rides on the line
  after the advance, so it falls inside a seek horizon exactly when that
  operation does.
- It is part of the line's identity for repeat lines (spec 12, *Repeated
  Operations*). An idle loop on an unchanged relative wake set (an
  `iso/time/after/{ms}` watch) that reads no clock passes the same time
  every round, writes identical turn lines and records as one repeat
  line; expanded, each operation carries its `advance_ns`, exactly as
  recorded. A loop whose advances vary (an input that woke it, an
  absolute `deadline` rewritten each round), or whose idle turns read the
  clock, writes each idle turn as its own lines.
- A replay ignores it, because the replay answers clock reads from the
  transcript. A seek's fast-forward of the clock (spec 12, *Seek*) adds
  the advance of every operation line in its prefix, once for each
  operation a repeat line stands for, to the ticks the prefix's clock
  reads consumed, so the continuation reads the instants the straight run
  read. While a Block replays, the scheduler's passages of time skip its
  clock, and they reach it again from the handoff; while its instance is
  held they skip it too (*Holds*), so nothing is recorded for them.

An earlier form recorded the scheduler's passages as **clock records**,
`{"op": "clock", "advance_ns": n}` lines written just before the next
operation line. Recordings no longer write them, and readers still accept
them: like a class record, a clock record has a line index and is not an
operation (operation counts and seek horizons skip it); a replay passes
over it; and a seek adds it to the clock when the operation after it is
inside the horizon.

### Seek to a unit

A seek's horizon (spec 12, *Seek*) may be given in the Block's unit as
"the state at stamp N". **The landing point is the first stopping point
at which `turn_stamp` equals N**, and the landing state is the state
there. When N is reached during an idle phase that spends no units, the
landing point is the first of those points. Work the Block does at count
N after that point (zaqaru's pump, clock read and `serve` after a slice)
is not in the landing state; it is the continuation's first work.

The runtime finds it online, replaying turn by turn:

1. Start at the run's beginning (stamp 0), or at a restored checkpoint
   (stamp `s`).
2. If the current stamp equals N, land.
3. Otherwise, take the next recorded turn line, with budget `b`, and read
   the stamp `s` live. If `s + b ≤ N`, replay the turn whole and go to 2.
   If `s + b > N`, call `turn(N − s)` instead, answering its operations
   from the transcript. This **splits** the recorded turn. Declared
   metering bounds the short turn to `N − s` units, so it never overshoots.
   The short turn either returns `0` at the first stopping point at stamp
   N, and the runtime lands there and keeps `b − (N − s)` as the
   remainder's budget, or it returns `1`, `2` or `3` earlier, exactly as
   the recorded turn did, and its turned line is checked as usual. In the
   second case, go to 2.
4. A run that finishes, stops or fails before reaching N refuses the seek
   (`conflict`, naming the stamp it reached). So does a Block that exports
   no `turn_stamp`.

Split invariance makes the short turn's operations a prefix of the
recorded turn's. **Which prefix** the entry stamps fix only in part:
every operation stamped **below N** is in the short turn, every one
stamped **above N** is in the remainder, and operations stamped exactly
N may fall on either side of the landing, since the short turn returns at
the first stopping point at N and the Block may do work at count N after
it (*Declared metering*). The runtime does not need to know in advance
which: it answers the short turn's operations from the transcript in
order, and the rest in order in the remainder. A split is checked by
that alone: an operation stamped above N inside the short turn, or the
short turn returning `0` while an operation stamped below N is still
unanswered, is a divergence (the reference `check_split` checks `< N`
where it checked `≤ N`). **What is not checked** is which side of the
landing an operation stamped exactly N falls on: the stamps cannot say,
so it is the Block's obligation (*Declared metering*, *Continuation and
split invariance*). A replay that continues past the landing still
answers every operation in order, so its transcript stays consistent; a
seek that hands off at the landing relies on the obligation, and a guest
that wrongly does or defers count-N work there hands off a state that
differs from the straight run's without a divergence. The split check
(*Conformance*, *The split check*) is how a Block author checks it. If the replay continues past the landing point, the remainder
turn is a continuation (`woke` answers `budget`). Its operations are the
rest of the recorded turn's, and its result is checked against the
recorded turned line.

**In any unit.** A seek's horizon may name any declared unit, or the
built-in `time` unit (below), as `{"unit": u, "at": N}`; a bare stamp
names the primary unit, as above. **The landing point is the first
stopping point, of any turn, at which unit `u`'s counter is at least N**
(for the primary unit, equals N, as above), and the landing state is the
state there. The runtime finds it as above, with rules 2 and 3
generalized:

2. If `u`'s counter is at least N, land.
3. Read every counter live; let `s` be `u`'s. Take the next recorded turn
   line. If its turned line records a stamp in `u` below N, the turn
   cannot reach N: replay it whole and go to 2. Otherwise (it reaches N,
   or it has no turned line because the recording ends or traps in it),
   replay it toward N too: when `u` is the primary unit, its budget
   becomes the smaller of the recorded budget and `N − s`, as above;
   otherwise call `turn_limit` for the recorded limits and one more, `N −
   s` in `u` (the smaller of the two when a recorded limit is in `u`
   already), then `turn` with the recorded budget. This splits the
   recorded turn. The short turn either returns `0` at the first stopping
   point at which `u`'s counter is at least N, and the runtime lands
   there, or it returns `1`, `2` or `3` earlier, exactly as the recorded
   turn did, and its turned line is checked as usual (then go to 2). If
   it returns `0` with the remainder below empty, it was the recorded turn
   itself: its turned line is checked, and the runtime lands at its end.

The **remainder** is computed from the counters: its budget is the
recorded budget less what the short turn spent in the primary unit (the
counter where the short turn stopped less the counter where it began),
and each recorded limit is reduced the same way in its unit. A limit
already reached ends the turn, so a remainder whose budget or a limit is
`0` or less is empty: the recorded turn ended where the short turn did.
Otherwise the remainder, if the replay goes on past the landing point, is
a continuation with that budget and those limits, answered from the rest
of the recorded turn, and its result is checked against the recorded
turned line. (The reference runtime never goes on: every landing hands
off live, and a checkpoint taken inside a split turn holds no `cursor`,
so no restore replays from there. The remainder is then the live
continuation's first turn.) In every unit the split is checked as above: an operation
whose stamp is below the landing's counter **in any unit** precedes it
(counters never decrease and are current at every import), and the rest
are answered in order.

A seek in a unit the Block does not declare is refused
`invalid_argument` (malformed for that Block whatever its state, as in
every place a unit is named), and rule 4 applies with `u`'s counter in
place of the stamp.

**Other Blocks.** The landing operation is the target Block's last
operation before the landing point. Its session-log witness gives a `seq`,
and every other Block's horizon is computed from that `seq` exactly as
`fw --at SEQ` computes horizons today (spec 12, *Seek*). The horizons are
found before anything runs, from the target's transcript alone, which
cannot say on which side of the landing an operation stamped exactly at
the point falls (*What is not checked*): they count every such operation
of the split turn before the landing (the reference
`transcript::unit_horizon_in`), and only the target's own replay decides
its side. A target's call to
a peer within the split turn is answered from the target's own transcript,
so no peer is consulted. When the seek **pauses** at the landing point
(for inspection) rather than handing off, every other Block replays on to
its next boundary, so its horizon is rounded up to its next turned line,
and the instance is then held. A Block whose transcript ends first is held
at its end. The management hold is taken when the instance is
instantiated, before any Block starts, so no Block runs a live turn
before the target lands. A pausing seek whose target cannot land (rule 4
above) is still refused: the target's run fails. The hold stays: the
other Blocks wait at their boundaries, and the instance is released like
any pause (`paused false`, or its shutdown).

`fw --seek DIR --at SEQ` keeps its meaning. A new spelling selects a unit
horizon: `--at BLOCK@N`, where `BLOCK` is a transcript key and `N` a
stamp in the primary unit. `--at BLOCK@UNIT=N` names another unit, a
declared one or `time` (`--at board@board_ms=1500`, `--at
board@time=2000000000`): `BLOCK` is what precedes the last `@`, and
`UNIT` what precedes the first `=` after it, which is why unit names hold
neither. `--pause` holds the instance at the landing point instead of
handing off, and needs `--control SOCKET`, through which a client
releases it (*Through `fw`*). Releasing that hold hands off live, exactly
as the seek would have without `--pause`: resumable providers reconcile,
and timers, watches and wake sets are armed, at the release.

### The `time` unit

Some instants fall while a Block idles. A guest whose clock is the
runtime's (a Linux kernel's `CLOCK_MONOTONIC` read through
`iso/time/monotonic`) is idle between an idle return and the turn its wake
begins, and no declared counter moves there, so no stamp names those
instants. The runtime therefore serves one unit of its own: **`time`**,
the Block's `iso/time/monotonic` in nanoseconds, the scale of a wake
set's `deadline`. It needs no declaration and no export.

- **Only under a virtual clock.** `time` is defined for turn-driven
  Blocks under `Seeded` and `Simulation`, whose clock is a function of
  the run (spec 12, *Standard Virtual Providers*) and whose transcripts
  record the time no operation accounts for (*Clock advances*). Under
  `Live`, a target or breakpoint in `time` is refused `conflict` ("the
  time unit needs a virtual clock"). A seek or restore reads the
  transcript under the seeking run's own mode and seed, which must be the
  recording's for its clock to be the recording's, as for any seeded
  continuation.
- **It is never a budget.** The Block does not count `time`, so it cannot
  be given a budget or a limit in it: a `step` in `time` is
  `invalid_argument`. Within a turn, the clock moves only at the turn's
  own clock reads (one tick each, after answering) and at a scheduler's
  passage of time while the turn is parked on a call, so a turn has no
  stopping points in `time` of its own.
- **Landing.** The landing point for `{"unit": "time", "at": t}` is the
  earliest of: a boundary at which the clock reads at least `t`, and the
  instant `t` inside an **idle stretch**, the span from an idle return to
  the Block's next operation line of any kind (usually its wake turn's
  turn line, but a serve turn or a step on the idle held Block writes its
  own lines first), whose `advance_ns` is the stretch's advance. The
  runtime keeps the clock at every line of the replay, as a seek's
  fast-forward computes it (clock reads, virtual waits and `advance_ns`).
  When the clock reads `c0` at an idle return and the next operation line
  carries an advance `A` with `c0 < t ≤ c0 + A`, the seek lands
  **inside the stretch**: the Block's state is the state after its idle
  turn, its wake set in force, and its virtual clock is `t`, rounded up to
  a whole tick. A `t` that a turn's own clock reads pass lands at the
  boundary that ends that turn, the first at which the clock reads at
  least `t`; a guest that needs to stop exactly inside a turn on its own
  time declares that time as a unit.
- **What the landing holds.** The clock advance from `c0` to the landing
  is pending: no line carries it yet. A checkpoint there holds it in
  `sources.advance_ns`, as it holds any pending advance (*What a
  checkpoint holds*). If the replay goes on, the line that ends the
  stretch is replayed with its recorded `advance_ns`, of which only the
  rest is added to the clock. If the seek hands off there, the idle wait
  resumes from `t` with the wake set's instants as they were fixed at the
  idle return (`wake_after`), and the first line the continuation writes
  carries the pending advance with whatever the wait adds. When a time
  wake ended the recorded stretch, the continuation's clock is therefore
  the straight run's. When an input ended it, the recorded advance was
  wall time the input took to arrive, which a live continuation does not
  reproduce: its wait is its own, ended by its own inputs or by the time
  wake.
- **Other Blocks**, when the landing is inside a stretch, take their
  horizons from the `seq` of the target's last operation before the
  landing (its idle turn's last), as for any landing.

Where a guest's own clock advances only inside its turns, it needs no
`time`: zaqaru's board is the case. The board's simulated time moves only
when the kernel runs it, at the end of a slice, in the turn that goes
idle, and when a process writes to the board's USB device (`catch_up`),
by the span a recorded `iso/time/monotonic` reading says it is behind,
and never in a `serve` or between turns. An idle
container retires no instructions while the board runs on in its idle
turns, so the board's instants are not named by the primary stamp, but
they are named by a declared board-time unit, whose counter moves in
those idle turns, and a seek in it splits an idle turn like any other.
`time` is for the instants between turns.

### The replay key

A manifest MAY declare `replay_key`, a string of at most 256 bytes. It
names everything outside the transcript that a faithful replay depends on,
such as an engine or an accelerator mode. Two artifacts with the same key
claim to replay each other's transcripts.

- When the manifest declares a key, a recording writes a **compat record**
  as the transcript's first line: `{"op": "compat", "replay_key":
  "zaqaru/accel-3"}`. It is not an operation. Like a class record, it has
  a line index and is skipped by operation counts.
- Replay, seek and restore compare the transcript's key, or the
  checkpoint's, with the artifact's manifest **before the Block starts**.
  A mismatch, including a key on one side only, is refused with a typed
  error: `conflict`, "replay key mismatch: recorded `<a>`, artifact
  declares `<b>`". The check happens when the Block's task opens its
  transcript, **before its namespace is built** and before any operation,
  so no operation is answered and nothing diverges later. In the
  reference runtime this is a `RuntimeError` variant naming both keys,
  and the Block's run fails with it. It is not raised by
  `Runtime::instantiate`, which is synchronous while transcript stores
  are asynchronous. A host sees the refusal as the Block's failure, not
  as an instantiation error.
- The key does not replace the artifact hash. A checkpoint also names its
  artifact (below), and memory images never cross artifacts.
- **The unit declaration is checked with it.** A Block that declares
  several units writes the compat record whether or not it declares a
  key, with its units as `units`, the names in index order (*The
  manifest*): `{"op": "compat", "replay_key": "zaqaru/accel-3", "units":
  ["instructions", "board_ms"]}`. A transcript with no `units` (a
  single-unit Block's, or one recorded before units existed) declares one
  unit. Replay, seek and restore compare the recorded declaration with
  the artifact's at the same point as the key, and refuse a mismatch the
  same way: `conflict`, "unit declaration mismatch: recorded `<a>`,
  artifact declares `<b>`", where a one-unit declaration matches any
  artifact that declares one unit (single-unit names were never recorded,
  so they are not compared, as today). The counters' global names are not
  part of the declaration; the replay key covers what changes their
  meaning. A single-unit Block's compat record is unchanged.

## The Management Store

Checkpoints are values in the management store (spec 08). This chapter
specifies one layout, the one the reference runtime serves.
`Runtime::management_store` serves four children (the reference runtime's
`ManagementStore`, which also serves `meta`, describing every path):

```
<management store>/
├── instances/                     the spawn HandleStore (spec 09, Process control)
│   ├── self/…                     from a turn of an instance: that instance's <inst> (not listed)
│   └── outstanding/<i>/           one instance: written as <inst> below
│       ├── store/…                the public Block's store (working traffic; not listed)
│       ├── wait                   park until terminal
│       ├── paused                 bool, or "pending": the management hold
│       ├── accept                 list of mounts: effects accepted for release (forks)
│       ├── inert                  list of mounts holding the fork for good (Restoring)
│       ├── checkpoints            write {} → take one; read: id → Reference
│       └── blocks/<b>/
│           ├── turn               {status, held, unit, stamp?, turns, wake?, checkpointable, reason?, step?}
│           │                      (a run-driven Block: run_driven: true in place of unit;
│           │                      several units: units and a stamp map; hit, time: Breakpoints)
│           ├── step               write {"budget": n, "unit"?: u}: one turn
│           ├── breakpoints        write {"unit"?: u, "at": n} → set one; read: id → Reference
│           │   └── <id>           {unit, at}; write null → delete
│           └── observe/…          observation reads (Observation; not listed)
├── checkpoints/<c>                checkpoint values
├── pages/sha256_<hex>             memory pages: 65536 Bytes each, write-once
└── blobs/sha256_<hex>             definitions and artifacts: Bytes, write-once
```

A runtime that serves spec 08's `iso/assemblies/<name>/` mounts the same
four children beneath each assembly, with the same shapes.

- **Instances.** `instances` is today's management `HandleStore`. Writing a
  definition, or `{definition, grants}`, to `instances` spawns a plain
  instance and answers `instances/outstanding/<i>` (root-relative, as every
  path the store answers). The wrapped form may add `"start"`: `"running"`
  (the default) or `"held"`, which spawns the instance with its
  management hold taken before any Block starts (`paused` reads `true`,
  each Block's `turn.status` `created`), so breakpoints can be set before
  its first turn and nothing runs until `paused false` or a `step` (which
  runs a Block's first turn, `start`, under the step's budget). Another `start`,
  or a key other than `definition`, `grants` and `start`, is
  `invalid_argument`. An instance with a run-driven Block cannot be held
  and is refused `conflict`; so is one with a Block that will replay,
  whose replayed turns would pass no gate (stricter than `paused true`,
  which admits a Block not started yet). `iso/proc` spawns running:
  `start: "held"` there is `invalid_argument`. Writing `{"from": …}` restores (*Restoring*). The listing follows
  the handle protocol: `instances` and `instances/outstanding` read as
  `{"items": [Reference, …]}` (CLAUDE.md, *Handle protocol*). A spawned
  instance's Blocks start only once its handle exists, so the handle is
  there from their first turn.
- **Its own instance.** A Block wired the management store names its own
  instance at `instances/self`: every path beneath it is the same path
  beneath that instance's `instances/outstanding/<i>`, and write answers
  name the real path. It is a path, read and written like any other, and
  it resolves only for a caller that is a Block of an instance spawned
  through this store (absent, or `not_found` for a write, otherwise). It
  is not listed, as a lens is not, and `meta` describes every path
  beneath it as the same path beneath a handle (a watch on
  `instances/self/wait` is a watch on the handle's `wait`).
- **The handle.** `<inst>` keeps its status read `{name, state, code?}` and
  adds `paused`, `accept` and `inert` (by value), `error` (`{kind,
  message}`, once its public Block failed), `checkpoints` and `blocks`
  (as `Reference`s) and `endpoints` (paths as strings, below).
- **No side-effecting References.** A listing never carries a `Reference`
  whose target's read has effects: one that sends a Request to a Block or
  runs a turn. Conformance walks (`check_read_consistency`) and the REPL's
  `*@reg` follow References, and following one must not change the run.
  So `store` (whose reads are working Requests, recorded inputs) and
  `observe` (whose reads run observation turns) are **not listed**, the way
  a lens is not. They are named as plain path strings in an `endpoints`
  map instead: `<inst>` holds `"endpoints": {"store":
  "instances/outstanding/0/store"}`, and `blocks/<b>` holds `"endpoints":
  {"observe": "instances/outstanding/0/blocks/container/observe"}`. A
  string is not a link, and nothing follows it. A parent read never sends
  a Request to a Block. There is no `<inst>/observe`. Observation is
  always per Block.
- **Only the management surface.** `iso/proc` is served by the same
  `SpawnProtocol` type. The new handle paths (`paused`, `checkpoints`,
  `blocks`) exist only where the store has no spawner wiring, which is the
  management surface. An `iso/proc` handle answers them `not_found`. A Block
  that should manage checkpoints is wired the management store, as spec 08
  already allows.
- **Block names.** `<b>` is the Block's transcript key encoded as one
  component with `PathComponent::encode`. A top-level Block `container` is
  `blocks/container`. A nested Block `demo/sub/inner` is the encoded single
  component, and `read <inst>/blocks` lists every Block as encoded name →
  `Reference`.
- **Listings.** `checkpoints` reads as id → `Reference`, and so does
  `blocks/<b>/breakpoints`. `pages` and
  `blobs` read as name → `Reference`, and a store SHOULD also serve them
  through paged child names (`read_children_page`, `ChildNames`), since a
  store may hold tens of thousands of pages. (Those are synchronous
  `Reader` projections; the reference management store is a detached
  store and serves the whole listing, paging being a later revision.) A
  prefix read of the management root
  lists its four children as `Reference`s and never inlines a page.
  `<inst>/checkpoints` lists the checkpoints taken from that instance and
  still held, as id → `Reference` to `checkpoints/<c>`.
- **Write-only paths** read as their schema (CLAUDE.md, *Read
  consistency*): `read <inst>/blocks/<b>/step` answers the step payload's
  schema.
- **References** are relative to the management store's root, so they stay
  valid wherever it is mounted.
- Ids `<i>` and `<c>` are canonical decimals, minted in order and never
  reused within the store's lifetime. A breakpoint's `<id>` is too, per
  Block. Page and blob names are `sha256_`
  followed by 64 lowercase hex digits. That is a UAX#31 identifier, so no
  namecode is needed.

### Through `fw`

`fw` runs an assembly through a management store when it is given
`--checkpoints DIR` or `--control SOCKET`, and always for `fw restore`
and `fw shell`. A person or a debugger reaches that store from outside
the process through **`--control SOCKET`** (open questions 6 and 14):

- **A store over a socket.** The store is served on a Unix-domain socket,
  one JSON request per line and one reply per line, in order on each
  connection: `{"op": "read", "path": P}` or `{"op": "write", "path": P,
  "value": V}`, answered `{"ok": V}` (a read's value, or the path a write
  answered, as a string), `{"ok": null}` (absent), or `{"error": {"kind",
  "message"}}`, the kind being the label a transcript records. Values are
  StructFS Value JSON v1 documents, so pages and checkpoints cross
  losslessly. The protocol knows nothing of management: it is the
  store's two operations, as spec 08 asks. A parked read holds its
  connection until answered; other connections are served meanwhile. A
  client that shuts down only its writing after its requests (as
  `socat` and `nc -N` do) is answered as any other. A client that hangs
  up fully while its operation is in flight abandons it: the operation
  is dropped (a parked read stops waiting, a hold or capture still being
  established is let go) and nothing is answered; an outcome ready by
  then is still sent. Every request ends with its newline: a line the client
  closed the connection without ending is refused `invalid_argument` and
  never performed. A line, request or reply, is at most 64 MiB; a reply
  past that is answered `resource_limit` instead.
- **`fw ctl SOCKET read PATH`** and **`fw ctl SOCKET write PATH VALUE`**
  are the client, one operation per call, and nothing else: pausing,
  stepping, breakpoints, checkpoints and observation are the paths above,
  so no verb of their own earns a place. It waits at most `--timeout
  SECS` for the reply (0: no limit; by default 30 s for a read and no
  limit for a write, since a capture, a step or a pause may take long),
  and giving up closes the connection, abandoning the operation.
  It runs nothing, so the run flags are refused with it.
- **The socket** is created owner-only (mode 0600), staged in a private
  directory beside it and linked into place. A path that exists is
  refused at start-up, before anything runs, so one run never takes over
  another's socket; so is one too long for a socket address (103 bytes
  on macOS, 107 on Linux), which no client could connect to, and one
  whose directory is too deep to stage in. The socket is removed when `fw` exits, a panic
  that ends it included (SIGKILL alone leaves it, to be removed by hand).
  Unix only: elsewhere `--control` and `fw ctl` are usage errors, and a
  host drives the store from an embedding.
- **Checkpoints a client takes** are written to `--checkpoints DIR` as soon
  as each is taken, with its pages and blobs, before the write is
  answered. One that cannot be written is still taken, but the write is
  refused with the reason, so the client knows DIR lacks it; the run's
  end writes every checkpoint the store holds, as before, finding those
  already there and trying the others again.
- **Transcripts.** The store reads a recording, so a client's restore can
  replay from a checkpoint to an `until` (*Restoring*). An `fw run`
  with `--record`, `--seek` or `--replay DIR` reads that DIR, its own
  recording; `--transcripts DIR` names one, and `fw restore` reads only
  the one it names (its own `--record` is a fresh recording that starts
  at the restore, never the original run's). `--transcripts` is a usage
  error where nothing can issue a restore: without `--control`, outside
  `fw shell`, for an assembly that does not import `$manage`. A
  `replay` entry names a transcript by the recording's key, as `--at`
  does (`app/web`; a later instance's `app/web#2`). A recording still
  being written is read as far as it has been written when the restore
  opens it, a line still being written left out (and a run of repeats
  the recorder still holds in memory is not yet written): a checkpoint
  `cursor` or an `until` past that is `conflict` at the restore write,
  and the same restore succeeds once the run has written that far.
  Without a recording, `replay` is `permission_denied`.
- **Forks under `$net`.** `fw`'s network grant follows *Restoring*'s
  rule for networked forks: every instance of the assembly is served,
  each on its own switch scope (by the runtime's instance identity, so
  one instance's Blocks share a scope whatever their keys' `#n` counts,
  and reach each other by name, never another instance's), and only the
  first instance publishes. A later instance's Blocks are looked up by
  their paths without the `#n` count; the host observes each of its
  views by the Block's key from the top Assembly (`web#2`, as
  `blocks/<b>`, transcripts and `--at` name it), never by the scope. A
  fork the host must reach is restored in
  its own process (`fw restore DIR ID -p …`), where it is the first
  instance.
- **Nothing else releases a held instance**, since a held instance's
  Blocks run no ordinary turn (*Holds*). So a pausing seek (`--pause`,
  *Seek to a unit*) without `--control` is a usage error, and so is `fw
  restore` of a checkpoint that restores a Block stopped (at a breakpoint
  or its own `stopped` return), whose stop hold holds the fork from its
  instantiation. `--control` beside `fw restore --observe` is one too: the
  inspected fork is released as soon as its reads end.
- **`fw shell`** wires the store to the demo shell at `/ctx/manage`
  (`/ctx/manage/instances/self` is the demo's own instance). The demo's
  Blocks are run-driven, so a hold on its own instance is `conflict`, but
  instances of turn-driven Blocks it spawns there can be paused, stepped
  and checkpointed from the prompt. The REPL (`structfs-repl`) does not
  mount a management store: that would make the substrate's REPL depend
  on the runtime. A REPL mount type for a store over a socket, which
  could reach any `fw --control`, is the way to add it.

## Checkpoints

### Taking a checkpoint

```
write <inst>/checkpoints {"label": "booted"}
→ checkpoints/3
```

- The payload is a map. Its optional `label` (a string of at most 256
  bytes) is kept. Other keys are `invalid_argument`. This is the
  handle-minting shape of `iso/watches` and `tcp/connect`. Writing Null to
  the collection is `invalid_argument`, because checkpoints are released
  one at a time.
- The write takes a hold (*Holds*). Once the hold is established, it
  captures every Block of the instance at that common boundary, writes any
  new pages and blobs, mints `<c>`, and releases its hold. The write
  answers only once the checkpoint is complete, so a returned path always
  names a whole checkpoint, **except** when the caller is a Block of the
  same instance: that write answers at once with a pending handle (*Holds*,
  *Requested from inside the instance*). If the caller's deadline passes
  first, nothing is minted, the hold is released, and the write fails
  `deadline_exceeded`.
- **Pending and failed checkpoints.** A `checkpoints/<c>` that reads
  `{"pending": true}` or `{"failed": …}` is listed like any other, so the
  root listing mixes these shapes with checkpoint values. Such an entry
  does not count toward the per-store bound (*Retention*). It holds no item
  references, except the provisional ones of a capture in progress, and a
  failed one holds none. Restoring from it, or importing its value
  elsewhere, is `conflict` ("checkpoint is pending" or "checkpoint
  failed"). `write checkpoints/<c> null` releases a failed one. A pending
  one becomes a checkpoint value or a failure when its action runs.
- A checkpoint captures the **instance**. When a hold is established, no
  turn is in flight, so no call between two Blocks of the instance is in
  flight either. Peers' states are therefore mutually consistent, and a
  restore re-creates them together. This is the in-Assembly half of spec
  12's coordinated restore.
- Refusals, all `conflict`, each naming the Block or handle:
  - a run-driven Block in the instance (*Holds*);
  - a Block whose module is not checkpointable (*Checkpointable
    modules*);
  - a Block holding a live `iso/proc` child handle (`proc/outstanding/{id}`
    not yet released). Its children are outside the instance and cannot be
    captured.
- Effects through host mounts **do not** refuse a checkpoint. The
  checkpoint records them (`effects`, below), and a running restore
  decides (*Restoring*).
- Blocks not yet started (`Created`, spec 05) have no state. They are
  recorded as `created` and start fresh in a restore. So is a Block whose
  first ordinary turn has not returned (its `turn.status` reads
  `created`), even if a serve turn ran before it. A restored Block with
  state starts with its instance, never lazily; one captured `stopped`
  holds its stop hold from its instantiation.
- A transcribed instance stays transcribed. The capture itself adds no
  transcript line, and the Block cannot tell it happened (spec 12,
  *Runtime Obligations*, 4). The hold it takes can add recorded serve turns
  when an in-instance call is in flight (*Holds*), and those are part of
  the run.

### What a checkpoint holds

```
read checkpoints/3
→ {
    "definition": {"path": "blobs/sha256_5e1a…"},
    "label": "booted",
    "instance": 0,
    "parent": 2,
    "determinism": {"mode": "live"},
    "scheduler": null,
    "blocks": {
      "container": {
        "status": "idle",
        "artifact": {"path": "blobs/sha256_9f2c…"},
        "replay_key": "zaqaru/accel-3",
        "unit": "x86-instructions",
        "stamp": 16000000000,
        "turns": 801,
        "wake": {"watches": [{"path": "services/network/tcp/ready/wait", "tag": "net"}],
                 "deadline": {"monotonic_ns": 81234000000}},
        "globals": {"__stack_pointer": {"i32": 1047552}, "turn_stamp": {"i64": 16000000000}},
        "memory": {
          "page_size": 65536,
          "size": 2048,
          "pages": {"0": {"path": "pages/sha256_04ab…"},
                    "17": {"path": "pages/sha256_c3d0…"}}
        },
        "iso": {"timers": {}, "watches": {}, "next_timer": 0, "next_watch": 0,
                "tty_mode": "cooked", "interface": null,
                "clock": {"monotonic_ns": 80911000000},
                "sources": null},
        "cursor": {"operations": 90311},
        "providers": {"services/network": {"profile": "structfs.network", "state": {…}}},
        "effects": ["services/telemetry"]
      },
      "board-ui": {"status": "created", "artifact": {"path": "blobs/sha256_77e0…"}}
    }
  }
```

Instance-wide fields:

- **`definition`**: a `Reference` to the instance's assembly definition in
  `blobs`. The blob is the **fully resolved** definition: nested
  assemblies the definition references by path are inlined, and every
  Block's artifact is named by its blob rather than by a file path. It is
  written in the canonical interchange rendering (spec 12, *The Interop
  Format*: sorted keys, no whitespace), so equal definitions share one
  blob. The definition travels with the checkpoint, and a restore needs no
  file the original instance read (*Restoring*).
- **`instance`**, **`label`**: lineage and labels, as plain data.
- **`parent`**: the id of the previous checkpoint taken from the same
  instance in the minting store. This is plain data, not a `Reference`. It
  may name nothing after that checkpoint is released or after an import.
  Each checkpoint's page map is complete, not a delta, so releasing a
  parent never breaks a child.
- **`determinism`**: `{"mode": "live"}`, `{"mode": "seeded", "seed": n}` or
  `{"mode": "simulation", "seed": n}`.
- **`scheduler`**: under `Simulation`, the turnstile's draw state
  (`{"rng": n}`), read when the capture's hold is established (a hold
  draws nothing, so it is the state the instance's next turn would
  draw from), and the Blocks owed serve turns. Otherwise `null`.

Per Block:

- **`status`**: `running` (its last turn returned `0`), `idle` (returned
  `1`), `stopped` (returned `3`, or reached a breakpoint) or `created`.
- **`artifact`**: a `Reference` to the module's bytes in `blobs`. The name
  is the SHA-256 of the bytes, so a restore runs exactly the captured code.
- **`replay_key`**, **`unit`**, **`stamp`**, **`turns`**: from the
  manifest and the counters. A Block that declares several units also
  holds **`units`**, its unit names in index order, and its `stamp` is a
  map from each unit's name to its counter, as on its turned lines; a
  single-unit Block's checkpoint keeps an integer `stamp` and no
  `units`. A restore compares `units` with the artifact's declaration,
  with the replay key and in the same way (*The replay key*).
- **`breakpoints`**: the Block's breakpoints, when it has any or has
  minted any: `{"set": {<id>: {"unit": u, "at": n}}, "next": n, "hit":
  [{"id": <id>, "unit": u, "at": n}]}`, ids canonical-decimal strings.
  `set` is the breakpoints in force (what `blocks/<b>/breakpoints` lists,
  once each written one has taken effect: a capture runs at a boundary,
  where every write before it has — so one still pending there, such as
  one written during a replay that the replay passed, is not in `set`,
  being missed where it takes effect), `next` the next id to mint, and `hit`
  (present only while the Block is stopped at breakpoints) what its
  `turn` reads as `hit` (*Breakpoints*). `missed` is a report, not
  state, and is not captured. A restore gives the fork the same
  breakpoints under the same ids, mints past `next`, and, when `hit` is
  present, takes the Block's stop hold from instantiation and reads the
  same `hit`, as for a Block captured `stopped`. A Block held at a
  breakpoint it reached on an idle return, or at a `time` breakpoint
  inside an idle stretch, is captured `idle` with `hit` (the latter with
  its pending clock advance in `sources`).
- **`wake`**: the wake set in force, if there is one. Its deadline is on
  the captured clock base.
- **`wake_after`**: once the wake set's `iso/time/after/{ms}` wakes have
  been given instants (at the idle return that armed it), those instants
  on the Block's clock, in wake-set order (`null` for one not fixed).
  A restored Block's time wakes fire at these instants, as the
  original's would have, not a whole span after the restore.
- **`remainder`**: when the Block was captured in the middle of a split
  turn (a seek by unit landed inside it, or a breakpoint trimmed it), the
  budget of the rest of that turn; the restored Block's next turn is that
  continuation. A Block captured `stopped` at a breakpoint that trimmed
  its turn holds the rest it owes there (less what steps spent since),
  and its restore runs it at the release, as the original does. When the rest has limits (*Seek to a unit*, *In any
  unit*), it is `{"budget": n, "limits": {u: n}}` rather than an integer.
- **`globals`**: every mutable global, by export name, type-tagged so that
  values are exact: `{"i32": n}`, `{"i64": n}`, `{"f32": bits}` and
  `{"f64": bits}` (IEEE bits as an unsigned integer, so NaN payloads
  survive), and `{"v128": Bytes}`. Immutable globals are fixed by the
  artifact and are not captured.
- **`memory`**: `page_size` is always 65536 (the wasm page), and `size` is
  the memory's size in pages. `pages` maps a page index (canonical
  decimal) to a `Reference` to its content. **A page absent from the map is
  all zeros.** All-zero pages are never stored.
- **`iso`**: the `/iso` state the Block holds outside its memory:
  - armed timers (id → `{remaining_ms, tag}`) and watches (id →
    `{path, tag}`), and the next ids. Under `Simulation`, a time watch
    (`iso/time/after/…`) holds its instant, `due_ns`, on the virtual
    clock;
  - `unread`: the timer and watch events delivered but not yet read, as
    a list in mailbox order (`{timer: id, tag}` or `{watch: id, path,
    tag, error?}`). A restore posts them again in that order, under
    every mode, before anything else reaches the mailbox, so a fork
    reads them as the original's continuation would. It reserves their
    room (and every restored timer's and watch's) when it is planned: an
    event a limit refuses fails the restore with that error, and it takes
    the restored ids at once, so a timer or watch armed before the fork
    goes live (in a step) is numbered past them;
  - what the Block holds but has not armed yet counts as armed: a held
    fork that has not gone live is captured with the timers, watches
    (their spans as restored) and unread events it was restored with,
    its restored unread events first in `unread`, as going live posts
    them first; so is a pausing seek's prefix at its landing. A fork of
    that capture, released, gets what releasing the first fork gets. A
    cancel the Block writes before it goes live (in a step) cancels one
    of them, with its unread event, as it would cancel it armed;
  - the terminal mode and the declared interface payload;
  - `clock`: `monotonic_ns`, the Block's `iso/time/monotonic` at the
    boundary;
  - `sources`: under `Seeded` and `Simulation`, `{"entropy": n,
    "clock_ticks": n, "advance_ns": n}`, the splitmix64 state, the virtual
    clock's tick count, and the clock advance no transcript line carries
    yet (the `advance_ns` the Block's next operation line would carry,
    *Clock advances*). Otherwise `null`. A restore continues all three:
    a restored Block that records carries `advance_ns` on its first
    operation line, as the original would have.
- **`cursor`**: when the instance is transcribed, `{"operations": n}`, the
  number of the Block's operations at the boundary (spec 12's operation
  count, the same count a seek horizon uses). It is absent otherwise.
- **`providers`**: for each **resumable** mount in the Block's namespace
  (spec 12, *Seek*), the provider's own state as a Value the provider
  defines. For the network profile (spec 15), that is the handles the Block
  holds: listeners with their original requests and the ports the Block
  saw, connections and sockets by id, and the next id. A resumable
  provider MUST be able to export this state at a boundary and reconcile
  from it at a restore. The reference `Resume` gains this export beside its
  seek feed.
- **`effects`**: the mounts outside `/iso` that are neither resumable nor
  checkpoint-safe sinks (*Sinks*), and that the Block has written through
  since its run began. The runtime keeps one written flag per mount. A
  write the store refused (an error answer) wrote nothing and does not
  set it. A restored Block's flags start from its checkpoint's
  `effects`.

**Guest-chosen values are data.** A timer's or watch's `tag`, the
declared interface, a wake set and a provider's state are chosen by the
Block, and may look like anything — a `Reference` included. A
checkpoint's only `Reference`s are its `definition`, each Block's
`artifact` and its `memory.pages` (the fields an item's count covers,
*The page and blob stores*), so such a field (`iso`'s `timers`,
`watches`, `unread` and `interface`, `wake`, each `providers` entry) that
holds a `Reference`-shaped map anywhere is held as its Value JSON text,
`{"encoded": "…"}`, and so is one that is itself shaped like that
envelope. A restore decodes it, and the Block holds exactly what it
chose, with one exception: Value JSON has one NaN, so a NaN payload
inside an encoded field comes back as the canonical NaN. A field Value
JSON cannot encode (deeper than its bound) fails the capture.

`blocks` is keyed by each Block's transcript key, as `<inst>/blocks/<b>`
names it (the example abbreviates them). A restore matches a Block of
the fresh instance to its entry by that key with any `#n` instance count
removed, so a checkpoint restores in the same runtime (where the fork's
keys gain `#2`) and in a new one alike.

What a checkpoint does **not** hold:

- **Mailbox contents.** At an established hold, no in-instance call is in
  flight, so every pending Request came from outside the instance. Its
  caller belongs to the original. Pending events from the Block's own
  timers and watches are covered by `iso` (an event delivered but not read
  is held in `unread`, above, and posted again in order). Signals not yet read are dropped,
  because they are fire-and-forget (spec 09).
- **Requests taken but not yet answered.** A Block may take an outside
  Request in one turn and answer it in a later one. The checkpoint holds
  the Block's memory, so the Block still believes it owes the answer, but
  the token is the original instance's. In a fork, a response written to a
  token the fork never issued is acknowledged as written and dropped, and
  `iso/server/cancelled/{token}` reads `true` for it, as spec 13 says for
  unknown identities.
- **Live provider objects** such as sockets, open files and host handles.
  Spec 15's rules apply: connections reset, and listeners re-bind or are
  `lost`.
- **The transcript itself.** The cursor says where to continue, and the
  restoring host chooses which transcript continues it.
- **Sinks** (below).

A checkpoint never carries a memory image inline. Memory is reached only
through page `Reference`s.

### Sinks

A **checkpoint-safe sink** is a host-store path that is:

- write-only (its descriptor says `readable: false`, and the store serves
  nothing the Block can read back from what was written);
- class `observation` for writes (spec 12, *Classes Declared by Stores*);
- constant in its acknowledgement: it always answers the same result path,
  and never refuses because of what was written or how much (a full sink
  drops and counts, it does not refuse).

Telemetry and logging (`services/telemetry/…`, spec 13's telemetry
profile) are the intended members. Writes through a sink are served live
and are not recorded. They do not mark the mount in `effects`, they are
not part of a checkpoint's state, and they are re-executed live under
replay. That is what a sink is for: a replayed run's telemetry shows up
again. `/iso/log` and `/iso/console/tx` are `/iso` effects and need no
exemption.

**A Block's writes to its own instance's management store** (taking a
checkpoint, `paused`, `step`, *Requested from inside the instance*, and
`breakpoints`) count
as sink writes for `effects`. They do not mark the management mount, so a
self-checkpointing Block's checkpoints stay restorable without `accept`,
and a seek past such a write is not refused for it. The Block may name
its instance `instances/self` or by its handle
(`instances/outstanding/<id>/…`). Live, a write by handle is its own
when the handle is its instance's. At a landing, the replayed prefix was
recorded by another instance, so "own" is that **recording instance's**
handle, never what holds an id now: handle ids are unique only within
one management store, and a peer recorded by handle may since be gone,
or its id held by the fork itself in another process. A restore knows
the recording instance as its checkpoint's `instance`, and a recorded
write by that handle is a sink; a seek (whose transcript names no
instance) and a write by any other handle judge it a peer's write, and
the landing is refused for it. `instances/self` is the name that carries
over. Unlike a true sink,
the write's acknowledgement (the pending handle's path) is recorded,
because the Block may branch on it. Under replay it is answered from the
transcript, and no action is taken.

### The page and blob stores

`pages` and `blobs` are content-addressed and write-once:

```
write pages <65536 Bytes>               → pages/sha256_04ab…
write pages/sha256_04ab… <Bytes>        → pages/sha256_04ab…
read  pages/sha256_04ab…                → <65536 Bytes>
write blobs <Bytes>                     → blobs/sha256_5e1a…
```

- A page is exactly 65536 bytes, and its name is the SHA-256 of those
  bytes. A blob is any length up to the host's blob limit (the reference
  runtime: 256 MiB). Writing a page of another length is
  `invalid_argument`. Writing to a name whose hash does not match the bytes
  is `invalid_argument`. Writing something already present succeeds and
  changes nothing.
- An all-zero page is refused (`invalid_argument`), because absence means
  zero.
- A write beneath an item (`pages/<h>/…`) is `invalid_argument`: an item
  is written whole.
- **Reference counting.** An item's count is the number of checkpoints
  that name it (in `memory.pages`, `definition` or `artifact`; no other
  field of a checkpoint holds a `Reference`), **plus one
  for each capture or import in progress that has selected it**. A
  capture counts every page it reuses and every page it writes as soon as
  it selects them. It releases those provisional references when it
  commits (they become the new checkpoint's) or fails. A concurrent
  release therefore cannot delete a page out from under a capture.
- An item with count zero is **unreferenced**. `write pages/<h> null` (or
  `blobs/<h>`) deletes an unreferenced item and is `conflict` on a
  referenced one. Unreferenced items (uploads ahead of an import, or what
  a failed capture left) are kept until deleted or until the management
  store ends. A runtime MAY collect unreferenced items older than a
  host-set period, and never one with a provisional reference.
- A runtime MAY share storage across assemblies (spec 08, *Structural
  Sharing*). The names stay per store.
- A host bounds the stores. The quota counts the pages, the blobs and the
  checkpoint values (each by its Value JSON encoding). Writing an item or
  importing a checkpoint past it is `resource_limit`, and so is a capture
  that would exceed it. Releasing a checkpoint or deleting an item gives
  its bytes back.

### Incremental capture and the trusted hint

A capture writes only pages not already in the store. To know which pages
may have changed without hashing them all, the runtime asks the Block,
when the module exports:

```wat
(func (export "written_pages") (result i32))   ;; -> ptr to the bitmap
```

- The result points to a bitmap of `ceil(size / 8)` bytes in guest memory.
  Bit `i` (byte `i / 8`, bit `i % 8`, least significant first) is set
  when page `i` may have been written since the previous call. The call
  resets the Block's tracking. The pointer is valid until the next call
  into the guest.
- The hint may over-report and MUST NOT under-report. `written_pages`
  MUST NOT allocate or change anything except the Block's own tracking,
  and the Block's computation MUST NOT read its tracking. These rules keep
  the call invisible to the Block, as spec 12's observation obligation
  requires of anything done at a boundary.
- **The hint is trusted.** The runtime cannot verify it cheaply, and a
  checkpoint taken with an under-reporting hint is silently wrong. A Block
  that exports `written_pages` vouches for the completeness of its own
  checkpoints, as a store that declares `observation` vouches for that
  class.
- The runtime adds the pages it knows changed and the guest could not have
  tracked: every page its imports wrote into (`block_alloc` deliveries and
  ret records), and every page past the size at the previous capture.
- **Lost bits are kept.** The runtime keeps the union of every page any
  `written_pages` call reported since the last **committed** capture, and
  clears that union only when a capture commits. A capture that fails
  after calling `written_pages` therefore loses nothing. A call whose
  bitmap cannot be read (the call trapped, or the pointer is out of
  bounds) has reset the Block's tracking all the same, so the runtime
  then forgets its last image: the next capture hashes every page.
- Without the export, or on an instance's first capture, the runtime
  hashes every page. A runtime MAY use its own dirty tracking (memory
  protection, say) instead.
- **Verification mode.** A host MAY turn on verification. The runtime
  then also hashes every page at each capture and fails the capture
  (`conflict`, "written_pages under-reported page `i`") when a page the
  hint omitted differs from the previous checkpoint. It checks every
  observation rollback the same way (*Observation*). The reference tests
  and `fw --verify-pages` turn it on. It costs O(memory) per capture.

### Restoring

```
write instances {"from": {"path": "checkpoints/3"}, "start": "held"}
→ instances/outstanding/1
```

- `from` is a `Reference` to a checkpoint in this store. Other shapes are
  `invalid_argument`, and a missing checkpoint is `not_found`. Keys other
  than `from`, `start`, `accept` and `replay` are `invalid_argument`. The
  answer is root-relative, as every path the store answers.
- `start` is `"running"` (the default) or `"held"`. A held fork starts with
  its management hold taken, so `paused` reads `true`.
- `accept` (optional) is a list of mounts. A `running` restore of a
  checkpoint whose Blocks list `effects` is refused (`conflict`, naming the
  first mount) unless every listed mount is in `accept`. Waking a Block
  that believes in effects the live world does not hold is the reason spec
  12 refuses a seek. `accept` is for a caller that knows the effects are
  idempotent or irrelevant. A `held` restore is never refused for
  `effects`, because a held fork acts on nothing (*Observation*) until it
  is released. Its unaccepted `effects` are themselves a hold: it runs no
  ordinary turn while any is unaccepted, whatever other holds are
  released (a stop hold resumed included), and `paused false` is that
  same `conflict` while any is. To accept them later, write the list
  to `<inst>/accept` (a list of mounts, extending what the restore
  accepted; other shapes are `invalid_argument`), then release. A fork
  goes live (providers reconciled, timers re-armed) only once its last
  hold, this one included, is gone.
- `replay` (optional) maps Block transcript keys to transcript names the
  management store can read: the host names the transcripts its
  management store may open (the reference
  `ManagementStore::with_transcripts`, a provider from name to store), and
  a store that opens none refuses `replay` (`permission_denied`, once the
  entry is well-formed). A Block
  named there continues **in replay** from its checkpoint's `cursor`: the
  transcript's first `cursor` operations are the checkpoint's state and
  are passed over (their class records kept; a cursor inside a repeat
  line leaves the rest of the line to replay). A Block whose checkpoint
  holds no `cursor` (its instance was not recorded, or it ran live after
  a landing) is no point of any transcript, so naming it is `conflict`.
  Blocks not named run live.
  Each entry is the transcript's name, or `{"transcript": <name>,
  "until": <until>}`, per Block:
  - Without `until`, the Block replays to the transcript's end.
  - `until` is `{"operations": n}`, an operation horizon counted from the
    transcript's start as `cursor` is, or `{"stamp": n}`, landed at as in
    *Seek to a unit* (the first boundary at stamp `n`, a recorded turn
    that crosses it split), or `{"unit": u, "at": n}`, a point in any
    unit the Block declares or in `time`, landed at as *In any unit* and
    *The `time` unit* say (`{"stamp": n}` is `{"unit": <primary>, "at":
    n}`). A `time` landing inside an idle stretch holds the fork idle
    there, its clock at `n` and the advance pending. An operation horizon is a boundary of the
    Block's turns: one that falls inside a recorded turn (after its turn
    line, before its turned line) is `conflict`, naming the nearest turn
    boundaries before and after it, because the rest of that turn would
    run live, whether the fork is held or not. It is never rounded; a
    stamp is how a fork lands inside a turn. The Block hands off live
    there, as a seek does. Its seeded sources continue from the
    checkpoint's, fast-forwarded past what it replayed; a clock advance
    the checkpoint held pending (`sources.advance_ns`) is already in its
    clock and is carried by the first replayed line too, so it counts
    once. The timer and watch ids the replay minted are taken at the
    landing, as a restore takes its checkpoint's. Other Blocks' horizons
    are their own `until`s; none is derived from another's.
  - A prefix that writes to a wired peer (other than through a resumable
    mount) is refused, as a seek's is, but not at the restore write: only
    the Block's namespace says which mounts are resumable. The restore
    write succeeds and the Block fails (`conflict`): when its transcript
    loads, for an operation horizon, and at its landing, for a stamp.
  - A checkpoint of a fork at its landing holds `cursor` as the
    checkpoint's cursor plus the operations replayed, so a restore of it
    can replay on to a later `until`. It holds none once the Block has
    run a live turn (a step included), or when the landing split a turn
    (a replay cannot continue from inside a turn).
  - Any other entry or `until` shape (a negative or non-integer `n`, both
    keys, another key, a `unit` that is not a string, or a unit the
    Block does not declare) is `invalid_argument`. An `until` before the
    checkpoint's own `cursor` (or `stamp`, in the `until`'s unit), past
    the transcript's end (a
    stamp the transcript never reaches, as rule 4 of *Seek to a unit*),
    in `time` under `Live`, for a Block whose checkpoint holds no stamp, or for a Block the
    checkpoint holds no state of (it starts fresh), is `conflict`, and so
    is an operation horizon inside a turn (above). Each is refused at the
    restore write, before anything runs; a run that still fails to reach
    its stamp (it stops or finishes short) fails the Block with that
    `conflict`, as a seek does.
  - Handing off is not going live. A fork restored `running` goes live
    at the handoff. A fork restored `held` stays held there: its replay
    runs while it is held (replayed turns pass no gate), and at `until`
    its Block waits at its gate with providers not reconciled, timers,
    watches and the wake set disarmed, and the clock still (step 4 below
    waits for the release). The landing is then observable in place
    (*Observation*), and releasing the last hold goes live from it. An
    observation posted before the landing is answered at the replayed
    boundary it reaches first, so a caller waits for `turn` to report
    the landing's stamp. A restore has no pausing landing of its own;
    `start: "held"` is how a fork is held at `until`.
- Restore always creates a **fresh** instance: a new instantiation, a new
  `/iso` surface, and a new namespace built from the checkpoint's
  `definition`. It must be fresh because memory only grows. Restoring an
  older, smaller image into a grown memory would show the guest a limit it
  never had at that instant. The original instance, if it still runs, is
  untouched.
- Each Block's artifact comes from its `artifact` blob, never from the
  definition's artifact path. A definition that names any other artifact
  for a Block than its entry's `artifact` (a file path, another blob) is
  `conflict`, before anything runs, so a restore never reads a host file,
  and so is a definition naming a Block the checkpoint does not hold (a
  `builtin:` one included: a checkpoint holds no builtins).
  A checkpoint therefore restores in a new process with nothing but its
  checkpoint value, pages and blobs.
- The checkpoint's `determinism` must match the restoring runtime's mode
  and seed (`conflict` otherwise). A seeded continuation is only the
  original's continuation under the same seed.

For each Block that has state, the runtime:

1. checks the artifact's replay key and unit declaration against the
   checkpoint's (`conflict` on mismatch, before anything runs);
2. instantiates the module, grows memory 0 to `size` pages
   (`resource_limit` past the memory limit), zeros every page not in
   `pages` (data-segment pages included), copies each page in, and sets
   every mutable global;
3. builds the `/iso` surface with the captured `iso` state. It offsets the
   monotonic clock so that `iso/time/monotonic` continues from
   `clock.monotonic_ns`, and seeds the entropy stream and virtual clock
   from `sources`. Under `Simulation`, it restores the scheduler's draw
   state from `scheduler` only when the restoring runtime's scheduler
   serves nothing else (a fresh runtime, as a restore in a new process
   has): rewinding a scheduler that also schedules other instances would
   change their runs. A restore that fails changes nothing.
4. If the instance starts `running`:
   1. resumable providers reconcile from their `providers` state (spec 15:
      connections `reset`, listeners re-bound at the ports the Block saw
      where policy allows, otherwise `lost`, and new ids past the held
      ones), before the Block's first operation, as at a seek's handoff;
   2. the `unread` events are posted again, in their order; then timers
      and watches are armed with their remaining spans, as spec 12's
      seek re-arms them (late, never early);
   3. the wake set is armed when `status` is `idle`, `turn` is called next
      (reason `restore`) when it is `running`, and the stop hold is taken
      when it is `stopped` or its `breakpoints` hold a `hit` (an idle
      Block held at a breakpoint arms its wake set only at the release).
      Its captured breakpoints are in force from the start, and, when it
      replays, from its handoff, where those the replay passed are missed
      (*Breakpoints*).

   If it starts `held`, step 4 waits until the last hold is released.
   Until then, providers are not reconciled, timers, watches and the wake
   set stay disarmed, and the clock stands still (*Holds*). A held fork of
   a live instance therefore never competes with the original for
   published ports.

A resumable mount may take a checkpoint's `providers` state back without
being able to go live with it: a host that only inspects (the reference
`featherweight::network::unmounted()`, which a replay mounts) keeps the
state in a handle table no live provider backs, reconciling nothing (the
reference `SeekResume::goes_live` answers `false`). A restore's `replay`
shows that table every operation its prefix makes beneath the mount, as
a live mount's is shown them, so the handles a replayed stretch opens,
accepts or closes are in it, and a checkpoint of the fork holds the
handles its guest believes in, as restorable on a live host as the
original. A fork any of whose restored Blocks is wired to such a mount
(whether or not its checkpoint holds state of the mount: it would go
live into no network either way) restores `held` and can be observed,
stepped and checkpointed, but it never goes live:

- the mount is a hold of its own, listed in `<inst>/inert`, which no
  write releases (a host with no such mount, the browser host today,
  serves `inert` as `[]`);
- `paused false` is `conflict` naming the mount; other releases (a stop
  hold's `turn {"resume": true}`, `accept`) answer as usual and leave the
  fork held;
- a `running` restore is that `conflict` at the restore write, before
  anything registers or starts (its keys are not consumed);
- a step runs live turns, and every operation its turns make beneath the
  mount is `permission_denied` (the mount serves nothing live): a guest
  that treats that as fatal fails in the step, and its handle table is
  unchanged by it.

The refusal is at going live, not at restoring, because a held fork acts
on nothing: inspecting a networked checkpoint needs no live network.

**Networked forks and published ports.** A host that grants a network
(spec 15) serves every instance of an assembly, a fork restored beside
its original included, each instance on a scope of its own: its Blocks
reach each other by name, never another instance's. Published ports
(host listeners) are the **first** instance's alone; a later instance
publishes nothing, so a running fork's listeners re-bind on its own
scope and never contend for, or fail on, the host ports the original
holds. This holds even after the original has ended and freed its
ports, and for a definition spawned again on purpose (it, too, is a
later instance), which publishes nothing rather than being refused.
Outbound grants still apply to a later instance, so a running fork's
outbound connections are new effects in the live world, as the
original's were. A fork the host must reach is restored as the first
instance of a host of its own (`fw restore DIR ID -p …`). The reference
`fw` follows this rule (*Through `fw`*), and the browser host too
(`instanceNetwork`).

Blocks captured as `created` start as they would in a new instance.

### Checkpoints are values

A checkpoint round-trips. Read it and the pages and blobs it names from
one store, write them to another, and restore there:

```
read  A: checkpoints/3                       → c
read  A: blobs/<h>, pages/<h>                 (each item c names)
write B: blobs <bytes>, pages <bytes>         (each item)
write B: checkpoints c                        → checkpoints/0
write B: instances {"from": {"path": "checkpoints/0"}}
```

- Writing a checkpoint value to `checkpoints` **imports** it and mints a
  new id. The value is checked first, and anything else is
  `invalid_argument`: only the fields of *What a checkpoint holds* at
  the top level; `definition` a blob `Reference`; `determinism` one of
  its three shapes; `scheduler` `null` or `{rng}`; `label` a string of
  at most 256 bytes; `instance` and `parent` non-negative integers; each
  Block entry a map with a known `status`, an `artifact` blob
  `Reference`, a `memory` of `page_size` 65536 whose page indexes are
  canonical decimals below `size` and whose pages are page
  `Reference`s, type-tagged `globals`, and no field but those *What a
  checkpoint holds* names, each in its shape (strings, non-negative
  integers, `wake_after` a list of instants, `cursor` `{operations}`,
  `effects` a list of mounts; `iso`, `providers` and `wake` maps; `units`
  a list of distinct unit names, and then `stamp` a map with exactly
  those names as keys and non-negative integers as values, and `unit`,
  when present, `units[0]`; `remainder` a non-negative integer or its
  map, whose `limits` name units of `units` other than the primary
  (`units[1..]`), each positive, as `turn_limit` is only ever called;
  `breakpoints` its map, every breakpoint's unit one the entry declares
  (its `unit`, or one of its `units`) or `time`, `time` only when
  `determinism` is not `live`, every id a canonical-decimal string below
  `next`, and none in `set` at or below the entry's `stamp` in its unit,
  since none the counters reached is ever in force); no
  other `Reference` anywhere; and the whole at most 16 MiB as Value JSON (the reference
  runtime's bound; `resource_limit` past it). Every page and blob it
  names must be present (`not_found`, naming the first missing item).
  The import counts provisional references on them as it checks, so
  they cannot be deleted mid-import. References name items by hash, and
  the hash is what counts. `instance` and `parent` are kept as given, as
  lineage.
- Any non-Null write to an existing `checkpoints/<c>`, or beneath it, is
  `conflict`, because checkpoints are immutable. A non-Null write to a
  `checkpoints/<c>` that does not exist is `not_found` (ids are minted
  only by writing the collection).
- A checkpoint is valid in any store. Its definition and artifacts travel
  with it, so a restore depends only on what the checkpoint names, the
  runtime's mode, and the host grants the definition imports.
- The value is plain StructFS data. It can be stored in a file, a registry
  or a `LogStore`. This is how zaqaru's `web/preboot.mjs` snapshot persists
  between processes.

### Retention

- `write checkpoints/<c> null` releases a checkpoint and decrements every
  item it names. Releasing a checkpoint that a restore is still copying
  from is safe, because the restore holds provisional references until it
  finishes.
- Checkpoints outlive the instance they were taken from, since they live
  at the store's root and not under the instance. Releasing an instance
  (spec 09's Null write) releases none of its checkpoints.
  `<inst>/checkpoints` then lists nothing, and `checkpoints/<c>` still
  reads.
- A host bounds the number of checkpoints per store (the reference
  runtime: 1024). Taking one past the bound is `resource_limit`. Pending
  and failed entries do not count toward it. Nothing is released
  automatically.
- A host also bounds the pending and failed entries one instance's
  captures leave in a store (the reference runtime: 64), and those of all
  instances together (1024). Requesting a checkpoint of an instance past
  either, from inside the instance or not, is `overloaded` until a
  capture runs or a failed entry is released; one instance's backlog does
  not refuse another's captures below the store's bound. This bounds the
  captures a Block can queue from inside its own turns.

### Checkpointable modules

At load, the runtime decides whether a turn-driven module is
checkpointable, and reports it at `<inst>/blocks/<b>/turn` as
`checkpointable: true`, or `false` with a `reason`. In this version a
module is checkpointable when:

- it has one memory, exported as `memory` (spec 11);
- it has no mutable global of a reference type (`funcref`,
  `externref`), whose value a checkpoint cannot hold;
- **every mutable global is exported**, because a host can read only
  exported globals. A Rust guest adds
  `-C link-arg=--export=__stack_pointer`.
- it has no instruction that changes a table (`table.set`, `table.grow`,
  `table.fill`, `table.copy`, `table.init`, `elem.drop`), and does not
  export or import a table, since table contents are not captured;
- it has no `data.drop`, since dropped-segment state cannot be read;
- its start function, if any, calls no import. A restore instantiates the
  module, so a start function's effects would happen twice.

A module that fails any of these still runs. Only checkpoints of it, and
paused observation (which rolls back by the same means), are refused.

### Controlling turns

The management side drives an instance through paths:

```
write <inst>/paused true                         # take the management hold
read  <inst>/blocks/container/turn
→ {"status": "idle", "held": true, "unit": "x86-instructions",
   "stamp": 16000000000, "turns": 801, "checkpointable": true,
   "wake": {"watches": [{"path": "services/network/tcp/ready/wait", "tag": "net"}]}}
write <inst>/blocks/container/step {"budget": 12000}
→ blocks/container/turn                          # answered after one turn of 12000
write <inst>/paused false                        # release the management hold
```

- `turn.status` is the Block's last turn result (`running`, `idle`,
  `stopped`, `finished`) or `created`, or `failed` once its run failed (a
  trap, a refused seek or restore, an exhausted backstop). `held` is
  `true` while the instance holds any hold. `wake` is the wake set in
  force. An idle held Block waits on nothing until released.
- A failed Block's `turn` reads why: `error`, `{kind, message}`. `kind`
  is the error's label (`conflict`, `resource_limit`, … as in spec 11's
  table) when the run failed with a store error, and `other` otherwise (a
  trap); `message` is what the run failed with, a host's own wording. Its
  instance's handle reads the same `error` beside `state: "failed"` when
  the failed Block is its public one:

  ```
  read  <inst>/blocks/container/turn
  → {"status": "failed", "held": true, "unit": "instructions", "turns": 0,
     "checkpointable": true,
     "error": {"kind": "conflict", "message": "the checkpoint holds the state
               of the resumable mount 'services/network', which the
               restored namespace does not wire"}}
  read  <inst>
  → {"name": "container", "state": "failed", "code": 1, "error": {…}, …}
  ```

  A Block whose run ended because it was shut down (its error a cancelled
  read, or its held instance shut down) stopped: it reads `finished`,
  with no `error`.
- A Block that declares several units reads `units` (its unit names in
  index order) beside `unit` (the primary), and its `stamp` is a map of
  every unit's counter, as on its turned lines:

  ```
  read  <inst>/blocks/board/turn
  → {"status": "stopped", "held": true, "unit": "instructions",
     "units": ["instructions", "board_ms"],
     "stamp": {"board_ms": 1500, "instructions": 1843999120},
     "turns": 92, "checkpointable": true,
     "hit": [{"id": "0", "unit": "board_ms", "at": 1500}]}
  ```

  A single-unit Block's `turn` keeps today's fields, and every change is
  an added field, present only when it applies: under `Seeded` and
  `Simulation`, `time`, the Block's virtual `iso/time/monotonic` (peeked,
  never ticked), so a caller can see where a `time` target or breakpoint
  landed; `hit` while the Block is stopped at breakpoints; and `missed`
  (*Breakpoints*). A browser-host parity fixture that pins a `turn` read
  under a virtual clock is regenerated with the change. A breakpoint `id`
  in `hit` and `missed` is a canonical-decimal string, as the listing's
  keys are.
- `paused` takes or releases the management hold. A `true` write answers
  once the hold is established, except from a Block of the same instance,
  which is answered at once while `paused` reads `"pending"` (*Holds*,
  *Requested from inside the instance*). A non-boolean value is
  `invalid_argument`. Writing `true` while it is already taken, or `false`
  while it is not, changes nothing.
- `step` takes its own hold, waits until it is established, runs exactly
  one turn of the Block with the given budget (reason `step`), and
  releases its hold. It answers when that turn returns. Peers called
  during the step get serve turns (*Holds*). On a Block whose status is
  `idle`, the step is an ordinary turn that is not a continuation, and it
  begins with the wakes due (*Stepping an idle Block*, below): its `woke`
  reads `{"reason": "step"}`, with `mailbox`, `shutdown`, `deadline` and
  `watches` as a wake's when any is due. On a `running` or `stopped`
  Block it is a continuation. On a `created` Block (not started yet, as a
  spawn `start: "held"` leaves it) it is the Block's first turn, under the
  step's budget, and its `woke` reads `{"reason": "start"}`: a debugger
  that spawns held steps to a count from the start, no breakpoint and
  release needed. Likewise a step that is the first turn of a Block
  restored from a checkpoint captured `running` reads `{"reason":
  "restore"}` (*Restoring*, 4.3), and the turn after it no second
  `restore`. A Block whose run has not begun at all (a peer started
  lazily, on its first call), or that failed to start (it reads
  `failed`), has nothing to take the step, and is refused `conflict`. A
  zero or negative budget is
  `invalid_argument`, because only the runtime calls `turn(0)`. A step on a `finished` Block, or on a
  Block being replayed (its budgets come from the transcript, so use a
  seek by unit instead), is `conflict`.
- A step's budget may be in another declared unit: `{"budget": n,
  "unit": u}` arms `turn_limit` with `u`'s index and `n`, then calls
  `turn(i64::MAX)` (`step {"budget": 1500, "unit": "board_ms"}` runs one
  turn that stops once the board has counted 1.5 simulated seconds, or
  sooner, where the Block returns). Without `unit`, or with the primary's
  name, it calls `turn(n)`. A unit the Block does not declare is
  `invalid_argument`, and so is `time`, which is never a budget (*The
  `time` unit*). Breakpoints trim a step as any ordinary turn
  (*Breakpoints*).
- **Stepping an idle Block.** Time stands still while an instance is
  held, so a held Block idle on a time wake would wait forever, and a
  step of it would find nothing due: a guest whose unit follows the
  runtime's clock (a board timed by `iso/time/monotonic`) could not be
  stepped at all. So a step on an `idle` Block first evaluates its wake
  set without waiting, as its idle wait would at once:
  - **Under `Seeded`**, whose clocks are each Block's own, when the wake set
    holds a time wake of the Block's own (`deadline`, an
    `iso/time/after/{ms}` watch), the Block's clock moves to the earliest
    one, exactly as the idle wait would move it (rounded up to a whole
    tick), with no wall time standing in for the span; the wake fires,
    and the step's turn begins with it. The advance is the idle
    stretch's, recorded on the step's turn line (*Clock advances*), so a
    replay reproduces it and a seek in `time` can land inside it. An
    input already ready begins the turn at once and moves the clock not
    at all, as it would end the wait. A `time` breakpoint before the
    earliest wake bounds the advance: the clock moves to the breakpoint,
    the Block stops there idle (its stop hold, `hit`), and the step
    answers without running a turn, as a wait reaching it wakes none. A
    wake set with no time wake moves no clock. Each step moves the clock
    to one wake: stepping a board 1.5 simulated seconds is a step per
    wake, or a breakpoint in its unit (or in `time`) and a release.
  - **Under `Live`** no clock is moved. The Block's clock is the host's
    less the time its instance was held (*Time stands still while held*),
    and moving it ahead would make it a function of management actions
    rather than of the host; so the step begins only with the wakes due
    already (an input, a deadline the clock had passed when the hold
    began), and a time wake not yet due is neither waited for nor fired.
    A `Live` Block that follows its clock moves when released: set a
    breakpoint in its unit and release it to stop it a given distance on.
  - **Under `Simulation`** no clock is moved either, as under `Live`. Its
    clocks move together, only at the scheduler's passages of time, one
    passage for every Block (*Turns Under Determinism*), which keeps
    Blocks' time-stamped exchanges in the order any run of the seed has.
    Moving the stepped Block's clock alone would put it ahead of every
    peer for the rest of the run; making the step a passage for all would
    have a management action fire peers' wakes, held or not, outside the
    scheduler's draws. So the step begins only with the wakes due already,
    and a simulated Block is moved in time by releasing it to the
    scheduler (with a breakpoint in its unit, or in `time`, to stop it).

  A step takes no budget in `time`, which the Block does not count (*The
  `time` unit*): the advance is bounded by the Block's own earliest wake
  and by `time` breakpoints, never by the step's budget. Why not more: a
  step is exactly one turn, and within a turn the clock moves only at the
  turn's own clock reads, so letting a step's budget in a guest's unit
  pass virtual time across several idle stretches would make one step
  several turns and several advances, each of which a replay must place;
  a breakpoint and a release already do that, at the boundaries a straight
  run has.
- A Block that returns `3` takes its stop hold, and `turn.status` reads
  `stopped`. `write <inst>/blocks/<b>/turn {"resume": true}` releases the
  stop hold, and a `step` runs one turn without releasing it. A Block
  stopped at a breakpoint holds the same stop hold and is released the
  same way, and only so: `paused false` releases the management hold,
  never a stop hold.
- Classes: a descriptor declares one `class` for a path's reads and
  writes alike (spec 12, *Classes Declared by Stores*), and a hold-taking
  write's acknowledgement is recorded (*Sinks*). So the read-only paths
  (`instances/outstanding`, `blocks`, `blocks/<b>`, `endpoints`, `meta`)
  are class `observation`, and the writable ones (`<inst>`, `paused`,
  `turn`, `step`, `breakpoints`, `breakpoints/<id>`) declare no class: a
  Block's reads of them are recorded as `input`, which only records more
  than needed.

### Breakpoints

A **breakpoint** stops a Block exactly at a point named in any of its
units. It is runtime state, kept per Block at `blocks/<b>/breakpoints`, so
the management side sets it with a write that no Block has to serve: a
held instance takes one as readily as a running one, where a breakpoint
set by a working Request would wait in the held Block's mailbox.

```
write <inst>/blocks/board/breakpoints {"unit": "board_ms", "at": 1500}
→ instances/outstanding/0/blocks/board/breakpoints/0
write <inst>/blocks/board/breakpoints {"at": 1843990000}
→ instances/outstanding/0/blocks/board/breakpoints/1
read  <inst>/blocks/board/breakpoints
→ {"0": {"path": "instances/outstanding/0/blocks/board/breakpoints/0"},
   "1": {"path": "instances/outstanding/0/blocks/board/breakpoints/1"}}
read  <inst>/blocks/board/breakpoints/0
→ {"unit": "board_ms", "at": 1500}
write <inst>/blocks/board/breakpoints/1 null      # delete one
write <inst>/blocks/board/breakpoints null        # delete them all
```

- **Setting.** The payload is a map: `at` (a non-negative integer,
  required) and `unit` (a declared unit's name or `time`; absent, the
  primary unit). Any other key or shape, or a unit the Block does not
  declare, is `invalid_argument`; `time` under `Live` is `conflict`
  (*The `time` unit*). The write mints the next id and answers its path,
  root-relative as every path the store answers. An `at` that the
  Block's counter in that unit had already reached at its last boundary
  is `conflict` ("already passed", naming the counter): a counter never
  decreases, so the breakpoint could never be reached. Its last boundary
  is where the Block stood when its last turn returned — its counters,
  `turn.status`, `turns` and `wake` reported there before any stop hold
  that turn takes is visible, so no read shows `held` and `hit` beside a
  stale status, turn count or wake set — or,
  in `time` while a
  turn is in flight, the clock where that turn began (the turn's own
  clock reads move it on). A Block not started yet stands at 0 in every
  unit, `time` included under a virtual clock. A Block holds at
  most 64 breakpoints (`resource_limit` past them). A breakpoint on a
  run-driven Block, or on one that has finished, is `conflict`. Writing
  takes no hold and is answered at once, from inside the instance too
  (*Holds*).
- **Reading and deleting.** The collection reads as id → `Reference`,
  from the write on, and each breakpoint as `{unit, at}`, its unit named
  even when the write left it out (no declared unit is named `time`, so
  the name is never ambiguous). `write …/breakpoints/<id> null` deletes
  one, and `write …/breakpoints null` deletes every one; deleting one that
  is gone is `not_found`. A non-Null write to an existing breakpoint, or
  beneath it, is `conflict`, as for `checkpoints/<c>`: a breakpoint is
  replaced by deleting it and setting another. A non-Null write to an id
  that does not exist is `not_found`, since ids are minted only by
  writing the collection. The collection reads as its listing (it is
  not write-only), and `meta` describes `breakpoints` (`readable`,
  `writable`) and `breakpoints/{bp}` (`readable`, `writable`; `{bp}` a
  canonical-decimal id, named apart from the instance's `{id}`), neither
  `blocking`. `blocks/<b>` lists `breakpoints` as a `Reference`: reading
  it has no effect.

Every breakpoint follows one lifecycle, whoever wrote it:

- **Taking effect.** A write takes effect at the Block's next
  **boundary**: at once when no turn of the Block is in flight (it is
  idle, held, stopped or created), otherwise when the turn in flight
  returns. A turn is in flight from the moment its trim is decided (so a
  write after that waits for its boundary and never trims it), and a
  serve turn, never trimmed, is in flight too. A Block inside the
  instance writing a breakpoint, on itself or on a peer, is no exception:
  its own turn is in flight, so its breakpoint takes effect when that
  turn returns. Either way, the next turn that begins after the write is
  the first one trimmed for it. A breakpoint whose `at` the counters have
  already reached when it takes effect (the turn in flight at the write
  passed it) is **missed**: it is removed from the listing, never hit and
  never kept. No breakpoint the counters have reached is ever in force:
  one a turn that is never trimmed passed is missed at that turn's
  boundary too, so no ordinary turn is ever trimmed to a zero budget or
  limit.
- **`missed`.** `turn.missed` lists missed breakpoints as `[{"id", "unit",
  "at", "stamp"}]` (the counter in that unit when it was missed), in the
  order they were missed, until the next release of the Block (the last
  hold on its instance released, or its stop hold resumed), and at most
  the 64 most recent. A caller that set a breakpoint on a running Block
  learns there whether it was too late.
- **Trimming.** Before each ordinary turn (a step included), for each
  unit in which the Block has breakpoints in force, the runtime takes the
  nearest, `at − s` past the counter `s`. In the primary unit it lowers
  the turn's budget to that distance when it is smaller; in every other
  declared unit it arms that distance as a limit with `turn_limit` (the
  smaller, when the turn has a limit there already). The turn then ends
  at whichever breakpoint it reaches first, **by the guest's own count**:
  the runtime needs no rule to compare units, because the Block stops at
  the first stopping point at which any of its budgets and limits is
  reached (*Declared metering*). A Block with breakpoints only in its
  primary unit needs no `turn_limit`. Serve and observation turns spend
  nothing (*Declared metering*) and are never trimmed.
- **Evaluation.** At every boundary after an ordinary turn, whatever it
  returned, every breakpoint in force whose unit's counter has reached
  its `at` is **hit**. Every turn that begins with a breakpoint in force
  is trimmed for it, so a hit is exact: the Block stands at the first
  stopping point at the breakpoint's `at`. Breakpoints in different units
  reached at the same stopping point are hit together. Hit breakpoints
  leave the listing, since a counter that passed them never returns, and
  `turn.hit` lists them in id order (`[{"id", "unit", "at"}]`) until the
  stop hold is released or a step runs. By the turn's result:
  - `0`: the Block takes its stop hold, as for result `3`. Its
    scheduling state becomes `stopped` (`turn.status` reads `stopped`),
    and its next ordinary turn is a continuation (`woke` reads `budget`,
    or `step`).
  - `1`: the guest reached the breakpoint at the point it returned idle
    (*Declared metering*, *Other results win*). The Block takes its stop
    hold **idle**: its scheduling state stays `idle` with its wake set in
    force, nothing is armed while it is held, and its next ordinary turn
    after the release is the wake turn it would have had.
  - `3`: the guest stopped of its own accord at the same point. The Block
    holds one stop hold, not two, `turn.status` reads `stopped`, and
    `hit` lists the breakpoints reached there.
  - `2`: the run is over; the breakpoints reached are dropped with the
    rest.

  In an instance with a run-driven Block, the Block stops alone, as for
  result `3` (*Holds*).
- **The rest of the trimmed turn.** An ordinary turn the runtime trimmed
  for a breakpoint was cut short of the budget and limits the host or the
  scheduler chose for it. Its **rest** is computed as a seek's remainder
  is (*In any unit*): the untrimmed budget less what the Block has spent
  in the primary unit since the trimmed turn began, steps included, and
  each untrimmed limit reduced the same way in its unit. A rest whose
  budget or any limit is `0` or less is **empty** and runs nothing: the
  turn's targets are already met. A rest is never `i64::MAX` less what
  was spent, because no ordinary turn the host or scheduler chooses has
  an unbounded budget. A non-empty rest runs, as a continuation that the
  next breakpoint may trim again, when the last hold on the instance is
  released (`turn {"resume": true}` for the stop hold, and `paused false`
  for a management hold also taken). Only `Simulation` requires the rest
  to run, because there it fixes the next scheduling point (*Units and
  breakpoints under determinism*); under `Live` and `Seeded` the host may
  choose any budget instead. Under `Simulation`, a Block whose rest is
  empty gives up its grant at its gate at the release and is drawn for
  its next ordinary turn.
- **A trimmed step owes nothing.** A `step` is one turn, answered when
  it returns, and its end takes no draw (*Turns Under Determinism*, 6),
  so a step a breakpoint cuts short has no rest: it simply ended early.
  This matters most for a step in another unit, `turn_limit(u, n)` with
  `turn(i64::MAX)`, whose primary budget is unbounded: no rest of it
  runs at the release, so the Block never runs on past one step's `n`
  units. What the step was trimmed from is the step itself; a rest owed
  by an ordinary turn the step followed is still owed, reduced by what
  the step spent. Under `Simulation` that rest still runs under the
  release's re-grant, with no draw.
- **An idle return ends a rest.** The rest is a continuation of the
  trimmed turn. When a turn returns `1` while a rest is owed (a step,
  say), the Block is idle and its next turn is a wake turn with a budget
  of its own: the rest is gone, and a checkpoint of the idle Block holds
  no `remainder` for it.
- **`time` breakpoints.** A breakpoint in `time` cannot trim a turn,
  because the Block does not count `time`. It is hit at the first
  boundary at which the Block's clock reads at least `at`, by the turn's
  result as above, or, when that instant falls while the Block is idle,
  at `at` itself, inside the idle stretch: the clock stops there (rounded
  up to a whole tick), and the Block takes its stop hold idle, as for a
  `1` above. How the idle wait reaches it is *Units and breakpoints under
  determinism*. A `time` breakpoint written while the Block is idle takes
  effect at once (the Block is at a boundary) and is checked against the
  clock now; deleted while the Block is idle, it wakes nothing and the
  clock does not move to its instant.
- **What is recorded.** A breakpoint adds no transcript line. Its trim is
  a budget and a limit like any other, recorded on the turn line, and
  the rest of the turn is a continuation turn with its own lines, so a
  run with breakpoints records the same operations, at the same stamps,
  as one without, in more turns. Under `Simulation` it draws nothing when
  the scheduler serves only its instance.
- **Under replay**, a Block's turns come from its transcript, so they are
  never trimmed and no breakpoint is hit while it replays: a replayed
  Block is stopped by its horizon (a seek's landing, a restore's
  `until`), which already lands exactly in any unit. Breakpoints written
  while a Block replays take effect at its handoff, the boundary at which
  its live turns begin (before the first of them, so a `time` one inside
  the idle stretch the Block hands off into is hit there; for a restored
  fork held at its `until`, where it goes live at the release), and those
  whose `at` the replay has reached are missed there, as above. A
  transcript recorded with breakpoints replays
  its split turns as recorded and stops nowhere.
- **Self-set breakpoints and replay.** A Block wired the management store
  may set breakpoints, on itself included. The write is a sink write for
  `effects` and its acknowledgement is recorded (*Sinks*). Under replay
  it is answered from the transcript and sets nothing, so a seek's or a
  restore's continuation lacks the breakpoints the Block set on itself in
  the replayed prefix, which the straight run had. A Block that relies on
  its own breakpoints sets them again after a restore, as a debugger
  does.
- **Checkpoints** capture a Block's breakpoints in force, its next id and
  what it is stopped at (*What a checkpoint holds*), and a fork has them
  as its own: deleting one in the fork leaves the original's alone.

## Observation

### The observation path

Some Requests are observations: the requester wants to look and must not
change the run. They do not use the working mailbox. They arrive on a
dedicated path, which is spec 12's second sanctioned mechanism (*The
Server Protocol Split*):

```
/iso/server/observe                      # Read: the next observation Request (consuming; absent when none)
/iso/server/observe/pending              # Read: every pending observation Request (consuming)
/iso/server/observe/responses/{token}    # Write: the answer to an observation Request
```

An observation Request has the shape of a Server Protocol Request (spec
07) with an observation token in `respond_to`,
`iso/server/observe/responses/{token}`. The Block answers it by writing
to that path, as for any Request. The three paths are described in
`iso/meta` (none parks; the reads are consuming).

Observation Requests are delivered only in **observation turns**:
`turn(0)` calls whose `woke` reason is `observe`. Outside one, the reads
answer absent (an empty list) and a response is acknowledged and
dropped, as for a token the Block was never given. The runtime runs one at
a Block's next boundary when observation Requests are pending: between
two turns (replayed turns included), at a held Block's gate, and at a
pausing seek's landing. If the Block is idle, it runs one at once,
without waking it in the recorded sense: an idle wait it breaks is
resumed after the observation turn with the same instants, so a viewer
never delays a wake. Under `Seeded` the wall-clock wait counts from where
it began; under `Live` a wake set's `iso/time/after/{ms}` watches are due
at wall instants fixed by the first wait after the idle return (a
deadline is an instant either way). A deadline already past when the
wait begins answers it at once, under `Live` as under `Seeded`, so a
guest that keeps re-arming a past deadline turns at full speed. A hold, which stops time, starts the
wait afresh at its release, however the wait was broken. Under
`Simulation` the Block is granted the observation turn without a draw.

**One batch per boundary.** At each boundary of a running Block (between
two turns, and at an idle return whose wake is already due) the runtime
serves one **batch**: the observation Requests pending when it begins
serving them. A Request posted while the batch is served waits for the
next boundary, which comes after the Block's next turn, so viewers that
post again as soon as they are answered cannot keep a running Block from
its turns: at most one batch runs per turn. Where the Block waits anyway
(idle with no wake due, held, stopped alone, or parked at a pausing
seek's landing) Requests are served as they come, a batch at a time.

Each observation turn is offered the Requests of its batch still pending
when it begins. Their answers are delivered when the turn ends, so one whose turn traps,
or fails verification (below), fails however the Block answered it. A
Request the turn took and did not answer fails at once with
`deadline_exceeded` when the turn ends: nothing could answer it later (the
turn's writes are rolled back, or its arena restored), so it is never
redelivered and no requester waits on it. A Request the turn did not take
was never delivered: it is offered again, in another observation turn of
the same batch, as long as each turn takes or answers at least one
Request (a Block serving `iso/server/observe` one at a time serves them
all), and fails `deadline_exceeded` after a turn that takes none, so a
Block that never takes one costs one turn per Request.

- **Invisible to recording and replay.** An observation turn writes no
  turn or turned line. **Every** operation it makes is invisible to the
  recorder and to the replayer: its reads of `iso/server/observe*`, its
  responses to observation tokens, its reads of `iso/turn/*` and
  observation-class paths, and the refusals of everything else (below).
  None is recorded, none consumes or is matched against a replay entry,
  and none is checked for divergence. A refusal is normally an answer that
  is recorded (spec 12, *Recording*). Here it is not, because the turn
  itself is outside the run. These operations are served live in every
  mode, replay included.
- **A separate witness.** Observation turns are not witnessed in the
  session log. Their operations go to a separate **observation log**
  (`fw --record`'s `observation.jsonl`, same entry shape, own `seq`),
  every one of them: its reads of `iso/turn/woke` too, which in an
  ordinary turn are no operation. Attaching a viewer, or not, therefore
  leaves the session log and every transcript byte-identical.
- **Confined.** In an observation turn, every other operation is refused
  `permission_denied` ("operation not permitted in an observation turn"),
  except reads of host-store paths whose descriptors declare
  `observation` (read live, in every mode, and never pinned). Beneath
  `/iso` only `iso/turn/*` and `iso/server/observe*` are served, even
  where spec 12 classes a path `observation`. So an observation turn
  cannot consume input, write an effect, call a peer, or observe a Block
  (its own Block least of all: it is a turn of the instance, and an
  observation from a Block is refused, below). Memory growth is refused:
  the runtime holds the memory limit at its current size for the turn,
  so `memory.grow` returns `-1`, and a guest that traps on failed growth
  traps.
- **Globals are restored, always.** After every observation turn, on any
  instance, the runtime restores every mutable global to its value before
  the turn, and the `turn_stamp` it keeps for transcripts and checkpoints.
  This is cheap and covers `__stack_pointer` and `turn_stamp`. A host can
  reach only exported globals, so only a **checkpointable** Block (every
  mutable global exported, no table written) is observed at all, on a
  running instance too: one that is not is refused `conflict`, naming the
  reason, since what its observation turn changed could not all be put
  back.
- **The observation arena.** A manifest MAY declare
  `"observation_arena": {"first": p, "pages": n}`, a range of `n` pages
  starting at page `p` that the Block's observation handlers use as
  scratch. Before every observation turn, on any instance, the runtime
  saves those pages, and after it, restores them. A Block with no arena
  declares that its observation turns write no memory at all.
- **Delivery comes from the arena.** Every read answer in an observation
  turn, the `iso/server/observe*` drain included, is delivered by the host
  calling the guest's `block_alloc` (spec 11), and each import call names
  an 8-byte ret record in guest memory. In an observation turn,
  `block_alloc` MUST return memory inside the arena, and the ret record
  MUST lie inside the arena. A guest does this by switching `block_alloc`
  to a bump allocator over the arena while its turn reason is `observe`,
  and resetting it at the start of each observation turn. The runtime
  refuses an import call whose ret record lies outside the arena, and a
  `block_alloc` result outside it (the import fails `permission_denied`,
  and the answer is not delivered). A Block that serves observations on a
  **running** instance therefore MUST declare an arena: one with no arena
  has nowhere to receive a Request, and its observation turns fail every
  import. On a held instance, rollback covers allocator writes anyway, but
  the same refusals apply, so a guest behaves alike in both cases.
- **The obligation.** Serving an observation Request MUST leave the
  Block's computation unaffected: no unit spent, and **no memory written
  outside the arena**. Handlers MUST NOT use the Block's general allocator,
  because allocator state is memory that later ordinary turns read.
  Globals and the arena are restored by the runtime, so the obligation is
  exactly "write only the arena". On a **held** instance it is enforced
  anyway, by rollback (below). On a **running** instance it is a contract
  the Block keeps and the runtime does not check, except in verification
  mode, which hashes every page outside the arena before and after each
  observation turn and fails the Block (`conflict`, "observation turn
  wrote outside its arena") when one differs. Live views are trusted only
  within this contract. A Block that breaks it makes its runs depend on
  when a viewer looked, and the failure surfaces as replay divergence.
- **Traps.** A trap in an observation turn fails the Request (`other`,
  carrying the trap message). On a held instance it does not fail the
  Block, because the rollback follows. On a running instance it fails the
  Block, because nothing can vouch for its state.
- **Unanswered Requests.** An observation Request the Block consumed but
  did not answer in its observation turn is dropped when the turn ends.
  Its requester gets `deadline_exceeded`, and it is never redelivered.

The management side reaches the path at `<inst>/blocks/<b>/observe/<path>`.
A **read** there becomes an observation Request for `<path>` to Block
`<b>`. Observation is read-only: a write there is refused
`permission_denied`, because whatever it did would be rolled back on a
held instance and must change nothing on a running one. These paths are
reachable **only from the management side**, never from a guest
namespace: a read made by a Block (one wired the management store,
`instances/self/…` included) is refused `permission_denied` at once, so
no turn ever waits on an observation — of itself, or of an instance whose
hold its own turn keeps from being established. The precedent is the
network `Observer` (spec 15, *Observation*). Their descriptors declare
class `observation`, `meta` describing `observe` and every path beneath
it. A Block with no observation turns is refused `conflict`, naming why:
a run-driven Block, one not yet started (a lazy Block nothing has
called), and one whose run is over (Requests pending when it ends fail the
same way).

`iso/execution/budget` (spec 13) describes the host, and spec 12 already
leaves it outside the determinism claim. Fuel spent in serve and
observation turns is counted there. Observation turns are not counted in
`turns`. The meter is neither captured nor rolled back, and a Block that
reads it can see that interleaved turns happened.

### Inspecting a held instance in place

To see a Block as it is now, hold the instance and observe it:

```
write <inst>/paused true
read  <inst>/blocks/container/observe/processes/1/regs
→ {"rip": 4198400, …}
read  <inst>/blocks/board/observe/display
→ …
write <inst>/paused false
```

For each observation on a held instance, the runtime:

1. takes the observation action's place in the instance's serialized
   actions (*Holds*);
2. ensures a **rollback base** for the Block: the image as of the last
   committed capture, plus every page in the runtime's dirty union (*Lost
   bits are kept*) written to the page store. This is an incremental
   capture, internal and unminted. Its items carry provisional references
   until the runtime calls into the Block again (a step, a serve turn, its
   first ordinary turn after the release, or a capture's `written_pages`
   call), when the base no longer describes it. **The base goes with its
   pages**: a page a base puts in the page store is **base-owned** until
   anything else puts, selects or commits it (an upload with `write
   pages`, a capture, an import, a checkpoint). When a base is dropped,
   each base-owned page it names that nothing names then (no other base,
   no checkpoint, no capture or import in progress) is deleted, whichever
   base stored it, so a debugger's loop of steps and observations leaves
   nothing behind, nor do two Blocks' bases sharing a page. A page a
   capture adopted, or a user uploaded, before or after, stays. A capture's
   staged image whose commit is still on its way stays staged. A second
   observation at the same boundary reuses the base, so it costs
   nothing here. **For an
   instance never captured, the first base is a full capture**: every page
   is hashed, which is O(memory) (16,384 pages for zaqaru at 1 GiB).
   **The last base is kept** when the Block runs on, and the next base is
   incremental against it (the pages `written_pages` and the replies
   reported since it), so the full capture is paid once, not at every
   pause; it stays until the next base is taken, or a capture (newer
   still) drops it, so at most one base's pages outlive their boundary.
   That is retained memory: up to a whole image (for an instance never
   captured) held in the page store, and charged to its quota, while the
   Block runs on, and the next base or capture stores the pages written
   since beside it. It never makes either fail: when they do not fit the
   quota beside the kept base, it goes first (the next base is then a
   full capture again). A
   module without `written_pages` gets a full capture each time, as its
   captures do. **A fork's base** is the checkpoint it was restored from,
   with an empty dirty union. The guest's tracking agrees, because the capture's
   `written_pages` call reset it in the image that was captured;
3. records the Block's globals and `/iso` state;
4. runs one observation turn, offered the Request (*The observation
   path*);
5. finds the pages the turn wrote, and restores exactly those pages from
   the base:
   - with `written_pages`: the pages it reports (asked again after the
     turn), the arena, plus the pages the runtime's imports wrote into;
   - without it, or after a trap: the runtime compares every page against
     the base, which is O(memory) per observation. A module without the
     export can be observed in place, but at that cost;

   It then restores the globals and `/iso` state, except that the answered
   observation Requests stay consumed. (The turn's `written_pages` call
   reset the guest's tracking, and the rollback restores the tracking as
   the base holds it, so the dirty union gains nothing.)

With the hint, the cost is the pages the observation turns touched, plus,
for the first observation after the Block last ran, the pages it wrote
since the last capture. The original instance is then exactly as it was,
by construction, provided the hint is complete. That is the same trust a
checkpoint places in the hint. Verification mode checks the hint: it
compares every page with the base after the turn, and a page that
changed which the hint did not report fails the observation (`conflict`,
"written_pages under-reported page `i`") unless every byte that changed
in it is one the runtime's own imports wrote (deliveries and ret records,
which no hint reports). The page is restored all the same, so the
instance is as it was either way. (Comparing after the rollback alone
would check nothing: the arena and the imports' pages are restored
whatever the hint says.)

Observation needs the observed Block to be checkpointable, on a held
instance and a running one alike (*Globals are restored, always*).
Otherwise it is `conflict`, with the reason.

### Inspecting the past: forks

To see an instant that has passed, restore a checkpoint held, observe the
fork in place as above, and discard it:

```
write instances {"from": {"path": "checkpoints/3"}, "start": "held"}
→ instances/outstanding/1
read  instances/outstanding/1/blocks/container/observe/processes/1/regs
write instances/outstanding/1 null
```

Discarding the fork runs nothing: it is held when it is released, so its
Blocks end at their gates and it never goes live (*Holds*, *Holds end
with the instance's shutdown*). The same holds for every held instance,
however it is shut down.

A fork costs a full restore: instantiation, growing memory to `size`, and
copying every non-zero page. That is O(memory) in time, and one more copy
of the image in memory beside the original and the page store. At 1 GiB
that is 16,384 pages copied and about 1 GiB more resident, and in a
browser it is a second full wasm memory. Use forks for points in the
past, and in-place observation for now. Combined with a seek by unit that
pauses (*Seek to a unit*), a debugger reaches any instant with at most one
restore and observes it in place from then on. An instant between two
checkpoints is reached from the earlier one: restore it held with
`replay` and an `until` (*Restoring*), wait for the Block's `turn` to
report the `until`'s stamp, and observe there.

```
write instances {"from": {"path": "checkpoints/3"}, "start": "held",
                 "replay": {"container": {"transcript": "container",
                                          "until": {"stamp": 16000000000}}}}
```

`fw` does this for a checkpoint directory: `fw restore DIR ID --observe
[BLOCK=]PATH …` restores the checkpoint held, reads each path on the
Block's observation path in order, prints one JSON line per read, and
shuts the fork down held, so nothing runs (with `--record`, the session
log stays empty). A stopping signal ends the reads at once.

### Live views

A framebuffer or a board display that a person watches while the Block
runs is an output the Block **serves** and the host **pulls**. The host
reads `<inst>/blocks/<b>/observe/display` while the instance runs, and the
Block answers in an observation turn at its next boundary. Nothing is
recorded, and a replayed or sought run shows its picture too. The runtime
restores the Block's globals and its observation arena after each such
turn. Everything else rests on the Block's obligation to write only its
arena (above). **Live views are trusted only within that contract**, and
verification mode is how a Block author checks that a guest keeps it.
The Block does not push frames
through a store, so a live view never marks a mount in `effects` and
never stands in the way of a checkpoint.

### Nothing is replay-exempt

The runtime never marks an application read replay-exempt (spec 13,
*Resumable execution and inspection*). The only operations off a
transcript are those on observation paths, and those whose store declares
them `observation` and meets that class's obligation. The working mailbox
carries only working traffic.

## What Changes From Today

Concretely, against the reference runtime (`featherweight/runtime`):

- **Core binding** (`core_wasm.rs`). `prepare` accepts a module with `turn`
  instead of, or beside, `run`, and checks `turn.unit`. Checkpointability
  is decided at load. The driver calls `turn` in the loop of *Driving*,
  reads `turn_stamp` at each import (`core_wasm/imports.rs`) and after each
  turn, and keeps fuel and epoch as the backstop (today they bound the
  whole `run`). Observation turns run with a memory limit pinned at the
  current size, with mutable globals and the declared observation arena
  saved before and restored after. Imports in an observation turn refuse
  ret records and `block_alloc` results outside the arena. Spec 11's rule
  3, "Blocking is real",
  gains the turn exception.
- **Non-waiting reads** (`iso.rs`, `namespace.rs`). Inside a turn, every
  declared-blocking read is polled once, and the `/iso` waits answer
  absent. The meta lens learns the `expired` field (`meta.rs`).
  Observation turns refuse non-observation operations.
- **`iso/turn` and `iso/server/observe`** (`iso.rs`), in `/iso/meta`, with
  spec 12's class table extended. `iso/turn/*` is refused `not_found` for
  run-driven Blocks. Every operation of an observation turn bypasses the
  recorder and the replayer, refusals included, and is witnessed in a new
  observation log rather than the session log. A response to a token the
  instance never issued is acknowledged and dropped.
- **Holds** (`runtime/instance.rs`, `turnstile.rs`). A per-instance hold
  count, serialized actions, one serve turn per pending in-instance
  Request from a mid-turn caller (its call failing `conflict` at once if
  the serve turn leaves it unanswered), frozen clocks, and timers,
  watches and wake sets
  disarmed while held. Hold-taking writes from a Block of the same
  instance answer at once and take effect after the caller's turn, with
  `pending` handles.
- **Scheduler** (`turnstile.rs`, `determinism.rs`). A park kind for an
  idle turn-driven Block, wake evaluation at scheduling points, and a
  virtual-clock peek and instance-wide advance. The simulation refusals
  in `iso.rs` (`arm_watch`, the `timers` write, the seek re-arm) apply
  only to run-driven Blocks. The scheduler's draw state can be exported
  and restored.
- **Time and entropy** (`block.rs`, `determinism.rs`). The monotonic clock
  gains an offset (a restored base) and a stop while held. `IsoSources`
  exports and imports its entropy state and tick count.
- **Transcripts** (`transcript.rs`). `TranscriptEntry` gains `stamp`. New
  line kinds `turn` and `turned` (operations), and `compat` and `clock`
  (not operations).
  `RunEncoder` leaves `stamp` out of identity and encodes stamp
  progressions on repeat lines. Replay calls turns with recorded budgets
  and splits turns for unit seeks. `SeekPoint` gains a unit horizon, and
  `fw --at` gains `BLOCK@N` and `--pause`.
- **Management store** (`spawn.rs`, `runtime.rs`). `management_store`
  becomes an `OverlayStore`: `instances` (the existing `HandleStore`,
  whose handles gain `paused`, `checkpoints` and `blocks/<b>/{turn, step,
  observe}` on the management surface only), `checkpoints`, `pages` and
  `blobs`. Restore goes through the spawn collection (`{"from": …}`).
- **Providers** (`structfs-net` `Resume`, `namespace.rs`'s `SeekResume`).
  A resumable mount exports its state at a boundary and reconciles from
  it at a restore, in addition to the seek feed. Mounts gain a written
  flag. A host store gains a way to declare its paths checkpoint-safe
  sinks.
- **Meter** (`driver.rs`). The unit counter and `turns` are reported per
  turn.
- **Units** (the reference runtime has them). The manifest parser (`turn.rs`) takes
  `turn.units` and `turn.primary`, refuses duplicate keys, and refuses a
  unit named `time`, `turn.unit` included (today it accepts any
  non-empty string); `prepare` checks each counter global and the
  `turn_limit` export. The driver reads every counter at each import and
  after each turn, calls `turn_limit`, and records `limits` and stamp
  maps; `RunEncoder` keeps a progression per unit. The compat record and
  checkpoints carry `units`. `SeekPoint` and `until` gain `{"unit", "at"}`
  (with `time`, from the fast-forwarded clock and the idle stretches'
  `advance_ns`), and `fw --at` gains `BLOCK@UNIT=N`. The management store
  gains `blocks/<b>/breakpoints`, `turn`'s `units`, `hit`, `missed` and
  `time`, and `step`'s `unit`; a breakpoint's stop hold is the existing
  stop hold, released and re-granted under `Simulation` as result `3`'s
  is (`Namespace::wait_hold`).
- **First stopping point** (`transcript.rs`). Every budget, the primary's
  included, is met at the first stopping point (*Declared metering*),
  which tightens `turn(budget)` for existing guests. `check_split`
  relaxes to match: only operations stamped below N must precede a split
  at N, and operations stamped N may follow it.

Nothing changes for run-driven Blocks, except that a declared replay key
is checked.

**The browser host** (`featherweight/host/browser`) is a single-Block
binding host today. It has no assemblies, management store, scheduler, or
timer and watch machinery beyond what its README lists. To pass zaqaru's
Node checks it needs:

- the `turn` binding and the driving loop;
- `iso/turn` and wake sets over its SharedArrayBuffer rings;
- instances with holds;
- the management store with pages and blobs hashed by SubtleCrypto;
- capture, restore and in-place observation;
- the transcript lines above in `transcript.ts`;
- the held-shutdown rule (*Driving*, *Shutdown*) everywhere. Its
  instances (`instance.ts`) follow it: shut down held, they end where
  they stand. So does its bare turn driver (`driveTurns` in `turns.ts`,
  a Block run without an instance): a stopped Block, or one held at a
  pausing seek's landing, waits there for its shutdown and then ends at
  its gate with no further turn, as the reference runtime's does
  (`a_stopped_block_shut_down_ends_at_its_gate` in
  `featherweight/runtime/tests/turns_cross_host.rs`);
- the network for its instances, resumed on restore (a `providers`
  entry, in the reference `Resume`'s shape), and a way for the page to
  reach a Block's published port.

It has all of these. Units follow the same contract there: the browser
host takes the same manifests (reading each counter's and `turn_limit`'s
type from the module's binary, since a browser cannot reflect them),
records the same lines (`turns-units-recorded.jsonl` replays there and
is recorded there byte for byte, tests 23 and 39), serves the same
breakpoints and `turn` fields, and lands the same seeks in any unit,
`time` included under its seeded sources, at the same first stopping
points; a checkpoint with breakpoints and a stamp map crosses between
the hosts both ways (`checkpoint-units-recorded.json`). It has no
`Simulation`, so the parts of *Units and breakpoints under determinism*
that need it do not apply there. It takes a restore's `until` in every
shape, landing at the same stamp map and image as the reference runtime
(`until-units-recorded.json`). A browser cannot cap a module's own memory, so
there an observation turn's `memory.grow` is pinned by running a
checkpointable module rewritten: each `memory.grow` calls an appended
function that answers -1 while an appended, exported global is set (the
artifact blob stays the bytes given). Its observation is for instances
(the management store's); a Block it runs in a worker has none.

This is zaqaru's ask 7. Acceptance is staged for it (below).

## What This Replaces

zaqaru's private exports and host features map onto this chapter as
follows. Once both reference hosts implement it, zaqaru can delete
`crates/host` and its tape and run as an ordinary Block.

| zaqaru | This chapter |
|---|---|
| `zaqaru_run(until) -> i32` (`crates/guest/src/boot.rs:72`), the host's `Turn` (`crates/host/src/lib.rs:49`) | The `turn(budget) -> i32` export, with `turn.unit` in the manifest, and the runtime's driving loop |
| The stop-at variants (`boot.rs:158`, `boot.rs:234`) | Result `3` (stopped) and its stop hold, `step {"budget"}`, and seek to unit N |
| The host's idle sleep (`iso/time/after/{min(ms, 20)}`, then a lens read) | `iso/turn/wake` with watches and a `deadline`, with no polling and no 20 ms latency. For idle turns to compress into repeat lines, the kernel's `System::idle` (`crates/kernel/src/system.rs:810`) moves to a relative wake set (an unchanged `iso/time/after/{ms}` watch) and reads the clock only when woken by it: today it reads `iso/time/now_unix_ns` and `iso/time/monotonic` every round and waits on an absolute deadline, which no repeat line can hold (*Turn lines*). With no timer pending, it waits on inputs only, with no time wake at all, so its 250 ms patience bound becomes unnecessary |
| `Snapshot`, `Container::restore` (`crates/host/src/lib.rs:90`, `:147`, `:167`) | `write <inst>/checkpoints {}`, the checkpoint value with its definition and artifact blobs, and `write instances {"from": …}`, always a fresh instance |
| `zaqaru_written` (`boot.rs:399`) | The optional, trusted `written_pages` export |
| `Container::ask`, the `Server` mount (`crates/host/src/store.rs:341`), the kernel's `serve` (`crates/kernel/src/server.rs:72`) | `iso/server/observe`, served in observation turns, and `<inst>/blocks/<b>/observe/…`, rolled back on a held instance |
| The tape (`crates/host/src/store.rs:468`) | The Block's transcript (spec 12), with turn and turned lines and `stamp`s |
| The tape's engine tag (`store.rs:216`) | `replay_key` in the manifest, the `compat` record, and the refusal before start |
| Seek by retired instruction | Seek by unit: `--at BLOCK@N`, landing exactly by split turns |
| `stopAtBoard({time})` and `stopAtBoard({instructions})` (`web/zaqaru.js:962`), over `zaqaru_stop_at_board` (`crates/guest/src/boot.rs:230`) and `System::hold_board` (`crates/kernel/src/system.rs:460`) | Declared units: `"turn": {"units": {"instructions": "turn_stamp", "board_ps": "board_time", "board_instructions": "board_retired"}, "primary": "instructions"}`, with `turn_limit` holding the board at a horizon as `hold_board` does. A seek or `until` in `board_ps` (`--at BLOCK@board_ps=N`) lands exactly by split turns, idle turns included, since the board moves in those, against recorded clock readings. A breakpoint in `board_ps` set while held replaces a stop-at call made as a Request. Unlike `zaqaru_stop_at_board`, whose stop is "for reading, not for continuing", a turn stopped at a limit is a continuation point. What the board read depends on, `hold_board`'s `collect()`, happens before the stopping point, split-invariantly (it changes nothing a longer turn would not), so the landing's board read is the live read; the rest of a turn's bookkeeping after the stop (the pump, the clock read, `serve`) is done by the continuation, as split invariance in every unit requires. `zaqaru_run`'s early `0` when the board has moved (`boot.rs:106-109`) goes: declared metering lets a turn return `0` only at its budget or a limit. The `stalled` and `bound` give-ups become rule 4's refusal of a target the run never reaches |
| `container.value("board")` for the Doom panel | A live view: `observe/display`, served by the Block and pulled by the host |
| Writes to `services/telemetry/{statistics, timeline, progress}` | A checkpoint-safe sink, which never blocks a checkpoint |
| The driver counters `retired` and `turns` (`zaqaru-featherweight`) | `turn_stamp`, reported as a driver counter in the declared unit, and `turns` |

## Acceptance Criteria

### zaqaru's own checks

This chapter is done when zaqaru's checks pass on hosts built on
featherweight, with zaqaru's tape and `crates/host` deleted. Acceptance is
staged:

- **Stage 1, Rust (`featherweight-runtime`, and `fw` for the second
  process).** The fixture tests below pass, and zaqaru's Rust
  equivalents pass. They are tests that embed `featherweight-runtime`
  through its management store, as zaqaru's own host does, or drive `fw`
  from outside through `--control` (*Through `fw`*), and `fw restore`
  for the second-process check:
  - a Hubris run is checkpointed three times;
  - from each checkpoint, about 1,850 board reads through `observe` match
    the live run's;
  - zaqaru's 12 seeks in the board's time land exactly, 12 of 12: each
    is a seek in the declared `board_ps` unit (*In any unit*) to a board
    time at which the live run read the board, three of them at instants
    the container idled (`replay.mjs`'s last three), and each seek's
    board read, digest of the board's memory included, matches that live
    read. The 12 are taken at **distinct** board times: a halted or
    paused board keeps its time while a debugger changes its memory, so
    a seek lands at the first stopping point at that time, before those
    changes (as zaqaru's `stopAtBoard` does today), and a sample read
    later at the same time would not match. A seek in `board_instructions` lands just after that
    instruction, exactly, and a seek by `turn_stamp` (zaqaru's retired
    instructions) lands at the first of the board's instants at that
    count, as `replay.mjs` reports;
  - a Jupyter image is booted and checkpointed by a first process that
    embeds `featherweight-runtime` and exports the checkpoint to a
    directory with `featherweight::checkpoints::export`; a second `fw`
    process restores it (`fw restore`) and runs `kernel_info`, `1 + 1` =
    2, a file save and read, and a session shutdown. (The first process
    may be `fw` itself, `fw run --control SOCKET --checkpoints DIR` with
    the checkpoint taken by `fw ctl`, now that open question 14 is
    resolved.)
- **Stage 2, the browser host (zaqaru's ask 7).** The Node scripts pass on
  `featherweight/host/browser`:
  1. `demo/hubris/replay.mjs`: from each checkpoint, the board reads
     (`observe` on a held instance, or on a held seek) match the live
     run, and its 12 seeks in the board's time land exactly, 12 of 12,
     as in stage 1: `stopAtBoard({time})` becomes a held restore with an
     `until` in `board_ps` (or a breakpoint in it), the idle instants
     included, and `stopAtBoard({instructions})` one in
     `board_instructions`. Hubris's telemetry writes go through a sink and
     do not block the checkpoints.
  2. The Jupyter restore-from-snapshot check: `web/preboot.mjs` boots to
     listening, takes a checkpoint, and persists it with its pages and
     blobs as values. Then `web/check-jupyter.mjs` restores it in a new
     process, with nothing but those values, and runs the same sequence.
     Its monotonic clock continues across the restore.

Before stage 1 is accepted, the cost of fork-based and in-place
inspection is measured on the Hubris and Jupyter images: restore time,
resident memory, and pages rolled back per observation. The gate passes
when, on the reference runtime with the `written_pages` hint and
verification off:

- **In-place observation** of a held 1 GiB instance, where the Block
  wrote about 1 MiB (16 pages) since the last capture and the observation
  turn writes a few pages, answers in **under 50 ms**. The work is hashing
  and storing about 16 pages (well under 5 ms of SHA-256 and copying), one
  zero-budget turn, and restoring a few pages. 50 ms leaves an order of
  magnitude for overhead and still lets a debugger step and re-read its
  views at 20 Hz. zaqaru's `Container::ask` costs one zero-budget turn, and
  the gate keeps in-place observation within that interactive class.
- **A fork** of a 1 GiB checkpoint (instantiate, grow, zero, copy 16,384
  pages from the page store) is ready to observe in **under 2 s**. Copying
  1 GiB is a few hundred milliseconds, and fetching pages through the store
  is most of the rest. 2 s is a tolerable wait to jump to a past instant
  once, after which observation is in place.

If the in-place figure fails, the qualifier alternative on this section
(trusted observational Requests) is revisited. If the fork figure fails,
the in-process fast path (*page storage shared with the engine*) becomes
required rather than optional.

The reference runtime's synthetic measurement
(`featherweight-runtime`'s `observation_cost_at_one_gib`, release, a guest
grown from 2 pages to 1 GiB with every page distinct, whose observation
turn writes three pages besides its arena) passes both: in-place
observation 8–9 ms (5 pages rolled back per observation; about 65 µs
again at the same boundary), a fork ready to observe in about 180 ms,
with about 3.5 GiB resident for the original, the fork and the page
store. A **cold restore**, which the gate does not define, is measured
too (`featherweight`'s `a_cold_restore_of_one_gib`, release): a second
`fw` process that restores a 1 GiB checkpoint from its directory (reading
and verifying 16,384 page files) and observes it takes about 7.3 s;
writing that directory took the first `fw` about 140 s, most of it
syncing each page file. The Hubris and Jupyter measurements remain stage
1's.

### The fixture guest

Inside this workspace, define `turn-counter`: a hand-written core-wasm
module (`featherweight/runtime/tests/fixtures/turn-counter.wat`, mirrored
into `featherweight/host/browser/test/fixtures/`) with:

- the manifest `{"serialization": "application/json", "turn": {"unit":
  "ticks", "quantum": 1000}, "replay_key": "turn-counter/1"}`;
- `turn(budget)`: for each of up to `budget` ticks, it increments a 64-bit
  counter. It writes the counter into page 2 every tick, page 3 every 16th
  tick, page 4 every 256th and page 5 every 4096th, so the four pages
  change at different rates. Every 1000th tick it reads `iso/random/int`
  and folds the value into a hash. Every 100th tick it drains
  `iso/server/requests/pending` and serves `read count` and `read hash`.
  Those operations happen at unit-determined points only, so continuation
  turns obey *Continuation and split invariance*;
- in turns whose reason is `wake`, `serve` or `restore`, and in a `step`
  when its own last return was `idle`, it reads `iso/turn/woke` and drains
  its mailbox before ticking. A `step` after a `running` or `stopped`
  return is a continuation, and it does neither. In
  observation turns it serves `iso/server/observe/pending` (`count`,
  `hash`, `pages`, and `probe`: the statuses of a write to
  `iso/console/tx`, a read of `iso/random/int`, a read of a peer's path
  and a `memory.grow`, for test 12) and nothing else, and returns `2`
  (which an observation turn's result never means, for test 24). It tells
  an observation turn from a serve turn by reading `iso/turn/woke`
  through the arena, which a serve turn's read leaves as it found it. It
  uses only page 6, which it declares
  as its observation arena (`"observation_arena": {"first": 6, "pages":
  1}`) and never touches in ordinary turns. Its `block_alloc` is a bump
  allocator over page 6 while the turn reason is `observe` (reset at each
  observation turn), and its ret records lie in page 6 too, so every
  answer and ret record of an observation turn lands in the arena. A
  variant `turn-counter-leaky.wat` also writes page 7 in observation
  turns, and a variant `turn-counter-heapalloc.wat` keeps its ordinary
  `block_alloc` in observation turns;
- an idle phase: when `ticks` reaches a multiple of 5000, it writes a wake
  set (`iso/console/ready` and a deadline 10 ms ahead on
  `iso/time/monotonic`), returns `1`, and continues when woken;
- `finished` at the tick count given by `iso/self/args[0]`;
- exported `turn_stamp` (the tick count, stored before every import) and
  `__stack_pointer`;
- an exported `written_pages` that tracks its own page writes, a build
  variant without it (`turn-counter-nohint.wat`), and a deliberately wrong
  variant that never reports page 6 (`turn-counter-badhint.wat`). The
  fixture tracks the pages it writes in a bitmap in page 0, so its
  `written_pages` always reports page 0 (the call writes the report
  there), and it always reports page 6 too: its observation turns write
  the arena and must not write the bitmap, so the hint over-reports it
  (the badhint variant drops exactly that). The reference tests derive the variants from the fixture by
  substitution rather than keeping copies; test 8's under-reporting
  variant omits page 2, which ordinary turns write;
- a breakpoint: a write of `{"at": N}` to its store's `break` makes the
  turn that reaches tick N return `3`;
- a variant `turn-caller` that, every 500 ticks, reads `count` from a peer
  `turn-counter` wired at `services/peer`;
- a variant `turn-counter-units` for several units, standing in for zaqaru's
  board: its manifest declares `"turn": {"units": {"ticks": "turn_stamp",
  "beats": "beat_stamp"}, "primary": "ticks", "quantum": 1000}`, and it
  exports `turn_limit`. `beats` is coarse and moves on its
  own: every 3rd tick adds 5 beats, and every turn whose reason is
  `wake` (an idle turn's wake) runs 1000 beats, in steps of 5, after
  draining its mailbox and before ticking, spending no ticks, as a board
  runs on while the container idles. Its stopping points are between
  ticks and between those steps, so a limit in `beats` can end a wake
  turn inside its run, and the continuation finishes it. Its stamps are
  maps, and every 1000th beat it reads `iso/random/int` too, so
  operations fall at points `beats` determines. Like zaqaru's slice
  bookkeeping, at each multiple of 500 ticks it reads `iso/time/monotonic`
  **after** the stopping point at that count, so the read is stamped at
  the count a split there lands on and falls in the continuation. A
  variant `turn-counter-units-limittrap` traps in `turn_limit`.

### The tests

`featherweight/runtime/tests/turns.rs` and `checkpoints.rs`, each with a
browser-host counterpart under `featherweight/host/browser/test/` (stage
2):

1. `split_turns_reach_the_same_state`: `turn(300)` then `turn(700)` leaves
   the same stamp, memory hash, globals and operations, turn and turned
   lines excluded, as `turn(1000)`, from several starting stamps.
2. `a_turn_never_waits_on_a_declared_wait`: inside a turn,
   `iso/time/after/60000`, an empty `iso/server/requests` and
   `iso/console/ready` answer absent, the turn returns in under one
   second, and no timer was registered.
3. `idle_wakes_on_mailbox_deadline_and_watch`: each wake kind alone resumes
   the Block, and `iso/turn/woke` names it.
4. `simulation_admits_turn_wakes_deterministically`: two `turn-counter`
   Blocks under `Simulation { seed }`, with deadlines and watches, give
   byte-identical transcripts and session logs for one seed, and different
   schedules for some pair among eight seeds. A run-driven Block in the
   same assembly is still refused `iso/watches` (`conflict`), and a wake
   watch on a peer-served path is refused `conflict`. The runs are repeated
   with a live viewer pulling `observe/count` at random wall-clock times,
   and the transcripts and session logs are still byte-identical.
5. `turn_lines_record_budget_before_and_result_after`: every turn has a
   turn line before its operations and a turned line after. A turn that
   traps has a turn line and replays to the same trap. 1000 identical idle
   turns record as one repeat line whose stamp progression expands
   exactly.
6. `checkpoint_and_restore_continue_the_recorded_run`: record a run,
   checkpoint at turn k, and restore with `replay` from the cursor. The
   restored run consumes the rest of the transcript without divergence and
   ends with the same `hash`.
7. `restore_is_fresh_and_zeroes_absent_pages`: the restored memory's size
   equals the checkpoint's, every page absent from the map reads zero (data
   segment pages included), and the original instance is unaffected.
8. `incremental_capture_writes_only_changed_pages`: the second checkpoint
   adds at most the counter pages and the pages imports wrote, with and
   without the hint, under verification mode. A capture that fails after
   `written_pages` loses no dirty page: the next capture is complete under
   verification.
9. `checkpoints_round_trip_between_processes`: export a checkpoint with its
   pages and blobs, import them into a second runtime that has never seen
   the definition or the artifact, restore, and read the same `count` and
   `hash`.
10. `released_checkpoints_release_their_pages`: releasing every checkpoint
    leaves no referenced page or blob, and deleting a referenced page is
    `conflict`. A page reused by a capture in progress survives a
    concurrent release of the only other checkpoint that names it.
11. `observation_in_place_rolls_back`: on a held instance, `observe/count`
    and `observe/pages` answer, the Block's memory hash and globals are
    unchanged afterwards, the transcript is unchanged, and verification
    passes. With `turn-counter-badhint`, verification fails the
    observation `conflict`. With `turn-counter-nohint`, the observation
    also rolls back, by comparing every page. The first observation of an
    instance never captured takes a full capture first.
12. `observation_turns_are_confined`: an observation turn's write to
    `iso/console/tx`, read of `iso/random/int` and peer call are refused
    `permission_denied`, and its `memory.grow` returns `-1`. A write to
    `observe/…` is refused `permission_denied`.
13. `seek_to_a_unit_lands_exactly`: for twelve stamps (0, on turn
    boundaries, inside turns, inside an idle phase, and the last stamp), a
    pausing seek holds with `turn_stamp == N`. Memory equals a straight run
    stepped to the first boundary at stamp N.
14. `a_mismatched_replay_key_is_refused_before_start`: replaying a
    `turn-counter/1` transcript with an artifact declaring
    `turn-counter/2` fails the Block's run with the typed error when its
    task opens the transcript, before its namespace exists, and the Block
    answers no operation.
15. `a_changed_stamp_diverges`: a transcript with one stamp edited diverges
    at that entry.
16. `restore_reconciles_the_network`: a `turn-counter` variant holds a
    listener and a connection on `MemoryNetwork`. After a `running`
    restore, the connection reads `reset`, the listener is re-bound at its
    port (or `lost` under a policy that forbids it), and new ids follow the
    held ones. A `held` restore reconciles nothing until released.
17. `non_checkpointable_modules_are_refused`: an unexported mutable global,
    a table write and an importing start function each make the checkpoint
    write `conflict` with the reason, and the Block keeps running. A Block
    holding a live `iso/proc` child is refused the same way.
18. `stopped_holds_and_step_resumes`: a breakpoint at N returns `3`,
    `turn.status` reads `stopped`, a `step {"budget": 1}` advances one
    tick, and `{"resume": true}` releases the stop hold.
19. `holds_do_not_wedge_peer_calls`: `turn-caller` is mid-turn with a call
    to its peer when a checkpoint is written. The peer gets exactly one
    serve turn, the call is answered, and the checkpoint completes. Run
    with the peer not serving in `turn(0)`, the peer still gets exactly one
    serve turn, the call fails `conflict` as soon as that serve turn
    returns, and the checkpoint still completes. Both cases run with **no
    execution-scope deadline**, under `Live` and under `Simulation`: no
    hold wedges, and under `Simulation` the deadlock detector does not
    fire. Under `Seeded` and `Simulation`, both runs give the same
    transcripts every time. A simulated dependency cycle with no hold
    taken is still detected as a deadlock, as today.
20. `concurrent_holds_do_not_tear`: two checkpoint writes at once, and a
    `paused false` during a capture, each produce checkpoints that pass
    verification, and the instance resumes only after the last hold is
    released.
21. `time_and_entropy_continue_across_restore`: under `Live`,
    `iso/time/monotonic` read after a restore is at least the captured
    value, and a captured deadline fires after its remaining span, not the
    whole span. Under `Seeded`, a restored instance run live gives the same
    transcript tail as the original continuing.
22. `restore_accepts_or_refuses_effects`: a checkpoint of a Block that wrote
    through a non-resumable host mount restores `held` freely. It refuses a
    `running` restore (`conflict`) without `accept` and allows one with it.
    Writes through a sink are not listed.
23. A cross-host fixture (`turns-recorded.jsonl`) recorded by `fw` replays
    in the browser host and vice versa, byte-identical in the interop form
    (stage 2).
24. `interleaved_turns_keep_the_scheduling_state`: a running
    `turn-counter` whose serve turn returns `1` keeps running, and its
    next ordinary turn's `woke` is `budget`. An idle one keeps its wake set
    through a serve turn and an observe turn, and wakes with `wake`. An
    observe turn returning `2` does not end the run. A serve turn's turned
    line records the actual result, and replay applies it by the same
    table.
25. `an_instance_never_holds_itself_from_inside_a_turn`: `turn-counter`
    wired its own instance's management store writes
    `<inst>/checkpoints {}`, `paused true` and a `step` from inside a turn.
    Each write answers at once. The checkpoint reads `{"pending": true}`
    and `paused` reads `"pending"` until the caller's turn returns, and the
    checkpoint is then taken at the next instance-wide boundary and
    verifies. No call reaches its deadline. The checkpoint's `effects`
    does not list the management mount. Restoring from the checkpoint
    while it is pending is `conflict`.
26. `simulation_holds_draw_nothing`: under `Simulation`, a checkpoint taken
    while `turn-caller` is call-parked on its peer leaves the seeded draw
    sequence unchanged. The run with the checkpoint differs from the run
    without it only by the peer's one recorded serve turn. With a peer that
    does not serve in `turn(0)`, it differs only by that serve turn and the
    caller's call failing `conflict`. No execution-scope deadline is set,
    the deadlock detector does not fire, and virtual time is not advanced
    for the call.
27. `viewers_leave_recordings_and_replays_alone`: a recorded run of
    `turn-counter` with a live viewer pulling `observe/count` throughout,
    and its replay with a viewer pulling at different times. The
    transcript and session log equal an unviewed run's byte for byte, the
    replay does not diverge, and refused operations inside observation
    turns appear in no transcript. Under verification on the running
    instance, no page outside the arena changes across any observation
    turn: `block_alloc` deliveries and ret records land in page 6. With
    `turn-counter-leaky` under verification, the first observation turn
    fails the Block `conflict`. With `turn-counter-heapalloc`, every
    observation import is refused `permission_denied`.
28. `references_never_have_effects`: `check_read_consistency` over the
    whole management store, and dereferencing every `Reference` it
    returns, sends no Request to any Block and runs no turn. `store` and
    `observe` are reachable only through their `endpoints` strings.
29. `a_held_fork_accepts_effects_later`: a fork restored held with
    unaccepted `effects` refuses `paused false` (`conflict`), then
    releases after `write <inst>/accept [mount]`.
30. `a_restore_replays_until_a_stamp_and_lands_there`,
    `a_restore_replays_until_an_operation_and_lands_there` and
    `a_restore_until_inside_a_turn_splits_it`: a held restore with
    `replay` and `until` lands exactly there, its memory, globals and
    seeded sources equal to the straight run's at that point, and
    observation there reads the straight run's values; an `until` inside
    a recorded turn splits it. `a_held_restore_until_reconciles_nothing_until_released`:
    a held fork at its `until` reconciles nothing until released.
    `timers_cross_an_until_as_in_the_straight_run`: a timer armed in the
    replayed prefix fires after the landing, and one cancelled in it
    never does, as in the straight run: checked in checkpoints at the
    landing, and run under `Simulation` on virtual time.
    `a_restore_refuses_an_until_it_cannot_reach`: each refusal of
    *Restoring*'s `until` rules.
31. `a_held_fork_is_captured_with_the_arms_it_waits_to_arm`: a
    checkpoint of a held fork that has not gone live holds the timers,
    watches and unread events it was restored with, and a fork of it,
    released, gets the same `woke` and the same events in the same order
    as the first fork. `a_step_before_go_live_numbers_past_the_waiting_ids`,
    `a_step_before_go_live_cancels_a_waiting_timer` and
    `a_pausing_seek_is_captured_with_its_prefix_arms` cover the waiting
    arms' ids, cancels and a seek's capture.
32. The `until` rules of *Restoring*, each by a test named for it:
    `an_operation_until_inside_a_turn_is_refused`,
    `a_landed_fork_checkpoints_its_cursor_and_chains_another_until`
    (by a stamp and by an operation horizon),
    `a_landed_fork_that_steps_holds_no_cursor`,
    `an_until_counts_a_pending_clock_advance_once` (under `Simulation`),
    `an_until_past_a_peer_write_fails_the_block`,
    `a_mount_first_used_in_the_replay_reconciles_at_release`,
    `a_restore_refuses_an_until_without_a_stamp_or_state` and
    `a_fork_shut_down_at_its_landing_runs_nothing`; and, for a cursor
    inside a repeat line, the transcript unit tests
    `an_operation_until_after_a_cursor_inside_a_repeat_line` and
    `a_stamp_until_lands_inside_a_repeat_line_after_a_cursor_in_it`;
    and `turn_around_jumps_repeat_lines_exactly`, which checks that the
    restore write judges an operation horizon line by line, without
    expanding repeat lines, and agrees with the expanded walk.

Units (*The manifest*, *In any unit*, *The `time` unit*, *Breakpoints*),
each a test of `turn-counter-units` unless it says otherwise:

33. `split_turns_reach_the_same_state_in_every_unit`: from several
    starting stamps (one inside a wake turn's beat run), `turn_limit(beats,
    a)` then `turn(i64::MAX)` returning `0`, then the continuation toward
    the same target, and `turn(300)` with a `turn_limit` in `beats`, each
    reach the same stamps, memory hash, globals and operations as one
    turn toward the nearer target. A limit inside a coarse step stops at
    the first stopping point past it, and a continuation budget computed
    from the counters runs nothing when the counter is already past the
    target.
34. `a_seek_lands_exactly_in_a_second_unit` and
    `a_restore_until_a_second_unit_lands_there`: a pausing seek (`--at
    BLOCK@beats=N` too) and a held restore with `until: {"unit": "beats",
    "at": N}`, for N on a turn boundary, inside a turn, inside a wake
    turn's beat run and inside a coarse step, land at the first stopping
    point with `beats ≥ N`; memory, globals and stamps equal a straight
    run stepped there with a limit, the remainder is the recorded targets
    less what the short turn spent, and the continuation run live from the
    landing (and from a checkpoint there, imported and restored running)
    takes that remainder as its first turn's budget and limits. A unit the
    Block does not declare is `invalid_argument`.
35. `a_breakpoint_set_while_held_stops_the_block_there`: with the instance
    held and a working Request waiting in the mailbox, a breakpoint
    write answers at once and the Request stays unserved; after `paused
    false` the Block stops with `beats` (and, for a second breakpoint,
    `ticks`) exactly at `at`, `turn.status` reads `stopped` with `hit`
    (ids canonical-decimal strings), and the breakpoint leaves the
    listing. A further `paused true` and `paused false` leave the Block
    stopped: only `{"resume": true}` releases it, and it runs the rest of
    the trimmed turn as a continuation. The transcript holds the same
    operations at the same stamps as a run without the breakpoint. `at`
    already passed is `conflict`; an undeclared unit is
    `invalid_argument`; a 65th breakpoint is `resource_limit`; Null
    deletes one and the collection; a non-Null write to an existing id is
    `conflict` and to an absent one `not_found`. A `step {"budget": n,
    "unit": "beats"}` cut short by a `beats` breakpoint stops there and
    owes no rest: after `{"resume": true}` the Block runs no further
    `beats` for that step, and under `Simulation` it gives up its grant
    and is drawn for its next ordinary turn. A rest that is empty (the
    breakpoint fell where the untrimmed turn would have ended) runs
    nothing at the release.
36. `the_first_of_two_breakpoints_in_different_units_stops_the_block`:
    breakpoints in `ticks` and `beats`, set so that each is reached first
    in turn, stop the Block at the earlier one only, the other still
    listed; set so both fall on one stopping point, they are hit together.
    The trimmed turn line records the budget and the `beats` limit. Under
    `Simulation`, with the scheduler serving only this instance, the
    stopped Block gives up its grant, is re-granted without a draw at the
    release, and the run's draws and session log equal the unbroken run's
    but for the split turns. With a second instance on the same scheduler
    (as `a_stopped_block_does_not_freeze_a_simulation`), the second
    instance runs on while the first is stopped.
37. `a_time_target_lands_inside_an_idle_stretch`, under `Seeded` and
    under `Simulation` (`turn-counter`, a single-unit Block): a seek and
    an `until` in `time` at an instant inside an idle phase land with the
    Block idle after its idle turn, its wake set in force, `turn.time`
    reading the instant; a checkpoint there holds the pending advance,
    and the run handed off from there (or restored from it) wakes when
    the straight run did and records the same turn line. A `time`
    breakpoint hits the same instant with the Block idle, and its release
    gives the same wake turn. Under `Live`, each is `conflict`, and a
    `step` in `time` is `invalid_argument`.
38. `a_checkpoint_carries_breakpoints`: a checkpoint of a Block with
    breakpoints set, and one of a Block stopped at a hit, restore with the
    same ids and `hit`, the fork mints past `next`, the stopped fork holds
    its stop hold from instantiation, and deleting a breakpoint in the
    fork leaves the original's. An imported checkpoint whose breakpoint
    names an undeclared unit, or names `time` in a `live` checkpoint, is
    `invalid_argument`; one whose `remainder` is the map form imports and
    restores to a continuation with that budget and those limits. The
    checkpoint at a hit that trimmed its turn holds the rest it owes as
    `remainder`, and the stopped fork's first turn after its release is
    that rest.
39. `a_multi_unit_transcript_replays`: a run recorded with breakpoints,
    steps in `beats` and idle phases replays without divergence; its turn
    lines carry `limits`, its turned lines and entries stamp
    maps, and its repeat lines a progression per unit that expands to
    the lines it replaced; an edited `beats` stamp diverges at its entry.
    Its compat record holds `units`, and replaying it with an artifact
    that declares other units fails before start with the typed
    `conflict`. A cross-host fixture (`turns-units-recorded.jsonl`)
    replays in both hosts, byte-identical in the interop form.
40. `single_unit_transcripts_read_unchanged`: `turns-recorded.jsonl` and
    the transcripts recorded before units existed replay, seek and
    restore as before; `turn-counter` records the same bytes it recorded
    before (integer stamps, no `limits`, no `units`, and its count-`N`
    work before each stopping point, so the first-stopping-point rule
    moves none of it), keeping `turns-recorded.jsonl` and the cross-host
    fixtures pinned; an integer `stamp` is read
    as the primary unit's; and a single-unit transcript replayed with a
    multi-unit artifact is refused `conflict`.
41. `unit_declarations_are_validated_at_load`: each refusal of *The
    manifest* (`unit` with `units`, a repeated name, a malformed name, a
    unit named `time` in `units` and as a legacy `{"unit": "time"}`, a
    missing, non-global, immutable or non-`i64` counter, two units on one
    global, a missing or unknown `primary`, a primary not on
    `turn_stamp`, a missing or mistyped `turn_limit` with several units)
    is `invalid_argument` at load.
42. `breakpoints_wait_for_the_handoff_under_replay`: breakpoints set on a
    Block that replays are not hit in the replay; at the handoff, those
    the replay passed are removed and listed in `turn.missed`, and the
    first one after it stops the live continuation exactly. A breakpoint
    the Block set on itself in the replayed prefix is not set in the
    continuation. A capture at a held landing holds only those not yet
    passed, and an import holding one in force at or below its stamp is
    `invalid_argument`.
43. `a_primary_split_lands_before_work_stamped_at_its_count`: a seek by
    `turn_stamp` to a multiple of 500 ticks lands at the first stopping
    point at that count, before the `iso/time/monotonic` read stamped
    there; the read is the continuation's first operation, the split
    passes the `< N` check, and the continuation runs live from the
    landing to the end. A transcript edited so that an operation stamped
    below N follows the split diverges.
44. `a_breakpoint_written_mid_turn_takes_effect_at_the_boundary`: a
    breakpoint written from outside while the Block is mid-turn, and one
    the Block writes on itself from inside a turn, each take effect when
    that turn returns: the next turn is trimmed for it and stops exactly
    there, or, when the turn in flight passed it, it is removed and read
    in `turn.missed` with the counter it was missed at, until the next
    release and at most 64 of them.
45. `a_breakpoint_reached_on_an_idle_return_holds_the_block_idle`: a
    breakpoint in `beats` reached at the point the Block returns `1`
    takes the stop hold with the Block idle, its wake set in force and
    unarmed while held, `hit` listing it; at `{"resume": true}` the next
    turn is the wake turn. One reached where the Block returns `3` gives
    one stop hold with `hit`, and one reached on a `2` is dropped.
46. `a_time_breakpoint_hits_at_a_boundary`, under `Seeded`: a `time`
    breakpoint passed by a turn's own clock reads is hit at the boundary
    ending that turn, the Block stopped after a `0` and idle after a `1`.
    Under `Simulation`, a `time` breakpoint at the same instant as the
    timers of its instance — one on another of its Blocks, first in key
    order — holds the instance before any of them fires (a checkpoint
    there holds every timer armed, no event unread), while a second
    instance's timer at that instant fires.
47. `a_turn_limit_trap_replays_as_a_trap`: `turn-counter-units-limittrap`
    fails the Block as a trap in a turn does, its turn line already
    recorded with its `limits`, and its replay reaches the same trap.
48. `at_parses_a_unit`: `fw --at BLOCK@UNIT=N` splits at the last `@` and
    the first `=` after it, for block keys that contain `@` and `/`;
    `BLOCK@N` stays the primary unit; a malformed `N` is a usage error.
49. `breakpoints_are_read_consistent`: `check_read_consistency` over
    `blocks/<b>/breakpoints` with breakpoints pending, in force and just
    hit (pending: written while a turn is in flight), and `meta`'s
    descriptors for `breakpoints` and `breakpoints/{bp}`, agree with what
    the store serves, and reading them runs no turn.

## Conformance

### The host conformance kit

The cross-host fixtures above (test 23) and those of specs 09, 12 and 15
form one **host conformance kit**: fixture guests, the transcripts and
checkpoints they produce, and data tables, which any host runs to show
that it agrees with the reference hosts. It lives in
`featherweight-runtime`'s `tests/fixtures/` directory, which ships in
that crate's package, so a host outside the repository has it in any
extracted copy of the crate. The browser host keeps a byte-identical
mirror in `featherweight/host/browser/test/fixtures/`. The kit's index is
`kit.json` in that directory:

```json
{"kit": "isotope-host-conformance", "version": 1, "cases": [ … ]}
```

Every case has a `name` (unique), a `kind`, and `pins`, one sentence
saying what the case holds a host to. The index names every file in the
directory but the native-only test sources the reference runner lists
(`turn-caller.wat`, which no browser fixture mirrors), and every file it
names exists. File names are relative to the directory. The kinds are:

- **`transcript`**: one guest run, recorded or replayed.
  - `guest` is the module (`.wasm`), and `source`, when present, the
    text it is assembled from.
  - `block` is the Block's transcript key, `assembly/block`: the guest
    runs as the only Block of an assembly of that name, and is its public
    Block.
  - `args` (optional, default none) are its `iso/self/args`.
  - `determinism` is `"live"` or `{"seed": n}` (`Seeded` with seed `n`,
    spec 12).
  - `console` is `"none"` (no console attached: a console read answers
    end of input, as in a replay) or `"quiet"` (an interactive console
    nobody types into: never ready, so an idle wait on it waits out its
    time wake).
  - `record` (optional) is `{"file": f, "format": "spec12" | "value-json"}`:
    the run, recorded in that line format (spec 12's plain interchange
    lines, or `fw --record`'s tagged Value lines), MUST produce exactly
    the bytes of `f`. It is present only for runs every host reproduces
    byte for byte.
  - `replay` lists transcripts, each `{"file": f, "format": "spec12" |
    "value-json"}` with its line format as for `record`, each of which
    MUST replay to its end with no divergence and nothing left
    unconsumed.
  - `exit_code`: every run, recorded or replayed, ends with this code.
- **`checkpoint`**: `exports` lists checkpoint exports, each a Value JSON
  document `{"checkpoint", "items", "answers"}` (*Checkpoints are
  values*). For each, a host builds a fresh management store under the
  determinism the checkpoint names, and `console` (as above) for its
  Blocks. It writes every item to its collection (`write pages <bytes>`
  or `write blobs <bytes>`), which MUST answer the item's own path; it
  writes `checkpoint` to `checkpoints`; then, for each key `k` of
  `answers`, it restores a running fork (`write instances {"from":
  {"path": "checkpoints/<c>"}}`), reads `<fork>/store/<k>`, which MUST
  equal `answers[k]`, and releases the fork.
- **`table`**: `files` hold data each host checks its own functions
  against (error kinds, namecode, `/iso` and network answers, class
  records, checkpoints of scripted management sequences, …). `format`
  describes their shape, and `checked_by` names the native and browser
  suites that check them (`{"native": …, "browser": …}`).
- **`guest`**: `files` are binaries (and their sources) the suites
  `checked_by` names run beyond the transcript cases.

A third host runs the kit by reading `kit.json` and, for each
`transcript` case, running the guest with the case's configuration:
recording it when `record` is present and comparing the bytes, and
replaying each `replay` file; for each `checkpoint` case, importing and
restoring as above; and checking each `table` against its own
implementation of what the table describes. The reference runners are
`featherweight-runtime`'s `tests/kit.rs` (`cargo test -p
featherweight-runtime --test kit`, which also runs from an extracted
package) and the browser host's `test/kit.test.ts`. Both run every
`transcript` and `checkpoint` case from its fields alone, and check that
every `table` and `guest` file exists and parses; the suites `checked_by`
names check the tables' contents.

### The split check

The kit checks hosts. A Block's split invariance (*Continuation and split
invariance*) is its author's to show, and a replay cannot show all of
it: which side of a split an operation stamped exactly at the split's
count falls on is not checked (*Seek to a unit*, *What is not checked*).
The **split check** is how an author checks it against their own guest.
(The reference implementation, and its defaults, are `fw check split
ARTIFACT` and the `featherweight-conformance` crate's README.) Any host
with a management store can run its procedure:

1. **Hold at the start.** Every run spawns the guest with `start:
   "held"` (*The Management Store*) under `Seeded` determinism, its
   transcript recorded, so its breakpoints are in force from its first
   turn.
2. **The probe and the holds.** A straight run with the Block's own
   quantum gives its units, its quantum (its first turn's budget), its
   end `E` and the **horizon** `H`: the caller's, or by default the last
   count, in the primary unit and short of `E`, at which it does work.
   One breakpoint at `H` is set in every later run: there the Block is
   held and checkpointed. With the default `H` the run then goes on to
   its end, and is held and checkpointed once more at a second
   breakpoint, the **late** hold `L = E − 1`, when `L` is past `H`.
   With the caller's `H`, every run, the probe included, stops at `H`:
   `H` is the last hold, and a guest that never finishes (a server) is
   checked up to it. With none, `E` must be found, so a probe that does
   not finish within the caller's timeout makes the check refuse, naming
   the caller's horizon as what such a guest needs.
3. **The reference.** The **reference** run has a host quantum (the host
   chooses each budget, *The manifest*) so large that its turns end only
   where the Block's own returns end them (idle, stopped, finished) and
   at its holds. Every run below is compared with it, so a count where a
   turn of the Block's own quantum ends is a split the reference does
   not have.
4. **Quantum runs.** The reference under other host quanta (by default
   the Block's own, one less, coprime with it, one making about seven
   turns before `H`, and the largest prime at or below `H / 60`, whose
   boundaries fall across the Block's own periods, at counts where it
   does no work): every boundary each makes before the last hold is
   checked at once.
5. **The points**, in each declared unit, all before the last hold (in
   that unit, its counter there): every count above 0 at which the
   reference run's operations are stamped (where the guest does work),
   at most a bound of them evenly spaced; around a seeded handful of
   them, the count before, the count after and the count halfway to the
   next; a seeded random sample (64 by default); in the primary unit, the
   count after `H` and the count halfway from `H` to `L`; and explicit
   points.
6. **Split runs.** Each run splits the points it is given in one unit,
   at most 62 (with `H` and `L`, within a Block's 64 breakpoints): a run
   of that many splits, not that many independent checks. The points of
   a unit form interleaved batches (batch `i` of `k` takes points `i`,
   `i + k`, `i + 2k`, …: when there are more than 62, its split turns
   span several points), plus one dense batch of up to 62 consecutive
   work counts (split turns one work period long). Each is split in two
   ways: through **limits**, a breakpoint at every point, each resumed at
   its hit (as a seek or `until` by unit splits a turn); and through
   **steps**, a breakpoint at the first point, then a management `step`
   to each next point (a continuation whose `woke` reads `step`). A step
   trimmed short by another breakpoint is continued, never lost; where
   the Block returns idle, the rest become breakpoints. Then, through
   limits: a seeded handful of close pairs, a work count and the count
   1, 2 or a random distance short of the next work count after it, each
   pair alone (split turns that short); and a seeded handful of points
   each alone (one split in a turn as long as the reference's). A point
   is reported checked only once a breakpoint at it was hit or a step
   landed on it, in every way asked for; a point passed before its
   breakpoint or step (a coarse unit stepping over it) is reported
   skipped.
7. **Compare** each run with the reference: the Block's operations in
   order (up to `H` when the runs stop there), repeat lines expanded and turn and turned lines left out (they
   record the runtime's calls), each with its stamp and the clock advance
   so far; at `H` and at `L`, the stamp and the checkpoint entry (memory
   by page name, globals, `iso`, `wake`, `wake_after`, `status`,
   `effects`, `providers`, `units`), without `turns`, `cursor`,
   `breakpoints` and `remainder`, which are the runtime's bookkeeping
   (the counters are compared through the stamp), and without the pages
   of the Block's declared caches (*Declared caches*, as its `turn` lists
   them), and no other memory; and the ends (exit
   code, last stamp). The first difference is the earliest of the first
   operation that differs before `H`, the state at `H`, one before `L`,
   the state at `L`, and a later operation. A run that does not end (or
   reach `H`) in ten times the longer of the probe's and the reference's
   time and 10 s more (at most the caller's timeout) diverges (`end`): a
   split that sends the guest into a loop or a wait it never leaves
   breaks split invariance. A guest that is merely slow under small
   turns needs a longer timeout.
8. **Narrow** a run that diverges by bisection to one point (through
   steps, to the target of the step that diverges, so a divergence the
   batch's first point alone causes is named at its second; through
   limits, at the point itself), or, when no single point does, to a
   minimal sub-batch (bisection, then dropping each point while the rest
   still diverge, so every point left is needed), and a quantum run that diverges
   to the one of its boundaries that diverges split alone. Report it:
   its unit and count (or the sub-batch), the index of the first
   differing operation (turn lines not counted) or the checkpoint field
   (`memory page 2`, `global calls`, `iso.clock`), and both sides.

A guest that passes makes each operation fall on the same side of every
split the check made as in one longer turn. What it does not cover:
counts where the guest does no work are split only near a few work
counts, past `H`, at the sample and on the quanta's grids (more small
prime quanta widen this, a run each); split turns have the lengths the
batches, pairs, singles and quanta give, not every length; and a
change the guest makes after `L` (in its last count) is compared by its
operations and end only.

**Cost.** Every run starts afresh and runs the guest from its start to
`H` (and on to its end by default), and takes a capture at each hold,
which hashes every non-zero page of memory and copies it into the run's
archive; only the page names are compared, so the checkpoint is
released and its pages deleted once they are read. For a 1 GiB memory
that is about 1 GiB of SHA-256 per capture and up to 1 GiB more memory
while one is held, at peak about twice the guest's. A check takes 2 +
|quanta| + units × (ways × (⌈points / 62⌉ + 1) + pairs + singles)
runs, and about 2·log2(62) and a drop-one pass more to narrow a
divergence: with the defaults (4 quanta, 6 pairs, 4 singles), 256 work
counts in one unit (about 346 points with the near counts, the sample
and the counts past `H`) take 30 runs. For a large guest, a horizon of
the caller's drops the late hold and the run past `H`.

The check's own tests pass the reference fixtures through limits, steps
and quanta, and catch, each named at its point or smallest sub-batch: a
guest that redoes the work at the count it stands at when a turn
begins, through limits and through steps; one that does so only on its
own quantum's grid (caught by a quantum run); one that counts its turns
in a global, one that does so only late in its run (caught at `H`), and
one that does so only past `H` (caught at `L`); one that misbehaves on a
turn shorter than a work period (caught by a close pair), at a turn
starting between work counts (caught near one), at a turn starting far
from every work count (caught by the prime quantum), or on a turn exactly
one work period long (caught by the dense batch); and one that hangs in
a continuation. They check a counter that never finishes up to the
caller's `H`, passing it and catching its turn-counting variant before
`H`, and refuse it without one.

## Open Questions

1. **Run-driven Blocks.** Any run-driven Block in an instance makes holds,
   and so checkpoints, `conflict`. *Recommendation:* keep that for v1. A
   later version could checkpoint per Block and leave run-driven peers to a
   coordinated restore (spec 12).
2. **Deferring simulation.** The `Simulation` admissions are the largest
   scheduler change, and zaqaru's checks do not use `Simulation`.
   *Recommendation:* keep them in the spec, but build `Live` and `Seeded`
   first. Tests 4 and parts of 21 can follow.
3. **Blocking peer reads in a turn** are answered expired without being
   sent. *Recommendation:* keep that. Sending them with an expired deadline
   would cost the peer a Request it can only refuse.
4. **Hash and page size.** SHA-256 over 64 KiB wasm pages.
   *Recommendation:* keep both. SHA-256 is in every browser's SubtleCrypto,
   and a smaller tracking granularity can live inside `written_pages`
   without changing the store.
5. **Adapters.** `WasmBlockDriver` adapters (spec 13) get none of this.
   *Recommendation:* specify the core binding first. An adapter can opt in
   later through a driver trait that exposes turn, globals and memory, once
   a second binding needs it.
6. **How `fw` exposes the management store** to a person (resolved).
   *Resolved:* `fw --control SOCKET` serves the run's management store on
   a Unix-domain socket as a store over a socket, one JSON request and
   one reply per line, and `fw ctl SOCKET read|write` is its client
   (*Through `fw`*). Checkpoints, pages and blobs are kept in a directory
   (`--checkpoints DIR`, `fw restore`, `fw restore --observe`). No `fw
   checkpoint` or `fw inspect` verb was added: each would be one `fw ctl`
   write or read, so the one generic verb covers them. `fw shell` mounts
   the store at `/ctx/manage`; the REPL does not, since that would make
   `structfs-repl` depend on the runtime (a REPL mount of a socket store
   would reach any `fw --control` without it).
7. **Verifying split invariance** (resolved) is the Block's obligation,
   and the runtime's tests checked it only for the fixture.
   *Resolved:* the split check (*Conformance*, *The split check*) runs a
   Block author's own guest under several host quanta and split at
   counts where it does work and near them, in every declared unit,
   through limits and through steps, and compares operations, stamps
   and checkpoints with a reference run, naming the first that differs;
   what it does not cover is listed there. The host conformance kit
   (*The host conformance kit*) is zaqaru's ask 8's other half. Run on
   the reference fixtures it found that they kept a stepped turn's
   `woke` in memory (their `read woke` aid); they now read `woke` only
   in a turn that does not continue the last, and pass through steps
   too. zaqaru's prototype then found that "the same memory" fails on an
   engine's caches, which no JIT-like guest can keep split-invariant; a
   Block declares those pages (*Declared caches*), the check leaves them
   out and nothing else, and a cache that changes behaviour is still
   caught where the change shows.
8. **Resuming an inspected fork** is allowed, and in-place observation
   rolls back, so the fork is still the original's state. *Recommendation:*
   no marker is needed. A fork resumed `running` is a "what if" run by
   construction.
9. **Signals at a checkpoint** are dropped. *Recommendation:* keep it.
   Signals are fire-and-forget, and the original instance still receives
   them.
10. **Restore without matching determinism.** A checkpoint restores only
    under its own mode and seed. *Recommendation:* add an explicit
    `"determinism": "live"` override to the restore write later, for a
    debugger that wants to continue a seeded checkpoint against the real
    world.
11. **Spec 08's layout.** This chapter specifies the reference overlay and
    says that spec 08's `iso/assemblies/<name>/` mounts the same four
    children. *Recommendation:* adopt spec 08's version and history paths
    separately. Nothing here depends on them.
12. **Sinks declared by stores.** The runtime must know a sink is safe,
    and a store's `observation` declaration is trusted. *Recommendation:*
    let a host store declare it only through `with_meta_lens` hosts the
    embedder opts in, as classes are today. Never take it from a guest or
    a peer Block.
13. **`expired` after a seek.** A descriptor known only from a class
    record answers absent when it expires (*A turn never waits on a
    declared wait*), so a store declaring `deadline_exceeded` answers
    differently in a seek's continuation than in a straight run.
    *Recommendation:* add an optional `expired` field to class records in
    a later revision, written only when the descriptor declares
    `deadline_exceeded`. That keeps every existing transcript and fixture
    valid. No consumer in zaqaru's asks needs it yet.
14. **Releasing an `fw --pause`** (resolved). `fw` mounted no management
    store, so nothing in it could write `paused false`: a pausing seek
    there never handed off, since a held instance shut down runs nothing
    (*Holds*). *Resolved:* `--pause` needs `--control SOCKET`, and a
    client releases the pause (`fw ctl SOCKET write
    instances/outstanding/0/paused false`) or steps it, sets breakpoints,
    checkpoints and observes it there (*Through `fw`*). Without
    `--control` it is a usage error, as is `fw restore` of a checkpoint
    that restores a stopped Block: nothing else could release either.
15. **Breakpoints on a guest-defined clock** (resolved). zaqaru's viewer
    seeks by board time as well as by retired instruction
    (`stopAtBoard({time})` in `demo/hubris/replay.mjs`), and a breakpoint
    set by a Request cannot be set while the instance is held, because
    the Request waits in the mailbox. *Resolved:* a Block declares several
    units, each an exported counter (*The manifest*), and is given limits
    in any of them (`turn_limit`); seeks, `until`s and steps take a unit
    (*In any unit*); breakpoints are runtime state at
    `blocks/<b>/breakpoints`, written while held, and the guest finds the
    first of several by its own count (*Breakpoints*); and the runtime's
    `time` unit names instants between turns (*The `time` unit*).
    zaqaru's board time advances only inside turns (at a slice's end, in
    the turn that goes idle, and on a USB write, against recorded clock
    readings), so a declared unit names all of it.
16. **A viewer and `Live` time wakes** (resolved). An observation turn
    breaks an idle Block's wait, which used to restart a `Live` wake
    set's `iso/time/after/{ms}` watch, so a viewer pulling more often than
    every `ms` starved the wake. *Resolved:* a `Live` wake set's
    `time/after` instants are fixed in wall time by the first wait after
    the idle return, as `wake_after` is under the virtual clock, and a
    resumed wait keeps them (*The observation path*). A hold still starts
    the wait afresh at its release.
17. **`iso/server`'s listing** (resolved). Both reference hosts describe
    the observation paths in `iso/meta` and serve them, but `read
    iso/server` listed only `requests` and `responses`, which the browser
    host's parity fixtures pinned. *Resolved:* `read iso/server` names
    every child `iso/meta` describes beneath it, on both hosts:
    `cancelled`, `observe`, `requests` and `responses`, each with a
    description (`requests` parks and consumes, so the listing describes
    its children rather than reading them). The shared parity fixture pins
    the four.
18. **Breakpoints in a replay.** A replaying Block's breakpoints wait for
    its handoff, and those the replay passes are missed (*Breakpoints*,
    *Under replay*), because replayed turns pass no gate and a held
    instance cannot be paused while it replays (*Holds*). A debugger that
    wants to stop a replay mid-way sets the seek's or the `until`'s target
    instead, and gets exactly one stop. *Recommendation:* if debuggers need
    several stops in one replay, let a replayed turn wait at its gate for
    a breakpoint's stop hold, and continue the replay (not hand off) at the
    release; that is a change to *Holds*, not to breakpoints.
19. **Recurring and conditional breakpoints.** A breakpoint is one point,
    gone once hit, since counters never return. *Recommendation:* add
    `{"unit": u, "every": n}` only when a consumer needs it; a debugger
    can set the next breakpoint when it releases the last.
20. **`time` within a turn.** A `time` target or breakpoint that a turn's
    own clock reads pass lands at that turn's end, not at the read
    (*The `time` unit*), and `Live` has no `time` unit. *Recommendation:*
    keep both. A guest whose own time must be stopped on exactly declares
    it as a unit, as zaqaru's board does, and a `Live` clock is not a
    function of the run.

21. **Stepping a unit that follows the runtime's clock** (resolved).
    zaqaru's ported board moves against `iso/time/monotonic`, which stands
    still while the instance is held, so a step of the held, idle board
    (in `board_ps` or in its primary unit) returned `idle` with the board
    unmoved, and *Controlling turns* promised a step of 1.5 simulated
    board seconds that could not happen. *Resolved:* a step of an idle
    Block evaluates its wake set at once, and under `Seeded` moves the
    Block's clock to its earliest time wake first, as its idle wait
    would; a `time` breakpoint before it stops the Block there instead;
    under `Live` and `Simulation` (whose clocks move together, at the
    scheduler's passages) nothing is moved, and a breakpoint in the
    Block's unit with a release stands in (*Stepping an idle Block*).
    `time` stays
    no budget, and one step stays one turn, so the example now says what
    one step does.

Questions 18 to 20 block none of zaqaru's acceptance checks, which use
neither `Simulation` nor `time` nor several stops inside one replay.

## Relation to Other Chapters

- **01, 11**: `turn`, `turn_limit`, `turn_stamp` and the other
  unit counters, `written_pages` and the manifest's `turn` (`unit`, or
  `units` and `primary`) and `replay_key` extend the module surface. Spec 11's rule 3 gains
  the turn exception.
- **04, 07, 09**: `iso/turn/{unit, wake, woke}` and `iso/server/observe`
  join the `/iso` surface. The wake set reuses the watch vocabulary and the
  arm-time refusals. Observation Requests have the Server Protocol's shape.
- **05**: a held Block is `Running`. Restart with state (open question 5
  there) becomes restore from a checkpoint. Preemption (open question 4
  there) becomes holds.
- **08**: `instances`, `checkpoints`, `pages` and `blobs` are the
  management store's children, and there is still no separate management
  API: breakpoints are paths beneath a Block's handle too.
- **12**: turn and turned lines, stamps, stamp progressions on repeat
  lines, the compat record and unit seeks extend transcripts. Simulation
  admits wakes for turn-driven Blocks. The Server Protocol Split is
  answered by a dedicated observation path, enforced by rollback when held.
  Checkpoints are the quiescent-point images spec 12 defines.
- **13**: this chapter is the resumable-execution and inspection interface
  whose absence spec 13 records. Unknown-token responses follow spec 13's
  rule for `server/cancelled`.
- **15**: restore reconciles providers by spec 15's Resume rules.
