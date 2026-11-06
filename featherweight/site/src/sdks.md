---
layout: base.njk
title: SDKs
permalink: /sdks/
---

<div class="doc-page">

# SDKs

A block's entire interface is the two-function [Block
ABI]({{ sites.isotope }}/abi/), so an SDK is small by
construction: wrap `read` and `write`, export `block_alloc`,
`manifest`, and `run`. These exist today:

## Rust — `featherweight-guest`

The reference SDK and, behind the `reference-guest` feature, the
reference kv block, in one crate. The `sdk` module is the whole ABI
surface; everything else is ordinary library code.

```rust
use featherweight_guest::sdk::{read_typed, write_typed};

let bytes = read_typed("iso/env")?;          // Ok(Some(bytes)) | Ok(None)
write_typed("iso/stdio/stdout", b"hello")?;  // Ok(result path, relative)
```

Errors are `sdk::HostError { status, message }`, with `status` one of
the binding's typed codes (`sdk::status`). The optional `value-codecs`
feature adds `read_value`/`write_value` over StructFS Values, and
`state` adds a revisioned-state client and capability-profile
discovery.

```bash
rustup target add wasm32-unknown-unknown
# The reference kv block; your own block depends on the SDK alone.
cargo build --target wasm32-unknown-unknown --release \
    -p featherweight-guest --features reference-guest
```

No componentization, no bindgen — the artifact runs under the native
runtime and the [browser host](/demo/) unmodified.

## AssemblyScript

A [single-file reference
SDK](https://github.com/structfs/structfs/tree/main/featherweight/sdk/assemblyscript)
(about 75 lines)
demonstrating that the binding is an afternoon's work in any language
that targets wasm: two `@external` declarations, a `block_alloc`
export, and byte-buffer helpers.

## JavaScript — the browser host

The host side of the ABI, for running blocks rather than writing them:
[dependency-free TypeScript, compiled to ES
modules](https://github.com/structfs/structfs/tree/main/featherweight/host/browser),
that execute the same guest binaries wasmtime runs — batch mode
anywhere, resident mode (a worker parked in `Atomics.wait`) wherever
COOP/COEP headers allow `SharedArrayBuffer`. [It powers the
demo.](/demo/)

## POSIX programs — `featherweight-wasi`

Not an SDK but the core of a compatibility layer: the WASI preview1
syscall surface implemented over the same store paths — args, env,
clocks, random, stdio, exit codes, and file descriptors over the
byte-stream pattern (with a per-file size cap). Today it is a Rust
library that native blocks call directly; the wasm packaging that would
let stock WASI binaries run against it (preview1 imports composed on at
load time) is future work, so a `wasm32-wasi` binary does not run on
Featherweight yet.

## Crates

The Rust crates — `featherweight` (the `fw` CLI),
`featherweight-runtime`, `featherweight-component`,
`featherweight-wasi`, and `featherweight-guest` — are published on
crates.io alongside the `structfs-*` stack; 0.4.0 is the current
release. The [repository](https://github.com/StructFS/structfs) carries
0.5.0, which is not yet published.

</div>
