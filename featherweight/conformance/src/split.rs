//! The split-invariance check
//! ([spec 16](https://github.com/StructFS/structfs/blob/main/isotope/spec/16-turns-and-checkpoints.md),
//! *Continuation and split invariance*, *The split check*).
//!
//! A turn-driven Block promises that a turn ended early, at a target in
//! any declared unit (by its budget, a `turn_limit` or a step), and
//! continued, reaches the same memory, mutable globals, boundary
//! operations and counters as the turn not split. The runtime relies on it
//! whenever it splits a turn (a seek or `until` by unit, a breakpoint, a
//! step) and whenever a host picks a turn's budget, and cannot check it in
//! general. A replay checks most of it, but not which side of a split an
//! operation stamped exactly at the split's count falls on. This check
//! does.
//!
//! [`SplitCheck`] runs a guest on the reference runtime, under `Seeded`
//! determinism, through a management store, recording its transcript,
//! every run spawned held so its breakpoints are in force from its first
//! turn:
//!
//! 1. a **probe** run, straight through with the Block's own quantum: its
//!    units, its quantum (its first turn's budget), its end, and the
//!    **horizon**: the caller's ([`SplitCheck::until`]), or by default the
//!    last count in the primary unit, short of its end, at which it does
//!    work. Given a horizon, the probe stops there too, as every run does,
//!    so a guest that never finishes (a server) is checked up to it; with
//!    none, a probe that does not finish within the timeout is refused
//!    ([`CheckError::Unfinished`], naming `until`);
//! 2. the **reference** run, with a host quantum of [`REFERENCE_QUANTUM`]
//!    (so its turns end only where the Block goes idle, stops or finishes,
//!    and at its holds), held and checkpointed at the horizon and, by
//!    default, going on to its end, held and checkpointed once more one
//!    count before it (the **late** hold);
//! 3. **quantum** runs, the reference with the Block's own quantum and
//!    others ([`SplitCheck::quanta`]): every turn boundary a quantum makes
//!    is a split the reference does not have;
//! 4. **split** runs, the reference with its turns also split at chosen
//!    counts in one declared unit, all before the last hold: every count
//!    where the reference does work (each operation's stamp in that unit),
//!    the counts just before and after a seeded handful of them and halfway
//!    to the next ([`SplitCheck::near`]), a seeded sample, the count after
//!    the horizon and halfway to the late hold, and explicit points. They
//!    are split through breakpoints (limits, as a seek or `until` splits a
//!    turn) and through steps from point to point, in interleaved batches
//!    (batch `i` of `k` takes points `i`, `i + k`, `i + 2k`, …: split
//!    turns several points long), plus one dense batch of consecutive work
//!    counts (split turns one work period long); then close pairs, a work
//!    count and one 1, 2 or a random distance on ([`SplitCheck::pairs`]:
//!    split turns that short), and a seeded handful of points each split
//!    alone (a split turn as long as the reference's).
//!
//! Each run is compared with the reference: the Block's operations and
//! their stamps (turn and turned lines aside: they record the runtime's
//! calls), its checkpoints at the horizon and at the late hold (memory by
//! its content-addressed pages, mutable globals, `/iso` state and
//! counters), and its end (exit code, last stamp). The pages of the Block's
//! declared caches (its manifest's `caches`, spec 16, *Declared caches*)
//! are left out of the memory compared, and nothing else. Every point is before
//! the last hold, so a split's effect on state is seen there. A run that
//! does not finish in time diverges (`"end"`). A diverging batch is
//! bisected to the one point that diverges alone, or to the smallest
//! sub-batch that diverged, and the [`Divergence`] names its unit and
//! count, the operation index and what differed. Points a run could not
//! split (already passed, or stepped over) are reported in
//! [`Report::skipped`], never as checked.
//!
//! **What is not covered.** Counts where the guest does no work are split
//! only near a few work counts and at the sample; the turn lengths a split
//! makes are those the batches, pairs, singles and quanta give, not every
//! length; state the guest changes after the late hold (in its last count)
//! is compared by its operations and end only.
//!
//! **Cost.** Every run starts a fresh runtime and re-runs the guest from
//! its start to the horizon (and on to its end by default), and takes one
//! capture at each hold that hashes every non-zero page of its memory and
//! copies it into that run's in-memory archive; once the page names are
//! read, the checkpoint is released and its pages deleted. For a guest
//! with a 1 GiB memory that is about 1 GiB of SHA-256 per capture and up
//! to 1 GiB more RAM while a capture is held, at peak about twice the
//! guest's memory. The comparison itself holds no memory bytes, only page
//! names. A check takes
//! `2 + |quanta| + units × (ways × (⌈points / batch⌉ + 1) + pairs + singles)`
//! runs, plus about 2·log2(batch) and a drop-one pass more to narrow a
//! divergence: with the defaults (4 quanta, 62 points a batch, both ways,
//! 6 pairs, 4 singles), 256 work counts in one unit (with the sample, near
//! and tail counts, about 346 points) take `2 + 4 + 2 × 7 + 6 + 4 = 30`
//! runs. For a large guest, [`SplitCheck::until`]
//! drops the late hold and the run past the horizon, and the other knobs
//! trade points for runs.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use featherweight_runtime::{
    host_store, transcript, BlockState, BlockView, Determinism, HostStore, ManagementStore,
    Runtime, RuntimeConfig, ScriptedStdio, Stdio, TranscriptMode, TranscriptProvider,
};
use structfs_core_store::{
    DetachedReader, DetachedWriter, Error, Path, PathComponent, Record, Value,
};
use structfs_json_store::{LogStore, MemoryAppendBacking};

/// The most split points one run carries. A Block holds at most 64
/// breakpoints (spec 16, *Breakpoints*), and the horizon and the late
/// hold take one each.
pub const MAX_BATCH: usize = 62;

/// How many of the counts where the guest does work are checked per unit
/// by default (evenly spaced when there are more).
pub const DEFAULT_MAX_WORK: usize = 256;

/// The reference run's host quantum (spec 16, *The manifest*: the host
/// chooses each budget): large enough that its turns end only where the
/// Block goes idle, stops or finishes, or at a breakpoint.
pub const REFERENCE_QUANTUM: u64 = 1 << 48;

/// How many points per unit are also split alone by default.
pub const DEFAULT_SINGLES: usize = 4;

/// How many counts per unit are drawn at random below the horizon by
/// default: counts where the guest does no work are checked only by
/// these and by [`DEFAULT_NEAR`]'s.
pub const DEFAULT_SAMPLE: usize = 64;

/// How many close pairs of stops (a work count and one 1, 2 or a random
/// distance below the next work count after it) are split per unit by
/// default, each pair alone.
pub const DEFAULT_PAIRS: usize = 6;

/// Around how many work counts per unit the counts just before and after,
/// and halfway to the next, are split by default.
pub const DEFAULT_NEAR: usize = 8;

/// A count in one of the Block's units: `unit` names a declared unit
/// (`None`: the primary unit, `turn_stamp`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Point {
    /// The unit, or `None` for the primary.
    pub unit: Option<String>,
    /// The count.
    pub at: u64,
}

impl Point {
    /// `at` in the primary unit.
    pub fn primary(at: u64) -> Self {
        Self { unit: None, at }
    }

    /// `at` in `unit`.
    pub fn in_unit(unit: impl Into<String>, at: u64) -> Self {
        Self {
            unit: Some(unit.into()),
            at,
        }
    }

    /// The breakpoint payload (spec 16, *Breakpoints*).
    fn breakpoint(&self) -> Value {
        let mut map = BTreeMap::from([("at".to_string(), Value::Unsigned(self.at))]);
        if let Some(unit) = &self.unit {
            map.insert("unit".to_string(), Value::from(unit.as_str()));
        }
        Value::Map(map)
    }
}

impl std::str::FromStr for Point {
    type Err = String;

    /// `N` (the primary unit) or `UNIT=N`.
    fn from_str(text: &str) -> Result<Self, String> {
        let (unit, n) = match text.rsplit_once('=') {
            Some((unit, n)) if !unit.is_empty() => (Some(unit.to_string()), n),
            Some(_) => return Err(format!("'{text}': a unit name precedes '='")),
            None => (None, text),
        };
        let at = n
            .parse()
            .map_err(|_| format!("'{text}': the count is a non-negative integer"))?;
        Ok(Self { unit, at })
    }
}

impl std::fmt::Display for Point {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.unit {
            Some(unit) => write!(f, "{unit}={}", self.at),
            None => write!(f, "{}", self.at),
        }
    }
}

/// How a run ends the Block's turns early.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Via {
    /// A breakpoint at each point: the runtime trims the turn that crosses
    /// it with a budget, or a `turn_limit` in another unit, exactly as a
    /// seek or `until` by unit splits it.
    Limits,
    /// A breakpoint at the batch's first point, then one management `step`
    /// to each following point, as a debugger steps (a step after an idle
    /// return is not a continuation, so the remaining points become
    /// breakpoints there). A stepped continuation's `iso/turn/woke` reads
    /// `step` where a budget one reads `budget`; a Block must not act
    /// differently for it, and this is how that is checked. The batch's
    /// first point is split by its breakpoint, so a divergence it alone
    /// causes is named at the second (a limits run names it at the first).
    Steps,
    /// No breakpoints: every ordinary turn's budget is this host quantum,
    /// so its turns end where the reference's do not.
    Quantum(u64),
}

impl std::fmt::Display for Via {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Via::Limits => f.write_str("limits"),
            Via::Steps => f.write_str("steps"),
            Via::Quantum(q) => write!(f, "quantum {q}"),
        }
    }
}

