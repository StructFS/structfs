use featherweight_runtime::*;
use std::{collections::HashMap, sync::Arc, time::Duration};

#[tokio::test]
async fn prepared_driver_reports_fuel_and_memory_on_success_and_trap() {
    for trap in [false, true] {
        let engine = CoreWasmEngine::with_limits(1, 1, 3 * 65536).unwrap();
        let tail = if trap { "(loop $spin (br $spin))" } else { "" };
        let wat = format!(
            r#"(module
            (memory (export "memory") 1 3)
            (data (i32.const 16) "{{\"serialization\":\"application/json\"}}")
            (func (export "block_alloc") (param i32) (result i32) (i32.const 4096))
            (func (export "manifest") (param i32) (result i32)
                (i32.store (local.get 0) (i32.const 16))
                (i32.store offset=4 (local.get 0) (i32.const 36)) (i32.const 0))
            (func (export "run") (result i32)
                (drop (memory.grow (i32.const 1))) {tail} (i32.const 0)))"#
        );
        let code = Arc::new(engine.prepare(wat.into_bytes()).await.unwrap());
        let mut config = RuntimeConfig::new(tokio::runtime::Handle::current())
            .with_metering(Metering::with_fuel(1000000));
        config.register_core_artifact("metered", code);
        let runtime = Runtime::new(config);
        let def = AssemblyDef::from_str(
            r#"{"assembly":"metered","blocks":{"a":"metered"},"public":"a"}"#,
        )
        .unwrap();
        let assembly = runtime
            .instantiate(&def, HashMap::new(), ".".as_ref())
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), assembly.wait_public_terminal())
            .await
            .unwrap();
        let usage = assembly.public_cell().usage();
        assert_eq!(
            usage.linear_memory_bytes,
            Some(0),
            "{:?}",
            assembly.public_cell().last_error()
        );
        assert_eq!(usage.peak_linear_memory_bytes, Some(2 * 65536));
        assert_eq!(usage.linear_memory_limit_bytes, Some(3 * 65536));
        assert_eq!(usage.wasm_fuel_limit, Some(1000000));
        assert!(usage.wasm_fuel_consumed.unwrap() > 0);
        assert!(usage.wasm_fuel_consumed.unwrap() <= 1000000);
        assert!(usage.finished);
        assert_eq!(
            assembly.public_cell().state(),
            if trap {
                BlockState::Failed
            } else {
                BlockState::Stopped
            }
        );
        assert!(assembly.shutdown(Duration::from_secs(2)).await.complete());
        assert_eq!(runtime.registered_blocks(), 0);
    }
}

struct PanicDriver;
impl WasmBlockDriver for PanicDriver {
    fn manifest(&self) -> Result<Vec<u8>> {
        Ok(br#"{"serialization":"application/json"}"#.to_vec())
    }
    fn execute(
        self: Arc<Self>,
        _: DriverContext,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<i32>> + Send>> {
        Box::pin(async { panic!("adapter panic fixture") })
    }
}
#[tokio::test]
async fn adapter_panic_is_terminal_and_reclaimable() {
    let mut config = RuntimeConfig::new(tokio::runtime::Handle::current());
    config.register_artifact("panic", Arc::new(PanicDriver));
    let runtime = Runtime::new(config);
    let def = AssemblyDef::from_str(r#"{"assembly":"panic","blocks":{"a":"panic"},"public":"a"}"#)
        .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), ".".as_ref())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), assembly.wait_public_terminal())
        .await
        .unwrap();
    assert_eq!(assembly.public_cell().state(), BlockState::Failed);
    assert!(assembly.shutdown(Duration::from_secs(2)).await.complete());
    assert_eq!(runtime.registered_blocks(), 0);
}

/// A loader whose "compilation" takes a while — a stand-in for a large
/// wasm compile — and whose blocks idle until shut down.
struct SlowLoader;
struct IdleDriver;
const COMPILE: Duration = Duration::from_millis(400);

