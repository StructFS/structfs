# featherweight-runtime

A strawman [Isotope](https://github.com/StructFS/structfs/tree/main/isotope/spec)
runtime: blocks are pico-processes whose entire world is
[StructFS](https://github.com/StructFS/structfs) reads and writes.

- **Blocks** run native Rust (`NativeBlock`) or core-binding wasm
  (`CoreWasmBlock`) against a per-block **namespace**: unwired paths are
  denied, reads and writes alike. Filesystem or network access is
  granted by wiring, never ambient.
- **`/iso/`** is the syscall surface — identity, env, time, randomness,
  stdio, logging, timers, watches, shutdown, capability discovery and the instance
  budget — served as ordinary store paths and described by `iso/meta`.
  `iso/console` is stdin as bytes plus the terminal, shaped like a
  network connection: `rx/{max}` takes up to `max` bytes without parking
  (empty is EOF, absent is nothing yet), `ready` parks until it would
  answer (so `iso/watches` can wait on it beside sockets and timers),
  `tx`/`err` write whole chunks, and `tty` reports `{tty, mode, rows?,
  cols?}` (the size only for a terminal) with `tty/mode` (raw/cooked), `tty/size` `{rows, cols, rev}` and
  a watchable `tty/size/changed/{rev}`. Line reads of `stdio/stdin` take
  from the same queue. A `Stdio` backend supplies it (`Stdio::console`):
  `HostStdio` pumps the process's stdin into a bounded queue,
  `ScriptedStdio::terminal`/`interactive` script bytes, EOF and resizes.
- **The server protocol** makes every block a store: operations routed
  to a block become `{op, path, data, respond_to}` requests read from
  `iso/server/requests`; the block's response write resolves the
  caller's parked operation.
- **Assemblies** compose blocks with capability wiring; nested assembly
  definitions instantiate recursively, the public block starts eagerly,
  everything else lazily on first access. A nested assembly's declared
  imports are bound by wires on its block (`svc:/logger -> $logger`, or
  `-> sibling`), in any declaration order, cycles included. An import
  may be instanced per block (`instanced_host_store`): each block wired
  to it gets its own store, and starts with its assembly. A mount may be
  resumable (`resumable_host_store` + `SeekResume`): a seek's prefix may
  write into it, and its provider reconciles at the handoff (how `fw`
  grants the network, spec 15).
- **Metering** governs guest execution: an optional per-run fuel cap, and
  engine-wide epoch interruption, so immediate shutdown can stop a
  spinning guest while parked store reads stay untouched.

## Starting guest code

There are exactly two supported ways to run guest code:

1. **Assemblies** — `Runtime::instantiate_async(&def, imports, base_dir)`
   (from async code) or `Runtime::instantiate` (from synchronous code; it
   blocks while it reads definition files and compiles artifacts) wires
   blocks into namespaces and starts them. Code reaches an assembly as a
   `builtin:` native block, a `.wasm` file (loaded by the built-in core-wasm
   loader or a registered adapter loader), or an artifact identifier
   registered ahead of time with `RuntimeConfig::register_core_artifact` /
   `register_artifact`. `Runtime::management_store` (whose `instances`
   collection spawns, and whose handles also hold and step turn-driven
   instances, spec 16) and a block's granted `iso/proc` are the
   store-surface form of the same call.
2. **Owned embedding** — `CoreWasmBlock::start_sync` / `start_async` run one
   prepared core-wasm artifact over a host store you own, under an explicit
   `CleanupSupervisor` and `ExecutionPolicy`, and give the host store back
   through `ExecutionOwner::join`.

Everything else (the drivers' `execute` entry point, the loaders) is an
extension point the runtime calls, not a way for an embedder to start code.

## Features and the lean set

| Feature | Default | What it adds |
|---|---|---|
| `yaml` | yes | YAML assembly definitions (`serde_norway`). Without it, `AssemblyDef::from_str` takes JSON only (text not starting with `{` is refused, naming the feature); `from_value` and the management store's `instances` take Values either way. |
| `terminal` | yes | The host terminal behind `iso/console/tty` on unix (raw mode and the window size, through `crossterm`). Without it the host console is never a tty, as off unix; scripted terminals (`ScriptedStdio::terminal`) still work. |
| `parallel-compilation` | yes | Wasmtime compiles a module's functions in parallel (`rayon`). Without it compilation is single-threaded. |
| `component-model` | no | Wasmtime's component model, for the WIT adapter (`featherweight-component`). |

`default-features = false` is the **lean set**, for a host that wants
"two imports, a mount table, nothing else": the core binding
(`core_wasm`, `add_to_linker`), `Namespace` and the `/iso` surface,
assemblies from JSON or Values, turns, units, checkpoints, observation
and the management store. Nothing is behaviourally different in it but
the three features above; the crate's whole test suite passes in it
(`scripts/quality_gates.sh` runs it), and
[`tests/applications/lean-host`](../../tests/applications/lean-host) is an
independent consumer that loads a core-wasm guest, mounts a host store,
steps turns and takes a checkpoint with nothing else.

**Synchronous and lean, tokio inside, owned by the runtime.** The entry
point for a synchronous embedder is `RuntimeConfig::standalone()` (or
`standalone_with_workers(Some(n))`): it builds a private multi-thread
Tokio runtime that the `Runtime` owns. The host then drives everything through
`ManagementStore::blocking()`, a `Reader`/`Writer` whose every operation
blocks the calling thread: spawn by writing a definition to `instances`,
step by writing `{"budget": n}` to
`instances/outstanding/<i>/blocks/<b>/step`, checkpoint by writing `{}`
to `…/checkpoints`, read the archive back. The host neither depends on
Tokio nor writes any async code (the lean-host consumer has neither).

```rust,no_run
use featherweight_runtime::{Runtime, RuntimeConfig};
use structfs_core_store::{path, Reader};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let runtime = Runtime::new(RuntimeConfig::standalone()?);
    let mut mgmt = runtime.management_store("artifacts".as_ref()).blocking();
    let instances = mgmt.read(&path!("instances"))?;
    println!("{instances:?}");
    Ok(())
}
```

A host store that needs an executor of its own (an async store, or one
that spawns tasks, such as `featherweight::network::NetworkGrant::import`'s
`$net`) takes the runtime's: `Runtime::handle()` (or
`RuntimeConfig::handle()` before the runtime exists) is the Tokio handle
its Blocks run on, the owned one for a standalone runtime. The host passes
it on and builds no Tokio runtime of its own:

```rust,ignore
let runtime = Runtime::new(RuntimeConfig::standalone()?);
let net = grant.import(runtime.handle(), &def, base_dir)?;
let assembly = runtime.instantiate(&def, HashMap::from([("network".into(), net)]), base_dir)?;
```

`Runtime::shutdown_executor(timeout)` shuts the owned executor down,
waiting at most `timeout` for its tasks; dropping the runtime does the
same with `RuntimeConfig::STANDALONE_SHUTDOWN` (5 s). Neither waits when
called from a Tokio thread. Neither is a graceful shutdown of the
instances: no Block gets an `iso/shutdown` request and no owner's cleanup
a `close`/`join`; async tasks are dropped where they stand. Blocking-pool
work still running at the deadline (a host store or native block stuck in
a call) is not cancelled: it is left to finish on its own, detached
thread. So release the instances first (a Null write to each handle), as
the lean host does.

The facade refuses what would misbehave:

- An operation from a Tokio runtime's thread (a worker or its blocking
  pool) is `conflict`: blocking there would stall the executor the
  operation needs. Use the store's detached operations there.
- A runtime built with `RuntimeConfig::new` over a current-thread executor
  is `invalid_argument` on every operation: `Handle::block_on` never
  drives such an executor's timers, so a Block's `iso/time/after`,
  deadlines and timeouts would never fire.
- Once a standalone runtime's executor has shut down, every operation is
  `cancelled`, told by a flag its shutdown sets (no cost per operation).
  Over an embedder's executor that has shut down, an operation that fails
  for it is `cancelled`: the executor is probed only when one fails.

**What remains, and why.** Tokio is not optional, only hidden. It is the
runtime's scheduler: every Block runs as a task (core wasm on Wasmtime's
async fibers, so a parked import suspends without holding a thread), host
stores and native blocks run on its blocking pool, and `iso/time/after`,
deadlines, call timeouts and the engine's epoch ticker use its timer;
`structfs-service`'s routing, owners and supervisors (its `runtime`
feature) are built on the same. The crate uses Tokio's `rt`,
`rt-multi-thread` (for `standalone`), `time`, `sync` and `macros` (for
`select!`), never I/O or networking: three crates (`tokio`,
`tokio-macros`, `pin-project-lite`). The Block is still an assembly of
one. A runtime with no Tokio at all would be a second, synchronous
implementation of spec 16's turn semantics, a single-Block driver over
`core_wasm::add_to_linker`; it is not part of 0.6.