/// Why a check could not run (as opposed to a [`Divergence`], which is
/// what it found).
#[derive(Debug)]
pub enum CheckError {
    /// The runtime refused the guest or a management write.
    Store(Error),
    /// The guest exports no `turn`: it has no turns to split.
    NotTurnDriven(String),
    /// A unit the Block does not declare.
    UnknownUnit(String),
    /// The probe or the reference run did not reach its end or horizon in
    /// time (a split run that does not is a [`Divergence`]).
    Timeout(String),
    /// With no horizon given, the probe run did not finish within the
    /// timeout: a guest that never finishes (a server) needs one
    /// ([`SplitCheck::until`], `--until`).
    Unfinished {
        /// The Block's transcript key.
        key: String,
        /// How long the probe ran.
        waited: Duration,
    },
    /// The probe or the reference run failed: there is nothing to compare
    /// with.
    ReferenceFailed(String),
}

impl std::fmt::Display for CheckError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CheckError::Store(e) => write!(f, "{e}"),
            CheckError::NotTurnDriven(key) => write!(
                f,
                "block '{key}' is run-driven (it exports no turn): it has no turns to split"
            ),
            CheckError::UnknownUnit(unit) => {
                write!(f, "the block declares no unit '{unit}'")
            }
            CheckError::Timeout(what) => write!(f, "timed out: {what}"),
            CheckError::Unfinished { key, waited } => write!(
                f,
                "block '{key}' did not finish within {waited:?}, and with no horizon every run \
                 goes on to its end: give a guest that never finishes a horizon, --until \
                 [UNIT=]N (SplitCheck::until), where every run stops; a slow guest that does \
                 finish, more time (--timeout)"
            ),
            CheckError::ReferenceFailed(why) => write!(f, "the reference run failed: {why}"),
        }
    }
}

impl std::error::Error for CheckError {}

impl From<Error> for CheckError {
    fn from(e: Error) -> Self {
        CheckError::Store(e)
    }
}

/// The first difference a run showed from the reference run.
#[derive(Clone, Debug, PartialEq)]
pub struct Divergence {
    /// The split point it was narrowed to (through steps, the target of
    /// the step that diverged; for a quantum, the boundary whose split
    /// diverged alone); `None` when the batch diverged together but no one
    /// of its points did alone.
    pub point: Option<Point>,
    /// The batch of points that diverged (empty for a quantum run that no
    /// single boundary explains).
    pub batch: Vec<Point>,
    /// How the turns were split.
    pub via: Via,
    /// The index of the first operation that differed, counting the
    /// Block's operations from 0 (turn and turned lines are not counted);
    /// `None` when the operations agreed and the state did not.
    pub operation: Option<u64>,
    /// What differed: `"operation"`, `"missing operation"`, `"extra
    /// operation"`, a checkpoint field (`"memory page 2"`, `"global
    /// calls"`, `"iso.clock"`, `"stamp"`), `"end"` (a run that ended
    /// otherwise, or did not finish in time), `"exit code"`.
    pub what: String,
    /// The reference run's side (an operation line, a field's value).
    pub straight: Option<Value>,
    /// The split run's side.
    pub split: Option<Value>,
}

impl std::fmt::Display for Divergence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.point, self.via) {
            (Some(point), Via::Quantum(q)) => {
                write!(f, "quantum {q}: its boundary at {point} (split alone)")?
            }
            (None, Via::Quantum(q)) => write!(f, "quantum {q}")?,
            (Some(point), via) => write!(f, "split at {point} (via {via})")?,
            (None, via) => {
                let batch: Vec<String> = self.batch.iter().map(ToString::to_string).collect();
                write!(
                    f,
                    "splits at {} together (via {via}; no one of them alone)",
                    batch.join(", ")
                )?
            }
        }
        match self.operation {
            Some(op) => write!(f, " diverged at operation {op} ({})", self.what)?,
            None => write!(f, " diverged: {}", self.what)?,
        }
        let side = |v: &Option<Value>| {
            v.as_ref()
                .map(render)
                .unwrap_or_else(|| "(none)".to_string())
        };
        write!(
            f,
            "\n  straight: {}\n  split:    {}",
            side(&self.straight),
            side(&self.split)
        )
    }
}

/// A point that was chosen but not split, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skipped {
    /// The point.
    pub point: Point,
    /// Why it was not split: at 0 or not before the horizon, in a unit
    /// not split, or passed before its breakpoint or step (a coarse unit
    /// stepping over it).
    pub why: String,
}

/// What a check did, and what it found.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    /// The Block's primary unit.
    pub primary: String,
    /// The units split in.
    pub units: Vec<String>,
    /// Where every run was held, checkpointed and compared.
    pub horizon: Point,
    /// Whether the reference run reached the horizon (`false`: it finished
    /// first, and the runs compared their ends).
    pub held_at_horizon: bool,
    /// The Block's own quantum (its first turn's budget in the probe).
    pub quantum: Option<u64>,
    /// The host quanta whose runs were compared.
    pub quanta: Vec<u64>,
    /// The memory pages left out of every comparison: the Block's declared
    /// caches (spec 16, *Declared caches*). Empty when it declares none.
    pub cache_pages: BTreeSet<u64>,
    /// The points split, in every way asked for (each actually split:
    /// its breakpoint hit, or its step landed on it).
    pub points: Vec<Point>,
    /// Points chosen but not split, with why.
    pub skipped: Vec<Skipped>,
    /// The runs the check took, the probe and reference included.
    pub runs: usize,
    /// The first divergence, if any.
    pub divergence: Option<Divergence>,
}

impl Report {
    /// Whether no run diverged.
    pub fn passed(&self) -> bool {
        self.divergence.is_none()
    }
}

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut per_unit: BTreeMap<&str, usize> = BTreeMap::new();
        for point in &self.points {
            *per_unit
                .entry(point.unit.as_deref().unwrap_or(&self.primary))
                .or_default() += 1;
        }
        let counts: Vec<String> = self
            .units
            .iter()
            .map(|unit| format!("{} in {unit}", per_unit.get(unit.as_str()).unwrap_or(&0)))
            .collect();
        let quanta: Vec<String> = self.quanta.iter().map(ToString::to_string).collect();
        writeln!(
            f,
            "split check{}: {} point(s) split ({}), quanta [{}], horizon {} ({}), {} run(s)",
            if self.divergence.is_some() {
                " (stopped at its first divergence)"
            } else {
                ""
            },
            self.points.len(),
            counts.join(", "),
            quanta.join(", "),
            self.horizon,
            if self.held_at_horizon {
                "held and checkpointed there"
            } else {
                "the run finished first"
            },
            self.runs
        )?;
        if !self.cache_pages.is_empty() {
            writeln!(
                f,
                "{} page(s) left out as declared caches: {}",
                self.cache_pages.len(),
                page_ranges(&self.cache_pages)
            )?;
        }
        for skipped in &self.skipped {
            writeln!(f, "skipped {}: {}", skipped.point, skipped.why)?;
        }
        match &self.divergence {
            None => write!(f, "split invariant at every point"),
            Some(divergence) => write!(f, "{divergence}"),
        }
    }
}

