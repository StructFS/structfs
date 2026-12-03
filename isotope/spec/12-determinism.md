# Determinism and Replay

This document specifies when a Block's execution is reproducible, and the
vocabulary that makes reproducibility a property a runtime can offer rather
than an accident a Block happens to have. It defines **determinism classes**
for the mounts in a Block's namespace, **transcripts** — the recording of a
run's boundary answers and replay from one — **virtual providers** that
make a live run deterministic with no transcript at all, and the
obligations a runtime must meet for the replay claim to hold. Transcription
and determinism are orthogonal features; the chapter treats them together
because they share one vocabulary and check each other.

Nothing here adds an operation, a path, or an import. Determinism is a
consequence of the architecture the other chapters already specify: a Block
is single-threaded (`01-blocks.md`), everything it learns from outside
arrives as the answer to a store operation (`04-system-paths.md`,
`06-protocol.md`), and the outside's questions reach it only through the
Server Protocol (`07-server-protocol.md`). This chapter names what follows
from that.

## The Determinism Thesis

A Block's next step is a function of three things: its code, its memory, and
the answer to the store operation it most recently issued. Its code is fixed
at load time and its memory is a function of its history, so everything that
can vary between two runs enters through the boundary — as the answer to a
read, or the acknowledgement of a write.

Therefore:

> **The sequence of boundary answers is the entire nondeterminism of a
> run.** Record that sequence and the run is recorded. Serve the same
> sequence again and the run happens again, step for step.

This is the thesis the rest of the chapter operationalizes. It holds only
when the runtime closes the side channels (see *Runtime Obligations*), and
only for the operations that are actually inputs to the run — which is what
the classes distinguish.

## Two Orthogonal Features, Neither Mandatory

This chapter describes **two independent, optional runtime features**,
and a runtime is conformant with neither, either, or both:

- **Transcription** — recording the boundary answers of a run, and
  replaying a run from a recording. A transcript is a *record*, not a
  promise: any run can be transcribed, a nondeterministic one included,
  purely as an account of what the world said.
- **Determinism** — serving a Block's `input` mounts from virtual
  providers (seeded entropy, a virtual clock, simulated peers) so that
  two runs with the same configuration are the same run, with no
  transcript involved.

They mix and match. A live nondeterministic run can be recorded for
audit. A seeded deterministic run needs no transcript to be
reproducible — rerunning it *is* reproducing it. And the combination is
an instrument: two seeded runs must leave identical transcripts, and
replay of any transcript **tests** determinism — a divergence error is
the discovery, made loudly and at the exact operation, that the run was
not a function of its recorded inputs.

A runtime that implements neither feature may run every Block live,
against the real clock and the real network, with nothing recorded and
none of the *Runtime Obligations* below in force. Those obligations bind
only where a faithful replay is intended.

What this chapter standardizes is the vocabulary and the semantics, so
that when a runtime does offer these features, transcripts mean the same
thing everywhere:

- **Classes are declarations, not behavior.** A mount's determinism class
  changes nothing about how operations on it behave in a live run. An
  Assembly that declares classes runs identically on a runtime that
  ignores them.
- **Blocks are indifferent.** A Block must not require a deterministic
  host, and cannot detect one: a recorded run, a replayed run, a seeded
  run, and a plain live run present the same boundary. Code written for
  this spec needs no changes to become replayable — that is the point.
- **The features are per-run, and may be per-Block.** A runtime may
  record one Block of an Assembly and run the rest live, seed one
  Block's providers and not another's, or offer none of it today and add
  it later without an interface change.

### Standard Virtual Providers

For a seed to mean the same run on *every* runtime, the providers'
derivations must be pinned, not merely similar. A conforming seeded
implementation uses, per Block:

- **Stream derivation**: the Block's entropy state starts at
  `seed XOR fnv1a64(key)`, where `key` is the Block's stable
  assembly-scoped identity — never a per-run id, and never a bare name
  two Blocks could share.
- **Entropy**: splitmix64, drawn as little-endian 64-bit words and
  truncated to the requested length. `random/uuid` is sixteen such
  bytes with the RFC 4122 version-4 and variant bits set;
  `random/int` is eight such bytes as a signed little-endian 64-bit
  integer.
- **The virtual clock**: starts at 2000-01-01T00:00:00Z and advances
  one millisecond per read, after answering. `time/now_unix_ns` is the
  integer; `time/now` renders it as millisecond-precision ISO 8601
  with a `Z`; `time/monotonic` is the same tick stream measured from
  the epoch.
- **Waits**: `time/after/{ms}` completes immediately, advancing the
  virtual clock by the requested span — a seeded run waits in virtual
  time, not wall time, so timers are a function of the run. A span past
  `9223372036854` ms (the longest whose nanoseconds fit an i64) is
  refused, live or seeded, as `invalid_argument` with the message
  `time/after: duration exceeds 9223372036854 ms`.
- **One time per scheduler**: each Block's clock is its own (its reads
  tick it alone), but under a deterministic scheduler the scheduler's
  passages of time advance every Block it schedules by the same span —
  across instances too, when one scheduler serves several, as the
  reference runtime's does. One scheduler serving them all is the reason:
  a time per instance would give it no single next instant, and could
  leave an instance waiting forever on another's deadline (spec 16, *One
  time per scheduler*).
- **Saturation**: the virtual clock never wraps. Its tick count and
  `time/now_unix_ns` saturate at `i64::MAX` (2262-04-11T23:47:16.854Z),
  and a seek's fast-forward saturates with them.
- **Identity**: a Block's id derives from its stable key, because
  `iso/self/id` is an input like any other.

