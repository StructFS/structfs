#!/usr/bin/env bash
set -euo pipefail

# Quality gates for StructFS
#
# IMPORTANT: If you modify this script, ensure coverage instructions
# remain useful for Claude Code debugging sessions.

MIN_COVERAGE=90

# Files that are intentionally untestable (real I/O, entry points). Keep in
# sync with EXCLUDED_FILES in coverage.sh.
EXCLUDED_FILES=(
    "packages/repl/src/host/terminal.rs"
    "packages/repl/src/lib.rs"
    "packages/repl/src/main.rs"
    "featherweight/guest"
)

# featherweight/tests/kernel.rs builds a wasm guest: the target must be
# installed, or the tests fail. Say so up front, with the fix.
printf "wasm32 target: "
if command -v rustup &> /dev/null &&
    ! rustup target list --installed | grep -qx wasm32-unknown-unknown; then
    echo "MISSING"
    echo ""
    echo "featherweight's kernel tests build a guest for wasm32-unknown-unknown."
    echo "Install it with: rustup target add wasm32-unknown-unknown"
    exit 1
fi
echo "ok"

# The standalone consumers under tests/ (scripts/check-release.sh builds them
# with --locked) keep lockfiles of their own, which a dependency change in
# the workspace can leave stale. Check them first, offline: it takes seconds.
# When the cache lacks a crate one needs (a fresh clone, say), check that one
# again online, which fetches what it needs as `cargo test --locked` would.
printf "consumer lockfiles: "
manifests=()
for manifest in tests/*/Cargo.toml tests/applications/*/Cargo.toml; do
    # An unmatched pattern stays as written: skip it.
    [[ -f "$manifest" ]] && manifests+=("$manifest")