/// Pages as ranges, `7, 100-103`.
fn page_ranges(pages: &BTreeSet<u64>) -> String {
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    for page in pages {
        match ranges.last_mut() {
            Some((_, end)) if *end + 1 == *page => *end = *page,
            _ => ranges.push((*page, *page)),
        }
    }
    ranges
        .iter()
        .map(|(first, last)| match first == last {
            true => first.to_string(),
            false => format!("{first}-{last}"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// A fresh console for each run.
type ConsoleFactory = Arc<dyn Fn() -> ScriptedStdio + Send + Sync>;
/// Fresh host stores for each run.
type ImportsFactory = Arc<dyn Fn() -> HashMap<String, HostStore> + Send + Sync>;
/// A change to each run's runtime configuration.
type Configure = Arc<dyn Fn(RuntimeConfig) -> RuntimeConfig + Send + Sync>;

/// The split-invariance check of one turn-driven Block (the module
/// documentation says what it runs and compares).
///
/// ```no_run
/// # async fn check() -> Result<(), featherweight_conformance::CheckError> {
/// use featherweight_conformance::{Point, SplitCheck};
/// let report = SplitCheck::new("guest.wasm")
///     .args(["12000"])
///     .seed(7)
///     .until(Point::primary(6000))
///     .run()
///     .await?;
/// assert!(report.passed(), "{report}");
/// # Ok(()) }
/// ```
#[derive(Clone)]
pub struct SplitCheck {
    definition: serde_json::Value,
    base_dir: PathBuf,
    block: String,
    key: String,
    seed: u64,
    console: Option<ConsoleFactory>,
    imports: Option<ImportsFactory>,
    configure: Option<Configure>,
    until: Option<Point>,
    max_work: usize,
    sample: usize,
    sample_seed: u64,
    singles: usize,
    pairs: usize,
    near: usize,
    explicit: Vec<Point>,
    units: Option<Vec<String>>,
    via: Vec<Via>,
    quanta: Option<Vec<u64>>,
    batch: usize,
    timeout: Duration,
}

/// One run's plan.
#[derive(Clone, Copy)]
struct Plan<'a> {
    quantum: Option<u64>,
    horizon: Option<&'a Point>,
    /// A second hold past the horizon, one count before the end.
    late: Option<&'a Point>,
    splits: &'a [Point],
    via: Via,
    finish: bool,
    /// Whether its holds are checkpointed (the probe's are not: nothing
    /// compares them).
    checkpoint: bool,
    timeout: Duration,
}

impl SplitCheck {
    /// Check the guest artifact at `artifact` (a core-wasm module named
    /// `*.wasm`, binary or text), loaded as `fw` loads a Block's artifact:
    /// its manifest is its own `manifest` export. It runs alone, as block
    /// `guest` of an assembly `split` (transcript key `split/guest`).
    pub fn new(artifact: impl Into<PathBuf>) -> Self {
        let artifact = artifact.into();
        let base_dir = artifact
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_default();
        let file = artifact
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let definition = serde_json::json!({
            "assembly": "split",
            "blocks": {"guest": {"artifact": file}},
            "public": "guest",
        });
        Self::assembly(definition, base_dir, "guest")
    }

    /// Check block `block` (a top-level Block's name) of the assembly
    /// `definition` (spec 02, as JSON), its artifacts resolved against
    /// `base_dir`. Its other Blocks run alongside, unsplit.
    pub fn assembly(
        definition: serde_json::Value,
        base_dir: impl Into<PathBuf>,
        block: impl Into<String>,
    ) -> Self {
        let block = block.into();
        let assembly = definition
            .get("assembly")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let key = format!("{assembly}/{block}");
        Self {
            definition,
            base_dir: base_dir.into(),
            block,
            key,
            seed: 0,
            console: None,
            imports: None,
            configure: None,
            until: None,
            max_work: DEFAULT_MAX_WORK,
            sample: DEFAULT_SAMPLE,
            sample_seed: 0,
            singles: DEFAULT_SINGLES,
            pairs: DEFAULT_PAIRS,
            near: DEFAULT_NEAR,
            explicit: Vec::new(),
            units: None,
            via: vec![Via::Limits, Via::Steps],
            quanta: None,
            batch: MAX_BATCH,
            timeout: Duration::from_secs(120),
        }
    }

    /// The guest's arguments (`iso/self/args`), for [`Self::new`]'s Block.
    pub fn args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        let args: Vec<serde_json::Value> = args
            .into_iter()
            .map(|arg| serde_json::Value::String(arg.into()))
            .collect();
        if let Some(block) = self.definition["blocks"].get_mut(&self.block) {
            if let Some(name) = block.as_str().map(str::to_string) {
                *block = serde_json::json!({"artifact": name});
            }
            block["args"] = serde_json::Value::Array(args);
        }
        self
    }

    /// The `Seeded` determinism seed every run uses (default 0).
    pub fn seed(mut self, seed: u64) -> Self {
        self.seed = seed;
        self
    }

    /// A console for each run, the same script every time (scripted
    /// input). Without one, no console is attached.
    pub fn console(mut self, console: impl Fn() -> ScriptedStdio + Send + Sync + 'static) -> Self {
        self.console = Some(Arc::new(console));
        self
    }

    /// Host stores the definition's imports bind to, made fresh for each
    /// run (a store shared between runs would answer the second run
    /// differently).
    pub fn imports(
        mut self,
        imports: impl Fn() -> HashMap<String, HostStore> + Send + Sync + 'static,
    ) -> Self {
        self.imports = Some(Arc::new(imports));
        self
    }

    /// Adjust each run's runtime configuration (an engine with a raised
    /// memory limit, a registered loader). Transcripts, determinism and
    /// the turn quantum are the check's.
    pub fn configure(
        mut self,
        configure: impl Fn(RuntimeConfig) -> RuntimeConfig + Send + Sync + 'static,
    ) -> Self {
        self.configure = Some(Arc::new(configure));
        self
    }

    /// The horizon: every run, the probe included, stops there, held, and
    /// is checkpointed and compared (its operations up to it); points are
    /// chosen below it. Without one, it is the last count in the primary
    /// unit at which a straight run does work, and every run goes on from
    /// it to its end (its operations and end compared too). A guest that
    /// never finishes needs one: without it, the check is refused
    /// ([`CheckError::Unfinished`]) once the probe has not finished within
    /// the timeout.
    pub fn until(mut self, horizon: Point) -> Self {
        self.until = Some(horizon);
        self
    }

    /// Check at most `max` of the counts where the guest does work, per
    /// unit, evenly spaced when there are more ([`DEFAULT_MAX_WORK`] by
    /// default; 0 checks none).
    pub fn work(mut self, max: usize) -> Self {
        self.max_work = max;
        self
    }

    /// Also check `n` counts per unit drawn at random, below the horizon,
    /// from `seed`.
    pub fn sample(mut self, n: usize, seed: u64) -> Self {
        self.sample = n;
        self.sample_seed = seed;
        self
    }

    /// Also split `n` of the chosen points per unit alone, one run each,
    /// drawn from the sample seed ([`DEFAULT_SINGLES`] by default).
    pub fn singles(mut self, n: usize) -> Self {
        self.singles = n;
        self
    }

    /// Also split `n` close pairs of stops per unit, each pair alone: a
    /// work count, and a count 1, 2 or a random distance short of the next
    /// work count after it ([`DEFAULT_PAIRS`] by default).
    pub fn pairs(mut self, n: usize) -> Self {
        self.pairs = n;
        self
    }

    /// Also split the counts just before and after, and halfway to the
    /// next, of `n` seeded work counts per unit ([`DEFAULT_NEAR`] by
    /// default).
    pub fn near(mut self, n: usize) -> Self {
        self.near = n;
        self
    }

    /// Also check `point`.
    pub fn at(mut self, point: Point) -> Self {
        self.explicit.push(point);
        self
    }

    /// Split only in these units (by default, every declared unit).
    pub fn units(mut self, units: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.units = Some(units.into_iter().map(Into::into).collect());
        self
    }

    /// How turns are split at the chosen points (by default, both ways,
    /// each in its own runs). A [`Via::Quantum`] here is ignored: quanta
    /// are [`Self::quanta`].
    pub fn via(mut self, via: impl IntoIterator<Item = Via>) -> Self {
        self.via = via
            .into_iter()
            .filter(|via| !matches!(via, Via::Quantum(_)))
            .collect();
        self
    }

    /// The host quanta to compare runs under (each one run). By default:
    /// the Block's own quantum, one less (coprime with it), one that makes
    /// about seven turns before the horizon, and the largest prime at or
    /// below a sixtieth of it (turns beginning at counts across the
    /// guest's own periods, where it does no work). More small primes
    /// widen that coverage, a run each. Empty: none.
    pub fn quanta(mut self, quanta: impl IntoIterator<Item = u64>) -> Self {
        self.quanta = Some(quanta.into_iter().filter(|q| *q > 0).collect());
        self
    }

    /// Points per run, at most [`MAX_BATCH`] (the default). A diverging
    /// batch is bisected. A batch is one run of up to that many splits, not
    /// that many independent checks; [`Self::singles`] adds those.
    pub fn batch(mut self, points: usize) -> Self {
        self.batch = points.clamp(1, MAX_BATCH);
        self
    }

    /// How long the probe and reference runs may take (120 s by default).
    /// Every other run may take ten times the reference's time and 10 s
    /// more, at most this; one that takes longer diverges (`"end"`).
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The transcript key of the Block checked.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Run the check on the current Tokio runtime (a multi-threaded one:
    /// Blocks run on its blocking pool).
    pub async fn run(&self) -> Result<Report, CheckError> {
        let finish = self.until.is_none();
        // 1. The probe: straight, with the Block's own quantum, to its end;
        // or, given a horizon, held there and stopped, as every run is (a
        // guest that never finishes is checked up to it).
        let started = Instant::now();
        let probe = self
            .run_once(Plan {
                quantum: None,
                horizon: self.until.as_ref(),
                late: None,
                splits: &[],
                via: Via::Limits,
                finish,
                checkpoint: false,
                timeout: self.timeout,
            })
            .await
            .map_err(|e| match e {
                // With no horizon, a probe that never ends is a guest that
                // needs one.
                CheckError::Timeout(_) if finish => CheckError::Unfinished {
                    key: self.key.clone(),
                    waited: self.timeout,
                },
                e => e,
            })?;
        let probe_time = started.elapsed();
        if let End::Failed(why) = &probe.end {
            return Err(CheckError::ReferenceFailed(why.clone()));
        }
        let units = probe.units.clone();
        let horizon = match &self.until {
            Some(horizon) => horizon.clone(),
            None => {
                // The last work count short of the end: a run that
                // finishes at its last count never stands still there.
                let at = |stamp: &Value| counter(stamp, &units.primary, &units);
                let end = probe.turned.last().and_then(at).unwrap_or(0);
                let work = probe
                    .ops
                    .iter()
                    .filter_map(|op| op.stamp.as_ref().and_then(at))
                    .filter(|at| *at > 0 && *at < end)
                    .max();
                Point::primary(work.unwrap_or(end))
            }
        };
        units.check(&horizon)?;
        for point in &self.explicit {
            units.check(point)?;
        }
        // Going on past the horizon, every run is held once more one count
        // before the probe's end, and compared there too: state a run
        // changes between the horizon and its end.
        let late = match (finish, probe.turned.last()) {
            (true, Some(stamp)) => counter(stamp, &units.primary, &units)
                .and_then(|end| end.checked_sub(1))
                .filter(|at| units.name_of(&horizon) != units.primary || *at > horizon.at)
                .map(Point::primary),
            _ => None,
        };
        // 2. The reference: turns end only where the Block's own returns
        // end them, and at the horizon.
        let started = Instant::now();
        let reference = self
            .run_once(Plan {
                quantum: Some(REFERENCE_QUANTUM),
                horizon: Some(&horizon),
                late: late.as_ref(),
                splits: &[],
                via: Via::Limits,
                finish,
                checkpoint: true,
                timeout: self.timeout,
            })
            .await?;
        if let End::Failed(why) = &reference.end {
            return Err(CheckError::ReferenceFailed(why.clone()));
        }
        // A run may take ten times the slower of the probe (the Block's own
        // quantum, its most turns) and the reference, and 10 s more.
        let timeout =
            (probe_time.max(started.elapsed()) * 10 + Duration::from_secs(10)).min(self.timeout);
        let split_units: Vec<String> = match &self.units {
            Some(chosen) => {
                for unit in chosen {
                    if !units.names.contains(unit) {
                        return Err(CheckError::UnknownUnit(unit.clone()));
                    }
                }
                units
                    .names
                    .iter()
                    .filter(|unit| chosen.contains(unit))
                    .cloned()
                    .collect()
            }
            None => units.names.clone(),
        };
        let (chosen, mut skipped) = self.select(&reference, &units, &split_units, &horizon);
        let own = probe.first_budget;
        let quanta: Vec<u64> = match &self.quanta {
            Some(quanta) => quanta.clone(),
            None => {
                let own = own.unwrap_or(1);
                let at_horizon = reference
                    .held
                    .as_ref()
                    .and_then(|stamp| counter(stamp, &units.primary, &units))
                    .unwrap_or(horizon.at);
                vec![
                    own,
                    own.saturating_sub(1).max(1),
                    (at_horizon / 7).max(1) | 1,
                    // About 60 boundaries before the horizon, a prime's
                    // stride across the guest's own periods: turns that
                    // begin at counts where it does no work.
                    prime_at_most((at_horizon / 60).max(2)),
                ]
            }
        }
        .into_iter()
        .filter(|q| *q < REFERENCE_QUANTUM)
        .collect::<BTreeSet<u64>>()
        .into_iter()
        .collect();
        let mut report = Report {
            primary: units.primary.clone(),
            units: split_units.clone(),
            horizon: horizon.clone(),
            held_at_horizon: reference.held.is_some(),
            quantum: own,
            quanta: quanta.clone(),
            cache_pages: units.caches.clone(),
            points: Vec::new(),
            skipped: Vec::new(),
            runs: 2,
            divergence: None,
        };
        let check = Checking {
            check: self,
            reference: &reference,
            horizon: &horizon,
            late: late.as_ref(),
            finish,
            timeout,
        };
        // 3. Quantum runs.
        for q in &quanta {
            report.runs += 1;
            let plan = check.plan(Some(*q), &[], Via::Quantum(*q));
            let found = match check.split_run(plan).await? {
                Ok(run) => compare(&reference, &run).map(|d| (d, run)),
                Err(hung) => Some((hung, reference.clone_shallow())),
            };
            let Some((difference, run)) = found else {
                continue;
            };
            // The boundaries this quantum made that the reference has
            // not: split alone, by limits, the first that diverges.
            let primary = |stamp: &Value| counter(stamp, &units.primary, &units);
            let ends: BTreeSet<u64> = reference.turned.iter().filter_map(primary).collect();
            let below = late.as_ref().map_or(horizon.at, |late| late.at).max(1);
            let candidates: Vec<Point> = run
                .turned
                .iter()
                .filter_map(primary)
                .filter(|at| *at > 0 && *at < below && !ends.contains(at))
                .collect::<BTreeSet<u64>>()
                .into_iter()
                .map(Point::primary)
                .collect();
            let mut narrowed = None;
            for chunk in candidates.chunks(self.batch) {
                report.runs += 1;
                if let Some(found) = check.diverges(check.plan(None, chunk, Via::Limits)).await? {
                    narrowed = Some(
                        check
                            .narrow(chunk, Via::Limits, found, &mut report.runs)
                            .await?,
                    );
                    break;
                }
            }
            let (point, difference, batch) = match narrowed {
                Some((point, batch, found)) => (point, found, batch),
                None => (None, difference, Vec::new()),
            };
            report.divergence = Some(Divergence {
                point,
                batch,
                via: Via::Quantum(*q),
                operation: difference.operation,
                what: difference.what,
                straight: difference.straight,
                split: difference.split,
            });
            return Ok(report);
        }
        // 4. Split runs, each way: interleaved batches (long, varied split
        // turns); one dense batch of consecutive work counts (a split turn
        // one work period long); then close pairs and single points, by
        // limits.
        let mut split_by: BTreeMap<Point, BTreeSet<Via>> = BTreeMap::new();
        let mut unsplit: BTreeMap<Point, String> = BTreeMap::new();
        for chosen in &chosen {
            let points = &chosen.points;
            let batches = points.len().div_ceil(self.batch).max(1);
            let mut runs: Vec<Vec<Point>> = (0..batches)
                .map(|i| points.iter().skip(i).step_by(batches).cloned().collect())
                .collect();
            let dense: Vec<Point> = chosen.work.iter().take(self.batch).cloned().collect();
            if dense.len() > 1 && !runs.contains(&dense) {
                runs.push(dense);
            }
            let mut plans: Vec<(Vec<Point>, Via)> = Vec::new();
            for via in &self.via {
                plans.extend(runs.iter().map(|batch| (batch.clone(), *via)));
            }
            // Close pairs: two stops `δ` apart, `δ` cycling through 1, 2 and
            // a random distance below the gap to the next work count.
            let mut state = self.sample_seed ^ fnv(&chosen.unit) ^ 0x0515_71e5;
            for i in 0..self.pairs.min(chosen.work.len()) {
                let k = (splitmix64(&mut state) % chosen.work.len() as u64) as usize;
                let c = chosen.work[k].clone();
                let gap = chosen
                    .work
                    .get(k + 1)
                    .map_or(3, |next| next.at.saturating_sub(c.at).max(3));
                let delta = match i % 3 {
                    0 => 1,
                    1 => 2,
                    _ => 3 + splitmix64(&mut state) % (gap - 2),
                };
                let second = Point {
                    unit: c.unit.clone(),
                    at: c.at + delta,
                };
                if second.at < chosen.limit {
                    plans.push((vec![c, second], Via::Limits));
                }
            }
            // A seeded handful split alone.
            let mut alone = BTreeSet::new();
            for _ in 0..self.singles.min(points.len()) {
                alone.insert(
                    points[(splitmix64(&mut state) % points.len() as u64) as usize].clone(),
                );
            }
            plans.extend(alone.into_iter().map(|point| (vec![point], Via::Limits)));
            for (batch, via) in &plans {
                report.runs += 1;
                let run = match check.split_run(check.plan(None, batch, *via)).await? {
                    Ok(run) => run,
                    Err(hung) => {
                        report.divergence =
                            Some(check.named(batch, *via, hung, &mut report.runs).await?);
                        tally(&mut report, &split_by);
                        return Ok(report);
                    }
                };
                for point in &run.split {
                    split_by.entry(point.clone()).or_default().insert(*via);
                }
                for (point, why) in &run.unsplit {
                    unsplit.entry(point.clone()).or_insert_with(|| why.clone());
                }
                if let Some(difference) = compare(&reference, &run) {
                    report.divergence = Some(
                        check
                            .named(batch, *via, difference, &mut report.runs)
                            .await?,
                    );
                    tally(&mut report, &split_by);
                    return Ok(report);
                }
            }
        }
        // Checked: split in every way asked for.
        for Chosen { points, .. } in &chosen {
            for point in points {
                let ways = split_by.get(point).cloned().unwrap_or_default();
                if self.via.iter().all(|via| ways.contains(via)) {
                    report.points.push(point.clone());
                } else {
                    let missing: Vec<String> = self
                        .via
                        .iter()
                        .filter(|via| !ways.contains(via))
                        .map(ToString::to_string)
                        .collect();
                    let why = unsplit
                        .get(point)
                        .cloned()
                        .unwrap_or_else(|| "never reached".to_string());
                    skipped.push(Skipped {
                        point: point.clone(),
                        why: format!("not split via {}: {why}", missing.join(", ")),
                    });
                }
            }
        }
        report.skipped = skipped;
        Ok(report)
    }

    /// The points to check, by unit (in declaration order), and the
    /// explicit ones that cannot be.
    fn select(
        &self,
        reference: &Outcome,
        units: &Units,
        split_units: &[String],
        horizon: &Point,
    ) -> (Vec<Chosen>, Vec<Skipped>) {
        // Each unit's counter at the last hold (one count before the end,
        // past the horizon by default; else the horizon, or where the
        // reference finished short of it): every point is below it, so its
        // effect on the state is seen there.
        let bound = |unit: &str| -> u64 {
            let at = reference
                .late
                .as_ref()
                .map(|late| &late.stamp)
                .or(reference.held.as_ref())
                .or(reference.turned.last())
                .and_then(|stamp| counter(stamp, unit, units))
                .unwrap_or(0);
            if reference.late.is_none() && units.name_of(horizon) == unit {
                at.min(horizon.at)
            } else {
                at
            }
        };
        // Past the horizon, short of the late hold: in the primary unit,
        // the count after the horizon and halfway to the late hold, so a
        // split there is compared at the late hold.
        let tail: Vec<u64> = match (&reference.late, units.name_of(horizon) == units.primary) {
            (Some(late), true) => {
                let end = counter(&late.stamp, &units.primary, units).unwrap_or(0);
                [
                    horizon.at + 1,
                    horizon.at + end.saturating_sub(horizon.at) / 2,
                ]
                .into_iter()
                .filter(|at| *at > horizon.at && *at < end)
                .collect()
            }
            _ => Vec::new(),
        };
        let mut selected = Vec::new();
        let mut skipped = Vec::new();
        for point in &self.explicit {
            let unit = units.name_of(point);
            let why = if !split_units.contains(&unit) {
                Some("in a unit not split")
            } else if point.at == 0 || point.at >= bound(&unit) {
                Some("at 0, or not before the horizon")
            } else {
                None
            };
            if let Some(why) = why {
                skipped.push(Skipped {
                    point: point.clone(),
                    why: why.to_string(),
                });
            }
        }
        for unit in split_units {
            let limit = bound(unit);
            let mut chosen = BTreeSet::new();
            // Every count where the guest does work.
            let work: Vec<u64> = reference
                .ops
                .iter()
                .filter_map(|op| op.stamp.as_ref())
                .filter_map(|stamp| counter(stamp, unit, units))
                .filter(|at| *at > 0 && *at < limit)
                .collect::<BTreeSet<u64>>()
                .into_iter()
                .collect();
            let work: Vec<u64> = if work.len() <= self.max_work {
                work
            } else if self.max_work > 0 {
                (0..self.max_work)
                    .map(|i| work[i * work.len() / self.max_work])
                    .collect()
            } else {
                Vec::new()
            };
            chosen.extend(work.iter().copied());
            let mut state = self.sample_seed ^ fnv(unit);
            // Near a seeded handful of work counts, where the guest does no
            // work: one count before and after, and halfway to the next.
            for _ in 0..self.near.min(work.len()) {
                let k = (splitmix64(&mut state) % work.len() as u64) as usize;
                let c = work[k];
                let next = work.get(k + 1).copied().unwrap_or(limit);
                for at in [c - 1, c + 1, c + (next.saturating_sub(c)) / 2] {
                    if at > 0 && at < limit {
                        chosen.insert(at);
                    }
                }
            }
            // A seeded sample.
            if limit > 1 {
                for _ in 0..self.sample {
                    chosen.insert(1 + splitmix64(&mut state) % (limit - 1));
                }
            }
            if *unit == units.primary {
                chosen.extend(tail.iter().copied().filter(|at| *at < limit));
            }
            for point in &self.explicit {
                if units.name_of(point) == *unit && point.at > 0 && point.at < limit {
                    chosen.insert(point.at);
                }
            }
            let unit_of = |at: u64| {
                if *unit == units.primary {
                    Point::primary(at)
                } else {
                    Point::in_unit(unit.clone(), at)
                }
            };
            if !chosen.is_empty() {
                selected.push(Chosen {
                    unit: unit.clone(),
                    points: chosen.into_iter().map(unit_of).collect(),
                    work: work.into_iter().map(unit_of).collect(),
                    limit,
                });
            }
        }
        (selected, skipped)
    }

    /// One run: held from its start, the horizon (if any) and the splits
    /// (all in one unit) set as breakpoints, released, driven to the
    /// horizon and on to its end with `finish`; its transcript, and its
    /// checkpoint at the horizon.
    async fn run_once(&self, plan: Plan<'_>) -> Result<Outcome, CheckError> {
        let logs: Arc<Mutex<HashMap<String, HostStore>>> = Arc::default();
        let provider: Arc<TranscriptProvider> = {
            let logs = logs.clone();
            Arc::new(move |key: &str| {
                let mut logs = logs.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(log) = logs.get(key) {
                    return Ok(log.clone());
                }
                let log = host_store(LogStore::open(MemoryAppendBacking::new())?);
                logs.insert(key.to_string(), log.clone());
                Ok(log)
            })
        };
        let mut config = RuntimeConfig::new(tokio::runtime::Handle::current());
        if let Some(configure) = &self.configure {
            config = configure(config);
        }
        config = config
            .with_transcripts(TranscriptMode::Record(provider))
            .with_determinism(Determinism::Seeded { seed: self.seed });
        if let Some(quantum) = plan.quantum {
            config = config.with_turn_quantum(quantum);
        }
        if let Some(console) = &self.console {
            let console = console();
            config = config.with_stdio_provider(Arc::new(move |_: &str| {
                Some(Arc::new(console.clone()) as Arc<dyn Stdio>)
            }));
        }
        let runtime = Runtime::new(config);
        let mut mgmt = runtime.management_store(&self.base_dir);
        if let Some(imports) = &self.imports {
            mgmt = mgmt.with_imports(imports());
        }
        let request = serde_json::json!({"definition": self.definition, "start": "held"});
        let handle = put(&mut mgmt, "instances", json(request)?).await?;
        let assembly = mgmt
            .instance(&handle)
            .ok_or_else(|| Error::store("split", "spawn", "the spawned instance is gone"))?;
        let mut driver = Driver {
            mgmt,
            handle: handle.to_string(),
            block: format!(
                "{handle}/blocks/{}",
                PathComponent::encode(&self.key).as_str()
            ),
            key: self.key.clone(),
            cell: assembly.cell(&self.block),
        };
        let result = tokio::time::timeout(plan.timeout, driver.drive(plan)).await;
        // Whatever happened, the instance ends: held, it runs nothing more.
        let _ = put(&mut driver.mgmt, &driver.handle, Value::Null).await;
        let _ = assembly.shutdown(Duration::from_secs(5)).await;
        let driven = match result {
            Ok(driven) => driven?,
            Err(_) => {
                return Err(CheckError::Timeout(format!(
                    "a run of block '{}' did not reach {} within {:?}",
                    self.key,
                    match plan.horizon {
                        Some(h) if !plan.finish => format!("the horizon {h}"),
                        _ => "its end".to_string(),
                    },
                    plan.timeout
                )))
            }
        };
        let cell = assembly.cell(&self.block);
        let end = if driven.stopped_at_horizon {
            End::Horizon
        } else {
            let cell = cell.ok_or_else(|| Error::store("split", "run", "the block is gone"))?;
            if cell.state() == BlockState::Failed {
                End::Failed(cell.last_error().unwrap_or_else(|| "failed".to_string()))
            } else {
                End::Finished {
                    exit_code: cell.exit_code(),
                    stamp: None,
                }
            }
        };
        let log = logs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&self.key)
            .cloned();
        let lines = match log {
            Some(log) => transcript::read_log(&log).await?,
            None => Vec::new(),
        };
        let mut outcome = Outcome::from_lines(&lines, driven, end)?;
        match &mut outcome.end {
            End::Finished { stamp, .. } => *stamp = outcome.turned.last().cloned(),
            // Stopped at the horizon: its operations are compared up to it,
            // whatever was recorded as the run ended there.
            End::Horizon => {
                if let Some(at) = outcome.ops_at_horizon {
                    outcome.ops.truncate(at);
                }
            }
            End::Failed(_) => {}
        }
        Ok(outcome)
    }
}

/// The points chosen in one unit.
struct Chosen {
    unit: String,
    /// Every point, in order.
    points: Vec<Point>,
    /// The work counts among them, in order.
    work: Vec<Point>,
    /// The unit's counter at the horizon: every point is below it.
    limit: u64,
}

/// The points split so far, in any way, into a report that stops at a
/// divergence.
fn tally(report: &mut Report, split_by: &BTreeMap<Point, BTreeSet<Via>>) {
    report.points = split_by.keys().cloned().collect();
}

/// What every run after the reference shares.
struct Checking<'a> {
    check: &'a SplitCheck,
    reference: &'a Outcome,
    horizon: &'a Point,
    late: Option<&'a Point>,
    finish: bool,
    timeout: Duration,
}

impl Checking<'_> {
    /// A run against the horizon: the reference's quantum unless `quantum`.
    fn plan<'p>(&'p self, quantum: Option<u64>, splits: &'p [Point], via: Via) -> Plan<'p> {
        Plan {
            quantum: Some(quantum.unwrap_or(REFERENCE_QUANTUM)),
            horizon: Some(self.horizon),
            late: self.late,
            splits,
            via,
            finish: self.finish,
            checkpoint: true,
            timeout: self.timeout,
        }
    }

    /// A run, or the difference of one that did not finish in time: a
    /// split that sends the guest into a loop or a wait it never leaves
    /// diverges.
    async fn split_run(&self, plan: Plan<'_>) -> Result<Result<Outcome, Difference>, CheckError> {
        match self.check.run_once(plan).await {
            Ok(run) => Ok(Ok(run)),
            Err(CheckError::Timeout(_)) => Ok(Err(state(
                "end",
                Some(Value::from(end_text(&self.reference.end))),
                Some(Value::from(format!(
                    "did not finish within {:?} (ten times the straight run's time and 10 s, \
                     at most the timeout: give a slow guest more with --timeout, or \
                     SplitCheck::timeout)",
                    plan.timeout
                ))),
            ))),
            Err(e) => Err(e),
        }
    }

    /// Whether a run diverges from the reference, and how.
    async fn diverges(&self, plan: Plan<'_>) -> Result<Option<Difference>, CheckError> {
        Ok(match self.split_run(plan).await? {
            Ok(run) => compare(self.reference, &run),
            Err(hung) => Some(hung),
        })
    }

    /// The divergence of a batch, narrowed.
    async fn named(
        &self,
        batch: &[Point],
        via: Via,
        difference: Difference,
        runs: &mut usize,
    ) -> Result<Divergence, CheckError> {
        let (point, mut batch, mut difference) = self.narrow(batch, via, difference, runs).await?;
        // No single point diverges alone: drop points one at a time while
        // the rest still diverge, so the batch reported is minimal (every
        // point in it is needed).
        if point.is_none() {
            let mut i = 0;
            while batch.len() > 1 && i < batch.len() {
                let mut fewer = batch.clone();
                fewer.remove(i);
                *runs += 1;
                match self.diverges(self.plan(None, &fewer, via)).await? {
                    Some(found) => {
                        batch = fewer;
                        difference = found;
                        i = 0;
                    }
                    None => i += 1,
                }
            }
        }
        Ok(Divergence {
            point,
            batch,
            via,
            operation: difference.operation,
            what: difference.what,
            straight: difference.straight,
            split: difference.split,
        })
    }

    /// Narrow a diverging batch by bisection: the point that diverges
    /// alone, the smallest sub-batch bisection reached (minimized after by
    /// [`Self::named`]), and its
    /// difference (no point when no single one diverges alone).
    async fn narrow(
        &self,
        batch: &[Point],
        via: Via,
        difference: Difference,
        runs: &mut usize,
    ) -> Result<(Option<Point>, Vec<Point>, Difference), CheckError> {
        // Through limits one point splits; through steps the least that
        // does is a breakpoint and one step on, so a divergence is the
        // step's target's, and the halves share their middle point (the
        // step between them is checked too).
        let (left, right) = match (via, batch) {
            (Via::Steps, [_, point]) => {
                return Ok((Some(point.clone()), batch.to_vec(), difference))
            }
            (Via::Steps, [_]) => return Ok((None, batch.to_vec(), difference)),
            (Via::Steps, _) => {
                let mid = batch.len() / 2;
                (&batch[..=mid], &batch[mid..])
            }
            (_, [point]) => return Ok((Some(point.clone()), batch.to_vec(), difference)),
            _ => batch.split_at(batch.len() / 2),
        };
        for half in [left, right] {
            *runs += 1;
            if let Some(found) = self.diverges(self.plan(None, half, via)).await? {
                return Box::pin(self.narrow(half, via, found, runs)).await;
            }
        }
        Ok((None, batch.to_vec(), difference))
    }
}

