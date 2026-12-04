//! Block startup and execution: lazy start, the block's whole run (turn,
//! transcript, namespace, driver), and recording the outcome.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use structfs_core_store::{Format, Path, Value};

use super::loader::WasmBlockDriver;
use super::RtCtx;
use crate::block::{BlockCell, BlockState, ShutdownMode};
use crate::error::{Result, RuntimeError};
use crate::iso::{IsoConfig, IsoSurface};
use crate::namespace::{HostStore, Namespace, SessionWitness, WiringTable};
use crate::native::NativeBlockFactory;
use crate::spawn::SpawnProtocol;
use crate::stdio::{HostStdio, NullStdio, Stdio};
use crate::transcript::{BlockTranscript, TranscriptMode};

/// How a block's code is executed.
pub(crate) enum Driver {
    /// A native Rust block from the builtin registry.
    Native(Arc<dyn NativeBlockFactory>),
    /// A wasm artifact, with its declared serialization format.
    Wasm(Arc<dyn WasmBlockDriver>, Format),
}

/// Everything the runtime knows about one startable block.
pub(crate) struct BlockRuntime {
    pub(crate) cell: Arc<BlockCell>,
    pub(super) driver: Driver,
    pub(super) wiring: Arc<WiringTable>,
    pub(super) provider_owner: structfs_service::OwnerHandle,
    /// Sibling cells in the same assembly, for fail-fast propagation.
    pub(super) siblings: Vec<Arc<BlockCell>>,
    pub(super) env: Arc<BTreeMap<String, String>>,
    pub(super) args: Arc<Vec<String>>,
    pub(super) stdio_kind: String,
    pub(super) spawn: bool,
    pub(super) base_dir: std::path::PathBuf,
    /// Where this block's `iso/proc` spawns are registered: its assembly's
    /// list, so the assembly's shutdown deadline covers them.
    pub(super) spawned: super::instance::SpawnedChildren,
    /// Assembly-scoped transcript identity (spec 12): `root/block`,
    /// `root/nested/block`, with `#n` appended when a key recurs across
    /// instantiations (the same definition spawned twice). Unlike
    /// `cell.id` it is stable across runs, which is what lets a
    /// recording made today replay tomorrow.
    pub(super) transcript_key: String,
    /// A restored Block's checkpoint state (spec 16, *Restoring*).
    pub(super) restore: Option<crate::namespace::RestoreOf>,
    pub(super) task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl RtCtx {
    fn stdio_for(&self, block: &BlockRuntime) -> Arc<dyn Stdio> {
        if let Some(stdio) = (self.stdio_provider)(&block.cell.name) {
            return stdio;
        }
        if block.stdio_kind == "host" {
            Arc::new(HostStdio)
        } else {
            Arc::new(NullStdio)
        }
    }

    /// Open the block's transcript store (spec 12). The provider is
    /// synchronous and runs here, so a missing store fails the start; the
    /// transcript's contents are loaded asynchronously by the block's task.
    fn transcript_source(&self, block: &BlockRuntime) -> Result<Option<TranscriptSource>> {
        let key = &block.transcript_key;
        // A restored Block named in its restore's `replay` continues in
        // replay from its checkpoint's cursor, to its `until` or the
        // transcript's end (spec 16, *Restoring*).
        if let Some((plan, state)) = &block.restore {
            if let Some(replay) = plan.replay.get(crate::checkpoint::base_key(key)) {
                return Ok(Some(TranscriptSource::ReplayFrom(
                    replay.transcript.clone(),
                    state.cursor.unwrap_or(0),
                    replay.until.clone(),
                    state.instance,
                )));
            }
        }
        let opened = match &self.transcript_mode {
            TranscriptMode::Off => return Ok(None),
            TranscriptMode::Record(provider) => provider(key)
                .map(TranscriptSource::Record)
                .map_err(|e| format!("transcript store for block '{key}': {e}")),
            TranscriptMode::Replay(provider) => provider(key)
                .map(TranscriptSource::Replay)
                .map_err(|e| format!("transcript for block '{key}': {e}")),
            TranscriptMode::Seek { provider, to } => provider(key)
                .map(|store| TranscriptSource::Seek(store, to(key), false))
                .map_err(|e| format!("seek transcript for block '{key}': {e}")),
            TranscriptMode::SeekStamp {
                provider,
                target,
                unit,
                stamp,
                pause,
                to,
            } => {
                // The other Blocks of a pausing seek's held instance round
                // their horizons up to their next boundary (spec 16).
                let round = *pause
                    && block
                        .cell
                        .holds()
                        .is_some_and(|(holds, _)| holds.contains(target) && holds.can_hold());
                provider(key)
                    .map(|store| match key == target {
                        true => TranscriptSource::SeekStamp(
                            store,
                            crate::transcript::UnitPoint {
                                unit: unit.clone(),
                                at: *stamp,
                            },
                            *pause,
                        ),
                        false => TranscriptSource::Seek(store, to(key), round),
                    })
                    .map_err(|e| format!("seek transcript for block '{key}': {e}"))
            }
        };
        opened.map(Some).map_err(RuntimeError::Assembly)
    }

    /// Start a block if it's still in `Created` (lazy startup).
    pub(crate) fn ensure_started(self: &Arc<Self>, cell: &Arc<BlockCell>) -> Result<()> {
        if !cell.try_begin_start() {
            return Ok(());
        }
        // A Block that fails before its driver runs is ended in its
        // instance's holds too: it reads `failed`, and a step queued for it,
        // or one asked later, is refused rather than left untaken.
        let failed_to_start = |error: RuntimeError| {
            cell.set_state(BlockState::Failed);
            if let Some((holds, key)) = cell.holds() {
                let message = error.to_string();
                holds.ended(
                    key,
                    Some(crate::block::failure_value(Some(&error), &message)),
                );
            }
            error
        };
        let Some(block) = self.lock_blocks().get(&cell.id).cloned() else {
            return Err(failed_to_start(RuntimeError::assembly(format!(
                "no driver registered for block '{}'",
                cell.name
            ))));
        };
        let transcript = match self.transcript_source(&block) {
            Ok(source) => source,
            Err(error) => return Err(failed_to_start(error)),
        };

        let proc = block.spawn.then(|| {
            SpawnProtocol::store(
                self.runtime.clone(),
                block.base_dir.clone(),
                self.handle.clone(),
                Some(block.wiring.clone()),
                Some(block.spawned.clone()),
            )
        });
        // The session log (spec 12) witnesses every mode — live,
        // recording, and replay — under the block's stable key.
        let session = self.session.clone().map(|log| SessionWitness {
            log,
            block: block.transcript_key.clone(),
        });
        // Observation turns are witnessed apart (spec 16).
        let observations = self.observations.clone().map(|log| SessionWitness {
            log,
            block: block.transcript_key.clone(),
        });
        let iso = IsoConfig {
            cell: block.cell.clone(),
            log: self.log.clone(),
            stdio: self.stdio_for(&block),
            env: block.env.clone(),
            args: block.args.clone(),
            proc,
            handle: self.handle.clone(),
            // Determinism (spec 12) is the orthogonal feature: it decides
            // how the iso surface sources time and entropy, whether or not
            // a transcript is being kept. Streams derive from the
            // transcript key, not the bare name: identity that is stable
            // across runs and unique across the assembly tree.
            sources: self.determinism.sources_for(&block.transcript_key),
            capabilities: block.wiring.prefixes().map(Path::to_string).collect(),
            calls: self.call_budget.clone(),
            execution: self.execution_scope(),
            turns: match &block.driver {
                Driver::Wasm(driver, _) => driver
                    .turn_unit()
                    .map(|unit| Arc::new(crate::turn::Turns::new(unit))),
                Driver::Native(_) => None,
            },
        };

        // Time stands still while the instance is held (spec 16): its holds
        // keep the scheduler's passages of time off this Block's clock.
        if let (Some((holds, key)), Some(clock)) = (block.cell.holds(), iso.sources.shared_clock())
        {
            holds.attach_clock(&clock);
            // Its `time` unit, for breakpoints (spec 16).
            holds.attach_block_clock(key, &clock);
        }
        let sim_key = block.transcript_key.clone();
        // Enroll before the task exists: the schedule's view of who is
        // runnable follows instantiation order, never task-start races.
        if let Some(turnstile) = &self.turnstile {
            turnstile.enroll(&sim_key);
            // Virtual time passes for every block at once (spec 16).
            if let Some(clock) = iso.sources.shared_clock() {
                turnstile.enroll_clock(&sim_key, clock);
            }
        }
        let identity = self.turnstile.as_ref().map(|_| sim_key.clone());
        let run = run_block(
            self.clone(),
            block.clone(),
            iso,
            transcript,
            (session, observations),
        );
        // The task is spawned while the task mutex is held (the guard is
        // bound first: an assignment evaluates its right-hand side before
        // its place), so shutdown can never observe a started block
        // without its handle.
        let mut task = block.task.lock().unwrap_or_else(|e| e.into_inner());
        *task = Some(
            self.handle
                .spawn(crate::turnstile::scope_block(identity, run)),
        );
        drop(task);
        // A concurrent deregistration (a dropped instance, a rolled-back
        // instantiation) may have removed the block between our lookup and
        // the store above, and so taken no handle. Whoever takes the handle
        // owns its join: here, the cleanup supervisor. (If the deregistration
        // took it first, the take below finds nothing.)
        if !self.lock_blocks().contains_key(&cell.id) {
            let orphaned = block.task.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(task) = orphaned {
                self.supervise_joins("a block started while its assembly was dropped", vec![task]);
            }
        }
        Ok(())
    }
}

/// A block's session-log witness and its observation-log witness.
type Witnesses = (Option<SessionWitness>, Option<SessionWitness>);

/// A transcript store opened for one block, awaiting its load.
enum TranscriptSource {
    Record(HostStore),
    Replay(HostStore),
    /// A seek by operation count, and whether its horizon rounds up to the
    /// Block's next boundary (another Block of a pausing seek's instance).
    Seek(HostStore, Option<u64>, bool),
    /// A seek to a unit's target: its point, and whether it pauses there.
    SeekStamp(HostStore, crate::transcript::UnitPoint, bool),
    /// A restored Block's replay from its checkpoint's cursor: the
    /// operations before it are its restored state's, not replayed. With
    /// an `until`, it hands off live there.
    /// The transcript, the checkpoint's cursor, its `until`, and the
    /// instance the checkpoint was taken of (whose writes by handle in the
    /// prefix are the Block's own, spec 16 *Sinks*).
    ReplayFrom(
        HostStore,
        u64,
        Option<crate::checkpoint::Until>,
        Option<u64>,
    ),
}

impl TranscriptSource {
    /// Load the transcript. A seek's prefix must be reconstructible for the
    /// handoff to be sound: effects into wired peers were suppressed during
    /// replay, and a live world missing the block's own effects is refused
    /// loudly rather than handed a confused block. The profile also says
    /// how far to fast-forward seeded sources.
    async fn open(
        self,
        key: &str,
        sources: &crate::determinism::IsoSources,
        wiring: &WiringTable,
        effect_payloads: bool,
    ) -> std::result::Result<BlockTranscript, String> {
        // A replayed Block's clock is the transcript's: the scheduler's
        // passages of time skip it until a seek hands off (spec 16, *Clock
        // records*), so the fast-forward is the whole of its prefix's time.
        if !matches!(self, TranscriptSource::Record(_)) {
            sources.hold_passage(true);
        }
        match self {
            TranscriptSource::Record(store) => {
                Ok(BlockTranscript::recording(store, effect_payloads))
            }
            TranscriptSource::Replay(store) => BlockTranscript::replaying(store)
                .await
                .map_err(|e| format!("transcript for block '{key}': {e}")),
            // Its seeded sources are fast-forwarded past an operation
            // horizon's prefix once the checkpoint's are in
            // (`Namespace::restore`); a stamp's, at the landing.
            // An operation horizon's prefix is judged here, as the
            // recording instance's operations, as a landing's is.
            TranscriptSource::ReplayFrom(store, cursor, until, instance) => {
                crate::hold::judging_replay_async(
                    instance,
                    BlockTranscript::replaying_from(store, cursor, until, |at| {
                        wiring.replay_safe(at)
                    }),
                )
                .await
                .map_err(|e| format!("transcript for block '{key}': {e}"))
            }
            TranscriptSource::Seek(store, to, round) => {
                let seeking = match round {
                    true => BlockTranscript::seeking_to_boundary(store, to).await,
                    false => BlockTranscript::seeking(store, to).await,
                };
                let transcript =
                    seeking.map_err(|e| format!("seek transcript for block '{key}': {e}"))?;
                let profile = transcript.preamble_profile(|at| wiring.replay_safe(at));

                if let Some((index, at)) = &profile.peer_write {
                    return Err(format!(
                        "cannot seek block '{key}' past entry {index}: the prefix writes \
                         to '{at}', an effect the live world will not hold — seek \
                         before it, or replay the whole run"
                    ));
                }
                sources.fast_forward(profile.entropy_words, profile.clock_ticks);
                Ok(transcript)
            }
            // Where the prefix ends is found online: the same soundness
            // check and fast-forward happen at the landing
            // (`Namespace::land`).
            TranscriptSource::SeekStamp(store, stamp, pause) => {
                BlockTranscript::seeking_stamp(store, stamp, pause)
                    .await
                    .map_err(|e| format!("seek transcript for block '{key}': {e}"))
            }
        }
    }
}

/// One block's whole run: wait for a turn (under simulation), load its
/// transcript, build its namespace, drive its code, and record the outcome.
async fn run_block(
    ctx: Arc<RtCtx>,
    block: Arc<BlockRuntime>,
    iso: IsoConfig,
    transcript: Option<TranscriptSource>,
    session: Witnesses,
) {
    // Armed before the first await: however the run ends — returning,
    // panicking, or the task being dropped mid-wait — the block leaves the
    // schedule and its outcome is recorded. A block that ended still
    // enrolled would hold (or be granted) the turn forever.
    let mut guard = RunGuard {
        block: block.clone(),
        sim: ctx
            .turnstile
            .clone()
            .map(|turnstile| (turnstile, block.transcript_key.clone())),
        outcome: None,
    };
    if let Some((turnstile, key)) = &guard.sim {
        turnstile.start(key).await;
    }
    guard.outcome = Some(drive(&ctx, &block, iso, transcript, session).await);
}

async fn drive(
    ctx: &Arc<RtCtx>,
    block: &Arc<BlockRuntime>,
    iso: IsoConfig,
    transcript: Option<TranscriptSource>,
    session: Witnesses,
) -> std::result::Result<(), String> {
    let mut transcript = match transcript {
        Some(source) => Some(
            source
                .open(
                    &block.transcript_key,
                    &iso.sources,
                    &block.wiring,
                    ctx.effect_payloads,
                )
                .await?,
        ),
        None => None,
    };
    if let Some(transcript) = &mut transcript {
        check_replay_key(block, transcript).await?;
        if let (Some(point), None) = (transcript.stamp_horizon(), &iso.turns) {
            return Err(structfs_core_store::Error::conflict(format!(
                "cannot seek block '{}' to {}: it is not turn-driven",
                block.transcript_key,
                point.describe()
            ))
            .to_string());
        }
    }
    let unconsumed = transcript.as_ref().and_then(BlockTranscript::unconsumed);
    let divergence = transcript.as_ref().and_then(BlockTranscript::divergence);
    let tail = transcript.as_ref().and_then(BlockTranscript::tail);
    let mut outcome = run_namespace(ctx, block, iso, transcript, session).await;
    // A recording ends with its run: the repeat line it still holds (spec
    // 12, *Repeated Operations*) is written now, and a recording that
    // cannot be finished fails the run, as a failed append fails its
    // operation.
    if let Some(tail) = tail {
        if let Err(error) = tail.finish().await {
            if outcome.is_ok() {
                outcome = Err(format!(
                    "transcript for block '{}': {error}",
                    block.transcript_key
                ));
            }
        }
    }
    // A replay that left its transcript failed, whatever the block made of
    // the error its operation returned — a block that swallowed it and
    // finished must not pass for a reproduction (spec 12).
    if let Some(diverged) = divergence {
        if let Some(message) = diverged.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            // A run that already failed with the divergence (typed, from
            // its driver) keeps that failure.
            if matches!(&outcome, Err(failed) if failed.contains(&message)) {
                return outcome;
            }
            // Otherwise — a block that swallowed the divergence, a native
            // block — the run fails with it typed, as a turn-driven
            // block's driver fails: the same `conflict`, the same message.
            return Err(block.cell.note_failure(RuntimeError::Store(
                structfs_core_store::Error::conflict(message),
            )));
        }
    }
    // A replay that ends on its own short of its transcript did not
    // reproduce the recorded run (spec 12): that is a failure, not a
    // warning. A replayed block the runtime stopped (its assembly shut
    // down once the public block finished, say) may legitimately end
    // early.
    match (outcome, unconsumed) {
        (Ok(()), Some(left)) => {
            let left = left.load(std::sync::atomic::Ordering::SeqCst);
            if left > 0 && !block.cell.shutdown_requested() {
                return Err(format!(
                    "the replay ended with {left} transcript entries unconsumed: the \
                     replayed run stopped short of the recorded one"
                ));
            }
            Ok(())
        }
        (outcome, _) => outcome,
    }
}

