//! Deterministic sources
//! ([spec 12](https://github.com/StructFS/structfs/blob/main/isotope/spec/12-determinism.md)).
//!
//! Determinism and transcription are orthogonal features. This module is
//! the determinism half: virtual providers for the `input` mounts the
//! `/iso` surface serves — seeded entropy and a virtual clock — so that
//! two live runs with the same seed are the same run, with no transcript
//! involved. Mix and match with [`crate::TranscriptMode`]: a seeded run
//! can be recorded (two recordings with one seed are byte-identical,
//! which is how the tests *prove* the determinism), and a nondeterministic
//! run can be recorded too — the transcript is then a record, not a
//! promise.
//!
//! The derivations are pinned by spec 12's *Standard Virtual
//! Providers* and held cross-runtime by the committed seeded fixture:
//! per-block streams derive from the seed and the block's stable
//! assembly-scoped key, `time/after` waits in virtual time, and block
//! ids derive from keys — so `iso/self/id`, like every other input,
//! answers the same on every run.
//!
//! Scheduling is the one input the sources cannot pin. Under `Live` and
//! `Seeded`, blocks run concurrently and the cross-block interleaving of
//! mailbox events is the host's: a single block that consumes only its
//! own boundary is deterministic under a seed, but an assembly's
//! cross-block interleaving is not. `Simulation` closes that gap with the
//! seeded scheduler (`crate::turnstile`): one block runs at a time and
//! the next is drawn from the seed, so the whole assembly — interleaving
//! included — is one reproducible run per seed, and a dependency cycle is
//! detected and shut down rather than hanging. Deadlock detection exists
//! only under `Simulation`.
//!
//! Under every mode, epoch-based interruption can stop a guest on
//! wall-clock grounds (a deadline or an immediate shutdown) — it never
//! changes a surviving run's values, but whether a run survives a
//! timeout is the host's, not the seed's.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use crate::hash::{fnv1a, splitmix64};

/// The runtime's determinism mode: how the `/iso` surface sources what
/// only the world can normally answer.
#[derive(Clone, Default)]
#[non_exhaustive]
pub enum Determinism {
    /// Real clock, real entropy.
    #[default]
    Live,
    /// Seeded entropy and a virtual clock. Each block derives its own
    /// stream from the seed and its name, so streams are stable per
    /// block and distinct across blocks.
    Seeded { seed: u64 },
    /// Everything `Seeded` gives, plus the deterministic scheduler
    /// (`crate::turnstile`): cross-block interleaving is drawn from the
    /// seed too, so a whole assembly — racy topologies included — is
    /// one reproducible run, and iterating seeds explores schedules
    /// (Antithesis-style). Deadlocks are detected and shut down loudly.
    /// A run-driven block is refused `iso/timers` and `iso/watches` (their
    /// events would arrive from tasks no turn governs); a turn-driven one
    /// (spec 16, *Turns Under Determinism*) is admitted them and its wake
    /// set, evaluated by the scheduler at scheduling points, with virtual
    /// time advanced instance-wide only when nothing else can happen.
    /// Host-driven traffic and blocking host stdio are outside the claim.
    Simulation { seed: u64 },
}

impl Determinism {
    /// The sources for one block.
    pub(crate) fn sources_for(&self, block: &str) -> IsoSources {
        match self {
            Determinism::Live => IsoSources {
                entropy: None,
                clock: None,
            },
            Determinism::Seeded { seed } | Determinism::Simulation { seed } => IsoSources {
                entropy: Some(Mutex::new(seed ^ fnv1a(block.as_bytes()))),
                clock: Some(Arc::new(VirtualClock::default())),
            },
        }
    }

    /// The scheduler seed, when the deterministic scheduler is on.
    pub(crate) fn simulation_seed(&self) -> Option<u64> {
        match self {
            Determinism::Simulation { seed } => Some(*seed),
            _ => None,
        }
    }
}

