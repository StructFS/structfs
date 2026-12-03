//! Per-block transcripts
//! ([spec 12](https://github.com/StructFS/structfs/blob/main/isotope/spec/12-determinism.md)).
//!
//! A **transcript** is the ordered record of every answer a block's
//! boundary gave — a block is single-threaded, so its namespace
//! operations are totally ordered and the transcript is a plain
//! sequence. Recording appends each `(op, path, answer)` after the
//! operation executes; replaying answers every operation from the
//! transcript and never touches the iso surface or the wiring at all —
//! the transcript is the world.
//!
//! Transcripts and determinism are orthogonal. Any run can be
//! transcribed — a live, nondeterministic one included, purely as a
//! record of what the world said. Determinism is the separate property
//! (spec 12) under which replaying a transcript reproduces the run;
//! replay is also how its absence is *detected*, as a divergence error
//! at the first question the replayed run asks differently.
//!
//! Three rules keep a transcript correct (spec 12, *Recording*):
//!
//! - **A refusal is an answer.** Errors — including the
//!   `PermissionDenied` an unwired path earns — are recorded and
//!   replayed, because blocks branch on them.
//! - **Write acknowledgements are inputs.** The result path of a write
//!   is recorded and replayed; the write's *effect* is never
//!   re-executed.
//! - **The path is recorded beside the answer.** On replay it is the
//!   divergence check: a block that asks a different question than the
//!   recorded run did was not a function of its inputs, and the replay
//!   fails loudly at that entry rather than quietly going elsewhere.
//!
//! The transcript is a store, not a file. Recording writes entries with the
//! append-log convention (`write append` → `entries/{n}`) and replaying
//! reads them back through the `entries/from/{n}` pages (`{items, next,
//! done}`, followed until a page comes back empty — [`read_log`]), so any
//! store honoring that convention can hold a transcript — `structfs-json-store`'s
//! `LogStore` over a JSONL file (what the `fw` CLI mounts), an in-memory
//! log (what the tests use), or anything else. The on-disk
//! representation is the store's business, never the runtime's.
//!
//! What is recorded follows each path's determinism class, as the store
//! declares it (spec 12, *Classes Declared by Stores*; `crate::meta`): an
//! `observation` is never recorded and is served live, recorded or
//! replayed; an `effect` write records its acknowledgement and digest, its
//! payload ([`TranscriptEntry::payload`]) only when effect payloads are
//! kept; an `input`, or a path that declares no class, has its reads
//! recorded whole and its writes as acknowledgement and payload digest.
//!
//! A stretch of identical operations — a polling block's idle rounds — is
//! recorded as one **repeat line** (spec 12, *Repeated Operations*;
//! `RunEncoder` decides, [`operations`] expands): `{"op": "repeat",
//! "period": k, "count": m}`, the `m` operations that follow, each
//! identical to the one `k` before it. Line indexes (session-log links,
//! divergence reports) stay physical, every operation a repeat line stands
//! for having its index; seek horizons and replay counts count operations.
//!
//! Transcription is a mode, not a mandate: with
//! [`TranscriptMode::Off`] (the default) nothing here runs and no
//! obligations apply.
//!
//! Mailbox events are answers like any other: a fired timer or watch is
//! the recorded answer to a `read iso/server/requests`. A watch's own
//! background read is not separately recorded — its result *is* the
//! event — so under replay the arm write is acknowledged from the
//! transcript and the `ready` event is delivered from it, with no live
//! read at all.
//!
//! Transcripts are keyed by an assembly-scoped path — `demo/shell`,
//! `demo/sub/inner` for a nested assembly's block, with `#2`, `#3`
//! appended when one key recurs (the same definition spawned twice).
//! Blocks spawned dynamically through `iso/proc` go through the same
//! start path as static ones and are transcribed like them; on replay a
//! spawner's spawn write is answered from its transcript without
//! re-executing, so children do not run — each child's own transcript
//! replays it separately.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use crate::meta::Pin;

use serde::{Deserialize, Serialize};
use structfs_core_store::{path, CodecDiagnostic, Error, Path, Record, Value};
use structfs_serde_store::{from_value, to_value};

use crate::namespace::HostStore;
use crate::protocol::{ErrorKind, ErrorParts};

/// Where a block's transcript lives, by block name. The store must honor the
/// append-log convention (`write append`, `read entries/from/{n}`).
pub type TranscriptProvider = dyn Fn(&str) -> std::result::Result<HostStore, Error> + Send + Sync;

/// The runtime's transcript mode (spec 12: a mode, not a mandate).
#[derive(Clone, Default)]
#[non_exhaustive]
pub enum TranscriptMode {
    /// No transcripts; every operation runs against the live world.
    #[default]
    Off,
    /// Execute live, appending every boundary answer to each block's
    /// transcript store.
    Record(Arc<TranscriptProvider>),
    /// Answer every boundary operation from each block's transcript store;
    /// the live world is never consulted and effects are not re-executed.
    Replay(Arc<TranscriptProvider>),
    /// Replay each block's transcript *prefix*, then hand off to live
    /// execution: the block wakes at an arbitrary recorded state and
    /// keeps running against the real world. `to(key)` gives the number
    /// of operations to replay for a block (`None` = its whole
    /// transcript) — every operation a repeat line stands for counts, so
    /// a horizon may fall inside one.
    ///
    /// Sound only for a prefix whose effects stay inside `/iso`: an
    /// effect into a wired peer was suppressed during replay, so the
    /// live world would be missing state the block believes in — such
    /// a seek is refused at start, naming the offending entry — unless the
    /// peer is a resumable mount ([`crate::namespace::SeekResume`]), whose
    /// provider is shown the prefix and reconciles at the handoff. Seeded
    /// determinism sources are fast-forwarded past the prefix, so a
    /// seeded seek continues exactly where a straight run would be.
    /// Timers and watches the prefix left armed (neither fired, their
    /// event read, nor cancelled) are re-armed live at the handoff under
    /// the ids the block holds. Other payload-carrying `/iso` metadata (a
    /// declared interface) is not reconstructed — payloads are
    /// deliberately not on the transcript.
    Seek {
        provider: Arc<TranscriptProvider>,
        to: Arc<SeekPoint>,
    },
    /// A seek to a unit (spec 16, *Seek to a unit*, *In any unit*): the
    /// turn-driven block keyed `target` replays turn by turn until it first
    /// stands at a stopping point at which its counter in `unit` (`None`:
    /// its primary unit, `turn_stamp`; `"time"`: the runtime's clock) is
    /// at least `stamp` — the turn that crosses it is split, called with
    /// just the budget or limit that reaches it — and hands off there; every
    /// other block seeks to the operation count `to` gives it, as
    /// [`TranscriptMode::Seek`] does. A target that exports no such
    /// counter, or whose run finishes, stops or fails short of it, refuses
    /// the seek (`conflict`); a unit it does not declare is
    /// `invalid_argument`.
    ///
    /// With `pause`, the target is held at the landing point instead of
    /// handing off, its instance's management hold taken.
    SeekStamp {
        provider: Arc<TranscriptProvider>,
        target: String,
        unit: Option<String>,
        stamp: u64,
        pause: bool,
        to: Arc<SeekPoint>,
    },
}

/// Per-block seek horizon: how many operations to replay before
/// handing off (`None` = the whole transcript). Blocks that had not run
/// by the sought point get `Some(0)` — they start live from the top.
pub type SeekPoint = dyn Fn(&str) -> Option<u64> + Send + Sync;

/// One boundary operation and its complete answer.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TranscriptEntry {
    pub op: String,
    pub path: Path,
    pub answer: TranscriptAnswer,
    /// For writes: a digest of the payload the block wrote. Replay
    /// checks it, so a run that writes *different data* to the same
    /// path is caught as divergence, not silently acknowledged — the
    /// payload itself stays off the transcript (outputs can be bulky;
    /// the digest is enough to catch the lie).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrote: Option<String>,
    /// For `effect` writes recorded with effect payloads kept
    /// ([`crate::RuntimeConfig::with_effect_payloads`]): the payload, for
    /// inspection. Replay never reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Record>,
    /// The Block's stamp when it called the import (spec 16, *Stamps on
    /// entries*), when the module exports one: its `turn_stamp`, or a map
    /// of every declared unit's counter. Replay compares it when both
    /// sides have one; it is not part of an entry's identity for repeat
    /// lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stamp: Option<Stamp>,
    /// Virtual time the Block's clock advanced since its previous line
    /// that no operation accounts for (spec 16, *Clock advances*): the
    /// deterministic scheduler's passages, a virtual wake-set deadline.
    /// Part of the entry's identity for repeat lines; replay ignores it,
    /// and a seek adds it to the clock it fast-forwards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advance_ns: Option<u64>,
}

/// A Block's stamp (spec 16, *The stamp*): the value of its counters at an
/// import or a turn's return. A Block with one unit stamps with its
/// `turn_stamp` alone, an integer on every line; one that declares several
/// stamps with a map from every unit's name to its counter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Stamp {
    /// One unit's counter: `turn_stamp`.
    One(u64),
    /// Every declared unit's counter, by name.
    Units(std::collections::BTreeMap<String, u64>),
}

impl Stamp {
    /// The stamp as a transcript line holds it.
    pub fn to_value(&self) -> Value {
        match self {
            Stamp::One(n) => Value::Unsigned(*n),
            Stamp::Units(map) => Value::Map(
                map.iter()
                    .map(|(unit, n)| (unit.clone(), Value::Unsigned(*n)))
                    .collect(),
            ),
        }
    }

    /// A stamp as a line holds it: a non-negative integer, or a map of
    /// them (none other is a stamp).
    pub fn from_value(value: &Value) -> Option<Stamp> {
        match value {
            Value::Map(map) => map
                .iter()
                .map(|(unit, n)| Some((unit.clone(), unsigned(n)?)))
                .collect::<Option<_>>()
                .map(Stamp::Units),
            other => unsigned(other).map(Stamp::One),
        }
    }

    /// The counter in `unit` (`None`: the primary, which `primary` names
    /// for a map). A one-unit stamp is its only unit's, whatever is asked —
    /// `Stamp::One(n).counter(Some("bogus"), None)` is `Some(n)`, since a
    /// single unit's name is never recorded — so check `unit` against the
    /// Block's declaration first.
    pub fn counter(&self, unit: Option<&str>, primary: Option<&str>) -> Option<u64> {
        match self {
            Stamp::One(n) => Some(*n),
            Stamp::Units(map) => map.get(unit.or(primary)?).copied(),
        }
    }

    /// Whether some counter of `self` is below `other`'s in the same unit
    /// (an operation stamped so precedes a point at `other`: counters never
    /// decrease, spec 16, *In any unit*).
    pub(crate) fn any_below(&self, other: &Stamp) -> bool {
        match (self, other) {
            (Stamp::One(a), Stamp::One(b)) => a < b,
            (Stamp::Units(a), Stamp::Units(b)) => {
                a.iter().any(|(unit, n)| b.get(unit).is_some_and(|m| n < m))
            }
            _ => false,
        }
    }

    /// The stamp shown in a message.
    pub(crate) fn describe(&self) -> String {
        match self {
            Stamp::One(n) => n.to_string(),
            Stamp::Units(map) => {
                let units: Vec<String> = map.iter().map(|(u, n)| format!("{u}={n}")).collect();
                format!("{{{}}}", units.join(", "))
            }
        }
    }
}

fn unsigned(value: &Value) -> Option<u64> {
    match value {
        Value::Integer(n) => u64::try_from(*n).ok(),
        Value::Unsigned(n) => Some(*n),
        _ => None,
    }
}

/// A repeat line's stamp progression (spec 16, *Stamps on entries*): the
/// `i`th stamped operation it stands for (from 0) carries `first + i ×
/// step` — in its one unit, or in each unit of a map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Progression {
    One(u64, u64),
    Units(std::collections::BTreeMap<String, (u64, u64)>),
}

impl Progression {
    /// The stamp of the `n`th stamped operation.
    fn nth(&self, n: u64) -> Stamp {
        let at = |first: u64, step: u64| first.saturating_add(n.saturating_mul(step));
        match self {
            Progression::One(first, step) => Stamp::One(at(*first, *step)),
            Progression::Units(map) => Stamp::Units(
                map.iter()
                    .map(|(unit, (first, step))| (unit.clone(), at(*first, *step)))
                    .collect(),
            ),
        }
    }
}

/// The `op` of a class record: a descriptor pinned for a mount (spec 12,
/// *Classes Declared by Stores*) — `{"op": "class", "path": <mount>,
/// "template"?, "class"?, "watch"?, "host"?}`. It is not an operation: it
/// is not a [`TranscriptEntry`], and a reader that classifies nothing
/// skips it. It is a line of the log like any other, so it has a line
/// index; operation counts (seek horizons) skip it.
pub(crate) const CLASS_RECORD: &str = "class";

/// Whether a transcript line (as [`read_log`] returns it) is a class
/// record rather than an operation entry.
pub fn is_class_record(line: &Value) -> bool {
    matches!(line.get(&path!("op")), Some(Value::String(op)) if op == CLASS_RECORD)
}

/// The `op` of a repeat line (spec 12, *Repeated Operations*):
/// `{"op": "repeat", "period": k, "count": m}` stands for the `m`
/// operations that follow, each identical to the operation `k` before it
/// — a run of a repeating cycle of `k` operations, in one line. Every
/// operation it stands for has the repeat line's index.
pub(crate) const REPEAT_RECORD: &str = "repeat";

/// The `op` of a compat record (spec 16, *The replay key*): `{"op":
/// "compat", "replay_key": <key>}`, a transcript's first line when the
/// recorded artifact's manifest declares a replay key. Not an operation:
/// like a class record it has a line index and operation counts skip it.
pub(crate) const COMPAT_RECORD: &str = "compat";

/// Whether a transcript line (as [`read_log`] returns it) is a compat
/// record.
pub fn is_compat_record(line: &Value) -> bool {
    matches!(line.get(&path!("op")), Some(Value::String(op)) if op == COMPAT_RECORD)
}

/// The `op` of a clock record (spec 16, *Clock advances*): `{"op":
/// "clock", "advance_ns": n}`, the virtual time the deterministic
/// scheduler passed on the Block's clock since its last line. Recordings
/// no longer write it (the next operation line carries `advance_ns`
/// instead), but transcripts that hold it still read: it is not an
/// operation (like a class record it has a line index and operation counts
/// skip it), and a seek's fast-forward adds it to the clock.
pub(crate) const CLOCK_RECORD: &str = "clock";

/// The field of an operation line (an entry, a turn or a turned line)
/// holding the virtual time its Block's clock advanced since the previous
/// line that no operation accounts for (spec 16, *Clock advances*).
pub(crate) const ADVANCE_FIELD: &str = "advance_ns";

/// Whether a transcript line (as [`read_log`] returns it) is a clock
/// record (an older recording's form of a clock advance).
pub fn is_clock_record(line: &Value) -> bool {
    matches!(line.get(&path!("op")), Some(Value::String(op)) if op == CLOCK_RECORD)
}

/// A line that is not an operation and stands for none: a class, compat
/// or clock record.
fn is_annotation(line: &Value) -> bool {
    is_class_record(line) || is_compat_record(line) || is_clock_record(line)
}

/// The `op` of a turn line (spec 16, *Turn lines*): `{"op": "turn",
/// "budget": b, "woke": {...}}`, written before a turn-driven Block's turn
/// runs. An operation: it counts in seek horizons and replay counts.
pub(crate) const TURN_RECORD: &str = "turn";

/// The `op` of a turned line: `{"op": "turned", "result": r, "stamp"?: s}`,
/// written after the turn returns. An operation.
pub(crate) const TURNED_RECORD: &str = "turned";

/// The longest cycle a repeat line may name (and the reference recorders
/// detect).
pub const MAX_REPEAT_PERIOD: usize = 64;

/// The most operations one repeat line may stand for, as readers accept
/// it: the largest integer every host's numbers hold exactly.
pub const MAX_REPEAT_COUNT: u64 = (1 << 53) - 1;

/// The most operations a recorder puts in one repeat line: a full run is
/// written at once and the next operation opens another, so a recording
/// cut short loses at most this many answered operations.
pub const RECORDED_REPEAT_LIMIT: u64 = 4096;

/// Whether a transcript line (as [`read_log`] returns it) is a repeat line
/// rather than an operation entry.
pub fn is_repeat_record(line: &Value) -> bool {
    matches!(line.get(&path!("op")), Some(Value::String(op)) if op == REPEAT_RECORD)
}

/// A repeat line's `(period, count)`, when both are in range.
fn repeat_of(line: &Value) -> Option<(usize, u64)> {
    let int = |field: &str| match line.get(&Path::parse(field).ok()?) {
        Some(Value::Integer(n)) => u64::try_from(*n).ok(),
        Some(Value::Unsigned(n)) => Some(*n),
        _ => None,
    };
    let period = usize::try_from(int("period")?).ok()?;
    let count = int("count")?;
    ((1..=MAX_REPEAT_PERIOD).contains(&period) && (1..=MAX_REPEAT_COUNT).contains(&count))
        .then_some((period, count))
}

/// A repeat line's stamp progression (spec 16, *Stamps on entries*):
/// `{"first": f, "step": d}`, the `i`th stamped operation it stands for
/// (from 0) carrying `f + i × d`; or, for a Block with several units, a
/// map of them by unit (told apart by its values, which are maps).
fn progression_of(line: &Value) -> Option<Progression> {
    let one = |stamp: &Value| {
        Some((
            unsigned(stamp.get(&path!("first"))?)?,
            unsigned(stamp.get(&path!("step"))?)?,
        ))
    };
    let Value::Map(stamp) = line.get(&path!("stamp"))? else {
        return None;
    };
    if stamp.values().all(|value| matches!(value, Value::Map(_))) && !stamp.is_empty() {
        return stamp
            .iter()
            .map(|(unit, progression)| Some((unit.clone(), one(progression)?)))
            .collect::<Option<_>>()
            .map(Progression::Units);
    }
    let (first, step) = one(&Value::Map(stamp.clone()))?;
    Some(Progression::One(first, step))
}

/// An operation line's stamp, if it carries one.
fn stamp_of(line: &Value) -> Option<Stamp> {
    Stamp::from_value(line.get(&path!("stamp"))?)
}

/// An operation line's clock advance in nanoseconds (0 without one).
fn advance_of(line: &Value) -> Option<u64> {
    match line.get(&path!("advance_ns")) {
        None => Some(0),
        Some(Value::Integer(n)) => u64::try_from(*n).ok(),
        Some(Value::Unsigned(n)) => Some(*n),
        _ => None,
    }
}

/// Virtual-clock ticks covering `ns`, as the clock advances by them
/// (rounded up to whole ticks).
fn ticks_of(ns: u64) -> u64 {
    ns.div_ceil(crate::determinism::TICK_NS.unsigned_abs())
}

/// `line` carrying `stamp` (or, with `None`, no stamp) instead of its own.
fn restamped(line: &Value, stamp: Option<Stamp>) -> Value {
    let mut line = line.clone();
    if let Value::Map(map) = &mut line {
        match stamp {
            Some(stamp) => map.insert("stamp".to_string(), stamp.to_value()),
            None => map.remove("stamp"),
        };
    }
    line.normalize();
    line
}

/// An operation line's identity for repeat lines: its stamp's value left
/// out (whether it carries one is kept), so stamped operations that differ
/// only in their stamps repeat (spec 16).
fn identity(line: &Value) -> Value {
    match line {
        Value::Map(map) if map.contains_key("stamp") => {
            let mut map = map.clone();
            map.insert("stamp".to_string(), Value::Null);
            Value::Map(map)
        }
        _ => line.clone(),
    }
}

/// The `n`th stamped operation of a repeat line's expansion: how many of
/// the operations before position `j` carry a stamp, for a cycle whose
/// positions carry one where `stamped` says.
fn stamped_before(stamped: &[bool], j: u64) -> u64 {
    let period = stamped.len() as u64;
    let per_cycle = stamped.iter().filter(|s| **s).count() as u64;
    let partial = stamped
        .iter()
        .take((j % period) as usize)
        .filter(|s| **s)
        .count() as u64;
    (j / period)
        .saturating_mul(per_cycle)
        .saturating_add(partial)
}

/// A transcript's operations, its repeat lines expanded, each with the
/// line index it occupies (class records skipped) — what a replay answers
/// from, in order. A repeat line out of range, or naming more operations
/// than precede it, is refused up front.
///
/// The expansion is lazy: a repeat line costs only as many operations as
/// the caller takes, so a hostile count (up to [`MAX_REPEAT_COUNT`]) is as
/// expensive as the caller's iteration and never allocates its count.
/// Bound what you take (`take`, `nth`) when the transcript is untrusted.
pub fn operations(lines: &[Value]) -> Result<Operations<'_>, Error> {
    operation_count(lines)?;
    Ok(Operations {
        lines: (0u64..).zip(lines.iter()),
        recent: VecDeque::new(),
        run: None,
    })
}

