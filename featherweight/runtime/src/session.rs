//! The session log: assembly-wide forensics
//! ([spec 12](https://github.com/StructFS/structfs/blob/main/isotope/spec/12-determinism.md)).
//!
//! Per-block transcripts deliberately record no cross-block order —
//! each block's boundary is totally ordered by its own execution, and
//! replay must not depend on an interleaving the blocks never agreed
//! on. But the interleaving is exactly what a debugger's timeline view
//! and a post-incident investigation want. The session log is that
//! missing view: one arrival-order witness of every boundary operation
//! across every block, `{seq, block, op, path, outcome, entry?}` per
//! line, with `entry` linking into the block's transcript when one is
//! being kept (or consumed — a replay writes a session log too).
//!
//! **Observation-class, by construction.** The log is written after
//! each operation completes and answers nothing; replay never reads
//! it, and a recording is complete without it. A failure to append is
//! a warning, not a failed operation — forensics must never change
//! the run it observes. The `seq` order is the order appends reached
//! this log's lock: an honest witness of what happened, never a
//! contract about what must happen again.
//!
//! Like the transcript, the log is a store, written with the
//! append-log convention; the on-disk representation is the store's
//! business. It works in every mode: live (a flight recorder with no
//! transcript at all), recording (entries link into the transcripts),
//! and replay (the re-run's own timeline, comparable to the
//! original's).

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use structfs_core_store::{path, Error, Path, Record};
use structfs_serde_store::to_value;

use crate::namespace::HostStore;
use crate::protocol::ErrorKind;

/// One boundary operation, as the session witnessed it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SessionEntry {
    /// Arrival order across the whole session, dense from 0.
    pub seq: u64,
    /// The block's transcript key (`root/block`, `root/nested/block`).
    pub block: String,
    pub op: String,
    pub path: Path,
    /// `found`, `absent`, `wrote`, or `failed:<kind>` — enough to read
    /// a timeline without joining; the full answer lives in the
    /// block's transcript at `entry`.
    pub outcome: String,
    /// The operation's line index in the block's transcript (class
    /// records occupy lines too, so this is the log's `entries/{n}`, not
    /// a count of operations — and every operation a repeat line stands
    /// for links that line), when one is kept or consumed; absent in live
    /// mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<u64>,
    /// An `observation`-class operation (spec 12): served live, and on no
    /// transcript, so it occupies no slot a seek horizon counts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub observation: bool,
}

impl SessionEntry {
    /// Per-block seek horizons for "the state just after session `seq`":
    /// for each block, how many transcript entries its replay should
    /// consume before handing off (spec 12 seek). Every witnessed
    /// operation but an `observation` occupied exactly one transcript
    /// slot, so the horizon is a count of the block's other entries up to
    /// and including `seq`. Blocks absent from the timeline by then simply
    /// start live from the top.
    ///
    /// The count is sound only over an unbroken timeline. An append the
    /// log failed to keep still consumed its `seq`, so a dropped entry
    /// shows as a gap — and since nobody can tell which block's operation
    /// it was, a seek across it is refused, as is a `seq` past the end of
    /// the log, rather than handing some block a miscounted horizon.
    pub fn cursors_at(
        entries: &[SessionEntry],
        seq: u64,
    ) -> Result<std::collections::HashMap<String, u64>, Error> {
        let mut seen: Vec<&SessionEntry> = entries.iter().filter(|e| e.seq <= seq).collect();
        seen.sort_by_key(|e| e.seq);
        for (expected, entry) in (0u64..).zip(&seen) {
            if entry.seq != expected {
                return Err(Error::conflict(format!(
                    "the session log is missing seq {expected} (an append that was \
                     dropped): horizons past it cannot be counted — seek before it"
                )));
            }
        }
        if seen.last().map(|e| e.seq) != Some(seq) {
            return Err(Error::invalid_argument(format!(
                "seq {seq} is not on the session log's timeline (it holds {} entries)",
                entries.len()
            )));
        }
        let mut cursors = std::collections::HashMap::new();
        for entry in seen.into_iter().filter(|entry| !entry.observation) {
            *cursors.entry(entry.block.clone()).or_insert(0) += 1;
        }
        Ok(cursors)
    }
}

struct SessionInner {
    seq: u64,
    log: HostStore,
}