/// The replay key (spec 16, *The replay key*), before the Block starts: a
/// recording opens with the compat record of the key its artifact's
/// manifest declares; a replay or seek whose transcript's key differs from
/// the artifact's — a key on one side only included — is refused
/// ([`RuntimeError::ReplayKeyMismatch`]), so no operation is answered.
async fn check_replay_key(
    block: &BlockRuntime,
    transcript: &mut BlockTranscript,
) -> std::result::Result<(), String> {
    let (declared, units) = match &block.driver {
        Driver::Wasm(driver, _) => {
            let manifest = driver.manifest().map_err(|e| e.to_string())?;
            (
                crate::turn::manifest_replay_key(&manifest)?,
                crate::turn::manifest_units(&manifest)?,
            )
        }
        Driver::Native(_) => (None, None),
    };
    if transcript.is_replaying() {
        let recorded = transcript.replay_key().map(str::to_string);
        if recorded != declared {
            // Typed all the way to the host (`BlockView::last_failure`).
            return Err(block
                .cell
                .note_failure(RuntimeError::ReplayKeyMismatch { recorded, declared }));
        }
        // The unit declaration is checked with it (spec 16, *The replay
        // key*): one unit matches any artifact that declares one.
        let recorded = transcript.units().map(<[String]>::to_vec);
        if recorded != units {
            return Err(block.cell.note_failure(RuntimeError::UnitsMismatch {
                recorded,
                declared: units,
            }));
        }
    } else {
        transcript
            .record_compat(declared.as_deref(), units.as_deref())
            .await
            .map_err(|e| format!("transcript for block '{}': {e}", block.transcript_key))?;
    }
    Ok(())
}