/// How many operations a transcript holds (each a repeat line stands for
/// counted, without expanding it). A repeat line out of range, or naming
/// more operations than precede it, is refused.
pub(crate) fn operation_count(lines: &[Value]) -> Result<u64, Error> {
    let mut ops = 0u64;
    for (index, line) in (0u64..).zip(lines) {
        if is_annotation(line) {
            continue;
        }
        if is_repeat_record(line) {
            let (_, count) = repeat_of(line)
                .filter(|(period, _)| *period as u64 <= ops)
                .ok_or_else(|| malformed_repeat(index))?;
            ops = ops.saturating_add(count);
        } else {
            ops += 1;
        }
    }
    Ok(ops)
}

/// Whether operation count `n` falls inside a recorded turn (after its
/// turn line, before its turned line): `None` when it is a boundary, or
/// the nearest boundaries before and after it (`None` after: the
/// transcript ends inside the turn). A transcript with no turn lines (a
/// run-driven Block's) has a boundary everywhere.
///
/// It reads lines, not operations: a repeat line costs at most a few of
/// its cycles, however many operations it stands for.
pub(crate) fn turn_around(lines: &[Value], n: u64) -> Result<Option<(u64, Option<u64>)>, Error> {
    operation_count(lines)?;
    let mut at = Around {
        open: false,
        before: 0,
    };
    let mut ops = 0u64;
    // The latest operations' kinds, as repeat lines name them.
    let mut recent: VecDeque<Kind> = VecDeque::new();
    let remember = |recent: &mut VecDeque<Kind>, kind| {
        recent.push_back(kind);
        if recent.len() > MAX_REPEAT_PERIOD {
            recent.pop_front();
        }
    };
    for line in lines {
        if is_annotation(line) {
            continue;
        }
        if is_repeat_record(line) {
            // Checked by `operation_count`: in range, and no longer than
            // the operations before it.
            let Some((period, count)) = repeat_of(line) else {
                return Err(malformed_repeat(0));
            };
            let cycle: Vec<Kind> = recent
                .iter()
                .skip(recent.len().saturating_sub(period))
                .copied()
                .collect();
            if cycle.len() != period {
                return Err(malformed_repeat(0));
            }
            if let Some(answer) = at.repeat(&cycle, ops, count, n) {
                return Ok(answer);
            }
            let p = period as u64;
            for j in count.saturating_sub(MAX_REPEAT_PERIOD as u64)..count {
                remember(&mut recent, cycle[(j % p) as usize]);
            }
            ops = ops.saturating_add(count);
        } else {
            let kind = Kind::of(line);
            if let Some(answer) = at.step(ops, kind, n) {
                return Ok(answer);
            }
            remember(&mut recent, kind);
            ops += 1;
        }
    }
    // `n` at the end (or past it, refused elsewhere): inside a turn only
    // when the last one never returned.
    Ok(at.open.then_some((at.before, None)))
}

/// What [`turn_around`] answers.
type TurnAround = Option<(u64, Option<u64>)>;

/// An operation's part in turns: a turn line, a turned line, or neither.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Turn,
    Turned,
    Other,
}

impl Kind {
    fn of(line: &Value) -> Self {
        match line.get(&path!("op")) {
            Some(Value::String(op)) if op == TURN_RECORD => Kind::Turn,
            Some(Value::String(op)) if op == TURNED_RECORD => Kind::Turned,
            _ => Kind::Other,
        }
    }
}

/// [`turn_around`]'s walk: whether a turn is open, and the last boundary.
#[derive(Clone, Copy, Debug)]
struct Around {
    open: bool,
    before: u64,
}

impl Around {
    /// Pass over operation `i`, of `kind`: the answer, once `n` is decided.
    fn step(&mut self, i: u64, kind: Kind, n: u64) -> Option<TurnAround> {
        if !self.open {
            if i == n {
                return Some(None);
            }
            self.before = i;
        }
        match kind {
            Kind::Turn => self.open = true,
            Kind::Turned => {
                self.open = false;
                if i + 1 > n {
                    return Some(Some((self.before, Some(i + 1))));
                }
            }
            Kind::Other => {}
        }
        None
    }

    /// Pass over a repeat line of `count` operations of `cycle`, the first
    /// at `base`. Every cycle after the first starts in the same state
    /// (its last turn or turned line decides it, or nothing changes it),
    /// so only the first two cycles, and those around `n` or the line's
    /// end, are walked; the rest are jumped.
    fn repeat(&mut self, cycle: &[Kind], base: u64, count: u64, n: u64) -> Option<TurnAround> {
        let p = cycle.len() as u64;
        let walk = |at: &mut Around, from: u64, to: u64| {
            (from..to).find_map(|j| at.step(base + j, cycle[(j % p) as usize], n))
        };
        if count <= 3 * p {
            return walk(self, 0, count);
        }
        if let Some(answer) = walk(self, 0, p) {
            return Some(answer);
        }
        let first = *self;
        if let Some(answer) = walk(self, p, 2 * p) {
            return Some(answer);
        }
        let second = *self;
        // A turn open at an `n` in the first two cycles returns, if ever
        // in this line, within a cycle of it.
        if n >= base && n < base + 2 * p {
            if let Some(answer) = walk(self, 2 * p, 3 * p) {
                return Some(answer);
            }
        }
        // The state at the start of cycle `k` (k >= 2): open as after the
        // first; its last boundary the second cycle's, a cycle on per
        // cycle, unless a cycle has none (one turn open throughout).
        let at_cycle = |k: u64| Around {
            open: first.open,
            before: match second.before == first.before {
                true => first.before,
                false => second.before + (k - 2) * p,
            },
        };
        let full = count / p;
        let inside = n >= base + 2 * p && n < base + count;
        let k = match inside {
            true => (n - base) / p,
            false => full,
        };
        *self = at_cycle(k);
        // Past `n` by a whole cycle with no answer, the turn open at `n`
        // never returns in this line: its state stands to the line's end.
        let to = match inside {
            true => count.min((k + 2) * p),
            false => count,
        };
        walk(self, k * p, to)
    }
}

/// How many of a turn-driven Block's recorded operations come before the
/// point a seek to `stamp` lands at (spec 16, *Seek to a unit*), read from
/// its transcript `lines` alone — what places every other Block's horizon
/// (through the session log, as an operation count does).
///
/// The landing point is the first boundary at which the stamp equals
/// `stamp`: every operation through that turn's turned line. When a turn
/// crosses `stamp` instead, the seek splits it, and the operations the
/// short turn makes are taken to be the turn's operations stamped at or
/// before `stamp`. A transcript that never reaches `stamp`, or carries no
/// stamps, is refused (`conflict`).
pub fn unit_horizon(lines: &[Value], stamp: u64) -> Result<u64, Error> {
    unit_horizon_in(lines, None, stamp)
}

/// The units a transcript's compat record declares, in index order
/// (`None`: one unit; spec 16, *The replay key*).
pub fn declared_units(lines: &[Value]) -> Option<Vec<String>> {
    let first = lines.first().filter(|line| is_compat_record(line))?;
    match first.get(&path!("units")) {
        Some(Value::Array(names)) => names
            .iter()
            .map(|name| match name {
                Value::String(name) => Some(name.clone()),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

/// [`unit_horizon`] in any declared unit (spec 16, *In any unit*): `unit`
/// names it (`None`: the primary). The landing is the first stopping point
/// at which the unit's counter is at least `at`: through a turn's turned
/// line when the turn ends exactly there, otherwise inside the first turn
/// that reaches it, before the first of its operations stamped past `at`.
/// (Which side of the landing an operation stamped exactly `at` falls on
/// the stamps cannot say; it is counted before it here, and the target
/// Block's own replay decides.)
pub fn unit_horizon_in(lines: &[Value], unit: Option<&str>, at: u64) -> Result<u64, Error> {
    if unit == Some(crate::turn::TIME_UNIT) {
        return time_horizon(lines, at);
    }
    let named = match unit {
        Some(unit) => format!("{unit} {at}"),
        None => format!("stamp {at}"),
    };
    let units = declared_units(lines);
    // A unit the recording's Block does not declare (spec 16, *In any
    // unit*).
    if let (Some(unit), Some(units)) = (unit, &units) {
        if !units.iter().any(|declared| declared == unit) {
            return Err(Error::invalid_argument(format!(
                "cannot seek to {named}: the block declares no unit '{unit}' (its units: {})",
                units.join(", ")
            )));
        }
    }
    if at == 0 {
        return Ok(0);
    }
    let primary = units.as_ref().and_then(|units| units.first()).cloned();
    let counter =
        |line: &Value| stamp_of(line).and_then(|stamp| stamp.counter(unit, primary.as_deref()));
    let mut now = 0u64;
    // The operations of the turn in progress, with their counters.
    let mut open: Option<Vec<(u64, Option<u64>)>> = None;
    let past = |ops: &[(u64, Option<u64>)]| {
        ops.iter()
            .find(|(_, counter)| counter.is_some_and(|c| c > at))
            .map(|(i, _)| *i)
    };
    for (i, (_, line)) in (0u64..).zip(operations(lines)?) {
        let op = match line.get(&path!("op")) {
            Some(Value::String(op)) => op.clone(),
            _ => String::new(),
        };
        match op.as_str() {
            TURN_RECORD => open = Some(Vec::new()),
            TURNED_RECORD => {
                let ops = open.take().unwrap_or_default();
                now = counter(&line).ok_or_else(|| {
                    Error::conflict(format!(
                        "cannot seek to {named}: the transcript carries no stamps in that unit"
                    ))
                })?;
                if now >= at {
                    // The turn reaches it: the landing is inside it, or at
                    // its end.
                    if let Some(j) = past(&ops) {
                        return Ok(j);
                    }
                    return Ok(if now == at { i + 1 } else { i });
                }
            }
            _ => {
                if let Some(ops) = &mut open {
                    ops.push((i, counter(&line)));
                }
            }
        }
    }
    // A recording that ends inside a turn reached what its operations say.
    if let Some(j) = open.as_deref().and_then(past) {
        return Ok(j);
    }
    Err(Error::conflict(format!(
        "cannot seek to {named}: the transcript reaches {now} and no boundary at {at}"
    )))
}

/// The virtual-clock ticks one recorded operation stands for (spec 16,
/// *Clock advances*): its line's advance, and what its own clock reads and
/// virtual waits consumed — as a seek's fast-forward counts them.
fn clock_ticks_of(recorded: &Recorded) -> u64 {
    let ticks = ticks_of(recorded.advance_ns());
    let Recorded::Entry(entry) = recorded else {
        return ticks;
    };
    if !matches!(entry.answer, TranscriptAnswer::Found(_)) || entry.op != "read" {
        return ticks;
    }
    let components: Vec<&str> = entry.path.iter().collect();
    let read = match components.as_slice() {
        ["iso", "time", "now" | "now_unix_ns" | "monotonic"] => 1,
        // A virtual wait advanced the clock by its span: one tick per
        // millisecond (`IsoSources::advance_after`).
        ["iso", "time", "after", ms] => ms
            .parse::<u64>()
            .unwrap_or(0)
            .min(crate::determinism::MAX_AFTER_MS),
        _ => 0,
    };
    ticks.saturating_add(read)
}

/// [`unit_horizon`] in the runtime's `time` unit (spec 16, *The `time`
/// unit*), counted from the run's start (the clock at 0): how many
/// operations come before the landing — the first boundary at which the
/// clock reads `at` or past it, or the instant `at` inside an idle stretch
/// (from an idle return to the next operation line, whose `advance_ns`
/// covers it), whichever is first. A clock that never gets there is
/// refused (`conflict`).
fn time_horizon(lines: &[Value], at: u64) -> Result<u64, Error> {
    let tick = crate::determinism::TICK_NS.unsigned_abs();
    let mut ticks = 0u64;
    // A turn is open; the last turn returned idle.
    let (mut open, mut idle) = (false, false);
    let mut count = 0u64;
    for (i, (_, line)) in (0u64..).zip(operations(lines)?) {
        count = i + 1;
        let now = ticks.saturating_mul(tick);
        if !open {
            if now >= at {
                return Ok(i);
            }
            if idle && at <= now.saturating_add(advance_of(&line).unwrap_or(0)) {
                return Ok(i);
            }
        }
        let recorded = Recorded::from_value(line)?;
        ticks = ticks.saturating_add(clock_ticks_of(&recorded));
        match &recorded {
            Recorded::Turn { .. } => (open, idle) = (true, false),
            Recorded::Turned { result, .. } => (open, idle) = (false, *result == 1),
            Recorded::Entry(_) => {}
        }
    }
    let now = ticks.saturating_mul(tick);
    if !open && now >= at {
        return Ok(count);
    }
    Err(Error::conflict(format!(
        "cannot seek to time {at}: the transcript's clock reaches {now} and no point at {at}"
    )))
}

/// The operations of a transcript, expanded as they are taken
/// ([`operations`]).
pub struct Operations<'a> {
    lines: std::iter::Zip<std::ops::RangeFrom<u64>, std::slice::Iter<'a, Value>>,
    /// The latest operations, as repeat lines name them.
    recent: VecDeque<Value>,
    /// The repeat line being expanded.
    run: Option<Expanding>,
}

/// A repeat line being expanded: its index, cycle, count, how many of its
/// operations were taken, and its stamp progression.
type Expanding = (u64, Vec<Value>, u64, u64, Option<Progression>);

impl Operations<'_> {
    fn remember(&mut self, value: &Value) {
        self.recent.push_back(value.clone());
        if self.recent.len() > MAX_REPEAT_PERIOD {
            self.recent.pop_front();
        }
    }
}

impl Iterator for Operations<'_> {
    type Item = (u64, Value);

    fn next(&mut self) -> Option<(u64, Value)> {
        loop {
            let repeated = match &mut self.run {
                Some((line, cycle, count, at, stamps)) if *at < *count => {
                    let mut value = cycle[(*at % cycle.len() as u64) as usize].clone();
                    if stamp_of(&value).is_some() {
                        let marks: Vec<bool> =
                            cycle.iter().map(|op| stamp_of(op).is_some()).collect();
                        let n = stamped_before(&marks, *at);
                        value = restamped(&value, stamps.as_ref().map(|p| p.nth(n)));
                    }
                    *at += 1;
                    Some((*line, value))
                }
                _ => None,
            };
            if let Some((line, value)) = repeated {
                self.remember(&value);
                return Some((line, value));
            }
            self.run = None;
            let (index, line) = self.lines.next()?;
            if is_annotation(line) {
                continue;
            }
            if is_repeat_record(line) {
                // Validated when the iterator was made.
                let (period, count) = repeat_of(line)?;
                let skip = self.recent.len().checked_sub(period)?;
                let cycle = self.recent.iter().skip(skip).cloned().collect();
                self.run = Some((index, cycle, count, 0, progression_of(line)));
                continue;
            }
            self.remember(line);
            return Some((index, line.clone()));
        }
    }
}

fn malformed_repeat(index: u64) -> Error {
    Error::store(
        "transcript",
        "replay",
        format!("malformed repeat line at line {index}"),
    )
}

/// The recorder's run detection (spec 12, *Repeated Operations*), shared by
/// every recording: it decides, for each operation as it is recorded,
/// whether it is written as its own line, starts a repeat line, or joins
/// the repeat line in progress — from the operations recorded so far alone,
/// so the line each operation occupies is known when it is recorded.
///
/// `streak[k - 1]` counts the consecutive operations, ending at the latest,
/// that equal the operation `k` before them. A run of period `k` starts at
/// the first operation with `streak > k` (two whole cycles already
/// written, and the third begun), taking the smallest such `k`; it goes on
/// while operations equal the one `k` before, and ends at the first that
/// does not, at a class record, at [`RECORDED_REPEAT_LIMIT`] operations
/// (written at once; the next operation opens another), or at the
/// recording's end.
#[derive(Default)]
pub(crate) struct RunEncoder {
    /// The latest operations, newest last (at most [`MAX_REPEAT_PERIOD`]).
    recent: VecDeque<Value>,
    streak: Vec<u64>,
    /// The repeat line in progress.
    run: Option<Run>,
    /// The stamp of the operation last decided, which a [`Step::Start`]
    /// begins its progression with.
    last_stamp: Option<Stamp>,
    /// An append failed: the log no longer matches what the encoder counted,
    /// so nothing more is recorded.
    poisoned: bool,
}

/// A repeat line in progress: its period, the operations it stands for so
/// far, the line index it will occupy, and the stamps of its stamped
/// operations.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Run {
    pub(crate) period: usize,
    pub(crate) count: u64,
    pub(crate) line: u64,
    pub(crate) stamps: Stamps,
}

/// A repeat line's stamp progression so far (spec 16): the first stamp,
/// the step (known from the second), and how many stamped operations it
/// holds — one progression per unit, for a Block with several.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Stamps {
    first: Option<Stamp>,
    step: Option<Stamp>,
    count: u64,
}

/// `b − a` unit by unit, when `b` is at or past `a` in every unit of the
/// same shape (a progression's step).
fn step_between(a: &Stamp, b: &Stamp) -> Option<Stamp> {
    match (a, b) {
        (Stamp::One(a), Stamp::One(b)) => b.checked_sub(*a).map(Stamp::One),
        (Stamp::Units(a), Stamp::Units(b)) if a.len() == b.len() => a
            .iter()
            .map(|(unit, n)| Some((unit.clone(), b.get(unit)?.checked_sub(*n)?)))
            .collect::<Option<_>>()
            .map(Stamp::Units),
        _ => None,
    }
}

/// `first + count × step`, unit by unit.
fn stepped(first: &Stamp, step: &Stamp, count: u64) -> Option<Stamp> {
    let at = |f: u64, s: u64| f.checked_add(count.checked_mul(s)?);
    match (first, step) {
        (Stamp::One(f), Stamp::One(s)) => at(*f, *s).map(Stamp::One),
        (Stamp::Units(f), Stamp::Units(s)) => f
            .iter()
            .map(|(unit, f)| Some((unit.clone(), at(*f, *s.get(unit)?)?)))
            .collect::<Option<_>>()
            .map(Stamp::Units),
        _ => None,
    }
}

impl Stamps {
    /// Whether an operation stamped `stamp` (or not stamped) continues the
    /// progression — in every unit.
    fn fits(&self, stamp: Option<&Stamp>) -> bool {
        let Some(stamp) = stamp else { return true };
        match (&self.first, &self.step) {
            (None, _) => true,
            (Some(first), None) => step_between(first, stamp).is_some(),
            (Some(first), Some(step)) => stepped(first, step, self.count).as_ref() == Some(stamp),
        }
    }

    /// Count an operation that fits.
    fn take(&mut self, stamp: Option<&Stamp>) {
        let Some(stamp) = stamp else { return };
        match (&self.first, &self.step) {
            (None, _) => self.first = Some(stamp.clone()),
            (Some(first), None) => self.step = step_between(first, stamp),
            _ => {}
        }
        self.count += 1;
    }

    /// The progression as a repeat line holds it, when it has a stamp.
    fn to_value(&self) -> Option<Value> {
        let first = self.first.as_ref()?;
        let one = |first: u64, step: u64| {
            Value::Map(std::collections::BTreeMap::from([
                ("first".to_string(), Value::Unsigned(first)),
                ("step".to_string(), Value::Unsigned(step)),
            ]))
        };
        Some(match first {
            Stamp::One(first) => one(
                *first,
                match &self.step {
                    Some(Stamp::One(step)) => *step,
                    _ => 0,
                },
            ),
            Stamp::Units(firsts) => Value::Map(
                firsts
                    .iter()
                    .map(|(unit, first)| {
                        let step = match &self.step {
                            Some(Stamp::Units(steps)) => steps.get(unit).copied().unwrap_or(0),
                            _ => 0,
                        };
                        (unit.clone(), one(*first, step))
                    })
                    .collect(),
            ),
        })
    }
}

impl Run {
    /// The repeat line.
    fn to_value(&self) -> Value {
        let mut map = std::collections::BTreeMap::new();
        map.insert("count".to_string(), Value::Unsigned(self.count));
        map.insert("op".to_string(), Value::from(REPEAT_RECORD));
        map.insert("period".to_string(), Value::Unsigned(self.period as u64));
        if let Some(stamps) = self.stamps.to_value() {
            map.insert("stamp".to_string(), stamps);
        }
        let mut value = Value::Map(map);
        value.normalize();
        value
    }
}

/// What to do with one recorded operation.
#[derive(Debug, PartialEq)]
pub(crate) enum Step {
    /// It joins the repeat line in progress.
    Join,
    /// It joins the repeat line in progress, which is now full: write it.
    Fill(Run),
    /// End `ended` (write it, when there is one), then write the operation
    /// as its own line.
    Plain { ended: Option<Run> },
    /// End `ended` (write it, when there is one), then start a repeat line
    /// of `period` at the next line, standing for this operation.
    Start { ended: Option<Run>, period: usize },
}

