//! Turn-driven Blocks
//! ([spec 16](https://github.com/StructFS/structfs/blob/main/isotope/spec/16-turns-and-checkpoints.md),
//! *Turns*).
//!
//! A core-wasm module that exports `turn(budget: i64) -> i32` is driven in
//! bounded steps instead of one `run()` call: the runtime chooses each
//! budget (in the unit the manifest's `turn.unit` names), a turn never
//! waits on a declared-blocking read, and a Block that has nothing to do
//! returns `1` (idle) after writing its wake set to `iso/turn/wake`.
//!
//! This module holds what the driver (`core_wasm`), the `/iso` surface and
//! the namespace share about one turn-driven Block: its unit, its wake set,
//! why the current turn began (`iso/turn/woke`) and whether a turn is in
//! flight. Every Block also gets a [`StampSlot`]: the `turn_stamp` global
//! as the latest import saw it, which stamps transcript entries.

use std::collections::BTreeMap;
use std::sync::Mutex;

use structfs_core_store::{Error, Path, Value};

/// The budget of an ordinary turn when neither the manifest's
/// `turn.quantum` nor the host chooses one.
pub(crate) const DEFAULT_QUANTUM: u64 = 1_000_000;

/// The most watches one wake set may name.
pub(crate) const MAX_WAKE_WATCHES: usize = 64;

/// The longest `replay_key` a manifest may declare, in bytes.
pub(crate) const MAX_REPLAY_KEY: usize = 256;

/// What a turn returns (spec 16, *The export*).
pub(crate) const RUNNING: i32 = 0;
pub(crate) const IDLE: i32 = 1;
pub(crate) const FINISHED: i32 = 2;
pub(crate) const STOPPED: i32 = 3;

/// The most units one Block may declare (spec 16, *The manifest*).
pub(crate) const MAX_UNITS: usize = 8;

/// The runtime's own unit (spec 16, *The `time` unit*): the Block's virtual
/// `iso/time/monotonic`, in nanoseconds. No declared unit may take its name.
pub(crate) const TIME_UNIT: &str = "time";

/// The primary unit's counter global (spec 16, *The stamp*).
pub(crate) const TURN_STAMP: &str = "turn_stamp";

/// One declared unit: its name and the exported global that counts it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UnitDecl {
    pub(crate) name: String,
    pub(crate) counter: String,
}

/// A manifest's `turn` declaration: its units, in index order (the
/// primary first, the others by their names' UTF-8 bytes), and the quantum
/// the Block suggests for an ordinary turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TurnSpec {
    /// The primary unit's name: the unit of `turn(budget)`.
    pub(crate) unit: String,
    pub(crate) quantum: u64,
    /// Every unit, in index order (`units[0]` is the primary).
    pub(crate) units: Vec<UnitDecl>,
    /// Declared as a legacy `turn.unit`: its counter, `turn_stamp`, need
    /// not be exported.
    pub(crate) legacy: bool,
}

impl TurnSpec {
    /// Whether the Block declares several units: its lines carry stamp
    /// maps and limits, its compat record and checkpoints its `units`.
    pub(crate) fn multi(&self) -> bool {
        self.units.len() > 1
    }

    /// The index of the unit named `name` (`turn_limit`'s number).
    pub(crate) fn index_of(&self, name: &str) -> Option<usize> {
        self.units.iter().position(|unit| unit.name == name)
    }

    /// The unit names in index order.
    pub(crate) fn names(&self) -> Vec<String> {
        self.units.iter().map(|unit| unit.name.clone()).collect()
    }

    /// The declaration a transcript or checkpoint records (`units`): the
    /// names in index order when the Block declares several, `None` for
    /// one (spec 16, *The replay key*).
    pub(crate) fn declaration(&self) -> Option<Vec<String>> {
        self.multi().then(|| self.names())
    }
}

fn manifest_json(manifest: &[u8]) -> Result<serde_json::Value, String> {
    serde_json::from_slice(manifest).map_err(|e| format!("manifest is not JSON: {e}"))
}

/// Whether `name` may name a unit in `turn.units`: 1 to 64 bytes, no `@`,
/// `=`, `/` or control character, and not `time`.
fn unit_name_ok(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name
            .chars()
            .any(|c| matches!(c, '@' | '=' | '/') || c.is_control())
        && name != TIME_UNIT
}