done
if [[ ${#manifests[@]} -eq 0 ]]; then
    echo "FAILED"
    echo ""
    echo "No standalone consumer found under tests/: run from the checkout root."
    exit 1
fi
stale() {
    echo "FAILED"
    echo ""
    echo "$(dirname "$1")/Cargo.lock is stale. Update it with:"
    echo "  cargo update --workspace --manifest-path $1"
    echo "and commit the lockfile."
    echo ""
    echo "$2"
    exit 1
}
for manifest in "${manifests[@]}"; do
    if out=$(cargo metadata --locked --offline --format-version 1 \
        --manifest-path "$manifest" 2>&1 >/dev/null); then
        continue
    fi
    if grep -q "because --locked was passed" <<<"$out"; then
        stale "$manifest" "$out"
    fi
    if grep -qi "offline" <<<"$out" &&
        out=$(cargo metadata --locked --format-version 1 \
            --manifest-path "$manifest" 2>&1 >/dev/null); then
        continue
    fi
    if grep -q "because --locked was passed" <<<"$out"; then
        stale "$manifest" "$out"
    fi
    echo "FAILED"
    echo ""
    echo "Could not check $manifest (offline, then online):"
    echo ""
    echo "$out"
    exit 1
done
echo "ok"

printf "fmt: "
if cargo fmt --all -- --check >/dev/null 2>&1; then
    echo "ok"
else
    echo "FAILED"
    echo ""
    echo "Formatting drift detected. The release script gates on --check too,"
    echo "so this would block publish. Run 'cargo fmt --all' and re-commit."
    exit 1
fi

printf "clippy: "
cargo clippy --workspace --all-features --all-targets --locked --quiet -- -D warnings
echo "ok"

printf "test: "
if ! test_output=$(cargo test --workspace --all-features --locked 2>&1); then
    echo "$test_output"
    exit 1
fi
# Count passed/failed/ignored from all "test result:" lines
passed=$(echo "$test_output" | grep -o '[0-9]* passed' | awk '{sum += $1} END {print sum+0}')
failed=$(echo "$test_output" | grep -o '[0-9]* failed' | awk '{sum += $1} END {print sum+0}')
ignored=$(echo "$test_output" | grep -o '[0-9]* ignored' | awk '{sum += $1} END {print sum+0}')

if [[ "$failed" -gt 0 ]]; then
    echo "FAILED ($passed passed, $failed failed, $ignored ignored)"
    echo "$test_output"
    exit 1
else
    echo "ok ($passed passed, $ignored ignored)"
fi

# The lean runtime (featherweight-runtime without its default features:
# no YAML, host terminal or parallel compilation) must build, lint and pass
# its own suite: `--workspace --all-features` above never compiles it.
printf "lean runtime: "
cargo clippy -p featherweight-runtime --no-default-features --all-targets --locked --quiet -- -D warnings
if ! lean_output=$(cargo test -p featherweight-runtime --no-default-features --locked 2>&1); then
    echo "$lean_output"
    exit 1
fi
echo "ok"

printf "coverage: "
if ! command -v cargo-llvm-cov &> /dev/null; then
    echo "skipped (cargo-llvm-cov not installed)"
else
    # Build exclusion regex from EXCLUDED_FILES
    exclude_regex=$(IFS='|'; echo "${EXCLUDED_FILES[*]}")

    # Run coverage and cache results for debugging
    COVERAGE_DIR="target/coverage"
    mkdir -p "$COVERAGE_DIR"

    cov_output=$(cargo llvm-cov --workspace --all-features --locked --ignore-filename-regex "$exclude_regex" 2>&1)
    echo "$cov_output" > "$COVERAGE_DIR/coverage_summary.txt"

    # Extract coverage from TOTAL line
    total_line=$(echo "$cov_output" | grep "^TOTAL" || true)
    if [[ -z "$total_line" ]]; then
        echo "error (could not find TOTAL line)"
        exit 1
    fi

    # TOTAL format: TOTAL  regions  missed  pct%  ...
    coverage=$(echo "$total_line" | awk '{print $4}' | tr -d '%')

    if [[ -z "$coverage" ]]; then
        echo "error (could not parse coverage)"
        exit 1
    fi

    # Compare as integers (bash doesn't do float comparison)
    cov_int=${coverage%.*}
    if [[ "$cov_int" -lt "$MIN_COVERAGE" ]]; then
        echo "FAILED (${coverage}% < ${MIN_COVERAGE}%)"
        echo ""
        echo "=========================================="
        echo "COVERAGE FAILURE - DEBUGGING INSTRUCTIONS"
        echo "=========================================="
        echo ""
        echo "Current coverage: ${coverage}% (target: ${MIN_COVERAGE}%)"
        echo ""
        echo "To diagnose and fix coverage gaps efficiently:"
        echo ""
        echo "1. See top coverage gaps (sorted by impact):"
        echo "   ./scripts/coverage.sh gaps --skip-tests"
        echo ""
        echo "2. See uncovered lines in a specific file:"
        echo "   ./scripts/coverage.sh file <filename> --skip-tests"
        echo ""
        echo "3. Focus on files with most uncovered lines first."
        echo "   Exclude these intentionally untestable files:"
        for f in "${EXCLUDED_FILES[@]}"; do
            echo "   - $f"
        done
        echo ""
        echo "4. Common patterns needing tests:"
        echo "   - Error handling branches (Err(e) => ...)"
        echo "   - Edge cases in parsing/validation"
        echo "   - Fallback/default branches"
        echo ""
        echo "5. After adding tests, verify with:"
        echo "   ./scripts/coverage.sh --clean"
        echo ""
        echo "TOP GAPS:"
        echo "$cov_output" | grep -E "^(packages/|featherweight/)" | \
            awk -v threshold="$MIN_COVERAGE" '
            {
                file = $1
                missed = $3
                pct = $4
                gsub(/%/, "", pct)
                if (pct + 0 < threshold + 0) {
                    printf "  %6s  %4d missed regions  %s\n", pct "%", missed, file
                }
            }' | sort -t'%' -k1 -n | head -10
        echo ""
        exit 1
    else
        echo "ok (${coverage}%)"
    fi
fi
