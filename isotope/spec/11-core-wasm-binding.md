# The Core-Wasm Binding

The core-wasm binding projects the Block ABI (spec 10) onto plain
WebAssembly core modules. It is the **SDK binding**: implementable by
hand in any language that targets wasm — AssemblyScript, TinyGo, C,
Zig, Rust, hand-written wat — in a few dozen lines, with no bindgen, no
component tooling, and no canonical-ABI machinery. It is also the
binding a browser host or any non-component runtime implements.

## Imports

The host provides two operations, `read` and `write`, in the import
module **`structfs`** (they are the StructFS interface; `/iso` is merely
a path prefix inside the namespace they address):

```wat
(import "structfs" "read"
  (func (param $path_ptr i32) (param $path_len i32)
        (param $ret_ptr i32) (result i32)))          ;; status

(import "structfs" "write"
  (func (param $path_ptr i32) (param $path_len i32)
        (param $data_ptr i32) (param $data_len i32)
        (param $ret_ptr i32) (result i32)))          ;; status
```

and the same two operations with a byte-string payload, which no codec
touches (*Byte payloads*, below):

```wat
(import "structfs" "read_bytes"
  (func (param $path_ptr i32) (param $path_len i32)
        (param $ret_ptr i32) (result i32)))          ;; status

(import "structfs" "write_bytes"
  (func (param $path_ptr i32) (param $path_len i32)
        (param $data_ptr i32) (param $data_len i32)
        (param $ret_ptr i32) (result i32)))          ;; status
```

A host provides all four. A module imports only the ones it calls, so a
module that never moves raw bytes imports `read` and `write` alone, as
it always has.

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

- **`read` and `write`** (imports, and their `_bytes` forms): the guest
  provides the record. The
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
| `0` (read_bytes) | the byte string's bytes, as they are (empty: ret zeroed) |
| `0` (write, write_bytes) | the result path, UTF-8, in the caller's namespace |
| `0` (manifest) | the manifest JSON bytes, placed by the guest |
| `1` (absent) | none — ret is zeroed |
| `2` (read_bytes: not bytes) | the value, in the block's declared serialization |
| `3` (read_bytes: not carried) | the value, in Value JSON v1 |
| `< 0` (error) | a UTF-8 diagnostic message |

## Status codes

`0` success, `1` absent (reads only), `2` not a byte string and `3` a
value the declared serialization cannot carry, in Value JSON v1
(`read_bytes` only; successes, see *Byte payloads*). `read` answers only
`0`, `1` and negatives, as it always has. Errors are negative, carrying the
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
table sees it as an unknown error with a readable diagnostic. A guest
must also treat a non-negative status an import does not define as an
error (the sketch below does): only modules that import `read_bytes` see
`2` and `3`.

