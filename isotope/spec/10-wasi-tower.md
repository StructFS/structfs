# The WASI Tower

Isotope does not depend on WASI. The Block ABI (below) is the only
interface a runtime provides; every WASI version is a **compatibility
layer** — a shim bound to the guest at load time — that bottoms out in
that ABI. WASI is a protocol encoded in StructFS, not a platform beside
it.

## The Block ABI

The Block ABI is a **semantic contract, not a WIT file**. Canonically:

```
// guest imports (the entire system interface)
read(path)        -> found(data) | absent | error
write(path, data) -> written(result-path) | error

// guest exports
manifest()        -> bytes    // JSON self-description, pre-wiring
run()             -> ok | error
```

where `path` is a sequence of validated byte components, `data` is
bytes in the Block's manifest-declared serialization, and `error`
carries the protocol error taxonomy (spec 06).

Properties the ABI guarantees, in every binding:

- **Byte-level, format-agnostic**: the ABI never changes when
  serialization formats do.
- **Stateless calls**: each call is complete in itself — no pending
  results, no call-ordering protocol, no host-side per-call state.
- **Capability-complete**: everything reachable is reachable through the
  namespace. There is no second interface to audit.

### Bindings

The contract is projected into per-host bindings; no binding is the
definition:

1. **Native**: the `NativeBlock` trait over a namespace store — the
   reference binding (errors flow fully typed).
2. **Core wasm** (`11-core-wasm-binding.md`): two stateless imports in
   the `structfs` module over linear memory with guest-owned result
   buffers (plus their byte-payload forms, which carry a byte string
   with no codec) — the SDK binding, the swizzle target for preview1 binaries,
   the browser binding, and the compatibility point for hand-ABI hosts.
   Statefulness (parked results, call ordering) is prohibited.
3. **Component model**: the WIT world in
   `featherweight/component/wit/world.wit`, derived from this contract —
   kept for wasip2/0.3 composition and wit-bindgen language coverage,
   not as the source of truth. Adapter-tier: a runtime core implements
   the core-wasm binding and knows nothing of WIT; component support
   plugs in as an artifact-loader adapter
   (`featherweight-component`).
4. **Wire**: network transports carrying the same operations (e.g. the
   CBOR transport lineage).

Typed errors are part of the contract; bindings that currently collapse
them to strings (the component binding's `result<_, string>`) are
lossy projections to be upgraded per-binding — a variant in WIT, a
status code + payload in the core binding.

## The Tower

One canonical shim, adapters stacked above it:

```
preview1 binary ──(official p1→p2 adapter, wasm-tools --adapt)──▶ p2
p2 binary ──────────────────────────────────────────────────────▶ p2
                                                                  │
                                        wasi-over-isotope shim (guest side)
                                                                  │
                                                       read / write (Block ABI)
                                                                  │
                                              /iso/* + wired mounts
future 0.3 (async/streams) ──▶ a thin layer over the mailbox + handle stores
```

The shim lives **in the guest** (composed/swizzled at load time), never
in the host:

- The runtime's trusted surface stays the two operations (`read`,
  `write`, and their spec 11 byte-payload forms); no WASI code or
  state in the TCB. The fd table lives in guest memory — a corrupt fd
  table harms only its own Block.
- The shim is a versioned, content-addressed artifact like any Block;
  different Blocks may carry different WASI versions, and upgrading the
  shim never touches the runtime.
- The shim compiles against `read`/`write` only, so any host offering
  the Block ABI — other runtimes, browsers — runs WASI programs with a
  small binding layer.

Loaders MAY perform the adapt/compose step at instantiation, driven by
a Block-definition field (`wasi: {version, preopens}`), so users ship
stock binaries.

> **Status (Featherweight 0.5).** The tower above is the target design.
> What ships today is only its middle: the shim core
> (`featherweight-wasi`, see *Reference Shim*), a Rust library called
> directly by native blocks. No loader performs the adapt/compose step,
> no assembly accepts a `wasi` Block-definition field, and no
> `wasi_snapshot_preview1` or preview2 import surface is offered to wasm
> guests — a stock WASI binary cannot run on Featherweight yet.

## The Syscall Mapping

