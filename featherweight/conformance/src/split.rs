//! The split-invariance check
//! ([spec 16](https://github.com/StructFS/structfs/blob/main/isotope/spec/16-turns-and-checkpoints.md),
//! *Continuation and split invariance*, *Conformance*).
//!
//! A turn-driven Block promises that a turn ended early, at a target in
//! any declared unit (by its budget, a `turn_limit` or a step), and
//! continued, reaches the same memory, mutable globals, boundary
//! operations and counters as the turn not split. The runtime relies on it
//! whenever it splits a turn (a seek or `until` by unit, a breakpoint, a
//! step) and cannot check it in general. A replay checks most of it, but
//! not which side of a split an operation stamped exactly at the split's
//! count falls on. This check does.
//!
//! [`SplitCheck`] runs a guest on the reference runtime, under `Seeded`
//! determinism, through a management store, recording its transcript:
//!
//! 1. the **reference** run: straight through, except for one breakpoint at
//!    the **horizon**, where the Block is held and checkpointed. Given
//!    ([`SplitCheck::until`]), every run stops there; by default it is the
//!    boundary where a straight run began its last turn, and every run goes
//!    on from it to its end;
//! 2. **split** runs: the same, with the Block's turns also split at chosen
//!    counts in one declared unit — every count where the reference run
//!    does work (each operation's stamp in that unit), a seeded random
//!    sample, and explicit points — through breakpoints (limits, as a seek
//!    or `until` splits a turn) or through steps from point to point.
//!
//! Each split run is compared with the reference: the Block's operations
//! and their stamps (turn and turned lines aside: they record the runtime's
//! calls), and, at the horizon, its checkpoint (memory by its content-
//! addressed pages, mutable globals, `/iso` state and counters). Runs that
//! end before the horizon compare their exit codes and final counters. A
//! batch of points that diverges is bisected to the one point that does,
//! and the [`Divergence`] names its unit and count, the operation index and
//! what differed.
//!
//! The comparison never holds memory bytes: checkpoints name pages by
//! their SHA-256, so a 1 GiB image costs one capture per run (incremental
//! with the guest's `written_pages`) and a comparison of page names. A
//! batch of up to [`MAX_BATCH`] points shares one run, so the runs a check
//! takes grow with the points over the batch size, not with the points.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use featherweight_runtime::{
    host_store, transcript, BlockState, BlockView, Determinism, HostStore, ManagementStore,
    Runtime, RuntimeConfig, ScriptedStdio, Stdio, TranscriptMode, TranscriptProvider,
};
use structfs_core_store::{
    DetachedReader, DetachedWriter, Error, Path, PathComponent, Record, Value,
};
use structfs_json_store::{LogStore, MemoryAppendBacking};

/// The most split points one run carries. A Block holds at most 64
/// breakpoints (spec 16, *Breakpoints*), and the horizon takes one.
pub const MAX_BATCH: usize = 63;

/// How many of the counts where the guest does work are checked per unit
/// by default (evenly spaced when there are more).
pub const DEFAULT_MAX_WORK: usize = 256;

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

/// How a split run ends the Block's turns early.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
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
    /// differently for it, and this is how that is checked.
    Steps,
}

impl std::fmt::Display for Via {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Via::Limits => "limits",
            Via::Steps => "steps",
        })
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
    /// A run did not reach its end or horizon in time.
    Timeout(String),
    /// The reference run failed: there is nothing to compare with.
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

/// The first difference a split run showed from the reference run.
#[derive(Clone, Debug, PartialEq)]
pub struct Divergence {
    /// The split point it was narrowed to (through steps, the target of
    /// the step that diverged); `None` when the batch diverged together but
    /// no one of its points did alone.
    pub point: Option<Point>,
    /// The batch of points that diverged.
    pub batch: Vec<Point>,
    /// How the turns were split.
    pub via: Via,
    /// The index of the first operation that differed, counting the
    /// Block's operations from 0 (turn and turned lines are not counted);
    /// `None` when the operations agreed and the state did not.
    pub operation: Option<u64>,
    /// What differed: `"operation"`, `"missing operation"`, `"extra
    /// operation"`, a checkpoint field (`"memory page 2"`, `"global
    /// calls"`, `"iso.clock"`, `"stamp"`), `"end"`, `"exit code"`.
    pub what: String,
    /// The reference run's side (an operation line, a field's value).
    pub straight: Option<Value>,
    /// The split run's side.
    pub split: Option<Value>,
}

