//! The fault table: typed replies for opens that never became a handle.
//!
//! A rejected request retains no protocol state, so it must not occupy a slot
//! in the handle budget or an owner registration — otherwise a caller with no
//! valid request at all could lock every other principal out. Faults live
//! here instead, under two bounds, both counted per **scope** (every owner in
//! a scope shares its bound, as with handle budgets):
//!
//! - **per scope**: each scope holds at most `per_scope` faults; past that,
//!   *its own* oldest fault is dropped, so a noisy scope can only evict
//!   itself, however many owners it spreads its faults across;
//! - **globally**: at most `global` across every scope; past that, the oldest
//!   fault of the scope holding the most is dropped. That is never a fault
//!   of a scope holding fewer than the inserting scope, and on a tie with the
//!   inserting scope it is the inserter's own; among other scopes tied for
//!   the most, the one with the oldest fault pays. So many scopes together
//!   cannot grow the table without bound, and an inserter can only evict
//!   from scopes holding at least as many as it does.
//!
//! A fault stays readable (repeatably, like any handle) by the principal that
//! opened it until it releases it, it ages out, or one of the bounds above
//! drops it; after that it reads as absent, exactly like a released handle.
//!
//! Every operation is logarithmic in the table size or proportional to the
//! entries it removes: faults are indexed by insertion sequence, by scope
//! and by scope size, so nothing scans the whole table under the store lock.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use structfs_core_store::Value;

use super::store::{is_expired, Deadline, Principal};

struct Entry {
    principal: Principal,
    fault: Value,
    seq: u64,
}

#[derive(Default)]
pub(super) struct Faults {
    by_id: BTreeMap<u64, Entry>,
    /// Insertion order. Every fault gets the same age, stamped by the caller
    /// at insertion time, so this is also expiry order: the front is always
    /// both the oldest and the first to expire.
    by_seq: BTreeMap<u64, (u64, Option<Deadline>)>,
    /// Each scope's faults, oldest first.
    by_scope: BTreeMap<u64, BTreeSet<u64>>,
    /// `(count, Reverse(oldest seq), scope)` for every scope holding faults:
    /// the last entry is the scope holding the most, and among those the one
    /// with the oldest fault.
    sizes: BTreeSet<(usize, Reverse<u64>, u64)>,
    next_seq: u64,
}

impl Faults {
    pub(super) fn contains(&self, id: u64) -> bool {
        self.by_id.contains_key(&id)
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.by_id.len()
    }

    #[cfg(test)]
    pub(super) fn count_for(&self, principal: &Principal) -> usize {
        self.by_id
            .values()
            .filter(|e| &e.principal == principal)
            .count()
    }

    fn scope_count(&self, scope: u64) -> usize {
        self.by_scope.get(&scope).map_or(0, BTreeSet::len)
    }

    /// The fault `id`, if `principal` owns it.
    pub(super) fn get(&self, id: u64, principal: &Principal) -> Option<&Value> {
        self.by_id
            .get(&id)
            .filter(|e| &e.principal == principal)
            .map(|e| &e.fault)
    }

