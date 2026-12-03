#!/usr/bin/env bash
# Check actual Cargo archives with an independent consumer. Never publishes.
# Requires bash (3.2+), cargo with cached dependencies, the
# wasm32-unknown-unknown target, jq, tar, cmp and python3 (3.9+, stdlib only,
# for the independent Value v1 reference implementation).
# Run from any directory: scripts/check-featherweight-release.sh
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

run() {
    echo "+ $*"
    "$@"
}

fail() {
    echo "check-featherweight-release: $*" >&2
    exit 1
}

# Membership test: in_list NEEDLE ITEM...
in_list() {
    local needle="$1" item
    shift
    for item in "$@"; do
        [[ "$item" == "$needle" ]] && return 0
    done
    return 1
}

# Cross-host fixtures must be packaged without drifting from the browser copy.
fixtures="$ROOT/featherweight/runtime/tests/fixtures"
shopt -s dotglob
for source in "$ROOT"/featherweight/host/browser/test/fixtures/*; do
    cmp -s "$source" "$fixtures/$(basename "$source")" ||
        fail "fixture drift: $(basename "$source")"
done
shopt -u dotglob

metadata="$(cargo metadata --no-deps --format-version=1 --offline)"
target_directory="$(jq -r '.target_directory' <<<"$metadata")"
packages=()
while IFS= read -r package; do
    packages+=("$package")
done < <(jq -r '.packages[] | select(.publish != []) | .name' <<<"$metadata")
[[ ${#packages[@]} -gt 0 ]] || fail "no publishable packages found"

version_of() {
    local version
    version="$(jq -r --arg name "$1" '.packages[] | select(.name == $name) | .version' <<<"$metadata")"
    [[ -n "$version" && "$version" != null ]] || fail "no version for package $1"
    echo "$version"
}

crate_dir() {
    local version
    version="$(version_of "$1")"
    echo "$1-$version"
}

# Batch packaging uses Cargo's temporary registry for unpublished local versions.
package_args=(cargo package --allow-dirty --no-verify --offline)
for package in "${packages[@]}"; do
    package_args+=(-p "$package")
done
run "${package_args[@]}"

stage="$(mktemp -d "${TMPDIR:-/tmp}/featherweight-packages-XXXXXX")"
trap 'rm -rf "$stage"' EXIT

dirs=()
for name in "${packages[@]}"; do
    dirname="$(crate_dir "$name")"
    tar -xzf "$target_directory/package/$dirname.crate" -C "$stage"
    # Cargo archives normalize mtimes. With a shared target cache, restoring
    # those old timestamps can incorrectly reuse binaries from a deleted
    # extraction directory, including their embedded CARGO_MANIFEST_DIR.
    find "$stage/$dirname" -type f -exec touch {} +
    dirs+=("$dirname")
    # Cargo's normalized manifest must contain no source-checkout references.
    # `cargo metadata --no-deps` on the extracted crate parses the normalized
    # manifest offline (no workspace or registry access is needed), and its
    # dependency list already flattens normal, dev, build and target-specific
    # tables, so any dependency with a `path` is a leak.
    leaks="$(cargo metadata --manifest-path "$stage/$dirname/Cargo.toml" \
        --no-deps --format-version=1 --offline |
        jq -c '.packages[].dependencies[] | select(.path != null) | {name, kind, target, path}')"
    [[ -z "$leaks" ]] || fail "$name packages path dependencies: $leaks"
done

consumers=(embedding reactive-screen streaming-gateway conversation-service portable lean-host)
consumer_args=()
for name in "${consumers[@]}"; do
    case "$name" in
        embedding | portable) origin="$ROOT/tests/$name" ;;
        *) origin="$ROOT/tests/applications/$name" ;;
    esac
    consumer="$stage/$name"
    mkdir -p "$consumer"
    cp -R "$origin/src" "$consumer/src"
    if [[ -d "$origin/examples" ]]; then
        cp -R "$origin/examples" "$consumer/examples"
    fi
    # Drop the standalone `[workspace]` marker and the checkout path so the
    # consumer resolves the extracted archives through [patch.crates-io].
    sed -e '/^\[workspace\]$/d' -e 's/, path = "[^"][^"]*"//g' \
        "$origin/Cargo.toml" >"$consumer/Cargo.toml"
    consumer_package="$(sed -n 's/^name = "\(.*\)"$/\1/p' "$consumer/Cargo.toml" | head -n 1)"
    [[ -n "$consumer_package" ]] || fail "no package name in $origin/Cargo.toml"
    consumer_args+=(-p "$consumer_package")
done

{
    printf '[workspace]\nresolver = "2"\nmembers = ['
    separator=""
    for member in "${dirs[@]}" "${consumers[@]}"; do
        printf '%s"%s"' "$separator" "$member"
        separator=", "
    done
    printf ']\n\n[patch.crates-io]\n'
    for name in "${packages[@]}"; do
        printf '%s = { path = "%s" }\n' "$name" "$(crate_dir "$name")"
    done
} >"$stage/Cargo.toml"
cp -p "$ROOT/Cargo.lock" "$stage/Cargo.lock"

staged() {
    echo "+ $*"
    (cd "$stage" && CARGO_TARGET_DIR="$ROOT/target/package-embedding-check" "$@")
}

# The runtime-facing crates whose own test suites run against the archives.
# structfs-http runs separately with --all-features; the facade runs through
# its examples. A listed name that is not a publishable package fails loudly
# rather than silently shrinking the gate.
tested_args=()
for name in featherweight featherweight-runtime featherweight-conformance \
    structfs-core-store structfs-serde-store structfs-service \
    structfs-json-store featherweight-guest structfs-state structfs-net; do
    in_list "$name" "${packages[@]}" || fail "$name is not a publishable package"
    tested_args+=(-p "$name")
done

# Verify every publishable archive, not just the runtime dependency subset.
# Building the extracted workspace avoids Cargo's temporary-registry hash
# lookup failure during built-in batch verification on Cargo 1.96.
staged cargo check --offline --workspace --all-targets
staged cargo run --locked --offline -p structfs --example quickstart
staged cargo run --locked --offline -p structfs --features persist --example typed_persist
staged cargo test --offline "${tested_args[@]}" "${consumer_args[@]}"
staged cargo test --locked --offline -p structfs-http --all-features
staged cargo run --locked --offline -p structfs-service --example typed_tail
# Independent stdlib-only Python implementation of Value v1 (Python 3.9+).
staged python3 "$stage/$(crate_dir structfs-serde-store)/tests/reference_value_v1.py"
staged cargo run --locked --offline -p featherweight-external-embedding-check --example cancelled_http
staged cargo test --locked --offline -p structfs-core-store --release construction_boundary_tests
staged cargo test --locked --offline -p structfs-serde-store --features async --test detached_contracts
staged cargo check --offline -p structfs-portable-consumer-check --target wasm32-unknown-unknown
staged cargo check --offline -p structfs-portable-consumer-check --features native
staged cargo clippy --locked --offline "${consumer_args[@]}" --all-targets -- -D warnings
# The lean runtime on its own: built beside the other consumers its
# features unify with theirs, so the lean host and the runtime without its
# default features (no YAML, host terminal or parallel compilation) are
# also built and tested alone.
staged cargo test --locked --offline -p featherweight-lean-host-check
staged cargo test --locked --offline -p featherweight-runtime --no-default-features
# State (with profiles) and the service core must build without the native
# runtime stack, including for wasm.
staged cargo test --locked --offline -p structfs-state --no-default-features
staged cargo build --locked --offline -p structfs-state --no-default-features --target wasm32-unknown-unknown
staged cargo build --locked --offline -p structfs-service --no-default-features --target wasm32-unknown-unknown
staged cargo build --locked --offline -p structfs-net --no-default-features --target wasm32-unknown-unknown
guest_build=(cargo build --locked --offline -p featherweight-guest --target wasm32-unknown-unknown)
staged "${guest_build[@]}"
staged "${guest_build[@]}" --features reference-guest
staged "${guest_build[@]}" --no-default-features --features value-codecs
staged "${guest_build[@]}" --features value-codecs --example kernel
staged "${guest_build[@]}" --no-default-features --features state
# The lean guest: no default features, raw byte operations only. It must
# build, and depend on nothing (no serde).
staged "${guest_build[@]}" --no-default-features
staged "${guest_build[@]}" --no-default-features --example bytes_echo
# Captured first, so a failing `cargo tree` fails the gate (set -e) rather
# than pass as an empty list; wasm32's dependencies are the ones that ship.
lean_tree=$(staged cargo tree --locked --offline -p featherweight-guest --no-default-features \
    --target wasm32-unknown-unknown -e normal --prefix none)
lean_deps=$(printf '%s\n' "$lean_tree" |
    grep -v -e '^+ ' -e '^featherweight-guest ' -e '^$' || true)
[ -z "$lean_deps" ] || fail "the lean featherweight-guest has dependencies: $lean_deps"
RUSTDOCFLAGS="-D warnings" staged cargo doc --locked --offline --no-deps --workspace --all-features

echo "Featherweight package embedding gate passed; nothing published."
