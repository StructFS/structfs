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
debugger's step — and whenever a host picks a turn's budget, and cannot
check it in general. A replay checks most of it, but not which side of a
split an operation stamped exactly at the split's count falls on.
`SplitCheck` does:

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

- a **probe** run, straight with the guest's own quantum: its units, its
  quantum, and the **horizon** (`until`, or by default the last count short
  of its end at which it does work);
- a **reference** run under a host quantum so large that its turns end only
  where the guest's own returns end them, held and checkpointed at the
  horizon (and, by default, going on to its end);
- **quantum** runs under other host quanta (`quanta`; by default the
  guest's own, one less, and one making about seven turns before the
  horizon), each checking every boundary it makes;
- **split** runs, splitting the guest's turns below the horizon at every
  count where the reference does work (each operation's stamp, in each
  declared unit, at most `work(n)` of them), a seeded `sample`, and
  explicit points (`at`), in interleaved batches of up to 63 (one run of
  that many splits each), both through breakpoints (limits, as a seek
  splits a turn) and through management steps from point to point; and
  `singles(n)` points split alone.

Each run is compared with the reference: operations and stamps (turn lines
aside), the checkpoint at the horizon (memory by page hash, globals,
`/iso` state, counters), and the end. A run that does not finish in time
diverges. A batch that diverges is bisected, and the `Divergence` names
the unit and count, the operation index and what differed:

```text
split check (stopped at its first divergence): 0 point(s) split (0 in ticks), quanta [843, 999, 1000], horizon 5900 (held and checkpointed there), 8 run(s)
quantum 1000: its boundary at 1000 (split alone) diverged at operation 15 (operation)
  straight: {"answer":{"found":{"parsed":[]}},"op":"read","path":"iso/server/requests/pending","stamp":1100}
  split:    {"answer":{"found":{"parsed":[]}},"op":"read","path":"iso/server/requests/pending","stamp":1000}
```

Only points actually split (a breakpoint hit, or a step landed on them)
count as checked; the rest are listed in `Report::skipped` with why.

**Cost.** Every run starts afresh, re-runs the guest from its start to the
horizon (and to its end by default), and takes one full capture there: it
hashes every non-zero page and holds a copy in that run's in-memory
archive until the run ends. For a guest with a 1 GiB memory that is about
1 GiB of SHA-256 and up to 1 GiB more memory per run, at peak twice the
guest's memory; the comparison itself holds only page names. A check
takes 2 + |quanta| + units × ways × ⌈points / 63⌉ + units × singles runs
(19 for 256 work counts in one unit with the defaults), and about 12 more
to narrow a divergence.

Scripted input (`console`), host stores for the definition's imports
(`imports`, made fresh per run) and runtime configuration (`configure`)
make the runs the guest needs; `SplitCheck::assembly` checks one Block of
a whole assembly.

From the command line:

```sh
fw check split guest.wasm --arg 12000 --seed 7
fw check split board.yaml --block board --until board_ms=1500 --sample 64
```

It exits 0 when every run matches, 1 naming the first that does not, and
2 when the check cannot run.

## The host conformance kit

The other half of the conformance kit checks hosts rather than guests:
fixture guests with the transcripts and checkpoints every host must
produce or accept, indexed by `kit.json` in `featherweight-runtime`'s
packaged `tests/fixtures` (mirrored in the browser host). Spec 16's
*The host conformance kit* describes its case format;
`cargo test -p featherweight-runtime --test kit` runs it natively.