| WASI | Isotope surface |
|---|---|
| `args_get`, `environ_get` | `/iso/self/args`, `/iso/env` |
| `clock_time_get` (realtime / monotonic) | `/iso/time/now_unix_ns`, `/iso/time/monotonic` |
| `random_get` | `/iso/random/bytes/{n}` |
| fd 0 / 1 / 2 | `/iso/stdio/{stdin,stdout,stderr}` |
| `proc_exit(code)` | `write /iso/shutdown/complete {"code": N}` |
| `poll_oneoff` | the mailbox; pure clock subscriptions via `/iso/time/after/{ms}` |
| preopens, `path_open`, `fd_*` | **wired** filesystem mounts + the byte-stream pattern (`docs/patterns/bytestream.md`); a preopen IS a namespace mount |
| `sock_*` | wired network stores, the handle pattern |
| rights/fdstat | derived from the meta lens (`readable`/`writable`/`blocking`) |
| unmappable (symlink semantics the store lacks, etc.) | honest `ENOTSUP` |

### errno

The protocol error taxonomy maps per spec 09: `not_found`/`no_route`→`ENOENT`,
`forbidden`→`EACCES`/`ENOTCAPABLE`, `unavailable`→`EAGAIN`,
`timeout`→`ETIMEDOUT`, `conflict`→`EEXIST`, cancellation→`EINTR`,
`invalid_path`/`invalid_argument`→`EINVAL`, a store's `resource_limit`→`ENOSPC`
(a configured limit, not a transient one: that is `unavailable`/`EAGAIN`),
codec decode limits and unmapped store errors→`EIO`.

Two file-descriptor errnos come from the shim itself rather than the
table: every file is bounded by a size cap (64 MiB by default,
configurable per shim), and a write that would end past it — or whose
offset arithmetic overflows — fails with `EFBIG` without touching the
store (a backing store's own `resource_limit` on a file write also
surfaces as `EFBIG`); a seek whose result overflows the offset range is
`EOVERFLOW`, and one whose result is negative is `EINVAL`.

Path names are the third. Each POSIX segment crosses into the namespace
through Namecode, but the byte-stream pattern's operation words
(`append`, `at`, `closed`, `len`) are plain components that the mount
reads as operations on the parent, not as children. A `path_open` whose
path has a segment equal to one of them, anywhere, is `ENOTCAPABLE`
without touching the store — as `..` above a preopen is — so a file
named `append`, `len`, `at` or `closed` cannot be created or opened
beneath a preopen.

### Blocking

Preview1's synchronous calls map directly onto parked reads on the
Block's thread; which paths may park is declared at `/iso/meta`.
Preview 0.3's async model maps onto the mailbox. Both ends of WASI's
own evolution land on existing surfaces.

## Capability Semantics

WASI's preopen/rights system is not implemented as a second capability
model; it is a **projection** of the namespace. A preopened directory is
a wired mount; a rights mask is read off the meta lens; a path the
Assembly didn't wire is `ENOTCAPABLE` — which is what WASI's own
capability story always wanted to mean.

## Reference Shim

`featherweight-wasi` implements the syscall core **natively and
generically** over any StructFS store (the fd table, errno mapping, and
the surface above), so the mapping is unit-testable against a real
Block namespace without a wasm toolchain
(`featherweight/runtime/tests/wasi_tower.rs` runs a POSIX-style native
block through it on a live runtime).

Implemented: args, environ, realtime/monotonic clocks, `random_get`,
stdio, `proc_exit`, clock-only `poll_oneoff`, and file fds
(`path_open`, `fd_read`/`fd_write`/`fd_seek`/`fd_filestat`/`fd_close`)
over preopened byte-stream mounts. Not implemented: sockets, general
`poll_oneoff`, rights/fdstat from the meta lens.

Future work, not shipped: the wasm packaging — the same core behind
`wasi_snapshot_preview1` exports, composed onto stock binaries at load
time — and the loader's compose step, to be merged from the shim lineage
(appiware's `wasi_shim`/`preview1`, whose fd table ran CPython over
StructFS).

## Costs, Accepted

- Every syscall is a boundary crossing plus a store operation; chatty
  programs pay for it. Buffered fds in the shim and ranged byte reads
  bound the damage; a cached-path fast path is the known future
  optimization.
- Conformance long-tail (fd renumbering, dirent cookies) is quarantined
  in the shim and scored by the WASI test suites.
- The compose step exists, but as a loader concern, not a user-facing
  toolchain.