Two independent implementations of these rules — recording the same
guest under the same seed — must produce the same transcript entries:
the same operations, paths, answers, error kinds and digests. Written
in the canonical interchange form (see *The Interop Format*), those
entries are byte-identical wherever the implementations also word their
refusals alike; error messages are diagnostics, not contract, so the
byte-level claim is exactly as strong as the two hosts' agreement on
messages. The reference runtime and the browser host pin identical
messages for the system paths, unwired namespace paths, and codec
refusals (whose messages name the failure class — `Syntax`,
`DuplicateKey`, `InvalidUnicode`, `OutOfRange` — never a parser's position
text), and hold each other to byte identity with committed cross-runtime
fixtures — the recommended way to hold any pair of implementations to it.
Answers that describe the host rather than the run are outside the claim:
`iso/execution/budget` (what a host meters), `iso/meta` (which paths a
host serves), and `iso/capabilities` (what a host wired) legitimately
differ between hosts.

A runtime may extend seeded determinism with a **deterministic
scheduler**: one turn of execution at a time, every scheduling decision
drawn from the seed, every wake delivered during the waker's turn — so
an Assembly's cross-Block interleaving, racy topologies included,
becomes one reproducible run per seed, iterating seeds explores
schedules, and a wedged schedule is a *detected* deadlock rather than a
hang. This trades throughput for reproducibility and is a per-run mode
beside the others, never a requirement; live execution remains the
performance mode.

## Determinism Classes

Every mount in a Block's namespace belongs to exactly one class. The class
says what the mount means to a recording and to a replay.

### `input`

State flows from the world into the Block. The answers to operations on an
`input` mount are inputs to the run: they are recorded, and on replay they
are served from the recording instead of from the world.

Examples: `/iso/time`, `/iso/random`, the Assembly's `/config` grant,
`/iso/shutdown/requested`, an inbound data stream, the Block's mailbox.

### `effect`

State flows from the Block into the world. The *payload* of a write to an
`effect` mount is an output of the run — a recording may keep it for
inspection, but replay does not need it. The *acknowledgement* of that
write (the result path, or the refusal) is an input like any other: the
Block branches on it, so it is recorded and replayed.

On replay, **the effect is not re-executed**. Replaying a run is
reproducing a computation, not repeating its consequences: the same bytes
must not go to a real socket a second time, the same message must not be
logged into a live system twice. The transcript answers the write;
nothing leaves.

Examples: `/iso/stdio/stdout`, `/iso/log`, `/iso/shutdown/complete`, a
Response written to `/iso/server/responses`, an outbound data stream.

### `observation`

The world looking at the Block, without touching it. Operations in this
class are **outside the recording entirely** and are served live even
under replay.

The canonical member is a *debugger's* Request (see *The Server Protocol
Split*): serving it reads the Block's state and writes a Response, and must
change nothing the Block's own computation can observe. That property is
what earns the class — a debugger can interrogate a replayed run at any
instant, ask questions the original run was never asked, and the replay
cannot diverge, because the answers to observations were never inputs.
No system path is `observation` by default: ordinary Requests are work
(`input`), and the Responses that answer them are `effect`.

`observation` is a proof obligation, not a label of convenience. A mount
may be declared `observation` only if serving it is invisible to the
Block's computation. A runtime that lets an observation perturb the Block
— refill a cache the Block can time, advance a counter the Block can read
— has misclassified it, and the failure will surface as replay
divergence.

### Class Defaults

The system paths carry these classes:

| Mount | Class |
|---|---|
| `/iso/time`, `/iso/random` | `input` |
| `/iso/self`, `/iso/env`, `/iso/capabilities` | `input` |
| `/iso/shutdown/requested`, `/iso/shutdown/mode` | `input` |
| `/iso/server/requests`, `…/requests/pending`, `/iso/server/cancelled` | `input` * |
| `/iso/stdio/stdin` | `input` |
| `/iso/console/rx/{max}`, `/iso/console/ready`, `/iso/console/tty` (and beneath it, `tty/mode` writes included) | `input` |
| `/iso/timers`, `/iso/watches` (arm and cancel acknowledgements, listings) | `input` † |
| `/iso/turn`, `/iso/turn/unit`, `/iso/turn/wake` (reads, and write acknowledgements with a payload digest) | `input` |
| `/iso/turn/woke` | `input`, recorded on the turn line, never as an entry (spec 16) |
| `/iso/stdio/stdout`, `/iso/stdio/stderr` | `effect` |
| `/iso/console/tx`, `/iso/console/err` (writes) | `effect` |
| `/iso/log` | `effect` |
| `/iso/shutdown/complete` | `effect` |
| `/iso/self/interface` (writes) | `effect` |
| `/iso/server/responses` | `effect` |

\* A served Request is an input — the Block's computation consumes it and
acts on it — but see *The Server Protocol Split* below for the
debugger-driven exception.

† Arming a timer or a watch is a write whose acknowledgement (the
`timers/{id}` or `watches/{id}` path, or the refusal — an exhausted event
budget, an unwatchable or unwired target) the Block branches on; the event
it arms later arrives as a mailbox input like any other. A watch's own
background read of its target is **not** separately recorded: its result
*is* the `ready` event, recorded as the answer to the
`/iso/server/requests` read that delivered it. On replay the arm is
answered from the transcript and the event is delivered from it, so a
replayed watch never reads its target — watches fire from the transcript,
not from live reads. Under a deterministic scheduler a run-driven
Block is refused both (`conflict`): their events would arrive from
waits no turn governs, so their arrival order would be the host's
rather than the seed's. A turn-driven Block is admitted both, and the
scheduler fires them at scheduling points, in virtual time (spec 16,
*Turns Under Determinism*). A
seeded run without the scheduler runs them live; a watch on
`iso/time/after/{ms}`, like a timer, waits wall-clock time and never
advances the virtual clock. Their events arrive in the mailbox from
background waits whenever they fire, so no turn boundary pins how much
virtual time each one stands for, and the event read is recorded as an
answer like any other. A turn-driven Block's *wake set* differs: its
`deadline` and `iso/time/after/{ms}` watches are time wakes the idle wait
keeps itself, waited in wall time and recorded as a clock advance on the
next turn line (spec 16, *Turns Under Determinism*, *Clock advances*).