/// Per-block sources held by the iso surface. `None` means the world.
pub(crate) struct IsoSources {
    /// splitmix64 state for `/iso/random`.
    entropy: Option<Mutex<u64>>,
    /// Shared with the deterministic scheduler under `Simulation`, which
    /// advances every Block's clock together (spec 16).
    clock: Option<Arc<VirtualClock>>,
}

impl IsoSources {
    /// The virtual clock, for the scheduler to peek and advance; `None`
    /// when time is live.
    pub(crate) fn shared_clock(&self) -> Option<Arc<VirtualClock>> {
        self.clock.clone()
    }

    /// The virtual `iso/time/monotonic` now, read with a **peek** that
    /// does not tick (spec 16, *Turns Under Determinism*); `None` when
    /// time is live.
    pub(crate) fn peek_monotonic(&self) -> Option<i64> {
        self.clock.as_ref().map(|clock| clock.peek_ns())
    }

    /// The clock's advances no operation accounts for (the scheduler's
    /// passages of time, virtual wake-set deadlines) not yet on the
    /// transcript, in nanoseconds, now taken (0 when time is live).
    pub(crate) fn take_unrecorded(&self) -> i64 {
        self.clock
            .as_ref()
            .map_or(0, |clock| clock.take_unrecorded())
    }

    /// Hold (or let go of) the scheduler's passage of time for this clock.
    pub(crate) fn hold_passage(&self, held: bool) {
        if let Some(clock) = &self.clock {
            clock.hold_passage(held);
        }
    }

    /// The next `n` deterministic bytes, or `None` when entropy is live.
    pub(crate) fn entropy_bytes(&self, n: usize) -> Option<Vec<u8>> {
        let state = self.entropy.as_ref()?;
        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
        let mut bytes = Vec::with_capacity(n);
        while bytes.len() < n {
            bytes.extend_from_slice(&splitmix64(&mut state).to_le_bytes());
        }
        bytes.truncate(n);
        Some(bytes)
    }

    /// `n` bytes of entropy: the seeded stream under determinism, the
    /// operating system's CSPRNG (via `rand`'s thread-local generator,
    /// reseeded from the OS) when live. Every live byte is uniformly
    /// random — no fixed version or variant bits.
    pub(crate) fn bytes(&self, n: usize) -> Vec<u8> {
        self.entropy_bytes(n).unwrap_or_else(|| {
            use rand::RngCore as _;
            let mut bytes = vec![0u8; n];
            rand::rng().fill_bytes(&mut bytes);
            bytes
        })
    }

    /// The virtual now in unix nanoseconds, or `None` when time is live.
    /// Every read advances the clock one tick, so time observably moves.
    /// The clock saturates at `i64::MAX` nanoseconds rather than wrapping
    /// (2262-04-11T23:47:16.854775807Z), as the browser host's does.
    pub(crate) fn now_unix_ns(&self) -> Option<i64> {
        let clock = self.clock.as_ref()?;
        let ticks = clock.advance(1);
        Some(
            clock
                .epoch_ns
                .saturating_add(clock.tick_ns.saturating_mul(ticks)),
        )
    }

    /// Virtual nanoseconds since block start, or `None` when live.
    pub(crate) fn monotonic_ns(&self) -> Option<i64> {
        self.now_unix_ns()
            .map(|ns| ns - self.clock.as_ref().expect("checked").epoch_ns)
    }

    /// Under the virtual clock, `time/after/{ms}` completes immediately
    /// after advancing virtual time by the requested span — simulation
    /// semantics: a seeded run waits in virtual time, not wall time, so
    /// timers are a function of the run rather than of the host's
    /// scheduler. Answers false when time is live and the caller should
    /// really sleep.
    pub(crate) fn advance_after(&self, ms: u64) -> bool {
        let Some(clock) = &self.clock else {
            return false;
        };
        let ticks = (i128::from(ms) * 1_000_000) / i128::from(clock.tick_ns);
        clock.advance(i64::try_from(ticks).unwrap_or(i64::MAX));
        true
    }

