#!/usr/bin/env bash
# The same candidate checks run locally and on every release CI host.
set -euo pipefail
cd "$(dirname "$0")/.."
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts -p 'test_release.py'
cargo fmt --all -- --check
for consumer in tests/embedding tests/portable tests/applications/*; do
    cargo fmt --manifest-path "$consumer/Cargo.toml" -- --check
done
# Published archives carry crate sources only: no website, Node or site tooling.
package_files=$(cargo package --workspace --list --allow-dirty --locked --offline)
if grep -E '(^|/)(site|node_modules)/|(^|/)package\.json$' <<<"$package_files"; then
    echo "error: a publishable crate packages the non-crate files listed above" >&2
    exit 1
fi
cargo test --workspace --all-features --locked --offline
cargo clippy --workspace --all-features --all-targets --locked --offline -- -D warnings
RUSTDOCFLAGS='-D warnings' cargo doc --workspace --all-features --no-deps --locked --offline
# Portable builds must not link to runtime-only items.
RUSTDOCFLAGS='-D warnings' cargo doc -p structfs-service --no-default-features --no-deps --locked --offline
RUSTDOCFLAGS='-D warnings' cargo doc -p structfs-state --no-default-features --no-deps --locked --offline
RUSTDOCFLAGS='-D warnings' cargo doc -p structfs-http --no-default-features --no-deps --locked --offline
RUSTDOCFLAGS='-D warnings' cargo doc -p structfs-http --no-default-features --features streaming --no-deps --locked --offline
RUSTDOCFLAGS='-D warnings' cargo doc -p structfs-http --no-deps --locked --offline
RUSTDOCFLAGS='-D warnings' cargo doc -p structfs-net --no-default-features --no-deps --locked --offline
# The network profile's portable core must build without the host edge.
cargo check -p structfs-net --no-default-features --locked --offline --target wasm32-unknown-unknown
# Avoid workspace feature unification hiding missing feature dependencies.
for feature in '' async typed persist net net-blocking net-streaming os service service-runtime state network network-edge full; do
    if [[ -z "$feature" ]]; then
        cargo check -p structfs --no-default-features --locked --offline
    else
        cargo check -p structfs --no-default-features --features "$feature" --locked --offline
    fi
done
# Standalone graphs catch native features leaking into browser-shared code.
cargo check --manifest-path tests/portable/Cargo.toml --locked --offline --target wasm32-unknown-unknown
cargo check --manifest-path tests/portable/Cargo.toml --locked --offline --features native
scripts/check-featherweight-release.sh
scripts/browser_host_test.sh
# The browser host's npm package, packed and installed as a consumer would.
scripts/check-browser-package.sh