impl RunEncoder {
    /// Decide where `entry` goes; the encoder now counts it.
    pub(crate) fn step(&mut self, entry: &Value) -> Step {
        if self.streak.is_empty() {
            self.streak = vec![0; MAX_REPEAT_PERIOD];
        }
        // Stamps are not identity (spec 16): a stamped repeat holds them
        // as a progression instead.
        let stamp = stamp_of(entry);
        let entry = &identity(entry);
        self.last_stamp = stamp.clone();
        let len = self.recent.len();
        for k in 1..=MAX_REPEAT_PERIOD {
            let same = k <= len && self.recent[len - k].semantic_eq(entry);
            // Saturating past any period: only `streak > k` is asked.
            self.streak[k - 1] = if same {
                (self.streak[k - 1] + 1).min(MAX_REPEAT_PERIOD as u64 + 1)
            } else {
                0
            };
        }
        self.recent.push_back(entry.clone());
        if self.recent.len() > MAX_REPEAT_PERIOD {
            self.recent.pop_front();
        }
        if let Some(run) = &mut self.run {
            if self.streak[run.period - 1] > 0 && !run.stamps.fits(stamp.as_ref()) {
                // Off the progression: the operation is its own line.
                return Step::Plain {
                    ended: self.run.take(),
                };
            }
            if self.streak[run.period - 1] > 0 {
                run.stamps.take(stamp.as_ref());
                run.count += 1;
                if run.count >= RECORDED_REPEAT_LIMIT {
                    let full = run.clone();
                    self.run = None;
                    return Step::Fill(full);
                }
                return Step::Join;
            }
        }
        let ended = self.run.take();
        match (1..=MAX_REPEAT_PERIOD).find(|k| self.streak[k - 1] > *k as u64) {
            Some(period) => Step::Start { ended, period },
            None => Step::Plain { ended },
        }
    }

    /// Begin the repeat line a [`Step::Start`] called for, at `line`.
    pub(crate) fn begin(&mut self, period: usize, line: u64) {
        let mut stamps = Stamps::default();
        stamps.take(self.last_stamp.as_ref());
        self.run = Some(Run {
            period,
            count: 1,
            line,
            stamps,
        });
    }

    /// End the repeat line in progress (a class record comes next, or the
    /// recording ends): the line to write, if there is one.
    pub(crate) fn end(&mut self) -> Option<Run> {
        self.run.take()
    }

    /// The line index of the repeat line in progress.
    pub(crate) fn running(&self) -> Option<u64> {
        self.run.as_ref().map(|run| run.line)
    }

    /// An append failed: forget everything counted and record nothing more
    /// (the log may hold a line the encoder counted, or miss one).
    pub(crate) fn poison(&mut self) {
        self.recent.clear();
        self.streak.iter_mut().for_each(|s| *s = 0);
        self.run = None;
        self.poisoned = true;
    }

    /// Refuse to record once an append has failed.
    fn check(&self) -> Result<(), Error> {
        if self.poisoned {
            return Err(Error::store(
                "transcript",
                "record",
                "an earlier append failed; the recording is closed",
            ));
        }
        Ok(())
    }
}

/// The end of a recording: the repeat line a recording still holds when its
/// block's run ends, written after the run ([`BlockTranscript::tail`]).
pub(crate) struct TranscriptTail {
    log: HostStore,
    encoder: Arc<std::sync::Mutex<RunEncoder>>,
}

impl TranscriptTail {
    /// Write the repeat line in progress, if there is one.
    pub(crate) async fn finish(self) -> Result<(), Error> {
        let ended = {
            let mut encoder = lock(&self.encoder);
            encoder.check()?;
            encoder.end()
        };
        match ended {
            Some(run) => append(&self.log, &self.encoder, run.to_value()).await,
            None => Ok(()),
        }
    }
}

/// Append one line; a failure poisons the encoder, so nothing written
/// after it can disagree with what the encoder counted.
async fn append(
    log: &HostStore,
    encoder: &std::sync::Mutex<RunEncoder>,
    line: Value,
) -> Result<(), Error> {
    let written = write_line(log, line).await;
    if written.is_err() {
        lock(encoder).poison();
    }
    written
}

fn lock(encoder: &std::sync::Mutex<RunEncoder>) -> std::sync::MutexGuard<'_, RunEncoder> {
    encoder.lock().unwrap_or_else(|e| e.into_inner())
}

async fn write_line(log: &HostStore, line: Value) -> Result<(), Error> {
    log.write(&path!("append"), Record::parsed(line)).await?;
    Ok(())
}

/// One recorded operation, as a replay answers from it: a boundary
/// operation's entry, or a turn-driven Block's turn or turned line
/// (spec 16).
#[derive(Debug, Clone)]
pub(crate) enum Recorded {
    Entry(Box<TranscriptEntry>),
    Turn {
        budget: u64,
        /// The limits armed with `turn_limit`, by unit (spec 16, *Turn
        /// lines*); empty when there were none.
        limits: std::collections::BTreeMap<String, u64>,
        woke: Value,
        /// The clock advance the line carries (spec 16, *Clock advances*).
        advance_ns: u64,
    },
    Turned {
        result: i64,
        stamp: Option<Stamp>,
        advance_ns: u64,
    },
}

/// A turn's inputs as its turn line records them: its budget (in the
/// primary unit), the limits it was given in other units, and its `woke`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TurnInputs {
    pub(crate) budget: u64,
    pub(crate) limits: std::collections::BTreeMap<String, u64>,
    pub(crate) woke: Value,
}

impl Recorded {
    /// Read one operation line.
    fn from_value(line: Value) -> Result<Recorded, Error> {
        let op = match line.get(&path!("op")) {
            Some(Value::String(op)) => op.clone(),
            _ => return Ok(Recorded::Entry(from_value(line)?)),
        };
        let unsigned = |field: &str| match line.get(&Path::parse(field).ok()?) {
            Some(Value::Integer(n)) => u64::try_from(*n).ok(),
            Some(Value::Unsigned(n)) => Some(*n),
            _ => None,
        };
        let malformed = || Error::store("transcript", "replay", format!("malformed {op} line"));
        match op.as_str() {
            TURN_RECORD => Ok(Recorded::Turn {
                budget: unsigned("budget").ok_or_else(malformed)?,
                limits: match line.get(&path!("limits")) {
                    None => Default::default(),
                    Some(Value::Map(limits)) => limits
                        .iter()
                        .map(|(unit, n)| Some((unit.clone(), self::unsigned(n)?)))
                        .collect::<Option<_>>()
                        .ok_or_else(malformed)?,
                    Some(_) => return Err(malformed()),
                },
                woke: line.get(&path!("woke")).cloned().ok_or_else(malformed)?,
                advance_ns: advance_of(&line).ok_or_else(malformed)?,
            }),
            TURNED_RECORD => Ok(Recorded::Turned {
                result: match line.get(&path!("result")) {
                    Some(Value::Integer(n)) => *n,
                    Some(Value::Unsigned(n)) => i64::try_from(*n).map_err(|_| malformed())?,
                    _ => return Err(malformed()),
                },
                stamp: match line.get(&path!("stamp")) {
                    None => None,
                    Some(stamp) => Some(Stamp::from_value(stamp).ok_or_else(malformed)?),
                },
                advance_ns: advance_of(&line).ok_or_else(malformed)?,
            }),
            _ => Ok(Recorded::Entry(from_value(line)?)),
        }
    }

    /// The clock advance its line carries, in nanoseconds.
    fn advance_ns(&self) -> u64 {
        match self {
            Recorded::Entry(entry) => entry.advance_ns.unwrap_or(0),
            Recorded::Turn { advance_ns, .. } | Recorded::Turned { advance_ns, .. } => *advance_ns,
        }
    }

    /// Its stamp, if it carries one (a turn line never does).
    fn stamp(&self) -> Option<&Stamp> {
        match self {
            Recorded::Entry(entry) => entry.stamp.as_ref(),
            Recorded::Turn { .. } => None,
            Recorded::Turned { stamp, .. } => stamp.as_ref(),
        }
    }

    /// The same operation carrying `stamp` (a repeat line's progression).
    fn restamped(&self, stamp: Option<Stamp>) -> Recorded {
        let mut recorded = self.clone();
        match &mut recorded {
            Recorded::Entry(entry) => entry.stamp = stamp,
            Recorded::Turned { stamp: own, .. } => *own = stamp,
            Recorded::Turn { .. } => {}
        }
        recorded
    }

    /// The `j`th operation (from 0) of a repeat line over `cycle`, its
    /// stamp taken from the line's progression (none without one).
    fn repeated(cycle: &[Arc<Recorded>], j: u64, stamps: Option<&Progression>) -> Arc<Recorded> {
        let template = &cycle[(j % cycle.len() as u64) as usize];
        if template.stamp().is_none() {
            return template.clone();
        }
        let stamp = stamps.map(|progression| {
            let marks: Vec<bool> = cycle.iter().map(|op| op.stamp().is_some()).collect();
            progression.nth(stamped_before(&marks, j))
        });
        Arc::new(template.restamped(stamp))
    }

    /// What a divergence report calls it.
    fn describe(&self) -> String {
        match self {
            Recorded::Entry(entry) => format!("{} {}", entry.op, entry.path),
            Recorded::Turn { budget, .. } => format!("a turn of budget {budget}"),
            Recorded::Turned { result, .. } => format!("a turn's end (result {result})"),
        }
    }
}

/// A turn line's value: `limits` only when the turn had some.
fn turn_line(inputs: &TurnInputs) -> Value {
    let mut map = std::collections::BTreeMap::from([
        ("budget".to_string(), Value::Unsigned(inputs.budget)),
        ("op".to_string(), Value::from(TURN_RECORD)),
        ("woke".to_string(), inputs.woke.clone()),
    ]);
    if !inputs.limits.is_empty() {
        map.insert(
            "limits".to_string(),
            Value::Map(
                inputs
                    .limits
                    .iter()
                    .map(|(unit, n)| (unit.clone(), Value::Unsigned(*n)))
                    .collect(),
            ),
        );
    }
    let mut line = Value::Map(map);
    line.normalize();
    line
}

/// A turned line's value.
fn turned_line(result: i32, stamp: Option<&Stamp>) -> Value {
    let mut map = std::collections::BTreeMap::from([
        ("op".to_string(), Value::from(TURNED_RECORD)),
        ("result".to_string(), Value::Integer(i64::from(result))),
    ]);
    if let Some(stamp) = stamp {
        map.insert("stamp".to_string(), stamp.to_value());
    }
    let mut line = Value::Map(map);
    line.normalize();
    line
}

/// One line of a replayed transcript.
#[derive(Clone)]
pub(crate) enum Line {
    /// An operation, at its line index in the log.
    Op(u64, Arc<Recorded>),
    /// A repeat line, at its line index: `count` operations, the `j`th
    /// (from 0) answered by `cycle[j % cycle.len()]`; `at` of them consumed.
    Repeat {
        line: u64,
        cycle: Vec<Arc<Recorded>>,
        count: u64,
        at: u64,
        /// The stamp progression of its stamped operations (spec 16).
        stamps: Option<Progression>,
    },
    /// A class record.
    Class(Pin),
    /// A clock record: the scheduler's passage of time, in ticks.
    Clock(u64),
}

impl Line {
    /// The operations this line stands for (none, for a class or clock
    /// record).
    fn operations(&self) -> u64 {
        match self {
            Line::Op(..) => 1,
            Line::Repeat { count, at, .. } => count - at,
            Line::Class(_) | Line::Clock(_) => 0,
        }
    }
}

/// One transcript line in the spec 12 interchange form (*The Interop
/// Format*): plain JSON — except that a line holding a byte string
/// anywhere is a tagged Value JSON v1 line, since plain JSON would render
/// the bytes as an array of numbers and a replay would read back an array.
/// `fw --record` writes every line tagged; this is the form for hosts and
/// fixtures that exchange plain lines.
#[doc(hidden)] // the test backings' line form; not a supported API
pub fn interchange_line(entry: &Value) -> Result<String, Error> {
    use structfs_core_store::{Codec, Format};
    if holds_bytes(entry) {
        let tagged = structfs_serde_store::ValueJsonCodec.encode(entry, &Format::VALUE_JSON)?;
        return String::from_utf8(tagged.to_vec())
            .map_err(|e| Error::encode(Format::VALUE_JSON, e.to_string()));
    }
    serde_json::to_string(entry).map_err(|e| Error::encode(Format::JSON, e.to_string()))
}

/// Read one transcript line in either form: tagged Value JSON v1 when it
/// is one, plain JSON otherwise.
#[doc(hidden)] // the test backings' line form; not a supported API
pub fn parse_line(line: &str) -> Result<Value, Error> {
    use structfs_core_store::{Codec, Format};
    if line.trim_start().starts_with("[\"structfs-value\"") {
        return structfs_serde_store::ValueJsonCodec.decode(
            &bytes::Bytes::copy_from_slice(line.as_bytes()),
            &Format::VALUE_JSON,
        );
    }
    serde_json::from_str(line).map_err(|e| Error::decode(Format::JSON, e.to_string()))
}

/// Whether a byte string appears anywhere in `value`.
fn holds_bytes(value: &Value) -> bool {
    match value {
        Value::Bytes(_) => true,
        Value::Array(items) => items.iter().any(holds_bytes),
        Value::Map(entries) => entries.values().any(holds_bytes),
        _ => false,
    }
}

/// The write-payload digest: fnv1a-64 over the record's canonical JSON,
/// hex. Not cryptographic — it detects divergence, it doesn't defend
/// against an adversary who owns the transcript anyway. A byte string
/// renders as the array of its byte values (spec 12), so the digest does
/// not tell a byte string from the array of the same numbers.
pub(crate) fn digest(data: &Record) -> Option<String> {
    let rendered = serde_json::to_string(data).ok()?;
    Some(format!("{:016x}", crate::hash::fnv1a(rendered.as_bytes())))
}

/// What the world said. `Found`/`Absent` answer reads, `Wrote` answers
/// writes, and `Failed` answers either — refusals are answers too.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TranscriptAnswer {
    Found(Record),
    Absent,
    Wrote(Path),
    Failed(TranscriptError),
}

/// An error as the transcript holds it: the typed kind (so replayed code
/// branches the same way — see [`ErrorKind::label`]) plus the error's own
/// message and whatever structured detail typed reconstruction needs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TranscriptError {
    pub kind: String,
    pub message: String,
    /// `not_found` / `no_route`: the path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<Path>,
    /// `invalid_path`: the offending component.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub component: Option<String>,
    /// `invalid_path`: the component's position.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<u64>,
    /// `codec`: the portable codec diagnostic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec: Option<CodecDiagnostic>,
}

pub(crate) fn error_to_transcript(error: &Error) -> TranscriptError {
    let parts = ErrorParts::of(error);
    let (component, position) = match parts.component {
        Some((component, position)) => (Some(component), Some(position)),
        None => (None, None),
    };
    TranscriptError {
        kind: parts.kind.label().to_string(),
        message: parts.message,
        path: parts.path,
        component,
        position,
        codec: parts.codec,
    }
}

fn transcript_to_error(transcript: TranscriptError) -> Error {
    ErrorParts {
        kind: ErrorKind::from_label(&transcript.kind),
        message: transcript.message,
        path: transcript.path,
        component: transcript
            .component
            .map(|component| (component, transcript.position.unwrap_or(0))),
        codec: transcript.codec,
    }
    .into_error("transcript", "replayed")
}

/// Every entry of an append-log store, in order — a transcript or a
/// session log. Reads the `entries/from/{n}` pages (`{items, next, done}`)
/// from cursor 0, following each page's `next`, until a page comes back
/// empty: a live log is never `done`, so an empty page is "caught up".
pub async fn read_log(log: &HostStore) -> Result<Vec<Value>, Error> {
    let mut paging = LogPaging::default();
    loop {
        let page = log.read(&paging.at()).await?;
        if paging.take(page)? {
            return Ok(paging.entries);
        }
    }
}

/// [`read_log`] for a synchronous store held directly (the `fw` CLI's
/// session log): the same paging, the same validation.
pub fn read_log_sync(log: &mut impl structfs_core_store::Reader) -> Result<Vec<Value>, Error> {
    let mut paging = LogPaging::default();
    loop {
        let page = log.read(&paging.at())?;
        if paging.take(page)? {
            return Ok(paging.entries);
        }
    }
}

/// The paging walk both [`read_log`] flavours share.
#[derive(Default)]
struct LogPaging {
    cursor: u64,
    entries: Vec<Value>,
}

impl LogPaging {
    /// The page to read next.
    fn at(&self) -> Path {
        path!("entries/from").child(structfs_core_store::PathComponent::from(self.cursor))
    }

    /// Take one page; true once the log is drained (an empty page).
    fn take(&mut self, page: Option<Record>) -> Result<bool, Error> {
        let malformed =
            |what: &str| Error::store("log", "read", format!("not an append log: {what}"));
        let page = page
            .ok_or_else(|| malformed("no entries/from/{n} pages"))?
            .into_value(&structfs_core_store::NoCodec)?;
        let Value::Map(mut page) = page else {
            return Err(malformed("a page is not a map"));
        };
        let Some(Value::Array(items)) = page.remove("items") else {
            return Err(malformed("a page has no items array"));
        };
        if items.is_empty() {
            return Ok(true);
        }
        let next = match page.get("next") {
            Some(Value::Integer(next)) => u64::try_from(*next).ok(),
            Some(Value::Unsigned(next)) => Some(*next),
            _ => None,
        }
        .filter(|next| *next > self.cursor)
        .ok_or_else(|| malformed("a page's next cursor does not advance"))?;
        self.entries.extend(items);
        self.cursor = next;
        Ok(false)
    }
}

/// One block's transcript, held by its [`crate::Namespace`].
pub(crate) enum BlockTranscript {
    Recording {
        log: HostStore,
        /// Lines appended or reserved so far (operations, repeat lines and
        /// class records) — the next line's index. The repeat line in
        /// progress has its index reserved before it is written.
        lines: u64,
        /// Keep `effect` writes' payloads on the transcript.
        effect_payloads: bool,
        /// Run detection, shared with the [`TranscriptTail`] that writes the
        /// repeat line still in progress when the run ends.
        encoder: Arc<std::sync::Mutex<RunEncoder>>,
        /// The stamp the next operation carries ([`Self::set_stamp`]).
        stamp: Option<Stamp>,
        /// The clock advance, in nanoseconds, the next operation line
        /// carries ([`Self::record_clock`]).
        advance_ns: u64,
        /// Operations recorded so far ([`Self::cursor`]).
        operations: u64,
    },
    Replaying {
        /// Operation entries and repeat lines, with the class records that
        /// precede them.
        entries: VecDeque<Line>,
        /// The line index of the last operation consumed — what a replay
        /// that runs out reports.
        last: Option<u64>,
        /// The line the most recent operation consumed, if it consumed
        /// one — what its session-log `entry` links to.
        linked: Option<u64>,
        /// Seek mode: hand off to live execution when the entries run
        /// out, instead of failing the run.
        then_live: bool,
        /// Operation entries not yet consumed, shared with whoever judges
        /// the run when it ends ([`BlockTranscript::unconsumed`]).
        left: Arc<AtomicUsize>,
        /// The first divergence, once the run left its transcript: every
        /// later operation fails with it, and the run fails with it however
        /// the block took the error ([`BlockTranscript::divergence`]).
        diverged: Arc<std::sync::Mutex<Option<String>>>,
        /// A shutdown was requested of the block: running out is then the
        /// recorded run's end, not a divergence.
        shutting_down: bool,
        /// The live stamp of the next operation, compared with the
        /// recorded one ([`Self::set_stamp`]).
        stamp: Option<Stamp>,
        /// The replay key the transcript's compat record declares.
        compat: Option<String>,
        /// The units its compat record declares, in index order (`None`:
        /// one unit).
        units: Option<Vec<String>>,
        /// A seek to a unit not yet landed ([`Self::seeking_stamp`]).
        unit: Option<UnitSeek>,
        /// A restored Block's replay to an operation horizon: the
        /// splitmix64 words and clock ticks its replayed operations
        /// consumed, to fast-forward its seeded sources by once its
        /// checkpoint's sources are in ([`Self::take_forward`]).
        forward: Option<(u64, u64)>,
        /// A restored Block's replay: the checkpoint's cursor, and the
        /// operations loaded past it ([`Self::position`]).
        origin: Option<(u64, u64)>,
        /// The virtual-clock ticks the operations (and older clock
        /// records) consumed so far stand for: where a seek's fast-forward
        /// would put the clock now (spec 16, *The `time` unit*).
        clock_ticks: u64,
    },
    /// A seek that reached its horizon: the block runs live, the
    /// transcript inert.
    HandedOff,
}

