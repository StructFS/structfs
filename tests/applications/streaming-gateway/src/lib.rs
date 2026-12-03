//! Fresh core guests over bounded fake upstream/response capabilities.
#[cfg(test)]
mod tests {
    use featherweight_runtime::{
        async_host_store, service_host_store, AssemblyDef, BlockState, CoreWasmEngine, Metering,
        Runtime, RuntimeConfig,
    };
    use std::{
        collections::HashMap,
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc, Mutex,
        },
        time::{Duration, Instant},
    };
    use structfs_core_store::{DetachedFuture, DetachedWriter, Error, Path, Record, Value};
    use structfs_service::handles::{
        CancelToken, DuplexStream, HandleConfig, HandleCx, HandleProtocol, HandleStore, Opened,
    };
    use structfs_service::*;
    /// A bound that only catches a hang: every wait below returns as soon as
    /// its event happens, and each shutdown follows a terminal Block, so
    /// none escalates at the halfway point. A loaded CI machine must not
    /// turn a slow pass into a failure.
    const HANG_GUARD: Duration = Duration::from_secs(30);
    struct Upstream {
        payload: Vec<u8>,
        released: Arc<AtomicUsize>,
        opened: AtomicBool,
    }
    impl Service for Upstream {
        fn call(&self, c: CallContext, op: Operation) -> DetachedFuture<Response> {
            let payload = self.payload.clone();
            let released = self.released.clone();
            let owner = c.owner().unwrap().clone();
            // Bound the fake provider to one opened handle per fresh execution.
            if self.opened.swap(true, Ordering::SeqCst) {
                return Box::pin(async { Err(Error::overloaded("upstream handles")) });
            }
            let Operation::Read(_) = op else {
                return Box::pin(async { Err(Error::permission_denied("upstream read")) });
            };
            // Registration is installed before the result is exposed. Keep it in the
            // provider even if the guest traps without issuing any release writes.
            let registration = owner
                .register(ResourceKind::Registration, 8, move || async move {
                    released.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
                .unwrap();
            // A registration owned by the instance outlives this returned future.
            // Store its guard using a dedicated retained field below via a wrapper lease.
            let hold = Lease::new(registration);
            let result = if payload.len() > 8 {
                Err(Error::resource_limit("response cap"))
            } else {
                Ok(Response::Read(Some(Record::parsed(Value::Bytes(payload)))))
            };
            // Retaining a context-independent reservation is explicit, not a detached task.
            owner
                .spawn(move |cancel| async move {
                    let _hold = hold;
                    cancel.cancelled().await;
                    Ok(())
                })
                .unwrap();
            Box::pin(async move {
                let _context = c;
                result
            })
        }
    }
    fn guest(tail: &str, twice: bool) -> Vec<u8> {
        let second = if twice {
            "(if (call $write (i32.const 300) (i32.const 11) (i32.const 8192) (local.get $len) (i32.const 1032)) (then unreachable))"
        } else {
            ""
        };
        format!(r#"(module
  (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
  (import "structfs" "write" (func $write (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (func (export "block_alloc") (param i32) (result i32) (i32.const 32768))
  (data (i32.const 32) "{{\22serialization\22:\22application/cbor\22}}")
  (data (i32.const 256) "upstream/open") (data (i32.const 300) "response/tx")
  (data (i32.const 350) "response/shutdown") (data (i32.const 400) "\f6")
  (func (export "manifest") (param $r i32) (result i32)
   (i32.store (local.get $r) (i32.const 32)) (i32.store offset=4 (local.get $r) (i32.const 36)) (i32.const 0))
  (func (export "run") (result i32) (local $len i32)
   (if (call $read (i32.const 256) (i32.const 13) (i32.const 1024)) (then unreachable))
   (local.set $len (i32.load (i32.const 1028))) (memory.copy (i32.const 8192) (i32.load (i32.const 1024)) (local.get $len))
   {tail}
   (if (call $write (i32.const 300) (i32.const 11) (i32.const 8192) (local.get $len) (i32.const 1032)) (then unreachable))
   {second}
   (if (call $write (i32.const 350) (i32.const 17) (i32.const 400) (i32.const 1) (i32.const 1032)) (then unreachable))
   (i32.const 0)))"#).into_bytes()
    }
    fn definition() -> AssemblyDef {
        AssemblyDef::from_str(r#"{"assembly":"gateway","imports":{"upstream":"fake","response":"bounded stream"},"blocks":{"request":"gateway"},"public":"request","wiring":["request:/upstream -> $upstream","request:/response -> $response"]}"#).unwrap()
    }
    #[tokio::test]
    async fn prepared_artifact_fresh_requests_backpressure_eof_and_cleanup() {
        let engine = CoreWasmEngine::with_limits(2, 2, 65536).unwrap();
        let prepared = Arc::new(engine.prepare(guest("", true)).await.unwrap());
        for _ in 0..2 {
            let start = Instant::now();
            let budget =
                CallBudget::shared(CallLimits::default().with_calls(1).with_calls_per_block(1));
            let mut config = RuntimeConfig::new(tokio::runtime::Handle::current())
                .with_call_budget(budget.clone());
            config.register_core_artifact("gateway", prepared.clone());
            let runtime = Runtime::new(config);
            let released = Arc::new(AtomicUsize::new(0));
            let upstream = Arc::new(Upstream {
                payload: vec![0, 255, 128, 10],
                released: released.clone(),
                opened: AtomicBool::new(false),
            });
            let (output, consumer) = DuplexStream::pair(4).unwrap();
            let output = Arc::new(output);
            let instance = runtime
                .instantiate(
                    &definition(),
                    HashMap::from([
                        ("upstream".into(), service_host_store(upstream)),
                        ("response".into(), async_host_store(output.store())),
                    ]),
                    ".".as_ref(),
                )
                .unwrap();
            tokio::time::timeout(HANG_GUARD, async {
                while consumer.readiness().readable_bytes != 4 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(matches!(
                instance.public_cell().state(),
                BlockState::Running | BlockState::Starting
            ));
            assert_eq!(
                consumer.read(4, &CancelToken::new()).await.unwrap(),
                vec![0, 255, 128, 10]
            );
            assert_eq!(
                consumer.read(4, &CancelToken::new()).await.unwrap(),
                vec![0, 255, 128, 10]
            );
            assert!(consumer
                .read(4, &CancelToken::new())
                .await
                .unwrap()
                .is_empty());
            instance.wait_public_terminal().await;
            assert!(instance.shutdown(HANG_GUARD).await.complete());
            assert_eq!(released.load(Ordering::SeqCst), 1);
            assert_eq!(budget.usage().calls, 0);
            assert!(budget.metrics().admitted >= 4);
            let usage = instance.public_cell().usage();
            assert_eq!(usage.peak_linear_memory_bytes, Some(65536));
            eprintln!(
                "gateway workload: {} us, {:?} peak guest bytes",
                start.elapsed().as_micros(),
                usage.peak_linear_memory_bytes
            );
        }
    }
    #[tokio::test]
    async fn trap_fuel_response_overflow_and_disconnect_release_without_guest_cleanup() {
        for mode in ["trap", "fuel", "oversize", "disconnect"] {
            let engine = CoreWasmEngine::with_limits(1, 1, 65536).unwrap();
            let tail = match mode {
                "trap" => "unreachable",
                "fuel" => "(loop $spin (br $spin))",
                _ => "",
            };
            let code = Arc::new(engine.prepare(guest(tail, false)).await.unwrap());
            let budget = CallBudget::shared(CallLimits::default());
            let mut config = RuntimeConfig::new(tokio::runtime::Handle::current())
                .with_call_budget(budget.clone())
                .with_metering(Metering::with_fuel(100000));
            config.register_core_artifact("gateway", code);
            let runtime = Runtime::new(config);
            let released = Arc::new(AtomicUsize::new(0));
            let upstream = Arc::new(Upstream {
                payload: vec![1; if mode == "oversize" { 9 } else { 4 }],
                released: released.clone(),
                opened: AtomicBool::new(false),
            });
            let (output, consumer) = DuplexStream::pair(4).unwrap();
            let output = Arc::new(output);
            if mode == "disconnect" {
                consumer.close();
            }
            let instance = runtime
                .instantiate(
                    &definition(),
                    HashMap::from([
                        ("upstream".into(), service_host_store(upstream)),
                        ("response".into(), async_host_store(output.store())),
                    ]),
                    ".".as_ref(),
                )
                .unwrap();
            tokio::time::timeout(HANG_GUARD, instance.wait_public_terminal())
                .await
                .unwrap();
            assert_eq!(instance.public_cell().state(), BlockState::Failed);
            assert!(instance.shutdown(HANG_GUARD).await.complete());
            assert_eq!(released.load(Ordering::SeqCst), 1);
            assert_eq!(budget.usage().calls, 0);
        }
    }
    /// A noncooperative upstream open, through the one owner-supervised open
    /// path (a `HandleStore` under the request's owner): it admits (charging
    /// 4 bytes to the owner) before starting, holds `lease` until the remote
    /// side answers, and counts cleanups in `join`.
    #[derive(Default)]
    struct UpstreamOpen {
        lease: Mutex<Option<Lease>>,
        start: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        answer: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        started: Arc<AtomicUsize>,
        cleaned: Arc<AtomicUsize>,
    }
    impl HandleProtocol for UpstreamOpen {
        type Handle = ();
        fn open(&self, cx: HandleCx, _: Value) -> DetachedFuture<Opened<()>> {
            let lease = self.lease.lock().unwrap().take();
            let start = self.start.lock().unwrap().take();
            let answer = self.answer.lock().unwrap().take();
            let started = self.started.clone();
            Box::pin(async move {
                cx.admit(4)?;
                started.fetch_add(1, Ordering::SeqCst);
                let _lease = lease;
                if let Some(start) = start {
                    start.send(()).unwrap();
                }
                if let Some(answer) = answer {
                    answer.await.unwrap();
                }
                Ok(Opened::Handle(()))
            })
        }
        fn read(&self, _: Arc<()>, _: Path) -> DetachedFuture<Option<Record>> {
            Box::pin(async { Ok(None) })
        }
        fn write(&self, _: Arc<()>, sub: Path, _: Record) -> DetachedFuture<Path> {
            Box::pin(async move { Ok(sub) })
        }
        fn join(&self, _: Arc<()>) -> DetachedFuture<()> {
            let cleaned = self.cleaned.clone();
            Box::pin(async move {
                cleaned.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }
    }
    fn upstream_open(owner: &OwnerHandle, protocol: UpstreamOpen) -> HandleStore<UpstreamOpen> {
        HandleStore::with_config(protocol, HandleConfig::default().with_owner(owner.clone()))
    }
    #[tokio::test]
    async fn disconnect_during_open_keeps_noncooperative_work_charged_until_joined() {
        let supervisor = CleanupSupervisor::new(1).unwrap();
        let owner = supervisor.owner(Default::default()).unwrap();
        let budget = CallBudget::<String>::shared(CallLimits::default().with_calls(1));
        let lease = budget.acquire_bytes(&"upstream".into(), 4).unwrap();
        assert!(budget.acquire_bytes(&"peer".into(), 4).is_err());
        let (start, started) = tokio::sync::oneshot::channel();
        let (release, waiting) = tokio::sync::oneshot::channel();
        let cleaned = Arc::new(AtomicUsize::new(0));
        let mut store = upstream_open(
            &owner.handle(),
            UpstreamOpen {
                lease: Mutex::new(Some(lease)),
                start: Mutex::new(Some(start)),
                answer: Mutex::new(Some(waiting)),
                cleaned: cleaned.clone(),
                ..UpstreamOpen::default()
            },
        );
        let call = tokio::spawn(
            store.write_detached(&structfs_core_store::path!(""), Record::parsed(Value::Null)),
        );
        started.await.unwrap();
        call.abort();
        let _ = call.await;
        assert!(!owner.join(Duration::from_millis(1)).await.is_quiescent());
        assert_eq!(budget.usage().calls, 1);
        release.send(()).unwrap();
        assert!(owner.join(HANG_GUARD).await.is_quiescent());
        assert_eq!(budget.usage().calls, 0);
        assert_eq!(cleaned.load(Ordering::SeqCst), 1);
        let (a, _b) = DuplexStream::pair(4).unwrap();
        assert!(a.write(&[0; 5], &CancelToken::new()).await.is_err());
    }
    struct PendingRead(Arc<AtomicUsize>);
    impl Service for PendingRead {
        fn call(&self, c: CallContext, _: Operation) -> DetachedFuture<Response> {
            let cleaned = self.0.clone();
            Box::pin(async move {
                struct Guard(Arc<AtomicUsize>);
                impl Drop for Guard {
                    fn drop(&mut self) {
                        self.0.fetch_add(1, Ordering::SeqCst);
                    }
                }
                let _guard = Guard(cleaned);
                let _context = c;
                std::future::pending().await
            })
        }
    }
    // Tokio's clock is paused: the 5 ms deadline is virtual and expires only
    // once the runtime is idle, so the provider has been entered (and its
    // guard armed) first. On the real clock a loaded machine could pass the
    // deadline before the provider ran, and nothing would be cleaned.
    #[tokio::test(start_paused = true)]
    async fn request_timeout_and_disconnect_before_open_do_not_leak_admission() {
        let supervisor = CleanupSupervisor::new(1).unwrap();
        let owner = supervisor.owner(Default::default()).unwrap();
        let budget = CallBudget::<String>::shared(CallLimits::default());
        let cleaned = Arc::new(AtomicUsize::new(0));
        let router = Router::shared(vec![Mount::new(
            structfs_core_store::path!(""),
            structfs_core_store::path!(""),
            Arc::new(PendingRead(cleaned.clone())),
            Arc::new(BudgetAdmission::new(budget.clone(), "upstream")),
        )])
        .unwrap();
        let client = router.client().owned_by(&owner.handle()).with_context(
            CallContext::default()
                .with_timeout(Duration::from_millis(5))
                .unwrap(),
        );
        assert!(matches!(
            client.read(&structfs_core_store::path!("open")).await,
            Err(Error::DeadlineExceeded { .. })
        ));
        assert_eq!(cleaned.load(Ordering::SeqCst), 1);
        assert_eq!(budget.usage().calls, 0);
        owner.close();
        let started = Arc::new(AtomicUsize::new(0));
        let mut store = upstream_open(
            &owner.handle(),
            UpstreamOpen {
                started: started.clone(),
                ..UpstreamOpen::default()
            },
        );
        assert!(store
            .write_detached(&structfs_core_store::path!(""), Record::parsed(Value::Null))
            .await
            .is_err());
        assert_eq!(started.load(Ordering::SeqCst), 0);
        assert!(owner.join(HANG_GUARD).await.is_quiescent());
    }
}
