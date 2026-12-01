# Embedding and capability service profiles

This release adds an embedding contract alongside the core Block ABI. It does
not rename existing `iso/` paths or change the core-wasm import module.

## Three lifetimes

A prepared artifact is reusable code, identified and admitted for compilation by
the embedding host. An instance owns its namespace, execution state, memory and
provider resources. A request owns its outstanding operations, deadline and
cancellation; multiple requests may address one persistent instance.

Request cancellation removes pending correlations. Admission is refunded when
the underlying charged work ends; noninterruptible work retains its lease. It does
not terminate a shared instance, undo committed effects or interrupt unrelated
requests. A cooperative server cancels request-owned work when its response
identity is cancelled. Native adapters obtain a token through
`Namespace::request_cancellation(respond_to)`; core guests may read
`iso/server/cancelled/{token}`. The result is true for expired/unknown identities.
Servers must bound their internal work queues and observe cancellation at safe
points. CPU used by a shared interpreter is not automatically attributable to an
individual request.

Instance shutdown stops admissions, requests graceful exit, escalates, and joins
execution tasks, all within one deadline for the whole instance tree — nested
assemblies and the assemblies its Blocks spawned through `iso/proc` included
(the reference runtime escalates at half the deadline); work not joined by the
deadline is reported, not waited for. `ShutdownReport.remaining` identifies
execution work not joined, spawned assemblies' included; `ShutdownReport.providers`
reports provider owners and resources still pending cleanup. Use `complete()` for
aggregate completion, and retain the cleanup supervisor and reservations until
reconciliation. Abandoning a shutdown midway loses nothing: a later shutdown still
joins and reports every task. Blocking native code can ignore cancellation and
cannot be forcibly reclaimed. Dropping an ordinary assembly reference is not
shutdown. Assemblies the host spawned through the management store are the
host's to release.

Instantiation reads definition files and loads and compiles artifacts. A host
must not run that work on an executor thread other tasks depend on; the
reference runtime offers `Runtime::instantiate_async`, which runs it on the
blocking pool (and is what `iso/proc` spawns and the management store use), and
shuts down whatever an abandoned instantiation produced.

## Artifact adapters

Hosts prepare artifacts asynchronously using their adapter's own API and bounded
compilation resources, then register an `Arc<dyn WasmBlockDriver>` with
`RuntimeConfig::register_artifact` before the runtime is built. File-based
`ArtifactLoader` remains available.
Each `execute(DriverContext)` receives a fresh namespace, format, cancellation,
instance execution scope, shared call budget, metering policy and instance meter.
The core Wasm driver uses this same entry point. Adapters must join child tasks
and release execution resources before returning, and enforce or explicitly
reject unsupported requested limits. Rust adapters are trusted host code.

Artifact adapters implement the full execution context directly. There is no
implicit legacy bridge that discards execution policy or accounting context.

### Blocking in adapters

An adapter whose guest calls its namespace synchronously (a component-model
run, a native interpreter) must run that work off the executor **as the Block**:
in the reference runtime, through `featherweight_runtime::blocking(work)`, never a
bare `tokio::task::spawn_blocking`. The helper carries the Block's identity to
the blocking worker. Under deterministic simulation (`12-determinism.md`) the
scheduler grants one turn at a time, and a namespace call to a peer must release
the turn until the peer answers; a call made without the Block's identity looks
like host traffic, keeps the turn while it waits for a peer that can never run,
and fails at its deadline. Outside simulation the helper is plain blocking-pool
execution. Join the returned task even after cancellation: the namespace stays
owned by the work until it returns.

A Block's run may end any way — returning, failing, panicking, or its task being
dropped — and in every case the runtime removes it from the deterministic
schedule and records its outcome, so a panicking adapter cannot wedge the other
Blocks of a simulated Assembly.

