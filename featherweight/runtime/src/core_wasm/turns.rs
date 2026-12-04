//! The driving loop of a turn-driven Block
//! ([spec 16](https://github.com/StructFS/structfs/blob/main/isotope/spec/16-turns-and-checkpoints.md),
//! *Driving*).
//!
//! A module that exports `turn(budget: i64) -> i32` is called in bounded
//! steps instead of through `run`. Before each turn the runtime chooses
//! the budget (the manifest's quantum, or the recorded one under replay)
//! and the turn's `woke`, writes the turn line, calls `turn`, reads the
//! `turn_stamp` global and writes the turned line; then it acts on the
//! result:
//!
//! | result | next |
//! |---|---|
//! | `0` running | another turn (a continuation, `woke` `budget`) |
//! | `1` idle | the wake set is armed; the next turn begins when a wake fires |
//! | `2` finished | the run ends, as `run` returning would |
//! | `3` stopped | the Block's stop hold: no ordinary turn until it is released |
//!
//! Every live turn passes the instance's gate (`crate::hold`): while the
//! instance holds any hold, the Block runs only a step queued for it (once
//! the hold is established) or one **serve** turn — `turn(0)`, interleaved,
//! never changing the Block's scheduling state — for Requests its own
//! instance's turns made of it; an idle Block's wake set is disarmed until
//! the last hold is released. Shutdown releases every hold.
//!
//! The run's fuel limit, when it has one, is the per-turn **backstop**: a
//! turn that exhausts it traps `resource_limit`. Epoch interruption
//! (deadlines, immediate shutdown) interrupts a turn as it does a run.

use std::sync::Arc;

use structfs_core_store::Error as StoreError;
use structfs_serde_store::MultiCodec;
use wasmtime::Store;

use super::imports::{async_linker, CoreState, Counters};
use super::{catching, CoreWasmBlock, HostRun};
use crate::adapter;
use crate::error::{Result, RuntimeError};
use crate::hold::{self, Gate, Holds, StepOrder, TurnBudget};
use crate::namespace::{Namespace, NextTurn};
use crate::transcript::{Stamp, TurnInputs, UnitPoint};
use crate::turn::{self, IdleExit, TurnSpec};
use crate::ExecutionOutcome;

/// The Block's scheduling state: its last ordinary result (spec 16,
/// *Ordinary and interleaved turns*), which decides the next ordinary
/// turn's `woke`.
enum Status {
    /// No turn yet.
    Start,
    /// The last turn returned `0`. After a seek's split landing, the
    /// remainder of the recorded turn — its budget and limits less what
    /// the short turn spent, by the counters: the next turn's, so the
    /// continuation keeps the recorded boundaries.
    Running { remainder: Option<TurnBudget> },
    /// The last turn returned `1`; the wake that ended its wait, once one
    /// did (a replay takes `woke` from the transcript instead).
    Idle(Option<structfs_core_store::Value>),
    /// The last turn returned `3`. `held`: a stop replayed in a seek's
    /// prefix, whose stop hold is taken when the seek goes live.
    Stopped { held: bool },
}

impl Status {
    /// The status the management store reports (`<inst>/blocks/<b>/turn`).
    fn name(&self) -> &'static str {
        match self {
            Status::Start => "created",
            Status::Running { .. } => "running",
            Status::Idle(_) => "idle",
            Status::Stopped { .. } => "stopped",
        }
    }

    /// The `woke` of the next ordinary turn, derived from the scheduling
    /// state.
    fn woke(&self) -> structfs_core_store::Value {
        match self {
            Status::Start => turn::woke("start"),
            // A continuation, however the Block got here: after `running`,
            // and after a stop hold is released.
            Status::Running { .. } | Status::Stopped { .. } => turn::woke("budget"),
            Status::Idle(Some(woke)) => woke.clone(),
            // Only a replay idles without a wake, and it takes `woke` from
            // its transcript.
            Status::Idle(None) => turn::woke("wake"),
        }
    }
}

/// What a turn is for.
enum Kind {
    /// An ordinary turn: `start`, `budget`, `wake` (or replayed).
    Ordinary,
    /// A management step: an ordinary turn, answered when it returns.
    Step(StepOrder),
    /// An interleaved serve turn, for these Requests (none when replayed).
    Serve(Vec<u64>),
}

/// The instance's holds and this Block's key in them.
type Held = Option<(Arc<Holds>, String)>;

/// The guest being driven: its instance, its `turn` and `turn_limit`
/// exports, its counters and each turn's fuel backstop.
struct Guest<'a> {
    instance: &'a wasmtime::Instance,
    turn: wasmtime::TypedFunc<i64, i32>,
    turn_limit: Option<wasmtime::TypedFunc<(i32, i64), ()>>,
    counters: Counters,
    backstop: Option<u64>,
}

impl Guest<'_> {
    /// The Block's stamp now: every counter, read (not a call).
    fn stamp(&self, store: &mut TurnStore) -> Option<Stamp> {
        self.counters.read(&mut *store)
    }

    /// One turn toward `targets` (spec 16, *The export*): `turn_limit` for
    /// each limit, in ascending unit index, then `turn` with the budget —
    /// one call into the Block, as the observation rollback and the
    /// `written_pages` union treat them. A trap in either fails the turn.
    async fn call(
        &self,
        store: &mut TurnStore,
        spec: &TurnSpec,
        targets: &TurnBudget,
    ) -> std::result::Result<i32, wasmtime::Error> {
        let mut limits: Vec<(usize, i64)> = targets
            .limits
            .iter()
            // Only declared units other than the primary, positive: what
            // could name anything else was refused where it was read.
            .filter(|(_, n)| **n > 0)
            .filter_map(|(unit, n)| {
                Some((
                    spec.index_of(unit).filter(|index| *index > 0)?,
                    i64::try_from(*n).unwrap_or(i64::MAX),
                ))
            })
            .collect();
        limits.sort();
        for (index, n) in limits {
            let Some(turn_limit) = &self.turn_limit else {
                return Err(wasmtime::Error::msg("the module exports no turn_limit"));
            };
            turn_limit
                .call_async(&mut *store, (index as i32, n))
                .await?;
        }
        self.turn
            .call_async(
                &mut *store,
                i64::try_from(targets.budget).unwrap_or(i64::MAX),
            )
            .await
    }
}

/// A seek's point, against the Block's declaration: `None` for its primary
/// unit (named or left out), the unit's name otherwise. An undeclared unit
/// is `invalid_argument` (spec 16, *In any unit*).
fn target_unit(spec: &TurnSpec, point: &UnitPoint) -> Result<Option<String>> {
    match point.unit.as_deref() {
        None => Ok(None),
        Some(unit) if unit == spec.unit => Ok(None),
        Some(unit) if spec.index_of(unit).is_some() || unit == turn::TIME_UNIT => {
            Ok(Some(unit.to_string()))
        }
        Some(unit) => Err(RuntimeError::Store(StoreError::invalid_argument(format!(
            "cannot seek to {unit} {}: the block declares no unit '{unit}' (it declares {})",
            point.at,
            spec.names().join(", ")
        )))),
    }
}

/// Counts a live ordinary turn down when it returns, however it returns,
/// and lets hold-taking writes it made from inside take effect.
struct Returned<'a> {
    hold: &'a Held,
    ordinary: bool,
}

impl Drop for Returned<'_> {
    fn drop(&mut self) {
        if let Some((holds, key)) = self.hold {
            holds.turn_returned(key, self.ordinary);
        }
    }
}

type TurnStore = Store<CoreState<Namespace, MultiCodec>>;

fn namespace(store: &mut TurnStore) -> &mut Namespace {
    store.data_mut().imports.store_mut()
}

/// A trap in a turn: out of fuel is the backstop (`resource_limit`);
/// anything else fails the Block as a trap in `run` does.
fn turn_trap(error: wasmtime::Error) -> RuntimeError {
    if error.downcast_ref::<wasmtime::Trap>() == Some(&wasmtime::Trap::OutOfFuel) {
        return RuntimeError::Store(StoreError::resource_limit("the turn exceeded its backstop"));
    }
    RuntimeError::wasm("turn", format!("{error:#}"))
}

/// The Block's counter in `unit` now (`None`: the primary): in `time`, its
/// virtual clock as the replay's fast-forward puts it (spec 16, *The `time`
/// unit*). `None` when it counts nothing there (no `turn_stamp`, or a live
/// clock).
fn counter_in(
    store: &mut TurnStore,
    guest: &Guest<'_>,
    spec: &TurnSpec,
    unit: Option<&str>,
) -> Option<u64> {
    if unit == Some(turn::TIME_UNIT) {
        return namespace(store)
            .replay_clock_ns()
            .and_then(|ns| u64::try_from(ns).ok());
    }
    guest.stamp(store)?.counter(unit, Some(&spec.unit))
}

