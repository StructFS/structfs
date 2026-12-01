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

use super::imports::{async_linker, stamp_of, CoreState};
use super::{catching, CoreWasmBlock, HostRun};
use crate::error::{Result, RuntimeError};
use crate::hold::{self, Gate, Holds, StepOrder};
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
            // The pages replies are written into, for incremental captures.
            store.data_mut().imports.host_written = Some(Default::default());
            let turn = instance
                .get_typed_func::<i64, i32>(&mut store, "turn")
                .map_err(|e| RuntimeError::wasm("turn", e))?;
            let stamp = instance.get_global(&mut store, "turn_stamp");
            self.drive(&mut store, &instance, turn, stamp, backstop, &meter)
                .await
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
        instance: &wasmtime::Instance,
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
            slot.set(stamp_of(stamp, &mut *store));
            status = match block.status.as_str() {
                "idle" => Status::Idle(None),
                "stopped" => Status::Stopped { held: false },
                _ => Status::Running {
                    remainder: block.remainder,
                },
            };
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
        loop {
            if cell.cancel.is_cancelled() {
                // Immediate shutdown at a boundary: dropped without calling
                // into the guest.
                return Err(StoreError::cancelled("block shutdown (immediate)").into());
            }
            if let Some((holds, key)) = &hold {
                holds.set_replaying(key, namespace(store).replays_turns());
            }
            // A seek to a unit lands at the first boundary at its stamp.
            if let Some(target) = namespace(store).stamp_horizon() {
                let now = stamp_of(stamp, &mut *store).ok_or_else(|| unexported(target))?;
                if now > target {
                    return Err(unit_refused(target, now));
                }
                if now == target {
                    self.landed(store, instance, &mut tracker, &status, count, &hold, None)
                        .await?;
                }
            }
            // The budget a seek to a unit calls the recorded turn with,
            // when the turn crosses the stamp: it is split there.
            let mut short = None;
            // A live ordinary turn is counted in flight by the gate.
            let mut counted = false;
            let (budget, woke, kind) = match namespace(store).next_turn().await? {
                NextTurn::Recorded { budget, woke } => {
                    // A replay takes its reasons from the transcript.
                    restore_reason = false;
                    if let Some(target) = namespace(store).stamp_horizon() {
                        let now = stamp_of(stamp, &mut *store).unwrap_or_default();
                        if now.saturating_add(budget) > target {
                            short = Some(target - now);
                        }
                    }
                    // A recorded serve turn applies by the interleaved-turn
                    // table, as it did live.
                    let kind = match woke.get(&structfs_core_store::path!("reason")) {
                        Some(structfs_core_store::Value::String(r)) if r == "serve" => {
                            Kind::Serve(Vec::new())
                        }
                        _ => Kind::Ordinary,
                    };
                    (budget, woke, kind)
                }
                NextTurn::Live => {
                    // Live from here (a seek may just have handed off).
                    if let Some((holds, key)) = &hold {
                        holds.set_replaying(key, false);
                    }
                    if finished {
                        self.until_released(store, instance, &mut tracker, &status, count, &hold)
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
                        .gate(store, &mut status, &hold, &mut needs_grant)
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
                        Gate::Step(order) => (order.budget, turn::woke("step"), Kind::Step(order)),
                        Gate::Serve(tokens) => (0, turn::woke("serve"), Kind::Serve(tokens)),
                        Gate::Run | Gate::Wait => {
                            counted = hold.is_some();
                            // The remainder of a split turn, then the quantum.
                            let budget = match &mut status {
                                Status::Running { remainder } => remainder.take(),
                                _ => None,
                            };
                            let woke = match std::mem::take(&mut restore_reason) {
                                true => turn::woke("restore"),
                                false => status.woke(),
                            };
                            (budget.unwrap_or(spec.quantum), woke, Kind::Ordinary)
                        }
                    }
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
            let returned = Returned {
                hold: &hold,
                ordinary: counted,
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
            let call = turn.call_async(
                &mut *store,
                i64::try_from(short.unwrap_or(budget)).unwrap_or(i64::MAX),
            );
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
                if let Some((holds, key)) = &hold {
                    let wake = turns.wake().map(|wake| wake.value);
                    holds.report(key, Some("running"), stamped, count, wake);
                }
                // A replayed turn is not counted in flight; the landing may
                // wait for a pausing seek's release. The rest of the recorded
                // turn's budget, b − (N − s), is the next turn's (and what a
                // capture at the landing holds).
                drop(returned);
                status = Status::Running {
                    remainder: short.map(|short| budget - short),
                };
                self.landed(store, instance, &mut tracker, &status, count, &hold, None)
                    .await?;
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
                    self.landed(
                        store,
                        instance,
                        &mut tracker,
                        &status,
                        count,
                        &hold,
                        Some("it has finished"),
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
                turn::RUNNING => Status::Running { remainder: None },
                // The wake set is armed at the gate before the next turn
                // (under replay no wake is evaluated: the next recorded turn
                // is called at once).
                turn::IDLE => {
                    // Its time wakes are measured from this idle return.
                    namespace(store).idle_returned();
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
            if namespace(store).replays_turns() {
                if result == turn::RUNNING || result == turn::IDLE {
                    namespace(store).end_grant().await;
                }
            } else if result == turn::RUNNING {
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
        instance: &wasmtime::Instance,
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
                instance,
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
        instance: &wasmtime::Instance,
        tracker: &mut crate::checkpoint::Tracker,
        status: &Status,
        count: u64,
        hold: &Held,
        refuse: Option<&str>,
    ) -> Result<()> {
        if !namespace(store).land().await? {
            return Ok(());
        }
        if let Some((holds, _)) = hold {
            let cell = namespace(store).block_cell();
            let held = holds.clone();
            self.park(
                store,
                instance,
                tracker,
                status,
                count,
                hold,
                Arc::new(move || cell.shutdown_requested() || !held.held()),
                refuse,
            )
            .await?;
        }
        namespace(store).finish_landing().await;
        Ok(())
    }

    /// Wait, held, until `go_on` holds, answering every capture ordered of
    /// this Block meanwhile (spec 16: a capture is answered wherever a held
    /// Block waits) — or refusing it with `refuse`, when the Block has
    /// nothing to capture.
    #[allow(clippy::too_many_arguments)]
    async fn park(
        &self,
        store: &mut TurnStore,
        instance: &wasmtime::Instance,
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
        loop {
            if let Some(order) = holds.take_capture(key) {
                let part = match refuse {
                    Some(why) => Err(StoreError::conflict(format!(
                        "cannot checkpoint: block '{key}': {why}"
                    ))),
                    None => {
                        self.capture_part(store, instance, tracker, status, count, &order)
                            .await
                    }
                };
                order.answer(part);
                continue;
            }
            if go_on() {
                return Ok(());
            }
            let (held, key, go_on) = (holds.clone(), key.clone(), go_on.clone());
            namespace(store)
                .wait_hold(Arc::new(move || go_on() || held.capture_ready(&key)))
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
    ) -> Result<Gate> {
        let cell = namespace(store).block_cell();
        let Some((holds, key)) = hold else {
            namespace(store).go_live().await;
            if std::mem::take(needs_grant) {
                namespace(store).end_grant().await;
            }
            if let Status::Idle(None) = status {
                *status = Status::Idle(Some(Self::idle(namespace(store).idle_wait().await?)));
            }
            return Ok(Gate::Run);
        };
        loop {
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
            if cell.shutdown_requested() {
                if let Status::Idle(None) = status {
                    // Shutdown is a wake: the wait answers at once.
                    *status = Status::Idle(Some(Self::idle(namespace(store).idle_wait().await?)));
                }
                holds.enter_released();
                return Ok(Gate::Run);
            }
            if let (Status::Idle(None), false) = (&status, holds.held()) {
                // The wake set is armed; the instance becoming held disarms
                // it again (re-armed at the release).
                let held = holds.clone();
                let woke = namespace(store)
                    .idle_wait_or_held(Arc::new(move || held.held()))
                    .await?;
                if let Some(woke) = woke {
                    *status = Status::Idle(Some(Self::idle(woke)));
                }
                continue;
            }
            match holds.gate(key, || cell.owed_serve()) {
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
                        }))
                        .await?;
                }
                other => return Ok(other),
            }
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
        let (pages, _) = crate::checkpoint::capture_pages(
            memory.data(&*store),
            tracker,
            hint,
            host,
            &order.job,
        )?;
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
            part.insert("stamp".to_string(), Value::Unsigned(stamp));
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
        // The rest of a split turn (after a seek landed inside one): the
        // next turn's budget.
        if let Status::Running {
            remainder: Some(remainder),
        } = status
        {
            part.insert("remainder".to_string(), Value::Unsigned(*remainder));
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

    fn idle(exit: IdleExit) -> structfs_core_store::Value {
        match exit {
            IdleExit::Woke(woke) => woke,
            IdleExit::Interleaved(never) => match never {},
        }
    }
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
