# System Paths

The **System Paths** are a set of services mounted at `/iso/` in every Block's
namespace. They are Isotope's equivalent to system calls.

## Design Principle

Traditional operating systems have a system call interface: numbered functions
that trap into the kernel. This interface is fixed at compile time, requires
special CPU instructions, and differs between operating systems.

Isotope has no system calls. Instead, system services are StructFS paths. This
means:

- System services use the same interface as everything else (read/write)
- The runtime can evolve without changing the interface
- Services can be mocked for testing
- The "kernel" is just a store provider

## The `/iso/` Namespace

Every Block has `/iso/` in its namespace. This prefix is reserved—Assemblies
cannot wire paths under `/iso/`.

```
/iso/
├── server/             # Server Protocol (see 07-server-protocol.md)
│   ├── requests        # Read incoming requests
│   └── requests/pending # Batch read pending requests
│
├── self/               # Block identity and state
│   ├── id              # Unique identifier
│   ├── state           # Lifecycle state (created/running/stopping/...)
│   └── interface       # Write interface declaration
│
├── shutdown/           # Lifecycle control
│   ├── requested       # Read: is shutdown requested?
│   └── complete        # Write: signal shutdown complete
│
├── time/               # Time services
│   ├── now             # Current time (ISO 8601 UTC, milliseconds, `Z`)
│   ├── monotonic       # Monotonic counter (for durations)
│   └── zone            # Current timezone
│
├── random/             # Randomness
│   ├── uuid            # Random UUID v4
│   ├── int             # Random signed 64-bit integer
│   └── bytes/{n}       # n random bytes (n <= 1 MiB)
│
├── log/                # Logging
│   ├── debug           # Write debug messages
│   ├── info            # Write info messages
│   ├── warn            # Write warnings
│   └── error           # Write errors
│
├── env/                # Environment variables (POSIX closure, see 09)
├── stdio/              # stdin/stdout/stderr (POSIX closure, see 09)
├── console/            # stdin as bytes, and the terminal (see 09)
│   ├── rx/{max}        # Read: <= max bytes; empty = EOF; absent = none yet
│   ├── ready           # Read: park until rx would answer (watchable)
│   ├── tx, err         # Write: Bytes (or a string) to stdout / stderr
│   ├── tx/room         # Read: the bytes a tx write takes now
│   ├── tx/ready        # Read: park until tx has room (watchable)
│   └── tty             # {tty, mode, rows?, cols?}; mode, size,
│                       #   size/changed/{rev} (watchable)
├── timers              # Mailbox timers (POSIX closure, see 09)
├── watches             # Mailbox watches: one-shot `ready` events (see 09)
├── meta                # Path descriptors {readable, writable, blocking,
│                       #   consuming} (see 09)
├── proc/               # Spawn/wait/kill, if granted (POSIX closure, see 09)
└── turn/               # A turn-driven Block's turns (see 16): unit, wake,
                        #   woke; `not_found` to a run-driven Block
```

The POSIX closure (`09-posix-closure.md`) specifies `env`, `self/args`,
`stdio`, `console`, `time/now_unix_ns`, `time/after/{ms}`, `timers`,
`watches`, `meta`, `proc`, and exit codes on `shutdown/complete`.
`console` is served to every Block; `read("/iso")` lists it where a
console is attached (as it lists `proc` where it is granted).

### Routing

Refusal belongs at routing. A path beneath `/iso/` whose first component
names no section the runtime serves the Block (`/iso/net/events` on a
runtime with no `net` section) is refused with `no_route` (status `-1`;
the error carries the whole path, e.g. `no route to iso/net/events`) for
reads, writes and watches alike. It is never answered absent. Absent
means "nothing yet" on a path a store serves (`console/rx/{max}` with no
input waiting), so a Block probing for a capability can tell "not here"
from "quiet". `proc` where it is not granted is refused the way an
ungranted wiring is, as `permission_denied` (`forbidden`). The sections
served are the ones `read("/iso")` lists, plus `console`, which is served
to every Block.

The same rule holds inside a section. Most sections have a fixed shape,
which `read("/iso/meta")` spells as templates: `console`, `time`,
`random`, `self`, `shutdown`, `server`, `stdio`, `log`, `execution`,
`capabilities` and `meta`. A path in one of them that is not the section,
a template, a node on the way to a template (`/iso/time/after`), a
field of the `console/tty` node or its `size`, or a path beneath a lens
node, is refused with `no_route` in the same way (`/iso/console/stderr`,
`/iso/time/never`). A read of a renamed path therefore fails rather than
reading as quiet.

A lens node is a template whose value is a container that a read neither
parks on nor takes from: `self/args`, `self/interface`, `capabilities`,
`execution/budget` and `meta`. Beneath one, the node is built and the
rest of the path looked up in it, so each key (at its one address) or
index the node holds reads back beneath it, as read consistency
requires (`/iso/self/args/0`, `/iso/self/interface/x`,
`/iso/meta/_N_timenow__ea3d`). A key it does not hold reads absent. A
path beneath a scalar template (`/iso/self/id/x`), or beneath a parking
or consuming one (`/iso/server/requests/pending/0`), is still refused. The
open sections are `env`, `timers`, `watches` and a granted `proc`. Their
children are named by data, so a name a section does not hold reads
absent (`/iso/env/UNSET`, `/iso/watches/7`). A field of `console/tty`
that is not there (`rows` with no terminal) also reads absent. A path the
surface serves but does not accept writes to is `permission_denied`.