/// Build the block's namespace over `transcript` and drive its code.
async fn run_namespace(
    ctx: &Arc<RtCtx>,
    block: &Arc<BlockRuntime>,
    iso: IsoConfig,
    transcript: Option<BlockTranscript>,
    session: Witnesses,
) -> std::result::Result<(), String> {
    let (session, observations) = session;
    let mut namespace = Namespace::new(
        ctx.clone(),
        Arc::new(IsoSurface::new(iso)),
        block.wiring.clone(),
        block.provider_owner.clone(),
        block.cell.clone(),
        transcript,
        session,
    );
    namespace.set_observation_log(observations);
    if let Some(restore) = &block.restore {
        namespace.set_plan(restore.clone());
    }
    // Spec 05 ties Running to "begins reading requests", but an
    // interactive or client-only block may never read them; the
    // strawman marks Running when the driver's code starts — unless a
    // shutdown requested during Starting already moved it to Stopping.
    block.cell.mark_running();

    let _watch = ctx.execution_scope().map(|scope| {
        let cell = block.cell.clone();
        crate::execution::Watch(tokio::spawn(async move {
            scope.ended().await;
            cell.request_shutdown(ShutdownMode::Immediate);
        }))
    });
    // A run-driven Block's operations know their caller, as a turn's do: a
    // Request it makes of a Block of its own instance that is stopped is
    // owed a serve turn (spec 16, *Holds*).
    let run_driven = match &block.driver {
        Driver::Native(_) => true,
        Driver::Wasm(driver, _) => driver.turn_unit().is_none(),
    };
    let run = run_driver(ctx, block, namespace);
    match block.cell.holds().cloned().filter(|_| run_driven) {
        Some((holds, key)) => crate::hold::in_turn_of(holds, key, run).await,
        None => run.await,
    }
}

