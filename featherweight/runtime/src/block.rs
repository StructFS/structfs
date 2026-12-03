//! Block identity, lifecycle state, and the per-block cell.
//!
//! A `BlockCell` is the single shared state record for one block instance:
//! lifecycle state, the server-protocol request queue, response
//! correlation, and shutdown flags. Everything inside the runtime that
//! touches a block — its namespace, its `/iso/` surface, and callers routed
//! to its store — holds the same `Arc<BlockCell>`. Embedders and native
//! blocks see it only through the read-only [`BlockView`].
//!
//! The mailbox (requests, signals, timers, watches, response correlation) lives in
//! `mailbox`; the embedder-facing view in `view`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use structfs_core_store::Value;
use structfs_service::handles::{CancelToken, Gate};
use tokio::sync::oneshot;

mod mailbox;
mod observe;
mod view;

pub(crate) use mailbox::BlockEvent;
pub(crate) use mailbox::EventOrigin;
#[cfg(test)]
pub(crate) use mailbox::ServerRequest;
pub use view::BlockView;

use mailbox::{QueuedEvent, ResponseDelivery};

/// Unique block identifier, assigned by the runtime. Opaque to blocks.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlockId(String);

impl BlockId {
    /// Mint a fresh id: `block-` and a random (v4) uuid.
    pub fn new() -> Self {
        let mut bytes = [0u8; 16];
        rand::RngCore::fill_bytes(&mut rand::rng(), &mut bytes);
        Self(format!("block-{}", crate::determinism::uuid_v4(bytes)))
    }

    /// An id derived from a stable name — the assembly-scoped transcript
    /// key — so identity is a function of the assembly's shape, never of
    /// the run. `iso/self/id` then answers the same string every run,
    /// which the same-seed-same-run claim requires: an id is an input.
    pub fn named(key: &str) -> Self {
        Self(format!("block:{key}"))
    }

    /// The id string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for BlockId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for BlockId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The six lifecycle states from
/// [spec 05](https://github.com/StructFS/structfs/blob/main/isotope/spec/05-lifecycle.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BlockState {
    Created,
    Starting,
    Running,
    Stopping,
    Stopped,
    Failed,
}

/// A failure as the management store reports it (spec 16): `{kind,
/// message}`, the kind a store error's label (`conflict`,
/// `resource_limit`, …) when the run failed with a typed one, else `other`
/// (a trap, say), and the message the run failed with.
pub(crate) fn failure_value(typed: Option<&crate::RuntimeError>, message: &str) -> Value {
    let kind = match typed {
        Some(crate::RuntimeError::Store(error)) => crate::ErrorKind::of(error).label(),
        _ => "other",
    };
    Value::Map(BTreeMap::from([
        ("kind".to_string(), Value::from(kind)),
        ("message".to_string(), Value::from(message)),
    ]))
}

impl BlockState {
    /// Spec string form.
    pub fn as_str(&self) -> &'static str {
        match self {
            BlockState::Created => "created",
            BlockState::Starting => "starting",
            BlockState::Running => "running",
            BlockState::Stopping => "stopping",
            BlockState::Stopped => "stopped",
            BlockState::Failed => "failed",
        }
    }

    /// Whether the block will never process another request.
    pub fn is_terminal(&self) -> bool {
        matches!(self, BlockState::Stopped | BlockState::Failed)
    }
}

/// What happens to the assembly when this block fails
/// ([spec 02](https://github.com/StructFS/structfs/blob/main/isotope/spec/02-assemblies.md)
/// failure modes; restart is out of
/// scope for the strawman).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum FailurePolicy {
    /// Block failure fails the assembly.
    #[default]
    FailFast,
    /// Block failure is contained; its paths return `unavailable`.
    Isolate,
}

/// Shutdown mode
/// ([spec 05](https://github.com/StructFS/structfs/blob/main/isotope/spec/05-lifecycle.md)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ShutdownMode {
    Graceful,
    Immediate,
}

impl ShutdownMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            ShutdownMode::Graceful => "graceful",
            ShutdownMode::Immediate => "immediate",
        }
    }
}

#[derive(Default)]
struct ShutdownFlags {
    requested: bool,
    mode: Option<ShutdownMode>,
    complete: bool,
    exit_code: Option<i64>,
}