/// The keys of `turn.units` as the manifest's text spells them, repeats
/// kept: a JSON object's later key silently replaces an earlier one in a
/// parsed value, so a repeated unit name is found here (spec 16, *The
/// manifest*: the manifest is parsed refusing duplicate keys).
fn units_keys(manifest: &[u8]) -> Option<Vec<String>> {
    use serde::de::{Deserializer, IgnoredAny, MapAccess, Visitor};
    struct Keys(Option<Vec<String>>);
    struct Probe<'a>(&'a [&'a str]);
    impl<'de> serde::de::DeserializeSeed<'de> for Probe<'_> {
        type Value = Keys;
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Keys, D::Error> {
            d.deserialize_any(self)
        }
    }
    impl<'de> Visitor<'de> for Probe<'_> {
        type Value = Keys;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("any JSON")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Keys, A::Error> {
            let mut found = None;
            let mut keys = Vec::new();
            while let Some(key) = map.next_key::<String>()? {
                match self.0.split_first() {
                    // At the end of the path: this map's keys.
                    None => {
                        map.next_value::<IgnoredAny>()?;
                        keys.push(key);
                    }
                    Some((first, rest)) if key == *first => {
                        found = map.next_value_seed(Probe(rest))?.0;
                    }
                    Some(_) => {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
            }
            Ok(Keys(match self.0.is_empty() {
                true => Some(keys),
                false => found,
            }))
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Keys, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(Keys(None))
        }
        fn visit_bool<E>(self, _: bool) -> Result<Keys, E> {
            Ok(Keys(None))
        }
        fn visit_i64<E>(self, _: i64) -> Result<Keys, E> {
            Ok(Keys(None))
        }
        fn visit_u64<E>(self, _: u64) -> Result<Keys, E> {
            Ok(Keys(None))
        }
        fn visit_f64<E>(self, _: f64) -> Result<Keys, E> {
            Ok(Keys(None))
        }
        fn visit_str<E>(self, _: &str) -> Result<Keys, E> {
            Ok(Keys(None))
        }
        fn visit_unit<E>(self) -> Result<Keys, E> {
            Ok(Keys(None))
        }
    }
    let mut de = serde_json::Deserializer::from_slice(manifest);
    serde::de::DeserializeSeed::deserialize(Probe(&["turn", "units"]), &mut de)
        .ok()
        .and_then(|keys| keys.0)
}

/// The manifest's `turn` field, if it declares one: `{"unit": <string>,
/// "quantum"?}` (one unit, a legacy declaration) or `{"units": {name:
/// counter}, "primary"?, "quantum"?}` (spec 16, *The manifest*). Every
/// refusal names its field. Whether each counter is a mutable `i64`
/// global the module exports is the loader's to check
/// ([`crate::core_wasm`]).
pub(crate) fn manifest_turn(manifest: &[u8]) -> Result<Option<TurnSpec>, String> {
    let parsed = manifest_json(manifest)?;
    let Some(turn) = parsed.get("turn") else {
        return Ok(None);
    };
    let turn = turn
        .as_object()
        .ok_or_else(|| "`turn` must be an object".to_string())?;
    let quantum = match turn.get("quantum") {
        None => DEFAULT_QUANTUM,
        Some(quantum) => quantum
            .as_u64()
            .filter(|q| *q > 0 && i64::try_from(*q).is_ok())
            .ok_or_else(|| format!("`turn.quantum` must be a positive integer, not {quantum}"))?,
    };
    let (units, legacy) = match (turn.get("unit"), turn.get("units")) {
        (Some(_), Some(_)) => {
            return Err("`turn` declares `unit` or `units`, never both".into());
        }
        (Some(unit), None) => {
            let unit = match unit {
                serde_json::Value::String(unit) if !unit.is_empty() => unit.clone(),
                _ => return Err("`turn.unit` must be a non-empty string".into()),
            };
            if unit == TIME_UNIT {
                return Err(format!(
                    "`turn.unit` may not be `{TIME_UNIT}`: it names the runtime's built-in unit"
                ));
            }
            if turn.contains_key("primary") {
                return Err("`turn.primary` is given beside `turn.unit`".into());
            }
            (
                vec![UnitDecl {
                    name: unit,
                    counter: TURN_STAMP.to_string(),
                }],
                true,
            )
        }
        (None, Some(units)) => (declared_units(manifest, turn, units)?, false),
        (None, None) => return Err("`turn.unit` must be a non-empty string".into()),
    };
    Ok(Some(TurnSpec {
        unit: units[0].name.clone(),
        quantum,
        units,
        legacy,
    }))
}

/// `turn.units` and `turn.primary`, checked and put in index order.
fn declared_units(
    manifest: &[u8],
    turn: &serde_json::Map<String, serde_json::Value>,
    units: &serde_json::Value,
) -> Result<Vec<UnitDecl>, String> {
    let shape = || {
        format!("`turn.units` must map 1 to {MAX_UNITS} unit names to their counters' global names")
    };
    let map = units.as_object().ok_or_else(shape)?;
    if map.is_empty() || map.len() > MAX_UNITS {
        return Err(shape());
    }
    // A repeated name is never silently dropped.
    let keys = units_keys(manifest).unwrap_or_default();
    let mut seen = std::collections::BTreeSet::new();
    if let Some(repeated) = keys.iter().find(|key| !seen.insert(key.as_str())) {
        return Err(format!("`turn.units` repeats the unit `{repeated}`"));
    }
    let mut declared = Vec::new();
    let mut globals = std::collections::BTreeSet::new();
    for (name, counter) in map {
        if !unit_name_ok(name) {
            return Err(format!(
                "`turn.units`: `{name}` is not a unit name (1 to 64 bytes, no `@`, `=`, `/` or \
                 control character, and not `{TIME_UNIT}`)"
            ));
        }
        let serde_json::Value::String(counter) = counter else {
            return Err(format!(
                "`turn.units.{name}` must name its counter's global, a string"
            ));
        };
        if !globals.insert(counter.clone()) {
            return Err(format!(
                "`turn.units`: two units name the same global `{counter}`"
            ));
        }
        declared.push(UnitDecl {
            name: name.clone(),
            counter: counter.clone(),
        });
    }
    let primary = match turn.get("primary") {
        Some(serde_json::Value::String(primary)) => primary.clone(),
        Some(_) => return Err("`turn.primary` must name a unit of `turn.units`".into()),
        None if declared.len() == 1 => declared[0].name.clone(),
        None => {
            return Err("`turn.primary` must name the primary unit of several".into());
        }
    };
    let at = declared
        .iter()
        .position(|unit| unit.name == primary)
        .ok_or_else(|| format!("`turn.primary` `{primary}` names no unit of `turn.units`"))?;
    let primary = declared.remove(at);
    if primary.counter != TURN_STAMP {
        return Err(format!(
            "`turn.units.{}`: the primary unit's counter must be `{TURN_STAMP}`, not `{}`",
            primary.name, primary.counter
        ));
    }
    // The others by their names' UTF-8 bytes (a parsed map's order).
    declared.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
    declared.insert(0, primary);
    Ok(declared)
}

/// The unit declaration a manifest makes, as a transcript or checkpoint
/// records it: the names in index order when it declares several units,
/// `None` for one (or none).
pub(crate) fn manifest_units(manifest: &[u8]) -> Result<Option<Vec<String>>, String> {
    Ok(manifest_turn(manifest)?.and_then(|turn| turn.declaration()))
}

/// The manifest's `replay_key` (spec 16, *The replay key*), if it declares
/// one: a string of at most [`MAX_REPLAY_KEY`] bytes.
pub(crate) fn manifest_replay_key(manifest: &[u8]) -> Result<Option<String>, String> {
    match manifest_json(manifest)?.get("replay_key") {
        None => Ok(None),
        Some(serde_json::Value::String(key)) if key.len() <= MAX_REPLAY_KEY => {
            Ok(Some(key.clone()))
        }
        Some(_) => Err(format!(
            "`replay_key` must be a string of at most {MAX_REPLAY_KEY} bytes"
        )),
    }
}

/// The manifest's `observation_arena` (spec 16, *The observation path*),
/// if it declares one: `{"first": p, "pages": n}`, `n` positive pages from
/// page `p`, inside a 32-bit memory. As a byte range.
pub(crate) fn manifest_arena(manifest: &[u8]) -> Result<Option<std::ops::Range<usize>>, String> {
    let manifest = manifest_json(manifest)?;
    let Some(arena) = manifest.get("observation_arena") else {
        return Ok(None);
    };
    const PAGES: u64 = 65536;
    let field = |name: &str| arena.get(name).and_then(serde_json::Value::as_u64);
    match (
        arena.as_object().map(|map| map.len()),
        field("first"),
        field("pages"),
    ) {
        (Some(2), Some(first), Some(pages))
            if pages > 0 && first.checked_add(pages).is_some_and(|end| end <= PAGES) =>
        {
            let page = crate::archive::PAGE_SIZE;
            Ok(Some(first as usize * page..(first + pages) as usize * page))
        }
        _ => Err(format!(
            "`observation_arena` must be {{\"first\": p, \"pages\": n}}, n positive pages \
             within a 32-bit memory, not {arena}"
        )),
    }
}

/// The manifest's `caches` (spec 16, *Declared caches*): the page ranges
/// whose contents may differ without changing the Block's behaviour, as
/// `(first, pages)`; empty when it declares none. Each is `{"first": p,
/// "pages": n}`, `n` positive, within a 32-bit memory; anything else is
/// refused at load.
pub(crate) fn manifest_caches(manifest: &[u8]) -> Result<Vec<(u64, u64)>, String> {
    let manifest = manifest_json(manifest)?;
    let Some(caches) = manifest.get("caches") else {
        return Ok(Vec::new());
    };
    const PAGES: u64 = 65536;
    let malformed = || {
        format!(
            "`caches` must be a list of {{\"first\": p, \"pages\": n}}, n positive pages within a \
             32-bit memory, not {caches}"
        )
    };
    let list = caches.as_array().ok_or_else(malformed)?;
    list.iter()
        .map(|range| {
            let field = |name: &str| range.get(name).and_then(serde_json::Value::as_u64);
            match (
                range.as_object().map(|map| map.len()),
                field("first"),
                field("pages"),
            ) {
                (Some(2), Some(first), Some(pages))
                    if pages > 0 && first.checked_add(pages).is_some_and(|end| end <= PAGES) =>
                {
                    Ok((first, pages))
                }
                _ => Err(malformed()),
            }
        })
        .collect()
}

/// Declared caches against the Block's memory, in pages: `limit`, what it
/// may grow to (its declared `memory.max`, or its memory once instantiated
/// when it declares none), and `present`, its memory once instantiated
/// (its `start` function's growth included). No two ranges overlap, none
/// lies past `limit`, and together they leave at least one page of the
/// memory present compared. Caches that covered every page there would
/// let a Block opt out of the memory comparison altogether; any smaller
/// share is the Block's own declaration, which the split check reports
/// with its result.
pub(crate) fn check_caches(caches: &[(u64, u64)], limit: u64, present: u64) -> Result<(), String> {
    let mut sorted = caches.to_vec();
    sorted.sort_unstable();
    let (mut end, mut covered) = (0u64, 0u64);
    for (first, pages) in sorted {
        if first < end {
            return Err(format!("`caches` overlap at page {first}"));
        }
        if first + pages > limit {
            return Err(format!(
                "`caches` reach page {}, past the block's memory of {limit} pages",
                first + pages
            ));
        }
        end = first + pages;
        // The pages of this range the memory present holds.
        covered += (first + pages).min(present).saturating_sub(first);
    }
    if covered > 0 && covered >= present {
        return Err(format!(
            "`caches` cover all {present} pages of the block's memory: split invariance would \
             compare none"
        ));
    }
    Ok(())
}

/// `{"reason": <reason>}`: the `woke` of a turn no wake began.
pub(crate) fn woke(reason: &str) -> Value {
    Value::Map(BTreeMap::from([(
        "reason".to_string(),
        Value::from(reason),
    )]))
}

/// What a wake found when the runtime evaluated a wake set: the `woke` of
/// the turn it begins (`reason: "wake"`).
#[derive(Debug, Default)]
pub(crate) struct Wakes {
    pub(crate) mailbox: bool,
    pub(crate) shutdown: bool,
    pub(crate) deadline: bool,
    /// The tags whose targets were ready, in wake-set order.
    pub(crate) watches: Vec<Value>,
}

impl Wakes {
    pub(crate) fn to_value(&self) -> Value {
        Value::Map(BTreeMap::from([
            ("reason".to_string(), Value::from("wake")),
            ("mailbox".to_string(), Value::Bool(self.mailbox)),
            ("shutdown".to_string(), Value::Bool(self.shutdown)),
            ("deadline".to_string(), Value::Bool(self.deadline)),
            ("watches".to_string(), Value::Array(self.watches.clone())),
        ]))
    }
}

/// How an idle Block's wait ends: a wake fired. The interleaved turns an
/// idle Block is given (serve turns, spec 16 *Holds*; observation turns,
/// *Observation*) end its wait from outside it, without changing its
/// scheduling state: its driver's gate runs them and waits again.
pub(crate) enum IdleExit {
    /// A wake fired: the next ordinary turn begins with this `woke`.
    Woke(Value),
    /// The clock reached a `time` breakpoint inside the idle stretch: the
    /// Block took its stop hold, idle, and no turn is woken (spec 16,
    /// *Breakpoints*).
    Held,
}

/// A wake set as `iso/turn/wake` holds it: the value written (normalized)
/// and its parts.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WakeSet {
    pub(crate) value: Value,
    /// `(path, tag)`, in wake-set order.
    pub(crate) watches: Vec<(Path, Value)>,
    /// An instant on the Block's own `iso/time/monotonic` scale.
    pub(crate) deadline: Option<i64>,
}