/// Run the Block's driver over its namespace.
async fn run_driver(
    ctx: &Arc<RtCtx>,
    block: &Arc<BlockRuntime>,
    mut namespace: Namespace,
) -> std::result::Result<(), String> {
    match &block.driver {
        Driver::Native(factory) => {
            let factory = factory.clone();
            crate::turnstile::blocking(move || {
                let mut native = factory.create();
                native.run(&mut namespace).map_err(|e| e.to_string())
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()))
        }
        Driver::Wasm(driver, format) => driver
            .clone()
            .execute(crate::DriverContext {
                id: block.cell.id.clone(),
                namespace,
                format: format.clone(),
                metering: ctx.metering.clone(),
                cancel: block.cell.cancel.clone(),
                execution: ctx.execution_scope(),
                calls: ctx.call_budget.clone(),
                usage: block.cell.usage.clone(),
            })
            .await
            .map_err(|e| block.cell.note_failure(e))
            .map(|code| {
                // Spec 11: run's return value is the exit code, unless the
                // block already declared one via shutdown/complete.
                if code != 0 && !block.cell.shutdown_complete() {
                    block.cell.mark_shutdown_complete(code as i64);
                }
            }),
    }
}

/// Ends a block's run exactly once: leaves the deterministic schedule (so
/// the turn passes on and later wakes are ignored), then records the
/// outcome — `None` means the driver panicked or its task was dropped.
struct RunGuard {
    block: Arc<BlockRuntime>,
    sim: Option<(Arc<crate::turnstile::Turnstile>, String)>,
    outcome: Option<std::result::Result<(), String>>,
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        if let Some((turnstile, key)) = &self.sim {
            turnstile.exit(key);
        }
        let outcome = self
            .outcome
            .take()
            .unwrap_or_else(|| Err("driver task aborted or panicked".into()));
        // What the block held in its own instances goes with its run (a
        // stopped server frees its published host ports at once, not when
        // the assembly is dropped).
        self.block.wiring.stopped();
        let failed = failure(&self.block, &outcome);
        // Its run is over: a step queued for it, or its stop hold, goes
        // with it (spec 16, *Holds*); a failure is reported with it.
        if let Some((holds, key)) = self.block.cell.holds() {
            holds.ended(key, failed.as_ref().map(error_value));
        }
        finalize(&self.block, outcome, failed.is_some());
    }
}

