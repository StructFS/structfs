# The Core-Wasm Binding

The core-wasm binding projects the Block ABI (spec 10) onto plain
WebAssembly core modules. It is the **SDK binding**: implementable by
hand in any language that targets wasm — AssemblyScript, TinyGo, C,
Zig, Rust, hand-written wat — in a few dozen lines, with no bindgen, no
component tooling, and no canonical-ABI machinery. It is also the
binding a browser host or any non-component runtime implements.

## Imports

The host provides exactly two functions, in the import module
**`structfs`** (they are the StructFS interface; `/iso` is merely a
path prefix inside the namespace they address):

```wat
(import "structfs" "read"
  (func (param $path_ptr i32) (param $path_len i32)
        (param $ret_ptr i32) (result i32)))          ;; status

(import "structfs" "write"
  (func (param $path_ptr i32) (param $path_len i32)
        (param $data_ptr i32) (param $data_len i32)
        (param $ret_ptr i32) (result i32)))          ;; status
```

## Exports

The guest provides:

```wat
(memory (export "memory") ...)
(func (export "block_alloc") (param $len i32) (result i32))  ;; -> ptr
(func (export "manifest") (param $ret_ptr i32) (result i32)) ;; status
(func (export "run") (result i32))                           ;; exit code
;; or, or beside run (spec 16):
(func (export "turn") (param $budget i64) (result i32))      ;; turn result
```

A module exports `run`, `turn`, or both; one that exports `turn` is
driven by `turn`, and its `run` is never called.

- `block_alloc(len)` returns a pointer to `len` bytes of guest memory
  the host may write into during the current call. It is the guest's
  single obligation beyond the entry points. A buffer needs only byte
  alignment, except that **`block_alloc(8)` returns an 8-aligned
  pointer**: it is where a host places a ret record (see below). A guest
  may align every buffer to 8 (a bump allocator that rounds its cursor
  up to 8 suffices); a guest that hands out buffers in its language's
  byte-array layout aligns only 8-byte requests. Hosts rely on the
  alignment of `block_alloc(8)` alone; they copy payloads byte-wise and
  assume nothing else about a buffer. The host calls it only with
  `len > 0`. **A guest that cannot allocate traps** (aborts) rather than
  return 0: a `block_alloc` that returns 0 breaks the guest contract,
  and the host traps the call in progress (the `read` or `write` import,
  or `manifest`, which then fails) instead of writing through it.
  Addresses are unsigned: an `i32` above 2 GiB is read as a `u32`.
- `manifest` fills the ret record it is passed with `{ptr, len}` of the
  JSON manifest bytes (spec 01) and returns status 0. The guest fills
  this record itself, pointing at bytes in its own memory (static bytes
  are fine); the host calls no `block_alloc` for the manifest payload and
  copies it out before making any other call.
- `run` is the block's main; its return value is the exit code used
  only if the block did not write `iso/shutdown/complete` (which takes
  precedence, as for every binding).