A Response is an `effect`: its payload leaves the Block for the caller,
and its acknowledgement is recorded like any write's. On replay the
transcript answers the write and no Response is delivered — the recorded
caller is not there to receive it.

Wired services (`02-assemblies.md`) — the Assembly's `/config` grant
included — are `input` for the reads a Block issues against them and
`effect` for the writes, per the rules above.

### Classes Declared by Stores

A granted store says more, per path, with a `class` field in its `meta`
descriptors (`docs/patterns/meta.md`; the network profile does, spec 15),
and a recording runtime obeys it. `meta` is a convention, not a reserved
name — a key-value store may hold a user key `meta`, and a guest that
could write a descriptor there could make its own reads escape the
transcript — so the reference runtime consults only host stores the host
opted in as serving a meta lens (`HostStore::with_meta_lens`; `fw` opts
in its `$net` providers). Every other mount records whole. For every
operation of a transcribed Block on an opted-in host store, it reads the
path's descriptor on the store the path finally reaches, at
`meta/<path there>` (through a sub-tree grant, the grant's base is part
of that path), and records by its class:

| Declared `class` | Read | Write |
|---|---|---|
| `observation` | not recorded; served live | not recorded; served live |
| `effect` | recorded whole | acknowledgement and payload digest recorded; the payload only when the host keeps effect payloads |
| `input`, or none | recorded whole | acknowledgement and payload digest recorded |

- **An `effect`'s payload is optional.** By default it stays off the
  transcript, as every payload does (the digest catches a replay that
  writes different data). A host may keep effect payloads for inspection
  (`RuntimeConfig::with_effect_payloads`, `fw --record-effects`) — the
  `/iso` effects of the table above and every path a store declares
  `effect`; replay never reads them.
- **Classes are pinned in the transcript.** The first time a recording
  learns a descriptor, it *pins* it: kept per mount under the template the
  descriptor names (its placeholders matching any one component; its own
  path when it names none), and written into the transcript as a **class
  record** just before the operation it first classified:
  `{"op": "class", "path": "<the mount>", "template": "<relative to the
  mount>", "class"?: "<class>", "watch"?: true | "consuming" |
  "non-consuming", "host"?: false}`. `class` appears when the descriptor
  declares one; `watch` is `true` for a watchable descriptor, or the
  reason it is not when that reason is other than "does not declare it
  blocking" (absent); `host: false` marks another Block's mount (whose
  pins serve its watches, never classification). An empty `template`
  pins the mount's root (described by its `meta` itself). A record with
  no `template` is a **mount marker**: written the first time a mount is
  consulted when another wired mount encloses it, so a replay never
  classifies its paths by the enclosing mount's pins. A path takes the
  descriptor of the most specific matching template (the most literal
  components; the earliest pinned among equals). A template's descriptor
  covers every path it matches, so a runtime does not read the lens
  again for a path a pin already covers: a more specific overlapping
  template is pinned only if it is learned first. A store's overlapping
  templates must therefore agree; one that disagrees is classified by
  whichever was learned first (record and replay still agree, since
  both use the pins). A mount pins at most
  256 templates; a descriptor past that is not pinned and not used to
  classify, and a watch whose descriptor cannot be pinned is refused
  (`resource_limit`, spec 09). A replay takes classes from the class
  records it passes and from nothing else — never from a live store's
  meta — so a store whose descriptors drift between runs cannot
  desynchronize it, and a path no record covers is `input`. Class
  records are lines of the transcript like any other: a session-log
  `entry`, a divergence report and a seek's refusal name the operation's
  line index in the log (`read /rec/<block>/entries/<n>` through a
  recording mount). Seek horizons count operations, skipping class
  records and counting every operation a repeat line stands for (see
  *Repeated Operations*).
- **An `observation` is outside the recording.** It occupies no
  transcript entry, and on replay it is served live — through the Block's
  namespace, exactly as in the recorded run — while everything around it
  is answered from the transcript. Its mount must be mounted under replay
  for that: where it is not (a replay with nothing wired, or `fw
  --replay`'s unmounted `$net`, which refuses everything but its
  descriptors) the observation fails as the live operation would, unrouted
  or unmounted (`permission_denied`).
- **Classification adds no operations.** Descriptor reads are the
  runtime's own: never recorded as operations, never witnessed in the
  session log, and not made at all for a Block that is not transcribed,
  under replay, or in a seek's continuation once it has handed off. A
  runtime probes a mount's `meta` once to learn whether it serves a lens
  at all (`meta` reading as a map; a permanent refusal counts as no), and
  is then answered from its pins wherever they cover a path — at once,
  outside the execution scope, exactly as a replay decides. A path its
  lens answers with no descriptor (or refuses for good) is remembered as
  undescribed — `input` either way — and not asked again (Featherweight
  remembers up to 1024 such paths per mount). Operations
  routed to another Block (over wiring, or through a grant of one) are
  not classified: their lens would be a Request the peer must serve, an
  input on the peer's own transcript that a replaying peer never answers.
  They are recorded whole. A live lens read runs inside the operation's
  execution scope; a scope that ends before or during it leaves the
  operation unclassified and pins nothing (so its replay, finding no pin,
  agrees), and the operation then fails in that scope, recorded.
- **A replay must consume its transcript.** A replayed Block whose run
  ends on its own with operation entries left did not reproduce the
  recorded run, and its run fails. One the runtime stopped — its
  Assembly shut down, say, once the public Block finished — may end
  early; that is traced, not failed.
- **The `/iso` surface keeps the defaults above.** It declares no class in
  its descriptors; the runtime applies the table.

The reference runtime declares no `observation` path of its own, and the
network profile declares none either (every one of its reads is the
Block looking at the world, which the Block branches on). The class
exists for stores whose serving is invisible to the Block's computation —
the proof obligation above is the store's to meet when it declares one.

### The Server Protocol Split