impl std::fmt::Display for Divergence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.point {
            Some(point) => write!(f, "split at {point} (via {})", self.via)?,
            None => {
                let batch: Vec<String> = self.batch.iter().map(ToString::to_string).collect();
                write!(
                    f,
                    "splits at {} together (via {}; no one of them alone)",
                    batch.join(", "),
                    self.via
                )?
            }
        }
        write!(f, " diverged: {}", self.what)?;
        if let Some(op) = self.operation {
            write!(f, " at operation {op}")?;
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

/// What a check did, and what it found.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    /// The Block's primary unit.
    pub primary: String,
    /// The units split in.
    pub units: Vec<String>,
    /// Where every run was held and compared.
    pub horizon: Point,
    /// Whether the reference run reached the horizon (`false`: it finished
    /// first, and the runs compared their ends).
    pub held_at_horizon: bool,
    /// The points checked, by unit.
    pub points: Vec<Point>,
    /// Explicit points that were not checked: at 0, at or past where the
    /// reference run stopped, or in a unit not split.
    pub skipped: Vec<Point>,
    /// The runs the check took, the reference included.
    pub runs: usize,
    /// The first divergence, if any.
    pub divergence: Option<Divergence>,
}

impl Report {
    /// Whether no split diverged.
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
        writeln!(
            f,
            "split check: {} point(s) ({}), horizon {} ({}), {} run(s)",
            self.points.len(),
            counts.join(", "),
            self.horizon,
            if self.held_at_horizon {
                "held and checkpointed there"
            } else {
                "the run finished first"
            },
            self.runs
        )?;
        for point in &self.skipped {
            writeln!(
                f,
                "skipped {point}: never reached (at 0, at or past where the reference run stopped, or in a unit not split)"
            )?;
        }
        match &self.divergence {
            None => write!(f, "split invariant at every point"),
            Some(divergence) => write!(f, "{divergence}"),
        }
    }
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
    explicit: Vec<Point>,
    units: Option<Vec<String>>,
    via: Vec<Via>,
    batch: usize,
    timeout: Duration,
}

impl SplitCheck {
    /// Check the guest artifact at `artifact` (a core-wasm module named
    /// `*.wasm`, binary or text), loaded as `fw` loads a Block's artifact:
    /// its manifest is its own `manifest` export. It runs alone, as block `guest` of an
    /// assembly `split` (transcript key `split/guest`).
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
            sample: 0,
            sample_seed: 0,
            explicit: Vec::new(),
            units: None,
            via: vec![Via::Limits, Via::Steps],
            batch: 32,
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
    /// memory limit, a registered loader). Transcripts and determinism are
    /// the check's.
    pub fn configure(
        mut self,
        configure: impl Fn(RuntimeConfig) -> RuntimeConfig + Send + Sync + 'static,
    ) -> Self {
        self.configure = Some(Arc::new(configure));
        self
    }

    /// The horizon: every run stops there, held, and is checkpointed and
    /// compared. Points are chosen before it. Without one, the check first
    /// runs the guest straight to its end; the horizon is then the
    /// boundary where that run began its last turn (in the primary unit),
    /// and every run is checkpointed there and goes on to its end, so the
    /// whole run is compared. A guest that never finishes needs one.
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

    /// How turns are split (by default, both ways, each in its own runs).
    pub fn via(mut self, via: impl IntoIterator<Item = Via>) -> Self {
        self.via = via.into_iter().collect();
        self
    }

    /// Points per run, at most [`MAX_BATCH`] (32 by default). A diverging
    /// batch is bisected.
    pub fn batch(mut self, points: usize) -> Self {
        self.batch = points.clamp(1, MAX_BATCH);
        self
    }

