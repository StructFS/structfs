//! Holds: keeping an instance quiescent
//! ([spec 16](https://github.com/StructFS/structfs/blob/main/isotope/spec/16-turns-and-checkpoints.md),
//! *Holds*).
//!
//! One [`Holds`] belongs to each instance — a top-level assembly with its
//! nested assemblies; an assembly spawned through `iso/proc` is an
//! instance of its own. It counts the holds taken on the instance (the
//! management `paused` hold, each Block's stop hold, and each step in
//! progress), the ordinary turns in flight, and what the management store
//! reports about each Block's turns.
//!
//! The instance runs ordinary turns only while it holds none. A hold is
//! *established* once no ordinary turn is in flight; until then the turns
//! already running finish normally. While held, a Block runs only:
//!
//! - a step queued for it, once the hold is established;
//! - one **serve** turn (`turn(0)`) for each Request a caller inside the
//!   instance made of it mid-turn, so a turn waiting on a held peer is
//!   answered or fails `conflict` at once instead of wedging the hold.
//!
//! Shutdown releases every hold. The instance's monotonic clock stops while
//! a hold is established (*Time stands still while held*).
//!
//! A hold-taking write made from a turn of the instance itself is never
//! awaited inside that turn (the turn is in flight, so the hold could never
//! be established): it answers at once and takes effect when the caller's
//! turn returns. The caller is known from [`in_turn_of`], which every turn
//! call runs inside.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use structfs_core_store::{Error, Path, PathComponent, Value};
use tokio::sync::oneshot;

use crate::block::BlockCell;

/// Why a Block of an instance shut down while held ended at its gate.
pub(crate) const ENDED_HELD: &str =
    "the instance was shut down while held: the block ends at its gate";

/// Whether `error` is a Block's end at its gate after a held shutdown: a
/// stop, never a failure.
pub(crate) fn is_ended_held(error: &crate::RuntimeError) -> bool {
    matches!(
        error,
        crate::RuntimeError::Store(Error::Cancelled { message }) if message == ENDED_HELD
    )
}

/// The management hold (`<inst>/paused`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Paused {
    Released,
    /// Requested from inside the instance: taken when the caller's turn
    /// returns.
    Pending,
    Taken,
}

/// What is known of a Block at load: its unit, whether its checkpoints can
/// be taken, its artifact and its replay key.
#[derive(Clone, Debug, Default)]
pub(crate) struct Loaded {
    /// The Block's unit; `None` for a run-driven Block.
    pub(crate) unit: Option<String>,
    /// Why its checkpoints cannot be taken, if they cannot (spec 16,
    /// *Checkpointable modules*).
    pub(crate) uncheckpointable: Option<String>,
    /// The artifact's bytes, which a checkpoint names by blob.
    pub(crate) artifact: Option<Arc<[u8]>>,
    /// The replay key its manifest declares.
    pub(crate) replay_key: Option<String>,
    /// Its units in index order, when it declares several (spec 16, *The
    /// manifest*); `None` for one.
    pub(crate) units: Option<Vec<String>>,
    /// Its declared caches, `(first, pages)` (spec 16, *Declared caches*).
    pub(crate) caches: Vec<(u64, u64)>,
}

impl Loaded {
    /// Every unit the Block declares, in index order (the primary first).
    pub(crate) fn unit_names(&self) -> Vec<String> {
        match (&self.units, &self.unit) {
            (Some(units), _) => units.clone(),
            (None, Some(unit)) => vec![unit.clone()],
            (None, None) => Vec::new(),
        }
    }

    /// A unit a management write names (`step`, `breakpoints`), resolved:
    /// `None` for the primary (named, or left out), the unit's name for
    /// another declared one. `time` is the runtime's own unit, answered
    /// as such when `time` is allowed; an undeclared unit is
    /// `invalid_argument` (malformed for that Block, whatever its state).
    pub(crate) fn resolve_unit(
        &self,
        unit: Option<&str>,
        time: bool,
    ) -> Result<Option<String>, Error> {
        let Some(unit) = unit else {
            return Ok(None);
        };
        if unit == crate::turn::TIME_UNIT {
            return match time {
                true => Ok(Some(unit.to_string())),
                false => Err(Error::invalid_argument(
                    "the time unit is never a budget: the block does not count it",
                )),
            };
        }
        let names = self.unit_names();
        match names.iter().position(|name| name == unit) {
            Some(0) => Ok(None),
            Some(_) => Ok(Some(unit.to_string())),
            None => Err(Error::invalid_argument(format!(
                "the block declares no unit '{unit}' (it declares {})",
                names.join(", ")
            ))),
        }
    }
}

impl Loaded {
    /// A run-driven Block (native, or a module without `turn`).
    #[cfg(test)]
    pub(crate) fn run_driven() -> Self {
        Self {
            uncheckpointable: Some("it is run-driven".to_string()),
            ..Self::default()
        }
    }

    /// A turn-driven Block counting `unit`.
    #[cfg(test)]
    pub(crate) fn turns(unit: &str) -> Self {
        Self {
            unit: Some(unit.to_string()),
            ..Self::default()
        }
    }
}

/// What the management store reports about one Block's turns
/// (`<inst>/blocks/<b>/turn`).
#[derive(Clone, Debug)]
struct BlockTurn {
    /// The Block's unit (`None` for a run-driven Block), checkpointability,
    /// artifact and replay key.
    loaded: Loaded,
    /// `created`, `running`, `idle`, `stopped` or `finished`.
    status: &'static str,
    stamp: Option<crate::transcript::Stamp>,
    turns: u64,
    wake: Option<Value>,
    /// Its turns come from a transcript: it cannot be stepped.
    replaying: bool,
    /// A step requested from inside the instance waits for its caller's
    /// turn to return.
    step_pending: bool,
    /// Why the last step requested from inside the instance failed, until
    /// the next step is requested.
    step_failed: Option<String>,
    /// The Block's cell: whether it has started at all.
    cell: Weak<BlockCell>,
    /// Its breakpoints (spec 16, *Breakpoints*).
    breakpoints: crate::breakpoint::Breakpoints,
    /// A turn of it is in flight: a breakpoint written now takes effect
    /// when the turn returns.
    turning: bool,
    /// The `time` counter at the boundary the turn in flight began at.
    turn_time: Option<u64>,
    /// A restored Block's `time` as its checkpoint holds it, until its
    /// driver applies the checkpoint to its clock: what `turn` reads from
    /// the moment the restore answers.
    restored_time: Option<u64>,
    /// Its virtual clock, under `Seeded` and `Simulation` (the `time`
    /// unit).
    clock: Option<Weak<crate::determinism::VirtualClock>>,
    /// Why its run failed, `{kind, message}`: once set, its `status` (still
    /// `finished` here) reads `failed`.
    error: Option<Value>,
}

impl BlockTurn {
    /// The `time` counter: the Block's virtual `iso/time/monotonic`, peeked.
    fn time(&self) -> Option<u64> {
        if let Some(time) = self.restored_time {
            return Some(time);
        }
        let clock = self.clock.as_ref()?.upgrade()?;
        u64::try_from(clock.peek_ns()).ok()
    }

    /// The `time` counter at its last boundary: while a turn is in flight,
    /// where it began (the turn's own clock reads move the clock on).
    fn boundary_time(&self) -> Option<u64> {
        match self.turning {
            true => self.turn_time,
            false => self.time(),
        }
    }

    /// A turn of it begins: writes wait for its boundary.
    fn begin_turn(&mut self) {
        self.turn_time = self.time();
        self.turning = true;
    }

    /// At a boundary at which it stands at `stamp` (`None`: as reported):
    /// it is reported there, and what was written takes effect.
    fn settle(&mut self, stamp: Option<&crate::transcript::Stamp>) {
        if let Some(stamp) = stamp {
            self.stamp = Some(stamp.clone());
        }
        self.turning = false;
        let Some(primary) = self.loaded.unit.clone() else {
            return;
        };
        let now = crate::breakpoint::Counters {
            stamp: self.stamp.as_ref(),
            primary: &primary,
            time: self.time(),
        };
        self.breakpoints.take_effect(&now);
    }
}

/// A turn's targets: its budget, in the primary unit, and its limits in
/// other units, by name (spec 16, *The export*). A step's (in another
/// unit, `turn_limit(u, n)` with `turn(i64::MAX)`), or the rest of a split
/// turn's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TurnBudget {
    pub(crate) budget: u64,
    pub(crate) limits: BTreeMap<String, u64>,
}

impl TurnBudget {
    /// What is left of these targets once the Block has advanced from
    /// `from` to `to` (spec 16, *In any unit*: the remainder is computed
    /// from the counters), or `None` when a target is met already (the
    /// remainder is empty). `primary` names the primary unit.
    pub(crate) fn rest(
        &self,
        from: &crate::transcript::Stamp,
        to: &crate::transcript::Stamp,
        primary: &str,
    ) -> Option<TurnBudget> {
        let spent = |unit: Option<&str>| {
            let at = |stamp: &crate::transcript::Stamp| stamp.counter(unit, Some(primary));
            at(to).unwrap_or(0).saturating_sub(at(from).unwrap_or(0))
        };
        let budget = self.budget.saturating_sub(spent(None));
        let limits: BTreeMap<String, u64> = self
            .limits
            .iter()
            .map(|(unit, n)| (unit.clone(), n.saturating_sub(spent(Some(unit)))))
            .collect();
        (budget > 0 && limits.values().all(|n| *n > 0)).then_some(TurnBudget { budget, limits })
    }

    /// The rest as a checkpoint holds it (`remainder`): an integer, or
    /// `{budget, limits}` when it has limits.
    pub(crate) fn to_value(&self) -> Value {
        if self.limits.is_empty() {
            return Value::Unsigned(self.budget);
        }
        Value::Map(BTreeMap::from([
            ("budget".to_string(), Value::Unsigned(self.budget)),
            (
                "limits".to_string(),
                Value::Map(
                    self.limits
                        .iter()
                        .map(|(unit, n)| (unit.clone(), Value::Unsigned(*n)))
                        .collect(),
                ),
            ),
        ]))
    }

    /// A checkpoint's `remainder`, in either shape.
    pub(crate) fn from_value(value: &Value) -> Option<TurnBudget> {
        let unsigned = |value: &Value| match value {
            Value::Unsigned(n) => Some(*n),
            Value::Integer(n) => u64::try_from(*n).ok(),
            _ => None,
        };
        match value {
            Value::Map(map) => {
                if map.keys().any(|key| key != "budget" && key != "limits") {
                    return None;
                }
                let budget = unsigned(map.get("budget")?)?;
                let limits = match map.get("limits") {
                    None => BTreeMap::new(),
                    Some(Value::Map(limits)) => limits
                        .iter()
                        .map(|(unit, n)| Some((unit.clone(), unsigned(n)?)))
                        .collect::<Option<_>>()?,
                    Some(_) => return None,
                };
                Some(TurnBudget { budget, limits })
            }
            other => Some(TurnBudget {
                budget: unsigned(other)?,
                limits: BTreeMap::new(),
            }),
        }
    }
    /// `n` units of `unit` (`None`: the primary).
    pub(crate) fn of(unit: Option<String>, n: u64) -> Self {
        match unit {
            None => Self {
                budget: n,
                limits: BTreeMap::new(),
            },
            Some(unit) => Self {
                budget: i64::MAX as u64,
                limits: BTreeMap::from([(unit, n)]),
            },
        }
    }
}

