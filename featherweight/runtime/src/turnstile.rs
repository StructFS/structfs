//! The deterministic scheduler: Antithesis-style simulation
//! ([spec 12](https://github.com/StructFS/structfs/blob/main/isotope/spec/12-determinism.md)).
//!
//! Under [`crate::Determinism::Simulation`], cross-block interleaving is
//! a function of the seed, not of the OS scheduler. One turn token
//! exists; a block executes only while holding it, and releases it only
//! when it parks (an empty mailbox, an in-flight call) or exits. Every
//! wake — a request landing in a mailbox, a response resolving a call —
//! happens during the *waker's* turn, so the runnable set at every
//! scheduling decision is a function of the run so far; the next
//! runnable block is drawn from the seeded generator. Same seed, same
//! interleaving; a different seed *explores* a different one, which is
//! what makes race-hunting a matter of iterating seeds.
//!
//! Deadlock becomes detectable instead of silent — but a deadlock is a
//! *dependency cycle*, not idleness. A block parked on its own mailbox
//! is waiting for work that may legitimately never come (a server whose
//! clients have all exited, or one awaiting external input); the
//! schedule simply goes quiet, and a host poke or shutdown revives it.
//! A block parked on a *call to a peer* has a dependency, and when no
//! block is runnable while some block is call-parked, no wake can ever
//! come (all wakes happen on turns) — that is the cycle, and the
//! runtime shuts the assembly down loudly.
//!
//! What simulation does not cover, by construction: host-driven
//! operations (an embedder calling into the assembly is external
//! input), blocking host stdio, a run-driven block's `iso/timers` and
//! `iso/watches` (refused under simulation), and
//! `proc/outstanding/{id}/wait`. A simulated assembly should be
//! self-driving.
//!
//! **Turn-driven blocks** (spec 16, *Turns Under Determinism*) are
//! scheduled by turns. A turn begins only with a fresh grant, and the
//! operations inside it do not yield; between turns the block yields, and
//! an idle one parks [`ParkKind::Idle`] with its [`IdleWakes`]. Every
//! scheduling point — a grant ending, a wake — evaluates the idle blocks'
//! wakes, in ascending key order, before the seeded draw. When nothing is
//! runnable and no grant is held, virtual time advances: by the smallest
//! span from any idle block's virtual now to its earliest deadline, on
//! every enrolled block's clock at once; then what is due fires and the
//! wakes are evaluated again. Only with no deadline pending is a
//! call-parked block a deadlock.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use crate::determinism::VirtualClock;
use crate::hash::splitmix64;

/// Why a block released its turn.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParkKind {
    /// Idle on its own mailbox — no dependency; quiescence, not deadlock.
    Mailbox,
    /// Awaiting a peer's response to a call — a dependency.
    Call,
    /// A turn-driven block between turns, waiting on its wakes (spec 16).
    /// Only the scheduler's evaluation of its [`IdleWakes`] makes it
    /// runnable: a mailbox wake asks for an evaluation instead, so the
    /// turn's `woke` is fixed at a scheduling point.
    Idle,
}

/// What an idle turn-driven block waits on, as the scheduler evaluates it
/// (spec 16, *Turns Under Determinism*). Every method is the runtime's own
/// check: nothing is recorded or witnessed. Each runs inside a scheduling
/// decision, outside the scheduler's state lock, and may call back into
/// the scheduler (a delivered event wakes its block, which asks for
/// another decision); it must not hold a lock of its own while it does,
/// nor while it polls a store.
pub(crate) trait IdleWakes: Send + Sync {
    /// Step 2: fire the block's due timers, then check the wakes in order;
    /// true when any is satisfied (the implementation fixes the turn's
    /// `woke` then, and delivers the `ready` event of every `iso/watches`
    /// watch found ready).
    fn evaluate(&self) -> bool;
    /// Step 4: the span, in virtual nanoseconds from the block's own now
    /// (peeked), to its earliest pending instant — a wake-set deadline, an
    /// `iso/timers` timer, an `iso/time/after/{ms}` watch — if any.
    fn next_span(&self) -> Option<i64>;
    /// Step 4, after the advance: fire what is now due (timers deliver
    /// their events).
    fn fire_due(&self);
    /// Whether a management action (spec 16, *Turns Under Determinism*, 6:
    /// a hold's step, serve turn or release) lets the block go on: checked
    /// before [`Self::evaluate`], and granted without a draw.
    fn urgent(&self) -> bool {
        false
    }
}

// The block key the current OS thread is executing, when it is a
// block thread. Host threads carry `None` and are never scheduled.
std::thread_local! {
    static CURRENT_BLOCK: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) fn set_current_block(key: Option<String>) {
    CURRENT_BLOCK.with(|current| *current.borrow_mut() = key);
}