The Server Protocol appears on both sides of the line, and the split is
the subtle part of this chapter.

Requests that arrive because a *peer* needs something from the Block are
work: the Block computes on them, its state changes, and its subsequent
questions to the boundary depend on them. Those Requests are `input` —
recorded, replayed.

Requests that arrive because a *debugger* is looking at the Block are
observations: the handler reads state and writes a Response and the
Block's computation cannot tell it happened. Those must stay off the
transcript, or a replay could not be inspected without diverging.

A runtime that serves both kinds through one queue must either classify
per-request (a Request marked observational by the runtime that enqueued
it) or dedicate an observation-class request path distinct from the
working mailbox. Which mechanism is chosen is a runtime concern; that
the two kinds have different classes is not. A runtime offering neither
— the reference runtime today — has no debugger Requests: every Request
it delivers is work, and recorded.

## Recording

A recording — a **transcript** — is the ordered sequence of boundary answers
given to one Block, for operations on `input` and `effect` mounts.

Recording requires nothing of the run. It works on a nondeterministic
run exactly as well as on a seeded one — the transcript is then an audit
record rather than a replay source, and replaying it is how that
difference is found out.

Each entry holds:

- the **operation** (`read` or `write`) and the **path** the Block asked,
- the complete **answer**: the value, the result path, *the fact that the
  path held nothing*, or *the refusal and its error*.

Three rules make a transcript correct:

1. **A refusal is an answer.** A read of a path nothing is mounted at
   fails, and that failure is something the Block branches on — an
   unmounted `/config/trace` is how a Block learns it is not being
   traced. A transcript that keeps only successful answers shifts every later
   entry by one, and the replay then hands the Block its entropy where it
   asked for a flag. Record everything, including `not_found`, including
   errors.

2. **Write acknowledgements are inputs.** The result path of a write, or
   its refusal, flows into the Block's computation exactly as a read
   answer does. A transcript that records reads only cannot replay a Block that
   ever branched on whether a write succeeded.

3. **The path is recorded beside the answer.** It is not redundant: it is
   the divergence check (see *Replay*).

Because a Block is single-threaded, its boundary operations are totally
ordered and the transcript is a simple sequence. No timestamps, no
synchronization, no merge.

A transcript should be presented *as a store* — an append log read
through the same cursor conventions as any other log — so it composes
with existing tooling: mounted, paged, diffed, and cascaded over, with
nothing built specially for it. How the store persists it is the
store's business.

### The Interop Format

A transcript that must travel between runtimes uses this format —
runtimes that speak it can replay each other's recordings, which is
the property that makes a Block's run portable evidence rather than
one host's private state. One JSON object per entry, in order (JSON
Lines when written as a file):

```
{"op": "read" | "write",
 "path": "<the path asked, as a string>",
 "answer": <answer>,
 "wrote": "<payload digest, writes only, optional>",
 "payload": {"parsed": <the payload: effect writes only, optional>}}
```

`payload` appears only on an `effect` write recorded with effect payloads
kept (see *Classes Declared by Stores*); it is for inspection, and a
replaying reader ignores it. A line whose `op` is `"class"` is a class
record, not an operation: a host that classifies nothing skips it. A line
whose `op` is `"repeat"` is a repeat line (see *Repeated Operations*): it
stands for operations, and every reader expands it. A turn-driven Block's
transcript (spec 16) also holds `"turn"` and `"turned"` lines, which are
operations, and an optional `"stamp"` on entries, turned lines and repeat
lines (a run-driven Block that exports `turn_stamp` stamps its entries
too). A Block that declares several units stamps with a map of them, and
its turn lines may carry `"limits"` in its other units (spec 16,
*Turn lines*); a single-unit Block's lines keep the integer form. Under determinism, any operation line (an entry, a turn or a turned
line) may carry `"advance_ns"`, the virtual time the Block's clock advanced
since its previous line that no operation accounts for (spec 16, *Clock
advances*); a replaying reader ignores it, and a seek adds it to the
clock. Any Block's transcript opens with a `"compat"` record, which is not
an operation, when its manifest declares a `replay_key` or several units
(spec 16, *The replay key*). A reader that predates these lines refuses the transcript
or diverges at the line. A reader that predates `advance_ns` ignores the
field, as it ignores any unknown field of a line it knows, so it replays
such a transcript correctly but a seek through it lands with the clock
behind. The field is new in the reference hosts' 0.6, and only 0.6
writes it, so no reader released before it meets one.

The answer is one of four shapes, mirroring the four things a boundary
can say:

| The world said | `answer` |
|---|---|
| a value | `{"found": {"parsed": <value>}}` |
| nothing at that path | `"absent"` |
| a write acknowledgement | `{"wrote": "<result path>"}` |
| a refusal | `{"failed": {"kind": "<kind>", "message": "...", "path"?: "...", "component"?: "...", "position"?: n, "codec"?: {...}}}` |

Error kinds are the closed set `not_found`, `no_route`,
`permission_denied`, `conflict`, `invalid_argument`, `overloaded`,
`deadline_exceeded`, `resource_limit`, `cancelled`, `invalid_path`,
`codec`, and `other` — replayed code must branch on the same typed error
the recorded run saw. `path` accompanies `not_found`/`no_route`,
`component`/`position` accompany `invalid_path`, and `codec` carries the
portable codec diagnostic (spec 11) for `codec`; a reader that does not
know a kind replays it as `other` with its message.

The line form above is the interchange form: the cross-host fixtures, and
any host that exchanges transcripts, use one plain JSON object per line.
Written canonically — object keys sorted by their UTF-8 bytes at every
level (so an entry reads `{"answer":…,"op":…,"path":…,"wrote":…}`), no
insignificant whitespace, and numbers as below — the same entries are
the same bytes on every host; readers accept any key order and any
number spelling, but must keep a float a float and an integer exact.

Numbers render by kind, as the StructFS Value distinguishes them:

- **Integers** (signed and unsigned 64-bit) in plain decimal, exact at
  any magnitude, `-0` as `0`.
- **Finite floats** in the shortest digits that round-trip to the same
  IEEE-754 double (ties to the closer, as ryu and ECMAScript
  `Number.prototype.toString` choose), laid out exactly as serde_json's
  ryu formatter does. With `d` the digits and `kk` the position of the
  decimal point relative to their start (the value is `0.d × 10^kk`):
  the digits, zero-padded up to the point, then `.0` when the point
  falls at or after the last digit and `kk ≤ 16` (`1.0`, `2500.0`,
  `1000000000000000.0`); the digits with the point inside them when
  `0 < kk ≤ 16` (`123456.789`); `0.` then `−kk` zeros then the digits
  when `−5 < kk ≤ 0` (`0.1`, `0.00001`); otherwise scientific —
  `de(kk−1)` for one digit, `d.ddde(kk−1)` for more — with a bare (no
  `+`) exponent (`1e16`, `1e21`, `1.2345678901234568e20`, `1e-7`,
  `5e-324`). Negative zero is `-0.0`.
- **Non-finite floats** (NaN, ±infinity) have no JSON form. They are
  written as `null` where a host serializes them at all; the plain-JSON
  boundary codec refuses them (decoding `1e999` is a `codec` error of kind
  `out_of_range`, encoding one is `unsupported_value`).
- **Byte strings** are an array of their byte values — in a digest's
  rendering (below). A plain line cannot hold one faithfully (a reader
  takes the array for an array), so an entry that holds a byte string
  anywhere is written as a tagged line instead (next paragraph), and
  every reader decides per line which form it reads: a line whose text
  begins `["structfs-value"` (an array whose first element is that
  string) is tagged, and any other line is plain — a plain line is an
  object, so the two never collide. Lines without bytes stay plain.

A float and an integer of equal value (`1.0`, `1`) are different
answers and different payloads. A
host's own store may encode each entry losslessly instead — the reference
`fw` writes each line as a tagged StructFS Value v1 envelope
(`["structfs-value",1,…]`), which keeps bytes and full-width integers
exact — provided it still reads plain interchange lines. Recordings made
before byte-holding lines were tagged hold byte strings as plain arrays;
they replay those as arrays. Integer values are
written at full precision; a replaying host whose numbers are narrower
than the recording's must preserve the exact rendering (nanosecond
timestamps exceed 2^53).

The `wrote` digest is fnv1a-64, lowercase hex, over the UTF-8 of the
answer envelope's value form (`{"parsed":<value>}` with the value's
canonical rendering, as pinned above). With the rendering pinned, every
payload has one digest on every host, and the reference hosts record one
for every write whose payload reached the store. It remains optional per
entry — a write refused before its payload decoded has none — and replay
compares digests only when both sides have one. A missing digest weakens
divergence detection for that entry; it never causes one. The rendering
writes a byte string as the array of its byte values, so the digest does
not tell a byte string from the array of the same numbers (a
`write_bytes` of `00 ff 0a` from a `write` of `[0,255,10]`, spec 11): a
replay does not catch a guest that switches between the two. It stays so
because a kind-aware rendering would change the digest of every
byte-string write already recorded.

### Repeated Operations

A Block that polls — drains `iso/server/requests/pending` between compute
slices, reads `rx/{max}` until something arrives — asks the same
questions over and over and is answered the same way every time it finds
nothing. Every one of those operations is an input (spec 09), but written
one line each, its transcript would grow with its compute time rather
than with what happened. A **repeat line** writes such a stretch once:

```
{"op": "repeat", "period": <k>, "count": <m>}
```

It stands for the `m` operations that follow it, each **identical** to the
operation `k` before it — `m` operations of the cycle formed by the last
`k`. `period` is an integer from 1 to 64; `count` an integer from 1 to
2^53 − 1, the largest every host's numbers hold exactly. "Before" counts
operations only, with the operations earlier repeat lines stand for
among them: class records are neither operations nor in the cycle.

Two operations are identical when their entries — `op`, `path`,
`answer`, `wrote`, `payload` and `advance_ns` — are equal as StructFS
Values (Value v1
equality, `docs/specs/structfs-value-v1.md`: a float is never an
integer, `-0.0` is not `0.0`, a byte string is not an array, and NaNs are
equal). A repeat line therefore loses nothing: expanded, it is exactly the
lines it replaced, and a replay answers each of its operations — and
checks each for divergence, digest included — as it would the line it
stands for.

**Reading.** Every reader expands repeat lines; a reader that predates
them refuses the transcript or diverges at the line, and never replays it
wrongly. A repeat line whose fields are out of range, or whose `period`
exceeds the operations before it, is malformed: the transcript is refused
when it is loaded. A reader may expand lazily — a count need not be
materialized — and a transcript without repeat lines reads exactly as
before.

**Counting.** A transcript has lines and operations, and every consumer
says which it counts:

- **Line indexes** — the `n` of `entries/{n}`, a session-log `entry`, the
  index a divergence, a running-out report or a seek refusal names — are
  physical lines. Every operation a repeat line stands for has the repeat
  line's index, so its session-log witnesses all link that line, and a
  divergence inside a run names the repeat line (the session log's `seq`
  then places the operation).
- **Operation counts** — a seek's horizon, a replay's remaining count,
  the operations a replay must consume (*Classes Declared by Stores*),
  the operations a seek's preamble profile fast-forwards past — count
  operations: a repeat line counts `count`. A horizon may fall inside a
  repeat line; the prefix is then that many of its operations, and the
  handoff comes in the middle of the run.

**Writing.** Repeat lines are optional — a host may write every operation
as its own line, and its transcripts are as valid as any. A recording host
that writes them, and claims byte-identical transcripts with another,
uses this rule, which the reference hosts share decision for decision.
For each recorded operation `o_i` and each `k` from 1 to 64, the streak
`s_k(i)` is `s_k(i − 1) + 1` if `o_i` is identical to `o_{i−k}`, else 0.