impl WakeSet {
    /// Check a wake set's shape (`{"watches"?: [{path, tag}], "deadline"?:
    /// {"monotonic_ns": n}}`): anything else, or more than
    /// [`MAX_WAKE_WATCHES`] watches, is `InvalidArgument`. Whether each
    /// watch is watchable is the surface's to check.
    pub(crate) fn parse(value: &Value) -> Result<WakeSet, Error> {
        let malformed = |what: &str| Error::invalid_argument(format!("turn/wake: {what}"));
        let Value::Map(map) = value else {
            return Err(malformed("expected {watches?, deadline?}"));
        };
        if let Some(key) = map.keys().find(|k| *k != "watches" && *k != "deadline") {
            return Err(malformed(&format!("unknown field '{key}'")));
        }
        let watches = match map.get("watches") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(watches)) => {
                if watches.len() > MAX_WAKE_WATCHES {
                    return Err(malformed(&format!(
                        "at most {MAX_WAKE_WATCHES} watches ({} given)",
                        watches.len()
                    )));
                }
                watches
                    .iter()
                    .map(|watch| {
                        let Value::Map(watch) = watch else {
                            return Err(malformed("a watch is {path, tag}"));
                        };
                        let at = match watch.get("path") {
                            Some(Value::String(at)) => Path::parse(at)
                                .map_err(|e| malformed(&format!("bad watch path: {e}")))?,
                            _ => return Err(malformed("a watch has no path")),
                        };
                        Ok((at, watch.get("tag").cloned().unwrap_or(Value::Null)))
                    })
                    .collect::<Result<_, _>>()?
            }
            Some(_) => return Err(malformed("watches is an array")),
        };
        let deadline = match map.get("deadline") {
            None | Some(Value::Null) => None,
            Some(Value::Map(deadline)) => match deadline.get("monotonic_ns") {
                Some(Value::Integer(ns)) => Some(*ns),
                Some(Value::Unsigned(ns)) => Some(i64::try_from(*ns).unwrap_or(i64::MAX)),
                _ => return Err(malformed("deadline is {monotonic_ns}")),
            },
            Some(_) => return Err(malformed("deadline is {monotonic_ns}")),
        };
        let mut value = value.clone();
        value.normalize();
        Ok(WakeSet {
            value,
            watches,
            deadline,
        })
    }
}

