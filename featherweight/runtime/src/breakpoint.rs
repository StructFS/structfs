//! Breakpoints
//! ([spec 16](https://github.com/StructFS/structfs/blob/main/isotope/spec/16-turns-and-checkpoints.md),
//! *Breakpoints*).
//!
//! A breakpoint stops a Block exactly at a point named in one of its units
//! (or the runtime's `time`). It is runtime state, kept per Block beside
//! its holds ([`crate::hold::Holds`]) and served at `blocks/<b>/breakpoints`
//! by the management store, so a held instance takes one as readily as a
//! running one.
//!
//! Every breakpoint follows one lifecycle. A write takes effect at the
//! Block's next boundary — at once when no turn of it is in flight and it
//! does not replay, otherwise when the turn returns (or the replay hands
//! off) — and one the counters have already reached then is **missed**:
//! removed and reported in `turn.missed`. Before each ordinary live turn the
//! driver **trims** it toward the nearest breakpoint in each unit (the
//! primary's lowers the budget; another's is a limit), and after it every
//! breakpoint whose counter reached its `at` is **hit**: removed, reported
//! in `turn.hit`, and the Block takes its stop hold (by the turn's result).

use std::collections::{BTreeMap, VecDeque};

use structfs_core_store::{Error, Value};

use crate::transcript::Stamp;

/// The most breakpoints one Block holds (spec 16: `resource_limit` past).
pub(crate) const MAX_BREAKPOINTS: usize = 64;

/// The most missed breakpoints `turn.missed` keeps (the most recent).
pub(crate) const MAX_MISSED: usize = 64;

/// One breakpoint: its unit, always named (the primary's included), and
/// the counter it stops at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Breakpoint {
    pub(crate) unit: String,
    pub(crate) at: u64,
}

impl Breakpoint {
    /// `{unit, at}`, as `breakpoints/<id>` reads.
    pub(crate) fn to_value(&self) -> Value {
        Value::Map(BTreeMap::from([
            ("at".to_string(), Value::Unsigned(self.at)),
            ("unit".to_string(), Value::from(self.unit.as_str())),
        ]))
    }

    /// The listing entry of one hit or missed: `{id, unit, at}`, its id a
    /// canonical-decimal string.
    fn reported(&self, id: u64) -> BTreeMap<String, Value> {
        BTreeMap::from([
            ("id".to_string(), Value::from(id.to_string())),
            ("unit".to_string(), Value::from(self.unit.as_str())),
            ("at".to_string(), Value::Unsigned(self.at)),
        ])
    }
}

/// Where a Block stands, for its breakpoints: its counters (`stamp`), its
/// primary unit's name, and its virtual clock (`time`), when it has one.
pub(crate) struct Counters<'a> {
    pub(crate) stamp: Option<&'a Stamp>,
    pub(crate) primary: &'a str,
    pub(crate) time: Option<u64>,
}

impl Counters<'_> {
    /// The counter in `unit` now (`None`: the Block counts none there).
    pub(crate) fn of(&self, unit: &str) -> Option<u64> {
        if unit == crate::turn::TIME_UNIT {
            return self.time;
        }
        let unit = (unit != self.primary).then_some(unit);
        self.stamp?.counter(unit, Some(self.primary))
    }
}

/// One Block's breakpoints.
#[derive(Clone, Debug, Default)]
pub(crate) struct Breakpoints {
    /// In force, by id.
    set: BTreeMap<u64, Breakpoint>,
    /// Written, not yet in force: they take effect at the Block's next
    /// boundary (or its handoff, while it replays).
    pending: BTreeMap<u64, Breakpoint>,
    /// The next id to mint.
    next: u64,
    /// What the Block is stopped at, in id order.
    hit: Vec<(u64, Breakpoint)>,
    /// Missed breakpoints, oldest first, with the counter each was missed
    /// at: until the Block's next release.
    missed: VecDeque<(u64, Breakpoint, u64)>,
}

impl Breakpoints {
    /// Whether the Block has any breakpoint, or has minted one (a
    /// checkpoint then holds its breakpoints).
    pub(crate) fn any(&self) -> bool {
        self.next > 0 || !self.set.is_empty() || !self.pending.is_empty()
    }

    /// Mint a breakpoint: pending until the Block's next boundary. Past
    /// [`MAX_BREAKPOINTS`] it is `resource_limit`.
    pub(crate) fn add(&mut self, breakpoint: Breakpoint) -> Result<u64, Error> {
        if self.set.len() + self.pending.len() >= MAX_BREAKPOINTS {
            return Err(Error::resource_limit(format!(
                "a block holds at most {MAX_BREAKPOINTS} breakpoints"
            )));
        }
        let id = self.next;
        self.next += 1;
        self.pending.insert(id, breakpoint);
        Ok(id)
    }