/// A queued step: one ordinary turn, answered when it returns.
pub(crate) struct StepOrder {
    pub(crate) budget: TurnBudget,
    reply: oneshot::Sender<Result<(), Error>>,
}

impl StepOrder {
    /// The step's turn returned (or failed).
    pub(crate) fn answer(self, result: Result<(), Error>) {
        let _ = self.reply.send(result);
    }
}

/// One Block's part of a capture: answered, once the instance's hold is
/// established, with the Block's entry of the checkpoint (spec 16, *What a
/// checkpoint holds*).
pub(crate) struct CaptureOrder {
    pub(crate) job: Arc<crate::checkpoint::CaptureJob>,
    reply: oneshot::Sender<Result<Value, Error>>,
}

impl CaptureOrder {
    /// The Block's entry, or why it cannot be captured.
    pub(crate) fn answer(self, result: Result<Value, Error>) {
        let _ = self.reply.send(result);
    }
}

/// A capture: where it is minted, and its label.
#[derive(Clone)]
pub(crate) struct CaptureSpec {
    pub(crate) archive: Arc<crate::archive::Archive>,
    /// The handle id of the instance in its management store.
    pub(crate) from: u64,
    pub(crate) label: Option<String>,
}

/// A hold-taking write from inside the instance, taken when its caller's
/// turn returns.
enum Deferred {
    Pause,
    Step { block: String, budget: TurnBudget },
    Capture { spec: CaptureSpec, id: u64 },
}

/// What a checkpoint holds of the instance as a whole, known at
/// instantiation.
#[derive(Clone)]
pub(crate) struct InstanceInfo {
    /// The resolved definition: artifacts by blob, nested definitions
    /// inline.
    pub(crate) definition: Value,
    /// `{"mode": …, "seed"?: n}`.
    pub(crate) determinism: Value,
    /// The scheduler, under `Simulation`.
    pub(crate) turnstile: Option<Arc<crate::turnstile::Turnstile>>,
    /// Its draw state when a capture's hold was established.
    pub(crate) scheduler_rng: Option<u64>,
}

struct State {
    paused: Paused,
    /// Blocks holding their stop hold, by transcript key.
    stops: BTreeSet<String>,
    /// Blocks stopped in an instance that cannot be held (it has a
    /// run-driven Block): each stops alone, holding nothing.
    solo: BTreeSet<String>,
    /// A shutdown was requested: it releases every hold, for good.
    shutdown: bool,
    /// Actions in progress (steps), each one hold.
    actions: usize,
    /// Ordinary turns in flight.
    in_flight: usize,
    /// The first run-driven Block registered: holds are refused.
    run_driven: Option<String>,
    blocks: BTreeMap<String, BlockTurn>,
    steps: BTreeMap<String, StepOrder>,
    /// Each Block's part of the capture in progress.
    captures: BTreeMap<String, CaptureOrder>,
    deferred: Vec<(String, Deferred)>,
    /// What a checkpoint holds of the instance as a whole.
    instance: Option<InstanceInfo>,
    /// A fork's effects not yet accepted (spec 16, *Restoring*): releasing
    /// its last hold is `conflict` while any remain.
    unaccepted: BTreeSet<String>,
    /// The mounts accepted (`<inst>/accept`).
    accepted: BTreeSet<String>,
    /// A fork's mounts holding checkpoint state they cannot take live
    /// ([`crate::SeekResume::goes_live`]): a hold no write releases.
    inert: BTreeSet<String>,
    /// While a hold is established, since when; and how long the instance
    /// has stood still in all.
    stopped_since: Option<Instant>,
    stopped_for: Duration,
    /// The instance was held when its shutdown was requested: its Blocks
    /// end where they stand, at their gates, and run nothing more.
    ended_held: bool,
}

impl State {
    /// A fork's unaccepted effects hold it too (spec 16, *Restoring*): it
    /// runs no ordinary turn until they are accepted, whichever other hold
    /// is released.
    fn held(&self) -> bool {
        !self.shutdown
            && (self.paused == Paused::Taken
                || !self.stops.is_empty()
                || self.actions > 0
                || !self.unaccepted.is_empty()
                || !self.inert.is_empty())
    }

    /// Whether `key` may not start an ordinary turn: the instance is held,
    /// or `key` stopped alone.
    fn blocked(&self, key: &str) -> bool {
        self.held() || (!self.shutdown && self.solo.contains(key))
    }

    fn established(&self) -> bool {
        self.held() && self.in_flight == 0
    }

    /// Start or stop the clock to match whether a hold is established.
    fn retime(&mut self) {
        match (self.established(), self.stopped_since) {
            (true, None) => self.stopped_since = Some(Instant::now()),
            (false, Some(since)) => {
                self.stopped_for += since.elapsed();
                self.stopped_since = None;
            }
            _ => {}
        }
    }
}

/// The holds on one instance.
pub(crate) struct Holds {
    state: Mutex<State>,
    /// Every cell of the instance, notified on each change so a Block
    /// waiting at its gate re-checks.
    cells: Mutex<Vec<Weak<BlockCell>>>,
    /// Notified on each change, for the management side's waits.
    gate: structfs_service::handles::Gate,
    /// Actions are serialized per instance.
    actions: tokio::sync::Mutex<()>,
    /// Fired by the instance's shutdown: a capture requested from inside
    /// the instance (which no caller waits on) ends with it.
    stopping: structfs_service::handles::CancelToken,
    /// Restored held (`start: held`): its Blocks go live only once the
    /// instance holds nothing.
    restored_held: std::sync::atomic::AtomicBool,
    /// The instance's virtual clocks (under `Seeded` and `Simulation`),
    /// which the scheduler's passages of time skip while a hold is
    /// established.
    clocks: Mutex<Vec<Weak<crate::determinism::VirtualClock>>>,
    /// The page store of the management store the instance was spawned
    /// through: where an in-place observation's rollback base is kept.
    archive: std::sync::OnceLock<Arc<crate::archive::Archive>>,
    /// The instance's identity: unique in the process, minted in order.
    instance: u64,
}

/// The next instance identity ([`Holds::instance_id`]).
static NEXT_INSTANCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// What a Block's gate allows next.
pub(crate) enum Gate {
    /// Not held: an ordinary turn may begin (the caller is counted in
    /// flight).
    Run,
    /// Held and established: this step's turn.
    Step(StepOrder),
    /// Held and established: this Block's part of a capture (no turn).
    Capture(CaptureOrder),
    /// Held: one serve turn for these inside Requests.
    Serve(Vec<u64>),
    /// Observation Requests are pending: one observation turn (spec 16),
    /// held or not. Never answered by [`Holds::gate`]; the driver checks
    /// its Block's observations at its gate.
    Observe,
    /// Held, and nothing to do here: wait for a change.
    Wait,
    /// The instance was held when it was shut down: the Block ends here,
    /// at its gate, running nothing more (spec 16, *Holds*).
    Ended,
}

