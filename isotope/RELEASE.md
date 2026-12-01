# Isotope 2026-09-14 specification candidate

Status: accompanies the published 0.4.0 crates; the specification snapshot
itself is not tagged. Registry evidence is maintained in [release status](../docs/release-status.md).

The normative source is `isotope/spec/`. This snapshot accompanies StructFS and Featherweight 0.4.0.
The 0.5.0 crates are published (verified against the registry on 2026-11-30)
and ship the specification edits made since the snapshot up to that release.
This checkout's crates are versioned 0.6.0 (not yet published); later
specification edits ship with that release. Isotope is a specification, not a Cargo
package. A future specification tag must identify the reviewed implementation
commit; this work does not create or publish a tag. Site builds copy the normative source; do not
edit generated site chapters independently.

## Independent version domains

| Contract | Candidate |
| --- | --- |
| Isotope specification snapshot | 2026-09-14 |
| StructFS / Featherweight crates | 0.4.0 (published); 0.5.0 (published); 0.6.0 in this checkout, unpublished |
| StructFS Value and canonical tagged JSON | v1 |
| Core-Wasm binding | Spec 11 in this snapshot; exactly `structfs.read` and `structfs.write` imports |
| Optional capability profiles | v1, discovered per provider |

This snapshot does not introduce runtime negotiation of a whole-spec version.
Deployers pin compatible runtime/SDK versions and check required profile versions.
Unknown required profiles must fail explicitly. Additive specification clarification
can retain a profile version; incompatible payload or semantic changes require a
new profile/binding contract and migration notes. A crate version alone does not
prove every optional specification feature is implemented.

## Conformance evidence

| Contract | Executable evidence in this repository |
| --- | --- |
| Paths, composition and namespaces (03) | `packages/core-store` conformance/unit tests; `featherweight/runtime/tests/assembly_integration.rs` |
| Value fidelity and protocol results (06, 11) | `packages/serde-store/tests/value_v1.rs`, independent `reference_value_v1.py`, runtime Wasm echo tests |
| Lifecycle/server ownership (05, 07, 13) | runtime `embedding_resources.rs`, `overload.rs`; service `ownership.rs`; external embedding consumer |
| WASI shim (10) | runtime `wasi_tower.rs` |
| Determinism/replay (12) | runtime `transcript.rs` and browser-host shared fixtures |
| Revisioned state (14) | state `state.rs`, `protocol.rs`; runtime `state_service.rs` |
| Interactive and operation profiles (14) | state `tests/profiles_interactive.rs`, `tests/profiles_operation.rs`; all three external application consumers |
| Console, watches and the unified mailbox (09) | runtime `console.rs` unit tests and `tests/console.rs` (cross-host console probe); `featherweight/tests/tty.rs` (`fw` on a pseudo-terminal: modes, size, hang-up, signals); `featherweight/tests/kernel.rs` (a wasm kernel on one parked thread); browser `console.test.ts`, `kernel.test.ts` |
| Repeated operations in transcripts (12) | runtime `transcript.rs` (unit and integration), shared `poll-recorded.jsonl` and `repeat-cap.jsonl` fixtures; browser `repeat.test.ts` |
| Network profile (15) | `structfs-net` `conformance::check_network` over every provider, edge tests on loopback; `featherweight/tests/network.rs`; browser `network.test.ts` and the generated parity/scenario fixtures (`featherweight/tests/browser_network.rs`) |

This matrix identifies evidence, not full certification of every normative sentence.
Release acceptance is local ([release procedure](../docs/releasing.md)): the
release dry-run and rebuilt browser-host tests on the releasing host, at Rust
1.96+. The *Release readiness* CI workflow
(`.github/workflows/featherweight-embedding.yml`) additionally runs
`scripts/check-release.sh` on Linux and macOS at Rust 1.96 and stable; it is
additional automation, not a release prerequisite. Guest builds target
`wasm32-unknown-unknown`. Browser-host checks execute under Node; cross-engine DOM,
worker residency, Windows adapters, production sockets, durable recovery and OS
process isolation are outside this candidate's certification.

The application fixtures use bounded fake network/process providers and a journal
with explicitly limited recovery guarantees. Read the
[application evidence](../docs/design/2026-09-12-application-profiles-and-fixtures.md)
before transferring those claims to an application.

## 0.4 contract additions and support

Owned recoverable hosting is a native core-Wasm embedding API. The component
adapter implements the full driver context with joined blocking execution; it
and the browser host do not expose the new owned host-state recovery API. No
adapter may claim it implements a policy merely because it accepts the same
Wasm imports. Pin the 2026-09-14 snapshot with 0.4 runtime/SDKs; older handwritten
server responses without explicit presence must be rebuilt or adapted.

Value v1 and existing optional profile versions remain unchanged. Store conventions
apply at exposed interfaces; internal snapshot and mutation representations remain
implementation choices. See [0.4 migration](../docs/migration-0.4.md).

The September 15 adoption supplement adds optional codec diagnostics and joined
handle cleanup integration. See [supplement validation](../docs/history/release-validation-supplement-2026-09-15.md)
for the current candidate evidence, including file-recovery tests and their limits.
