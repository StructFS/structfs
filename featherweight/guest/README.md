# featherweight-guest

The Rust guest SDK for the Isotope core-wasm binding
([spec 11](https://github.com/StructFS/structfs/blob/main/isotope/spec/11-core-wasm-binding.md)),
plus, behind the opt-in `reference-guest` feature, the reference guest: a kv
store served over the Isotope server protocol.

The core-wasm binding is deliberately small — the entire ABI surface a
guest touches is the `sdk` module:

- imports from the `structfs` module: `read` and `write` over linear
  memory, and their byte-payload forms `read_bytes` and `write_bytes`,
- one export the guest provides (`block_alloc`; `block_alloc(8)` must be
  8-aligned, and a bump allocator that rounds up to 8 suffices),
- safe wrappers: `read_typed(path) -> Result<Option<Vec<u8>>, HostError>`
  and `write_typed(path, data) -> Result<String, HostError>` (the result
  path, relative as the host returns it); `read_bytes(path) ->
  Result<Option<RawRead>, HostError>` and `write_bytes(path, bytes) ->
  Result<String, HostError>`.

`read_typed`/`write_typed` payload bytes are in the serialization the
guest's `manifest()` declares (plain JSON, tagged StructFS Value JSON v1,
CBOR, or FlexBuffers on the reference runtime).

## Bytes without a codec, and the lean guest

Console, entropy and network payloads are byte strings, which plain JSON
cannot carry. `sdk::read_bytes` and `sdk::write_bytes` (spec 11, *Byte
payloads*) move them as the bytes themselves, whatever the manifest
declares:

- `write_bytes("iso/console/tx", b"\0\xff")` writes a byte string;
- `read_bytes("iso/console/rx/4096")` answers `Some(RawRead::Bytes(..))`
  (empty at the console's EOF), `None` when absent, or — when the node
  holds a value that is not a byte string — `Some(RawRead::Encoded(..))`,
  that value in the declared serialization (status `NOT_BYTES`, 2), or
  `Some(RawRead::Tagged(..))`, that value in Value JSON v1 where the
  declared serialization cannot carry it (status `TAGGED`, 3: a UDP
  datagram under plain JSON). The read happened once; don't read again
  for it.

A `read_typed` (or `read_value`) of a value the declared serialization
cannot carry fails with the codec error (-9), and on a consuming path the
value is lost: read UDP `recv` or the mailbox under plain JSON with
`read_bytes`. `RawRead::decode`, and `read_bytes_value` with
`value-codecs`, turn any `read_bytes` answer into the Value it holds.

With default features off the SDK depends on nothing — no serde — so a
block that moves bytes this way and spells its few structured writes as
static JSON text (arming a watch, `iso/shutdown/complete`) carries no
codec:

```toml
featherweight-guest = { version = "0.6", default-features = false }
```

The default feature, `codec-diagnostics`, only parses the host's codec
diagnostic envelope into `HostError::codec` (serde, serde_json); without
it the envelope's text is the message. `value-codecs` and `state` imply
it.

The `bytes_echo` example is such a block: it echoes the console byte for
byte, declaring plain `application/json`. Its release build for
`wasm32-unknown-unknown` (`cargo build -p featherweight-guest --example
bytes_echo --target wasm32-unknown-unknown --release`), as of 0.6.0:

| features | `bytes_echo.wasm` |
| --- | --- |
| `--no-default-features` (the lean SDK) | 30,850 bytes |
| default (`codec-diagnostics`: serde, serde_json) | 127,303 bytes |

For comparison the `kernel` example, on `value-codecs`, is 517,140 bytes.
`featherweight`'s `tests/kernel.rs` builds the lean `bytes_echo` and runs
it against a scripted terminal.

Enable the optional `value-codecs` feature for `sdk::read_value` and
`sdk::write_value`. Pass a `structfs_serde_store::ValueCodec` with the profile and
limits your host supports, and declare its format in your manifest. For example,
`CodecProfile::ValueJson` uses `application/vnd.structfs.value+json;version=1` and
preserves bytes, full u64 values, and non-finite floats. The feature builds for
`wasm32-unknown-unknown`; it does not change the reference guest's JSON contract.

## Building a block

No componentization, no bindgen. Depend on the SDK with default features
(the SDK only), give your crate `crate-type = ["cdylib"]`, and build:

```bash
cargo build --target wasm32-unknown-unknown --release
```

The resulting `.wasm` runs directly under
[featherweight-runtime](https://crates.io/crates/featherweight-runtime),
under the JavaScript browser host, or under any host implementing the
binding's imports (`read` and `write`, plus `read_bytes` and
`write_bytes` where the guest uses them).

A minimal block (the SDK exports `block_alloc`; your crate exports
`manifest` and `run`):

```rust,ignore
use featherweight_guest::sdk;

#[no_mangle]
pub unsafe extern "C" fn manifest(ret: *mut sdk::Ret) -> i32 {
    // fill ret with your JSON manifest bytes; see the crate source
    0
}

#[no_mangle]
pub extern "C" fn run() -> i32 {
    // read requests from "iso/server/requests", serve, respond;
    // write "iso/shutdown/complete" when done
    0
}
```

The crate's own `lib.rs` is the worked example: with
`--features reference-guest` it builds the wasm-kv block, which reads its
mailbox, serves read/write requests, and exits cleanly on the shutdown
signal — about a hundred lines, most of them ordinary library code:

```bash
cargo build -p featherweight-guest --features reference-guest \
    --target wasm32-unknown-unknown --release
```

Do not enable `reference-guest` in a crate that defines its own `manifest`
or `run`: both would export the same symbols.

The imports and exports exist only on `wasm32`. A native build (tests,
docs, `cargo clippy --all-targets`) keeps the whole API but exports no
unmangled symbols, and `read_typed`/`write_typed` there refuse every
operation with `PERMISSION_DENIED` ("no Isotope host") instead of linking
the binding's `read` and `write` to the C library's.

## Single-threaded event loops

`value-codecs` also adds the primitives of a block that multiplexes many
sources on one thread (spec 09's unified mailbox and watches, spec 15's
readiness), in three modules:

- `mailbox`: `next_event(codec)` parks on `iso/server/requests` and
  decodes the event (`Event::Request`, `Ready`, `Timer`, `Signal`,
  `Shutdown`; `Event::tag()` for a string tag); `pending(codec)` drains
  `iso/server/requests/pending` without parking — drain while work is
  runnable, park only when idle (every drain is a recorded input, empty
  or not). A drain never carries the shutdown: ask
  `shutdown_requested(codec)` in drain rounds. `respond_read(request, value)`,
  `respond_write(request, path)` (the path the write resolved to: a submit
  answers the handle it opened, `outstanding/42`) and
  `respond_error(request, status, message)`, the error sent as the spec 07
  type of an `sdk::status` code (`wire_type`: `PERMISSION_DENIED` travels
  as `forbidden`; a `NOT_FOUND` names the request's path).
- `watch`: `arm(path, &tag, codec)` arms a one-shot watch on a blocking,
  non-consuming path (`tcp/ready/wait`, `iso/console/ready`,
  `iso/console/tx/ready`, `iso/time/after/{ms}`), any value as its tag, and
  returns its `iso/watches/{id}`; `cancel` cancels it.
- `stream`: a connection's and the console's byte shape. `read` an
  `rx/{max}` (`None` for nothing yet, empty at EOF), `write` a `tx`, read
  its `room`, and `send(tx, room, bytes)` — the whole chunk, or, refused,
  at most the room; it answers how much went (0 when none fit), so wait
  on write readiness for the rest.

`sdk::status::name(code)` names a status as the runtime's error labels do
(`permission_denied`, `overloaded`); `ValueError::host_status()` gives a
failure's status. The codec must carry bytes: declare tagged Value JSON,
CBOR or FlexBuffers, not plain JSON (or move the bytes with
`sdk::read_bytes`/`sdk::write_bytes` instead of `stream`).

The `kernel` example is the worked loop: a TCP line server, the console
(raw on a terminal, with its own line discipline) and a timer on one wasm
thread — one watch each, the scheduler draining `pending` while work its
per-round budget left is runnable and parking when idle, per-connection
`interest` and console `tx/room` for backpressure. `featherweight`'s
`tests/kernel.rs` builds it and runs it under the runtime and the `fw`
binary:

```bash
cargo build -p featherweight-guest --example kernel --features value-codecs \
    --target wasm32-unknown-unknown --release
```

The optional `state` feature adds `state::Client`, using the selected Value codec
and the portable `structfs-state` protocol for batches, snapshots, and observation.
State faults remain typed reply values. The host owns handles across guest traps;
release handles explicitly when done. Batches never retry automatically.

The same feature adds `sdk::profiles(root, codec)` to read a granted
provider's `meta/profiles`, and re-exports the portable profile schemas
(`structfs_state::profiles`: declarations, input, operation, approval,
configuration-acknowledgment and process-request) as `profiles`. 0.4's
separate `profiles` feature is gone; enable `state`. It implies `value-codecs`
and adds no imports. Discovery does not invoke the provider's
effectful start/read operations. Profile declarations describe support; they do
not grant authority.

The reference server emits explicit read-response presence. Hosts and servers
using the legacy Null-as-absence envelope should migrate using Isotope 07's
`present` field. The sample kv store retains its documented delete-on-null
convention; the Value and ABI layers distinguish present Null from absence.

`sdk::read_typed` and `sdk::write_typed` (and the codec-free
`sdk::read_bytes`/`sdk::write_bytes`) are the byte-level API; they
preserve `HostError { status, message }`, and `sdk::status` names every spec 11
status code, including `INVALID_ARGUMENT` (-10) for requests that are malformed
independent of store state. Value/profile helpers use that typed host error.
Where only the text matters, take `error.message`. (0.5 removed the
diagnostic-only `structfs_read`/`structfs_write` wrappers: replace
`structfs_read(p)` with `read_typed(p).map_err(|e| e.message)`, likewise for
writes.)

The Rust SDK's `HostError` includes optional codec diagnostics decoded from the
versioned UTF-8 error envelope (with the default `codec-diagnostics`
feature). Plain diagnostic text remains accepted. Codec
resource limits use status -8; other codec failures use -9 with optional kind,
operation and format detail. Guests that ignore the detail still receive a
printable diagnostic message.