impl Holds {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                paused: Paused::Released,
                stops: BTreeSet::new(),
                solo: BTreeSet::new(),
                shutdown: false,
                actions: 0,
                in_flight: 0,
                run_driven: None,
                blocks: BTreeMap::new(),
                steps: BTreeMap::new(),
                captures: BTreeMap::new(),
                deferred: Vec::new(),
                instance: None,
                unaccepted: BTreeSet::new(),
                accepted: BTreeSet::new(),
                inert: BTreeSet::new(),
                stopped_since: None,
                stopped_for: Duration::ZERO,
                ended_held: false,
            }),
            cells: Mutex::new(Vec::new()),
            gate: structfs_service::handles::Gate::new(),
            actions: tokio::sync::Mutex::new(()),
            stopping: structfs_service::handles::CancelToken::new(),
            restored_held: std::sync::atomic::AtomicBool::new(false),
            clocks: Mutex::new(Vec::new()),
            archive: std::sync::OnceLock::new(),
            instance: NEXT_INSTANCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        })
    }

    /// The instance's identity, the same for every Block of its tree and
    /// unique in the process: what an instanced import is told
    /// ([`crate::ImportInstance::instance`]).
    pub(crate) fn instance_id(&self) -> u64 {
        self.instance
    }

    /// The mounts holding the fork for good (`<inst>/inert`, spec 16,
    /// *Restoring*): a list, empty unless it restored beside a mount that
    /// cannot go live.
    pub(crate) fn inert_value(&self) -> Value {
        Value::Array(
            self.lock()
                .inert
                .iter()
                .map(|mount| Value::from(mount.as_str()))
                .collect(),
        )
    }

    /// The management store's page store (set once, by its spawner).
    pub(crate) fn set_archive(&self, archive: Arc<crate::archive::Archive>) {
        let _ = self.archive.set(archive);
    }

    /// Where an in-place observation keeps its rollback base.
    pub(crate) fn archive(&self) -> Option<&Arc<crate::archive::Archive>> {
        self.archive.get()
    }

    /// A restore with `start: held`: its Blocks go live (their mounts
    /// reconcile, their timers arm) only once the instance holds nothing.
    pub(crate) fn set_restored_held(&self) {
        self.restored_held
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether a restored Block may go live now (spec 16, *Restoring*, 4):
    /// a fork restored held once its last hold is released; one restored
    /// running unless its management hold is taken.
    pub(crate) fn may_go_live(&self) -> bool {
        let state = self.lock();
        match self.restored_held.load(std::sync::atomic::Ordering::SeqCst) {
            true => !state.held(),
            false => state.shutdown || state.paused == Paused::Released,
        }
    }

    /// This Block's capture order, when the hold is established.
    pub(crate) fn take_capture(&self, key: &str) -> Option<CaptureOrder> {
        let mut state = self.lock();
        match state.established() {
            true => state.captures.remove(key),
            false => None,
        }
    }

    /// Whether a capture order waits for this Block now.
    pub(crate) fn capture_ready(&self, key: &str) -> bool {
        let state = self.lock();
        state.established() && state.captures.contains_key(key)
    }

    /// A Block of the instance started with this virtual clock.
    pub(crate) fn attach_clock(&self, clock: &Arc<crate::determinism::VirtualClock>) {
        clock.hold_for_instance(self.lock().established());
        self.clocks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Arc::downgrade(clock));
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Apply `change`, restart or stop the clock, and wake every waiter.
    fn change<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        let out = {
            let mut state = self.lock();
            let was = state.held();
            let out = change(&mut state);
            // The last hold released: every Block of the instance is
            // released, and its breakpoints' `hit` and `missed` go (spec
            // 16, *Breakpoints*).
            if was && !state.held() {
                for info in state.blocks.values_mut() {
                    info.breakpoints.released();
                }
            }
            state.retime();
            // Time stands still while held: the scheduler's passages of
            // time skip the instance's virtual clocks too.
            let established = state.established();
            for clock in self
                .clocks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter_map(Weak::upgrade)
            {
                clock.hold_for_instance(established);
            }
            out
        };
        self.notify();
        out
    }

    /// [`Self::change`] for a change no Block's gate waits on (what the
    /// management store reports): only the management side is woken.
    fn report_change(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.lock());
        self.gate.notify();
    }

    fn notify(&self) {
        self.gate.notify();
        let cells: Vec<Arc<BlockCell>> = self
            .cells
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        for cell in &cells {
            cell.notify_gate();
        }
        // Under `Simulation` a held Block parks with the scheduler, which
        // finds what a hold change allows at its next scheduling point.
        if let Some((_, turnstile)) = cells.iter().find_map(|cell| cell.sim()) {
            turnstile.poke();
        }
    }

    /// Register a Block of the instance under its transcript key, with what
    /// is known of it at load; a run-driven Block (no `unit`) makes the
    /// instance unholdable. `replaying`: its turns will come from a
    /// transcript (it is refused `paused true` from the start, not only
    /// once it runs).
    pub(crate) fn register(
        &self,
        key: &str,
        loaded: Loaded,
        replaying: bool,
        cell: &Arc<BlockCell>,
    ) {
        self.cells
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Arc::downgrade(cell));
        let mut state = self.lock();
        if loaded.unit.is_none() && state.run_driven.is_none() {
            state.run_driven = Some(key.to_string());
        }
        state.blocks.insert(
            key.to_string(),
            BlockTurn {
                loaded,
                status: "created",
                stamp: None,
                turns: 0,
                wake: None,
                replaying,
                step_pending: false,
                step_failed: None,
                cell: Arc::downgrade(cell),
                breakpoints: Default::default(),
                turning: false,
                turn_time: None,
                restored_time: None,
                clock: None,
                error: None,
            },
        );
    }

    /// Whether the instance holds any hold.
    pub(crate) fn held(&self) -> bool {
        self.lock().held()
    }

    /// Whether `key` may not start an ordinary turn now.
    pub(crate) fn blocked(&self, key: &str) -> bool {
        self.lock().blocked(key)
    }

    /// Whether the instance can be held: every Block is turn-driven.
    pub(crate) fn can_hold(&self) -> bool {
        self.lock().run_driven.is_none()
    }

    /// Whether `key` is a Block of the instance.
    pub(crate) fn contains(&self, key: &str) -> bool {
        self.lock().blocks.contains_key(key)
    }

    /// A shutdown of the instance was requested: holds end with the
    /// instance (spec 16), and none is held again. An instance held when
    /// it is shut down runs nothing more: its Blocks end where they stand
    /// at their gates ([`Self::ended_held`]), never released into an
    /// ordinary turn.
    pub(crate) fn shut_down(&self) {
        // Orders no Block will take any more are withdrawn: the capture
        // fails (`conflict`) rather than waiting on them.
        let withdrawn = self.change(|state| {
            if !state.shutdown {
                state.ended_held = state.held();
            }
            state.shutdown = true;
            state.paused = Paused::Released;
            state.stops.clear();
            state.solo.clear();
            std::mem::take(&mut state.captures)
        });
        drop(withdrawn);
        self.stopping.cancel();
    }

    /// Whether the instance was held when it was shut down: a Block at its
    /// gate ends there, running no turn and going live into nothing.
    pub(crate) fn ended_held(&self) -> bool {
        self.lock().ended_held
    }

    /// How long the instance has stood still (held and established) in all.
    pub(crate) fn stopped_for(&self) -> Duration {
        self.stopped_for_at(Instant::now())
    }

    /// [`Self::stopped_for`] as of `now`, so a clock that subtracts it from
    /// its own elapsed time at the same instant never goes backwards.
    pub(crate) fn stopped_for_at(&self, now: Instant) -> Duration {
        let state = self.lock();
        state.stopped_for
            + state
                .stopped_since
                .map_or(Duration::ZERO, |since| now.saturating_duration_since(since))
    }

    // === The driver's side ===

    /// What `key`'s gate allows now. `owed` names the inside Requests it
    /// owes a serve turn, asked only while the instance is held.
    /// Decided under the holds' own lock: an instance held when it was shut
    /// down ends its Blocks here (`Ended`), however late in the driver's
    /// pass the shutdown landed.
    pub(crate) fn gate(&self, key: &str, owed: impl FnOnce() -> Vec<u64>) -> Gate {
        let mut state = self.lock();
        if state.ended_held {
            return Gate::Ended;
        }
        if !state.held() {
            // A Block stopped alone waits for its own release, serving the
            // calls its instance's turns make of it meanwhile.
            if state.blocked(key) {
                let owed = owed();
                return match owed.is_empty() {
                    true => Gate::Wait,
                    false => Gate::Serve(owed),
                };
            }
            state.in_flight += 1;
            state.retime();
            return Gate::Run;
        }
        if state.established() {
            if let Some(order) = state.captures.remove(key) {
                return Gate::Capture(order);
            }
            if let Some(order) = state.steps.remove(key) {
                return Gate::Step(order);
            }
        }
        let owed = owed();
        if owed.is_empty() {
            Gate::Wait
        } else {
            Gate::Serve(owed)
        }
    }

    /// Whether a step or a capture queued for `key` may run now.
    pub(crate) fn step_ready(&self, key: &str) -> bool {
        let state = self.lock();
        state.established() && (state.steps.contains_key(key) || state.captures.contains_key(key))
    }

    /// Whether a Block whose shutdown was requested ends at its gate: the
    /// instance is still held (its holds end only after every cell's
    /// shutdown is requested) or was held when it was shut down. One lock.
    pub(crate) fn ends_at_shutdown(&self) -> bool {
        let state = self.lock();
        state.ended_held || state.held()
    }

    /// A shutdown wakes the Block: count its ordinary turn in flight and
    /// answer `true` — unless the instance is held, or was held when it
    /// was shut down, when it runs nothing more (`false`: it ends at its
    /// gate). Decided under one lock, so a shutdown that ends the holds
    /// concurrently is seen either way: still held, or ended held.
    #[must_use]
    pub(crate) fn enter_released(&self) -> bool {
        self.change(|state| {
            if state.ended_held || state.held() {
                return false;
            }
            state.in_flight += 1;
            true
        })
    }

    /// `key`'s turn returned (`ordinary`: one counted in flight). Hold-taking
    /// writes it made from inside the instance take effect now.
    pub(crate) fn turn_returned(self: &Arc<Self>, key: &str, ordinary: bool) {
        let deferred = self.change(|state| {
            if ordinary {
                state.in_flight = state.in_flight.saturating_sub(1);
            }
            let (mine, rest) = std::mem::take(&mut state.deferred)
                .into_iter()
                .partition(|(caller, _)| caller == key);
            state.deferred = rest;
            let mut actions = Vec::new();
            for (_, action) in mine {
                match action {
                    Deferred::Pause => {
                        if state.paused == Paused::Pending {
                            state.paused = Paused::Taken;
                        }
                    }
                    // Each one's hold is taken now, before any Block reaches
                    // its gate again; they run among the instance's actions
                    // in the order they were written.
                    action => {
                        state.actions += 1;
                        actions.push(action);
                    }
                }
            }
            actions
        });
        if deferred.is_empty() {
            return;
        }
        let holds = self.clone();
        tokio::spawn(async move {
            for action in deferred {
                match action {
                    Deferred::Step { block, budget } => {
                        let result = holds.step(&block, budget, true).await;
                        if let Err(error) = &result {
                            tracing::warn!(block = %block, %error, "a step requested from inside failed");
                        }
                        holds.report_change(|state| {
                            if let Some(info) = state.blocks.get_mut(&block) {
                                info.step_pending = false;
                                info.step_failed = result.err().map(|error| error.to_string());
                            }
                        });
                    }
                    Deferred::Capture { spec, id } => {
                        // No caller waits on it: the instance's shutdown
                        // ends it.
                        let cancel = holds.stopping.clone();
                        if let Err(error) = holds.capture(spec, Some(id), true, &cancel).await {
                            tracing::warn!(id, %error, "a checkpoint requested from inside failed");
                        }
                    }
                    Deferred::Pause => {}
                }
            }
        });
    }

    /// `key` returned `3`: its stop hold — or, in an instance that cannot be
    /// held (it has a run-driven Block), a stop of `key` alone, as before
    /// holds (spec 16, *Holds*).
    pub(crate) fn stop(&self, key: &str) {
        self.change(|state| {
            if state.run_driven.is_some() {
                state.solo.insert(key.to_string());
            } else {
                state.stops.insert(key.to_string());
            }
        });
    }

    /// A spawn with `start: "held"` (spec 16, *The Management Store*): the
    /// management hold, taken before any Block starts, or why the instance
    /// cannot be held (`conflict`, as `paused true` would answer).
    pub(crate) fn hold_at_start(&self) -> Result<(), Error> {
        self.holdable()?;
        // Replayed turns pass no gate: a Block that will replay is refused
        // from its start, as `paused true` refuses it (*Holds*).
        if let Some(key) = self
            .lock()
            .blocks
            .iter()
            .find_map(|(key, info)| info.replaying.then(|| key.clone()))
        {
            return Err(Error::conflict(format!(
                "the instance cannot be held: block '{key}' will be replayed"
            )));
        }
        self.pause_now();
        Ok(())
    }

    /// A pausing seek: the management hold is taken, when the instance can
    /// be held.
    pub(crate) fn pause_now(&self) {
        self.change(|state| {
            if state.run_driven.is_none() {
                state.paused = Paused::Taken;
            }
        });
    }

    /// Update what the management store reports about `key`.
    pub(crate) fn report(
        &self,
        key: &str,
        status: Option<&'static str>,
        stamp: Option<crate::transcript::Stamp>,
        turns: u64,
        wake: Option<Value>,
    ) {
        self.report_change(|state| {
            if let Some(info) = state.blocks.get_mut(key) {
                if let Some(status) = status {
                    info.status = status;
                }
                if stamp.is_some() {
                    info.stamp = stamp;
                }
                info.turns = turns;
                info.wake = wake;
            }
        });
    }

    /// Whether `key` is marked replaying.
    #[cfg(test)]
    pub(crate) fn replaying(&self, key: &str) -> bool {
        self.lock()
            .blocks
            .get(key)
            .is_some_and(|info| info.replaying)
    }

    /// Whether `key`'s turns come from a transcript.
    pub(crate) fn set_replaying(&self, key: &str, replaying: bool) {
        let mut state = self.lock();
        if let Some(info) = state.blocks.get_mut(key) {
            info.replaying = replaying;
        }
    }

    /// `key`'s replay handed off live: what was written during it takes
    /// effect here (spec 16, *Breakpoints*), those the replay passed
    /// missed — before the Block's first live boundary, so a `time`
    /// breakpoint inside the idle stretch it hands off into is hit there.
    pub(crate) fn handed_off(&self, key: &str) {
        self.report_change(|state| {
            if let Some(info) = state.blocks.get_mut(key) {
                info.replaying = false;
                info.settle(None);
            }
        });
    }

    /// `key`'s run ended: it is finished (failed, with `error`'s `{kind,
    /// message}`, when its run failed), and a step or capture queued for it
    /// (the capture then fails), or its stop hold, goes with it.
    pub(crate) fn ended(&self, key: &str, error: Option<Value>) {
        let withdrawn = self.change(|state| {
            if let Some(info) = state.blocks.get_mut(key) {
                info.status = "finished";
                info.error = error;
                // It replays nothing any more.
                info.replaying = false;
            }
            state.steps.remove(key);
            state.stops.remove(key);
            state.solo.remove(key);
            state.captures.remove(key)
        });
        drop(withdrawn);
    }

    // === The management side ===

    /// Holds need every Block of the instance turn-driven (`conflict`,
    /// naming the first that is not).
    fn holdable(&self) -> Result<(), Error> {
        let state = self.lock();
        if state.shutdown {
            return Err(Error::conflict(
                "the instance cannot be held: it is shutting down",
            ));
        }
        match &state.run_driven {
            Some(key) => Err(Error::conflict(format!(
                "the instance cannot be held: block '{key}' is run-driven"
            ))),
            None => Ok(()),
        }
    }

    /// `paused true` also needs no Block replaying: replayed turns never
    /// pass the gate, so the hold would hold nothing.
    fn pausable(&self) -> Result<(), Error> {
        self.holdable()?;
        let state = self.lock();
        // A Block never started replays nothing yet (started during a hold,
        // it replays its prefix and parks at its gate); a finished one
        // replays nothing any more.
        let replays = |info: &BlockTurn| {
            let started = info
                .cell
                .upgrade()
                .is_some_and(|cell| cell.state() != crate::block::BlockState::Created);
            info.replaying && started && info.status != "finished"
        };
        match state.blocks.iter().find(|(_, info)| replays(info)) {
            Some((key, _)) => Err(Error::conflict(format!(
                "the instance cannot be paused: block '{key}' is being replayed"
            ))),
            None => Ok(()),
        }
    }

    /// Whether the caller is a turn of this instance, and which Block's.
    fn inside(self: &Arc<Self>) -> Option<String> {
        caller().and_then(|(holds, key)| Arc::ptr_eq(&holds, self).then_some(key))
    }

    /// Park until the holds are established (or nothing is held any more:
    /// another writer released them), or `cancel` fires.
    async fn wait_established(
        &self,
        cancel: &structfs_service::handles::CancelToken,
    ) -> Result<(), Error> {
        self.gate
            .wait_until_cancellable(cancel, || {
                let state = self.lock();
                (state.in_flight == 0 || !state.held()).then_some(())
            })
            .await
            .map_err(|c| c.into_error("the hold's handle was released"))
    }

    /// `write <inst>/paused <bool>`. `true` takes the management hold and
    /// answers once it is established — at once, with `paused` reading
    /// `"pending"`, when the caller is a turn of the instance. `false`
    /// releases only the management hold.
    pub(crate) async fn set_paused(
        self: &Arc<Self>,
        paused: bool,
        cancel: &structfs_service::handles::CancelToken,
    ) -> Result<(), Error> {
        if !paused {
            // A fork holding state no live mount can take back never runs
            // (spec 16, *Restoring*).
            if let Some(mount) = self.inert_mount() {
                return Err(inert_refusal(&mount));
            }
            // A fork acts on nothing until its effects are accepted (spec
            // 16, *Restoring*): its last hold stays.
            if let Some(mount) = self.unaccepted_release() {
                return Err(Error::conflict(format!(
                    "the fork's checkpoint lists the effect '{mount}', not accepted: write it \
                     to accept first"
                )));
            }
            self.change(|state| {
                state.paused = Paused::Released;
                state
                    .deferred
                    .retain(|(_, a)| !matches!(a, Deferred::Pause));
            });
            return Ok(());
        }
        self.pausable()?;
        if let Some(caller) = self.inside() {
            self.change(|state| {
                if state.paused == Paused::Released {
                    state.paused = Paused::Pending;
                    state.deferred.push((caller, Deferred::Pause));
                }
            });
            return Ok(());
        }
        self.change(|state| state.paused = Paused::Taken);
        self.wait_established(cancel).await
    }

    /// `paused`: `true`, `false`, or `"pending"`.
    pub(crate) fn paused_value(&self) -> Value {
        match self.lock().paused {
            Paused::Released => Value::Bool(false),
            Paused::Pending => Value::from("pending"),
            Paused::Taken => Value::Bool(true),
        }
    }

    /// The transcript keys of the instance's Blocks.
    pub(crate) fn block_keys(&self) -> Vec<String> {
        self.lock().blocks.keys().cloned().collect()
    }

    /// `<inst>/blocks/<b>/turn`, or `None` for no such Block.
    pub(crate) fn turn_value(&self, key: &str) -> Option<Value> {
        let state = self.lock();
        let info = state.blocks.get(key)?;
        // A failed run reads `failed`, and why (spec 16, *Controlling
        // turns*).
        let status = match &info.error {
            Some(_) => "failed",
            None => info.status,
        };
        let mut map = BTreeMap::from([
            ("status".to_string(), Value::from(status)),
            ("held".to_string(), Value::Bool(state.held())),
            ("turns".to_string(), Value::Unsigned(info.turns)),
        ]);
        match &info.loaded.unit {
            Some(unit) => map.insert("unit".to_string(), Value::from(unit.as_str())),
            None => map.insert("run_driven".to_string(), Value::Bool(true)),
        };
        // Several units: their names in index order (spec 16, *Controlling
        // turns*), and the stamp a map of them.
        if let Some(units) = &info.loaded.units {
            map.insert(
                "units".to_string(),
                Value::Array(units.iter().map(|u| Value::from(u.as_str())).collect()),
            );
        }
        // Decided at load (spec 16, *Checkpointable modules*).
        map.insert(
            "checkpointable".to_string(),
            Value::Bool(info.loaded.uncheckpointable.is_none()),
        );
        if let Some(reason) = &info.loaded.uncheckpointable {
            map.insert("reason".to_string(), Value::from(reason.as_str()));
        }
        // Declared caches (spec 16, *Declared caches*), as declared.
        if !info.loaded.caches.is_empty() {
            map.insert(
                "caches".to_string(),
                Value::Array(
                    info.loaded
                        .caches
                        .iter()
                        .map(|(first, pages)| {
                            Value::Map(BTreeMap::from([
                                ("first".to_string(), Value::Unsigned(*first)),
                                ("pages".to_string(), Value::Unsigned(*pages)),
                            ]))
                        })
                        .collect(),
                ),
            );
        }
        if let Some(stamp) = &info.stamp {
            map.insert("stamp".to_string(), stamp.to_value());
        }
        if let Some(wake) = &info.wake {
            map.insert("wake".to_string(), wake.clone());
        }
        if let Some(error) = &info.error {
            map.insert("error".to_string(), error.clone());
        }
        // Under a virtual clock, the Block's `iso/time/monotonic`, peeked:
        // where a `time` target or breakpoint landed (spec 16).
        if let Some(time) = info.time() {
            map.insert("time".to_string(), Value::Unsigned(time));
        }
        // Breakpoints (spec 16): what the Block is stopped at, and what it
        // missed since its last release.
        if let Some(hit) = info.breakpoints.hit_value() {
            map.insert("hit".to_string(), hit);
        }
        if let Some(missed) = info.breakpoints.missed_value() {
            map.insert("missed".to_string(), missed);
        }
        if info.step_pending {
            map.insert("step".to_string(), Value::from("pending"));
        } else if let Some(failed) = &info.step_failed {
            map.insert(
                "step".to_string(),
                Value::Map(BTreeMap::from([(
                    "failed".to_string(),
                    Value::from(failed.as_str()),
                )])),
            );
        }
        Some(Value::Map(map))
    }

    /// `write <inst>/blocks/<b>/turn {"resume": true}`: release `key`'s stop
    /// hold (nothing changes when it holds none).
    pub(crate) fn resume(&self, key: &str) -> Result<(), Error> {
        if !self.lock().blocks.contains_key(key) {
            return Err(no_block(key));
        }
        self.change(|state| {
            let stopped = state.stops.remove(key) | state.solo.remove(key);
            // Released: what it stopped at, and what it missed, go.
            if let Some(info) = state.blocks.get_mut(key).filter(|_| stopped) {
                info.breakpoints.released();
            }
        });
        Ok(())
    }

    // === Breakpoints (spec 16, *Breakpoints*) ===

    /// `write <inst>/blocks/<b>/breakpoints {"unit"?: u, "at": n}`: mint a
    /// breakpoint; its id. It takes effect at the Block's next boundary —
    /// at once when no turn of it is in flight and it does not replay. A
    /// unit the Block does not declare is `invalid_argument`; `time` under
    /// `Live`, an `at` its counter had already reached at its last
    /// boundary, and a run-driven or finished Block are `conflict`. No hold
    /// is taken, so it is answered at once, from inside the instance too.
    pub(crate) fn set_breakpoint(&self, key: &str, value: &Value) -> Result<u64, Error> {
        let (unit, at) = crate::breakpoint::request(value)?;
        self.report_change_result(|state| {
            let live = state.instance.as_ref().is_some_and(|instance| {
                instance
                    .determinism
                    .get(&structfs_core_store::path!("mode"))
                    == Some(&Value::from("live"))
            });
            let Some(info) = state.blocks.get_mut(key) else {
                return Err(no_block(key));
            };
            let refused = |why: String| {
                Err(Error::conflict(format!(
                    "cannot set a breakpoint on block '{key}': {why}"
                )))
            };
            let Some(primary) = info.loaded.unit.clone() else {
                return refused("it is run-driven".into());
            };
            let unit = info
                .loaded
                .resolve_unit(unit.as_deref(), true)?
                .unwrap_or_else(|| primary.clone());
            // A Block not started yet has no clock: under a virtual one its
            // `time` starts at 0, as its other counters do.
            let clockless = info.clock.is_none() && info.status != "created";
            if unit == crate::turn::TIME_UNIT && (live || clockless) {
                return refused("the time unit needs a virtual clock".into());
            }
            if info.status == "finished" {
                return refused("it has finished".into());
            }
            // Already passed means at its last boundary (spec 16): a turn in
            // flight is judged where it began.
            let time = info.boundary_time();
            let now = crate::breakpoint::Counters {
                stamp: info.stamp.as_ref(),
                primary: &primary,
                time,
            };
            let counter = match now.of(&unit) {
                Some(counter) => counter,
                // Nothing counted yet: it starts at 0.
                None if info.status == "created" => 0,
                None => {
                    return refused(format!("it exports no counter in {unit}"));
                }
            };
            if at <= counter {
                return refused(format!(
                    "{unit} {at} is already passed: the block's counter in {unit} is {counter}"
                ));
            }
            let timed = unit == crate::turn::TIME_UNIT;
            let id = info
                .breakpoints
                .add(crate::breakpoint::Breakpoint { unit, at })?;
            if !info.turning && !info.replaying {
                info.breakpoints.take_effect(&now);
            }
            Ok((id, timed))
        })
        .map(|(id, timed)| {
            // An idle wait keeps its time wakes: one in `time` joins them
            // (the Block's gate looks again).
            if timed {
                self.notify();
            }
            id
        })
    }

    /// [`Self::report_change`] for a change that may be refused.
    fn report_change_result<T>(
        &self,
        change: impl FnOnce(&mut State) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let out = change(&mut self.lock());
        self.gate.notify();
        out
    }

    /// `blocks/<b>/breakpoints`: the ids of `key`'s breakpoints, or `None`
    /// for no such Block.
    pub(crate) fn breakpoint_ids(&self, key: &str) -> Option<Vec<u64>> {
        self.lock()
            .blocks
            .get(key)
            .map(|info| info.breakpoints.ids())
    }

    /// `blocks/<b>/breakpoints/<id>`: `{unit, at}`.
    pub(crate) fn breakpoint(&self, key: &str, id: u64) -> Option<Value> {
        self.lock()
            .blocks
            .get(key)?
            .breakpoints
            .get(id)
            .map(crate::breakpoint::Breakpoint::to_value)
    }

    /// Delete breakpoint `id` of `key` (`None`: every one). `not_found`
    /// when it is gone.
    pub(crate) fn delete_breakpoint(&self, key: &str, id: Option<u64>) -> Result<(), Error> {
        let timed = self.report_change_result(|state| {
            let Some(info) = state.blocks.get_mut(key) else {
                return Err(no_block(key));
            };
            let timed = |b: Option<&crate::breakpoint::Breakpoint>| {
                b.is_some_and(|b| b.unit == crate::turn::TIME_UNIT)
            };
            match id {
                None => {
                    let any_timed = info
                        .breakpoints
                        .ids()
                        .into_iter()
                        .any(|id| timed(info.breakpoints.get(id)));
                    info.breakpoints.clear();
                    Ok(any_timed)
                }
                Some(id) if info.breakpoints.get(id).is_some() => {
                    let was_timed = timed(info.breakpoints.get(id));
                    info.breakpoints.delete(id);
                    Ok(was_timed)
                }
                Some(id) => Err(Error::not_found(Path::from_components(vec![
                    "blocks".to_string(),
                    PathComponent::encode(key).to_string(),
                    "breakpoints".to_string(),
                    id.to_string(),
                ]))),
            }
        })?;
        // An idle wait kept a `time` breakpoint among its time wakes: it
        // looks again (the Block's gate), and never wakes for one gone.
        if timed {
            self.notify();
        }
        Ok(())
    }

    /// The driver: a live turn of `key` that is never trimmed (a serve
    /// turn) begins: writes wait for its boundary.
    pub(crate) fn turn_begins(&self, key: &str) {
        if let Some(info) = self.lock().blocks.get_mut(key) {
            info.begin_turn();
        }
    }

    /// The driver: a live turn of `key` ended at `stamp` without being
    /// evaluated (a serve turn, or one that failed to begin): the Block is
    /// reported there, and what was written takes effect.
    pub(crate) fn settle_breakpoints(&self, key: &str, stamp: Option<&crate::transcript::Stamp>) {
        self.report_change(|state| {
            if let Some(info) = state.blocks.get_mut(key) {
                info.settle(stamp);
            }
        });
    }

    /// A restored `key` stands at `time` on its virtual clock (its
    /// checkpoint's instant) from its instantiation; `None` once its driver
    /// has applied the checkpoint, the clock itself reading it from then.
    pub(crate) fn set_restored_time(&self, key: &str, time: Option<u64>) {
        if let Some(info) = self.lock().blocks.get_mut(key) {
            info.restored_time = time;
        }
    }

    /// `key`'s virtual clock (the `time` unit), once it has one.
    pub(crate) fn attach_block_clock(
        &self,
        key: &str,
        clock: &Arc<crate::determinism::VirtualClock>,
    ) {
        if let Some(info) = self.lock().blocks.get_mut(key) {
            info.clock = Some(Arc::downgrade(clock));
        }
    }

    /// The driver, before an ordinary live turn of `key`, which stands at
    /// `stamp`: what was written takes effect (missed when passed), and
    /// the distance to the nearest breakpoint in force in each unit, by
    /// unit, is what trims the turn. The turn is in flight from here, under
    /// the same lock: a breakpoint written after this waits for its
    /// boundary, never in force untrimmed (spec 16, *Taking effect*).
    pub(crate) fn breakpoints_ahead(
        &self,
        key: &str,
        stamp: Option<&crate::transcript::Stamp>,
    ) -> BTreeMap<String, u64> {
        self.report_change_result(|state| {
            let Some(info) = state.blocks.get_mut(key) else {
                return Ok(BTreeMap::new());
            };
            let Some(primary) = info.loaded.unit.clone() else {
                return Ok(BTreeMap::new());
            };
            if let Some(stamp) = stamp {
                info.stamp = Some(stamp.clone());
            }
            let time = info.time();
            let now = crate::breakpoint::Counters {
                stamp,
                primary: &primary,
                time,
            };
            info.breakpoints.take_effect(&now);
            let nearest = info.breakpoints.nearest(&now);
            info.begin_turn();
            Ok(nearest)
        })
        .unwrap_or_default()
    }

    /// The driver, after an ordinary live turn of `key` that returned
    /// `result` and left it at `stamp`: every breakpoint in force that it
    /// reached is hit (dropped when the run is over, `result` `2`). Answers
    /// whether any was hit: the Block then takes its stop hold. The Block is
    /// reported at `stamp`, with its `turns` and the `wake` set the turn
    /// left, and its turn ends here, under the same lock and before any stop
    /// hold is visible: a write judges "already passed" against where it
    /// stands, and no read shows the hold and the hit beside the previous
    /// turn's count or wake set.
    pub(crate) fn evaluate_breakpoints(
        &self,
        key: &str,
        stamp: Option<&crate::transcript::Stamp>,
        result: i32,
        turns: u64,
        wake: Option<Value>,
    ) -> bool {
        self.report_change_result(|state| {
            let Some(info) = state.blocks.get_mut(key) else {
                return Ok(false);
            };
            info.turning = false;
            if let Some(stamp) = stamp {
                info.stamp = Some(stamp.clone());
            }
            info.turns = turns;
            info.wake = wake;
            let Some(primary) = info.loaded.unit.clone() else {
                return Ok(false);
            };
            let time = info.time();
            let now = crate::breakpoint::Counters {
                stamp,
                primary: &primary,
                time,
            };
            let hit = info
                .breakpoints
                .evaluate(&now, result == crate::turn::FINISHED);
            // Its scheduling state there, with the stamp: no read shows
            // `held` and `hit` beside the previous status (`finished` is
            // reported where the run ends).
            match result {
                crate::turn::RUNNING if hit => info.status = "stopped",
                crate::turn::RUNNING => info.status = "running",
                crate::turn::IDLE => info.status = "idle",
                crate::turn::STOPPED => info.status = "stopped",
                _ => {}
            }
            Ok(hit)
        })
        .unwrap_or(false)
    }

    /// The instant of `key`'s nearest `time` breakpoint in force, on its
    /// `iso/time/monotonic` scale: a time wake of the runtime's own for its
    /// idle wait (spec 16, *Units and breakpoints under determinism*).
    pub(crate) fn time_break(&self, key: &str) -> Option<i64> {
        let state = self.lock();
        let info = state.blocks.get(key)?;
        let primary = info.loaded.unit.clone()?;
        let now = crate::breakpoint::Counters {
            stamp: info.stamp.as_ref(),
            primary: &primary,
            time: info.time(),
        };
        let distance = *info.breakpoints.nearest(&now).get(crate::turn::TIME_UNIT)?;
        let at = now.time?.saturating_add(distance);
        i64::try_from(at).ok()
    }

    /// An idle `key`'s clock reached a `time` breakpoint inside its idle
    /// stretch: it is hit, and the Block takes its stop hold, idle (spec 16,
    /// *Breakpoints*, `time` breakpoints). Answers whether one was.
    pub(crate) fn hit_time(&self, key: &str) -> bool {
        self.change(|state| {
            let run_driven = state.run_driven.is_some();
            let Some(info) = state.blocks.get_mut(key) else {
                return false;
            };
            let Some(primary) = info.loaded.unit.clone() else {
                return false;
            };
            let time = info.time();
            let stamp = info.stamp.clone();
            let now = crate::breakpoint::Counters {
                stamp: stamp.as_ref(),
                primary: &primary,
                time,
            };
            if !info.breakpoints.evaluate(&now, false) {
                return false;
            }
            match run_driven {
                true => state.solo.insert(key.to_string()),
                false => state.stops.insert(key.to_string()),
            };
            true
        })
    }

    /// Under `Simulation`, at an instant of the scheduler's step 4 (or as
    /// an idle Block's wakes are evaluated): every idle Block of the
    /// instance whose clock reached a `time` breakpoint hits it and takes
    /// its stop hold, before anything of the instance due then fires
    /// (spec 16, *Units and breakpoints under determinism*). Answers
    /// whether the instance is held now: then nothing of it fires (that
    /// fires at the release).
    pub(crate) fn hit_due_times(&self) -> bool {
        let due = |info: &BlockTurn| {
            let time = info.time();
            !info.turning
                && info.status == "idle"
                && info.loaded.unit.is_some()
                && info.breakpoints.any_in_force(|b| {
                    b.unit == crate::turn::TIME_UNIT && time.is_some_and(|time| time >= b.at)
                })
        };
        {
            let state = self.lock();
            if !state.blocks.values().any(due) {
                return state.held();
            }
        }
        self.change(|state| {
            let run_driven = state.run_driven.is_some();
            let keys: Vec<String> = state
                .blocks
                .iter()
                .filter(|(_, info)| due(info))
                .map(|(key, _)| key.clone())
                .collect();
            for key in keys {
                let Some(info) = state.blocks.get_mut(&key) else {
                    continue;
                };
                let Some(primary) = info.loaded.unit.clone() else {
                    continue;
                };
                let (stamp, time) = (info.stamp.clone(), info.time());
                let now = crate::breakpoint::Counters {
                    stamp: stamp.as_ref(),
                    primary: &primary,
                    time,
                };
                if info.breakpoints.evaluate(&now, false) {
                    match run_driven {
                        true => state.solo.insert(key),
                        false => state.stops.insert(key),
                    };
                }
            }
            state.held()
        })
    }

    /// What a checkpoint holds of `key`'s breakpoints, when it has any or
    /// has minted any: those in force where it stands (its last boundary).
    pub(crate) fn capture_breakpoints(&self, key: &str) -> Option<Value> {
        let state = self.lock();
        let info = state.blocks.get(key)?;
        let primary = info.loaded.unit.clone().unwrap_or_default();
        let now = crate::breakpoint::Counters {
            stamp: info.stamp.as_ref(),
            primary: &primary,
            time: info.boundary_time(),
        };
        info.breakpoints
            .any()
            .then(|| info.breakpoints.capture(&now))
    }

    /// A restored Block's breakpoints (spec 16, *What a checkpoint holds*):
    /// in force at once, or at its handoff when it replays; when it was
    /// captured stopped at one, its stop hold is taken now, from its
    /// instantiation. Answers whether it was.
    pub(crate) fn restore_breakpoints(&self, key: &str, value: &Value, replaying: bool) -> bool {
        let Some(restored) = crate::breakpoint::Breakpoints::restored(value, replaying) else {
            return false;
        };
        let hit = restored.is_hit();
        self.change(|state| {
            if let Some(info) = state.blocks.get_mut(key) {
                info.breakpoints = restored;
            }
        });
        hit
    }

    /// Why `key` cannot be stepped, if it cannot. A Block with no turn yet
    /// (`created`, as a spawn `start: "held"` leaves it) can be: the step
    /// is its first turn, `start`, under the step's budget. Only a Block
    /// whose run is in progress (its cell `Starting` or `Running`) can: one
    /// whose run has not begun (a Block started lazily, on its first call)
    /// or is over (it failed to start, or is stopping) has nothing to take
    /// the step.
    fn steppable(&self, key: &str) -> Result<(), Error> {
        let state = self.lock();
        let Some(info) = state.blocks.get(key) else {
            return Err(no_block(key));
        };
        let refused = |why: &str| Err(Error::conflict(format!("cannot step block '{key}': {why}")));
        if info.loaded.unit.is_none() {
            return refused("it is run-driven");
        }
        if info.replaying {
            return refused("it is being replayed (seek it by unit instead)");
        }
        if info.status == "finished" {
            return refused("it has finished");
        }
        use crate::block::BlockState;
        match info.cell.upgrade().map(|cell| cell.state()) {
            Some(BlockState::Starting | BlockState::Running) => Ok(()),
            Some(BlockState::Created) => {
                refused("its run has not begun (a lazy Block starts on its first call)")
            }
            Some(BlockState::Failed) => refused("it failed"),
            Some(BlockState::Stopping | BlockState::Stopped) | None => refused("its run is over"),
        }
    }

    /// `write <inst>/blocks/<b>/step {"budget": n}`: take a hold, run one
    /// ordinary turn of `key` with `budget` once the hold is established,
    /// and release it. Answers when the turn returns — at once, with `turn`
    /// reading `"step": "pending"`, when the caller is a turn of the
    /// instance.
    pub(crate) async fn request_step(
        self: &Arc<Self>,
        key: &str,
        budget: u64,
        unit: Option<&str>,
    ) -> Result<(), Error> {
        // A unit the Block does not declare, or `time`, is malformed for
        // that Block whatever its state (spec 16, *Controlling turns*).
        let unit = match self.lock().blocks.get(key) {
            Some(info) => info.loaded.resolve_unit(unit, false)?,
            None => return Err(no_block(key)),
        };
        let budget = TurnBudget::of(unit, budget);
        self.holdable()?;
        self.steppable(key)?;
        if let Some(caller) = self.inside() {
            self.change(|state| {
                if let Some(info) = state.blocks.get_mut(key) {
                    info.step_pending = true;
                    info.step_failed = None;
                }
                state.deferred.push((
                    caller,
                    Deferred::Step {
                        block: key.to_string(),
                        budget,
                    },
                ));
            });
            return Ok(());
        }
        self.step(key, budget, false).await
    }

    /// One step, serialized with the instance's other actions. Its hold is
    /// taken first (`held`: already taken), and released when it ends.
    async fn step(
        self: &Arc<Self>,
        key: &str,
        budget: TurnBudget,
        held: bool,
    ) -> Result<(), Error> {
        if !held {
            self.change(|state| state.actions += 1);
        }
        let _release = Release(self);
        let _serial = self.actions.lock().await;
        // Dropped before `_serial`: the next action finds no order left.
        let _untaken = Untaken(self, key);
        self.steppable(key)?;
        let (reply, answer) = oneshot::channel();
        self.change(|state| {
            // A step runs: what the Block was stopped at is no longer
            // `hit` (spec 16, *Breakpoints*).
            if let Some(info) = state.blocks.get_mut(key) {
                info.breakpoints.stepped();
            }
            state
                .steps
                .insert(key.to_string(), StepOrder { budget, reply });
        });
        answer.await.unwrap_or_else(|_| {
            Err(Error::conflict(format!(
                "block '{key}' ended before its step ran"
            )))
        })
    }
}