    /// A turn-driven Block's wake-set deadline under the virtual clock
    /// (spec 16, *Turns Under Determinism*): the deadline completes at
    /// once, the clock advanced (without the tick an ordinary read
    /// takes) to at least `monotonic_ns` on the Block's
    /// `iso/time/monotonic` scale. No operation accounts for the advance,
    /// so it is counted for the transcript to record on the next
    /// operation line (spec 16, *Clock advances*), as the scheduler's
    /// passages are. Answers false when time is live and the caller
    /// should really wait.
    pub(crate) fn advance_monotonic_to(&self, monotonic_ns: i64) -> bool {
        let Some(clock) = &self.clock else {
            return false;
        };
        clock.advance_unrecorded(monotonic_ns.saturating_sub(clock.peek_ns()));
        true
    }

    /// Fast-forward past a replayed prefix (spec 12 seek): advance the
    /// entropy stream by `words` draws and the virtual clock by `ticks`
    /// reads, so a seeded run that hands off continues exactly where a
    /// straight run would be. A no-op for live sources.
    pub(crate) fn fast_forward(&self, words: u64, ticks: u64) {
        if let Some(state) = &self.entropy {
            let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
            // splitmix64 advances its state by one fixed increment per
            // word, so `words` draws are one jump, however many.
            *state = crate::hash::splitmix64_skip(*state, words);
        }
        if let Some(clock) = &self.clock {
            clock.advance(i64::try_from(ticks).unwrap_or(i64::MAX));
        }
    }

    /// What a checkpoint holds of these sources (spec 16, *What a
    /// checkpoint holds*): `{entropy, clock_ticks, advance_ns}` — the
    /// splitmix64 state, the virtual clock's tick count, and the advance
    /// no transcript line carries yet (`pending` more, still held by the
    /// Block's recording) — or `None` when they are the world's. Nothing
    /// is taken: the Block cannot tell.
    pub(crate) fn export(&self, pending: u64) -> Option<structfs_core_store::Value> {
        use structfs_core_store::Value;
        let entropy = self.entropy.as_ref()?;
        let clock = self.clock.as_ref()?;
        let entropy = *entropy.lock().unwrap_or_else(|e| e.into_inner());
        let unrecorded = clock
            .unrecorded
            .load(Ordering::SeqCst)
            .saturating_mul(clock.tick_ns);
        Some(Value::Map(std::collections::BTreeMap::from([
            ("entropy".to_string(), Value::Unsigned(entropy)),
            (
                "clock_ticks".to_string(),
                Value::Unsigned(clock.ticks.load(Ordering::SeqCst).max(0) as u64),
            ),
            (
                "advance_ns".to_string(),
                Value::Unsigned((unrecorded.max(0) as u64).saturating_add(pending)),
            ),
        ])))
    }

    /// Continue from what [`Self::export`] captured: the entropy stream,
    /// the tick count, and the advance the Block's next recorded operation
    /// line carries. Refused (`invalid_argument`) when the shape is wrong,
    /// and (`conflict`) when the sources are live and the capture was not,
    /// or the other way round.
    pub(crate) fn import(
        &self,
        state: Option<&structfs_core_store::Value>,
    ) -> Result<(), structfs_core_store::Error> {
        use structfs_core_store::{Error, Value};
        let (Some(entropy), Some(clock)) = (&self.entropy, &self.clock) else {
            return match state {
                None => Ok(()),
                Some(_) => Err(Error::conflict(
                    "the checkpoint's sources are seeded, and this runtime's are live",
                )),
            };
        };
        let Some(Value::Map(map)) = state else {
            return Err(Error::conflict(
                "the checkpoint's sources are live, and this runtime's are seeded",
            ));
        };
        let number = |key: &str| match map.get(key) {
            Some(Value::Unsigned(n)) => Ok(*n),
            Some(Value::Integer(n)) if *n >= 0 => Ok(*n as u64),
            None if key == "advance_ns" => Ok(0),
            _ => Err(Error::invalid_argument(format!(
                "a checkpoint's sources.{key} is a non-negative integer"
            ))),
        };
        let (state, ticks, advance) = (
            number("entropy")?,
            number("clock_ticks")?,
            number("advance_ns")?,
        );
        *entropy.lock().unwrap_or_else(|e| e.into_inner()) = state;
        clock
            .ticks
            .store(i64::try_from(ticks).unwrap_or(i64::MAX), Ordering::SeqCst);
        // Carried by the next recorded operation line, as it would have
        // been in the original.
        let advance = i64::try_from(advance).unwrap_or(i64::MAX) / clock.tick_ns;
        clock.unrecorded.store(advance, Ordering::SeqCst);
        Ok(())
    }
}

