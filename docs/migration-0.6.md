# Migrating to 0.6

This guide covers upgrading from 0.5.0 to **0.6.0** (not yet published; until
it is, depend on this repository by `path` or `git`). `namecode` is unchanged
and stays at 0.2.0. The [CHANGELOG](../CHANGELOG.md) lists every change; this
guide covers only the breaking ones, crate by crate in the CHANGELOG's order.
Only the `Cascade` change is visible to the compiler; the rest change what
reads, writes, errors and output return.

## core-store: `Cascade` is an overlay mount

`Cascade<A, B>` (a writable primary store over a fallback, with an in-memory
set of hidden fallback paths) is replaced by `Cascade<L>`: a live lower
`Reader` that is never written, under a copy-on-write `Layer` the cascade
holds. The layer records sets and deletes, and is serde-serialisable, so
deletes survive a restart (in 0.5.0 a deleted default came back when the
cascade was rebuilt).

```rust
// 0.5.0: writes went to a primary store; deletes lived in memory only.
let mut config = Cascade::new(MemoryStore::new(), defaults);
config.write(&path!("font"), Record::parsed(Value::Null))?;
let (overrides, defaults) = config.into_inner();

// 0.6.0: the layer holds sets and deletes, and persists.
let mut config = Cascade::new(defaults);
config.write(&path!("font"), Record::parsed(Value::Null))?;
let saved = serde_json::to_string(config.layer())?;
let (_layer, defaults) = config.into_parts();
let config = Cascade::with_layer(defaults, serde_json::from_str(&saved)?);
```

| 0.5.0 | 0.6.0 |
| --- | --- |
| `Cascade::new(primary, fallback)` | `Cascade::new(lower)`, or `Cascade::with_layer(lower, layer)` to restore saved edits |
| `into_inner()` → `(primary, fallback)` | `into_parts()` → `(layer, lower)` |
| Detached impls over a `DetachedShared` fallback | Wrap the cascade in `Shared` (`DetachedShared` itself stays) |

A whole-map write is opaque (keys the lower store gains beneath it later stay
hidden); a deep write is transparent (they show). To migrate a primary store
holding existing overrides, write each of its *leaf* values through the new
cascade at its path: writing a whole map would be opaque and hide the
defaults beneath it. `Layer::apply` squashes a layer onto a snapshot,
`Layer::write_to` commits it into a store, and `Cascade::revert` drops the
layer's edits beneath a path.

## json_store

| Read | 0.5.0 | 0.6.0 |
| --- | --- | --- |
| `LogStore` `entries/from/{n}`, `n > len` | empty tail, `next: len` | `Conflict` (the cursor is past the end) |

A consumer that pages a log already starts from a cursor it was given (`0` or
a previous `next`) and is unaffected.

## service

| 0.5.0 | 0.6.0 |
| --- | --- |
| `StreamReadiness` reported `eof` after a reset | `eof` stays unset after a reset; check `reset` for a torn-down receive side |
| `StreamStore` `tx`, `shutdown` read as absent | Read as their action schema |
| `OwnedTail` cursor before the retained range or past its end (`acknowledge` and reads) → `InvalidArgument` | `Conflict` (a zero-item page stays `InvalidArgument`) |
| `handles::conformance::check_handle_conventions*` did not check the `outstanding` listing | Also runs `check_listing`: a live handle is listed by a Reference that reads back, a released one is not |