/// What the driver, the `/iso` surface and the namespace share about one
/// turn-driven Block.
pub(crate) struct Turns {
    unit: String,
    state: Mutex<TurnState>,
}

struct TurnState {
    /// A turn is in flight: declared-blocking reads do not wait.
    in_turn: bool,
    /// Why the current (or last) turn began.
    woke: Value,
    /// The wake set in force.
    wake: Option<WakeSet>,
    /// Under the virtual clock, the instant each wake-set watch on
    /// `iso/time/after/{ms}` is due (`None` for any other watch), fixed at
    /// the first evaluation after the idle return that armed the wake set,
    /// so a wait broken by a hold (or a checkpoint and restore) resumes
    /// with the same instants rather than measuring the spans again.
    after_at: Option<Vec<Option<i64>>>,
    /// Under the virtual clock, when (in wall time) the idle wait from the
    /// virtual instant held here began: a wait an observation turn broke
    /// resumes counting from then, so a viewer never stretches a Block's
    /// waits (a hold, which stops time, starts it afresh).
    idle_since: Option<(i64, tokio::time::Instant)>,
    /// Under `Live`, the wall-clock instant each wake-set watch on
    /// `iso/time/after/{ms}` is due, fixed at the first wait after the idle
    /// return: a wait an observation turn broke resumes with the same
    /// instants, so a viewer never delays the wake.
    live_after: Option<Vec<Option<tokio::time::Instant>>>,
}