/// Where a `Seeded` idle wait leaves a Block's virtual clock (spec 16,
/// *Turns Under Determinism*): the instant to advance it to
/// ([`IsoSources::advance_monotonic_to`], which rounds up to a whole tick
/// and never moves it back). `now` is the virtual now at the idle return,
/// `earliest` the instant of its earliest time wake, `waited` the wall
/// nanoseconds the wait lasted, and `ready` whether an input was already
/// ready, so the Block did not wait.
///
/// - A time wake already due (`earliest <= now`) is reached as it stands.
/// - A ready input leaves the clock at `now`.
/// - A wait that lasted the whole span (`waited >= earliest - now`) is the
///   time wake firing, whatever ended it: the clock reaches `earliest`.
/// - An input that woke the Block sooner advances it by the wall time
///   waited, in whole ticks, kept below `earliest`.
pub(crate) fn seeded_idle_until(now: i64, earliest: i64, waited: i64, ready: bool) -> i64 {
    let span = earliest.saturating_sub(now);
    if span <= 0 {
        return earliest;
    }
    if ready {
        return now;
    }
    if waited >= span {
        return earliest;
    }
    // `waited < span`: whole ticks of it stay below `earliest`.
    now.saturating_add(waited.max(0) / TICK_NS * TICK_NS)
}

/// The longest `time/after/{ms}` wait either host accepts: the span whose
/// nanoseconds still fit an i64 (about 292 years). Longer waits — and
/// digit strings too long to parse — are refused as an invalid argument
/// with the message `time/after: duration exceeds 9223372036854 ms`,
/// identically on both hosts.
pub const MAX_AFTER_MS: u64 = (i64::MAX / 1_000_000) as u64;

/// The refusal for a `time/after/{ms}` past [`MAX_AFTER_MS`].
pub(crate) fn after_too_long() -> structfs_core_store::Error {
    structfs_core_store::Error::invalid_argument(format!(
        "time/after: duration exceeds {MAX_AFTER_MS} ms"
    ))
}

/// A clock whose only obligation is to be a function of how often it is
/// read: it starts at a fixed epoch and advances one tick per read.
pub(crate) struct VirtualClock {
    epoch_ns: i64,
    tick_ns: i64,
    ticks: AtomicI64,
    /// Ticks that advances no operation accounts for (the scheduler's
    /// passages of time, a virtual wake-set deadline) added and no
    /// transcript line records yet ([`Self::take_unrecorded`]).
    unrecorded: AtomicI64,
    /// While set, the scheduler's passages of time skip this clock: its
    /// block is replaying a seek's prefix, whose clock the landing sets.
    passage_held: AtomicBool,
    /// While set, the scheduler's passages of time skip this clock too:
    /// its instance is held, and time stands still while held (spec 16,
    /// *Holds*).
    instance_held: AtomicBool,
}

/// Nanoseconds per virtual-clock tick (each clock read advances one).
pub(crate) const TICK_NS: i64 = 1_000_000;

impl VirtualClock {
    /// The scheduler's passage of time under `Simulation` (spec 16): an
    /// advance by `ns` (rounded up to whole ticks), which no operation of
    /// the block's own accounts for, so it is counted for the block's
    /// transcript to record. Skipped while the passage is held.
    pub(crate) fn pass_ns(&self, ns: i64) {
        if self.passage_held.load(Ordering::SeqCst) || self.instance_held.load(Ordering::SeqCst) {
            return;
        }
        self.advance_unrecorded(ns);
    }

