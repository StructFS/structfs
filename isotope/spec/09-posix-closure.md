# POSIX Closure

This document specifies the additions that close `/iso/` over the needs of
a POSIX-style process, so that code written against a process model — up to
and including code compiled against libc via a WASI shim — can run as a
Block with every "syscall" expressed as a StructFS operation.

The guiding split: **ambient** services (identity, time, randomness,
logging, stdio, events, process control) live under `/iso/` and are always
present; **granted** capabilities (filesystem access, network access) are
NOT ambient — they arrive by Assembly wiring, exactly like any other
service. A WASI preopen is a namespace mount. This keeps the capability
model uniform: `/iso/` is what every process deserves; everything else is
what its Assembly granted.

## The Unified Mailbox

POSIX processes multiplex: `poll(2)` waits on file descriptors, signals,
and timers at once. Isotope Blocks get one blocking read. Rather than
adding a `select` primitive, Isotope adopts the actor answer:
**`/iso/server/requests` is the Block's single event mailbox.** Everything
asynchronous arrives there as an event, interleaved with served
operations:

```json
{"op": "read",   "path": "users/123", "data": null, "respond_to": "..."}
{"op": "write",  "path": "users/123", "data": {...}, "respond_to": "..."}
{"op": "signal", "signal": "usr1", "data": {...}}
{"op": "timer",  "tag": "flush"}
{"op": "ready",  "tag": "conn-3", "path": "services/network/tcp/conns/3/ready/read"}
```

- `read`/`write` events are Server Protocol requests (spec 07) and carry
  `respond_to`.
- `signal` events are runtime- or host-originated notifications. They
  have no `respond_to`; delivery is fire-and-forget.
- `timer` events are deliveries for timers the Block registered (below).
- `ready` events are deliveries for watches the Block armed (below): the
  watched path became ready. A watch whose read failed delivers its
  `ready` event with an `error` field — the protocol error map of spec 07
  (`{type, message, retryable, ...}`) — so the Block learns the watch died.

Every event a mailbox read returns — a request, a watch's `ready`, a
signal, a timer, the shutdown Null — and every `requests/pending` drain
is an input (spec 12): recorded as the read's answer and replayed from the
transcript, never regenerated, so a Block that parks only on its mailbox
replays exactly. (A guest that treated `pending` answers or watch events
as unrecorded — zaqaru's server loop did — needs no change to its reads,
only to that assumption: a replay hands it the recorded events in their
recorded order, including the empty drains.)

A drain is an operation whether or not it found anything, so a Block that
polls `pending` in a loop crosses the boundary once per poll and its
operations grow with compute time, not with what happened. Its transcript
does not: identical answers to the same questions are recorded as one
repeat line (spec 12, *Repeated Operations*), so the idle rounds between
two events cost one line — the reference kernel's never-parking variant
made about 2,000 operations, 500 of them empty drains, serving four short
clients, and recorded 70 lines, the same 70 however long it spun. Drain
only while there is runnable work, and park when idle all the same: then
the operations themselves are bounded by the work done — the reference
kernel made 51 drains, none empty, for 416 data reads of a connection
streaming without pause, and none at all serving 64 bursty clients. A
Block whose work never runs out checks `iso/shutdown/requested` in its
drain rounds, since a drain never carries the shutdown.

A Block that only serves requests ignores events with other ops. A Block
that needs `poll` semantics has them for free: one blocking read yields
whatever happens next. `requests/pending` returns all queued events
without blocking.

Shutdown remains the Null unblock (spec 07): a parked mailbox read
returns Null when shutdown is requested.

## Path Additions

### Identity and environment

```
/iso/self/args          # Array of argument strings (from the Assembly)
/iso/env                # Map of environment variables (from the Assembly)
/iso/env/{name}         # One variable
```

`args` and `env` are declared per-Block in the Assembly definition and
are read-only, like `/config`. They exist because the process model
expects them; new Blocks should prefer `/config`.

### Standard streams

```
/iso/stdio/stdin        # Blocking read: next line (string); null at EOF
/iso/stdio/stdout       # Write: append output
/iso/stdio/stderr       # Write: append error output
```