/// A run's management store, its instance and Block.
struct Driver {
    mgmt: ManagementStore,
    handle: String,
    block: String,
    key: String,
    cell: Option<BlockView>,
}

/// A hold's stamp, checkpoint entry, and transcript operation count.
#[derive(Clone)]
struct Held {
    stamp: Value,
    capture: Option<Value>,
    cursor: Option<u64>,
}

/// What [`Driver::drive`] found.
struct Driven {
    /// The Block's units.
    units: Units,
    /// The stamp it was held at at the horizon, if it got there.
    held: Option<Value>,
    /// Its checkpoint entry there.
    capture: Option<Value>,
    /// Its transcript's operation count there, turn lines included.
    cursor: Option<u64>,
    /// The same at the late hold, one count before the end.
    late: Option<Held>,
    /// Whether the run stopped there (rather than going on to its end).
    stopped_at_horizon: bool,
    /// The points it split: a breakpoint hit, or a step landed on.
    split: BTreeSet<Point>,
    /// The points it could not split, and why.
    unsplit: Vec<(Point, String)>,
}

impl Driver {
    async fn turn(&mut self) -> Result<Value, CheckError> {
        let at = format!("{}/turn", self.block);
        get(&mut self.mgmt, &at).await?.ok_or_else(|| {
            CheckError::Store(Error::store("split", "turn", format!("{at} is absent")))
        })
    }