    /// Record a fault, first evicting to stay within both bounds.
    pub(super) fn insert(
        &mut self,
        id: u64,
        principal: Principal,
        fault: Value,
        expires: Option<Deadline>,
        per_scope: usize,
        global: usize,
    ) {
        let scope = principal.scope();
        while self.scope_count(scope) >= per_scope.max(1) {
            if !self.evict_oldest_of(scope) {
                break;
            }
        }
        while self.by_id.len() >= global.max(1) {
            let Some(&(most, _, largest)) = self.sizes.last() else {
                break;
            };
            // On a tie the inserting scope pays: it is the one growing.
            let victim = if self.scope_count(scope) >= most {
                scope
            } else {
                largest
            };
            if !self.evict_oldest_of(victim) {
                break;
            }
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.by_seq.insert(seq, (id, expires));
        self.add_to_scope(scope, seq);
        self.by_id.insert(
            id,
            Entry {
                principal,
                fault,
                seq,
            },
        );
    }

    /// Release `id` if `principal` owns it, reporting whether it did.
    /// Anything else — unknown, or someone else's — is a silent no-op, so
    /// probing reveals nothing.
    pub(super) fn release(&mut self, id: u64, principal: &Principal) -> bool {
        let owned = self
            .by_id
            .get(&id)
            .filter(|e| &e.principal == principal)
            .map(|e| e.seq);
        if let Some(seq) = owned {
            self.remove_seq(seq);
        }
        owned.is_some()
    }

    /// Drop every fault that has aged out. Proportional to what it drops.
    pub(super) fn expire(&mut self, now: Option<Deadline>) {
        while let Some(seq) = self
            .by_seq
            .first_key_value()
            .filter(|(_, (_, expires))| is_expired(*expires, now))
            .map(|(seq, _)| *seq)
        {
            self.remove_seq(seq);
        }
    }

    pub(super) fn clear(&mut self) {
        *self = Self {
            next_seq: self.next_seq,
            ..Self::default()
        };
    }

    fn evict_oldest_of(&mut self, scope: u64) -> bool {
        let oldest = self
            .by_scope
            .get(&scope)
            .and_then(|seqs| seqs.first().copied());
        match oldest {
            Some(seq) => {
                self.remove_seq(seq);
                true
            }
            None => false,
        }
    }

    /// `scope`'s key in `sizes`, if it holds faults.
    fn size_key(&self, scope: u64) -> Option<(usize, Reverse<u64>, u64)> {
        let seqs = self.by_scope.get(&scope)?;
        Some((seqs.len(), Reverse(*seqs.first()?), scope))
    }

    /// Change `scope`'s faults, keeping `sizes` in step.
    fn update_scope(&mut self, scope: u64, change: impl FnOnce(&mut BTreeSet<u64>)) {
        if let Some(key) = self.size_key(scope) {
            self.sizes.remove(&key);
        }
        let seqs = self.by_scope.entry(scope).or_default();
        change(seqs);
        if seqs.is_empty() {
            self.by_scope.remove(&scope);
        }
        if let Some(key) = self.size_key(scope) {
            self.sizes.insert(key);
        }
    }

    fn add_to_scope(&mut self, scope: u64, seq: u64) {
        self.update_scope(scope, |seqs| {
            seqs.insert(seq);
        });
    }

    fn remove_seq(&mut self, seq: u64) {
        let Some((id, _)) = self.by_seq.remove(&seq) else {
            return;
        };
        if let Some(entry) = self.by_id.remove(&id) {
            self.update_scope(entry.principal.scope(), |seqs| {
                seqs.remove(&seq);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::store::OwnerKey;
    use super::*;

    fn me() -> Principal {
        Principal::new(0)
    }
    fn other() -> Principal {
        Principal::new(1)
    }

    #[test]
    fn per_scope_bound_evicts_only_the_noisy_scope() {
        let mut faults = Faults::default();
        faults.insert(1, me(), Value::from("mine"), None, 2, 256);
        for id in 10..74 {
            faults.insert(id, other(), Value::Null, None, 2, 256);
        }
        assert_eq!(faults.count_for(&other()), 2);
        assert_eq!(faults.get(1, &me()), Some(&Value::from("mine")));
        // A foreign release is a no-op; the owner's release removes it.
        assert!(!faults.release(1, &other()));
        assert!(faults.contains(1));
        assert!(faults.release(1, &me()));
        assert!(faults.get(1, &me()).is_none());
    }

    #[test]
    fn owners_in_one_scope_share_its_bound() {
        let mut faults = Faults::default();
        for id in 0..32u64 {
            let owner = OwnerKey::mint().unwrap();
            faults.insert(id, other().with_owner(owner), Value::Null, None, 4, 256);
        }
        assert_eq!(faults.len(), 4);
        assert!(faults.contains(31));
        assert!(!faults.contains(27));
    }

    #[test]
    fn global_bound_evicts_from_the_largest_scope() {
        let mut faults = Faults::default();
        faults.insert(0, me(), Value::from("quiet"), None, 8, 8);
        // A noisy scope spreading faults over many owners only ever evicts
        // its own once the table is full.
        for id in 1..100u64 {
            let owner = OwnerKey::mint().unwrap();
            faults.insert(id, other().with_owner(owner), Value::Null, None, 8, 8);
            assert!(faults.len() <= 8);
        }
        assert_eq!(faults.get(0, &me()), Some(&Value::from("quiet")));
        assert_eq!(faults.len(), 8);
        assert!(faults.contains(99));
        faults.clear();
        assert_eq!(faults.len(), 0);
    }

    #[test]
    fn global_bound_still_bounds_many_scopes() {
        let mut faults = Faults::default();
        for scope in 0..100u64 {
            faults.insert(scope, Principal::new(scope), Value::Null, None, 4, 8);
            assert!(faults.len() <= 8);
        }
        // Every scope holds one: the globally oldest goes first.
        assert_eq!(faults.len(), 8);
        assert!(faults.contains(99));
        assert!(faults.contains(92));
        assert!(!faults.contains(91));
    }
}
