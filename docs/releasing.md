# Coordinated release procedure

StructFS and Featherweight **0.5.0** are published, as is namecode 0.2.0
(namecode is independently versioned); the registry confirmed every package on
2026-11-30. 0.4.0 was paired with the Isotope 2026-09-14 specification
snapshot. This checkout is versioned **0.6.0** (not yet published); namecode
has no changes since 0.2.0 and stays at that version. `structfs-handles` and
`structfs-profiles` were merged into `structfs-service` and `structfs-state`
and end at 0.4.0; they are no longer workspace members or release candidates. Never
overwrite an existing publication. [Registry status](release-status.md) records
exact-version availability; repeat verification immediately before publication.

The 0.5 packages were verified as published on 2026-11-30, and the 0.4 packages
on 2026-09-16. Historical validation
records in [history/](history/) describe their dated workloads and do not certify
this revision. See [0.4 implementation decisions](design/2026-09-14-coherent-contracts.md)
and [migration](migration-0.4.md) for the 0.4 contracts; 0.5 work is guided by
the [2026-09-17 code audit](code-audit-2026-09-17.md), and the 0.6 changes are
in the [0.6 migration guide](migration-0.6.md).

## Candidate verification

For the 0.6 release, acceptance is local: the complete release dry-run, rebuilt
browser-host tests, and review of the resulting artifacts. Remote CI status is not
a prerequisite for this release. This does not claim validation on other hosts.

Use Rust 1.96+, Python 3.9+ (stdlib only), jq, Node 25.9.0 and npm:

```sh
rustup target add wasm32-unknown-unknown
scripts/prepare-release.sh
scripts/release.sh --plan
scripts/release.sh --dry-run
```

The wasm32 target is required twice over: the archive gate builds guests
for it, and `featherweight/tests/kernel.rs` (a checkout-only test, left out
of the `featherweight` package) builds the guest SDK's `kernel` example for
it inside `cargo test` — `scripts/quality_gates.sh` checks for the target
first and names the `rustup` fix.

The plan is read-only and offline. The gate runs release-driver regressions,
formatting (including external consumers), all-feature workspace tests and Clippy,
strict workspace docs, isolated facade feature checks, and actual extracted-archive
consumer verification. The archive gate checks guest feature modes, portable profiles, the independent
portable HTTP/service consumer (`tests/portable`, also built for wasm32), detached regressions, release-mode path validation,
and the real loopback disconnect lifecycle example. It never publishes or tags. On macOS the HTTP tests need ordinary
SystemConfiguration access, so a restricted execution sandbox may prevent them
from initializing.

`prepare-release.sh` fetches locked dependencies for the workspace and every
standalone consumer, then installs the browser host's locked npm dependencies.
The standalone lockfiles can resolve versions absent from the workspace cache.
`scripts/quality_gates.sh` checks first, offline, that none of them is stale
after a workspace dependency change (`cargo metadata --locked --offline` per
consumer, again online when the cache lacks a crate), and names the fix.
`check-release.sh` remains offline for Cargo checks and rebuilds `kv.wasm` before
running the browser host's TypeScript and Node tests. An existing ignored Wasm
file is never sufficient evidence of a passing release.

For the optional documentation-site artifact, run `CI=true site/build.sh` locally
with wasm-pack and pnpm installed. Here `CI=true` makes dependency installation
noninteractive; the command builds locally and does not deploy anything. The site
uses frozen npm dependency resolution and a locked Cargo build.

The existing CI workflows remain additional automation. Windows and actual browser
engines are not certified by local macOS and Node tests.

