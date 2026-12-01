//! Turn-driven Blocks (spec 16, *Turns* and *Transcript Additions*),
//! against the `turn-counter` fixture guest. Tests are named after the
//! spec's numbered list (*The tests*).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use featherweight_runtime::adapter::{self, wasmtime};
use featherweight_runtime::core_wasm::{self, CoreImports};
use featherweight_runtime::{
    AssemblyDef, AssemblyInstance, BlockState, BlockView, Determinism, Runtime, RuntimeConfig,
    ScriptedStdio, Stdio,
};
use structfs_core_store::{path, Error, Format, Path, Reader, Record, Value, Writer};
use structfs_serde_store::JsonCodec;

fn fixtures_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn counter_wat() -> String {
    std::fs::read_to_string(fixtures_dir().join("turn-counter.wat")).unwrap()
}

fn config() -> RuntimeConfig {
    RuntimeConfig::new(tokio::runtime::Handle::current())
}

/// A runtime whose every block gets `stdio` (an interactive console that
/// never becomes ready unless the test pushes input).
fn runtime_with(config: RuntimeConfig, stdio: ScriptedStdio) -> Runtime {
    Runtime::new(config.with_stdio_provider(Arc::new(move |_: &str| {
        Some(Arc::new(stdio.clone()) as Arc<dyn Stdio>)
    })))
}

/// Instantiate `blocks` (name → wat source and args) as assembly `turns`,
/// public block `c`.
fn instantiate(
    runtime: &Runtime,
    dir: &std::path::Path,
    wat: &str,
    args: &[&str],
) -> Arc<AssemblyInstance> {
    std::fs::write(dir.join("c.wasm"), wat::parse_str(wat).unwrap()).unwrap();
    let def = serde_json::json!({
        "assembly": "turns",
        "blocks": {"c": {"artifact": "c.wasm", "args": args}},
        "public": "c",
    });
    let def = AssemblyDef::from_str(&def.to_string()).unwrap();
    runtime.instantiate(&def, HashMap::new(), dir).unwrap()
}

async fn finish(assembly: Arc<AssemblyInstance>) -> BlockView {
    tokio::time::timeout(Duration::from_secs(20), assembly.wait_public_terminal())
        .await
        .expect("the block finished");
    assembly.shutdown(Duration::from_secs(2)).await;
    assembly.public_cell()
}

// === 1. Split invariance, driven directly ===

/// The fixture's world, answered deterministically, keeping the operations
/// the guest made (`iso/turn/woke` is not an operation).
struct World {
    woke: Value,
    ops: Vec<String>,
    draws: i64,
}

impl Reader for World {
    fn read(&mut self, at: &Path) -> Result<Option<Record>, Error> {
        let text = at.to_string();
        let answer = match text.as_str() {
            "iso/turn/woke" => return Ok(Some(Record::parsed(self.woke.clone()))),
            "iso/self/args/0" => Value::from("100000"),
            "iso/self/args/1" => Value::from("10"),
            "iso/random/int" => {
                self.draws += 1;
                Value::Integer(self.draws * 7919)
            }
            "iso/server/requests/pending" => Value::Array(Vec::new()),
            "iso/time/monotonic" => Value::Integer(42),
            _ => return Ok(None),
        };
        self.ops.push(format!("read {text}"));
        Ok(Some(Record::parsed(answer)))
    }
}

impl Writer for World {
    fn write(&mut self, at: &Path, data: Record) -> Result<Path, Error> {
        self.ops.push(format!("write {at} {:?}", data.as_value()));
        Ok(at.clone())
    }
}

struct Driven {
    imports: CoreImports<World, JsonCodec>,
}

/// One fresh `turn-counter` instance, driven by hand.
struct Guest {
    store: wasmtime::Store<Driven>,
    instance: wasmtime::Instance,
    turn: wasmtime::TypedFunc<i64, i32>,
}