pub(crate) fn current_block() -> Option<String> {
    ASYNC_BLOCK
        .try_with(Clone::clone)
        .ok()
        .flatten()
        .or_else(|| CURRENT_BLOCK.with(|current| current.borrow().clone()))
}

tokio::task_local! {
    static ASYNC_BLOCK: Option<String>;
}

/// Identity follows a future across worker threads, never ambient thread state.
pub(crate) async fn scope_block<F: std::future::Future>(
    key: Option<String>,
    future: F,
) -> F::Output {
    ASYNC_BLOCK.scope(key, future).await
}

/// Run synchronous work on Tokio's blocking pool **as the calling block**.
///
/// This is how a binding adapter (or any host code running on a block's
/// behalf) must block: a driver whose guest makes synchronous namespace
/// calls — a component-model run, a native interpreter — hands that work
/// to `blocking` instead of calling [`tokio::task::spawn_blocking`]
/// directly. The block's identity travels with the work to the worker
/// thread, so under [`crate::Determinism::Simulation`] every namespace
/// call the work makes parks through the deterministic scheduler — a
/// call to a peer releases the turn until the peer answers. Plain
/// `spawn_blocking` loses that identity: the worker's calls look like
/// host traffic, keep the turn while they wait for a peer that can never
/// run, and time out.
///
/// Outside simulation it is exactly `spawn_blocking` (the identity is
/// carried but nothing consults it). Join the returned future even after
/// cancellation if the work owns the block's namespace — the namespace
/// stays borrowed until the work returns.
///
/// ```no_run
/// # async fn run(mut ns: featherweight_runtime::Namespace) {
/// use structfs_core_store::{path, Reader as _};
/// let answer = featherweight_runtime::blocking(move || ns.read(&path!("peer/value")))
///     .await
///     .expect("the blocking task did not panic");
/// # }
/// ```
pub async fn blocking<F, T>(work: F) -> Result<T, tokio::task::JoinError>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let key = current_block();
    // A turn's identity travels too (spec 16, *Holds*: a hold-taking write
    // from inside the instance answers at once).
    let caller = crate::hold::carry();
    tokio::task::spawn_blocking(move || {
        struct Clear;
        impl Drop for Clear {
            fn drop(&mut self) {
                set_current_block(None);
            }
        }
        set_current_block(key);
        let _clear = Clear;
        let _caller = caller.install();
        work()
    })
    .await
}

struct TurnState {
    /// splitmix64 state: the schedule is drawn from the seed.
    rng: u64,
    holder: Option<String>,
    /// Ready to run, awaiting a grant.
    runnable: BTreeSet<String>,
    /// Made runnable by a management action: granted first, in key order,
    /// without a draw.
    urgent: BTreeSet<String>,
    /// Parked, with whether the park is a dependency on a peer (a
    /// call) rather than idleness (a mailbox wait). Only dependency
    /// parks arm deadlock detection.
    parked: BTreeMap<String, ParkKind>,
    /// Exited for good: wakes for these are ignored — granting a turn
    /// to a thread that no longer exists would wedge the schedule.
    gone: BTreeSet<String>,
    grants: BTreeMap<String, Arc<tokio::sync::Notify>>,
    /// The wakes of each block parked [`ParkKind::Idle`], by key (so
    /// visited in ascending key order).
    idle: BTreeMap<String, Arc<dyn IdleWakes>>,
    /// Every enrolled block's virtual clock: advanced together.
    clocks: BTreeMap<String, Arc<VirtualClock>>,
}

/// The turn token and the seeded schedule.
pub(crate) struct Turnstile {
    state: Mutex<TurnState>,
    on_deadlock: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    /// Held while a scheduling decision evaluates wakes (outside `state`'s
    /// lock, since evaluation reads stores and delivers events). One
    /// decision at a time; a request that finds one running sets `again`,
    /// and the decider decides once more before it lets go.
    deciding: Mutex<()>,
    again: AtomicBool,
    /// The runtime decisions a [`Self::poke`] asks for run on: never on
    /// the waking thread, which may have no Tokio context (a stdin pump)
    /// or be any thread a store's future woke from. `None` only for a
    /// scheduler made outside a runtime (unit tests), which decides inline.
    handle: Option<tokio::runtime::Handle>,
    /// A poked decision is spawned and not yet begun: later pokes merge
    /// into it.
    poke_pending: AtomicBool,
}

impl Turnstile {
    /// A scheduler for `seed`, deciding poked scheduling points on the
    /// current Tokio runtime, if there is one.
    #[cfg(test)]
    pub(crate) fn new(seed: u64) -> Arc<Self> {
        Self::with_handle(seed, tokio::runtime::Handle::try_current().ok())
    }