    /// The breakpoint `id`, in force or pending.
    pub(crate) fn get(&self, id: u64) -> Option<&Breakpoint> {
        self.set.get(&id).or_else(|| self.pending.get(&id))
    }

    /// Delete `id`; `false` when it is gone.
    pub(crate) fn delete(&mut self, id: u64) -> bool {
        self.set.remove(&id).is_some() || self.pending.remove(&id).is_some()
    }

    /// Delete every breakpoint.
    pub(crate) fn clear(&mut self) {
        self.set.clear();
        self.pending.clear();
    }

    /// The listing: every breakpoint, in force or pending, by id.
    pub(crate) fn ids(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = self
            .set
            .keys()
            .chain(self.pending.keys())
            .copied()
            .collect();
        ids.sort_unstable();
        ids
    }

    /// The pending breakpoints take effect at a boundary at which the
    /// Block stands at `now`: one whose `at` the counters have reached is
    /// missed (removed, reported); the rest are in force.
    pub(crate) fn take_effect(&mut self, now: &Counters<'_>) {
        for (id, breakpoint) in std::mem::take(&mut self.pending) {
            match now.of(&breakpoint.unit) {
                Some(counter) if counter >= breakpoint.at => {
                    self.missed.push_back((id, breakpoint, counter));
                    while self.missed.len() > MAX_MISSED {
                        self.missed.pop_front();
                    }
                }
                _ => {
                    self.set.insert(id, breakpoint);
                }
            }
        }
    }

    /// The nearest breakpoint in force in each unit: the distance from
    /// `now` to it, by unit (what trims the next ordinary turn).
    pub(crate) fn nearest(&self, now: &Counters<'_>) -> BTreeMap<String, u64> {
        let mut nearest: BTreeMap<String, u64> = BTreeMap::new();
        for breakpoint in self.set.values() {
            let Some(counter) = now.of(&breakpoint.unit) else {
                continue;
            };
            let distance = breakpoint.at.saturating_sub(counter);
            let entry = nearest.entry(breakpoint.unit.clone()).or_insert(distance);
            *entry = (*entry).min(distance);
        }
        nearest
    }

    /// After an ordinary turn, at a boundary at which the Block stands at
    /// `now`: every breakpoint in force whose counter reached its `at` is
    /// hit — removed, and (unless `dropped`, the run being over) listed
    /// in `hit`, in id order. Then what was written during the turn takes
    /// effect. Answers whether any was hit.
    pub(crate) fn evaluate(&mut self, now: &Counters<'_>, dropped: bool) -> bool {
        let reached: Vec<u64> = self
            .set
            .iter()
            .filter(|(_, breakpoint)| {
                now.of(&breakpoint.unit)
                    .is_some_and(|counter| counter >= breakpoint.at)
            })
            .map(|(id, _)| *id)
            .collect();
        let hit: Vec<(u64, Breakpoint)> = reached
            .into_iter()
            .filter_map(|id| self.set.remove(&id).map(|breakpoint| (id, breakpoint)))
            .collect();
        let any = !hit.is_empty();
        if any && !dropped {
            self.hit = hit;
        }
        self.take_effect(now);
        any && !dropped
    }

    /// The Block is released (its stop hold resumed, or the last hold on
    /// its instance released): `hit` and `missed` are cleared.
    pub(crate) fn released(&mut self) {
        self.hit.clear();
        self.missed.clear();
    }

    /// A step runs: `hit` is cleared.
    pub(crate) fn stepped(&mut self) {
        self.hit.clear();
    }

    /// Whether the Block is stopped at breakpoints.
    pub(crate) fn is_hit(&self) -> bool {
        !self.hit.is_empty()
    }

    /// `turn.hit`, when the Block is stopped at breakpoints.
    pub(crate) fn hit_value(&self) -> Option<Value> {
        (!self.hit.is_empty()).then(|| {
            Value::Array(
                self.hit
                    .iter()
                    .map(|(id, breakpoint)| Value::Map(breakpoint.reported(*id)))
                    .collect(),
            )
        })
    }

    /// `turn.missed`, when any was missed since the last release.
    pub(crate) fn missed_value(&self) -> Option<Value> {
        (!self.missed.is_empty()).then(|| {
            Value::Array(
                self.missed
                    .iter()
                    .map(|(id, breakpoint, stamp)| {
                        let mut entry = breakpoint.reported(*id);
                        entry.insert("stamp".to_string(), Value::Unsigned(*stamp));
                        Value::Map(entry)
                    })
                    .collect(),
            )
        })
    }

