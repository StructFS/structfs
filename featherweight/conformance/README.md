# featherweight-conformance

Isotope conformance checks for Block authors, run on the Featherweight
runtime
([spec 16](https://github.com/StructFS/structfs/blob/main/isotope/spec/16-turns-and-checkpoints.md),
*Conformance*).

## The split check

A turn-driven Block promises **split invariance**: a turn ended early at
any count, in any unit it declares, and then continued, reaches the same
operations and the same state as the turn not split. The runtime relies on
it whenever it splits a turn — a seek or `until` by unit, a breakpoint, a
debugger's step — and cannot check it in general. A replay checks most of
it, but not which side of a split an operation stamped exactly at the
split's count falls on. `SplitCheck` does:

```rust,no_run
use featherweight_conformance::{Point, SplitCheck};

# async fn check() -> Result<(), featherweight_conformance::CheckError> {
let report = SplitCheck::new("guest.wasm")
    .args(["12000"])
    .seed(7)
    .run()
    .await?;
assert!(report.passed(), "{report}");
# Ok(()) }
```

It runs the guest on the reference runtime under `Seeded` determinism,
through a management store, recording its transcript, and holds every run
from its start (`start: "held"`) so breakpoints are in force from the first
turn:

- a **reference** run, with one breakpoint at the **horizon**, where the
  Block is held and checkpointed (`until`, or by default where a straight
  run began its last turn, the runs then going on to their ends);
- **split** runs, splitting the Block's turns at every count where the
  reference does work (each operation's stamp, in each declared unit, at
  most `work(n)` of them), a seeded `sample`, and explicit points (`at`),
  in batches of up to 63, both through breakpoints (limits, as a seek
  splits a turn) and through management steps from point to point.

Each split run is compared with the reference: operations and stamps
(turn lines aside), the checkpoint at the horizon (memory by page hash,
globals, `/iso` state, counters), and the end. A batch that diverges is
bisected, and the `Divergence` names the unit and count, the operation
index and what differed:

```text
split check: 29 point(s) (29 in ticks), horizon 2000 (held and checkpointed there), 7 run(s)
split at 100 (via limits) diverged: operation at operation 5
  straight: {"answer":{"found":{"parsed":[]}},"op":"read","path":"iso/server/requests/pending","stamp":200}
  split:    {"answer":{"found":{"parsed":[]}},"op":"read","path":"iso/server/requests/pending","stamp":100}
```

Memory is compared by the checkpoint's page names (SHA-256), never by its
bytes, so a guest with a 1 GiB memory costs one capture per run.

Scripted input (`console`), host stores for the definition's imports
(`imports`, made fresh per run) and runtime configuration (`configure`)
make the runs the guest needs; `SplitCheck::assembly` checks one Block of
a whole assembly.

From the command line:

```sh
fw check split guest.wasm --arg 12000 --seed 7
fw check split board.yaml --block board --until board_ms=1500 --sample 64
```

It exits 0 when every split matches, 1 naming the first that does not,
and 2 when the check cannot run.

## The host conformance kit

The other half of the conformance kit checks hosts rather than guests:
fixture guests with the transcripts and checkpoints every host must
produce or accept, indexed by `kit.json` in `featherweight-runtime`'s
packaged `tests/fixtures` (mirrored in the browser host). Spec 16's
*The host conformance kit* describes its case format;
`cargo test -p featherweight-runtime --test kit` runs it natively.