- `turn(budget)` is the entry point of a turn-driven Block, called by the
  runtime in bounded turns in place of `run` (spec 16,
  `16-turns-and-checkpoints.md`, *Turns*); its manifest declares
  `turn.unit`, and it may export `turn_stamp`. A Block that declares
  several units (`turn.units`) exports each unit's counter, and
  `turn_limit(unit, budget)`, which limits the next turn in any of them
  (`turn`'s budget stays in the primary unit).

## The ret record

`ret_ptr` names 8 bytes of guest memory, 4-aligned, little-endian:

```
offset 0: u32 ptr    offset 4: u32 len
```

Who provides the record, and who fills it, depends on the call:

- **`read` and `write`** (imports): the guest provides the record. The
  host fills it by calling `block_alloc(len)`, copying the payload, and
  storing `{ptr, len}`; an empty payload stores `{0, 0}` without calling
  `block_alloc`. Ownership of the buffer passes to the guest; the host
  retains no pointers after the call returns.
- **`manifest`** (export): the host provides the record, taking its 8
  bytes from `block_alloc(8)` (8-aligned, so 4-aligned as a record
  must be); the guest fills it. The record and the bytes it points at
  stay the guest's; the host neither frees nor reuses them, so a host
  that goes on to run the same instance leaves those 8 bytes allocated.

What the payload is depends on the status:

| status | ret payload |
|---|---|
| `0` (read) | the data bytes, in the block's declared serialization |
| `0` (write) | the result path, UTF-8, in the caller's namespace |
| `0` (manifest) | the manifest JSON bytes, placed by the guest |
| `1` (absent) | none — ret is zeroed |
| `< 0` (error) | a UTF-8 diagnostic message |

## Status codes

`0` success, `1` absent (reads only). Errors are negative, carrying the
protocol error taxonomy (spec 06) — the typed contract survives this
binding natively:

| status | meaning | errno analogue |
|---|---|---|
| `-1` | not found (operations requiring existence), or no route | `ENOENT` |
| `-2` | permission denied / not wired | `ENOTCAPABLE` |
| `-3` | conflict | `EEXIST` |
| `-4` | overloaded / unavailable | `EAGAIN` |
| `-5` | deadline exceeded | `ETIMEDOUT` |
| `-6` | cancelled (interrupted parked read) | `EINTR` |
| `-7` | invalid path | `EINVAL` |
| `-8` | resource limit | `ENOSPC` (a codec's decode limit: `EIO`) |
| `-9` | other store/codec error | `EIO` |
| `-10` | invalid argument (the request is malformed independent of store state) | `EINVAL` |

Guests must treat any negative status they do not recognize as an error;
`-10` was added after `-1`…`-9`, and a guest written against the shorter
table sees it as an unknown error with a readable diagnostic.

## Path encoding

Paths cross as plain UTF-8 joined strings (`services/kv/users/alice`).
This is lossless **because of the path grammar**: components are UAX#31
identifiers or numerics and can never contain `/`, so joining is
unambiguous. The host validates on entry; a malformed path is status
`-7`. (Raw LL byte components outside the validated grammar are not
representable in this binding; nothing above the LL layer produces
them.)

## Rules

1. **Stateless calls.** Every call is complete in itself. Hosts MUST
   NOT keep per-call state between calls (no pending-result protocols,
   no call ordering). Guests may call in any order, from any point in
   `run`.
2. **No re-execution.** The host performs each operation exactly once —
   result delivery uses `block_alloc`, never a retry-with-larger-buffer
   protocol, because reads are effectful (a mailbox read pops an
   event).
3. **Blocking is real.** `read` may park the calling (block) thread per
   the store's contract; `/iso/meta` declares which paths do. The one
   exception is a turn (spec 16): inside a call of a turn-driven Block's
   `turn` export, a declared-blocking read never waits.
4. **Reentrancy is limited to `block_alloc`.** During a host call, the
   host may invoke only `block_alloc`; it MUST NOT call other guest
   exports.
5. **Versioning.** This is `structfs` binding v1. Incompatible
   revisions use a new import module name; the two-function surface is
   expected to be stable.

## Declared memory

A block's manifest (spec 01) may declare the most linear memory it needs,
in bytes:

```json
{ "serialization": "application/json", "memory": { "max": 134217728 } }
```

`memory` is an object; its `max` is a positive integer number of bytes:
the **total** of all the block's linear memories (a core module has one;
a component may instantiate several, and they share the one need).
Hosts admit the declared need against the instance's budget, which has
two parts — a ceiling for declared needs and a grant for blocks that
declare none:

- without an explicit limit, the ceiling is 4 GiB (the whole wasm32
  address space) and the grant 64 MiB;
- an operator's explicit limit (in `fw`, `--memory-limit`) is both the
  ceiling and the grant, so blocks that declare nothing get it, as they
  did before blocks could declare;
- a per-run policy only tightens: it lowers the ceiling for one run, and
  caps (never raises) the grant of a block that declares nothing.

Then, at preparation — before any block of the assembly starts:

- a need above the ceiling refuses the block with a typed
  `resource_limit` error (status `-8` where it crosses the boundary)
  whose diagnostic names both numbers;
- the block is admitted its need, or the grant when it declares none;
  initial memory above what it is admitted — all its memories' initial
  sizes together — is refused the same way, naming both numbers;
- at run time the admitted bytes cap the block's memories together:
  growth past them fails (`memory.grow` returns -1, or traps, as the
  host's policy says).

The `manifest` call itself runs before the declaration is known: hosts
give that instance its initial memory plus the grant as headroom (a
`manifest` may allocate its answer; a component's `list<u8>` result is
always allocated in the guest), within the ceiling — never the ceiling
itself.

A malformed `memory` (not an object, or a `max` that is not a positive
integer) is a manifest error. The declaration is the binding-neutral part
of the manifest: the reference runtime applies it to the component
binding too, its limit bounding all the core memories a component
instantiates together.

A host that cannot cap a guest-defined memory's growth (a browser: the
guest's memory grows to its own maximum) still admits: it refuses a need
above its ceiling and an initial memory above the need, with the same
typed error. The browser reference host does, with a configurable
ceiling (4 GiB by default).

## Relation to the other bindings

Identical semantics to the native trait binding and the component
binding (spec 10 lists all four). This is the one wasm binding a
runtime core implements; other bindings attach as artifact-loader
adapters that recognize their own artifact kind (a component's layer
field distinguishes it) — the core never learns their tooling. The
component binding remains preferable where wasip2 composition or
wit-bindgen coverage is wanted; this binding is preferable everywhere
an SDK author starts from scratch — which is the case this binding
exists for.

Reference hosts: `featherweight/runtime/src/core_wasm.rs` (wasmtime)
and `featherweight/host/browser` (dependency-free TypeScript compiled to
ES modules, browser and Node) — the same guest binaries run under both, which is the
host-neutrality this binding claims, demonstrated.

## Reference SDK sketch (AssemblyScript)

```ts
@external("structfs", "read")
declare function structfs_read(p: usize, pl: i32, ret: usize): i32;
@external("structfs", "write")
declare function structfs_write(p: usize, pl: i32, d: usize, dl: i32, ret: usize): i32;

// heap.alloc aligns to 16, which satisfies block_alloc(8)'s 8.
export function block_alloc(len: i32): usize { return heap.alloc(len); }

// Copy out and free the host-filled buffer. An empty payload has no
// buffer (the host never called block_alloc), so there is nothing to free.
function takeRet(ret: usize): Uint8Array {
  const ptr = load<u32>(ret), len = load<u32>(ret + 4);
  const out = new Uint8Array(len as i32);
  if (len > 0) {
    memory.copy(out.dataStart, ptr, len);
    heap.free(ptr);
  }
  return out;
}

export function read(path: string): Uint8Array | null {
  const p = String.UTF8.encode(path);
  const ret = heap.alloc(8);
  store<u64>(ret, 0); // {ptr, len} = {0, 0} until the host fills it
  const status = structfs_read(changetype<usize>(p), p.byteLength, ret);
  const bytes = status == 1 ? null : takeRet(ret); // absent: ret stays zeroed
  heap.free(ret);
  if (status < 0) {
    const b = bytes!;
    throw new Error(String.UTF8.decodeUnsafe(b.dataStart, b.length));
  }
  return bytes;
}
// write() is the same shape; everything else is ordinary library code.
```

This mirrors `featherweight/sdk/assemblyscript/structfs.ts`, the full
reference SDK.


## Value and capability profile SDK

The `featherweight-guest` optional `value-codecs` feature supplies typed Value
read/write wrappers over the SDK's byte-level `sdk::read_typed` and
`sdk::write_typed`. `state` adds portable state commands and faults, plus pure
profile discovery and the shared application schemas (0.4's separate
`profiles` feature merged into it). All use the same `structfs.read` and
`structfs.write` imports.

The reference runtime accepts plain JSON, the explicitly versioned tagged Value
JSON media type, CBOR and FlexBuffers according to the
[Value v1 codec contracts](../../docs/specs/structfs-value-v1.md).
Do not infer support for another MIME type from the general protocol. ABI status
1 remains absence; status 0 with encoded Null remains present. Negative status
codes preserve categories; optional UTF-8 codec envelopes preserve structured
native codec diagnostics as described below. Typed profile faults can use successful Value reply
envelopes to retain additional structure.

### Optional codec diagnostics

Codec failures MAY use a UTF-8 JSON diagnostic envelope with `structfs_error: 1`,
`message` and `codec` fields. Codec detail carries `kind`, optional `operation`,
`format`, and optional original codec `message`. Readers MUST retain a printable
message when they ignore optional detail or an unknown kind. The updated Rust SDK
exposes this detail on HostError. Ordinary diagnostic text remains valid.
Codec resource-limit failures use status -8; other codec failures use -9.
