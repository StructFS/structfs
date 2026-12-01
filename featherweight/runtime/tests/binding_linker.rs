//! An out-of-tree driver that reuses the core binding's imports with its
//! own run loop (`core_wasm::add_to_linker_async`): the guest runs in
//! turns rather than through one `run()` call, and the imports keep the
//! runtime's checks — here, metering samples (across per-turn fuel grants)
//! and the cancellation check — while a `BlockLimiter` applies the block's
//! declared memory.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use featherweight_runtime::adapter::{self, wasmtime, BlockLimiter, MemoryBudget};
use featherweight_runtime::core_wasm::{self, CoreImports};
use featherweight_runtime::{
    register_builtins, AssemblyDef, BlockState, DriverContext, ExecutionPolicy, Namespace, Result,
    Runtime, RuntimeConfig, RuntimeError, WasmBlockDriver,
};
use structfs_core_store::{path, AsyncReader};
use structfs_serde_store::MultiCodec;
use structfs_service::handles::CancelToken;

/// Each `turn` counts itself and writes the count (one JSON digit) to
/// `peer/n`; the third turn reports it is done (returns 1).
const TURNS_GUEST: &str = r#"(module
  (import "structfs" "write" (func $write (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (global $bump (mut i32) (i32.const 4096))
  (global $n (mut i32) (i32.const 0))
  (func (export "block_alloc") (param $len i32) (result i32)
    (global.get $bump)
    (global.set $bump (i32.and (i32.add (i32.add (global.get $bump) (local.get $len))
                                        (i32.const 7)) (i32.const -8))))
  (func (export "grow") (param $pages i32) (result i32)
    (memory.grow (local.get $pages)))
  (data (i32.const 1024) "peer/n")
  (func (export "turn") (result i32)
    (global.set $n (i32.add (global.get $n) (i32.const 1)))
    (i32.store8 (i32.const 1040) (i32.add (i32.const 48) (global.get $n)))
    (if (call $write (i32.const 1024) (i32.const 6) (i32.const 1040) (i32.const 1)
                     (i32.const 1056))
      (then unreachable))
    (i32.eq (global.get $n) (i32.const 3))))"#;

type Seen = Arc<Mutex<Vec<String>>>;

/// The block's manifest: it declares two pages (128 KiB) of memory.
const MANIFEST: &[u8] = br#"{"serialization":"application/json","memory":{"max":131072}}"#;

/// Fuel the driver grants each turn.
const TURN_FUEL: u64 = 1_000_000;

/// The driver's store data: the binding's imports over the namespace, and
/// the limiter that applies the block's declared memory.
struct Turns {
    imports: CoreImports<Namespace, MultiCodec>,
    limiter: BlockLimiter,
}

struct TurnDriver {
    engine: wasmtime::Engine,
    module: wasmtime::Module,
    seen: Seen,
}

fn wasm(operation: &'static str) -> impl Fn(wasmtime::Error) -> RuntimeError {
    move |e| RuntimeError::wasm(operation, format!("{e:#}"))
}

impl TurnDriver {
    async fn turns(&self, context: DriverContext) -> Result<i32> {
        let mut linker = wasmtime::Linker::<Turns>::new(&self.engine);
        core_wasm::add_to_linker_async(&mut linker, |turns| &mut turns.imports)?;
        // The driver's own interrupt, checked by every import.
        let interrupt = CancelToken::new();
        let imports = CoreImports::new(context.namespace, MultiCodec::standard(), context.format)
            .metered(context.usage.clone(), TURN_FUEL)
            .governed(ExecutionPolicy::default(), interrupt.clone());
        // The block's declared memory, admitted as the runtime admits it.
        let limiter = BlockLimiter::for_manifest(MANIFEST, &MemoryBudget::default(), false)?
            .single_instance();
        let mut store = wasmtime::Store::new(&self.engine, Turns { imports, limiter });
        store.limiter(|turns| &mut turns.limiter);
        adapter::arm_store(&mut store, Some(TURN_FUEL), true, || Ok(()))?;
        let instance = linker
            .instantiate_async(&mut store, &self.module)
            .await
            .map_err(wasm("instantiate"))?;
        let turn = instance
            .get_typed_func::<(), i32>(&mut store, "turn")
            .map_err(wasm("turn"))?;
        let grow = instance
            .get_typed_func::<i32, i32>(&mut store, "grow")
            .map_err(wasm("grow"))?;

        // The driver's loop: turns until the guest is done, each with a
        // fresh grant of fuel; the meter keeps counting across grants.
        let mut turns = 0;
        let mut consumed = Vec::new();
        loop {
            turns += 1;
            let done = turn
                .call_async(&mut store, ())
                .await
                .map_err(wasm("turn"))?
                != 0;
            consumed.push(context.usage.snapshot().wasm_fuel_consumed.unwrap_or(0));
            let remaining = store.get_fuel().map_err(wasm("fuel"))?;
            store.set_fuel(TURN_FUEL).map_err(wasm("fuel"))?;
            store.data_mut().imports.refueled(remaining, TURN_FUEL);
            if done {
                break;
            }
        }
        // One page more fits the declared two; two more do not.
        let grew = grow.call_async(&mut store, 1).await.map_err(wasm("grow"))?;
        let refused = grow.call_async(&mut store, 1).await.map_err(wasm("grow"))?;
        let n = store
            .data_mut()
            .imports
            .store_mut()
            .read_async(&path!("peer/n"))
            .await?;
        let mut seen = Vec::new();
        seen.push(format!(
            "{turns} turns; peer/n = {:?}",
            n.and_then(|r| r.as_value().cloned())
        ));
        // The imports sampled the guest's memory into the block's meter.
        seen.push(format!(
            "memory sampled: {:?}",
            context.usage.snapshot().linear_memory_bytes
        ));
        seen.push(format!(
            "fuel counted across grants: {}",
            consumed.windows(2).all(|w| w[0] > 0 && w[1] > w[0])
        ));
        seen.push(format!(
            "grow within the declaration: {grew}; past it: {refused}"
        ));
        // Interrupted, the next turn's import refuses to dispatch.
        interrupt.cancel();
        let refused = turn.call_async(&mut store, ()).await.unwrap_err();
        seen.push(format!(
            "after interrupt: cancelled = {}",
            format!("{refused:#}").contains("cancelled")
        ));
        self.seen.lock().unwrap().extend(seen);
        Ok(0)
    }
}

impl WasmBlockDriver for TurnDriver {
    fn execute(
        self: Arc<Self>,
        context: DriverContext,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<i32>> + Send>> {
        Box::pin(async move { self.turns(context).await })
    }

    fn manifest(&self) -> Result<Vec<u8>> {
        Ok(MANIFEST.to_vec())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_driver_runs_the_core_binding_in_turns() {
    let mut engine_config = wasmtime::Config::new();
    adapter::configure_engine(&mut engine_config);
    let engine = wasmtime::Engine::new(&engine_config).unwrap();
    let module = wasmtime::Module::new(&engine, TURNS_GUEST).unwrap();
    let seen: Seen = Arc::default();

    let mut config = RuntimeConfig::new(tokio::runtime::Handle::current());
    register_builtins(&mut config);
    config.register_artifact(
        "adapter:turns",
        Arc::new(TurnDriver {
            engine,
            module,
            seen: seen.clone(),
        }),
    );
    let runtime = Runtime::new(config);
    let def = AssemblyDef::from_str(
        r#"{"assembly": "turns",
            "blocks": {"turns": "adapter:turns", "kv": "builtin:kv"},
            "public": "turns",
            "wiring": ["turns:/peer -> kv"]}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), &std::env::temp_dir())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), assembly.wait_public_terminal())
        .await
        .expect("the driver's block finished");
    let cell = assembly.public_cell();
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    assert_eq!(
        seen.lock().unwrap().clone(),
        vec![
            "3 turns; peer/n = Some(Integer(3))".to_string(),
            "memory sampled: Some(65536)".to_string(),
            "fuel counted across grants: true".to_string(),
            "grow within the declaration: 1; past it: -1".to_string(),
            "after interrupt: cancelled = true".to_string(),
        ]
    );
    assert!(assembly.shutdown(Duration::from_secs(2)).await.complete());
}

/// Metered imports on an engine that does not consume fuel trap, naming
/// the cause, rather than report nothing consumed.
#[test]
fn metered_imports_need_an_engine_with_fuel() {
    struct Host {
        imports: CoreImports<structfs_core_store::MemoryStore, structfs_serde_store::JsonCodec>,
    }
    // No `adapter::configure_engine`: fuel is off.
    let engine = wasmtime::Engine::new(&wasmtime::Config::new()).unwrap();
    let mut linker = wasmtime::Linker::<Host>::new(&engine);
    core_wasm::add_to_linker(&mut linker, |host| &mut host.imports).unwrap();
    let imports = CoreImports::new(
        structfs_core_store::MemoryStore::new(),
        structfs_serde_store::JsonCodec,
        structfs_core_store::Format::JSON,
    )
    .metered(featherweight_runtime::ExecutionMeter::default(), 1_000);
    let mut store = wasmtime::Store::new(&engine, Host { imports });
    let module = wasmtime::Module::new(&engine, TURNS_GUEST).unwrap();
    let instance = linker.instantiate(&mut store, &module).unwrap();
    let turn = instance
        .get_typed_func::<(), i32>(&mut store, "turn")
        .unwrap();
    let err = turn.call(&mut store, ()).unwrap_err();
    assert!(
        format!("{err:#}").contains("metered imports need an engine that consumes fuel"),
        "{err:#}"
    );
}
