//! One-deadline assembly shutdown and the [`ShutdownReport`] it returns.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::AssemblyInstance;
use crate::block::{BlockId, ShutdownMode};

/// What a shutdown left behind.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct ShutdownReport {
    /// Registrations whose execution tasks have not been joined — this
    /// assembly's, its nested children's, and those of the assemblies its
    /// blocks spawned through `iso/proc`. Retain host reservations until a
    /// subsequent shutdown reports an empty list.
    pub remaining: Vec<BlockId>,
    /// Owned provider work and cleanup that may outlive guest execution.
    pub providers: Vec<structfs_service::CloseReport>,
}
impl ShutdownReport {
    pub fn complete(&self) -> bool {
        self.remaining.is_empty() && self.providers.iter().all(|p| p.is_quiescent())
    }
}

/// A driver task's join handle, out of its slot only while it is awaited.
/// Whatever interrupts the wait — the deadline, or the shutdown future
/// being dropped — puts the handle back, so a later shutdown can still
/// join the task instead of losing track of it.
struct Retained<'a> {
    slot: &'a Mutex<Option<tokio::task::JoinHandle<()>>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Retained<'_> {
    /// Join the task by `deadline`; true when it has finished.
    async fn join_by(&mut self, deadline: tokio::time::Instant) -> bool {
        let Some(task) = self.task.as_mut() else {
            return true;
        };
        if tokio::time::timeout_at(deadline, task).await.is_err() {
            return false;
        }
        // Joined: the handle is spent and must not go back.
        self.task = None;
        true
    }
}

impl Drop for Retained<'_> {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            *self.slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(task);
        }
    }
}

impl AssemblyInstance {
    /// Synchronously request graceful shutdown of every block, including
    /// the assemblies its blocks spawned. Parked mailbox reads unblock
    /// immediately; use [`AssemblyInstance::shutdown`] to also wait and
    /// escalate.
    pub fn request_shutdown(&self) {
        for cell in self.all_cells() {
            cell.request_shutdown(ShutdownMode::Graceful);
        }
        for child in self.spawned_children() {
            child.request_shutdown();
        }
    }

    /// Shut the assembly down
    /// ([spec 05](https://github.com/StructFS/structfs/blob/main/isotope/spec/05-lifecycle.md))
    /// within one deadline, `timeout` from now, for the whole tree — nested
    /// assemblies and the assemblies its blocks spawned through `iso/proc`
    /// included.
    ///
    /// Every block is asked to stop gracefully. Blocks still running at
    /// the halfway point are escalated to immediate shutdown (their parked
    /// reads fail and running guests are interrupted). Driver tasks and
    /// provider cleanup are then joined until the deadline. Whatever has
    /// not been joined by then is reported, not waited for: retain host
    /// reservations until a later `shutdown` reports [`ShutdownReport::complete`].
    ///
    /// Cancel-safe: dropping the future mid-shutdown loses no driver task —
    /// a later call still joins and reports it.
    pub async fn shutdown(&self, timeout: Duration) -> ShutdownReport {
        let deadline = tokio::time::Instant::now() + timeout;
        self.shutdown_by(deadline).await
    }

