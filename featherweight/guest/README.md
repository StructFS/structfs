# featherweight-guest

The Rust guest SDK for the Isotope core-wasm binding
([spec 11](https://github.com/StructFS/structfs/blob/main/isotope/spec/11-core-wasm-binding.md)),
plus, behind the opt-in `reference-guest` feature, the reference guest: a kv
store served over the Isotope server protocol.

The core-wasm binding is deliberately small — the entire ABI surface a
guest touches is the `sdk` module:

- two imports from the `structfs` module (`read` and `write` over
  linear memory),
- one export the guest provides (`block_alloc`, a bump allocator
  suffices),
- safe wrappers: `read_typed(path) -> Result<Option<Vec<u8>>, HostError>`
  and `write_typed(path, data) -> Result<String, HostError>` (the result
  path, relative as the host returns it).

Payload bytes are in the serialization the guest's `manifest()`
declares (plain JSON, tagged StructFS Value JSON v1, CBOR, or FlexBuffers on the
reference runtime).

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
binding's two imports.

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

## Single-threaded event loops

`value-codecs` also adds the `mailbox` module, the primitives of a block
that multiplexes many sources on one thread (spec 09's unified mailbox and
watches, spec 15's readiness): `mailbox::arm(path, tag, codec)` arms a
one-shot watch on a blocking, non-consuming path (`tcp/ready/wait`,
`iso/console/ready`, `iso/time/after/{ms}`) and returns its
`iso/watches/{id}` (`mailbox::cancel` cancels it);
`mailbox::next_event(codec)` parks on `iso/server/requests` and decodes the
event (`Event::Ready`, `Request`, `Timer`, `Signal`, `Shutdown`);
`mailbox::read_bytes` and `write_bytes` move Bytes without parking
(`rx/{max}` answers `None` for nothing yet, empty at EOF);
`mailbox::respond` and `respond_error(request, status, ..)` answer a
request, the error as the spec 07 type of an `sdk::status` code
(`mailbox::wire_type`: `PERMISSION_DENIED` travels as `forbidden`).
`ValueError::host_status()` gives a failure's status. The codec must carry
bytes: declare tagged Value JSON, CBOR or FlexBuffers, not plain JSON.

The `kernel` example is the worked loop: a TCP line server, the console
(raw on a terminal, with its own line discipline) and a timer on one wasm
thread, one watch each, parked only on the mailbox, with per-connection
`interest` for backpressure. `featherweight`'s `tests/kernel.rs` builds it
and runs it under the runtime and the `fw` binary:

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

`sdk::read_typed` and `sdk::write_typed` are the one byte-level API; they
preserve `HostError { status, message }`, and `sdk::status` names every spec 11
status code, including `INVALID_ARGUMENT` (-10) for requests that are malformed
independent of store state. Value/profile helpers use that typed host error.
Where only the text matters, take `error.message`. (0.5 removed the
diagnostic-only `structfs_read`/`structfs_write` wrappers: replace
`structfs_read(p)` with `read_typed(p).map_err(|e| e.message)`, likewise for
writes.)

The Rust SDK's `HostError` includes optional codec diagnostics decoded from the
versioned UTF-8 error envelope. Plain diagnostic text remains accepted. Codec
resource limits use status -8; other codec failures use -9 with optional kind,
operation and format detail. Guests that ignore the detail still receive a
printable diagnostic message.
