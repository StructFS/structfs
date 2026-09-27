//! The fault table: typed replies for opens that never became a handle.
//!
//! A rejected request retains no protocol state, so it must not occupy a slot
//! in the handle budget or an owner registration — otherwise a caller with no
//! valid request at all could lock every other principal out. Faults live
//! here instead, under two bounds:
//!
//! - **per principal**: each principal holds at most `per_principal` faults;
//!   past that, *its own* oldest fault is dropped, so a noisy caller can only
//!   evict itself;
//! - **globally**: at most `global` across every principal; past that, the
//!   globally oldest fault is dropped, so many principals together cannot grow
//!   the table without bound.
//!
//! A fault stays readable (repeatably, like any handle) until its principal
//! releases it, it ages out, or one of the bounds above drops it; after that
//! it reads as absent, exactly like a released handle.
//!
//! Every operation is logarithmic in the table size or proportional to the
//! entries it removes: faults are indexed by insertion sequence and by
//! principal, so nothing scans the whole table under the store lock.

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
    by_principal: BTreeMap<Principal, BTreeSet<u64>>,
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
        self.by_principal.get(principal).map_or(0, BTreeSet::len)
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
        per_principal: usize,
        global: usize,
    ) {
        while self.by_principal.get(&principal).map_or(0, BTreeSet::len) >= per_principal.max(1) {
            let oldest = self
                .by_principal
                .get(&principal)
                .and_then(|seqs| seqs.first().copied());
            match oldest {
                Some(seq) => self.remove_seq(seq),
                None => break,
            }
        }
        while self.by_id.len() >= global.max(1) {
            match self.by_seq.first_key_value().map(|(seq, _)| *seq) {
                Some(seq) => self.remove_seq(seq),
                None => break,
            }
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.by_seq.insert(seq, (id, expires));
        self.by_principal.entry(principal).or_default().insert(seq);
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

    fn remove_seq(&mut self, seq: u64) {
        let Some((id, _)) = self.by_seq.remove(&seq) else {
            return;
        };
        if let Some(entry) = self.by_id.remove(&id) {
            if let Some(seqs) = self.by_principal.get_mut(&entry.principal) {
                seqs.remove(&seq);
                if seqs.is_empty() {
                    self.by_principal.remove(&entry.principal);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn me() -> Principal {
        Principal::new(0)
    }
    fn other() -> Principal {
        Principal::new(1)
    }

    #[test]
    fn per_principal_bound_evicts_only_the_noisy_principal() {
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
    fn global_bound_evicts_the_globally_oldest() {
        let mut faults = Faults::default();
        for scope in 0..100u64 {
            faults.insert(scope, Principal::new(scope), Value::Null, None, 4, 8);
            assert!(faults.len() <= 8);
        }
        assert_eq!(faults.len(), 8);
        assert!(!faults.contains(0));
        assert!(faults.contains(99));
        faults.clear();
        assert_eq!(faults.len(), 0);
    }
}
