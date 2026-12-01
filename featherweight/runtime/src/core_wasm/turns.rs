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
//! Holds are a later stage: in this one, a stopped Block's only release is
//! a shutdown (which releases every hold), after which it is driven on to
//! its end.
//!
//! The run's fuel limit, when it has one, is the per-turn **backstop**: a
//! turn that exhausts it traps `resource_limit`. Epoch interruption
//! (deadlines, immediate shutdown) interrupts a turn as it does a run.

use std::sync::Arc;

use structfs_core_store::Error as StoreError;
use structfs_serde_store::MultiCodec;
use wasmtime::Store;

use super::imports::{async_linker, stamp_of, CoreState};
use super::{catching, CoreWasmBlock, HostRun};
use crate::error::{Result, RuntimeError};
use crate::namespace::{Namespace, NextTurn};
use crate::turn::{self, IdleExit};
use crate::ExecutionOutcome;

/// The Block's scheduling state: its last ordinary result (spec 16,
/// *Ordinary and interleaved turns*), which decides the next ordinary
/// turn's `woke`.
enum Status {
    /// No turn yet.
    Start,
    /// The last turn returned `0`. After a seek's split landing, the
    /// remainder of the recorded turn's budget, `b − (N − s)`: the next
    /// turn's budget, so the continuation keeps the recorded boundaries.
    Running { remainder: Option<u64> },
    /// The last turn returned `1`; the wake that ended its wait, once one
    /// did (a replay takes `woke` from the transcript instead).
    Idle(Option<structfs_core_store::Value>),
    /// The last turn returned `3`. `held` until its stop hold is released
    /// (a stop replayed in a seek's prefix still holds when the seek goes
    /// live).
    Stopped { held: bool },
}