    fn shutdown_by(
        &self,
        deadline: tokio::time::Instant,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ShutdownReport> + Send + '_>> {
        Box::pin(async move {
            let _shutdown = self.shutdown_lock.lock().await;
            let start = tokio::time::Instant::now();
            let escalate_at = start + deadline.saturating_duration_since(start) / 2;
            let cells = self.all_cells();
            let spawned = self.spawned_children();
            for cell in &cells {
                cell.request_shutdown(ShutdownMode::Graceful);
            }
            for child in &spawned {
                child.request_shutdown();
            }
            for cell in &cells {
                let _ = tokio::time::timeout_at(escalate_at, cell.wait_terminal()).await;
            }
            for cell in &cells {
                if !cell.state().is_terminal() {
                    cell.request_shutdown(ShutdownMode::Immediate);
                }
            }
            let owners = self.provider_owners();
            for owner in &owners {
                owner.close();
            }
            for cell in &cells {
                let block = self.ctx.lock_blocks().get(&cell.id).cloned();
                let Some(block) = block else { continue };
                let mut retained = Retained {
                    slot: &block.task,
                    task: block.task.lock().unwrap_or_else(|e| e.into_inner()).take(),
                };
                // A native driver may not cooperate; an unjoined task keeps
                // its handle and registration rather than claim it stopped.
                if !retained.join_by(deadline).await {
                    continue;
                }
                drop(retained);
                if cell.state().is_terminal() {
                    self.ctx.lock_blocks().remove(&cell.id);
                }
            }
            let mut providers = Vec::new();
            for owner in owners {
                providers.push(
                    owner
                        .join(deadline.saturating_duration_since(tokio::time::Instant::now()))
                        .await,
                );
            }
            let mut report = {
                let blocks = self.ctx.lock_blocks();
                ShutdownReport {
                    providers,
                    remaining: cells
                        .iter()
                        .filter(|cell| blocks.contains_key(&cell.id))
                        .map(|cell| cell.id.clone())
                        .collect(),
                }
            };
            // Spawned assemblies share the deadline; what they leave behind
            // is this shutdown's to report.
            // (A child already shutting down — its handle was released —
            // holds its own lock; past the deadline it is reported, not
            // waited for.)
            for child in spawned {
                let child: Arc<AssemblyInstance> = child;
                match tokio::time::timeout_at(deadline, child.shutdown_by(deadline)).await {
                    Ok(left) => {
                        report.remaining.extend(left.remaining);
                        report.providers.extend(left.providers);
                    }
                    Err(_) => report.remaining.extend(child.registered()),
                }
            }
            report
        })
    }