1. While a repeat line of period `k` is open, `o_i` joins it — its count
   grows by one — if `o_i` is identical to `o_{i−k}`. A line whose count
   reaches **4096** closes at once (it is written), and the next
   operation, its streak still past `k`, opens another by rule 2: a
   recorder never holds more than 4096 operations back, though readers
   accept counts up to 2^53 − 1.
2. Otherwise the open line, if any, closes (it is written, at the index
   it reserved), and a new one opens at the next line, standing for
   `o_i`, at the smallest `k` with `s_k(i) > k` — two whole cycles already
   written and the third begun. With no such `k`, `o_i` is written as its
   own line.
3. A class record closes the open line (written before the record); the
   streaks carry on, so the cycle may open again at once. The recording's
   end closes it.

The rule looks only backward, so an operation's line index is known when
it is recorded and its session-log witness links it at once; the open
repeat line is all a recorder holds back. That is a real cost in
durability. A host that writes its transcript as it goes (the reference
runtime appends each line to a log as it is decided) writes the open line
when the next line comes, when it fills, or when the Block's run ends. A
recording cut short before then — the host process killed, or a Block
that outlives its shutdown deadline when the host exits — loses the open
line: up to 4096 operations that were already answered, acted on by the
Block, and witnessed in the session log, whose `entry` links then name a
line the transcript never got. Without repeat lines each operation is on
the log as it is answered; with them, the loss is bounded by the limit,
not by how long the Block polled. A seek into the lost stretch finds its
horizon past the transcript's end and is refused (see *Seek*). A recorder
whose append fails stops recording: the operation that needed the line
fails, and so does every later one, because what the recorder counted no
longer matches the log.

Repeat lines make a polling Block's recording proportional to its events:
the reference kernel's never-parking variant (spec 09) records a few
dozen lines for thousands of operations, every idle round of its loop —
drain, shutdown check, lens read, console read — inside one repeat line
between two events. They do not make polling cheap: each operation still
crosses the boundary, and is witnessed in the session log. Parking stays
the advice; repeat lines keep the transcript honest about a Block that
does not take it.

## Replay

To replay, the runtime mounts the transcript where the world was:

- An operation on an `input` or `effect` mount is answered by the next
  transcript entry. No store is consulted; no effect is performed. **The transcript
  is the host.**
- An operation on an `observation` mount is served live, exactly as in a
  recorded run — which needs the mount mounted under replay (see
  *Classes Declared by Stores* for how a replay learns the class, and
  what an observation on an unmounted mount does).

Before answering, the runtime compares the operation and path the Block
asked against the operation and path the transcript recorded:

- **A match** is answered.
- **A mismatch is a divergence**, and the replay fails loudly at that
  entry. A replayed Block that asks a different question than the
  recorded one did is a Block that was not a function of its inputs —
  the determinism thesis is false for it, and the divergence point is
  where the hidden nondeterminism is found. Failing loudly at the first
  divergence is the feature; a replay that quietly goes somewhere else
  is worse than none.
- **A transcript that runs out** while the Block still asks is the same
  failure with the same reporting — except once the Block's shutdown has
  been requested: the recorded run ended there, so the operation is
  cancelled, as it would be live, and nothing has diverged.

A runtime may additionally record a **digest of each write's payload**
and check it on replay. The payload itself is an output and stays off
the transcript, but a run that writes *different data* to the recorded
path has diverged just as surely as one that asks a different question —
without the digest, the replay would acknowledge data the recorded world
never saw.

**A divergence fails the run, not just the operation.** The operation
that diverged answers an error, but that error is not the verdict: a
Block that catches it and carries on — retries, asks the recorded
question next, exits 0 — has still left its transcript. From the first
divergence every later operation fails with that same error, and the
run ends failed with it, whatever the Block returned. A tolerant guest
can never finish a desynchronized replay as a success.

A replay needs no capabilities. A Block replayed from a transcript can be run
with nothing mounted but the transcript and its observation paths — no network,
no clock, no entropy — which is itself a statement of what a transcript is: the
world, as one run experienced it.

### Seek: Replay to a Point, Then Run

A runtime may replay a *prefix* of a transcript and then **hand off to
live execution**: the Block wakes at an arbitrary recorded state — its
memory reconstructed by the replayed answers — and keeps running
against the real world. On an Assembly, a point on the session log's
timeline names a coherent state: each Block's horizon is the count of
its own operations witnessed up to that `seq`. The count is sound only
over an unbroken timeline: a runtime must refuse a seek whose `seq` lies
past a gap (a witnessed operation whose entry the log failed to keep) or
past the end of the log, rather than hand a Block a miscounted horizon —
and a horizon past the end of the Block's own transcript (operations the
session log witnessed but the transcript lost) is refused too
(`conflict`), never cut short at the end.

The handoff is sound only when the world's half of the state needs no
reconstruction. Replay suppresses effects, so a prefix that wrote into
a wired peer describes state the live world does not hold — a Block
handed off past such a write wakes believing in a world that never
happened. A runtime must refuse that seek up front, naming the entry,
rather than deliver a confused Block — unless the peer is a **resumable
mount**: a provider that is shown every operation the prefix made beneath
it (payloads included, since the replaying Block writes them again) and,
at the handoff and before the Block's first live operation, reconciles
the live world with what the Block believes. The network is one (spec 15:
open connections read `reset`, listeners re-bind where policy allows or
read `lost`). A prefix whose effects stay
inside `/iso` is safe; virtual providers (seeded entropy, the virtual
clock) must be fast-forwarded past the prefix so a seeded continuation
is the same run a straight execution would have been — every entropy
draw, every clock read, every virtual `time/after/{ms}` span the
prefix consumed, and every clock advance its operation lines carry, once
for each operation a repeat line stands for (spec 16, *Clock advances*);
and inputs that
legitimately move on (the wall clock, a peer's answers to *later*
reads) simply move on, exactly as a clock is allowed to jump.