/// Why a finished driver run failed: its typed error, when the run failed
/// with the one noted on the way, and its message. `None` for a run that
/// ended well, or one whose error was intentional termination: a Block
/// whose shutdown was requested, or that ended at its gate because its
/// held instance was shut down (spec 16), whatever order it learned of the
/// shutdown in.
fn failure(
    block: &BlockRuntime,
    result: &std::result::Result<(), String>,
) -> Option<(Option<Arc<crate::RuntimeError>>, String)> {
    let message = result.as_ref().err()?;
    let noted = block.cell.last_failure();
    // Ended at its gate because its held instance was shut down: judged on
    // the error noted, whatever message the run ended with.
    let ended_held = noted.as_deref().is_some_and(crate::hold::is_ended_held);
    if block.cell.shutdown_requested() || ended_held {
        return None;
    }
    // A typed error noted on the way stands as the failure's only if the
    // run failed with it (a later divergence, say, replaces it).
    let typed = noted.filter(|error| *message == error.to_string());
    Some((typed, message.clone()))
}

fn error_value((typed, message): &(Option<Arc<crate::RuntimeError>>, String)) -> Value {
    crate::block::failure_value(typed.as_deref(), message)
}

/// Record a finished driver run on the cell and apply the failure policy;
/// `failed` is what [`failure`] found.
fn finalize(block: &BlockRuntime, result: std::result::Result<(), String>, failed: bool) {
    block.cell.usage.finish();
    let typed = block.cell.last_failure();
    if !matches!((&result, &typed), (Err(message), Some(error)) if *message == error.to_string()) {
        block.cell.clear_failure();
    }
    match result {
        Ok(()) => block.cell.set_state(BlockState::Stopped),
        Err(message) => {
            if !failed {
                // Errors while tearing down (cancelled parked reads) are
                // intentional termination, not failure.
                block.cell.clear_failure();
                block.cell.set_state(BlockState::Stopped);
            } else {
                block.cell.record_error(message);
                block.cell.set_state(BlockState::Failed);
                if block.cell.failure == crate::block::FailurePolicy::FailFast {
                    for sibling in &block.siblings {
                        if sibling.id != block.cell.id {
                            sibling.request_shutdown(ShutdownMode::Graceful);
                        }
                    }
                }
            }
        }
    }
}