// === Checkpoints (spec 16) ===
impl Holds {
    /// What a checkpoint holds of the instance as a whole, known once it is
    /// instantiated.
    pub(crate) fn set_instance(&self, info: InstanceInfo) {
        self.lock().instance = Some(info);
    }

    /// Why the instance cannot be captured now, if it cannot: it cannot be
    /// held, a Block replays, a module is not checkpointable, a Block has
    /// finished (each `conflict`, naming the Block).
    fn capturable(&self) -> Result<(), Error> {
        self.pausable()?;
        let state = self.lock();
        for (key, info) in &state.blocks {
            if let Some(reason) = &info.loaded.uncheckpointable {
                return Err(Error::conflict(format!(
                    "cannot checkpoint: block '{key}' is not checkpointable: {reason}"
                )));
            }
            if info.status == "finished" {
                return Err(Error::conflict(format!(
                    "cannot checkpoint: block '{key}' has finished"
                )));
            }
        }
        Ok(())
    }

    /// `write <inst>/checkpoints {…}`: take a hold, capture every Block at
    /// the common boundary once it is established, mint the checkpoint and
    /// release the hold; answers its id. From a turn of the instance itself
    /// it answers at once with a pending id, captured when the caller's
    /// turn returns.
    pub(crate) async fn request_checkpoint(
        self: &Arc<Self>,
        spec: CaptureSpec,
        cancel: &structfs_service::handles::CancelToken,
    ) -> Result<u64, Error> {
        self.capturable()?;
        if let Some(caller) = self.inside() {
            let id = spec.archive.reserve(Some(spec.from))?;
            self.change(|state| {
                state
                    .deferred
                    .push((caller, Deferred::Capture { spec, id }))
            });
            return Ok(id);
        }
        self.capture(spec, None, false, cancel).await
    }