`rand` (live `/iso/random` entropy and block ids), `tracing`, `sha2`,
`wasmparser` and `wat` stay too, as does Wasmtime with Cranelift, which is
most of the graph. `chrono` and `uuid` are gone from every build:
`iso/time/now`'s rendering and uuids are the runtime's own arithmetic,
the same text as before.

`cargo tree -p featherweight-runtime -e normal` (unique crate versions,
the runtime included): 132 before this split, 127 now with the default
features, 113 with `default-features = false`.

## Configuring a runtime

A `RuntimeConfig` holds everything a runtime is configured with — the Tokio
handle, the per-operation timeout, the shared call budget, an execution
scope, the log sink and stdio provider, metering, transcripts, determinism,
the session log, and the registered builtins, loaders and artifacts.
`Runtime::new(config)` freezes it: a running runtime cannot be reconfigured,
so every block of every assembly it instantiates sees the same settings.

```rust,no_run
use std::collections::HashMap;
use featherweight_runtime::{register_builtins, AssemblyDef, Runtime, RuntimeConfig};

# async fn demo() -> featherweight_runtime::Result<()> {
let mut config = RuntimeConfig::new(tokio::runtime::Handle::current());
register_builtins(&mut config);
let runtime = Runtime::new(config);

let def = AssemblyDef::from_str(
    r#"{"assembly": "demo", "blocks": {"kv": "builtin:kv"}, "public": "kv"}"#,
)?;
// From async code, instantiate on the blocking pool: definition files and
// wasm compilation never stall this task's executor.
let assembly = runtime
    .instantiate_async(&def, HashMap::new(), ".".as_ref())
    .await?;

use structfs_core_store::{path, Value};
assembly.write(path!("users/alice"), Value::from("hi")).await?;
assert_eq!(
    assembly.read(path!("users/alice")).await?,
    Some(Value::from("hi")),
);
// Stop the blocks and join their tasks before the runtime goes away: a
// native block left running keeps the Tokio runtime from dropping.
let report = assembly.shutdown(std::time::Duration::from_secs(5)).await;
assert!(report.complete());
# Ok(()) }
```