A Block probing for a capability treats status `-1` as "not served".
Transcripts label it `no_route`; the guest SDK names it `not_found`.
Recordings made before this rule replay their recorded answers, absent
included. The rule shows only in live operations, such as those past a
seek's horizon (spec 12).

Every section listed by `read("/iso")` is itself readable as a map — none
reads absent. Where reading a child has no effect, the listing holds the
children's values, each equal to what reading beneath the section returns
(`self` → `{id, state, args, interface?, last_error?}`, `shutdown` →
`{requested, mode?}`, `env` → the variables). Where reading a child would
consume an input or park (`time`, `random`, `stdio`, `server`), the listing
holds each child's description instead (`console` holds descriptions of
`rx`, `ready`, `tx` and `err`, and its `tty` by value, equal to
`read("/iso/console/tty")`); `timers` lists the armed timer ids,
and `watches` the armed watches by value (`{id: {path, tag}}`, each equal to
`read("/iso/watches/{id}")`).

### `/iso/watches`

`write("/iso/watches", {path, tag})` arms a one-shot watch on a parking,
non-consuming path of the Block's namespace and returns `watches/{id}`;
when a read of `path` (made through the Block's own namespace) returns, a
`{"op": "ready", "tag", "path"}` event arrives on `/iso/server/requests`.
A target is watchable when its own `meta` descriptor says `blocking: true`
and `consuming: false` (`iso/time/after/{ms}` here, and the `proc` waits
where `proc` is granted; a wired store's readiness paths, by convention
`ready` and `ready/{interest}`, through its meta lens). A target is
refused as its read would be: an unwired one (or an ungranted `proc`) is
`forbidden`, one in an unserved `/iso/` section `no_route` (see
*Routing*), and anything else unwatchable `invalid_argument`. Arming reserves one mailbox event
(`unavailable` when the budget is exhausted). `write("/iso/watches/{id}",
null)` cancels. Full semantics in spec 09, *Watches*.

## Server Protocol Paths

### `/iso/server/requests`

Read to receive the next incoming Request. This is the core of the Server
Protocol—how a Block serves its public store.

```
read("/iso/server/requests") → {
    "op": "read" | "write",
    "path": "users/123",
    "data": {...},          // For writes
    "respond_to": "/iso/server/responses/abc123"
}
```

The read blocks until a request is available.

### `/iso/server/requests/pending`

Read to receive all pending requests at once:

```
read("/iso/server/requests/pending") → [
    {request1},
    {request2},
    ...
]
```

Returns an empty array if no requests are pending (non-blocking).

See `07-server-protocol.md` for complete Server Protocol details.

## Block Identity Paths

### `/iso/self/id`

The Block's unique identifier:

```
read("/iso/self/id") → "block:demo/kv"
```

The ID is `block:{key}`, where `key` is the Block's stable
assembly-scoped key — the assembly name and the Block's name within it,
joined by `/` (here, Block `kv` of assembly `demo`; a nested assembly's
Blocks extend their parent's key, e.g. `block:demo/child/kv`). Later
instantiations of the same scope in one runtime are disambiguated with
an ordinal suffix in instantiation order (`block:demo/kv#2`). Because it derives from the
assembly's shape rather
than from the run, the same Block answers the same ID on every run,
which seeded and replayed runs rely on (an ID is an input).

This ID is:
- Assigned by the runtime
- Unique within the running system (keys are unique per assembly)
- Stable for the Block's lifetime and across runs of the same assembly
- Opaque to Blocks (don't parse it)

### `/iso/self/state`

The Block's lifecycle state:

```
read("/iso/self/state") → "running"
```

Values: `created`, `starting`, `running`, `stopping`, `stopped`, `failed`

### `/iso/self/interface`

Write the Block's runtime interface declaration here at startup:

```
write("/iso/self/interface", {
    "name": "cache-service",
    "version": "1.0.0",
    "paths": {
        "/": {"read": "Service status"},
        "/{key}": {
            "read": "Get cached value",
            "write": "Set cached value"
        },
        "/invalidate": {"write": "Invalidate cache"}
    }
})
```

This is the **runtime** counterpart to the static `manifest()` export. The
static manifest is available before wiring (the runtime needs it to set up the
codec bridge). The runtime declaration here goes through the store and can
include dynamic information not known at compile time.

This enables:
- Assembly validation (do wired Blocks have compatible interfaces?)
- Documentation generation
- Tooling and IDE support

## Lifecycle Paths

### `/iso/shutdown/requested`

Check if shutdown has been requested:

```
read("/iso/shutdown/requested") → true | false
```

Blocks should periodically check this (or check after each request) to know
when to begin graceful shutdown.

### `/iso/shutdown/complete`

Signal that shutdown is complete:

```
write("/iso/shutdown/complete", {})
```

After writing this, the Block should exit its run loop. The runtime will
terminate the Block.

## Time Paths

### `/iso/time/now`

Current wall-clock time:

```
read("/iso/time/now") → "2024-01-15T10:30:00.000Z"
```

Always millisecond-precision ISO 8601 in UTC with a `Z` suffix —
exactly `YYYY-MM-DDTHH:MM:SS.mmmZ` (24 characters), never an offset
such as `+00:00` and never more or fewer fractional digits. The format
is the same for live runs (wall clock) and seeded/simulated runs (the
virtual clock, spec 12); only the source of the instant differs. For
finer resolution read `/iso/time/now_unix_ns`.

### `/iso/time/monotonic`

Monotonic counter for measuring durations:

```
start = read("/iso/time/monotonic")
// ... do work ...
end = read("/iso/time/monotonic")
duration = end - start  // Nanoseconds
```

This counter only goes forward, unaffected by wall-clock adjustments.

### `/iso/time/zone`

Current timezone:

```
read("/iso/time/zone") → "America/Los_Angeles"
```

An IANA zone name. It does not affect `time/now`, which is always UTC.
(Featherweight reports `UTC`.)

## Random Paths

### `/iso/random/uuid`

Random UUID v4:

```
read("/iso/random/uuid") → "550e8400-e29b-41d4-a716-446655440000"
```

### `/iso/random/int`

A random signed 64-bit integer (the full `i64` range, negative values
included):

```
read("/iso/random/int") → 7294619283746192837
```

Live, it is drawn from a cryptographically secure generator (the
operating system's CSPRNG or one seeded from it). Under a seeded or
simulated run it comes from the run's deterministic entropy stream
(spec 12) and is not secret.

### `/iso/random/bytes/{n}`

n random bytes:

```
read("/iso/random/bytes/16") → <16 random bytes>
```

Live, the bytes come from the same CSPRNG as `random/int`; seeded runs
use the deterministic stream. `n` is capped at 1 MiB (1048576): a larger
`n` — however many digits it has — is a `resource_limit` error, and a
non-numeric `n` is `invalid_argument`. The answer is a byte string, which
plain JSON cannot carry. A core-wasm Block takes it with `read_bytes`
(spec 11, *Byte payloads*): the bytes as they are, whatever its declared
serialization. Through an ordinary `read`, a Block declaring
`application/json` gets a codec error (`unsupported_value`; core-wasm
status `-9` with the spec 11 codec diagnostic envelope); one declaring a
format with bytes (CBOR, FlexBuffers, or the tagged Value JSON) gets them
encoded. The surface answers the read; the error comes from the binding,
when it encodes that answer in the Block's format. A transcript (spec 12)
records the surface's answer, so the read appears there as `found` with
the bytes (on a tagged line), and a replay answers the Block's read as
the live run did — the bytes to `read_bytes`, the same codec error to a
plain-JSON `read`.

`time/after/{ms}` likewise refuses a non-numeric `ms` as
`invalid_argument` (`time/after: bad duration`), and a span past
9223372036854 ms (about 292 years, the longest whose nanoseconds fit an
i64) as `invalid_argument` (`time/after: duration exceeds 9223372036854
ms`).

## Logging Paths

### `/iso/log/{level}`

Write log messages:

```
write("/iso/log/info", {
    "msg": "Request processed",
    "fields": {
        "request_id": "abc123",
        "duration_ms": 42
    }
})
```

Levels: `debug`, `info`, `warn`, `error`

Writes are fire-and-forget. The runtime handles log routing, filtering, and
aggregation. Blocks don't control where logs go.

## Comparison to Traditional Syscalls

| Traditional | Isotope |
|------------|---------|
| `getpid()` | `read /iso/self/id` |
| `time()` | `read /iso/time/now` |
| `read(fd, ...)` | `read /path/to/resource` |
| `write(fd, ...)` | `write /path/to/resource` |
| `exit(code)` | `write /iso/shutdown/complete` |

## Extension Paths

The `/iso/` namespace can be extended by runtimes. Common extensions might
include:

```
/iso/env/{var}        # Environment variables
/iso/metrics/         # Metrics emission
/iso/trace/           # Distributed tracing
/iso/limits/          # Resource quotas
/iso/debug/           # Debug introspection
```

These are not part of the core specification but demonstrate extensibility.

## Open Questions

1. **Blocking behavior**: When reading `/iso/server/requests` with no pending
   requests, how long does it block? Forever? With timeout?

2. **Shutdown interruption**: How does shutdown interrupt a blocked read on
   `/iso/server/requests`?

3. **Resource limits**: Should there be `/iso/limits/memory`, `/iso/limits/cpu`
   for Blocks to discover their quotas?

4. **Metrics emission**: Should `/iso/metrics/` be standardized for emitting
   metrics, or is that an extension?

## Embedding profiles

[Embedding and capability service profiles](13-embedding.md) specifies the new
read-only execution budget and capability discovery paths, request cancellation,
and the boundary between runtime services and assembly-granted providers. Existing
paths remain supported; new network/configuration services belong in grants.