Armed timers and watches are reconstructed. The replaying Block writes
each arm's payload again and the transcript answers with the id it was
given, and each event it reads from its mailbox names the timer (by tag)
or watch (by tag and path) that fired. So the runtime knows, at the
handoff, which timers and watches were armed in the prefix and neither
fired (their event read) nor were cancelled. Before the Block's first
live operation, and after resumable mounts reconcile, it re-arms each of
them live under the id, path and tag the Block holds, and numbers new
timers and watches past every id the prefix minted. A Block parked on its
mailbox across the handoff therefore receives its wakeups without
re-arming:

- A re-armed watch reads its target live, against the reconciled world,
  so one that is already ready fires at once — a network connection
  reading `reset`, a listener reading `lost` (spec 15). A target the
  live namespace refuses delivers its `ready` event at once with the
  error.
- A re-armed timer, or watch on `iso/time/after/{ms}`, waits its whole
  span again from the handoff. The transcript holds no wall-clock times,
  so the part of the span that elapsed before the seek is unknown; a
  timer may fire late across a seek, never early.
- An event that was delivered but not yet read at the horizon belongs to
  a timer or watch the prefix never saw fire, so it is re-armed and
  delivers again live; one that fired and was read stays gone.
- Two armed watches with the same tag and path wait identically, so a
  delivered event is taken to be the oldest's. Timers with the same tag
  but different spans are indistinguishable in their events; a delivered
  one is taken to be the shortest's, so the longer ones stay armed and
  re-arming never brings a timer's event earlier than the straight run
  could have delivered it (the ids the remaining timers hold may then be
  swapped among twins).
- Under a deterministic scheduler a run-driven Block's timers and
  watches are refused, so it has none to re-arm. A turn-driven Block's
  are re-armed for the scheduler to fire (spec 16), each timer and
  `iso/time/after/{ms}` watch its whole span from the handoff.

The terminal mode is reconstructed the same way: the replaying Block
writes each `/iso/console/tty/mode` payload again, so the runtime knows
the mode the prefix's last acknowledged write set. The replay never
touched the live terminal; the handoff sets it to that mode (spec 09,
*Console*), and the Block's run restores cooked when it ends. Console
bytes the prefix read came from the transcript; the live input starts
where the live terminal is.

What a seek does not reconstruct: other payload-carrying `/iso` metadata
(a declared interface), because payloads are deliberately not on the
transcript; and suppressed effects into peers — lifting that limit is
the coordinated restore below.

## Checkpoints

The Lifecycle chapter (`05-lifecycle.md`) leaves checkpointing open. The
transcript closes most of it:

> A **checkpoint** is a memory image plus a transcript cursor, taken at a
> quiescent point.

A **quiescent point** is any moment at which the Block is between boundary
operations with no operation in flight — for a run-loop Block, between
turns. At a quiescent point the Block's entire state is its memory (and
the store-side state of its mounts, for stores whose class requires it);
the transcript cursor says how much of the world it has consumed.

Restoring a checkpoint and replaying the transcript from its cursor reproduces
every subsequent state of the recorded run. Seeking *backward* is
restoring the nearest earlier checkpoint and replaying forward — which is
how a time-travel debugger is a corollary of this chapter rather than a
feature of its own. A **coordinated restore** — every Block of an
Assembly sought to one session-log point, with in-Assembly effects
re-executed into the peers being reconstructed rather than suppressed,
then all handed off together — would lift the seek's peer-effect
refusal; it remains future work.

What a checkpoint must capture beyond memory — and what it may safely
drop, such as caches whose contents the Block cannot distinguish from
their absence — is a contract between the runtime and its stores, out of
scope here. Spec 16 (`16-turns-and-checkpoints.md`, draft) proposes turns,
checkpoints as management-store values, and an observation request path.

## Runtime Obligations

The thesis holds only if the boundary is the *only* way the world reaches
the Block. These obligations attach to **faithful replay**, not to
transcription: for a replay to reproduce a run, both the recorded run and
the replaying run must meet them. Recording alone requires none of this,
and a transcript of a run that met none of it is still a true record of
what that run was answered. A runtime intending replay must ensure:

1. **No side-channel imports.** The Block imports the store operations and
   nothing that varies: no clock import, no random import, no host
   information reachable outside the store.
2. **Deterministic execution.** The engine must execute the same code on
   the same memory to the same result: canonicalized NaNs (or a policy
   with the same effect), deterministic memory growth behavior,
   deterministic trap points.
3. **Deterministic scheduling.** Within a Block, single-threadedness
   provides this. Across an Assembly, the runtime must not let scheduling
   leak into any Block's answers except through recorded entries — which
   per-Block transcripts give by construction (see below).
4. **Observation invisibility.** Serving an `observation` operation
   changes nothing the Block's computation can observe. This is the
   obligation that licenses the class.
5. **Metering invisibility, or metering on the transcript.** If the Block can
   observe its own fuel or instruction count, that observable is an input
   and must be recorded like one.

## Assemblies

Transcripts are **per-Block**. An Assembly's recording is one transcript per member
Block, not a global order: each Block's boundary is totally ordered by
that Block's own execution, and no cross-Block order needs to be — or
correctly can be — imposed.

This is what makes replay decompose. One Block of an Assembly can be
replayed against its transcript while its peers run live, because everything a
peer ever did to it arrived as entries on its own transcript. Replaying a
Block against a recording of a service it was wired to — with the real
service absent — is the same mechanism as replaying it against a
recorded clock.

A wiring point is classified from each end: the caller's operations on
the wire are `input`/`effect` on the caller's transcript; the Requests they
become are `input` on the callee's. Recording both sides is valid and
redundant; recording either side alone is sufficient for that side's
replay.

### Declaration