    /// Advance by `ns` (rounded up to whole ticks; nothing for `ns <= 0`),
    /// an advance no operation of the block's own accounts for: counted
    /// for its transcript to record ([`Self::take_unrecorded`]).
    fn advance_unrecorded(&self, ns: i64) {
        if ns <= 0 {
            return;
        }
        let ticks = (i128::from(ns) + i128::from(self.tick_ns) - 1) / i128::from(self.tick_ns);
        let ticks = i64::try_from(ticks).unwrap_or(i64::MAX);
        self.advance(ticks);
        self.unrecorded
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |unrecorded| {
                Some(unrecorded.saturating_add(ticks))
            })
            .expect("the update always succeeds");
    }

    /// The nanoseconds of passage not yet recorded, now taken.
    pub(crate) fn take_unrecorded(&self) -> i64 {
        self.unrecorded
            .swap(0, Ordering::SeqCst)
            .saturating_mul(self.tick_ns)
    }

    /// Hold (or let go of) the scheduler's passage of time for this clock.
    pub(crate) fn hold_passage(&self, held: bool) {
        self.passage_held.store(held, Ordering::SeqCst);
    }

    /// Hold (or let go of) the scheduler's passage of time for this clock
    /// because its instance is held (independent of [`Self::hold_passage`]).
    pub(crate) fn hold_for_instance(&self, held: bool) {
        self.instance_held.store(held, Ordering::SeqCst);
    }

    /// Monotonic nanoseconds now, without the tick a read takes.
    pub(crate) fn peek_ns(&self) -> i64 {
        self.tick_ns
            .saturating_mul(self.ticks.load(Ordering::SeqCst))
    }

    /// Advance by `ns` nanoseconds, rounded up to whole ticks so an
    /// instant `ns` ahead is reached; nothing for `ns <= 0`. Tests move a
    /// clock this way; the runtime's advances are counted for the
    /// transcript ([`Self::pass_ns`], `IsoSources::advance_monotonic_to`).
    #[cfg(test)]
    pub(crate) fn advance_ns(&self, ns: i64) {
        if ns > 0 {
            let ticks = (i128::from(ns) + i128::from(self.tick_ns) - 1) / i128::from(self.tick_ns);
            self.advance(i64::try_from(ticks).unwrap_or(i64::MAX));
        }
    }

    /// Advance by `by` ticks, saturating at `i64::MAX`; returns the tick
    /// count before the advance.
    fn advance(&self, by: i64) -> i64 {
        self.ticks
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |ticks| {
                Some(ticks.saturating_add(by))
            })
            .expect("the update always succeeds")
    }
}