    /// This subtree's blocks still registered with the runtime (spawned
    /// assemblies are covered by their own shutdown).
    fn registered(&self) -> Vec<BlockId> {
        let blocks = self.ctx.lock_blocks();
        self.all_cells()
            .into_iter()
            .filter(|cell| blocks.contains_key(&cell.id))
            .map(|cell| cell.id.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    use crate::{register_builtins, AssemblyDef, Runtime, RuntimeConfig};

    fn sleeper() -> tokio::task::JoinHandle<()> {
        tokio::spawn(tokio::time::sleep(Duration::from_secs(30)))
    }

    /// A join cut short — by the deadline or by the shutdown future being
    /// dropped — puts the handle back for the next shutdown.
    #[tokio::test]
    async fn an_interrupted_join_keeps_the_task_handle() {
        let slot = Mutex::new(Some(sleeper()));
        let mut retained = Retained {
            slot: &slot,
            task: slot.lock().unwrap().take(),
        };
        let soon = tokio::time::Instant::now() + Duration::from_millis(10);
        assert!(!retained.join_by(soon).await);
        drop(retained);
        assert!(slot.lock().unwrap().is_some(), "deadline: handle retained");

        let joining = async {
            let mut retained = Retained {
                slot: &slot,
                task: slot.lock().unwrap().take(),
            };
            retained
                .join_by(tokio::time::Instant::now() + Duration::from_secs(60))
                .await
        };
        // Drop the join mid-wait, as a cancelled shutdown future would.
        assert!(tokio::time::timeout(Duration::from_millis(10), joining)
            .await
            .is_err());
        let task = slot
            .lock()
            .unwrap()
            .take()
            .expect("dropped: handle retained");
        task.abort();

        // A completed join spends the handle.
        let done = Mutex::new(Some(tokio::spawn(async {})));
        let mut retained = Retained {
            slot: &done,
            task: done.lock().unwrap().take(),
        };
        assert!(
            retained
                .join_by(tokio::time::Instant::now() + Duration::from_secs(5))
                .await
        );
        drop(retained);
        assert!(done.lock().unwrap().is_none());
    }

    /// Spawn-and-release in a loop keeps the spawned-children list at the
    /// live children: gone entries are pruned on every registration.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_spawned_list_holds_only_live_children() {
        let mut config = RuntimeConfig::new(tokio::runtime::Handle::current());
        register_builtins(&mut config);
        let runtime = Runtime::new(config);
        let def = AssemblyDef::from_str(
            r#"{"assembly": "child", "blocks": {"kv": "builtin:kv"}, "public": "kv"}"#,
        )
        .unwrap();
        let registry: super::super::SpawnedChildren = Arc::default();
        let kept = runtime
            .instantiate(&def, HashMap::new(), ".".as_ref())
            .unwrap();
        super::super::register_spawned(&registry, &kept);
        for _ in 0..50 {
            let child = runtime
                .instantiate(&def, HashMap::new(), ".".as_ref())
                .unwrap();
            super::super::register_spawned(&registry, &child);
            assert!(child.shutdown(Duration::from_secs(2)).await.complete());
            drop(child);
        }
        // The kept child plus at most the most recent (just released) one.
        assert!(registry.lock().unwrap().len() <= 2);
        assert!(kept.shutdown(Duration::from_secs(2)).await.complete());
    }

    /// A native block that parks on its mailbox until shutdown, flagging
    /// when its run starts and when it ends (however it ends).
    struct Parker {
        started: Arc<std::sync::atomic::AtomicBool>,
        stopped: Arc<std::sync::atomic::AtomicBool>,
    }

    struct SetOnDrop(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for SetOnDrop {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl crate::NativeBlock for Parker {
        fn run(
            &mut self,
            ns: &mut crate::Namespace,
        ) -> std::result::Result<(), structfs_core_store::Error> {
            let _stopped = SetOnDrop(self.stopped.clone());
            self.started
                .store(true, std::sync::atomic::Ordering::SeqCst);
            // Never called upon: the block only parks until shutdown.
            crate::native::serve_only_requests(ns, |_, _| structfs_core_store::Value::Null)
        }
    }

    /// Poll `flag` for up to `limit`.
    fn wait_for(flag: &std::sync::atomic::AtomicBool, limit: Duration) -> bool {
        let start = std::time::Instant::now();
        while start.elapsed() < limit {
            if flag.load(std::sync::atomic::Ordering::SeqCst) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        flag.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Dropping the last handle without `shutdown` stops the blocks (a
    /// native block parked on the blocking pool would otherwise keep the
    /// Tokio runtime from ever dropping) and releases their registrations.
    #[test]
    fn dropping_the_last_handle_stops_its_blocks() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut config = RuntimeConfig::new(rt.handle().clone());
        let (on_start, on_stop) = (started.clone(), stopped.clone());
        config.register_builtin(
            "parker",
            Arc::new(move || {
                Box::new(Parker {
                    started: on_start.clone(),
                    stopped: on_stop.clone(),
                }) as Box<dyn crate::NativeBlock>
            }),
        );
        let runtime = Runtime::new(config);
        let def = AssemblyDef::from_str(
            r#"{"assembly": "dropped", "blocks": {"p": "builtin:parker"}, "public": "p"}"#,
        )
        .unwrap();
        let assembly = runtime
            .instantiate(&def, HashMap::new(), ".".as_ref())
            .unwrap();
        assert!(
            wait_for(&started, Duration::from_secs(5)),
            "block never ran"
        );
        assert!(!stopped.load(std::sync::atomic::Ordering::SeqCst));

        drop(assembly);
        assert_eq!(runtime.registered_blocks(), 0);
        assert!(
            wait_for(&stopped, Duration::from_secs(5)),
            "a dropped assembly's block kept running"
        );

        drop(runtime);
        let start = std::time::Instant::now();
        rt.shutdown_timeout(Duration::from_secs(5));
        assert!(
            start.elapsed() < Duration::from_secs(4),
            "the Tokio runtime waited on a block task"
        );
    }

    /// A nested assembly's public cell is also the parent's cell for the
    /// nesting block: the tree lists it once.
    #[tokio::test(flavor = "multi_thread")]
    async fn nested_public_cells_are_listed_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("child.yaml"),
            "assembly: child\nblocks:\n  kv: builtin:kv\n  echo: builtin:echo\npublic: kv\n",
        )
        .unwrap();
        let mut config = RuntimeConfig::new(tokio::runtime::Handle::current());
        register_builtins(&mut config);
        let runtime = Runtime::new(config);
        let def = AssemblyDef::from_str(
            r#"{"assembly": "parent", "blocks": {"top": "builtin:kv", "nested": "child.yaml"},
                "public": "top"}"#,
        )
        .unwrap();
        let assembly = runtime
            .instantiate(&def, HashMap::new(), dir.path())
            .unwrap();
        let ids: Vec<_> = assembly.all_cells().iter().map(|c| c.id.clone()).collect();
        let unique: std::collections::BTreeSet<_> = ids.iter().cloned().collect();
        // top, the nested kv (also the parent's "nested"), the nested echo.
        assert_eq!(ids.len(), 3, "{ids:?}");
        assert_eq!(unique.len(), ids.len(), "{ids:?}");
        assert!(assembly.shutdown(Duration::from_secs(2)).await.complete());
    }
}