Review changelog, migration guide, spec matrix, packaged README links and ignored
tests. The seven ignored `featherweight-runtime` tests regenerate committed fixtures
(six: `protocol.rs` `regenerate_error_kinds`, `tests/console.rs`
`regenerate_console_probe`, and `tests/transcript.rs`'s rust, seeded, poll
and repeat-cap fixtures) or print scheduling diagnostics (one,
`seed_sweep_diversity_report`); `featherweight`'s three are the browser
fixtures' `regenerate` (`tests/browser_network.rs`) and two network
benchmarks (`tests/net_bench.rs`); the two ignored `structfs-http`
redirect tests bind loopback sockets and are run by hand (`--ignored`) where that is
permitted; no gate runs them. The `structfs-net` edge tests, `structfs-repl`'s
edge `network` mount tests (`network_store`) and `featherweight`'s
network tests are not ignored: they bind 127.0.0.1 on ephemeral ports in every
gate, so a sandbox that forbids loopback sockets fails them. Ignored documentation snippets are illustrative and are not executed
acceptance tests. The 10,000-session capacity harness is an explicit additional
performance run, not a substitute for latency/throughput measurements of a real
production provider. Record hardware, toolchain, workload, latency and memory
units with any published performance claim.

The browser host is also an npm package, `featherweight-browser-host`, at the
workspace version. `check-release.sh` ends with `scripts/check-browser-package.sh`,
which is offline and never publishes: it checks that `package.json` carries the
workspace version and that the running Node is within its `engines` floor,
builds the package visibly (a type error fails by name), checks `dist/`
against the sources, runs `npm pack --dry-run` and refuses a file list beyond
`dist/`, the README and LICENSE (npm's diagnostics are printed when a pack
fails), then installs the packed tarball into a fresh directory with no
workspace links, type-checks the independent consumer
`tests/browser-host-consumer` against its declarations, checks that importing
the package root in a browser worker scope registers nothing, and runs the
consumer under Node: an instance's turns, a step, an observation, a
checkpoint, a restore, an export into a fresh store and import there, and a
resident Block in the package's worker entry.

The six independent consumers are the repository’s acceptance fixtures and run
against extracted archives. One of them, `tests/applications/lean-host`, takes
`featherweight-runtime` without its default features; the gate also builds and
tests it, and the runtime's own suite, alone, so the other consumers' features
do not unify into it. Ox/Horns migration tests require their own environments;
application-specific adoption is separate from this local crate release acceptance.

## Registry preflight and publication

```sh
scripts/release.sh --dry-run
```

Preflight queries exact sparse-index versions and fails on registry errors. Only
HTTP 404 means no crate exists. A local tag never proves registry publication.
Dry-run runs the complete archive gate rather than individually dry-running crates
whose new sibling dependencies are not published yet. `--skip-gates` is only for
an unchanged tree whose complete gates already passed.

`--crate NAME` and `--exclude NAME` are repeatable. Selection does not silently add
other crates. Dependencies omitted from the plan must have their exact local candidate version
already published and unyanked; Cargo verifies resolution again before uploading
each package. Review the full
plan when coordinated dependency versions change.

After the candidate passes the local gates and review, commit it on main with a clean tree.
Actual publication is a separate, deliberate action:

```sh
scripts/release.sh
```