/// What a seek's replayed prefix consumed and touched — computed before
/// the block runs, to fast-forward seeded sources and to refuse unsound
/// handoffs.
pub(crate) struct PreambleProfile {
    /// splitmix64 words the prefix drew from `/iso/random`.
    pub(crate) entropy_words: u64,
    /// Virtual-clock ticks the prefix consumed from `/iso/time`.
    pub(crate) clock_ticks: u64,
    /// The first effect into a wired (non-iso) target, with its entry
    /// index — present means the handoff is unsound and must be refused.
    pub(crate) peer_write: Option<(u64, Path)>,
}

impl BlockTranscript {
    /// Record to `log`, keeping `effect` writes' payloads when
    /// `effect_payloads` (otherwise only their digests).
    pub(crate) fn recording(log: HostStore, effect_payloads: bool) -> Self {
        BlockTranscript::Recording {
            log,
            lines: 0,
            effect_payloads,
            encoder: Arc::default(),
            stamp: None,
            advance_ns: 0,
            operations: 0,
        }
    }

    /// The operations recorded so far (spec 12's operation count, which a
    /// checkpoint's `cursor` holds); `None` unless recording.
    pub(crate) fn cursor(&self) -> Option<u64> {
        match self {
            BlockTranscript::Recording { operations, .. } => Some(*operations),
            _ => None,
        }
    }

    /// The clock advance the next recorded operation line carries, not
    /// taken (a checkpoint holds it).
    pub(crate) fn pending_advance(&self) -> u64 {
        match self {
            BlockTranscript::Recording { advance_ns, .. } => *advance_ns,
            _ => 0,
        }
    }

    /// The Block's `turn_stamp` for the operation about to be recorded or
    /// replayed (spec 16, *Stamps on entries*).
    pub(crate) fn set_stamp(&mut self, current: Option<Stamp>) {
        match self {
            BlockTranscript::Recording { stamp, .. } | BlockTranscript::Replaying { stamp, .. } => {
                *stamp = current
            }
            BlockTranscript::HandedOff => {}
        }
    }

    /// The replay key a replayed transcript's compat record declares.
    pub(crate) fn replay_key(&self) -> Option<&str> {
        match self {
            BlockTranscript::Replaying { compat, .. } => compat.as_deref(),
            _ => None,
        }
    }

    /// The units a replayed transcript's compat record declares, in index
    /// order (`None`: one unit, spec 16, *The replay key*).
    pub(crate) fn units(&self) -> Option<&[String]> {
        match self {
            BlockTranscript::Replaying { units, .. } => units.as_deref(),
            _ => None,
        }
    }

    /// Write the compat record (spec 16, *The replay key*): the first line
    /// of a recording whose artifact declares a replay key `key` or several
    /// `units` (in index order). Not an operation.
    pub(crate) async fn record_compat(
        &mut self,
        key: Option<&str>,
        units: Option<&[String]>,
    ) -> Result<(), Error> {
        let BlockTranscript::Recording {
            log,
            lines,
            encoder,
            ..
        } = self
        else {
            return Ok(());
        };
        if key.is_none() && units.is_none() {
            return Ok(());
        }
        let mut record =
            std::collections::BTreeMap::from([("op".to_string(), Value::from(COMPAT_RECORD))]);
        if let Some(key) = key {
            record.insert("replay_key".to_string(), Value::from(key));
        }
        if let Some(units) = units {
            record.insert(
                "units".to_string(),
                Value::Array(units.iter().map(|u| Value::from(u.as_str())).collect()),
            );
        }
        append(log, encoder, Value::Map(record)).await?;
        *lines += 1;
        Ok(())
    }

    fn current_stamp(&self) -> Option<Stamp> {
        match self {
            BlockTranscript::Recording { stamp, .. } | BlockTranscript::Replaying { stamp, .. } => {
                stamp.clone()
            }
            BlockTranscript::HandedOff => None,
        }
    }

    /// A recording's tail: what writes its repeat line in progress once the
    /// block's run has ended (a recording ends with it).
    pub(crate) fn tail(&self) -> Option<TranscriptTail> {
        match self {
            BlockTranscript::Recording { log, encoder, .. } => Some(TranscriptTail {
                log: log.clone(),
                encoder: encoder.clone(),
            }),
            _ => None,
        }
    }

    /// Whether operations are classified at all: while recording, or
    /// replaying (a seek's prefix included) — never once handed off.
    pub(crate) fn classifies(&self) -> bool {
        !matches!(self, BlockTranscript::HandedOff)
    }

    /// Whether an `effect` write's payload goes on the transcript.
    pub(crate) fn keeps_effect_payloads(&self) -> bool {
        matches!(
            self,
            BlockTranscript::Recording {
                effect_payloads: true,
                ..
            }
        )
    }

    /// The line index of the operation a replay consumed last — what its
    /// session-log entry links to (recording, [`Self::record_read`] and
    /// [`Self::record_write`] return it).
    pub(crate) fn last_line(&self) -> Option<u64> {
        match self {
            BlockTranscript::Replaying { linked, .. } => *linked,
            _ => None,
        }
    }

    /// Whether a seek's replay has reached its horizon and the next
    /// operation should run live. The caller flips the transcript to
    /// [`BlockTranscript::HandedOff`] when this answers true.
    pub(crate) fn handoff_ready(&self) -> bool {
        // A seek to a unit hands off only once it has landed.
        matches!(
            self,
            BlockTranscript::Replaying {
                left,
                then_live: true,
                unit: None,
                ..
            } if left.load(Ordering::SeqCst) == 0
        )
    }

    /// The replay's count of unconsumed operation entries, for judging the
    /// run when it ends: a replay that stops short of the recorded run
    /// fails (spec 12).
    pub(crate) fn unconsumed(&self) -> Option<Arc<AtomicUsize>> {
        match self {
            BlockTranscript::Replaying { left, .. } => Some(left.clone()),
            _ => None,
        }
    }

    /// The replay's divergence, for judging the run when it ends: a run
    /// that diverged fails with it, whatever the block did with the error
    /// its operation returned (spec 12).
    pub(crate) fn divergence(&self) -> Option<Arc<std::sync::Mutex<Option<String>>>> {
        match self {
            BlockTranscript::Replaying { diverged, .. } => Some(diverged.clone()),
            _ => None,
        }
    }

    /// Append the class records of `pins` (spec 12: classes are pinned in
    /// the transcript, before the operation they first classified). They
    /// are not operations (seek horizons do not count them), but each is a
    /// line of the log.
    pub(crate) async fn record_pins(&mut self, pins: Vec<Pin>) -> Result<(), Error> {
        let BlockTranscript::Recording {
            log,
            lines,
            encoder,
            ..
        } = self
        else {
            return Ok(());
        };
        if pins.is_empty() {
            return Ok(());
        }
        // A class record ends the repeat line in progress: it is written
        // (at the index it reserved) before the record.
        let ended = {
            let mut encoder = lock(encoder);
            encoder.check()?;
            encoder.end()
        };
        if let Some(run) = ended {
            append(log, encoder, run.to_value()).await?;
        }
        for pin in pins {
            append(log, encoder, pin.to_value()).await?;
            *lines += 1;
        }
        Ok(())
    }

    /// Record a clock advance (spec 16, *Clock advances*): the Block's
    /// virtual clock advanced by `advance_ns` since its last line, by the
    /// scheduler's passage of time or a virtual wake-set deadline, with no
    /// operation accounting for it. The next operation line carries it (as
    /// `advance_ns`, part of its identity), so a seek whose prefix holds
    /// that line adds it back, and an idle loop that passes the same time
    /// every round still repeats.
    pub(crate) fn record_clock(&mut self, advance_ns: i64) {
        if let BlockTranscript::Recording {
            advance_ns: due, ..
        } = self
        {
            *due = due.saturating_add(u64::try_from(advance_ns).unwrap_or(0));
        }
    }

    /// The class records that come next, before the next operation entry
    /// (clock records among them are passed over: a replay answers clock
    /// reads from the transcript).
    pub(crate) fn take_pins(&mut self) -> Vec<Pin> {
        let BlockTranscript::Replaying {
            entries,
            clock_ticks,
            ..
        } = self
        else {
            return Vec::new();
        };
        let mut pins = Vec::new();
        while let Some(Line::Class(_) | Line::Clock(_)) = entries.front() {
            match entries.pop_front() {
                Some(Line::Class(pin)) => pins.push(pin),
                Some(Line::Clock(ticks)) => *clock_ticks = clock_ticks.saturating_add(ticks),
                _ => {}
            }
        }
        pins
    }

    /// The virtual-clock ticks the replay has consumed so far.
    pub(crate) fn replayed_ticks(&self) -> u64 {
        match self {
            BlockTranscript::Replaying { clock_ticks, .. } => *clock_ticks,
            _ => 0,
        }
    }

    /// The clock advance the next recorded operation line carries, in
    /// nanoseconds (0 without one, or with no line left).
    pub(crate) fn next_advance(&self) -> u64 {
        self.peek().map_or(0, |(_, recorded)| recorded.advance_ns())
    }

    /// Whether this is a seek's prefix, which hands off to live execution.
    pub(crate) fn hands_off(&self) -> bool {
        matches!(
            self,
            BlockTranscript::Replaying {
                then_live: true,
                ..
            }
        )
    }

    /// Load a transcript prefix for seek-then-live: replay `to` entries
    /// (`None` = all of them), then hand off instead of failing.
    pub(crate) async fn seeking(log: HostStore, to: Option<u64>) -> Result<Self, Error> {
        Self::seeking_prefix(log, to, false).await
    }

    /// [`Self::seeking`] for a Block that is not a pausing seek's target
    /// (spec 16, *Seek to a unit*): its horizon is rounded up to its next
    /// boundary — past the turned line of a turn it falls inside — so it
    /// hands off between turns, where the held instance stops it.
    pub(crate) async fn seeking_to_boundary(
        log: HostStore,
        to: Option<u64>,
    ) -> Result<Self, Error> {
        Self::seeking_prefix(log, to, true).await
    }

    async fn seeking_prefix(log: HostStore, to: Option<u64>, round: bool) -> Result<Self, Error> {
        let mut loaded = Self::replaying(log).await?;
        let BlockTranscript::Replaying {
            entries,
            then_live,
            left,
            ..
        } = &mut loaded
        else {
            unreachable!("replaying() builds Replaying");
        };
        if let Some(horizon) = to {
            let horizon = match round {
                true => next_boundary(entries, horizon),
                false => horizon,
            };
            let ops = truncate_prefix(entries, horizon);
            // A horizon past the transcript's end names a state the
            // recording does not hold (its tail lost, or the wrong
            // transcript): refused, never handed off early.
            if ops < horizon {
                return Err(Error::conflict(format!(
                    "cannot seek to operation {horizon}: the transcript holds only {ops} \
                     operations"
                )));
            }
            left.store(usize::try_from(ops).unwrap_or(usize::MAX), Ordering::SeqCst);
        }
        *then_live = true;
        Ok(loaded)
    }

    /// Load a transcript for a seek to a unit (spec 16, *Seek to a unit*):
    /// replay it turn by turn until the Block reaches `point` (the driver
    /// splits the turn that crosses it), then hand off. Where that is is
    /// found online, so the transcript is kept whole until the landing
    /// ([`Self::land`]).
    pub(crate) async fn seeking_stamp(
        log: HostStore,
        point: UnitPoint,
        pause: bool,
    ) -> Result<Self, Error> {
        let mut loaded = Self::replaying(log).await?;
        let BlockTranscript::Replaying {
            entries,
            then_live,
            left,
            unit,
            ..
        } = &mut loaded
        else {
            unreachable!("replaying() builds Replaying");
        };
        *then_live = true;
        *unit = Some(UnitSeek {
            point,
            pause,
            total: left.load(Ordering::SeqCst) as u64,
            lines: entries.clone(),
        });
        Ok(loaded)
    }

    /// Load a transcript for a restored Block (spec 16, *Restoring*,
    /// `replay`): its first `cursor` operations are the checkpoint's state,
    /// so they are passed over (their class records kept, for the rest).
    /// Without `until`, the rest is replayed to the transcript's end. With
    /// one, the replay hands off live there, as a seek does: at operation
    /// `n` (a prefix that writes to a wired peer is refused, as a seek's
    /// is, and what it consumed is kept for [`Self::take_forward`]), or
    /// once landed at a stamp ([`Self::seeking_stamp`]'s landing). A cursor,
    /// or an operation horizon, past the end is `conflict`, and so is a
    /// horizon before the cursor.
    pub(crate) async fn replaying_from(
        log: HostStore,
        cursor: u64,
        until: Option<crate::checkpoint::Until>,
        resumes: impl Fn(&Path) -> bool,
    ) -> Result<Self, Error> {
        let mut loaded = Self::replaying(log).await?;
        let BlockTranscript::Replaying {
            entries,
            left,
            then_live,
            unit,
            forward,
            ..
        } = &mut loaded
        else {
            unreachable!("replaying() builds Replaying");
        };
        let skipped = skip_prefix(entries, cursor);
        if skipped < cursor {
            return Err(Error::conflict(format!(
                "cannot replay from operation {cursor}: the transcript holds only {skipped} \
                 operations"
            )));
        }
        let mut rest = (left.load(Ordering::SeqCst) as u64).saturating_sub(skipped);
        match until {
            None => {}
            Some(crate::checkpoint::Until::Operations(n)) => {
                let Some(span) = n.checked_sub(cursor) else {
                    return Err(Error::conflict(format!(
                        "cannot replay until operation {n}: it is before the checkpoint's \
                         cursor, operation {cursor}"
                    )));
                };
                let kept = truncate_prefix(entries, span);
                if kept < span {
                    return Err(Error::conflict(format!(
                        "cannot replay until operation {n}: the transcript holds only {} \
                         operations",
                        cursor + kept
                    )));
                }
                let profile = profile_of(entries, resumes);
                if let Some((index, at)) = profile.peer_write {
                    return Err(Error::conflict(format!(
                        "cannot replay until operation {n}: entry {index} writes to '{at}', \
                         an effect the live world will not hold"
                    )));
                }
                *forward = Some((profile.entropy_words, profile.clock_ticks));
                rest = span;
                *then_live = true;
            }
            Some(crate::checkpoint::Until::Point(point)) => {
                *then_live = true;
                *unit = Some(UnitSeek {
                    point,
                    pause: false,
                    total: rest,
                    lines: entries.clone(),
                });
            }
        }
        left.store(
            usize::try_from(rest).unwrap_or(usize::MAX),
            Ordering::SeqCst,
        );
        if let BlockTranscript::Replaying { origin, .. } = &mut loaded {
            *origin = Some((cursor, rest));
        }
        Ok(loaded)
    }

    /// A restored Block's place in its transcript: the checkpoint's cursor
    /// plus the operations replayed since (what a checkpoint taken where
    /// its replay handed off holds as `cursor`).
    pub(crate) fn position(&self) -> Option<u64> {
        match self {
            BlockTranscript::Replaying {
                origin: Some((cursor, loaded)),
                left,
                ..
            } => Some(cursor + loaded.saturating_sub(left.load(Ordering::SeqCst) as u64)),
            _ => None,
        }
    }

    /// What a restored Block's replay to an operation horizon consumed,
    /// once: its seeded sources are fast-forwarded by it after its
    /// checkpoint's sources are restored (spec 16, *Restoring*).
    pub(crate) fn take_forward(&mut self) -> Option<(u64, u64)> {
        match self {
            BlockTranscript::Replaying { forward, .. } => forward.take(),
            _ => None,
        }
    }

    /// The point a seek to a unit lands at, until it has landed.
    pub(crate) fn stamp_horizon(&self) -> Option<&UnitPoint> {
        match self {
            BlockTranscript::Replaying {
                unit: Some(unit), ..
            } => Some(&unit.point),
            _ => None,
        }
    }

    /// The next recorded operation not yet answered, if any.
    fn peek(&self) -> Option<(u64, Arc<Recorded>)> {
        let BlockTranscript::Replaying { entries, .. } = self else {
            return None;
        };
        entries.iter().find_map(|line| match line {
            Line::Op(index, recorded) => Some((*index, recorded.clone())),
            Line::Repeat {
                line,
                cycle,
                at,
                stamps,
                ..
            } => Some((*line, Recorded::repeated(cycle, *at, stamps.as_ref()))),
            Line::Class(_) | Line::Clock(_) => None,
        })
    }

    /// The stamp of the recorded turn now being replayed, from its turned
    /// line (`None`: the recording ends, or traps, before it returned).
    /// What a seek in another unit reads to know whether the turn reaches
    /// its point (spec 16, *In any unit*, rule 3).
    pub(crate) fn recorded_turn_end(&self) -> Option<Stamp> {
        let BlockTranscript::Replaying { entries, .. } = self else {
            return None;
        };
        for line in entries {
            let (cycle, count, at, stamps): (&[Arc<Recorded>], u64, u64, Option<&Progression>) =
                match line {
                    Line::Op(_, recorded) => (std::slice::from_ref(recorded), 1, 0, None),
                    Line::Repeat {
                        cycle,
                        count,
                        at,
                        stamps,
                        ..
                    } => (cycle.as_slice(), *count, *at, stamps.as_ref()),
                    Line::Class(_) | Line::Clock(_) => continue,
                };
            // A repeat line's cycle holds a turned line within a period.
            let period = cycle.len() as u64;
            for j in at..count.min(at + period) {
                let recorded = match line {
                    Line::Op(_, recorded) => recorded.clone(),
                    _ => Recorded::repeated(cycle, j, stamps),
                };
                match &*recorded {
                    Recorded::Turned { stamp, .. } => return stamp.clone(),
                    Recorded::Turn { .. } => return None,
                    Recorded::Entry(_) => {}
                }
            }
        }
        None
    }

    /// Whether a seek to a unit holds the Block at its landing point.
    pub(crate) fn pauses(&self) -> bool {
        matches!(
            self,
            BlockTranscript::Replaying {
                unit: Some(UnitSeek { pause: true, .. }),
                ..
            }
        )
    }

    /// A split turn returned `0` at its landing, the Block's counters
    /// `landing` there (spec 16, *Seek to a unit*): by split invariance it
    /// made every recorded operation of the turn stamped below the landing
    /// in any unit (counters never decrease and are current at every
    /// import), so the next recorded line must be stamped at or past it in
    /// every unit. One stamped below it is an operation the short turn
    /// skipped: the Block broke split invariance, and the seek diverges at
    /// that entry rather than land with recorded operations unaccounted for
    /// (other Blocks' horizons assume they ran). Which side of the landing
    /// an operation stamped exactly there falls on is not checked: the
    /// stamps cannot say (*What is not checked*).
    pub(crate) fn check_split(&mut self, landing: &Stamp) -> Result<(), Error> {
        match self.peek() {
            Some((index, recorded))
                if !matches!(*recorded, Recorded::Turned { .. })
                    && recorded.stamp().is_some_and(|at| at.any_below(landing)) =>
            {
                let skipped = recorded.describe();
                let at = recorded.stamp().map(Stamp::describe).unwrap_or_default();
                Err(self.diverge(format!(
                    "replay diverged at entry {index}: the turn split at stamp {} returned \
                     without {skipped}, recorded at stamp {at} — the block broke split \
                     invariance",
                    landing.describe()
                )))
            }
            _ => Ok(()),
        }
    }

    /// A seek to a unit reached its landing point: drop the rest of the
    /// transcript, so the next operation hands off, and answer what the
    /// prefix consumed and touched (as [`Self::preamble_profile`] does
    /// for a prefix cut by an operation count).
    pub(crate) fn land(&mut self, resumes: impl Fn(&Path) -> bool) -> PreambleProfile {
        let BlockTranscript::Replaying {
            entries,
            left,
            unit,
            ..
        } = self
        else {
            return profile_of(&VecDeque::new(), resumes);
        };
        let Some(UnitSeek {
            total, mut lines, ..
        }) = unit.take()
        else {
            return profile_of(&VecDeque::new(), resumes);
        };
        let consumed = total.saturating_sub(left.load(Ordering::SeqCst) as u64);
        truncate_prefix(&mut lines, consumed);
        entries.clear();
        left.store(0, Ordering::SeqCst);
        profile_of(&lines, resumes)
    }

    /// What the (possibly truncated) prefix consumed and touched. Writes
    /// beneath a path `resumes` accepts (a resumable mount, whose provider
    /// reconciles at the handoff) are not peer writes.
    pub(crate) fn preamble_profile(&self, resumes: impl Fn(&Path) -> bool) -> PreambleProfile {
        match self {
            BlockTranscript::Replaying { entries, .. } => profile_of(entries, resumes),
            _ => profile_of(&VecDeque::new(), resumes),
        }
    }
}