    /// One capture, serialized with the instance's other actions. Its hold
    /// is taken first (`held`: already taken), and released when it ends.
    /// A pending `id` becomes the checkpoint, or a failure.
    async fn capture(
        self: &Arc<Self>,
        spec: CaptureSpec,
        id: Option<u64>,
        held: bool,
        cancel: &structfs_service::handles::CancelToken,
    ) -> Result<u64, Error> {
        if !held {
            self.change(|state| state.actions += 1);
        }
        let _release = Release(self);
        let _serial = self.actions.lock().await;
        let result = self.capture_held(&spec, id, cancel).await;
        if let (Err(error), Some(id)) = (&result, id) {
            spec.archive.fail(id, error);
        }
        result
    }

    async fn capture_held(
        self: &Arc<Self>,
        spec: &CaptureSpec,
        id: Option<u64>,
        cancel: &structfs_service::handles::CancelToken,
    ) -> Result<u64, Error> {
        self.capturable()?;
        self.wait_established(cancel).await?;
        // Established: no Block ran out from under the check (a shutdown,
        // a Block that finished meanwhile).
        self.capturable()?;
        let job = crate::checkpoint::CaptureJob::new(&spec.archive);
        let (mut info, blocks) = {
            let state = self.lock();
            let info = state.instance.clone().ok_or_else(|| {
                Error::conflict("cannot checkpoint: the instance's definition is not known")
            })?;
            let blocks: Vec<(String, Loaded, bool)> = state
                .blocks
                .iter()
                .map(|(key, block)| {
                    // A Block with no turn returned has no state yet: it
                    // starts fresh in a restore.
                    let asked = block.status != "created";
                    (key.clone(), block.loaded.clone(), asked)
                })
                .collect();
            (info, blocks)
        };
        // The scheduler's draw state at the boundary, before any other
        // instance draws on (spec 16, *What a checkpoint holds*).
        // Exact only when this instance is the turnstile's sole user; a
        // restore applies it only into a turnstile of its own (spec 16).
        info.scheduler_rng = info.turnstile.as_ref().map(|turnstile| turnstile.rng());
        let mut answers = Vec::new();
        let shut = self.change(|state| {
            // After a shutdown no Block takes an order: none is posted.
            if state.shutdown {
                return true;
            }
            for (key, _, asked) in &blocks {
                if *asked {
                    let (reply, answer) = oneshot::channel();
                    state.captures.insert(
                        key.clone(),
                        CaptureOrder {
                            job: job.clone(),
                            reply,
                        },
                    );
                    answers.push((key.clone(), answer));
                }
            }
            false
        });
        if shut {
            return Err(Error::conflict(
                "the instance cannot be held: it is shutting down",
            ));
        }
        // Orders no Block took are withdrawn, however this ends.
        let _untaken = Uncaptured(self);
        let mut parts = std::collections::BTreeMap::new();
        for (key, answer) in answers {
            let part = tokio::select! {
                part = answer => part.unwrap_or_else(|_| {
                    Err(Error::conflict(format!("block '{key}' ended before it was captured")))
                })?,
                () = cancel.cancelled() => {
                    return Err(Error::cancelled("the checkpoint's handle was released"));
                }
            };
            parts.insert(key, part);
        }
        let id = match id {
            Some(id) => id,
            None => spec.archive.reserve(Some(spec.from))?,
        };
        let parent = spec.archive.parent_of(spec.from, id);
        let value = crate::checkpoint::assemble(&job, &info, spec, parent, &blocks, parts);
        let value = match value {
            Ok(value) => value,
            Err(error) => {
                if spec.archive.checkpoint(id).is_some() {
                    spec.archive.fail(id, &error);
                }
                return Err(error);
            }
        };
        job.commit(id, value)?;
        Ok(id)
    }