Cargo uses the configured registry credentials. The driver publishes in dependency
order, waits for the exact version to become visible, then creates its annotated
crate tag; the npm package follows the crates ([below](#the-npm-package)). `--propagation-delay` is the maximum visibility wait in seconds, not a
blind sleep. The driver does not push tags or publish websites.

When crates.io rejects an upload with HTTP 429 and a recognized "Please try
again after" UTC date, the driver waits until that date (plus two seconds), then
retries the same crate. It prints progress every 30 seconds and checks that HEAD
and the working tree are unchanged before each attempt. Retries are limited to
three per crate and one hour per wait. Unknown retry formats, longer waits and
other failures still abort; ambiguous upload failures are not retried automatically.
Ctrl-C stops a wait; rerun the release later to resume from registry state.
See [crates.io rate limits](https://crates.io/docs/rate-limits).

On partial failure, rerun preflight: already published exact versions are skipped;
yanked versions stop the release. If upload succeeded but tag creation did not,
verify the uploaded source commit and create the missing tag manually (the npm
package's tag is checked and created by a rerun; see [below](#the-npm-package)). Never infer
which source was uploaded from an unverified local tag or recreate tags blindly.

### The npm package

The driver releases the browser host's npm package, `featherweight-browser-host`,
as one more package of the plan, listed after the crates. Its `package.json`
version must be the workspace's; the plan refuses a mismatch. `--crate
featherweight-browser-host` selects it alone, with no crate: the package depends on
no crate, so that run neither checks nor waits for the same-version crates on
crates.io. `--exclude featherweight-browser-host` leaves it out.

Preflight reads the npm registry's document for the package
(`https://registry.npmjs.org/featherweight-browser-host`) and looks for the exact
version. Every lookup carries a unique query parameter, because the registry's CDN
caches the document, a 404 included, for minutes. Only HTTP 404 means the package
does not exist; any other failure stops the release. A deprecated version, or one
unpublished from npm, stops the release: npm never lets a version number be reused,
so a defective one is deprecated (`npm deprecate`) and corrected by a new version.

The archive gate's `scripts/check-browser-package.sh` keeps the tarball it packed,
installed and ran the consumer against (in a temporary directory, through
`BROWSER_PACKAGE_OUT`); the tarball's own file list passes the same allowed-files
check as `npm pack --dry-run`. The driver prints the tarball's integrity (its
sha512, as npm's `dist.integrity` spells it). The dry run passes that tarball to
`npm publish --dry-run --access public`; it never needs credentials. With
`--skip-gates` the package check still runs on its own, since it builds the
tarball.

Publication uses your existing npm login and never handles tokens. It runs `npm
whoami` before the gates, so a missing login stops it before anything is uploaded,
and again just before the npm upload, since a login can expire during the gates and
the crates. Once every crate has succeeded, it checks again that HEAD and the
working tree are unchanged, runs `npm publish <tarball> --access public` on that
same tarball, waits for the exact version to become visible within
`--propagation-delay` and for the registry's `dist.integrity` to equal the tested
tarball's, and creates the annotated tag `featherweight-browser-host/v<version>`,
following the crates' tag scheme. `whoami`, both `npm publish` calls and the
registry reads all name `https://registry.npmjs.org/`, whatever your npm
configuration's registry is.

Run publication from a terminal, with its output not piped (no `| tee`): npm asks
for your one-time password there, and without a terminal it fails with `EOTP` after
the crates are published. That failure, an expired login (`E401`) or any other npm
failure after the crates is recovered by rerunning the driver: the published crates
are skipped.

**npm recovery.** When the npm version is already published but its tag is missing
(the upload succeeded and then the wait, the tag or the run stopped), a rerun from
the same commit builds and tests the tarball again, which is byte for byte
reproducible, and compares its integrity with the registry's `dist.integrity`. On a
match it creates the missing tag without publishing again; on a mismatch it refuses
and prints both digests. A published version whose tag exists is skipped. To check
by hand, compare `npm view featherweight-browser-host@<version> dist.integrity`
with the `tarball integrity` line a dry run prints at the same commit (npm's own
`npm notice integrity:` line abbreviates the digest).

## After publication

In a fresh directory outside the checkout, install the versioned CLI and run its
shell; create a consumer with exact published dependencies and no workspace patches.
Repeat the application smoke tests against registry-only dependencies. Confirm
`npm view featherweight-browser-host@<version> version` answers the version, then
run `tests/browser-host-consumer` against the registry: copy it into a fresh
directory, `npm install featherweight-browser-host@<version>`, and run `node
consumer.ts <path to turn-counter.wasm>`. Verify docs.rs
builds, README rendering and supported feature pages. Update the changelog and
checkout release-status notices using confirmed registry results; packaged READMEs
describe the version’s API without embedding an unpublished-status claim. Push the reviewed crate tags,
tag the Isotope snapshot, and publish the matching specification site and changelog.
If a package is defective, assess yanking and publish a corrected new version;
publication is not rolled back by deleting a Git tag.

## Registry status record

Run `python3 scripts/release.py --status` to verify selected package versions,
the npm package's among them (each row names its registry), and
regenerate `docs/release-status.json` and its Markdown projection. It never
publishes. The publication command refreshes this record after successful
publication; if a publication attempt stops partway, run `--status` to record the
partial state before retrying. Missing versions, published versions and yanked
versions are distinct. Link current readiness documentation to this record rather
than inferring publication from local tags or old changelog wording.
