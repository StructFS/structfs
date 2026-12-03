# AssemblyScript SDK (core binding)

The complete StructFS ABI surface for an AssemblyScript block, per
`isotope/spec/11-core-wasm-binding.md`: the `read` and `write` imports
and their byte-payload forms, one `block_alloc` export, and safe
`read`/`write` and `readBytes`/`writeBytes` wrappers (`readBytes`
answers a `RawRead`: the bytes, status 0; another value in the declared
serialization, 2; or one it cannot carry, in Value JSON v1, 3); every
refusal throws a `HostError` carrying its status — one file, no bindgen,
no component tooling.

A block adds its own `manifest(ret: usize): i32` (fill the ret record
with JSON bytes, return 0) and `run(): i32` (the exit code), then
builds with plain `asc`. The runtime loads the resulting core module
directly.

Status: reference implementation, written to the spec's contract;
not yet exercised by this repo's CI (no AssemblyScript toolchain in
the build). The Rust equivalent (`featherweight/guest`) is the
CI-covered twin.