    /// A scheduler for `seed` whose poked scheduling points are decided on
    /// `handle`.
    pub(crate) fn with_handle(seed: u64, handle: Option<tokio::runtime::Handle>) -> Arc<Self> {
        Arc::new(Self {
            handle,
            poke_pending: AtomicBool::new(false),
            state: Mutex::new(TurnState {
                // A stream of its own, apart from any block's entropy.
                rng: seed ^ 0x7375_6c61_7469_6f6e, // "sulation"
                holder: None,
                runnable: BTreeSet::new(),
                urgent: BTreeSet::new(),
                parked: BTreeMap::new(),
                gone: BTreeSet::new(),
                grants: BTreeMap::new(),
                idle: BTreeMap::new(),
                clocks: BTreeMap::new(),
            }),
            on_deadlock: Mutex::new(None),
            deciding: Mutex::new(()),
            again: AtomicBool::new(false),
        })
    }

    /// What to do when the schedule wedges: no holder, nothing
    /// runnable, blocks parked. Set once by the runtime.
    pub(crate) fn set_deadlock_handler(&self, handler: impl Fn() + Send + Sync + 'static) {
        *self.on_deadlock.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(handler));
    }

    /// The seeded draw state: what a checkpoint holds of the scheduler
    /// (spec 16, *What a checkpoint holds*).
    pub(crate) fn rng(&self) -> u64 {
        self.lock().rng
    }

    /// Continue from a checkpoint's draw state (spec 16, *Restoring*, 3),
    /// only when it schedules no Block at all (none enrolled and not yet
    /// gone): only then is its draw state one restore's to set. The check
    /// and the set are one step, so nothing enrols between them. Whether
    /// it was set.
    pub(crate) fn set_rng_if_alone(&self, rng: u64) -> bool {
        let mut state = self.lock();
        if !state.grants.is_empty() {
            return false;
        }
        state.rng = rng;
        true
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TurnState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Pick and grant the next turn if none is held. Returns true when
    /// the schedule is wedged (deadlock).
    fn schedule(state: &mut TurnState) -> bool {
        if state.holder.is_some() {
            return false;
        }
        // Granted in key order, without a draw.
        if let Some(key) = state.urgent.pop_first() {
            state.holder = Some(key.clone());
            if let Some(grant) = state.grants.get(&key) {
                grant.notify_one();
            }
            return false;
        }
        if state.runnable.is_empty() {
            // Quiescent (only mailbox idleness) is not a wedge: a host
            // poke or shutdown will revive it. A pending call with
            // nothing runnable is a dependency cycle.
            return state.parked.values().any(|kind| *kind == ParkKind::Call);
        }
        let pick = (splitmix64(&mut state.rng) as usize) % state.runnable.len();
        let key = state
            .runnable
            .iter()
            .nth(pick)
            .expect("picked within len")
            .clone();
        state.runnable.remove(&key);
        state.holder = Some(key.clone());
        if let Some(grant) = state.grants.get(&key) {
            grant.notify_one();
        }
        false
    }

    /// A scheduling point: decide who runs next (spec 16, *Turns Under
    /// Determinism*, steps 2–5). Decisions are serialized: one requested
    /// while another runs — from another thread, or from inside it (an
    /// evaluation delivering an event wakes its block) — makes the running
    /// one decide again before it lets go, so none is lost.
    fn decide(&self) {
        self.again.store(true, Ordering::SeqCst);
        loop {
            let guard = match self.deciding.try_lock() {
                Ok(guard) => guard,
                Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
                // The decider holding it sees `again` before it lets go.
                Err(std::sync::TryLockError::WouldBlock) => return,
            };
            // A decision asked for from a thread with no Tokio context (a
            // host thread delivering a mailbox event) evaluates waits,
            // whose store reads need one: it runs inside the runtime's.
            let _context = match tokio::runtime::Handle::try_current() {
                Ok(_) => None,
                Err(_) => self.handle.as_ref().map(|handle| handle.enter()),
            };
            let mut wedged = false;
            while self.again.swap(false, Ordering::SeqCst) {
                wedged = self.decide_once();
            }
            drop(guard);
            // Outside the decision: the handler fails in-flight calls,
            // which wakes their callers, which asks for a decision.
            self.after(wedged);
            if !self.again.load(Ordering::SeqCst) {
                return;
            }
        }
    }

    /// One decision. Answers whether the schedule is wedged (deadlock).
    fn decide_once(&self) -> bool {
        // Whether the last pass advanced time by nothing: a second such
        // pass in a row that makes nothing runnable would loop forever.
        let mut stalled = false;
        loop {
            // Step 2: evaluate every idle block's wakes, in key order,
            // outside the state lock (evaluation reads stores and delivers
            // events, which wake blocks). Every scheduling point does this,
            // a run-driven block's yield at each operation included, so the
            // cost is operations × idle waits; each wait keeps its one
            // pending read between evaluations, so an evaluation only polls.
            let idle: Vec<(String, Arc<dyn IdleWakes>)> = {
                let state = self.lock();
                if state.holder.is_some() {
                    return false;
                }
                state
                    .idle
                    .iter()
                    .map(|(key, wakes)| (key.clone(), wakes.clone()))
                    .collect()
            };
            for (key, wakes) in &idle {
                // A management action (a hold's step, serve turn or
                // release) is granted without a draw (spec 16, *Turns
                // Under Determinism*, 6); it is checked before the wakes.
                let urgent = wakes.urgent();
                if urgent || wakes.evaluate() {
                    let mut state = self.lock();
                    if state.idle.remove(key).is_some() {
                        state.parked.remove(key);
                        match urgent {
                            true => state.urgent.insert(key.clone()),
                            false => state.runnable.insert(key.clone()),
                        };
                    }
                }
            }
            // Step 3: the seeded draw (management actions first, drawing
            // nothing).
            let mut state = self.lock();
            if state.holder.is_some() || !state.runnable.is_empty() || !state.urgent.is_empty() {
                return Self::schedule(&mut state);
            }
            // Step 4: nothing can happen but the passage of time.
            let waiting: Vec<Arc<dyn IdleWakes>> = state.idle.values().cloned().collect();
            let clocks: Vec<Arc<VirtualClock>> = state.clocks.values().cloned().collect();
            // Step 5: with no deadline pending, a call-parked block is
            // waiting on a dependency cycle.
            let wedged = Self::schedule(&mut state);
            drop(state);
            let Some(span) = waiting.iter().filter_map(|wakes| wakes.next_span()).min() else {
                return wedged;
            };
            let span = span.max(0);
            if span == 0 {
                if stalled {
                    tracing::error!("a due wake made no block runnable; the schedule is quiet");
                    return wedged;
                }
                stalled = true;
            } else {
                stalled = false;
            }
            // One passage of time for every block, call-parked ones too.
            for clock in &clocks {
                clock.pass_ns(span);
            }
            for wakes in &waiting {
                wakes.fire_due();
            }
        }
    }

    fn after(&self, deadlocked: bool) {
        if deadlocked {
            tracing::error!(
                "deterministic deadlock: no block runnable, none running, some parked — \
                 shutting the assembly down"
            );
            if let Some(handler) = &*self.on_deadlock.lock().unwrap_or_else(|e| e.into_inner()) {
                handler();
            }
        }
    }

    /// Enroll a block in the schedule as runnable, without deciding
    /// anything yet. Called synchronously where blocks are created —
    /// instantiation order, which is deterministic — so the first
    /// scheduling decision never races thread startup.
    pub(crate) fn enroll(&self, key: &str) {
        let mut state = self.lock();
        state
            .grants
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Notify::new()));
        state.runnable.insert(key.to_string());
    }

    /// Enroll a block's virtual clock: every enrolled clock advances
    /// together when virtual time passes (spec 16).
    pub(crate) fn enroll_clock(&self, key: &str, clock: Arc<VirtualClock>) {
        self.lock().clocks.insert(key.to_string(), clock);
    }

    /// Make the first scheduling decision once every initial block is
    /// enrolled. A no-op while a turn is held (a spawner instantiating
    /// children mid-run), so it is always safe to call.
    pub(crate) fn launch(&self) {
        self.decide();
    }

    /// A scheduling point asked for from outside the schedule: live input
    /// (the console, a host socket) may have made an idle block's wait
    /// ready. Readiness is still sampled only by the decision's evaluation,
    /// so a run that takes no live input is unchanged; live input only
    /// revives a quiet schedule (it is outside the determinism claim).
    ///
    /// The decision is spawned onto the runtime, never made on the waking
    /// thread: that thread may have no Tokio context (evaluation polls
    /// store reads, which need one), and a wait that wakes itself on every
    /// poll then costs one yielding task per poll instead of a synchronous
    /// loop in whoever decides. Pokes that arrive while a spawned decision
    /// has not begun merge into it.
    pub(crate) fn poke(self: &Arc<Self>) {
        let Some(handle) = &self.handle else {
            self.decide();
            return;
        };
        if self.poke_pending.swap(true, Ordering::SeqCst) {
            return;
        }
        let turnstile = self.clone();
        handle.spawn(async move {
            turnstile.poke_pending.store(false, Ordering::SeqCst);
            turnstile.decide();
        });
    }

    /// A waker that [`Self::poke`]s this scheduler: what an idle block's
    /// waits are polled with, so their readiness reaches it. It holds the
    /// scheduler weakly.
    pub(crate) fn waker(self: &Arc<Self>) -> std::task::Waker {
        struct Poke(Weak<Turnstile>);
        impl std::task::Wake for Poke {
            fn wake(self: Arc<Self>) {
                if let Some(turnstile) = self.0.upgrade() {
                    turnstile.poke();
                }
            }
        }
        std::task::Waker::from(Arc::new(Poke(Arc::downgrade(self))))
    }

    /// A block thread entering the schedule: wait for the turn its
    /// enrollment earned.
    pub(crate) async fn start(&self, key: &str) {
        self.wait_turn(key).await;
    }

    /// A seeded interleaving point: give the schedule a chance to run
    /// someone else (or pick this block again). Every boundary
    /// operation yields, which is what makes racy interleavings a
    /// function of the seed rather than of who never happened to park.
    pub(crate) async fn yield_now(&self, key: &str) {
        {
            let mut state = self.lock();
            if state.holder.as_deref() == Some(key) {
                state.holder = None;
            }
            state.runnable.insert(key.to_string());
        }
        self.decide();
        self.wait_turn(key).await;
    }

    /// Park: the caller is waiting for an event only a turn-holder can
    /// deliver. Releases the turn and schedules the next block.
    /// `kind` says whether this park is a dependency (a call) or mere
    /// idleness (a mailbox wait) — only the former arms deadlock. An
    /// idle turn-driven block parks with [`Self::park_idle`] instead.
    pub(crate) fn park(&self, key: &str, kind: ParkKind) {
        {
            let mut state = self.lock();
            if state.holder.as_deref() == Some(key) {
                state.holder = None;
            }
            state.runnable.remove(key);
            state.parked.insert(key.to_string(), kind);
        }
        self.decide();
    }

    /// Park an idle turn-driven block on its `wakes` (spec 16): it
    /// becomes runnable only when a scheduling point's evaluation finds
    /// one satisfied. The release is itself a scheduling point, so a wake
    /// already satisfied is found at once.
    pub(crate) fn park_idle(&self, key: &str, wakes: Arc<dyn IdleWakes>) {
        {
            let mut state = self.lock();
            if state.gone.contains(key) {
                return;
            }
            if state.holder.as_deref() == Some(key) {
                state.holder = None;
            }
            state.runnable.remove(key);
            state.parked.insert(key.to_string(), ParkKind::Idle);
            state.idle.insert(key.to_string(), wakes);
        }
        self.decide();
    }

    /// A response to `key`'s pending call arrived: the dependency is
    /// satisfied, so it becomes runnable whatever it was parked on.
    pub(crate) fn wake_response(&self, key: &str) {
        self.wake(key, true);
    }

    /// A mailbox event for `key` arrived (a request, a signal, a
    /// shutdown). It wakes an *idle* block — one parked on its mailbox,
    /// or not parked — but never a block parked on a call: that block
    /// is mid-call and will drain its mailbox when the call returns.
    /// Waking it would grant a turn it cannot use, and, worse, hide the
    /// dependency cycle this is exactly meant to leave wedged.
    pub(crate) fn wake_mailbox(&self, key: &str) {
        self.wake(key, false);
    }

    fn wake(&self, key: &str, response: bool) {
        {
            let mut state = self.lock();
            if state.holder.as_deref() == Some(key) || state.gone.contains(key) {
                return;
            }
            match state.parked.get(key) {
                Some(ParkKind::Call) if !response => return,
                // An idle turn-driven block is made runnable only by an
                // evaluation of its wakes, so its `woke` is fixed at a
                // scheduling point: ask for one.
                Some(ParkKind::Idle) => {}
                _ => {
                    state.parked.remove(key);
                    state.runnable.insert(key.to_string());
                }
            }
        }
        self.decide();
    }

    /// Wait until this block holds the turn (having been made
    /// runnable). The notify is re-checked in a loop: grants store a
    /// permit, so a grant issued before the wait began is not lost.
    pub(crate) async fn wait_turn(&self, key: &str) {
        loop {
            let grant = {
                let state = self.lock();
                if state.holder.as_deref() == Some(key) {
                    return;
                }
                state.grants.get(key).cloned()
            };
            match grant {
                Some(grant) => grant.notified().await,
                None => return, // exited under us (shutdown)
            }
        }
    }

    /// Leave the schedule for good. Later wakes for this key are
    /// ignored: nothing is left to run.
    pub(crate) fn exit(&self, key: &str) {
        {
            let mut state = self.lock();
            if state.holder.as_deref() == Some(key) {
                state.holder = None;
            }
            state.runnable.remove(key);
            state.urgent.remove(key);
            state.parked.remove(key);
            state.idle.remove(key);
            state.clocks.remove(key);
            state.grants.remove(key);
            state.gone.insert(key.to_string());
        }
        self.decide();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Spec 16 (semantics R2-6): a restore's draw state is set only in a
    /// turnstile that schedules nothing, checked and set as one step.
    #[test]
    fn draws_are_rewound_only_when_alone() {
        let turnstile = Turnstile::new(1);
        assert!(turnstile.set_rng_if_alone(42));
        assert_eq!(turnstile.rng(), 42);
        turnstile.enroll("other/b");
        assert!(!turnstile.set_rng_if_alone(7));
        assert_eq!(turnstile.rng(), 42);
    }

    /// Drain a schedule by repeatedly parking the holder: the order
    /// turns are granted is a function of the seed alone.
    fn granted_order(seed: u64, keys: &[&str]) -> Vec<String> {
        let turnstile = Turnstile::new(seed);
        {
            let mut state = turnstile.lock();
            for key in keys {
                state
                    .grants
                    .insert((*key).to_string(), Arc::new(tokio::sync::Notify::new()));
                state.runnable.insert((*key).to_string());
            }
            let wedged = Turnstile::schedule(&mut state);
            assert!(!wedged);
        }
        let mut order = Vec::new();
        loop {
            // Bind outside the loop condition: a while-let scrutinee
            // temporary would hold the mutex guard across `exit`.
            let holder = turnstile.lock().holder.clone();
            let Some(holder) = holder else { break };
            order.push(holder.clone());
            turnstile.exit(&holder);
        }
        order
    }

    #[test]
    fn the_schedule_is_a_function_of_the_seed() {
        let keys = ["a/w1", "a/w2", "a/w3", "a/w4"];
        assert_eq!(granted_order(42, &keys), granted_order(42, &keys));
        // Different seeds explore different interleavings (these two
        // verified distinct; the space is 4! = 24 orders).
        assert_ne!(granted_order(42, &keys), granted_order(1, &keys));
    }

    #[test]
    fn a_wedged_schedule_fires_the_deadlock_handler() {
        let turnstile = Turnstile::new(7);
        let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = fired.clone();
        turnstile.set_deadlock_handler(move || {
            seen.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        {
            let mut state = turnstile.lock();
            state
                .grants
                .insert("a/hermit".to_string(), Arc::new(tokio::sync::Notify::new()));
            state.runnable.insert("a/hermit".to_string());
            Turnstile::schedule(&mut state);
        }
        // A lone call-park with nothing to answer it is a wedge; a
        // mailbox park would be mere idleness and not fire.
        turnstile.park("a/hermit", ParkKind::Call);
        assert!(fired.load(std::sync::atomic::Ordering::SeqCst));
        // A response wake recovers the schedule.
        turnstile.wake_response("a/hermit");
        assert_eq!(turnstile.lock().holder.as_deref(), Some("a/hermit"));
    }

    /// A held block's wake: urgent (a management action) once its flag is
    /// set, never an ordinary wake.
    struct Held(Arc<AtomicBool>);

    impl IdleWakes for Held {
        fn urgent(&self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
        fn evaluate(&self) -> bool {
            false
        }
        fn next_span(&self) -> Option<i64> {
            None
        }
        fn fire_due(&self) {}
    }

    /// Spec 16, *Turns Under Determinism*, 5 and 6: a block a management
    /// action lets go on (a hold's step, serve turn or release) is granted
    /// first and without a draw, so the seeded draws are the same as without
    /// it; and a call parked on a held block, whose serve turn is due, is no
    /// deadlock.
    #[test]
    fn management_actions_draw_nothing_and_holds_wedge_nothing() {
        let turnstile = Turnstile::new(11);
        let fired = Arc::new(AtomicBool::new(false));
        let seen = fired.clone();
        turnstile.set_deadlock_handler(move || seen.store(true, Ordering::SeqCst));
        for key in ["a/caller", "a/held"] {
            turnstile.enroll(key);
        }
        {
            let mut state = turnstile.lock();
            state.runnable.remove("a/caller");
            state.holder = Some("a/caller".to_string());
        }
        let due = Arc::new(AtomicBool::new(false));
        turnstile.park_idle("a/held", Arc::new(Held(due.clone())));
        let rng = turnstile.lock().rng;
        // The caller calls the held block, whose serve turn is now due.
        due.store(true, Ordering::SeqCst);
        turnstile.park("a/caller", ParkKind::Call);
        assert_eq!(turnstile.lock().holder.as_deref(), Some("a/held"));
        assert_eq!(turnstile.lock().rng, rng, "the grant drew");
        assert!(
            !fired.load(Ordering::SeqCst),
            "a hold was taken for a deadlock"
        );
    }

    /// An idle block's wakes: a deadline on its own clock.
    struct Deadline {
        clock: Arc<VirtualClock>,
        at: i64,
    }

    impl IdleWakes for Deadline {
        fn evaluate(&self) -> bool {
            self.clock.peek_ns() >= self.at
        }
        fn next_span(&self) -> Option<i64> {
            Some(self.at - self.clock.peek_ns())
        }
        fn fire_due(&self) {}
    }

    fn enrolled(turnstile: &Turnstile, key: &str) -> Arc<VirtualClock> {
        let clock = Arc::new(VirtualClock::default());
        turnstile.enroll(key);
        turnstile.enroll_clock(key, clock.clone());
        clock
    }

    /// Spec 16, *Turns Under Determinism*, step 4: virtual time stands
    /// still while anything can run, then advances every block's clock by
    /// the smallest span to an idle block's deadline, and that block runs.
    /// A call-parked block with a deadline pending is not a deadlock.
    #[test]
    fn virtual_time_advances_every_clock_only_when_nothing_can_run() {
        let turnstile = Turnstile::new(7);
        let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = fired.clone();
        turnstile.set_deadlock_handler(move || {
            seen.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let caller = enrolled(&turnstile, "a/caller");
        let sleeper = enrolled(&turnstile, "a/sleeper");
        let late = enrolled(&turnstile, "a/late");
        {
            let mut state = turnstile.lock();
            state.runnable.remove("a/caller");
            state.holder = Some("a/caller".to_string());
        }
        // Two idle blocks, 30 ms and 10 ms ahead; the caller still runs.
        for (key, clock, ms) in [("a/late", &late, 30), ("a/sleeper", &sleeper, 10)] {
            turnstile.park_idle(
                key,
                Arc::new(Deadline {
                    clock: clock.clone(),
                    at: ms * 1_000_000,
                }),
            );
        }
        assert_eq!(turnstile.lock().holder.as_deref(), Some("a/caller"));
        assert_eq!(caller.peek_ns(), 0, "time stands still while one can run");
        // The caller parks on a call: only time can make progress.
        turnstile.park("a/caller", ParkKind::Call);
        assert_eq!(turnstile.lock().holder.as_deref(), Some("a/sleeper"));
        for clock in [&caller, &sleeper, &late] {
            assert_eq!(clock.peek_ns(), 10_000_000, "one passage of time");
        }
        assert!(!fired.load(std::sync::atomic::Ordering::SeqCst));
        // The sleeper exits; the late block's deadline is next.
        turnstile.exit("a/sleeper");
        assert_eq!(turnstile.lock().holder.as_deref(), Some("a/late"));
        assert_eq!(caller.peek_ns(), 30_000_000);
        // With no deadline left, the call-parked block is a deadlock.
        turnstile.exit("a/late");
        assert!(fired.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// An idle block's wakes: satisfied once its flag is set.
    struct Flagged(Arc<AtomicBool>);

    impl IdleWakes for Flagged {
        fn evaluate(&self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
        fn next_span(&self) -> Option<i64> {
            None
        }
        fn fire_due(&self) {}
    }

    /// An idle block's wakes whose first evaluation says it has begun and
    /// then waits to be let go; never satisfied.
    struct Stalling {
        entered: std::sync::mpsc::Sender<()>,
        release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl IdleWakes for Stalling {
        fn evaluate(&self) -> bool {
            let release = self.release.lock().unwrap().take();
            if let Some(release) = release {
                self.entered.send(()).unwrap();
                release.recv().unwrap();
            }
            false
        }
        fn next_span(&self) -> Option<i64> {
            None
        }
        fn fire_due(&self) {}
    }

    /// A decision asked for while another is evaluating wakes (from
    /// another thread) is not lost: the running decider decides again
    /// before it lets go, and evaluates the wake that came in meanwhile.
    #[test]
    fn a_decision_asked_for_during_another_is_made() {
        let turnstile = Turnstile::new(7);
        turnstile.enroll("a/0");
        turnstile.enroll("a/1");
        {
            let mut state = turnstile.lock();
            state.runnable.clear();
            state.holder = Some("a/1".to_string());
        }
        let ready = Arc::new(AtomicBool::new(false));
        turnstile.park_idle("a/0", Arc::new(Flagged(ready.clone())));
        let (entered, on_entered) = std::sync::mpsc::channel();
        let (let_go, release) = std::sync::mpsc::channel();
        let deciding = {
            let turnstile = turnstile.clone();
            std::thread::spawn(move || {
                turnstile.park_idle(
                    "a/1",
                    Arc::new(Stalling {
                        entered,
                        release: Mutex::new(Some(release)),
                    }),
                )
            })
        };
        // The decision has evaluated a/0 (not ready) and is inside a/1's.
        on_entered.recv().unwrap();
        ready.store(true, Ordering::SeqCst);
        turnstile.wake_mailbox("a/0");
        assert_eq!(turnstile.lock().holder, None, "asked for, not yet made");
        let_go.send(()).unwrap();
        deciding.join().unwrap();
        assert_eq!(turnstile.lock().holder.as_deref(), Some("a/0"));
    }

    /// Wakes that need a Tokio context to be evaluated (as a store read
    /// does), satisfied once their flag is set.
    struct NeedsRuntime(Arc<AtomicBool>);

    impl IdleWakes for NeedsRuntime {
        fn evaluate(&self) -> bool {
            // Panics on a thread with no Tokio context.
            let _ = tokio::runtime::Handle::current();
            self.0.load(Ordering::SeqCst)
        }
        fn next_span(&self) -> Option<i64> {
            None
        }
        fn fire_due(&self) {}
    }

    /// The scheduler's waker is woken from a plain thread with no runtime
    /// entered (as the stdin pump is): the decision it asks for runs on
    /// the runtime, not on that thread, and grants the woken block.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_poke_from_a_thread_without_a_runtime_decides_on_the_runtime() {
        let turnstile = Turnstile::new(7);
        turnstile.enroll("a/0");
        turnstile.lock().runnable.clear();
        let ready = Arc::new(AtomicBool::new(false));
        turnstile.park_idle("a/0", Arc::new(NeedsRuntime(ready.clone())));
        assert_eq!(turnstile.lock().holder, None);
        let waker = turnstile.waker();
        std::thread::spawn(move || {
            ready.store(true, Ordering::SeqCst);
            waker.wake();
        })
        .join()
        .expect("the waking thread made no decision of its own");
        for _ in 0..500 {
            if turnstile.lock().holder.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        assert_eq!(turnstile.lock().holder.as_deref(), Some("a/0"));
    }

    /// Wakes whose evaluation wakes the scheduler's waker every time, for
    /// its first `LIMIT` evaluations, and is never satisfied.
    struct SelfWaking {
        waker: Mutex<Option<std::task::Waker>>,
        evaluations: std::sync::atomic::AtomicUsize,
    }

    impl SelfWaking {
        const LIMIT: usize = 50;
    }

    impl IdleWakes for SelfWaking {
        fn evaluate(&self) -> bool {
            let n = self.evaluations.fetch_add(1, Ordering::SeqCst) + 1;
            if n < Self::LIMIT {
                if let Some(waker) = &*self.waker.lock().unwrap() {
                    waker.wake_by_ref();
                }
            }
            false
        }
        fn next_span(&self) -> Option<i64> {
            None
        }
        fn fire_due(&self) {}
    }

    /// A wait that wakes itself on every poll does not spin the decider in
    /// a synchronous loop: each wake is a spawned decision that yields, so
    /// the decision that parked the block returns after one evaluation.
    #[tokio::test(flavor = "current_thread")]
    async fn a_self_waking_wait_yields_instead_of_spinning_the_decider() {
        let turnstile = Turnstile::new(7);
        turnstile.enroll("a/0");
        turnstile.lock().runnable.clear();
        let wakes = Arc::new(SelfWaking {
            waker: Mutex::new(Some(turnstile.waker())),
            evaluations: Default::default(),
        });
        turnstile.park_idle("a/0", wakes.clone());
        assert_eq!(wakes.evaluations.load(Ordering::SeqCst), 1);
        // The poked decisions run as tasks, one at a time, yielding.
        for _ in 0..10 * SelfWaking::LIMIT {
            if wakes.evaluations.load(Ordering::SeqCst) >= SelfWaking::LIMIT {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(wakes.evaluations.load(Ordering::SeqCst), SelfWaking::LIMIT);
        assert_eq!(turnstile.lock().holder, None);
    }

    #[test]
    fn a_lone_mailbox_park_is_idle_not_a_deadlock() {
        let turnstile = Turnstile::new(7);
        let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = fired.clone();
        turnstile.set_deadlock_handler(move || {
            seen.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        {
            let mut state = turnstile.lock();
            state
                .grants
                .insert("a/server".to_string(), Arc::new(tokio::sync::Notify::new()));
            state.runnable.insert("a/server".to_string());
            Turnstile::schedule(&mut state);
        }
        // An idle server parked on its mailbox: quiescence, not a wedge.
        turnstile.park("a/server", ParkKind::Mailbox);
        assert!(!fired.load(std::sync::atomic::Ordering::SeqCst));
        // A host poke (a mailbox wake) revives it.
        turnstile.wake_mailbox("a/server");
        assert_eq!(turnstile.lock().holder.as_deref(), Some("a/server"));
    }
}