impl Turns {
    pub(crate) fn new(unit: String) -> Self {
        Self {
            unit,
            state: Mutex::new(TurnState {
                in_turn: false,
                woke: woke("start"),
                wake: None,
                after_at: None,
                idle_since: None,
                live_after: None,
            }),
        }
    }

    /// The idle return arms the wake set afresh: its time wakes are fixed
    /// again at their next evaluation.
    pub(crate) fn rearm_wake(&self) {
        let mut state = self.lock();
        state.after_at = None;
        state.idle_since = None;
        state.live_after = None;
    }

    /// Under `Live`, the wall-clock instants of the wake set's
    /// `iso/time/after/{ms}` watches, fixing them with `fix` when they are
    /// not yet.
    pub(crate) fn live_after_instants(
        &self,
        fix: impl FnOnce() -> Vec<Option<tokio::time::Instant>>,
    ) -> Vec<Option<tokio::time::Instant>> {
        let mut state = self.lock();
        if state.live_after.is_none() {
            state.live_after = Some(fix());
        }
        state.live_after.clone().unwrap_or_default()
    }

    /// When the virtual-clock idle wait from virtual instant `start` began:
    /// `now`, unless a wait from the same instant was broken off (by an
    /// observation turn) and resumes.
    pub(crate) fn idle_started(
        &self,
        start: i64,
        now: tokio::time::Instant,
    ) -> tokio::time::Instant {
        let mut state = self.lock();
        match state.idle_since {
            Some((from, at)) if from == start => at,
            _ => {
                state.idle_since = Some((start, now));
                now
            }
        }
    }