struct CellState {
    state: BlockState,
    queue: VecDeque<QueuedEvent>,
    // Ordered maps: under simulation, orphaned callers are woken in token
    // order, which is a function of the run — never of a hasher.
    responses: BTreeMap<u64, oneshot::Sender<ResponseDelivery>>,
    request_cancels: BTreeMap<u64, CancelToken>,
    /// Simulation only: which block parked awaiting each token, so the
    /// response can make it runnable during the responder's turn.
    callers: BTreeMap<u64, String>,
    /// Requests made by a turn of this cell's own instance (spec 16,
    /// *Holds*): while the instance is held, each is owed one serve turn.
    inside: BTreeSet<u64>,
    /// Inside Requests already given their serve turn.
    served: BTreeSet<u64>,
    shutdown: ShutdownFlags,
    interface: Option<Value>,
    last_error: Option<String>,
    /// The typed error a failed run ended with, when it is known.
    last_failure: Option<Arc<crate::RuntimeError>>,
}

/// The single shared state record for one block instance. Runtime-internal:
/// embedders observe it through [`BlockView`].
pub(crate) struct BlockCell {
    /// The block's local name within its assembly.
    pub(crate) name: String,
    /// The block's runtime-assigned identity.
    pub(crate) id: BlockId,
    /// Host-only admission identity; transcript IDs may repeat across runtimes.
    pub(crate) admission_id: BlockId,
    /// Failure policy from the assembly definition.
    pub(crate) failure: FailurePolicy,
    /// Cancelled on immediate shutdown: fails the block's parked reads.
    pub(crate) cancel: CancelToken,
    pub(crate) usage: crate::ExecutionMeter,
    /// Signals, outstanding timers and armed watches share this bounded
    /// instance budget.
    pub(crate) events: Arc<crate::CallBudget>,
    /// Bounds responses retained before callers consume them.
    pub(crate) replies: Arc<crate::CallBudget>,

    state: Mutex<CellState>,
    /// Notified on every state/queue/shutdown change a waiter might watch.
    gate: Gate,
    next_token: AtomicU64,
    started_at: Instant,
    /// Added to the monotonic clock: a restored Block's continues from its
    /// checkpoint's instant.
    monotonic_base: std::sync::atomic::AtomicI64,
    /// Deterministic simulation (spec 12): the schedule this cell's
    /// wakes report to, under the cell's stable key. `None` outside
    /// simulation.
    sim: Option<(String, Arc<crate::turnstile::Turnstile>)>,
    /// The holds on this cell's instance, and its transcript key there
    /// (spec 16, *Holds*). Set once, when the block is registered.
    holds: OnceLock<(Arc<crate::hold::Holds>, String)>,
    /// Observation Requests (spec 16, *Observation*), taken only in
    /// observation turns.
    observations: Mutex<observe::Observations>,
}

/// Admission ceiling for a cell's outbound event queue.
fn event_limits() -> crate::CallLimits {
    crate::CallLimits::default()
        .with_calls(256)
        .with_calls_per_block(256)
        .with_bytes(1024 * 1024)
        .with_bytes_per_block(1024 * 1024)
}

impl BlockCell {
    fn with_id(name: String, failure: FailurePolicy, id: BlockId) -> Self {
        Self {
            name,
            id,
            admission_id: BlockId::new(),
            failure,
            cancel: CancelToken::new(),
            usage: crate::ExecutionMeter::default(),
            replies: crate::CallBudget::shared(crate::CallLimits::default()),
            events: crate::CallBudget::shared(event_limits()),
            state: Mutex::new(CellState {
                state: BlockState::Created,
                queue: VecDeque::new(),
                responses: BTreeMap::new(),
                request_cancels: BTreeMap::new(),
                shutdown: ShutdownFlags::default(),
                interface: None,
                last_error: None,
                last_failure: None,
                callers: BTreeMap::new(),
                inside: BTreeSet::new(),
                served: BTreeSet::new(),
            }),
            gate: Gate::new(),
            next_token: AtomicU64::new(0),
            started_at: Instant::now(),
            monotonic_base: std::sync::atomic::AtomicI64::new(0),
            sim: None,
            holds: OnceLock::new(),
            observations: Mutex::default(),
        }
    }