/// A point in one of a Block's units (spec 16, *Seek to a unit*, *In any
/// unit*): `unit` names it (`None`: the primary; `"time"`: the runtime's
/// clock), `at` the counter there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnitPoint {
    pub unit: Option<String>,
    pub at: u64,
}

impl UnitPoint {
    /// A point in the primary unit: a stamp.
    pub fn stamp(at: u64) -> Self {
        Self { unit: None, at }
    }

    /// The point as a message names it.
    pub(crate) fn describe(&self) -> String {
        match &self.unit {
            Some(unit) => format!("{unit} {}", self.at),
            None => format!("stamp {}", self.at),
        }
    }
}

/// A seek to a unit not yet landed: its point, the operations the
/// transcript held, and its lines as loaded (the prefix the landing cuts).
pub(crate) struct UnitSeek {
    point: UnitPoint,
    /// Hold the Block at the landing point (until its shutdown, in this
    /// stage) instead of handing off at once.
    pause: bool,
    total: u64,
    lines: VecDeque<Line>,
}

/// The first operation count at or after `horizon` that is not inside a
/// turn: `horizon` itself, or the count just past the turned line of the
/// turn it falls inside (the transcript's end, when that turn never
/// returned).
fn next_boundary(entries: &VecDeque<Line>, horizon: u64) -> u64 {
    let mut ops = 0u64;
    let mut open = false;
    for line in entries {
        let (cycle, count): (&[Arc<Recorded>], u64) = match line {
            Line::Op(_, record) => (std::slice::from_ref(record), 1),
            Line::Repeat { cycle, count, .. } => (cycle.as_slice(), *count),
            // Not operations.
            _ => (&[], 0),
        };
        if cycle.is_empty() {
            continue;
        }
        // A repeat line's operations, without expanding it. (Only a
        // freshly loaded transcript is rounded, so none is partly
        // consumed.)
        for j in 0..count {
            if ops >= horizon && !open {
                return ops;
            }
            match &*cycle[(j % cycle.len() as u64) as usize] {
                Recorded::Turn { .. } => open = true,
                Recorded::Turned { .. } => open = false,
                Recorded::Entry(_) => {}
            }
            ops += 1;
        }
    }
    ops
}

/// Drop the first `n` operations of `entries` (inside a repeat line, by
/// advancing it), keeping the class records among them at the front: the
/// operations after the cut are still classified by them. Answers the
/// operations dropped (fewer than `n` when the transcript holds fewer).
fn skip_prefix(entries: &mut VecDeque<Line>, n: u64) -> u64 {
    let mut skipped = 0u64;
    let mut pins = Vec::new();
    while skipped < n {
        match entries.front_mut() {
            None => break,
            Some(Line::Repeat { count, at, .. }) => {
                let take = (*count - *at).min(n - skipped);
                *at += take;
                skipped += take;
                if *at == *count {
                    entries.pop_front();
                }
            }
            Some(Line::Op(..)) => {
                entries.pop_front();
                skipped += 1;
            }
            Some(Line::Clock(_)) => {
                entries.pop_front();
            }
            Some(Line::Class(_)) => pins.extend(entries.pop_front()),
        }
    }
    for pin in pins.into_iter().rev() {
        entries.push_front(pin);
    }
    skipped
}

/// Cut `entries` just after their `horizon`-th operation — each a repeat
/// line stands for counts, so the cut may fall inside one — dropping the
/// class records of later operations. Answers the operations kept (fewer
/// than `horizon` when the transcript holds fewer).
fn truncate_prefix(entries: &mut VecDeque<Line>, horizon: u64) -> u64 {
    let mut ops = 0u64;
    let mut cut = entries.len();
    for (i, line) in entries.iter_mut().enumerate() {
        if ops == horizon {
            cut = i;
            break;
        }
        // A repeat line a skip left partly consumed stands for its
        // operations from `at` on.
        let take = line.operations().min(horizon - ops);
        if let Line::Repeat { count, at, .. } = line {
            *count = *at + take;
        }
        ops += take;
    }
    entries.truncate(cut);
    ops
}

/// How many of a repeat line's operations `at..count` its cycle entry `r`
/// (of `period`) answers.
fn answered(r: u64, period: u64, at: u64, count: u64) -> u64 {
    let upto = |n: u64| n / period + u64::from(r < n % period);
    upto(count) - upto(at)
}

/// What a prefix consumed and touched ([`BlockTranscript::preamble_profile`]).
fn profile_of(entries: &VecDeque<Line>, resumes: impl Fn(&Path) -> bool) -> PreambleProfile {
    let mut profile = PreambleProfile {
        entropy_words: 0,
        clock_ticks: 0,
        peer_write: None,
    };
    {
        // Indexes are line indexes in the log, as divergence errors cite;
        // each entry comes with how many operations it answers (a repeat
        // line's cycle entry answers every `period`th of its operations).
        let operations = entries.iter().flat_map(|line| match line {
            Line::Op(index, entry) => vec![(*index, entry, 1)],
            Line::Repeat {
                line,
                cycle,
                count,
                at,
                ..
            } => {
                // Only its operations from `at` on (a skip consumed the
                // rest).
                let period = cycle.len() as u64;
                (0u64..)
                    .zip(cycle)
                    .map(|(r, entry)| (*line, entry, answered(r, period, *at, *count)))
                    .filter(|(_, _, times)| *times > 0)
                    .collect()
            }
            Line::Class(_) | Line::Clock(_) => Vec::new(),
        });
        // The clock advances no operation accounts for: an older
        // recording's clock records...
        for line in entries {
            if let Line::Clock(ticks) = line {
                profile.clock_ticks = profile.clock_ticks.saturating_add(*ticks);
            }
        }
        for (index, recorded, times) in operations {
            // ...and the advances operation lines carry, once per time the
            // line is answered.
            profile.clock_ticks = profile
                .clock_ticks
                .saturating_add(times.saturating_mul(ticks_of(recorded.advance_ns())));
            // Turn and turned lines consume no source and write nothing.
            let Recorded::Entry(entry) = &**recorded else {
                continue;
            };
            let components: Vec<&str> = entry.path.iter().collect();
            let found = matches!(entry.answer, TranscriptAnswer::Found(_));
            match (entry.op.as_str(), components.as_slice()) {
                // Counts saturate, and each is bounded by what a found
                // answer can have consumed, so a hostile transcript cannot
                // overflow the profile (the fast-forward is a jump, not a
                // walk, so no count makes it spin).
                ("read", ["iso", "random", "uuid"]) if found => {
                    profile.entropy_words = profile
                        .entropy_words
                        .saturating_add(times.saturating_mul(2));
                }
                ("read", ["iso", "random", "int"]) if found => {
                    profile.entropy_words = profile.entropy_words.saturating_add(times);
                }
                ("read", ["iso", "random", "bytes", n]) if found => {
                    let n = n.parse::<u64>().unwrap_or(0).min(1 << 20);
                    profile.entropy_words = profile
                        .entropy_words
                        .saturating_add(times.saturating_mul(n.div_ceil(8)));
                }
                ("read", ["iso", "time", "now" | "now_unix_ns" | "monotonic"]) if found => {
                    profile.clock_ticks = profile.clock_ticks.saturating_add(times);
                }
                // A virtual wait advanced the clock by its span: one tick
                // per millisecond (`IsoSources::advance_after`).
                ("read", ["iso", "time", "after", ms]) if found => {
                    let ms = ms
                        .parse::<u64>()
                        .unwrap_or(0)
                        .min(crate::determinism::MAX_AFTER_MS);
                    profile.clock_ticks =
                        profile.clock_ticks.saturating_add(times.saturating_mul(ms));
                }
                ("write", [first, ..])
                    if *first != "iso" && profile.peer_write.is_none() && !resumes(&entry.path) =>
                {
                    profile.peer_write = Some((index, entry.path.clone()));
                }
                _ => {}
            }
        }
    }
    profile
}

impl BlockTranscript {
    /// Load a transcript for replay through the append-log tail convention.
    pub(crate) async fn replaying(log: HostStore) -> Result<Self, Error> {
        let items = read_log(&log).await?;
        let mut entries = VecDeque::with_capacity(items.len());
        let mut operations = 0u64;
        // The latest operations, as repeat lines name them (expanded).
        let mut recent: VecDeque<Arc<Recorded>> = VecDeque::new();
        let mut compat = None;
        let mut units = None;
        for (index, item) in (0u64..).zip(items) {
            if is_compat_record(&item) {
                // Only a transcript's first line declares its replay key
                // and its units.
                let malformed = || {
                    Error::store(
                        "transcript",
                        "replay",
                        format!("malformed compat record at line {index}"),
                    )
                };
                if index != 0 {
                    return Err(malformed());
                }
                compat = match item.get(&path!("replay_key")) {
                    None => None,
                    Some(Value::String(key)) => Some(key.clone()),
                    Some(_) => return Err(malformed()),
                };
                units = match item.get(&path!("units")) {
                    None => None,
                    Some(Value::Array(names)) if !names.is_empty() => Some(
                        names
                            .iter()
                            .map(|name| match name {
                                Value::String(name) => Some(name.clone()),
                                _ => None,
                            })
                            .collect::<Option<Vec<_>>>()
                            .ok_or_else(malformed)?,
                    ),
                    Some(_) => return Err(malformed()),
                };
                if compat.is_none() && units.is_none() {
                    return Err(malformed());
                }
            } else if is_class_record(&item) {
                let pin = Pin::from_value(&item).ok_or_else(|| {
                    Error::store(
                        "transcript",
                        "replay",
                        format!("malformed class record at line {index}"),
                    )
                })?;
                entries.push_back(Line::Class(pin));
            } else if is_clock_record(&item) {
                let ns = match item.get(&path!("advance_ns")) {
                    Some(Value::Integer(ns)) => u64::try_from(*ns).ok(),
                    Some(Value::Unsigned(ns)) => Some(*ns),
                    _ => None,
                };
                let ticks = ns.map(ticks_of).ok_or_else(|| {
                    Error::store(
                        "transcript",
                        "replay",
                        format!("malformed clock record at line {index}"),
                    )
                })?;
                entries.push_back(Line::Clock(ticks));
            } else if is_repeat_record(&item) {
                let (period, count) = repeat_of(&item)
                    .filter(|(period, _)| *period <= recent.len())
                    .ok_or_else(|| malformed_repeat(index))?;
                let cycle: Vec<_> = recent.iter().skip(recent.len() - period).cloned().collect();
                let stamps = progression_of(&item);
                // The operations it stands for are the newest now: the last
                // of them, at most a window's worth.
                let window = MAX_REPEAT_PERIOD as u64;
                for j in count.saturating_sub(window)..count {
                    recent.push_back(Recorded::repeated(&cycle, j, stamps.as_ref()));
                    if recent.len() > MAX_REPEAT_PERIOD {
                        recent.pop_front();
                    }
                }
                entries.push_back(Line::Repeat {
                    line: index,
                    cycle,
                    count,
                    at: 0,
                    stamps,
                });
                operations = operations.saturating_add(count);
            } else {
                let entry = Arc::new(Recorded::from_value(item)?);
                recent.push_back(entry.clone());
                if recent.len() > MAX_REPEAT_PERIOD {
                    recent.pop_front();
                }
                entries.push_back(Line::Op(index, entry));
                operations += 1;
            }
        }
        Ok(BlockTranscript::Replaying {
            entries,
            last: None,
            linked: None,
            then_live: false,
            left: Arc::new(AtomicUsize::new(
                usize::try_from(operations).unwrap_or(usize::MAX),
            )),
            diverged: Arc::default(),
            shutting_down: false,
            stamp: None,
            compat,
            units,
            unit: None,
            forward: None,
            origin: None,
            clock_ticks: 0,
        })
    }

    pub(crate) fn is_replaying(&self) -> bool {
        matches!(self, BlockTranscript::Replaying { .. })
    }

    /// Operation entries the replay has not consumed. A replayed block
    /// whose run ends on its own with entries remaining stopped short of
    /// the recorded run, and its run fails; one stopped by a shutdown has
    /// only a warning (the runtime may end a replayed block before its
    /// transcript does — the public block finished and its assembly shut
    /// down).
    pub(crate) fn remaining(&self) -> usize {
        match self {
            BlockTranscript::Recording { .. } | BlockTranscript::HandedOff => 0,
            BlockTranscript::Replaying { left, .. } => left.load(Ordering::SeqCst),
        }
    }

    /// Append one answered operation; its line index, while recording.
    /// Failing to record fails the operation: a transcript with a hole is
    /// worse than a failed run.
    async fn record(
        &mut self,
        op: &str,
        at: &Path,
        answer: TranscriptAnswer,
        wrote: Option<String>,
        payload: Option<Record>,
    ) -> Result<Option<u64>, Error> {
        if !matches!(self, BlockTranscript::Recording { .. }) {
            return Ok(None);
        }
        let entry = TranscriptEntry {
            op: op.to_string(),
            path: at.clone(),
            answer,
            wrote,
            payload,
            stamp: self.current_stamp(),
            // The line carries the advance due ([`Self::record_line`]).
            advance_ns: None,
        };
        self.record_line(to_value(&entry)?).await
    }

    /// Append a turn line (spec 16): the budget, limits and `woke` of the
    /// turn about to run. Its line index, while recording.
    pub(crate) async fn record_turn(&mut self, inputs: &TurnInputs) -> Result<Option<u64>, Error> {
        self.record_line(turn_line(inputs)).await
    }

    /// Append a turned line: the turn's result, and its stamp.
    pub(crate) async fn record_turned(
        &mut self,
        result: i32,
        stamp: Option<&Stamp>,
    ) -> Result<Option<u64>, Error> {
        self.record_line(turned_line(result, stamp)).await
    }

    /// Append one operation line, through run detection; it carries the
    /// clock advance since the last line, if any.
    async fn record_line(&mut self, mut value: Value) -> Result<Option<u64>, Error> {
        let BlockTranscript::Recording {
            log,
            lines,
            encoder,
            advance_ns,
            operations,
            ..
        } = self
        else {
            return Ok(None);
        };
        *operations += 1;
        if *advance_ns > 0 {
            if let Value::Map(map) = &mut value {
                map.insert(ADVANCE_FIELD.to_string(), Value::Unsigned(*advance_ns));
            }
            value.normalize();
            *advance_ns = 0;
        }
        // Decided under the lock, written after it: the repeat line in
        // progress is the only thing held back, and its index is reserved.
        // Once an append has failed, nothing more is recorded: the log and
        // the encoder's count of it may disagree.
        let step = {
            let mut encoder = lock(encoder);
            encoder.check()?;
            encoder.step(&value)
        };
        let ended = match &step {
            Step::Join => {
                return Ok(lock(encoder).running());
            }
            // A full repeat line is written at once (its index reserved).
            Step::Fill(run) => {
                append(log, encoder, run.to_value()).await?;
                return Ok(Some(run.line));
            }
            Step::Plain { ended } | Step::Start { ended, .. } => ended.clone(),
        };
        if let Some(run) = ended {
            append(log, encoder, run.to_value()).await?;
        }
        let line = *lines;
        match step {
            Step::Start { period, .. } => lock(encoder).begin(period, line),
            _ => append(log, encoder, value).await?,
        }
        *lines += 1;
        Ok(Some(line))
    }

    /// Append a read; its line index, while recording.
    pub(crate) async fn record_read(
        &mut self,
        at: &Path,
        result: &Result<Option<Record>, Error>,
    ) -> Result<Option<u64>, Error> {
        let answer = match result {
            Ok(Some(record)) => TranscriptAnswer::Found(record.clone()),
            Ok(None) => TranscriptAnswer::Absent,
            Err(error) => TranscriptAnswer::Failed(error_to_transcript(error)),
        };
        self.record("read", at, answer, None, None).await
    }

    /// Append a write: its acknowledgement, the payload's digest, and —
    /// for an `effect` write with effect payloads kept — the payload.
    pub(crate) async fn record_write(
        &mut self,
        at: &Path,
        wrote: Option<String>,
        payload: Option<Record>,
        result: &Result<Path, Error>,
    ) -> Result<Option<u64>, Error> {
        let answer = match result {
            Ok(path) => TranscriptAnswer::Wrote(path.clone()),
            Err(error) => TranscriptAnswer::Failed(error_to_transcript(error)),
        };
        self.record("write", at, answer, wrote, payload).await
    }

    /// Record that the run left its transcript: the first divergence
    /// stands, and every operation from here on fails with it.
    fn diverge(&self, message: String) -> Error {
        if let BlockTranscript::Replaying { diverged, .. } = self {
            let mut first = diverged.lock().unwrap_or_else(|e| e.into_inner());
            return Error::conflict(first.get_or_insert(message).clone());
        }
        Error::conflict(message)
    }

    /// The next entry, checked against what the block actually asked.
    fn next(&mut self, op: &str, at: &Path) -> Result<TranscriptEntry, Error> {
        if let BlockTranscript::Replaying { diverged, .. } = self {
            let first = diverged.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(message) = first {
                return Err(Error::conflict(message));
            }
        }
        let shutting_down = matches!(
            self,
            BlockTranscript::Replaying {
                shutting_down: true,
                ..
            }
        );
        match self.next_unchecked(op, at) {
            Ok(entry) => Ok(entry),
            // The recorded run was shut down here: its transcript ends
            // because its run did, and a block asking on after a shutdown
            // was requested is answered as the live run would be — the
            // operation cancelled, nothing diverged (the run's end is
            // judged as any shut-down replay's is).
            Err(Divergence(_, RanOut(true))) if shutting_down => Err(Error::cancelled(format!(
                "{op} {at}: the replay's transcript ends at the shutdown"
            ))),
            Err(Divergence(message, _)) => Err(self.diverge(message)),
        }
    }

    /// Whether a shutdown has been requested of the replayed block (the
    /// namespace says so before each replayed operation).
    pub(crate) fn set_shutting_down(&mut self, requested: bool) {
        if let BlockTranscript::Replaying { shutting_down, .. } = self {
            *shutting_down = requested;
        }
    }

    fn next_unchecked(&mut self, op: &str, at: &Path) -> Result<TranscriptEntry, Divergence> {
        let (index, recorded) = self.take(&format!("{op} {at}"))?;
        match &*recorded {
            Recorded::Entry(entry) if entry.op == op && entry.path == *at => {
                // Stamps are compared when both sides have one (spec 16).
                // A map is compared unit by unit: any unit's mismatch is.
                match (&entry.stamp, self.current_stamp()) {
                    (Some(recorded), Some(live)) if *recorded != live => Err(Divergence(
                        format!(
                            "replay diverged at entry {index}: {op} {at} came at stamp {}, \
                             the recorded run's at stamp {}",
                            live.describe(),
                            recorded.describe()
                        ),
                        RanOut(false),
                    )),
                    _ => Ok((**entry).clone()),
                }
            }
            other => Err(Divergence(
                format!(
                    "replay diverged at entry {index}: the transcript recorded {}, the run \
                     asked {op} {at} — the block was not a function of its inputs",
                    other.describe()
                ),
                RanOut(false),
            )),
        }
    }

    /// Take the next recorded operation, for a run that asked `asked`.
    fn take(&mut self, asked: &str) -> Result<(u64, Arc<Recorded>), Divergence> {
        let BlockTranscript::Replaying {
            entries,
            last,
            linked,
            left,
            clock_ticks,
            ..
        } = self
        else {
            return Err(Divergence("not replaying".into(), RanOut(false)));
        };
        *linked = None;
        // The namespace takes the class records before each operation, so
        // none is left here; were one skipped, a replay would classify
        // later operations without it.
        debug_assert!(
            !matches!(entries.front(), Some(Line::Class(_))),
            "a class record was not taken before {asked}"
        );
        while let Some(Line::Class(_) | Line::Clock(_)) = entries.front() {
            if let Some(Line::Clock(ticks)) = entries.pop_front() {
                *clock_ticks = clock_ticks.saturating_add(ticks);
            }
        }
        // A repeat line answers its operations in turn, every one at the
        // repeat line's index; it is consumed with the last of them.
        let next = match entries.front_mut() {
            Some(Line::Repeat {
                line,
                cycle,
                count,
                at,
                stamps,
            }) => {
                let entry = Recorded::repeated(cycle, *at, stamps.as_ref());
                let index = *line;
                *at += 1;
                if *at >= *count {
                    entries.pop_front();
                }
                Some((index, entry))
            }
            Some(Line::Op(..)) => match entries.pop_front() {
                Some(Line::Op(index, entry)) => Some((index, entry)),
                _ => None,
            },
            _ => None,
        };
        let Some((index, entry)) = next else {
            // The operation consumed no line: its witness links to none,
            // and the report names the last operation the replay had.
            let after = match last {
                Some(line) => format!("after entry {line}"),
                None => "before any entry".to_string(),
            };
            return Err(Divergence(
                format!(
                    "replay diverged: the transcript ran out {after}, at {asked} — the \
                     replayed run asked more of the world than the recorded one did"
                ),
                RanOut(true),
            ));
        };
        *last = Some(index);
        *linked = Some(index);
        left.fetch_sub(1, Ordering::SeqCst);
        *clock_ticks = clock_ticks.saturating_add(clock_ticks_of(&entry));
        Ok((index, entry))
    }