impl Default for VirtualClock {
    fn default() -> Self {
        Self {
            // 2000-01-01T00:00:00Z: recognizably not the real clock,
            // valid to every date library.
            epoch_ns: 946_684_800_000_000_000,
            tick_ns: TICK_NS, // 1ms per read
            ticks: AtomicI64::new(0),
            unrecorded: AtomicI64::new(0),
            passage_held: AtomicBool::new(false),
            instance_held: AtomicBool::new(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeded_sources_are_stable_per_block_and_distinct_across_blocks() {
        let mode = Determinism::Seeded { seed: 42 };
        let a1 = mode.sources_for("api").entropy_bytes(16).unwrap();
        let a2 = mode.sources_for("api").entropy_bytes(16).unwrap();
        let b = mode.sources_for("cache").entropy_bytes(16).unwrap();
        assert_eq!(a1, a2);
        assert_ne!(a1, b);
    }

    #[test]
    fn the_virtual_clock_moves_one_tick_per_read() {
        let sources = Determinism::Seeded { seed: 7 }.sources_for("api");
        let first = sources.now_unix_ns().unwrap();
        let second = sources.now_unix_ns().unwrap();
        assert_eq!(second - first, 1_000_000);
        assert_eq!(first, 946_684_800_000_000_000);
    }

    /// Huge waits and fast-forwards saturate the virtual clock at i64::MAX
    /// nanoseconds instead of overflowing.
    #[test]
    fn the_virtual_clock_saturates() {
        let sources = Determinism::Seeded { seed: 7 }.sources_for("api");
        assert!(sources.advance_after(MAX_AFTER_MS));
        assert!(sources.advance_after(MAX_AFTER_MS));
        assert_eq!(sources.now_unix_ns(), Some(i64::MAX));
        assert_eq!(sources.now_unix_ns(), Some(i64::MAX));
        assert!(sources.advance_after(u64::MAX));
        sources.fast_forward(0, u64::MAX);
        assert_eq!(
            sources.monotonic_ns(),
            Some(i64::MAX - 946_684_800_000_000_000)
        );
        assert_eq!(MAX_AFTER_MS, 9_223_372_036_854);
    }

    #[test]
    fn a_virtual_deadline_advances_the_clock_to_it() {
        let sources = Determinism::Seeded { seed: 7 }.sources_for("api");
        assert!(sources.advance_monotonic_to(10_500_000));
        // Rounded up to whole ticks, then the read itself ticks once.
        assert_eq!(sources.monotonic_ns(), Some(11_000_000));
        // A deadline already passed leaves the clock alone.
        assert!(sources.advance_monotonic_to(0));
        assert_eq!(sources.monotonic_ns(), Some(12_000_000));
        // Only the deadline's advance is the transcript's to record: the
        // reads are operations of their own.
        assert_eq!(sources.take_unrecorded(), 11_000_000);
        assert_eq!(sources.take_unrecorded(), 0);
        assert!(!Determinism::Live.sources_for("api").advance_monotonic_to(1));
    }

    /// The `Seeded` idle wait's clock (spec 16, *Turns Under Determinism*)
    /// at its boundaries; times in ms, a tick being 1 ms.
    #[test]
    fn a_seeded_idle_moves_the_clock_by_its_wait() {
        const MS: i64 = 1_000_000;
        let until = |now, earliest, waited, ready| seeded_idle_until(now, earliest, waited, ready);
        // An input wake: the wall time waited, floored to whole ticks.
        assert_eq!(until(10 * MS, 60 * MS, 7 * MS + 400_000, false), 17 * MS);
        // Kept below the instant: at most one tick short of it.
        assert_eq!(until(10 * MS, 60 * MS, 50 * MS - 1, false), 59 * MS);
        // A wait that lasted the span is the time wake firing, even when an
        // input ended it.
        assert_eq!(until(10 * MS, 60 * MS, 50 * MS, false), 60 * MS);
        assert_eq!(until(10 * MS, 60 * MS, i64::MAX, false), 60 * MS);
        // A span under one tick: an input wake moves nothing.
        assert_eq!(until(10 * MS, 10 * MS + 500_000, 400_000, false), 10 * MS);
        // A deadline off the tick grid: below it, the last whole tick...
        assert_eq!(until(10 * MS, 50 * MS + 1, 40 * MS, false), 50 * MS);
        // ...and fired, the instant itself, which the clock rounds up.
        assert_eq!(until(10 * MS, 50 * MS + 1, 40 * MS + 1, false), 50 * MS + 1);
        let sources = Determinism::Seeded { seed: 7 }.sources_for("api");
        assert!(sources.advance_monotonic_to(50 * MS + 1));
        assert_eq!(sources.peek_monotonic(), Some(51 * MS));
        // A span of 0, or a time wake already passed: reached as it stands.
        assert_eq!(until(10 * MS, 10 * MS, 0, false), 10 * MS);
        assert_eq!(until(10 * MS, 4 * MS, 0, true), 4 * MS);
        // A ready input: no wait, no advance.
        assert_eq!(until(10 * MS, 60 * MS, 30 * MS, true), 10 * MS);
    }

    #[test]
    fn live_mode_defers_to_the_world() {
        let sources = Determinism::Live.sources_for("api");
        assert!(sources.entropy_bytes(8).is_none());
        assert!(sources.now_unix_ns().is_none());
        assert!(sources.monotonic_ns().is_none());
    }
}