    /// The idle wait ended (a wake, or a hold, which stops time): the next
    /// one counts afresh.
    pub(crate) fn idle_ended(&self) {
        let mut state = self.lock();
        state.idle_since = None;
        state.live_after = None;
    }

    /// The fixed instants of the wake set's time wakes, fixing them with
    /// `fix` when they are not yet.
    pub(crate) fn after_instants(
        &self,
        fix: impl FnOnce() -> Vec<Option<i64>>,
    ) -> Vec<Option<i64>> {
        let mut state = self.lock();
        if state.after_at.is_none() {
            state.after_at = Some(fix());
        }
        state.after_at.clone().unwrap_or_default()
    }

    /// The fixed instants, if fixed (a checkpoint holds them).
    pub(crate) fn fixed_afters(&self) -> Option<Vec<Option<i64>>> {
        self.lock().after_at.clone()
    }

    /// A restored Block's fixed instants.
    pub(crate) fn set_fixed_afters(&self, after_at: Option<Vec<Option<i64>>>) {
        self.lock().after_at = after_at;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TurnState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A turn begins, for the reason `woke` says.
    pub(crate) fn begin(&self, woke: Value) {
        let mut state = self.lock();
        state.in_turn = true;
        state.woke = woke;
    }

    /// The turn returned (or trapped).
    pub(crate) fn end(&self) {
        self.lock().in_turn = false;
    }

    /// Why the current (or last) turn began.
    pub(crate) fn woke(&self) -> Value {
        self.lock().woke.clone()
    }

    /// Put back the `woke` an interleaved observation turn replaced: it
    /// leaves nothing of the Block's turn state changed.
    pub(crate) fn set_woke(&self, woke: Value) {
        self.lock().woke = woke;
    }

    /// Whether a turn is in flight.
    pub(crate) fn in_turn(&self) -> bool {
        self.lock().in_turn
    }

    /// The wake set in force.
    pub(crate) fn wake(&self) -> Option<WakeSet> {
        self.lock().wake.clone()
    }

    /// Replace (or, with `None`, clear) the wake set.
    pub(crate) fn set_wake(&self, wake: Option<WakeSet>) {
        let mut state = self.lock();
        state.wake = wake;
        state.after_at = None;
        state.live_after = None;
    }

    /// `iso/turn`: `{unit, wake?, woke}`.
    pub(crate) fn node(&self) -> Value {
        let state = self.lock();
        let mut map = BTreeMap::from([
            ("unit".to_string(), Value::from(self.unit.as_str())),
            ("woke".to_string(), state.woke.clone()),
        ]);
        if let Some(wake) = &state.wake {
            map.insert("wake".to_string(), wake.value.clone());
        }
        Value::Map(map)
    }
}

/// The Block's stamp (spec 16, *The stamp*) as the latest import or turn
/// return saw it: `turn_stamp`, or every declared unit's counter; `None`
/// for a Block that exports none.
#[derive(Default)]
pub(crate) struct StampSlot {
    stamp: Mutex<Option<crate::transcript::Stamp>>,
    /// A turn-driven Block's declared units, whose counters make its stamp
    /// (unset: `turn_stamp` alone).
    units: std::sync::OnceLock<Vec<UnitDecl>>,
}

impl StampSlot {
    pub(crate) fn get(&self) -> Option<crate::transcript::Stamp> {
        self.stamp.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn set(&self, stamp: Option<crate::transcript::Stamp>) {
        *self.stamp.lock().unwrap_or_else(|e| e.into_inner()) = stamp;
    }

    /// The declared units whose counters make the stamp.
    pub(crate) fn units(&self) -> Option<Vec<UnitDecl>> {
        self.units.get().cloned()
    }

    /// Declare the units (once, before the Block's first import).
    pub(crate) fn set_units(&self, units: Vec<UnitDecl>) {
        let _ = self.units.set(units);
    }
}

/// Poll `future` exactly once (spec 16, *A turn never waits on a declared
/// wait*: "tried once"), with a waker that does nothing, and drop it if it
/// is not ready.
pub(crate) fn poll_once<F: std::future::Future>(future: F) -> Option<F::Output> {
    let mut future = std::pin::pin!(future);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    match future.as_mut().poll(&mut cx) {
        std::task::Poll::Ready(output) => Some(output),
        std::task::Poll::Pending => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifests_declare_a_unit_and_a_quantum() {
        assert_eq!(manifest_turn(br#"{}"#).unwrap(), None);
        assert_eq!(
            manifest_turn(br#"{"turn": {"unit": "ticks"}}"#).unwrap(),
            Some(TurnSpec {
                unit: "ticks".into(),
                quantum: DEFAULT_QUANTUM,
                units: vec![UnitDecl {
                    name: "ticks".into(),
                    counter: TURN_STAMP.into()
                }],
                legacy: true,
            })
        );
        // Several units: the primary first, the others by name.
        let turn = manifest_turn(
            br#"{"turn": {"units": {"z": "z_n", "ticks": "turn_stamp", "beats": "b"},
                 "primary": "ticks"}}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(turn.names(), ["ticks", "beats", "z"]);
        assert_eq!(turn.unit, "ticks");
        assert!(turn.multi() && !turn.legacy);
        assert_eq!(turn.index_of("z"), Some(2));
        // One unit in `units` needs no primary.
        let one = manifest_turn(br#"{"turn": {"units": {"t": "turn_stamp"}}}"#)
            .unwrap()
            .unwrap();
        assert_eq!((one.declaration(), one.legacy), (None, false));
        assert_eq!(
            manifest_turn(br#"{"turn": {"unit": "ticks", "quantum": 1000}}"#)
                .unwrap()
                .unwrap()
                .quantum,
            1000
        );
        for bad in [
            &br#"{"turn": 5}"#[..],
            br#"{"turn": {}}"#,
            br#"{"turn": {"unit": ""}}"#,
            br#"{"turn": {"unit": "t", "quantum": 0}}"#,
            br#"{"turn": {"unit": "t", "quantum": -1}}"#,
            br#"{"turn": {"unit": "time"}}"#,
            br#"{"turn": {"unit": "t", "units": {"t": "turn_stamp"}}}"#,
            br#"{"turn": {"unit": "t", "primary": "t"}}"#,
            br#"{"turn": {"units": {}}}"#,
            br#"{"turn": {"units": []}}"#,
            br#"{"turn": {"units": {"t": "turn_stamp", "t": "b"}, "primary": "t"}}"#,
            br#"{"turn": {"units": {"a@b": "turn_stamp"}}}"#,
            br#"{"turn": {"units": {"a=b": "turn_stamp"}}}"#,
            br#"{"turn": {"units": {"a/b": "turn_stamp"}}}"#,
            br#"{"turn": {"units": {"": "turn_stamp"}}}"#,
            br#"{"turn": {"units": {"time": "turn_stamp"}}}"#,
            br#"{"turn": {"units": {"t": 5}}}"#,
            br#"{"turn": {"units": {"t": "turn_stamp", "u": "turn_stamp"}, "primary": "t"}}"#,
            br#"{"turn": {"units": {"t": "turn_stamp", "u": "b"}}}"#,
            br#"{"turn": {"units": {"t": "turn_stamp", "u": "b"}, "primary": "v"}}"#,
            br#"{"turn": {"units": {"t": "turn_stamp", "u": "b"}, "primary": "u"}}"#,
            br#"{"turn": {"units": {"a": "1", "b": "2", "c": "3", "d": "4", "e": "5", "f": "6",
                 "g": "7", "h": "8", "i": "turn_stamp"}, "primary": "i"}}"#,
        ] {
            assert!(
                manifest_turn(bad).is_err(),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn observation_arenas_are_page_ranges() {
        assert_eq!(manifest_arena(b"{}").unwrap(), None);
        assert_eq!(
            manifest_arena(br#"{"observation_arena": {"first": 6, "pages": 1}}"#).unwrap(),
            Some(6 * 65536..7 * 65536)
        );
        for bad in [
            &br#"{"observation_arena": 6}"#[..],
            br#"{"observation_arena": {"first": 6}}"#,
            br#"{"observation_arena": {"first": 6, "pages": 0}}"#,
            br#"{"observation_arena": {"first": 65535, "pages": 2}}"#,
            br#"{"observation_arena": {"first": 1, "pages": 1, "x": 1}}"#,
        ] {
            assert!(
                manifest_arena(bad).is_err(),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn caches_are_lists_of_page_ranges() {
        assert_eq!(manifest_caches(b"{}").unwrap(), Vec::new());
        assert_eq!(
            manifest_caches(
                br#"{"caches": [{"first": 7, "pages": 1}, {"first": 100, "pages": 4}]}"#
            )
            .unwrap(),
            [(7, 1), (100, 4)]
        );
        assert_eq!(manifest_caches(br#"{"caches": []}"#).unwrap(), Vec::new());
        for bad in [
            &br#"{"caches": {"first": 6, "pages": 1}}"#[..],
            br#"{"caches": [{"first": 6}]}"#,
            br#"{"caches": [{"first": 6, "pages": 0}]}"#,
            br#"{"caches": [{"first": 65535, "pages": 2}]}"#,
            br#"{"caches": [{"first": 1, "pages": 1, "x": 1}]}"#,
            br#"{"caches": [7]}"#,
        ] {
            assert!(
                manifest_caches(bad).is_err(),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn caches_lie_apart_inside_the_memory_and_leave_some_compared() {
        assert!(check_caches(&[], 8, 8).is_ok());
        assert!(check_caches(&[(7, 1), (2, 3)], 8, 8).is_ok());
        let refused = |caches: &[(u64, u64)], limit, present| {
            check_caches(caches, limit, present).unwrap_err()
        };
        assert!(refused(&[(2, 3), (4, 1)], 8, 8).contains("overlap at page 4"));
        assert!(refused(&[(2, 2), (2, 1)], 8, 8).contains("overlap"));
        assert!(refused(&[(7, 2)], 8, 8).contains("past the block's memory of 8 pages"));
        assert!(refused(&[(0, 4), (4, 4)], 8, 8).contains("cover all 8 pages"));
        // Judged against the memory present, not what it may grow to: a
        // 4 GiB `memory.max` with 100 pages present, all of them declared
        // caches, compares none (review round 2, finding 3).
        assert!(refused(&[(0, 65535)], 65536, 100).contains("cover all 100 pages"));
        assert!(check_caches(&[(1, 65535)], 65536, 100).is_ok());
        // A float is no page number, natively as in the browser host.
        assert!(manifest_caches(br#"{"caches": [{"first": 7.0, "pages": 1}]}"#).is_err());
    }

    #[test]
    fn replay_keys_are_bounded_strings() {
        assert_eq!(manifest_replay_key(b"{}").unwrap(), None);
        assert_eq!(
            manifest_replay_key(br#"{"replay_key": "a/1"}"#).unwrap(),
            Some("a/1".into())
        );
        assert!(manifest_replay_key(br#"{"replay_key": 1}"#).is_err());
        let long = format!(r#"{{"replay_key": "{}"}}"#, "k".repeat(257));
        assert!(manifest_replay_key(long.as_bytes()).is_err());
    }

    #[test]
    fn wake_sets_are_shape_checked() {
        let parse = |text: &str| {
            WakeSet::parse(
                &structfs_serde_store::json_to_value(serde_json::from_str(text).unwrap()).unwrap(),
            )
        };
        let wake = parse(
            r#"{"watches": [{"path": "iso/console/ready", "tag": "tty"}],
                "deadline": {"monotonic_ns": 5}}"#,
        )
        .unwrap();
        assert_eq!(wake.watches.len(), 1);
        assert_eq!(wake.deadline, Some(5));
        for bad in [
            r#"[]"#,
            r#"{"other": 1}"#,
            r#"{"watches": {}}"#,
            r#"{"watches": [{"tag": 1}]}"#,
            r#"{"deadline": 5}"#,
        ] {
            assert!(
                matches!(parse(bad), Err(Error::InvalidArgument { .. })),
                "{bad}"
            );
        }
        let many: Vec<_> = (0..=MAX_WAKE_WATCHES)
            .map(|_| r#"{"path": "iso/console/ready"}"#)
            .collect();
        assert!(matches!(
            parse(&format!(r#"{{"watches": [{}]}}"#, many.join(","))),
            Err(Error::InvalidArgument { .. })
        ));
    }

    #[test]
    fn a_ready_future_answers_once_and_a_pending_one_is_dropped() {
        assert_eq!(poll_once(async { 7 }), Some(7));
        assert_eq!(poll_once(std::future::pending::<()>()), None);
    }
}