/// The assembly-wide arrival-order log. One lock covers sequence
/// assignment and the append, so the log's physical order is the seq
/// order. The lock is async and the append is the store's async write:
/// witnessing never blocks a runtime worker thread.
pub(crate) struct SessionLog {
    inner: tokio::sync::Mutex<SessionInner>,
}

impl SessionLog {
    pub(crate) fn new(log: HostStore) -> Arc<Self> {
        Arc::new(Self {
            inner: tokio::sync::Mutex::new(SessionInner { seq: 0, log }),
        })
    }

    /// Witness one completed operation. Never fails the operation it
    /// observes: an append error is traced and dropped.
    pub(crate) async fn witness(
        &self,
        block: &str,
        op: &str,
        at: &Path,
        outcome: String,
        entry: Option<u64>,
    ) {
        self.append(SessionEntry {
            seq: 0,
            block: block.to_string(),
            op: op.to_string(),
            path: at.clone(),
            outcome,
            entry,
            observation: false,
        })
        .await;
    }

    /// Witness one completed `observation` operation: on the timeline, on
    /// no transcript.
    pub(crate) async fn witness_observation(
        &self,
        block: &str,
        op: &str,
        at: &Path,
        outcome: String,
    ) {
        self.append(SessionEntry {
            seq: 0,
            block: block.to_string(),
            op: op.to_string(),
            path: at.clone(),
            outcome,
            entry: None,
            observation: true,
        })
        .await;
    }

    /// Append `record` at the next `seq`.
    async fn append(&self, mut record: SessionEntry) {
        let mut inner = self.inner.lock().await;
        record.seq = inner.seq;
        let block = record.block.as_str();
        // The operation happened whether or not the log keeps it: its seq
        // is consumed either way, so a dropped entry is a visible gap that
        // seek refuses to count across (`SessionEntry::cursors_at`).
        inner.seq += 1;
        let appended = match to_value(&record) {
            Ok(value) => {
                inner
                    .log
                    .write(&path!("append"), Record::parsed(value))
                    .await
            }
            Err(error) => Err(error),
        };
        if let Err(error) = appended {
            tracing::warn!(
                block,
                seq = record.seq,
                %error,
                "session log append failed; entry dropped, leaving a gap"
            );
        }
    }
}

/// The outcome label for a read result.
pub(crate) fn read_outcome(result: &Result<Option<Record>, Error>) -> String {
    match result {
        Ok(Some(_)) => "found".to_string(),
        Ok(None) => "absent".to_string(),
        Err(error) => failed(error),
    }
}

/// The outcome label for a write result.
pub(crate) fn write_outcome(result: &Result<Path, Error>) -> String {
    match result {
        Ok(_) => "wrote".to_string(),
        Err(error) => failed(error),
    }
}