impl Guest {
    fn new() -> Self {
        let mut config = wasmtime::Config::new();
        adapter::configure_engine(&mut config);
        let engine = wasmtime::Engine::new(&config).unwrap();
        let mut linker = wasmtime::Linker::<Driven>::new(&engine);
        core_wasm::add_to_linker(&mut linker, |driven| &mut driven.imports).unwrap();
        let world = World {
            woke: reason("start"),
            ops: Vec::new(),
            draws: 0,
        };
        let mut store = wasmtime::Store::new(
            &engine,
            Driven {
                imports: CoreImports::new(world, JsonCodec, Format::JSON),
            },
        );
        adapter::arm_store(&mut store, None, false, || Ok(())).unwrap();
        let module = wasmtime::Module::new(&engine, counter_wat()).unwrap();
        let instance = linker.instantiate(&mut store, &module).unwrap();
        let turn = instance.get_typed_func(&mut store, "turn").unwrap();
        Guest {
            store,
            instance,
            turn,
        }
    }

    fn turn(&mut self, woke: &str, budget: i64) -> i32 {
        self.store.data_mut().imports.store_mut().woke = reason(woke);
        self.turn.call(&mut self.store, budget).unwrap()
    }

    fn take_ops(&mut self) -> Vec<String> {
        std::mem::take(&mut self.store.data_mut().imports.store_mut().ops)
    }

    /// The stamp, every exported mutable global, and a hash of memory.
    fn state(&mut self) -> (i64, Vec<String>, u64) {
        let mut globals = Vec::new();
        for name in ["turn_stamp", "__stack_pointer"] {
            let global = self.instance.get_global(&mut self.store, name).unwrap();
            let value = global.get(&mut self.store);
            let value = value.i64().or(value.i32().map(i64::from));
            globals.push(format!("{name}={value:?}"));
        }
        let stamp = self
            .instance
            .get_global(&mut self.store, "turn_stamp")
            .unwrap()
            .get(&mut self.store)
            .i64()
            .unwrap();
        let memory = self.instance.get_memory(&mut self.store, "memory").unwrap();
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for byte in memory.data(&self.store) {
            hash = (hash ^ u64::from(*byte)).wrapping_mul(0x100_0000_01b3);
        }
        (stamp, globals, hash)
    }
}

fn reason(reason: &str) -> Value {
    Value::Map(BTreeMap::from([(
        "reason".to_string(),
        Value::from(reason),
    )]))
}

/// Spec 16 test 1: from several starting stamps, `turn(300)` then
/// `turn(700)` reaches the same stamp, memory, globals and operations as
/// `turn(1000)`.
#[test]
fn split_turns_reach_the_same_state() {
    for start in [0i64, 1234, 2950, 6100] {
        let run = |split: bool| {
            let mut guest = Guest::new();
            let mut first = "start";
            // Reach the starting stamp, through any idle phase on the way.
            while guest.state().0 < start {
                let left = start - guest.state().0;
                first = match guest.turn(first, left) {
                    0 => "budget",
                    1 => "wake",
                    other => panic!("turn returned {other}"),
                };
            }
            guest.take_ops();
            if split {
                assert_eq!(guest.turn(first, 300), 0);
                assert_eq!(guest.turn("budget", 700), 0);
            } else {
                assert_eq!(guest.turn(first, 1000), 0);
            }
            let ops = guest.take_ops();
            (guest.state(), ops)
        };
        let (split, split_ops) = run(true);
        let (whole, whole_ops) = run(false);
        assert_eq!(split.0, start + 1000, "from {start}");
        assert_eq!(split, whole, "from {start}");
        assert_eq!(split_ops, whole_ops, "from {start}");
        // The window crosses operation points: the comparison is not empty.
        if start == 2950 {
            assert!(split_ops.iter().any(|op| op.contains("iso/random/int")));
        }
    }
}

// === Loading ===