Dropping the last `Arc<AssemblyInstance>` without `shutdown` still requests
an immediate shutdown of its blocks, but does not wait for them: their tasks
are joined in the background under the runtime's cleanup supervisor. Call
`shutdown(timeout)` to wait and get the `ShutdownReport`.

A failed `instantiate` leaves nothing behind: blocks it already created,
nested assemblies and started blocks included, are shut down and
deregistered (`Runtime::registered_blocks()` returns to its prior value).
`instantiate_async` is cancel-safe as well: dropping its future before it
resolves shuts down whatever the instantiation produced, under the
runtime's cleanup supervisor. Definitions are validated again at
instantiation: one block wiring the same prefix twice, or wiring at or
beneath `config` when it has config, is refused.

## The wasm binding

The runtime core speaks exactly one wasm binding — the
[core-wasm binding](https://github.com/StructFS/structfs/blob/main/isotope/spec/11-core-wasm-binding.md):
two imports in the `structfs` module (`read`, `write`, plus their
byte-payload forms `read_bytes` and `write_bytes`, which carry a byte
string with no codec whatever the block declares), no bindgen or
component tooling.
Plain `cargo build --target wasm32-unknown-unknown` output runs
directly. Typed store errors cross it as the spec 11 status codes
(`protocol::ErrorKind` is the single table behind the status codes, the
server-protocol error types and the transcript/session labels).

Other artifact kinds attach as adapters through
`RuntimeConfig::register_loader` — for example `featherweight-component`
teaches the runtime to run WIT component-model artifacts as blocks.
Adapters configure, tick, limit and arm their Wasmtime engines with the
runtime's hidden `adapter` hooks (`configure_engine`, `start_ticker`,
`BlockLimiter`, `arm_store`) so metering, memory limits and cancellation
match the core binding; those hooks name Wasmtime types and are outside the
semver contract. An adapter builds on the runtime's re-exported engine,
`featherweight_runtime::adapter::wasmtime` — `featherweight-component` turns
on this crate's `component-model` feature rather than depending on Wasmtime
itself — so it always links the runtime's exact Wasmtime release. WASI is a
shim above the Block ABI (`featherweight-wasi`), never a runtime dependency.

A driver that wants the core binding with its own run loop (turns instead
of one `run()` call) does not rewrite the imports:
`core_wasm::add_to_linker` (or `add_to_linker_async`, for a block's
`Namespace`) adds `structfs.read`/`structfs.write` (and
`read_bytes`/`write_bytes`) to the driver's linker
over a `core_wasm::CoreImports` kept in its store data, with the runtime's
own checks — range validation, the 64 MiB transfer cap, `block_alloc`
delivery, typed status codes, and (when `metered`/`governed`) meter samples
and the cancellation/deadline check at every import. A driver that grants
fuel per turn reports each grant with `CoreImports::refueled`, so the meter
counts the whole run. The imports do not limit memory: the driver installs
`adapter::BlockLimiter::for_manifest(manifest, &budget, trap)` as its
store's limiter, so the block's declared `memory.max` applies as it does in
the runtime's own bindings. Like the other hooks, these name Wasmtime types.

### Turn-driven blocks