impl ArtifactLoader for SlowLoader {
    fn matches(&self, bytes: &[u8]) -> bool {
        bytes.starts_with(b"slow")
    }
    fn load(&self, _: Vec<u8>) -> Result<Arc<dyn WasmBlockDriver>> {
        std::thread::sleep(COMPILE);
        Ok(Arc::new(IdleDriver))
    }
}
impl WasmBlockDriver for IdleDriver {
    fn manifest(&self) -> Result<Vec<u8>> {
        Ok(br#"{"serialization":"application/json"}"#.to_vec())
    }
    fn execute(
        self: Arc<Self>,
        context: DriverContext,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<i32>> + Send>> {
        Box::pin(async move {
            context.cancel.cancelled().await;
            Ok(0)
        })
    }
}

/// Spawning through the management store (the `iso/proc` protocol) does
/// its blocking work — definition files, artifact compilation — on the
/// blocking pool: on a current-thread runtime, a timer set before the
/// spawn still fires while the compile is in progress.
#[test]
fn a_spawn_that_compiles_does_not_stall_other_tasks() {
    use structfs_core_store::{path, DetachedWriter as _, Record};
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("slow.wasm"), b"slow artifact").unwrap();
        let mut config = RuntimeConfig::new(tokio::runtime::Handle::current());
        config.register_loader(Arc::new(SlowLoader));
        let runtime = Runtime::new(config);
        let mut store = runtime.management_store(dir.path());
        let def = structfs_serde_store::json_to_value(serde_json::json!({
            "assembly": "slow", "blocks": {"main": "slow.wasm"}, "public": "main"
        }))
        .unwrap();

        let started = tokio::time::Instant::now();
        let timer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            started.elapsed()
        });
        let handle = store
            .write_detached(&path!("instances"), Record::parsed(def))
            .await
            .unwrap();
        let spawned_after = started.elapsed();
        let fired_after = timer.await.unwrap();
        assert!(spawned_after >= COMPILE, "{spawned_after:?}");
        assert!(
            fired_after < COMPILE,
            "the timer waited for the compile ({fired_after:?}): the spawn \
             blocked the runtime's only thread"
        );

        // `instantiate_async` is the same work for embedders.
        let other = runtime
            .instantiate_async(
                &AssemblyDef::from_value(
                    &structfs_serde_store::json_to_value(serde_json::json!({
                        "assembly": "slow2", "blocks": {"main": "slow.wasm"}, "public": "main"
                    }))
                    .unwrap(),
                )
                .unwrap(),
                HashMap::new(),
                dir.path(),
            )
            .await
            .unwrap();
        assert!(other.shutdown(Duration::from_secs(2)).await.complete());
        store
            .write_detached(&handle, Record::parsed(structfs_core_store::Value::Null))
            .await
            .unwrap();
    });
}

/// Dropping `instantiate_async` mid-compile leaves nothing running: when
/// the compile finishes, the abandoned assembly is shut down and
/// deregistered under the cleanup supervisor, which then goes quiescent.
#[tokio::test(flavor = "multi_thread")]
async fn an_abandoned_instantiation_is_reaped() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("slow.wasm"), b"slow artifact").unwrap();
    let mut config = RuntimeConfig::new(tokio::runtime::Handle::current());
    config.register_loader(Arc::new(SlowLoader));
    let runtime = Runtime::new(config);
    let def = AssemblyDef::from_str(
        r#"{"assembly": "abandoned", "blocks": {"main": "slow.wasm"}, "public": "main"}"#,
    )
    .unwrap();
    // Give up long before the compile finishes: the future is dropped.
    let abandoned = tokio::time::timeout(
        Duration::from_millis(50),
        runtime.instantiate_async(&def, HashMap::new(), dir.path()),
    )
    .await;
    assert!(abandoned.is_err(), "the compile outlasts the timeout");

    // Once the compile completes, the instance is created — and reaped.
    tokio::time::sleep(COMPILE).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while runtime.registered_blocks() != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the abandoned assembly was deregistered");
    let reports = runtime
        .cleanup_supervisor()
        .join(Duration::from_secs(5))
        .await;
    // The reaping ran under supervision (and finished cleanly).
    assert!(!reports.is_empty());
    assert!(
        reports.iter().all(|report| report.is_quiescent()),
        "{reports:?}"
    );
}
