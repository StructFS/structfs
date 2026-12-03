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

#[cfg(test)]
thread_local! {
    /// Test seam: how long a shutdown waits between requesting its cells'
    /// shutdowns and ending its holds — widening the window in which a
    /// held Block may wake before its own request, were the order
    /// reversed. Set on the thread that requests the shutdown.
    pub(crate) static BETWEEN_CELLS_AND_HOLDS: std::cell::Cell<Duration> =
        const { std::cell::Cell::new(Duration::ZERO) };
}

fn between_cells_and_holds() {
    #[cfg(test)]
    std::thread::sleep(BETWEEN_CELLS_AND_HOLDS.with(std::cell::Cell::get));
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
        self.request_shutdown_mode(ShutdownMode::Graceful);
    }

    /// Request `mode` shutdown of every block not already stopped, in this
    /// tree and, recursively, in the assemblies its blocks spawned (at any
    /// depth). A stopped block keeps the mode it stopped under.
    pub(super) fn request_shutdown_mode(&self, mode: ShutdownMode) {
        // Every cell's shutdown is requested first: a Block of a held
        // instance that wakes then ends at its gate as shut down (a stop),
        // never before its own request (spec 16).
        for cell in self.all_cells() {
            // Checked and requested under one lock: a block finishing in
            // between keeps the mode it stopped under.
            cell.request_shutdown_unless_terminal(mode);
        }
        between_cells_and_holds();
        // Then the instance's holds end (spec 16); a single Block's
        // shutdown (a failed sibling's, a nested assembly's) ends none.
        self.holds.shut_down();
        for child in self.spawned_children() {
            child.request_shutdown_mode(mode);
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
            between_cells_and_holds();
            // Holds end with the instance (spec 16): one held now runs
            // nothing more, its Blocks ending at their gates — each after
            // its own shutdown was requested, above.
            self.holds.shut_down();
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

    mod drop_tests {
        use super::*;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use structfs_core_store::{path, Error, Path, Reader, Record, Value, Writer};

        use crate::NativeBlock;

        /// How many parker runs started and ended (however they ended).
        #[derive(Default)]
        struct Counts {
            started: AtomicUsize,
            stopped: AtomicUsize,
        }

        struct CountOnDrop(Arc<Counts>);

        impl Drop for CountOnDrop {
            fn drop(&mut self) {
                self.0.stopped.fetch_add(1, Ordering::SeqCst);
            }
        }

        /// Parks on its mailbox until shutdown.
        struct Parker(Arc<Counts>);

        impl NativeBlock for Parker {
            fn run(&mut self, ns: &mut crate::Namespace) -> Result<(), Error> {
                let _stopped = CountOnDrop(self.0.clone());
                self.0.started.fetch_add(1, Ordering::SeqCst);
                // Never called upon: the block only parks until shutdown.
                crate::native::serve_only_requests(ns, |_, _| Value::Null)
            }
        }

        /// Returns at once.
        struct Quitter;

        impl NativeBlock for Quitter {
            fn run(&mut self, _ns: &mut crate::Namespace) -> Result<(), Error> {
                Ok(())
            }
        }

        /// Spawns `child` through `iso/proc`, then parks.
        struct Spawner(Value);

        impl NativeBlock for Spawner {
            fn run(&mut self, ns: &mut crate::Namespace) -> Result<(), Error> {
                ns.write(&path!("iso/proc"), Record::parsed(self.0.clone()))?;
                crate::native::serve_only_requests(ns, |_, _| Value::Null)
            }
        }

        /// `{assembly: name, blocks: {b: block}, public: b}`.
        fn single(name: &str, block: Value) -> Value {
            Value::Map(
                [
                    ("assembly".to_string(), Value::from(name)),
                    (
                        "blocks".to_string(),
                        Value::Map([("b".to_string(), block)].into()),
                    ),
                    ("public".to_string(), Value::from("b")),
                ]
                .into(),
            )
        }

        fn spawning(artifact: &str) -> Value {
            Value::Map(
                [
                    ("artifact".to_string(), Value::from(artifact)),
                    ("spawn".to_string(), Value::Bool(true)),
                ]
                .into(),
            )
        }

        /// A runtime with `parker`, `quitter`, `spawn_parker` (spawns a
        /// parker assembly) and `spawn_spawner` (spawns a `spawn_parker`
        /// assembly: the parker is its grandchild).
        fn fixture() -> (tokio::runtime::Runtime, Runtime, Arc<Counts>) {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            let counts = Arc::new(Counts::default());
            let mut config = RuntimeConfig::new(rt.handle().clone());
            let parker = counts.clone();
            config.register_builtin(
                "parker",
                Arc::new(move || Box::new(Parker(parker.clone())) as Box<dyn NativeBlock>),
            );
            config.register_builtin(
                "quitter",
                Arc::new(|| Box::new(Quitter) as Box<dyn NativeBlock>),
            );
            let child = single("child", Value::from("builtin:parker"));
            config.register_builtin(
                "spawn_parker",
                Arc::new(move || Box::new(Spawner(child.clone())) as Box<dyn NativeBlock>),
            );
            let middle = single("middle", spawning("builtin:spawn_parker"));
            config.register_builtin(
                "spawn_spawner",
                Arc::new(move || Box::new(Spawner(middle.clone())) as Box<dyn NativeBlock>),
            );
            (rt, Runtime::new(config), counts)
        }

        /// Poll `done` for up to five seconds.
        fn eventually(mut done: impl FnMut() -> bool) -> bool {
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_secs(5) {
                if done() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            done()
        }

        /// Drop the runtime and its Tokio runtime, bounded: a block task
        /// left running would make the Tokio shutdown wait out its timeout.
        fn finish(rt: tokio::runtime::Runtime, runtime: Runtime) {
            drop(runtime);
            let start = std::time::Instant::now();
            rt.shutdown_timeout(Duration::from_secs(5));
            assert!(
                start.elapsed() < Duration::from_secs(4),
                "the Tokio runtime waited on a block task"
            );
        }

        fn instantiate(
            runtime: &Runtime,
            def: Value,
            dir: &std::path::Path,
        ) -> Arc<AssemblyInstance> {
            let def = AssemblyDef::from_value(&def).unwrap();
            runtime.instantiate(&def, HashMap::new(), dir).unwrap()
        }

        /// Dropping the last handle without `shutdown` stops the blocks (a
        /// native block parked on the blocking pool would otherwise keep
        /// the Tokio runtime from ever dropping), releases their
        /// registrations, and joins their tasks under the supervisor.
        #[test]
        fn dropping_the_last_handle_stops_its_blocks() {
            let (rt, runtime, counts) = fixture();
            let assembly = instantiate(
                &runtime,
                single("dropped", Value::from("builtin:parker")),
                ".".as_ref(),
            );
            assert!(eventually(|| counts.started.load(Ordering::SeqCst) == 1));
            assert_eq!(counts.stopped.load(Ordering::SeqCst), 0);
            let supervisor = runtime.cleanup_supervisor();
            let owners = supervisor.reports().len();

            drop(assembly);
            assert_eq!(runtime.registered_blocks(), 0);
            assert!(
                eventually(|| counts.stopped.load(Ordering::SeqCst) == 1),
                "a dropped assembly's block kept running"
            );
            // One supervised join, finished without failures.
            assert!(eventually(|| {
                let reports = supervisor.reports();
                reports.len() == owners + 1
                    && reports.iter().all(|r| r.is_quiescent() && r.failures == 0)
            }));
            finish(rt, runtime);
        }

        /// A nested assembly's blocks stop with their parent's drop.
        #[test]
        fn dropping_stops_nested_assemblies() {
            let (rt, runtime, counts) = fixture();
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(
                dir.path().join("child.yaml"),
                // JSON (which is YAML too), so the lean build runs it.
                r#"{"assembly": "child", "blocks": {"p": "builtin:parker"}, "public": "p"}"#,
            )
            .unwrap();
            let assembly = instantiate(
                &runtime,
                single("parent", Value::from("child.yaml")),
                dir.path(),
            );
            assert!(eventually(|| counts.started.load(Ordering::SeqCst) == 1));
            drop(assembly);
            assert_eq!(runtime.registered_blocks(), 0);
            assert!(eventually(|| counts.stopped.load(Ordering::SeqCst) == 1));
            finish(rt, runtime);
        }

        /// Nested assemblies whose imports are bound to each other (a
        /// cycle through grant stores) stop and deregister with their
        /// parent's drop.
        #[test]
        fn dropping_stops_nested_assemblies_with_bound_imports() {
            let (rt, runtime, counts) = fixture();
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(
                dir.path().join("child.yaml"),
                r#"{"assembly": "child", "blocks": {"p": "builtin:parker"}, "public": "p",
                    "imports": {"peer": "the other child"}, "wiring": ["p:/peer -> $peer"]}"#,
            )
            .unwrap();
            let def = AssemblyDef::from_str(
                r#"{"assembly": "parent", "blocks": {"a": "child.yaml", "b": "child.yaml"},
                    "public": "a", "wiring": ["a:/peer -> b", "b:/peer -> a"]}"#,
            )
            .unwrap();
            let assembly = runtime
                .instantiate(&def, HashMap::new(), dir.path())
                .unwrap();
            runtime
                .inner
                .ctx
                .ensure_started(&assembly.cells["b"])
                .unwrap();
            assert!(eventually(|| counts.started.load(Ordering::SeqCst) == 2));
            assert_eq!(runtime.registered_blocks(), 2);
            drop(assembly);
            assert_eq!(runtime.registered_blocks(), 0);
            assert!(eventually(|| counts.stopped.load(Ordering::SeqCst) == 2));
            finish(rt, runtime);
        }

        /// Assemblies spawned through `iso/proc` — grandchildren included —
        /// stop with the spawner's drop.
        #[test]
        fn dropping_stops_spawned_assemblies() {
            let (rt, runtime, counts) = fixture();
            let assembly = instantiate(
                &runtime,
                single("top", spawning("builtin:spawn_spawner")),
                ".".as_ref(),
            );
            assert!(eventually(|| counts.started.load(Ordering::SeqCst) == 1));
            drop(assembly);
            assert!(
                eventually(|| counts.stopped.load(Ordering::SeqCst) == 1),
                "a spawned grandchild kept running"
            );
            assert!(eventually(|| runtime.registered_blocks() == 0));
            finish(rt, runtime);
        }

        /// After a complete `shutdown`, drop changes nothing: the blocks
        /// keep the mode they stopped under, and there is nothing left to
        /// supervise.
        #[test]
        fn dropping_after_a_complete_shutdown_is_inert() {
            let (rt, runtime, counts) = fixture();
            let assembly = instantiate(
                &runtime,
                single("clean", Value::from("builtin:parker")),
                ".".as_ref(),
            );
            assert!(eventually(|| counts.started.load(Ordering::SeqCst) == 1));
            let report = rt.block_on(assembly.shutdown(Duration::from_secs(5)));
            assert!(report.complete());
            let cell = assembly.public.clone();
            assert_eq!(cell.shutdown_mode(), Some(ShutdownMode::Graceful));
            let owners = runtime.cleanup_supervisor().reports().len();

            drop(assembly);
            assert_eq!(cell.shutdown_mode(), Some(ShutdownMode::Graceful));
            assert_eq!(runtime.cleanup_supervisor().reports().len(), owners);
            finish(rt, runtime);
        }

        /// Holds another assembly's instance, as an import store can.
        struct HoldsInstance(#[allow(dead_code)] Arc<AssemblyInstance>);

        impl Reader for HoldsInstance {
            fn read(&mut self, _: &Path) -> Result<Option<Record>, Error> {
                Ok(None)
            }
        }

        impl Writer for HoldsInstance {
            fn write(&mut self, to: &Path, _: Record) -> Result<Path, Error> {
                Ok(to.clone())
            }
        }

        /// A registration can hold the last reference to another assembly
        /// (here B's import holds A); dropping B drops that registration,
        /// and so A, whose own drop takes the registry lock. B's drop must
        /// not hold the lock then.
        #[test]
        fn dropping_a_registration_that_holds_another_assembly_does_not_deadlock() {
            let (rt, runtime, counts) = fixture();
            let a = instantiate(
                &runtime,
                single("a", Value::from("builtin:parker")),
                ".".as_ref(),
            );
            assert!(eventually(|| counts.started.load(Ordering::SeqCst) == 1));
            let b_def = AssemblyDef::from_str(
                r#"{"assembly": "b", "blocks": {"q": "builtin:quitter"}, "public": "q",
                    "imports": {"a": "assembly a"}, "wiring": ["q:/services/a -> $a"]}"#,
            )
            .unwrap();
            let imports = HashMap::from([("a".to_string(), crate::host_store(HoldsInstance(a)))]);
            let b = runtime.instantiate(&b_def, imports, ".".as_ref()).unwrap();
            assert!(eventually(|| b.public.state().is_terminal()));
            // The finished block's task releases its registration reference
            // (and its namespace, which shares the wiring holding A) as it
            // ends. Wait until B's registration is the only holder, so the
            // drop below is what drops A.
            let only_the_registry_holds_b = || {
                let blocks = runtime.inner.ctx.lock_blocks();
                let block = blocks.get(&b.public.id).expect("B is registered");
                Arc::strong_count(block) == 1 && Arc::strong_count(&block.wiring) == 1
            };
            assert!(
                eventually(only_the_registry_holds_b),
                "B's finished task never released its registration"
            );

            let (done, dropped) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                drop(b);
                let _ = done.send(());
            });
            assert!(
                dropped.recv_timeout(Duration::from_secs(10)).is_ok(),
                "dropping B deadlocked on the block registry"
            );
            // A went with B's import, and its block stopped.
            assert!(eventually(|| counts.stopped.load(Ordering::SeqCst) == 1));
            assert_eq!(runtime.registered_blocks(), 0);
            finish(rt, runtime);
        }
    }

    /// A nested assembly's public cell is also the parent's cell for the
    /// nesting block: the tree lists it once.
    #[tokio::test(flavor = "multi_thread")]
    async fn nested_public_cells_are_listed_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("child.yaml"),
            r#"{"assembly": "child", "blocks": {"kv": "builtin:kv", "echo": "builtin:echo"},
                "public": "kv"}"#,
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