    // === Forks ===

    /// A fork restored with `effects` not accepted: releasing its last hold
    /// is `conflict` until they are.
    pub(crate) fn set_unaccepted(&self, effects: BTreeSet<String>, accepted: BTreeSet<String>) {
        self.change(|state| {
            state.unaccepted = effects
                .into_iter()
                .filter(|effect| !accepted.contains(effect))
                .collect();
            state.accepted = accepted;
        });
    }

    /// `<inst>/accept`: the mounts accepted.
    pub(crate) fn accept_value(&self) -> Value {
        Value::Array(
            self.lock()
                .accepted
                .iter()
                .map(|mount| Value::from(mount.as_str()))
                .collect(),
        )
    }

    /// `write <inst>/accept [mount, …]`: accept these too. Once none is
    /// left unaccepted, the fork runs as soon as nothing else holds it.
    pub(crate) fn accept(&self, mounts: Vec<String>) {
        self.change(|state| {
            for mount in mounts {
                state.unaccepted.remove(&mount);
                state.accepted.insert(mount);
            }
        });
    }

    /// A fork's effect not yet accepted, if any: while one is, `paused
    /// false` is refused (the fork stays held whatever else is released).
    fn unaccepted_release(&self) -> Option<String> {
        let state = self.lock();
        match state.shutdown {
            true => None,
            false => state.unaccepted.iter().next().cloned(),
        }
    }

    /// A restored Block's mount `mount` holds checkpoint state it cannot
    /// take live ([`crate::SeekResume::goes_live`]): the instance is held
    /// for as long as it lives, and `paused false` is refused.
    pub(crate) fn hold_inert(&self, mount: &str) {
        self.change(|state| {
            state.inert.insert(mount.to_string());
        });
    }

    /// A mount holding the fork for good, if any ([`Self::hold_inert`]).
    pub(crate) fn inert_mount(&self) -> Option<String> {
        let state = self.lock();
        match state.shutdown {
            true => None,
            false => state.inert.iter().next().cloned(),
        }
    }
}