    /// Whether a replay has no operation left (class records aside).
    fn exhausted(&self) -> bool {
        match self {
            BlockTranscript::Replaying { entries, .. } => {
                entries.iter().all(|line| line.operations() == 0)
            }
            _ => true,
        }
    }

    /// The next turn line's budget and `woke` (spec 16, *Budgets are
    /// inputs*): `None` when the replay has no operation left — the
    /// recorded run ended (or a seek's prefix does) at this boundary.
    pub(crate) fn replay_turn(&mut self) -> Result<Option<TurnInputs>, Error> {
        if self.exhausted() {
            return Ok(None);
        }
        let (index, recorded) = self.next_checked("a turn")?;
        match &*recorded {
            Recorded::Turn {
                budget,
                limits,
                woke,
                ..
            } => Ok(Some(TurnInputs {
                budget: *budget,
                limits: limits.clone(),
                woke: woke.clone(),
            })),
            other => Err(self.diverge(format!(
                "replay diverged at entry {index}: the transcript recorded {}, the run began \
                 a turn",
                other.describe()
            ))),
        }
    }

    /// Check a replayed turn's end against its turned line: a different
    /// result is a divergence at that line.
    pub(crate) fn replay_turned(
        &mut self,
        result: i32,
        stamp: Option<&Stamp>,
    ) -> Result<(), Error> {
        let asked = format!("a turn's end (result {result})");
        let (index, recorded) = self.next_checked(&asked)?;
        match &*recorded {
            Recorded::Turned {
                stamp: Some(recorded),
                ..
            } if stamp.is_some_and(|live| live != recorded) => Err(self.diverge(format!(
                "replay diverged at entry {index}: the turn ended at stamp {}, the recorded \
                 one at stamp {}",
                stamp.map(Stamp::describe).unwrap_or_default(),
                recorded.describe()
            ))),
            Recorded::Turned {
                result: recorded, ..
            } if *recorded == i64::from(result) => Ok(()),
            Recorded::Turned {
                result: recorded, ..
            } => Err(self.diverge(format!(
                "replay diverged at entry {index}: the recorded turn returned {recorded}, \
                 the replayed turn returned {result}"
            ))),
            other => Err(self.diverge(format!(
                "replay diverged at entry {index}: the transcript recorded {}, the run's \
                 turn ended (result {result})",
                other.describe()
            ))),
        }
    }

    /// [`Self::take`], with a sticky divergence and running out reported
    /// as divergences.
    fn next_checked(&mut self, asked: &str) -> Result<(u64, Arc<Recorded>), Error> {
        if let BlockTranscript::Replaying { diverged, .. } = self {
            if let Some(message) = diverged.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                return Err(Error::conflict(message));
            }
        }
        let shutting_down = matches!(
            self,
            BlockTranscript::Replaying {
                shutting_down: true,
                ..
            }
        );
        match self.take(asked) {
            Ok(taken) => Ok(taken),
            // The recorded run was shut down mid-turn: as for any
            // operation, running out after a shutdown is the recorded end.
            Err(Divergence(_, RanOut(true))) if shutting_down => Err(Error::cancelled(format!(
                "{asked}: the replay's transcript ends at the shutdown"
            ))),
            Err(Divergence(message, _)) => Err(self.diverge(message)),
        }
    }

    pub(crate) fn replay_read(&mut self, at: &Path) -> Result<Option<Record>, Error> {
        match self.next("read", at)?.answer {
            TranscriptAnswer::Found(record) => Ok(Some(record)),
            TranscriptAnswer::Absent => Ok(None),
            TranscriptAnswer::Failed(error) => Err(transcript_to_error(error)),
            TranscriptAnswer::Wrote(_) => Err(self.diverge(format!(
                "replay diverged: the transcript holds a write acknowledgement where the \
                 run read {at}"
            ))),
        }
    }

    pub(crate) fn replay_write(&mut self, at: &Path, wrote: Option<String>) -> Result<Path, Error> {
        let entry = self.next("write", at)?;
        // A write to the right path with the wrong payload is still a
        // diverged run: the acknowledgement would be a lie about data
        // the recorded world never saw.
        if let (Some(recorded), Some(actual)) = (&entry.wrote, &wrote) {
            if recorded != actual {
                return Err(self.diverge(format!(
                    "replay diverged at write {at}: the run wrote different data \
                     than the recorded run did (digest {actual}, recorded {recorded})"
                )));
            }
        }
        match entry.answer {
            TranscriptAnswer::Wrote(path) => Ok(path),
            TranscriptAnswer::Failed(error) => Err(transcript_to_error(error)),
            TranscriptAnswer::Found(_) | TranscriptAnswer::Absent => Err(self.diverge(format!(
                "replay diverged: the transcript holds a read answer where the run wrote {at}"
            ))),
        }
    }
}

/// Why a replayed operation left its transcript, and whether it was by
/// running out of it.
struct Divergence(String, RanOut);