fn turn_module(manifest: &str, exports_turn: bool) -> String {
    let turn = if exports_turn {
        r#"(func (export "turn") (param i64) (result i32) (i32.const 2))"#
    } else {
        r#"(func (export "run") (result i32) (i32.const 0))"#
    };
    let escaped = manifest.replace('"', "\\22");
    format!(
        r#"(module
          (memory (export "memory") 1)
          (func (export "block_alloc") (param i32) (result i32) (i32.const 64))
          (data (i32.const 1024) "{escaped}")
          (func (export "manifest") (param $ret i32) (result i32)
            (i32.store (local.get $ret) (i32.const 1024))
            (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const {len}))
            (i32.const 0))
          {turn})"#,
        len = manifest.len()
    )
}

/// Spec 16, *The manifest*: `turn` without `turn.unit`, or `turn.unit`
/// without `turn`, is refused at load (`invalid_argument`).
#[tokio::test(flavor = "multi_thread")]
async fn turn_declarations_must_match_the_exports() {
    let engine = featherweight_runtime::CoreWasmEngine::new(1).unwrap();
    for (manifest, exports_turn) in [
        (r#"{"serialization":"application/json"}"#, true),
        (r#"{"turn":{"unit":"ticks"}}"#, false),
        (r#"{"turn":{"unit":"ticks","quantum":0}}"#, true),
        (r#"{"turn":{"unit":"ticks"},"replay_key":7}"#, true),
    ] {
        let error = engine
            .prepare(turn_module(manifest, exports_turn).into_bytes())
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                featherweight_runtime::RuntimeError::Store(Error::InvalidArgument { .. })
            ),
            "{manifest}: {error}"
        );
    }
    let block = engine
        .prepare(turn_module(r#"{"turn":{"unit":"ticks"}}"#, true).into_bytes())
        .await
        .unwrap();
    assert_eq!(block.turn_unit(), Some("ticks"));
    let block = engine
        .prepare(turn_module("{}", false).into_bytes())
        .await
        .unwrap();
    assert_eq!(block.turn_unit(), None);
}

// === 2. A turn never waits ===

/// A turn that reads three declared waits, each of which must answer
/// absent (status 1) at once, and then `iso/timers` (nothing armed: `{}`).
/// Exit code 0 when all held; otherwise the number of the first that did
/// not.
const WAITER: &str = r#"(module
  (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
  (import "structfs" "write" (func $write (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (global $bump (mut i32) (i32.const 65536))
  (func (export "block_alloc") (param $len i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (i32.add (local.get $len) (i32.const 8))))
    (local.get $p))
  (data (i32.const 1024) "iso/time/after/60000")      ;; 20
  (data (i32.const 1056) "iso/server/requests")       ;; 19
  (data (i32.const 1088) "iso/console/ready")         ;; 17
  (data (i32.const 1120) "iso/timers")                ;; 10
  (data (i32.const 1136) "iso/shutdown/complete")     ;; 21
  (data (i32.const 1200) "{\22turn\22:{\22unit\22:\22ticks\22}}") ;; 25
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1200))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 25))
    (i32.const 0))
  (func $fail (param $code i32) (result i32)
    (i32.store8 (i32.const 1300) (i32.add (i32.const 48) (local.get $code)))
    (drop (call $write (i32.const 1136) (i32.const 21) (i32.const 1300) (i32.const 1)
      (i32.const 16)))
    (i32.const 2))
  (func (export "turn") (param i64) (result i32)
    (if (i32.ne (call $read (i32.const 1024) (i32.const 20) (i32.const 16)) (i32.const 1))
      (then (return (call $fail (i32.const 1)))))
    (if (i32.ne (call $read (i32.const 1056) (i32.const 19) (i32.const 16)) (i32.const 1))
      (then (return (call $fail (i32.const 2)))))
    (if (i32.ne (call $read (i32.const 1088) (i32.const 17) (i32.const 16)) (i32.const 1))
      (then (return (call $fail (i32.const 3)))))
    (if (i32.ne (call $read (i32.const 1120) (i32.const 10) (i32.const 16)) (i32.const 0))
      (then (return (call $fail (i32.const 4)))))
    (if (i32.ne (i32.load (i32.const 20)) (i32.const 2))
      (then (return (call $fail (i32.const 5)))))
    (i32.const 2)))"#;

/// Spec 16 test 2: inside a turn, `iso/time/after/60000`, an empty
/// `iso/server/requests` and `iso/console/ready` answer absent, the turn
/// returns in under a second, and no timer was registered.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_never_waits_on_a_declared_wait() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let started = std::time::Instant::now();
    let cell = finish(instantiate(&runtime, dir.path(), WAITER, &[])).await;
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    assert_eq!(cell.exit_code(), 0);
}