    /// How long one run may take (120 s by default).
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
        let mut runs = 0;
        // The horizon: given, or the boundary where a straight run began
        // its last turn (where it last stood still before finishing).
        let horizon = match &self.until {
            Some(horizon) => horizon.clone(),
            None => {
                runs += 1;
                let straight = self.run_once(None, &[], Via::Limits).await?;
                let at = |stamp: &Value| counter(stamp, &straight.units.primary, &straight.units);
                let n = straight.turned.len();
                let before_last = n
                    .checked_sub(2)
                    .and_then(|i| at(&straight.turned[i]))
                    .filter(|at| *at > 0);
                let last = straight.turned.last().and_then(at).unwrap_or(0);
                Point::primary(before_last.unwrap_or(last))
            }
        };
        runs += 1;
        let reference = self.run_once(Some(&horizon), &[], Via::Limits).await?;
        let units = reference.units.clone();
        units.check(&horizon)?;
        for point in &self.explicit {
            units.check(point)?;
        }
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
        let (points, skipped) = self.select(&reference, &units, &split_units, &horizon);
        let mut report = Report {
            primary: units.primary.clone(),
            units: split_units.clone(),
            horizon: horizon.clone(),
            held_at_horizon: reference.held.is_some(),
            points: points.iter().flat_map(|(_, p)| p.clone()).collect(),
            skipped,
            runs,
            divergence: None,
        };
        for (_, unit_points) in &points {
            for via in &self.via {
                for batch in unit_points.chunks(self.batch) {
                    report.runs += 1;
                    let run = self.run_once(Some(&horizon), batch, *via).await?;
                    let Some(difference) = compare(&reference, &run) else {
                        continue;
                    };
                    let (point, difference) = self
                        .narrow(
                            &reference,
                            &horizon,
                            batch,
                            *via,
                            difference,
                            &mut report.runs,
                        )
                        .await?;
                    report.divergence = Some(Divergence {
                        point,
                        batch: batch.to_vec(),
                        via: *via,
                        operation: difference.operation,
                        what: difference.what,
                        straight: difference.straight,
                        split: difference.split,
                    });
                    return Ok(report);
                }
            }
        }
        Ok(report)
    }

    /// Narrow a diverging batch to one point by bisection: the point and
    /// its own difference, or `None` and the batch's when no single point
    /// diverges alone.
    async fn narrow(
        &self,
        reference: &Outcome,
        horizon: &Point,
        batch: &[Point],
        via: Via,
        difference: Difference,
        runs: &mut usize,
    ) -> Result<(Option<Point>, Difference), CheckError> {
        // Through limits one point splits; through steps the least that
        // does is a breakpoint and one step on, so a divergence is the
        // step's target's, and the halves share their middle point (the
        // step between them is checked too).
        let (left, right) = match (via, batch) {
            (Via::Limits, [point]) | (Via::Steps, [_, point]) => {
                return Ok((Some(point.clone()), difference));
            }
            (Via::Steps, [_]) => return Ok((None, difference)),
            (Via::Limits, _) => batch.split_at(batch.len() / 2),
            (Via::Steps, _) => {
                let mid = batch.len() / 2;
                (&batch[..=mid], &batch[mid..])
            }
        };
        for half in [left, right] {
            *runs += 1;
            let run = self.run_once(Some(horizon), half, via).await?;
            if let Some(found) = compare(reference, &run) {
                return Box::pin(self.narrow(reference, horizon, half, via, found, runs)).await;
            }
        }
        Ok((None, difference))
    }

    /// The points to check, by unit (in declaration order), and the
    /// explicit ones that cannot be.
    fn select(
        &self,
        reference: &Outcome,
        units: &Units,
        split_units: &[String],
        horizon: &Point,
    ) -> (Vec<(String, Vec<Point>)>, Vec<Point>) {
        // Each unit's counter where the reference stopped (at the horizon,
        // or at its end when the runs go on past it): no point at or past
        // it is reached.
        let bound = |unit: &str| -> u64 {
            let at_end = reference
                .final_stamp()
                .and_then(|stamp| counter(stamp, unit, units))
                .unwrap_or(0);
            if self.until.is_some() && units.name_of(horizon) == unit {
                at_end.min(horizon.at)
            } else {
                at_end
            }
        };
        let mut selected = Vec::new();
        let mut skipped = Vec::new();
        for point in &self.explicit {
            let unit = units.name_of(point);
            if !split_units.contains(&unit) || point.at == 0 || point.at >= bound(&unit) {
                skipped.push(point.clone());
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
            if work.len() <= self.max_work {
                chosen.extend(work);
            } else if self.max_work > 0 {
                chosen.extend((0..self.max_work).map(|i| work[i * work.len() / self.max_work]));
            }
            // A seeded sample.
            if limit > 1 {
                let mut state = self.sample_seed ^ fnv(unit);
                for _ in 0..self.sample {
                    chosen.insert(1 + splitmix64(&mut state) % (limit - 1));
                }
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
                selected.push((unit.clone(), chosen.into_iter().map(unit_of).collect()));
            }
        }
        (selected, skipped)
    }

    /// One run: held from its start, the horizon (if any) and the splits
    /// (all in one unit) set as breakpoints, released, driven to the
    /// horizon or its end; its transcript, and its checkpoint at the
    /// horizon.
    async fn run_once(
        &self,
        horizon: Option<&Point>,
        splits: &[Point],
        via: Via,
    ) -> Result<Outcome, CheckError> {
        let logs: Logs = Arc::default();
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
        // Without a horizon of the caller's, the runs go on past it to
        // their ends, so the last turn is compared too.
        let finish = self.until.is_none();
        let result =
            tokio::time::timeout(self.timeout, driver.drive(horizon, splits, via, finish)).await;
        // Whatever happened, the instance ends: held, it runs nothing more.
        let _ = put(&mut driver.mgmt, &driver.handle, Value::Null).await;
        let _ = assembly.shutdown(Duration::from_secs(5)).await;
        let driven = match result {
            Ok(driven) => driven?,
            Err(_) => {
                return Err(CheckError::Timeout(format!(
                    "a run of block '{}' did not reach {} within {:?}",
                    self.key,
                    match horizon {
                        Some(h) if !finish => format!("the horizon {h}"),
                        _ => "its end".to_string(),
                    },
                    self.timeout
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
        if let End::Finished { stamp, .. } = &mut outcome.end {
            *stamp = outcome.turned.last().cloned();
        }
        if horizon.is_none() || splits.is_empty() {
            if let End::Failed(why) = &outcome.end {
                return Err(CheckError::ReferenceFailed(why.clone()));
            }
        }
        Ok(outcome)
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

/// Each Block's transcript, by key.
type Logs = Arc<Mutex<HashMap<String, HostStore>>>;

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
    /// Whether the run stopped there (rather than going on to its end).
    stopped_at_horizon: bool,
}

impl Driver {
    async fn turn(&mut self) -> Result<Value, CheckError> {
        let at = format!("{}/turn", self.block);
        get(&mut self.mgmt, &at).await?.ok_or_else(|| {
            CheckError::Store(Error::store("split", "turn", format!("{at} is absent")))
        })
    }

    async fn set(&mut self, point: &Point) -> Result<Option<String>, CheckError> {
        let at = format!("{}/breakpoints", self.block);
        match put(&mut self.mgmt, &at, point.breakpoint()).await {
            Ok(path) => Ok(path.iter().last().map(str::to_string)),
            // Already passed (a coarse unit stepped over it): it can never
            // be reached, so it splits nothing.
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

    /// Hold at the start, set the breakpoints, release, and drive to the
    /// horizon (checkpointed there), and on to the end with `finish`.
    async fn drive(
        &mut self,
        horizon: Option<&Point>,
        splits: &[Point],
        via: Via,
        finish: bool,
    ) -> Result<Driven, CheckError> {
        let units = Units::of(&self.turn().await?, &self.key)?;
        let mut driven = Driven {
            units: units.clone(),
            held: None,
            capture: None,
            cursor: None,
            stopped_at_horizon: false,
        };
        if let Some(horizon) = horizon {
            units.check(horizon)?;
        }
        let horizon_id = match horizon {
            Some(horizon) => self.set(horizon).await?,
            None => None,
        };
        let mut steps: VecDeque<Point> = VecDeque::new();
        match via {
            Via::Limits => {
                for point in splits {
                    self.set(point).await?;
                }
            }
            Via::Steps => {
                if let Some((first, rest)) = splits.split_first() {
                    self.set(first).await?;
                    steps.extend(rest.iter().cloned());
                }
            }
        }
        let paused = format!("{}/paused", self.handle);
        put(&mut self.mgmt, &paused, Value::Bool(false)).await?;
        let at_horizon = |turn: &Value| {
            horizon_id
                .as_ref()
                .is_some_and(|id| hit_ids(turn).contains(id))
        };
        loop {
            let turn = self.turn().await?;
            let status = text(&turn, "status").unwrap_or_default();
            if status == "finished" || self.ended() {
                return Ok(driven);
            }
            if field(&turn, "held") != Some(&Value::Bool(true)) {
                tokio::time::sleep(Duration::from_millis(1)).await;
                continue;
            }
            if at_horizon(&turn) && driven.held.is_none() {
                self.capture(&mut driven, &turn).await?;
                if !finish {
                    driven.stopped_at_horizon = true;
                    return Ok(driven);
                }
            }
            if !hit_ids(&turn).is_empty() {
                // At a split point: step on to the next ones while the
                // Block runs (a step after an idle return is no
                // continuation); the rest become breakpoints.
                let mut now = turn;
                // A Block stopped at a breakpoint its turn was trimmed to
                // reads `stopped`; one held there on an idle return reads
                // `idle`.
                while matches!(text(&now, "status").as_deref(), Some("running" | "stopped")) {
                    let Some(next) = steps.pop_front() else {
                        break;
                    };
                    let unit = units.name_of(&next);
                    let at = field(&now, "stamp").and_then(|s| counter(s, &unit, &units));
                    let Some(budget) = at.and_then(|at| next.at.checked_sub(at)).filter(|b| *b > 0)
                    else {
                        continue;
                    };
                    let mut step =
                        BTreeMap::from([("budget".to_string(), Value::Unsigned(budget))]);
                    if let Some(unit) = &next.unit {
                        step.insert("unit".to_string(), Value::from(unit.as_str()));
                    }
                    let at = format!("{}/step", self.block);
                    put(&mut self.mgmt, &at, Value::Map(step)).await?;
                    now = self.turn().await?;
                    if at_horizon(&now) && driven.held.is_none() {
                        self.capture(&mut driven, &now).await?;
                        if !finish {
                            driven.stopped_at_horizon = true;
                            return Ok(driven);
                        }
                    }
                }
                while let Some(point) = steps.pop_front() {
                    self.set(&point).await?;
                }
                self.resume().await?;
                continue;
            }
            if status == "stopped" {
                // The guest's own stop: every run resumes it alike.
                self.resume().await?;
                continue;
            }
            // Held for a moment by something else (a capture, a step).
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Whether the Block's run has ended (finished, or failed).
    fn ended(&self) -> bool {
        self.cell
            .as_ref()
            .is_none_or(|cell| matches!(cell.state(), BlockState::Stopped | BlockState::Failed))
    }

    /// Checkpoint the held instance: the stamp it is held at, and the
    /// Block's checkpoint entry.
    async fn capture(&mut self, driven: &mut Driven, turn: &Value) -> Result<(), CheckError> {
        let at = format!("{}/checkpoints", self.handle);
        let taken = put(&mut self.mgmt, &at, Value::Map(BTreeMap::new())).await?;
        let value = get(&mut self.mgmt, &taken.to_string())
            .await?
            .ok_or_else(|| Error::store("split", "capture", format!("{taken} is absent")))?;
        let entry = field(&value, "blocks")
            .and_then(|blocks| field(blocks, &self.key))
            .cloned();
        // The transcript's operation count there (turn lines included).
        driven.cursor = entry
            .as_ref()
            .and_then(|entry| field(entry, "cursor"))
            .and_then(|cursor| field(cursor, "operations"))
            .and_then(int);
        driven.capture = entry.map(comparable);
        driven.held = Some(field(turn, "stamp").cloned().unwrap_or(Value::Null));
        Ok(())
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
    /// The stamp where the run was held at the horizon, its checkpoint
    /// entry there, and how many operations preceded it.
    held: Option<Value>,
    capture: Option<Value>,
    ops_at_horizon: Option<usize>,
    end: End,
}

/// A run's operations, its turned stamps, and how many operations precede
/// a cursor.
type Operations = (Vec<Op>, Vec<Value>, Option<usize>);

/// The Block's operations from its transcript lines, and its turned
/// stamps: repeat lines expanded; turn and turned lines left out (they
/// record the runtime's calls, which a split changes), their clock
/// advances carried on; a clock advance compared as the total so far (a
/// split may move the line that carries it). With the operations before
/// `cursor` (a checkpoint's count, turn lines included) counted.
fn operations_of(lines: &[Value], cursor: Option<u64>) -> Result<Operations, CheckError> {
    let mut ops = Vec::new();
    let mut turned = Vec::new();
    let mut advanced_ns = 0u64;
    let mut before_cursor = None;
    for (index, (_, line)) in transcript::operations(lines)?.enumerate() {
        if Some(index as u64) == cursor {
            before_cursor = Some(ops.len());
        }
        let advance = field(&line, "advance_ns").and_then(int).unwrap_or(0);
        advanced_ns = advanced_ns.saturating_add(advance);
        match text(&line, "op").as_deref() {
            Some("turn") => continue,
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
    Ok((ops, turned, before_cursor))
}

impl Outcome {
    fn from_lines(lines: &[Value], driven: Driven, end: End) -> Result<Self, CheckError> {
        let (ops, turned, ops_at_horizon) = operations_of(lines, driven.cursor)?;
        Ok(Self {
            units: driven.units,
            ops,
            turned,
            held: driven.held,
            capture: driven.capture,
            ops_at_horizon,
            end,
        })
    }

    /// Where the run stopped: the horizon's stamp, or its last turned one.
    fn final_stamp(&self) -> Option<&Value> {
        match &self.end {
            End::Horizon => self.held.as_ref(),
            _ => self.turned.last(),
        }
    }
}

/// A checkpoint entry without what a split changes by construction: the
/// turn count, the operation count (turn lines count), the breakpoints and
/// the remainder of a trimmed turn are the runtime's bookkeeping, not the
/// Block's state.
fn comparable(entry: Value) -> Value {
    let mut entry = entry;
    if let Value::Map(map) = &mut entry {
        for key in ["turns", "cursor", "breakpoints", "remainder"] {
            map.remove(key);
        }
    }
    entry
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
    // Whichever came first: an operation before the horizon, else the
    // state there, else a later operation.
    let before_horizon = |d: &Difference| match (d.operation, reference.ops_at_horizon) {
        (Some(op), Some(at)) => (op as usize) < at,
        _ => true,
    };
    match (operation, at_horizon) {
        (Some(op), _) if before_horizon(&op) => return Some(op),
        (_, Some(state)) => return Some(state),
        (Some(op), None) => return Some(op),
        (None, None) => {}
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
        let a = comparable(entry("pages/sha256_a", 1));
        assert_eq!(entry_difference(&a, &a), None);
        let page = entry_difference(&a, &comparable(entry("pages/sha256_b", 1))).unwrap();
        assert_eq!(page.what, "memory page 2");
        let global = entry_difference(&a, &comparable(entry("pages/sha256_a", 2))).unwrap();
        assert_eq!(global.what, "global calls");
        // The turn count is not compared.
        let mut turns = entry("pages/sha256_a", 1);
        if let Value::Map(map) = &mut turns {
            map.insert("turns".to_string(), Value::Unsigned(9));
        }
        assert_eq!(entry_difference(&a, &comparable(turns)), None);
    }
}
