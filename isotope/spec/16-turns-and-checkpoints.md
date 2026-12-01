# Turns, Checkpoints and Inspection

**Status: Draft.** Nothing here is implemented yet. The reference runtime
and the browser host behave as specs 11–13 describe until this chapter
is accepted and built; *What Changes From Today* lists the work.

Spec 12 defines a checkpoint as "a memory image plus a transcript cursor,
taken at a quiescent point", and says a time-travel debugger follows from
that. Spec 13 says this release defines no interface for it. This chapter
supplies the interface, in three parts that depend on each other:

1. **Turns.** An optional core-binding export, `turn(budget)`, lets the
   runtime drive a Block in bounded steps. A turn never parks, and the
   boundary between two turns is a quiescent point.
2. **Checkpoints.** At a turn boundary the runtime can capture a Block's
   whole state as a **value** in the management store (spec 08), with its
   memory held in a content-addressed page store. Restoring a checkpoint
   creates a fresh instance.
3. **Inspection.** To look at a Block at an instant, restore a checkpoint
   into a paused fork and read the fork's served tree. The reads are class
   `observation` and are reachable only from the management side. They
   never enter the original instance's transcript.

It also adds two things to transcripts (spec 12): a block-supplied
**stamp** in the Block's own unit, so a seek can target "unit N", and a
declared **replay key**, so a replay with the wrong engine is refused up
front.

Everything below is paths and values. There is no Rust checkpoint API and
no debugger ABI. This follows spec 08: "there is no separate management
API".

## Terminology

- **Turn**: one call of a Block's `turn` export. This is not the
  deterministic scheduler's turn token (spec 12, *A runtime may extend
  seeded determinism with a deterministic scheduler*; the reference
  `turnstile`). Where both appear, this chapter says **scheduler grant**
  for the token. Under simulation, one scheduler grant to a turn-driven
  Block covers exactly one turn (see *Turns Under Determinism*).
- **Turn-driven Block**: a core-wasm Block that exports `turn`. A
  **run-driven Block** exports only `run`.
- **Unit**: the measure a turn-driven Block declares for its budget, such
  as `x86-instructions` or `ticks`. The Block defines and counts it. The
  runtime does not.
- **Boundary**: the instant between two turns of one Block. No guest
  frame is on the stack and no operation is in flight.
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
| `0` | running | The Block spent its budget and has more to do. | Calls `turn` again, subject to scheduling and pause. |
| `1` | idle | The Block has nothing to do until something in its wake set happens. | Arms the wake set and calls `turn` when a wake fires. |
| `2` | finished | The Block's run is over. | Ends the run, exactly as `run` returning would. The exit code is the one written to `iso/shutdown/complete`, or `0`. |
| `3` | stopped | The Block halted before spending its budget, at a point of its own choosing (a breakpoint, or a stop-at it was asked for). | Pauses the Block. It gets no more turns until the management side resumes or steps it (*Controlling turns*). |

Any other result, or a trap, fails the Block as a trap in `run` does.

A module that exports both `run` and `turn` is driven by `turn`, and
`run` is never called. A module that exports only `run` behaves exactly
as spec 11 says, and nothing in this chapter applies to it except the
replay key.

### The manifest

A turn-driven Block declares its unit in its manifest (spec 01):

```json
{
  "serialization": "application/cbor",
  "turn": {"unit": "x86-instructions", "quantum": 20000000},
  "replay_key": "zaqaru/accel-3"
}
```

- `turn.unit` (string, required when `turn` is exported): the name of the
  budget's unit. A module that exports `turn` and declares no `turn.unit`
  is refused at load (`invalid_argument`). A manifest that declares `turn`
  for a module that does not export it is refused the same way.
- `turn.quantum` (positive integer, optional): the budget the Block
  suggests for an ordinary turn. The host chooses each budget (see
  *Budgets are inputs*). Without a quantum and without host
  configuration, the reference runtime uses `1_000_000`.
- `replay_key` (string, optional, any Block): see *The replay key*.

### Declared metering

The budget is in the Block's unit, and the runtime cannot enforce a unit
it does not define. The budget is therefore **declared metering**:

- The Block MUST NOT spend more than `budget` units in one turn. It MAY
  spend fewer only when it returns `1`, `2` or `3`.