/// The refusal to let a fork go live through a mount that cannot take its
/// checkpoint's state back.
pub(crate) fn inert_refusal(mount: &str) -> Error {
    Error::conflict(format!(
        "the checkpoint holds the state of the mount '{mount}', which this host mounts for \
         inspection only (it cannot take the state live): the fork can be observed, stepped \
         and checkpointed held, never released; restore it where the mount is live"
    ))
}

// === Observation (spec 16) ===
impl Holds {
    /// `read <inst>/blocks/<b>/observe/<path>`: an observation Request for
    /// `path` to Block `key`, answered in an observation turn at its next
    /// boundary. On a held instance it is an action of its own: it takes a
    /// hold (so the instance cannot resume under it), runs among the
    /// instance's actions in arrival order once its hold is established,
    /// and needs the Block checkpointable (its turn is rolled back). A
    /// run-driven Block has no observation turns (`conflict`), nor has one
    /// that has not started or has ended.
    pub(crate) async fn observe(
        self: &Arc<Self>,
        key: &str,
        path: Path,
        cancel: &structfs_service::handles::CancelToken,
    ) -> Result<Option<Value>, Error> {
        // Reachable only from the management side, never from a guest
        // namespace (spec 16): a Block wired the management store is
        // refused, so no turn ever waits on an observation (of itself, or
        // of a held instance whose hold it keeps from being established).
        if caller().is_some() {
            return Err(Error::permission_denied(
                "observation is reachable only from the management side, not from a block",
            ));
        }
        let refused = |why: &str| {
            Err(Error::conflict(format!(
                "cannot observe block '{key}': {why}"
            )))
        };
        let cell = {
            let state = self.lock();
            let Some(info) = state.blocks.get(key) else {
                return Err(no_block(key));
            };
            if info.loaded.unit.is_none() {
                return refused("it is run-driven: it has no observation turns");
            }
            match info.cell.upgrade() {
                Some(cell) => cell,
                None => return refused("its run is over"),
            }
        };
        if cell.state() == crate::block::BlockState::Created {
            return refused("it has not started");
        }
        // Live views included: what an observation turn did is put back by
        // the means a checkpoint uses, and only a checkpointable module's
        // state is all reachable (its unexported globals and tables are not).
        self.observable(key)?;
        if !self.held() {
            // A live view (spec 16, *Live views*): at the next boundary.
            return cell.post_observation(path)?.answer().await;
        }
        self.change(|state| state.actions += 1);
        let _release = Release(self);
        let _serial = self.actions.lock().await;
        self.wait_established(cancel).await?;
        let call = cell.post_observation(path)?;
        tokio::select! {
            answer = call.answer() => answer,
            () = cancel.cancelled() => Err(Error::cancelled("the instance's handle was released")),
        }
    }

    /// Why `key` cannot be observed, if it cannot: its observation turn is
    /// put back by the means a checkpoint uses (spec 16), so a module that
    /// is not checkpointable is refused, held or running.
    fn observable(&self, key: &str) -> Result<(), Error> {
        let state = self.lock();
        match state
            .blocks
            .get(key)
            .and_then(|info| info.loaded.uncheckpointable.clone())
        {
            Some(reason) => Err(Error::conflict(format!(
                "cannot observe block '{key}': it is not checkpointable: {reason}"
            ))),
            None => Ok(()),
        }
    }
}

/// A capture's orders, withdrawn if a Block never took them.
struct Uncaptured<'a>(&'a Holds);

impl Drop for Uncaptured<'_> {
    fn drop(&mut self) {
        self.0.change(|state| state.captures.clear());
    }
}

/// A step's hold, released when the step ends (or is abandoned).
struct Release<'a>(&'a Holds);

impl Drop for Release<'_> {
    fn drop(&mut self) {
        self.0
            .change(|state| state.actions = state.actions.saturating_sub(1));
    }
}

/// A step's order, withdrawn if its Block never took it.
struct Untaken<'a>(&'a Holds, &'a str);

impl Drop for Untaken<'_> {
    fn drop(&mut self) {
        let key = self.1;
        self.0.change(|state| state.steps.remove(key));
    }
}

/// `blocks/<b>` names no Block of the instance.
fn no_block(key: &str) -> Error {
    Error::not_found(Path::from_components(vec![
        "blocks".to_string(),
        PathComponent::encode(key).to_string(),
    ]))
}

/// The turn running on this task: its instance's holds and its Block's key.
#[derive(Clone)]
struct Caller {
    holds: Arc<Holds>,
    key: String,
}

tokio::task_local! {
    static CALLER: Caller;
    /// Set while a landing judges a replayed prefix: the handle id of the
    /// instance that recorded it, when known.
    static REPLAYED: Option<u64>;
}