    /// A cell in `Created` state with a fresh random id.
    #[cfg(test)]
    pub(crate) fn new(name: impl Into<String>, failure: FailurePolicy) -> Self {
        Self::with_id(name.into(), failure, BlockId::new())
    }

    /// A cell whose id derives from its assembly-scoped key, so
    /// identity is stable across runs (see [`BlockId::named`]).
    pub(crate) fn keyed(name: impl Into<String>, failure: FailurePolicy, key: &str) -> Self {
        Self::with_id(name.into(), failure, BlockId::named(key))
    }

    /// Enroll this cell in a deterministic simulation before it is
    /// shared: its wakes then report to the turnstile under `key`.
    pub(crate) fn attach_simulation(
        &mut self,
        key: &str,
        turnstile: Arc<crate::turnstile::Turnstile>,
    ) {
        self.sim = Some((key.to_string(), turnstile));
    }

    /// Whether this cell runs under the deterministic scheduler.
    pub(crate) fn simulated(&self) -> bool {
        self.sim.is_some()
    }

    /// The cell's schedule enrollment, when simulated.
    pub(crate) fn sim(&self) -> Option<&(String, Arc<crate::turnstile::Turnstile>)> {
        self.sim.as_ref()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CellState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Join this cell to its instance's holds, under its transcript key.
    pub(crate) fn attach_holds(&self, holds: Arc<crate::hold::Holds>, key: String) {
        let _ = self.holds.set((holds, key));
    }

    /// The holds on this cell's instance, and its key there.
    pub(crate) fn holds(&self) -> Option<&(Arc<crate::hold::Holds>, String)> {
        self.holds.get()
    }

    /// Park while this cell's instance is held (spec 16: timers and watches
    /// are disarmed until the last hold is released, or a shutdown, which
    /// releases every hold). Immediate shutdown ends the wait `cancelled`.
    pub(crate) async fn wait_released(&self) -> Result<(), structfs_core_store::Error> {
        let Some((holds, _)) = self.holds() else {
            return Ok(());
        };
        self.wait_gate(|| (!holds.held() || self.shutdown_requested()).then_some(()))
            .await
    }

    /// How long this cell's instance has stood still while held, in all.
    pub(crate) fn stood_still(&self) -> std::time::Duration {
        self.holds()
            .map_or(std::time::Duration::ZERO, |(holds, _)| holds.stopped_for())
    }

    /// Wake whoever waits on this cell's gate to re-check (a hold changed).
    pub(crate) fn notify_gate(&self) {
        self.gate.notify();
    }

    /// Park until `check` answers, re-checked whenever the cell (its
    /// mailbox, state, shutdown) or its instance's holds change. Immediate
    /// shutdown ends the wait `cancelled`.
    pub(crate) async fn wait_gate<T>(
        &self,
        check: impl FnMut() -> Option<T>,
    ) -> Result<T, structfs_core_store::Error> {
        self.gate
            .wait_until_cancellable(&self.cancel, check)
            .await
            .map_err(|c| c.into_error("block shutdown (immediate)"))
    }

    // === Lifecycle ===

    /// Current lifecycle state.
    pub(crate) fn state(&self) -> BlockState {
        self.lock().state
    }

    /// Transition state and wake watchers.
    pub(crate) fn set_state(&self, state: BlockState) {
        let orphaned = {
            let mut cell = self.lock();
            cell.state = state;
            if state.is_terminal() {
                // No response will ever come: fail in-flight callers by
                // dropping their senders.
                cell.responses.clear();
                for (_, cancel) in std::mem::take(&mut cell.request_cancels) {
                    cancel.cancel();
                }
                cell.queue.clear();
                cell.inside.clear();
                cell.served.clear();
                std::mem::take(&mut cell.callers)
            } else {
                BTreeMap::new()
            }
        };
        if state.is_terminal() {
            // No observation turn will come either.
            self.close_observations("its run is over");
        }
        self.gate.notify();
        // Simulated callers parked on those responses see the dropped
        // sender only if the schedule runs them again.
        if let Some((_, turnstile)) = &self.sim {
            for caller in orphaned.into_values() {
                turnstile.wake_response(&caller);
            }
        }
    }

    /// Attempt the Created -> Starting transition. Returns true if this
    /// caller won the race and should spawn the driver.
    pub(crate) fn try_begin_start(&self) -> bool {
        let mut cell = self.lock();
        if cell.state == BlockState::Created {
            cell.state = BlockState::Starting;
            true
        } else {
            false
        }
    }

    /// The Starting -> Running transition, when the driver's code begins.
    /// Only a starting block moves: a shutdown requested while it was
    /// starting already moved it to Stopping, which must not be undone.
    pub(crate) fn mark_running(&self) {
        let changed = {
            let mut cell = self.lock();
            let starting = cell.state == BlockState::Starting;
            if starting {
                cell.state = BlockState::Running;
            }
            starting
        };
        if changed {
            self.gate.notify();
        }
    }

    /// Record a failure message for diagnostics.
    pub(crate) fn record_error(&self, message: impl Into<String>) {
        self.lock().last_error = Some(message.into());
    }

    /// Last recorded failure, if any.
    pub(crate) fn last_error(&self) -> Option<String> {
        self.lock().last_error.clone()
    }

    /// Keep the typed error a run is about to fail with; answers the
    /// message it is recorded under ([`Self::record_error`] records it
    /// when the run ends failed).
    pub(crate) fn note_failure(&self, error: crate::RuntimeError) -> String {
        let message = error.to_string();
        self.lock().last_failure = Some(Arc::new(error));
        message
    }

    /// Forget a typed error noted for a run that did not end failed.
    pub(crate) fn clear_failure(&self) {
        self.lock().last_failure = None;
    }

    /// The typed error the run failed with, if known.
    pub(crate) fn last_failure(&self) -> Option<Arc<crate::RuntimeError>> {
        self.lock().last_failure.clone()
    }

    /// Nanoseconds since the cell was created (the block's monotonic
    /// clock), less the time its instance stood still while held (spec
    /// 16, *Time stands still while held*).
    pub(crate) fn monotonic_nanos(&self) -> i64 {
        // One instant for both, so the difference never goes backwards.
        let now = Instant::now();
        let held = self
            .holds()
            .map_or(std::time::Duration::ZERO, |(holds, _)| {
                holds.stopped_for_at(now)
            });
        let elapsed = now
            .saturating_duration_since(self.started_at)
            .saturating_sub(held)
            .as_nanos() as i64;
        elapsed.saturating_add(
            self.monotonic_base
                .load(std::sync::atomic::Ordering::SeqCst),
        )
    }

    /// A restored Block's monotonic clock continues from `ns`, the instant
    /// its checkpoint captured (spec 16, *Time and entropy*): it reads at
    /// least `ns` from now on.
    pub(crate) fn continue_monotonic_from(&self, ns: i64) {
        self.monotonic_base
            .store(0, std::sync::atomic::Ordering::SeqCst);
        let now = self.monotonic_nanos();
        self.monotonic_base.store(
            ns.saturating_sub(now).max(0),
            std::sync::atomic::Ordering::SeqCst,
        );
    }

    // === Shutdown ===

    /// Request shutdown; wakes parked request reads.
    pub(crate) fn request_shutdown(&self, mode: ShutdownMode) {
        self.request_shutdown_if(mode, false);
    }

    /// Request shutdown unless the block is already terminal, checked and
    /// set under one lock, so a block that stops concurrently keeps the
    /// mode it stopped under.
    pub(crate) fn request_shutdown_unless_terminal(&self, mode: ShutdownMode) {
        self.request_shutdown_if(mode, true);
    }

    fn request_shutdown_if(&self, mode: ShutdownMode, unless_terminal: bool) {
        {
            let mut cell = self.lock();
            if unless_terminal && cell.state.is_terminal() {
                return;
            }
            // Cancelled before the request is visible (readers take this
            // lock to see it): a parked read that sees an immediate
            // shutdown requested sees it cancelled too, and fails rather
            // than answering a graceful EOF.
            if mode == ShutdownMode::Immediate {
                self.cancel.cancel();
            }
            cell.shutdown.requested = true;
            cell.shutdown.mode = Some(mode);
            if !cell.state.is_terminal() && cell.state != BlockState::Created {
                cell.state = BlockState::Stopping;
            } else if cell.state == BlockState::Created {
                // Never started: nothing to drain.
                cell.state = BlockState::Stopped;
            }
        }
        self.gate.notify();
        // A shutdown request is a mailbox wake: a simulated block idle
        // on its mailbox must run to observe the null-unblock. A
        // call-parked block is freed instead by its response failing
        // (see `fail_in_flight`).
        if let Some((key, turnstile)) = &self.sim {
            turnstile.wake_mailbox(key);
        }
    }

    /// Whether shutdown has been requested.
    pub(crate) fn shutdown_requested(&self) -> bool {
        self.lock().shutdown.requested
    }

    /// The shutdown mode, if requested.
    pub(crate) fn shutdown_mode(&self) -> Option<ShutdownMode> {
        self.lock().shutdown.mode
    }

    /// Block signals its shutdown is complete, with an exit code.
    pub(crate) fn mark_shutdown_complete(&self, code: i64) {
        {
            let mut cell = self.lock();
            cell.shutdown.complete = true;
            cell.shutdown.exit_code = Some(code);
        }
        self.gate.notify();
    }

    /// Whether the block signalled shutdown completion.
    pub(crate) fn shutdown_complete(&self) -> bool {
        self.lock().shutdown.complete
    }

    /// The block's exit code: what it declared via `shutdown/complete`,
    /// defaulting to 0 for a clean stop and 1 for failure.
    pub(crate) fn exit_code(&self) -> i64 {
        let cell = self.lock();
        match cell.shutdown.exit_code {
            Some(code) => code,
            None if cell.state == BlockState::Failed => 1,
            None => 0,
        }
    }

    /// Why a failed run failed, `{kind, message}` ([`failure_value`]);
    /// `None` unless the cell is `failed`.
    pub(crate) fn failure(&self) -> Option<Value> {
        if self.state() != BlockState::Failed {
            return None;
        }
        let message = self.last_error()?;
        Some(failure_value(self.last_failure().as_deref(), &message))
    }

    /// Terminal-status envelope: `{name, state, code}`.
    pub(crate) fn status_value(&self) -> Value {
        Value::Map(BTreeMap::from([
            ("name".to_string(), Value::String(self.name.clone())),
            ("state".to_string(), Value::from(self.state().as_str())),
            ("code".to_string(), Value::Integer(self.exit_code())),
        ]))
    }

    /// Park until a shutdown (of either mode) is requested of this cell.
    pub(crate) async fn wait_shutdown_requested(&self) {
        self.gate
            .wait_until(|| self.lock().shutdown.requested.then_some(()))
            .await
    }

    /// Park until this cell reaches a terminal state.
    pub(crate) async fn wait_terminal(&self) {
        self.gate
            .wait_until(|| self.lock().state.is_terminal().then_some(()))
            .await
    }

    // === Interface declaration ===

    /// Store the block's runtime interface declaration
    /// (`/iso/self/interface`).
    pub(crate) fn set_interface(&self, interface: Value) {
        self.lock().interface = Some(interface);
    }

    /// The declared interface, if any.
    pub(crate) fn interface(&self) -> Option<Value> {
        self.lock().interface.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn graceful_shutdown_unblocks_with_none() {
        let cell = Arc::new(BlockCell::new("test", FailurePolicy::FailFast));
        let server = {
            let cell = cell.clone();
            tokio::spawn(async move { cell.next_event().await })
        };
        tokio::task::yield_now().await;
        cell.request_shutdown(ShutdownMode::Graceful);
        assert!(server.await.unwrap().unwrap().is_none());
        assert_eq!(cell.shutdown_mode(), Some(ShutdownMode::Graceful));
    }

    #[tokio::test]
    async fn immediate_shutdown_cancels_parked_read() {
        let cell = Arc::new(BlockCell::new("test", FailurePolicy::FailFast));
        cell.set_state(BlockState::Running);
        let server = {
            let cell = cell.clone();
            tokio::spawn(async move { cell.next_event().await })
        };
        tokio::task::yield_now().await;
        cell.request_shutdown(ShutdownMode::Immediate);
        let result = server.await.unwrap();
        // Parked read fails on immediate shutdown (cancellation).
        assert!(result.is_err() || result.unwrap().is_none());
    }

    #[test]
    fn exit_codes() {
        let cell = BlockCell::new("test", FailurePolicy::FailFast);
        assert_eq!(cell.exit_code(), 0);
        cell.mark_shutdown_complete(3);
        cell.set_state(BlockState::Stopped);
        assert_eq!(cell.exit_code(), 3);

        let failed = BlockCell::new("bad", FailurePolicy::FailFast);
        failed.set_state(BlockState::Failed);
        assert_eq!(failed.exit_code(), 1);

        match failed.status_value() {
            Value::Map(map) => {
                assert_eq!(map.get("state"), Some(&Value::from("failed")));
                assert_eq!(map.get("code"), Some(&Value::Integer(1)));
            }
            _ => panic!("expected map"),
        }
    }

    #[test]
    fn a_shutdown_requested_while_starting_is_not_undone_by_running() {
        let cell = BlockCell::new("slow", FailurePolicy::FailFast);
        assert!(cell.try_begin_start());
        cell.request_shutdown(ShutdownMode::Graceful);
        assert_eq!(cell.state(), BlockState::Stopping);
        cell.mark_running();
        assert_eq!(cell.state(), BlockState::Stopping);

        let normal = BlockCell::new("fast", FailurePolicy::FailFast);
        assert!(normal.try_begin_start());
        normal.mark_running();
        assert_eq!(normal.state(), BlockState::Running);
    }

    #[test]
    fn shutdown_of_created_block_stops_directly() {
        let cell = BlockCell::new("idle", FailurePolicy::Isolate);
        cell.request_shutdown(ShutdownMode::Graceful);
        assert_eq!(cell.state(), BlockState::Stopped);
    }

    #[test]
    fn ids_states_and_modes_have_stable_spellings() {
        let id = BlockId::named("demo/kv");
        assert_eq!(id.to_string(), "block:demo/kv");
        assert!(BlockId::default().as_str().starts_with("block-"));
        assert_ne!(BlockId::new(), BlockId::new());
        let states = [
            (BlockState::Created, "created", false),
            (BlockState::Starting, "starting", false),
            (BlockState::Running, "running", false),
            (BlockState::Stopping, "stopping", false),
            (BlockState::Stopped, "stopped", true),
            (BlockState::Failed, "failed", true),
        ];
        for (state, name, terminal) in states {
            assert_eq!(state.as_str(), name);
            assert_eq!(state.is_terminal(), terminal);
        }
        assert_eq!(ShutdownMode::Graceful.as_str(), "graceful");
        assert_eq!(ShutdownMode::Immediate.as_str(), "immediate");
        assert_eq!(FailurePolicy::default(), FailurePolicy::FailFast);
    }

    #[test]
    fn start_is_won_once_and_errors_are_recorded() {
        let cell = BlockCell::new("once", FailurePolicy::FailFast);
        assert!(cell.try_begin_start());
        assert!(!cell.try_begin_start());
        assert_eq!(cell.last_error(), None);
        cell.record_error("boom");
        assert_eq!(cell.last_error().as_deref(), Some("boom"));
        let first = cell.monotonic_nanos();
        let second = cell.monotonic_nanos();
        assert!(second >= first, "{first} then {second}");
        assert!(!cell.simulated() && cell.sim().is_none());
    }

    /// A failure's `{kind, message}`: a typed store error's label, else
    /// `other`; only a failed cell reports one.
    #[test]
    fn a_failure_reads_as_kind_and_message() {
        let conflict = crate::RuntimeError::Store(structfs_core_store::Error::conflict("no"));
        let value = failure_value(Some(&conflict), "store error: conflict: no");
        assert_eq!(
            value.get(&structfs_core_store::path!("kind")),
            Some(&Value::from("conflict"))
        );
        assert_eq!(
            value.get(&structfs_core_store::path!("message")),
            Some(&Value::from("store error: conflict: no"))
        );
        let trap = crate::RuntimeError::wasm("turn", "unreachable");
        for typed in [Some(&trap), None] {
            assert_eq!(
                failure_value(typed, "x").get(&structfs_core_store::path!("kind")),
                Some(&Value::from("other"))
            );
        }
        let cell = BlockCell::new("bad", FailurePolicy::FailFast);
        cell.note_failure(conflict);
        cell.record_error("store error: conflict: no");
        assert_eq!(cell.failure(), None);
        cell.set_state(BlockState::Failed);
        assert_eq!(
            cell.failure()
                .unwrap()
                .get(&structfs_core_store::path!("kind")),
            Some(&Value::from("conflict"))
        );
    }
}