Stdio is line/value-oriented at this layer (bytes and the terminal are
`/iso/console`, below; see also *Byte Streams*). A string written to
`stdout` or `stderr` prints as itself; any other value prints as its
canonical JSON (keys sorted, no whitespace), so every host prints the
same bytes. Which Blocks get real stdio is a runtime/Assembly
decision; unattached Blocks read EOF and their writes go to the log.
(The reference CLI attaches the public Block of the Assembly `fw run`
runs unless its definition says `stdio: "null"`; every other Block is
unattached unless it says `stdio: host`.)
This closes the "terminal I/O is out-of-band" hole: an interactive Block
does all its I/O through its namespace.

### Console

```
/iso/console/rx/{max}             # Read: Bytes, at most max (1..=65536, canonical
                                  #   decimal); empty = EOF; absent = nothing yet.
                                  #   Never parks; consuming
/iso/console/ready                # Read: park until rx would answer;
                                  #   {readable, eof}. Watchable
/iso/console/tx                   # Write Bytes (or a string), at most 65536:
                                  #   stdout, whole, or unavailable beyond
                                  #   tx/room. Read: its description
/iso/console/tx/room              # Read: the bytes a tx write takes now;
                                  #   never parks
/iso/console/tx/ready             # Read: park until tx has room; {room}.
                                  #   Watchable
/iso/console/err                  # Write Bytes (or a string): stderr, whole,
                                  #   after earlier stdout (up to 64 KiB
                                  #   waiting). May park.
                                  #   Read: its description
/iso/console/tty                  # Read: {tty, mode, rows?, cols?}
/iso/console/tty/mode             # Read/write: "raw" | "cooked"
/iso/console/tty/size             # Read: {rows, cols, rev} (a terminal only)
/iso/console/tty/size/changed/{rev}  # Read: park until the size's revision
                                     #   differs from rev; the new size. Watchable
```

The console is stdin as bytes and the terminal, shaped like a network
connection (spec 15): a single-threaded Block arms watches on
`console/ready`, its sockets' `ready` paths and a timer, sleeps on its
mailbox, and on each wakeup reads `rx/{max}` until it answers absent —
no read but `ready` (and `size/changed/{rev}`) ever parks. A Block
running its own line discipline (a kernel with termios) sets the
terminal raw and reads bytes as typed.

- **One input.** `stdio/stdin` and `console/rx/{max}` read one queue in
  arrival order, so nothing is duplicated or reordered: a line read takes
  everything through the next newline (or what is left at EOF), a byte
  read up to `max` bytes from the front. A line read still waiting for
  its newline has taken nothing, so a byte read meanwhile takes from the
  front. The queue is bounded; the host stops reading its stdin while it
  is full, and a line longer than the queue is answered in queue-sized
  pieces. A line read splits on `\n` only: in raw mode Enter arrives as
  `\r`, so a raw Block reads bytes, not lines.
- **Shutdown ends the input.** Once a graceful shutdown is requested
  (spec 05), the Block's input ends, as at a pipe's end. Everything
  already queued is still delivered first: a line read takes the queued
  lines, then what is left (a partial line) as a last line without its
  newline; a byte read takes the queued bytes. Then the end is latched
  for the Block, for good: `stdio/stdin` answers null, `rx/{max}` empty
  and `ready` `{readable: 0, eof: true}`, whatever arrives later — input
  arriving after the end is never delivered to it (a console shared
  with other Blocks keeps it for them). A read already waiting for input
  when the request comes ends so, rather than waiting out the shutdown.
  An immediate shutdown instead fails a waiting read as `cancelled`.
- **EOF.** Input from a pipe or file ends for good at its end: every
  later read answers EOF. A terminal's EOF (Ctrl-D in cooked mode) is
  one-shot, as a terminal's `read(2)` returning 0 is: it sits in the
  queue where it was typed, the next read — a byte read's empty answer or
  a line read's end of input — consumes it, and input typed afterwards
  reads after it. Bytes typed before it on the same line are a read (or
  line) of their own. Ctrl-D pressed any number of times is that many
  EOFs (an EOF to a child, then one to the shell reading next). A
  hung-up terminal reads EOF forever, though, and a Block that reads on
  past EOF must not spin on it: a host ends a terminal's input for good
  when stdin is no longer a terminal, on a read error (`EIO`), or when
  EOFs arrive without anyone typing them — `fw` counts a 0-byte read
  that returned within 5 ms of being issued as untyped, and ends the
  input at the second such read running after an EOF (one buffered
  double press stays an EOF).
