#!/usr/bin/env bash
# Build the reference guest, typecheck the TS host, and run its Node
# tests.
#
# Needs the wasm32-unknown-unknown target (rustup target add
# wasm32-unknown-unknown) and, as this dev suite's own floor (it runs the
# TypeScript sources natively), Node 22.18+ or 23.6+. The published
# package's floor is its `engines` (scripts/check-browser-package.sh).
# Not part of quality_gates.sh: those stay hermetic to the Rust
# toolchain.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo build -p featherweight-guest --features reference-guest --target wasm32-unknown-unknown --release --locked --offline
cp target/wasm32-unknown-unknown/release/featherweight_guest.wasm \
   featherweight/host/browser/kv.wasm
# The zaqaru-shaped kernel (console, network, timer on one thread), which
# test/kernel.test.ts runs unchanged in this host.
cargo build -p featherweight-guest --example kernel --features value-codecs --target wasm32-unknown-unknown --release --locked --offline
cp target/wasm32-unknown-unknown/release/examples/kernel.wasm \
   featherweight/host/browser/kernel.wasm

cd featherweight/host/browser
if [ ! -d node_modules ]; then
    echo 'Missing browser dependencies; run scripts/prepare-release.sh first.' >&2
    exit 1
fi
node node_modules/typescript/bin/tsc --noEmit
# A test that hangs fails at the timeout (its after hooks still run, so
# its workers are terminated) instead of stalling the run.
node --test --test-timeout=120000 "test/*.test.ts"
