# Featherweight

A strawman [Isotope](../isotope/spec/00-overview.md) runtime: blocks are
pico-processes whose entire world is StructFS reads and writes, composed
into assemblies with capability wiring.

## Install

```sh
cargo install featherweight --version 0.6.0 --locked
fw shell
```

The [changelog](https://github.com/StructFS/structfs/blob/main/CHANGELOG.md)
lists what changed in 0.6.0, the
[0.6 migration guide](https://github.com/StructFS/structfs/blob/main/docs/migration-0.6.md)
how to upgrade from 0.5, and the
[registry status record](https://github.com/StructFS/structfs/blob/main/docs/release-status.md)
which versions are available on crates.io.

Rust 1.96+ is supported. Embedders depend on `featherweight-runtime`; core-Wasm
guests depend on `featherweight-guest`. The component-model adapter and WASI shim
are separate crates. See the
[0.6 migration guide](https://github.com/StructFS/structfs/blob/main/docs/migration-0.6.md)
and [specification matrix](https://github.com/StructFS/structfs/blob/main/isotope/RELEASE.md)
for the release line’s compatibility and support boundaries.

## Try it

```console
$ cargo run -p featherweight -- shell
featherweight isotope shell — 'help' for commands
iso> id
"block:fw-demo/shell"
iso> time
"2026-09-03T16:07:41.747Z"
iso> ls iso
capabilities
console
env
execution
log
meta
proc
random
self
server
shutdown
stdio
time
timers
watches
iso> write services/kv/greeting {"text": "hello isotope"}
-> services/kv/greeting
iso> read services/kv/greeting
{
  "text": "hello isotope"
}
iso> log warn shutting down now
[warn] shell: shutting down now
iso> exit
```

Every shell command is a store operation on the shell block's namespace.
`services/kv` is a separate block reached through the server protocol;
`iso/` is the runtime's syscall surface.

Run an assembly definition:

```console
$ cargo run -p featherweight -- run featherweight/demo.assembly.yaml
```

The public block of the assembly `fw run` runs gets the host's stdio and
terminal (`stdio: host`) unless its definition says `stdio: "null"`, so a
one-block assembly prints what it writes to `iso/stdio/stdout` or
`iso/console/tx`. Every other block defaults to `null`: input at EOF, its
output to the log. (A public block that is itself a nested assembly takes
no `stdio`; its own definition decides.)

Try `spawn {"assembly": "child", "blocks": {"kv": "builtin:kv"}, "public": "kv"}`
in the shell: spawn(2) is a write to `iso/proc`, wait(2) is a blocking
read of the returned handle, and kill(2) is a Null write to it.

The shell also has the management store `fw` runs the demo through at
`/ctx/manage` (Isotope spec 16): `read /ctx/manage/instances/self` is the
demo's own instance. Its blocks are run-driven, so pausing it is
`conflict`, but an instance of turn-driven blocks written to
`/ctx/manage/instances` can be paused, stepped, given breakpoints and
checkpointed from the prompt.

`fw --help` lists the orthogonal run flags, accepted before or after the
subcommand: `--record DIR [--record-effects]`, `--replay DIR`, `--seek DIR
[--at SEQ | --at BLOCK@N | --at BLOCK@UNIT=N [--pause]]` (transcripts;
`--record-effects` keeps effect payloads for inspection; `BLOCK@N` seeks
a turn-driven block, by its transcript key, to stamp N of its primary
unit, `BLOCK@UNIT=N` to N in another unit it declares or in `time` (its
virtual clock, under `--seed` or `--sim`) — `BLOCK` is what precedes the
last `@`, `UNIT` what precedes the first `=` after it — and `--pause`
holds its instance there until a client of `--control SOCKET` releases
it, below; without `--control` it is a usage error), `--seed N` or `--sim N`
(determinism), and `--session FILE`
(the forensic session log), plus the grants below and `--memory-limit
BYTES` (each wasm block's linear-memory limit; `512M`, `4G` accepted). A
block that declares nothing gets the limit; a block whose manifest declares
`"memory": {"max": BYTES}` gets its need when within the limit, and is
refused with a `resource_limit` error otherwise. Without the flag an
undeclared block gets 64 MiB and a declared need is admitted up to 4 GiB.
So a block that declares `memory.max` needs no flag; pass one only to
lower the ceiling, and then it must be at least the largest declared
`memory.max` (`4G` for a block declaring 4 GiB). A need above the limit is
refused rather than capped, since a guest may rely on growing to what it
declares; the error names the `--memory-limit` value that admits it.

Checkpoints (Isotope spec 16) cross processes as files. `fw run ASSEMBLY
--checkpoints DIR` runs the assembly through a management store (as
`--control` does, below), wired to
an assembly that imports `$manage`, so its turn-driven blocks can
checkpoint their own instance (`write
services/manage/instances/self/checkpoints {}`); when the run ends every
checkpoint is written to `DIR/checkpoints/<c>.json`, with its pages and
blobs under `DIR/pages` and `DIR/blobs`, and a failed capture is
reported. A run's ids continue past the highest id already in DIR (it
reads none of DIR's checkpoints), and no checkpoint file in DIR is ever
overwritten: each is written under a temporary name, synced, and
published under its own name only if nothing has it (so even two runs
exporting into one DIR at once cannot replace each other's files; a file
holding another checkpoint under an id is an error naming it). A
checkpoint file is never durable before the pages and blobs it names:
those are written straight to their own names (their names are their
hashes) and made durable together by one barrier before the first
checkpoint file is published — one `syncfs` on Linux and Android; on
macOS and other Apple platforms an `fsync` per file and directory, with
a single drive-cache flush (`F_FULLFSYNC`, the first checkpoint file's
own full sync, before its link); elsewhere a full sync per file. (On
FUSE before Linux 5.14, kernels before 5.8, or with `DIR/pages` or
`DIR/blobs` on another filesystem, `syncfs` can miss an item: a crash
then loses the checkpoint — its restore is refused — but never restores
it wrong.) A crash or a killed export can leave an item file torn under
its name: every reader refuses it by its hash, and an export reads and
verifies (in parallel) only the items its own checkpoints name, keeping
those intact and replacing torn ones; it reads none of the directory's
other items, and a torn file nothing it exports names stays a harmless
orphan. Temporary files a
killed export left are removed. A restore reads and verifies the items on
a few threads, hashing each once. `fw restore DIR ID [--accept MOUNT]`
restores checkpoint `ID` in a fresh process from nothing but that
directory (the definition and artifacts travel with it; only that
checkpoint and its items are read) and exits with the
public block's code; it reads only the items the checkpoint names, as
regular files inside DIR within their size bounds, and refuses any whose
bytes do not hash to its name. A checkpoint value has no hash of its own:
it is checked strictly, so an edited but well-formed value restores as
edited. A checkpoint directory is as trusted as an assembly file: the
checks keep a restore consistent with what was captured (each block
restored as the kind it was captured as, a module from its own artifact,
never a builtin in its place), not proof of where the directory came
from. One `fw` writes to a directory at a time: `fw run` or `fw restore`
with `--checkpoints DIR` holds an exclusive lock on `DIR/.lock` (`flock`,
on Unix) from start-up, and a second one refuses at once with exit code 2
naming DIR, so no run's checkpoints are lost to another's ids.
Names in `DIR/checkpoints` that spell no id up to `i64::MAX` are not
checkpoints and are left alone. `--verify-pages` checks each block's `written_pages` hint at every
capture, and `--checkpoint-quota BYTES` bounds what the management store
holds in memory (default 4 times `--memory-limit`, else 1 GiB: checkpoints
share the pages they have in common, so a few memories' worth holds many
checkpoints of a mostly unchanged memory). A managed
run stops on signals as any run does (below).

`fw restore DIR ID --observe [BLOCK=]PATH` (repeatable) inspects a
checkpoint instead of running it (spec 16, *Inspecting the past*): the
checkpoint is restored held, each `PATH` is read on `BLOCK`'s observation
path (the public block by default) in an unrecorded observation turn that
is rolled back, and one JSON line is printed per read — `{"path",
"value"}`, `{"path", "present": false}` when absent, or `{"path",
"error"}` (exit code 1 then). Nothing runs: the fork is shut down held,
and a held instance shut down ends at its gates (with `--record`, its
session log stays empty). An empty `PATH`, or `--checkpoints` beside
`--observe`, is a usage error (exit 2); a stopping signal ends the reads
at once, and `fw` dies of it. `fw --record DIR` also writes
`DIR/observation.jsonl`, the observation log: what observation turns did,
which no transcript or session log holds.

`fw check split ARTIFACT` checks your own turn-driven guest's split
invariance (spec 16, *The split check*; `featherweight-conformance`): it
runs the guest seeded (`--seed`, default 0): a reference whose turns end
only where the guest's own returns end them, runs under host quanta
(`--quantum`), and runs with its turns split before its last hold at
every count where it does work in each declared unit, near some of them,
at a sample and past the horizon (`--max-work`, `--near`, `--sample`,
`--point [UNIT=]N`, `--unit`), through breakpoints and through steps
(`--via`), plus close pairs and single points (`--pairs`, `--singles`),
and compares operations, stamps, checkpoints (at the horizon and one
count before the end) and ends. Counts where the guest does no work are
split only near work counts, at the sample and on the quanta's grids.
`--arg` passes arguments, `--input FILE` or `--open-input` gives it
a console, `--until [UNIT=]N` stops every run there (a guest that never
finishes needs it, and it keeps a large guest's runs short), and an
assembly definition with `--block NAME` checks one Block of an assembly.
It exits 0 when every run matches, 1 naming the first that does not (its
unit and count, the operation and what differed; a run that does not
finish in time is one), and 2 when the check cannot run. Each run re-runs
the guest and takes a full capture at each hold: budget about twice the
guest's memory, and a capture's hashing per hold. More small prime quanta
(`--quantum 89 --quantum 97 …`) widen the coverage of counts where the
guest does no work, a run each.

### Driving a run from outside: `--control`

`fw run`, `fw restore` and `fw shell` take `--control SOCKET`: the run's
management store is served on a Unix-domain socket at SOCKET, so another
process — a person at a terminal, or a debugger — drives the running
instance through the store's own paths (spec 16, *The Management
Store*). `fw ctl SOCKET read PATH` and `fw ctl SOCKET write PATH VALUE`
are the client:

```console
$ fw run counter.json --seed 3 --seek rec --at counted/c@1500 --pause \
    --control ctl.sock --checkpoints saved &
$ fw ctl ctl.sock read instances/outstanding/0/blocks       # the block names
$ fw ctl ctl.sock read instances/outstanding/0/blocks/B/turn   # held at stamp 1500
$ fw ctl ctl.sock write instances/outstanding/0/blocks/B/breakpoints '{"at": 2000}'
$ fw ctl ctl.sock write instances/outstanding/0/paused false   # release the pause
$ fw ctl ctl.sock read instances/outstanding/0/blocks/B/observe/count
$ fw ctl ctl.sock write instances/outstanding/0/checkpoints '{}'  # → saved/checkpoints/0.json
$ fw ctl ctl.sock write instances/outstanding/0/blocks/B/turn '{"resume": true}'
```

(`B` is the block's name as the `blocks` listing spells it.) A read prints
the value as one JSON line (a lossless Value JSON v1 document when plain
JSON cannot carry it, such as a page's bytes), and nothing when the path
is absent; a write takes JSON (or a Value JSON v1 document) and prints the
path it answered; a refusal prints its kind (`fw: conflict: …`) and exits
1, as does a reply that does not come within `--timeout SECS` (0 for no
limit; by default 30 s for a read, so pass 0 for a parked read such as
`…/wait`, and no limit for a write, since a capture, a step or a pause
may take long and giving up abandons it).
`fw ctl` runs nothing, so the run flags are refused with it. A checkpoint
a client takes is written to `--checkpoints DIR` before the write is
answered; one that cannot be written is still taken, but the write is
refused with the reason (the run's end tries again). The socket is
created owner-only (mode 0600), a SOCKET that already exists is refused
(exit 2: another run's, or one a run that was SIGKILLed left behind, to be
removed by hand), and it is removed when `fw` exits, a panic included. A
SOCKET too long for a socket address (103 bytes on macOS, 107 on Linux)
is refused up front. A client that shuts down only its writing after a
request (`socat`, `nc -N`) is answered; one that hangs up fully
mid-operation abandons the operation, and a request line the client
never ended with its newline is refused, not performed. The protocol is one JSON request per line, `{"op": "read", "path"}`
or `{"op": "write", "path", "value"}`, answered by one line, `{"ok":
VALUE}` (`null` when absent) or `{"error": {"kind", "message"}}`, with
values as Value JSON v1 (`featherweight::control`): a store over a
socket, not a management API.

A client can fork a checkpoint in the same run (`write instances
'{"from": {"path": "checkpoints/0"}, "start": "held"}'`), and replay it
from there to an `until` when the store has a recording to read: an `fw
run` with `--record`, `--seek` or `--replay DIR` reads that DIR, and
`--transcripts DIR` names one. `fw restore` reads only the recording
`--transcripts` names: its own `--record` is a fresh recording starting
at the restore. `replay` names transcripts by the recording's keys
(`assembly/block`; a later instance's `assembly/block#2`). A recording
the run is still writing is read as far as it has been written: a
checkpoint or an `until` past that is `conflict`, and the same restore
succeeds once the run has written that far.

```console
$ fw run units.json --seed 3 --record rec --control ctl.sock --checkpoints saved &
$ fw ctl ctl.sock write instances '{"from": {"path": "checkpoints/0"}, "start": "held",
    "replay": {"units/c": {"transcript": "units/c", "until": {"unit": "beats", "at": 4000}}}}'
$ fw restore saved 0 --seed 3 --transcripts rec --control ctl2.sock   # later: its clients' restores read rec
```

Without one, `replay` is refused (`permission_denied`). `--transcripts`
where nothing can issue a restore (no `--control`, outside `fw shell`,
for an assembly that does not import `$manage`) is a usage error.

Nothing but a management client can release a held instance, so
`--pause` without `--control` is a usage error, and so is `fw restore`
of a checkpoint taken with a block stopped (at a breakpoint, say), which
restores holding it. `--control` beside `fw restore --observe` is one too:
the inspected fork is released as soon as its reads end. Unix only: on
other platforms `--control` and `fw ctl` are usage errors; drive the
runtime's management store from an embedding there.

### Stopping

SIGTERM, SIGINT (Ctrl-C at a cooked terminal) and SIGHUP stop the
assembly gracefully, as `docker stop` does: every block reads
`iso/shutdown/requested` true (spec 05), and `fw` exits with the public
block's code — the one it writes to `iso/shutdown/complete`. Repeating the
signal never escalates (a supervisor resending SIGTERM does not turn the
stop into a kill); it only logs how long the stop has left. The deadline
does: `--stop-timeout SECS` (10 by default) after the first signal, the
assembly is stopped forcibly and `fw` dies of that signal, so shells,
`make` and `timeout` see it killed (a timeout too large for a deadline
means none). The request also ends a block's input, for good, once it
has read what was queued (a partial line as a last line): `stdio/stdin`
then answers EOF, `console/rx/{max}` empty and `console/ready` eof, so a
block waiting for a line — the demo shell at its prompt — stops at once. SIGQUIT
(`Ctrl-\`) ends `fw` at once, the escape hatch for a block that ignores
the request while parked elsewhere. Every way out flushes the blocks' output
and cooks the terminal first; a signal `fw` was started ignoring
(`nohup`, a shell's `&`) stays ignored.

```console
$ fw run app.yaml --stop-timeout 30   # give the blocks 30 s to clean up
```

`fw` does not watch its parent: a supervisor stops it by signalling `fw`
itself (its pid, or a process group it is in), and `fw` outlives a parent
that exits without doing so, as any process does (and as `nohup`, `setsid`
and `(fw run … &)` rely on). On Unix `cargo run` replaces itself with the
program it runs, so `timeout 600 cargo run -p featherweight -- run …`
signals `fw` directly; on Windows it does not, so run the built binary
there. GNU `timeout` runs its command in a process group of its own and
signals the command and that group, so an outer supervisor (another `timeout`, a
script's own group) never reaches an `fw` started under an inner one:
signal the inner `timeout`, or give each `fw` one supervisor. Bound the
graceful stop with `--stop-timeout`, and with `--control`, releasing the
instance (`fw ctl SOCKET write instances/outstanding/0 null`) ends the run
too.

### The network

An assembly that imports `$net` gets the network
([spec 15](../isotope/spec/15-network.md)), wired into the blocks that may
use it:

```yaml
imports:
  net: "structfs.network"
wiring:
  - "web:/services/network -> $net"
  - "db:/services/network -> $net"
```

The blocks share one switch, so `connect {"to": "db:5432"}` from `web`
reaches `db`; blocks granted the network start with the assembly. What the
host exposes is the command line's decision:

```sh
# web's port 80 at 127.0.0.1:8080; outbound HTTPS anywhere for every block
fw run app.yaml -p 8080:80 --allow-connect '*:443'
# block-qualified: db's 5432 on every host address
fw run app.yaml -p db=0.0.0.0:5432:5432
```

`-p/--publish [BLOCK=][ADDR:]HOST_PORT:GUEST_PORT` defaults `ADDR` to
`127.0.0.1` and `BLOCK` to the top assembly's public block; `ADDR` is an
IP address literal (`localhost` is taken as `127.0.0.1`), never a name.
`--allow-connect [BLOCK=]HOST:PORT` takes `*` for either part; `HOST` is
a name, `*.example.com` (any name beneath it, not `example.com` itself),
an address, or a CIDR network (`10.0.0.0/8:5432`, `'[fd00::/8]:*'`).
Rules admit by address class, after any name is resolved: `*` and
`*.example.com` reach only globally routable addresses; private
(`10/8`, `172.16/12`, `192.168/16`, `100.64/10`, `fc00::/7`) and
documentation ranges need a rule naming the address or a network
containing it — a name rule alone reaches only the global addresses its
name resolves to, so `--allow-connect db.internal:5432` needs
`--allow-connect 10.0.0.0/8:5432` (or the address) beside it when
`db.internal` is private; link-local, cloud metadata (`169.254.169.254`, ...),
multicast, broadcast, reserved addresses and the host's own interface
addresses only a rule naming that very address. `BLOCK` is a path from the
top assembly (`web`, or `svc/web` for a nested assembly's block), and must
be one that receives `$net`; a guest port published twice for one block,
overlapping host addresses (`127.0.0.1:8080` and `0.0.0.0:8080`, or
`localhost:8080` and `127.0.0.1:8080`), and a rule naming the host's
loopback are usage errors. With neither flag,
blocks reach only each other; a block's `127.0.0.1` (every loopback and
unspecified spelling) is its own, never the host's.

Each block's network is bounded: 64 listeners of backlog at most 32, 512
outbound connections (32 connecting at once) and 512 accepted ones,
counted apart, 64 sockets, 64 KiB per connection direction, 32 pending
name lookups, and 64 MiB of buffers in all — one budget across the
block's switch endpoint, edge and policy, kernel buffers included
(`featherweight::network::block_limits`); beyond any, the operation is
`ResourceLimit`. At most 16 closed connections per block keep flushing
unsent bytes to their peers and 4 lingering closes run at once; beyond
those, a close that would drop unsent bytes is abortive (the peer is
reset) and a lingering one drops its linger. A close with nothing unsent
is always graceful. A run makes at most 32 host lookups at
once, a block's share 32 divided by the number of networked blocks
(`network::lookup_share`), with one slot always reserved for every live
block; a restarted block shares its account by path. `linger` is at most
5 seconds, `rcvbuf` and `sndbuf` at most 4 MiB.

`--record` keeps every byte a block reads from the network (`rx`, `recv`,
`accept` answers) on its transcript, so a recording grows without bound
for as long as traffic flows: bound it operationally — record into a
size-limited filesystem or quota, keep runs short, or record only what
you mean to replay. Blocks reach each
other by name within their own assembly. A block not wired to `$net` has
no network (`PermissionDenied`); a networked block that stops releases
its listeners and published ports at once. `--replay` runs with the
network unmounted (so `-p` and `--allow-connect` are usage errors with
it); `--seek` hands off with open connections `reset`,
listeners re-bound (or `lost`), and armed watches re-armed.

Forks of a networked checkpoint made in the run that took it (through
`--control`) get the network too, each instance on its own (spec 16,
*Restoring*, *Networked forks and published ports*): its blocks reach
each other by name, never another instance's, and the observer names each
of its views by the block's key from the top assembly (`web#2`, as its
`blocks/<b>`, transcript and `--at` do). Published ports
are the first instance's: a fork publishes nothing, so its listeners stay
on its own switch scope and the original keeps its host ports. That holds
even once the original has ended and freed them, and for a definition
spawned again through the management store, which publishes nothing
rather than being refused. `--allow-connect` still applies to a fork, so
a running fork's outbound connections are new effects, as the original's
were. To reach a fork from the host, restore it in its own process (`fw
restore DIR ID -p 8080:80`), where it is the first instance.

Beside an unmounted network (`network::unmounted()`, `--replay`'s, or an
embedder that only inspects) a checkpoint holding network state restores
held, to be observed, stepped and checkpointed again; a restore's
`replay` keeps that state true (the handles the replayed stretch opens
are in the fork's checkpoints). It never goes live: the mount is listed
in `<inst>/inert`, `paused false` is `conflict` naming it (other releases
leave the fork held), and restoring it running is that `conflict`. A
step's network operations there are `permission_denied`: a guest that
treats that as fatal fails in the step.

A block may declare what it needs, so the host grants no more (a
declaration narrows, never grants):

```yaml
blocks:
  web:
    artifact: web.wasm
    network:
      expose: [80]                  # -p may publish only these
      connect: ["api.example:443"]  # and --allow-connect must admit it too
      links: {database: db}         # another name for peer `db`; no grant needed
```

With that, `-p 8080:81` is a usage error, and `--allow-connect '*:443'`
still refuses `other.example:443`. Every block name and link name of a
networked assembly is reserved at the edge: it always means a peer on the
switch, so a block named `github.com` makes `github.com` unreachable over
the edge for that assembly (refused while the block is down — it fails
closed, never reaching the host's DNS); so is a block's own name, and
names compare as a resolver compares them (`DB.` is `db`). A block or link
name a switch cannot hold is a usage error: one with `:`, `/`, `@`,
brackets, whitespace or `*`, a loopback or unspecified spelling, or an
address literal in any spelling (`10.0.0.5`, `10.0.5`, `167772165`) —
spec 15's full rule. A block reads its effective policy at
`services/network/policy` (link names, allowed patterns, its ports and
whether they are published — never a host address). The host sees what
blocks do with the network through `NetworkGrant::observer()`, a read-only
store (`endpoints/{block}/tcp/conns/{id}`, `.../totals` with byte counts);
the REPL's network mount serves the same at `observe`.

## What's implemented

- **Blocks** (native Rust or core-wasm; WIT components through the
  `featherweight-component` adapter) with the six lifecycle
  states, exit codes, lazy startup, and graceful→immediate shutdown
  escalation
- **The server protocol and the unified mailbox**: blocks serve their
  stores by reading `iso/server/requests` and writing responses; signals
  and timer deliveries arrive on the same queue (`poll` semantics with
  one primitive); callers park until the response write lands
- **The `/iso/` store** (POSIX closure, spec 09; embedding, spec 13):
  `self/{id,state,args,interface,last_error}`, `env`,
  `stdio/{stdin,stdout,stderr}`, `console` (stdin as bytes —
  `rx/{max}` never parks, `ready` is watchable — `tx`/`err` byte writes,
  and the terminal at `tty`: `mode` raw/cooked, `size`,
  `size/changed/{rev}`), `shutdown/{requested,mode,complete}`
  (with exit codes), `time/{now,now_unix_ns,monotonic,zone,after/{ms}}`,
  `timers`, `watches` (one-shot `ready` mailbox events for parking
  reads), `random/{uuid,int,bytes/{n}}`, `log/{level}`,
  `server/requests[/pending]`, `server/responses/{token}`,
  `server/cancelled/{token}`, `capabilities`, `execution/budget`, `meta`
  (which describes every path above), and `proc` (spawn/wait/kill as the
  handle pattern, granted per block via `spawn: true`)
- **Assemblies**: JSON/YAML definitions, component-wise wiring with
  bidirectional path rewriting, read-only `/config` injection, per-block
  `env`/`args`/`stdio`, imports, fail-fast/isolate failure policies, and
  nested assembly definitions (an assembly is a block — the fractal
  property), whose imports the parent binds with wires on the nesting
  block (`svc:/logger -> $logger` or `-> sibling`)
- **Management as a store**: `Runtime::management_store()` deploys,
  observes, and shuts down assemblies through the same spawn protocol (its
  `instances` collection), and holds and steps turn-driven instances
  (`instances/outstanding/{id}/paused`, `…/blocks/<b>/{turn, step}`,
  spec 16) — no separate management API; `fw --control SOCKET` serves a
  run's to other processes (`fw ctl`), and `fw shell` mounts it at
  `/ctx/manage`
- **Capability discipline**: unwired paths are denied (reads and writes
  alike); filesystem/network access is granted by wiring, never ambient
- **The network** (`structfs-net`, spec 15): `$net` as an instanced
  import — a per-assembly switch plus the host edge under a per-block
  policy; recorded by the classes its descriptors declare, replayed with
  nothing mounted, and carried across a seek handoff by a resumable mount
- **Wasm blocks**: the core runtime speaks exactly one wasm binding —
  the **core-wasm binding** (spec 11): two imports in the `structfs`
  module (plus `read_bytes`/`write_bytes`, byte strings with no codec),
  no bindgen or component tooling, plain `cargo build --target
  wasm32-unknown-unknown` output runs directly
  (`./scripts/run_wasm_block.sh` for the live demo; hand-written wat
  guests in the tests). Other bindings are **adapters** registered via
  `RuntimeConfig::register_loader`: `featherweight-component` teaches the
  runtime to run WIT component-model artifacts as blocks (the `fw` CLI
  registers it; the core has zero idea what WIT is).
  `featherweight/guest` is the Rust core-binding SDK, with the reference
  kv block behind its `reference-guest` feature and a single-threaded
  `kernel` example (a TCP server, the console and a timer on one wasm
  thread). `tests/kernel.rs` builds that example with a nested
  `cargo build --target wasm32-unknown-unknown`, so `cargo test` in a
  checkout needs `rustup target add wasm32-unknown-unknown` (the test
  fails, saying so, without it); the published crate leaves that test out;
  `featherweight/sdk/assemblyscript` is the single-file (~75-line)
  AssemblyScript SDK.
  The `manifest()` export selects the codec before the store bridge exists
  in every binding
- **Metering**: a per-run fuel cap (`Metering`) honoured by both wasm
  bindings, and engine-wide epoch interruption (10 ms by default) that
  lets immediate shutdown and deadlines stop a spinning guest
- **The browser host** (`featherweight/host/browser`): the core binding
  hosted in TypeScript with no runtime dependencies — the same `kv.wasm`
  runs resident in a Web Worker, its mailbox read parked in `Atomics.wait`.
  It grants the network profile (a port of the crate's `Switch`, with the
  page connecting to published ports) and `iso/console` (the page is the
  terminal), so the `kernel` example runs there unchanged
  (`./scripts/browser_host_test.sh` for the Node tests; `npm run build &&
  node serve.ts` in `featherweight/host/browser` for the live demo)
- **The WASI tower** (spec 10): the runtime has no WASI dependency —
  WASI is a shim over the Block ABI. `featherweight-wasi` implements the
  syscall core (args/environ/clocks/random/stdio/exit/errno, and file
  fds over preopened byte-stream mounts with a per-file size cap)
  generically over any store, as a Rust library; `tests/wasi_tower.rs`
  runs a POSIX-style native block end to end on the `/iso/` surface. The
  wasm packaging that would run stock WASI binaries (preview1 imports
  composed on at load time) is not shipped

## Strawman limits

Documented in the (historical) plan
`docs/history/plans/2026-09-03-handles-and-featherweight.md`:
no hash verification or registries, no `extends`, no restart policy, and
deadlock detection only under `Determinism::Simulation` (`fw --sim N`: the
turnstile scheduler reports call-dependency cycles; the default
OS-scheduled `Live` and `Seeded` modes have none). The shell has no out-of-band terminal channel — all of its
I/O goes through `iso/stdio`, which the `fw` CLI wires to the process
terminal. A block declaring `stdio: host` also gets the terminal itself
at `iso/console`: its bytes (`rx/{max}`, watchable `ready`), its mode
(`tty/mode`, raw or cooked) and size (`tty/size`, watchable
`tty/size/changed/{rev}`, polled every 250 ms only while a read or watch
waits on it). Raw is `cfmakeraw` (Enter reads `\r`, Ctrl-C `0x03`, and
output needs `\r\n`). Blocks sharing the terminal each hold it raw; it is
cooked again when the last hold ends — with the block's run at the
latest — and `fw` restores it on every exit, on a panic that ends the
process, and on a signal (unix). A signal it was started ignoring
(`nohup`) stays ignored; SIGKILL cannot be caught. A terminal's Ctrl-D is a
one-shot EOF; a pipe's end is final. Other blocks read a console at EOF
with no terminal.
Blocks declare their transport in
the manifest — JSON, CBOR, and FlexBuffers are supported equivalently
(`MultiCodec::standard()`); cross-format translation between blocks is
untested. The browser host speaks plain JSON or the tagged Value JSON
profile (`application/vnd.structfs.value+json;version=1`), not CBOR or
FlexBuffers.