- **Output is bounded too.** Standard output is a bounded queue the host
  drains, shaped like a connection's transmit (spec 15): a `tx` write
  moves the whole chunk or answers `unavailable` (`Overloaded`) and moves
  nothing, so a slow terminal or a full pipe never parks a
  single-threaded Block. A chunk is at most 65536 bytes (the queue's
  size; beyond is `invalid_argument`, as it could never fit). `tx/room`
  is what fits now; `tx/ready` parks until something does, and a watch on
  it wakes the Block (the network's `room` and `ready/write`). Line
  writes to `stdio/stdout` share the queue and park for room in the order
  they came; while one waits, `tx` yields to it (`room` reads 0), so a
  parked line is never starved. A host without a bounded output reports a
  room that never runs out. `err` waits behind the stdout written before
  it, up to 64 KiB of it; past that (behind a stuck stdout) it goes out
  at once, ahead of the stdout still queued — out of order, but never
  lost. It may park; keep it short. `tx/room` and `tx/ready` are
  inputs (spec 12), so a replay answers the room the Block saw.
- **Who has a terminal.** Only a Block granted the host terminal
  (`stdio: host`) has one: `tty` reads `tty: true` with its size. Every
  other Block reads `{tty: false, mode: "cooked"}` and an input at EOF
  (or a runtime's scripted input). `read("/iso")` lists `console` where
  one is attached.
- **Mode.** Writing `tty/mode` anything but `"raw"` or `"cooked"` is
  `invalid_argument`; `"raw"` without a terminal is `conflict` (the
  request is well formed, the console has no raw mode), and `"cooked"`
  without one is accepted (it is already cooked). Likewise
  `size/changed/{rev}` without a terminal is `conflict`: its size never
  changes. A malformed `max` or `rev` (`0`, `01`, past the cap, not a
  number) is `invalid_argument`.
- **What raw means.** Raw is `cfmakeraw`: no input processing — Enter
  arrives as `\r` (no `ICRNL`), Ctrl-C as `0x03` and Ctrl-Z as `0x1a`
  (no `ISIG`: the host sends no signal), Ctrl-D as `0x04` (no `ICANON`,
  so no EOF), nothing is echoed; and no output processing (no `OPOST`):
  `\n` moves down without returning the carriage, so a raw Block writes
  `\r\n` itself. Output any other Block (or the host) writes meanwhile is
  unprocessed too; a host writes its own diagnostics as `\r\n` while the
  terminal is raw.
- **A shared terminal.** Blocks granted the same terminal share it.
  Each that writes `"raw"` holds it raw (once, however often it writes);
  writing `"cooked"` lets its own hold go. The terminal is raw while any
  Block holds it, and `tty/mode` reads the shared mode — so a Block's
  `"cooked"` leaves it raw while another holds it. Every write applies
  the mode the holds call for to the terminal again, whatever was
  applied before.
- **Restoration.** A Block's hold ends with its run, however it ends
  (returned, failed, shut down, panicked); the last hold ending sets the
  terminal cooked. A host restores it on its own exit, and on a panic
  that ends the host — not on one a Block's run catches. A host process
  ended by a signal restores it too: the reference CLI (`fw`, on unix)
  catches SIGHUP, SIGINT, SIGQUIT and SIGTERM — each unless it was
  started ignoring it (`nohup`, a non-interactive shell's `&`), which it
  leaves ignored. SIGHUP, SIGINT and SIGTERM request a graceful shutdown
  of the Assembly (spec 05: `shutdown/requested` reads true), and `fw`
  exits with the public Block's exit code once it ends. A repeated
  signal never escalates; only the stop timeout (`--stop-timeout`, 10 s
  by default) does, after which the Assembly is shut down immediately.
  SIGQUIT ends `fw` at once. Either way out of a signal — the forced
  stop or SIGQUIT — flushes the Blocks' output (a write a Block is still
  making included; for at most a second on SIGQUIT), cooks the terminal
  and then dies of the signal by its default action, so its parent sees
  it killed by the signal (SIGQUIT dumps core where cores are on). Only
  if it outlived that would it exit with the shell's status for the
  signal, 128 + its number. A SIGHUP may come from a terminal that
  is gone: its writes fail at once and restoring it is refused, so
  neither waits on it. The runtime itself keeps no process-wide signal
  state (size changes are polled, not taken from SIGWINCH); signals are
  the host process's to own. In raw mode no key sends one (no `ISIG`):
  they come from outside, or from the terminal hanging up.
- **Size.** `tty` reads sample the terminal's size; while a read (or
  watch) waits on `size/changed/{rev}` the host polls it. The revision
  counts the changes one live terminal has seen: it starts again at 0 in
  a new process or a seek's continuation, so it is not monotonic across
  them — `size/changed/{rev}` promises only a size whose revision
  differs from `rev`.
- **Determinism** (spec 12). `rx`, `ready` and `tty` reads (and
  `tty/mode` writes, as a network connection's `options/{key}`) are
  inputs, recorded and replayed — a replay reads console bytes from the
  transcript with no live stdin, and never touches the terminal; `tx`
  and `err` writes are effects. A watch on `ready` or
  `size/changed/{rev}` delivers its `ready` event on the mailbox like any
  other. A seek's handoff sets the live terminal to the mode the prefix
  last set, and re-arms the prefix's console watches with the rest.
- **Migrating from `iso/console/{stdin,stdout,stderr}`.** A guest
  written against that earlier shape (zaqaru's kernel) moves to
  `rx/{max}`, `tx` and `err`; there are no aliases. Its reads change
  meaning: there an absent answer was EOF, here absent is *nothing yet*
  and EOF is an empty `Bytes`. A guest that parked on `stdin` arms a
  watch on `ready` instead (or reads `ready` directly) and then reads
  `rx/{max}` until it answers absent.
- **The browser host** (`featherweight/host/browser`, `console.ts`)
  serves the same surface, the page being the terminal: it writes input
  (a write resolves once the 64 KiB queue took it), types one-shot EOFs
  or ends the input, announces resizes, is told every mode the Block
  applies, and reads the output as a stream — taking bytes only as it
  reads, so `tx/room` is the queue's free space, 64 KiB minus what the
  page has not read. A page that closes its terminal has the Block's
  output discarded, so `tx` keeps its room. A page has no terminal
  driver, so cooked mode has no line discipline unless the page runs one
  (the host ships an optional one). A Block's worker,
  parked in `Atomics.wait`, reaches the console through
  SharedArrayBuffer rings; its console watches fire into the mailbox as
  here. One console serves one Block at a time (the shared raw holds
  above have no page counterpart); a Block without one reads EOF and
  `{tty: false, mode: "cooked"}`. Recordings, replays and seeks are
  interchangeable with the reference runtime's, pinned by a shared probe.

### Time and timers

```
/iso/time/now_unix_ns   # Integer nanoseconds since the Unix epoch
/iso/time/after/{ms}    # Blocking read: parks for {ms} milliseconds
/iso/timers             # Write {"ms": N, "tag": "..."} -> timers/{id};
                        #   a {"op":"timer","tag":...} event is delivered
                        #   to the mailbox at expiry. Write Null to the
                        #   returned path to cancel (an unread event is
                        #   withdrawn: see Watches). Read: the pending
                        #   ids, each "armed: write Null to cancel" —
                        #   which `timers/{id}` reads too while pending.
```

`time/after` is synchronous sleep; `timers` is asynchronous wakeup via
the mailbox. Both are cancellable by shutdown. A timer is exactly a watch
on `iso/time/after/{ms}` (below); `timers` remains for compatibility.

### Watches

```
/iso/watches            # Write {"path": P, "tag": T} -> watches/{id};
                        #   a {"op":"ready","tag":T,"path":P} event is
                        #   delivered to the mailbox when a read of P
                        #   returns. Read: {id: {path, tag}} of the
                        #   armed watches.
/iso/watches/{id}       # Read: {path, tag}. Write Null: cancel.
```

A watch turns any parking, non-consuming read into one asynchronous
mailbox event — the Block's `poll(2)` over every store it holds, without a
`select` primitive and without a thread per wait. `P` is a path in the
Block's own namespace, and the runtime reads it **through that
namespace**: the same routing, the same grants, the same admission as a
direct read, so a watch carries exactly the authority a read would.

- **Targets.** A watch waits on a path whose own `meta` descriptor
  (below) says `blocking: true` and `consuming: false` — the store
  declares, the runtime obeys, and the path's name plays no part. For
  `iso/` paths the descriptor is the surface's own (`/iso/meta`:
  `time/after/{ms}`, `console/ready` and `console/tty/size/changed/{rev}`
  — never the consuming `console/rx/{max}` or `stdio/stdin` — and with
  `spawn` granted the proc waits and a
  child's `store`, which parks on the child's answer). For a wired or
  granted mount it is the meta lens (`docs/patterns/meta.md`) of the
  store the path finally reaches, read at `meta/<path there>` — through
  a sub-tree grant the grant's base is part of that path, so a child
  granted `services/network/tcp` as `net` has `net/conns/3/ready/read`
  described at `meta/tcp/conns/3/ready/read`. `meta` is a convention,
  not a reserved name (a key-value store may hold a key `meta`; an HTTP
  store would turn the read into a request), so a host store is asked
  only when the host opted it in as serving a lens (the reference
  runtime: `HostStore::with_meta_lens`; `fw` opts in its `$net`
  providers). Refusals happen at arm time, in this order: an unwired `P`
  is `forbidden`, as the read would be; a host store not opted in, or a
  target whose `meta` does not read as a map, is `invalid_argument`
  ("the mount declares no meta lens"); a lens that describes nothing at
  `P` is `invalid_argument` ("the target declares no meta"); a
  descriptor that does not say `blocking: true` ("does not declare it
  blocking") or says `consuming: true` ("declares it consuming") is
  `invalid_argument`. By convention stores serve readiness at `ready`
  and `ready/{interest}` paths — reads that park until some other,
  non-parking operation would succeed, and take nothing away — and
  declare them so; a `ready` path that declared itself consuming would be
  refused. A runtime may cache a mount's descriptors by the `template`
  each names (its placeholders matching any one component); the
  reference pins at most 256 per mount, and refuses an arm whose
  descriptor it cannot pin (`resource_limit`), since a seek could not
  re-arm it. The cap applies in every run, transcribed or not: an
  untranscribed run pins too, to cache. A mount's root is described by
  its `meta` itself and pinned under the empty template, so a store
  whose root parks can declare it watchable there. A seek's
  handoff re-validates each re-armed watch against the descriptor the
  recorded prefix pinned (spec 12, *Classes Declared by Stores*), never
  against the live store.
- **Peer Blocks.** A path wired to another Block is described by that
  Block: arming sends it Requests for `meta` and `meta/<rest>`, which it
  serves (and records, as inputs) like any other — the cost of letting a
  peer declare its own watch targets. A peer that cannot answer — one
  blocked waiting on the arming Block, or not yet serving its mailbox —
  holds the arm until the call's deadline, after which the arm is
  refused as "the target declares no meta" (a timed-out lens read is not
  remembered; a later arm asks again).
- **One-shot.** A watch fires at most once: when the read returns a
  value its `ready` event is delivered and the id is gone. When the read
  fails the event carries `error`; when it answers absent — the target
  names nothing, an unknown or released handle — the event carries
  `error` of type `not_found`. The read's value is discarded; the Block
  reads the store itself to act.
- **Reservation.** Arming reserves one event of the Block's mailbox
  budget (shared with signals and timers), sized for the larger outcome:
  an event whose `error` is `{type, message, retryable}` with a message
  of at most 256 bytes — a provider's longer message is truncated, and
  other error fields are dropped, so the event always fits. An
  exhausted budget refuses the arm with `unavailable` (`Overloaded`); an
  armed watch's delivery never fails or drops for lack of room.
- **Cancellation.** `write watches/{id} null` cancels (idempotent) and
  refunds the reservation. Cancel wins until the Block reads the event:
  an armed watch never fires, and one that has fired but whose event is
  still queued has the event withdrawn. An acknowledged cancel therefore
  means no event will come; only an event the Block has already read
  cannot be taken back. A seek's prefix reduction (spec 12) relies on
  this. Timers cancel the same way. Shutdown cancels every watch: nothing
  is delivered once shutdown is requested, and all of a Block's watches
  end with its run, as timers do.
- **Determinism.** The delivered event is a mailbox input, recorded like
  any other (spec 12). The background read is not separately recorded —
  its result is the event — so under replay watches fire from the
  transcript, not from live reads. Like timers, a run-driven Block's
  watches are refused under deterministic simulation (`conflict`): their
  events would arrive from waits no scheduling turn governs. A
  turn-driven Block is admitted both, fired by the scheduler at
  scheduling points (spec 16, *Turns Under Determinism*). A watch on
  `iso/time/after/{ms}` is a timer: it waits wall-clock time and never
  advances a virtual clock, except a turn-driven Block's under
  simulation, which waits for the scheduler's virtual time.

### Process control

```
/iso/proc               # Write an Assembly definition (as a Value), or
                        #   {"definition": ..., "grants": {...}}
                        #   -> proc/outstanding/{id}   (spawn)
/iso/proc/outstanding/{id}        # Read: {name, state, code?}   (status)
/iso/proc/outstanding/{id}/wait   # Blocking read: parks until terminal,
                                  #   returns {state, code?}     (wait)
/iso/proc/outstanding/{id}/store/... # Read/write: the child's public
                                  #   store (the parent's channel to it)
/iso/proc/outstanding/{id}        # Write Null: shut down and release (kill)
```

Spawn/wait/kill are the handle pattern: `wait(2)` is a blocking read of
a handle, `kill(2)` is the handle release, and a released or abandoned
handle store shuts its children down (no orphans). `/iso/proc` is
present only for Blocks whose definition grants it (`spawn: true`) — the
ability to create processes is a capability like any other. Elsewhere
every path beneath it (reads, writes and watches) is refused as
`permission_denied` (`forbidden`), as an ungranted wiring is, never
answered absent (spec 04, *Routing*).

#### Grants

A spawner may bind the child's declared imports to slices of its own
namespace:

```json
{
    "definition": { ...an Assembly definition with imports... },
    "grants": { "logger": "services/logs" }
}
```

Each grant path must resolve inside the spawner's wired namespace —
**a Block can only delegate capabilities it holds**. The Assembly stays
the root of authority: `spawn: true` is granted by the Assembly, and
spawn-time grants can only attenuate the spawner's own capabilities,
never widen them. The child sees each grant as an import store rooted at
the granted path; result paths never reveal anything above the grant.
`grants` is a map of import name to path string; any other shape (a
non-map `grants`, a grant that is not a string) is `InvalidArgument`,
never a child spawned with the import unbound. Without grants, a spawned Assembly receives only `/iso/` and its own
definition's wiring.

The same protocol, served by the runtime at its management surface,
is how Assemblies are deployed at the top level (spec 08): the system
is managed by writing to a store, not by a separate API.

### Exit codes

`write /iso/shutdown/complete {"code": N}` records an exit code
(default 0). A Block's terminal status — observable via `proc` handles
and management reads — is `{state: "stopped" | "failed", code}`.

## Unwired Paths Are Denied

Spec 03 previously distinguished unwired reads (null) from unwired
writes (error). A capability system should not leak the difference
between "nothing is there" and "you may not know": **both reads and
writes to unwired paths fail with `forbidden`.** Absence (`null`) is a
statement a wired store makes about its own contents, not something the
namespace invents.

## Error Taxonomy and errno

The protocol error types (spec 06) map onto errno for shim layers:

| Protocol error | errno |
|---|---|
| `not_found`, `no_route` | `ENOENT` |
| `forbidden` | `EACCES` |
| `unavailable` | `EAGAIN` |
| `timeout` | `ETIMEDOUT` |
| `conflict` | `EEXIST` |
| cancellation (a released handle / interrupted parked read) | `EINTR` |
| `invalid_path`, `invalid_argument` | `EINVAL` |
| `resource_limit` | `ENOSPC` (a write past a file's size cap: `EFBIG`) |
| `store_error` | `EIO` |

Cancellation-fails-reads is exactly the interrupted-syscall semantic.

## WASI Correspondence

A WASI shim (implemented separately) maps host calls onto this surface:

| WASI | Isotope |
|---|---|
| `args_get`, `environ_get` | `/iso/self/args`, `/iso/env` |
| `clock_time_get` | `/iso/time/now_unix_ns` |
| `random_get` | `/iso/random/bytes/{n}` |
| `fd_read(0)`, `fd_write(1|2)` | `/iso/stdio/*` |
| `proc_exit(code)` | `/iso/shutdown/complete {"code": N}` |
| `poll_oneoff` | the unified mailbox, with `/iso/watches` for fd readiness |
| preopens, `path_open`, `fd_*` | **wired** filesystem stores (mounts are preopens) |
| `sock_*` | **wired** network stores (the network profile, spec 15) |

## Deliberate Rejections

- **No fork.** Spawn is the primitive; there is no address-space cloning.
- **No threads.** Concurrency is composition (spec 02); a Block is
  single-threaded by definition.
- **No shared memory.** Values move by message; stores hold state.
- **No users/groups.** The namespace is the credential; caller identity
  (spec 07 open question 1) remains open but will be capability-shaped,
  not uid-shaped.

## Blocking Paths Are Declared

`read /iso/meta` returns per-path descriptors
`{readable, writable, blocking, consuming}`. The `blocking` attribute
names the paths whose reads may legitimately park (`server/requests`,
`stdio/stdin`, `time/after/{ms}`, `console/ready`,
`console/tty/size/changed/{rev}`, proc waits), so callers can set
per-operation deadlines instead of one oversized global timeout — a
wedged store should not be indistinguishable from a parked one. The
`consuming` attribute names the paths whose reads take something away,
so that a later read cannot see what this one returned: the mailbox
(`server/requests` and its `pending` drain), `stdio/stdin`,
`console/rx/{max}`, and in
granted stores things like a connection's `rx/{max}` or a listener's
`accept`. Clock and entropy reads sample afresh and are not consuming. A
path that is blocking and not consuming is what a watch can wait on —
exactly those paths, by their descriptors, wherever they live. See
`docs/patterns/meta.md`.

## Byte Streams

Bytes travel by one of two conventions, chosen by what the resource is:

- **Seekable resources** — files, and any history a reader may re-read —
  follow the byte-stream pattern (`docs/patterns/bytestream.md`): ranged
  reads at `at/{offset}/len/{n}` (matching `structfs-sys` file handles)
  with `read(2)` semantics — a read returns at least one byte or an
  empty result exactly at end-of-stream, offsets are caller-held cursors,
  and stale offsets clamp. This is what an `fd_read`/`fd_write` shim maps
  file descriptors onto. The pattern's operation words — `append`, `at`,
  `closed`, `len` — share a namespace with file names, so a POSIX name
  spelling one of them cannot be a file or directory beneath a mount
  served this way: a shim refuses it rather than let `logs/append` reach
  the store as an append to `logs` (spec 10).
- **Consuming streams** — connections, pipes, consoles — follow the
  duplex-stream pattern (`docs/patterns/duplex-stream.md`): `rx/{max}`
  takes up to `max` bytes away (empty only at EOF), `tx` sends one whole
  chunk, `ready/{read,write,both}` is readiness and `shutdown`
  half-closes; there is no offset. `structfs.binary_stream` (spec 14) is
  its parking form; the network profile (spec 15) its non-parking form,
  which a `sock_*` shim maps onto with watches for readiness.

## Open Questions

1. **Stdio as byte streams**: `/iso/console` (above) is the non-parking
   byte form, with raw mode and the terminal's size; `stdio` stays
   line-oriented. Whether the console should also take the full
   duplex-stream shape (`ready/{read,write,both}`, `shutdown`, spec 14's
   `binary_stream`, which spec 13's console provider implements) — and
   whether output should be bounded and readiness-gated like a
   connection's `tx` — is open.
2. **Assembly-level delegation control**: whether a Block's definition
   should restrict *which* of its capabilities may be re-granted
   (`spawn: {grantable: [...]}`), beyond the attenuation-only rule.