The classes above are fixed defaults, refined per path only by the stores
themselves (*Classes Declared by Stores*); this version of the spec
defines no Assembly section to override them, and whether a run is recorded,
replayed, or sought is chosen per run by the host — never by the
definition (the reference runtime: `RuntimeConfig::with_transcripts`,
`fw --record`/`--replay`/`--seek`). Assembly definitions are strictly
validated (`02-assemblies.md`), so a `determinism:` or `record:` section
is rejected; a definition may carry such declarations for its own tooling
only as `x-` extension fields, which runtimes ignore:

```yaml
assembly: user-service

blocks:
  api: ./api-block.wasm
  cache: ./cache-block.wasm

public: api

wiring:
  - "api:/services/cache -> cache"
  - "api:/services/telemetry -> $telemetry"

imports:
  telemetry: emission only

# Tooling metadata only: no runtime acts on these.
x-determinism:
  api:
    /services/cache: input       # the default; shown for illustration
    /services/telemetry: effect  # emission only; replay must not re-emit
x-record:
  api: ./api.transcript
```

Whatever the mechanism, recording changes no Block's behavior — a Block
cannot tell whether it is being recorded, and must not be able to tell it
is being replayed except by the absence of capabilities it never checks
for by another channel. Standardizing a declaration section is an open
question (see below).

## The Session Log

Per-block transcripts deliberately record no cross-block order, and
replay must never depend on one. But the interleaving is real, and it
is what a timeline debugger, a post-incident investigation, and the
question "what actually happened across this Assembly?" all want. The
**session log** is that view: an optional, runtime-wide,
arrival-order witness of every boundary operation across every Block.

One entry per operation, in the order the runtime's witness observed
them:

```
{"seq": <from 0, one per witnessed operation>,
 "block": "<the Block's transcript key>",
 "op": "read" | "write",
 "path": "...",
 "outcome": "found" | "absent" | "wrote" | "failed:<kind>",
 "entry": <the operation's line index in the Block's transcript, when one is kept>,
 "observation": <true, only for an observation-class operation>}
```

An `observation` operation (see *Classes Declared by Stores*) is on the
timeline but on no transcript: it carries no `entry`, and a seek's
horizon — the count of a Block's operations up to a `seq` — does not
count it. `entry` is a physical line index: class records occupy lines
too, and every operation a repeat line stands for links the repeat line,
so it is the `n` of the transcript's `entries/{n}`, not a count of
operations.

Properties that make it sound:

- **Observation-class, by construction.** The log is written after
  each operation completes and answers nothing. Replay never reads
  it; a recording is complete without it; appending must never fail
  the operation observed. It works in every mode — live (a flight
  recorder with no transcripts at all), recording (`entry` links each
  witnessed operation to its full answer in the Block's transcript),
  and replay (the re-run writes its own timeline, comparable to the
  original's).
- **A witness, not a contract.** `seq` is the order operations
  reached the log — an honest record of one observed interleaving,
  never an ordering the Blocks agreed to or that a replay must
  reproduce. Per-block transcripts remain the only replay authority.
  In a distributed Assembly each runtime keeps its own session log;
  no global clock is implied or required.
- **Gaps are visible.** Every witnessed operation consumes its `seq`,
  whether or not its entry was kept: an append the log failed to keep
  leaves a gap in the sequence instead of silently renumbering the rest,
  so a reader — a seek above all — can tell the timeline is incomplete.
- **The summary is legible alone.** `outcome` is enough to read a
  timeline without joining; the `entry` link recovers full answers
  when depth is needed.

## Open Questions

1. **Shared stateful stores.** Two Blocks wired to one stateful store
   interleave their operations on it. Each Block's transcript replays that
   Block correctly, but re-running the *store* from both transcripts needs a
   merge order the transcripts do not carry. The session log witnesses
   that interleaving from the runtime's side; is the store's own log
   the authoritative third transcript, with the session log as its
   cross-check?

2. **Effects the Block reads back.** A Block that writes an effect and
   later reads its consequence through an input mount (writes a file
   via a wired store, reads it back) is consistent on transcript — both
   crossings are recorded — but a *live* re-execution against a
   partially-replayed world could tear them. Does partial replay need a
   consistency declaration between mounts?

3. **Large payloads.** A Block that streams its own image or dataset
   through the boundary produces a transcript dominated by bulk data. Should
   the spec bless content-addressed payloads (entries holding hashes
   into a blob store) as a portable transcript optimization?

4. **Divergence localization.** A path mismatch locates divergence at
   the boundary — and the session log places it on the Assembly's
   timeline — but the cause is earlier, inside the Block. Should
   transcripts carry optional progress markers (instruction counts, logical
   clocks) to bisect against?

5. **Declaring simulation.** Virtual providers are the determinism
   feature (see *Two Orthogonal Features*), and Blocks must not be able
   to detect them casually. But should the spec name a standard for a
   host to *voluntarily* declare that a namespace is simulated, so a
   Block that wants to refuse to run against simulation — a
   certificate-issuing service, say — can ask?

6. **Standard provider semantics** — *answered; see Standard Virtual
   Providers above.* What remains open is whether alternative clock
   policies (scaled real time, event-driven logical time) deserve
   named variants beside the standard one.

7. **Declaring classes in the Assembly.** Should a standard section let
   an Assembly narrow a mount's class (a wired service as `effect`
   only), or name the Blocks a host should transcribe? Until one is
   specified, the classes are the defaults above as refined by the
   stores' own descriptors, and transcription is a per-run host choice;
   `x-` extension fields carry any declarations a tool wants to keep
   beside the definition.

8. **Repeated empty drains** — *answered; see Repeated Operations
   above.* A stretch of identical operations, one repeated or a cycle of
   up to 64, is one repeat line; line indexes stay physical and every
   operation a repeat line stands for links it, while seek horizons and
   replay counts are counted in operations. What remains open is whether
   a cycle longer than 64 operations, or a cycle whose answers differ only
   in a counter, deserves a richer encoding.
