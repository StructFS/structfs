#!/usr/bin/env bash
# Check the browser host's npm package as it would be published, with an
# independent consumer. Never publishes. Offline: the package has no
# runtime dependencies, and the consumer is type-checked with the browser
# host's own dev dependencies (run scripts/prepare-release.sh first).
# Requires Node within the package's `engines` and able to run the
# TypeScript consumer natively (22.18+ or 23.6+), npm, jq and cargo.
# Run from any directory: scripts/check-browser-package.sh
# BROWSER_PACKAGE_DIR overrides the package checked (default: the
# checkout's featherweight/host/browser), so a broken copy can prove the
# check fails loudly. BROWSER_PACKAGE_OUT, when set to a directory, keeps
# the tarball this check packed and tested there once every check passed:
# scripts/release.py publishes exactly that file.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
browser="${BROWSER_PACKAGE_DIR:-$ROOT/featherweight/host/browser}"
fixture="$ROOT/tests/browser-host-consumer"
deps="$ROOT/featherweight/host/browser/node_modules"

fail() {
    echo "check-browser-package: $*" >&2
    exit 1
}

[[ -d "$deps" ]] ||
    fail "missing browser dependencies; run scripts/prepare-release.sh first"
[[ -d "$browser/node_modules" ]] || fail "$browser has no node_modules"

# The package's version is the workspace's.
workspace_version="$(cargo metadata --no-deps --format-version=1 --offline --manifest-path "$ROOT/Cargo.toml" |
    jq -r '.packages[] | select(.name == "featherweight-runtime") | .version')"
package_version="$(jq -r '.version' "$browser/package.json")"
[[ "$package_version" == "$workspace_version" ]] ||
    fail "package.json is $package_version, the workspace $workspace_version"

# The Node running this check is within the package's `engines` (the check
# certifies only versions it runs on), and runs the TypeScript consumer
# natively: type stripping is on by default from 22.18 on the 22 line and
# from 23.6.
floor="$(jq -r '.engines.node' "$browser/package.json" | sed -n 's/^>=\([0-9][0-9.]*\)$/\1/p')"
[[ -n "$floor" ]] || fail "engines.node is not a plain '>=' floor"
at_least() {
    node -e '
      const [want, have] = [process.argv[1], process.versions.node].map((v) => v.split(".").map(Number));
      for (let i = 0; i < 3; i += 1) {
        if ((have[i] ?? 0) !== (want[i] ?? 0)) process.exit((have[i] ?? 0) > (want[i] ?? 0) ? 0 : 1);
      }' "$1"
}
at_least "$floor" || fail "node $(node --version) is below the package's engines floor $floor"
major="$(node -p 'process.versions.node.split(".")[0]')"
case "$major" in
    22) strip=22.18.0 ;;
    23) strip=23.6.0 ;;
    *) strip=0 ;;
esac
at_least "$strip" || fail "node $(node --version) cannot run the TypeScript consumer (needs 22.18+ or 23.6+)"
echo "+ node $(node --version) (engines >=$floor)"

stage="$(mktemp -d "${TMPDIR:-/tmp}/featherweight-npm-XXXXXX")"
trap 'rm -rf "$stage"' EXIT

# Build first, its diagnostics visible: a type error fails here, by name.
echo "+ npm run build"
(cd "$browser" && npm run build) || fail "the package does not build"

# Every built module comes from a current source (the build cleans dist/,
# so nothing stale ships).
modules() {
    local dir="$1" ext="$2" f
    for f in "$dir"/*"$ext"; do
        f="$(basename "$f" "$ext")"
        [[ "$f" == *.d || "$f" == serve ]] || echo "$f"
    done | sort
}
sources="$(modules "$browser" .ts)"
built="$(modules "$browser/dist" .js)"
[[ "$sources" == "$built" ]] ||
    fail "dist/ does not match the sources: $(diff <(echo "$sources") <(echo "$built") | tr '\n' ' ')"

# What `npm publish` would upload: the built entry points, their
# declarations, the README and LICENSE, and nothing else — no sources,
# tests, fixtures or demo. npm's own diagnostics go to a log printed on
# failure.
npm_log="$stage/npm.log"
pack() {
    (cd "$browser" && npm pack --json --offline "$@" 2>"$npm_log") ||
        fail "npm pack $* failed:$(printf '\n')$(cat "$npm_log")"
}
check_files() {
    local files="$1" unexpected required
    unexpected="$(grep -Ev '^(dist/[a-z0-9-]+\.(js|d\.ts)|README\.md|LICENSE|package\.json)$' <<<"$files" || true)"
    [[ -z "$unexpected" ]] || fail "the package would publish unexpected files: $unexpected"
    for required in dist/index.js dist/index.d.ts dist/worker.js dist/net-worker.js README.md LICENSE; do
        grep -qx "$required" <<<"$files" || fail "the package would not publish $required"
    done
}
echo "+ npm pack --dry-run"
listing="$(pack --dry-run)"
files="$(jq -r '.[0].files[].path' <<<"$listing")" || fail "npm pack --dry-run answered no file list"
check_files "$files"

# The tarball, installed into a fresh directory with no workspace links.
# Its own file list passes the same check: it is the file a release publishes.
echo "+ npm pack"
tarball="$(pack --pack-destination "$stage" | jq -r '.[0].filename')" || fail "npm pack answered no tarball"
[[ -f "$stage/$tarball" ]] || fail "npm pack wrote no $tarball"
packed="$(tar -tzf "$stage/$tarball")" || fail "cannot list $tarball"
check_files "$(sed 's|^package/||' <<<"$packed" | grep -v '/$' || true)"
consumer="$stage/consumer"
mkdir -p "$consumer"
cp "$fixture/package.json" "$fixture/tsconfig.json" "$fixture/consumer.ts" "$fixture/worker-scope.ts" "$consumer/"
echo "+ npm install $tarball"
(cd "$consumer" && npm install --offline --no-audit --no-fund --no-package-lock "$stage/$tarball" >/dev/null 2>"$npm_log") ||
    fail "npm install failed:$(printf '\n')$(cat "$npm_log")"
installed="$consumer/node_modules/featherweight-browser-host"
[[ -d "$installed" && ! -L "$installed" ]] || fail "the package installed as a link, not a copy"

# Its declarations type-check a strict consumer (skipLibCheck off).
echo "+ tsc (consumer)"
node "$deps/typescript/bin/tsc" -p "$consumer/tsconfig.json" --typeRoots "$deps/@types"

# Importing the root has no side effects, even in a browser worker scope.
echo "+ node worker-scope.ts"
(cd "$consumer" && node worker-scope.ts)

# And it runs: an instance's turns, a step, an observation, a checkpoint,
# a restore and an export/import, then a resident Block in the package's
# worker.
echo "+ node consumer.ts"
(cd "$consumer" && node consumer.ts "$ROOT/featherweight/host/browser/test/fixtures/turn-counter.wasm")

if [[ -n "${BROWSER_PACKAGE_OUT:-}" ]]; then
    cp "$stage/$tarball" "$BROWSER_PACKAGE_OUT/" || fail "cannot keep $tarball in $BROWSER_PACKAGE_OUT"
    echo "+ kept $BROWSER_PACKAGE_OUT/$tarball"
fi

echo "Browser host package check passed; nothing published."