A host traps the call in progress — never answers it — when the guest
breaks the contract: a path, data or ret range outside its memory, a
`block_alloc` buffer outside it or at 0, or a transfer over **64 MiB**
either way (the reference hosts' cap). It validates the path before it
reads the data: a write whose path is invalid answers `-7` without
looking at its data range.

## Path encoding

Paths cross as plain UTF-8 joined strings (`services/kv/users/alice`).
This is lossless **because of the path grammar**: components are UAX#31
identifiers or numerics and can never contain `/`, so joining is
unambiguous. The host validates on entry; a malformed path is status
`-7`. (Raw LL byte components outside the validated grammar are not
representable in this binding; nothing above the LL layer produces
them.)

## Byte payloads

Console input and output (`iso/console/rx/{max}`, `tx`, `err`), entropy
(`iso/random/bytes/{n}`) and TCP payloads (spec 15's `tcp/conns/{id}/rx/{max}`
and `tx`) are byte strings. Plain JSON has none, so a Block
that declares `application/json` cannot carry them through `read` and
`write`, and one that declares a format with bytes (tagged Value JSON,
CBOR, FlexBuffers) must encode every payload and decode every answer.
`read_bytes` and `write_bytes` carry a byte string with no codec at all,
whatever the declared serialization:

- **`write_bytes(path, data)`** writes `Value::Bytes(data)` to `path`:
  the payload is the bytes themselves, never decoded. An empty payload
  writes the empty byte string. The answer is `write`'s: status `0` and
  the result path, or an error. (There is no Null to write this way; a
  delete is an ordinary `write`.) A path that expects a structured value
  refuses a byte string as it refuses any ill-typed write (typically
  `invalid_argument`: `iso/console/tty/mode` does); a store that holds any
  Value keeps it.
- **`read_bytes(path)`** reads `path` as `read` does, once, and answers:
  - the value is a byte string: status `0`, its bytes as they are (an
    empty one — a console's EOF — is status `0` with a zeroed ret). A
    store's opaque record (`application/octet-stream`, unparsed) is a
    byte string here;
  - absent: status `1`, ret zeroed, as `read`;
  - any other value: status **`2`**, the value **in the declared
    serialization**, exactly what `read` would have answered — or, when
    that serialization cannot carry it, status **`3`** in Value JSON v1
    (below), where `read` fails;
  - an error: the error's status and diagnostic, as `read`.

Status `2` is not an error, and the guest need not read again: a read
can consume (a console `rx`, a mailbox), so the binding hands over what
the one read found rather than refuse it and lose it. A guest that has
no codec treats status `2` as a protocol error of its own; one that has
one decodes the payload as an ordinary answer.

UDP payloads are not byte strings at the path a Block reads: `recv`
answers `{from, bytes}` and `send` takes `{to, bytes}` (spec 15), maps
holding one. `read_bytes(recv)` therefore answers status `3` (below)
under plain JSON, with the datagram whole; `write_bytes(send)` writes a
bare byte string where a map is wanted, and is refused. A plain-JSON
Block sends with `write` and a string `bytes` (its UTF-8); a datagram
that is not UTF-8 needs a declared format with bytes.

### Values the serialization cannot carry

A read's answer may be a value its Block's declared serialization has no
form for: a byte string or a non-finite float under plain JSON, a UDP
datagram (a map holding a byte string), a mailbox event carrying bytes —
and, natively, whatever a CBOR or FlexBuffers encoder refuses (a
FlexBuffers map key holding NUL; the CBOR encoder, in either reference
host, refuses no Value).

- **A plain `read`** of such a value fails with the encoder's codec error,
  status `-9` (`unsupported_value`), as it always has. The read happened:
  **on a consuming path the value is lost** — the datagram is gone once
  `recv` answered, the event once the mailbox did.
- **`read_bytes`** answers it with status **`3`**, the payload **that value
  in Value JSON v1** (`application/vnd.structfs.value+json;version=1`, the
  tagged profile every reference host speaks; it carries every Value). The
  host decides by the encoder's own refusal (`unsupported_value` on
  encode); any other codec failure stays an error. A Block declaring Value
  JSON never sees status `3`.

The cross-host probes pin the datagram case; a non-finite float is
pinned only by the reference runtime's unit tests, because no probe can
produce one on both hosts (a plain-JSON guest cannot write one, and no
`/iso` path answers one). Both hosts render NaN alike in Value JSON v1.

So a Block that reads a consuming path whose answer may hold bytes its
serialization cannot carry — UDP `recv`, the mailbox
(`iso/server/requests`) under plain JSON — reads it with `read_bytes`.
Status `3` is a success. A guest with no Value JSON decoder treats it as
a protocol error of its own, its payload (UTF-8 text) readable as a
diagnostic. The Rust SDK's `read_bytes` answers it as `RawRead::Tagged`,
and `read_bytes_value` decodes any `read_bytes` answer to a Value.

Why only `read_bytes`: `read` is a v1 import, and rule 5 promises a
module that does not import a new function runs as before — a guest
modelled on the sketch below, which takes any non-negative status for
data, would read a status-`3` payload as its own plain JSON, and Value
JSON is valid JSON, so it would decode it without error into a value the
store never held. Only modules that import `read_bytes` know the new
statuses. Why Value JSON and a status rather than the alternatives:
answering in the declared serialization with the bytes rewritten (as
arrays, or base64 strings) would hand a plain-JSON guest a different
value than the store answered, silently; and a per-Block fallback format
would be one more manifest field for every host to honour. Value JSON is
already the reference hosts' lossless form (transcripts, `fw --record`),
so the fallback needs no new codec on either host.

The choice is the guest's, per operation: it calls `read_bytes` exactly
where it wants bytes (`rx/{max}`, `random/bytes/{n}`) and `write_bytes`
where it sends them (`tx`, `err`), with no manifest table naming
subtrees to keep in step with the paths it uses, and its declared
serialization still covers everything else — watches, mailbox events,
configuration. That is why the mode is per operation, as two more
imports, rather than a per-subtree serialization in the manifest; and
why it is new imports rather than a flag bit in an argument of `read`
and `write`: a module that imports `read_bytes` from a host without it
fails to instantiate, saying which import is missing, where a flag an
older host does not know would be misread silently.

How the rest of the system sees them:

- **Stores** see ordinary operations: a `write_bytes` is a write of a
  `Value::Bytes`, a `read_bytes` is a read. Nothing below the binding
  learns which import made it.
- **Transcripts** (spec 12) record Values, not the import: the entries
  of a `read_bytes` and a `read` of the same answer are the same entry,
  and a `write_bytes` records its byte string. A replay serves the
  recorded Value, and the binding answers it as it answered live — bytes,
  status `2`, status `3`, or `read`'s codec error. The plain interchange line renders a byte
  string as an array of numbers, which a replay would read back as an
  array; so every line that holds a byte string is written as a tagged
  Value JSON line instead, in any line format (spec 12, *The Interop
  Format*): `fw --record` tags every line, and the interchange form
  (the browser host's default, `spec12`) tags exactly those lines. A
  write's `wrote` digest renders its payload as spec 12's canonical JSON,
  in which a byte string is the array of its byte values: the digest does
  not tell `write_bytes` of `00 ff 0a` from a `write` of the JSON array
  `[0,255,10]` to the same path, so a replay does not catch a guest that
  switched from one to the other. The digest stays kind-blind because
  making it tell them apart would change the digest of every byte-string
  write already recorded (the console and network fixtures among them).
- **Observation turns** (spec 16, *The observation arena*): the ret
  record and every `block_alloc` result lie inside the arena, as for
  `read` and `write` — the same delivery, refused `permission_denied`
  outside it.
- **The server protocol** (spec 07): a Block serving Requests reads them
  from `iso/server/requests` and answers with response envelopes, which
  are maps; `write_bytes` does not apply there. A Request whose `data` is
  a byte string reaches a plain-JSON server whole through
  `read_bytes(iso/server/requests)`, as status `3` (a plain `read` fails
  `-9` and the Request is lost); answering one with bytes still needs a
  declared format with bytes. *Follow-up:* a byte-payload form of
  the response envelope, should a server need one.

Both reference hosts implement them identically (the native runtime's
`core_wasm`, the browser host's `structfs-host.ts`); the bytes probe
(`bytes-probe.wat`) and the UDP probe (`udp-probe.wat`: on the in-memory
network a plain `read` of `recv` fails `-9`, a `read_bytes` answers `3`),
in both hosts' test fixtures, run the same
guests under both and record byte-identical transcripts, which each
replays; `contract-probe.wat` holds both hosts to the same traps.
The other bindings are adapters (spec 10) and do not expose these
imports: the component binding's WIT world carries `list<u8>` payloads
in the block's declared serialization as before, and the WASI shim
(spec 10, *The Tower*) speaks the Block ABI's operations, not this
binding's imports.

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
   revisions use a new import module name; the surface — `read` and
   `write`, and their `_bytes` forms — is expected to be stable. Imports
   are added only as `read_bytes` and `write_bytes` were: a module that
   does not import a new function runs on every host as before.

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
  whose diagnostic names both numbers, and the limit that would admit
  it (in `fw`, the `--memory-limit` value). Hosts refuse rather than
  cap: a guest may rely on growing to the maximum it declares, and a
  capped one would fail later, at a `memory.grow` far from the cause;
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
  // Any status but 0 and 1 is an error — a negative one, and a
  // non-negative one `read` does not define.
  if (status != 0 && status != 1) {
    const b = bytes!;
    throw new Error(String.UTF8.decodeUnsafe(b.dataStart, b.length));
  }
  return bytes;
}
// write() is the same shape, and so are readBytes() and writeBytes()
// (readBytes also returns status 2's and 3's payloads, with the status);
// everything else is ordinary library code.
```

This mirrors `featherweight/sdk/assemblyscript/structfs.ts`, the full
reference SDK, which wraps all four imports (`read`, `write`,
`readBytes`, `writeBytes`).


## Value and capability profile SDK

The Rust SDK, `featherweight-guest`, wraps all four imports: `sdk::read_typed`
and `sdk::write_typed` (bytes in the declared serialization), and
`sdk::read_bytes` (a `RawRead`: the bytes, status 2's encoded value, or
status 3's tagged one; `read_bytes_value`, with `value-codecs`, decodes
any of them to a Value) and `sdk::write_bytes`. With its default features off it depends on nothing — no
serde — so a guest that moves bytes with the raw operations and spells its
few structured writes as static JSON text carries no codec; its default
`codec-diagnostics` feature parses the codec envelope below.

The optional `value-codecs` feature supplies typed Value
read/write wrappers over the SDK's byte-level `sdk::read_typed` and
`sdk::write_typed`. `state` adds portable state commands and faults, plus pure
profile discovery and the shared application schemas (0.4's separate
`profiles` feature merged into it). All use the same `structfs.read` and
`structfs.write` imports.

The reference runtime accepts plain JSON, the explicitly versioned tagged Value
JSON media type, CBOR and FlexBuffers according to the
[Value v1 codec contracts](../../docs/specs/structfs-value-v1.md).
The browser reference host accepts plain JSON, tagged Value JSON and CBOR
(its CBOR byte-identical to the native profile, pinned by the conformance
kit's `cbor` table), and not FlexBuffers.
Do not infer support for another MIME type from the general protocol.
A host refuses a manifest declaring a serialization it does not speak
when it reads the manifest, before the Block runs (the browser host with
`invalid_argument`); it never answers such a Block in another
serialization. ABI status
1 remains absence; status 0 with encoded Null remains present (status 2 is
`read_bytes`'s alone, and so is status 3, a value the declared format
cannot carry, in Value JSON v1). Negative status
codes preserve categories; optional UTF-8 codec envelopes preserve structured
native codec diagnostics as described below. Typed profile faults can use successful Value reply
envelopes to retain additional structure.

### Optional codec diagnostics

Codec failures MAY use a UTF-8 JSON diagnostic envelope with `structfs_error: 1`,
`message` and `codec` fields. Codec detail carries `kind`, optional `operation`,
`format`, and optional original codec `message`. Readers MUST retain a printable
message when they ignore optional detail or an unknown kind. The updated Rust SDK
exposes this detail on HostError (with its default `codec-diagnostics`
feature; the lean SDK keeps the envelope's text as the message). Ordinary
diagnostic text remains valid.
Codec resource-limit failures use status -8; other codec failures use -9.