- The runtime enforces only what it does define. It keeps its fuel and
  epoch limits (spec 13, *Budgets and observations*) as a **backstop**:
  a turn that exhausts the backstop is a trap (`resource_limit`, "the
  turn exceeded its backstop"). A host should set the backstop well above
  what an honest turn costs.
- The runtime records the Block's own count. When the module exports a
  `turn_stamp` global (below), the runtime reads it after every turn and
  reports it as a driver counter in the declared unit, next to a `turns`
  counter (`iso/execution/budget` `units`; the reference
  `ExecutionMeter`'s `DriverCounter`).

**Split invariance.** For seeks to land exactly, a Block MUST behave as
if turns did not exist. From one boundary state, `turn(a)` followed by
`turn(b)` MUST reach the same state, after the same boundary operations,
as `turn(a + b)`, provided the first turn returns `0`. The runtime
relies on this when it splits a recorded turn (*Seek to a unit*). It
cannot check it in general. The fixture tests below check it for the
reference guest.

### The stamp

A turn-driven Block SHOULD export its running count as a mutable global:

```wat
(global (export "turn_stamp") (mut i64) (i64.const 0))
```

`turn_stamp` is the number of units the Block has executed since its run
began. It MUST NOT decrease. The runtime reads the global and never
writes it, except when it restores a checkpoint (as it restores every
mutable global). Reading a global is not a call into the guest, so the
runtime can stamp every boundary operation without breaking spec 11's
reentrancy rule.

A run-driven Block MAY export `turn_stamp` too. Its entries are stamped,
but it has no turns to seek by.

### A turn never parks

During a turn, no operation waits:

- A read whose path is described `blocking: true` (spec 09, *Blocking
  Paths Are Declared*) is tried once. If it would answer at once, it
  answers. If it would park, it answers as if its wait had timed out
  at once. The default is **absent**. A descriptor MAY say otherwise with
  an `expired` field, whose value is `"absent"` or `"deadline_exceeded"`:

  ```json
  {"readable": true, "blocking": true, "consuming": false,
   "expired": "deadline_exceeded", "template": "jobs/{id}/wait"}
  ```

  The `/iso` surface answers absent everywhere. That covers
  `iso/server/requests` with an empty mailbox (shutdown still answers
  Null), `iso/stdio/stdin` with no line waiting, `iso/time/after/{ms}`
  (which never sleeps in a turn), `iso/console/ready`, and the `proc`
  waits.
- "Tried once" means the runtime polls the store's future once and drops
  it if it is not ready (in Rust, with a no-op waker). A store MUST NOT
  take anything away on a poll that does not complete. A spurious "not
  ready" is allowed, because the wake set retries.
- An operation routed to another Block is a call, not a wait. It
  completes within the turn: the turn is suspended in wall-clock time,
  and under simulation the Block parks as a call, as today. A read of a
  peer path that the peer's descriptor declares `blocking` is not sent.
  It answers the expired answer at once, and the Block waits for it
  through its wake set instead.
- Writes do not park in any `/iso` path today. A granted store's write
  that would park (a full `DuplexStream` writer) is tried once in the same
  way. If it cannot complete, it answers `overloaded`.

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
  *Watches*): a path in the Block's own namespace and a tag. The same
  descriptor rules apply: the path must be `blocking` and not
  `consuming`, described by its store's `meta`, and its template must be
  pinnable. They are checked at the write, with spec 09's arm-time
  refusals in spec 09's order: `forbidden`, `invalid_argument`,
  `resource_limit`. A refused wake set is the write's answer and leaves
  the previous wake set in place. At most 64 watches; more is
  `invalid_argument`.
- `deadline.monotonic_ns` is an instant on the Block's own
  `iso/time/monotonic` scale (the virtual clock under determinism). A
  deadline at or before now fires at once.
- The wake set **persists** until it is rewritten. An idle loop that
  waits on the same things need not write it again before each idle
  return. `write iso/turn/wake null` clears it.
- Two wakes are always implicit and cannot be cleared: **a mailbox event**
  (any event on `iso/server/requests`: a Request, a signal, a timer, a
  watch's `ready`) and **shutdown** being requested.
- `read iso/turn/wake` answers the current wake set, or absent when there
  is none.

When a turn returns `1`, the runtime arms the wake set. When any wake
fires, it disarms the rest and calls `turn`. A wake set costs no mailbox
event reservations: its wakes are not events, and nothing is delivered.

At the start of each turn, `read iso/turn/woke` answers why the turn
began:

```
read iso/turn/woke
→ {"reason": "wake", "mailbox": false, "shutdown": false,
   "deadline": false, "watches": ["net"]}
```

`reason` is `"wake"` after an idle return. It is `"budget"` after a
running return, `"step"` for a step the management side asked for,
`"start"` for the first turn, and `"restore"` for the first turn of a
Block restored `running` (*Restoring*; one restored `idle` wakes with
`"wake"`). Under replay, the recorded answer is served, as for any
input. `watches` lists the tags whose targets were
ready when the runtime checked, in wake-set order. More than one may be
listed. The read is an input and is recorded. It is a convenience: a
Block may ignore it and probe everything itself with non-parking reads.

`iso/turn` reads as `{unit, wake?}` (spec 04's rule that every section
reads as a map). The surface's `meta` describes `turn/wake`
(`readable, writable`) and `turn/woke` (`readable`). Neither is
`blocking`. Both are class `input` for reads, and `turn/wake` writes are
recorded as acknowledgement plus digest, like `iso/watches` arms. A
run-driven Block that reads or writes `iso/turn/*` is refused
`not_found`, as for any path the surface does not serve.

### Driving

The runtime drives a turn-driven Block as follows:

```
stamp ← 0; reason ← "start"
loop:
    if paused: wait for resume or step
    budget ← host's choice (quantum, step, or a split seek)
    result ← turn(budget)
    record the turn line (Transcripts, below)
    match result:
        0 running  → reason ← "budget"
        1 idle     → arm wake set; wait for a wake, or shutdown; reason ← "wake"
        2 finished → end the run
        3 stopped  → pause
```

- **Shutdown.** Graceful shutdown (spec 05) sets
  `iso/shutdown/requested` and wakes an idle Block. The runtime keeps
  calling `turn` until it returns `2` or the shutdown escalates.
  Immediate shutdown at a boundary drops the instance without calling
  into the guest. A turn in progress is interrupted as a run is today,
  by epoch.
- **Zero-budget turns.** `turn(0)` executes no units of the Block's own
  computation. The Block SHOULD use it to serve its pending Requests, and
  the runtime uses it to serve inspection reads on a fork (*Inspection*).
  A `turn(0)` that serves nothing returns `0` or `1`. A Block that does
  not serve Requests in `turn(0)` makes its forks uninspectable: their
  served reads fail at their deadline.
- **Lifecycle.** The Block is `Running` from its first turn (spec 05). A
  paused Block stays `Running`. Pausing is the management side's view,
  not a lifecycle state.

### Budgets are inputs

The budget is an argument to the guest. It is chosen by the host, not by
any store, and the Block's computation depends on it. Under spec 12's
thesis it is therefore an input like a read's answer, and a recording
keeps it (spec 12, *Runtime Obligations*, 5: metering the Block can
observe is an input). A replay calls each turn with its recorded budget.

### Quiescence

A boundary is a quiescent point in spec 12's sense. The Block's entire
state is its linear memory, its mutable globals, and the runtime-side
state this chapter lists under *What a checkpoint holds*. The runtime may
checkpoint, pause, step, inspect or shut down a Block at any boundary
without the Block being able to tell.

## Turns Under Determinism

Under `Determinism::Simulation` (spec 12; the reference `turnstile`),
the runtime owns every wake of a turn-driven Block. No background task
delivers anything. So simulation **admits** what it refuses today, for
turn-driven Blocks only:

- the wake set, deadlines included;
- `iso/watches` and `iso/timers`, whose events the runtime delivers at
  scheduling points (below) rather than from background tasks.

A run-driven Block under simulation is still refused timers and watches
(`conflict`), as spec 09 says.

The scheduler decides as follows. All of it is a function of the seed
and the run so far.

1. **One grant, one turn.** A scheduler grant to a turn-driven Block
   covers exactly one turn. Operations inside a turn do not yield the
   grant. A call to a peer parks the grant as a call, as today. The turn
   is the Block's declared unit of atomic progress.
2. **Wakes are evaluated at scheduling points.** When a grant ends (a
   turn returns, a call parks, a Block exits) and before the next draw,
   the runtime visits every idle turn-driven Block in ascending
   transcript-key order. For each one it checks, in order: its mailbox
   (non-empty), shutdown requested, then each wake-set watch and each
   armed `iso/watches` watch in arming order. A watch is checked by
   reading its target through the Block's namespace, tried once as in *A
   turn never parks*. A Block with any satisfied wake becomes runnable,
   and its `iso/turn/woke` is fixed then. An `iso/watches` watch found
   ready delivers its `ready` event to the mailbox at that point, which
   also makes the Block runnable. These checks are the runtime's own
   reads. They are not recorded and not witnessed, as a watch's
   background read is not today (spec 12, *Class Defaults*, †).
3. **The seeded draw** picks among the runnable Blocks, as today.
4. **Virtual time advances only when nothing else can happen.** When
   no Block is runnable, none holds the grant, and some idle Block has a
   deadline or an armed `iso/timers` timer (or an `iso/time/after/{ms}`
   watch), the scheduler computes, for each such Block, the span between
   its virtual now and its earliest deadline. It takes the smallest span
   `d`, advances **every idle Block's** virtual clock by `d` so that
   relative deadlines keep their order across Blocks, fires everything
   whose span is now zero (timers deliver their events), and returns to
   step 2. A timer and a watch on `iso/time/after/{ms}` therefore wait
   in virtual time under simulation, as `time/after` already does.
5. **Deadlock** is as today: no Block runnable, no grant held, no
   deadline pending, and some Block parked on a call. An idle Block with
   only watches that no turn can satisfy is quiet, not deadlocked.

Wakes from live inputs (a host edge's sockets, host stdio) remain
outside the claim, as host-driven traffic is today.

Under `Live` and `Seeded`, wake-set watches are armed as background
waits (the reference reuses the watch machinery without the mailbox
event). The first to complete, or the deadline, or a mailbox event, wakes
the Block. The rest are cancelled. Under `Seeded`, a deadline waits on
the virtual clock by advancing it, as `time/after` does.

## Transcript Additions

### Turn lines

A transcribed turn-driven Block's transcript gains one line per turn,
written when the turn returns:

```
{"op": "turn", "budget": 20000000, "result": 0, "stamp": 1840000000}
```

- `budget` is the argument. `result` is the return value. `stamp` is
  `turn_stamp` after the turn, when the module exports it.
- A turn line is an **operation**. It counts in seek horizons and replay
  counts, it has a session-log witness (`"op": "turn"`, `outcome`
  `"turn:<result>"`), and it takes part in repeat lines. For repeat
  purposes, two turn lines are identical when `budget` and `result` are
  equal. 300,000 identical idle turns are one repeat line.
- A turn line comes after the turn's operations. A replaying runtime
  finds a turn's budget by looking ahead to the next turn line at or past
  its cursor (inside a repeat line, the cycle holds it). It calls `turn`
  with that budget, and the Block's operations are answered from the
  entries before the turn line. A result that differs from the recorded
  one is a divergence at the turn line.
- A recording cut short in the middle of a turn has that turn's
  operations and no turn line. Its replay runs out at the cut (spec 12,
  *Replay*).

The interop format (spec 12, *The Interop Format*) gains `op: "turn"`. A
reader that predates it refuses the transcript or diverges at the line,
as for repeat lines.

### Stamps on entries

When the module exports `turn_stamp`, every operation entry carries the
global's value at the moment the import was called:

```
{"op": "read", "path": "iso/random/int", "answer": {...}, "stamp": 1839999120}
```

- `stamp` is optional per entry. A replay compares it when both sides
  have one, and a mismatch is a divergence, caught at the operation.
  This answers spec 12's open question 4 (progress markers to bisect
  against) for Blocks that export a stamp.
- `stamp` is **not** part of entry identity for repeat lines, since an
  idle cycle's stamps differ by construction. A repeat line whose
  operations carry stamps holds their range instead:
  `{"op": "repeat", "period": 3, "count": 900, "stamp": [1839000000, 1839999000]}`
  (first and last). Expanded, its operations carry no stamp. Replay
  checks a repeat line's stamps at its first and last operation only.
- Turn lines carry the stamp after the turn. Operation entries carry the
  stamp at the import.

### Seek to a unit

A seek's horizon (spec 12, *Seek*) may be given in the Block's unit:
"the state at stamp N". The runtime resolves it as follows:

1. Find the last turn line whose `stamp` is at most `N`. That line's
   boundary is `B`, with stamp `s_B`. When the seek starts from a
   checkpoint, only turn lines past the checkpoint's cursor are
   candidates, and the checkpoint itself is `B` when no later turn line
   qualifies.
2. Replay to `B`, or restore the checkpoint.
3. If `s_B < N`, run one turn of budget `N − s_B`. Under replay, this
   **splits** the next recorded turn: the runtime calls
   `turn(N − s_B)`, answers its operations from the transcript, and holds
   the remainder `budget − (N − s_B)` as the next turn's budget, checking
   only the final result. Split invariance makes the operations of the
   short turn a prefix of the recorded turn's.
4. The Block is now at stamp `N` exactly. Hand off live, or pause there
   for inspection.

A seek by unit is refused (`conflict`) when the Block exports no
`turn_stamp`, when a turn line's stamp decreases, or when `N` lies past
the last recorded stamp.

`fw --seek DIR --at SEQ` keeps its meaning. A new spelling selects a unit
horizon for one Block: `--at BLOCK@N`, where `N` is a stamp.

### The replay key

A manifest MAY declare `replay_key`, a string of at most 256 bytes that
names everything outside the transcript that a faithful replay depends
on, such as an engine or an accelerator mode. Two artifacts with the same
key claim to replay each other's transcripts.

- A recording writes a **compat record** as the transcript's first line,
  when the manifest declares a key: `{"op": "compat", "replay_key":
  "zaqaru/accel-3"}`. It is not an operation. Like a class record it has
  a line index and is skipped by operation counts.
- Replay, seek and restore compare the transcript's key (or the
  checkpoint's) with the artifact's manifest **before the Block starts**.
  A mismatch, including a key on one side only, is refused with a typed
  error: `conflict`, "replay key mismatch: recorded `<a>`, artifact
  declares `<b>`". In the reference runtime this is a `RuntimeError`
  variant that names both keys, raised by instantiation, so no operation
  is answered and nothing diverges later.
- The key does not replace the artifact hash. A checkpoint also names its
  artifact (below), and memory images never cross artifacts.

## Checkpoints

### Where they live

Checkpoints are values in the management store (spec 08). Spec 08's
`iso/assemblies/<name>/` gains three children:

```
/iso/assemblies/<name>/
├── versions/ … active  history         # spec 08
├── instances/                          # running instances of this assembly
│   └── <i>/
│       ├── state                       # {version, status, paused, fork_of?, blocks: {...}}
│       ├── paused                      # bool; write true/false
│       ├── store/…                     # the public Block's store (working traffic)
│       ├── served/…                    # paused forks only: observation reads
│       ├── checkpoints                 # write {} → take; read: id → Reference
│       └── blocks/<b>/
│           ├── turn                    # {status, unit, stamp?, turns, wake?}
│           ├── step                    # write {"budget": n}: one turn, paused only
│           └── served/…                # paused forks only, any Block
├── checkpoints/
│   └── <c>                             # the checkpoint value
└── pages/
    └── sha256_<hex>                    # one memory page, Bytes, written once
```

- Ids `<i>` and `<c>` are canonical decimals, minted in order and never
  reused within the store's lifetime. Page names are `sha256_` followed
  by 64 lowercase hex digits (a UAX#31 identifier, so no namecode is
  needed).
- `instances` listings are maps of id to `Reference`, by the store
  conventions. `instances/<i>/checkpoints` reads as a map from checkpoint
  id to a `Reference` to `<name>/checkpoints/<c>`, listing the
  checkpoints taken from that instance.
- References are relative to the management store's root, so they stay
  valid wherever it is mounted.
- In the reference runtime the management surface is
  `Runtime::management_store` (a `HandleStore` whose `outstanding/{id}`
  handles are spawned assemblies; spec 09, *Process control*). Until spec
  08's `iso/assemblies/<name>` layout is served, `outstanding/{id}` is
  the instance: its `checkpoints`, `paused`, `served`, `blocks/<b>/…`
  live beneath it, and `checkpoints/<c>` and `pages/…` live at the
  store's root. The value shapes below are the same in both layouts.

`iso/proc` handles (spec 09) do **not** gain these paths. A Block that
spawns children holds working channels to them, not their memory. A
Block that should manage checkpoints is wired the management store, as
spec 08 already allows ("if you can write to `/iso/assemblies/`, you can
deploy").

### Taking a checkpoint

```
write iso/assemblies/zaqaru/instances/0/checkpoints {"label": "booted"}
→ zaqaru/checkpoints/3
```

- The payload is a map. Its optional `label` (a string of at most 256
  bytes) is kept in the checkpoint. Other keys are `invalid_argument`.
  This is the handle-minting shape of `iso/watches` and `tcp/connect`.
  Writing Null to the collection is `invalid_argument`, because a
  checkpoint is released one at a time (below).
- The runtime pauses every started Block of the instance at its **next
  boundary**. An idle Block is at a boundary already. It then captures
  the checkpoint, writes any new pages, mints `<c>`, and resumes the
  Blocks that were not paused before. The write answers only once the
  checkpoint is complete, so a returned path always names a whole
  checkpoint. If the caller's deadline passes first, nothing is minted,
  pages written so far are unreferenced, and the write fails
  `deadline_exceeded`.
- A checkpoint captures the **instance**: every Block of it, at one
  common boundary. Because a turn completes its calls inside itself, no
  call between two Blocks of the instance is in flight when all of them
  are at a boundary. Peers' state is therefore consistent, and a restore
  re-creates all of them together. This is the in-Assembly half of spec
  12's coordinated restore.
- Refusals, all `conflict` (the request is well formed, but the instance
  does not fit it), each naming the Block:
  - a started run-driven Block (its memory has no quiescent point);
  - a Block whose module is not checkpointable (*Checkpointable
    modules*);
  - a Block that wrote through a non-resumable host mount outside `/iso`
    since its run began (the runtime keeps one written flag per mount).
    Restoring it would wake a Block that believes in effects the live
    world does not hold, which is the same reason spec 12 refuses a seek.
    Writes into peer Blocks of the same instance are fine, because the
    peers are captured too.
  - Blocks not yet started (`Created`, spec 05) have no state. They are
    recorded as `created` and start fresh in a restore.
- A transcribed instance stays transcribed. Taking a checkpoint adds no
  transcript line, and the Block cannot tell (spec 12, *Runtime
  Obligations*, 4).

### What a checkpoint holds

```
read iso/assemblies/zaqaru/checkpoints/3
→ {
    "assembly": "zaqaru",
    "version": "2026.11.30",
    "instance": 0,
    "label": "booted",
    "parent": {"path": "zaqaru/checkpoints/2"},
    "blocks": {
      "container": {
        "status": "idle",
        "artifact": "sha256_9f2c…",
        "replay_key": "zaqaru/accel-3",
        "unit": "x86-instructions",
        "stamp": 16000000000,
        "turns": 801,
        "wake": {"watches": [{"path": "services/network/tcp/ready/wait", "tag": "net"}]},
        "globals": {"__stack_pointer": {"i32": 1047552}, "turn_stamp": {"i64": 16000000000}},
        "memory": {
          "page_size": 65536,
          "size": 2048,
          "pages": {"0": {"path": "zaqaru/pages/sha256_04ab…"},
                    "17": {"path": "zaqaru/pages/sha256_c3d0…"}}
        },
        "iso": {"timers": {}, "watches": {}, "next_timer": 0, "next_watch": 0,
                "tty_mode": "cooked", "interface": null},
        "cursor": {"line": 812, "operations": 90311},
        "providers": {"services/network": {"profile": "structfs.network", "state": {…}}}
      },
      "board-ui": {"status": "created"}
    }
  }
```

Per Block:

- **`status`**: `running` (its last turn returned `0`), `idle`
  (returned `1`), `stopped` (returned `3`) or `created`.
- **`artifact`**: the SHA-256 of the module bytes, in the page-name
  spelling. A restore refuses a different artifact (`conflict`).
- **`replay_key`**, **`unit`**, **`stamp`**, **`turns`**: from the
  manifest and the counters.
- **`wake`**: the wake set in force, when there is one.
- **`globals`**: every mutable global, by export name, type-tagged so
  that values are exact: `{"i32": n}`, `{"i64": n}`, `{"f32": bits}`,
  `{"f64": bits}` (the IEEE bits as an unsigned integer, so NaN payloads
  survive), `{"v128": Bytes}`. Immutable globals are fixed by the
  artifact and are not captured.
- **`memory`**: `page_size` is always 65536 (the wasm page), and `size`
  is the memory's size in pages. `pages` maps a page index (canonical
  decimal) to a `Reference` to its content in `pages`. **A page absent
  from the map is all zeros.** All-zero pages are never stored. Each
  checkpoint's map is complete, not a delta. `parent` is lineage only,
  and releasing a parent never breaks a child.
- **`iso`**: the `/iso` state a Block holds outside its memory. Armed
  timers (id → `{ms, tag}`) and watches (id → `{path, tag}`), the next
  ids, the terminal mode, and the declared interface payload. These are
  the things spec 12's seek must reconstruct, and a checkpoint can carry
  them directly.
- **`cursor`**: when the instance is transcribed, the Block's position
  in its transcript. `line` is the physical line index after the
  boundary's turn line, and `operations` is the operation count. When it
  is not transcribed, the field is absent.
- **`providers`**: for each **resumable** mount in the Block's namespace
  (spec 12, *Seek*), the provider's own state, as a Value the provider
  defines. For the network profile (spec 15) this is the handles the
  Block holds: listeners with their original requests and the ports the
  Block saw, connections and sockets by id, and the next id. A
  resumable provider MUST be able to export this state at a boundary and
  reconcile from it at a restore. The reference `Resume` gains an export
  beside its seek feed.

What a checkpoint does **not** hold:

- **Mailbox contents.** At a common boundary, no in-instance call is in
  flight, so every pending Request came from outside the instance. Its
  caller belongs to the original instance, and a fork has no one to
  answer. Pending events from the Block's own timers and watches are
  covered by `iso` (an event delivered but not read is re-armed, as in
  spec 12's seek). Signals not yet read are dropped. They are
  fire-and-forget (spec 09).
- **Live provider objects**: sockets, open files, host handles. Spec
  15's rule applies: connections reset, and listeners re-bind or are
  `lost`.
- **The transcript itself.** The cursor says where to continue. The
  restoring host chooses which transcript continues it.

A checkpoint never carries a memory image inline. Memory is only ever
reached through page References.

### The page store

`pages` is content-addressed and write-once:

```
write iso/assemblies/zaqaru/pages <65536 Bytes>        → zaqaru/pages/sha256_04ab…
write iso/assemblies/zaqaru/pages/sha256_04ab… <Bytes>  → zaqaru/pages/sha256_04ab…
read  iso/assemblies/zaqaru/pages/sha256_04ab…          → <65536 Bytes>
```

- A page is exactly 65536 bytes, and its name is the SHA-256 of those
  bytes. Writing other lengths is `invalid_argument`. Writing to a name
  whose hash does not match the bytes is `invalid_argument`. Writing a
  page that is already present succeeds and changes nothing.
- An all-zero page is refused (`invalid_argument`), because absence
  means zero.
- **Reference counting.** A page's count is the number of checkpoints
  whose `memory.pages` names it. A page with count zero is
  **unreferenced**. `write pages/<h> null` deletes an unreferenced page
  and is `conflict` on a referenced one. Unreferenced pages (uploads
  ahead of an import, or what a failed capture left) are kept until
  deleted or until the management store ends. A runtime MAY collect
  unreferenced pages older than a host-set period.
- A runtime MAY share page storage across assemblies (spec 08,
  *Structural Sharing*). The names stay per assembly.
- A host bounds the page store. Writing past its quota is
  `resource_limit`, and so is a capture that would exceed it.

### Incremental capture

A capture writes only pages that are not already in the store. To know
which pages may have changed without hashing them all, the runtime asks
the Block, when the module exports:

```wat
(func (export "written_pages") (result i32))   ;; -> ptr to the bitmap
```

- The result points to a bitmap of `ceil(size / 8)` bytes in guest
  memory. Bit `i` (byte `i / 8`, bit `i % 8`, least significant first) is
  set when page `i` may have been written since the previous call. The
  call resets the Block's tracking. The pointer is valid until the next
  call into the guest.
- The hint may over-report but MUST NOT under-report. `written_pages`
  MUST NOT allocate or change anything except the Block's own tracking.
  The Block's computation MUST NOT read its tracking. These rules keep the
  call invisible to the Block, as spec 12's observation obligation
  requires of anything done at a boundary.
- The runtime adds pages it knows changed and the guest could not have
  tracked: every page its imports wrote into (`block_alloc` deliveries
  and ret records), and every page past the size at the previous
  capture.
- Without the export, or on the instance's first capture, the runtime
  hashes every page. A runtime MAY use its own dirty tracking (memory
  protection, say) instead. A host MAY set a verify mode that hashes every
  page and fails the capture if the hint under-reported. The reference
  tests run with it on.

Inspecting "now" is checkpointing now, and with the hint that costs the
pages written since the last checkpoint.

### Restoring

```
write iso/assemblies/zaqaru/instances {"from": {"path": "zaqaru/checkpoints/3"}, "start": "paused"}
→ zaqaru/instances/1
```

- `from` is a `Reference` to a checkpoint in this store. Other shapes are
  `invalid_argument`, and a missing checkpoint is `not_found`.
- `start` is `"running"` (the default) or `"paused"`.
- `replay` (optional) maps Block names to transcript paths the
  management store can read. A Block named there continues **in replay**
  from its checkpoint's cursor. With `until` (an operation horizon or a
  stamp, per Block) it hands off live there, as a seek does. Without
  `until`, it replays to the transcript's end. Blocks not named run live.
- Restore always creates a **fresh** instance: new instantiation, new
  `/iso` surface, new namespace from the same version's definition and
  wiring. It must be fresh because memory only grows. Restoring an older,
  smaller image into a grown memory would show the guest a limit it never
  had at that instant. The original instance, when it still runs, is
  untouched.
- For each Block that has state, the runtime:
  1. checks the artifact hash and the replay key (`conflict` on either
     mismatch, before anything runs);
  2. instantiates the module, grows memory 0 to `size` pages
     (`resource_limit` past the memory limit), zeros every page not in
     `pages` (data segments included), copies each page in, and sets
     every mutable global;
  3. builds the `/iso` surface with the captured `iso` state and arms
     timers and watches as spec 12's seek re-arms them (late, never
     early);
  4. gives each resumable provider its `providers` state to reconcile
     (spec 15: connections `reset`, listeners re-bound at the ports the
     Block saw where policy allows, otherwise `lost`, and new ids past
     the held ones);
  5. arms the captured wake set when `status` is `idle`, or calls `turn`
     next when it is `running`, or pauses when it is `stopped`.
- Blocks captured as `created` start as they would in a new instance.
- A restore's provider reconciliation happens before the Block's first
  operation, as at a seek's handoff.

### Checkpoints are values

A checkpoint round-trips. Read it and its pages from one store, write
them to another, and restore there:

```
read  A:/iso/assemblies/zaqaru/checkpoints/3                  → c
read  A:/iso/assemblies/zaqaru/pages/sha256_…  (each page c names)
write B:/iso/assemblies/zaqaru/pages <bytes>                  (each page)
write B:/iso/assemblies/zaqaru/checkpoints c                  → zaqaru/checkpoints/0
write B:/iso/assemblies/zaqaru/instances {"from": {"path": "zaqaru/checkpoints/0"}}
```

- Writing a checkpoint value to `checkpoints` **imports** it and mints a
  new id. Every page it names must be present (`not_found`, naming the
  first missing page). Its References are rebased onto this store: a
  Reference names the page by hash, and the hash is what counts.
  `instance` and `parent` are kept as given, as lineage.
- A checkpoint is valid in any store whose assembly has the same version
  definition and artifact. A restore checks the artifact and replay key.
  It does not check the version name, because definitions are values
  (spec 08) and a copied definition is the same assembly.
- The value is plain StructFS data. It can be stored in a file, a
  registry or a `LogStore`. This is how zaqaru's `web/preboot.mjs`
  snapshot persists between processes.

### Retention

- `write …/checkpoints/<c> null` releases a checkpoint and decrements
  every page it names. Releasing a checkpoint that a running restore is
  still copying from is safe, because the restore holds its own
  references until it finishes.
- Checkpoints outlive the instance they were taken from, since they live
  under the assembly and not under the instance. Releasing an instance
  (spec 09's Null write) releases none of its checkpoints.
  `instances/<i>/checkpoints` then lists nothing, and `checkpoints/<c>`
  still reads.
- A host bounds the number of checkpoints per assembly (the reference
  runtime: 1024). Taking one past the bound is `resource_limit`. Nothing
  is released automatically.

### Checkpointable modules

At load, the runtime decides whether a turn-driven module is
checkpointable and reports it at `instances/<i>/blocks/<b>/turn`
(`checkpointable: true`, or `false` with a `reason`). In this version a
module is checkpointable when:

- it has one memory, exported as `memory` (spec 11);
- **every mutable global is exported**, because a host can read only
  exported globals (a Rust guest adds `-C link-arg=--export=__stack_pointer`);
- it has no instruction that changes a table (`table.set`, `table.grow`,
  `table.fill`, `table.copy`, `table.init`, `elem.drop`) and does not
  export or import a table, since table contents are not captured;
- it has no `data.drop`, since dropped-segment state cannot be read;
- its start function, if any, calls no import. A restore instantiates
  the module, and a start function's effects would happen twice.

A module that fails any of these still runs. Only checkpoints of it are
refused.

### Controlling turns

The management side drives a paused instance through paths:

```
write iso/assemblies/zaqaru/instances/1/paused true      # pause at the next boundary
read  iso/assemblies/zaqaru/instances/1/blocks/container/turn
→ {"status": "paused", "unit": "x86-instructions", "stamp": 16000000000,
   "turns": 801, "checkpointable": true}
write iso/assemblies/zaqaru/instances/1/blocks/container/step {"budget": 12000}
→ zaqaru/instances/1/blocks/container/turn               # after one turn of 12000
write iso/assemblies/zaqaru/instances/1/paused false     # resume
```

- `turn.status` is `running`, `idle`, `paused`, `stopped`, `finished` or
  `created`. `checkpointable` and its `reason` are described under
  *Checkpointable modules*.
- `paused` takes effect at each Block's next boundary. A write of `true`
  answers once every started Block is paused.
- `step` runs exactly one turn with the given budget on a paused Block,
  and answers when that turn returns. Its `woke.reason` is `"step"`.
  Stepping a Block that is not paused is `conflict`, and a negative
  budget is `invalid_argument`.
- A Block that returns `3` pauses itself, and its `turn.status` reads
  `stopped` until resumed or stepped.
- `turn`, `state` and `paused` reads are class `observation`.

## Inspection

### Point-in-time inspection reads a fork

To see a Block at an instant, take or pick a checkpoint at that instant,
restore it paused, and read the fork:

```
write iso/assemblies/zaqaru/instances {"from": {"path": "zaqaru/checkpoints/3"}, "start": "paused"}
→ zaqaru/instances/1
read  iso/assemblies/zaqaru/instances/1/served/processes/1/regs
→ {"rip": 4198400, …}
read  iso/assemblies/zaqaru/instances/1/blocks/board-ui/served/display
→ …
write iso/assemblies/zaqaru/instances/1 null                 # discard the fork
```

- `served/<path>` delivers a Request for `<path>` to the fork's public
  Block, and `blocks/<b>/served/<path>` to any Block of the fork. The
  runtime then runs zero-budget turns until the Request is answered or
  its deadline passes. `served` reads and writes are class
  `observation`, and their descriptors say so.
- `served` exists only on a **paused fork**. On any other instance it is
  `conflict` ("checkpoint and restore paused to inspect"). The working
  channel to a running instance is `store/…`, and a Request through it is
  an ordinary input on that instance's transcript, as today.
- The reads are reachable **only from the management side**. They are
  never mounted in a guest namespace. The precedent is the network
  `Observer` (spec 15, *Observation*).
- They never enter the original instance's transcript, because they are
  not made on the original. A fork is not transcribed unless its restore
  asked for `replay`. Even then, observation operations stay off its
  transcript (spec 12, *Classes Declared by Stores*).
- Serving a Request changes the fork's memory (an allocation, a cache).
  That is harmless, because the fork is disposable. A fork that has
  served an inspection read reads `"inspected": true` in its `state`.
  Resuming it is allowed, but its run is no longer claimed to be the
  original's.
- Inspecting "now" means checkpointing now, then restoring. The
  original's only cost is the capture.

This is how this chapter answers spec 12's *Server Protocol Split*.
Debugger Requests go to a fork, where they are ordinary Requests to a
disposable instance. No Request on a working instance is ever marked
observational, and no mailbox carries two kinds of traffic.

### Live views are not inspection

A framebuffer or a board display that a person watches while the Block
runs is not inspection. It is ordinary output: the Block writes it to a
path in its namespace, granted by its Assembly, and a host reads the
granted store from the host side. The grant's descriptors declare the
Block's writes class `observation`. That is a proof obligation (spec 12),
met when the write's acknowledgement is constant (always the same result
path, never refused) and nothing the Block can read depends on what it
wrote. Because observations are served live even under replay, a
replayed or sought run shows its picture too. The viewer's reads of the
granted store are the host's alone, as the network `Observer`'s are.

### Nothing is replay-exempt

The runtime never marks an application read replay-exempt (spec 13,
*Resumable execution and inspection*). The only operations off a
transcript are those whose store declares them `observation` and meets
that class's obligation. Inspection gets its freedom from forking, not
from exemptions.

## What Changes From Today

Concretely, against the reference runtime (`featherweight/runtime`) and
the browser host (`featherweight/host/browser`):

- **Core binding** (`core_wasm.rs`). `prepare` accepts a module with
  `turn` instead of, or beside, `run`, and checks the manifest's
  `turn.unit`. Its checkpointability is decided at load. The driver
  calls `turn` in the loop of *Driving*, reads `turn_stamp` at each
  import (`core_wasm/imports.rs`) and after each turn, and keeps
  fuel/epoch as the backstop (today they bound the whole `run`). Spec
  11's rule 3, "Blocking is real", gains an exception for turns.
- **Non-parking reads** (`iso.rs`, `namespace.rs`). Inside a turn, every
  `blocking` read is polled once. `iso.rs`'s `time/after`, mailbox,
  stdin, console and proc waits answer absent. The meta lens learns the
  `expired` field (`meta.rs`).
- **`iso/turn`** (`iso.rs`). New paths `turn/wake` and `turn/woke`, in
  `/iso/meta`, with spec 12's class table extended: `turn/wake` reads and
  `turn/woke` are `input`, `turn/wake` writes are acknowledgement plus
  digest.
- **Scheduler** (`turnstile.rs`). A new park kind for an idle
  turn-driven Block with a wake set. Wake evaluation at scheduling
  points, in the order of *Turns Under Determinism*. Virtual-time
  advance across idle Blocks (`determinism.rs`'s `VirtualClock` gains an
  advance the scheduler calls). `iso.rs`'s simulation refusals of
  `iso/timers` and `iso/watches` (`arm_watch`, the `timers` write, and
  the seek re-arm) apply only to run-driven Blocks.
- **Transcripts** (`transcript.rs`). `TranscriptEntry` gains `stamp`.
  New line kinds `turn` (an operation) and `compat` (not one).
  `RunEncoder` leaves `stamp` out of identity and keeps the stamp range
  on repeat lines. Replay looks ahead for turn budgets and splits turns
  for unit seeks. `SeekPoint` gains a unit horizon, and `fw --at` gains
  `BLOCK@N`. The browser host's `transcript.ts` changes in step, held by
  a new cross-host fixture.
- **Management store** (`spawn.rs`, `runtime.rs`). `management_store`'s
  handles gain `checkpoints`, `paused`, `served`, `blocks/<b>/{turn,
  step, served}`. The store root gains `checkpoints` and `pages`, with
  restore through the same collection that spawns (`{"from": …}`). This
  is the first piece of spec 08's layout the reference runtime serves.
- **Providers** (`structfs-net` `Resume`, `namespace.rs`'s
  `SeekResume`). A resumable mount exports its state at a boundary and
  reconciles from it at a restore, in addition to the seek feed.
- **Meter** (`driver.rs`). The unit counter and `turns` are reported per
  turn.

Nothing changes for run-driven Blocks, except that a replay key, when
declared, is checked.

## What This Replaces

zaqaru's private exports and host features map onto this chapter as
follows. Once both reference hosts implement it, zaqaru can delete
`crates/host` and its tape and run as an ordinary Block.

| zaqaru | This chapter |
|---|---|
| `zaqaru_run(until) -> i32` (`crates/guest/src/boot.rs:72`), the host's `Turn` (`crates/host/src/lib.rs:49`) | The `turn(budget) -> i32` export, with `turn.unit` in the manifest; the runtime's driving loop |
| The stop-at variants (`boot.rs:158`, `boot.rs:234`) | Result `3` (stopped), plus `paused` and `step {"budget"}` on the management side; a seek to unit N is `turn(N − now)` |
| The host's idle sleep (`iso/time/after/{min(ms, 20)}` then a lens read) | `iso/turn/wake` with watches and a `deadline`; no polling, no 20 ms latency |
| `Snapshot`, `Container::restore` (`crates/host/src/lib.rs:90`, `:147`, `:167`) | `write instances/<i>/checkpoints {}`; the checkpoint value; `write instances {"from": …}`, always a fresh instance |
| `zaqaru_written` (`boot.rs:399`) | The optional `written_pages` export |
| `Container::ask`, the `Server` mount (`crates/host/src/store.rs:341`), the kernel's `serve` (`crates/kernel/src/server.rs:72`) | Restore a paused fork; read `instances/<j>/served/…` (class `observation`), served in zero-budget turns |
| The tape (`crates/host/src/store.rs:468`) | The Block's transcript (spec 12), with `turn` lines and `stamp`s |
| The tape's engine tag (`store.rs:216`) | `replay_key` in the manifest; the `compat` record; the refusal before start |
| Seek by retired instruction | Seek by unit: `--at BLOCK@N`, landing exactly by split turns |
| `container.value("board")` for the Doom panel | A live view: a granted display store the Block writes, declared `observation` |
| The driver counters `retired`, `turns` (`zaqaru-featherweight`) | `turn_stamp`, reported as a driver counter in the declared unit, and `turns` |

## Acceptance Criteria

### zaqaru's own checks

This chapter is done when zaqaru's checks pass on a host built on
featherweight, with zaqaru's tape and `crates/host` deleted:

1. `demo/hubris/replay.mjs`: from each checkpoint, the board reads match
   the live run, and **every seek lands exactly** on the instant asked
   for (12 of 12 today).
2. The Jupyter restore-from-snapshot check: `web/preboot.mjs` boots to
   listening and takes a checkpoint, persisting it and its pages as
   values. Then `web/check-jupyter.mjs` restores it in a new process and
   runs `kernel_info`, `1 + 1` = 2, a file save and read, and a session
   shutdown.

Both are Node scripts, so they run on `featherweight/host/browser`. The
browser host implements this chapter as the reference runtime does
(spec 11's host-neutrality claim), and `fw` passes the Rust-side
equivalents below.

### The fixture guest

Inside this workspace, define `turn-counter`: a hand-written core-wasm
module (`featherweight/runtime/tests/fixtures/turn-counter.wat`, mirrored
into `featherweight/host/browser/test/fixtures/`) with:

- manifest `{"serialization": "application/json", "turn": {"unit":
  "ticks", "quantum": 1000}, "replay_key": "turn-counter/1"}`;
- `turn(budget)`: for each of up to `budget` ticks, it increments a
  64-bit counter and writes it into page `2 + (ticks % 4)`, so four pages
  change at different rates. Every 1000th tick it reads
  `iso/random/int` and folds it into a hash. It serves pending Requests
  (`read count`, `read hash`) at the start of every turn, `turn(0)`
  included;
- an idle phase: when `ticks` reaches a multiple of 5000, it writes a
  wake set (`iso/console/ready`, and a deadline 10 ms ahead on
  `iso/time/monotonic`), returns `1`, and continues when woken;
- `finished` at the tick count given by `iso/self/args[0]`;
- an exported `turn_stamp` (the tick count) and an exported
  `__stack_pointer`;
- an exported `written_pages` that tracks its own page writes, and a
  build variant without it (`turn-counter-nohint.wat`);
- a breakpoint: a write of `{"at": N}` to its store's `break` makes the
  turn that reaches tick N return `3`.

### The tests

`featherweight/runtime/tests/turns.rs` and `checkpoints.rs`, each with a
browser-host counterpart under `featherweight/host/browser/test/`:

1. `split_turns_reach_the_same_state`: `turn(300)` then `turn(700)`
   leaves the same stamp, memory hash and transcript operations as
   `turn(1000)`.
2. `a_turn_never_parks`: inside a turn, `iso/time/after/60000`,
   `iso/server/requests` (empty) and `iso/console/ready` answer absent
   within one millisecond of wall time.
3. `idle_wakes_on_mailbox_deadline_and_watch`: each wake kind alone
   resumes the Block, and `iso/turn/woke` names it.
4. `simulation_admits_turn_wakes_deterministically`: two `turn-counter`
   Blocks under `Simulation { seed }` with deadlines and watches give
   byte-identical transcripts and session logs for one seed, and the
   schedule changes across seeds. A run-driven Block in the same
   assembly is still refused `iso/watches` (`conflict`).
5. `turn_lines_record_budget_result_and_stamp`: the transcript has one
   turn line per turn, and 1000 identical idle turns record as one
   repeat line with a stamp range.
6. `checkpoint_and_restore_continue_the_recorded_run`: record a run,
   checkpoint at turn k, restore with `replay` from the cursor. The
   restored run consumes the rest of the transcript without divergence
   and ends with the same `hash`.
7. `restore_is_fresh_and_zeroes_absent_pages`: the restored memory's size
   equals the checkpoint's, every page absent from the map reads zero
   (data-segment pages included), and the original instance is
   unaffected.
8. `incremental_capture_writes_only_changed_pages`: the second checkpoint
   of `turn-counter` adds at most the four counter pages plus the pages
   its imports wrote, with and without the hint, and verify mode passes.
9. `checkpoints_round_trip_between_runtimes`: read a checkpoint and its
   pages from one runtime's management store, import them into a second
   runtime, restore, and read the same `count` and `hash`.
10. `released_checkpoints_release_their_pages`: releasing every
    checkpoint leaves no referenced page. Deleting a referenced page is
    `conflict`.
11. `fork_reads_stay_off_the_original_transcript`: `served/count` on a
    paused fork answers the count at the checkpoint. The original's
    transcript bytes are unchanged by it. `served` on a running instance
    is `conflict`.
12. `seek_to_a_unit_lands_exactly`: for twelve stamps N (on turn
    boundaries, inside turns, inside an idle phase, and at 0), a seek by
    unit pauses with `turn_stamp == N`, and memory equals a straight run
    stepped to N.
13. `a_mismatched_replay_key_is_refused_before_start`: replaying a
    `turn-counter/1` transcript with an artifact declaring
    `turn-counter/2` fails at instantiation with the typed error, and the
    Block answers no operation.
14. `a_changed_stamp_diverges`: a transcript with one stamp edited
    diverges at that entry.
15. `restore_reconciles_the_network`: a `turn-counter` variant holding a
    listener and a connection on `MemoryNetwork`. After restore, the
    connection reads `reset`, the listener is re-bound at its port (or
    `lost` under a policy that forbids it), and new ids follow the held
    ones.
16. `non_checkpointable_modules_are_refused`: an unexported mutable
    global, a table write and an importing start function each make the
    checkpoint write `conflict` with the reason, and the Block keeps
    running.
17. `stopped_pauses_and_step_resumes`: a breakpoint at N returns `3`,
    `turn.status` reads `stopped`, and `step {"budget": 1}` advances one
    tick.
18. A cross-host fixture (`turns-recorded.jsonl`) recorded by `fw`
    replays in the browser host and vice versa, byte-identical in the
    interop form.

## Open Questions

1. **Run-driven Blocks in a checkpointed instance.** A started
   run-driven Block makes the whole instance's checkpoint `conflict`.
   *Recommendation:* keep that for v1. A later version could checkpoint
   per Block and leave run-driven peers to a coordinated restore (spec
   12).
2. **Effects through non-resumable host mounts.** These refuse a
   checkpoint. *Recommendation:* add an explicit `"accept": [mount, …]`
   to the checkpoint write for a caller that knows the effects are
   idempotent (a log, a metrics sink). Never accept them silently.
3. **Stamps in repeat lines.** This draft keeps only the first and last
   stamp of a repeat line. *Recommendation:* keep it. A debugger that
   needs per-operation stamps inside an idle cycle can interpolate, and
   the operations are identical anyway.
4. **Where a turn line sits.** This draft writes it after the turn, so
   replay looks ahead for the budget. The alternative is a line before
   the turn holding the budget, plus a result line after.
   *Recommendation:* keep one line after. It matches how every other
   entry is written (after the operation), and it halves the lines.
5. **Blocking peer reads in a turn** are answered expired without being
   sent. *Recommendation:* keep that. Sending them with an expired
   deadline would cost the peer a Request it can only refuse.
6. **Hash and page size.** SHA-256 over 64 KiB wasm pages.
   *Recommendation:* keep both. SHA-256 is in every browser's
   SubtleCrypto. A smaller tracking granularity can live inside
   `written_pages` without changing the store.
7. **Adapters.** `WasmBlockDriver` adapters (spec 13) get none of this.
   *Recommendation:* specify the core binding first. An adapter can opt in
   later through a driver trait that exposes turn, globals and memory,
   once a second binding needs it.
8. **How `fw` exposes the management store** to a person.
   *Recommendation:* mount it in `fw shell` and the REPL at
   `/ctx/manage` (read/write like any store), and add `fw checkpoint`
   and `fw restore` as thin CLI wrappers over those writes, storing
   checkpoints and pages in a directory as a `LogStore` plus files.
9. **Verifying split invariance** is the Block's obligation, checked by
   the runtime's tests only for the fixture. *Recommendation:* publish
   the split test as part of the conformance kit (zaqaru's ask 8), so a
   Block author can run it against their own guest.
10. **Resuming an inspected fork** is allowed but unclaimed.
    *Recommendation:* allow it. A "what if" run from a fork is useful, and
    `inspected: true` says what it is.
11. **Signals at a checkpoint** are dropped. *Recommendation:* keep it.
    Signals are fire-and-forget, and the original instance still
    receives them.

## Relation to Other Chapters

- **01, 11**: `turn`, `turn_stamp`, `written_pages` and the manifest's
  `turn` and `replay_key` extend the module surface. Spec 11's rule 3 has
  the turn exception.
- **04, 09**: `iso/turn/wake` and `iso/turn/woke` join the `/iso`
  surface. The wake set reuses the watch vocabulary and arm-time
  refusals.
- **05**: a paused Block is `Running`. Restart with state (open question
  5 there) becomes restore from a checkpoint.
- **08**: `instances`, `checkpoints` and `pages` join
  `iso/assemblies/<name>/`. Still no separate management API.
- **12**: turn lines, stamps, the compat record and unit seeks extend
  transcripts. Simulation admits wakes for turn-driven Blocks. The
  Server Protocol Split is answered by forks. Checkpoints are the
  quiescent-point images spec 12 defines.
- **13**: this chapter is the resumable-execution and inspection
  interface whose absence spec 13 records.
- **15**: restore reconciles providers by spec 15's Resume rules.