impl Status {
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

/// A seek to stamp `target` that the run cannot land: it reached `now`.
fn unit_refused(target: u64, now: u64) -> RuntimeError {
    RuntimeError::Store(StoreError::conflict(format!(
        "cannot seek to stamp {target}: the replayed run reached stamp {now} and no boundary \
         at {target}"
    )))
}

/// A seek to a unit of a Block that exports no `turn_stamp`.
fn unexported(target: u64) -> RuntimeError {
    RuntimeError::Store(StoreError::conflict(format!(
        "cannot seek to stamp {target}: the block exports no turn_stamp"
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
        let (mut store, meter) = self.new_store(memory, run);
        // The run's fuel limit is each turn's backstop, not the run's.
        meter.configure_turn_backstop(backstop);
        let result = catching(async {
            Self::arm(&mut store, true)?;
            let linker = async_linker::<Namespace, MultiCodec>(&self.engine.engine)?;
            let instance = linker
                .instantiate_async(&mut store, &self.module)
                .await
                .map_err(|e| RuntimeError::wasm("instantiate", format!("{e:#}")))?;
            store.data_mut().memory = instance.get_memory(&mut store, "memory");
            let turn = instance
                .get_typed_func::<i64, i32>(&mut store, "turn")
                .map_err(|e| RuntimeError::wasm("turn", e))?;
            let stamp = instance.get_global(&mut store, "turn_stamp");
            self.drive(&mut store, turn, stamp, backstop, &meter).await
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
        turn: wasmtime::TypedFunc<i64, i32>,
        stamp: Option<wasmtime::Global>,
        backstop: Option<u64>,
        meter: &crate::ExecutionMeter,
    ) -> Result<i32> {
        let spec = self.turn.clone().expect("a turn-driven block");
        let turns = namespace(store)
            .turns()
            .ok_or_else(|| RuntimeError::Policy("the namespace serves no iso/turn".into()))?;
        let cell = namespace(store).block_cell();
        let slot = namespace(store).stamp_slot();
        let mut status = Status::Start;
        let mut count = 0u64;
        loop {
            if cell.cancel.is_cancelled() {
                // Immediate shutdown at a boundary: dropped without calling
                // into the guest.
                return Err(StoreError::cancelled("block shutdown (immediate)").into());
            }
            // A seek to a unit lands at the first boundary at its stamp.
            if let Some(target) = namespace(store).stamp_horizon() {
                let now = stamp_of(stamp, &mut *store).ok_or_else(|| unexported(target))?;
                if now > target {
                    return Err(unit_refused(target, now));
                }
                if now == target {
                    namespace(store).land().await?;
                }
            }
            // The budget a seek to a unit calls the recorded turn with,
            // when the turn crosses the stamp: it is split there.
            let mut short = None;
            let (budget, woke) = match namespace(store).next_turn().await? {
                NextTurn::Recorded { budget, woke } => {
                    if let Some(target) = namespace(store).stamp_horizon() {
                        let now = stamp_of(stamp, &mut *store).unwrap_or_default();
                        if now.saturating_add(budget) > target {
                            short = Some(target - now);
                        }
                    }
                    (budget, woke)
                }
                NextTurn::Live => {
                    match &mut status {
                        // A seek that handed off at an idle boundary waits
                        // for its wake set now: its prefix evaluated none.
                        Status::Idle(None) => {
                            status = match namespace(store).idle_wait().await? {
                                IdleExit::Woke(woke) => Status::Idle(Some(woke)),
                                IdleExit::Interleaved(never) => match never {},
                            };
                        }
                        // One that handed off at a replayed stop keeps the
                        // stop hold: the Block gets no ordinary turn until
                        // it is released (in this stage, by its shutdown).
                        Status::Stopped { held } if *held => {
                            namespace(store).wait_hold_release().await;
                            *held = false;
                        }
                        _ => {}
                    }
                    // The remainder of a split turn, then the quantum.
                    let budget = match &mut status {
                        Status::Running { remainder } => remainder.take(),
                        _ => None,
                    };
                    (budget.unwrap_or(spec.quantum), status.woke())
                }
                // A replay whose transcript ends at a boundary: the
                // recorded run ended there — short of a seek's stamp, the
                // seek is refused.
                NextTurn::Ended => {
                    if let Some(target) = namespace(store).stamp_horizon() {
                        let now = stamp_of(stamp, &mut *store).unwrap_or_default();
                        return Err(unit_refused(target, now));
                    }
                    return Ok(0);
                }
            };
            namespace(store).begin_turn(budget, &woke).await?;
            if let Some(fuel) = backstop {
                // A fresh backstop per turn; the meter keeps counting the
                // whole run.
                let remaining = store.get_fuel().unwrap_or(0);
                store
                    .set_fuel(fuel)
                    .map_err(|e| RuntimeError::wasm("fuel", e))?;
                store.data_mut().imports.refueled(remaining, fuel);
            }
            turns.begin(woke);
            let called = turn
                .call_async(
                    &mut *store,
                    i64::try_from(short.unwrap_or(budget)).unwrap_or(i64::MAX),
                )
                .await;
            turns.end();
            let result = called.map_err(turn_trap)?;
            let stamped = stamp_of(stamp, &mut *store);
            slot.set(stamped);
            count += 1;
            // Declared metering (spec 16): the Block's own count, in its
            // unit, beside the turns the runtime called.
            meter.counter("turns", "turns", count)?;
            if let Some(stamped) = stamped {
                meter.counter("stamp", &spec.unit, stamped)?;
            }
            if let (Some(_), turn::RUNNING) = (short, result) {
                // The split turn spent its short budget: it lands at the
                // stamp (declared metering bounds it to exactly that). The
                // recorded turned line belongs to the whole turn, and the
                // run goes live from here; the rest of the turn is a
                // continuation.
                let target = namespace(store).stamp_horizon().unwrap_or_default();
                if stamped != Some(target) {
                    return Err(unit_refused(target, stamped.unwrap_or_default()));
                }
                namespace(store).check_split(target)?;
                namespace(store).land().await?;
                // The rest of the recorded turn's budget: b − (N − s).
                status = Status::Running {
                    remainder: short.map(|short| budget - short),
                };
                namespace(store).end_grant().await;
                continue;
            }
            namespace(store).end_turn(result, stamped).await?;
            // A run that finishes or stops short of a seek's stamp
            // refuses it; one that finishes at it lands there.
            if let (Some(target), turn::FINISHED | turn::STOPPED) =
                (namespace(store).stamp_horizon(), result)
            {
                let now = stamped.unwrap_or_default();
                if now < target {
                    return Err(unit_refused(target, now));
                }
                if result == turn::FINISHED {
                    namespace(store).land().await?;
                }
            }
            status = match result {
                turn::RUNNING => {
                    // Under `Simulation` the next turn needs a fresh grant.
                    namespace(store).end_grant().await;
                    Status::Running { remainder: None }
                }
                turn::IDLE => {
                    if namespace(store).replays_turns() {
                        // Under replay no wake is evaluated: the next
                        // recorded turn is called at once (under
                        // `Simulation`, with its next grant).
                        namespace(store).end_grant().await;
                        Status::Idle(None)
                    } else {
                        match namespace(store).idle_wait().await? {
                            IdleExit::Woke(woke) => Status::Idle(Some(woke)),
                            IdleExit::Interleaved(never) => match never {},
                        }
                    }
                }
                turn::FINISHED => return Ok(0),
                turn::STOPPED => {
                    // The stop hold. Holds are a later stage: until then
                    // only a shutdown (which releases every hold) ends it.
                    // Replayed, it holds until the seek (if any) goes live.
                    let replayed = namespace(store).replays_turns();
                    if !replayed {
                        namespace(store).wait_hold_release().await;
                    }
                    Status::Stopped { held: replayed }
                }
                other => {
                    return Err(RuntimeError::wasm(
                        "turn",
                        format!("turn returned {other}, not 0, 1, 2 or 3"),
                    ))
                }
            };
        }
    }
}
