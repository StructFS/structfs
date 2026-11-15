# Featherweight embedding release gate — September 12, 2026

> Dated record (2026-09-12), moved from `docs/` to `docs/history/`; not
> maintained. Current procedure is in [the release procedure](../releasing.md).

For the coordinated candidate use [the release procedure](../releasing.md),
[migration guide](../migration-0.2.md) and [Isotope compatibility matrix](../../isotope/RELEASE.md).
Historical counts below describe the earlier embedding gate. P0-A through P0-E
are now implemented; see the [latest application report](../design/2026-09-12-application-profiles-and-fixtures.md).

The next release can support external runtime adapters without private access.
The independent `tests/embedding` crate is the acceptance fixture: it registers
prepared non-Wasm code, serves a persistent instance, consumes a binary stream,
cancels a request's provider wait, rejects overload, serves a subsequent request,
and joins teardown. It uses only public APIs.

## Implemented release requirements

- Prepared artifact registration and a common `DriverContext` execution entry
  point for built-in and external drivers. The runtime never bridges a
  synchronous adapter: a blocking driver does its own blocking inside `execute`.
  Guest code starts in exactly two supported ways: `Runtime::instantiate` for
  assemblies, and `CoreWasmBlock::start_sync`/`start_async` for owned embedding.
- Separate reusable artifacts, persistent instances and request owners.
  Cooperative request cancellation, instance shutdown reports and panic cleanup
  are covered by tests. Unjoined native work retains its registration.
- Bounded consuming duplex streams with binary payloads, atomic chunks,
  backpressure, readiness, half-close and full release. Event/timer capacity is
  reserved before delivery. Response payloads remain charged until consumed.
- Stable live admission policies with revisioned snapshots; Wasmtime fuel and
  current/peak linear-memory measurements; bounded adapter-specific counters
  with explicit units. Measurements remain inspectable after termination.
- Read-only `iso/capabilities` and `iso/execution/budget`, request cancellation
  queries, and spec 13's separation of runtime-owned services from explicit
  grants. Existing mailbox paths are preserved.
- Actual Cargo archive verification, independent-consumer tests, packaged replay
  fixtures, the Wasm guest SDK feature modes (the SDK alone, and the reference
  kv block behind `reference-guest`), and strict documentation checks.
  The gate runs in CI and in release preflight. Workspace packaging is batched
  so unpublished local versions resolve together before any publication.

## Run the gates

```
cargo fetch --locked
rustup target add wasm32-unknown-unknown
scripts/check-featherweight-release.sh
```

The script needs bash, jq, tar and `python3` (3.9+, stdlib only, for the
independent Value v1 reference). Its Cargo operations are offline after dependency
fetching. It never publishes or tags. Extracted packages are patched together in
an isolated workspace; the consumer manifest has no source-checkout paths.
Every publishable archive is also checked with all targets enabled. This avoids
Cargo 1.96's temporary-registry hash failure in built-in batch verification while
still compiling actual package contents. Timestamp normalization is undone before building so cached test binaries cannot
retain paths into an earlier, removed extraction directory.

The complete workspace tests passed: 1,275 passed, zero failed, 23 ignored.
The archive gate passed 162 tests including documentation tests, with zero failures
and three ignored diagnostics. Workspace Clippy passed with warnings denied.
The full test suite required execution outside the macOS sandbox because existing
HTTP client tests use SystemConfiguration; the initial sandbox run failed there.

The 10,000-session capacity harness also passed two rounds: 494 ms and 479 ms
through teardown, with zero retained registrations, 26 process threads while
parked, approximately 1.02 GiB parked RSS and 264 MiB after release. This is the
lightweight Wasm/provider harness, not HTTP throughput or container capacity.

## API migration notes

- `AssemblyInstance::shutdown(timeout)` returns a report and works to one
  deadline for the whole tree (graceful until the halfway point, then
  immediate, then joining until the deadline). Hosts must not release instance
  reservations while `remaining` is nonempty.
- A runtime is configured once: build a `RuntimeConfig`, register builtins,
  loaders and prepared artifacts on it, then `Runtime::new(config)`. The
  `Runtime::with_*` builders, `Runtime::register_*`, `Runtime::with_handle` and
  `with_provider_limits` are gone.
- Blocks are observed through the read-only `BlockView` (`public_cell()`,
  `cell(name)`, `Namespace::cell()`); `BlockCell` and its mutators are
  runtime-internal. `AssemblyInstance::signal` returns false when delivery is
  rejected. Assembly calls own their correlation and resource cleanup,
  including on timeout or dropped futures.
- `Metering` has only the per-run fuel cap; epoch interruption is an engine
  setting (`CoreWasmEngine::with_epoch_interval`) honoured identically by the
  core binding and the component adapter.
- `HostStore` is asynchronous only; transcripts and the session log are
  written without blocking a runtime worker.
- Typed errors survive every boundary: the server protocol carries
  `no_route` and `invalid_argument`, spec 11 adds status -10 (invalid
  argument), and `protocol::ErrorKind` is the one table behind all of them.
- Malformed non-array assembly `wiring` now fails instead of being ignored.
- Binary streams consume data. The append-only `ByteStream` was never a
  substitute for a bounded connection buffer, and was removed in 0.5.

These API changes need the appropriate release version under the project's
versioning policy. This work does not publish crates or choose that version.

## Deliberate boundaries

Adapters and provider code are trusted host code; they must enforce or reject
requested policies, own and join any tasks, and report supported measurements.
A request timeout cannot undo an effect or forcibly interrupt unrelated work in
a shared interpreter. Fuel units are not CPU time, RSS, or emulated instructions.
Admission updates do not change a running guest's fuel or memory ceiling.

No container port, network listener manager, persistent filesystem, universal
snapshot ABI or debugger implementation is included. Spec 13 provides extension
points and contracts for that work. Existing ambient `iso` convenience services
remain a compatibility profile; newly granted network and configuration services
belong outside the reserved prefix.

## Proposed application-substrate release scope

The [value IR and application substrate design](../design/2026-09-11-application-substrate-and-value-ir.md)
proposes additional contracts and priorities for Ox and Horns: direct Serde
conversion, encoding fidelity, shared async routing, revisioned state and change
observation, resource ownership, and three external application fixtures. These
are proposed requirements, separate from the implemented gate results above.

The value-layer portion is now implemented: see the
[Value v1 implementation and migration report](../specs/value-v1-implementation.md).
The archive gate includes its core/Serde conformance tests, independent Python
canonical encoder, external application-state fixture, and guest codec feature
build. The [shared async service layer](../design/2026-09-11-shared-async-services.md)
now implements P0-B routing, scoped clients, and common call admission.

P0-C is implemented in [owned services](../design/2026-09-11-owned-services.md):
owned registrations, provider supervision, bounded results/tails, and provider
resources in Featherweight shutdown reports. Hosts must check `complete()` and
retain the cleanup supervisor while any resources remain. Revisioned state and
bounded observation are implemented as P0-D below.

P0-D is implemented in [revisioned state](../design/2026-09-12-revisioned-state.md).
The release gate now tests the packaged state provider/protocol, an external
projection/effect fixture, an actual guest import, and the `state` guest SDK build.
P0-E is implemented by the reactive-screen, streaming-gateway and
conversation-service archive consumers. Production application integration remains
a separate acceptance step.