/// Spec 16, *The wake set*: `iso/turn` is a turn-driven Block's alone; a
/// run-driven Block is refused it `not_found` (not "no wake set").
#[tokio::test(flavor = "multi_thread")]
async fn a_run_driven_block_is_refused_iso_turn() {
    const RUNNER: &str = r#"(module
      (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
      (memory (export "memory") 1)
      (func (export "block_alloc") (param i32) (result i32) (i32.const 4096))
      (data (i32.const 1024) "iso/turn/wake")
      (data (i32.const 1040) "{}")
      (func (export "manifest") (param $ret i32) (result i32)
        (i32.store (local.get $ret) (i32.const 1040))
        (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 2))
        (i32.const 0))
      ;; Exit code 0 when the read is refused not_found (status -1).
      (func (export "run") (result i32)
        (i32.ne (call $read (i32.const 1024) (i32.const 13) (i32.const 16)) (i32.const -1))))"#;
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let cell = finish(instantiate(&runtime, dir.path(), RUNNER, &[])).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    assert_eq!(cell.exit_code(), 0);
}

/// The counter runs to its limit through its idle phases: each deadline
/// (10 ms) wakes it, and `read count` answers what it counted.
#[tokio::test(flavor = "multi_thread")]
async fn the_counter_runs_through_its_idle_phases_to_its_limit() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let cell = finish(instantiate(
        &runtime,
        dir.path(),
        &counter_wat(),
        &["12000"],
    ))
    .await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    let usage = cell.usage();
    assert_eq!(usage.counters["stamp"].value, 12000);
    assert_eq!(usage.counters["stamp"].unit, "ticks");
    // 12 turns of 1000: the 5th and 10th end idle (at 5000 and 10000,
    // their budgets spent) and are continued by their deadlines; the 12th
    // returns finished.
    assert_eq!(usage.counters["turns"].value, 12, "{:?}", usage.counters);
}

/// Spec 16, *Turns Under Determinism*: the Simulation admissions are not
/// built, so a turn-driven Block is refused under the deterministic
/// scheduler (`conflict`) rather than left waiting on wakes no turn
/// governs.
#[tokio::test(flavor = "multi_thread")]
async fn turn_driven_blocks_are_refused_under_simulation() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(
        config().with_determinism(Determinism::Simulation { seed: 1 }),
        ScriptedStdio::interactive(),
    );
    let cell = finish(instantiate(&runtime, dir.path(), &counter_wat(), &["100"])).await;
    assert_eq!(cell.state(), BlockState::Failed);
    let error = cell.last_error().unwrap_or_default();
    assert!(error.contains("deterministic simulation"), "{error}");
}

/// A mailbox event wakes an idle counter, and the turn it begins reads
/// `woke` with `mailbox: true`.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_wakes_an_idle_block() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    // Idle at 5000 with a one-minute deadline: only the request wakes it.
    let assembly = instantiate(&runtime, dir.path(), &counter_wat(), &["6000", "60000"]);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let woke = tokio::time::timeout(Duration::from_secs(5), assembly.read(path!("woke")))
        .await
        .expect("the request woke the block")
        .unwrap()
        .unwrap();
    let field = |key: &str| woke.get(&Path::parse(key).unwrap()).cloned();
    assert_eq!(field("reason"), Some(Value::from("wake")), "{woke:?}");
    assert_eq!(field("mailbox"), Some(Value::Bool(true)), "{woke:?}");
    assert_eq!(field("deadline"), Some(Value::Bool(false)), "{woke:?}");
    assert_eq!(field("watches"), Some(Value::Array(Vec::new())), "{woke:?}");
    let cell = finish(assembly).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
}