    /// What a checkpoint holds (spec 16, *What a checkpoint holds*):
    /// `{set, next, hit?}`, every breakpoint written counted as in force (a
    /// capture runs at a boundary, where every write before it has taken
    /// effect).
    pub(crate) fn capture(&self) -> Value {
        let set: BTreeMap<String, Value> = self
            .set
            .iter()
            .chain(self.pending.iter())
            .map(|(id, breakpoint)| (id.to_string(), breakpoint.to_value()))
            .collect();
        let mut map = BTreeMap::from([
            ("set".to_string(), Value::Map(set)),
            ("next".to_string(), Value::Unsigned(self.next)),
        ]);
        if let Some(hit) = self.hit_value() {
            map.insert("hit".to_string(), hit);
        }
        Value::Map(map)
    }

    /// A restored Block's breakpoints, from its checkpoint's: the same ids,
    /// minting past `next`, and `hit` as captured. They are in force at
    /// once, or (`replaying`) pending until its handoff, where those the
    /// replay passed are missed.
    pub(crate) fn restored(value: &Value, replaying: bool) -> Option<Self> {
        let parsed = parse(value)?;
        let mut restored = Breakpoints {
            next: parsed.next,
            hit: parsed.hit,
            ..Default::default()
        };
        match replaying {
            true => restored.pending = parsed.set,
            false => restored.set = parsed.set,
        }
        Some(restored)
    }
}

/// A checkpoint's `breakpoints`, parsed.
pub(crate) struct Parsed {
    pub(crate) set: BTreeMap<u64, Breakpoint>,
    pub(crate) next: u64,
    pub(crate) hit: Vec<(u64, Breakpoint)>,
}

fn unsigned(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Unsigned(n) => Some(*n),
        Value::Integer(n) => u64::try_from(*n).ok(),
        _ => None,
    }
}

/// `{unit, at}`, as a checkpoint holds one.
fn breakpoint_of(value: &Value) -> Option<Breakpoint> {
    let Value::Map(map) = value else {
        return None;
    };
    if map.keys().any(|key| key != "unit" && key != "at") {
        return None;
    }
    match map.get("unit") {
        Some(Value::String(unit)) => Some(Breakpoint {
            unit: unit.clone(),
            at: unsigned(map.get("at"))?,
        }),
        _ => None,
    }
}

/// A checkpoint's `breakpoints` (`{set, next, hit?}`), its ids canonical
/// decimals below `next`; `None` for any other shape.
pub(crate) fn parse(value: &Value) -> Option<Parsed> {
    let Value::Map(map) = value else {
        return None;
    };
    if map
        .keys()
        .any(|key| !matches!(key.as_str(), "set" | "next" | "hit"))
    {
        return None;
    }
    let next = unsigned(map.get("next"))?;
    let id = |text: &str| structfs_core_store::PathComponent::id_of(text).filter(|id| *id < next);
    let set = match map.get("set") {
        Some(Value::Map(set)) => set
            .iter()
            .map(|(key, breakpoint)| Some((id(key)?, breakpoint_of(breakpoint)?)))
            .collect::<Option<BTreeMap<_, _>>>()?,
        _ => return None,
    };
    let hit = match map.get("hit") {
        None => Vec::new(),
        Some(Value::Array(hit)) => hit
            .iter()
            .map(|entry| {
                let Value::Map(fields) = entry else {
                    return None;
                };
                if fields
                    .keys()
                    .any(|key| !matches!(key.as_str(), "id" | "unit" | "at"))
                {
                    return None;
                }
                let at = match fields.get("id") {
                    Some(Value::String(text)) => id(text)?,
                    _ => return None,
                };
                let mut rest = fields.clone();
                rest.remove("id");
                Some((at, breakpoint_of(&Value::Map(rest))?))
            })
            .collect::<Option<Vec<_>>>()?,
        Some(_) => return None,
    };
    Some(Parsed { set, next, hit })
}

