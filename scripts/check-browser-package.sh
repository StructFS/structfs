#!/usr/bin/env bash
# Check the browser host's npm package as it would be published, with an
# independent consumer. Never publishes. Offline: the package has no
# runtime dependencies, and the consumer is type-checked with the browser
# host's own dev dependencies (run scripts/prepare-release.sh first).
# Requires Node >= 23.6 (it runs the TypeScript consumer natively), npm and jq.
# Run from any directory: scripts/check-browser-package.sh
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
browser="$ROOT/featherweight/host/browser"
fixture="$ROOT/tests/browser-host-consumer"

fail() {
    echo "check-browser-package: $*" >&2
    exit 1
}

[[ -d "$browser/node_modules" ]] ||
    fail "missing browser dependencies; run scripts/prepare-release.sh first"

# The package's version is the workspace's.
workspace_version="$(cargo metadata --no-deps --format-version=1 --offline --manifest-path "$ROOT/Cargo.toml" |
    jq -r '.packages[] | select(.name == "featherweight-runtime") | .version')"
package_version="$(jq -r '.version' "$browser/package.json")"
[[ "$package_version" == "$workspace_version" ]] ||
    fail "package.json is $package_version, the workspace $workspace_version"

stage="$(mktemp -d "${TMPDIR:-/tmp}/featherweight-npm-XXXXXX")"
trap 'rm -rf "$stage"' EXIT

# What `npm publish` would upload (prepack builds dist/): the built
# entry points, their declarations, the README and LICENSE, and nothing
# else — no sources, tests, fixtures or demo.
echo "+ npm pack --dry-run"
listing="$(cd "$browser" && npm pack --dry-run --json --offline 2>/dev/null)"
files="$(jq -r '.[0].files[].path' <<<"$listing")"
unexpected="$(grep -Ev '^(dist/[a-z0-9-]+\.(js|d\.ts)|README\.md|LICENSE|package\.json)$' <<<"$files" || true)"
[[ -z "$unexpected" ]] || fail "the package would publish unexpected files: $unexpected"
for required in dist/index.js dist/index.d.ts dist/worker.js dist/net-worker.js README.md LICENSE; do
    grep -qx "$required" <<<"$files" || fail "the package would not publish $required"
done

# The tarball, installed into a fresh directory with no workspace links.
echo "+ npm pack"
tarball="$(cd "$browser" && npm pack --json --offline --pack-destination "$stage" 2>/dev/null | jq -r '.[0].filename')"
consumer="$stage/consumer"
mkdir -p "$consumer"
cp "$fixture/package.json" "$fixture/tsconfig.json" "$fixture/consumer.ts" "$consumer/"
echo "+ npm install $tarball"
(cd "$consumer" && npm install --offline --no-audit --no-fund --no-package-lock "$stage/$tarball" >/dev/null)
installed="$consumer/node_modules/featherweight-browser-host"
[[ -d "$installed" && ! -L "$installed" ]] || fail "the package installed as a link, not a copy"

# Its declarations type-check a strict consumer (skipLibCheck off).
echo "+ tsc (consumer)"
node "$browser/node_modules/typescript/bin/tsc" -p "$consumer/tsconfig.json" \
    --typeRoots "$browser/node_modules/@types"

# And it runs: an instance's turns, a step, an observation, a checkpoint
# and a restore, then a resident Block in the package's worker.
echo "+ node consumer.ts"
(cd "$consumer" && node consumer.ts "$browser/test/fixtures/turn-counter.wasm")

echo "Browser host package check passed; nothing published."