fn failed(error: &Error) -> String {
    format!("failed:{}", ErrorKind::of(error).label())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::namespace::{async_host_store, host_store};
    use structfs_core_store::Value;
    use structfs_json_store::{LogStore, MemoryAppendBacking};

    #[tokio::test]
    async fn the_log_orders_and_labels_operations() {
        let store = host_store(LogStore::open(MemoryAppendBacking::new()).unwrap());
        let session = SessionLog::new(store.clone());
        session
            .witness(
                "demo/a",
                "read",
                &path!("iso/random/uuid"),
                "found".into(),
                Some(0),
            )
            .await;
        session
            .witness("demo/b", "write", &path!("greeting"), "wrote".into(), None)
            .await;
        session
            .witness(
                "demo/a",
                "read",
                &path!("secrets"),
                "failed:permission_denied".into(),
                Some(1),
            )
            .await;
        session
            .witness_observation("demo/a", "read", &path!("debug/state"), "found".into())
            .await;

        let items = crate::transcript::read_log(&store).await.unwrap();
        assert_eq!(items.len(), 4);
        // Only an observation carries the flag.
        assert!(items[3].get(&path!("observation")).is_some());
        assert!(items[2].get(&path!("observation")).is_none());
        let items = &items[..3];
        let entries: Vec<SessionEntry> = items
            .iter()
            .map(|item| structfs_serde_store::from_value(item.clone()).unwrap())
            .collect();
        assert_eq!(
            entries.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert_eq!(entries[0].block, "demo/a");
        assert_eq!(entries[1].outcome, "wrote");
        assert_eq!(entries[2].outcome, "failed:permission_denied");
        assert_eq!(entries[2].entry, Some(1));
        assert_eq!(entries[1].entry, None);
    }

    /// A detached (non-`Sync`-variant) store is appended to asynchronously,
    /// on a current-thread runtime where any blocking bridge would deadlock.
    #[tokio::test(flavor = "current_thread")]
    async fn a_detached_store_logs_without_blocking() {
        let log =
            structfs_core_store::Shared::new(LogStore::open(MemoryAppendBacking::new()).unwrap());
        let session = SessionLog::new(async_host_store(log.clone()));
        session
            .witness("demo/a", "write", &path!("x"), "wrote".into(), None)
            .await;
        assert_eq!(log.lock().len(), 1);
    }

    #[test]
    fn cursors_at_counts_each_block_up_to_the_seq() {
        let entry = |seq: u64, block: &str| SessionEntry {
            seq,
            block: block.to_string(),
            op: "read".to_string(),
            path: path!("iso/random/uuid"),
            outcome: "found".to_string(),
            entry: None,
            observation: false,
        };
        let timeline = [
            entry(0, "demo/a"),
            entry(1, "demo/b"),
            entry(2, "demo/a"),
            entry(3, "demo/a"),
        ];
        let cursors = SessionEntry::cursors_at(&timeline, 2).unwrap();
        assert_eq!(cursors.get("demo/a"), Some(&2));
        assert_eq!(cursors.get("demo/b"), Some(&1));
        assert_eq!(cursors.get("demo/c"), None);
        // An observation is on the timeline but on no transcript: it takes
        // a seq, not a slot.
        let observed = [
            entry(0, "demo/a"),
            SessionEntry {
                observation: true,
                ..entry(1, "demo/a")
            },
            entry(2, "demo/a"),
        ];
        let cursors = SessionEntry::cursors_at(&observed, 2).unwrap();
        assert_eq!(cursors.get("demo/a"), Some(&2));
        // Past the end of the timeline: refused, not clamped.
        let past = SessionEntry::cursors_at(&timeline, 9).unwrap_err();
        assert!(matches!(past, Error::InvalidArgument { .. }), "{past}");

        // A dropped append leaves a gap: seeking across it is refused,
        // seeking before it still works.
        let gapped = [entry(0, "demo/a"), entry(2, "demo/b"), entry(3, "demo/a")];
        let across = SessionEntry::cursors_at(&gapped, 3).unwrap_err();
        assert!(across.to_string().contains("missing seq 1"), "{across}");
        assert_eq!(
            SessionEntry::cursors_at(&gapped, 0).unwrap().get("demo/a"),
            Some(&1)
        );
    }

    /// A store that refuses its first append.
    struct FlakyLog {
        inner: LogStore<MemoryAppendBacking>,
        fail_next: bool,
    }
    impl structfs_core_store::Reader for FlakyLog {
        fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
            self.inner.read(from)
        }
    }
    impl structfs_core_store::Writer for FlakyLog {
        fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
            if std::mem::take(&mut self.fail_next) {
                return Err(Error::overloaded("disk full"));
            }
            self.inner.write(to, data)
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_dropped_append_consumes_its_seq() {
        let store = host_store(FlakyLog {
            inner: LogStore::open(MemoryAppendBacking::new()).unwrap(),
            fail_next: true,
        });
        let session = SessionLog::new(store.clone());
        for path in [path!("a"), path!("b"), path!("c")] {
            session
                .witness("demo/a", "read", &path, "found".into(), None)
                .await;
        }
        let entries: Vec<SessionEntry> = crate::transcript::read_log(&store)
            .await
            .unwrap()
            .into_iter()
            .map(|item| structfs_serde_store::from_value(item).unwrap())
            .collect();
        // seq 0 was dropped: the survivors keep their true positions.
        assert_eq!(entries.iter().map(|e| e.seq).collect::<Vec<_>>(), [1, 2]);
        assert!(SessionEntry::cursors_at(&entries, 2).is_err());
    }

    #[test]
    fn outcome_labels_cover_the_answer_kinds() {
        assert_eq!(
            read_outcome(&Ok(Some(Record::parsed(Value::Null)))),
            "found"
        );
        assert_eq!(read_outcome(&Ok(None)), "absent");
        assert_eq!(
            read_outcome(&Err(Error::permission_denied("no"))),
            "failed:permission_denied"
        );
        assert_eq!(write_outcome(&Ok(path!("x"))), "wrote");
        assert_eq!(
            write_outcome(&Err(Error::conflict("diverged"))),
            "failed:conflict"
        );
    }
}