    /// Set a breakpoint: its id, or `None` when the counter had already
    /// passed it (a coarse unit stepped over it).
    async fn set(&mut self, point: &Point) -> Result<Option<String>, CheckError> {
        let at = format!("{}/breakpoints", self.block);
        match put(&mut self.mgmt, &at, point.breakpoint()).await {
            Ok(path) => Ok(path.iter().last().map(str::to_string)),
            Err(Error::Conflict { .. }) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    async fn resume(&mut self) -> Result<(), CheckError> {
        let at = format!("{}/turn", self.block);
        put(
            &mut self.mgmt,
            &at,
            json(serde_json::json!({"resume": true}))?,
        )
        .await?;
        Ok(())
    }

    /// Whether the Block's run has ended (finished, or failed).
    fn ended(&self) -> bool {
        self.cell
            .as_ref()
            .is_none_or(|cell| matches!(cell.state(), BlockState::Stopped | BlockState::Failed))
    }

    /// Set `point`'s breakpoint, keeping its id, or note it unsplit.
    async fn arm(
        &mut self,
        point: &Point,
        ids: &mut BTreeMap<String, Point>,
        driven: &mut Driven,
    ) -> Result<(), CheckError> {
        match self.set(point).await? {
            Some(id) => {
                ids.insert(id, point.clone());
            }
            None => driven.unsplit.push((
                point.clone(),
                "already passed when its breakpoint was set".to_string(),
            )),
        }
        Ok(())
    }

    /// Hold at the start, set the breakpoints, release, and drive to the
    /// horizon (checkpointed there), and on to the end with `finish`.
    async fn drive(&mut self, plan: Plan<'_>) -> Result<Driven, CheckError> {
        let units = Units::of(&self.turn().await?, &self.key)?;
        let mut driven = Driven {
            units: units.clone(),
            held: None,
            capture: None,
            cursor: None,
            late: None,
            stopped_at_horizon: false,
            split: BTreeSet::new(),
            unsplit: Vec::new(),
        };
        let horizon_id = match plan.horizon {
            Some(horizon) => {
                units.check(horizon)?;
                self.set(horizon).await?
            }
            None => None,
        };
        let late_id = match plan.late {
            Some(late) => self.set(late).await?,
            None => None,
        };
        // The split points' breakpoints, by id.
        let mut ids: BTreeMap<String, Point> = BTreeMap::new();
        let mut steps: VecDeque<Point> = VecDeque::new();
        match plan.via {
            Via::Limits => {
                for point in plan.splits {
                    self.arm(point, &mut ids, &mut driven).await?;
                }
            }
            Via::Steps => {
                if let Some((first, rest)) = plan.splits.split_first() {
                    self.arm(first, &mut ids, &mut driven).await?;
                    steps.extend(rest.iter().cloned());
                }
            }
            Via::Quantum(_) => {}
        }
        let mut stepping = false;
        let paused = format!("{}/paused", self.handle);
        put(&mut self.mgmt, &paused, Value::Bool(false)).await?;
        loop {
            let mut turn = self.turn().await?;
            let status = text(&turn, "status").unwrap_or_default();
            if status == "finished" || self.ended() {
                for point in steps.drain(..) {
                    driven
                        .unsplit
                        .push((point, "the run ended before its step".to_string()));
                }
                return Ok(driven);
            }
            if field(&turn, "held") != Some(&Value::Bool(true)) {
                tokio::time::sleep(Duration::from_millis(1)).await;
                continue;
            }
            let hits = hit_ids(&turn);
            if horizon_id.as_ref().is_some_and(|id| hits.contains(id)) && driven.held.is_none() {
                self.capture(&mut driven, &turn, plan.checkpoint).await?;
                if !plan.finish {
                    driven.stopped_at_horizon = true;
                    for point in steps.drain(..) {
                        driven
                            .unsplit
                            .push((point, "not reached before the horizon".to_string()));
                    }
                    return Ok(driven);
                }
            }
            if late_id.as_ref().is_some_and(|id| hits.contains(id)) && driven.late.is_none() {
                driven.late = Some(self.hold(&turn).await?);
            }
            let split_hits: Vec<Point> =
                hits.iter().filter_map(|id| ids.get(id).cloned()).collect();
            if !split_hits.is_empty() {
                stepping = true;
                driven.split.extend(split_hits);
            }
            if hits.is_empty() && status != "stopped" {
                // Held for a moment by something else.
                tokio::time::sleep(Duration::from_millis(1)).await;
                continue;
            }
            // Through steps, from a split point (never from the horizon
            // alone): a step to each next point while the Block's last
            // return lets a step continue it. A Block stopped at a
            // breakpoint its turn was trimmed to reads `stopped`; one held
            // there on an idle return reads `idle`.
            while stepping
                && matches!(
                    text(&turn, "status").as_deref(),
                    Some("running" | "stopped")
                )
            {
                let Some(next) = steps.front().cloned() else {
                    break;
                };
                let unit = units.name_of(&next);
                let now = field(&turn, "stamp")
                    .and_then(|s| counter(s, &unit, &units))
                    .unwrap_or(0);
                if next.at <= now {
                    steps.pop_front();
                    driven
                        .unsplit
                        .push((next, format!("passed before its step (at {now})")));
                    continue;
                }
                let mut step =
                    BTreeMap::from([("budget".to_string(), Value::Unsigned(next.at - now))]);
                if let Some(unit) = &next.unit {
                    step.insert("unit".to_string(), Value::from(unit.as_str()));
                }
                let at = format!("{}/step", self.block);
                put(&mut self.mgmt, &at, Value::Map(step)).await?;
                turn = self.turn().await?;
                let landed = field(&turn, "stamp")
                    .and_then(|s| counter(s, &unit, &units))
                    .unwrap_or(0);
                if landed >= next.at {
                    steps.pop_front();
                    driven.split.insert(next);
                } else if landed == now {
                    // No progress (an idle return): the rest are
                    // breakpoints, below.
                    break;
                }
                // Short of it: trimmed at another breakpoint (the
                // horizon); the target stays, and the next step goes on.
                if horizon_id
                    .as_ref()
                    .is_some_and(|id| hit_ids(&turn).contains(id))
                    && driven.held.is_none()
                {
                    self.capture(&mut driven, &turn, plan.checkpoint).await?;
                    if !plan.finish {
                        driven.stopped_at_horizon = true;
                        for point in steps.drain(..) {
                            driven
                                .unsplit
                                .push((point, "not reached before the horizon".to_string()));
                        }
                        return Ok(driven);
                    }
                }
            }
            // What steps could not reach becomes breakpoints.
            while let Some(point) = steps.pop_front() {
                self.arm(&point, &mut ids, &mut driven).await?;
            }
            self.resume().await?;
        }
    }

    /// Held at the horizon: the stamp it is held at, and with `checkpoint`
    /// the Block's checkpoint entry there.
    async fn capture(
        &mut self,
        driven: &mut Driven,
        turn: &Value,
        checkpoint: bool,
    ) -> Result<(), CheckError> {
        if !checkpoint {
            driven.held = Some(field(turn, "stamp").cloned().unwrap_or(Value::Null));
            return Ok(());
        }
        let held = self.hold(turn).await?;
        driven.cursor = held.cursor;
        driven.capture = held.capture;
        driven.held = Some(held.stamp);
        Ok(())
    }

    /// Checkpoint the held instance: the stamp it is held at, the Block's
    /// checkpoint entry, and its transcript's operation count there (turn
    /// lines included).
    async fn hold(&mut self, turn: &Value) -> Result<Held, CheckError> {
        let at = format!("{}/checkpoints", self.handle);
        let taken = put(&mut self.mgmt, &at, Value::Map(BTreeMap::new())).await?;
        let value = get(&mut self.mgmt, &taken.to_string())
            .await?
            .ok_or_else(|| Error::store("split", "capture", format!("{taken} is absent")))?;
        let entry = field(&value, "blocks")
            .and_then(|blocks| field(blocks, &self.key))
            .cloned();
        // Only the page names are compared: release the checkpoint and
        // delete its pages, so the run's archive holds no page bytes past
        // the capture (a later capture stores again a page it reuses,
        // under the name its bytes have: peak about twice the guest's
        // memory, never three times).
        put(&mut self.mgmt, &taken.to_string(), Value::Null).await?;
        let pages = entry
            .as_ref()
            .and_then(|entry| field(entry, "memory"))
            .and_then(|memory| field(memory, "pages"));
        if let Some(Value::Map(pages)) = pages {
            for page in pages.values() {
                if let Some(Value::String(path)) = field(page, "path") {
                    // Absent already: two pages of one content.
                    match put(&mut self.mgmt, path, Value::Null).await {
                        Ok(_) | Err(Error::NotFound { .. }) => {}
                        Err(e) => return Err(e.into()),
                    }
                }
            }
        }
        let cursor = entry
            .as_ref()
            .and_then(|entry| field(entry, "cursor"))
            .and_then(|cursor| field(cursor, "operations"))
            .and_then(int);
        Ok(Held {
            stamp: field(turn, "stamp").cloned().unwrap_or(Value::Null),
            capture: entry.map(|entry| comparable(entry, &caches_of(turn))),
            cursor,
        })
    }
}

/// The Block's units: the primary's name, and every declared one in index
/// order (the primary alone for a single-unit Block).
#[derive(Clone, Debug, PartialEq)]
struct Units {
    primary: String,
    names: Vec<String>,
    /// Whether stamps are maps (several units).
    several: bool,
    /// The pages of its declared caches (spec 16, *Declared caches*): what a
    /// checkpoint comparison leaves out, and nothing else.
    caches: BTreeSet<u64>,
}

impl Units {
    fn of(turn: &Value, key: &str) -> Result<Self, CheckError> {
        let Some(primary) = text(turn, "unit") else {
            return Err(CheckError::NotTurnDriven(key.to_string()));
        };
        let declared = match field(turn, "units") {
            Some(Value::Array(units)) => units
                .iter()
                .filter_map(|u| match u {
                    Value::String(u) => Some(u.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        let several = !declared.is_empty();
        // The primary first, then the others in index order.
        let mut names = vec![primary.clone()];
        names.extend(declared.into_iter().filter(|u| *u != primary));
        Ok(Self {
            primary,
            names,
            several,
            caches: caches_of(turn),
        })
    }

    /// The unit a point names.
    fn name_of(&self, point: &Point) -> String {
        point.unit.clone().unwrap_or_else(|| self.primary.clone())
    }

    fn check(&self, point: &Point) -> Result<(), CheckError> {
        let unit = self.name_of(point);
        if self.names.contains(&unit) {
            Ok(())
        } else {
            Err(CheckError::UnknownUnit(unit))
        }
    }
}

/// How a run ended.
#[derive(Clone, Debug, PartialEq)]
enum End {
    /// Held at the horizon, and stopped there.
    Horizon,
    /// The run finished first: its exit code and last turned stamp.
    Finished {
        exit_code: i64,
        stamp: Option<Value>,
    },
    /// The Block failed.
    Failed(String),
}

/// One operation of the Block, as compared: its line without its clock
/// advance, the advances so far, and its stamp.
#[derive(Clone, Debug, PartialEq)]
struct Op {
    line: Value,
    advanced_ns: u64,
    stamp: Option<Value>,
}

/// A run, as compared.
struct Outcome {
    units: Units,
    ops: Vec<Op>,
    /// Every turned line's stamp, in order.
    turned: Vec<Value>,
    /// The budget of its first turn line.
    first_budget: Option<u64>,
    /// The stamp where the run was held at the horizon, its checkpoint
    /// entry there, and how many operations preceded it.
    held: Option<Value>,
    capture: Option<Value>,
    ops_at_horizon: Option<usize>,
    /// The same at the late hold, one count before the end.
    late: Option<Held>,
    ops_at_late: Option<usize>,
    end: End,
    /// The points it split, and those it could not.
    split: BTreeSet<Point>,
    unsplit: Vec<(Point, String)>,
}

impl Outcome {
    /// What a run that never ran compares as: the reference's end alone
    /// (for a hung run's report).
    fn clone_shallow(&self) -> Outcome {
        Outcome {
            units: self.units.clone(),
            ops: Vec::new(),
            turned: Vec::new(),
            first_budget: None,
            held: None,
            capture: None,
            ops_at_horizon: None,
            late: None,
            ops_at_late: None,
            end: self.end.clone(),
            split: BTreeSet::new(),
            unsplit: Vec::new(),
        }
    }
}

/// A run's operations, its turned stamps, its first turn's budget, and
/// how many operations precede a cursor.
type Operations = (Vec<Op>, Vec<Value>, Option<u64>, Option<usize>);

/// The Block's operations from its transcript lines, and its turned
/// stamps: repeat lines expanded; turn and turned lines left out (they
/// record the runtime's calls, which a split changes), their clock
/// advances carried on; a clock advance compared as the total so far (a
/// split may move the line that carries it). With the operations before
/// `cursor` (a checkpoint's count, turn lines included) counted.
fn operations_of(lines: &[Value], cursor: Option<u64>) -> Result<Operations, CheckError> {
    let mut ops = Vec::new();
    let mut turned = Vec::new();
    let mut first_budget = None;
    let mut advanced_ns = 0u64;
    let mut before_cursor = None;
    for (index, (_, line)) in transcript::operations(lines)?.enumerate() {
        if Some(index as u64) == cursor {
            before_cursor = Some(ops.len());
        }
        let advance = field(&line, "advance_ns").and_then(int).unwrap_or(0);
        advanced_ns = advanced_ns.saturating_add(advance);
        match text(&line, "op").as_deref() {
            Some("turn") => {
                if first_budget.is_none() {
                    first_budget = field(&line, "budget").and_then(int);
                }
                continue;
            }
            Some("turned") => {
                if let Some(stamp) = field(&line, "stamp") {
                    turned.push(stamp.clone());
                }
                continue;
            }
            _ => {}
        }
        let mut line = line;
        if let Value::Map(map) = &mut line {
            map.remove("advance_ns");
        }
        let stamp = field(&line, "stamp").cloned();
        ops.push(Op {
            line,
            advanced_ns,
            stamp,
        });
    }
    // A cursor at the transcript's end.
    if before_cursor.is_none() && cursor.is_some() {
        before_cursor = Some(ops.len());
    }
    Ok((ops, turned, first_budget, before_cursor))
}

impl Outcome {
    fn from_lines(lines: &[Value], driven: Driven, end: End) -> Result<Self, CheckError> {
        let (ops, turned, first_budget, ops_at_horizon) = operations_of(lines, driven.cursor)?;
        let ops_at_late = match driven.late.as_ref().and_then(|late| late.cursor) {
            Some(cursor) => operations_of(lines, Some(cursor))?.3,
            None => None,
        };
        Ok(Self {
            units: driven.units,
            ops,
            turned,
            first_budget,
            held: driven.held,
            capture: driven.capture,
            ops_at_horizon,
            late: driven.late,
            ops_at_late,
            end,
            split: driven.split,
            unsplit: driven.unsplit,
        })
    }
}

/// A checkpoint entry without what a split changes by construction: the
/// turn count, the operation count (turn lines count), the breakpoints and
/// the remainder of a trimmed turn are the runtime's bookkeeping, not the
/// Block's state (its counters are compared through the held stamp). The
/// pages of its declared caches (`caches`, spec 16, *Declared caches*) are
/// left out too, and no other memory: the Block declared that their
/// contents may differ without changing what it does, and what they change
/// shows in the rest of the comparison (its operations, stamps, globals
/// and every other page).
fn comparable(entry: Value, caches: &BTreeSet<u64>) -> Value {
    let mut entry = entry;
    if let Value::Map(map) = &mut entry {
        for key in ["turns", "cursor", "breakpoints", "remainder"] {
            map.remove(key);
        }
        if let Some(Value::Map(memory)) = map.get_mut("memory") {
            if let Some(Value::Map(pages)) = memory.get_mut("pages") {
                pages.retain(|page, _| {
                    page.parse::<u64>()
                        .map_or(true, |page| !caches.contains(&page))
                });
            }
        }
    }
    entry
}

/// The pages of the caches a Block's `turn` lists (`[{first, pages}]`).
fn caches_of(turn: &Value) -> BTreeSet<u64> {
    let mut pages = BTreeSet::new();
    if let Some(Value::Array(caches)) = field(turn, "caches") {
        for range in caches {
            if let (Some(first), Some(n)) = (
                field(range, "first").and_then(int),
                field(range, "pages").and_then(int),
            ) {
                pages.extend(first..first.saturating_add(n));
            }
        }
    }
    pages
}

/// One difference between two runs.
#[derive(Clone, Debug, PartialEq)]
struct Difference {
    operation: Option<u64>,
    what: String,
    straight: Option<Value>,
    split: Option<Value>,
}

/// The first difference of `split` from `reference`.
fn compare(reference: &Outcome, split: &Outcome) -> Option<Difference> {
    let op_value = |op: &Op| {
        let mut value = op.line.clone();
        if op.advanced_ns > 0 {
            if let Value::Map(map) = &mut value {
                map.insert("advanced_ns".to_string(), Value::Unsigned(op.advanced_ns));
            }
        }
        value
    };
    // The first operation that differs, if any.
    let common = reference.ops.len().min(split.ops.len());
    let operation = (0..common)
        .find(|&i| reference.ops[i] != split.ops[i])
        .map(|i| Difference {
            operation: Some(i as u64),
            what: "operation".to_string(),
            straight: Some(op_value(&reference.ops[i])),
            split: Some(op_value(&split.ops[i])),
        })
        .or_else(|| {
            (reference.ops.len() != split.ops.len()).then(|| {
                let (what, straight, split_side) = if reference.ops.len() > common {
                    (
                        "missing operation",
                        Some(op_value(&reference.ops[common])),
                        None,
                    )
                } else {
                    ("extra operation", None, Some(op_value(&split.ops[common])))
                };
                Difference {
                    operation: Some(common as u64),
                    what: what.to_string(),
                    straight,
                    split: split_side,
                }
            })
        });
    // The state at the horizon, where both were held there.
    let at_horizon = match (&reference.held, &split.held) {
        (Some(a), Some(b)) if a != b => Some(state("stamp", Some(a.clone()), Some(b.clone()))),
        (Some(_), Some(_)) => match (&reference.capture, &split.capture) {
            (Some(a), Some(b)) => entry_difference(a, b),
            (a, b) if a != b => Some(state("checkpoint", a.clone(), b.clone())),
            _ => None,
        },
        (Some(a), None) => Some(state("horizon", Some(a.clone()), None)),
        (None, Some(b)) => Some(state("horizon", None, Some(b.clone()))),
        (None, None) => None,
    };
    // The state at the late hold, one count before the end.
    let at_late = match (&reference.late, &split.late) {
        (Some(a), Some(b)) if a.stamp != b.stamp => Some(state(
            "stamp before the end",
            Some(a.stamp.clone()),
            Some(b.stamp.clone()),
        )),
        (Some(a), Some(b)) => match (&a.capture, &b.capture) {
            (Some(x), Some(y)) => entry_difference(x, y).map(|mut d| {
                d.what = format!("{} (before the end)", d.what);
                d
            }),
            _ => None,
        },
        (Some(a), None) => Some(state("hold before the end", Some(a.stamp.clone()), None)),
        (None, Some(b)) => Some(state("hold before the end", None, Some(b.stamp.clone()))),
        (None, None) => None,
    };
    // Whichever came first: an operation before the horizon, else the
    // state there, else an operation before the late hold, else the state
    // there, else a later operation.
    let before = |d: &Difference, at: Option<usize>| match (d.operation, at) {
        (Some(op), Some(at)) => (op as usize) < at,
        _ => true,
    };
    if let Some(op) = operation
        .as_ref()
        .filter(|op| before(op, reference.ops_at_horizon))
    {
        return Some(op.clone());
    }
    if at_horizon.is_some() {
        return at_horizon;
    }
    if let Some(op) = operation
        .as_ref()
        .filter(|op| reference.late.is_none() || before(op, reference.ops_at_late))
    {
        return Some(op.clone());
    }
    if at_late.is_some() {
        return at_late;
    }
    if operation.is_some() {
        return operation;
    }
    match (&reference.end, &split.end) {
        (End::Horizon, End::Horizon) => None,
        (
            End::Finished {
                exit_code: a,
                stamp: sa,
            },
            End::Finished {
                exit_code: b,
                stamp: sb,
            },
        ) => {
            if a != b {
                Some(state(
                    "exit code",
                    Some(Value::Integer(*a)),
                    Some(Value::Integer(*b)),
                ))
            } else if sa != sb {
                Some(state("stamp", sa.clone(), sb.clone()))
            } else {
                None
            }
        }
        (a, b) => Some(state(
            "end",
            Some(Value::from(end_text(a))),
            Some(Value::from(end_text(b))),
        )),
    }
}

fn end_text(end: &End) -> String {
    match end {
        End::Horizon => "stopped at the horizon".to_string(),
        End::Finished { exit_code, .. } => format!("finished, exit code {exit_code}"),
        End::Failed(why) => format!("failed: {why}"),
    }
}

fn state(what: &str, straight: Option<Value>, split: Option<Value>) -> Difference {
    Difference {
        operation: None,
        what: what.to_string(),
        straight,
        split,
    }
}

/// The first field two checkpoint entries differ in, named: memory by page
/// index, globals by name, `/iso` by its field.
fn entry_difference(a: &Value, b: &Value) -> Option<Difference> {
    if a == b {
        return None;
    }
    let (Value::Map(a), Value::Map(b)) = (a, b) else {
        return Some(state("checkpoint", Some(a.clone()), Some(b.clone())));
    };
    let keys: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    for key in keys {
        let (x, y) = (a.get(key), b.get(key));
        if x == y {
            continue;
        }
        let nested = |prefix: &str, x: Option<&Value>, y: Option<&Value>| {
            let empty = BTreeMap::new();
            let (mx, my) = match (x, y) {
                (Some(Value::Map(mx)), Some(Value::Map(my))) => (mx, my),
                (Some(Value::Map(mx)), None) => (mx, &empty),
                (None, Some(Value::Map(my))) => (&empty, my),
                _ => return state(prefix, x.cloned(), y.cloned()),
            };
            let inner: BTreeSet<&String> = mx.keys().chain(my.keys()).collect();
            for k in inner {
                if mx.get(k) != my.get(k) {
                    return state(
                        &format!("{prefix}{k}"),
                        mx.get(k).cloned(),
                        my.get(k).cloned(),
                    );
                }
            }
            state(prefix, x.cloned(), y.cloned())
        };
        return Some(match key.as_str() {
            "memory" => {
                let pages = |v: Option<&Value>| v.and_then(|v| field(v, "pages")).cloned();
                let size = |v: Option<&Value>| v.and_then(|v| field(v, "size")).cloned();
                if size(x) != size(y) {
                    state("memory size", size(x), size(y))
                } else {
                    nested("memory page ", pages(x).as_ref(), pages(y).as_ref())
                }
            }
            "globals" => nested("global ", x, y),
            "iso" => nested("iso.", x, y),
            other => state(other, x.cloned(), y.cloned()),
        });
    }
    None
}

// === Values ===

fn json(value: serde_json::Value) -> Result<Value, Error> {
    structfs_serde_store::json_to_value(value)
}

/// A value as one line of JSON, for a report.
fn render(value: &Value) -> String {
    structfs_serde_store::value_to_json(value.clone())
        .map(|json| json.to_string())
        .unwrap_or_else(|_| format!("{value:?}"))
}

fn field<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Map(map) => map.get(key),
        _ => None,
    }
}

fn text(value: &Value, key: &str) -> Option<String> {
    match field(value, key) {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

fn int(value: &Value) -> Option<u64> {
    match value {
        Value::Integer(n) => u64::try_from(*n).ok(),
        Value::Unsigned(n) => Some(*n),
        _ => None,
    }
}

/// A stamp's counter in `unit`: the map's entry for a Block with several
/// units, the integer itself for the primary of one with one.
fn counter(stamp: &Value, unit: &str, units: &Units) -> Option<u64> {
    match stamp {
        Value::Map(map) => map.get(unit).and_then(int),
        other if !units.several && unit == units.primary => int(other),
        _ => None,
    }
}

/// The breakpoint ids a held Block's `turn` lists as `hit`.
fn hit_ids(turn: &Value) -> Vec<String> {
    match field(turn, "hit") {
        Some(Value::Array(hits)) => hits.iter().filter_map(|hit| text(hit, "id")).collect(),
        _ => Vec::new(),
    }
}

async fn put(mgmt: &mut ManagementStore, at: &str, value: Value) -> Result<Path, Error> {
    mgmt.write_detached(&Path::parse(at)?, Record::parsed(value))
        .await
}

async fn get(mgmt: &mut ManagementStore, at: &str) -> Result<Option<Value>, Error> {
    Ok(mgmt
        .read_detached(&Path::parse(at)?)
        .await?
        .and_then(|record| record.as_value().cloned()))
}

// === Sampling ===

/// The largest prime at or below `n` (2 for anything smaller).
fn prime_at_most(n: u64) -> u64 {
    let prime = |k: u64| {
        k >= 2
            && (2..)
                .take_while(|d| d * d <= k)
                .all(|d| !k.is_multiple_of(d))
    };
    (2..=n.max(2)).rev().find(|k| prime(*k)).unwrap_or(2)
}

fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn fnv(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primes_at_most() {
        assert_eq!(prime_at_most(98), 97);
        assert_eq!(prime_at_most(97), 97);
        assert_eq!(prime_at_most(10), 7);
        assert_eq!(prime_at_most(2), 2);
        assert_eq!(prime_at_most(0), 2);
    }

    #[test]
    fn points_parse_and_print() {
        assert_eq!("1500".parse::<Point>(), Ok(Point::primary(1500)));
        assert_eq!("beats=10".parse::<Point>(), Ok(Point::in_unit("beats", 10)));
        assert!("=10".parse::<Point>().is_err());
        assert!("beats=x".parse::<Point>().is_err());
        assert_eq!(Point::in_unit("beats", 10).to_string(), "beats=10");
        assert_eq!(Point::primary(3).to_string(), "3");
    }

    #[test]
    fn checkpoint_entries_name_their_first_difference() {
        let entry = |page: &str, global: i64| {
            json(serde_json::json!({
                "status": "stopped",
                "turns": 3,
                "memory": {"size": 7, "pages": {"2": {"path": page}}},
                "globals": {"calls": {"i32": global}},
            }))
            .unwrap()
        };
        let none = BTreeSet::new();
        let a = comparable(entry("pages/sha256_a", 1), &none);
        assert_eq!(entry_difference(&a, &a), None);
        let page = entry_difference(&a, &comparable(entry("pages/sha256_b", 1), &none)).unwrap();
        assert_eq!(page.what, "memory page 2");
        let global = entry_difference(&a, &comparable(entry("pages/sha256_a", 2), &none)).unwrap();
        assert_eq!(global.what, "global calls");
        // The turn count is not compared.
        let mut turns = entry("pages/sha256_a", 1);
        if let Value::Map(map) = &mut turns {
            map.insert("turns".to_string(), Value::Unsigned(9));
        }
        assert_eq!(entry_difference(&a, &comparable(turns, &none)), None);
        // A declared cache's pages are not compared; the others are.
        let caches =
            caches_of(&json(serde_json::json!({"caches": [{"first": 2, "pages": 1}]})).unwrap());
        assert_eq!(caches, BTreeSet::from([2]));
        let cached = |page| comparable(entry(page, 1), &caches);
        assert_eq!(
            entry_difference(&cached("pages/sha256_a"), &cached("pages/sha256_b")),
            None
        );
        let other =
            caches_of(&json(serde_json::json!({"caches": [{"first": 3, "pages": 4}]})).unwrap());
        assert!(entry_difference(
            &comparable(entry("pages/sha256_a", 1), &other),
            &comparable(entry("pages/sha256_b", 1), &other)
        )
        .is_some());
    }
}