A store certified with the handle conventions suite must list each live
handle in `outstanding` by a Reference that reads back (any listing shape:
`HandleStore`'s `{"items": [Reference, ...]}` or an id → Reference map)
and drop it on release.

## state

| Read or write | 0.5.0 | 0.6.0 |
| --- | --- | --- |
| A page kind the handle does not serve (`changes/{n}` on a snapshot handle, `snapshot/{n}` on a watch) | `PermissionDenied` | absent |
| An empty batch, a zero-item page | `Fault::ResourceLimit` | `Fault::Invalid` |
| `Session` controls `input`, `processed`, `presented`, `release` | `PermissionDenied` | their action schema |
| `OperationHandle` controls `cancel`, `release` | `PermissionDenied` | their action schema |
| Paths beneath `status`, and unknown paths, on a `Session` or `OperationHandle` | `PermissionDenied` | `status` navigates; unknown paths are absent |

Code matching `Fault::ResourceLimit` to detect an empty batch matches
`Fault::Invalid` instead.

## http: `HttpClientStore`

| 0.5.0 | 0.6.0 |
| --- | --- |
| Read of a non-JSON body → Null | The body's text, as a string |
| A `_N_…` path component sent as its literal spelling | Sent as the key it spells, percent-encoded (`items.json` is reached through its encoded component) |
| A component spelling no name, `.`, `..`, or a name holding a separator | `InvalidArgument` |
| A request's `authorization` header beside a default `Authorization` | Overrides it (default headers match ignoring case) |

Callers that relied on a Null read to detect a non-JSON body check for a
string instead.

## http: every executor, and `SseFramer`

| 0.5.0 | 0.6.0 |
| --- | --- |
| A request naming one header twice in different cases (`Accept` and `accept`) sent one of them, chosen by hash order | `InvalidArgument` (`Error::DuplicateHeader`); nothing is sent |
| `SseFramer::finish` dispatched an unterminated final event (or `Err(InvalidUtf8)` for a stream ending inside a BOM) | Discards it; returns no frames |

The header check lives in `HttpRequest::prepare`, so it applies to the sync
and background brokers (`write /ctx/http {...}`), `HttpClientStore` and the
streaming executor alike: spell each header once. A server that ends a
stream without a blank line after its last event loses that event; if you
need it, have the server terminate the event (or frame the trailing bytes
yourself before calling `finish`).

## sys

| 0.5.0 | 0.6.0 |
| --- | --- |
| `ProcStore::rooted(env)` served the real `proc/self/args` and `exe` (cwd was already `/`) | args `[]`, no `exe` (no host path leaks) |
| Write to a `read` fs handle | `PermissionDenied`, before any I/O |
| `at/{offset}` write to an `append` handle | `Conflict`, before any I/O (O_APPEND would silently append it) |
| A failed handle read (`ResourceLimit`, invalid UTF-8) advanced the cursor | The cursor stays where it was |
| Read of `handles/{id}/close` → `PermissionDenied` | Its action schema |

Open the handle with the mode you write with (`write` for positioned writes,
`append` for appends); use `rooted` only where cwd and arguments should not
be visible.

## net

| 0.5.0 | 0.6.0 |
| --- | --- |
| A `Policy` link matched only its exact written name | Matched by `host_key` (`DB.:5432` reaches the link `db`); linking a name replaces any equal link |
| A policy-held connection answered `Failed` (or parked while resolving) on any path beneath `ready` | Only `ready/{read,write,both}` are served; other paths beneath `ready` are `InvalidArgument` |
| An option write to a failed connection | `Conflict` |
| All of `3ff0::/12` classed as documentation | Only `3fff::/20`; wildcard and name rules admit the rest as global |
| A `{name}` template component never matched a descriptor field name | It does, except where it ends the template (`resolve/type/ready` is watchable) |
| A read of a path outside the profile (`tcp/ready/wait/100`, `tcp/conns/3/rx`, `tcp/ready/waits`, `tcp/listeners/3/accpet`) was absent | `InvalidArgument` (`structfs_net::unserved`); `meta` lists every template, and a path beneath a node no template covers (`tcp/conns/3/state`) still reads inside its value |
| A write of a path outside the profile was `NotFound` | `InvalidArgument`, as a read; `NotFound` stays for a write beneath an unknown handle, and a write to a node's field is `PermissionDenied` |
| A connection whose end of file had been read stayed on `tcp/ready` while it had read interest | It leaves the lens once `rx` answers empty; `ready/read` still answers |

Policies that relied on two links differing only in case or a trailing dot
now see one replace the other; give them distinct names.

## Featherweight: runtime

| 0.5.0 | 0.6.0 |
| --- | --- |
| Spawn `grants` that is not a map, or a non-string grant value, was ignored | `InvalidArgument`; absent or Null grants still mean none |
| `server/responses/01`, `server/cancelled/01` addressed request 1 | `InvalidArgument`; use the canonical decimal `1` |
| `iso/stdio/stdout`/`stderr` and log messages printed non-strings as Rust `Debug` (`Integer(5)`; the browser host `String(value)`) | Canonical JSON (`5`); strings print as themselves |
| A path beneath an `iso/` section the runtime does not serve (`iso/net/events`) read as absent | `NoRoute` (`no_route`, status -1) for reads, writes and watches |
| A path inside a fixed-shape `iso/` section that its `meta` templates do not spell (`iso/console/stderr`, `iso/time/never`) read as absent (a write was `PermissionDenied`) | `NoRoute` for reads, writes and watches; `env`, `timers`, `watches` and a granted `proc` still answer absent for a name they do not hold |
| A read or watch of `iso/proc` without the `proc` grant was absent | `PermissionDenied`, as its writes already were |
| `Runtime::management_store` answered a `ProcStore`: write a definition to its root, handles at `outstanding/{id}` | A `ManagementStore` (spec 16): write the definition to `instances`; handles at `instances/outstanding/{id}` (the root lists `instances` and `meta`) |
| A turn-driven Block that returned `3` (stopped) waited for its shutdown | It takes its stop hold, which holds its whole instance; `write <inst>/blocks/<b>/turn {"resume": true}` (or shutdown) releases it |
| `ImportInstancer` was `Fn(&str, &str)` (block, key) | `Fn(&ImportInstance)`, with `block`, `key` and `instance`; `instanced_host_store` still takes the two-argument closure, `instanced_host_store_in` the new one |
| `TranscriptEntry::stamp` was an `Option<u64>` | An `Option<transcript::Stamp>`: `Stamp::One(n)` for a Block with one unit (still an integer on the line), `Stamp::Units(map)` for one with several (spec 16, *Stamps on entries*) |
| `TranscriptMode::SeekStamp { provider, target, stamp, pause, to }` | It gains `unit: Option<String>`: `None` seeks the primary unit as before |
| A manifest's `turn.unit` could be any non-empty string | `time` is refused at load (`invalid_argument`): it names the runtime's built-in unit |
| A seek or `until` split diverged when an operation stamped exactly at its point followed the split | Only operations stamped below the point must precede it: every budget is met at its first stopping point (spec 16, *Declared metering*); a guest whose count-`N` work followed its stopping point changes its `replay_key` |

Guests that built grants or tokens by hand check their shape and spelling;
anything parsing a block's stdout for the `Debug` form reads JSON instead.
A guest that probed a capability by reading under `iso/` treats status -1
(`no_route` in transcripts, `not_found` in the guest SDK) as "not served".
Absent never means "not served", but it does not always mean "nothing
yet". On a served path it can also mean a name an open section does not
hold (`iso/env/X`, a `{level}` beyond the four under `iso/log`), a key a
lens node does not hold (`iso/self/interface/y`), an intermediate node
(`iso/time/after`, `iso/console/rx`), or the read of a write-only path
(`iso/stdio/stdout`). A guest that read a renamed path
(`iso/console/stderr`, now `err`) gets status -1 instead of a silent
absent; `read iso/meta` lists the paths the surface serves.

`featherweight-runtime` has default features now: `yaml`, `terminal` and
`parallel-compilation` (0.5's `default = []` built all three
unconditionally). A dependency with the defaults is unchanged. One with
`default-features = false` gets the lean set: add `features = ["yaml"]`
to keep YAML assembly definitions (without it a definition that is not a
JSON object is refused), `"terminal"` for the host terminal behind
`iso/console/tty` (without it the host console is never a tty), and
`"parallel-compilation"` for Wasmtime's parallel compilation. The runtime
no longer depends on `chrono` or `uuid`. Nothing it answers changed for any
host clock between 1677 and 2262 (seeded and virtual clocks are unaffected
everywhere); outside that range the live clock now saturates: a host clock
set before 1677 reads `iso/time/now_unix_ns` as `i64::MIN` (chrono gave
`i64::MAX`), and one past 2262 reads `iso/time/now` as
`2262-04-11T23:47:16.854Z` (chrono rendered the true date).

Deadlines in public signatures are `std::time::Instant`, not
`tokio::time::Instant`:

| 0.5.0 | 0.6.0 |
| --- | --- |
| `ExecutionPolicy::deadline: Option<tokio::time::Instant>`, `ExecutionPolicy::with_deadline(tokio::time::Instant)` | `std::time::Instant` |
| `ExecutionScope::deadline() -> tokio::time::Instant` | `-> std::time::Instant` |
| structfs-service `CallContext::deadline: Option<tokio::time::Instant>` | `Option<std::time::Instant>` |
| structfs-service `HandleCx::expires() -> Option<tokio::time::Instant>` | `Option<std::time::Instant>` |

They are on Tokio's clock: build them from `structfs_service::now()`
(Tokio's now as a `std::time::Instant`; featherweight-runtime re-exports
it as `featherweight_runtime::now`) plus a timeout, or convert a Tokio
instant with `.into_std()`. Everywhere the crates build, check or wait for
a deadline they read that same clock, so a deadline is as before: outside a
test that pauses Tokio's time it is `std::time::Instant::now()` plus the
timeout, and under one it is built, checked (`ensure_active`) and waited
for on the virtual clock, as when the types were Tokio's. A deadline built
from `std::time::Instant::now()` works anywhere time is not paused; in a
paused test that has advanced the clock it lies in the virtual past and
expires at once, so use `structfs_service::now()` there.

A synchronous embedder no longer needs Tokio: `RuntimeConfig::standalone()`
builds an executor the runtime owns, and `ManagementStore::blocking()`
drives it from plain threads; `Runtime::handle()` hands its executor to
host stores that need one (`NetworkGrant::import`).
`Runtime::shutdown_executor(timeout)` (or a drop, waiting up to 5 s)
shuts that executor down; it does not shut the instances down
gracefully, so release them first.

Recordings made before this change replay unchanged: replay answers `iso/`
operations from the transcript, so a recorded absent for an unserved path
is replayed as absent. The new answer appears only live, which includes a
`--seek` continuation past its horizon: a guest that polled an unserved
path may behave differently from the handoff on.

## Featherweight: the guest SDK and byte payloads

| 0.5.0 | 0.6.0 |
| --- | --- |
| `featherweight-guest` always depended on `serde` and `serde_json` | Both are optional, behind the default feature `codec-diagnostics` (implied by `value-codecs` and `state`); with `default-features = false` and neither feature, `HostError::codec` is always `None` and `message` keeps the codec envelope's text |
| `sdk::status::name(2)` and `name(3)` were `unknown` | `not_bytes` (`read_bytes`'s answer for a value that is not a byte string, spec 11 *Byte payloads*) and `tagged` |
| A plain-JSON block could not read or write byte strings (`random/bytes`, console `rx`/`tx`, TCP payloads): a codec error | `sdk::read_bytes`/`sdk::write_bytes` (the `structfs.read_bytes`/`write_bytes` imports) carry them as bytes, no codec |
| A `read` of a value the declared serialization cannot carry (plain JSON and bytes, a UDP datagram) failed `-9` (`unsupported_value`), the value lost | Unchanged for `read`; `read_bytes` answers it with status 3, the value in Value JSON v1 (spec 11, *Values the serialization cannot carry*): `RawRead::Tagged`, and `read_bytes_value` decodes it |
| The browser host's default (`spec12`) transcript lines rendered byte strings as arrays, which replayed as arrays | A line holding a byte string is a tagged Value JSON line; recordings made before replay their arrays as arrays |
| The browser binding answered (or threw a `RangeError` for) a transfer over 64 MiB, a stray `block_alloc` buffer, and a write's data range before its path | `GuestContractError` traps, as natively; an invalid path is answered `-7` before the data is read |

A crate that depends on the SDK with `default-features = false` and reads
`HostError::codec` enables `codec-diagnostics`. A hand-written host of the
core binding (spec 11) provides `read_bytes` and `write_bytes` beside
`read` and `write`, or guests that import them fail to instantiate; guests
that do not are unaffected: `read` answers as before. A plain-JSON guest
that reads a consuming path whose answer may hold bytes (UDP `recv`, the
mailbox) switches to `read_bytes`, or a byte-capable serialization, to
stop losing those values to `-9`.

## Featherweight: the browser host

| Before | 0.6.0 |
| --- | --- |
| `driveTurns` (a worker's or batch run's turn-driven Block) released a stop hold, or a pausing seek's landing, into one more turn at the Block's shutdown | The Block ends at its gate, `Stopped`, code 0, with no further turn and no hand-off, as natively |
| `ManagementOptions.console` was `(key) => ConsoleSide`; an idle instance waiting on its console was polled every 20 ms | `(key, wake) => ConsoleSide`; **pass `wake` to the page's console as its nudge** (`new GuestConsole(browserConsole.attach(wake), post)`), or input never wakes an idle instance (a provider ignoring `wake` still type-checks) |
| `IdleWait.polled()` said whether an idle wait had to be polled | Removed: an idle wait is never polled |
| A fork restored running from a checkpoint captured stopped went live (timers, watches, the network) only once its stop hold was released | It goes live at once, as natively; only the management hold or a held restore's holds keep it from going live |
| A checkpoint whose `providers` was not empty was refused at its restore | The network's state is restored when the Block wires the network import (`ManagementOptions.network`), in fw's envelope `{profile: "structfs.network", state}`; any other entry is refused |
| The host was imported module by module from the checkout (`./manage.ts`, `./worker-host.ts`, …) | It is the npm package `featherweight-browser-host`: import from the package root (its `index.ts`), and start workers from `featherweight-browser-host/worker` and `/net-worker`. Modules and members it does not export (`ManagementStore.archive`, `instance`, `compile`, `compilations`) are internal. `RemoteNetwork` (and `serveNetwork`) moved from `net-worker.ts` to `net-remote.ts`, so importing them starts nothing; `net-worker.ts` is now only the network worker's entry |
| `read iso/server` listed `requests` and `responses` | It lists `cancelled` and `observe` too, on both hosts |
| Under `instanceNetwork`, a fork (key `…#n`) was granted `grant(key)` with its publications; beside its original its re-bound listener read `lost`, and once the port was free it took it | Published host ports are the first instance's: a later instance publishes nothing (`published: false`, never `lost`), and `grant(key, {count})` is asked with the key without its count and told the count; its links to Blocks of its assembly reach their instances with the same count. Restore a fork the page must reach in a `ManagementStore` of its own, where it is the first instance |
| A manifest declaring any serialization but Value JSON (`application/cbor`, `application/x-flexbuffers`, anything) was spoken to as plain JSON | `application/cbor` is spoken, byte-identical to the native codec; any other serialization this host does not speak (FlexBuffers included) is refused as the manifest is read, `invalid_argument`. Declare JSON, CBOR or Value JSON (`SERIALIZATIONS`) for a Block that runs here |

## Featherweight: WASI

| 0.5.0 | 0.6.0 |
| --- | --- |
| `path_open` of a segment named `append`, `at`, `closed` or `len` was passed through as a byte-stream operation | `ENOTCAPABLE` |

These words are byte-stream operations beneath a file
(`featherweight_wasi::RESERVED_NAMES`); `logs/append` with create appended
to a new file `logs`. Rename such files or directories.

## Featherweight: `fw`

| 0.5.0 | 0.6.0 |
| --- | --- |
| `--replay` with `-p`/`--publish` or `--allow-connect` | Usage error: a replay mounts the network unmounted, so these flags have nothing to grant |
| Two blocks whose keys map to one transcript file (`a b` and `a_b`; `Web` and `web`) shared it | `Conflict` naming both blocks |
| `--allow-connect` accepted IPv4-embedding IPv6 loopback networks (`[::ffff:127.0.0.0/104]:*` and NAT64, compatible, 6to4 spellings) | Refused, like `127.0.0.0/8` |
| SIGTERM, SIGINT or SIGHUP killed `fw` at once | A graceful assembly shutdown (`iso/shutdown/requested`); repeats never escalate; `--stop-timeout SECS` (default 10) forces it; SIGQUIT still exits at once |
| A `stdio/stdin` read or `console/ready` waited on input through a shutdown request; `console/rx/{max}` answered absent | Once a graceful shutdown is requested, what is queued is still read (a partial line as a last line), then they answer EOF (`rx` empty) for good; an immediate one still fails them as `cancelled` |
| `fw run`'s public block with no `stdio` got `null` | `host`; say `"stdio": "null"` to keep it silent |
| `--seek DIR --at BLOCK@N --pause` held the instance until the run was killed | Usage error without `--control SOCKET`; with it, a client releases the pause (`fw ctl SOCKET write instances/outstanding/0/paused false`) |
| `fw restore` of a checkpoint holding a stopped block held until killed | Usage error without `--control SOCKET`; with it, a client resumes the block (`turn {"resume": true}`) |
| `fw shell` ran its demo without a management store | Through one, wired to the shell at `/ctx/manage` |
| A restore of a networked checkpoint beside `network::unmounted()` failed its Block, held or not | Held, it restores and can be inspected (the state tracked through a `replay`, listed at `<inst>/inert`); `paused false` and a `running` restore are `conflict` naming the mount (`SeekResume::goes_live`) |
| A fork in the run that took its checkpoint was refused `$net` | Served on a scope of its own, publishing nothing; so is a definition spawned again, which was refused before |
| `network::unmounted()`'s denials read `the network is not mounted while a run replays` | `the network is not mounted (a replay, or a host that only inspects checkpoints)` |

Drop the network flags from replay command lines, give blocks keys that
differ by more than case or punctuation when recording, and drop loopback
rules: loopback is always the block's own. Guests that should stop on a
signal read `iso/shutdown/requested`; scripts that relied on an instant
kill send SIGQUIT or pass a short `--stop-timeout`. Give a pausing seek
`--control SOCKET` and release it with `fw ctl` (Unix only).