A core module may export `turn(budget: i64) -> i32` beside or instead of
`run` ([spec 16](https://github.com/StructFS/structfs/blob/main/isotope/spec/16-turns-and-checkpoints.md));
its manifest must then declare `turn.unit` (and a manifest that declares
`turn` must belong to a module that exports it — either mismatch is
`invalid_argument` at preparation). The runtime calls `turn` in a loop,
each budget the manifest's `turn.quantum` (default 1,000,000), or the
host's when `RuntimeConfig::with_turn_quantum` (`Metering::turn_quantum`)
sets one for every Block (spec 16 lets the host choose each budget): `0`
continues, `1` waits on the wake set the block wrote to `iso/turn/wake`
(watches, a deadline, and always its mailbox and a shutdown request; a
deadline already past answers at once, under `Live` as under `Seeded`, so
a guest that keeps re-arming one turns at full speed), `2`
ends the run, and `3` holds the block until a shutdown releases it. Inside
a turn no declared-blocking read waits: `/iso` waits answer absent, a host
store's blocking path is polled once (its descriptor's `expired` says what
it answers otherwise), and a blocking read of a peer is not sent. The
module's exported `turn_stamp` global is reported as the `stamp` driver
counter, in the declared unit, beside `turns`; the run's fuel limit, when
it has one, is a per-turn backstop (reported as
`ExecutionUsage::wasm_fuel_turn_backstop`, with no whole-run
`wasm_fuel_limit`). `iso/turn` (`unit`, `wake`, `woke`) is served only to
turn-driven blocks. Turn-driven blocks run only in a runtime's assemblies
(an owned execution refuses them). Under `Determinism::Simulation` each
turn begins with a fresh grant from the seeded scheduler and its
operations do not yield; an idle block's wakes (and the `iso/timers` and
`iso/watches` it is admitted, unlike a run-driven block) are evaluated at
scheduling points in block-key order, and virtual time advances on every
block's clock at once, only when no block can run. There is no host
setting for the ordinary-turn budget yet: it is always the manifest's
quantum. Adapters drive no turns.