Adapters install the same per-store resource limiter as the core binding
(`adapter::BlockLimiter`): the block's linear memories capped together at what
it is admitted — its declared `memory.max` within the engine's ceiling, or the
grant for a block that declares none (64 MiB by default; spec 11, *Declared
memory*) — table elements bounded, and growth past the cap trapping. A driver
that runs the core binding itself builds the limiter from the block's manifest
(`BlockLimiter::for_manifest`). The reference component adapter builds on the runtime's
re-exported Wasmtime (`featherweight_runtime::adapter::wasmtime`, with the
runtime's `component-model` feature) rather than linking its own engine release.

## Reserved runtime paths

`iso/` remains runtime-owned. Assemblies cannot shadow it.

| Path | Contract |
| --- | --- |
| `iso/self/*` | Instance identity and interface |
| `iso/shutdown/*` | Instance lifecycle |
| `iso/server/requests` | Existing event mailbox |
| `iso/server/requests/pending` | Existing nonblocking event batch |
| `iso/server/responses/{token}` | Resolve one served request |
| `iso/server/cancelled/{token}` | Read whether that request is finished/cancelled |
| `iso/execution/budget` | Read-only policy and measured usage |
| `iso/capabilities` | Read-only array of granted mount prefixes |

Capability discovery describes the namespace, not everything each provider can
do. It reveals no host paths or secrets and grants no new authority. A mount's
own `meta`/documentation describes its operations; discovery is not proof that
any particular operation will succeed. Existing time, entropy, stdio, logging,
environment and timer paths remain the compatibility profile. `proc` remains
explicitly granted, despite being under `iso/`.

Do not add runtime-specific `iso/net`, `iso/config` or filesystem branches.
Application configuration and external services are assembly grants. Suggested
mount names are `config`, `services/clock`, `services/entropy`,
`services/network`, `services/storage`, and `services/telemetry`; these names
are conventions, not reserved prefixes. The console is not a grant: it is
`iso/console` (spec 09), served to every Block.

## Capability service schemas

Stores may opt into the profiles below and declare those they implement. These
are store-level contracts, not requirements of StructFS core. Store implementations
own their consistency, durability and functional semantics; the runtime carries
operations and results while enforcing its routing and lifecycle boundaries.
Missing capabilities fail with PermissionDenied at namespace routing; a granted provider uses typed errors for
unsupported operations. No provider silently substitutes invented clock or
entropy values. Deterministic providers are explicit grants.

| Profile | Relative operations and values |
| --- | --- |
| Clock | read `realtime_ns`: Integer Unix nanoseconds; read `monotonic_ns`: Integer nanoseconds relative to a provider-defined origin; read `after/{ms}`: cancellable wait, Null on completion |
| Entropy | read `bytes/{n}`: exactly n Bytes; provider bounds n and total admission |
| Binary stream | read `rx/{max}`: Bytes, empty only at EOF; write `tx`: Bytes; readiness and half-close as below |
| Console | `iso/console` ([spec 09](09-posix-closure.md#console)): read `rx/{max}`: Bytes, empty at EOF, absent when nothing is waiting (never parks); read `ready`: park until `rx` would answer (watchable); write `tx`: at most 64 KiB of stdout, whole or `Overloaded`, with `tx/room` and watchable `tx/ready`; write `err`: stderr; `tty`: `{tty, mode, rows?, cols?}`, `mode` raw/cooked, `size`, watchable `size/changed/{rev}` |
| Telemetry | write `log/{level}`: `{msg: String, fields: Map}`; bounded delivery must reject overload explicitly |

Network connections are consuming byte streams with the binary-stream paths
(`rx/{max}`, `tx`, `shutdown`, `ready/*`) in a non-parking form: `rx` answers
absent and `tx` refuses rather than parking, and readiness is the `ready`
paths. Connections, listener creation, port publication and outbound routing
are the [network profile](15-network.md) (`structfs.network`): a granted store, not a
runtime manager, with an in-memory reference network, a per-Assembly switch,
a host edge, and policy and union combinators that compose them. Publication
and the outbound allowlist are host authority, given to the provider by the
embedder (Featherweight's `-p`/`--allow-connect`). This release does not
prescribe database transactions or durable filesystem semantics; those grants
retain their own schemas.

`structfs_service::handles::DuplexStream` implements the consuming stream profile:
`ready/read`, `ready/write` and `ready/both` park for advisory readiness; Null to
`shutdown` half-closes transmit; Null to the root releases both directions. Every
buffer has a capacity, oversized chunks fail and full buffers park writers.
Dropping pending futures transfers no bytes. See the duplex-stream pattern
(`docs/patterns/duplex-stream.md`) for ownership and teardown rules; a seekable
resource such as a file uses the ranged byte-stream pattern
(`docs/patterns/bytestream.md`) instead.

## Budgets and observations

`iso/execution/budget` is an instance view with `calls` (child-to-root budget
snapshots), `events`, `replies`, `execution`, `deadline_remaining_ms` and `units`. A budget
snapshot contains policy revision, limits and usage; call snapshots also contain
cumulative admissions/rejections and peaks. Each snapshot is atomic; a hierarchy
is sampled separately. Guests cannot write these paths to raise limits.

Call bytes are logical payload weight. Session memory is reserved capacity.
Execution memory is observed Wasm linear memory, not process RSS or compiler
memory. Fuel is Wasmtime fuel, not CPU time or emulated x86 instructions. Driver
counters name their units. Unknown measurements are absent. Core-Wasm samples at
imports, epoch yields and termination; after joined termination current memory
is zero and peak memory/fuel remain inspectable on the retained cell meter.
Policy updates retain charges; existing work is grandfathered and subsequent
admissions must fit. Fuel/deadline/memory execution-policy mutation is not implied
by admission-policy mutation.

Signals, registered timers and armed watches share a bounded per-instance event
budget. Timers and watches reserve capacity when armed and keep the reservation
until their event is consumed or they are cancelled. Caller traffic is governed by call admission. Replies retain a separate byte
charge until consumed; an oversized reply returns a typed overload error. Shutdown
never requires an extra mailbox slot. Host-provided log sinks, provider queues and
interpreter-internal queues remain separately bounded by their owners.

## Resumable execution and inspection

**Status:** [spec 16](16-turns-and-checkpoints.md) (draft) proposes this
interface: an optional `turn` export, checkpoints as values in the
management store, and inspection on a dedicated observation path, rolled
back on a held instance. Until it is
accepted and built, the paragraphs below describe this release.

This release defines no resumable-execution or checkpoint interface. An
ordinary suspended async import is not snapshot-safe; a future adapter
extension would have to document its control schema, safe points, state
version and artifact identity, and capture or explicitly reject provider state.
Live sockets cannot be reconstructed from guest memory; a seek handoff instead
resets the connections a replayed prefix opened and re-binds its listeners
where policy allows (spec 15).

Inspection is not automatically excluded from replay. An adapter may expose a
separate host-only inspection surface whose operations cannot change guest-visible
state. Application reads and writes remain in the effect transcript. Debugging
must never make arbitrary application reads replay-exempt. This release does not
provide a universal snapshot/restore or debugger ABI.


## Independently versioned application profiles

[Application capability profiles v1](14-capability-profiles.md) defines
`meta/profiles` discovery, state, operation handles, binary streams, interactive
sessions, an optional configuration-store acknowledgment convention, and fixture-only
process grants. These are ordinary granted providers, not additional `iso/`
branches or core-Wasm imports. Rust and portable guest schemas are in
`structfs_state::profiles`; reusable state is in `structfs-state`.

The [implementation and support matrix](../../docs/design/2026-09-12-application-profiles-and-fixtures.md)
records archive-built migration fixtures and platform limits.

## Recoverable host execution

An embedding implementation offering host-state recovery MUST keep execution
results separate from ownership of host state. Success, guest failure, cancellation,
and deadlines must not discard accepted effects. State may be returned only after
owned host effects finish. Waiting can time out without consuming the owner; a
later join can recover it. Dropping an owner requests cancellation and transfers
unfinished work to explicitly admitted supervision. Supervision capacity must be
reserved before dispatch, and unfinished work remains inspectable and charged.

Cancellation prevents subsequent host dispatch and interrupts guest computation.
An outstanding noninterruptible host effect may outlive the execution deadline;
cleanup is a separate wait. A noncooperative effect cannot be declared reclaimed
merely because its caller stopped waiting. Hosts keep the supervisor and executor
alive until reconciliation. Host panic must be distinguishable from a guest trap;
recovered state after a host panic may have invalid application invariants.

Reusable code is distinct from fresh instance state. Limits apply during
instantiation and execution, including guest allocations. Denied memory growth
and a guest's handling of a failed-growth return are different policy choices;
a host requesting trapping must not receive success merely because the guest
ignored failure. A driver must enforce or explicitly reject requested guarantees.
Epoch scheduling is an engine concern, not a per-request source of cross-run
cancellation. These requirements do not prescribe Tokio, Rust types, or Wasmtime.