std::thread_local! {
    static BLOCKING_CALLER: std::cell::RefCell<Option<Caller>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `turn` as a turn of `key` in the instance `holds` guards: operations
/// it makes know their caller ([`caller`]).
pub(crate) async fn in_turn_of<F: std::future::Future>(
    holds: Arc<Holds>,
    key: String,
    turn: F,
) -> F::Output {
    CALLER.scope(Caller { holds, key }, turn).await
}

/// Run `f` judging a replayed prefix recorded by the instance whose handle
/// id is `recorded` (`None`: not known): [`replayed`] answers it.
pub(crate) fn judging_replay<T>(recorded: Option<u64>, f: impl FnOnce() -> T) -> T {
    REPLAYED.sync_scope(recorded, f)
}

/// [`judging_replay`] around a future.
pub(crate) async fn judging_replay_async<F: std::future::Future>(
    recorded: Option<u64>,
    judged: F,
) -> F::Output {
    REPLAYED.scope(recorded, judged).await
}

/// Inside [`judging_replay`]: `Some(recorded)`, the recording instance's
/// handle id if known. Outside it (a live operation): `None`.
pub(crate) fn replayed() -> Option<Option<u64>> {
    REPLAYED.try_with(|recorded| *recorded).ok()
}

/// The instance and Block whose turn this code runs in, if any.
pub(crate) fn caller() -> Option<(Arc<Holds>, String)> {
    CALLER
        .try_with(|caller| caller.clone())
        .ok()
        .or_else(|| BLOCKING_CALLER.with(|caller| caller.borrow().clone()))
        .map(|caller| (caller.holds, caller.key))
}

/// The current caller, to carry onto a blocking-pool thread
/// ([`crate::blocking`]).
pub(crate) struct CarriedCaller(Option<Caller>);

pub(crate) fn carry() -> CarriedCaller {
    CarriedCaller(CALLER.try_with(|caller| caller.clone()).ok())
}

impl CarriedCaller {
    /// Install on this (blocking-pool) thread until the guard drops.
    pub(crate) fn install(self) -> impl Drop {
        struct Clear;
        impl Drop for Clear {
            fn drop(&mut self) {
                BLOCKING_CALLER.with(|caller| *caller.borrow_mut() = None);
            }
        }
        BLOCKING_CALLER.with(|caller| *caller.borrow_mut() = self.0);
        Clear
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::FailurePolicy;

    fn instance(keys: &[(&str, bool)]) -> (Arc<Holds>, Vec<Arc<BlockCell>>) {
        let holds = Holds::new();
        let cells = keys
            .iter()
            .map(|(key, turn_driven)| {
                let cell = Arc::new(BlockCell::new(*key, FailurePolicy::FailFast));
                cell.set_state(crate::BlockState::Running);
                let loaded = match turn_driven {
                    true => Loaded::turns("ticks"),
                    false => Loaded::run_driven(),
                };
                holds.register(key, loaded, false, &cell);
                cell
            })
            .collect();
        (holds, cells)
    }

    #[tokio::test]
    async fn holds_are_counted_and_established_when_no_turn_is_in_flight() {
        let (holds, _cells) = instance(&[("a", true), ("b", true)]);
        assert!(matches!(holds.gate("a", Vec::new), Gate::Run));
        let cancel = structfs_service::handles::CancelToken::new();
        let pausing = {
            let holds = holds.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move { holds.set_paused(true, &cancel).await })
        };
        tokio::task::yield_now().await;
        // Held, but `a`'s turn is in flight: the pause has not answered.
        assert!(holds.held());
        assert!(!pausing.is_finished());
        assert!(matches!(holds.gate("b", Vec::new), Gate::Wait));
        holds.stop("b");
        holds.turn_returned("a", true);
        pausing.await.unwrap().unwrap();
        // Releasing the management hold leaves the stop hold.
        holds.set_paused(false, &cancel).await.unwrap();
        assert!(holds.held());
        assert!(matches!(holds.gate("a", || vec![7]), Gate::Serve(t) if t == [7]));
        holds.resume("b").unwrap();
        assert!(!holds.held());
        assert_eq!(holds.paused_value(), Value::Bool(false));
    }

    fn at(at: u64, unit: Option<&str>) -> Value {
        let mut map = BTreeMap::from([("at".to_string(), Value::Unsigned(at))]);
        if let Some(unit) = unit {
            map.insert("unit".to_string(), Value::from(unit));
        }
        Value::Map(map)
    }

    /// A breakpoint written once a turn's trim is decided waits for the
    /// turn's boundary (missed there when the turn passed it, never hit
    /// past its `at`); and right after a boundary, "already passed" is
    /// judged where the Block stands there, before anything reports it.
    #[tokio::test]
    async fn breakpoint_writes_wait_for_the_boundary_and_are_judged_there() {
        let (holds, _cells) = instance(&[("a", true)]);
        let one = crate::transcript::Stamp::One;
        holds.report("a", Some("running"), Some(one(10)), 1, None);
        assert!(holds.breakpoints_ahead("a", Some(&one(10))).is_empty());
        let id = holds.set_breakpoint("a", &at(15, None)).unwrap();
        // The turn, untrimmed, ran to 20.
        assert!(!holds.evaluate_breakpoints("a", Some(&one(20)), crate::turn::RUNNING, 2, None));
        let turn = holds.turn_value("a").unwrap();
        assert_eq!(turn.get(&structfs_core_store::path!("hit")), None);
        assert_eq!(
            turn.get(&structfs_core_store::path!("missed/0/id")),
            Some(&Value::from(id.to_string()))
        );
        assert!(holds.breakpoint_ids("a").unwrap().is_empty());
        // Nothing has reported 20 yet: 18 is passed all the same.
        assert!(matches!(
            holds.set_breakpoint("a", &at(18, None)),
            Err(Error::Conflict { .. })
        ));
    }

    /// A hit is read with the status it leaves the Block in, before the
    /// driver reports anything more: idle after a `1`, stopped after a `0`.
    #[tokio::test]
    async fn a_hit_reports_its_status_with_its_stamp() {
        let (holds, _cells) = instance(&[("a", true)]);
        let one = crate::transcript::Stamp::One;
        let status = |holds: &Holds| {
            holds
                .turn_value("a")
                .unwrap()
                .get(&structfs_core_store::path!("status"))
                .cloned()
        };
        holds.report("a", Some("running"), Some(one(10)), 1, None);
        holds.set_breakpoint("a", &at(15, None)).unwrap();
        holds.breakpoints_ahead("a", Some(&one(10)));
        assert!(holds.evaluate_breakpoints("a", Some(&one(15)), crate::turn::IDLE, 2, None));
        assert_eq!(status(&holds), Some(Value::from("idle")));
        holds.set_breakpoint("a", &at(20, None)).unwrap();
        holds.breakpoints_ahead("a", Some(&one(15)));
        assert!(holds.evaluate_breakpoints("a", Some(&one(20)), crate::turn::RUNNING, 3, None));
        assert_eq!(status(&holds), Some(Value::from("stopped")));
    }

    /// A hit is read with the turn count and wake set of the boundary it
    /// was hit at, beside its stop hold, before the driver reports
    /// anything more: a reader that sees the hold and the hit never sees
    /// the previous turn's count or wake set (a later report of the same
    /// boundary would look like a turn run while held).
    #[tokio::test]
    async fn a_hit_reports_its_turns_and_wake_with_its_hold() {
        let (holds, _cells) = instance(&[("a", true)]);
        let one = crate::transcript::Stamp::One;
        let before = Value::from("the wake set before");
        holds.report("a", Some("running"), Some(one(10)), 1, Some(before));
        holds.set_breakpoint("a", &at(15, None)).unwrap();
        holds.breakpoints_ahead("a", Some(&one(10)));
        let wake = Value::from("the wake set the idle return left");
        assert!(holds.evaluate_breakpoints(
            "a",
            Some(&one(15)),
            crate::turn::IDLE,
            2,
            Some(wake.clone())
        ));
        holds.stop("a");
        let turn = holds.turn_value("a").unwrap();
        let read = |path: Path| turn.get(&path).cloned();
        assert_eq!(
            read(structfs_core_store::path!("held")),
            Some(Value::Bool(true))
        );
        assert_eq!(
            read(structfs_core_store::path!("hit/0/at")),
            Some(Value::Unsigned(15))
        );
        assert_eq!(
            read(structfs_core_store::path!("turns")),
            Some(Value::Unsigned(2))
        );
        assert_eq!(read(structfs_core_store::path!("wake")), Some(wake));
    }

    /// `time`: a Block not started yet takes one (its clock starts at 0);
    /// a started one without a clock refuses it; and while a turn is in
    /// flight, "already passed" is judged at the clock where it began.
    #[tokio::test]
    async fn time_breakpoints_are_judged_at_the_last_boundary() {
        let (holds, _cells) = instance(&[("a", true), ("b", true)]);
        holds.set_breakpoint("a", &at(5, Some("time"))).unwrap();
        holds.report("b", Some("running"), None, 1, None);
        assert!(matches!(
            holds.set_breakpoint("b", &at(5, Some("time"))),
            Err(Error::Conflict { .. })
        ));
        let clock = Arc::new(crate::determinism::VirtualClock::default());
        holds.attach_block_clock("b", &clock);
        let begun = u64::try_from(clock.peek_ns()).unwrap();
        holds.breakpoints_ahead("b", None);
        // The turn reads the clock on.
        clock.advance_ns(10 * crate::determinism::TICK_NS);
        holds
            .set_breakpoint("b", &at(begun + 1, Some("time")))
            .unwrap();
    }

    #[tokio::test]
    async fn a_run_driven_block_makes_the_instance_unholdable() {
        let (holds, _cells) = instance(&[("a", true), ("r", false)]);
        let cancel = structfs_service::handles::CancelToken::new();
        let error = holds.set_paused(true, &cancel).await.unwrap_err();
        assert!(matches!(&error, Error::Conflict { message } if message.contains("'r'")));
        assert!(matches!(
            holds.request_step("a", 1, None).await,
            Err(Error::Conflict { .. })
        ));
    }

    #[tokio::test]
    async fn a_step_runs_once_established_and_answers_when_its_turn_returns() {
        let (holds, _cells) = instance(&[("a", true)]);
        holds.report(
            "a",
            Some("idle"),
            Some(crate::transcript::Stamp::One(5)),
            1,
            None,
        );
        // A unit the Block does not declare, or `time`, is malformed.
        for unit in ["beats", "time"] {
            assert!(matches!(
                holds.request_step("a", 1, Some(unit)).await,
                Err(Error::InvalidArgument { .. })
            ));
        }
        let stepping = {
            let holds = holds.clone();
            tokio::spawn(async move { holds.request_step("a", 3, Some("ticks")).await })
        };
        let order = loop {
            match holds.gate("a", Vec::new) {
                Gate::Step(order) => break order,
                Gate::Run => holds.turn_returned("a", true),
                _ => {}
            }
            tokio::task::yield_now().await;
        };
        // The primary unit, named, is a plain budget.
        assert_eq!(order.budget, TurnBudget::of(None, 3));
        order.answer(Ok(()));
        stepping.await.unwrap().unwrap();
        assert!(!holds.held(), "the step released its hold");
        // A finished Block cannot be stepped.
        holds.ended("a", None);
        assert!(matches!(
            holds.request_step("a", 1, None).await,
            Err(Error::Conflict { .. })
        ));
        assert!(matches!(
            holds.request_step("nobody", 1, None).await,
            Err(Error::NotFound { .. })
        ));
    }

    #[tokio::test]
    async fn shutdown_releases_every_hold_for_good() {
        let (holds, _cells) = instance(&[("a", true), ("b", true)]);
        let cancel = structfs_service::handles::CancelToken::new();
        holds.set_paused(true, &cancel).await.unwrap();
        holds.stop("b");
        assert!(holds.held());
        holds.shut_down();
        assert!(!holds.held());
        assert_eq!(holds.paused_value(), Value::Bool(false));
        holds.stop("a");
        assert!(!holds.held(), "held again after the shutdown");
    }

    #[tokio::test]
    async fn a_replaying_instance_is_not_paused() {
        let (holds, _cells) = instance(&[("a", true), ("b", true)]);
        holds.set_replaying("b", true);
        let cancel = structfs_service::handles::CancelToken::new();
        let error = holds.set_paused(true, &cancel).await.unwrap_err();
        assert!(matches!(&error, Error::Conflict { message } if message.contains("'b'")));
        holds.set_replaying("b", false);
        holds.set_paused(true, &cancel).await.unwrap();
    }

    #[tokio::test]
    async fn a_block_registered_replaying_refuses_a_pause_before_it_runs() {
        let holds = Holds::new();
        let cell = Arc::new(BlockCell::new("a", FailurePolicy::FailFast));
        cell.set_state(crate::BlockState::Running);
        holds.register("a", Loaded::turns("ticks"), true, &cell);
        let cancel = structfs_service::handles::CancelToken::new();
        assert!(matches!(
            holds.set_paused(true, &cancel).await,
            Err(Error::Conflict { .. })
        ));
    }

    #[tokio::test]
    async fn a_stop_in_an_unholdable_instance_stops_its_block_alone() {
        let (holds, _cells) = instance(&[("a", true), ("r", false)]);
        holds.stop("a");
        assert!(!holds.held());
        assert!(holds.blocked("a"));
        assert!(matches!(holds.gate("a", Vec::new), Gate::Wait));
        assert!(matches!(holds.gate("r", Vec::new), Gate::Run));
        holds.resume("a").unwrap();
        assert!(!holds.blocked("a"));
        // A pausing seek takes no hold either.
        holds.pause_now();
        assert!(!holds.held());
    }

    #[tokio::test]
    async fn the_clock_stands_still_while_a_hold_is_established() {
        let (holds, _cells) = instance(&[("a", true)]);
        holds.stop("a");
        tokio::time::sleep(Duration::from_millis(20)).await;
        holds.resume("a").unwrap();
        let stood = holds.stopped_for();
        assert!(stood >= Duration::from_millis(20), "{stood:?}");
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert_eq!(holds.stopped_for(), stood);
    }

    fn capture_spec() -> CaptureSpec {
        CaptureSpec {
            archive: crate::archive::Archive::new(),
            from: 0,
            label: None,
        }
    }

    fn info() -> InstanceInfo {
        InstanceInfo {
            definition: Value::Map(BTreeMap::new()),
            determinism: Value::Null,
            turnstile: None,
            scheduler_rng: None,
        }
    }

    /// Spec 16 (semantics F2): a capture's order is withdrawn when its Block
    /// ends or the instance shuts down, so the capture fails `conflict`
    /// instead of waiting forever on a Block that will never answer.
    #[tokio::test]
    async fn a_capture_fails_when_its_block_ends_or_its_instance_shuts_down() {
        for end in [true, false] {
            let (holds, _cells) = instance(&[("a", true)]);
            holds.set_instance(info());
            holds.report("a", Some("running"), None, 1, None);
            let capturing = {
                let holds = holds.clone();
                tokio::spawn(async move {
                    let cancel = structfs_service::handles::CancelToken::new();
                    holds.request_checkpoint(capture_spec(), &cancel).await
                })
            };
            while !holds.lock().captures.contains_key("a") {
                tokio::task::yield_now().await;
            }
            match end {
                true => holds.ended("a", None),
                false => holds.shut_down(),
            }
            let result = tokio::time::timeout(Duration::from_secs(5), capturing)
                .await
                .expect("the capture wedged")
                .unwrap();
            assert!(matches!(result, Err(Error::Conflict { .. })), "{result:?}");
        }
    }

    /// Spec 16 (semantics F2, F15): checkpoints and steps requested from
    /// inside a turn run in the order they were written, and a capture no
    /// caller waits on fails (its pending checkpoint too) when the instance
    /// shuts down before it could be taken.
    #[tokio::test]
    async fn deferred_actions_run_in_order_and_end_with_the_instance() {
        let (holds, _cells) = instance(&[("a", true), ("b", true)]);
        holds.set_instance(info());
        holds.report("a", Some("running"), None, 1, None);
        holds.report("b", Some("running"), None, 1, None);
        let spec = capture_spec();
        let archive = spec.archive.clone();
        // `b` is mid-turn: nothing can be established.
        assert!(matches!(holds.gate("b", Vec::new), Gate::Run));
        let cancel = structfs_service::handles::CancelToken::new();
        let id = in_turn_of(
            holds.clone(),
            "a".to_string(),
            holds.request_checkpoint(spec, &cancel),
        )
        .await
        .unwrap();
        holds.turn_returned("a", false);
        holds.shut_down();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while archive
            .checkpoint(id)
            .and_then(|value| value.get(&structfs_core_store::path!("failed")).cloned())
            .is_none()
        {
            assert!(tokio::time::Instant::now() < deadline, "never failed");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }

        // A step written before a checkpoint runs before it.
        let (holds, _cells) = instance(&[("a", true)]);
        holds.set_instance(info());
        holds.report("a", Some("running"), None, 1, None);
        let cancel = structfs_service::handles::CancelToken::new();
        in_turn_of(holds.clone(), "a".to_string(), async {
            holds.request_step("a", 1, None).await.unwrap();
            holds
                .request_checkpoint(capture_spec(), &cancel)
                .await
                .unwrap();
        })
        .await;
        holds.turn_returned("a", false);
        loop {
            match holds.gate("a", Vec::new) {
                Gate::Step(order) => {
                    order.answer(Ok(()));
                    break;
                }
                Gate::Capture(_) => panic!("the checkpoint ran before the step"),
                Gate::Run => holds.turn_returned("a", true),
                _ => {}
            }
            tokio::task::yield_now().await;
        }
        holds.shut_down();
    }
}