struct RanOut(bool);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::namespace::host_store;
    use structfs_json_store::{LogStore, MemoryAppendBacking};

    fn entries_round_trip(answer: TranscriptAnswer) {
        for stamp in [
            Stamp::One(7),
            Stamp::Units(std::collections::BTreeMap::from([
                ("beats".to_string(), 5),
                ("ticks".to_string(), 7),
            ])),
        ] {
            let entry = TranscriptEntry {
                op: "read".to_string(),
                path: path!("iso/time/now"),
                answer: answer.clone(),
                wrote: None,
                payload: Some(Record::parsed(Value::Bytes(vec![1, 2]))),
                stamp: Some(stamp.clone()),
                advance_ns: Some(3_000_000),
            };
            let value = to_value(&entry).unwrap();
            // A one-unit stamp is an integer on the line; several, a map.
            assert!(value
                .get(&path!("stamp"))
                .is_some_and(|line| line.semantic_eq(&stamp.to_value())));
            let reread = from_value::<TranscriptEntry>(value.clone()).unwrap();
            assert_eq!(reread.stamp, Some(stamp));
            // Compare through the store's own currency: Value is Eq, Record
            // is not.
            assert_eq!(to_value(&reread).unwrap(), value);
        }
    }

    #[test]
    fn every_answer_kind_survives_the_store() {
        entries_round_trip(TranscriptAnswer::Found(Record::parsed(Value::from(
            "hello",
        ))));
        entries_round_trip(TranscriptAnswer::Absent);
        entries_round_trip(TranscriptAnswer::Wrote(path!("entries/3")));
        entries_round_trip(TranscriptAnswer::Failed(error_to_transcript(
            &Error::permission_denied("unwired"),
        )));
    }

    #[test]
    fn typed_errors_replay_typed() {
        for error in crate::protocol::tests::every_error() {
            let replayed = transcript_to_error(error_to_transcript(&error));
            assert_eq!(
                ErrorKind::of(&replayed),
                ErrorKind::of(&error),
                "{error} came back as {replayed}"
            );
            // The entry survives the store's value form, too.
            let entry = to_value(&error_to_transcript(&error)).unwrap();
            assert_eq!(
                from_value::<TranscriptError>(entry).unwrap(),
                error_to_transcript(&error)
            );
        }
        // Untyped errors keep their rendered message.
        let other = Error::store("http", "read", "boom");
        let replayed = transcript_to_error(error_to_transcript(&other));
        assert!(replayed.to_string().contains("http::read: boom"));
    }

    #[tokio::test]
    async fn record_then_replay_answers_in_order() {
        let log = host_store(LogStore::open(MemoryAppendBacking::new()).unwrap());
        let mut transcript = BlockTranscript::recording(log.clone(), true);
        assert!(transcript.keeps_effect_payloads() && transcript.classifies());
        transcript
            .record_read(
                &path!("iso/random/uuid"),
                &Ok(Some(Record::parsed(Value::from("u-1")))),
            )
            .await
            .unwrap();
        transcript
            .record_write(
                &path!("services/kv/greeting"),
                digest(&Record::parsed(Value::from("hello"))),
                Some(Record::parsed(Value::from("hello"))),
                &Ok(path!("greeting")),
            )
            .await
            .unwrap();
        // The kept payload is on the transcript, for inspection only.
        let kept = from_value::<TranscriptEntry>(read_log(&log).await.unwrap()[1].clone()).unwrap();
        assert_eq!(
            kept.payload.and_then(|p| p.as_value().cloned()),
            Some(Value::from("hello"))
        );
        transcript
            .record_read(
                &path!("services/nothing"),
                &Err(Error::permission_denied("unwired")),
            )
            .await
            .unwrap();

        let mut replay = BlockTranscript::replaying(log.clone()).await.unwrap();
        let answer = replay.replay_read(&path!("iso/random/uuid")).unwrap();
        assert_eq!(answer.unwrap().as_value(), Some(&Value::from("u-1")));
        assert_eq!(
            replay
                .replay_write(
                    &path!("services/kv/greeting"),
                    digest(&Record::parsed(Value::from("hello"))),
                )
                .unwrap(),
            path!("greeting")
        );
        assert!(matches!(
            replay.replay_read(&path!("services/nothing")),
            Err(Error::PermissionDenied { .. })
        ));
        assert_eq!(replay.remaining(), 0);

        // The same path with different data is a diverged run, not an
        // acknowledged write.
        let mut replay = BlockTranscript::replaying(log).await.unwrap();
        replay.replay_read(&path!("iso/random/uuid")).unwrap();
        let lied = replay
            .replay_write(
                &path!("services/kv/greeting"),
                digest(&Record::parsed(Value::from("goodbye"))),
            )
            .unwrap_err();
        assert!(lied.to_string().contains("different data"), "{lied}");
    }

    /// A hostile prefix cannot overflow the profile or demand an unbounded
    /// fast-forward: each answer counts at most what it could consume.
    #[test]
    fn preamble_profiles_saturate_and_are_bounded() {
        let found = |at: &str| TranscriptEntry {
            op: "read".to_string(),
            path: Path::parse(at).unwrap(),
            answer: TranscriptAnswer::Found(Record::parsed(Value::Null)),
            wrote: None,
            payload: None,
            stamp: None,
            advance_ns: None,
        };
        let entries = [
            found("iso/time/after/99999999999999999999"),
            found("iso/time/after/18446744073709551615"),
            found("iso/time/after/18446744073709551615"),
            found("iso/random/bytes/18446744073709551615"),
            found("iso/time/now"),
        ];
        let transcript = BlockTranscript::Replaying {
            entries: (0u64..)
                .zip(entries)
                .map(|(i, e)| Line::Op(i, Arc::new(Recorded::Entry(Box::new(e)))))
                .collect(),
            last: None,
            linked: None,
            then_live: true,
            left: Arc::new(AtomicUsize::new(5)),
            diverged: Arc::default(),
            shutting_down: false,
            stamp: None,
            compat: None,
            units: None,
            unit: None,
            forward: None,
            origin: None,
            clock_ticks: 0,
        };
        let profile = transcript.preamble_profile(|_| false);
        // The unparsable span counts nothing; the others are capped.
        assert_eq!(
            profile.clock_ticks,
            2 * crate::determinism::MAX_AFTER_MS + 1
        );
        assert_eq!(profile.entropy_words, (1 << 20) / 8);
        assert!(profile.peer_write.is_none());
    }

    #[tokio::test]
    async fn divergence_and_exhaustion_fail_loudly() {
        let log = host_store(LogStore::open(MemoryAppendBacking::new()).unwrap());
        let mut transcript = BlockTranscript::recording(log.clone(), false);
        assert!(!transcript.keeps_effect_payloads());
        transcript
            .record_read(&path!("iso/time/now"), &Ok(None))
            .await
            .unwrap();

        transcript
            .record_read(&path!("iso/self/id"), &Ok(None))
            .await
            .unwrap();

        let mut replay = BlockTranscript::replaying(log.clone()).await.unwrap();
        let diverged = replay.replay_read(&path!("iso/random/uuid")).unwrap_err();
        assert!(diverged.to_string().contains("diverged"), "{diverged}");
        // Sticky: the recorded next question still fails, with the first
        // divergence, and the run's verdict holds it.
        let again = replay.replay_read(&path!("iso/self/id")).unwrap_err();
        assert_eq!(again.to_string(), diverged.to_string());
        let verdict = replay.divergence().unwrap();
        assert!(verdict
            .lock()
            .unwrap()
            .as_deref()
            .unwrap()
            .contains("entry 0"));

        let mut replay = BlockTranscript::replaying(log).await.unwrap();
        replay.replay_read(&path!("iso/time/now")).unwrap();
        replay.replay_read(&path!("iso/self/id")).unwrap();
        let out = replay.replay_read(&path!("iso/time/now")).unwrap_err();
        assert!(out.to_string().contains("ran out"), "{out}");
        assert_eq!(replay.remaining(), 0);
    }

    /// Running out after a shutdown was requested is the recorded run's
    /// end, not a divergence: the operation is cancelled, as a live one
    /// would be, and nothing sticks. A different question after a
    /// shutdown still diverges.
    #[tokio::test]
    async fn running_out_after_a_shutdown_is_cancelled_not_diverged() {
        let log = host_store(LogStore::open(MemoryAppendBacking::new()).unwrap());
        let mut transcript = BlockTranscript::recording(log.clone(), false);
        for at in [path!("iso/time/now"), path!("iso/self/id")] {
            transcript.record_read(&at, &Ok(None)).await.unwrap();
        }

        let mut replay = BlockTranscript::replaying(log.clone()).await.unwrap();
        replay.replay_read(&path!("iso/time/now")).unwrap();
        replay.replay_read(&path!("iso/self/id")).unwrap();
        replay.set_shutting_down(true);
        let ended = replay.replay_read(&path!("iso/time/now")).unwrap_err();
        assert!(matches!(ended, Error::Cancelled { .. }), "{ended}");
        assert!(replay.divergence().unwrap().lock().unwrap().is_none());
        // Again: still cancelled, never sticky.
        let ended = replay.replay_read(&path!("iso/self/id")).unwrap_err();
        assert!(matches!(ended, Error::Cancelled { .. }), "{ended}");

        let mut replay = BlockTranscript::replaying(log).await.unwrap();
        replay.set_shutting_down(true);
        let wrong = replay.replay_read(&path!("iso/random/uuid")).unwrap_err();
        assert!(wrong.to_string().contains("diverged"), "{wrong}");
        assert!(replay.divergence().unwrap().lock().unwrap().is_some());
    }

    /// The shared fixture with a class record (the browser host's
    /// `class records are skipped but keep their lines` reads the same
    /// file): indexes are lines, and the messages match the browser's.
    #[tokio::test]
    async fn the_class_record_fixture_reports_lines() {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/class-records.jsonl");
        let text = std::fs::read_to_string(fixture).unwrap();
        let log = host_store(LogStore::open(MemoryAppendBacking::new()).unwrap());
        for line in text.lines() {
            let value =
                structfs_serde_store::json_to_value(serde_json::from_str(line).unwrap()).unwrap();
            log.write(&path!("append"), Record::parsed(value))
                .await
                .unwrap();
        }
        let mut diverged = BlockTranscript::replaying(log.clone()).await.unwrap();
        assert!(diverged.take_pins().is_empty());
        diverged.replay_read(&path!("iso/time/now")).unwrap();
        assert_eq!(diverged.take_pins().len(), 1);
        let error = diverged.replay_read(&path!("iso/self/id")).unwrap_err();
        assert!(
            error.to_string().contains(
                "replay diverged at entry 2: the transcript recorded read iso/random/uuid"
            ),
            "{error}"
        );

        let mut out = BlockTranscript::replaying(log).await.unwrap();
        out.take_pins();
        out.replay_read(&path!("iso/time/now")).unwrap();
        out.take_pins();
        out.replay_read(&path!("iso/random/uuid")).unwrap();
        let error = out.replay_read(&path!("iso/time/now")).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("the transcript ran out after entry 2, at read iso/time/now"),
            "{error}"
        );
    }

    /// Replaying an operation with a class record still untaken before it
    /// would classify later operations without that pin: a bug, caught.
    #[cfg(debug_assertions)]
    #[tokio::test]
    #[should_panic(expected = "class record was not taken")]
    async fn an_untaken_class_record_is_a_bug() {
        let log = host_store(LogStore::open(MemoryAppendBacking::new()).unwrap());
        let mut transcript = BlockTranscript::recording(log.clone(), false);
        let marker = Pin {
            prefix: path!("svc"),
            template: None,
            descriptor: crate::meta::Descriptor {
                blocking: None,
                consuming: None,
                class: None,
                expired: None,
                readable: None,
            },
            host: true,
        };
        transcript.record_pins(vec![marker]).await.unwrap();
        transcript
            .record_read(&path!("iso/time/now"), &Ok(None))
            .await
            .unwrap();
        let mut replay = BlockTranscript::replaying(log).await.unwrap();
        let _ = replay.replay_read(&path!("iso/time/now"));
    }

    /// Class records ride the transcript before the operation they first
    /// classified. They are lines of the log (an operation's index is its
    /// line), but not operations (a seek's horizon counts operations), and
    /// survive a horizon only when they precede an operation inside it.
    #[tokio::test]
    async fn class_records_are_lines_but_not_operations() {
        use crate::meta::{Class, Descriptor};
        let pin = |template: &str| Pin {
            prefix: path!("services/net"),
            template: Some(template.to_string()),
            descriptor: Descriptor {
                blocking: None,
                consuming: None,
                class: Some(Class::Effect),
                expired: None,
                readable: None,
            },
            host: true,
        };
        let log = host_store(LogStore::open(MemoryAppendBacking::new()).unwrap());
        let mut transcript = BlockTranscript::recording(log.clone(), false);
        transcript.record_pins(vec![pin("tx")]).await.unwrap();
        let tx = transcript
            .record_write(&path!("services/net/tx"), None, None, &Ok(path!("tx")))
            .await
            .unwrap();
        transcript.record_pins(vec![pin("send")]).await.unwrap();
        let now = transcript
            .record_read(&path!("iso/time/now"), &Ok(None))
            .await
            .unwrap();
        assert_eq!((tx, now), (Some(1), Some(3)), "line indexes");
        assert!(transcript.take_pins().is_empty());
        let lines = read_log(&log).await.unwrap();
        assert!(is_class_record(&lines[0]) && is_class_record(&lines[2]));
        assert_eq!(
            lines[3].get(&path!("path")),
            Some(&Value::from("iso/time/now"))
        );

        let mut replay = BlockTranscript::replaying(log.clone()).await.unwrap();
        assert_eq!(replay.remaining(), 2);
        let left = replay.unconsumed().unwrap();
        assert_eq!(replay.take_pins(), vec![pin("tx")]);
        replay
            .replay_write(&path!("services/net/tx"), None)
            .unwrap();
        assert_eq!(replay.last_line(), Some(1));
        assert_eq!(left.load(Ordering::SeqCst), 1);
        assert_eq!(replay.take_pins(), vec![pin("send")]);
        replay.replay_read(&path!("iso/time/now")).unwrap();
        assert_eq!(replay.last_line(), Some(3));
        assert_eq!(replay.remaining(), 0);
        // Running out links no line, and names the last operation's line —
        // every time, not just the first.
        for _ in 0..2 {
            let out = replay.replay_read(&path!("iso/time/now")).unwrap_err();
            assert!(
                out.to_string().contains("ran out after entry 3, at read"),
                "{out}"
            );
            assert_eq!(replay.last_line(), None);
        }

        let seek = BlockTranscript::seeking(log, Some(1)).await.unwrap();
        assert_eq!(seek.remaining(), 1);
        let BlockTranscript::Replaying { entries, .. } = &seek else {
            panic!("a seek replays");
        };
        assert_eq!(entries.len(), 2, "the later operation's record is cut");
        assert!(seek.preamble_profile(|_| false).peer_write.is_some());
    }

    /// A polling loop's answers: `(path, answer)` per read, every answer
    /// absent unless given.
    fn poll(at: &str) -> (Path, Result<Option<Record>, Error>) {
        (Path::parse(at).unwrap(), Ok(None))
    }

    fn drained() -> (Path, Result<Option<Record>, Error>) {
        (
            path!("iso/server/requests/pending"),
            Ok(Some(Record::parsed(Value::Array(Vec::new())))),
        )
    }

    /// Record `reads` and finish the recording; the line each occupied,
    /// and the log.
    async fn record_reads(
        reads: &[(Path, Result<Option<Record>, Error>)],
    ) -> (Vec<u64>, HostStore) {
        let log = host_store(LogStore::open(MemoryAppendBacking::new()).unwrap());
        let mut transcript = BlockTranscript::recording(log.clone(), false);
        let mut lines = Vec::new();
        for (at, answer) in reads {
            lines.push(transcript.record_read(at, answer).await.unwrap().unwrap());
        }
        transcript.tail().unwrap().finish().await.unwrap();
        (lines, log)
    }

    fn repeat(period: u64, count: u64) -> Value {
        Run {
            period: period as usize,
            count,
            line: 0,
            stamps: Stamps::default(),
        }
        .to_value()
    }

    /// Consecutive identical operations — one, or a cycle of several —
    /// are one repeat line once two whole cycles have been written; the
    /// operations it stands for all occupy its line, and a different
    /// operation ends it.
    #[tokio::test]
    async fn repeated_operations_are_one_line() {
        let mut reads = vec![poll("iso/time/now")];
        reads.extend((0..10).map(|_| drained()));
        reads.push(poll("iso/self/id"));
        for _ in 0..5 {
            reads.extend([
                drained(),
                poll("iso/shutdown/requested"),
                poll("svc/tcp/ready"),
            ]);
        }
        reads.push(poll("iso/random/uuid"));
        let (lines, log) = record_reads(&reads).await;
        let written = read_log(&log).await.unwrap();
        assert_eq!(written.len(), 1 + 3 + 1 + 7 + 1, "{written:?}");
        assert_eq!(written[3], repeat(1, 8));
        assert_eq!(written[11], repeat(3, 9));
        assert_eq!(
            lines,
            [0, 1, 2]
                .into_iter()
                .chain([3; 8])
                .chain([4, 5, 6, 7, 8, 9, 10])
                .chain([11; 9])
                .chain([12])
                .collect::<Vec<_>>()
        );
        // Expanded, the transcript is the operations recorded, in order,
        // each at the line it was recorded at.
        let ops: Vec<_> = operations(&written).unwrap().collect();
        assert_eq!(ops.len(), reads.len());
        for ((at, _), (line, (index, op))) in reads.iter().zip(lines.iter().zip(&ops)) {
            assert_eq!(op.get(&path!("path")), Some(&Value::from(at.to_string())));
            assert_eq!(line, index);
        }

        // Replayed, every operation is answered, linking the line it was
        // recorded at.
        let mut replay = BlockTranscript::replaying(log).await.unwrap();
        assert_eq!(replay.remaining(), reads.len());
        for ((at, answer), line) in reads.iter().zip(&lines) {
            let got = replay.replay_read(at).unwrap();
            assert_eq!(
                got.and_then(|r| r.as_value().cloned()),
                answer
                    .as_ref()
                    .unwrap()
                    .as_ref()
                    .and_then(|r| r.as_value().cloned())
            );
            assert_eq!(replay.last_line(), Some(*line));
        }
        assert_eq!(replay.remaining(), 0);
        let out = replay.replay_read(&path!("iso/time/now")).unwrap_err();
        assert!(out.to_string().contains("ran out after entry 12"), "{out}");
    }

    /// Answers that differ — however alike — are never one line: a float
    /// and an integer, a value and its absence, a refusal and another.
    #[tokio::test]
    async fn only_identical_answers_repeat() {
        let found = |value: Value| (path!("iso/x"), Ok(Some(Record::parsed(value))));
        // Two of a kind, then one alike but not identical: were it taken
        // for the same, the third would start a repeat line.
        let reads = [
            found(Value::Integer(1)),
            found(Value::Integer(1)),
            found(Value::Float(1.0)),
            found(Value::from("s1")),
            found(Value::Float(-0.0)),
            found(Value::Float(-0.0)),
            found(Value::Float(0.0)),
            found(Value::from("s2")),
            found(Value::Bytes(vec![1])),
            found(Value::Bytes(vec![1])),
            found(Value::Array(vec![Value::Integer(1)])),
            found(Value::from("s3")),
            (path!("iso/x"), Ok(None)),
            (path!("iso/x"), Ok(None)),
            found(Value::Null),
            (path!("iso/x"), Err(Error::permission_denied("a"))),
            (path!("iso/x"), Err(Error::permission_denied("a"))),
            (path!("iso/x"), Err(Error::permission_denied("b"))),
        ];
        let (_, log) = record_reads(&reads).await;
        let written = read_log(&log).await.unwrap();
        assert!(!written.iter().any(is_repeat_record), "{written:?}");
        assert_eq!(written.len(), reads.len());
        // And three identical ones do — a NaN's payload aside.
        let nan = f64::from_bits(0x7ff8_0000_0000_0001);
        let (_, log) = record_reads(&[
            found(Value::Float(-0.0)),
            found(Value::Float(-0.0)),
            found(Value::Float(-0.0)),
            found(Value::Float(f64::NAN)),
            found(Value::Float(nan)),
            found(Value::Float(f64::NAN)),
        ])
        .await;
        let written = read_log(&log).await.unwrap();
        assert_eq!(
            (written[2].clone(), written[5].clone()),
            (repeat(1, 1), repeat(1, 1))
        );
    }

    /// A seek's horizon counts operations: one inside a repeat line replays
    /// that many of its operations, then hands off.
    #[tokio::test]
    async fn a_seek_into_a_repeat_line_stops_inside_it() {
        let mut reads = vec![poll("iso/time/now")];
        reads.extend((0..10).map(|_| drained()));
        reads.push(poll("iso/self/id"));
        let (_, log) = record_reads(&reads).await;
        for horizon in [0u64, 1, 3, 4, 7, 11, 12] {
            let mut seek = BlockTranscript::seeking(log.clone(), Some(horizon))
                .await
                .unwrap();
            assert_eq!(seek.remaining() as u64, horizon);
            for (at, _) in &reads[..horizon as usize] {
                assert!(!seek.handoff_ready());
                seek.replay_read(at).unwrap();
            }
            assert!(seek.handoff_ready(), "horizon {horizon}");
        }
    }

    /// A divergence inside a repeat line names its line, and sticks.
    #[tokio::test]
    async fn a_divergence_inside_a_repeat_line_names_it() {
        let mut reads = vec![poll("iso/time/now")];
        for _ in 0..6 {
            reads.extend([drained(), poll("iso/shutdown/requested")]);
        }
        let (_, log) = record_reads(&reads).await;
        let written = read_log(&log).await.unwrap();
        assert_eq!(written[5], repeat(2, 8));
        let mut replay = BlockTranscript::replaying(log).await.unwrap();
        for (at, _) in &reads[..8] {
            replay.replay_read(at).unwrap();
        }
        // The ninth operation, the repeat line's fourth: a shutdown check
        // is due.
        let diverged = replay
            .replay_read(&path!("iso/server/requests/pending"))
            .unwrap_err();
        assert!(
            diverged.to_string().contains(
                "replay diverged at entry 5: the transcript recorded read \
                 iso/shutdown/requested, the run asked read iso/server/requests/pending"
            ),
            "{diverged}"
        );
        let again = replay
            .replay_read(&path!("iso/shutdown/requested"))
            .unwrap_err();
        assert_eq!(again.to_string(), diverged.to_string());
    }

    /// A class record ends the repeat line in progress; the cycle goes on
    /// past it, in a repeat line of its own, and replays across it.
    #[tokio::test]
    async fn a_class_record_ends_a_repeat_line() {
        let log = host_store(LogStore::open(MemoryAppendBacking::new()).unwrap());
        let mut transcript = BlockTranscript::recording(log.clone(), false);
        let (at, answer) = drained();
        for _ in 0..4 {
            transcript.record_read(&at, &answer).await.unwrap();
        }
        let marker = Pin {
            prefix: path!("svc"),
            template: None,
            descriptor: crate::meta::Descriptor {
                blocking: None,
                consuming: None,
                class: None,
                expired: None,
                readable: None,
            },
            host: true,
        };
        transcript.record_pins(vec![marker.clone()]).await.unwrap();
        for _ in 0..3 {
            assert_eq!(transcript.record_read(&at, &answer).await.unwrap(), Some(4));
        }
        transcript.tail().unwrap().finish().await.unwrap();
        let written = read_log(&log).await.unwrap();
        assert_eq!(written.len(), 5);
        assert_eq!((&written[2], &written[4]), (&repeat(1, 2), &repeat(1, 3)));
        assert!(is_class_record(&written[3]));

        let mut replay = BlockTranscript::replaying(log).await.unwrap();
        assert_eq!(replay.remaining(), 7);
        for i in 0..7 {
            if i == 4 {
                assert_eq!(replay.take_pins(), vec![marker.clone()]);
            }
            replay.replay_read(&at).unwrap();
        }
        assert_eq!(replay.remaining(), 0);
    }

    /// Repeat lines out of range, or naming operations that are not there,
    /// are refused when the transcript loads.
    #[tokio::test]
    async fn malformed_repeat_lines_are_refused() {
        let entry = to_value(&TranscriptEntry {
            op: "read".to_string(),
            path: path!("iso/time/now"),
            answer: TranscriptAnswer::Absent,
            wrote: None,
            payload: None,
            stamp: None,
            advance_ns: None,
        })
        .unwrap();
        let line = |period: Value, count: Value| {
            let mut map = std::collections::BTreeMap::new();
            map.insert("op".to_string(), Value::from("repeat"));
            map.insert("period".to_string(), period);
            map.insert("count".to_string(), count);
            Value::Map(map)
        };
        let n = |n: i64| Value::Integer(n);
        for bad in [
            line(n(0), n(1)),
            line(n(2), n(1)),
            line(n(65), n(1)),
            line(n(1), n(0)),
            line(n(1), Value::Unsigned(MAX_REPEAT_COUNT + 1)),
            line(Value::from("1"), n(1)),
            line(Value::Float(1.0), n(1)),
        ] {
            let log = host_store(LogStore::open(MemoryAppendBacking::new()).unwrap());
            for item in [entry.clone(), bad.clone()] {
                log.write(&path!("append"), Record::parsed(item))
                    .await
                    .unwrap();
            }
            let refused = BlockTranscript::replaying(log).await.err().unwrap();
            assert!(
                refused
                    .to_string()
                    .contains("malformed repeat line at line 1"),
                "{bad:?}: {refused}"
            );
            assert!(operations(&[entry.clone(), bad]).is_err());
        }
        // The largest count is fine, and counted without being expanded.
        let log = host_store(LogStore::open(MemoryAppendBacking::new()).unwrap());
        for item in [entry.clone(), line(n(1), Value::Unsigned(MAX_REPEAT_COUNT))] {
            log.write(&path!("append"), Record::parsed(item))
                .await
                .unwrap();
        }
        let replay = BlockTranscript::replaying(log).await.unwrap();
        assert_eq!(replay.remaining() as u64, MAX_REPEAT_COUNT + 1);
        // Expanded lazily: taking a few of a hostile count's operations
        // costs a few.
        let hostile = [entry.clone(), line(n(1), Value::Unsigned(MAX_REPEAT_COUNT))];
        let taken: Vec<_> = operations(&hostile).unwrap().take(3).collect();
        assert_eq!(taken.iter().map(|(l, _)| *l).collect::<Vec<_>>(), [0, 1, 1]);
        assert!(taken.iter().all(|(_, op)| *op == entry));
        assert_eq!(
            operations(&hostile).unwrap().nth(1 << 20).map(|(l, _)| l),
            Some(1)
        );
    }

    /// A recorder writes at most [`RECORDED_REPEAT_LIMIT`] operations in
    /// one repeat line: a full line is on the log at once, and the next
    /// operation opens another.
    #[tokio::test]
    async fn a_full_repeat_line_is_written_at_once() {
        let log = host_store(LogStore::open(MemoryAppendBacking::new()).unwrap());
        let mut transcript = BlockTranscript::recording(log.clone(), false);
        let (at, answer) = drained();
        let limit = RECORDED_REPEAT_LIMIT;
        let mut lines = Vec::new();
        for _ in 0..limit + 2 {
            lines.push(transcript.record_read(&at, &answer).await.unwrap().unwrap());
        }
        // Two plain lines and the full repeat line are on the log already.
        let written = read_log(&log).await.unwrap();
        assert_eq!(written.len(), 3);
        assert_eq!(written[2], repeat(1, limit));
        for _ in 0..10 {
            lines.push(transcript.record_read(&at, &answer).await.unwrap().unwrap());
        }
        transcript.tail().unwrap().finish().await.unwrap();
        let written = read_log(&log).await.unwrap();
        assert_eq!(written.len(), 4);
        assert_eq!(written[3], repeat(1, 10));
        let ops: Vec<_> = operations(&written).unwrap().collect();
        assert_eq!(ops.len() as u64, limit + 12);
        assert_eq!(ops.iter().map(|(l, _)| *l).collect::<Vec<_>>(), lines);
        assert_eq!(lines[2..2 + limit as usize], vec![2; limit as usize]);
        assert_eq!(lines[2 + limit as usize..], [3; 10]);
    }

    /// A log whose appends fail once `fail` is set.
    struct Failing {
        log: LogStore<MemoryAppendBacking>,
        fail: Arc<std::sync::atomic::AtomicBool>,
    }

    impl structfs_core_store::Reader for Failing {
        fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
            self.log.read(from)
        }
    }

    impl structfs_core_store::Writer for Failing {
        fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(Error::store("disk", "append", "full"));
            }
            self.log.write(to, data)
        }
    }

    /// A failed append closes the recording: the encoder forgets what it
    /// counted, and nothing written after could disagree with the log —
    /// every later operation, class record and the tail refuse.
    #[tokio::test]
    async fn a_failed_append_closes_the_recording() {
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let log = host_store(Failing {
            log: LogStore::open(MemoryAppendBacking::new()).unwrap(),
            fail: fail.clone(),
        });
        let mut transcript = BlockTranscript::recording(log.clone(), false);
        let (at, answer) = drained();
        for _ in 0..4 {
            transcript.record_read(&at, &answer).await.unwrap();
        }
        // The open repeat line cannot be written when a new line comes.
        fail.store(true, Ordering::SeqCst);
        let refused = transcript
            .record_read(&path!("iso/time/now"), &Ok(None))
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("full"), "{refused}");
        // The disk recovers, the recording does not.
        fail.store(false, Ordering::SeqCst);
        let closed = transcript.record_read(&at, &answer).await.unwrap_err();
        assert!(
            closed.to_string().contains("recording is closed"),
            "{closed}"
        );
        let marker = Pin {
            prefix: path!("svc"),
            template: None,
            descriptor: crate::meta::Descriptor {
                blocking: None,
                consuming: None,
                class: None,
                expired: None,
                readable: None,
            },
            host: true,
        };
        assert!(transcript.record_pins(vec![marker]).await.is_err());
        assert!(transcript.tail().unwrap().finish().await.is_err());
        // The log holds the two plain lines and nothing inconsistent.
        let written = read_log(&log).await.unwrap();
        assert_eq!(written.len(), 2);
        assert!(!written.iter().any(is_repeat_record));
    }

    /// A seek horizon past the transcript's end is refused, not handed off
    /// early; at the end exactly, it is the whole transcript.
    #[tokio::test]
    async fn a_seek_past_the_end_is_refused() {
        let mut reads = vec![poll("iso/time/now")];
        reads.extend((0..10).map(|_| drained()));
        let (_, log) = record_reads(&reads).await;
        let whole = BlockTranscript::seeking(log.clone(), Some(11))
            .await
            .unwrap();
        assert_eq!(whole.remaining(), 11);
        let refused = BlockTranscript::seeking(log, Some(12)).await.err().unwrap();
        assert!(matches!(refused, Error::Conflict { .. }), "{refused}");
        assert!(
            refused
                .to_string()
                .contains("cannot seek to operation 12: the transcript holds only 11 operations"),
            "{refused}"
        );
    }

    /// Spec 16, *Clock advances*: an advance no operation accounts for
    /// rides on the next operation line as `advance_ns`, part of its
    /// identity, so a poll that passes the same time every round is one
    /// repeat line; a seek adds each line's advance once per time it is
    /// answered, and a replay ignores it.
    #[tokio::test]
    async fn clock_advances_ride_on_the_next_line_and_repeat() {
        let log = host_store(LogStore::open(MemoryAppendBacking::new()).unwrap());
        let mut transcript = BlockTranscript::recording(log.clone(), false);
        let at = path!("iso/time/monotonic");
        let now = Ok(Some(Record::parsed(Value::Integer(0))));
        transcript.record_read(&at, &now).await.unwrap();
        let (pending, drained) = drained();
        for _ in 0..6 {
            transcript.record_clock(10_000_000);
            transcript.record_clock(0);
            transcript.record_read(&pending, &drained).await.unwrap();
        }
        // An irregular advance ends the run.
        transcript.record_clock(5_000_000);
        transcript.record_read(&pending, &drained).await.unwrap();
        transcript.tail().unwrap().finish().await.unwrap();
        let lines = read_log(&log).await.unwrap();
        assert_eq!(lines.len(), 5, "{lines:?}");
        assert!(!lines.iter().any(is_clock_record));
        assert_eq!(lines[0].get(&path!("advance_ns")), None);
        assert_eq!(
            lines[1].get(&path!("advance_ns")),
            Some(&Value::Integer(10_000_000))
        );
        assert_eq!(lines[3], repeat(1, 4));
        assert_eq!(
            lines[4].get(&path!("advance_ns")),
            Some(&Value::Integer(5_000_000))
        );
        assert_eq!(operations(&lines).unwrap().count(), 8);
        // A seek adds the advances before its horizon to the read ticks.
        for (to, ticks) in [(1, 1), (2, 11), (5, 41), (7, 61), (8, 66)] {
            let seek = BlockTranscript::seeking(log.clone(), Some(to))
                .await
                .unwrap();
            assert_eq!(seek.preamble_profile(|_| false).clock_ticks, ticks, "{to}");
        }
        // A replay answers every operation, the advances aside.
        let mut replay = BlockTranscript::replaying(log.clone()).await.unwrap();
        replay.replay_read(&at).unwrap().unwrap();
        for _ in 0..7 {
            assert_eq!(
                replay.replay_read(&pending).unwrap().unwrap().as_value(),
                Some(&Value::Array(Vec::new()))
            );
        }
        assert_eq!(replay.remaining(), 0);
    }

    /// A clock advance that is not a natural number — negative, a float, a
    /// string, past u64 — on an entry, a turn or turned line, or an older
    /// clock record, refuses the transcript when it is loaded.
    #[tokio::test]
    async fn malformed_clock_advances_are_refused() {
        let line = |text: &str| -> Value {
            let json: serde_json::Value = serde_json::from_str(text).unwrap();
            from_value(structfs_serde_store::to_value(&json).unwrap()).unwrap()
        };
        let entry = r#"{"op":"read","path":"iso/self/id","answer":"absent","advance_ns":ADV}"#;
        let turn = r#"{"op":"turn","budget":1,"woke":{"reason":"start"},"advance_ns":ADV}"#;
        let turned = r#"{"op":"turned","result":1,"advance_ns":ADV}"#;
        let clock = r#"{"op":"clock","advance_ns":ADV}"#;
        for template in [entry, turn, turned, clock] {
            for bad in ["-5", "1.5", "\"10\"", "18446744073709551616"] {
                let text = template.replace("ADV", bad);
                let log = host_store(LogStore::open(MemoryAppendBacking::new()).unwrap());
                write_line(&log, line(&text)).await.unwrap();
                let refused = BlockTranscript::replaying(log).await.err();
                assert!(refused.is_some(), "{text} was accepted");
            }
            // A natural advance reads.
            let log = host_store(LogStore::open(MemoryAppendBacking::new()).unwrap());
            write_line(&log, line(&template.replace("ADV", "5")))
                .await
                .unwrap();
            assert!(BlockTranscript::replaying(log).await.is_ok(), "{template}");
        }
    }

    /// A recording made before clock advances rode on operation lines holds
    /// clock records: lines that are not operations, which a seek adds to
    /// its clock and a replay passes over, exactly as before.
    #[tokio::test]
    async fn older_clock_records_still_replay_and_seek() {
        let log = host_store(LogStore::open(MemoryAppendBacking::new()).unwrap());
        let at = path!("iso/time/monotonic");
        let read = |ms: i64| {
            to_value(&TranscriptEntry {
                op: "read".to_string(),
                path: at.clone(),
                answer: TranscriptAnswer::Found(Record::parsed(Value::Integer(ms * 1_000_000))),
                wrote: None,
                payload: None,
                stamp: None,
                advance_ns: None,
            })
            .unwrap()
        };
        let clock = |ns: i64| {
            Value::Map(std::collections::BTreeMap::from([
                ("op".to_string(), Value::from(CLOCK_RECORD)),
                ("advance_ns".to_string(), Value::Integer(ns)),
            ]))
        };
        for line in [
            read(0),
            clock(10_000_000),
            read(11),
            clock(5_000_000),
            read(17),
        ] {
            write_line(&log, line).await.unwrap();
        }
        let lines = read_log(&log).await.unwrap();
        assert_eq!(lines.iter().filter(|line| is_clock_record(line)).count(), 2);
        assert_eq!(operations(&lines).unwrap().count(), 3);
        for (to, ticks) in [(1, 1), (2, 12), (3, 18)] {
            let seek = BlockTranscript::seeking(log.clone(), Some(to))
                .await
                .unwrap();
            assert_eq!(seek.preamble_profile(|_| false).clock_ticks, ticks, "{to}");
        }
        let mut replay = BlockTranscript::replaying(log.clone()).await.unwrap();
        for ms in [0, 11, 17] {
            assert!(replay.take_pins().is_empty());
            let answer = replay.replay_read(&at).unwrap().unwrap();
            assert_eq!(answer.as_value(), Some(&Value::Integer(ms * 1_000_000)));
        }
        assert_eq!(replay.remaining(), 0);
    }

    #[tokio::test]
    async fn preamble_profiles_count_repeated_operations() {
        let found = |at: &str| {
            (
                Path::parse(at).unwrap(),
                Ok(Some(Record::parsed(Value::from("x")))),
            )
        };
        let mut reads = Vec::new();
        for _ in 0..5 {
            reads.extend([found("iso/random/uuid"), found("iso/time/now")]);
        }
        reads.push(found("iso/random/uuid"));
        let (_, log) = record_reads(&reads).await;
        assert!(read_log(&log).await.unwrap().iter().any(is_repeat_record));
        let seek = BlockTranscript::seeking(log.clone(), None).await.unwrap();
        let profile = seek.preamble_profile(|_| false);
        assert_eq!((profile.entropy_words, profile.clock_ticks), (12, 5));
        let seek = BlockTranscript::seeking(log, Some(7)).await.unwrap();
        let profile = seek.preamble_profile(|_| false);
        assert_eq!((profile.entropy_words, profile.clock_ticks), (8, 3));

        let log = host_store(LogStore::open(MemoryAppendBacking::new()).unwrap());
        let mut transcript = BlockTranscript::recording(log.clone(), false);
        let (at, answer) = found("iso/time/after/9223372036854");
        transcript.record_read(&at, &answer).await.unwrap();
        log.write(
            &path!("append"),
            Record::parsed(repeat(1, MAX_REPEAT_COUNT)),
        )
        .await
        .unwrap();
        let seek = BlockTranscript::seeking(log, None).await.unwrap();
        assert_eq!(seek.preamble_profile(|_| false).clock_ticks, u64::MAX);

        // Entropy saturates the same way — past 2^53 and past 2^64 (the
        // browser host's `preambleProfile` pins the same counts).
        for (count, words) in [
            (MAX_REPEAT_COUNT, u64::MAX),
            (1 << 40, (1u64 << 40) * 131_072 + 131_072),
        ] {
            let log = host_store(LogStore::open(MemoryAppendBacking::new()).unwrap());
            let mut transcript = BlockTranscript::recording(log.clone(), false);
            let (at, answer) = found("iso/random/bytes/1048576");
            transcript.record_read(&at, &answer).await.unwrap();
            log.write(&path!("append"), Record::parsed(repeat(1, count)))
                .await
                .unwrap();
            let seek = BlockTranscript::seeking(log, None).await.unwrap();
            assert_eq!(seek.preamble_profile(|_| false).entropy_words, words);
        }
    }

    /// A found read of `at`, for the restore tests below.
    fn found_read(at: &str) -> (Path, Result<Option<Record>, Error>) {
        (
            Path::parse(at).unwrap(),
            Ok(Some(Record::parsed(Value::from(7)))),
        )
    }

    /// Spec 16, *Restoring*: a restore's cursor inside a repeat line
    /// leaves it partly consumed. An operation `until` then cuts at the
    /// horizon counted from the cursor, wherever it falls, and the
    /// fast-forward counts only the operations replayed.
    #[tokio::test]
    async fn an_operation_until_after_a_cursor_inside_a_repeat_line() {
        let mut reads: Vec<_> = (0..20).map(|_| found_read("iso/random/int")).collect();
        reads.push(found_read("iso/self/id"));
        let (_, log) = record_reads(&reads).await;
        assert!(read_log(&log).await.unwrap().iter().any(is_repeat_record));
        for (until, words) in [(8u64, 2u64), (16, 10), (21, 14)] {
            let mut replay = BlockTranscript::replaying_from(
                log.clone(),
                6,
                Some(crate::checkpoint::Until::Operations(until)),
                |_| false,
            )
            .await
            .unwrap();
            assert_eq!(replay.remaining() as u64, until - 6, "until {until}");
            assert_eq!(replay.take_forward(), Some((words, 0)), "until {until}");
            for (at, _) in &reads[6..until as usize] {
                assert!(!replay.handoff_ready(), "until {until}");
                replay.replay_read(at).unwrap();
            }
            assert!(replay.handoff_ready(), "until {until}");
            assert_eq!(replay.position(), Some(until));
        }
    }

    /// Spec 16, *Restoring*: a stamp `until` after a cursor inside a
    /// repeat line (of period 2, the cursor at an odd phase) lands inside
    /// the line: the landing's profile counts what was replayed from the
    /// cursor, in the line's phase.
    #[tokio::test]
    async fn a_stamp_until_lands_inside_a_repeat_line_after_a_cursor_in_it() {
        let mut reads = Vec::new();
        for _ in 0..10 {
            reads.extend([found_read("iso/random/int"), found_read("iso/time/now")]);
        }
        reads.push(found_read("iso/self/id"));
        let (_, log) = record_reads(&reads).await;
        assert!(read_log(&log).await.unwrap().iter().any(is_repeat_record));
        let mut replay = BlockTranscript::replaying_from(
            log,
            5,
            Some(crate::checkpoint::Until::Point(UnitPoint::stamp(1))),
            |_| false,
        )
        .await
        .unwrap();
        // Operations 5..10: time, random, time, random, time.
        for (at, _) in &reads[5..10] {
            replay.replay_read(at).unwrap();
        }
        assert_eq!(replay.position(), Some(10));
        let profile = replay.land(|_| false);
        assert_eq!((profile.entropy_words, profile.clock_ticks), (2, 3));
    }

    /// Spec 16, *Restoring*: a restore's replay that writes to a wired
    /// peer before its `until` is refused as a seek's is: an operation
    /// horizon when the transcript loads, a stamp at its landing.
    #[tokio::test]
    async fn an_until_past_a_peer_write_is_refused() {
        let log = host_store(LogStore::open(MemoryAppendBacking::new()).unwrap());
        let mut transcript = BlockTranscript::recording(log.clone(), false);
        let (at, answer) = found_read("iso/self/id");
        transcript.record_read(&at, &answer).await.unwrap();
        transcript
            .record_write(
                &path!("services/kv/x"),
                digest(&Record::parsed(Value::from(1))),
                None,
                &Ok(path!("x")),
            )
            .await
            .unwrap();
        transcript.record_read(&at, &answer).await.unwrap();
        transcript.tail().unwrap().finish().await.unwrap();
        let until = |n| Some(crate::checkpoint::Until::Operations(n));
        let refused = BlockTranscript::replaying_from(log.clone(), 0, until(2), |_| false)
            .await
            .err()
            .unwrap();
        assert!(
            matches!(&refused, Error::Conflict { message } if message.contains("writes to 'services/kv/x'")),
            "{refused}"
        );
        // Before the write, and through a resumable mount, it is sound.
        BlockTranscript::replaying_from(log.clone(), 0, until(1), |_| false)
            .await
            .unwrap();
        BlockTranscript::replaying_from(log.clone(), 0, until(3), |_| true)
            .await
            .unwrap();
        let mut stamp = BlockTranscript::replaying_from(
            log,
            0,
            Some(crate::checkpoint::Until::Point(UnitPoint::stamp(1))),
            |_| false,
        )
        .await
        .unwrap();
        stamp.replay_read(&at).unwrap();
        stamp
            .replay_write(
                &path!("services/kv/x"),
                digest(&Record::parsed(Value::from(1))),
            )
            .unwrap();
        let landed = stamp.land(|_| false);
        assert_eq!(
            landed.peer_write.map(|(_, at)| at),
            Some(path!("services/kv/x"))
        );
    }

    /// Whether an operation count falls inside a recorded turn, and the
    /// boundaries around it.
    #[test]
    fn turn_around_names_the_boundaries_of_a_turn() {
        let op = |op: &str| {
            Value::Map(std::collections::BTreeMap::from([(
                "op".to_string(),
                Value::from(op),
            )]))
        };
        let read = Value::Map(std::collections::BTreeMap::from([
            ("op".to_string(), Value::from("read")),
            ("path".to_string(), Value::from("iso/self/id")),
        ]));
        // 0 turn, 1 read, 2 turned | 3 turn, 4 read (never returns)
        let lines = [
            op("turn"),
            read.clone(),
            op("turned"),
            op("turn"),
            read.clone(),
        ];
        assert_eq!(turn_around(&lines, 0).unwrap(), None);
        assert_eq!(turn_around(&lines, 1).unwrap(), Some((0, Some(3))));
        assert_eq!(turn_around(&lines, 2).unwrap(), Some((0, Some(3))));
        assert_eq!(turn_around(&lines, 3).unwrap(), None);
        assert_eq!(turn_around(&lines, 4).unwrap(), Some((3, None)));
        assert_eq!(turn_around(&lines, 5).unwrap(), Some((3, None)));
        // No turn lines: a boundary everywhere.
        assert_eq!(turn_around(&[read.clone(), read], 1).unwrap(), None);
    }

    /// [`turn_around`] by expanding every operation: what the line-based
    /// walk must agree with.
    fn turn_around_expanded(lines: &[Value], n: u64) -> TurnAround {
        let mut at = Around {
            open: false,
            before: 0,
        };
        for (i, (_, line)) in (0u64..).zip(operations(lines).unwrap()) {
            if let Some(answer) = at.step(i, Kind::of(&line), n) {
                return answer;
            }
        }
        at.open.then_some((at.before, None))
    }

    /// `turn_around` reads repeat lines without expanding them, and agrees
    /// with the expanded walk at every operation count: repeat lines of
    /// whole turns, of a turn left open, of no turns, and cycles starting
    /// anywhere in a turn.
    #[test]
    fn turn_around_jumps_repeat_lines_exactly() {
        let op = |op: &str| {
            Value::Map(std::collections::BTreeMap::from([(
                "op".to_string(),
                Value::from(op),
            )]))
        };
        let (turn, turned, read) = (op("turn"), op("turned"), op("read"));
        let transcripts = [
            vec![
                turn.clone(),
                read.clone(),
                turned.clone(),
                repeat(3, 30),
                turn.clone(),
                read.clone(),
                repeat(2, 9),
                turned.clone(),
                read.clone(),
                repeat(1, 10),
            ],
            vec![
                turn.clone(),
                read.clone(),
                read.clone(),
                turned.clone(),
                read.clone(),
                repeat(5, 23),
                turn.clone(),
                repeat(1, 5),
            ],
            vec![
                read.clone(),
                turn.clone(),
                turned.clone(),
                repeat(3, 40),
                read.clone(),
                turn.clone(),
                read.clone(),
                turned.clone(),
                repeat(4, 17),
            ],
            // Each turn opens at a cycle's end and returns in the next.
            vec![
                read.clone(),
                turn.clone(),
                turned.clone(),
                read.clone(),
                turn.clone(),
                repeat(3, 31),
                turned.clone(),
            ],
            // A turn open across a cycle's end returns two operations into
            // the next.
            vec![
                turn.clone(),
                read.clone(),
                turned.clone(),
                read.clone(),
                turn.clone(),
                read.clone(),
                repeat(5, 20),
                turned.clone(),
            ],
        ];
        for lines in &transcripts {
            let total = operation_count(lines).unwrap();
            for n in 0..=total + 1 {
                assert_eq!(
                    turn_around(lines, n).unwrap(),
                    turn_around_expanded(lines, n),
                    "n {n} of {lines:?}"
                );
            }
        }
        // A repeat line of a billion idle turns costs a few cycles.
        let long = [
            turn.clone(),
            read.clone(),
            turned.clone(),
            repeat(3, 3_000_000_000),
        ];
        assert_eq!(
            turn_around(&long, 2_999_999_998).unwrap(),
            Some((2_999_999_997, Some(3_000_000_000)))
        );
        assert_eq!(turn_around(&long, 2_999_999_997).unwrap(), None);
    }

    /// The encoder's decisions alone: a run starts on the third cycle, at
    /// the smallest period, and ends at the first operation off it.
    #[test]
    fn runs_start_on_the_third_cycle() {
        let mut encoder = RunEncoder::default();
        let a = Value::from("a");
        let b = Value::from("b");
        let steps: Vec<Step> = [&a, &a, &a, &a, &b, &a, &b, &a, &b, &a]
            .into_iter()
            .map(|v| {
                let step = encoder.step(v);
                if let Step::Start { period, .. } = step {
                    encoder.begin(period, 0);
                }
                step
            })
            .collect();
        let start = |period, ended| Step::Start { ended, period };
        assert_eq!(
            steps,
            [
                Step::Plain { ended: None },
                Step::Plain { ended: None },
                start(1, None),
                Step::Join,
                Step::Plain {
                    ended: Some(Run {
                        period: 1,
                        count: 2,
                        line: 0,
                        stamps: Stamps::default(),
                    })
                },
                Step::Plain { ended: None },
                Step::Plain { ended: None },
                start(2, None),
                Step::Join,
                Step::Join,
            ]
        );
        assert_eq!(encoder.end().map(|run| run.count), Some(3));
        assert_eq!(encoder.end(), None);
    }

    /// Where a seek to a unit lands, counted in operations: through the
    /// first turned line at the stamp, or into the turn that crosses it.
    fn turn_of(budget: u64, reason: &str) -> Value {
        turn_line(&TurnInputs {
            budget,
            limits: Default::default(),
            woke: crate::turn::woke(reason),
        })
    }

    fn read_stamped(stamp: Stamp) -> Value {
        let mut entry = to_value(&TranscriptEntry {
            op: "read".to_string(),
            path: path!("iso/random/int"),
            answer: TranscriptAnswer::Absent,
            wrote: None,
            payload: None,
            stamp: Some(stamp),
            advance_ns: None,
        })
        .unwrap();
        entry.normalize();
        entry
    }

    #[test]
    fn unit_horizons_count_the_operations_before_the_landing() {
        let read = |stamp: u64| read_stamped(Stamp::One(stamp));
        let lines = vec![
            Value::Map(std::collections::BTreeMap::from([
                ("op".to_string(), Value::from(COMPAT_RECORD)),
                ("replay_key".to_string(), Value::from("k")),
            ])),
            turn_of(10, "start"),
            read(5),
            turned_line(0, Some(&Stamp::One(10))),
            turn_of(10, "budget"),
            read(15),
            read(20),
            turned_line(0, Some(&Stamp::One(20))),
        ];
        for (stamp, ops) in [(0, 0), (10, 3), (12, 4), (15, 5), (20, 7)] {
            assert_eq!(unit_horizon(&lines, stamp).unwrap(), ops, "stamp {stamp}");
        }
        assert!(matches!(
            unit_horizon(&lines, 25),
            Err(Error::Conflict { .. })
        ));
    }

    /// Spec 16, *In any unit*: a horizon in another unit, from the stamp
    /// maps; the compat record names the primary (first) unit.
    #[test]
    fn unit_horizons_in_another_unit_read_the_stamp_maps() {
        let at = |ticks: u64, beats: u64| {
            Stamp::Units(std::collections::BTreeMap::from([
                ("beats".to_string(), beats),
                ("ticks".to_string(), ticks),
            ]))
        };
        let lines = vec![
            Value::Map(std::collections::BTreeMap::from([
                ("op".to_string(), Value::from(COMPAT_RECORD)),
                (
                    "units".to_string(),
                    Value::Array(vec![Value::from("ticks"), Value::from("beats")]),
                ),
            ])),
            turn_of(10, "start"),
            read_stamped(at(5, 100)),
            turned_line(1, Some(&at(10, 100))),
            turn_of(10, "wake"),
            read_stamped(at(10, 1000)),
            read_stamped(at(15, 1100)),
            turned_line(0, Some(&at(20, 1200))),
        ];
        assert_eq!(declared_units(&lines).unwrap(), ["ticks", "beats"]);
        // In beats: 100 is the first turn's end; 500 and 1000 fall in the
        // second, before the first operation stamped past them.
        for (beats, ops) in [(100, 3), (500, 4), (1000, 5), (1100, 6), (1200, 7)] {
            assert_eq!(
                unit_horizon_in(&lines, Some("beats"), beats).unwrap(),
                ops,
                "beats {beats}"
            );
        }
        // The primary, by name or not, reads `ticks`.
        assert_eq!(unit_horizon_in(&lines, None, 15).unwrap(), 6);
        assert!(unit_horizon_in(&lines, Some("beats"), 1201).is_err());
    }

    /// Spec 16: a stamp is not identity, but a repeat line goes on only
    /// while its stamps are an arithmetic progression; the line holds it
    /// as `{first, step}`, and expands to exactly the stamps recorded.
    #[test]
    fn stamped_runs_follow_their_progression() {
        let at = |stamp: u64| {
            let mut map =
                std::collections::BTreeMap::from([("op".to_string(), Value::from("read"))]);
            map.insert("stamp".to_string(), Value::Unsigned(stamp));
            let mut value = Value::Map(map);
            value.normalize();
            value
        };
        let mut encoder = RunEncoder::default();
        let mut decided = Vec::new();
        for stamp in [0, 2, 4, 6, 8, 11, 13] {
            let step = encoder.step(&at(stamp));
            if let Step::Start { period, .. } = step {
                encoder.begin(period, 3);
            }
            decided.push(step);
        }
        let run = Run {
            period: 1,
            count: 3,
            line: 3,
            stamps: Stamps {
                first: Some(Stamp::One(4)),
                step: Some(Stamp::One(2)),
                count: 3,
            },
        };
        assert_eq!(
            decided,
            [
                Step::Plain { ended: None },
                Step::Plain { ended: None },
                Step::Start {
                    ended: None,
                    period: 1
                },
                Step::Join,
                Step::Join,
                // 11 is off the progression 4, 6, 8, (10): its own line.
                Step::Plain {
                    ended: Some(run.clone())
                },
                // And a new line starts from it.
                Step::Start {
                    ended: None,
                    period: 1
                },
            ]
        );
        let line = run.to_value();
        assert_eq!(progression_of(&line), Some(Progression::One(4, 2)));
        let lines = vec![at(0), at(2), line];
        let stamps: Vec<_> = operations(&lines)
            .unwrap()
            .map(|(_, op)| stamp_of(&op))
            .collect();
        assert_eq!(
            stamps,
            [0, 2, 4, 6, 8].map(|n| Some(Stamp::One(n))).to_vec()
        );
    }

    /// Spec 16, *Stamps on entries*, several units: a repeat line holds one
    /// progression per unit, and goes on only while every unit's stamps
    /// fit theirs; expanded, it is exactly the stamps recorded.
    #[test]
    fn a_repeat_line_holds_a_progression_per_unit() {
        let at = |ticks: u64, beats: u64| {
            let stamp = Stamp::Units(std::collections::BTreeMap::from([
                ("beats".to_string(), beats),
                ("ticks".to_string(), ticks),
            ]));
            let mut value = Value::Map(std::collections::BTreeMap::from([
                ("op".to_string(), Value::from("read")),
                ("stamp".to_string(), stamp.to_value()),
            ]));
            value.normalize();
            value
        };
        let mut encoder = RunEncoder::default();
        let mut lines = Vec::new();
        // Ticks step by 1, beats by 0, then beats jumps: off the progression.
        let stamps = [(0, 7), (1, 7), (2, 7), (3, 7), (4, 7), (5, 9)];
        for (ticks, beats) in stamps {
            match encoder.step(&at(ticks, beats)) {
                Step::Start { ended, period } => {
                    lines.extend(ended.map(|run| run.to_value()));
                    encoder.begin(period, lines.len() as u64);
                }
                Step::Plain { ended } => {
                    lines.extend(ended.map(|run| run.to_value()));
                    lines.push(at(ticks, beats));
                }
                Step::Join => {}
                Step::Fill(run) => lines.push(run.to_value()),
            }
        }
        lines.extend(encoder.end().map(|run| run.to_value()));
        let repeat = lines
            .iter()
            .find(|line| is_repeat_record(line))
            .expect("a repeat line");
        assert_eq!(
            progression_of(repeat),
            Some(Progression::Units(std::collections::BTreeMap::from([
                ("beats".to_string(), (7, 0)),
                ("ticks".to_string(), (2, 1)),
            ])))
        );
        let expanded: Vec<_> = operations(&lines)
            .unwrap()
            .map(|(_, op)| stamp_of(&op))
            .collect();
        let recorded: Vec<_> = stamps
            .iter()
            .map(|(ticks, beats)| stamp_of(&at(*ticks, *beats)))
            .collect();
        assert_eq!(expanded, recorded);
    }
}