/// A breakpoint write's payload (`{"unit"?: u, "at": n}`): the unit as
/// written (`None`: the primary) and `at`. Any other shape is
/// `invalid_argument`.
pub(crate) fn request(value: &Value) -> Result<(Option<String>, u64), Error> {
    let malformed = || {
        Error::invalid_argument(
            "a breakpoint is {\"at\": n, \"unit\"?: u}: n a non-negative integer, u a unit's name",
        )
    };
    let Value::Map(map) = value else {
        return Err(malformed());
    };
    if map.keys().any(|key| key != "unit" && key != "at") {
        return Err(malformed());
    }
    let at = unsigned(map.get("at")).ok_or_else(malformed)?;
    let unit = match map.get("unit") {
        None => None,
        Some(Value::String(unit)) => Some(unit.clone()),
        Some(_) => return Err(malformed()),
    };
    Ok((unit, at))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counters(ticks: u64, beats: u64) -> Stamp {
        Stamp::Units(BTreeMap::from([
            ("ticks".to_string(), ticks),
            ("beats".to_string(), beats),
        ]))
    }

    fn at(unit: &str, at: u64) -> Breakpoint {
        Breakpoint {
            unit: unit.to_string(),
            at,
        }
    }

    #[test]
    fn a_breakpoint_takes_effect_is_hit_or_missed() {
        let mut breakpoints = Breakpoints::default();
        let now = counters(10, 50);
        let now = Counters {
            stamp: Some(&now),
            primary: "ticks",
            time: None,
        };
        let a = breakpoints.add(at("beats", 60)).unwrap();
        let b = breakpoints.add(at("ticks", 20)).unwrap();
        let c = breakpoints.add(at("beats", 55)).unwrap();
        assert_eq!(breakpoints.ids(), [a, b, c]);
        breakpoints.take_effect(&now);
        assert_eq!(
            breakpoints.nearest(&now),
            BTreeMap::from([("beats".to_string(), 5), ("ticks".to_string(), 10)])
        );
        // A turn reaches beats 55: `c` is hit; `d`, written meanwhile and
        // already passed, is missed.
        let d = breakpoints.add(at("beats", 52)).unwrap();
        let later = counters(12, 55);
        let later = Counters {
            stamp: Some(&later),
            primary: "ticks",
            time: None,
        };
        assert!(breakpoints.evaluate(&later, false));
        assert_eq!(breakpoints.ids(), [a, b]);
        let hit = breakpoints.hit_value().unwrap();
        assert_eq!(
            hit.get(&structfs_core_store::path!("0/id")),
            Some(&Value::from("2"))
        );
        let missed = breakpoints.missed_value().unwrap();
        assert_eq!(
            missed.get(&structfs_core_store::path!("0/id")),
            Some(&Value::from(d.to_string()))
        );
        assert_eq!(
            missed.get(&structfs_core_store::path!("0/stamp")),
            Some(&Value::Unsigned(55))
        );
        breakpoints.released();
        assert!(breakpoints.hit_value().is_none() && breakpoints.missed_value().is_none());
        // Captured and restored, under the same ids, minting past next.
        let captured = breakpoints.capture();
        let mut restored = Breakpoints::restored(&captured, false).unwrap();
        assert_eq!(restored.ids(), [a, b]);
        assert_eq!(restored.add(at("ticks", 99)).unwrap(), 4);
        // At most 64.
        let mut full = Breakpoints::default();
        for n in 0..MAX_BREAKPOINTS as u64 {
            full.add(at("ticks", n)).unwrap();
        }
        assert!(matches!(
            full.add(at("ticks", 1)),
            Err(Error::ResourceLimit { .. })
        ));
        // `missed` keeps the 64 most recent: all 64 pass at once here, and
        // then 6 more.
        let far = counters(1 << 40, 0);
        let far = Counters {
            stamp: Some(&far),
            primary: "ticks",
            time: None,
        };
        full.take_effect(&far);
        for n in 0..6 {
            full.add(at("ticks", n)).unwrap();
        }
        full.take_effect(&far);
        let Some(Value::Array(missed)) = full.missed_value() else {
            panic!("missed");
        };
        assert_eq!(missed.len(), MAX_MISSED);
        assert_eq!(
            missed
                .last()
                .and_then(|m| m.get(&structfs_core_store::path!("id"))),
            Some(&Value::from("69"))
        );
        assert_eq!(
            missed[0].get(&structfs_core_store::path!("id")),
            Some(&Value::from("6"))
        );
    }

    #[test]
    fn checkpointed_breakpoints_are_shape_checked() {
        let good = Breakpoints {
            next: 3,
            set: BTreeMap::from([(1, at("beats", 9))]),
            hit: vec![(2, at("ticks", 4))],
            ..Default::default()
        }
        .capture();
        assert!(parse(&good).is_some());
        for bad in [
            Value::Null,
            Value::Map(BTreeMap::from([("next".to_string(), Value::Unsigned(1))])),
            // An id at or past `next`.
            Breakpoints {
                next: 1,
                set: BTreeMap::from([(1, at("beats", 9))]),
                ..Default::default()
            }
            .capture(),
        ] {
            assert!(parse(&bad).is_none(), "{bad:?}");
        }
        assert!(request(&Value::Map(BTreeMap::from([(
            "at".to_string(),
            Value::Integer(-1)
        )])))
        .is_err());
    }
}