/// Whether a seek's point is inside the idle stretch after an idle return
/// at `now`, in `time` (spec 16, *The `time` unit*): it lands there, the
/// next line's advance covering it.
fn lands_inside(
    store: &mut TurnStore,
    unit: Option<&str>,
    status: &Status,
    now: u64,
    at: u64,
) -> bool {
    unit == Some(turn::TIME_UNIT)
        && matches!(status, Status::Idle(_))
        && now < at
        && at <= now.saturating_add(namespace(store).next_advance_ns())
}

/// Whether the Block's replay ends at this boundary, where it stands with
/// `status`: a seek's (or `until`'s) point is reached here, as the next
/// boundary's landing check finds, or an operation horizon is. The Block
/// stops counting as replaying before this boundary is reported, so a
/// reader who sees where it landed can pause or capture it at once.
fn replay_ends_here(
    store: &mut TurnStore,
    guest: &Guest<'_>,
    spec: &TurnSpec,
    status: &Status,
) -> bool {
    if !namespace(store).replays_turns() {
        return false;
    }
    if namespace(store).replay_handoff_ready() {
        return true;
    }
    let Some(target) = namespace(store).stamp_horizon() else {
        return false;
    };
    let Ok(unit) = target_unit(spec, &target) else {
        return false;
    };
    if unit.as_deref() == Some(turn::TIME_UNIT) && namespace(store).clock_ns().is_none() {
        return false;
    }
    let Some(now) = counter_in(store, guest, spec, unit.as_deref()) else {
        return false;
    };
    now >= target.at || lands_inside(store, unit.as_deref(), status, now, target.at)
}

/// A seek to `target` that the run cannot land: it reached `now` in the
/// target's unit.
fn unit_refused(target: &UnitPoint, now: u64) -> RuntimeError {
    let unit = match &target.unit {
        Some(unit) => unit.clone(),
        None => "stamp".to_string(),
    };
    RuntimeError::Store(StoreError::conflict(format!(
        "cannot seek to {}: the replayed run reached {unit} {now} and no boundary at {}",
        target.describe(),
        target.at
    )))
}

/// A step's `woke` on an idle Block: `{"reason": "step"}`, with the wakes
/// found due (`mailbox`, `shutdown`, `deadline`, `watches`) when any is.
fn step_woke(found: structfs_core_store::Value) -> structfs_core_store::Value {
    use structfs_core_store::Value;
    let Value::Map(mut map) = found else {
        return turn::woke("step");
    };
    let fired = map.iter().any(|(key, value)| match (key.as_str(), value) {
        ("watches", Value::Array(tags)) => !tags.is_empty(),
        ("reason", _) => false,
        (_, value) => *value == Value::Bool(true),
    });
    if !fired {
        return turn::woke("step");
    }
    map.insert("reason".to_string(), Value::from("step"));
    Value::Map(map)
}

/// The end of a Block whose instance was shut down while held: it stops at
/// its gate, where it stood.
fn ended_held() -> RuntimeError {
    RuntimeError::Store(StoreError::cancelled(hold::ENDED_HELD))
}

/// Tests only: where in a gate pass [`GATE_SEAM`] pauses.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum GateSeam {
    /// After the pass's held-shutdown check, before its shutdown wake.
    Wake,
    /// After the shutdown wake was passed over, before `Holds::gate`.
    Gate,
}

/// Tests only: pauses at one point of the gate of the Block with a
/// transcript key, to widen the window a shutdown can be requested in.
/// Each test adds its own (under a key of its own) and removes it.
#[cfg(test)]
pub(crate) static GATE_SEAM: std::sync::Mutex<Vec<(String, GateSeam, std::time::Duration)>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
async fn gate_seam(key: &str, at: GateSeam) {
    let pause = GATE_SEAM
        .lock()
        .unwrap()
        .iter()
        .find(|(seam, point, _)| seam == key && *point == at)
        .map(|(_, _, pause)| *pause);
    if let Some(pause) = pause {
        tokio::time::sleep(pause).await;
    }
}

/// A seek to a unit of a Block with no stamp: it exports no `turn_stamp`,
/// or a counter reads negative (which the stamp's contract rules out).
fn unexported(target: &UnitPoint, declares: bool) -> RuntimeError {
    let why = match declares {
        true => "a counter reads negative",
        false => "the block exports no turn_stamp, or it reads negative",
    };
    RuntimeError::Store(StoreError::conflict(format!(
        "cannot seek to {}: {why}",
        target.describe()
    )))
}

impl CoreWasmBlock {
    /// Run a Block over its namespace: driven in turns when the module
    /// exports `turn`, through `run` otherwise.
    pub(crate) async fn run_namespace(
        self: &Arc<Self>,
        run: HostRun<Namespace, MultiCodec>,
    ) -> ExecutionOutcome<Namespace> {
        if self.turn.is_none() {
            return self.run_host_async(run).await;
        }
        let (_permit, memory) = match self.admit(&run.policy, &run.cancel).await {
            Ok(admitted) => admitted,
            Err(error) => return Self::refused(run.host, error, run.meter),
        };
        let backstop = run.policy.fuel;
        // The host's quantum, in place of the manifest's.
        let quantum = run.quantum;
        // The stamp is every declared unit's counter (spec 16, *The
        // stamp*), from the Block's first import.
        if let (Some(slot), Some(spec)) = (&run.stamp, &self.turn) {
            slot.set_units(spec.units.clone());
        }
        let (mut store, meter) = self.new_store(memory, run);
        // The run's fuel limit is each turn's backstop, not the run's.
        meter.configure_turn_backstop(backstop);
        let result = catching(async {
            Self::arm(&mut store, true)?;
            let linker = async_linker::<Namespace, MultiCodec>(&self.engine.engine)?;
            // Its `start` function is charged to the first turn's backstop.
            let fuel = adapter::begin_instantiation(&mut store, self.instantiation)?;
            let instance = linker
                .instantiate_async(&mut store, &self.module)
                .await
                .map_err(|e| RuntimeError::wasm("instantiate", format!("{e:#}")))?;
            adapter::end_instantiation(&mut store, fuel, self.instantiation)?;
            store.data_mut().memory = instance.get_memory(&mut store, "memory");
            // The pages replies are written into, for incremental captures.
            store.data_mut().imports.host_written = Some(Default::default());
            let turn = instance
                .get_typed_func::<i64, i32>(&mut store, "turn")
                .map_err(|e| RuntimeError::wasm("turn", e))?;
            let turn_limit = instance
                .get_typed_func::<(i32, i64), ()>(&mut store, "turn_limit")
                .ok();
            let mut spec = self.turn.clone().expect("a turn-driven block");
            if let Some(quantum) = quantum {
                spec.quantum = quantum;
            }
            let counters = Counters::resolve(Some(&spec.units), |name| {
                instance.get_global(&mut store, name)
            });
            let guest = Guest {
                instance: &instance,
                turn,
                turn_limit,
                counters,
                backstop,
            };
            self.drive(&mut store, &guest, &spec, &meter).await
        })
        .await;
        let panicked = result.is_err();
        Self::finish(
            store,
            result.unwrap_or_else(|e| Err(Self::host_panic(e))),
            panicked,
            meter,
        )
    }