A block may declare several units instead of one: `"turn": {"units":
{name: counter}, "primary": name}`, each counter an exported mutable
`i64` global (the primary's is `turn_stamp`), with a `turn_limit(unit,
budget)` export the runtime calls before a turn it limits in another unit
(units numbered from the primary, then by name). Every malformed
declaration is `invalid_argument` at preparation, as is a unit named
`time`: that is the runtime's own unit, the block's virtual
`iso/time/monotonic` under `Seeded` and `Simulation`. Such a block's
transcript entries and turned lines carry a stamp map, its turn lines the
`limits` it was given, its compat record its `units`; a replay, seek or
restore refuses another declaration (`RuntimeError::UnitsMismatch`). A
seek (`TranscriptMode::SeekStamp`'s `unit`), a restore's `until: {"unit":
u, "at": n}` and a `step {"budget": n, "unit": u}` work in any unit, and
`instances/outstanding/<i>/blocks/<b>/breakpoints` takes `{"at": n,
"unit"?: u}`: a breakpoint takes effect at the block's next boundary, trims
its ordinary turns, and stops it exactly there in its stop hold (`turn`
reads `hit`, and `missed` for one already passed when it took effect).

### Checkpoints

`Runtime::management_store` serves `instances`, `checkpoints`, `pages` and
`blobs` (spec 16). `write instances/outstanding/<i>/checkpoints {}` holds
the instance and captures every turn-driven block at a common boundary:
its memory as content-addressed pages (`pages/sha256_<hex>`, all-zero
pages never stored), mutable globals, `/iso` state (timers, watches,
clock, seeded sources and the clock advance not yet on its transcript),
turns, transcript cursor and resumable mounts' state; the resolved
definition and the artifacts are `blobs`. A module that exports
`written_pages` makes captures incremental (`ManagementStore::
with_verification` checks the hint), and `CoreWasmBlock::checkpointable`
says, at load, whether its checkpoints can be taken at all. `write
instances {"from": {"path": "checkpoints/<c>"}}` restores a fresh
instance — `"start": "held"` for a fork that runs nothing until released,
`"accept"` for the effects it lists, `"replay"` for blocks to continue from
their transcripts (`ManagementStore::with_transcripts`), to the end or,
with `{"transcript": name, "until": {"operations": n} | {"stamp": n} |
{"unit": u, "at": n}}`, to a point where they hand off live (held there,
in a held fork). A checkpoint holds a block's breakpoints, and a split
turn's rest as `remainder` (`{budget, limits}` when it has limits). Checkpoints,
pages and blobs read and write as plain values, so a checkpoint moves to
another store or process. A resumable mount carries its state across
through `SeekResume::export` and `import`.

### Observation

A read of `instances/outstanding/<i>/blocks/<b>/observe/<path>` is an
observation Request (spec 16, *Observation*): the block answers it in an
**observation turn** — `turn(0)` with `woke` `observe`, at its next
boundary, reading `iso/server/observe/pending` and writing the
`respond_to` it names — that no transcript or session log records
(`RuntimeConfig::with_observation_log` witnesses it apart). It is
confined: everything but `iso/turn/*`, the observation Requests and host
paths of class `observation` is `permission_denied`, memory cannot grow,
and every answer lands in the manifest's `observation_arena`
(`{"first": p, "pages": n}`). On a held instance its writes are rolled
back (from `written_pages`, or by comparing every page);
`ManagementStore::with_verification` checks that hint, and on a running
instance (a live view) checks that nothing outside the arena changed.
Only a checkpointable block is observed. A running block's boundary
serves one batch, the Requests pending as it began; one posted meanwhile
waits for the block's next turn, so viewers cannot starve it. Restore a checkpoint `"start":
"held"` and observe the fork to inspect the past; releasing the fork (or
shutting down any held instance) runs nothing: its blocks end at their
gates.

### How adapters block

A driver whose guest makes synchronous namespace calls must run that work
with `featherweight_runtime::blocking(work)`, never a bare
`tokio::task::spawn_blocking`. The helper carries the block's identity to
the blocking worker, so under `Determinism::Simulation` a call to a peer
parks through the deterministic scheduler and releases the turn; without
it, the call holds the turn while the peer can never run, and times out.
Outside simulation it is plain blocking-pool execution. The component
adapter runs every component this way (spec 13, *Blocking in adapters*).
Whichever way a block's run ends — including a driver panic — the runtime
takes it out of the simulated schedule, so the other blocks keep running.

## Execution and host providers

Core Wasm runs through Wasmtime async fibers. Mailbox waits and detached
provider calls suspend the guest without retaining a blocking worker. Fuel
yields keep the executor responsive even without a configured fuel cap;
epoch interruption controls cancellation of spinning guest code.
Native blocks use the blocking pool; blocking host stdin is read there too.

Use `async_host_store` for `DetachedStore` providers: their methods must
return promptly, and their futures perform the waiting after the provider
lock is released. `host_store` wraps synchronous providers, dispatching
operations to the blocking pool; `service_host_store` mounts a native
service. `HostStore` itself is asynchronous (`read(..).await`,
`write(..).await`), and the runtime drives every host store it owns —
imports, transcripts, the session log — without blocking a worker thread.
The synchronous `Namespace` `Reader`/`Writer` facade exists for native
blocks, which run on the blocking pool. Providers remain responsible for
their I/O cancellation and deadlines.

`HostStdio` output is asynchronous: blocks' stdout (`iso/console/tx`,
`iso/stdio/stdout`) and stderr (`iso/console/err`, `stdio/stderr`,
`StderrLog`) go through one bounded queue written by a `fw-stdout` thread.
Stderr is its own lane: it waits behind the stdout written before it while
at most 64 KiB of it is waiting; past that (behind a stuck stdout) it goes
out at once, ahead of the queued stdout — out of order, but never lost.
An embedder whose blocks write to the host's terminal calls
`console::flush_host_output(timeout)` before its process exits (and
`console::host_err` for its own diagnostics, so they keep their place);
`restore_host_terminal_on_fatal_panic` flushes too.

Core-binding transfers validate memory ranges before copying and reject
individual payloads larger than 64 MiB. This is a host transfer limit, not
a limit on guest memory or provider-side encoding allocations.

## Metering

`Metering` is per run and carries one knob: `fuel` (`Metering::with_fuel`
caps a run at that many units of Wasmtime fuel; the default counts fuel but
does not cap it). Both the core-wasm binding and the component adapter
honour it.

The copy of a module's data at instantiation is never metered by it, nor
by the manifest's fuel: Wasmtime charges one unit per byte of the data
segments it copies whenever no copy-on-write image is used (always on
macOS for a module compiled in memory; on Linux too for a segment at a
computed offset), and that cost is the platform's, not the guest's. It
runs on its own allowance, `adapter::instantiation_fuel`: what Wasmtime
copies (a merged image's span, or each segment's bytes) plus 64 units a
segment and 4096. The module's `start` function runs in the same startup
call and is the guest's work: what instantiation spends beyond the
allowance is charged to the run's fuel (or, at load, the manifest's) and
counted, so a spinning `start` stops at a cap or a turn's backstop. Where
the data is mapped rather than copied, up to the allowance of a `start`
function's work goes uncounted.

Epoch interruption is an engine concern and always on: one ticker per
engine advances the epoch (every 10 ms by default), and at each tick a
running guest checks its cancellation and deadline. There is no per-run
epoch setting — a run cannot change a shared engine's ticker, and disabling
interruption would leave a spinning guest unstoppable. Change the cadence
per engine with `CoreWasmEngine::with_epoch_interval` (any positive
interval) or `ComponentEngine::with_epoch_interval` in the adapter.

## Prepared artifacts and fresh sessions

`CoreWasmEngine::new(compile_parallelism)` creates a shared engine with one
10 ms epoch ticker, bounded compilation concurrency, up to 10,000 active
guest stores, and a 4 GiB memory ceiling. A block's manifest declares the
most linear memory it needs (`"memory": {"max": BYTES}`, spec 11 *Declared
memory*): preparation refuses a need above the ceiling, or an initial
memory above what the block is admitted, with a `resource_limit` error
naming both numbers, and each store is capped at the declared need — or at
64 MiB when the block declares none. `with_limits` configures the store
count and an explicit memory limit, which is both the ceiling for declared
needs and the grant for undeclared blocks (as the single limit was in 0.5);
`with_memory_budget` takes an `adapter::MemoryBudget` that sets the two
apart. `ExecutionPolicy::with_memory_bytes` only tightens: it lowers the
ceiling per run and caps an undeclared block's grant. Prepared stores also
allow one memory, one table (up to 100,000 elements), and one instance.
These are host policy defaults, not new binding requirements. Manifest
inspection runs under the module's initial memory plus the undeclared
grant, within the ceiling. Hosts must budget aggregate memory separately.

Call `engine.prepare(bytes).await` once for a verified artifact and retain the
returned `CoreWasmBlock` in an `Arc`. Preparation compiles once and retrieves a
fuel-bounded JSON manifest from the same module. Register that block with
`config.register_core_artifact(identifier, block)`; assembly definitions can
refer to the identifier without filesystem lookup. Each execution gets fresh
memory, globals, fuel and providers. Keep the engine's Tokio executor alive
through all its sessions: its ticker, compilations and synchronous runs use it.

`.wasm` files named in assembly definitions are loaded by the built-in loader,
which shares one engine (and one ticker) across every artifact a runtime
loads. That engine has the `CoreWasmEngine::new` defaults: at most 10,000
concurrent core-wasm runs per runtime, each with its declared memory (64 MiB
when undeclared) up to the 4 GiB ceiling (`fw --memory-limit` passes an
engine with an explicit limit instead). A block
that starts while every slot is taken waits — cancellably, within its
execution scope — until a run ends; `CoreWasmEngine::available_sessions`
shows the headroom. Pass `RuntimeConfig::with_core_engine` to choose other
limits or to share an engine (and its cap) across runtimes.

A host can share prepared artifacts across separate `Runtime` instances to
isolate request policy. `AssemblyInstance::shutdown(timeout)` works to one
deadline, `timeout` from the call, for the whole assembly tree: blocks are
asked to stop gracefully, those still running at the halfway point are
escalated to immediate shutdown, and driver tasks and provider cleanup are
joined until the deadline. Whatever has not been joined by then is reported
in the `ShutdownReport` rather than waited for — call `shutdown` again, and
keep host reservations until a report is `complete()`. `Duration::ZERO`
therefore escalates at once and joins only work that has already finished.
Noncooperative native work remains registered; inspect
`Runtime::registered_blocks()` rather than assuming it was released. Explicit
shutdown is required. Dropping a request handle alone does not close a session.
Cancellation interrupts async guest execution, including parked imports and
waiting for a store slot. Providers must make dropping their futures safe;
already-dispatched synchronous work cannot be forcibly cancelled this way.

Releasing a spawn handle (`iso/proc/outstanding/{id}` or the management
store) shuts the child assembly down on a task supervised by the runtime's
cleanup supervisor (`Runtime::cleanup_supervisor`); an unclean shutdown is
counted as a failure in its reports.

For bounded embedding, reserve the entire assembly with
`engine.reserve_session(block_count)` and bind each prepared artifact with
`artifact.in_session(reservation.clone())`. Include lazy dependencies in the
count. Admission fails before execution if the whole reservation is unavailable.
Dynamic spawning needs additional admission.

`CallBudget` limits outstanding routed calls and logical payload bytes globally
and per block; overload fails immediately. Dropping or timing out a routed call
removes its queue entry, response identity and budget charge. Separate host-only
IDs prevent quota collisions across runtimes sharing transcript identities.

`set_limits` updates retain live charges, grandfather existing work, and apply
the new ceilings to subsequent admissions. Zero closes admission. Raising a
limit permits new work immediately. Call budgets support
`global.child(tenant_limits).child(request_limits)`; give the request child to
`RuntimeConfig::with_call_budget` and retain its handle for live updates and
inspection. Every accepted call charges all ancestors, and cancellation refunds
them all. `usage()` reports current occupancy; `metrics()` reports cumulative
admitted calls/logical bytes, rejected calls, and peak occupancy. Rejections are
counted at each budget consulted, not at ancestors skipped by an earlier
rejection. These are admission measurements, not CPU, fuel consumption, or
process RSS. Fuel and execution deadlines remain configured before execution,
and guest linear-memory ceilings remain engine settings.

`RuntimeConfig::with_execution_scope` applies one absolute deadline and
cancellation token across a fresh request runtime's blocks, routed calls and
providers. An HTTP owner should cancel that scope on disconnect and retain a
cleanup task until shutdown completes.

These APIs do not account for total process RSS, compiler allocations or HTTP
connection state. Events and retained replies have separate budgets described
below. Admission limits are ceilings, not a fair-scheduling guarantee. Artifact
cache eviction and durable provider effects remain host responsibilities.

The [capacity harness](tests/capacity.rs) exercises two rounds of fresh sessions
with simultaneous provider waits and checks response correctness, memory
isolation, registration cleanup and provider release. It uses 128 sessions in
normal tests. Run the larger experiment with:

```sh
FW_CAPACITY=10000 cargo test -p featherweight-runtime --test capacity --locked --offline -- --nocapture
```

See [recorded measurements](../../docs/history/featherweight-migration-progress.md).

## Status

This is the reference strawman for the Isotope spec, not a production
OS: JSON/CBOR/FlexBuffers transports are supported at the block
boundary, but there is no hash verification, no registries, no restart
policy. Deadlock detection exists only under `Determinism::Simulation`,
where the seeded scheduler detects internal dependency cycles; it does
not bound arbitrary host I/O, and `Live`/`Seeded` runs have no deadlock
detection. The
[spec](https://github.com/StructFS/structfs/tree/main/isotope/spec) is
the contract; this crate is the working model of it.

## External embedding

Prepare code in the embedding host, then call `RuntimeConfig::register_artifact`
with an `Arc<dyn WasmBlockDriver>`. Implement `execute(DriverContext)` for
asynchronous execution; the context supplies namespace, cancellation, metering,
the execution scope, the shared call budget and the instance meter. The built-in
core driver uses the same entry point. A synchronous adapter must do its own
blocking inside `execute` — through `featherweight_runtime::blocking` (see
*How adapters block*); the runtime never bridges it.

For persistent services, keep one assembly and create an `assembly.request(...)`
owner per client. Its deadline/cancellation and local call budget do not stop
other clients. Server adapters can use `namespace.request_cancellation` to cancel
request-owned provider waits. Cancellation cannot undo committed effects.
Always call `shutdown` and inspect its `ShutdownReport` before refunding instance
reservations. One deadline covers the whole tree, including assemblies the
instance's blocks spawned through `iso/proc`; a shutdown future dropped midway
loses no task (a later call still joins and reports it). Driver panics become
terminal failures; noncooperative native code is reported as remaining work.

`AssemblyInstance::public_cell()` and `cell(name)` return a read-only
`BlockView`: identity, state, last error, exit code, declared interface,
pending counts, shutdown status and `usage()`. Lifecycle transitions, mailbox
traffic and responses belong to the runtime; nothing reachable from a view
changes the block. `usage()` reports Wasmtime fuel, current/peak
linear-memory bytes, configured execution limits and optional adapter counters
with explicit units. Core-Wasm samples at imports, epoch yields and exit;
missing measurements are absent. Joined execution has zero current memory,
while peaks and consumption remain available. These are not process RSS or
request-attributed CPU measurements. `iso/execution/budget` exposes policy
revisions and accounting read-only; `iso/capabilities` lists granted mount
prefixes. Network providers are wired outside `iso/` (`services/network`)
and configuration is injected read-only at `config`; the binary console is `iso/console` itself
(spec 09), supplied by the `Stdio` backend rather than wired.

Signals, registered timers and armed watches share a per-block event budget
(`BlockView::event_budget`), defaulting to 256 events and 1 MiB logical
payload. Timer and watch reservations last until cancellation, event
consumption, or the end of the block's run, which cancels its timers and
watches; an arm past the budget is `Overloaded`, and an armed watch's event is
never dropped.

`iso/watches` turns a parking, non-consuming read into one mailbox event:
`write iso/watches {"path": "services/network/tcp/conns/3/ready/read", "tag": t}`
answers `iso/watches/{id}`, and when that read returns the block's mailbox
delivers `{"op": "ready", "tag": t, "path": ...}` (with `error` — the spec 07
error map's `{type, message, retryable}`, the message at most 256 bytes — if it
failed, or `not_found` if the target read absent). The reservation is sized
for that bounded error. A seek's handoff re-arms the watches and timers its
prefix left armed, under the same ids. The read goes through the block's own namespace, so a
watch has exactly the authority a direct read would. A target is watchable when
its own descriptor says `blocking: true` and `consuming: false` — the `/iso`
surface's `meta` for `iso/` paths (`iso/time/after/{ms}` is a timer), the
meta lens of the store the path reaches, at `meta/<path there>`, for everything
else (only a host store opted in with `HostStore::with_meta_lens`, or another
block; an un-opted store "declares no meta lens") — whatever the
path is called; anything else is `InvalidArgument` naming the reason ("the
target declares no meta", "its meta declares it consuming", ...), and an
unwired target `PermissionDenied`. Transcripts record by each path's declared
`class` the same way: an `observation` stays off the transcript and is served
live even under replay, an `effect` write keeps its payload only with
`RuntimeConfig::with_effect_payloads`, and an `input` (or no class) is
recorded whole (spec 12, *Classes Declared by Stores*). Learned descriptors
are pinned into the transcript as class records (`op: "class"`), and a replay
classifies from those alone; a replay that ends on its own with operation
entries unconsumed fails. `read iso/watches`
lists the armed watches as `{id: {path, tag}}`; `write iso/watches/{id} null`
cancels one and refunds its reservation. Retained response payloads are
bounded until consumption; oversized responses become typed overload errors.
`AssemblyInstance::signal` returns false when the event budget is full.

The independent consumer fixture lives in `tests/embedding` in the repository.
`scripts/check-featherweight-release.sh` builds actual Cargo archives,
runs that consumer and runtime/handle tests against the extracted packages, builds
the guest SDK feature modes for wasm32, and checks documentation. It never
publishes. See Isotope spec 13 for the detailed embedding and service contracts.

## Capacity and cleanup admission

The 10,000-session capacity harness explicitly reserves 40,000 routed-call slots:
parked sessions retain both the external caller and a nested provider call. The
runtime default remains 16,384 calls; increase it explicitly for larger workloads.
The harness checks zero retained call/byte charges and complete shutdown reports.

Cleanup supervisors retain at most their configured owner capacity, reclaiming
quiescent owners when admission needs space. This avoids scanning every live owner
on each new instance. Quiescent owner records may remain visible until reclamation;
unfinished work and unacknowledged failures always retain their capacity slots.
See the [release measurements](https://github.com/StructFS/structfs/blob/main/docs/history/release-validation-2026-09-12.md)
for the workload, observed memory and timing, and limits of those observations.

## Complete HTTP lifecycle example

Run `cargo run --manifest-path tests/embedding/Cargo.toml --example cancelled_http`
from the repository root. The [example](../../tests/embedding/examples/cancelled_http.rs)
and its [implementation](../../tests/embedding/src/lifecycle.rs) reuse one prepared
module across real loopback HTTP disconnects. The external allocator returns
accepted results after cancellation; its opens go through a `HandleStore`
supervised by the request's owner, which retains them until the protocol's
`close` and `join` stop the actual producer, independently of public handle aliases.
Incomplete or failed cleanup retains the engine reservation and supervisor slot;
the example acknowledges a lost release reply only after checking actual termination.
The same guest also demonstrates a nonzero exit without a required trap diagnostic.

The HTTP exchange and allocator are deterministic fixtures. Adapt the lifecycle
ownership to your HTTP framework and external protocol. Keep the executor alive
until engine ticking and all retained cleanup are finished; a grace timeout is not
proof of resource release. The release gate runs this example against extracted
Cargo archives. See the [migration guide](../../docs/migration-0.5.md).

Assembly standard sections and block fields are strict. Unknown fields fail except
for ignored `x-` extension metadata. `config` and `failure` keys must name blocks;
per-block configuration values remain unrestricted application data. YAML and
JSON definitions parse to the same value (YAML needs the `yaml` feature, a
default).

## Recoverable prepared hosting

`CoreWasmEngine::prepare` produces reusable code. Wrap it in `Arc` and use
`start_sync` or `start_async` with an explicit `CleanupSupervisor` and
`ExecutionPolicy` (built with `ExecutionPolicy::default().with_fuel(..)`,
`with_memory_bytes`, `with_deadline`, `with_growth_failure`; build a
deadline as `featherweight_runtime::now() + timeout`, on Tokio's clock).
Join the
`ExecutionOwner` to obtain both the execution result and the original host
state. Cancellation retains accepted effects until they finish; bounded waits
leave the owner joinable. Dropped owners leave unfinished work under the
supervisor. A host panic is reported as `host_panicked` with the host returned;
a run whose blocking worker never started returns the untouched host with
`RuntimeError::ExecutionLost`. A second join fails with
`RuntimeError::AlreadyJoined`.

The prepared_hosting example measures 100 fresh sync and async runs over one
prepared module. See [0.5 migration](https://github.com/StructFS/structfs/blob/main/docs/migration-0.5.md)
(and, for the hosting model's introduction, [0.4 migration](https://github.com/StructFS/structfs/blob/main/docs/migration-0.4.md))
for policy defaults, panic/recovery limits and the retained provider interfaces.
