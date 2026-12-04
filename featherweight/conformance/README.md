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
  quantum, its end, and the **horizon** (`until`, or by default the last
  count short of its end at which it does work). Given `until`, the probe
  stops there too, as every run does;
- a **reference** run under a host quantum so large that its turns end only
  where the guest's own returns end them (`RuntimeConfig::with_turn_quantum`),
  held and checkpointed at the horizon and, by default, going on to its end
  and held and checkpointed again one count before it (the late hold);
- **quantum** runs under other host quanta (`quanta`; by default the
  guest's own, one less, one making about seven turns before the horizon,
  and the largest prime at or below a sixtieth of it, whose turns begin
  across the guest's own periods), each checking every boundary it makes;
- **split** runs, splitting the guest's turns before the last hold at
  every count where the reference does work (each operation's stamp, in
  each declared unit, at most `work(n)` of them), just before and after
  and halfway past `near(n)` of them (8), a seeded `sample` (64), the
  count after the horizon and halfway to the late hold, and explicit
  points (`at`): in interleaved batches of up to 62 (one run of that
  many splits each) plus one dense batch of consecutive work counts, both
  through breakpoints (limits, as a seek splits a turn) and through
  management steps from point to point; then `pairs(n)` close pairs (6),
  a work count and one 1, 2 or a random distance on, each alone; and
  `singles(n)` points (4) each alone.

Each run is compared with the reference: operations and stamps (turn lines
aside), the checkpoints at the horizon and the late hold (memory by page
hash, globals, `/iso` state, counters), and the end. The pages of the
Block's declared caches are left out, and no other memory: a guest whose
engine keeps caches that depend on where turns end (decoded blocks,
traces, dead stack frames) places them in reserved page ranges and
declares them in its manifest, `"caches": [{"first": p, "pages": n}]`
(spec 16, *Declared caches*). The report lists the pages it left out
(`Report::cache_pages`, and a line of its `Display`). A cache that
changes what the guest does is still caught, where that shows (an
operation, a global, another page); undeclared memory is compared
strictly, and caches that would cover all of the guest's memory are
refused at load. A run that does not
finish in ten times the longer of the probe's and the reference's time
(plus 10 s, at most `timeout`) diverges. A run that diverges is bisected,
and the `Divergence` names the unit and count (or a minimal sub-batch
that diverged: every point in it needed), the operation index and what
differed:

```text
split check (stopped at its first divergence): 0 point(s) split (0 in ticks), quanta [843, 999, 1000], horizon 5900 (held and checkpointed there), 8 run(s)
quantum 1000: its boundary at 1000 (split alone) diverged at operation 15 (operation)
  straight: {"answer":{"found":{"parsed":[]}},"op":"read","path":"iso/server/requests/pending","stamp":1100}
  split:    {"answer":{"found":{"parsed":[]}},"op":"read","path":"iso/server/requests/pending","stamp":1000}
```

Only points actually split (a breakpoint hit, or a step landed on them)
count as checked; the rest are listed in `Report::skipped` with why.

**What is not covered.** Counts where the guest does no work are split
only near a few work counts, past the horizon and at the sample (raise
`--sample` and `--near` to cover more); split turns have the lengths the
batches, pairs, singles and quanta give, not every length; and state the
guest changes in its last count, after the late hold, is compared by its
operations and end only.

**Cost.** Every run starts afresh, re-runs the guest from its start to the
horizon (and to its end by default), and takes a full capture at each
hold: it hashes every non-zero page and copies it into that run's
in-memory archive, and once the page names are read the checkpoint is
released and its pages deleted. For a guest with a 1 GiB memory that is
about 1 GiB of SHA-256 per capture and up to 1 GiB more memory while one
is held, at peak about twice the guest's memory; the comparison itself
holds only page names. A check takes 2 + |quanta| + units × (ways ×
(⌈points / 62⌉ + 1) + pairs + singles) runs (30 for 256 work counts in
one unit with the defaults, about 346 points with the near, sample and
past-horizon counts), and about 12 more, and a drop-one pass, to narrow a
divergence.

For a large guest, give a horizon (`--until`): it drops the late hold and
the run past the horizon, so each run, the probe included, stops there,
and operations are compared up to it. To cover more counts where the
guest does no work, add small prime quanta (`--quantum 89 --quantum 97
…`), one run each.

**A guest that never finishes** (a server, waiting on its network for
good) has no end to find, so it needs a horizon: with `--until` it is
checked up to it like any other. Without one, the default horizon needs
the probe's end, and the check is refused (`CheckError::Unfinished`, exit
2) once the probe has not finished within the timeout (`--timeout`, 120 s
by default), naming `--until`.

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