    /// The loop of *Driving*, until the run ends. Answers the exit code
    /// (`0`: the code the Block declared at `iso/shutdown/complete`
    /// stands).
    async fn drive(
        &self,
        store: &mut TurnStore,
        guest: &Guest<'_>,
        spec: &TurnSpec,
        meter: &crate::ExecutionMeter,
    ) -> Result<i32> {
        let instance = guest.instance;
        let turns = namespace(store)
            .turns()
            .ok_or_else(|| RuntimeError::Policy("the namespace serves no iso/turn".into()))?;
        let cell = namespace(store).block_cell();
        let slot = namespace(store).stamp_slot();
        let hold: Held = cell.holds().cloned();
        let mut status = Status::Start;
        let mut count = 0u64;
        // What its captures keep across checkpoints (spec 16, *Incremental
        // capture and the trusted hint*).
        let mut tracker = crate::checkpoint::Tracker::default();
        // A restored Block (spec 16, *Restoring*): its memory, globals and
        // `/iso` state from its checkpoint, before its first turn; its next
        // ordinary turn's reason is `restore` when it was captured running
        // or stopped.
        let mut restore_reason = false;
        namespace(store).before_restore().await;
        if let Some((plan, block)) = namespace(store).take_plan() {
            let memory = store
                .data()
                .memory
                .ok_or_else(|| RuntimeError::wasm("memory", "guest exports no memory"))?;
            let restored =
                crate::checkpoint::restore_into(store, instance, &memory, &block, &plan.archive);
            plan.restored();
            restored?;
            namespace(store).restore(&block)?;
            tracker = crate::checkpoint::Tracker::restored(&block);
            count = block.turns;
            slot.set(guest.stamp(store));
            status = match block.status.as_str() {
                "idle" => Status::Idle(None),
                "stopped" => Status::Stopped { held: false },
                _ => Status::Running {
                    remainder: block.remainder.clone(),
                },
            };
            // Captured stopped at a breakpoint that trimmed its turn: the
            // rest it owes runs at the release, as the original's does.
            if let ("stopped", Some(rest)) = (block.status.as_str(), &block.remainder) {
                tracker.owed = Some((rest.clone(), guest.stamp(store)));
            }
            // A Block captured stopped holds its stop hold from its
            // instantiation (taken there, so a release can never come
            // first); once released, it continues (`budget`). One captured
            // running turns next for the reason `restore` (spec 16,
            // *Restoring*, 4.3).
            restore_reason = block.status == "running";
        }
        // A serve turn returned `2`: the run ends when the last hold is
        // released, and the Block gets no further turns.
        let mut finished = false;
        // The last live turn returned `running`: under `Simulation` the
        // next ordinary turn waits for a fresh, drawn grant.
        let mut needs_grant = false;
        // This boundary's batch of observations was served: what is posted
        // from now on waits for the next one (spec 16), unless the Block
        // waits here anyway (idle, or held).
        let mut observed = false;
        // What a breakpoint's trimmed turn owes is `tracker.owed`: a capture
        // holds it.
        loop {
            if cell.cancel.is_cancelled() {
                // Immediate shutdown at a boundary: dropped without calling
                // into the guest.
                return Err(StoreError::cancelled("block shutdown (immediate)").into());
            }
            // A Block whose replay ends at this boundary stopped counting as
            // replaying before the boundary was reported.
            if let Some((holds, key)) = &hold {
                let replaying = namespace(store).replays_turns()
                    && !replay_ends_here(store, guest, spec, &status);
                holds.set_replaying(key, replaying);
            }
            // Observation Requests are served at every boundary, in every
            // mode (spec 16): between two turns, replayed ones included.
            if !observed && cell.observations_pending() && !finished {
                self.observe_batch(store, guest, &mut tracker, &hold)
                    .await?;
                observed = true;
                continue;
            }
            // A seek to a unit lands at the first boundary at which its
            // unit's counter reaches its point (the primary's: equals it).
            if let Some(target) = namespace(store).stamp_horizon() {
                let unit = target_unit(spec, &target)?;
                if unit.as_deref() == Some(turn::TIME_UNIT) && namespace(store).clock_ns().is_none()
                {
                    return Err(RuntimeError::Store(StoreError::conflict(format!(
                        "cannot seek to {}: the time unit needs a virtual clock",
                        target.describe()
                    ))));
                }
                let now = counter_in(store, guest, spec, unit.as_deref())
                    .ok_or_else(|| unexported(&target, spec.multi()))?;
                if unit.is_none() && now > target.at {
                    return Err(unit_refused(&target, now));
                }
                // In `time`, also the instant inside the idle stretch that
                // follows an idle return, when the next line's advance
                // covers it (spec 16, *The `time` unit*).
                let inside = lands_inside(store, unit.as_deref(), &status, now, target.at);
                if now >= target.at || inside {
                    namespace(store).before_landing().await;
                    let inside = inside.then(|| i64::try_from(target.at).unwrap_or(i64::MAX));
                    self.landed(
                        store,
                        guest,
                        &mut tracker,
                        &status,
                        count,
                        &hold,
                        None,
                        inside,
                    )
                    .await?;
                }
            }
            // A recorded turn a seek to a unit splits: its targets as
            // recorded, called with the one that reaches the point instead.
            let mut split: Option<TurnBudget> = None;
            // A live ordinary turn is counted in flight by the gate.
            let mut counted = false;
            let (mut targets, woke, kind) = match namespace(store).next_turn().await? {
                NextTurn::Recorded(inputs) => {
                    // A replay takes its reasons from the transcript.
                    restore_reason = false;
                    // A recorded limit names a declared unit other than the
                    // primary and is positive (spec 16, *The export*): any
                    // other is a malformed line, never passed on.
                    if let Some((unit, n)) = inputs.limits.iter().find(|(unit, n)| {
                        **n == 0 || spec.index_of(unit).is_none_or(|index| index == 0)
                    }) {
                        return Err(RuntimeError::Store(StoreError::conflict(format!(
                            "replay diverged: a turn line limits '{unit}' to {n}, which is no \
                             positive limit in a declared unit other than the primary"
                        ))));
                    }
                    let recorded = TurnBudget {
                        budget: inputs.budget,
                        limits: inputs.limits,
                    };
                    let mut targets = recorded.clone();
                    if let Some(target) = namespace(store).stamp_horizon() {
                        let unit = target_unit(spec, &target)?;
                        let now =
                            counter_in(store, guest, spec, unit.as_deref()).unwrap_or_default();
                        let left = target.at.saturating_sub(now);
                        match &unit {
                            // `time` is no budget: a turn is never split for
                            // it (its point lands at a boundary, or inside
                            // an idle stretch).
                            Some(unit) if unit == turn::TIME_UNIT => {}
                            // Rule 3: the budget becomes the smaller of the
                            // recorded one and N − s.
                            None if now.saturating_add(recorded.budget) > target.at => {
                                targets.budget = left;
                                split = Some(recorded);
                            }
                            None => {}
                            // In another unit: a turn whose turned line
                            // records a stamp below the point cannot reach
                            // it; any other is limited to it.
                            Some(unit) => {
                                let reaches =
                                    namespace(store).recorded_turn_end().is_none_or(|end| {
                                        end.counter(Some(unit), Some(&spec.unit))
                                            .is_none_or(|end| end >= target.at)
                                    });
                                if reaches {
                                    let limit = targets.limits.entry(unit.clone()).or_insert(left);
                                    *limit = (*limit).min(left);
                                    split = Some(recorded);
                                }
                            }
                        }
                    }
                    // A recorded serve turn applies by the interleaved-turn
                    // table, as it did live.
                    let kind = match inputs.woke.get(&structfs_core_store::path!("reason")) {
                        Some(structfs_core_store::Value::String(r)) if r == "serve" => {
                            Kind::Serve(Vec::new())
                        }
                        _ => Kind::Ordinary,
                    };
                    (targets, inputs.woke, kind)
                }
                NextTurn::Live => {
                    // Live from here (a seek may just have handed off).
                    if let Some((holds, key)) = &hold {
                        holds.set_replaying(key, false);
                    }
                    if finished {
                        self.until_released(store, guest, &mut tracker, &status, count, &hold)
                            .await?;
                        return Ok(0);
                    }
                    // One that handed off at a replayed stop keeps the stop
                    // hold: the Block gets no ordinary turn until it is
                    // released.
                    if let Status::Stopped { held } = &mut status {
                        if std::mem::take(held) {
                            self.stop_hold(store, &hold).await;
                        }
                    }
                    match self
                        .gate(store, &mut status, &hold, &mut needs_grant, observed)
                        .await?
                    {
                        Gate::Capture(order) => {
                            // A capture is no turn: the Block's part is read
                            // at this boundary, and it goes back to its gate.
                            let part = self
                                .capture_part(store, instance, &mut tracker, &status, count, &order)
                                .await;
                            order.answer(part);
                            continue;
                        }
                        // An observation turn, interleaved: the Block's
                        // scheduling state is unchanged.
                        Gate::Observe => {
                            self.observe_batch(store, guest, &mut tracker, &hold)
                                .await?;
                            observed = true;
                            continue;
                        }
                        // `gate` answers the end as an error.
                        Gate::Ended => return Err(ended_held()),
                        Gate::Step(order) => {
                            // On an idle Block the step begins with the
                            // wakes due: under a virtual clock, after the
                            // clock moved to its earliest time wake (spec
                            // 16, *Controlling turns*).
                            // The first turn after a restore of a Block
                            // captured running is `restore`, however it is
                            // driven (spec 16, *Restoring*, 4.3).
                            let restoring = std::mem::take(&mut restore_reason);
                            let woke = match status {
                                _ if restoring => turn::woke("restore"),
                                Status::Idle(_) => match namespace(store).step_wakes().await? {
                                    IdleExit::Woke(found) => step_woke(found),
                                    // A `time` breakpoint came first: the
                                    // Block stopped there, idle, and runs no
                                    // turn (as an idle wait reaching it).
                                    // Nothing else to report: no turn
                                    // ran, so its count and wake set are
                                    // those reported at its idle return.
                                    IdleExit::Held => {
                                        order.answer(Ok(()));
                                        continue;
                                    }
                                },
                                // A Block not started yet (a spawn held
                                // from its start): the step is its first
                                // turn, `start`, under the step's budget.
                                Status::Start => status.woke(),
                                _ => turn::woke("step"),
                            };
                            (order.budget.clone(), woke, Kind::Step(order))
                        }
                        Gate::Serve(tokens) => (
                            TurnBudget::of(None, 0),
                            turn::woke("serve"),
                            Kind::Serve(tokens),
                        ),
                        Gate::Run | Gate::Wait => {
                            counted = hold.is_some();
                            // The remainder of a split turn, or the rest of
                            // one a breakpoint trimmed (by the counters now),
                            // then the quantum.
                            let rest = match &mut status {
                                Status::Running { remainder } => remainder.take(),
                                _ => None,
                            };
                            let now = guest.stamp(store);
                            let rest = rest.or_else(|| {
                                let rest = tracker.rest_owed(now.as_ref(), &spec.unit);
                                tracker.owed = None;
                                rest
                            });
                            let woke = match std::mem::take(&mut restore_reason) {
                                true => turn::woke("restore"),
                                false => status.woke(),
                            };
                            (
                                rest.unwrap_or_else(|| TurnBudget::of(None, spec.quantum)),
                                woke,
                                Kind::Ordinary,
                            )
                        }
                    }
                }
                // A replay whose transcript ends at a boundary: the
                // recorded run ended there — short of a seek's stamp, the
                // seek is refused.
                NextTurn::Ended => {
                    if let Some(target) = namespace(store).stamp_horizon() {
                        let unit = target_unit(spec, &target)?;
                        let now =
                            counter_in(store, guest, spec, unit.as_deref()).unwrap_or_default();
                        return Err(unit_refused(&target, now));
                    }
                    return Ok(0);
                }
            };
            let returned = Returned {
                hold: &hold,
                ordinary: counted,
            };
            let before = guest.stamp(store);
            // A live ordinary turn (a step included) is trimmed toward the
            // nearest breakpoint in each unit (spec 16, *Breakpoints*): the
            // primary's lowers its budget, another's is a limit. The Block
            // stops at whichever it reaches first, by its own count.
            let live =
                !namespace(store).replays_turns() && matches!(kind, Kind::Ordinary | Kind::Step(_));
            let untrimmed = targets.clone();
            if let (true, Some((holds, key))) = (live, &hold) {
                for (unit, distance) in holds.breakpoints_ahead(key, before.as_ref()) {
                    if unit == spec.unit {
                        targets.budget = targets.budget.min(distance);
                    } else if spec.index_of(&unit).is_some() {
                        let limit = targets.limits.entry(unit).or_insert(distance);
                        *limit = (*limit).min(distance);
                    }
                }
            }
            let trimmed = targets != untrimmed;
            // A live serve turn is never trimmed, but it is in flight too: a
            // breakpoint written meanwhile waits for its boundary.
            let serving = !namespace(store).replays_turns() && matches!(kind, Kind::Serve(_));
            if let (true, Some((holds, key))) = (serving, &hold) {
                holds.turn_begins(key);
            }
            // The turn line records the turn's own targets: a split turn's
            // line is the recorded one, already consumed.
            let begun = namespace(store)
                .begin_turn(&TurnInputs {
                    budget: targets.budget,
                    limits: targets.limits.clone(),
                    woke: woke.clone(),
                })
                .await;
            if let (Err(_), true, Some((holds, key))) = (&begun, live || serving, &hold) {
                holds.settle_breakpoints(key, before.as_ref());
            }
            begun?;
            if let Some(fuel) = guest.backstop {
                // A fresh backstop per turn; the meter keeps counting the
                // whole run.
                let remaining = store.get_fuel().unwrap_or(0);
                store
                    .set_fuel(fuel)
                    .map_err(|e| RuntimeError::wasm("fuel", e))?;
                store.data_mut().imports.refueled(remaining, fuel);
            }
            turns.begin(woke);
            // The Block runs: an in-place observation's base is stale, but
            // the next one is taken against it.
            tracker.retire_base();
            // The next boundary serves a batch of its own.
            observed = false;
            let call = guest.call(store, spec, &targets);
            // The turn's operations know their caller: a hold-taking write
            // it makes on its own instance answers at once, and a Request it
            // makes of a held peer is owed a serve turn.
            let called = match &hold {
                Some((holds, key)) => hold::in_turn_of(holds.clone(), key.clone(), call).await,
                None => call.await,
            };
            turns.end();
            // The turn counts as returned (in flight, for holds) only once
            // its turned line is recorded, its stop hold taken and its
            // `turn` reported: `returned` drops after them, or on an error.
            let result = match called {
                Ok(result) => result,
                Err(error) => {
                    let error = turn_trap(error);
                    if let Kind::Step(order) = kind {
                        order.answer(Err(StoreError::conflict(format!(
                            "the step's turn failed: {error}"
                        ))));
                    }
                    return Err(error);
                }
            };
            let stamped = guest.stamp(store);
            slot.set(stamped.clone());
            count += 1;
            // Declared metering (spec 16): the Block's own count, in each
            // of its units, beside the turns the runtime called.
            meter.counter("turns", "turns", count)?;
            match &stamped {
                Some(Stamp::One(stamp)) => meter.counter("stamp", &spec.unit, *stamp)?,
                Some(Stamp::Units(counters)) => {
                    // The primary is `stamp`; every other unit `stamp:<unit>`,
                    // which no unit name (nor `turns`) can collide with.
                    for (unit, n) in counters {
                        let name = match *unit == spec.unit {
                            true => "stamp".to_string(),
                            false => format!("stamp:{unit}"),
                        };
                        meter.counter(&name, unit, *n)?;
                    }
                }
                None => {}
            }
            if let (Some(recorded), turn::RUNNING) = (&split, result) {
                // The split turn met the target that reaches the seek's
                // point (declared metering stops it at the first stopping
                // point there). Its remainder — the recorded targets less
                // what it spent, by the counters — is empty when a recorded
                // target was met first: then it was the recorded turn
                // itself, and its turned line is checked below.
                let rest = match (&before, &stamped) {
                    (Some(from), Some(to)) => recorded.rest(from, to, &spec.unit),
                    _ => None,
                };
                if let Some(rest) = rest {
                    // It lands here: the recorded turned line belongs to the
                    // whole turn, and the run goes live from here; the rest
                    // of the turn is a continuation.
                    let target = namespace(store).stamp_horizon().expect("a seek splits");
                    let unit = target_unit(spec, &target)?;
                    let now = stamped
                        .as_ref()
                        .and_then(|now| now.counter(unit.as_deref(), Some(&spec.unit)))
                        .unwrap_or_default();
                    let landed = match unit {
                        None => now == target.at,
                        Some(_) => now >= target.at,
                    };
                    if !landed {
                        return Err(unit_refused(&target, now));
                    }
                    if let Some(stamped) = &stamped {
                        namespace(store).check_split(stamped)?;
                    }
                    if let Some((holds, key)) = &hold {
                        // It lands here: no longer replaying once the
                        // landing is readable.
                        holds.set_replaying(key, false);
                        let wake = turns.wake().map(|wake| wake.value);
                        holds.report(key, Some("running"), stamped.clone(), count, wake);
                    }
                    // A replayed turn is not counted in flight; the landing
                    // may wait for a pausing seek's release. The rest is the
                    // next turn's (and what a capture at the landing holds).
                    drop(returned);
                    status = Status::Running {
                        remainder: Some(rest),
                    };
                    namespace(store).before_landing().await;
                    self.landed(
                        store,
                        guest,
                        &mut tracker,
                        &status,
                        count,
                        &hold,
                        None,
                        None,
                    )
                    .await?;
                    namespace(store).end_grant().await;
                    continue;
                }
            }
            namespace(store).end_turn(result, stamped.as_ref()).await?;
            // A run that finishes or stops short of a seek's point refuses
            // it; one that finishes at it lands there.
            if let (Some(target), turn::FINISHED | turn::STOPPED) =
                (namespace(store).stamp_horizon(), result)
            {
                let unit = target_unit(spec, &target)?;
                let now = counter_in(store, guest, spec, unit.as_deref()).unwrap_or_default();
                if now < target.at {
                    return Err(unit_refused(&target, now));
                }
                if result == turn::FINISHED {
                    self.landed(
                        store,
                        guest,
                        &mut tracker,
                        &status,
                        count,
                        &hold,
                        Some("it has finished"),
                        None,
                    )
                    .await?;
                }
            }
            if !(turn::RUNNING..=turn::STOPPED).contains(&result) {
                return Err(RuntimeError::wasm(
                    "turn",
                    format!("turn returned {result}, not 0, 1, 2 or 3"),
                ));
            }
            // Breakpoints (spec 16, *Breakpoints*): after a live ordinary
            // turn, whatever it returned, every one in force that the Block
            // reached is hit; what was written meanwhile takes effect.
            let hit = match (live, serving, &hold) {
                (true, _, Some((holds, key))) => {
                    let wake = turns.wake().map(|wake| wake.value);
                    holds.evaluate_breakpoints(key, stamped.as_ref(), result, count, wake)
                }
                (_, true, Some((holds, key))) => {
                    holds.settle_breakpoints(key, stamped.as_ref());
                    false
                }
                _ => false,
            };
            // A breakpoint stopped an ordinary turn it trimmed: the turn owes
            // its rest, which runs at the release. A step owes none (spec 16,
            // *A trimmed step owes nothing*); a rest owed before it stays
            // owed, less what it spends.
            if hit && result == turn::RUNNING && trimmed && matches!(kind, Kind::Ordinary) {
                tracker.owed = Some((untrimmed.clone(), before.clone()));
            }
            let rest_owed = tracker.rest_owed(stamped.as_ref(), &spec.unit).is_some();
            let report = |status: Option<&'static str>, wake| {
                if let Some((holds, key)) = &hold {
                    holds.report(key, status, stamped, count, wake);
                }
            };
            let wake = || turns.wake().map(|wake| wake.value);
            if let Kind::Serve(tokens) = &kind {
                // An interleaved turn never changes the scheduling state
                // (spec 16, *Ordinary and interleaved turns*): only `2`
                // counts, and the run ends once the last hold is released.
                // A Request it was given and left unanswered fails its
                // caller at once.
                cell.fail_unserved(tokens);
                finished |= result == turn::FINISHED;
                report(None, wake());
                drop(returned);
                continue;
            }
            status = match result {
                // Stopped at a breakpoint: its stop hold, as for `3`; its
                // next ordinary turn is a continuation.
                turn::RUNNING if hit => {
                    self.stop_hold(store, &hold).await;
                    Status::Stopped { held: false }
                }
                turn::RUNNING => Status::Running { remainder: None },
                // The wake set is armed at the gate before the next turn
                // (under replay no wake is evaluated: the next recorded turn
                // is called at once).
                turn::IDLE => {
                    // Its time wakes are measured from this idle return.
                    namespace(store).idle_returned();
                    // An idle return ends what a trimmed turn owed (a step
                    // returning `1` included): the next turn is a wake
                    // turn with a budget of its own, not a continuation
                    // (spec 16, *Breakpoints*).
                    tracker.owed = None;
                    // A breakpoint reached where it returned idle: its stop
                    // hold, the Block idle, its wake set armed only at the
                    // release (as under any hold).
                    if hit {
                        self.stop_hold(store, &hold).await;
                    }
                    Status::Idle(None)
                }
                turn::FINISHED => {
                    report(Some("finished"), wake());
                    drop(returned);
                    if let Kind::Step(order) = kind {
                        order.answer(Ok(()));
                    }
                    return Ok(0);
                }
                // turn::STOPPED: the stop hold; replayed, it is taken when
                // the seek (if any) goes live.
                _ => {
                    let replayed = namespace(store).replays_turns();
                    if !replayed {
                        self.stop_hold(store, &hold).await;
                    }
                    Status::Stopped { held: replayed }
                }
            };
            // A replay that lands here stops counting as replaying before
            // this boundary is reported (spec 16, *Holds*): a reader who
            // sees the landing's stamp may pause or capture at once.
            if let Some((holds, key)) = &hold {
                if replay_ends_here(store, guest, spec, &status) {
                    holds.set_replaying(key, false);
                }
            }
            report(Some(status.name()), wake());
            drop(returned);
            if let Kind::Step(order) = kind {
                order.answer(Ok(()));
            }
            // Under `Simulation` the next turn needs a fresh grant: after
            // `running`, and after a replayed `idle` (whose next recorded
            // turn is called at once). A live idle, stop or hold parks at
            // the gate, giving the grant up there. A live `running` Block
            // gives it up at the gate too, drawn for only if its next turn
            // is an ordinary one: one a hold stops (after a step, say)
            // parks there without a draw (spec 16, *Turns Under
            // Determinism*, 6).
            // A breakpoint's stop is a stop hold: re-granted without a draw
            // at the release, the rest of the trimmed turn runs under that
            // grant; with no rest owed, the Block is drawn for its next
            // ordinary turn (spec 16, *Units and breakpoints under
            // determinism*). A step taken while a rest is owed leaves it
            // owed: the release runs it under that grant too.
            if namespace(store).replays_turns() {
                if result == turn::RUNNING || result == turn::IDLE {
                    namespace(store).end_grant().await;
                }
            } else if result == turn::RUNNING && !rest_owed {
                needs_grant = true;
            }
        }
    }

    /// Take the Block's stop hold. A Block outside any instance's holds
    /// keeps stage 1's rule: only its shutdown releases the stop.
    async fn stop_hold(&self, store: &mut TurnStore, hold: &Held) {
        match hold {
            Some((holds, key)) => holds.stop(key),
            None => namespace(store).wait_hold_release().await,
        }
    }

    /// A serve turn finished the Block: park until the instance holds
    /// nothing (or the Block is shut down). It gets no more turns, so a
    /// Request its own instance's turns make of it meanwhile fails
    /// `conflict` at once, as one its serve turn left unanswered does
    /// (spec 16, *Holds*): no turn is left waiting on it.
    /// A capture ordered of it meanwhile is refused: the Block has finished.
    async fn until_released(
        &self,
        store: &mut TurnStore,
        guest: &Guest<'_>,
        tracker: &mut crate::checkpoint::Tracker,
        status: &Status,
        count: u64,
        hold: &Held,
    ) -> Result<()> {
        let Some((holds, _)) = hold else {
            return Ok(());
        };
        let cell = namespace(store).block_cell();
        loop {
            if cell.shutdown_requested() || !holds.held() {
                return Ok(());
            }
            cell.fail_unserved(&cell.owed_serve());
            let (c, h) = (cell.clone(), holds.clone());
            self.park(
                store,
                guest,
                tracker,
                status,
                count,
                hold,
                Arc::new(move || c.shutdown_requested() || !h.held() || c.owes_serve()),
                Some("it has finished"),
            )
            .await?;
        }
    }

    /// A seek to a unit reached its landing point: a pausing one waits
    /// there, held, answering what is asked of the Block (a capture), and
    /// then hands off.
    #[allow(clippy::too_many_arguments)]
    async fn landed(
        &self,
        store: &mut TurnStore,
        guest: &Guest<'_>,
        tracker: &mut crate::checkpoint::Tracker,
        status: &Status,
        count: u64,
        hold: &Held,
        refuse: Option<&str>,
        inside: Option<i64>,
    ) -> Result<()> {
        // Landed with a split turn's remainder to run: inside that turn.
        let split = matches!(status, Status::Running { remainder: Some(_) });
        let idle = matches!(status, Status::Idle(_));
        if !namespace(store).land(split, idle, inside).await? {
            return Ok(());
        }
        // Held at the landing: its wake set, as the prefix left it, is
        // what its `turn` reads.
        if let (Some((holds, key)), Some(turns)) = (hold, namespace(store).turns()) {
            holds.report(key, None, None, count, turns.wake().map(|wake| wake.value));
        }
        if let Some((holds, _)) = hold {
            let cell = namespace(store).block_cell();
            let held = holds.clone();
            self.park(
                store,
                guest,
                tracker,
                status,
                count,
                hold,
                Arc::new(move || cell.shutdown_requested() || !held.held()),
                refuse,
            )
            .await?;
            // Shut down while held: no hand-off, no turn.
            if holds.ended_held() {
                return Err(ended_held());
            }
        }
        namespace(store).finish_landing().await;
        Ok(())
    }

    /// Wait, held, until `go_on` holds, answering every capture ordered of
    /// this Block meanwhile (spec 16: a capture is answered wherever a held
    /// Block waits), and every observation (in place) — or refusing them
    /// with `refuse`, when the Block has nothing to capture.
    #[allow(clippy::too_many_arguments)]
    async fn park(
        &self,
        store: &mut TurnStore,
        guest: &Guest<'_>,
        tracker: &mut crate::checkpoint::Tracker,
        status: &Status,
        count: u64,
        hold: &Held,
        go_on: Arc<dyn Fn() -> bool + Send + Sync>,
        refuse: Option<&str>,
    ) -> Result<()> {
        let Some((holds, key)) = hold else {
            return Ok(());
        };
        let cell = namespace(store).block_cell();
        loop {
            if let Some(order) = holds.take_capture(key) {
                let part = match refuse {
                    Some(why) => Err(StoreError::conflict(format!(
                        "cannot checkpoint: block '{key}': {why}"
                    ))),
                    None => {
                        self.capture_part(store, guest.instance, tracker, status, count, &order)
                            .await
                    }
                };
                order.answer(part);
                continue;
            }
            if cell.observations_pending() {
                // An instance shut down while held runs nothing more (spec
                // 16): not even an observation, which would now be a live
                // view of it.
                let refuse = match refuse {
                    _ if holds.ended_held() => Some("its instance was shut down while held"),
                    refuse => refuse,
                };
                match refuse {
                    Some(why) => cell.fail_observations(&StoreError::conflict(format!(
                        "cannot observe block '{key}': {why}"
                    ))),
                    None => self.observe(store, guest, tracker, hold, None).await?,
                }
                continue;
            }
            if go_on() {
                return Ok(());
            }
            let (held, key, go_on, c) = (holds.clone(), key.clone(), go_on.clone(), cell.clone());
            namespace(store)
                .wait_hold(Arc::new(move || {
                    go_on() || held.capture_ready(&key) || c.observations_pending()
                }))
                .await?;
        }
    }

    /// The instance's gate before a live turn (spec 16, *Holds*): what the
    /// Block may run next. Not held, it is an ordinary turn — after its wake
    /// set fires, when it is idle; held, a step queued for it once the hold
    /// is established, or one serve turn for the Requests its own
    /// instance's turns made of it. Shutdown releases every hold.
    async fn gate(
        &self,
        store: &mut TurnStore,
        status: &mut Status,
        hold: &Held,
        needs_grant: &mut bool,
        observed: bool,
    ) -> Result<Gate> {
        let cell = namespace(store).block_cell();
        let Some((holds, key)) = hold else {
            namespace(store).go_live().await;
            if std::mem::take(needs_grant) {
                namespace(store).end_grant().await;
            }
            // Without instance holds there is no management store, so
            // nothing posts an observation (only `Holds::observe` does):
            // the Block runs, or idles until its wake set fires.
            let Status::Idle(None) = status else {
                return Ok(Gate::Run);
            };
            *status = Status::Idle(Self::idle(namespace(store).idle_wait().await?));
            return Ok(Gate::Run);
        };
        loop {
            // An instance shut down while held runs nothing more: its
            // Blocks end here, at their gates, never released into an
            // ordinary turn (nor gone live). A fast path: `Holds::gate` and
            // `Holds::enter_released` decide under the holds' lock.
            if cell.shutdown_requested() && holds.ends_at_shutdown() {
                return Err(ended_held());
            }
            // Time stands still while held: an idle wait begins afresh at
            // the release, however it was broken (spec 16).
            if holds.held() {
                if let Some(turns) = namespace(store).turns() {
                    turns.idle_ended();
                }
            }
            // Served at once where the Block waits anyway (held, stopped
            // alone, idle with no wake due); a runnable one whose boundary
            // served its batch runs first, and those wait for the next
            // boundary.
            if cell.observations_pending() {
                if !observed || holds.held() || holds.blocked(key) {
                    return Ok(Gate::Observe);
                }
                if let Status::Idle(None) = status {
                    match namespace(store).idle_due() {
                        Some(woke) => *status = Status::Idle(Self::idle(woke?)),
                        None => return Ok(Gate::Observe),
                    }
                }
            }
            // A restored Block goes live (spec 16, *Restoring*, 4): one
            // restored running unless its management hold is taken, a fork
            // restored held once its last hold is released. Its mounts
            // reconcile and its timers and watches are armed (they stay
            // disarmed while any hold is established), before its wake set
            // is.
            if holds.may_go_live() || cell.shutdown_requested() {
                namespace(store).go_live().await;
            }
            // An ordinary turn after `running` takes a fresh grant, drawn
            // as usual; held, the Block parks below instead, drawing
            // nothing.
            if *needs_grant && !holds.blocked(key) {
                *needs_grant = false;
                namespace(store).end_grant().await;
                continue;
            }
            #[cfg(test)]
            gate_seam(key, GateSeam::Wake).await;
            if cell.shutdown_requested() {
                // Requested since the check at the top of this pass: a Block
                // of an instance held when it is shut down ends here too,
                // never released into a turn. `enter_released` decides
                // under the holds' lock (the cells' requests come before the
                // holds end, so it sees the hold or `ended_held`); this is
                // the fast path, before the idle wait.
                if holds.ends_at_shutdown() {
                    return Err(ended_held());
                }
                if let Status::Idle(None) = status {
                    // Shutdown is a wake: the wait answers at once.
                    *status = Status::Idle(Self::idle(namespace(store).idle_wait().await?));
                }
                if !holds.enter_released() {
                    return Err(ended_held());
                }
                return Ok(Gate::Run);
            }
            if let (Status::Idle(None), false) = (&status, holds.held()) {
                // The wake set is armed; the instance becoming held disarms
                // it again (re-armed at the release). An observation ends
                // the wait too, without waking the Block.
                // A `time` breakpoint set meanwhile joins its time wakes:
                // the wait begins again, resumed where it began.
                let (held, c, k) = (holds.clone(), cell.clone(), key.clone());
                let time_break = holds.time_break(key);
                let woke = namespace(store)
                    .idle_wait_or_held(Arc::new(move || {
                        held.held() || c.observations_pending() || held.time_break(&k) != time_break
                    }))
                    .await?;
                match woke.map(Self::idle) {
                    Some(Some(woke)) => *status = Status::Idle(Some(woke)),
                    // The clock reached a `time` breakpoint: held, idle.
                    Some(None) => {}
                    // Time stands still while held: the wait begins afresh
                    // at the release. (One an observation broke resumes.)
                    None if holds.held() => {
                        if let Some(turns) = namespace(store).turns() {
                            turns.idle_ended();
                        }
                    }
                    None => {}
                }
                continue;
            }
            #[cfg(test)]
            gate_seam(key, GateSeam::Gate).await;
            match holds.gate(key, || cell.owed_serve()) {
                // Shut down while held: decided under the holds' lock, so a
                // shutdown that landed after this pass's checks ends the
                // Block here too.
                Gate::Ended => return Err(ended_held()),
                Gate::Wait => {
                    // A wake found before the hold came is evaluated again
                    // at the release: the wake set was disarmed meanwhile.
                    if let Status::Idle(Some(_)) = status {
                        *status = Status::Idle(None);
                    }
                    let (cell, holds, key) = (cell.clone(), holds.clone(), key.clone());
                    namespace(store)
                        .wait_hold(Arc::new(move || {
                            cell.shutdown_requested()
                                || !holds.blocked(&key)
                                || holds.step_ready(&key)
                                || (holds.blocked(&key) && cell.owes_serve())
                                || cell.observations_pending()
                        }))
                        .await?;
                }
                other => return Ok(other),
            }
        }
    }

    /// A boundary's observations (spec 16, *Observation*): the Requests
    /// pending as it begins, as one batch — in as many observation turns as
    /// re-offering takes, none of them offered a Request posted meanwhile.
    /// Those wait for the next boundary, so viewers posting without pause
    /// cannot keep the Block from its ordinary turns.
    async fn observe_batch(
        &self,
        store: &mut TurnStore,
        guest: &Guest<'_>,
        tracker: &mut crate::checkpoint::Tracker,
        hold: &Held,
    ) -> Result<()> {
        let cell = namespace(store).block_cell();
        let batch = cell.pending_tokens();
        while cell.pending_among(&batch) {
            self.observe(store, guest, tracker, hold, Some(&batch))
                .await?;
        }
        Ok(())
    }

    /// One observation turn (spec 16, *Observation*): `turn(0)` with `woke`
    /// `observe`, interleaved at this boundary, offered the observation
    /// Requests pending now. Unrecorded; memory pinned at its size; every
    /// import's ret record and answer confined to the arena; the mutable
    /// globals, the arena and `woke` put back after it; its result
    /// ignored. On a held instance every page it wrote is rolled back
    /// ([`Self::observed_in_place`]). On a running one it is a live view:
    /// a trap fails the Block, and verification fails the Block if a page
    /// outside the arena changed.
    async fn observe(
        &self,
        store: &mut TurnStore,
        guest: &Guest<'_>,
        tracker: &mut crate::checkpoint::Tracker,
        hold: &Held,
        batch: Option<&std::collections::BTreeSet<u64>>,
    ) -> Result<()> {
        let cell = namespace(store).block_cell();
        let turns = namespace(store)
            .turns()
            .ok_or_else(|| RuntimeError::Policy("the namespace serves no iso/turn".into()))?;
        let held = hold.as_ref().is_some_and(|(holds, _)| holds.held());
        let archive = hold
            .as_ref()
            .and_then(|(holds, _)| holds.archive().cloned());
        let verify = archive.as_ref().is_some_and(|archive| archive.verifies());
        let refuse = |error: StoreError| {
            cell.begin_observing(batch);
            cell.end_observing(Some(&error));
        };
        let Some(memory) = store.data().memory else {
            refuse(StoreError::conflict("the block exports no memory"));
            return Ok(());
        };
        // What the turn did is put back by the means a checkpoint uses, held
        // or running: a module whose state is not all reachable (an
        // unexported mutable global, a table) cannot be observed.
        if let Err(reason) = &self.checkpointable {
            refuse(StoreError::conflict(format!(
                "cannot observe: the block is not checkpointable: {reason}"
            )));
            return Ok(());
        }
        if held {
            // In place: rolled back by the means a checkpoint uses.
            let Some(archive) = &archive else {
                refuse(StoreError::conflict(
                    "cannot observe in place: the instance has no page store",
                ));
                return Ok(());
            };
            if tracker.base.is_none() {
                match self.rollback_base(store, guest, tracker, archive).await {
                    Ok(base) => {
                        tracker.base = Some(base);
                        // Pages the bases hashed, in all: a driver counter
                        // (a full capture once, then what changed).
                        let _ = cell.usage.counter(
                            "observation_base_pages_hashed",
                            "pages",
                            tracker.base_pages_hashed,
                        );
                    }
                    Err(error) => {
                        refuse(error);
                        return Ok(());
                    }
                }
            }
        }
        let arena = self.arena.clone().unwrap_or(0..0);
        let size = memory.data_size(&*store);
        let saved_arena = memory.data(&*store).get(arena.clone()).map(<[u8]>::to_vec);
        let saved_globals = crate::checkpoint::saved_globals(store, guest.instance);
        let saved_woke = turns.woke();
        // The stamp the imports keep: a checkpoint's `stamp` comes from it,
        // so it is put back with the globals.
        let slot = namespace(store).stamp_slot();
        let saved_stamp = slot.get();
        // Live verification: every page outside the arena, before.
        let before = (!held && verify).then(|| outside_arena(memory.data(&*store), &arena));
        cell.begin_observing(batch);
        store.data_mut().imports.observing = Some(super::imports::Observing::new(arena.clone()));
        store.data_mut().limits.pin_memory(true);
        if let Some(fuel) = guest.backstop {
            let remaining = store.get_fuel().unwrap_or(0);
            store
                .set_fuel(fuel)
                .map_err(|e| RuntimeError::wasm("fuel", e))?;
            store.data_mut().imports.refueled(remaining, fuel);
        }
        turns.begin(turn::woke("observe"));
        let call = guest.turn.call_async(&mut *store, 0);
        // Its operations know their caller, as an ordinary turn's do: a
        // read it makes of an observation path is refused (no turn waits on
        // an observation, of itself least of all).
        let called = match hold {
            Some((holds, key)) => hold::in_turn_of(holds.clone(), key.clone(), call).await,
            None => call.await,
        };
        turns.end();
        turns.set_woke(saved_woke);
        slot.set(saved_stamp);
        store.data_mut().limits.pin_memory(false);
        let observing = store.data_mut().imports.observing.take();
        // A trap fails the Requests (`other`, carrying its message).
        let trapped = called.err().map(|error| {
            StoreError::store(
                "observe",
                "turn",
                format!("the observation turn trapped: {error:#}"),
            )
        });
        if held {
            let wrote = observing.map(|o| o.wrote).unwrap_or_default();
            let checked = self
                .observed_in_place(
                    store,
                    guest,
                    tracker,
                    &memory,
                    wrote,
                    trapped.is_some(),
                    verify,
                )
                .await;
            crate::checkpoint::restore_globals(store, saved_globals)?;
            cell.end_observing(trapped.as_ref().or(checked.as_ref().err()));
            return Ok(());
        }
        if let Some(saved) = saved_arena {
            memory.data_mut(&mut *store)[arena.clone()].copy_from_slice(&saved);
        }
        crate::checkpoint::restore_globals(store, saved_globals)?;
        // A running instance: nothing vouches for the Block's state after
        // a trap, or a write outside its arena.
        let failed = match (trapped, before) {
            (Some(trap), _) => Some(trap),
            (None, Some(before)) if before != outside_arena(memory.data(&*store), &arena) => Some(
                StoreError::conflict("observation turn wrote outside its arena"),
            ),
            _ => None,
        };
        debug_assert_eq!(memory.data_size(&*store), size, "memory grew while pinned");
        cell.end_observing(failed.as_ref());
        match failed {
            Some(error) => Err(error.into()),
            None => Ok(()),
        }
    }

    /// The rollback base at this boundary: the pages `written_pages`
    /// reports now (when the module exports it) and those replies were
    /// written into since the last capture, with the last committed image.
    async fn rollback_base(
        &self,
        store: &mut TurnStore,
        guest: &Guest<'_>,
        tracker: &mut crate::checkpoint::Tracker,
        archive: &Arc<crate::archive::Archive>,
    ) -> std::result::Result<crate::checkpoint::RollbackBase, StoreError> {
        let memory = store
            .data()
            .memory
            .ok_or_else(|| StoreError::conflict("the block exports no memory"))?;
        let hint = self.written_pages(store, guest, tracker).await?;
        let host = store
            .data_mut()
            .imports
            .host_written
            .replace(Default::default())
            .unwrap_or_default();
        crate::checkpoint::RollbackBase::take(memory.data(&*store), tracker, hint, host, archive)
    }

    /// Ask the module which pages it wrote since the last call (`None`: it
    /// exports no `written_pages`). A bitmap that cannot be read has reset
    /// the guest's tracking all the same: the tracker forgets its image.
    async fn written_pages(
        &self,
        store: &mut TurnStore,
        guest: &Guest<'_>,
        tracker: &mut crate::checkpoint::Tracker,
    ) -> std::result::Result<Option<std::collections::BTreeSet<u32>>, StoreError> {
        let Some(memory) = store.data().memory else {
            return Ok(None);
        };
        let Ok(written) = guest
            .instance
            .get_typed_func::<(), i32>(&mut *store, "written_pages")
        else {
            return Ok(None);
        };
        let ptr = written
            .call_async(&mut *store, ())
            .await
            .map_err(|e| StoreError::conflict(format!("written_pages trapped: {e:#}")));
        let ptr = match ptr {
            Ok(ptr) => ptr,
            Err(error) => {
                tracker.forget();
                return Err(error);
            }
        };
        let pages = memory.size(&*store) as usize;
        let range = match super::imports::checked_range(
            ptr as u32 as usize,
            pages.div_ceil(8),
            memory.data_size(&*store),
        ) {
            Ok(range) => range,
            Err(e) => {
                tracker.forget();
                return Err(StoreError::conflict(format!("written_pages: {e}")));
            }
        };
        let bitmap = &memory.data(&*store)[range];
        Ok(Some(
            (0..pages)
                .filter(|page| bitmap[page / 8] & (1 << (page % 8)) != 0)
                .map(|page| page as u32)
                .collect(),
        ))
    }

    /// After an observation turn on a held instance (spec 16, *Inspecting
    /// a held instance in place*): find the pages it wrote — those
    /// `written_pages` reports, the arena, and those the host wrote into;
    /// every page that differs from the base without the hint, after a
    /// trap, or when the hint cannot be read — and put them back from the
    /// base. Under verification every page is compared, and a page that
    /// changed which neither the hint nor the host's own writes account for
    /// fails the observation `conflict` (it is put back all the same).
    #[allow(clippy::too_many_arguments)]
    async fn observed_in_place(
        &self,
        store: &mut TurnStore,
        guest: &Guest<'_>,
        tracker: &mut crate::checkpoint::Tracker,
        memory: &wasmtime::Memory,
        wrote: Vec<std::ops::Range<usize>>,
        trapped: bool,
        verify: bool,
    ) -> std::result::Result<(), StoreError> {
        // The hint resets the guest's tracking; the rollback restores the
        // tracking as the base holds it, so nothing is added to the dirty
        // union. (A bitmap that cannot be read compares every page.)
        let hint = match trapped {
            true => None,
            false => self
                .written_pages(store, guest, tracker)
                .await
                .ok()
                .flatten(),
        };
        let Some(base) = tracker.base.take() else {
            return Err(StoreError::conflict("the rollback base is gone"));
        };
        let result = (|| {
            let data = memory.data(&*store);
            let page = crate::archive::PAGE_SIZE;
            let mut pages: std::collections::BTreeSet<u32> = wrote
                .iter()
                .filter(|range| !range.is_empty())
                .flat_map(|range| (range.start / page) as u32..=((range.end - 1) / page) as u32)
                .collect();
            if let Some(arena) = &self.arena {
                pages.extend((arena.start / page) as u32..(arena.end / page) as u32);
            }
            let mut under = None;
            match &hint {
                Some(hint) if !verify => pages.extend(hint),
                Some(hint) => {
                    pages.extend(hint);
                    for changed in base.differing(data)? {
                        if !hint.contains(&changed)
                            && under.is_none()
                            && !base.only_host_wrote(data, changed, &wrote)?
                        {
                            under = Some(changed);
                        }
                        pages.insert(changed);
                    }
                }
                None => pages.extend(base.differing(data)?),
            }
            Ok::<_, StoreError>((pages, under))
        })();
        let (pages, under) = match result {
            Ok(found) => found,
            Err(error) => {
                tracker.base = Some(base);
                return Err(error);
            }
        };
        let restored = base.restore(memory.data_mut(&mut *store), &pages);
        tracker.base = Some(base);
        restored?;
        // Pages rolled back, in all: a driver counter (spec 16's cost gate
        // measures it).
        tracker.rolled_back += pages.len() as u64;
        let _ = namespace(store).block_cell().usage.counter(
            "observation_pages_rolled_back",
            "pages",
            tracker.rolled_back,
        );
        match under {
            Some(page) => Err(StoreError::conflict(format!(
                "written_pages under-reported page {page}"
            ))),
            None => Ok(()),
        }
    }

    /// This Block's part of a checkpoint (spec 16, *What a checkpoint
    /// holds*), read at its boundary in a held instance: its status, stamp,
    /// turns and wake set; its memory, as pages (asking `written_pages`
    /// when it exports it); its mutable globals; and its namespace's state.
    async fn capture_part(
        &self,
        store: &mut TurnStore,
        instance: &wasmtime::Instance,
        tracker: &mut crate::checkpoint::Tracker,
        status: &Status,
        count: u64,
        order: &crate::hold::CaptureOrder,
    ) -> std::result::Result<structfs_core_store::Value, StoreError> {
        use structfs_core_store::Value;
        let memory = store
            .data()
            .memory
            .ok_or_else(|| StoreError::conflict("the block exports no memory"))?;
        let hint = match instance.get_typed_func::<(), i32>(&mut *store, "written_pages") {
            Ok(written) => {
                let ptr = written
                    .call_async(&mut *store, ())
                    .await
                    .map_err(|e| StoreError::conflict(format!("written_pages trapped: {e:#}")))?;
                let pages = memory.size(&*store) as usize;
                let range = match super::imports::checked_range(
                    ptr as u32 as usize,
                    pages.div_ceil(8),
                    memory.data_size(&*store),
                ) {
                    Ok(range) => range,
                    Err(e) => {
                        // The call reset the guest's tracking: what it
                        // reported is lost, so the next capture hashes all.
                        tracker.forget();
                        return Err(StoreError::conflict(format!("written_pages: {e}")));
                    }
                };
                let bitmap = &memory.data(&*store)[range];
                Some(
                    (0..pages)
                        .filter(|page| bitmap[page / 8] & (1 << (page % 8)) != 0)
                        .map(|page| page as u32)
                        .collect(),
                )
            }
            Err(_) => None,
        };
        let host = store
            .data_mut()
            .imports
            .host_written
            .replace(Default::default())
            .unwrap_or_default();
        // Beside the bases when the quota allows, without them otherwise.
        let pages = crate::checkpoint::capture_beside_bases(
            memory.data(&*store),
            tracker,
            hint,
            host,
            &order.job,
        );
        // The capture called into the guest (`written_pages` rewrote its
        // tracking): an observation's base no longer describes it, nor does
        // a previous one. Dropped after the capture selected its pages, so
        // those it shares stay.
        tracker.drop_bases();
        let (pages, _) = pages?;
        let globals = crate::checkpoint::capture_globals(store, instance)?;
        let captured = namespace(store).capture().await?;
        let turns = namespace(store).turns();
        let mut part = std::collections::BTreeMap::from([
            ("status".to_string(), Value::from(status.name())),
            ("turns".to_string(), Value::Unsigned(count)),
            ("globals".to_string(), globals),
            ("memory".to_string(), pages),
            ("iso".to_string(), guest_fields(captured.iso)?),
            (
                "providers".to_string(),
                Value::Map(
                    captured
                        .providers
                        .into_iter()
                        .map(|(at, state)| Ok((at, crate::checkpoint::guest_out(state)?)))
                        .collect::<std::result::Result<_, structfs_core_store::Error>>()?,
                ),
            ),
            (
                "effects".to_string(),
                Value::Array(captured.effects.into_iter().map(Value::from).collect()),
            ),
        ]);
        if let Some(stamp) = namespace(store).stamp_slot().get() {
            part.insert("stamp".to_string(), stamp.to_value());
        }
        if let Some(turns) = &turns {
            if let Some(wake) = turns.wake() {
                part.insert(
                    "wake".to_string(),
                    crate::checkpoint::guest_out(wake.value)?,
                );
            }
            // Its time wakes' instants, once fixed: a fork wakes when the
            // original would (spec 16, *What a checkpoint holds*).
            if let Some(afters) = turns.fixed_afters() {
                part.insert(
                    "wake_after".to_string(),
                    Value::Array(
                        afters
                            .into_iter()
                            .map(|at| at.map_or(Value::Null, Value::Integer))
                            .collect(),
                    ),
                );
            }
        }
        // The rest of a split turn (after a seek landed inside one), or of
        // one a breakpoint trimmed and stopped (spec 16, *What a checkpoint
        // holds*): the next turn's budget, and its limits when it has some.
        let owed = match status {
            Status::Running {
                remainder: Some(remainder),
            } => Some(remainder.clone()),
            _ => tracker.rest_owed(
                namespace(store).stamp_slot().get().as_ref(),
                self.turn_unit().unwrap_or_default(),
            ),
        };
        if let Some(remainder) = owed {
            part.insert("remainder".to_string(), remainder.to_value());
        }
        // Its breakpoints, when it has any or has minted any (spec 16, *What
        // a checkpoint holds*).
        if let Some((holds, key)) = namespace(store).block_cell().holds() {
            if let Some(breakpoints) = holds.capture_breakpoints(key) {
                part.insert("breakpoints".to_string(), breakpoints);
            }
        }
        if let Some(operations) = captured.cursor {
            part.insert(
                "cursor".to_string(),
                Value::Map(std::collections::BTreeMap::from([(
                    "operations".to_string(),
                    Value::Unsigned(operations),
                )])),
            );
        }
        Ok(Value::Map(part))
    }

    /// The `woke` an idle wait ended with; `None` when the clock reached a
    /// `time` breakpoint instead (the Block is held, idle).
    fn idle(exit: IdleExit) -> Option<structfs_core_store::Value> {
        match exit {
            IdleExit::Woke(woke) => Some(woke),
            IdleExit::Held => None,
        }
    }
}

/// The SHA-256 of every page of `data` outside `arena`: what verification
/// compares across a live observation turn (spec 16, *The obligation*).
fn outside_arena(data: &[u8], arena: &std::ops::Range<usize>) -> Vec<String> {
    data.chunks(crate::archive::PAGE_SIZE)
        .enumerate()
        .filter(|(page, _)| {
            let at = page * crate::archive::PAGE_SIZE;
            !(at >= arena.start && at < arena.end)
        })
        .map(|(_, bytes)| crate::archive::name_of(bytes))
        .collect()
}

/// The `/iso` state with its guest-chosen fields (timers' and watches'
/// tags, the unread events, the interface) as a checkpoint holds them
/// (`checkpoint::guest_out`).
fn guest_fields(
    iso: structfs_core_store::Value,
) -> std::result::Result<structfs_core_store::Value, structfs_core_store::Error> {
    let structfs_core_store::Value::Map(mut map) = iso else {
        return Ok(iso);
    };
    for key in crate::checkpoint::GUEST_ISO_FIELDS {
        if let Some(value) = map.remove(key) {
            map.insert(key.to_string(), crate::checkpoint::guest_out(value)?);
        }
    }
    Ok(structfs_core_store::Value::Map(map))
}
