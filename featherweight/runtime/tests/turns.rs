//! Turn-driven Blocks (spec 16, *Turns* and *Transcript Additions*),
//! against the `turn-counter` fixture guest. Tests are named after the
//! spec's numbered list (*The tests*).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use featherweight_runtime::adapter::{self, wasmtime};
use featherweight_runtime::core_wasm::{self, CoreImports};
use featherweight_runtime::transcript::{is_repeat_record, operations, read_log};
use featherweight_runtime::{
    host_store, AssemblyDef, AssemblyInstance, BlockState, BlockView, Determinism, HostStore,
    Runtime, RuntimeConfig, ScriptedStdio, Stdio, TranscriptMode, TranscriptProvider,
};
use structfs_core_store::{path, Error, Format, Path, Reader, Record, Value, Writer};
use structfs_json_store::{LogStore, MemoryAppendBacking};
use structfs_serde_store::JsonCodec;

/// The bound of a wait for something that happens: it only catches a hang,
/// so it is far past what a loaded machine takes (compiling a guest and
/// spawning an instance can take seconds there). Every wait under it
/// returns as soon as its event happens.
const HANG_GUARD: Duration = Duration::from_secs(60);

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

/// [`instantiate`] through a management store, so that a hold on it can be
/// released (`turn {"resume": true}`, `paused false`): a shutdown of a held
/// instance runs nothing (spec 16, *Holds*). The store, the instance and
/// its handle's path.
async fn instantiate_managed(
    runtime: &Runtime,
    dir: &std::path::Path,
    wat: &str,
    args: &[&str],
) -> (ManagementStore, Arc<AssemblyInstance>, String) {
    std::fs::write(dir.join("c.wasm"), wat::parse_str(wat).unwrap()).unwrap();
    let def = serde_json::json!({
        "assembly": "turns",
        "blocks": {"c": {"artifact": "c.wasm", "args": args}},
        "public": "c",
    });
    spawn_def(runtime, dir, def).await
}

/// Spawn `def` through a fresh management store: the store, the instance
/// and its handle's path.
async fn spawn_def(
    runtime: &Runtime,
    dir: &std::path::Path,
    def: serde_json::Value,
) -> (ManagementStore, Arc<AssemblyInstance>, String) {
    let mut mgmt = runtime.management_store(dir);
    let handle = put(&mut mgmt, "instances", def).await.unwrap();
    let assembly = mgmt.instance(&handle).expect("the instance");
    (mgmt, assembly, handle.to_string())
}

/// Release Block `key`'s stop hold on the instance at `handle`.
async fn resume_block(mgmt: &mut ManagementStore, handle: &str, key: &str) {
    put(
        mgmt,
        &format!("{handle}/blocks/{}/turn", PathComponent::encode(key)),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
}

/// Release the management hold of the instance at `handle`.
async fn unpause(mgmt: &mut ManagementStore, handle: &str) {
    put(mgmt, &format!("{handle}/paused"), serde_json::json!(false))
        .await
        .unwrap();
}

async fn finish(assembly: Arc<AssemblyInstance>) -> BlockView {
    tokio::time::timeout(HANG_GUARD, assembly.wait_public_terminal())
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
        Self::of(&counter_wat())
    }

    /// A fresh instance of `wat`, driven by hand.
    fn of(wat: &str) -> Self {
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
        let module = wasmtime::Module::new(&engine, wat).unwrap();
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

    /// Arm a limit of `n` in unit number `unit` for the next turn.
    fn limit(&mut self, unit: i32, n: i64) {
        let turn_limit = self
            .instance
            .get_typed_func::<(i32, i64), ()>(&mut self.store, "turn_limit")
            .unwrap();
        turn_limit.call(&mut self.store, (unit, n)).unwrap();
    }

    /// An exported `i64` global's value.
    fn counter(&mut self, name: &str) -> i64 {
        self.instance
            .get_global(&mut self.store, name)
            .unwrap()
            .get(&mut self.store)
            .i64()
            .unwrap()
    }

    /// The stamp, every exported mutable global, and a hash of memory.
    fn state(&mut self) -> (i64, Vec<String>, u64) {
        let mut globals = Vec::new();
        for name in ["turn_stamp", "beat_stamp", "__stack_pointer"] {
            let Some(global) = self.instance.get_global(&mut self.store, name) else {
                continue;
            };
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
        // Declared caches are page ranges (spec 16, *Declared caches*).
        (r#"{"turn":{"unit":"ticks"},"caches":[{"first":1}]}"#, true),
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
    // A turn that waited on `iso/time/after/60000` would take a minute;
    // half that leaves a loaded machine room to compile and run the guest.
    assert!(
        started.elapsed() < Duration::from_secs(30),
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

// === 4. Simulation ===

/// A core-wasm module whose `data` segments are `literals` (laid out from
/// offset 1024, each found by its index with `$at`/`$len` below) and whose
/// exported function is `body`, given `$lit_<i>` and `$len_<i>` constants.
/// Its manifest is `manifest`.
fn literal_module(manifest: &str, literals: &[&str], body: &str) -> String {
    let mut data = String::new();
    let mut consts = String::new();
    let mut at = 1024;
    for (i, text) in std::iter::once(&manifest).chain(literals).enumerate() {
        let escaped = text.replace('"', "\\22");
        data.push_str(&format!("(data (i32.const {at}) \"{escaped}\")\n"));
        consts.push_str(&format!(
            "(global $lit_{i} i32 (i32.const {at})) (global $len_{i} i32 (i32.const {}))\n",
            text.len()
        ));
        at += text.len().div_ceil(16) * 16 + 16;
    }
    format!(
        r#"(module
          (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
          (import "structfs" "write" (func $write (param i32 i32 i32 i32 i32) (result i32)))
          (memory (export "memory") 2)
          (global $bump (mut i32) (i32.const 65536))
          (global $turns (mut i32) (i32.const 0))
          (func (export "block_alloc") (param $len i32) (result i32)
            (local $p i32)
            (local.set $p (global.get $bump))
            (global.set $bump (i32.add (global.get $bump) (i32.add (local.get $len) (i32.const 8))))
            (local.get $p))
          {data}
          {consts}
          (func (export "manifest") (param $ret i32) (result i32)
            (i32.store (local.get $ret) (global.get $lit_0))
            (i32.store (i32.add (local.get $ret) (i32.const 4)) (global.get $len_0))
            (i32.const 0))
          {body})"#
    )
}

/// `(drop (call $write <path literal i> <data literal j>))`.
fn write_lit(path: usize, data: usize) -> String {
    format!(
        "(drop (call $write (global.get $lit_{path}) (global.get $len_{path}) \
         (global.get $lit_{data}) (global.get $len_{data}) (i32.const 16)))"
    )
}

/// `(drop (call $read <path literal i>))`.
fn read_lit(path: usize) -> String {
    format!("(drop (call $read (global.get $lit_{path}) (global.get $len_{path}) (i32.const 16)))")
}

const TURNS_MANIFEST: &str = r#"{"turn":{"unit":"turns"}}"#;

/// A run-driven Block that arms an `iso/watches` watch and an `iso/timers`
/// timer, and exits 0. Under `Simulation` both writes are refused
/// `conflict` (its transcript says so).
fn sim_runner() -> String {
    literal_module(
        "{}",
        &[
            "iso/watches",
            r#"{"path":"iso/time/after/5","tag":"x"}"#,
            "iso/timers",
            r#"{"ms":5,"tag":"t"}"#,
        ],
        &format!(
            r#"(func (export "run") (result i32) {} {} (i32.const 0))"#,
            write_lit(1, 2),
            write_lit(3, 4)
        ),
    )
}

/// A turn-driven Block admitted what simulation refuses a run-driven one:
/// its first turn arms an `iso/timers` timer (30 ms) and an `iso/watches`
/// watch on `iso/time/after/20`, and goes idle with no wake set. Each
/// later turn drains its mailbox; the third reads `iso/time/monotonic`
/// and finishes. Its first turn also reads `iso/time/after/5`, which no
/// turn waits for.
fn sim_arms() -> String {
    literal_module(
        TURNS_MANIFEST,
        &[
            "iso/timers",
            r#"{"ms":30,"tag":"t"}"#,
            "iso/watches",
            r#"{"path":"iso/time/after/20","tag":"w"}"#,
            "iso/server/requests/pending",
            "iso/time/monotonic",
            "iso/time/after/5",
        ],
        &format!(
            r#"(func (export "turn") (param i64) (result i32)
                 (global.set $bump (i32.const 65536))
                 (if (i32.eqz (global.get $turns)) (then {} {} {}))
                 (if (global.get $turns) (then {}))
                 (global.set $turns (i32.add (global.get $turns) (i32.const 1)))
                 (if (i32.eq (global.get $turns) (i32.const 3))
                   (then {} (return (i32.const 2))))
                 (i32.const 1))"#,
            read_lit(7),
            write_lit(1, 2),
            write_lit(3, 4),
            read_lit(5),
            read_lit(6)
        ),
    )
}

/// A turn-driven Block whose one turn writes a wake set watching a path a
/// peer Block serves (`services/peer/count`), and finishes. Under
/// `Simulation` the write is refused `conflict`.
fn sim_peer_waker() -> String {
    literal_module(
        TURNS_MANIFEST,
        &[
            "iso/turn/wake",
            r#"{"watches":[{"path":"services/peer/count","tag":"p"}]}"#,
        ],
        &format!(
            r#"(func (export "turn") (param i64) (result i32) {} (i32.const 2))"#,
            write_lit(1, 2)
        ),
    )
}

/// One simulated run of `blocks` (name → wat and args, all started;
/// `p` wired to `a` when present), recorded: every block's transcript
/// lines by name, and the session log.
async fn simulate(
    seed: u64,
    blocks: &[(&str, String, &[&str])],
) -> (BTreeMap<String, Vec<Value>>, Vec<Value>) {
    let (transcripts, provider) = shared_transcripts();
    let session = memory_log();
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Simulation { seed })
            .with_transcripts(TranscriptMode::Record(provider))
            .with_session_log(session.clone()),
        ScriptedStdio::interactive(),
    );
    let mut defs = serde_json::Map::new();
    for (name, wat, args) in blocks {
        std::fs::write(
            dir.path().join(format!("{name}.wasm")),
            wat::parse_str(wat).unwrap(),
        )
        .unwrap();
        defs.insert(
            name.to_string(),
            serde_json::json!({"artifact": format!("{name}.wasm"), "args": args}),
        );
    }
    let wiring: Vec<&str> = if defs.contains_key("p") {
        vec!["p:/services/peer -> a"]
    } else {
        vec![]
    };
    let def = serde_json::json!({
        "assembly": "sim",
        "blocks": defs,
        "public": blocks[0].0,
        "wiring": wiring,
    });
    let def = AssemblyDef::from_str(&def.to_string()).unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), dir.path())
        .unwrap();
    for (name, _, _) in blocks {
        tokio::time::timeout(HANG_GUARD, assembly.cell(name).unwrap().wait_terminal())
            .await
            .unwrap_or_else(|_| panic!("{name} did not finish"));
    }
    for (name, _, _) in blocks {
        let cell = assembly.cell(name).unwrap();
        assert_eq!(
            cell.state(),
            BlockState::Stopped,
            "{name}: {:?}",
            cell.last_error()
        );
    }
    assembly.shutdown(Duration::from_secs(2)).await;
    let logs: Vec<(String, HostStore)> = transcripts
        .lock()
        .unwrap()
        .iter()
        .map(|(key, log)| (key.clone(), log.clone()))
        .collect();
    let mut lines = BTreeMap::new();
    for (key, log) in logs {
        lines.insert(key, read_log(&log).await.unwrap());
    }
    (lines, read_log(&session).await.unwrap())
}

/// [`simulate`], spawned through a management store, with — when `viewed` —
/// a live viewer pulling `observe/count` of both counters at random
/// wall-clock times throughout (spec 16 test 4). Every block's transcript
/// lines by name, the session log, and how many observations the viewer
/// had answered.
async fn simulate_viewed(
    seed: u64,
    blocks: &[(&str, String, &[&str])],
    viewed: bool,
) -> (BTreeMap<String, Vec<Value>>, Vec<Value>, usize) {
    let (transcripts, provider) = shared_transcripts();
    let session = memory_log();
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Simulation { seed })
            .with_transcripts(TranscriptMode::Record(provider))
            .with_session_log(session.clone()),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = runtime.management_store(dir.path());
    let mut defs = serde_json::Map::new();
    for (name, wat, args) in blocks {
        let file = format!("{name}.wasm");
        std::fs::write(dir.path().join(&file), wat::parse_str(wat).unwrap()).unwrap();
        defs.insert(
            name.to_string(),
            serde_json::json!({"artifact": file, "args": args}),
        );
    }
    let def = serde_json::json!({
        "assembly": "sim", "blocks": defs, "public": blocks[0].0,
        "wiring": ["p:/services/peer -> a"],
    });
    let handle = put(&mut mgmt, "instances", def).await.unwrap();
    let instance = mgmt.instance(&handle).expect("the instance");
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let viewer = viewed.then(|| {
        let (mut mgmt, done) = (mgmt.clone(), done.clone());
        tokio::spawn(async move {
            let mut rng = seed;
            let mut answered = 0;
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                rng = rng
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let key = ["sim/a", "sim/b"][(rng >> 33) as usize % 2];
                let read = mgmt.read_detached(&at(&block_at(key, "observe/count")));
                if let Ok(Ok(Some(_))) = tokio::time::timeout(HANG_GUARD, read).await {
                    answered += 1;
                }
                tokio::time::sleep(Duration::from_micros((rng >> 40) % 500)).await;
            }
            answered
        })
    });
    for (name, _, _) in blocks {
        let cell = instance.cell(name).unwrap();
        tokio::time::timeout(HANG_GUARD, cell.wait_terminal())
            .await
            .unwrap_or_else(|_| panic!("{name} did not finish"));
        assert_eq!(
            cell.state(),
            BlockState::Stopped,
            "{name}: {:?}",
            cell.last_error()
        );
    }
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    let answered = match viewer {
        Some(viewer) => viewer.await.unwrap(),
        None => 0,
    };
    put(
        &mut mgmt,
        "instances/outstanding/0",
        serde_json::Value::Null,
    )
    .await
    .unwrap();
    let logs: Vec<(String, HostStore)> = transcripts
        .lock()
        .unwrap()
        .iter()
        .map(|(key, log)| (key.clone(), log.clone()))
        .collect();
    let mut lines = BTreeMap::new();
    for (key, log) in logs {
        lines.insert(key, read_log(&log).await.unwrap());
    }
    (lines, read_log(&session).await.unwrap(), answered)
}

/// The recorded answer of `block`'s first operation `op` on `at`.
fn answer_of(lines: &BTreeMap<String, Vec<Value>>, block: &str, op: &str, at: &str) -> Value {
    lines[&format!("sim/{block}")]
        .iter()
        .find(|line| op_of(line) == op && field(line, "path") == Some(Value::from(at)))
        .and_then(|line| field(line, "answer"))
        .unwrap_or_else(|| panic!("{block} has no {op} {at}"))
}

/// Whether a recorded answer is a refusal of type `kind`.
fn refused(answer: &Value, kind: &str) -> bool {
    format!("{answer:?}").contains(&format!("\"{kind}\""))
}

/// The block of a session-log entry, and its op and outcome.
fn witnessed(entry: &Value) -> (String, String, String) {
    let text = |at: &str| match field(entry, at) {
        Some(Value::String(text)) => text,
        _ => String::new(),
    };
    (text("block"), text("op"), text("outcome"))
}

/// The order in which the turn-driven counters' turns began, by block: what
/// the seeded scheduler decides for them.
fn turn_schedule_of(session: &[Value]) -> Vec<String> {
    session
        .iter()
        .map(witnessed)
        .filter(|(block, op, _)| op == "turn" && (block == "sim/a" || block == "sim/b"))
        .map(|(block, _, _)| block)
        .collect()
}

/// Whether another Block operated between a counter's `running` return
/// and its next turn: each turn began with a fresh grant (spec 16, *Turns
/// Under Determinism*, 1), not as the last one's continuation.
fn interleaves_running_turns(session: &[Value]) -> bool {
    let mut running: Option<String> = None;
    for (block, op, outcome) in session.iter().map(witnessed) {
        match &running {
            Some(held) if *held != block => return true,
            Some(_) if op == "turn" => running = None,
            _ => {}
        }
        if (block == "sim/a" || block == "sim/b") && op == "turned" && outcome == "turned:0" {
            running = Some(block);
        }
    }
    false
}

/// Spec 16 test 4: two `turn-counter` Blocks under `Simulation { seed }`,
/// idling on deadlines (their console watches never ready; see
/// `live_input_wakes_an_idle_block_under_simulation`), give identical
/// transcripts and session logs for one seed, and among eight seeds the
/// counters' turns are scheduled differently, a running counter's next
/// turn sometimes after another Block's operation. A run-driven Block in
/// the same assembly is still refused `iso/watches` and `iso/timers`
/// (`conflict`), a wake watch on a peer-served path is refused `conflict`,
/// a turn's `iso/time/after/5` answers absent, and a turn-driven Block is
/// admitted timers and watches, fired in virtual time. Repeated with a
/// live viewer pulling `observe/count` at random wall-clock times, the
/// transcripts and session logs are still byte-identical.
#[tokio::test(flavor = "multi_thread")]
async fn simulation_admits_turn_wakes_deterministically() {
    let blocks = |_: u64| -> Vec<(&str, String, &[&str])> {
        vec![
            ("a", counter_wat(), &["12000"][..]),
            ("b", counter_wat(), &["11000", "5"][..]),
            ("r", sim_runner(), &[][..]),
            ("p", sim_peer_waker(), &[][..]),
            ("w", sim_arms(), &[][..]),
        ]
    };
    let (lines, session) = simulate(11, &blocks(11)).await;
    let (again, session_again) = simulate(11, &blocks(11)).await;
    assert_eq!(lines, again, "one seed, one set of transcripts");
    assert_eq!(session, session_again, "one seed, one session log");

    // A live viewer changes nothing: through a management store, viewed or
    // not, one seed gives one set of transcripts and one session log.
    let (unviewed, unviewed_session, _) = simulate_viewed(11, &blocks(11), false).await;
    let mut answered = 0;
    for _ in 0..3 {
        let (viewed, viewed_session, seen) = simulate_viewed(11, &blocks(11), true).await;
        assert_eq!(viewed, unviewed, "a viewer changed the transcripts");
        assert_eq!(
            viewed_session, unviewed_session,
            "a viewer changed the session log"
        );
        answered += seen;
    }
    assert!(answered > 0, "the viewer never saw a counter");

    // The run-driven Block is still refused timers and watches.
    assert!(refused(
        &answer_of(&lines, "r", "write", "iso/watches"),
        "conflict"
    ));
    assert!(refused(
        &answer_of(&lines, "r", "write", "iso/timers"),
        "conflict"
    ));
    // A wake watch on a peer's path is refused.
    let peer = answer_of(&lines, "p", "write", "iso/turn/wake");
    assert!(refused(&peer, "conflict"), "{peer:?}");

    // The turn-driven Block is admitted both; the watch (20 ms) fires
    // before the timer (30 ms), each a mailbox wake, and virtual time has
    // passed the timer's instant when it finishes.
    let w = &lines["sim/w"];
    // Inside a turn no virtual time passes: the wait is absent.
    let after = answer_of(&lines, "w", "read", "iso/time/after/5");
    assert!(field(&after, "found").is_none(), "{after:?}");
    assert!(!refused(
        &answer_of(&lines, "w", "write", "iso/timers"),
        "conflict"
    ));
    assert!(!refused(
        &answer_of(&lines, "w", "write", "iso/watches"),
        "conflict"
    ));
    let drained: Vec<String> = w
        .iter()
        .filter(|line| field(line, "path") == Some(Value::from("iso/server/requests/pending")))
        .map(|line| format!("{:?}", field(line, "answer")))
        .collect();
    assert_eq!(drained.len(), 2, "{drained:?}");
    assert!(drained[0].contains("ready"), "{drained:?}");
    assert!(drained[1].contains("timer"), "{drained:?}");
    let now = w
        .iter()
        .find(|line| field(line, "path") == Some(Value::from("iso/time/monotonic")))
        .and_then(|line| field(line, "answer/found/parsed"));
    assert!(
        matches!(now, Some(Value::Integer(ns)) if ns >= 30_000_000),
        "{now:?}"
    );
    let woken: Vec<_> = operations(w)
        .unwrap()
        .filter(|(_, line)| op_of(line) == "turn")
        .map(|(_, line)| field(&line, "woke/mailbox"))
        .collect();
    assert_eq!(
        woken,
        [None, Some(Value::Bool(true)), Some(Value::Bool(true))]
    );

    // Both counters ran to their limits through their idle phases, each
    // woken by its deadline.
    for (block, limit) in [("a", 12000), ("b", 11000)] {
        let wokes: Vec<Value> = operations(&lines[&format!("sim/{block}")])
            .unwrap()
            .filter(|(_, line)| op_of(line) == "turn")
            .filter_map(|(_, line)| field(&line, "woke"))
            .filter(|woke| field(woke, "reason") == Some(Value::from("wake")))
            .collect();
        assert_eq!(wokes.len(), 2, "{block}: {wokes:?}");
        assert!(wokes.iter().all(|woke| woken_by(woke) == Some("deadline")));
        let turned = lines[&format!("sim/{block}")]
            .iter()
            .rev()
            .find(|line| op_of(line) == "turned")
            .cloned()
            .unwrap();
        assert_eq!(field(&turned, "stamp"), Some(Value::from(limit as u64)));
    }

    // Among eight seeds the counters' turns are scheduled differently, and
    // some seed runs another Block between two turns of a running counter.
    let mut schedules = std::collections::BTreeSet::new();
    let mut interleaved = false;
    for seed in 0..8 {
        let session = simulate(seed, &blocks(seed)).await.1;
        interleaved |= interleaves_running_turns(&session);
        schedules.insert(turn_schedule_of(&session));
    }
    assert!(schedules.len() > 1, "eight seeds, one schedule of turns");
    assert!(interleaved, "no seed interleaved a running counter's turns");
}

/// A turn-driven Block whose first turn returns `3` (stopped) and whose
/// next, once its stop hold is released, finishes.
fn sim_stopper() -> String {
    literal_module(
        TURNS_MANIFEST,
        &[],
        r#"(func (export "turn") (param i64) (result i32)
             (global.set $turns (i32.add (global.get $turns) (i32.const 1)))
             (select (i32.const 3) (i32.const 2) (i32.eq (global.get $turns) (i32.const 1))))"#,
    )
}

/// Spec 16, *Turns Under Determinism*, 5: a hold never creates a deadlock.
/// Under `Simulation` a stopped Block's stop hold holds its instance: the
/// turn-counter beside it parks at its gate, giving up the scheduler's
/// grant, and nothing is reported wedged. Released (`turn {"resume":
/// true}`), both run to their ends.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_hold_is_no_deadlock_in_a_simulation() {
    for seed in 0..6 {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_with(
            config().with_determinism(Determinism::Simulation { seed }),
            ScriptedStdio::interactive(),
        );
        for (name, wat) in [("c", counter_wat()), ("s", sim_stopper())] {
            std::fs::write(
                dir.path().join(format!("{name}.wasm")),
                wat::parse_str(&wat).unwrap(),
            )
            .unwrap();
        }
        let def = serde_json::json!({
            "assembly": "stop",
            "blocks": {
                "c": {"artifact": "c.wasm", "args": ["100000", "10"]},
                "s": {"artifact": "s.wasm"},
            },
            "public": "c",
        });
        let (mut mgmt, assembly, handle) = spawn_def(&runtime, dir.path(), def).await;
        // Held, not wedged: no deadlock shut the counter down.
        let stopper = assembly.cell("s").unwrap();
        tokio::time::timeout(HANG_GUARD, async {
            while stopper.usage().counters.get("turns").map_or(0, |c| c.value) < 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("seed {seed}: the stopper never stopped"));
        tokio::time::sleep(Duration::from_millis(200)).await;
        let counter = assembly.public_cell();
        assert_eq!(counter.state(), BlockState::Running, "seed {seed}");
        assert!(
            counter.usage().counters.get("stamp").map_or(0, |c| c.value) < 100000,
            "seed {seed}: the counter ran on through the stop hold"
        );
        // Released, both run to their ends.
        resume_block(&mut mgmt, &handle, "stop/s").await;
        tokio::time::timeout(HANG_GUARD, counter.wait_terminal())
            .await
            .unwrap_or_else(|_| panic!("seed {seed}: the counter never finished"));
        assert!(assembly.shutdown(Duration::from_secs(5)).await.complete());
        assert_eq!(
            counter.usage().counters["stamp"].value,
            100000,
            "seed {seed}"
        );
        let stopper = assembly.cell("s").unwrap();
        assert_eq!(
            stopper.state(),
            BlockState::Stopped,
            "seed {seed}: {:?}",
            stopper.last_error()
        );
    }
}

/// A turn-driven Block whose first turn writes a wake set holding only an
/// `iso/console/ready` watch and goes idle; its next turn finishes.
fn sim_console_waiter() -> String {
    literal_module(
        TURNS_MANIFEST,
        &[
            "iso/turn/wake",
            r#"{"watches":[{"path":"iso/console/ready","tag":"tty"}]}"#,
        ],
        &format!(
            r#"(func (export "turn") (param i64) (result i32)
                 (global.set $turns (i32.add (global.get $turns) (i32.const 1)))
                 (if (i32.eq (global.get $turns) (i32.const 1)) (then {} (return (i32.const 1))))
                 (i32.const 2))"#,
            write_lit(1, 2)
        ),
    )
}

/// Live input reaches the scheduler (spec 16, *Turns Under Determinism*:
/// outside the determinism claim, but never lost). Under `Simulation` a
/// Block idle on a wake set whose one watch is the console wakes when
/// input arrives while nothing else runs, and its `woke` names the watch.
#[tokio::test(flavor = "multi_thread")]
async fn live_input_wakes_an_idle_block_under_simulation() {
    let (transcripts, provider) = shared_transcripts();
    let dir = tempfile::tempdir().unwrap();
    let stdio = ScriptedStdio::interactive();
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Simulation { seed: 1 })
            .with_transcripts(TranscriptMode::Record(provider)),
        stdio.clone(),
    );
    let assembly = instantiate(&runtime, dir.path(), &sim_console_waiter(), &[]);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        assembly.public_cell().state(),
        BlockState::Running,
        "idle on the console until input comes"
    );
    stdio.push("x");
    tokio::time::timeout(HANG_GUARD, assembly.wait_public_terminal())
        .await
        .expect("the console input woke the block");
    let cell = finish(assembly).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    let woken: Vec<_> = wokes(&transcripts)
        .await
        .iter()
        .filter_map(woken_by)
        .collect();
    assert_eq!(woken, ["watch"]);
}

/// A turn-driven Block that, in each of four turns (its `turn_stamp` the
/// turn's number), reads `iso/time/monotonic` and writes the answer and a
/// `|` to stdout; its first turn sets a wake set holding only an
/// `iso/time/after/10` watch, so between turns the scheduler passes 10 ms
/// of virtual time; the fourth finishes.
fn sim_clocker() -> String {
    clocker(r#"{"watches":[{"path":"iso/time/after/10","tag":"t"}]}"#, 4)
}

/// [`sim_clocker`] with the wake set `wake` and `turns` turns.
fn clocker(wake: &str, turns: u32) -> String {
    literal_module(
        TURNS_MANIFEST,
        &[
            "iso/time/monotonic",
            "iso/stdio/stdout",
            r#""|""#,
            "iso/turn/wake",
            wake,
        ],
        &format!(
            r#"(global $stamp (export "turn_stamp") (mut i64) (i64.const 0))
               (func (export "turn") (param i64) (result i32)
                 (local $p i32) (local $n i32)
                 (global.set $bump (i32.const 65536))
                 (global.set $turns (i32.add (global.get $turns) (i32.const 1)))
                 (global.set $stamp (i64.extend_i32_u (global.get $turns)))
                 {}
                 (local.set $p (i32.load (i32.const 16)))
                 (local.set $n (i32.load (i32.const 20)))
                 (drop (call $write (global.get $lit_2) (global.get $len_2)
                   (local.get $p) (local.get $n) (i32.const 24)))
                 {}
                 (if (i32.eq (global.get $turns) (i32.const 1)) (then {}))
                 (select (i32.const 2) (i32.const 1) (i32.eq (global.get $turns) (i32.const {turns}))))"#,
            read_lit(1),
            write_lit(2, 3),
            write_lit(4, 5)
        ),
    )
}

/// Spec 16, *Clock advances*: under `Simulation` the scheduler's passages
/// of time are on the transcript, so a seek into a simulated run that
/// passed virtual time lands with the clock the straight run had: the
/// continuation reads the same instants.
#[tokio::test(flavor = "multi_thread")]
async fn a_seek_into_a_simulated_run_keeps_its_clock() {
    let (transcripts, provider) = shared_transcripts();
    let dir = tempfile::tempdir().unwrap();
    let simulated = || config().with_determinism(Determinism::Simulation { seed: 7 });
    let straight = ScriptedStdio::interactive();
    let runtime = runtime_with(
        simulated().with_transcripts(TranscriptMode::Record(provider.clone())),
        straight.clone(),
    );
    let cell = finish(instantiate(&runtime, dir.path(), &sim_clocker(), &[])).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    assert_eq!(straight.output(), "0|11000000|22000000|33000000|");
    // Each passage rides on the turn line that follows it.
    assert_eq!(advances(&lines_of(&transcripts).await), [0, 10, 10, 10]);

    let seeked = ScriptedStdio::interactive();
    let runtime = runtime_with(
        simulated().with_transcripts(TranscriptMode::SeekStamp {
            unit: None,
            provider,
            target: "turns/c".to_string(),
            stamp: 2,
            pause: false,
            to: Arc::new(|_: &str| None),
        }),
        seeked.clone(),
    );
    let cell = finish(instantiate(&runtime, dir.path(), &sim_clocker(), &[])).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    // The replayed turns wrote nothing live; the continuation's reads are
    // the straight run's.
    assert_eq!(seeked.output(), "22000000|33000000|");
}

/// The clock advance (in ms) each turn line carries, in order.
fn advances(lines: &[Value]) -> Vec<i64> {
    assert!(!lines
        .iter()
        .any(featherweight_runtime::transcript::is_clock_record));
    operations(lines)
        .unwrap()
        .filter(|(_, line)| op_of(line) == "turn")
        .map(|(_, line)| match field(&line, "advance_ns") {
            Some(Value::Integer(ns)) => ns / 1_000_000,
            None => 0,
            other => panic!("advance_ns {other:?}"),
        })
        .collect()
}

/// Spec 16, *Clock advances*: under `Seeded` an idle Block's wake-set
/// deadline completes at once by advancing its virtual clock, and the turn
/// line after it records the advance, so a seek past such an idle lands
/// with the clock the straight run had.
#[tokio::test(flavor = "multi_thread")]
async fn a_seek_into_a_seeded_run_keeps_its_deadlines_clock() {
    let (transcripts, provider) = shared_transcripts();
    let dir = tempfile::tempdir().unwrap();
    let seeded = || config().with_determinism(Determinism::Seeded { seed: 7 });
    // Turn 1 reads 0 and goes idle until 50 ms; turn 2 reads 50 ms, turn
    // 3 (the deadline long passed) one tick later.
    let wat = clocker(r#"{"deadline":{"monotonic_ns":50000000}}"#, 3);
    let straight = ScriptedStdio::interactive();
    let runtime = runtime_with(
        seeded().with_transcripts(TranscriptMode::Record(provider.clone())),
        straight.clone(),
    );
    let cell = finish(instantiate(&runtime, dir.path(), &wat, &[])).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    assert_eq!(straight.output(), "0|50000000|51000000|");
    assert_eq!(advances(&lines_of(&transcripts).await), [0, 49, 0]);

    let seeked = ScriptedStdio::interactive();
    let runtime = runtime_with(
        seeded().with_transcripts(TranscriptMode::SeekStamp {
            unit: None,
            provider,
            target: "turns/c".to_string(),
            stamp: 2,
            pause: false,
            to: Arc::new(|_: &str| None),
        }),
        seeked.clone(),
    );
    let cell = finish(instantiate(&runtime, dir.path(), &wat, &[])).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    assert_eq!(seeked.output(), "51000000|");
}

/// A turn-driven Block whose first turn sets a wake set holding only an
/// `iso/time/after/2` watch; every turn reads `iso/self/id` between two
/// stamp units and goes idle, and turn `turns` instead reads
/// `iso/time/monotonic`, writes it and a `|` to stdout, and finishes.
fn regular_idler(turns: u32) -> String {
    literal_module(
        TURNS_MANIFEST,
        &[
            "iso/self/id",
            "iso/turn/wake",
            r#"{"watches":[{"path":"iso/time/after/2","tag":"t"}]}"#,
            "iso/time/monotonic",
            "iso/stdio/stdout",
            r#""|""#,
        ],
        &format!(
            r#"(global $stamp (export "turn_stamp") (mut i64) (i64.const 0))
               (func (export "turn") (param i64) (result i32)
                 (global.set $bump (i32.const 65536))
                 (global.set $turns (i32.add (global.get $turns) (i32.const 1)))
                 (if (i32.eq (global.get $turns) (i32.const 1)) (then {}))
                 (global.set $stamp (i64.add (global.get $stamp) (i64.const 1)))
                 {}
                 (global.set $stamp (i64.add (global.get $stamp) (i64.const 1)))
                 (if (i32.lt_u (global.get $turns) (i32.const {turns}))
                   (then (return (i32.const 1))))
                 {}
                 (drop (call $write (global.get $lit_5) (global.get $len_5)
                   (i32.load (i32.const 16)) (i32.load (i32.const 20)) (i32.const 24)))
                 {}
                 (i32.const 2))"#,
            write_lit(2, 3),
            read_lit(1),
            read_lit(4),
            write_lit(5, 6)
        ),
    )
}

/// Spec 16, *Clock advances*: an idle loop that passes the same virtual
/// time every round and reads no clock — the wake set's
/// `iso/time/after/2` watch, waited for in wall time and then advanced to
/// exactly under `Seeded`, passed by the scheduler under `Simulation` —
/// records one repeat line whose turn line carries the advance; it
/// replays, and a seek into the middle of the repeat line lands with the
/// straight run's clock.
#[tokio::test(flavor = "multi_thread")]
async fn a_regular_idle_loop_repeats_with_its_clock_advance() {
    for (mode, determinism) in [
        ("seeded", Determinism::Seeded { seed: 3 }),
        ("simulation", Determinism::Simulation { seed: 3 }),
    ] {
        let (transcripts, provider) = shared_transcripts();
        let dir = tempfile::tempdir().unwrap();
        let wat = regular_idler(200);
        let straight = ScriptedStdio::interactive();
        let runtime = runtime_with(
            config()
                .with_determinism(determinism.clone())
                .with_transcripts(TranscriptMode::Record(provider.clone())),
            straight.clone(),
        );
        let cell = finish(instantiate(&runtime, dir.path(), &wat, &[])).await;
        assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
        // 199 idles of 2 ms each, and no clock read before the last.
        assert_eq!(straight.output(), "398000000|", "{mode}");
        let lines = lines_of(&transcripts).await;
        assert!(lines.len() < 20, "{mode}: {} lines", lines.len());
        let repeats: Vec<&Value> = lines.iter().filter(|l| is_repeat_record(l)).collect();
        assert_eq!(repeats.len(), 1, "{mode}: {lines:?}");
        assert_eq!(field(repeats[0], "period"), Some(Value::Integer(3)));
        let mut expected = vec![0];
        expected.extend([2; 199]);
        assert_eq!(advances(&lines), expected, "{mode}");
        // Every idle woke on the `time/after` watch alone.
        for woke in &wokes(&transcripts).await[1..] {
            assert_eq!(woken(woke), (false, vec!["t".to_string()]), "{mode}");
        }

        let runtime = runtime_with(
            config()
                .with_determinism(determinism.clone())
                .with_transcripts(TranscriptMode::Replay(provider.clone())),
            ScriptedStdio::interactive(),
        );
        let cell = finish(instantiate(&runtime, dir.path(), &wat, &[])).await;
        assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());

        // Landing after turn 100 (stamp 200), inside the repeat line: the
        // prefix's 99 advances and the continuation's 100 make the
        // straight run's instant.
        let seeked = ScriptedStdio::interactive();
        let runtime = runtime_with(
            config()
                .with_determinism(determinism.clone())
                .with_transcripts(TranscriptMode::SeekStamp {
                    unit: None,
                    provider,
                    target: "turns/c".to_string(),
                    stamp: 200,
                    pause: false,
                    to: Arc::new(|_: &str| None),
                }),
            seeked.clone(),
        );
        let cell = finish(instantiate(&runtime, dir.path(), &wat, &[])).await;
        assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
        assert_eq!(seeked.output(), "398000000|", "{mode}");
    }
}

/// A `woke`'s deadline flag and the tags of its watches.
fn woken(woke: &Value) -> (bool, Vec<String>) {
    let tags = match field(woke, "watches") {
        Some(Value::Array(tags)) => tags
            .into_iter()
            .map(|tag| match tag {
                Value::String(tag) => tag,
                other => panic!("tag {other:?}"),
            })
            .collect(),
        other => panic!("watches {other:?}"),
    };
    (field(woke, "deadline") == Some(Value::Bool(true)), tags)
}

/// Spec 16, *Turns Under Determinism*: under `Seeded` the earliest time
/// wake sets the clock, and `woke` lists exactly the time wakes the clock
/// reached — a later deadline or `time/after` is not listed, and one due
/// at the same instant is.
#[tokio::test(flavor = "multi_thread")]
async fn a_seeded_idle_wakes_on_its_earliest_time_wake() {
    let seeded = || config().with_determinism(Determinism::Seeded { seed: 7 });
    for (wake, output, woke) in [
        // Turn 1 reads at 0 (the clock then at 1 ms): `a` is due at 11 ms,
        // `b` at 31 ms, the deadline at 50 ms.
        (
            r#"{"deadline":{"monotonic_ns":50000000},"watches":[{"path":"iso/time/after/10","tag":"a"},{"path":"iso/time/after/30","tag":"b"}]}"#,
            "0|11000000|",
            (false, vec!["a".to_string()]),
        ),
        // The deadline at `a`'s instant: both are listed.
        (
            r#"{"deadline":{"monotonic_ns":11000000},"watches":[{"path":"iso/time/after/10","tag":"a"}]}"#,
            "0|11000000|",
            (true, vec!["a".to_string()]),
        ),
    ] {
        let (transcripts, provider) = shared_transcripts();
        let dir = tempfile::tempdir().unwrap();
        let stdio = ScriptedStdio::interactive();
        let runtime = runtime_with(
            seeded().with_transcripts(TranscriptMode::Record(provider)),
            stdio.clone(),
        );
        let cell = finish(instantiate(&runtime, dir.path(), &clocker(wake, 2), &[])).await;
        assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
        assert_eq!(stdio.output(), output, "{wake}");
        assert_eq!(woken(&wokes(&transcripts).await[1]), woke, "{wake}");
    }
}

/// Spec 16, *Turns Under Determinism*: under `Seeded` an input that wakes
/// an idle Block before its deadline advances the clock by the wall time
/// waited, below the deadline, and the turn line records it, so a replay
/// and a seek past it reproduce the straight run's clock exactly. An input
/// already ready when the Block idles advances nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_seeded_input_wake_advances_the_clock_by_the_wait() {
    let (transcripts, provider) = shared_transcripts();
    let dir = tempfile::tempdir().unwrap();
    let seeded = || config().with_determinism(Determinism::Seeded { seed: 7 });
    let wake = r#"{"deadline":{"monotonic_ns":60000000000},"watches":[{"path":"iso/console/ready","tag":"tty"}]}"#;
    let wat = clocker(wake, 3);
    let straight = ScriptedStdio::interactive();
    let runtime = runtime_with(
        seeded().with_transcripts(TranscriptMode::Record(provider.clone())),
        straight.clone(),
    );
    let assembly = instantiate(&runtime, dir.path(), &wat, &[]);
    // The gate: the start of the last poll that did not yet find turn 1's
    // turned line, so an instant before its idle wait began.
    let mut gate = std::time::Instant::now();
    loop {
        let polled = std::time::Instant::now();
        if lines_of(&transcripts)
            .await
            .iter()
            .any(|line| op_of(line) == "turned")
        {
            break;
        }
        gate = polled;
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    straight.push("x");
    let cell = finish(assembly).await;
    let elapsed = i64::try_from(gate.elapsed().as_millis()).unwrap();
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    let advanced = advances(&lines_of(&transcripts).await);
    // The wait before turn 2 lasted the input's wall time: at least a
    // tick, no longer than the time since the gate, short of the deadline.
    // Before turn 3 the console was still ready, so nothing passed.
    assert!(advanced[1] >= 1, "{advanced:?}");
    assert!(advanced[1] <= elapsed + 1, "{advanced:?} in {elapsed} ms");
    assert!(advanced[1] < 60_000, "{advanced:?}");
    assert_eq!(advanced[2], 0, "{advanced:?}");
    for woke in &wokes(&transcripts).await[1..] {
        assert_eq!(woken(woke), (false, vec!["tty".to_string()]));
    }
    let read = instants(&straight.output());
    assert_eq!(read[1], 1_000_000 + advanced[1] * 1_000_000);
    assert_eq!(read[2], read[1] + 1_000_000);

    let runtime = runtime_with(
        seeded().with_transcripts(TranscriptMode::Replay(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let cell = finish(instantiate(&runtime, dir.path(), &wat, &[])).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());

    // Past turn 2, with the console ready again: the continuation reads
    // the straight run's third instant.
    let seeked = ScriptedStdio::interactive();
    seeked.push("x");
    let runtime = runtime_with(
        seeded().with_transcripts(TranscriptMode::SeekStamp {
            unit: None,
            provider,
            target: "turns/c".to_string(),
            stamp: 2,
            pause: false,
            to: Arc::new(|_: &str| None),
        }),
        seeked.clone(),
    );
    let cell = finish(instantiate(&runtime, dir.path(), &wat, &[])).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    assert_eq!(instants(&seeked.output()), [read[2]]);
}

/// A turn-driven Block that idles forever on a wake set mixing an input
/// watch (the console) with `iso/time/after/50`, counting its turns.
fn mixed_idler() -> String {
    literal_module(
        TURNS_MANIFEST,
        &[
            "iso/turn/wake",
            r#"{"watches":[{"path":"iso/console/ready","tag":"tty"},{"path":"iso/time/after/50","tag":"t"}]}"#,
        ],
        &format!(
            r#"(func (export "turn") (param i64) (result i32)
                 (global.set $bump (i32.const 65536))
                 (if (i32.eqz (global.get $turns)) (then {}))
                 (global.set $turns (i32.add (global.get $turns) (i32.const 1)))
                 (i32.const 1))"#,
            write_lit(1, 2)
        ),
    )
}

/// Spec 16, *Turns Under Determinism*: under `Seeded` a wake set that
/// mixes an input watch with `time/after` waits in wall time for its time
/// wake, never spinning ahead of its input.
#[tokio::test(flavor = "multi_thread")]
async fn a_seeded_mixed_wake_set_does_not_spin() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(
        config().with_determinism(Determinism::Seeded { seed: 7 }),
        ScriptedStdio::interactive(),
    );
    let assembly = instantiate(&runtime, dir.path(), &mixed_idler(), &[]);
    let turns = || {
        assembly
            .public_cell()
            .usage()
            .counters
            .get("turns")
            .map_or(0, |counter| counter.value)
    };
    // Gated on the first turn, so startup is outside the window.
    tokio::time::timeout(HANG_GUARD, async {
        while turns() < 1 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the block's first turn ran");
    let window = std::time::Instant::now();
    let before = turns();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let after = turns();
    let ms = window.elapsed().as_millis() as u64;
    assembly.shutdown(Duration::from_secs(2)).await;
    // A time wake never fires early: at most one turn per 50 ms of the
    // window, plus the turn in progress at each end.
    assert!(
        after - before <= ms / 50 + 2,
        "{} turns in {ms} ms",
        after - before
    );
}

/// Two `sim_clocker` Blocks, `a` and `b`, each the public Block of an
/// instance of its own (assemblies `clocka` and `clockb`: one scheduler
/// serves both, so they share one time, but a hold on one holds nothing of
/// the other), each with its own stdout, spawned through one management
/// store (returned with them; `b`'s handle is `instances/outstanding/1`).
async fn two_clockers(
    config: RuntimeConfig,
    dir: &std::path::Path,
) -> (
    (Arc<AssemblyInstance>, Arc<AssemblyInstance>),
    ScriptedStdio,
    ScriptedStdio,
    ManagementStore,
) {
    let (a, b) = (ScriptedStdio::interactive(), ScriptedStdio::interactive());
    let stdios = (a.clone(), b.clone());
    let runtime = Runtime::new(config.with_stdio_provider(Arc::new(move |name: &str| {
        let stdio = if name == "a" { &stdios.0 } else { &stdios.1 };
        Some(Arc::new(stdio.clone()) as Arc<dyn Stdio>)
    })));
    std::fs::write(
        dir.join("clock.wasm"),
        wat::parse_str(sim_clocker()).unwrap(),
    )
    .unwrap();
    let mut mgmt = runtime.management_store(dir);
    let mut instances = Vec::new();
    for name in ["a", "b"] {
        let def = serde_json::json!({
            "assembly": format!("clock{name}"),
            "blocks": {name: {"artifact": "clock.wasm"}},
            "public": name,
        });
        let handle = put(&mut mgmt, "instances", def).await.unwrap();
        instances.push(mgmt.instance(&handle).expect("the instance"));
    }
    let b_instance = instances.pop().unwrap();
    let a_instance = instances.pop().unwrap();
    ((a_instance, b_instance), a, b, mgmt)
}

/// The instants a `sim_clocker` wrote, in nanoseconds.
fn instants(output: &str) -> Vec<i64> {
    output
        .split('|')
        .filter(|text| !text.is_empty())
        .map(|text| text.parse().unwrap())
        .collect()
}

/// Spec 16, *Clock advances*: while a Block replays, the scheduler's
/// passages of time skip its clock, so time a live peer passes is not
/// counted on top of the advances its prefix's lines carry. Here
/// `b` seeks to stamp 2 and pauses at its landing while `a` (horizon 0,
/// live from the start, in another instance, so `b`'s pause holds nothing
/// of it) passes 30 ms; released (`paused false`), `b`'s next two reads
/// are its straight run's.
#[tokio::test(flavor = "multi_thread")]
async fn a_replaying_block_skips_a_live_peers_passage_of_time() {
    let (_, provider) = shared_transcripts();
    let dir = tempfile::tempdir().unwrap();
    let simulated = || config().with_determinism(Determinism::Simulation { seed: 3 });
    let ((a, b), _, straight, _straight_mgmt) = two_clockers(
        simulated().with_transcripts(TranscriptMode::Record(provider.clone())),
        dir.path(),
    )
    .await;
    let cell = finish(b).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    let cell = finish(a).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    let read = instants(&straight.output());
    assert_eq!(read.len(), 4, "{read:?}");

    let ((a, b), live, seeked, mut mgmt) = two_clockers(
        simulated().with_transcripts(TranscriptMode::SeekStamp {
            unit: None,
            provider,
            target: "clockb/b".to_string(),
            stamp: 2,
            pause: true,
            to: Arc::new(|key: &str| (key == "clocka/a").then_some(0)),
        }),
        dir.path(),
    )
    .await;
    let cell = finish(a).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    // The live peer passed its time while `b` was paused at its landing...
    assert_eq!(instants(&live.output()).len(), 4);
    // ...and, released, `b` reads what its straight run read: none of the
    // peer's time reached it.
    unpause(&mut mgmt, "instances/outstanding/1").await;
    let cell = finish(b).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    assert_eq!(instants(&seeked.output()), read[2..]);
}

/// Under `Simulation`, a run-driven Block is refused `iso/timers` and
/// `iso/watches` (`conflict`) exactly as before turn-driven Blocks were
/// admitted them (spec 09; spec 16, *Turns Under Determinism*).
#[tokio::test(flavor = "multi_thread")]
async fn simulation_still_refuses_a_run_driven_blocks_timers_and_watches() {
    let (lines, _) = simulate(3, &[("r", sim_runner(), &[])]).await;
    for at in ["iso/watches", "iso/timers"] {
        let answer = answer_of(&lines, "r", "write", at);
        assert!(refused(&answer, "conflict"), "{at}: {answer:?}");
    }
}

/// Spec 16, *Turns Under Determinism*: under replay no wake is evaluated;
/// a simulated turn-driven run replays from its transcript, every idle
/// return followed at once by the next recorded turn.
#[tokio::test(flavor = "multi_thread")]
async fn a_simulated_turn_driven_run_replays() {
    let (transcripts, provider) = shared_transcripts();
    let dir = tempfile::tempdir().unwrap();
    let simulated = || config().with_determinism(Determinism::Simulation { seed: 5 });
    let runtime = runtime_with(
        simulated().with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let recorded = finish(instantiate(
        &runtime,
        dir.path(),
        &counter_wat(),
        &["11000"],
    ))
    .await;
    assert_eq!(
        recorded.state(),
        BlockState::Stopped,
        "{:?}",
        recorded.last_error()
    );
    let before = lines_of(&transcripts).await.len();
    let runtime = runtime_with(
        simulated().with_transcripts(TranscriptMode::Replay(provider)),
        ScriptedStdio::interactive(),
    );
    // A replay waits on no wake: it finishes (`finish` bounds it) on the
    // recorded turns alone, with no wall-clock bound to miss under load.
    let replayed = finish(instantiate(
        &runtime,
        dir.path(),
        &counter_wat(),
        &["11000"],
    ))
    .await;
    assert_eq!(
        replayed.state(),
        BlockState::Stopped,
        "{:?}",
        replayed.last_error()
    );
    assert_eq!(replayed.usage().counters["stamp"].value, 11000);
    // Nothing was appended.
    assert_eq!(lines_of(&transcripts).await.len(), before);

    // Structurally: a recording woken only by console input replays with
    // none. A replay that waited on the wake set would wait forever (the
    // console never becomes ready and no deadline is set), so finishing
    // shows no wake was waited for.
    let (transcripts, provider) = shared_transcripts();
    let dir = tempfile::tempdir().unwrap();
    let stdio = ScriptedStdio::interactive();
    let runtime = runtime_with(
        simulated().with_transcripts(TranscriptMode::Record(provider.clone())),
        stdio.clone(),
    );
    let assembly = instantiate(&runtime, dir.path(), &sim_console_waiter(), &[]);
    stdio.push("x");
    let recorded = finish(assembly).await;
    assert_eq!(
        recorded.state(),
        BlockState::Stopped,
        "{:?}",
        recorded.last_error()
    );
    let woken: Vec<_> = wokes(&transcripts)
        .await
        .iter()
        .filter_map(woken_by)
        .collect();
    assert_eq!(woken, ["watch"]);
    let runtime = runtime_with(
        simulated().with_transcripts(TranscriptMode::Replay(provider)),
        ScriptedStdio::interactive(),
    );
    let replayed = finish(instantiate(
        &runtime,
        dir.path(),
        &sim_console_waiter(),
        &[],
    ))
    .await;
    assert_eq!(
        replayed.state(),
        BlockState::Stopped,
        "{:?}",
        replayed.last_error()
    );
}

// === Transcripts ===

type Transcripts = Arc<Mutex<HashMap<String, HostStore>>>;

/// Transcripts in memory, by transcript key, shared between a recording
/// and its replay.
fn shared_transcripts() -> (Transcripts, Arc<TranscriptProvider>) {
    let transcripts: Transcripts = Arc::default();
    let provider: Arc<TranscriptProvider> = {
        let transcripts = transcripts.clone();
        Arc::new(move |key: &str| {
            Ok(transcripts
                .lock()
                .unwrap()
                .entry(key.to_string())
                .or_insert_with(memory_log)
                .clone())
        })
    };
    (transcripts, provider)
}

fn memory_log() -> HostStore {
    host_store(LogStore::open(MemoryAppendBacking::new()).unwrap())
}

async fn lines_of(transcripts: &Transcripts) -> Vec<Value> {
    let log = transcripts.lock().unwrap()["turns/c"].clone();
    read_log(&log).await.unwrap()
}

/// A field of a line.
fn field(line: &Value, at: &str) -> Option<Value> {
    line.get(&Path::parse(at).unwrap()).cloned()
}

fn op_of(line: &Value) -> String {
    match field(line, "op") {
        Some(Value::String(op)) => op,
        _ => String::new(),
    }
}

/// The `woke` of every turn line, in order.
async fn wokes(transcripts: &Transcripts) -> Vec<Value> {
    let lines = lines_of(transcripts).await;
    operations(&lines)
        .unwrap()
        .filter(|(_, line)| op_of(line) == "turn")
        .map(|(_, line)| field(&line, "woke").unwrap())
        .collect()
}

/// The wake that a turn line's `woke` names, alone.
fn woken_by(woke: &Value) -> Option<&'static str> {
    if field(woke, "reason") != Some(Value::from("wake")) {
        return None;
    }
    let on = |key: &str| field(woke, key) == Some(Value::Bool(true));
    let watches = field(woke, "watches").unwrap_or(Value::Null);
    match (on("mailbox"), on("deadline"), watches) {
        (true, false, Value::Array(w)) if w.is_empty() => Some("mailbox"),
        (false, true, Value::Array(w)) if w.is_empty() => Some("deadline"),
        (false, false, Value::Array(w)) if w == vec![Value::from("tty")] => Some("watch"),
        _ => Some("several"),
    }
}

/// Spec 16 test 3: each wake kind alone resumes an idle Block, and
/// `iso/turn/woke` names it (the turn line records what it answered).
#[tokio::test(flavor = "multi_thread")]
async fn idle_wakes_on_mailbox_deadline_and_watch() {
    for kind in ["mailbox", "deadline", "watch"] {
        let (transcripts, provider) = shared_transcripts();
        let dir = tempfile::tempdir().unwrap();
        let stdio = ScriptedStdio::interactive();
        let runtime = runtime_with(
            config().with_transcripts(TranscriptMode::Record(provider)),
            stdio.clone(),
        );
        // Idle at 5000; only the deadline run has a short one.
        let span = if kind == "deadline" { "10" } else { "60000" };
        let assembly = instantiate(&runtime, dir.path(), &counter_wat(), &["6000", span]);
        // The turn ending at 5000 returned idle: what comes now wakes it.
        // (The deadline run's 10 ms idle needs nothing, and is soon past.)
        if kind != "deadline" {
            stamp_reaches(&assembly.public_cell(), 5000).await;
        }
        match kind {
            "mailbox" => {
                // The request wakes it; the turn it begins serves it, and
                // what it read at `iso/turn/woke` names the mailbox.
                let woke = tokio::time::timeout(HANG_GUARD, assembly.read(path!("woke")))
                    .await
                    .expect("the request woke the block")
                    .unwrap()
                    .unwrap();
                assert_eq!(woken_by(&woke), Some("mailbox"), "{woke:?}");
            }
            "watch" => stdio.push("x"),
            _ => {}
        }
        let cell = finish(assembly).await;
        assert_eq!(
            cell.state(),
            BlockState::Stopped,
            "{kind}: {:?}",
            cell.last_error()
        );
        let woken: Vec<_> = wokes(&transcripts)
            .await
            .iter()
            .filter_map(woken_by)
            .collect();
        assert_eq!(woken, [kind], "{kind}");
    }
}

/// A turn-driven guest that, for `turns` turns, spends one unit, reads
/// `iso/self/id`, spends another, and returns idle; its first turn writes
/// a wake set whose deadline has passed, so every idle turn is woken at
/// once by it. Then it returns 2. With `trap`, its second turn traps after
/// its read instead.
fn idler(turns: u32, trap: bool) -> String {
    let trap = if trap {
        "(if (i64.eq (global.get $stamp) (i64.const 4)) (then (unreachable)))"
    } else {
        ""
    };
    format!(
        r#"(module
  (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
  (import "structfs" "write" (func $write (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (global $stamp (export "turn_stamp") (mut i64) (i64.const 0))
  (func (export "block_alloc") (param i32) (result i32) (i32.const 65536))
  (data (i32.const 1024) "iso/self/id")                ;; 11
  (data (i32.const 1040) "iso/turn/wake")              ;; 13
  (data (i32.const 1056) "{{\22deadline\22:{{\22monotonic_ns\22:0}}}}") ;; 31
  (data (i32.const 1100) "{{\22turn\22:{{\22unit\22:\22ticks\22,\22quantum\22:7}}}}") ;; 37
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1100))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 37))
    (i32.const 0))
  (func (export "turn") (param i64) (result i32)
    (if (i64.eqz (global.get $stamp))
      (then (drop (call $write (i32.const 1040) (i32.const 13) (i32.const 1056) (i32.const 31)
        (i32.const 16)))))
    (global.set $stamp (i64.add (global.get $stamp) (i64.const 1)))
    (drop (call $read (i32.const 1024) (i32.const 11) (i32.const 16)))
    (global.set $stamp (i64.add (global.get $stamp) (i64.const 1)))
    {trap}
    (if (result i32) (i64.ge_u (global.get $stamp) (i64.const {limit}))
      (then (i32.const 2)) (else (i32.const 1)))))"#,
        limit = 2 * u64::from(turns),
    )
}

/// Spec 16 test 5: every turn has a turn line before its operations and a
/// turned line after; a turn that traps has a turn line and replays to the
/// same trap; 1000 identical idle turns record as one repeat line whose
/// stamp progression expands exactly; and each recording replays.
#[tokio::test(flavor = "multi_thread")]
async fn turn_lines_record_budget_before_and_result_after() {
    // The counter: turn lines bracket every turn's operations.
    let (transcripts, provider) = shared_transcripts();
    let dir = tempfile::tempdir().unwrap();
    let record = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let cell = finish(instantiate(&record, dir.path(), &counter_wat(), &["7000"])).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    let lines = lines_of(&transcripts).await;
    let ops: Vec<Value> = operations(&lines).unwrap().map(|(_, line)| line).collect();
    let mut open = false;
    let mut turns = 0;
    for line in &ops {
        match op_of(line).as_str() {
            "turn" => {
                assert!(!open, "a turn line inside a turn");
                assert_eq!(field(line, "budget"), Some(Value::Integer(1000)));
                open = true;
                turns += 1;
            }
            "turned" => {
                assert!(open, "a turned line outside a turn");
                assert!(field(line, "stamp").is_some(), "{line:?}");
                open = false;
            }
            _ => assert!(open, "an operation outside a turn: {line:?}"),
        }
    }
    assert!(!open);
    assert_eq!(turns, 7);
    assert_eq!(
        field(&ops[0], "woke"),
        Some(Value::Map(BTreeMap::from([(
            "reason".to_string(),
            Value::from("start")
        )])))
    );
    // Its operations carry stamps: the first random draw, at tick 1000.
    let draw = ops
        .iter()
        .find(|line| field(line, "path") == Some(Value::from("iso/random/int")))
        .unwrap();
    assert_eq!(field(draw, "stamp"), Some(Value::Integer(1000)));
    let replay = runtime_with(
        config().with_transcripts(TranscriptMode::Replay(provider)),
        ScriptedStdio::interactive(),
    );
    let cell = finish(instantiate(&replay, dir.path(), &counter_wat(), &["7000"])).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());

    // A turn that traps: its turn line is there, no turned line, and the
    // replay reaches the same trap.
    let (transcripts, provider) = shared_transcripts();
    let record = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let cell = finish(instantiate(&record, dir.path(), &idler(5, true), &[])).await;
    assert_eq!(cell.state(), BlockState::Failed);
    let trapped = cell.last_error().unwrap();
    assert!(trapped.contains("unreachable"), "{trapped}");
    let lines = lines_of(&transcripts).await;
    let kinds: Vec<String> = lines.iter().map(op_of).collect();
    assert_eq!(
        kinds,
        ["turn", "write", "read", "turned", "turn", "read"],
        "{lines:?}"
    );
    assert_eq!(field(&lines[4], "budget"), Some(Value::Integer(7)));
    let replay = runtime_with(
        config().with_transcripts(TranscriptMode::Replay(provider)),
        ScriptedStdio::interactive(),
    );
    let cell = finish(instantiate(&replay, dir.path(), &idler(5, true), &[])).await;
    assert_eq!(cell.state(), BlockState::Failed);
    let replayed = cell.last_error().unwrap();
    assert!(replayed.contains("unreachable"), "{replayed}");
    assert!(!replayed.contains("diverged"), "{replayed}");

    // 1000 identical idle turns: one repeat line, its stamps a
    // progression that expands to exactly what each operation carried.
    let (transcripts, provider) = shared_transcripts();
    let record = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let cell = finish(instantiate(&record, dir.path(), &idler(1002, false), &[])).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    let lines = lines_of(&transcripts).await;
    let repeats: Vec<&Value> = lines.iter().filter(|l| is_repeat_record(l)).collect();
    assert_eq!(repeats.len(), 1, "{lines:?}");
    assert_eq!(field(repeats[0], "period"), Some(Value::Integer(3)));
    assert_eq!(field(repeats[0], "stamp/step"), Some(Value::Integer(1)));
    assert!(lines.len() < 20, "{} lines", lines.len());
    let expanded: Vec<Value> = operations(&lines).unwrap().map(|(_, line)| line).collect();
    // The first turn also writes the wake set.
    assert_eq!(expanded.len(), 3 * 1002 + 1);
    assert_eq!(op_of(&expanded[1]), "write");
    for (turn, ops) in expanded[4..].chunks(3).enumerate() {
        let turn = turn as i64 + 1;
        assert_eq!(op_of(&ops[0]), "turn");
        assert_eq!(field(&ops[0], "stamp"), None);
        assert_eq!(field(&ops[1], "stamp"), Some(Value::Integer(2 * turn + 1)));
        assert_eq!(field(&ops[2], "stamp"), Some(Value::Integer(2 * turn + 2)));
        assert_eq!(
            field(&ops[2], "result"),
            Some(Value::Integer(if turn == 1001 { 2 } else { 1 }))
        );
    }
    let replay = runtime_with(
        config().with_transcripts(TranscriptMode::Replay(provider)),
        ScriptedStdio::interactive(),
    );
    let cell = finish(instantiate(&replay, dir.path(), &idler(1002, false), &[])).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
}

/// Replay `lines` (with one edited) against the counter.
async fn replay_edited(lines: Vec<Value>, args: &[&str]) -> BlockView {
    let log = memory_log();
    for line in lines {
        log.write(&path!("append"), Record::parsed(line))
            .await
            .unwrap();
    }
    let provider: Arc<TranscriptProvider> = Arc::new(move |_: &str| Ok(log.clone()));
    let dir = tempfile::tempdir().unwrap();
    let replay = runtime_with(
        config().with_transcripts(TranscriptMode::Replay(provider)),
        ScriptedStdio::interactive(),
    );
    finish(instantiate(&replay, dir.path(), &counter_wat(), args)).await
}

/// `line` with `key` set to `value`.
fn edited(line: &Value, key: &str, value: Value) -> Value {
    let mut line = line.clone();
    if let Value::Map(map) = &mut line {
        map.insert(key.to_string(), value);
    }
    line
}

/// Spec 16 test 15: a transcript with one stamp edited diverges at that
/// entry; so does one with a turned line's result edited.
#[tokio::test(flavor = "multi_thread")]
async fn a_changed_stamp_diverges() {
    let (transcripts, provider) = shared_transcripts();
    let dir = tempfile::tempdir().unwrap();
    let record = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider)),
        ScriptedStdio::interactive(),
    );
    let cell = finish(instantiate(&record, dir.path(), &counter_wat(), &["3000"])).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    let lines = lines_of(&transcripts).await;

    let draw = lines
        .iter()
        .position(|line| field(line, "path") == Some(Value::from("iso/random/int")))
        .unwrap();
    let mut stamped = lines.clone();
    stamped[draw] = edited(&lines[draw], "stamp", Value::Integer(1001));
    let cell = replay_edited(stamped, &["3000"]).await;
    assert_eq!(cell.state(), BlockState::Failed);
    let error = cell.last_error().unwrap();
    assert!(
        error.contains(&format!("diverged at entry {draw}")),
        "{error}"
    );
    // Rendered as a run-driven block's divergence is.
    assert!(
        error.starts_with("store error: conflict: replay diverged"),
        "{error}"
    );
    assert!(
        error.contains("stamp 1000") && error.contains("stamp 1001"),
        "{error}"
    );

    let turned = lines
        .iter()
        .position(|line| op_of(line) == "turned")
        .unwrap();
    let mut changed = lines.clone();
    changed[turned] = edited(&lines[turned], "result", Value::Integer(1));
    let cell = replay_edited(changed, &["3000"]).await;
    assert_eq!(cell.state(), BlockState::Failed);
    let error = cell.last_error().unwrap();
    assert!(
        error.contains(&format!("diverged at entry {turned}")),
        "{error}"
    );
    assert!(error.contains("returned"), "{error}");

    // A turned line's stamp is checked as an entry's is.
    let mut restamped = lines.clone();
    restamped[turned] = edited(&lines[turned], "stamp", Value::Integer(999));
    let cell = replay_edited(restamped, &["3000"]).await;
    assert_eq!(cell.state(), BlockState::Failed);
    let error = cell.last_error().unwrap();
    assert!(
        error.contains(&format!("diverged at entry {turned}")),
        "{error}"
    );
    assert!(error.contains("stamp 999"), "{error}");

    // Unedited, it replays.
    let cell = replay_edited(lines, &["3000"]).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
}

/// Spec 16 test 14: replaying a `turn-counter/1` transcript with an
/// artifact declaring `turn-counter/2` (or no key) fails before the Block
/// starts, with the typed error, and the Block answers no operation.
#[tokio::test(flavor = "multi_thread")]
async fn a_mismatched_replay_key_is_refused_before_start() {
    let (transcripts, provider) = shared_transcripts();
    let dir = tempfile::tempdir().unwrap();
    let record = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let cell = finish(instantiate(&record, dir.path(), &counter_wat(), &["1500"])).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    // The compat record opens the transcript.
    let lines = lines_of(&transcripts).await;
    assert_eq!(op_of(&lines[0]), "compat");
    assert_eq!(
        field(&lines[0], "replay_key"),
        Some(Value::from("turn-counter/1"))
    );

    for (artifact, declared) in [
        (
            counter_wat().replace("turn-counter/1", "turn-counter/2"),
            "turn-counter/2",
        ),
        // Same length, no `replay_key` field: a key on one side only.
        (counter_wat().replace("replay_key", "replay_kez"), "none"),
    ] {
        let session = memory_log();
        let replay = runtime_with(
            config()
                .with_transcripts(TranscriptMode::Replay(provider.clone()))
                .with_session_log(session.clone()),
            ScriptedStdio::interactive(),
        );
        let cell = finish(instantiate(&replay, dir.path(), &artifact, &["1500"])).await;
        assert_eq!(cell.state(), BlockState::Failed);
        let error = cell.last_error().unwrap();
        assert_eq!(
            error,
            format!(
                "conflict: replay key mismatch: recorded `turn-counter/1`, artifact declares \
                 `{declared}`"
            )
        );
        assert!(read_log(&session).await.unwrap().is_empty());
        // Typed, for a host to match on.
        let failure = cell.last_failure().expect("a typed failure");
        match &*failure {
            featherweight_runtime::RuntimeError::ReplayKeyMismatch {
                recorded,
                declared: artifact,
            } => {
                assert_eq!(recorded.as_deref(), Some("turn-counter/1"));
                assert_eq!(
                    artifact.as_deref(),
                    (declared != "none").then_some(declared)
                );
            }
            other => panic!("not a replay key mismatch: {other}"),
        }
    }

    // The key matches: the replay runs.
    let replay = runtime_with(
        config().with_transcripts(TranscriptMode::Replay(provider)),
        ScriptedStdio::interactive(),
    );
    let cell = finish(instantiate(&replay, dir.path(), &counter_wat(), &["1500"])).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
}

/// The typed error the refusal is made of.
#[test]
fn replay_key_mismatches_are_typed() {
    let error = featherweight_runtime::RuntimeError::ReplayKeyMismatch {
        recorded: None,
        declared: Some("k".into()),
    };
    assert_eq!(
        error.to_string(),
        "conflict: replay key mismatch: recorded `none`, artifact declares `k`"
    );
}

/// Seek the recorded counter to `stamp`, pausing there.
fn seek_runtime(provider: &Arc<TranscriptProvider>, stamp: u64, pause: bool) -> Runtime {
    runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 7 })
            .with_transcripts(TranscriptMode::SeekStamp {
                unit: None,
                provider: provider.clone(),
                target: "turns/c".to_string(),
                stamp,
                pause,
                to: Arc::new(|_: &str| None),
            }),
        ScriptedStdio::interactive(),
    )
}

/// Spec 16 test 13: for twelve stamps — 0, on turn boundaries, inside
/// turns, at an idle phase, and the last stamp — a pausing seek holds the
/// Block with its `turn_stamp` at the stamp, after exactly the turns a
/// straight run takes to its first boundary there (the turn that crosses
/// the stamp split). Released, it runs on live (seeded sources
/// fast-forwarded) to the recorded end.
///
/// These seeks run outside a management store, so the held state is read
/// from the driver's counters (`stamp`, `turns`) rather than observed in
/// memory; split invariance (test 1) is what makes the split turn's state
/// the straight run's.
#[tokio::test(flavor = "multi_thread")]
async fn seek_to_a_unit_lands_exactly() {
    let (_transcripts, provider) = shared_transcripts();
    let dir = tempfile::tempdir().unwrap();
    let record = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 7 })
            .with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let cell = finish(instantiate(&record, dir.path(), &counter_wat(), &["12000"])).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());

    // (stamp, the turns a straight run takes to its first boundary there)
    for (stamp, turns) in [
        (0u64, 0u64),
        (1000, 1),
        (3000, 3),
        (1234, 2),
        (2950, 3),
        (4999, 5),
        // The idle phase: the 5th turn returns idle at 5000.
        (5000, 5),
        (5001, 6),
        (7777, 8),
        (10000, 10),
        (11500, 12),
        // The last stamp: the run finishes there.
        (12000, 12),
    ] {
        let seek = seek_runtime(&provider, stamp, true);
        let (mut mgmt, assembly, handle) =
            instantiate_managed(&seek, dir.path(), &counter_wat(), &["12000"]).await;
        let cell = assembly.public_cell();
        let held = |cell: &BlockView| {
            let usage = cell.usage();
            (
                usage.counters.get("stamp").map_or(0, |c| c.value),
                usage.counters.get("turns").map_or(0, |c| c.value),
            )
        };
        tokio::time::timeout(HANG_GUARD, async {
            while held(&cell) != (stamp, turns) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("stamp {stamp}: reached {:?}", held(&cell)));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(held(&cell), (stamp, turns), "stamp {stamp}: not held");
        assert_eq!(cell.state(), BlockState::Running, "stamp {stamp}");
        // Released (`paused false`), it hands off and runs on live.
        unpause(&mut mgmt, &handle).await;
        let cell = finish(assembly).await;
        assert_eq!(
            cell.state(),
            BlockState::Stopped,
            "stamp {stamp}: {:?}",
            cell.last_error()
        );
        assert_eq!(held(&cell).0, 12000, "stamp {stamp}");
    }

    // Shut down at its landing instead, a held seek runs nothing more: it
    // ends there (spec 16, *Holds*).
    let seek = seek_runtime(&provider, 3000, true);
    let assembly = instantiate(&seek, dir.path(), &counter_wat(), &["12000"]);
    let cell = assembly.public_cell();
    stamp_reaches(&cell, 3000).await;
    assert!(assembly.shutdown(Duration::from_secs(10)).await.complete());
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    assert_eq!(cell.usage().counters["stamp"].value, 3000);

    // A stamp the recorded run never reaches refuses the seek.
    let seek = seek_runtime(&provider, 12001, false);
    let cell = finish(instantiate(&seek, dir.path(), &counter_wat(), &["12000"])).await;
    assert_eq!(cell.state(), BlockState::Failed);
    let error = cell.last_error().unwrap();
    assert!(error.contains("cannot seek to stamp 12001"), "{error}");
    assert!(
        matches!(
            cell.last_failure().as_deref(),
            Some(featherweight_runtime::RuntimeError::Store(
                Error::Conflict { .. }
            ))
        ),
        "{:?}",
        cell.last_failure()
    );
}

/// Spec 16, *Declared metering*: a run's fuel limit is each turn's
/// backstop, refilled per turn, while the meter counts the whole run; a
/// turn that exhausts it traps `resource_limit`.
#[tokio::test(flavor = "multi_thread")]
async fn fuel_is_a_per_turn_backstop() {
    let dir = tempfile::tempdir().unwrap();
    // Above any one turn's cost, below the run's.
    let backstop = 200_000;
    let runtime = runtime_with(
        config().with_metering(featherweight_runtime::Metering::with_fuel(backstop)),
        ScriptedStdio::interactive(),
    );
    let cell = finish(instantiate(
        &runtime,
        dir.path(),
        &counter_wat(),
        &["12000"],
    ))
    .await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    let consumed = cell.usage().wasm_fuel_consumed.unwrap();
    assert!(consumed > backstop, "{consumed} counts the whole run");
    // Reported as what it is: a per-turn grant, not a limit the run's
    // consumption exceeded.
    assert_eq!(cell.usage().wasm_fuel_turn_backstop, Some(backstop));
    assert_eq!(cell.usage().wasm_fuel_limit, None);

    // A turn of 1000 ticks costs more than 20,000 fuel (instantiating
    // does not).
    let runtime = runtime_with(
        config().with_metering(featherweight_runtime::Metering::with_fuel(20_000)),
        ScriptedStdio::interactive(),
    );
    let cell = finish(instantiate(
        &runtime,
        dir.path(),
        &counter_wat(),
        &["12000"],
    ))
    .await;
    assert_eq!(cell.state(), BlockState::Failed);
    let error = cell.last_error().unwrap();
    assert!(error.contains("the turn exceeded its backstop"), "{error}");
}

// === Seeks that continue ===

/// The counter with its manifest's quantum set to `quantum` (four digits,
/// so the manifest keeps its length).
fn counter_with_quantum(quantum: u64) -> String {
    assert!((1000..=9999).contains(&quantum));
    counter_wat().replace("quantum\\22:1000", &format!("quantum\\22:{quantum}"))
}

/// A small deterministic generator for the randomized cases.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % n
    }
}

/// A seeded recording of the counter: its transcript lines and session
/// log.
async fn record_seeded(
    dir: &std::path::Path,
    quantum: u64,
    seed: u64,
    limit: u64,
) -> (Vec<Value>, Vec<Value>, Arc<TranscriptProvider>) {
    let (transcripts, provider) = shared_transcripts();
    let session = memory_log();
    let record = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed })
            .with_transcripts(TranscriptMode::Record(provider.clone()))
            .with_session_log(session.clone()),
        ScriptedStdio::interactive(),
    );
    let wat = counter_with_quantum(quantum);
    let cell = finish(instantiate(&record, dir, &wat, &[&limit.to_string()])).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    (
        lines_of(&transcripts).await,
        read_log(&session).await.unwrap(),
        provider,
    )
}

/// A session log's witnesses as `(op, path, outcome)`, turn witnesses
/// included or not.
fn projection(entries: &[Value], turns: bool) -> Vec<String> {
    entries
        .iter()
        .filter(|e| turns || field(e, "path") != Some(Value::from("iso/turn")))
        .map(|e| {
            format!(
                "{:?} {:?} {:?}",
                field(e, "op"),
                field(e, "path"),
                field(e, "outcome")
            )
        })
        .collect()
}

/// Spec 16, *Seek to a unit*: seek to random stamps without pausing and
/// run on. The replayed prefix is exactly `unit_horizon` operations, the
/// operations equal the recording's, and the remainder of a split turn
/// keeps `b − (N − s)` as its budget, so every turn boundary after the
/// landing is the recording's.
#[tokio::test(flavor = "multi_thread")]
async fn a_split_landing_keeps_the_recorded_turn_boundaries() {
    let mut rng = Lcg(0xfeed);
    for round in 0..3 {
        let quantum = 1000 + rng.next(9000);
        let seed = rng.next(1 << 20);
        let limit = 6000 + rng.next(9000);
        let dir = tempfile::tempdir().unwrap();
        let (lines, recorded, provider) = record_seeded(dir.path(), quantum, seed, limit).await;
        for _ in 0..5 {
            let stamp = rng.next(limit + 1);
            let session = memory_log();
            let seek = runtime_with(
                config()
                    .with_determinism(Determinism::Seeded { seed })
                    .with_transcripts(TranscriptMode::SeekStamp {
                        unit: None,
                        provider: provider.clone(),
                        target: "turns/c".into(),
                        stamp,
                        pause: false,
                        to: Arc::new(|_: &str| None),
                    })
                    .with_session_log(session.clone()),
                ScriptedStdio::interactive(),
            );
            let wat = counter_with_quantum(quantum);
            let cell = finish(instantiate(&seek, dir.path(), &wat, &[&limit.to_string()])).await;
            let case = format!("round {round}, quantum {quantum}, stamp {stamp}");
            assert_eq!(
                cell.state(),
                BlockState::Stopped,
                "{case}: {:?}",
                cell.last_error()
            );
            assert_eq!(cell.usage().counters["stamp"].value, limit, "{case}");
            let seeked = read_log(&session).await.unwrap();
            let replayed = seeked
                .iter()
                .filter(|e| field(e, "entry").is_some())
                .count() as u64;
            let horizon = featherweight_runtime::transcript::unit_horizon(&lines, stamp).unwrap();
            assert_eq!(replayed, horizon, "{case}");
            assert_eq!(
                projection(&recorded, false),
                projection(&seeked, false),
                "{case}"
            );
            // After the landing: the recording's turns, but for the turn
            // line the live remainder of a split turn begins with.
            let h = horizon as usize;
            let mut after = projection(&seeked[h..], true);
            let recorded_after = projection(&recorded[h..], true);
            if after.len() == recorded_after.len() + 1 {
                after.remove(0);
            }
            assert_eq!(
                after, recorded_after,
                "{case}: turn boundaries after the landing"
            );
        }
    }
}

/// Record a counter that stops at its breakpoint at 11000 and is released
/// (`turn {"resume": true}`) to run to its end: its transcript lines.
async fn record_a_stop(dir: &std::path::Path) -> (Transcripts, Arc<TranscriptProvider>) {
    let (transcripts, provider) = shared_transcripts();
    let record = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let (mut mgmt, assembly, handle) =
        instantiate_managed(&record, dir, &counter_wat(), &["12000"]).await;
    let at = Value::Map(BTreeMap::from([("at".to_string(), Value::Integer(11000))]));
    tokio::time::timeout(HANG_GUARD, assembly.write(path!("break"), at))
        .await
        .unwrap()
        .unwrap();
    let cell = assembly.public_cell();
    stamp_reaches(&cell, 11000).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(cell.state(), BlockState::Running, "held at the breakpoint");
    resume_block(&mut mgmt, &handle, "turns/c").await;
    let cell = finish(assembly).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    (transcripts, provider)
}

/// Wait until the Block's `stamp` counter reads `stamp`.
async fn stamp_reaches(cell: &BlockView, stamp: u64) {
    tokio::time::timeout(HANG_GUARD, async {
        while cell.usage().counters.get("stamp").map_or(0, |c| c.value) != stamp {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the stamp never reached {stamp}"));
}

/// Wait until `ready` holds, polling.
async fn until(ready: impl Fn() -> bool) {
    tokio::time::timeout(HANG_GUARD, async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("never ready");
}

/// Spec 16, *The export*: a stopped Block gets no ordinary turns until its
/// stop hold is released. A seek that goes live just after a replayed
/// `stopped` turn — by operation count, or landing at the stop's stamp —
/// keeps the hold until it is released (`turn {"resume": true}`).
#[tokio::test(flavor = "multi_thread")]
async fn a_seek_past_a_stop_keeps_the_stop_hold() {
    let dir = tempfile::tempdir().unwrap();
    let (transcripts, provider) = record_a_stop(dir.path()).await;
    let lines = lines_of(&transcripts).await;
    let ops: Vec<Value> = operations(&lines).unwrap().map(|(_, line)| line).collect();
    let stopped = ops
        .iter()
        .position(|l| op_of(l) == "turned" && field(l, "result") == Some(Value::Integer(3)))
        .expect("a stopped turn");
    let horizon = stopped as u64 + 1;

    let seeks = [
        TranscriptMode::Seek {
            provider: provider.clone(),
            to: Arc::new(move |_: &str| Some(horizon)),
        },
        TranscriptMode::SeekStamp {
            unit: None,
            provider: provider.clone(),
            target: "turns/c".into(),
            stamp: 11000,
            pause: false,
            to: Arc::new(|_: &str| None),
        },
    ];
    for (i, mode) in seeks.into_iter().enumerate() {
        let seek = runtime_with(
            config().with_transcripts(mode),
            ScriptedStdio::interactive(),
        );
        let (mut mgmt, assembly, handle) =
            instantiate_managed(&seek, dir.path(), &counter_wat(), &["12000"]).await;
        let cell = assembly.public_cell();
        stamp_reaches(&cell, 11000).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let stamp = cell.usage().counters.get("stamp").map_or(0, |c| c.value);
        assert_eq!(
            (cell.state(), stamp),
            (BlockState::Running, 11000),
            "seek {i} ran on past the stop without a release"
        );
        // Released, it runs on to its end.
        resume_block(&mut mgmt, &handle, "turns/c").await;
        let cell = finish(assembly).await;
        assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
        assert_eq!(cell.usage().counters["stamp"].value, 12000, "seek {i}");
    }
}

/// Spec 16, *Ordinary and interleaved turns*: once a stop hold is
/// released, the next ordinary turn is a continuation — its `woke` reads
/// `budget`, not `wake`.
#[tokio::test(flavor = "multi_thread")]
async fn a_released_stop_continues_with_budget() {
    let dir = tempfile::tempdir().unwrap();
    let (transcripts, _) = record_a_stop(dir.path()).await;
    let lines = lines_of(&transcripts).await;
    let ops: Vec<Value> = operations(&lines).unwrap().map(|(_, line)| line).collect();
    let stopped = ops
        .iter()
        .position(|l| op_of(l) == "turned" && field(l, "result") == Some(Value::Integer(3)))
        .expect("a stopped turn");
    let next = &ops[stopped + 1];
    assert_eq!(op_of(next), "turn");
    assert_eq!(field(next, "woke"), Some(reason("budget")), "{next:?}");
}

// === What a turn reads ===

/// One operation of a [`prober`] turn.
enum Step<'a> {
    /// Read the path; its status is kept for the report.
    Read(&'a str),
    /// Write the JSON text to the path; its status is kept.
    Write(&'a str, &'a str),
    /// Read the path and write its answer, as is, to `iso/self/interface`.
    Keep(&'a str),
    /// Read the path and write its answer (a string) to `iso/stdio/stdout`.
    Print(&'a str),
}

/// A turn-driven guest that runs `turns` one per turn — each its steps,
/// then its result — and, in the turn that returns 2, first writes the
/// statuses it kept to `iso/stdio/stdout` as one string, a letter each
/// (`A` + 10 + status: `F` deadline_exceeded, `K` ok, `L` absent).
fn prober(turns: &[(&[Step], i32)]) -> String {
    let mut data = String::new();
    let mut at = 1024usize;
    let mut place = |text: &str| {
        let offset = at;
        let escaped = text.replace('\\', "\\5c").replace('"', "\\22");
        data.push_str(&format!("  (data (i32.const {offset}) \"{escaped}\")\n"));
        at += text.len() + 1;
        (offset, text.len())
    };
    let stdout = place("iso/stdio/stdout");
    let interface = place("iso/self/interface");
    let manifest = place(r#"{"turn":{"unit":"steps"}}"#);
    let mut code = String::new();
    for (n, (steps, result)) in turns.iter().enumerate() {
        code.push_str(&format!(
            "    (if (i32.eq (global.get $n) (i32.const {n})) (then\n"
        ));
        for step in *steps {
            match step {
                Step::Read(path) => {
                    let (p, l) = place(path);
                    code.push_str(&format!(
                        "      (call $note (call $rd (i32.const {p}) (i32.const {l})))\n"
                    ));
                }
                Step::Write(path, json) => {
                    let (p, l) = place(path);
                    let (d, dl) = place(json);
                    code.push_str(&format!(
                        "      (call $note (call $wr (i32.const {p}) (i32.const {l}) \
                         (i32.const {d}) (i32.const {dl})))\n"
                    ));
                }
                Step::Keep(path) => {
                    let (p, l) = place(path);
                    let (ip, il) = interface;
                    code.push_str(&format!(
                        "      (drop (call $rd (i32.const {p}) (i32.const {l})))\n      \
                         (memory.copy (i32.const 40000) (i32.load (i32.const 16)) \
                         (i32.load (i32.const 20)))\n      \
                         (drop (call $wr (i32.const {ip}) (i32.const {il}) (i32.const 40000) \
                         (i32.load (i32.const 20))))\n"
                    ));
                }
                Step::Print(path) => {
                    let (p, l) = place(path);
                    let (sp, sl) = stdout;
                    code.push_str(&format!(
                        "      (drop (call $rd (i32.const {p}) (i32.const {l})))\n      \
                         (drop (call $wr (i32.const {sp}) (i32.const {sl}) \
                         (i32.load (i32.const 16)) (i32.load (i32.const 20))))\n"
                    ));
                }
            }
        }
        if *result == 2 {
            let (sp, sl) = stdout;
            code.push_str(&format!(
                "      (i32.store8 (i32.add (i32.const 30001) (global.get $k)) (i32.const 34))\n      \
                 (drop (call $wr (i32.const {sp}) (i32.const {sl}) (i32.const 30000) \
                 (i32.add (global.get $k) (i32.const 2))))\n"
            ));
        }
        code.push_str(&format!(
            "      (global.set $n (i32.add (global.get $n) (i32.const 1)))\n      \
             (return (i32.const {result}))))\n"
        ));
    }
    let (mp, ml) = manifest;
    format!(
        r#"(module
  (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
  (import "structfs" "write" (func $write (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (global $n (export "n") (mut i32) (i32.const 0))
  (global $k (export "k") (mut i32) (i32.const 0))
  (global $bump (export "bump") (mut i32) (i32.const 65536))
  (data (i32.const 30000) "\22")
{data}
  (func (export "block_alloc") (param $len i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (i32.add (local.get $len) (i32.const 8))))
    (local.get $p))
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const {mp}))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const {ml}))
    (i32.const 0))
  (func $rd (param $p i32) (param $l i32) (result i32)
    (global.set $bump (i32.const 65536))
    (call $read (local.get $p) (local.get $l) (i32.const 16)))
  (func $wr (param $p i32) (param $l i32) (param $d i32) (param $dl i32) (result i32)
    (global.set $bump (i32.const 98304))
    (call $write (local.get $p) (local.get $l) (local.get $d) (local.get $dl) (i32.const 24)))
  (func $note (param $status i32)
    (i32.store8 (i32.add (i32.const 30001) (global.get $k))
      (i32.add (i32.const 75) (local.get $status)))
    (global.set $k (i32.add (global.get $k) (i32.const 1))))
  (func (export "turn") (param i64) (result i32)
{code}    (unreachable)))"#
    )
}

/// A host store with a meta lens, for reads inside a turn: `wait`
/// (blocking, `expired: deadline_exceeded`) and `slow` (blocking, the
/// default expiry) never answer; `gone` (blocking) answers absent at once,
/// as a released handle does; `now` (not blocking) answers at once.
struct Lensed {
    waited: Arc<std::sync::atomic::AtomicUsize>,
}

fn descriptor(blocking: bool, expired: Option<&str>) -> Value {
    let mut map = BTreeMap::from([
        ("readable".to_string(), Value::Bool(true)),
        ("blocking".to_string(), Value::Bool(blocking)),
        ("consuming".to_string(), Value::Bool(false)),
    ]);
    if let Some(expired) = expired {
        map.insert("expired".to_string(), Value::from(expired));
    }
    Value::Map(map)
}

impl structfs_core_store::DetachedReader for Lensed {
    fn read_detached(
        &mut self,
        from: &Path,
    ) -> structfs_core_store::DetachedFuture<Option<Record>> {
        let parts: Vec<&str> = from.iter().collect();
        let meta = |name: &str| match name {
            "wait" => Some(descriptor(true, Some("deadline_exceeded"))),
            "slow" | "gone" => Some(descriptor(true, None)),
            "now" => Some(descriptor(false, None)),
            _ => None,
        };
        let found = match parts.as_slice() {
            ["meta"] => Some(Value::Map(
                ["wait", "slow", "gone", "now"]
                    .iter()
                    .map(|name| (name.to_string(), meta(name).unwrap()))
                    .collect(),
            )),
            ["meta", name] => meta(name),
            ["wait"] | ["slow"] => {
                self.waited
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return Box::pin(std::future::pending());
            }
            ["now"] => Some(Value::from("now")),
            _ => None,
        };
        Box::pin(async move { Ok(found.map(Record::parsed)) })
    }
}

impl structfs_core_store::DetachedWriter for Lensed {
    fn write_detached(
        &mut self,
        to: &Path,
        _: Record,
    ) -> structfs_core_store::DetachedFuture<Path> {
        let to = to.clone();
        Box::pin(async move { Ok(to) })
    }
}

/// A peer that declares `wait` blocking in its own meta lens and counts
/// the `wait` reads it is sent.
struct Waiter {
    sent: Arc<std::sync::atomic::AtomicUsize>,
}

impl featherweight_runtime::NativeBlock for Waiter {
    fn run(&mut self, ns: &mut featherweight_runtime::Namespace) -> Result<(), Error> {
        let sent = self.sent.clone();
        featherweight_runtime::native::serve_only_requests(ns, |_ns, request| {
            let parts: Vec<&str> = request.path.iter().collect();
            match parts.as_slice() {
                ["meta"] => featherweight_runtime::protocol::ok_value(Value::Map(BTreeMap::from(
                    [("wait".to_string(), descriptor(true, None))],
                ))),
                ["meta", "wait"] => {
                    featherweight_runtime::protocol::ok_value(descriptor(true, None))
                }
                ["wait"] => {
                    sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    featherweight_runtime::protocol::ok_value(Value::Bool(true))
                }
                _ => featherweight_runtime::protocol::ok_absent(),
            }
        })
    }
}

/// An assembly of a prober `c` with the lensed host store at
/// `services/host` and a `Waiter` peer at `services/peer`.
struct Probed {
    runtime: Runtime,
    imports: HashMap<String, HostStore>,
    waited: Arc<std::sync::atomic::AtomicUsize>,
    sent: Arc<std::sync::atomic::AtomicUsize>,
}

fn probed(config: RuntimeConfig, stdio: ScriptedStdio) -> Probed {
    let waited = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut config = config;
    let counted = sent.clone();
    config.register_builtin(
        "waiter",
        Arc::new(move || {
            Box::new(Waiter {
                sent: counted.clone(),
            }) as Box<dyn featherweight_runtime::NativeBlock>
        }),
    );
    let host = featherweight_runtime::async_host_store(Lensed {
        waited: waited.clone(),
    })
    .with_meta_lens();
    Probed {
        runtime: runtime_with(config, stdio),
        imports: HashMap::from([("host".to_string(), host)]),
        waited,
        sent,
    }
}

fn instantiate_probed(
    probed: &Probed,
    dir: &std::path::Path,
    wat: &str,
    wired: bool,
) -> Arc<AssemblyInstance> {
    std::fs::write(dir.join("c.wasm"), wat::parse_str(wat).unwrap()).unwrap();
    let def = if wired {
        serde_json::json!({
            "assembly": "turns",
            "blocks": {"c": "c.wasm", "peer": "builtin:waiter"},
            "public": "c",
            "imports": {"host": "a lensed host store"},
            "wiring": ["c:/services/host -> $host", "c:/services/peer -> peer"],
        })
    } else {
        serde_json::json!({"assembly": "turns", "blocks": {"c": "c.wasm"}, "public": "c"})
    };
    let def = AssemblyDef::from_str(&def.to_string()).unwrap();
    let imports = if wired {
        probed.imports.clone()
    } else {
        HashMap::new()
    };
    probed.runtime.instantiate(&def, imports, dir).unwrap()
}

/// Spec 16, *A turn never waits on a declared wait*: inside a turn a host
/// store's declared-blocking read is tried once and answers its
/// descriptor's `expired` answer (`deadline_exceeded` for `wait`, absent
/// by default for `slow`); a peer's declared-blocking read is not sent and
/// answers absent; a non-blocking read is an ordinary call.
#[tokio::test(flavor = "multi_thread")]
async fn blocking_wired_reads_answer_their_expired_answer_in_a_turn() {
    let dir = tempfile::tempdir().unwrap();
    let stdio = ScriptedStdio::interactive();
    let probed = probed(config(), stdio.clone());
    let wat = prober(&[(
        &[
            Step::Read("services/host/wait"),
            Step::Read("services/host/slow"),
            Step::Read("services/peer/wait"),
            Step::Read("services/host/now"),
        ],
        2,
    )]);
    // The host's `wait` and `slow` never answer: a turn that waited on
    // either would never finish (`finish` reports it), so finishing at all
    // is the proof, with no wall-clock bound to miss on a loaded machine.
    let cell = finish(instantiate_probed(&probed, dir.path(), &wat, true)).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    // deadline_exceeded (-5), absent, absent, ok.
    assert_eq!(stdio.output(), "FLLK");
    // Each host wait was tried once; the peer was sent no `wait`.
    assert_eq!(probed.waited.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(probed.sent.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// Standard streams with no console: every `read_line` is counted.
struct LineCounter {
    reads: Arc<std::sync::atomic::AtomicUsize>,
    out: Arc<Mutex<String>>,
}

impl Stdio for LineCounter {
    fn read_line(&self) -> Option<String> {
        self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Some("a line".into())
    }

    fn write_out(&self, text: &str) {
        self.out.lock().unwrap().push_str(text);
    }

    fn write_err(&self, _: &str) {}
}

/// Spec 16 (pinned reading 5): without a console, `iso/stdio/stdin`
/// cannot be tried without taking a line, so inside a turn it answers
/// absent and no line is read (none is lost).
#[tokio::test(flavor = "multi_thread")]
async fn stdin_without_a_console_answers_absent_in_a_turn() {
    let dir = tempfile::tempdir().unwrap();
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let out = Arc::new(Mutex::new(String::new()));
    let stdio = LineCounter {
        reads: reads.clone(),
        out: out.clone(),
    };
    let shared: Arc<dyn Stdio> = Arc::new(stdio);
    let runtime =
        Runtime::new(config().with_stdio_provider(Arc::new(move |_: &str| Some(shared.clone()))));
    let wat = prober(&[(&[Step::Read("iso/stdio/stdin")], 2)]);
    let cell = finish(instantiate(&runtime, dir.path(), &wat, &[])).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    assert_eq!(out.lock().unwrap().as_str(), "L");
    // Give a stray blocking read time to show.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// Spec 16 (pinned reading 7): a wake-set watch whose wait fails, or whose
/// target the live namespace refuses when the Block goes idle, counts as
/// fired: `woke` lists its tag, and the Block is not left asleep.
#[tokio::test(flavor = "multi_thread")]
async fn failed_and_refused_wake_watches_count_as_fired() {
    let wake = r#"{"watches":[{"path":"services/host/gone","tag":"g"}]}"#;
    let wat = prober(&[
        (&[Step::Write("iso/turn/wake", wake)], 1),
        (&[Step::Keep("iso/turn/woke")], 2),
    ]);
    let woken_by_g = |cell: &BlockView| {
        let woke = cell.interface().expect("the second turn kept its woke");
        assert_eq!(
            field(&woke, "reason"),
            Some(Value::from("wake")),
            "{woke:?}"
        );
        assert_eq!(
            field(&woke, "watches"),
            Some(Value::Array(vec![Value::from("g")])),
            "{woke:?}"
        );
    };

    // Live: `gone` answers absent, so the watch's wait fails at once.
    let dir = tempfile::tempdir().unwrap();
    let (_transcripts, provider) = shared_transcripts();
    let probe = probed(
        config().with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let cell = finish(instantiate_probed(&probe, dir.path(), &wat, true)).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    woken_by_g(&cell);

    // A seek that goes live at the idle boundary, in an assembly that no
    // longer wires `services/host`: the wake set the prefix wrote names a
    // target the live namespace refuses.
    let probe = probed(
        config().with_transcripts(TranscriptMode::Seek {
            provider,
            // The first turn: its turn line, the wake-set write, its turned
            // line.
            to: Arc::new(|_: &str| Some(3)),
        }),
        ScriptedStdio::interactive(),
    );
    let cell = finish(instantiate_probed(&probe, dir.path(), &wat, false)).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    woken_by_g(&cell);
}

/// A quantum-1 guest that echoes every `iso/random/int` it draws to
/// standard output, one per turn, for 40 turns.
const DRAWER: &str = r#"(module
  (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
  (import "structfs" "write" (func $write (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (global $stamp (export "turn_stamp") (mut i64) (i64.const 0))
  (func (export "block_alloc") (param i32) (result i32) (i32.const 65536))
  (data (i32.const 1024) "iso/random/int")    ;; 14
  (data (i32.const 1040) "iso/stdio/stdout")  ;; 16
  (data (i32.const 1100) "{\22turn\22:{\22unit\22:\22ticks\22,\22quantum\22:1}}") ;; 37
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1100))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 37))
    (i32.const 0))
  (func (export "turn") (param i64) (result i32)
    (local $n i32)
    (if (i64.ge_u (global.get $stamp) (i64.const 40)) (then (return (i32.const 2))))
    (global.set $stamp (i64.add (global.get $stamp) (i64.const 1)))
    (drop (call $read (i32.const 1024) (i32.const 14) (i32.const 16)))
    (local.set $n (i32.load (i32.const 20)))
    (i32.store8 (i32.const 4096) (i32.const 34))
    (memory.copy (i32.const 4097) (i32.load (i32.const 16)) (local.get $n))
    (i32.store8 (i32.add (i32.const 4097) (local.get $n)) (i32.const 92))
    (i32.store8 (i32.add (i32.const 4098) (local.get $n)) (i32.const 110))
    (i32.store8 (i32.add (i32.const 4099) (local.get $n)) (i32.const 34))
    (drop (call $write (i32.const 1040) (i32.const 16) (i32.const 4096)
      (i32.add (local.get $n) (i32.const 4)) (i32.const 24)))
    (i32.const 0)))"#;

/// Spec 16, *Seek to a unit* (and spec 12's seek): a landing fast-forwards
/// seeded sources past the replayed prefix, so the live continuation draws
/// exactly what the recording drew after the stamp.
#[tokio::test(flavor = "multi_thread")]
async fn a_landing_fast_forwards_seeded_sources() {
    let run = |mode: TranscriptMode| async move {
        let dir = tempfile::tempdir().unwrap();
        let stdio = ScriptedStdio::interactive();
        let runtime = runtime_with(
            config()
                .with_determinism(Determinism::Seeded { seed: 11 })
                .with_transcripts(mode),
            stdio.clone(),
        );
        let cell = finish(instantiate(&runtime, dir.path(), DRAWER, &[])).await;
        assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
        stdio.output()
    };
    let (_transcripts, provider) = shared_transcripts();
    let recorded = run(TranscriptMode::Record(provider.clone())).await;
    let draws: Vec<&str> = recorded.lines().collect();
    assert_eq!(draws.len(), 40);
    for stamp in [0u64, 1, 17, 39] {
        let out = run(TranscriptMode::SeekStamp {
            unit: None,
            provider: provider.clone(),
            target: "turns/c".into(),
            stamp,
            pause: false,
            to: Arc::new(|_: &str| None),
        })
        .await;
        let live: Vec<&str> = out.lines().collect();
        assert_eq!(live, draws[stamp as usize..], "stamp {stamp}");
    }
}

/// A counter that breaks split invariance: it drains its mailbox every
/// 100th tick only in turns of a budget of 1000 or more, so a short turn
/// skips operations a whole turn makes at the same ticks.
fn unsplittable_counter() -> String {
    let honest = "(if (i64.eqz (i64.rem_u (global.get $ticks) (i64.const 100)))\n        \
                  (then (call $drain)))";
    let wat = counter_wat();
    assert!(wat.contains(honest), "the fixture's drain moved");
    wat.replace(
        honest,
        "(if (i64.eqz (i64.rem_u (global.get $ticks) (i64.const 100)))\n        \
         (then (if (i64.ge_u (local.get $budget) (i64.const 1000)) (then (call $drain)))))",
    )
}

/// Spec 16, *Seek to a unit*: a split turn that returns at the stamp must
/// have made every recorded operation stamped at or before it. A Block
/// whose short turn skips one breaks split invariance: the seek diverges
/// at that entry, typed, instead of landing with recorded operations
/// unaccounted for.
#[tokio::test(flavor = "multi_thread")]
async fn a_split_that_skips_a_recorded_operation_diverges() {
    let dir = tempfile::tempdir().unwrap();
    let (transcripts, provider) = shared_transcripts();
    let record = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let cell = finish(instantiate(
        &record,
        dir.path(),
        &unsplittable_counter(),
        &["3000"],
    ))
    .await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    let lines = lines_of(&transcripts).await;
    // The drain the short turn will skip: stamped 1100.
    let drain = lines
        .iter()
        .position(|line| {
            field(line, "path") == Some(Value::from("iso/server/requests/pending"))
                && field(line, "stamp") == Some(Value::Integer(1100))
        })
        .unwrap();

    let seek = |stamp: u64| {
        runtime_with(
            config().with_transcripts(TranscriptMode::SeekStamp {
                unit: None,
                provider: provider.clone(),
                target: "turns/c".into(),
                stamp,
                pause: false,
                to: Arc::new(|_: &str| None),
            }),
            ScriptedStdio::interactive(),
        )
    };
    // 1150 splits the second turn (1000..2000) with a budget of 150.
    let cell = finish(instantiate(
        &seek(1150),
        dir.path(),
        &unsplittable_counter(),
        &["3000"],
    ))
    .await;
    assert_eq!(cell.state(), BlockState::Failed);
    let error = cell.last_error().unwrap();
    assert!(
        error.contains(&format!("diverged at entry {drain}")),
        "{error}"
    );
    assert!(error.contains("broke split invariance"), "{error}");
    assert!(
        matches!(
            cell.last_failure().as_deref(),
            Some(featherweight_runtime::RuntimeError::Store(
                Error::Conflict { .. }
            ))
        ),
        "{:?}",
        cell.last_failure()
    );
    // At 1050 the short turn skips nothing recorded: it lands.
    let cell = finish(instantiate(
        &seek(1050),
        dir.path(),
        &unsplittable_counter(),
        &["3000"],
    ))
    .await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
}

/// A runtime seeking `target` to stamp 10, and the definition of a
/// one-counter assembly named `assembly` (its block `c`), in `dir`.
fn seeking(target: &str, assembly: &str, dir: &std::path::Path) -> (Runtime, AssemblyDef) {
    let (_transcripts, provider) = shared_transcripts();
    let seek = runtime_with(
        config().with_transcripts(TranscriptMode::SeekStamp {
            unit: None,
            provider,
            target: target.into(),
            stamp: 10,
            pause: false,
            to: Arc::new(|_: &str| None),
        }),
        ScriptedStdio::interactive(),
    );
    std::fs::write(dir.join("c.wasm"), wat::parse_str(counter_wat()).unwrap()).unwrap();
    let def = serde_json::json!({
        "assembly": assembly,
        "blocks": {"c": {"artifact": "c.wasm", "args": ["10"]}},
        "public": "c",
    });
    (seek, AssemblyDef::from_str(&def.to_string()).unwrap())
}

/// A seek's target may name a later instance of a block (`…/c#2`, the
/// definition instantiated again, as a spawner's next spawn does): the
/// instantiations before it are not refused, whatever the count.
#[tokio::test(flavor = "multi_thread")]
async fn a_seek_target_may_name_a_later_instance() {
    for (target, assembly, instances) in [("turns/c#2", "turns", 2), ("worker/c#3", "worker", 3)] {
        let dir = tempfile::tempdir().unwrap();
        let (seek, def) = seeking(target, assembly, dir.path());
        for n in 1..=instances {
            let instance = seek.instantiate(&def, HashMap::new(), dir.path());
            assert!(instance.is_ok(), "{target}: instance {n} was refused");
            instance.unwrap().shutdown(Duration::from_secs(2)).await;
        }
    }
}

/// A seek to a unit whose target names no block of the assembly it is in
/// is refused at instantiation, before anything runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_seek_target_that_names_no_block_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (seek, def) = seeking("turns/nobody#2", "turns", dir.path());
    let Err(error) = seek.instantiate(&def, HashMap::new(), dir.path()) else {
        panic!("a seek naming no block was not refused");
    };
    assert!(
        matches!(
            error,
            featherweight_runtime::RuntimeError::Store(Error::InvalidArgument { .. })
        ),
        "{error}"
    );
    assert!(error.to_string().contains("turns/nobody"), "{error}");
}

// === Holds, steps and the management store (spec 16 stage 2a) ===

use featherweight_runtime::ManagementStore;
use structfs_core_store::{DetachedReader, DetachedWriter, PathComponent};

fn caller_wat() -> String {
    std::fs::read_to_string(fixtures_dir().join("turn-caller.wat")).unwrap()
}

/// The counter, but a zero-budget (serve) turn serves nothing.
fn counter_not_serving() -> String {
    let wat = counter_wat();
    let drain = "        (call $drain)))\n    (local.set $end";
    assert!(wat.contains(drain));
    wat.replace(
        drain,
        "        (if (i64.ne (local.get $budget) (i64.const 0)) (then (call $drain)))))\n    \
         (local.set $end",
    )
}

/// The counter, but a zero-budget (serve) turn returns 1 (idle).
fn counter_serving_idle() -> String {
    let wat = counter_wat();
    let tail = "(then (i32.store (i32.const 2604) (local.get $result))))\n    (local.get $result))";
    assert!(wat.contains(tail));
    wat.replace(
        tail,
        "(then (i32.store (i32.const 2604) (local.get $result))))\n    \
         (select (i32.const 1) (local.get $result) (i64.eqz (local.get $budget))))",
    )
}

/// A path in the management store.
fn at(text: &str) -> Path {
    Path::parse(text).unwrap()
}

async fn get(mgmt: &mut ManagementStore, text: &str) -> Option<Value> {
    mgmt.read_detached(&at(text))
        .await
        .unwrap()
        .map(|record| record.as_value().unwrap().clone())
}

async fn put(
    mgmt: &mut ManagementStore,
    text: &str,
    json: serde_json::Value,
) -> Result<Path, Error> {
    let value = structfs_serde_store::json_to_value(json).unwrap();
    tokio::time::timeout(
        HANG_GUARD,
        mgmt.write_detached(&at(text), Record::parsed(value)),
    )
    .await
    .unwrap_or_else(|_| panic!("write {text} wedged"))
}

/// The management path of block `key`'s `leaf` in instance 0.
fn block_at(key: &str, leaf: &str) -> String {
    format!(
        "instances/outstanding/0/blocks/{}/{leaf}",
        PathComponent::encode(key)
    )
}

/// Wait until block `key`'s `turn` satisfies `check`; answers it.
async fn turn_when(mgmt: &mut ManagementStore, key: &str, check: impl Fn(&Value) -> bool) -> Value {
    let path = block_at(key, "turn");
    let deadline = tokio::time::Instant::now() + HANG_GUARD;
    loop {
        let turn = get(mgmt, &path).await.expect("the block's turn");
        if check(&turn) {
            return turn;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{key}'s turn never got there: {turn:?}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn status_is(status: &str) -> impl Fn(&Value) -> bool + '_ {
    move |turn| field(turn, "status") == Some(Value::from(status))
}

fn stamp_of(turn: &Value) -> u64 {
    match field(turn, "stamp") {
        Some(Value::Unsigned(n)) => n,
        Some(Value::Integer(n)) => n as u64,
        other => panic!("no stamp: {other:?}"),
    }
}

fn turns_of(turn: &Value) -> u64 {
    match field(turn, "turns") {
        Some(Value::Unsigned(n)) => n,
        Some(Value::Integer(n)) => n as u64,
        other => panic!("no turns: {other:?}"),
    }
}

/// Spawn `blocks` (name → wat and args) as assembly `held` through `mgmt`,
/// public block `c`, with `wiring`.
async fn spawn(
    mgmt: &mut ManagementStore,
    dir: &std::path::Path,
    blocks: &[(&str, &str, &[&str])],
    wiring: &[&str],
    imports: &[&str],
) -> Path {
    let mut defs = serde_json::Map::new();
    for (name, wat, args) in blocks {
        let file = format!("{name}.wasm");
        std::fs::write(dir.join(&file), wat::parse_str(wat).unwrap()).unwrap();
        defs.insert(
            name.to_string(),
            serde_json::json!({"artifact": file, "args": args}),
        );
    }
    let imports: serde_json::Map<_, _> = imports
        .iter()
        .map(|name| (name.to_string(), serde_json::json!("an import")))
        .collect();
    let def = serde_json::json!({
        "assembly": "held",
        "blocks": defs,
        "public": "c",
        "wiring": wiring,
        "imports": imports,
    });
    put(mgmt, "instances", def).await.unwrap()
}

/// Every operation line of `key`'s transcript (repeats expanded).
async fn ops_of(transcripts: &Transcripts, key: &str) -> Vec<Value> {
    let log = transcripts.lock().unwrap()[key].clone();
    let lines = read_log(&log).await.unwrap();
    operations(&lines).unwrap().map(|(_, line)| line).collect()
}

fn reason_of(line: &Value) -> Option<Value> {
    field(line, "woke/reason")
}

/// Release the instance and wait until its public Block is terminal.
async fn release(mgmt: &mut ManagementStore) {
    put(mgmt, "instances/outstanding/0", serde_json::Value::Null)
        .await
        .unwrap();
}

/// Spec 16 test 18: a breakpoint at N returns `3`, `turn.status` reads
/// `stopped`, a `step {"budget": 1}` advances one tick (and keeps the stop
/// hold), and `{"resume": true}` releases the stop hold.
#[tokio::test(flavor = "multi_thread")]
async fn stopped_holds_and_step_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let (transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider)),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = runtime.management_store(dir.path());
    let wat = counter_wat();
    spawn(
        &mut mgmt,
        dir.path(),
        &[("c", &wat, &["100000", "600000", "3000"])],
        &[],
        &[],
    )
    .await;
    // The status is reported before the stop hold is visible (spec 16).
    let turn = turn_when(&mut mgmt, "held/c", |t| {
        status_is("stopped")(t) && field(t, "held") == Some(Value::Bool(true))
    })
    .await;
    assert_eq!(stamp_of(&turn), 3000);
    assert_eq!(field(&turn, "unit"), Some(Value::from("ticks")));
    assert_eq!(
        get(&mut mgmt, "instances/outstanding/0/paused").await,
        Some(Value::Bool(false))
    );

    // Refusals: only the runtime calls turn(0); a step takes a map.
    for bad in [
        serde_json::json!({"budget": 0}),
        serde_json::json!({"budget": -3}),
        serde_json::json!(5),
    ] {
        let error = put(&mut mgmt, &block_at("held/c", "step"), bad.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(error, Error::InvalidArgument { .. }),
            "{bad}: {error}"
        );
    }
    let error = put(
        &mut mgmt,
        "instances/outstanding/0/paused",
        serde_json::json!("yes"),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, Error::InvalidArgument { .. }), "{error}");

    // One step of one tick: answered with the turn's path.
    let answered = put(
        &mut mgmt,
        &block_at("held/c", "step"),
        serde_json::json!({"budget": 1}),
    )
    .await
    .unwrap();
    assert_eq!(answered, at(&block_at("held/c", "turn")));
    let turn = get(&mut mgmt, &block_at("held/c", "turn")).await.unwrap();
    assert_eq!(stamp_of(&turn), 3001);
    assert_eq!(field(&turn, "status"), Some(Value::from("running")));
    assert_eq!(
        field(&turn, "held"),
        Some(Value::Bool(true)),
        "the stop hold stays"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    let turn = get(&mut mgmt, &block_at("held/c", "turn")).await.unwrap();
    assert_eq!(stamp_of(&turn), 3001, "a held block got an ordinary turn");

    // Released, it runs on to its idle phase at 5000.
    put(
        &mut mgmt,
        &block_at("held/c", "turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    let turn = turn_when(&mut mgmt, "held/c", status_is("idle")).await;
    assert_eq!(stamp_of(&turn), 5000);
    assert_eq!(field(&turn, "held"), Some(Value::Bool(false)));
    assert!(field(&turn, "wake").is_some(), "{turn:?}");
    release(&mut mgmt).await;
    drop(mgmt);
    drop(runtime);

    // The step is a recorded turn: its budget, and `woke` `step`.
    let ops = ops_of(&transcripts, "held/c").await;
    let steps: Vec<&Value> = ops
        .iter()
        .filter(|l| op_of(l) == "turn" && reason_of(l) == Some(Value::from("step")))
        .collect();
    assert_eq!(steps.len(), 1, "{steps:?}");
    assert_eq!(field(steps[0], "budget"), Some(Value::Integer(1)));
}

/// Spec 16, *Controlling turns* (zaqaru's prototype rerun, R2): a Block
/// spawned `start: "held"` reads `created`, and a step of it runs its
/// first turn under the step's budget, its `woke` `start` (the turn that
/// follows instantiation, however it is driven). Steps go on from there,
/// and the release runs it to its end.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_of_a_held_spawn_runs_its_first_turn() {
    let dir = tempfile::tempdir().unwrap();
    let (transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 1 })
            .with_transcripts(TranscriptMode::Record(provider)),
        ScriptedStdio::interactive(),
    );
    std::fs::write(
        dir.path().join("c.wasm"),
        wat::parse_str(counter_wat()).unwrap(),
    )
    .unwrap();
    let definition = serde_json::json!({
        "assembly": "held",
        "blocks": {"c": {"artifact": "c.wasm", "args": ["3000"]}},
        "public": "c",
    });
    let (mut mgmt, assembly, handle) = spawn_def(
        &runtime,
        dir.path(),
        serde_json::json!({"definition": definition, "start": "held"}),
    )
    .await;
    let created = turn_when(&mut mgmt, "held/c", status_is("created")).await;
    assert_eq!(turns_of(&created), 0);

    // The first turn, by a step of 1200 ticks.
    put(
        &mut mgmt,
        &block_at("held/c", "step"),
        serde_json::json!({"budget": 1200}),
    )
    .await
    .unwrap();
    let turn = get(&mut mgmt, &block_at("held/c", "turn")).await.unwrap();
    assert_eq!(field(&turn, "status"), Some(Value::from("running")));
    assert_eq!((stamp_of(&turn), turns_of(&turn)), (1200, 1), "{turn:?}");
    assert_eq!(field(&turn, "held"), Some(Value::Bool(true)));
    // A continuation, by another step.
    put(
        &mut mgmt,
        &block_at("held/c", "step"),
        serde_json::json!({"budget": 300}),
    )
    .await
    .unwrap();
    let turn = get(&mut mgmt, &block_at("held/c", "turn")).await.unwrap();
    assert_eq!((stamp_of(&turn), turns_of(&turn)), (1500, 2), "{turn:?}");
    // Released, it runs to its end: its first turn read its arguments.
    unpause(&mut mgmt, &handle).await;
    let cell = finish(assembly).await;
    assert_eq!(cell.exit_code(), 0);
    drop(mgmt);
    drop(runtime);

    let turns: Vec<(Option<Value>, Option<Value>)> = ops_of(&transcripts, "held/c")
        .await
        .iter()
        .filter(|line| op_of(line) == "turn")
        .map(|line| (reason_of(line), field(line, "budget")))
        .take(2)
        .collect();
    assert_eq!(
        turns,
        [
            (Some(Value::from("start")), Some(Value::Integer(1200))),
            (Some(Value::from("step")), Some(Value::Integer(300))),
        ]
    );
}

/// Spec 16, *Restoring* 4.3: the first turn of a Block restored from a
/// checkpoint captured `running` is `restore`, however it is driven: a
/// step there reads `restore` (not `step`), and the next turn is no second
/// `restore`.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_after_a_running_restore_reads_restore() {
    let dir = tempfile::tempdir().unwrap();
    let (transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 1 })
            .with_transcripts(TranscriptMode::Record(provider)),
        ScriptedStdio::interactive(),
    );
    std::fs::write(
        dir.path().join("c.wasm"),
        wat::parse_str(counter_wat()).unwrap(),
    )
    .unwrap();
    let definition = serde_json::json!({
        "assembly": "held",
        "blocks": {"c": {"artifact": "c.wasm", "args": ["3000"]}},
        "public": "c",
    });
    let (mut mgmt, _assembly, handle) = spawn_def(
        &runtime,
        dir.path(),
        serde_json::json!({"definition": definition, "start": "held"}),
    )
    .await;
    turn_when(&mut mgmt, "held/c", status_is("created")).await;
    put(
        &mut mgmt,
        &block_at("held/c", "step"),
        serde_json::json!({"budget": 1200}),
    )
    .await
    .unwrap();
    let taken = put(
        &mut mgmt,
        &format!("{handle}/checkpoints"),
        serde_json::json!({}),
    )
    .await
    .unwrap();
    put(&mut mgmt, &handle, serde_json::Value::Null)
        .await
        .unwrap();
    let fork = put(
        &mut mgmt,
        "instances",
        serde_json::json!({"from": {"path": taken.to_string()}, "start": "held"}),
    )
    .await
    .unwrap()
    .to_string();
    let fork_at =
        |leaf: &str| format!("{fork}/blocks/{}/{leaf}", PathComponent::encode("held/c#2"));
    for budget in [300, 200] {
        put(
            &mut mgmt,
            &fork_at("step"),
            serde_json::json!({"budget": budget}),
        )
        .await
        .unwrap();
    }
    let turn = get(&mut mgmt, &fork_at("turn")).await.unwrap();
    assert_eq!(stamp_of(&turn), 1700, "{turn:?}");
    put(&mut mgmt, &fork, serde_json::Value::Null)
        .await
        .unwrap();
    drop(mgmt);
    drop(runtime);
    let reasons: Vec<Option<Value>> = ops_of(&transcripts, "held/c#2")
        .await
        .iter()
        .filter(|line| op_of(line) == "turn")
        .map(reason_of)
        .collect();
    assert_eq!(
        reasons,
        [Some(Value::from("restore")), Some(Value::from("step"))]
    );
}

/// Spec 16, *Holds*: a lazy peer started by its caller's step, under the
/// hold, gets serve turns for the call; then a step of it is its first
/// ordinary turn, `start`.
#[tokio::test(flavor = "multi_thread")]
async fn a_lazy_peer_started_by_a_step_steps_from_its_start() {
    let dir = tempfile::tempdir().unwrap();
    let (transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider)),
        ScriptedStdio::interactive(),
    );
    for (name, wat) in [("c", caller_wat()), ("p", counter_wat())] {
        std::fs::write(
            dir.path().join(format!("{name}.wasm")),
            wat::parse_str(wat).unwrap(),
        )
        .unwrap();
    }
    let definition = serde_json::json!({
        "assembly": "held",
        "blocks": {
            "c": {"artifact": "c.wasm", "args": ["2000"]},
            "p": {"artifact": "p.wasm", "args": ["3000"]},
        },
        "public": "c",
        "wiring": ["c:/services/peer -> p"],
    });
    let (mut mgmt, _assembly, handle) = spawn_def(
        &runtime,
        dir.path(),
        serde_json::json!({"definition": definition, "start": "held"}),
    )
    .await;
    turn_when(&mut mgmt, "held/c", status_is("created")).await;
    // `c` calls `p` at 500: `p` starts, under the hold.
    put(
        &mut mgmt,
        &block_at("held/c", "step"),
        serde_json::json!({"budget": 600}),
    )
    .await
    .unwrap();
    let peer = get(&mut mgmt, &block_at("held/p", "turn")).await.unwrap();
    assert_eq!(field(&peer, "status"), Some(Value::from("created")));
    put(
        &mut mgmt,
        &block_at("held/p", "step"),
        serde_json::json!({"budget": 150}),
    )
    .await
    .unwrap();
    let peer = get(&mut mgmt, &block_at("held/p", "turn")).await.unwrap();
    assert_eq!(stamp_of(&peer), 150, "{peer:?}");
    put(&mut mgmt, &handle, serde_json::Value::Null)
        .await
        .unwrap();
    drop(mgmt);
    drop(runtime);
    let ordinary: Vec<(Option<Value>, Option<Value>)> = ops_of(&transcripts, "held/p")
        .await
        .iter()
        .filter(|line| op_of(line) == "turn" && reason_of(line) != Some(Value::from("serve")))
        .map(|line| (reason_of(line), field(line, "budget")))
        .collect();
    assert_eq!(
        ordinary,
        [(Some(Value::from("start")), Some(Value::Integer(150)))]
    );
}

/// A Block that failed to start, before its driver ran (its transcript
/// could not be opened), reads `failed` and is refused a step (`conflict`)
/// rather than left waiting under a hold nothing would take.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_that_failed_to_start_is_refused_a_step() {
    let dir = tempfile::tempdir().unwrap();
    let provider: Arc<TranscriptProvider> = Arc::new(|key: &str| match key {
        "held/p" => Err(Error::store("test", "open", "no transcript for p")),
        _ => Ok(memory_log()),
    });
    let runtime = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider)),
        ScriptedStdio::interactive(),
    );
    for (name, wat) in [("c", caller_wat()), ("p", counter_wat())] {
        std::fs::write(
            dir.path().join(format!("{name}.wasm")),
            wat::parse_str(wat).unwrap(),
        )
        .unwrap();
    }
    let definition = serde_json::json!({
        "assembly": "held",
        "blocks": {
            "c": {"artifact": "c.wasm", "args": ["2000"]},
            "p": {"artifact": "p.wasm", "args": ["3000"]},
        },
        "public": "c",
        "wiring": ["c:/services/peer -> p"],
    });
    let (mut mgmt, _assembly, handle) = spawn_def(
        &runtime,
        dir.path(),
        serde_json::json!({"definition": definition, "start": "held"}),
    )
    .await;
    turn_when(&mut mgmt, "held/c", status_is("created")).await;
    // `c`'s call at 500 starts `p`, which fails before its driver runs.
    put(
        &mut mgmt,
        &block_at("held/c", "step"),
        serde_json::json!({"budget": 600}),
    )
    .await
    .unwrap();
    let peer = turn_when(&mut mgmt, "held/p", status_is("failed")).await;
    assert!(field(&peer, "error").is_some(), "{peer:?}");
    let error = put(
        &mut mgmt,
        &block_at("held/p", "step"),
        serde_json::json!({"budget": 100}),
    )
    .await
    .unwrap_err();
    assert!(matches!(&error, Error::Conflict { .. }), "{error}");
    put(&mut mgmt, &handle, serde_json::Value::Null)
        .await
        .unwrap();
}

/// A Block whose run has not begun (a peer started lazily, on its first
/// call) is refused a step (`conflict`), not left waiting under a hold that
/// nothing would take; its instance's public Block, started held, steps.
#[tokio::test(flavor = "multi_thread")]
async fn a_lazy_block_not_started_is_refused_a_step() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let wat = wat::parse_str(counter_wat()).unwrap();
    for name in ["c", "p"] {
        std::fs::write(dir.path().join(format!("{name}.wasm")), &wat).unwrap();
    }
    let definition = serde_json::json!({
        "assembly": "held",
        "blocks": {
            "c": {"artifact": "c.wasm", "args": ["3000"]},
            "p": {"artifact": "p.wasm", "args": ["3000"]},
        },
        "public": "c",
    });
    let (mut mgmt, _assembly, handle) = spawn_def(
        &runtime,
        dir.path(),
        serde_json::json!({"definition": definition, "start": "held"}),
    )
    .await;
    let error = put(
        &mut mgmt,
        &block_at("held/p", "step"),
        serde_json::json!({"budget": 100}),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&error, Error::Conflict { .. }) && error.to_string().contains("has not begun"),
        "{error}"
    );
    turn_when(&mut mgmt, "held/c", status_is("created")).await;
    put(
        &mut mgmt,
        &block_at("held/c", "step"),
        serde_json::json!({"budget": 100}),
    )
    .await
    .unwrap();
    let turn = get(&mut mgmt, &block_at("held/c", "turn")).await.unwrap();
    assert_eq!(stamp_of(&turn), 100);
    put(&mut mgmt, &handle, serde_json::Value::Null)
        .await
        .unwrap();
}

/// Spec 16, *Holds* and *Turns Under Determinism*: under `Seeded` a hold
/// established during an idle Block's wall-time wait ends the wait with no
/// clock advance (held 1.5 s past the 1 s span, nothing fired); a step run
/// while held reaches the `time/after` wake on the virtual clock alone, its
/// turn line carrying that span's advance and no more (*Stepping an idle
/// Block*); and at the release a fresh wait measures its next `time/after`
/// span from there.
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_ends_a_seeded_idle_wait_without_advancing_the_clock() {
    let dir = tempfile::tempdir().unwrap();
    let (transcripts, provider) = shared_transcripts();
    let stdio = ScriptedStdio::interactive();
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 7 })
            .with_transcripts(TranscriptMode::Record(provider)),
        stdio.clone(),
    );
    let mut mgmt = runtime.management_store(dir.path());
    // Turn 1 reads 0 and idles on a 1 s `time/after`; turn 2 runs as a
    // step while held; turn 3, after the release, finishes.
    let wat = clocker(
        r#"{"watches":[{"path":"iso/time/after/1000","tag":"t"}]}"#,
        3,
    );
    spawn(&mut mgmt, dir.path(), &[("c", &wat, &[])], &[], &[]).await;
    turn_when(&mut mgmt, "held/c", status_is("idle")).await;
    put(
        &mut mgmt,
        "instances/outstanding/0/paused",
        serde_json::json!(true),
    )
    .await
    .unwrap();
    put(
        &mut mgmt,
        &block_at("held/c", "step"),
        serde_json::json!({"budget": 1}),
    )
    .await
    .unwrap();
    // Held past the span: a wait the hold did not end would have fired.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    put(
        &mut mgmt,
        "instances/outstanding/0/paused",
        serde_json::json!(false),
    )
    .await
    .unwrap();
    let turn = turn_when(&mut mgmt, "held/c", status_is("finished")).await;
    assert_eq!(turns_of(&turn), 3);
    release(&mut mgmt).await;
    drop(mgmt);
    drop(runtime);
    // The step read the clock at its wake, 1 s past its idle return; the
    // last wait passed 1 s more.
    assert_eq!(stdio.output(), "0|1001000000|2002000000|");
    let ops = ops_of(&transcripts, "held/c").await;
    let advances: Vec<Option<Value>> = ops
        .iter()
        .filter(|line| op_of(line) == "turn")
        .map(|line| field(line, "advance_ns"))
        .collect();
    assert_eq!(
        advances,
        [
            None,
            Some(Value::Integer(1_000_000_000)),
            Some(Value::Integer(1_000_000_000))
        ],
        "{ops:?}"
    );
}

/// The two-block assembly of tests 19 and 24: `turn-caller` `c` (public,
/// stopping at its breakpoint 501, after its first call to `p` at 500) and
/// a peer `p` started by that call and stopping at its breakpoint 0. Both
/// stopped, the instance is held by their stop holds. `c` finishes at
/// 2000, `p` at `limit`.
async fn caller_and_peer(
    runtime: &Runtime,
    dir: &std::path::Path,
    peer: &str,
    limit: &str,
) -> ManagementStore {
    let mut mgmt = runtime.management_store(dir);
    let caller = caller_wat();
    spawn(
        &mut mgmt,
        dir,
        &[
            ("c", &caller, &["2000", "600000", "501"]),
            ("p", peer, &[limit, "600000", "0"]),
        ],
        &["c:/services/peer -> p"],
        &[],
    )
    .await;
    let c = turn_when(&mut mgmt, "held/c", status_is("stopped")).await;
    assert_eq!(stamp_of(&c), 501);
    // Its start turn (answering `c`'s meta lens) and one serve turn, for
    // `c`'s read at 500.
    let p = turn_when(&mut mgmt, "held/p", |t| turns_of(t) == 2).await;
    assert_eq!(field(&p, "status"), Some(Value::from("stopped")));
    assert_eq!(stamp_of(&p), 0);
    mgmt
}

/// The answer `c`'s peer read at tick 1000 got: `found` or `failed`.
fn peer_reads(ops: &[Value]) -> Vec<Value> {
    ops.iter()
        .filter(|l| {
            op_of(l) == "read" && field(l, "path") == Some(Value::from("services/peer/count"))
        })
        .map(|l| field(l, "answer").unwrap())
        .collect()
}

/// The lines of `ops` up to and including the first that `last` picks.
fn through(ops: &[Value], last: impl Fn(&Value) -> bool) -> Vec<Value> {
    let end = ops.iter().position(last).expect("the cut line");
    ops[..=end].to_vec()
}

/// Spec 16 test 19: `turn-caller` steps into a call to its held peer. The
/// peer gets exactly one serve turn and the call is answered; run with a
/// peer that does not serve in `turn(0)`, the peer still gets exactly one
/// serve turn, and the call fails `conflict` as soon as it returns. No
/// execution-scope deadline is set, and nothing wedges. Under `Seeded`
/// both runs give the same transcripts every time.
///
/// The hold here is a step's (stage 2a): taking it while the caller is
/// mid-turn, with a checkpoint, is stage 2b's half. The `Simulation` half
/// waits for its admissions (turn-driven Blocks are refused there).
#[tokio::test(flavor = "multi_thread")]
async fn holds_do_not_wedge_peer_calls() {
    let serving = counter_wat();
    let silent = counter_not_serving();
    for (peer, answered) in [(&serving, true), (&silent, false)] {
        let mut runs = Vec::new();
        for (mode, determinism) in [
            ("live", Determinism::Live),
            ("seeded", Determinism::Seeded { seed: 7 }),
            ("seeded", Determinism::Seeded { seed: 7 }),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (transcripts, provider) = shared_transcripts();
            let runtime = runtime_with(
                config()
                    .with_determinism(determinism)
                    .with_transcripts(TranscriptMode::Record(provider)),
                ScriptedStdio::interactive(),
            );
            let mut mgmt = caller_and_peer(&runtime, dir.path(), peer, "100000").await;
            // The caller's next call to its held peer is at 1000.
            let started = std::time::Instant::now();
            put(
                &mut mgmt,
                &block_at("held/c", "step"),
                serde_json::json!({"budget": 499}),
            )
            .await
            .unwrap();
            assert!(started.elapsed() < Duration::from_secs(5));
            let c = get(&mut mgmt, &block_at("held/c", "turn")).await.unwrap();
            assert_eq!(stamp_of(&c), 1000);
            assert_eq!(field(&c, "status"), Some(Value::from("running")));
            // The peer stays stopped: its serve turn changed nothing.
            let p = turn_when(&mut mgmt, "held/p", |t| turns_of(t) == 3).await;
            assert_eq!(field(&p, "status"), Some(Value::from("stopped")));
            assert_eq!(stamp_of(&p), 0);
            release(&mut mgmt).await;
            drop(mgmt);
            drop(runtime);

            let p_ops = ops_of(&transcripts, "held/p").await;
            let serves = p_ops
                .iter()
                .filter(|l| op_of(l) == "turn" && reason_of(l) == Some(Value::from("serve")))
                .count();
            // One serve turn per call made of the held peer: the caller's
            // read at 500 (the peer stopped after answering its meta
            // lens, so that read is served while the hold is pending) and
            // the stepped read at 1000.
            assert_eq!(serves, 2, "{mode}");
            let c_ops = ops_of(&transcripts, "held/c").await;
            let reads = peer_reads(&c_ops);
            for read in &reads[..2] {
                if answered {
                    assert!(field(read, "found").is_some(), "{reads:?}");
                } else {
                    assert_eq!(
                        field(read, "failed/kind"),
                        Some(Value::from("conflict")),
                        "{reads:?}"
                    );
                }
            }
            // The held phase: the caller through its step, the peer
            // through its serve turn.
            let held_c = through(&c_ops, |l| {
                op_of(l) == "turn" && reason_of(l) == Some(Value::from("step"))
            });
            let step_end = c_ops[held_c.len()..]
                .iter()
                .position(|l| op_of(l) == "turned")
                .unwrap();
            let held_c = c_ops[..held_c.len() + step_end + 1].to_vec();
            let serve_start = p_ops
                .iter()
                .rposition(|l| op_of(l) == "turn" && reason_of(l) == Some(Value::from("serve")))
                .unwrap();
            let serve_end = p_ops[serve_start..]
                .iter()
                .position(|l| op_of(l) == "turned")
                .unwrap();
            let held_p = p_ops[..serve_start + serve_end + 1].to_vec();
            if mode == "seeded" {
                runs.push((held_c, held_p));
            }
        }
        assert_eq!(runs[0], runs[1], "seeded runs differ");

        // Under `Simulation`: no hold wedges and the deadlock detector does
        // not fire (every Block of the instance starts at once, so the
        // peer's first turns depend on the seed), and two runs with one
        // seed are identical, holds and serve turns included.
        let first = simulated_held_run(peer, answered).await;
        let second = simulated_held_run(peer, answered).await;
        assert_eq!(first, second, "simulated runs differ");
    }
}

/// Test 19's assembly under `Simulation { seed: 5 }`: both Blocks stopped,
/// `c` stepped into a call to its held peer, then both resumed and run to
/// their ends. Every operation line of `c` and `p`.
async fn simulated_held_run(peer: &str, answered: bool) -> (Vec<Value>, Vec<Value>) {
    let dir = tempfile::tempdir().unwrap();
    let (transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Simulation { seed: 5 })
            .with_transcripts(TranscriptMode::Record(provider)),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = runtime.management_store(dir.path());
    let caller = caller_wat();
    spawn(
        &mut mgmt,
        dir.path(),
        &[
            ("c", &caller, &["2000", "600000", "501"]),
            // No breakpoint: `c`'s stop holds the instance wherever the
            // seed has brought `p` by then.
            ("p", peer, &["20000", "600000"]),
        ],
        &["c:/services/peer -> p"],
        &[],
    )
    .await;
    let c = turn_when(&mut mgmt, "held/c", status_is("stopped")).await;
    assert_eq!(stamp_of(&c), 501);
    put(
        &mut mgmt,
        &block_at("held/c", "step"),
        serde_json::json!({"budget": 499}),
    )
    .await
    .unwrap();
    let c = get(&mut mgmt, &block_at("held/c", "turn")).await.unwrap();
    assert_eq!(stamp_of(&c), 1000);
    for key in ["held/p", "held/c"] {
        put(
            &mut mgmt,
            &block_at(key, "turn"),
            serde_json::json!({"resume": true}),
        )
        .await
        .unwrap();
    }
    turn_when(&mut mgmt, "held/c", status_is("finished")).await;
    turn_when(&mut mgmt, "held/p", status_is("finished")).await;
    release(&mut mgmt).await;
    drop(mgmt);
    drop(runtime);
    let c_ops = ops_of(&transcripts, "held/c").await;
    let p_ops = ops_of(&transcripts, "held/p").await;
    let serves = p_ops
        .iter()
        .filter(|l| op_of(l) == "turn" && reason_of(l) == Some(Value::from("serve")))
        .count();
    assert!(serves >= 1, "no serve turn");
    // The stepped read at 1000 was served by a serve turn.
    let at_1000 = c_ops
        .iter()
        .find(|l| {
            field(l, "path") == Some(Value::from("services/peer/count"))
                && field(l, "stamp") == Some(Value::Integer(1000))
        })
        .expect("the read at 1000");
    match answered {
        true => assert!(field(at_1000, "answer/found").is_some(), "{at_1000:?}"),
        false => assert_eq!(
            field(at_1000, "answer/failed/kind"),
            Some(Value::from("conflict"))
        ),
    }
    (c_ops, p_ops)
}

/// Spec 16 test 20 (the hold half): a `paused` hold, two concurrent steps
/// and a stop hold are counted, not torn: the steps run one at a time, a
/// `paused false` during them releases only the management hold, and the
/// instance resumes only once the last hold — the stop hold — is released.
/// Two checkpoint writes at once, verified, are stage 2b's half.
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_holds_do_not_tear() {
    let dir = tempfile::tempdir().unwrap();
    let (transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider)),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = runtime.management_store(dir.path());
    let wat = counter_wat();
    spawn(
        &mut mgmt,
        dir.path(),
        &[("c", &wat, &["100000", "600000", "3000"])],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, "held/c", status_is("stopped")).await;

    let paths = (
        block_at("held/c", "step"),
        "instances/outstanding/0/paused".to_string(),
    );
    let mut a = mgmt.clone();
    let mut b = mgmt.clone();
    let mut d = mgmt.clone();
    let (step_a, step_b, paused) = tokio::join!(
        put(&mut a, &paths.0, serde_json::json!({"budget": 1})),
        put(&mut b, &paths.0, serde_json::json!({"budget": 1})),
        async {
            put(&mut d, &paths.1, serde_json::json!(true)).await?;
            put(&mut d, &paths.1, serde_json::json!(false)).await
        },
    );
    step_a.unwrap();
    step_b.unwrap();
    paused.unwrap();
    assert_eq!(
        get(&mut mgmt, &paths.1).await,
        Some(Value::Bool(false)),
        "paused false released the management hold"
    );
    let turn = get(&mut mgmt, &block_at("held/c", "turn")).await.unwrap();
    assert_eq!(stamp_of(&turn), 3002, "each step ran one tick");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let turn = get(&mut mgmt, &block_at("held/c", "turn")).await.unwrap();
    assert_eq!(field(&turn, "held"), Some(Value::Bool(true)));
    assert_eq!(
        stamp_of(&turn),
        3002,
        "resumed before the last hold was released"
    );

    put(
        &mut mgmt,
        &block_at("held/c", "turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    let turn = turn_when(&mut mgmt, "held/c", status_is("idle")).await;
    assert_eq!(stamp_of(&turn), 5000);
    release(&mut mgmt).await;
    drop(mgmt);
    drop(runtime);

    // The steps did not interleave: each turn line is followed by its
    // turned line before the next turn begins.
    let ops = ops_of(&transcripts, "held/c").await;
    let mut open = false;
    for line in ops
        .iter()
        .filter(|l| matches!(op_of(l).as_str(), "turn" | "turned"))
    {
        assert_ne!(op_of(line) == "turn", open, "torn turns: {ops:?}");
        open = op_of(line) == "turn";
    }
    let steps = ops
        .iter()
        .filter(|l| op_of(l) == "turn" && reason_of(l) == Some(Value::from("step")))
        .count();
    assert_eq!(steps, 2);
}

/// The two-block assembly with `p` also wired to an instanced import, so it
/// starts eagerly: replayed, it replays its own transcript.
fn eager_import() -> HashMap<String, HostStore> {
    HashMap::from([(
        "scratch".to_string(),
        featherweight_runtime::instanced_host_store(|_, _| {
            Ok(host_store(structfs_core_store::MemoryStore::new()))
        }),
    )])
}

/// Spec 16 test 24: a running `turn-counter` whose serve turn returns `1`
/// keeps running, and its next ordinary turn's `woke` is `budget`; an idle
/// one keeps its wake set through a serve turn and wakes with `wake`. A
/// serve turn's turned line records the actual result, and replay applies
/// it by the same table. An observe turn — the counter returns `2` from
/// one — leaves a running or an idle Block's scheduling state, wake set
/// and turn count alone, does not end its run, and is on no transcript.
#[tokio::test(flavor = "multi_thread")]
async fn interleaved_turns_keep_the_scheduling_state() {
    // Running: stepped to 100, then served (returning 1) while held.
    let dir = tempfile::tempdir().unwrap();
    let (transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let idler = counter_serving_idle();
    // `p` finishes at 3000, so the recording is whole for the replay.
    let mut mgmt = caller_and_peer(&runtime, dir.path(), &idler, "3000").await;
    put(
        &mut mgmt,
        &block_at("held/p", "step"),
        serde_json::json!({"budget": 100}),
    )
    .await
    .unwrap();
    put(
        &mut mgmt,
        &block_at("held/c", "step"),
        serde_json::json!({"budget": 499}),
    )
    .await
    .unwrap();
    // start, the serve at 500, the step, the serve at 1000.
    let p = turn_when(&mut mgmt, "held/p", |t| turns_of(t) == 4).await;
    assert_eq!(field(&p, "status"), Some(Value::from("running")));
    // An observe turn (which the counter answers with `2`) changes nothing
    // of its scheduling state, and is not counted.
    assert_eq!(
        observe(&mut mgmt, "held/p", "count").await,
        Some(Value::Integer(100))
    );
    assert_eq!(get(&mut mgmt, &block_at("held/p", "turn")).await, Some(p));
    for key in ["held/p", "held/c"] {
        put(
            &mut mgmt,
            &block_at(key, "turn"),
            serde_json::json!({"resume": true}),
        )
        .await
        .unwrap();
    }
    // Both run to their ends, so both transcripts are whole for the replay.
    turn_when(&mut mgmt, "held/p", status_is("finished")).await;
    turn_when(&mut mgmt, "held/c", status_is("finished")).await;
    release(&mut mgmt).await;
    drop(mgmt);
    drop(runtime);
    let ops = ops_of(&transcripts, "held/p").await;
    // The serve turn while running (the one at 1000; the one at 500 came
    // while it was stopped).
    let serve = ops
        .iter()
        .rposition(|l| op_of(l) == "turn" && reason_of(l) == Some(Value::from("serve")))
        .expect("a serve turn");
    let turned = serve
        + ops[serve..]
            .iter()
            .position(|l| op_of(l) == "turned")
            .unwrap();
    assert_eq!(field(&ops[turned], "result"), Some(Value::Integer(1)));
    let next = &ops[turned + 1];
    assert_eq!(op_of(next), "turn");
    assert_eq!(field(next, "woke"), Some(reason("budget")), "{next:?}");

    // Replayed — `p` started eagerly, so it replays its own transcript —
    // the serve turn's `1` is checked and applied by the same table: no
    // divergence.
    let replay = runtime_with(
        config().with_transcripts(TranscriptMode::Replay(provider)),
        ScriptedStdio::interactive(),
    );
    let def = serde_json::json!({
        "assembly": "held",
        "blocks": {
            "c": {"artifact": "c.wasm", "args": ["2000", "600000", "501"]},
            "p": {"artifact": "p.wasm", "args": ["100000", "600000", "0"]},
        },
        "public": "c",
        "imports": {"scratch": "an instanced import"},
        "wiring": ["c:/services/peer -> p", "p:/scratch -> $scratch"],
    });
    let def = AssemblyDef::from_str(&def.to_string()).unwrap();
    let assembly = replay
        .instantiate(&def, eager_import(), dir.path())
        .unwrap();
    let p = assembly.cell("p").unwrap();
    tokio::time::timeout(HANG_GUARD, p.wait_terminal())
        .await
        .expect("the peer's replay ended");
    assert_eq!(p.state(), BlockState::Stopped, "{:?}", p.last_error());
    let c = finish(assembly).await;
    assert_eq!(c.state(), BlockState::Stopped, "{:?}", c.last_error());

    // Idle: stepped into its idle phase, served while held; its wake set
    // stands, and the next ordinary turn is a wake.
    let dir = tempfile::tempdir().unwrap();
    let (transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider)),
        ScriptedStdio::interactive(),
    );
    let counter = counter_wat();
    let mut mgmt = caller_and_peer(&runtime, dir.path(), &counter, "100000").await;
    put(
        &mut mgmt,
        &block_at("held/p", "step"),
        serde_json::json!({"budget": 5000}),
    )
    .await
    .unwrap();
    let before = turn_when(&mut mgmt, "held/p", status_is("idle")).await;
    assert!(field(&before, "wake").is_some(), "{before:?}");
    put(
        &mut mgmt,
        &block_at("held/c", "step"),
        serde_json::json!({"budget": 499}),
    )
    .await
    .unwrap();
    let after = turn_when(&mut mgmt, "held/p", |t| turns_of(t) == 4).await;
    assert_eq!(field(&after, "status"), Some(Value::from("idle")));
    assert_eq!(field(&after, "wake"), field(&before, "wake"));
    // And through an observe turn returning `2`: still idle, its wake set
    // in force, the run not ended.
    assert_eq!(
        observe(&mut mgmt, "held/p", "count").await,
        Some(Value::Integer(5000))
    );
    assert_eq!(
        get(&mut mgmt, &block_at("held/p", "turn")).await,
        Some(after)
    );
    for key in ["held/p", "held/c"] {
        put(
            &mut mgmt,
            &block_at(key, "turn"),
            serde_json::json!({"resume": true}),
        )
        .await
        .unwrap();
    }
    turn_when(&mut mgmt, "held/p", |t| turns_of(t) > 4).await;
    release(&mut mgmt).await;
    drop(mgmt);
    drop(runtime);
    let ops = ops_of(&transcripts, "held/p").await;
    let serve = ops
        .iter()
        .rposition(|l| op_of(l) == "turn" && reason_of(l) == Some(Value::from("serve")))
        .expect("a serve turn");
    let next = serve
        + 1
        + ops[serve + 1..]
            .iter()
            .position(|l| op_of(l) == "turn")
            .unwrap();
    assert_eq!(
        reason_of(&ops[next]),
        Some(Value::from("wake")),
        "{:?}",
        ops[next]
    );
    // Observe turns are on no transcript.
    assert!(!ops
        .iter()
        .any(|l| reason_of(l) == Some(Value::from("observe"))));
}

/// Read `observe/<path>` of Block `key` of instance 0, answered or not.
async fn observe(mgmt: &mut ManagementStore, key: &str, path: &str) -> Option<Value> {
    let read = mgmt.read_detached(&at(&block_at(key, &format!("observe/{path}"))));
    tokio::time::timeout(HANG_GUARD, read)
        .await
        .unwrap_or_else(|_| panic!("observing {key} wedged"))
        .unwrap()
        .map(|record| record.as_value().unwrap().clone())
}

/// Spec 16 test 25: a Block wired its own instance's management store
/// writes `paused true` and a `step` from inside a turn. Each write answers
/// at once; `paused` reads `"pending"` and the turn's `step` reads
/// `"pending"` until the caller's turn returns, and each then takes effect
/// at the next boundary. No call reaches a deadline. Its read of its own
/// `observe/…` is refused `permission_denied` at once: observation is the
/// management side's, and no turn waits on one. (The checkpoint half is
/// `an_instance_checkpoints_itself_from_inside_a_turn`.)
#[tokio::test(flavor = "multi_thread")]
async fn an_instance_never_holds_itself_from_inside_a_turn() {
    let dir = tempfile::tempdir().unwrap();
    let stdio = ScriptedStdio::interactive();
    let (transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider)),
        stdio.clone(),
    );
    let mgmt = runtime.management_store(dir.path());
    let mut mgmt = mgmt
        .clone()
        .with_imports(HashMap::from([("manage".to_string(), mgmt.host_store())]));
    // The Block names its own instance (`instances/self`), from its very
    // first turn: the handle is published before the instance starts.
    let me = "services/manage/instances/self";
    let paused = format!("{me}/paused");
    let step = format!("{me}/blocks/{}/step", PathComponent::encode("held/c"));
    let step_pending = format!("{me}/blocks/{}/turn/step", PathComponent::encode("held/c"));
    let observe = format!(
        "{me}/blocks/{}/observe/count",
        PathComponent::encode("held/c")
    );
    let wat = prober(&[
        (&[Step::Write(&paused, "true"), Step::Print(&paused)], 0),
        (
            &[
                Step::Write(&step, r#"{"budget":1}"#),
                Step::Print(&step_pending),
            ],
            0,
        ),
        // Observation is the management side's alone: never awaited from
        // inside a turn (spec 16).
        (&[Step::Read(&observe)], 2),
    ]);
    spawn(
        &mut mgmt,
        dir.path(),
        &[("c", &wat, &[])],
        &["c:/services/manage -> $manage"],
        &["manage"],
    )
    .await;
    // The pause took effect when the turn returned: held, one turn run.
    let deadline = tokio::time::Instant::now() + HANG_GUARD;
    while get(&mut mgmt, "instances/outstanding/0/paused").await != Some(Value::Bool(true)) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the pause never took"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let turn = turn_when(&mut mgmt, "held/c", |t| turns_of(t) == 1).await;
    assert_eq!(field(&turn, "held"), Some(Value::Bool(true)));
    tokio::time::sleep(Duration::from_millis(100)).await;
    let turn = get(&mut mgmt, &block_at("held/c", "turn")).await.unwrap();
    assert_eq!(turns_of(&turn), 1, "a paused block got an ordinary turn");

    // Released: the next turn asks for a step, which runs (as turn 3, reason
    // `step`) once that turn returns.
    put(
        &mut mgmt,
        "instances/outstanding/0/paused",
        serde_json::json!(false),
    )
    .await
    .unwrap();
    let status = tokio::time::timeout(
        HANG_GUARD,
        mgmt.read_detached(&at("instances/outstanding/0/wait")),
    )
    .await
    .expect("the block finished")
    .unwrap()
    .unwrap();
    assert_eq!(
        field(status.as_value().unwrap(), "state"),
        Some(Value::from("stopped"))
    );
    // A write from inside that waited for its own instance's hold would
    // wait on the turn making it: never answered, the `wait` above times
    // out. Both writes answered `ok` (`K`) at once and read back `pending`; the
    // observation of itself was refused `permission_denied` (`I`) at once.
    assert_eq!(stdio.output(), "pendingpendingKKI");
    release(&mut mgmt).await;
    drop(mgmt);
    drop(runtime);
    // The third turn was the step: budget 1, reason `step`.
    let wokes: Vec<(Option<Value>, Option<Value>)> = ops_of(&transcripts, "held/c")
        .await
        .iter()
        .filter(|l| op_of(l) == "turn")
        .map(|l| (field(l, "budget"), reason_of(l)))
        .collect();
    assert_eq!(wokes.len(), 3, "{wokes:?}");
    assert_eq!(
        wokes[2],
        (Some(Value::Integer(1)), Some(Value::from("step")))
    );
}

/// Spec 16 test 25 (the checkpoint half): a Block wired its own
/// instance's management store writes `<inst>/checkpoints {}` from inside
/// a turn. The write answers at once with a pending checkpoint, which a
/// restore refuses (`conflict`) while it is pending; the checkpoint is
/// taken at the next instance-wide boundary, when the caller's turn has
/// returned, and its `effects` do not list the management mount.
#[tokio::test(flavor = "multi_thread")]
async fn an_instance_checkpoints_itself_from_inside_a_turn() {
    let dir = tempfile::tempdir().unwrap();
    let stdio = ScriptedStdio::interactive();
    let runtime = runtime_with(config(), stdio.clone());
    let mgmt = runtime.management_store(dir.path());
    let mut mgmt = mgmt
        .clone()
        .with_imports(HashMap::from([("manage".to_string(), mgmt.host_store())]));
    let take = "services/manage/instances/self/checkpoints";
    let wat = prober(&[
        (
            &[
                Step::Write(take, "{}"),
                Step::Write(
                    "services/manage/instances",
                    r#"{"from":{"path":"checkpoints/0"}}"#,
                ),
            ],
            0,
        ),
        (&[], 2),
    ]);
    spawn(
        &mut mgmt,
        dir.path(),
        &[("c", &wat, &[])],
        &["c:/services/manage -> $manage"],
        &["manage"],
    )
    .await;
    let status = tokio::time::timeout(
        HANG_GUARD,
        mgmt.read_detached(&at("instances/outstanding/0/wait")),
    )
    .await
    .expect("the block finished")
    .unwrap()
    .unwrap();
    assert_eq!(
        field(status.as_value().unwrap(), "state"),
        Some(Value::from("stopped"))
    );
    // A checkpoint from inside that waited for its own instance's hold
    // would wait on the turn making it: never answered, the `wait` above
    // times out. The checkpoint answered `ok` at once (`K`); the restore of it, while
    // it was pending, `conflict` (`H`).
    assert_eq!(stdio.output(), "KH");
    let value = get(&mut mgmt, "checkpoints/0").await.unwrap();
    let Some(Value::Map(blocks)) = field(&value, "blocks") else {
        panic!("not a checkpoint: {value:?}")
    };
    let entry = &blocks["held/c"];
    assert_eq!(field(entry, "status"), Some(Value::from("running")));
    assert_eq!(field(entry, "turns"), Some(Value::Unsigned(1)));
    assert_eq!(field(entry, "effects"), Some(Value::Array(Vec::new())));
    release(&mut mgmt).await;
}

/// A sync view of the management store, for the conformance walk.
struct Blocking<'a>(&'a mut ManagementStore);

impl Reader for Blocking<'_> {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        let read = self.0.read_detached(from);
        tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(read))
    }
}

/// Spec 16, *The Management Store*: every listed path reads back and every
/// Reference resolves (`store` and `wait` are not listed; `endpoints` names
/// `store` as a string); `meta` describes every path; the root lists the
/// archive's collections; Null releases holds.
#[tokio::test(flavor = "multi_thread")]
async fn the_management_store_is_read_consistent() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let mut mgmt = caller_and_peer(&runtime, dir.path(), &counter_wat(), "100000").await;
    let root = get(&mut mgmt, "").await.unwrap();
    assert_eq!(
        field(&root, "instances/path"),
        Some(Value::from("instances"))
    );
    let handle = get(&mut mgmt, "instances/outstanding/0").await.unwrap();
    assert_eq!(
        field(&handle, "endpoints/store"),
        Some(Value::from("instances/outstanding/0/store"))
    );
    assert_eq!(
        field(&handle, "blocks/path"),
        Some(Value::from("instances/outstanding/0/blocks"))
    );
    // The archive: nothing taken yet.
    for collection in ["checkpoints", "pages", "blobs"] {
        assert_eq!(
            get(&mut mgmt, collection).await,
            Some(Value::Map(BTreeMap::new())),
            "{collection}"
        );
        assert_eq!(
            field(&root, &format!("{collection}/path")),
            Some(Value::from(collection))
        );
    }
    // A write-only path reads as its schema, which is its descriptor.
    let step = get(&mut mgmt, &block_at("held/c", "step")).await.unwrap();
    let described = get(&mut mgmt, &format!("meta/{}", block_at("held/c", "step")))
        .await
        .unwrap();
    assert_eq!(step, described);
    assert_eq!(field(&step, "writable"), Some(Value::Bool(true)));
    structfs_core_store::conformance::check_read_consistency(
        &mut Blocking(&mut mgmt),
        &path!(""),
        8,
    );
    // Null deletes: the management hold, then a stop hold.
    put(
        &mut mgmt,
        "instances/outstanding/0/paused",
        serde_json::json!(true),
    )
    .await
    .unwrap();
    put(
        &mut mgmt,
        "instances/outstanding/0/paused",
        serde_json::Value::Null,
    )
    .await
    .unwrap();
    assert_eq!(
        get(&mut mgmt, "instances/outstanding/0/paused").await,
        Some(Value::Bool(false))
    );
    put(
        &mut mgmt,
        &block_at("held/p", "turn"),
        serde_json::Value::Null,
    )
    .await
    .unwrap();
    let error = put(
        &mut mgmt,
        &block_at("held/nobody", "step"),
        serde_json::json!({"budget": 1}),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, Error::NotFound { .. }), "{error}");
    release(&mut mgmt).await;
}

/// Spec 16, *Holds* (time stands still while held): a timer armed before a
/// hold keeps its remaining span. It does not fire while the instance is
/// held, and after the release it waits out the rest of its span, not
/// none of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_timer_keeps_its_remaining_span_across_a_hold() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let mut mgmt = runtime.management_store(dir.path());
    // Arm a 300 ms timer and stop; idle on the mailbox once released; end
    // when the timer's event wakes it.
    let wat = prober(&[
        (&[Step::Write("iso/timers", r#"{"ms":300,"tag":"t"}"#)], 3),
        (&[], 1),
        (&[], 2),
    ]);
    spawn(&mut mgmt, dir.path(), &[("c", &wat, &[])], &[], &[]).await;
    turn_when(&mut mgmt, "held/c", status_is("stopped")).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    let released = std::time::Instant::now();
    put(
        &mut mgmt,
        &block_at("held/c", "turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    turn_when(&mut mgmt, "held/c", status_is("finished")).await;
    let waited = released.elapsed();
    assert!(
        waited >= Duration::from_millis(150),
        "the timer fired while held ({waited:?} after the release)"
    );
    release(&mut mgmt).await;
}

// === Review round: mixed instances, pausing seeks, and what a hold freezes ===

/// The counter `c` (stopping at 3000) and an eager counter `p` that runs
/// on through its idle phases (a zero span); with `mixed`, also a native
/// (run-driven) `k`.
fn pair_def(mixed: bool, c_args: &[&str], p_args: &[&str]) -> serde_json::Value {
    let mut blocks = serde_json::json!({
        "c": {"artifact": "c.wasm", "args": c_args},
        "p": {"artifact": "p.wasm", "args": p_args},
    });
    if mixed {
        blocks["k"] = serde_json::json!("builtin:kv");
    }
    serde_json::json!({
        "assembly": "held",
        "blocks": blocks,
        "public": "c",
        "imports": {"scratch": "an instanced import"},
        "wiring": ["p:/scratch -> $scratch"],
    })
}

fn builtins_config() -> RuntimeConfig {
    let mut config = config();
    featherweight_runtime::register_builtins(&mut config);
    config
}

fn write_pair(dir: &std::path::Path) {
    let wat = wat::parse_str(counter_wat()).unwrap();
    std::fs::write(dir.join("c.wasm"), &wat).unwrap();
    std::fs::write(dir.join("p.wasm"), &wat).unwrap();
}

/// `key`'s stamp once it has one.
async fn stamp_now(mgmt: &mut ManagementStore, key: &str) -> u64 {
    stamp_of(&turn_when(mgmt, key, |t| field(t, "stamp").is_some()).await)
}

/// Spec 16, *Holds*: in an instance whose Blocks are all turn-driven, a
/// stopped return holds the whole instance, and `paused` and `step` are
/// served; in one with a run-driven Block, taking any hold is `conflict`,
/// and a stopped return stops its Block alone, as before holds.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_driven_block_keeps_holds_off_its_instance() {
    for mixed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        write_pair(dir.path());
        let runtime = runtime_with(builtins_config(), ScriptedStdio::interactive());
        let mut mgmt = runtime
            .management_store(dir.path())
            .with_imports(eager_import());
        put(
            &mut mgmt,
            "instances",
            pair_def(mixed, &["100000", "600000", "3000"], &["3000000", "0"]),
        )
        .await
        .unwrap();
        // The boundary's status is reported before its stop hold is
        // visible (spec 16): a held instance is waited for, not caught
        // in between.
        let c = turn_when(&mut mgmt, "held/c", |t| {
            status_is("stopped")(t) && (mixed || field(t, "held") == Some(Value::Bool(true)))
        })
        .await;
        assert_eq!(stamp_of(&c), 3000);
        assert_eq!(
            field(&c, "held"),
            Some(Value::Bool(!mixed)),
            "mixed {mixed}"
        );
        // Whether `p` still runs while `c` is stopped.
        if mixed {
            // It runs on: wait for it to move, however loaded the machine.
            let before = stamp_now(&mut mgmt, "held/p").await;
            turn_when(&mut mgmt, "held/p", |t| {
                field(t, "stamp").is_some() && stamp_of(t) > before
            })
            .await;
        } else {
            // `c`'s stop hold alone (nothing else is held yet) freezes `p`:
            // a turn of `p` in flight when the hold came may still finish,
            // and no other starts. `p` runs on without pause when it can,
            // so a hold that did not hold it would show many turns over
            // two windows; load only makes a pass likelier, never a false
            // failure. Its turn count, not its stamp: on a loaded machine
            // `c` can stop before `p` has run a turn, leaving no stamp.
            let p_turns = || block_at("held/p", "turn");
            let before = turns_of(&get(&mut mgmt, &p_turns()).await.unwrap());
            for _ in 0..2 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let after = turns_of(&get(&mut mgmt, &p_turns()).await.unwrap());
                assert!(
                    after <= before + 1,
                    "p ran while its instance was held: {before} -> {after}"
                );
            }
        }

        let paused = put(
            &mut mgmt,
            "instances/outstanding/0/paused",
            serde_json::json!(true),
        )
        .await;
        let step = put(
            &mut mgmt,
            &block_at("held/c", "step"),
            serde_json::json!({"budget": 1}),
        )
        .await;
        if mixed {
            for refused in [paused.unwrap_err(), step.unwrap_err()] {
                assert!(
                    matches!(&refused, Error::Conflict { message } if message.contains("held/k")),
                    "{refused}"
                );
            }
        } else {
            paused.unwrap();
            step.unwrap();
            put(
                &mut mgmt,
                "instances/outstanding/0/paused",
                serde_json::json!(false),
            )
            .await
            .unwrap();
            let c = get(&mut mgmt, &block_at("held/c", "turn")).await.unwrap();
            assert_eq!(stamp_of(&c), 3001);
        }
        // Resumed, `c` runs on in either.
        put(
            &mut mgmt,
            &block_at("held/c", "turn"),
            serde_json::json!({"resume": true}),
        )
        .await
        .unwrap();
        turn_when(&mut mgmt, "held/c", |t| stamp_of(t) > 3001).await;
        release(&mut mgmt).await;
    }
}

/// Spec 16, *Seek to a unit*: a pausing seek holds its instance from the
/// start. The target lands at its stamp; every other Block replays on to
/// its next boundary (rounding a horizon inside a turn up to the turn's
/// turned line) and waits there. Releasing the management hold
/// (`paused false`) hands off live. In an instance with a run-driven Block
/// nothing is held: the target waits for its shutdown, as before holds.
#[tokio::test(flavor = "multi_thread")]
async fn a_pausing_seek_holds_its_instance_until_released() {
    for mixed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        write_pair(dir.path());
        // Record both counters to their ends.
        let (transcripts, provider) = shared_transcripts();
        let record = runtime_with(
            builtins_config().with_transcripts(TranscriptMode::Record(provider.clone())),
            ScriptedStdio::interactive(),
        );
        let mut mgmt = record
            .management_store(dir.path())
            .with_imports(eager_import());
        let def = pair_def(mixed, &["20000", "0"], &["20000", "0"]);
        put(&mut mgmt, "instances", def.clone()).await.unwrap();
        turn_when(&mut mgmt, "held/c", status_is("finished")).await;
        turn_when(&mut mgmt, "held/p", status_is("finished")).await;
        release(&mut mgmt).await;
        drop(mgmt);
        drop(record);

        // `p`'s horizon: three operations into its fourth turn. Rounded up,
        // it is past that turn's turned line, at that line's stamp.
        let p_ops = ops_of(&transcripts, "held/p").await;
        let turn_at: Vec<usize> = p_ops
            .iter()
            .enumerate()
            .filter(|(_, l)| op_of(l) == "turn")
            .map(|(i, _)| i)
            .collect();
        let horizon = turn_at[3] + 3;
        let turned = horizon
            + p_ops[horizon..]
                .iter()
                .position(|l| op_of(l) == "turned")
                .unwrap();
        let boundary = match field(&p_ops[turned], "stamp") {
            Some(Value::Integer(n)) => n as u64,
            other => panic!("{other:?}"),
        };

        let session = memory_log();
        let seek = runtime_with(
            builtins_config()
                .with_session_log(session.clone())
                .with_transcripts(TranscriptMode::SeekStamp {
                    unit: None,
                    provider: provider.clone(),
                    target: "held/c".into(),
                    stamp: 7500,
                    pause: true,
                    to: Arc::new(move |key: &str| (key == "held/p").then_some(horizon as u64)),
                }),
            ScriptedStdio::interactive(),
        );
        let mut mgmt = seek
            .management_store(dir.path())
            .with_imports(eager_import());
        put(&mut mgmt, "instances", def).await.unwrap();
        let c = turn_when(&mut mgmt, "held/c", |t| {
            field(t, "stamp").is_some() && stamp_of(t) == 7500
        })
        .await;
        assert_eq!(field(&c, "held"), Some(Value::Bool(!mixed)));
        let paused = get(&mut mgmt, "instances/outstanding/0/paused").await;
        assert_eq!(paused, Some(Value::Bool(!mixed)), "mixed {mixed}");
        if !mixed {
            turn_when(&mut mgmt, "held/p", |t| {
                field(t, "stamp").is_some() && stamp_of(t) == boundary
            })
            .await;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        let c = get(&mut mgmt, &block_at("held/c", "turn")).await.unwrap();
        assert_eq!(stamp_of(&c), 7500, "the target ran on before a release");
        if !mixed {
            let p = get(&mut mgmt, &block_at("held/p", "turn")).await.unwrap();
            assert_eq!(stamp_of(&p), boundary, "another Block ran a live turn");
        }
        if !mixed {
            // Landed, the target replays nothing more: pausing again is
            // accepted (and changes nothing).
            put(
                &mut mgmt,
                "instances/outstanding/0/paused",
                serde_json::json!(true),
            )
            .await
            .expect("a landed seek's instance can be paused");
        }
        // The release through the store.
        put(
            &mut mgmt,
            "instances/outstanding/0/paused",
            serde_json::json!(false),
        )
        .await
        .unwrap();
        if mixed {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let c = get(&mut mgmt, &block_at("held/c", "turn")).await.unwrap();
            assert_eq!(stamp_of(&c), 7500, "only shutdown releases a mixed pause");
        } else {
            turn_when(&mut mgmt, "held/c", |t| stamp_of(t) > 7500).await;
            turn_when(&mut mgmt, "held/p", |t| stamp_of(t) > boundary).await;
        }
        release(&mut mgmt).await;
        drop(mgmt);
        drop(seek);
        if !mixed {
            // The turn `p`'s horizon fell inside was replayed whole: its
            // draw at 4000 (the fourth) came from the transcript, not live.
            let draws: Vec<bool> = read_log(&session)
                .await
                .unwrap()
                .iter()
                .filter(|w| {
                    field(w, "block") == Some(Value::from("held/p"))
                        && field(w, "path") == Some(Value::from("iso/random/int"))
                })
                .map(|w| field(w, "entry").is_some())
                .collect();
            assert_eq!(draws[..4], [true; 4], "{draws:?}");
        }
    }
}

/// Spec 16, *Holds*: once `paused true` answers, the held Blocks' `turn`
/// is current (their last turn recorded and reported) and stays put.
#[tokio::test(flavor = "multi_thread")]
async fn a_pause_answers_with_every_turn_reported() {
    let dir = tempfile::tempdir().unwrap();
    let (_transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider)),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = runtime.management_store(dir.path());
    let wat = counter_wat();
    spawn(
        &mut mgmt,
        dir.path(),
        &[("c", &wat, &["100000000", "0"])],
        &[],
        &[],
    )
    .await;
    stamp_now(&mut mgmt, "held/c").await;
    for _ in 0..150 {
        put(
            &mut mgmt,
            "instances/outstanding/0/paused",
            serde_json::json!(true),
        )
        .await
        .unwrap();
        let first = get(&mut mgmt, &block_at("held/c", "turn")).await.unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
        let later = get(&mut mgmt, &block_at("held/c", "turn")).await.unwrap();
        assert_eq!(
            first, later,
            "the pause answered before the turn was reported"
        );
        put(
            &mut mgmt,
            "instances/outstanding/0/paused",
            serde_json::json!(false),
        )
        .await
        .unwrap();
    }
    release(&mut mgmt).await;
}

/// The counter, but a zero-budget (serve) turn returns 2 (finished).
fn counter_serving_finished() -> String {
    counter_serving_idle().replace(
        "(select (i32.const 1) (local.get $result)",
        "(select (i32.const 2) (local.get $result)",
    )
}

/// Spec 16, *Ordinary and interleaved turns* and *Holds*: a Block that a
/// serve turn finished gets no more turns, so a Request its instance's turns
/// make of it while the instance is still held fails `conflict` at once,
/// rather than waiting for the release that waits on the caller.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_finished_by_a_serve_turn_fails_later_calls_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let (transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider)),
        ScriptedStdio::interactive(),
    );
    let finisher = counter_serving_finished();
    let mut mgmt = caller_and_peer(&runtime, dir.path(), &finisher, "100000").await;
    // `p`'s serve turn for the read at 500 returned 2; the read at 1000
    // fails at once.
    put(
        &mut mgmt,
        &block_at("held/c", "step"),
        serde_json::json!({"budget": 499}),
    )
    .await
    .unwrap();
    // A checkpoint asks `p` where it waits for the release (spec 16): it
    // answers, refusing — it has finished — rather than leaving the
    // capture waiting on it.
    let refused = put(
        &mut mgmt,
        "instances/outstanding/0/checkpoints",
        serde_json::json!({}),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&refused, Error::Conflict { message } if message.contains("finished")),
        "{refused}"
    );
    release(&mut mgmt).await;
    drop(mgmt);
    drop(runtime);
    let reads = peer_reads(&ops_of(&transcripts, "held/c").await);
    assert!(field(&reads[0], "found").is_some(), "{reads:?}");
    assert_eq!(
        field(&reads[1], "failed/kind"),
        Some(Value::from("conflict")),
        "{reads:?}"
    );
}

/// Spec 16, *Holds* (time stands still while held): a watch whose target
/// becomes ready while the instance is held posts nothing until the
/// release, and `iso/time/monotonic` does not move across a held wait.
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_freezes_watches_and_the_clock() {
    let dir = tempfile::tempdir().unwrap();
    let stdio = ScriptedStdio::interactive();
    let (transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider)),
        stdio.clone(),
    );
    let mut mgmt = runtime.management_store(dir.path());
    let pending = "iso/server/requests/pending";
    let wat = prober(&[
        (
            &[Step::Write(
                "iso/watches",
                r#"{"path":"iso/console/ready","tag":"w"}"#,
            )],
            3,
        ),
        (&[Step::Read(pending), Step::Read("iso/time/monotonic")], 0),
        (&[Step::Read("iso/time/monotonic")], 0),
        (&[], 1),
        (&[Step::Read(pending)], 2),
    ]);
    spawn(&mut mgmt, dir.path(), &[("c", &wat, &[])], &[], &[]).await;
    turn_when(&mut mgmt, "held/c", status_is("stopped")).await;
    // The watch's target is ready while the instance is held.
    stdio.push("x");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let step = || serde_json::json!({"budget": 1});
    put(&mut mgmt, &block_at("held/c", "step"), step())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    put(&mut mgmt, &block_at("held/c", "step"), step())
        .await
        .unwrap();
    put(
        &mut mgmt,
        &block_at("held/c", "turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    turn_when(&mut mgmt, "held/c", status_is("finished")).await;
    release(&mut mgmt).await;
    drop(mgmt);
    drop(runtime);
    let ops = ops_of(&transcripts, "held/c").await;
    let answers = |path: &str| -> Vec<Value> {
        ops.iter()
            .filter(|l| op_of(l) == "read" && field(l, "path") == Some(Value::from(path)))
            .map(|l| field(l, "answer/found/parsed").unwrap())
            .collect()
    };
    let mailbox = answers(pending);
    assert_eq!(mailbox[0], Value::Array(Vec::new()), "posted while held");
    assert!(
        matches!(&mailbox[1], Value::Array(events) if events.len() == 1),
        "{mailbox:?}"
    );
    let clock: Vec<i64> = answers("iso/time/monotonic")
        .iter()
        .map(|v| match v {
            Value::Integer(n) => *n,
            other => panic!("{other:?}"),
        })
        .collect();
    assert!(clock[1] >= clock[0], "the clock went backwards: {clock:?}");
    let moved = Duration::from_nanos((clock[1] - clock[0]) as u64);
    assert!(
        moved < Duration::from_millis(100),
        "the clock moved {moved:?} while held"
    );
}

/// Spec 16, *Holds*: an idle Block's wake set is disarmed while its instance
/// is held and armed again at the release — its watch's wait is dropped and
/// started anew.
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_disarms_an_idle_wake_set_until_released() {
    let dir = tempfile::tempdir().unwrap();
    let waited = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let lensed = featherweight_runtime::async_host_store(Lensed {
        waited: waited.clone(),
    })
    .with_meta_lens();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let mut mgmt = runtime
        .management_store(dir.path())
        .with_imports(HashMap::from([("host".to_string(), lensed)]));
    let wat = prober(&[(
        &[Step::Write(
            "iso/turn/wake",
            r#"{"watches":[{"path":"services/host/wait","tag":"h"}]}"#,
        )],
        1,
    )]);
    spawn(
        &mut mgmt,
        dir.path(),
        &[("c", &wat, &[])],
        &["c:/services/host -> $host"],
        &["host"],
    )
    .await;
    let armed = |n: usize| {
        let waited = waited.clone();
        async move {
            tokio::time::timeout(HANG_GUARD, async {
                while waited.load(std::sync::atomic::Ordering::SeqCst) < n {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("the wake set was not armed {n} times"));
        }
    };
    armed(1).await;
    put(
        &mut mgmt,
        "instances/outstanding/0/paused",
        serde_json::json!(true),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(waited.load(std::sync::atomic::Ordering::SeqCst), 1);
    put(
        &mut mgmt,
        "instances/outstanding/0/paused",
        serde_json::json!(false),
    )
    .await
    .unwrap();
    armed(2).await;
    release(&mut mgmt).await;
}

/// Spec 16, *Holds*: a step runs only once its hold is established — never
/// while another Block's ordinary turn is in flight.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_waits_for_every_turn_in_flight() {
    let dir = tempfile::tempdir().unwrap();
    write_pair(dir.path());
    // `c` idles with no wake set after every turn, steps included, so
    // every turn after its first is a step; `p` runs on.
    const STEPS: usize = 20;
    let idler: Vec<(&[Step], i32)> = vec![(&[], 1); STEPS + 4];
    std::fs::write(
        dir.path().join("c.wasm"),
        wat::parse_str(prober(&idler)).unwrap(),
    )
    .unwrap();
    let session = memory_log();
    let (_transcripts, provider) = shared_transcripts();
    // Seeded: `p`'s idle deadlines complete at once on the virtual clock,
    // so it is nearly always mid-turn.
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 3 })
            .with_transcripts(TranscriptMode::Record(provider))
            .with_session_log(session.clone()),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = runtime
        .management_store(dir.path())
        .with_imports(eager_import());
    put(
        &mut mgmt,
        "instances",
        pair_def(false, &[], &["100000000", "0"]),
    )
    .await
    .unwrap();
    turn_when(&mut mgmt, "held/c", status_is("idle")).await;
    stamp_now(&mut mgmt, "held/p").await;
    for _ in 0..STEPS {
        put(
            &mut mgmt,
            &block_at("held/c", "step"),
            serde_json::json!({"budget": 1}),
        )
        .await
        .unwrap();
    }
    release(&mut mgmt).await;
    drop(mgmt);
    drop(runtime);
    // At each of `c`'s step turns (every turn after its first, until the
    // release's shutdown wakes it), `p` has returned every turn it began.
    let witnesses = read_log(&session).await.unwrap();
    let mut open = 0i64;
    let mut c_turns = 0;
    for w in &witnesses {
        let p = field(w, "block") == Some(Value::from("held/p"));
        let op = field(w, "op").unwrap();
        if p && op == Value::from("turn") {
            open += 1;
        } else if p && op == Value::from("turned") {
            open -= 1;
        } else if !p && op == Value::from("turn") {
            c_turns += 1;
            if c_turns > STEPS + 1 {
                break;
            }
            assert!(
                c_turns == 1 || open == 0,
                "step {} of c began while p's turn was in flight",
                c_turns - 1
            );
        }
    }
    assert!(c_turns > STEPS, "{c_turns}");
}

/// Spec 16, *Holds*: a step requested from inside the instance that fails
/// when it runs (here, its Block finished first) reads as
/// `"step": {"failed": …}` in the Block's `turn`.
#[tokio::test(flavor = "multi_thread")]
async fn a_deferred_step_that_fails_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let mgmt = runtime.management_store(dir.path());
    let mut mgmt = mgmt
        .clone()
        .with_imports(HashMap::from([("manage".to_string(), mgmt.host_store())]));
    let step = format!(
        "services/manage/instances/self/blocks/{}/step",
        PathComponent::encode("held/c")
    );
    // Its second turn (a step of a Block before its first turn returned is
    // refused) asks for a step and finishes before the step can run.
    let wat = prober(&[(&[], 0), (&[Step::Write(&step, r#"{"budget":1}"#)], 2)]);
    spawn(
        &mut mgmt,
        dir.path(),
        &[("c", &wat, &[])],
        &["c:/services/manage -> $manage"],
        &["manage"],
    )
    .await;
    let turn = turn_when(&mut mgmt, "held/c", |t| field(t, "step/failed").is_some()).await;
    assert_eq!(field(&turn, "status"), Some(Value::from("finished")));
    release(&mut mgmt).await;
}

// === Review round 2 ===

/// The answers a Block's transcript holds for its reads of `path`.
fn read_answers(ops: &[Value], path: &str) -> Vec<Value> {
    ops.iter()
        .filter(|l| op_of(l) == "read" && field(l, "path") == Some(Value::from(path)))
        .map(|l| field(l, "answer/found/parsed").unwrap())
        .collect()
}

fn integer(value: &Value) -> i64 {
    match value {
        Value::Integer(n) => *n,
        Value::Unsigned(n) => *n as i64,
        other => panic!("{other:?}"),
    }
}

/// Spec 16, *Holds* (time stands still while held), under `Simulation`:
/// while one instance is held, another idles to a deadline and the
/// scheduler passes time; the held instance's clock does not move, and its
/// timer keeps its remaining span — it fires a span after it was armed in
/// the held Block's own time, not at once at the release.
#[tokio::test(flavor = "multi_thread")]
async fn held_time_stands_still_under_simulation() {
    let dir = tempfile::tempdir().unwrap();
    let (transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Simulation { seed: 4 })
            .with_transcripts(TranscriptMode::Record(provider)),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = runtime.management_store(dir.path());
    let now = "iso/time/monotonic";
    let wat = prober(&[
        (
            &[
                Step::Read(now),
                Step::Write("iso/timers", r#"{"ms":100,"tag":"t"}"#),
            ],
            3,
        ),
        (&[Step::Read(now)], 0),
        (&[Step::Read(now)], 0),
        (&[], 1),
        (&[Step::Read(now)], 2),
    ]);
    spawn(&mut mgmt, dir.path(), &[("c", &wat, &[])], &[], &[]).await;
    turn_when(&mut mgmt, "held/c", status_is("stopped")).await;
    let step = || serde_json::json!({"budget": 1});
    put(&mut mgmt, &block_at("held/c", "step"), step())
        .await
        .unwrap();
    // Another instance idles to a 200 ms deadline: the scheduler passes
    // time while `held` stands still.
    std::fs::write(
        dir.path().join("o.wasm"),
        wat::parse_str(counter_wat()).unwrap(),
    )
    .unwrap();
    put(
        &mut mgmt,
        "instances",
        serde_json::json!({
            "assembly": "other",
            "blocks": {"c": {"artifact": "o.wasm", "args": ["6000", "200"]}},
            "public": "c",
        }),
    )
    .await
    .unwrap();
    let other = format!(
        "instances/outstanding/1/blocks/{}/turn",
        PathComponent::encode("other/c")
    );
    let deadline = tokio::time::Instant::now() + HANG_GUARD;
    while get(&mut mgmt, &other)
        .await
        .and_then(|t| field(&t, "status"))
        != Some(Value::from("finished"))
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the other instance never finished"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    put(&mut mgmt, &block_at("held/c", "step"), step())
        .await
        .unwrap();
    put(
        &mut mgmt,
        &block_at("held/c", "turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    turn_when(&mut mgmt, "held/c", status_is("finished")).await;
    release(&mut mgmt).await;
    drop(mgmt);
    drop(runtime);
    let clock: Vec<i64> = read_answers(&ops_of(&transcripts, "held/c").await, now)
        .iter()
        .map(integer)
        .collect();
    assert_eq!(clock.len(), 4, "{clock:?}");
    let ms = |ns: i64| Duration::from_nanos(ns.max(0) as u64);
    assert!(
        ms(clock[2] - clock[1]) < Duration::from_millis(10),
        "the held clock moved: {clock:?}"
    );
    assert!(
        ms(clock[3] - clock[0]) < Duration::from_millis(150),
        "the timer fired late or at the release: {clock:?}"
    );
}

/// Spec 16, *Declared caches*: a Block's `turn` lists the caches its
/// manifest declares, as declared; one that declares none lists none.
#[tokio::test(flavor = "multi_thread")]
async fn a_blocks_turn_lists_its_declared_caches() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let idler = |manifest: &str| {
        literal_module(
            manifest,
            &[],
            r#"(func (export "turn") (param i64) (result i32) (i32.const 1))"#,
        )
    };
    let cached = idler(r#"{"turn":{"unit":"turns"},"caches":[{"first":1,"pages":1}]}"#);
    let (mut mgmt, _assembly, handle) =
        instantiate_managed(&runtime, dir.path(), &cached, &[]).await;
    let turn = turn_when(&mut mgmt, "turns/c", status_is("idle")).await;
    let caches = Value::Array(vec![Value::Map(
        [
            ("first".to_string(), Value::Unsigned(1)),
            ("pages".to_string(), Value::Unsigned(1)),
        ]
        .into(),
    )]);
    assert_eq!(field(&turn, "caches"), Some(caches));
    put(&mut mgmt, &handle, serde_json::Value::Null)
        .await
        .unwrap();

    // Refused at load: caches that cover its whole (2-page) memory, reach
    // past it, or overlap.
    let engine = featherweight_runtime::CoreWasmEngine::new(1).unwrap();
    for caches in [
        r#"[{"first":0,"pages":2}]"#,
        r#"[{"first":1,"pages":2}]"#,
        r#"[{"first":0,"pages":1},{"first":0,"pages":1}]"#,
    ] {
        let manifest = format!(r#"{{"turn":{{"unit":"turns"}},"caches":{caches}}}"#);
        let error = engine
            .prepare(wat::parse_str(idler(&manifest)).unwrap())
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                featherweight_runtime::RuntimeError::Store(Error::InvalidArgument { .. })
            ),
            "{caches}: {error}"
        );
    }

    let plain = idler(TURNS_MANIFEST);
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let (mut mgmt, _assembly, handle) =
        instantiate_managed(&runtime, dir.path(), &plain, &[]).await;
    let turn = turn_when(&mut mgmt, "turns/c", status_is("idle")).await;
    assert_eq!(field(&turn, "caches"), None);
    put(&mut mgmt, &handle, serde_json::Value::Null)
        .await
        .unwrap();
}

/// Spec 16, *Controlling turns*: a failed public Block's instance reads
/// `state: "failed"` with its `error` (`{kind, message}`), as its `turn`
/// does; an instance that stopped cleanly reads no `error`.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_block_reads_its_error_through_the_management_store() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let trapper = literal_module(
        TURNS_MANIFEST,
        &[],
        r#"(func (export "turn") (param i64) (result i32) unreachable)"#,
    );
    let (mut mgmt, _assembly, handle) =
        instantiate_managed(&runtime, dir.path(), &trapper, &[]).await;
    let turn = turn_when(&mut mgmt, "turns/c", status_is("failed")).await;
    let error = field(&turn, "error").expect("the failure");
    let instance = get(&mut mgmt, &handle).await.unwrap();
    assert_eq!(field(&instance, "state"), Some(Value::from("failed")));
    assert_eq!(field(&instance, "error"), Some(error.clone()));
    assert_eq!(field(&error, "kind"), Some(Value::from("other")));
    assert!(
        matches!(field(&error, "message"), Some(Value::String(m)) if m.contains("unreachable")),
        "{error:?}"
    );
    // Navigable, as any field of the handle.
    assert_eq!(
        get(&mut mgmt, &format!("{handle}/error/kind"))
            .await
            .unwrap(),
        Value::from("other")
    );

    let (mut mgmt, assembly, handle) =
        instantiate_managed(&runtime, dir.path(), &counter_wat(), &["3"]).await;
    finish(assembly).await;
    let instance = get(&mut mgmt, &handle).await.unwrap();
    assert_eq!(field(&instance, "state"), Some(Value::from("stopped")));
    assert_eq!(field(&instance, "error"), None);
}

/// Spec 16, *Holds*: a nested assembly's failing Block shuts its siblings
/// down, which releases nothing: only the instance's own shutdown does, so
/// the instance can still be held.
#[tokio::test(flavor = "multi_thread")]
async fn a_nested_blocks_failure_leaves_its_instance_holdable() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let mut mgmt = runtime.management_store(dir.path());
    let idler: Vec<(&[Step], i32)> = vec![(&[], 1); 4];
    let idler = wat::parse_str(prober(&idler)).unwrap();
    std::fs::write(dir.path().join("c.wasm"), &idler).unwrap();
    std::fs::write(dir.path().join("ok.wasm"), &idler).unwrap();
    let trapper = literal_module(
        TURNS_MANIFEST,
        &[],
        r#"(func (export "turn") (param i64) (result i32) unreachable)"#,
    );
    std::fs::write(
        dir.path().join("bad.wasm"),
        wat::parse_str(trapper).unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("sub.json"),
        serde_json::json!({
            "assembly": "sub",
            "blocks": {"bad": "bad.wasm", "ok": "ok.wasm"},
            "public": "bad",
        })
        .to_string(),
    )
    .unwrap();
    put(
        &mut mgmt,
        "instances",
        serde_json::json!({
            "assembly": "held",
            "blocks": {"c": "c.wasm", "sub": "sub.json"},
            "public": "c",
        }),
    )
    .await
    .unwrap();
    // A failed Block reads `failed`, and why (zaqaru prototype, problem 4).
    let bad = turn_when(&mut mgmt, "held/sub/bad", status_is("failed")).await;
    let error = field(&bad, "error").expect("the failure");
    assert_eq!(field(&error, "kind"), Some(Value::from("other")));
    assert!(
        matches!(field(&error, "message"), Some(Value::String(m)) if m.contains("unreachable")),
        "{error:?}"
    );
    turn_when(&mut mgmt, "held/c", status_is("idle")).await;
    let c = get(&mut mgmt, &block_at("held/c", "turn")).await.unwrap();
    assert_eq!(field(&c, "error"), None);
    put(
        &mut mgmt,
        "instances/outstanding/0/paused",
        serde_json::json!(true),
    )
    .await
    .expect("the instance is still holdable");
    let c = get(&mut mgmt, &block_at("held/c", "turn")).await.unwrap();
    assert_eq!(field(&c, "held"), Some(Value::Bool(true)));
    release(&mut mgmt).await;
}

/// A native Block that reads its peer's `count` three times and keeps the
/// last answer: at least the later reads reach the peer once it stopped.
struct Asker(Answer);

/// The answer an [`Asker`] kept, once it has one.
type Answer = Arc<Mutex<Option<Result<Option<Record>, Error>>>>;

impl featherweight_runtime::NativeBlock for Asker {
    fn run(&mut self, ns: &mut featherweight_runtime::Namespace) -> Result<(), Error> {
        let mut last = None;
        for _ in 0..3 {
            last = Some(ns.read(&path!("services/peer/count")));
        }
        *self.0.lock().unwrap() = last;
        Ok(())
    }
}

/// Spec 16, *Holds* (run-driven Blocks): in an instance that cannot be held,
/// a Block that returned `stopped` stops alone, and serves the calls its
/// instance's Blocks make of it meanwhile — a turn-driven caller's and a
/// run-driven one's alike — in serve turns, so neither waits for its
/// release.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_stopped_alone_serves_its_instances_calls() {
    // With a turn-driven caller beside the run-driven one; then the
    // run-driven one alone (the caller's serve turns would also drain its
    // requests).
    for with_caller in [true, false] {
        stopped_alone_serves(with_caller).await;
    }
}

async fn stopped_alone_serves(with_caller: bool) {
    let dir = tempfile::tempdir().unwrap();
    let asked = Arc::new(Mutex::new(None));
    let mut config = config();
    let answer = asked.clone();
    config.register_builtin(
        "asker",
        Arc::new(move || {
            Box::new(Asker(answer.clone())) as Box<dyn featherweight_runtime::NativeBlock>
        }),
    );
    let runtime = runtime_with(config, ScriptedStdio::interactive());
    let mut mgmt = runtime
        .management_store(dir.path())
        .with_imports(eager_import());
    std::fs::write(
        dir.path().join("c.wasm"),
        wat::parse_str(caller_wat()).unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("p.wasm"),
        wat::parse_str(counter_wat()).unwrap(),
    )
    .unwrap();
    let mut def = serde_json::json!({
        "assembly": "held",
        "blocks": {
            "c": {"artifact": "c.wasm", "args": ["100000", "600000"]},
            "p": {"artifact": "p.wasm", "args": ["100000", "600000", "0"]},
            "k": "builtin:asker",
        },
        "public": "k",
        "imports": {"scratch": "an instanced import"},
        "wiring": [
            "c:/services/peer -> p",
            "k:/services/peer -> p",
            "c:/scratch -> $scratch",
        ],
    });
    if !with_caller {
        def["blocks"].as_object_mut().unwrap().remove("c");
        def["wiring"] = serde_json::json!(["k:/services/peer -> p"]);
        def.as_object_mut().unwrap().remove("imports");
    }
    put(&mut mgmt, "instances", def).await.unwrap();
    // `c` calls `p` every 500 ticks; `p` is stopped alone from its start.
    if with_caller {
        turn_when(&mut mgmt, "held/c", |t| {
            field(t, "stamp").is_some() && stamp_of(t) >= 3000
        })
        .await;
    }
    turn_when(&mut mgmt, "held/p", status_is("stopped")).await;
    let p = get(&mut mgmt, &block_at("held/p", "turn")).await.unwrap();
    assert_eq!(field(&p, "status"), Some(Value::from("stopped")));
    assert_eq!(field(&p, "held"), Some(Value::Bool(false)));
    let deadline = tokio::time::Instant::now() + HANG_GUARD;
    loop {
        if let Some(answer) = asked.lock().unwrap().as_ref() {
            assert!(matches!(answer, Ok(Some(_))), "{answer:?}");
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the run-driven call waited"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    release(&mut mgmt).await;
}

/// Spec 16, *Seek to a unit*: a pausing seek whose target cannot land (its
/// recording ends short of the stamp) is refused — the target's run fails —
/// and the instance stays held at its other Blocks' boundaries, releasable
/// like any pause.
#[tokio::test(flavor = "multi_thread")]
async fn a_pausing_seek_that_cannot_land_stays_paused() {
    let dir = tempfile::tempdir().unwrap();
    write_pair(dir.path());
    let def = || {
        let mut def = pair_def(false, &["3000", "0"], &["100000", "0"]);
        def["failure"] = serde_json::json!({"c": "isolate"});
        def
    };
    let (transcripts, provider) = shared_transcripts();
    let record = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = record
        .management_store(dir.path())
        .with_imports(eager_import());
    put(&mut mgmt, "instances", def()).await.unwrap();
    turn_when(&mut mgmt, "held/c", status_is("finished")).await;
    turn_when(&mut mgmt, "held/p", |t| turns_of(t) >= 6).await;
    release(&mut mgmt).await;
    drop(mgmt);
    drop(record);
    let p_ops = ops_of(&transcripts, "held/p").await;
    let turn_at: Vec<usize> = p_ops
        .iter()
        .enumerate()
        .filter(|(_, l)| op_of(l) == "turn")
        .map(|(i, _)| i)
        .collect();
    let horizon = turn_at[3] + 3;
    let turned = horizon
        + p_ops[horizon..]
            .iter()
            .position(|l| op_of(l) == "turned")
            .unwrap();
    let boundary = integer(&field(&p_ops[turned], "stamp").unwrap()) as u64;

    let seek = runtime_with(
        config().with_transcripts(TranscriptMode::SeekStamp {
            unit: None,
            provider,
            target: "held/c".into(),
            stamp: 5000,
            pause: true,
            to: Arc::new(move |key: &str| (key == "held/p").then_some(horizon as u64)),
        }),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = seek
        .management_store(dir.path())
        .with_imports(eager_import());
    put(&mut mgmt, "instances", def()).await.unwrap();
    // The target's seek is refused: its run ends.
    turn_when(&mut mgmt, "held/c", status_is("failed")).await;
    turn_when(&mut mgmt, "held/p", |t| {
        field(t, "stamp").is_some() && stamp_of(t) == boundary
    })
    .await;
    assert_eq!(
        get(&mut mgmt, "instances/outstanding/0/paused").await,
        Some(Value::Bool(true))
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    let p = get(&mut mgmt, &block_at("held/p", "turn")).await.unwrap();
    assert_eq!(stamp_of(&p), boundary, "a held Block ran on");
    put(
        &mut mgmt,
        "instances/outstanding/0/paused",
        serde_json::json!(false),
    )
    .await
    .unwrap();
    turn_when(&mut mgmt, "held/p", |t| stamp_of(t) > boundary).await;
    release(&mut mgmt).await;
}

// === Review round 3 ===

/// Spec 16, *Holds*: once a seek has handed off, its instance can be
/// paused, although a lazy Block nothing called never ran (and so never
/// replayed) and another Block finished inside its replayed prefix.
#[tokio::test(flavor = "multi_thread")]
async fn a_seeks_instance_can_be_paused_after_its_hand_off() {
    let dir = tempfile::tempdir().unwrap();
    let wat = wat::parse_str(counter_wat()).unwrap();
    for name in ["c", "f", "l"] {
        std::fs::write(dir.path().join(format!("{name}.wasm")), &wat).unwrap();
    }
    // `c` idles for good at 5000; `f` (eager) finishes at 1000; `l` is
    // lazy, and nothing calls it.
    let def = serde_json::json!({
        "assembly": "held",
        "blocks": {
            "c": {"artifact": "c.wasm", "args": ["100000", "600000"]},
            "f": {"artifact": "f.wasm", "args": ["1000", "0"]},
            "l": {"artifact": "l.wasm", "args": ["1000", "0"]},
        },
        "public": "c",
        "imports": {"scratch": "an instanced import"},
        "wiring": ["f:/scratch -> $scratch"],
    });
    let (_transcripts, provider) = shared_transcripts();
    let record = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = record
        .management_store(dir.path())
        .with_imports(eager_import());
    put(&mut mgmt, "instances", def.clone()).await.unwrap();
    turn_when(&mut mgmt, "held/c", status_is("idle")).await;
    turn_when(&mut mgmt, "held/f", status_is("finished")).await;
    release(&mut mgmt).await;
    drop(mgmt);
    drop(record);

    // `c` goes live a few operations in; `f` replays its whole run.
    let seek = runtime_with(
        config().with_transcripts(TranscriptMode::Seek {
            provider,
            to: Arc::new(|key: &str| (key == "held/c").then_some(5)),
        }),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = seek
        .management_store(dir.path())
        .with_imports(eager_import());
    put(&mut mgmt, "instances", def).await.unwrap();
    turn_when(&mut mgmt, "held/f", status_is("finished")).await;
    turn_when(&mut mgmt, "held/c", status_is("idle")).await;
    put(
        &mut mgmt,
        "instances/outstanding/0/paused",
        serde_json::json!(true),
    )
    .await
    .expect("the instance can be paused once its seek handed off");
    release(&mut mgmt).await;
}

/// Spec 16, *The Management Store*: `instances/self` names the caller's own
/// instance and no other. Two instances spawned through one store: the
/// second pauses itself through `instances/self`, which holds it and
/// leaves the first alone; the host has no `instances/self`.
#[tokio::test(flavor = "multi_thread")]
async fn instances_self_names_only_the_callers_instance() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let mgmt = runtime.management_store(dir.path());
    let mut mgmt = mgmt
        .clone()
        .with_imports(HashMap::from([("manage".to_string(), mgmt.host_store())]));
    // `a` idles for good; `b` pauses its own instance at once.
    let idler: Vec<(&[Step], i32)> = vec![(&[], 1); 2];
    let pauser = prober(&[
        (
            &[Step::Write("services/manage/instances/self/paused", "true")],
            0,
        ),
        (&[], 2),
    ]);
    for (name, wat) in [("a", prober(&idler)), ("b", pauser)] {
        std::fs::write(
            dir.path().join(format!("{name}.wasm")),
            wat::parse_str(wat).unwrap(),
        )
        .unwrap();
        put(
            &mut mgmt,
            "instances",
            serde_json::json!({
                "assembly": name,
                "blocks": {name: format!("{name}.wasm")},
                "public": name,
                "imports": {"manage": "the management store"},
                "wiring": [format!("{name}:/services/manage -> $manage")],
            }),
        )
        .await
        .unwrap();
    }
    let deadline = tokio::time::Instant::now() + HANG_GUARD;
    while get(&mut mgmt, "instances/outstanding/1/paused").await != Some(Value::Bool(true)) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "b never paused itself"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        get(&mut mgmt, "instances/outstanding/0/paused").await,
        Some(Value::Bool(false)),
        "b's instances/self reached a"
    );
    assert_eq!(get(&mut mgmt, "instances/self").await, None);
    assert!(matches!(
        put(&mut mgmt, "instances/self/paused", serde_json::json!(true)).await,
        Err(Error::NotFound { .. })
    ));
    for id in [0, 1] {
        put(
            &mut mgmt,
            &format!("instances/outstanding/{id}"),
            serde_json::Value::Null,
        )
        .await
        .unwrap();
    }
}

// === Observation: the review round ===

/// [`clocker`] with every mutable global exported, so it is checkpointable
/// (spec 16: only a checkpointable Block is observed).
fn observable_clocker(wake: &str, turns: u32) -> String {
    clocker(wake, turns)
        .replace(
            "(global $bump (mut i32)",
            "(global $bump (export \"bump\") (mut i32)",
        )
        .replace(
            "(global $turns (mut i32)",
            "(global $turns (export \"turns\") (mut i32)",
        )
}

/// Review B1: under `Live`, a wake set's `iso/time/after/{ms}` instants are
/// fixed at the idle return, so a viewer pulling every 10 ms — each pull
/// an observation turn breaking the idle wait — does not delay a
/// `time/after/100` wake (it used to restart, and never fire). Ten waits
/// give even a loaded host time for several pulls; the old restart kept the
/// wake from firing at all, which the deadline catches, so the margins on
/// wall time are generous.
#[tokio::test(flavor = "multi_thread")]
async fn a_live_viewer_never_delays_a_time_wake() {
    let mut took = Vec::new();
    for viewed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_with(config(), ScriptedStdio::interactive());
        let wat = observable_clocker(
            r#"{"watches":[{"path":"iso/time/after/100","tag":"t"}]}"#,
            10,
        );
        std::fs::write(dir.path().join("c.wasm"), wat::parse_str(&wat).unwrap()).unwrap();
        let def = serde_json::json!({
            "assembly": "live", "blocks": {"c": {"artifact": "c.wasm"}}, "public": "c",
        });
        let (mgmt, instance, _) = spawn_def(&runtime, dir.path(), def).await;
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let viewer = viewed.then(|| {
            let (mut mgmt, done) = (mgmt.clone(), done.clone());
            tokio::spawn(async move {
                let mut posted = 0;
                while !done.load(std::sync::atomic::Ordering::SeqCst) {
                    let read = mgmt.read_detached(&at(&block_at("live/c", "observe/x")));
                    let _ = tokio::time::timeout(Duration::from_secs(1), read).await;
                    posted += 1;
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                posted
            })
        });
        let started = std::time::Instant::now();
        let finished = tokio::time::timeout(
            Duration::from_secs(15),
            instance.public_cell().wait_terminal(),
        )
        .await
        .is_ok();
        took.push(started.elapsed());
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(viewer) = viewer {
            assert!(viewer.await.unwrap() >= 3, "the viewer hardly pulled");
        }
        assert!(finished, "viewed {viewed}: the wake never fired");
        instance.shutdown(Duration::from_secs(2)).await;
    }
    // Ten 100 ms waits: restarted by every pull, they would take until the
    // deadline; fixed at the idle return, about as long as unviewed.
    assert!(
        took[1] < took[0] + Duration::from_secs(2),
        "the viewer delayed the wakes: {took:?}"
    );
}

/// Review S5: under `Seeded`, a hold that lands while an observation turn
/// runs (the turn broke the Block's idle wait) starts the wait afresh at
/// its release: time stood still while held, so the wake is not due at
/// once, as it would be had the wait counted from before the hold.
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_during_an_observation_starts_the_wait_afresh() {
    // An observation turn that takes a while: long enough to pause under.
    let wat = slow_observer(400_000_000);
    let dir = tempfile::tempdir().unwrap();
    let log = observation_log();
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 7 })
            .with_observation_log(log.clone()),
        ScriptedStdio::interactive(),
    );
    // Idle at 5000, its deadline 800 ms (virtual, waited in wall time) on.
    let (mut mgmt, _instance, handle) =
        instantiate_managed(&runtime, dir.path(), &wat, &["100000", "800"]).await;
    let idle = turn_when(&mut mgmt, "turns/c", status_is("idle")).await;
    let turns = turns_of(&idle);
    let observing = {
        let mut mgmt = mgmt.clone();
        tokio::spawn(async move { observe(&mut mgmt, "turns/c", "count").await })
    };
    // The pause lands while the observation turn runs.
    first_observation(&log).await;
    put(
        &mut mgmt,
        &format!("{handle}/paused"),
        serde_json::json!(true),
    )
    .await
    .unwrap();
    assert_eq!(observing.await.unwrap(), Some(Value::Integer(5000)));
    // Held well past the wait's span.
    tokio::time::sleep(Duration::from_millis(1000)).await;
    unpause(&mut mgmt, &handle).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let turn = get(&mut mgmt, &block_at("turns/c", "turn")).await.unwrap();
    assert_eq!(turns_of(&turn), turns, "the wake fired at the release");
    put(&mut mgmt, &handle, serde_json::Value::Null)
        .await
        .unwrap();
}

/// The counter with an observation turn that spins `spins` times once it
/// has read the Requests it is offered: one that takes a while. Its read
/// of `iso/server/observe/pending` is on the observation log before it
/// spins, so a test can tell the turn has taken its Requests.
fn slow_observer(spins: u32) -> String {
    let taken = "(local.set $end (i32.add (local.get $p) (i32.load (i32.const 393228))))";
    let wat = counter_wat();
    assert!(wat.contains(taken));
    wat.replace(
        taken,
        &format!(
            "{taken}\n    (block $spun (loop $spin (br_if $spun (i32.ge_u (local.get $tok) \
             (i32.const {spins}))) (local.set $tok (i32.add (local.get $tok) (i32.const 1))) \
             (br $spin)))\n    (local.set $tok (i32.const 0))"
        ),
    )
}

/// An observation log, and a wait for its first entry: an observation
/// turn's first operation.
fn observation_log() -> HostStore {
    host_store(LogStore::open(MemoryAppendBacking::new()).unwrap())
}

async fn first_observation(log: &HostStore) {
    tokio::time::timeout(HANG_GUARD, async {
        while read_log(log).await.unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("no observation turn began");
}

/// Review R2-N2: a Block waiting at a pausing seek's landing serves no
/// observation once its instance was shut down while held — it would be a
/// live view of an instance that runs nothing more. One posted after the
/// shutdown (the instance no longer held, so straight to the Block) while
/// an earlier, slow one still runs fails `conflict`.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_shutdown_serves_no_pending_observation() {
    let wat = slow_observer(1_000_000_000);
    let def = serde_json::json!({
        "assembly": "turns",
        "blocks": {"c": {"artifact": "c.wasm", "args": ["12000"]}},
        "public": "c",
    });
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("c.wasm"), wat::parse_str(&wat).unwrap()).unwrap();
    let (_, provider) = shared_transcripts();
    let record = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 7 })
            .with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = record.management_store(dir.path());
    let handle = put(&mut mgmt, "instances", def.clone()).await.unwrap();
    finish(mgmt.instance(&handle).unwrap()).await;

    let log = observation_log();
    let seek = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 7 })
            .with_transcripts(TranscriptMode::SeekStamp {
                unit: None,
                provider: provider.clone(),
                target: "turns/c".to_string(),
                stamp: 3000,
                pause: true,
                to: Arc::new(|_: &str| None),
            })
            .with_observation_log(log.clone()),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = seek.management_store(dir.path());
    let handle = put(&mut mgmt, "instances", def).await.unwrap();
    let instance = mgmt.instance(&handle).unwrap();
    stamp_reaches(&instance.public_cell(), 3000).await;
    let slow = {
        let mut mgmt = mgmt.clone();
        tokio::spawn(async move { observe(&mut mgmt, "turns/c", "count").await })
    };
    // The slow turn has taken its Requests: the next one waits for it.
    first_observation(&log).await;
    instance.request_shutdown();
    let pending = mgmt.read_detached(&at(&block_at("turns/c", "observe/count")));
    let pending = tokio::time::timeout(HANG_GUARD, pending)
        .await
        .expect("the observation wedged");
    assert!(
        matches!(pending, Err(Error::Conflict { .. })),
        "served after a held shutdown: {pending:?}"
    );
    assert_eq!(slow.await.unwrap(), Some(Value::Integer(3000)));
}

/// Review N4: observation turns are served live in every mode — at a
/// pausing seek's landing (still replaying), a host path declaring class
/// `observation` is read, as it is in a live run. (The `probe` variant
/// reads `services/obsv/value` where the counter reads its peer.)
#[tokio::test(flavor = "multi_thread")]
async fn a_replayed_observation_turn_reads_observation_paths() {
    let wat = counter_wat();
    let peer = "services/peer/count";
    assert!(wat.contains(peer));
    let wat = wat.replace(peer, "services/obsv/value");
    let obsv = || {
        let mut store = structfs_core_store::MemoryStore::new();
        store
            .write(&path!("value"), Record::parsed(Value::Integer(5)))
            .unwrap();
        let descriptor = structfs_serde_store::json_to_value(serde_json::json!({
            "readable": true, "writable": false, "blocking": false, "consuming": false,
            "class": "observation",
        }))
        .unwrap();
        store
            .write(&path!("meta/value"), Record::parsed(descriptor))
            .unwrap();
        HashMap::from([("obsv".to_string(), host_store(store).with_meta_lens())])
    };
    let def = serde_json::json!({
        "assembly": "turns",
        "blocks": {"c": {"artifact": "c.wasm", "args": ["12000"]}},
        "public": "c",
        "imports": {"obsv": "an observation store"},
        "wiring": ["c:/services/obsv -> $obsv"],
    });
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("c.wasm"), wat::parse_str(&wat).unwrap()).unwrap();
    let (_, provider) = shared_transcripts();
    let record = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 7 })
            .with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = record.management_store(dir.path()).with_imports(obsv());
    let handle = put(&mut mgmt, "instances", def.clone()).await.unwrap();
    finish(mgmt.instance(&handle).unwrap()).await;

    let seek = seek_runtime(&provider, 3000, true);
    let mut mgmt = seek.management_store(dir.path()).with_imports(obsv());
    let handle = put(&mut mgmt, "instances", def).await.unwrap();
    let cell = mgmt.instance(&handle).unwrap().public_cell();
    stamp_reaches(&cell, 3000).await;
    assert_eq!(
        observe(&mut mgmt, "turns/c", "probe").await,
        Some(Value::Array(
            [-2, -2, 0, -1].into_iter().map(Value::Integer).collect()
        ))
    );
    assert_eq!(
        observe(&mut mgmt, "turns/c", "count").await,
        Some(Value::Integer(3000))
    );
    put(&mut mgmt, &handle.to_string(), serde_json::Value::Null)
        .await
        .unwrap();
}

// === Units (spec 16, *The manifest*, *In any unit*; tests 33–49) ===

/// `turn-counter-units`: the counter with a second, coarse unit, `beats`.
fn units_wat() -> String {
    std::fs::read_to_string(fixtures_dir().join("turn-counter-units.wat")).unwrap()
}

/// The check `turn_limit` makes of its unit number, which the limittrap
/// variant replaces with a trap.
const LIMIT_CHECK: &str = "(if (i32.ne (local.get $unit) (i32.const 1)) (then (unreachable)))";

/// `turn-counter-units-limittrap`: it traps in `turn_limit`.
fn limittrap_wat() -> String {
    let wat = units_wat();
    assert!(wat.contains(LIMIT_CHECK));
    wat.replace(LIMIT_CHECK, "(unreachable)")
}

/// A stamp map's `(ticks, beats)`.
fn ticks_beats(stamp: &Value) -> (u64, u64) {
    let unit = |name: &str| integer(&field(stamp, name).expect("a stamp map")) as u64;
    (unit("ticks"), unit("beats"))
}

/// Spec 16 test 33: from several starting stamps — one inside a wake
/// turn's beat run — a turn limited in `beats` that returns `0`, then the
/// continuation toward the same target, and `turn(300)` with a limit in
/// `beats`, split, each reach the same stamps, memory hash, globals and
/// operations as one turn toward the nearer target. A limit inside a
/// coarse step stops at the first stopping point past it, and a
/// continuation budget computed from the counters runs nothing when the
/// counter is already past the target.
#[test]
fn split_turns_reach_the_same_state_in_every_unit() {
    const MAX: i64 = i64::MAX;
    // A fresh guest at `ticks` (and `run` beats into the wake turn's run
    // that follows the idle return there): the `woke` of its next turn.
    let reach = |ticks: i64, run: Option<i64>| {
        let mut guest = Guest::of(&units_wat());
        let mut first = "start";
        while guest.state().0 < ticks {
            let left = ticks - guest.state().0;
            first = match guest.turn(first, left) {
                0 => "budget",
                1 => "wake",
                other => panic!("turn returned {other}"),
            };
        }
        if let Some(run) = run {
            assert_eq!(first, "wake", "an idle return at {ticks}");
            let from = guest.counter("beat_stamp");
            guest.limit(1, run);
            assert_eq!(guest.turn("wake", MAX), 0);
            assert_eq!(guest.counter("beat_stamp"), from + run, "inside the run");
            assert_eq!(guest.state().0, ticks, "the run spends no ticks");
            first = "budget";
        }
        guest.take_ops();
        (guest, first)
    };
    // Toward `targets` (a tick budget, a beat limit), in one turn or in
    // turns ended first by `first_cut`, each continuation's targets the
    // whole's less what was spent, by the counters.
    let toward = |start: (i64, Option<i64>), budget: i64, beats: i64, cut: Option<(i64, i64)>| {
        let (mut guest, woke) = reach(start.0, start.1);
        let (ticks0, beats0) = (guest.state().0, guest.counter("beat_stamp"));
        match cut {
            None => {
                guest.limit(1, beats);
                assert_eq!(guest.turn(woke, budget), 0);
            }
            Some((cut_budget, cut_beats)) => {
                guest.limit(1, cut_beats);
                assert_eq!(guest.turn(woke, cut_budget), 0);
                let spent_ticks = guest.state().0 - ticks0;
                let spent_beats = guest.counter("beat_stamp") - beats0;
                let (left, left_beats) = (budget.saturating_sub(spent_ticks), beats - spent_beats);
                // A target already met: the continuation runs nothing.
                if left > 0 && left_beats > 0 {
                    guest.limit(1, left_beats);
                    assert_eq!(guest.turn("budget", left), 0);
                }
            }
        }
        let ops = guest.take_ops();
        (guest.state(), guest.counter("beat_stamp"), ops)
    };
    for start in [(0, None), (1234, None), (2950, None), (5000, Some(300))] {
        // A target in `beats`: limited, the primary unbounded.
        let whole = toward(start, MAX, 700, None);
        let split = toward(start, MAX, 700, Some((MAX, 300)));
        assert_eq!(split, whole, "beats from {start:?}");
        // `turn(300)` with a limit in `beats`, cut short in both units.
        let whole = toward(start, 300, 200, None);
        let split = toward(start, 300, 200, Some((120, 50)));
        assert_eq!(split, whole, "turn(300) from {start:?}");
        let split = toward(start, 300, 200, Some((290, 190)));
        assert_eq!(split, whole, "turn(300), cut late, from {start:?}");
    }
    // The comparisons are not empty: a window crosses operation points.
    let (_, _, ops) = toward((2950, None), MAX, 700, None);
    assert!(
        ops.iter().any(|op| op.contains("iso/random/int")),
        "{ops:?}"
    );
    assert!(
        ops.iter().any(|op| op.contains("iso/time/monotonic")),
        "{ops:?}"
    );

    // Coarse: a limit of 2 beats ends at the first stopping point past
    // it, 5 beats on (every 3rd tick adds 5); a continuation toward 3 beats
    // then runs nothing, and the state is one turn's toward 3.
    let (mut guest, woke) = reach(1234, None);
    let (ticks0, beats0) = (guest.state().0, guest.counter("beat_stamp"));
    guest.limit(1, 2);
    assert_eq!(guest.turn(woke, MAX), 0);
    assert_eq!(guest.counter("beat_stamp"), beats0 + 5);
    assert!((1..=3).contains(&(guest.state().0 - ticks0)));
    assert_eq!(
        toward((1234, None), MAX, 3, Some((MAX, 2))),
        toward((1234, None), MAX, 3, None)
    );
}

/// A turn-driven module declaring `manifest`, with `extra` exports.
fn units_module(manifest: &str, extra: &str) -> String {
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
          (func (export "turn") (param i64) (result i32) (i32.const 2))
          {extra})"#,
        len = manifest.len()
    )
}

/// Units named `stamp` or `turns` are reported apart from the driver's own
/// `stamp` and `turns` counters: the run neither fails nor miscounts.
#[tokio::test(flavor = "multi_thread")]
async fn units_named_like_the_driver_counters_meter_apart() {
    for name in ["stamp", "turns"] {
        let wat = units_wat().replace(
            "\\22beats\\22:\\22beat_stamp\\22",
            &format!("\\22{name}\\22:\\22beat_stamp\\22"),
        );
        assert_ne!(wat, units_wat());
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_with(
            config().with_determinism(Determinism::Seeded { seed: 7 }),
            ScriptedStdio::interactive(),
        );
        let cell = finish(instantiate(&runtime, dir.path(), &wat, &["3000"])).await;
        assert_eq!(
            cell.state(),
            BlockState::Stopped,
            "{name}: {:?}",
            cell.last_error()
        );
        let usage = cell.usage();
        // The primary is `stamp`, the other unit `stamp:<name>`, and
        // `turns` still counts turns.
        assert_eq!(usage.counters["stamp"].value, 3000, "{name}");
        assert_eq!(usage.counters[&format!("stamp:{name}")].unit, name);
        assert_eq!(
            usage.counters[&format!("stamp:{name}")].value,
            5000,
            "{name}"
        );
        assert_eq!(usage.counters["turns"].unit, "turns");
        assert!(
            usage.counters["turns"].value <= 4,
            "{name}: {:?}",
            usage.counters
        );
    }
}

/// A turn line whose `limits` name the primary, an undeclared unit, or a
/// limit of 0 is malformed: the replay diverges at it, never passing it to
/// `turn_limit` nor dropping it.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_line_limit_outside_the_declared_units_diverges() {
    let dir = tempfile::tempdir().unwrap();
    let (transcripts, _) = record_seeded_run(dir.path(), &units_wat(), &["3000"]).await;
    let lines = lines_of(&transcripts).await;
    let turn = lines.iter().position(|line| op_of(line) == "turn").unwrap();
    for (unit, n) in [("ticks", 3), ("bars", 4), ("beats", 0)] {
        let mut edited_lines = lines.clone();
        edited_lines[turn] = edited(
            &lines[turn],
            "limits",
            Value::Map(BTreeMap::from([(unit.to_string(), Value::Unsigned(n))])),
        );
        let log = memory_log();
        for line in edited_lines {
            log.write(&path!("append"), Record::parsed(line))
                .await
                .unwrap();
        }
        let provider: Arc<TranscriptProvider> = Arc::new(move |_: &str| Ok(log.clone()));
        let replay = runtime_with(
            config()
                .with_determinism(Determinism::Seeded { seed: 7 })
                .with_transcripts(TranscriptMode::Replay(provider)),
            ScriptedStdio::interactive(),
        );
        let cell = finish(instantiate(&replay, dir.path(), &units_wat(), &["3000"])).await;
        assert_eq!(cell.state(), BlockState::Failed, "{unit}");
        let error = cell.last_error().unwrap();
        assert!(
            error.contains(&format!("limits '{unit}' to {n}")),
            "{unit}: {error}"
        );
    }
}

/// A counter that reads negative leaves the Block unstamped; a seek then
/// says so, never that the Block exports no `turn_stamp`.
#[tokio::test(flavor = "multi_thread")]
async fn a_negative_counter_is_named_when_a_seek_needs_it() {
    let beats = r#"(global $beats (export "beat_stamp") (mut i64) (i64.const 0))"#;
    assert!(units_wat().contains(beats));
    let wat = units_wat().replace(
        beats,
        r#"(global $beats (export "beat_stamp") (mut i64) (i64.const -1000000))"#,
    );
    let dir = tempfile::tempdir().unwrap();
    let (_, provider) = record_seeded_run(dir.path(), &wat, &["3000"]).await;
    let seek = seek_unit_runtime(&provider, None, 1500, false);
    let cell = finish(instantiate(&seek, dir.path(), &wat, &["3000"])).await;
    assert_eq!(cell.state(), BlockState::Failed);
    let error = cell.last_error().unwrap();
    assert!(error.contains("a counter reads negative"), "{error}");
}

/// Spec 16 test 41: each refusal of *The manifest* is `invalid_argument`
/// at load.
#[tokio::test(flavor = "multi_thread")]
async fn unit_declarations_are_validated_at_load() {
    let engine = featherweight_runtime::CoreWasmEngine::new(1).unwrap();
    const STAMP: &str = r#"(global (export "turn_stamp") (mut i64) (i64.const 0))"#;
    const BEATS: &str = r#"(global (export "b") (mut i64) (i64.const 0))"#;
    const LIMIT: &str = r#"(func (export "turn_limit") (param i32 i64))"#;
    let two = r#"{"turn":{"units":{"t":"turn_stamp","b":"b"},"primary":"t"}}"#;
    let all = format!("{STAMP} {BEATS} {LIMIT}");
    for (why, manifest, extra) in [
        (
            "unit with units",
            r#"{"turn":{"unit":"t","units":{"t":"turn_stamp"}}}"#,
            all.clone(),
        ),
        (
            "a repeated name",
            r#"{"turn":{"units":{"t":"turn_stamp","t":"b"},"primary":"t"}}"#,
            all.clone(),
        ),
        (
            "a malformed name",
            r#"{"turn":{"units":{"t@1":"turn_stamp"}}}"#,
            all.clone(),
        ),
        (
            "time in units",
            r#"{"turn":{"units":{"time":"turn_stamp"}}}"#,
            all.clone(),
        ),
        ("a legacy time", r#"{"turn":{"unit":"time"}}"#, all.clone()),
        ("a missing counter", two, format!("{STAMP} {LIMIT}")),
        (
            "a counter that is no global",
            r#"{"turn":{"units":{"t":"turn_stamp","b":"turn"},"primary":"t"}}"#,
            all.clone(),
        ),
        (
            "an immutable counter",
            two,
            format!(r#"{STAMP} {LIMIT} (global (export "b") i64 (i64.const 0))"#),
        ),
        (
            "an i32 counter",
            two,
            format!(r#"{STAMP} {LIMIT} (global (export "b") (mut i32) (i32.const 0))"#),
        ),
        (
            "two units on one global",
            r#"{"turn":{"units":{"t":"turn_stamp","b":"turn_stamp"},"primary":"t"}}"#,
            all.clone(),
        ),
        (
            "a missing primary",
            r#"{"turn":{"units":{"t":"turn_stamp","b":"b"}}}"#,
            all.clone(),
        ),
        (
            "an unknown primary",
            r#"{"turn":{"units":{"t":"turn_stamp","b":"b"},"primary":"z"}}"#,
            all.clone(),
        ),
        (
            "a primary not on turn_stamp",
            r#"{"turn":{"units":{"t":"turn_stamp","b":"b"},"primary":"b"}}"#,
            all.clone(),
        ),
        ("a missing turn_limit", two, format!("{STAMP} {BEATS}")),
        (
            "a mistyped turn_limit",
            two,
            format!(r#"{STAMP} {BEATS} (func (export "turn_limit") (param i32))"#),
        ),
    ] {
        let error = engine
            .prepare(units_module(manifest, &extra).into_bytes())
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                featherweight_runtime::RuntimeError::Store(Error::InvalidArgument { .. })
            ),
            "{why}: {error}"
        );
    }
    // Valid: two units, and one in `units` (no primary, no `turn_limit`).
    let block = engine
        .prepare(units_module(two, &all).into_bytes())
        .await
        .unwrap();
    assert_eq!(block.turn_unit(), Some("t"));
    engine
        .prepare(units_module(r#"{"turn":{"units":{"t":"turn_stamp"}}}"#, STAMP).into_bytes())
        .await
        .unwrap();
    // The fixture loads.
    engine
        .prepare(wat::parse_str(units_wat()).unwrap())
        .await
        .unwrap();
}

/// Record `wat` (seeded, an interactive console nobody types into) to its
/// end: the transcripts and their provider.
async fn record_seeded_run(
    dir: &std::path::Path,
    wat: &str,
    args: &[&str],
) -> (Transcripts, Arc<TranscriptProvider>) {
    let (transcripts, provider) = shared_transcripts();
    let record = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 7 })
            .with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let cell = finish(instantiate(&record, dir, wat, args)).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    (transcripts, provider)
}

/// A seeded seek of the recorded `turns/c` to `at` in `unit`.
fn seek_unit_runtime(
    provider: &Arc<TranscriptProvider>,
    unit: Option<&str>,
    at: u64,
    pause: bool,
) -> Runtime {
    runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 7 })
            .with_transcripts(TranscriptMode::SeekStamp {
                unit: unit.map(str::to_string),
                provider: provider.clone(),
                target: "turns/c".to_string(),
                stamp: at,
                pause,
                to: Arc::new(|_: &str| None),
            }),
        ScriptedStdio::interactive(),
    )
}

/// A held Block's `turn`, its stamp map read, once it stands still with
/// `ready` true of it.
async fn held_turn(mgmt: &mut ManagementStore, ready: impl Fn(&Value) -> bool) -> Value {
    let path = block_at("turns/c", "turn");
    let deadline = tokio::time::Instant::now() + HANG_GUARD;
    loop {
        if let Some(turn) = get(mgmt, &path).await {
            if field(&turn, "held") == Some(Value::Bool(true)) && ready(&turn) {
                return turn;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "never held there: {turn:?}"
            );
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Spec 16 test 34 (the seek half): a pausing seek in `beats`, for points
/// on a turn boundary, inside a turn, inside a wake turn's beat run and
/// inside a coarse step, lands at the first stopping point with `beats`
/// at the point or past it: its stamps, hash and counter pages equal a
/// straight run's stepped there in `beats` from its start. Released, it
/// runs on live to the recorded end. A unit the Block does not declare is
/// `invalid_argument`.
#[tokio::test(flavor = "multi_thread")]
async fn a_seek_lands_exactly_in_a_second_unit() {
    let dir = tempfile::tempdir().unwrap();
    let (transcripts, provider) = record_seeded_run(dir.path(), &units_wat(), &["7000"]).await;
    // The recorded turn ends, in beats: a turn boundary to seek to.
    let ops = ops_of(&transcripts, "turns/c").await;
    let ends: Vec<(u64, u64)> = ops
        .iter()
        .filter(|op| op_of(op) == "turned")
        .map(|op| ticks_beats(&field(op, "stamp").unwrap()))
        .collect();
    let boundary = ends[1].1;
    // The idle return at 5000 ticks, then the wake's run of 1000 beats.
    let (_, idle_beats) = *ends.iter().find(|(ticks, _)| *ticks == 5000).unwrap();
    for at in [
        boundary,
        // Inside a turn.
        boundary + 500,
        // Inside the wake turn's beat run.
        idle_beats + 300,
        // Inside a coarse step (beats move by 5).
        boundary + 502,
    ] {
        // The straight run, live and seeded: the counter's own first
        // breakpoint (its third argument) stops it at tick 1, and steps in
        // `beats` take it there (a step on an idle Block is an ordinary
        // turn, so the wake's run is stepped through too).
        let straight = runtime_with(
            config().with_determinism(Determinism::Seeded { seed: 7 }),
            ScriptedStdio::interactive(),
        );
        let (mut mgmt, assembly, handle) =
            instantiate_managed(&straight, dir.path(), &units_wat(), &["7000", "10", "1"]).await;
        let beats_of = |turn: &Value| field(turn, "stamp").map_or(0, |s| ticks_beats(&s).1);
        let mut turn = held_turn(&mut mgmt, status_is("stopped")).await;
        while beats_of(&turn) < at {
            let beats = beats_of(&turn);
            put(
                &mut mgmt,
                &format!("{handle}/blocks/{}/step", PathComponent::encode("turns/c")),
                serde_json::json!({"budget": at - beats, "unit": "beats"}),
            )
            .await
            .unwrap();
            turn = held_turn(&mut mgmt, |_| true).await;
        }
        let straight_stamp = field(&turn, "stamp").unwrap();
        let straight_hash = observe(&mut mgmt, "turns/c", "hash").await;
        let straight_pages = observe(&mut mgmt, "turns/c", "pages").await;
        release(&mut mgmt).await;
        drop(assembly);

        let seek = seek_unit_runtime(&provider, Some("beats"), at, true);
        let (mut mgmt, assembly, handle) =
            instantiate_managed(&seek, dir.path(), &units_wat(), &["7000"]).await;
        let turn = held_turn(&mut mgmt, |turn| {
            field(turn, "stamp").is_some_and(|stamp| ticks_beats(&stamp).1 >= at)
        })
        .await;
        let landed = field(&turn, "stamp").unwrap();
        let (_, beats) = ticks_beats(&landed);
        assert!(beats >= at && beats < at + 5, "{at}: landed at {landed:?}");
        assert_eq!(landed, straight_stamp, "{at}");
        assert_eq!(
            observe(&mut mgmt, "turns/c", "hash").await,
            straight_hash,
            "{at}"
        );
        assert_eq!(
            observe(&mut mgmt, "turns/c", "pages").await,
            straight_pages,
            "{at}"
        );
        // Released, it hands off and runs on live to the end.
        unpause(&mut mgmt, &handle).await;
        let cell = finish(assembly).await;
        assert_eq!(
            cell.state(),
            BlockState::Stopped,
            "{at}: {:?}",
            cell.last_error()
        );
    }
    // A unit the Block does not declare.
    let seek = seek_unit_runtime(&provider, Some("bars"), 10, false);
    let cell = finish(instantiate(&seek, dir.path(), &units_wat(), &["7000"])).await;
    assert_eq!(cell.state(), BlockState::Failed);
    assert!(
        matches!(
            cell.last_failure().as_deref(),
            Some(featherweight_runtime::RuntimeError::Store(
                Error::InvalidArgument { .. }
            ))
        ),
        "{:?}",
        cell.last_failure()
    );
}

/// Spec 16 test 43: a seek by `turn_stamp` to a multiple of 500 ticks
/// lands at the first stopping point at that count, before the guest's
/// `iso/time/monotonic` read stamped there: the read is the continuation's
/// first operation, and the split passes the `< N` check (it is stamped N,
/// not below). A transcript edited so that the read is stamped below N, so
/// that it should have preceded the split, diverges.
#[tokio::test(flavor = "multi_thread")]
async fn a_primary_split_lands_before_work_stamped_at_its_count() {
    // Driven by hand: a turn that ends at 1500 leaves the read stamped
    // 1500 to its continuation, whose first operation it is.
    let mut guest = Guest::of(&units_wat());
    assert_eq!(guest.turn("start", 1500), 0);
    let first = guest.take_ops();
    // The reads at 500 and 1000, not the one at 1500.
    let clocks = first.iter().filter(|op| op.contains("monotonic")).count();
    assert_eq!(clocks, 2, "{first:?}");
    assert_eq!(guest.turn("budget", 10), 0);
    let next = guest.take_ops();
    assert_eq!(
        next.first().map(String::as_str),
        Some("read iso/time/monotonic")
    );

    let dir = tempfile::tempdir().unwrap();
    let (transcripts, provider) = record_seeded_run(dir.path(), &units_wat(), &["3000"]).await;
    // A whole recorded turn crosses 1500 (quantum 1000: 1000..2000).
    let seek = seek_unit_runtime(&provider, None, 1500, true);
    let (mut mgmt, assembly, handle) =
        instantiate_managed(&seek, dir.path(), &units_wat(), &["3000"]).await;
    let turn = held_turn(&mut mgmt, |turn| {
        field(turn, "stamp").is_some_and(|stamp| ticks_beats(&stamp).0 == 1500)
    })
    .await;
    assert_eq!(field(&turn, "status"), Some(Value::from("running")));
    unpause(&mut mgmt, &handle).await;
    let cell = finish(assembly).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());

    // Edited: the read at 1500 stamped 1499 is skipped by the split.
    let lines = lines_of(&transcripts).await;
    let read_at = |line: &Value| {
        op_of(line) == "read"
            && field(line, "path") == Some(Value::from("iso/time/monotonic"))
            && field(line, "stamp").is_some_and(|stamp| ticks_beats(&stamp).0 == 1500)
    };
    assert!(lines.iter().any(read_at), "the read at 1500 is recorded");
    let rewritten: Vec<Value> = lines
        .iter()
        .map(|line| match read_at(line) {
            true => {
                let mut stamp = field(line, "stamp").unwrap();
                if let Value::Map(map) = &mut stamp {
                    map.insert("ticks".to_string(), Value::Integer(1499));
                }
                edited(line, "stamp", stamp)
            }
            false => line.clone(),
        })
        .collect();
    let log = memory_log();
    for line in rewritten {
        log.write(&path!("append"), Record::parsed(line))
            .await
            .unwrap();
    }
    let provider: Arc<TranscriptProvider> = Arc::new(move |_: &str| Ok(log.clone()));
    let seek = seek_unit_runtime(&provider, None, 1500, false);
    let cell = finish(instantiate(&seek, dir.path(), &units_wat(), &["3000"])).await;
    assert_eq!(cell.state(), BlockState::Failed);
    let error = cell.last_error().unwrap();
    assert!(error.contains("split invariance"), "{error}");
}

/// Spec 16 test 47: `turn-counter-units-limittrap` fails as a trap in a
/// turn does when a step in `beats` arms its limit, its turn line already
/// recorded with `limits`; its replay reaches the same trap.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_limit_trap_replays_as_a_trap() {
    let dir = tempfile::tempdir().unwrap();
    let (transcripts, provider) = shared_transcripts();
    let record = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 7 })
            .with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let (mut mgmt, assembly, handle) =
        instantiate_managed(&record, dir.path(), &limittrap_wat(), &["100000"]).await;
    turn_when(&mut mgmt, "turns/c", |turn| turns_of(turn) >= 1).await;
    put(
        &mut mgmt,
        &format!("{handle}/paused"),
        serde_json::json!(true),
    )
    .await
    .unwrap();
    let step = put(
        &mut mgmt,
        &format!("{handle}/blocks/{}/step", PathComponent::encode("turns/c")),
        serde_json::json!({"budget": 7, "unit": "beats"}),
    )
    .await;
    assert!(matches!(step, Err(Error::Conflict { .. })), "{step:?}");
    let cell = finish(assembly).await;
    assert_eq!(cell.state(), BlockState::Failed);
    let trapped = cell.last_error().unwrap();
    assert!(trapped.contains("unreachable"), "{trapped}");
    // The last line is the step's turn line, its limits recorded.
    let ops = ops_of(&transcripts, "turns/c").await;
    let last = ops.last().unwrap();
    assert_eq!(op_of(last), "turn");
    assert!(field(last, "limits")
        .unwrap()
        .semantic_eq(&Value::Map(BTreeMap::from([(
            "beats".to_string(),
            Value::Integer(7)
        )]))));
    assert_eq!(integer(&field(last, "budget").unwrap()), i64::MAX);
    assert_eq!(reason_of(last), Some(Value::from("step")));

    let replay = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 7 })
            .with_transcripts(TranscriptMode::Replay(provider)),
        ScriptedStdio::interactive(),
    );
    let cell = finish(instantiate(
        &replay,
        dir.path(),
        &limittrap_wat(),
        &["100000"],
    ))
    .await;
    assert_eq!(cell.state(), BlockState::Failed);
    assert!(
        cell.last_error().unwrap().contains("unreachable"),
        "{:?}",
        cell.last_error()
    );
}

/// The units fixture with its replay key `turn-counter/1`, padded to the
/// same length, so a mismatch is the units' alone.
fn units_keyed_as_the_counter() -> String {
    let key = "\\22replay_key\\22:\\22turn-counter-units/1\\22";
    let wat = units_wat();
    assert!(wat.contains(key));
    wat.replace(key, "\\22replay_key\\22:\\22turn-counter/1\\22      ")
}

/// Spec 16 test 40 (in part): the committed single-unit recording still
/// replays; its integer stamps are the primary unit's; and a single-unit
/// transcript replayed with a multi-unit artifact is refused `conflict`
/// before the Block starts, as is a multi-unit one with an artifact that
/// declares other units. (`turns_cross_host.rs` pins that `turn-counter`
/// records the committed bytes.)
#[tokio::test(flavor = "multi_thread")]
async fn single_unit_transcripts_read_unchanged() {
    use featherweight_runtime::transcript::Stamp;
    let dir = tempfile::tempdir().unwrap();
    let fixture = fixtures_dir().join("turns-recorded.jsonl");
    let lines: Vec<Value> = std::fs::read_to_string(&fixture)
        .unwrap()
        .lines()
        .map(|line| {
            structfs_serde_store::json_to_value(serde_json::from_str(line).unwrap()).unwrap()
        })
        .collect();
    // No `units` in its compat record, no `limits`, integer stamps.
    assert_eq!(field(&lines[0], "units"), None);
    assert!(lines.iter().all(|line| field(line, "limits").is_none()));
    let stamp = lines
        .iter()
        .find_map(|line| field(line, "stamp").and_then(|s| Stamp::from_value(&s)))
        .unwrap();
    assert!(matches!(stamp, Stamp::One(_)));
    assert_eq!(
        stamp.counter(None, None),
        stamp.counter(Some("ticks"), None)
    );

    let replayed = |lines: Vec<Value>, wat: String| {
        let dir = dir.path().to_path_buf();
        async move {
            let log = memory_log();
            for line in lines {
                log.write(&path!("append"), Record::parsed(line))
                    .await
                    .unwrap();
            }
            let provider: Arc<TranscriptProvider> = Arc::new(move |_: &str| Ok(log.clone()));
            let runtime = runtime_with(
                config()
                    .with_determinism(Determinism::Seeded { seed: 7 })
                    .with_transcripts(TranscriptMode::Replay(provider)),
                ScriptedStdio::interactive(),
            );
            finish(instantiate(&runtime, &dir, &wat, &["12000"])).await
        }
    };
    let cell = replayed(lines.clone(), units_keyed_as_the_counter()).await;
    assert_eq!(cell.state(), BlockState::Failed);
    assert!(
        matches!(
            cell.last_failure().as_deref(),
            Some(featherweight_runtime::RuntimeError::UnitsMismatch { recorded: None, .. })
        ),
        "{:?}",
        cell.last_failure()
    );

    // A multi-unit transcript, replayed with other units declared.
    let (transcripts, _) = record_seeded_run(dir.path(), &units_wat(), &["2000"]).await;
    let units = lines_of(&transcripts).await;
    assert_eq!(
        field(&units[0], "units"),
        Some(Value::Array(vec![
            Value::from("ticks"),
            Value::from("beats")
        ]))
    );
    let other = units_wat().replace("\\22beats\\22:", "\\22pulse\\22:");
    let cell = replayed(units, other).await;
    let failure = cell.last_failure();
    assert!(
        matches!(
            failure.as_deref(),
            Some(featherweight_runtime::RuntimeError::UnitsMismatch {
                recorded: Some(_),
                declared: Some(_)
            })
        ),
        "{failure:?}"
    );
    assert!(cell
        .last_error()
        .unwrap()
        .contains("conflict: unit declaration mismatch"));
}

// === Breakpoints (spec 16, *Breakpoints*) ===

/// The units counter's transcript key.
const UNITS: &str = "turns/c";

/// `blocks/<b>/breakpoints` of the units counter at `handle`.
fn breakpoints_at(handle: &str) -> String {
    format!(
        "{handle}/blocks/{}/breakpoints",
        PathComponent::encode(UNITS)
    )
}

/// Set a breakpoint on the units counter at `handle`.
async fn set_breakpoint(
    mgmt: &mut ManagementStore,
    handle: &str,
    breakpoint: serde_json::Value,
) -> Result<Path, Error> {
    put(mgmt, &breakpoints_at(handle), breakpoint).await
}

/// The ids `blocks/<b>/breakpoints` lists.
async fn breakpoint_ids(mgmt: &mut ManagementStore, handle: &str) -> Vec<String> {
    match get(mgmt, &breakpoints_at(handle)).await {
        Some(Value::Map(map)) => map.keys().cloned().collect(),
        other => panic!("not a listing: {other:?}"),
    }
}

/// The units counter's `(ticks, beats)` in a `turn` read.
fn tb(turn: &Value) -> (u64, u64) {
    ticks_beats(&field(turn, "stamp").expect("a stamp"))
}

/// A seeded, recording runtime and the units counter on it, stopped (its
/// own first breakpoint, its third argument) at tick 1, held: the store,
/// the instance, its handle, and its transcripts.
async fn units_stopped_at_one(
    dir: &std::path::Path,
    limit: &str,
) -> (
    ManagementStore,
    Arc<AssemblyInstance>,
    String,
    Transcripts,
    Runtime,
) {
    let (transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 7 })
            .with_transcripts(TranscriptMode::Record(provider)),
        ScriptedStdio::interactive(),
    );
    let (mut mgmt, assembly, handle) =
        instantiate_managed(&runtime, dir, &units_wat(), &[limit, "10", "1"]).await;
    let turn = held_turn(&mut mgmt, status_is("stopped")).await;
    assert_eq!(tb(&turn), (1, 0));
    (mgmt, assembly, handle, transcripts, runtime)
}

/// The turn lines of the units counter's transcript, in order.
async fn turn_lines(transcripts: &Transcripts) -> Vec<Value> {
    ops_of(transcripts, UNITS)
        .await
        .into_iter()
        .filter(|op| op_of(op) == "turn")
        .collect()
}

/// A turn line's `(budget, limits)`.
fn targets_of(line: &Value) -> (i64, Option<Value>) {
    (
        integer(&field(line, "budget").unwrap()),
        field(line, "limits"),
    )
}

/// `{"beats": n}`, as a turn line's limits.
fn beats_limit(n: i64) -> Option<Value> {
    Some(Value::Map(BTreeMap::from([(
        "beats".to_string(),
        Value::Integer(n),
    )])))
}

/// Whether two values hold the same data (integers of either kind).
fn same(a: &Option<Value>, b: &Option<Value>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.semantic_eq(b),
        (None, None) => true,
        _ => false,
    }
}

/// Spec 16 test 35: with the instance held and a working Request waiting
/// in the mailbox, a breakpoint write answers at once and the Request
/// stays unserved; after the release the Block stops with `beats` (and,
/// for a second breakpoint, `ticks`) exactly at `at`, its `turn` reading
/// `stopped` with `hit` (ids canonical-decimal strings), and the breakpoint
/// leaves the listing. `paused true` then `false` leave it stopped: only
/// `{"resume": true}` releases it, and it runs the rest of the trimmed
/// turn as a continuation. Refusals and deletion; a step in `beats` cut
/// short by a `beats` breakpoint owes no rest; an empty rest runs nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_breakpoint_set_while_held_stops_the_block_there() {
    let dir = tempfile::tempdir().unwrap();
    let (mut mgmt, assembly, handle, transcripts, _runtime) =
        units_stopped_at_one(dir.path(), "1000000").await;
    put(
        &mut mgmt,
        &format!("{handle}/paused"),
        serde_json::json!(true),
    )
    .await
    .unwrap();
    // A working Request waits in the held Block's mailbox.
    let request = {
        let mut other = mgmt.clone();
        let at = format!("{handle}/store/count");
        tokio::spawn(async move { other.read_detached(&self::at(&at)).await })
    };
    // Setting a breakpoint takes no hold, so it answers with the Block
    // held: one that waited on it would never answer (`put` reports it).
    let first = set_breakpoint(
        &mut mgmt,
        &handle,
        serde_json::json!({"unit": "beats", "at": 777}),
    )
    .await
    .unwrap();
    assert_eq!(first, at(&format!("{}/0", breakpoints_at(&handle))));
    set_breakpoint(&mut mgmt, &handle, serde_json::json!({"at": 2000}))
        .await
        .unwrap();
    assert_eq!(breakpoint_ids(&mut mgmt, &handle).await, ["0", "1"]);
    // Each reads as `{unit, at}`, its unit named though the write left it
    // out.
    for (id, unit, at) in [("0", "beats", 777), ("1", "ticks", 2000)] {
        let breakpoint = get(&mut mgmt, &format!("{}/{id}", breakpoints_at(&handle)))
            .await
            .unwrap();
        assert_eq!(field(&breakpoint, "unit"), Some(Value::from(unit)));
        assert_eq!(integer(&field(&breakpoint, "at").unwrap()), at);
    }
    // Posted (the Block holds its response identity) before the release,
    // so the first mailbox drain serves it: one arriving after the Block
    // stopped at 780 would wait for the next release.
    let cell = assembly.public_cell();
    until(|| cell.pending_counts().0 > 0).await;
    // Held, nothing serves it: no wait can make this fail falsely.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!request.is_finished(), "the Request was served while held");

    // Released: it stops at beats 780, the first stopping point at 777 or
    // past it (every 3rd tick adds 5 beats: tick 468).
    resume_block(&mut mgmt, &handle, UNITS).await;
    unpause(&mut mgmt, &handle).await;
    let turn = held_turn(&mut mgmt, |turn| tb(turn).0 > 1).await;
    assert_eq!(field(&turn, "status"), Some(Value::from("stopped")));
    assert_eq!(tb(&turn), (468, 780));
    let hit = field(&turn, "hit").unwrap();
    assert_eq!(field(&hit, "0/id"), Some(Value::from("0")));
    assert_eq!(field(&hit, "0/unit"), Some(Value::from("beats")));
    assert_eq!(breakpoint_ids(&mut mgmt, &handle).await, ["1"]);
    // The Request was served once it ran (it drains every 100 ticks).
    let served = tokio::time::timeout(HANG_GUARD, request)
        .await
        .unwrap()
        .unwrap();
    assert!(served.is_ok(), "{served:?}");

    // `paused` true and false leave it stopped.
    put(
        &mut mgmt,
        &format!("{handle}/paused"),
        serde_json::json!(true),
    )
    .await
    .unwrap();
    unpause(&mut mgmt, &handle).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let still = get(&mut mgmt, &block_at(UNITS, "turn")).await.unwrap();
    assert_eq!(field(&still, "status"), Some(Value::from("stopped")));
    assert_eq!(tb(&still), (468, 780));

    // Resumed: the rest of the trimmed turn (1000 ticks from tick 1, less
    // 467), as a continuation; then the second breakpoint, exactly.
    resume_block(&mut mgmt, &handle, UNITS).await;
    let turn = held_turn(&mut mgmt, |turn| tb(turn).0 > 468).await;
    assert_eq!(tb(&turn).0, 2000);
    assert_eq!(field(&turn, "hit/0/id"), Some(Value::from("1")));
    let lines = turn_lines(&transcripts).await;
    let trimmed = lines
        .iter()
        .position(|line| same(&targets_of(line).1, &beats_limit(777)))
        .expect("the trimmed turn's line");
    assert_eq!(integer(&field(&lines[trimmed], "budget").unwrap()), 1000);
    assert_eq!(targets_of(&lines[trimmed + 1]), (533, None));
    assert_eq!(reason_of(&lines[trimmed + 1]), Some(Value::from("budget")));

    // Refusals: passed, undeclared, and the 65th.
    let refused = set_breakpoint(&mut mgmt, &handle, serde_json::json!({"at": 100})).await;
    assert!(
        matches!(refused, Err(Error::Conflict { .. })),
        "{refused:?}"
    );
    let refused = set_breakpoint(
        &mut mgmt,
        &handle,
        serde_json::json!({"unit": "bars", "at": 1_000_000}),
    )
    .await;
    assert!(
        matches!(refused, Err(Error::InvalidArgument { .. })),
        "{refused:?}"
    );
    for n in 0..64u64 {
        set_breakpoint(&mut mgmt, &handle, serde_json::json!({"at": 900_000 + n}))
            .await
            .unwrap();
    }
    let refused = set_breakpoint(&mut mgmt, &handle, serde_json::json!({"at": 999_999})).await;
    assert!(
        matches!(refused, Err(Error::ResourceLimit { .. })),
        "{refused:?}"
    );
    // Null deletes one (then `not_found`), and the collection.
    let one = format!("{}/2", breakpoints_at(&handle));
    put(&mut mgmt, &one, serde_json::Value::Null).await.unwrap();
    let gone = put(&mut mgmt, &one, serde_json::Value::Null).await;
    assert!(matches!(gone, Err(Error::NotFound { .. })), "{gone:?}");
    // A non-Null write to an existing id is `conflict`; to an absent one,
    // `not_found`.
    let rewrite = put(
        &mut mgmt,
        &format!("{}/3", breakpoints_at(&handle)),
        serde_json::json!({"at": 5}),
    )
    .await;
    assert!(
        matches!(rewrite, Err(Error::Conflict { .. })),
        "{rewrite:?}"
    );
    let absent = put(&mut mgmt, &one, serde_json::json!({"at": 5})).await;
    assert!(matches!(absent, Err(Error::NotFound { .. })), "{absent:?}");
    put(&mut mgmt, &breakpoints_at(&handle), serde_json::Value::Null)
        .await
        .unwrap();
    assert!(breakpoint_ids(&mut mgmt, &handle).await.is_empty());

    // A step in `beats` cut short by a `beats` breakpoint stops there and
    // owes no rest.
    let (ticks, beats) = tb(&get(&mut mgmt, &block_at(UNITS, "turn")).await.unwrap());
    set_breakpoint(
        &mut mgmt,
        &handle,
        serde_json::json!({"unit": "beats", "at": beats + 300}),
    )
    .await
    .unwrap();
    put(
        &mut mgmt,
        &format!("{handle}/blocks/{}/step", PathComponent::encode(UNITS)),
        serde_json::json!({"budget": 1000, "unit": "beats"}),
    )
    .await
    .unwrap();
    let turn = get(&mut mgmt, &block_at(UNITS, "turn")).await.unwrap();
    assert_eq!(tb(&turn).1, beats + 300);
    assert!(field(&turn, "hit").is_some());
    // An empty rest: a breakpoint where the next untrimmed turn ends.
    let (now, _) = tb(&turn);
    assert!(now > ticks);
    set_breakpoint(&mut mgmt, &handle, serde_json::json!({"at": now + 1000}))
        .await
        .unwrap();
    resume_block(&mut mgmt, &handle, UNITS).await;
    let turn = held_turn(&mut mgmt, |turn| tb(turn).0 > now).await;
    assert_eq!(tb(&turn).0, now + 1000);
    resume_block(&mut mgmt, &handle, UNITS).await;
    turn_when(&mut mgmt, UNITS, |turn| tb(turn).0 > now + 2000).await;
    // The step's line: trimmed to the breakpoint. After its stop, an
    // ordinary quantum (no rest of the step); after the untrimmed stop,
    // another (its rest is empty).
    let lines = turn_lines(&transcripts).await;
    let step = lines
        .iter()
        .rposition(|line| reason_of(line) == Some(Value::from("step")))
        .unwrap();
    let (budget, limits) = targets_of(&lines[step]);
    assert_eq!(budget, i64::MAX);
    assert!(same(&limits, &beats_limit(300)), "{limits:?}");
    assert_eq!(targets_of(&lines[step + 1]), (1000, None));
    assert_eq!(targets_of(&lines[step + 2]), (1000, None));
    release(&mut mgmt).await;
    drop(assembly);
}

/// The `turn` of the units counter at `handle` (`<b>` its key).
async fn units_turn(mgmt: &mut ManagementStore, handle: &str, key: &str) -> Value {
    get(
        mgmt,
        &format!("{handle}/blocks/{}/turn", PathComponent::encode(key)),
    )
    .await
    .expect("the block's turn")
}

/// The `(block, op, outcome)` of a simulated run's session log for
/// `turns/c`, its turn and turned lines left out.
type Witnesses = Vec<(String, String, String)>;

/// Under `Simulation`, a step taken while a trimmed turn's rest is owed
/// leaves it owed, and the release runs that rest under its re-grant, with
/// no draw: for each seed, the first turn after the release is the
/// stopped Block's, never its instance peer's (seed 0 draws the peer).
#[tokio::test(flavor = "multi_thread")]
async fn a_rest_owed_after_a_step_runs_at_the_release_without_a_draw() {
    for seed in 0..2 {
        let dir = tempfile::tempdir().unwrap();
        let session = memory_log();
        let runtime = runtime_with(
            config()
                .with_determinism(Determinism::Simulation { seed })
                .with_session_log(session.clone()),
            ScriptedStdio::interactive(),
        );
        for (name, wat) in [("c", units_wat()), ("o", counter_wat())] {
            std::fs::write(
                dir.path().join(format!("{name}.wasm")),
                wat::parse_str(&wat).unwrap(),
            )
            .unwrap();
        }
        let def = serde_json::json!({
            "assembly": "own",
            "blocks": {
                "c": {"artifact": "c.wasm", "args": ["3000", "10", "1"]},
                "o": {"artifact": "o.wasm", "args": ["100000000", "10"]},
            },
            "public": "c",
        });
        let (mut mgmt, assembly, handle) = spawn_def(&runtime, dir.path(), def).await;
        let block = format!("{handle}/blocks/{}", PathComponent::encode("own/c"));
        let turn_when = |mgmt: &mut ManagementStore, ready: fn(&Value) -> bool| {
            let mut mgmt = mgmt.clone();
            let at = format!("{block}/turn");
            async move {
                let deadline = tokio::time::Instant::now() + HANG_GUARD;
                loop {
                    let turn = get(&mut mgmt, &at).await.unwrap();
                    if field(&turn, "held") == Some(Value::Bool(true)) && ready(&turn) {
                        return turn;
                    }
                    assert!(tokio::time::Instant::now() < deadline, "{turn:?}");
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        };
        turn_when(&mut mgmt, |turn| {
            field(turn, "status") == Some(Value::from("stopped"))
        })
        .await;
        put(
            &mut mgmt,
            &format!("{block}/breakpoints"),
            serde_json::json!({"at": 1500}),
        )
        .await
        .unwrap();
        resume_block(&mut mgmt, &handle, "own/c").await;
        turn_when(&mut mgmt, |turn| field(turn, "hit").is_some()).await;
        put(
            &mut mgmt,
            &format!("{block}/step"),
            serde_json::json!({"budget": 100}),
        )
        .await
        .unwrap();
        let stepped = turn_when(&mut mgmt, |turn| tb(turn).0 >= 1600).await;
        assert_eq!(tb(&stepped).0, 1600, "seed {seed}");
        let before = read_log(&session).await.unwrap().len();
        resume_block(&mut mgmt, &handle, "own/c").await;
        let counter = assembly.public_cell();
        tokio::time::timeout(HANG_GUARD, counter.wait_terminal())
            .await
            .unwrap_or_else(|_| panic!("seed {seed}: the counter never finished"));
        let first = read_log(&session).await.unwrap()[before..]
            .iter()
            .map(witnessed)
            .find(|(_, op, _)| op == "turn")
            .map(|(block, _, _)| block);
        assert_eq!(first.as_deref(), Some("own/c"), "seed {seed}");
        assert!(assembly.shutdown(Duration::from_secs(5)).await.complete());
    }
}

/// The units counter (to 3000, stopped at tick 1) alone on a simulated
/// scheduler — or beside `other`, a counter in another instance — run to
/// its end, with a breakpoint at tick 1500 when `breakpoint`: its
/// session-log witnesses, and whether `other` ran on while it was stopped.
async fn simulated_units(breakpoint: bool, other: bool) -> (Witnesses, bool) {
    let dir = tempfile::tempdir().unwrap();
    let session = memory_log();
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Simulation { seed: 3 })
            .with_session_log(session.clone()),
        ScriptedStdio::interactive(),
    );
    let (mut mgmt, assembly, handle) =
        instantiate_managed(&runtime, dir.path(), &units_wat(), &["3000", "10", "1"]).await;
    held_turn(&mut mgmt, status_is("stopped")).await;
    if other {
        std::fs::write(
            dir.path().join("o.wasm"),
            wat::parse_str(counter_wat()).unwrap(),
        )
        .unwrap();
        let def = serde_json::json!({
            "assembly": "other",
            "blocks": {"o": {"artifact": "o.wasm", "args": ["100000000", "10"]}},
            "public": "o",
        });
        put(&mut mgmt, "instances", def).await.unwrap();
    }
    let mut ran_on = false;
    if breakpoint {
        set_breakpoint(&mut mgmt, &handle, serde_json::json!({"at": 1500}))
            .await
            .unwrap();
        resume_block(&mut mgmt, &handle, UNITS).await;
        let turn = held_turn(&mut mgmt, |turn| tb(turn).0 > 1).await;
        assert_eq!(tb(&turn).0, 1500);
        assert_eq!(field(&turn, "status"), Some(Value::from("stopped")));
        if other {
            let other_turns = |turn: &Value| turns_of(turn);
            let first =
                other_turns(&units_turn(&mut mgmt, "instances/outstanding/1", "other/o").await);
            // Wait for it to move, however loaded the machine: one that
            // froze never does, and the bound ends the wait.
            let deadline = tokio::time::Instant::now() + HANG_GUARD;
            while !ran_on && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(5)).await;
                let later =
                    other_turns(&units_turn(&mut mgmt, "instances/outstanding/1", "other/o").await);
                ran_on = later > first;
            }
            assert_eq!(
                tb(&units_turn(&mut mgmt, &handle, UNITS).await).0,
                1500,
                "the stopped Block ran"
            );
        }
    }
    resume_block(&mut mgmt, &handle, UNITS).await;
    let cell = finish(assembly).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    let witnesses = read_log(&session)
        .await
        .unwrap()
        .iter()
        .map(witnessed)
        .filter(|(block, op, _)| block == UNITS && op != "turn" && op != "turned")
        .collect();
    (witnesses, ran_on)
}

/// Spec 16 test 36: breakpoints in `ticks` and `beats`, set so that each is
/// reached first in turn, stop the Block at the earlier one only, the
/// other still listed; set so both fall on one stopping point, they are hit
/// together. The trimmed turn line records the budget and the `beats`
/// limit. Under `Simulation`, with the scheduler serving only this
/// instance, the run's session log equals the unbroken run's but for the
/// split turns; with a second instance on the scheduler, it runs on while
/// the first is stopped.
#[tokio::test(flavor = "multi_thread")]
async fn the_first_of_two_breakpoints_in_different_units_stops_the_block() {
    let dir = tempfile::tempdir().unwrap();
    let (mut mgmt, assembly, handle, transcripts, _runtime) =
        units_stopped_at_one(dir.path(), "1000000").await;
    // `ticks` first: 300 (beats 500) before beats 600 (tick 360).
    set_breakpoint(&mut mgmt, &handle, serde_json::json!({"at": 300}))
        .await
        .unwrap();
    set_breakpoint(
        &mut mgmt,
        &handle,
        serde_json::json!({"unit": "beats", "at": 600}),
    )
    .await
    .unwrap();
    resume_block(&mut mgmt, &handle, UNITS).await;
    let turn = held_turn(&mut mgmt, |turn| tb(turn).0 > 1).await;
    assert_eq!(tb(&turn), (300, 500));
    assert_eq!(field(&turn, "hit/0/id"), Some(Value::from("0")));
    assert_eq!(field(&turn, "hit/1"), None);
    assert_eq!(breakpoint_ids(&mut mgmt, &handle).await, ["1"]);
    // `beats` first: 600 (tick 360) before ticks 900.
    set_breakpoint(&mut mgmt, &handle, serde_json::json!({"at": 900}))
        .await
        .unwrap();
    resume_block(&mut mgmt, &handle, UNITS).await;
    let turn = held_turn(&mut mgmt, |turn| tb(turn).0 > 300).await;
    assert_eq!(tb(&turn), (360, 600));
    assert_eq!(field(&turn, "hit/0/id"), Some(Value::from("1")));
    assert_eq!(breakpoint_ids(&mut mgmt, &handle).await, ["2"]);
    // The turn they trimmed: the rest of the first (1000 from tick 1, less
    // 299), lowered to ticks 900 and limited to beats 600.
    let lines = turn_lines(&transcripts).await;
    let (budget, limits) = targets_of(lines.last().unwrap());
    assert_eq!(budget, 600);
    assert!(same(&limits, &beats_limit(100)), "{limits:?}");
    // Both on one stopping point: ticks 900 is beats 1500.
    set_breakpoint(
        &mut mgmt,
        &handle,
        serde_json::json!({"unit": "beats", "at": 1500}),
    )
    .await
    .unwrap();
    resume_block(&mut mgmt, &handle, UNITS).await;
    let turn = held_turn(&mut mgmt, |turn| tb(turn).0 > 360).await;
    assert_eq!(tb(&turn), (900, 1500));
    assert_eq!(field(&turn, "hit/0/id"), Some(Value::from("2")));
    assert_eq!(field(&turn, "hit/1/id"), Some(Value::from("3")));
    assert!(breakpoint_ids(&mut mgmt, &handle).await.is_empty());
    release(&mut mgmt).await;
    drop(assembly);

    // Under `Simulation`: one instance, the same session log but for the
    // split turns; two, the other runs on.
    let (unbroken, _) = simulated_units(false, false).await;
    let (broken, _) = simulated_units(true, false).await;
    assert!(!unbroken.is_empty());
    assert_eq!(broken, unbroken);
    let (_, ran_on) = simulated_units(true, true).await;
    assert!(
        ran_on,
        "the other instance froze while the first was stopped"
    );
}

/// The units counter with its clock read at 500, 1000, … ticks made of
/// `services/gate/wait` (as long as `iso/time/monotonic`), which a gate
/// holds: the turn that reaches it stays in flight until released.
fn units_gated() -> String {
    let wat = units_wat();
    let clock = "(data (i32.const 1140) \"iso/time/monotonic\")";
    assert!(wat.contains(clock));
    wat.replace(clock, "(data (i32.const 1140) \"services/gate/wait\")")
}

/// A host store whose first read parks until released.
struct TurnGate {
    entered: Arc<tokio::sync::Semaphore>,
    release: Arc<tokio::sync::Semaphore>,
}

impl structfs_core_store::DetachedReader for TurnGate {
    fn read_detached(&mut self, _: &Path) -> structfs_core_store::DetachedFuture<Option<Record>> {
        let (entered, release) = (self.entered.clone(), self.release.clone());
        Box::pin(async move {
            entered.add_permits(1);
            release.acquire().await.unwrap().forget();
            Ok(Some(Record::parsed(Value::Integer(0))))
        })
    }
}

impl structfs_core_store::DetachedWriter for TurnGate {
    fn write_detached(
        &mut self,
        to: &Path,
        _: Record,
    ) -> structfs_core_store::DetachedFuture<Path> {
        let to = to.clone();
        Box::pin(async move { Ok(to) })
    }
}

/// The units counter writing breakpoints on itself, through its own
/// instance's management store (`services/manage`), from inside its turn
/// at tick 500: `{"at": 600}` (passed by that turn) and `{"at": 1700}`.
fn units_writing_on_itself(key: &str) -> String {
    units_writing_through(key, "instances/self")
}

/// [`units_writing_on_itself`], naming its instance `instance` (such as
/// `instances/outstanding/0`, its handle).
fn units_writing_through(key: &str, instance: &str) -> String {
    let wat = units_wat();
    let clock = "  (func $clock\n    (drop (call $rd (i32.const 1140) (i32.const 18))))";
    assert!(wat.contains(clock));
    let path = format!(
        "services/manage/{instance}/blocks/{}/breakpoints",
        PathComponent::encode(key)
    );
    let (early, late) = (r#"{"at":600}"#, r#"{"at":1700}"#);
    let escaped = |text: &str| text.replace('"', "\\22");
    wat.replace(
        clock,
        &format!(
            r#"  (data (i32.const 3100) "{path}")
  (data (i32.const 3400) "{early_text}")
  (data (i32.const 3440) "{late_text}")
  (func $clock
    (drop (call $rd (i32.const 1140) (i32.const 18)))
    (if (i64.eq (global.get $ticks) (i64.const 500))
      (then
        (drop (call $wr (i32.const 3100) (i32.const {pl}) (i32.const 3400) (i32.const {el})))
        (drop (call $wr (i32.const 3100) (i32.const {pl}) (i32.const 3440) (i32.const {ll}))))))"#,
            early_text = escaped(early),
            late_text = escaped(late),
            pl = path.len(),
            el = early.len(),
            ll = late.len(),
        ),
    )
}

/// Spec 16 test 44: a breakpoint written from outside while the Block is
/// mid-turn, and one it writes on itself from inside a turn, each take
/// effect when that turn returns: the next turn is trimmed for it and
/// stops exactly there, or, when the turn in flight passed it, it is
/// removed and read in `turn.missed` with the counter it was missed at,
/// until the next release.
#[tokio::test(flavor = "multi_thread")]
async fn a_breakpoint_written_mid_turn_takes_effect_at_the_boundary() {
    // From outside: the first turn parks at tick 500, mid-turn.
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(
        config().with_determinism(Determinism::Seeded { seed: 7 }),
        ScriptedStdio::interactive(),
    );
    let (entered, release) = (
        Arc::new(tokio::sync::Semaphore::new(0)),
        Arc::new(tokio::sync::Semaphore::new(0)),
    );
    let gate = featherweight_runtime::async_host_store(TurnGate {
        entered: entered.clone(),
        release: release.clone(),
    });
    let mut mgmt = runtime
        .management_store(dir.path())
        .with_imports(HashMap::from([("gate".to_string(), gate)]));
    spawn(
        &mut mgmt,
        dir.path(),
        &[("c", &units_gated(), &["1000000"])],
        &["c:/services/gate -> $gate"],
        &["gate"],
    )
    .await;
    let handle = "instances/outstanding/0";
    tokio::time::timeout(HANG_GUARD, entered.acquire())
        .await
        .expect("the turn reached its gate")
        .unwrap()
        .forget();
    // Passed by the turn in flight (it runs to 1000), and one after it.
    put(
        &mut mgmt,
        &format!(
            "{handle}/blocks/{}/breakpoints",
            PathComponent::encode("held/c")
        ),
        serde_json::json!({"at": 700}),
    )
    .await
    .unwrap();
    put(
        &mut mgmt,
        &format!(
            "{handle}/blocks/{}/breakpoints",
            PathComponent::encode("held/c")
        ),
        serde_json::json!({"at": 1300}),
    )
    .await
    .unwrap();
    release.add_permits(1 << 20);
    let turn = turn_when(&mut mgmt, "held/c", |turn| {
        field(turn, "held") == Some(Value::Bool(true))
    })
    .await;
    assert_eq!(stamp_of_map(&turn), 1300);
    assert_eq!(field(&turn, "hit/0/id"), Some(Value::from("1")));
    let missed = field(&turn, "missed/0").unwrap();
    assert_eq!(field(&missed, "id"), Some(Value::from("0")));
    assert_eq!(integer(&field(&missed, "at").unwrap()), 700);
    assert_eq!(integer(&field(&missed, "stamp").unwrap()), 1000);
    // Until the next release.
    resume_block(&mut mgmt, handle, "held/c").await;
    let turn = get(&mut mgmt, &block_at("held/c", "turn")).await.unwrap();
    assert_eq!(field(&turn, "missed"), None);
    release_instance(&mut mgmt).await;

    // From inside: its own turn is in flight at the write.
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(
        config().with_determinism(Determinism::Seeded { seed: 7 }),
        ScriptedStdio::interactive(),
    );
    let mgmt = runtime.management_store(dir.path());
    let mut mgmt = mgmt
        .clone()
        .with_imports(HashMap::from([("manage".to_string(), mgmt.host_store())]));
    spawn(
        &mut mgmt,
        dir.path(),
        &[("c", &units_writing_on_itself("held/c"), &["1000000"])],
        &["c:/services/manage -> $manage"],
        &["manage"],
    )
    .await;
    let turn = turn_when(&mut mgmt, "held/c", |turn| {
        field(turn, "held") == Some(Value::Bool(true))
    })
    .await;
    assert_eq!(stamp_of_map(&turn), 1700);
    assert_eq!(field(&turn, "hit/0/id"), Some(Value::from("1")));
    let missed = field(&turn, "missed/0").unwrap();
    assert_eq!(field(&missed, "id"), Some(Value::from("0")));
    assert_eq!(integer(&field(&missed, "stamp").unwrap()), 1000);
    release_instance(&mut mgmt).await;
}

/// A seek does not know which instance recorded its transcript, so a
/// recorded write by handle (`instances/outstanding/0/…`) is a peer's
/// write, and a pausing seek past it is refused — even though the seeking
/// instance's own handle is id 0 too: what holds an id now says nothing
/// about the recording (spec 16, *Sinks*; `instances/self` is the name
/// that carries over).
#[tokio::test(flavor = "multi_thread")]
async fn a_seek_refuses_writes_by_a_handle_it_cannot_place() {
    let dir = tempfile::tempdir().unwrap();
    let wat = units_writing_through("held/c", "instances/outstanding/0");
    let managed = |runtime: &Runtime| {
        let mgmt = runtime.management_store(dir.path());
        mgmt.clone()
            .with_imports(HashMap::from([("manage".to_string(), mgmt.host_store())]))
    };
    let (_transcripts, provider) = shared_transcripts();
    let record = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 7 })
            .with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = managed(&record);
    let handle = spawn(
        &mut mgmt,
        dir.path(),
        &[("c", &wat, &["8000"])],
        &["c:/services/manage -> $manage"],
        &["manage"],
    )
    .await;
    assert_eq!(handle.to_string(), "instances/outstanding/0");
    // Its own writes stop it at 1700.
    let turn = turn_when(&mut mgmt, "held/c", |turn| field(turn, "hit").is_some()).await;
    assert_eq!(stamp_of_map(&turn), 1700);
    resume_block(&mut mgmt, "instances/outstanding/0", "held/c").await;
    turn_when(&mut mgmt, "held/c", status_is("finished")).await;
    release(&mut mgmt).await;
    drop(mgmt);

    let seek = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 7 })
            .with_transcripts(TranscriptMode::SeekStamp {
                unit: None,
                provider,
                target: "held/c".to_string(),
                stamp: 4000,
                pause: true,
                to: Arc::new(|_: &str| None),
            }),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = managed(&seek);
    let handle = spawn(
        &mut mgmt,
        dir.path(),
        &[("c", &wat, &["8000"])],
        &["c:/services/manage -> $manage"],
        &["manage"],
    )
    .await;
    assert_eq!(handle.to_string(), "instances/outstanding/0");
    // Refused at the landing: the Block fails there.
    let turn = turn_when(&mut mgmt, "held/c", status_is("failed")).await;
    assert_eq!(stamp_of_map(&turn), 4000, "{turn:?}");
    release(&mut mgmt).await;
}

/// The `ticks` of a `turn` read's stamp map.
fn stamp_of_map(turn: &Value) -> u64 {
    tb(turn).0
}

/// Shut instance 0 down, whatever holds it.
async fn release_instance(mgmt: &mut ManagementStore) {
    release(mgmt).await;
}

/// Spec 16 test 45: a breakpoint in `beats` reached where the Block
/// returns `1` takes its stop hold with the Block idle, its wake set in
/// force, `hit` listing it; at the release its next turn is the wake turn.
/// One reached where it returns `3` gives one stop hold with `hit`, and one
/// reached on a `2` is dropped.
#[tokio::test(flavor = "multi_thread")]
async fn a_breakpoint_reached_on_an_idle_return_holds_the_block_idle() {
    // Tick 15000 adds 5 beats and returns idle: 5 × 5000 beats, and the
    // 1000-beat runs after the idles at 5000 and 10000.
    let dir = tempfile::tempdir().unwrap();
    let (mut mgmt, assembly, handle, transcripts, _runtime) =
        units_stopped_at_one(dir.path(), "1000000").await;
    set_breakpoint(
        &mut mgmt,
        &handle,
        serde_json::json!({"unit": "beats", "at": 27000}),
    )
    .await
    .unwrap();
    resume_block(&mut mgmt, &handle, UNITS).await;
    let turn = held_turn(&mut mgmt, |turn| tb(turn).0 > 1).await;
    assert_eq!(tb(&turn), (15000, 27000));
    assert_eq!(field(&turn, "status"), Some(Value::from("idle")));
    assert_eq!(field(&turn, "hit/0/id"), Some(Value::from("0")));
    assert!(field(&turn, "wake").is_some(), "its wake set is in force");
    let idle_turns = turns_of(&turn);
    // Held, no turn may start: no wait makes this fail falsely. (The read
    // above shows the boundary's own count beside its hold.)
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        turns_of(&get(&mut mgmt, &block_at(UNITS, "turn")).await.unwrap()),
        idle_turns,
        "a wake fired while held"
    );
    resume_block(&mut mgmt, &handle, UNITS).await;
    turn_when(&mut mgmt, UNITS, |turn| turns_of(turn) > idle_turns).await;
    let lines = turn_lines(&transcripts).await;
    assert_eq!(
        reason_of(&lines[idle_turns as usize]),
        Some(Value::from("wake"))
    );
    release(&mut mgmt).await;
    drop(assembly);

    // Reached where the Block stops of its own accord (its `break`): one
    // stop hold, with `hit`.
    let dir = tempfile::tempdir().unwrap();
    let (mut mgmt, assembly, handle, _transcripts, _runtime) =
        units_stopped_at_one(dir.path(), "1000000").await;
    set_breakpoint(&mut mgmt, &handle, serde_json::json!({"at": 3000}))
        .await
        .unwrap();
    // Its own breakpoint at 3000, a working Request served once it runs.
    let request = {
        let mut other = mgmt.clone();
        let at = format!("{handle}/store/break");
        tokio::spawn(async move {
            other
                .write_detached(
                    &self::at(&at),
                    Record::parsed(
                        structfs_serde_store::json_to_value(serde_json::json!({"at": 3000}))
                            .unwrap(),
                    ),
                )
                .await
        })
    };
    // Posted before the release: the held Block serves it in its first
    // mailbox drain. Released first, the Block could reach 3000 and be held
    // again before the Request arrived, which then waits for a release.
    let cell = assembly.public_cell();
    until(|| cell.pending_counts().0 > 0).await;
    resume_block(&mut mgmt, &handle, UNITS).await;
    let turn = held_turn(&mut mgmt, |turn| tb(turn).0 > 1).await;
    let answered = request.await.unwrap();
    assert!(answered.is_ok(), "{answered:?}");
    assert_eq!(tb(&turn).0, 3000);
    assert_eq!(field(&turn, "status"), Some(Value::from("stopped")));
    assert_eq!(field(&turn, "hit/0/id"), Some(Value::from("0")));
    // One stop hold: one release runs it on.
    resume_block(&mut mgmt, &handle, UNITS).await;
    turn_when(&mut mgmt, UNITS, |turn| tb(turn).0 > 3000).await;
    release(&mut mgmt).await;
    drop(assembly);

    // Reached where the run finishes: dropped.
    let dir = tempfile::tempdir().unwrap();
    let (mut mgmt, assembly, handle, _transcripts, _runtime) =
        units_stopped_at_one(dir.path(), "4000").await;
    set_breakpoint(&mut mgmt, &handle, serde_json::json!({"at": 4000}))
        .await
        .unwrap();
    resume_block(&mut mgmt, &handle, UNITS).await;
    let turn = turn_when(&mut mgmt, UNITS, status_is("finished")).await;
    assert_eq!(field(&turn, "hit"), None);
    assert_eq!(field(&turn, "held"), Some(Value::Bool(false)));
    drop(assembly);
}

/// Spec 16 test 49: `check_read_consistency` over `blocks/<b>/breakpoints`
/// with breakpoints pending, in force and just hit, and `meta`'s
/// descriptors for `breakpoints` and `breakpoints/{bp}`, agree with what
/// the store serves; reading them runs no turn.
#[tokio::test(flavor = "multi_thread")]
async fn breakpoints_are_read_consistent() {
    let dir = tempfile::tempdir().unwrap();
    let (mut mgmt, assembly, handle, _transcripts, _runtime) =
        units_stopped_at_one(dir.path(), "1000000").await;
    set_breakpoint(&mut mgmt, &handle, serde_json::json!({"at": 500}))
        .await
        .unwrap();
    set_breakpoint(
        &mut mgmt,
        &handle,
        serde_json::json!({"unit": "beats", "at": 5000}),
    )
    .await
    .unwrap();
    resume_block(&mut mgmt, &handle, UNITS).await;
    held_turn(&mut mgmt, |turn| tb(turn).0 == 500).await;
    set_breakpoint(&mut mgmt, &handle, serde_json::json!({"at": 900}))
        .await
        .unwrap();
    let turns = turns_of(&get(&mut mgmt, &block_at(UNITS, "turn")).await.unwrap());
    let block = format!("{handle}/blocks/{}", PathComponent::encode(UNITS));
    // `blocks/<b>` lists `breakpoints` as a Reference.
    let listed = get(&mut mgmt, &block).await.unwrap();
    assert_eq!(
        field(&listed, "breakpoints/path"),
        Some(Value::from(breakpoints_at(&handle)))
    );
    structfs_core_store::conformance::check_read_consistency(
        &mut Blocking(&mut mgmt),
        &at(&block),
        4,
    );
    // The descriptors.
    for (path, id) in [
        (breakpoints_at(&handle), None),
        (format!("{}/1", breakpoints_at(&handle)), Some(1)),
    ] {
        let described = get(&mut mgmt, &format!("meta/{path}")).await.unwrap();
        assert_eq!(field(&described, "readable"), Some(Value::Bool(true)));
        assert_eq!(field(&described, "writable"), Some(Value::Bool(true)));
        assert_eq!(field(&described, "blocking"), Some(Value::Bool(false)));
        let template = match id {
            None => "instances/outstanding/{id}/blocks/{name}/breakpoints",
            Some(_) => "instances/outstanding/{id}/blocks/{name}/breakpoints/{bp}",
        };
        assert_eq!(field(&described, "template"), Some(Value::from(template)));
    }
    // Reading ran no turn.
    assert_eq!(
        turns_of(&get(&mut mgmt, &block_at(UNITS, "turn")).await.unwrap()),
        turns
    );
    release(&mut mgmt).await;
    drop(assembly);

    // Pending: written while a turn is in flight (parked at tick 500).
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(
        config().with_determinism(Determinism::Seeded { seed: 7 }),
        ScriptedStdio::interactive(),
    );
    let (entered, gate_release) = (
        Arc::new(tokio::sync::Semaphore::new(0)),
        Arc::new(tokio::sync::Semaphore::new(0)),
    );
    let gate = featherweight_runtime::async_host_store(TurnGate {
        entered: entered.clone(),
        release: gate_release.clone(),
    });
    let mut mgmt = runtime
        .management_store(dir.path())
        .with_imports(HashMap::from([("gate".to_string(), gate)]));
    let handle = spawn(
        &mut mgmt,
        dir.path(),
        &[("c", &units_gated(), &["1000000"])],
        &["c:/services/gate -> $gate"],
        &["gate"],
    )
    .await
    .to_string();
    tokio::time::timeout(HANG_GUARD, entered.acquire())
        .await
        .expect("the turn reached its gate")
        .unwrap()
        .forget();
    let breakpoints = format!(
        "{handle}/blocks/{}/breakpoints",
        PathComponent::encode("held/c")
    );
    put(&mut mgmt, &breakpoints, serde_json::json!({"at": 1300}))
        .await
        .unwrap();
    let block = format!("{handle}/blocks/{}", PathComponent::encode("held/c"));
    assert_eq!(
        get(&mut mgmt, &format!("{breakpoints}/0")).await,
        Some(Value::Map(BTreeMap::from([
            ("at".to_string(), Value::Unsigned(1300)),
            ("unit".to_string(), Value::from("ticks")),
        ])))
    );
    structfs_core_store::conformance::check_read_consistency(
        &mut Blocking(&mut mgmt),
        &at(&block),
        4,
    );
    gate_release.add_permits(1 << 20);
    release_instance(&mut mgmt).await;
}

/// Every recorded operation of `lines` but turn and turned lines, as
/// `(op, path, stamp, answer)` text: what a run with breakpoints must
/// share with one without.
fn operations_at_stamps(ops: &[Value]) -> Vec<String> {
    ops.iter()
        .filter(|op| !matches!(op_of(op).as_str(), "turn" | "turned"))
        .map(|op| {
            format!(
                "{} {:?} {:?} {:?}",
                op_of(op),
                field(op, "path"),
                field(op, "stamp").map(|s| ticks_beats(&s)),
                field(op, "answer")
            )
        })
        .collect()
}

/// Spec 16 test 39: a run recorded with breakpoints, steps in `beats` and
/// idle phases replays without divergence. Its turn lines carry `limits`,
/// its turned lines and entries stamp maps; it holds the same operations
/// at the same stamps as a run without the breakpoints and steps (spec 16
/// test 35's last claim); an edited `beats` stamp diverges at its entry.
#[tokio::test(flavor = "multi_thread")]
async fn a_multi_unit_transcript_replays() {
    let dir = tempfile::tempdir().unwrap();
    // Plain: released at tick 1, to its end.
    let (mut mgmt, assembly, handle, plain, _runtime) =
        units_stopped_at_one(dir.path(), "12000").await;
    resume_block(&mut mgmt, &handle, UNITS).await;
    finish(assembly).await;
    // Broken: breakpoints in both units and steps in `beats`, through two
    // idle phases.
    let (mut mgmt, assembly, handle, broken, _runtime) =
        units_stopped_at_one(dir.path(), "12000").await;
    set_breakpoint(&mut mgmt, &handle, serde_json::json!({"at": 2500}))
        .await
        .unwrap();
    set_breakpoint(
        &mut mgmt,
        &handle,
        serde_json::json!({"unit": "beats", "at": 9123}),
    )
    .await
    .unwrap();
    resume_block(&mut mgmt, &handle, UNITS).await;
    let step = format!("{handle}/blocks/{}/step", PathComponent::encode(UNITS));
    let mut stops = 0;
    loop {
        let turn = get(&mut mgmt, &block_at(UNITS, "turn")).await.unwrap();
        if field(&turn, "status") == Some(Value::from("finished")) {
            break;
        }
        if field(&turn, "held") == Some(Value::Bool(true)) {
            stops += 1;
            put(
                &mut mgmt,
                &step,
                serde_json::json!({"budget": 333, "unit": "beats"}),
            )
            .await
            .unwrap();
            resume_block(&mut mgmt, &handle, UNITS).await;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(stops, 2);
    finish(assembly).await;
    let broken_ops = ops_of(&broken, UNITS).await;
    assert_eq!(
        operations_at_stamps(&broken_ops),
        operations_at_stamps(&ops_of(&plain, UNITS).await)
    );
    assert!(broken_ops.iter().any(|op| op_of(op) == "turn"
        && field(op, "limits").is_some()
        && reason_of(op) == Some(Value::from("step"))));
    assert!(broken_ops
        .iter()
        .filter(|op| op_of(op) != "turn")
        .all(|op| field(op, "stamp").is_none_or(|stamp| matches!(stamp, Value::Map(_)))));
    // It replays.
    let lines = lines_of(&broken).await;
    let replay = |lines: Vec<Value>| {
        let dir = dir.path().to_path_buf();
        async move {
            let log = memory_log();
            for line in lines {
                log.write(&path!("append"), Record::parsed(line))
                    .await
                    .unwrap();
            }
            let provider: Arc<TranscriptProvider> = Arc::new(move |_: &str| Ok(log.clone()));
            let runtime = runtime_with(
                config()
                    .with_determinism(Determinism::Seeded { seed: 7 })
                    .with_transcripts(TranscriptMode::Replay(provider)),
                ScriptedStdio::interactive(),
            );
            finish(instantiate(
                &runtime,
                &dir,
                &units_wat(),
                &["12000", "10", "1"],
            ))
            .await
        }
    };
    let cell = replay(lines.clone()).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    // An edited `beats` stamp diverges at its entry.
    let at = lines
        .iter()
        .position(|line| {
            op_of(line) == "read"
                && field(line, "path") == Some(Value::from("iso/random/int"))
                && field(line, "stamp").is_some()
        })
        .unwrap();
    let mut edited_lines = lines.clone();
    let mut stamp = field(&lines[at], "stamp").unwrap();
    if let Value::Map(map) = &mut stamp {
        let beats = integer(&map["beats"]);
        map.insert("beats".to_string(), Value::Integer(beats + 1));
    }
    edited_lines[at] = edited(&lines[at], "stamp", stamp);
    let cell = replay(edited_lines).await;
    assert_eq!(cell.state(), BlockState::Failed);
    let error = cell.last_error().unwrap();
    assert!(error.contains(&format!("entry {at}")), "{error}");
}

// === The `time` unit (spec 16, *The `time` unit*) ===

/// Nanoseconds per virtual-clock tick.
const TICK: u64 = 1_000_000;

/// Where a recorded run's clock stood, as a seek's fast-forward counts
/// it: at its first idle return (`c0`), the advance the next line carries
/// (the idle stretch), and at the boundary where its stamp is `stamp`.
fn clock_walk(ops: &[Value], stamp: u64) -> (u64, u64, u64) {
    let mut ticks = 0u64;
    let (mut idle, mut stretch, mut at) = (None, None, None);
    for (i, op) in ops.iter().enumerate() {
        let advance = field(op, "advance_ns").map_or(0, |a| integer(&a) as u64);
        ticks += advance.div_ceil(TICK);
        let found = field(op, "answer/found").is_some();
        match (op_of(op).as_str(), field(op, "path")) {
            ("read", Some(Value::String(path)))
                if found && path.starts_with("iso/time/") && !path.contains("after") =>
            {
                ticks += 1;
            }
            ("turned", _) => {
                if idle.is_none() && field(op, "result").map(|r| integer(&r)) == Some(1) {
                    idle = Some(ticks * TICK);
                    stretch = ops
                        .get(i + 1)
                        .and_then(|next| field(next, "advance_ns"))
                        .map(|a| integer(&a) as u64);
                }
                let stamped = field(op, "stamp").map(|s| integer(&s) as u64);
                if stamped == Some(stamp) && at.is_none() {
                    at = Some(ticks * TICK);
                }
            }
            _ => {}
        }
    }
    (
        idle.expect("an idle return"),
        stretch.expect("an idle stretch"),
        at.expect("the boundary"),
    )
}

/// The key of the one Block of instance `handle`.
async fn only_key(mgmt: &mut ManagementStore, handle: &str) -> String {
    match get(mgmt, &format!("{handle}/blocks")).await {
        Some(Value::Map(blocks)) if blocks.len() == 1 => {
            let name = blocks.keys().next().unwrap();
            PathComponent::key_of(name).unwrap().into_owned()
        }
        other => panic!("not one block: {other:?}"),
    }
}

/// Wait until the one Block of instance `handle` is held with `ready`
/// true of its `turn`.
async fn counter_held(
    mgmt: &mut ManagementStore,
    handle: &str,
    ready: impl Fn(&Value) -> bool,
) -> Value {
    let key = only_key(mgmt, handle).await;
    let deadline = tokio::time::Instant::now() + HANG_GUARD;
    loop {
        let turn = units_turn(mgmt, handle, &key).await;
        if field(&turn, "held") == Some(Value::Bool(true)) && ready(&turn) {
            return turn;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{handle} never held there: {turn:?}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// A `turn` read's `time`.
fn time_of(turn: &Value) -> u64 {
    integer(&field(turn, "time").expect("a virtual clock")) as u64
}

/// After the release at its landing, `turns/c` of instance `handle` stops
/// at its breakpoint at tick 6000, the end of the wake turn: its clock
/// there, which must be the straight run's.
async fn clock_after_the_wake(mgmt: &mut ManagementStore, handle: &str) -> u64 {
    let key = PathComponent::encode(&only_key(mgmt, handle).await).to_string();
    let breakpoints = format!("{handle}/blocks/{key}/breakpoints");
    if breakpoint_listing(mgmt, &breakpoints).await.is_empty() {
        put(mgmt, &breakpoints, serde_json::json!({"at": 6000}))
            .await
            .unwrap();
    }
    put(
        mgmt,
        &format!("{handle}/blocks/{key}/turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    put(mgmt, &format!("{handle}/paused"), serde_json::json!(false))
        .await
        .unwrap();
    let turn = counter_held(mgmt, handle, |turn| stamp_of(turn) == 6000).await;
    time_of(&turn)
}

/// The ids a `breakpoints` collection lists.
async fn breakpoint_listing(mgmt: &mut ManagementStore, at: &str) -> Vec<String> {
    match get(mgmt, at).await {
        Some(Value::Map(map)) => map.keys().cloned().collect(),
        other => panic!("not a listing: {other:?}"),
    }
}

/// Spec 16 test 37 under one virtual clock: a seek and an `until` in
/// `time` at an instant inside the counter's first idle stretch land with
/// the Block idle after its idle turn, its wake set in force, `turn.time`
/// reading the instant; a checkpoint there holds the pending advance; the
/// run handed off from there (or restored from it) wakes when the straight
/// run did (its clock at the end of the wake turn is the straight run's). A
/// `time` breakpoint hits the same instant with the Block idle, and its
/// release gives the same wake.
async fn time_target_lands_inside_an_idle_stretch(determinism: Determinism) {
    let dir = tempfile::tempdir().unwrap();
    let args = ["12000"];
    // The straight run, recorded. (A seek past a recorded stop is refused,
    // spec 16 rule 4, so it runs unstopped.)
    let (transcripts, provider) = shared_transcripts();
    let record = runtime_with(
        config()
            .with_determinism(determinism.clone())
            .with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    finish(instantiate(&record, dir.path(), &counter_wat(), &args)).await;
    let ops = ops_of(&transcripts, "turns/c").await;
    let (c0, stretch, straight) = clock_walk(&ops, 6000);
    assert!(stretch >= 2 * TICK, "an idle stretch: {stretch}");
    // An instant inside the stretch, on a whole tick.
    let t = c0 + (stretch / 2).div_ceil(TICK) * TICK;
    assert!(c0 < t && t < c0 + stretch);

    // A pausing seek in `time` lands inside the stretch.
    let seek = runtime_with(
        config()
            .with_determinism(determinism.clone())
            .with_transcripts(TranscriptMode::SeekStamp {
                unit: Some("time".to_string()),
                provider: provider.clone(),
                target: "turns/c".to_string(),
                stamp: t,
                pause: true,
                to: Arc::new(|_: &str| None),
            }),
        ScriptedStdio::interactive(),
    );
    let (mut mgmt, assembly, handle) =
        instantiate_managed(&seek, dir.path(), &counter_wat(), &args).await;
    let turn = counter_held(&mut mgmt, &handle, |turn| {
        field(turn, "time").is_some_and(|_| time_of(turn) == t)
    })
    .await;
    assert_eq!(field(&turn, "status"), Some(Value::from("idle")));
    assert_eq!(stamp_of(&turn), 5000);
    assert!(field(&turn, "wake").is_some(), "its wake set is in force");
    // A checkpoint there holds the pending advance, and a fork of it (its
    // breakpoint at 6000 too) wakes as the straight run did.
    put(
        &mut mgmt,
        &format!(
            "{handle}/blocks/{}/breakpoints",
            PathComponent::encode("turns/c")
        ),
        serde_json::json!({"at": 6000}),
    )
    .await
    .unwrap();
    let landing = put(
        &mut mgmt,
        &format!("{handle}/checkpoints"),
        serde_json::json!({}),
    )
    .await
    .unwrap();
    let value = get(&mut mgmt, &landing.to_string()).await.unwrap();
    let block = field(&value, "blocks").unwrap();
    let Value::Map(block) = block else { panic!() };
    let entry = block.values().next().unwrap();
    assert_eq!(
        integer(&field(entry, "iso/sources/advance_ns").unwrap()) as u64,
        t - c0
    );
    assert_eq!(clock_after_the_wake(&mut mgmt, &handle).await, straight);
    drop(assembly);
    // Restored in a runtime of its own (with the same determinism).
    let fresh = runtime_with(
        config().with_determinism(determinism.clone()),
        ScriptedStdio::interactive(),
    );
    let mut other = fresh.management_store(dir.path());
    for item in ManagementStore::checkpoint_items(&value).unwrap() {
        let bytes = mgmt.read_detached(&at(&item)).await.unwrap().unwrap();
        other.write_detached(&at(&item), bytes).await.unwrap();
    }
    let imported = other
        .write_detached(&at("checkpoints"), Record::parsed(value))
        .await
        .unwrap();
    let fork = put(
        &mut other,
        "instances",
        serde_json::json!({"from": {"path": imported.to_string()}, "start": "held"}),
    )
    .await
    .unwrap();
    assert_eq!(
        clock_after_the_wake(&mut other, &fork.to_string()).await,
        straight
    );

    // A `time` breakpoint hits the instant with the Block idle: a run
    // recorded from its own stop at tick 1 (a checkpoint there, `before`).
    let (_, breaking) = shared_transcripts();
    let live = runtime_with(
        config()
            .with_determinism(determinism)
            .with_transcripts(TranscriptMode::Record(breaking.clone())),
        ScriptedStdio::interactive(),
    );
    let (mgmt, assembly, handle) =
        instantiate_managed(&live, dir.path(), &counter_wat(), &["12000", "10", "1"]).await;
    let mut mgmt = mgmt.with_transcripts(breaking);
    counter_held(&mut mgmt, &handle, status_is("stopped")).await;
    let before = put(
        &mut mgmt,
        &format!("{handle}/checkpoints"),
        serde_json::json!({}),
    )
    .await
    .unwrap();
    put(
        &mut mgmt,
        &format!(
            "{handle}/blocks/{}/breakpoints",
            PathComponent::encode("turns/c")
        ),
        serde_json::json!({"unit": "time", "at": t}),
    )
    .await
    .unwrap();
    resume_block(&mut mgmt, &handle, "turns/c").await;
    let turn = counter_held(&mut mgmt, &handle, |turn| field(turn, "hit").is_some()).await;
    assert_eq!(time_of(&turn), t);
    assert_eq!(field(&turn, "status"), Some(Value::from("idle")));
    assert_eq!(field(&turn, "hit/0/unit"), Some(Value::from("time")));
    assert_eq!(clock_after_the_wake(&mut mgmt, &handle).await, straight);
    resume_block(&mut mgmt, &handle, "turns/c").await;
    finish(assembly).await;

    // A held restore of `before`, replaying `until` the same instant, lands
    // there too.
    let fork = put(
        &mut mgmt,
        "instances",
        serde_json::json!({
            "from": {"path": before.to_string()},
            "start": "held",
            "replay": {"turns/c": {"transcript": "turns/c", "until": {"unit": "time", "at": t}}},
        }),
    )
    .await
    .unwrap();
    let turn = counter_held(&mut mgmt, &fork.to_string(), |turn| {
        field(turn, "time").is_some_and(|_| time_of(turn) == t)
    })
    .await;
    assert_eq!(field(&turn, "status"), Some(Value::from("idle")));
    assert_eq!(stamp_of(&turn), 5000);
    assert_eq!(
        clock_after_the_wake(&mut mgmt, &fork.to_string()).await,
        straight
    );
}

/// Spec 16 test 37: under `Seeded` and under `Simulation`; under `Live`, a
/// seek, an `until` and a breakpoint in `time` are each `conflict`, and a
/// step in `time` is `invalid_argument`.
#[tokio::test(flavor = "multi_thread")]
async fn a_time_target_lands_inside_an_idle_stretch() {
    time_target_lands_inside_an_idle_stretch(Determinism::Seeded { seed: 7 }).await;
    time_target_lands_inside_an_idle_stretch(Determinism::Simulation { seed: 7 }).await;

    let dir = tempfile::tempdir().unwrap();
    let (_, provider) = shared_transcripts();
    let record = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let (mgmt, assembly, handle) =
        instantiate_managed(&record, dir.path(), &counter_wat(), &["6000", "10", "1"]).await;
    let mut mgmt = mgmt.with_transcripts(provider.clone());
    counter_held(&mut mgmt, &handle, status_is("stopped")).await;
    let before = put(
        &mut mgmt,
        &format!("{handle}/checkpoints"),
        serde_json::json!({}),
    )
    .await
    .unwrap();
    let refused = put(
        &mut mgmt,
        "instances",
        serde_json::json!({
            "from": {"path": before.to_string()},
            "start": "held",
            "replay": {"turns/c": {"transcript": "turns/c", "until": {"unit": "time", "at": 5}}},
        }),
    )
    .await;
    assert!(
        matches!(refused, Err(Error::Conflict { .. })),
        "{refused:?}"
    );
    let refused = put(
        &mut mgmt,
        &format!(
            "{handle}/blocks/{}/breakpoints",
            PathComponent::encode("turns/c")
        ),
        serde_json::json!({"unit": "time", "at": 1}),
    )
    .await;
    assert!(
        matches!(refused, Err(Error::Conflict { .. })),
        "{refused:?}"
    );
    let refused = put(
        &mut mgmt,
        &format!("{handle}/blocks/{}/step", PathComponent::encode("turns/c")),
        serde_json::json!({"budget": 1, "unit": "time"}),
    )
    .await;
    assert!(
        matches!(refused, Err(Error::InvalidArgument { .. })),
        "{refused:?}"
    );
    resume_block(&mut mgmt, &handle, "turns/c").await;
    finish(assembly).await;
    let seek = runtime_with(
        config().with_transcripts(TranscriptMode::SeekStamp {
            unit: Some("time".to_string()),
            provider,
            target: "turns/c".to_string(),
            stamp: 1,
            pause: false,
            to: Arc::new(|_: &str| None),
        }),
        ScriptedStdio::interactive(),
    );
    let cell = finish(instantiate(
        &seek,
        dir.path(),
        &counter_wat(),
        &["6000", "10", "1"],
    ))
    .await;
    assert!(
        matches!(
            cell.last_failure().as_deref(),
            Some(featherweight_runtime::RuntimeError::Store(
                Error::Conflict { .. }
            ))
        ),
        "{:?}",
        cell.last_failure()
    );
}

/// A checkpointable turn-driven Block whose first turn stops (`3`); its
/// second arms an `iso/timers` timer of 50 ms and goes idle with no wake
/// set (its mailbox wakes it); its third drains its mailbox and finishes.
fn timer_idler() -> String {
    timer_idler_ms(50)
}

/// [`timer_idler`] with a timer of `ms`.
fn timer_idler_ms(ms: u32) -> String {
    let manifest = r#"{"turn":{"unit":"turns"}}"#.replace('"', "\\22");
    let timer = format!(r#"{{"ms":{ms},"tag":"t"}}"#);
    // Its data ends before the next segment's, at 1150.
    assert!(1120 + timer.len() <= 1150);
    let timer = timer.as_str();
    format!(
        r#"(module
  (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
  (import "structfs" "write" (func $write (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (global $turns (export "turns") (mut i32) (i32.const 0))
  (data (i32.const 1024) "{manifest}")
  (data (i32.const 1100) "iso/timers")
  (data (i32.const 1120) "{timer_text}")
  (data (i32.const 1150) "iso/server/requests/pending")
  (func (export "block_alloc") (param i32) (result i32) (i32.const 65536))
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1024))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 25))
    (i32.const 0))
  (func (export "turn") (param $budget i64) (result i32)
    (if (i64.eqz (local.get $budget)) (then (return (i32.const 1))))
    (global.set $turns (i32.add (global.get $turns) (i32.const 1)))
    (if (i32.eq (global.get $turns) (i32.const 1)) (then (return (i32.const 3))))
    (if (i32.eq (global.get $turns) (i32.const 2))
      (then
        (drop (call $write (i32.const 1100) (i32.const 10) (i32.const 1120) (i32.const {tl})
          (i32.const 16)))
        (return (i32.const 1))))
    (drop (call $read (i32.const 1150) (i32.const 27) (i32.const 16)))
    (i32.const 2)))"#,
        timer_text = timer.replace('"', "\\22"),
        tl = timer.len(),
    )
}

/// Spec 16, *Controlling turns* (zaqaru prototype, problem 8): a step of a
/// held Block idle on a time wake. Under a virtual clock the Block's clock
/// moves to its earliest time wake first, as its idle wait would, so the
/// wake fires and the step's turn begins with it (`woke` `{"reason":
/// "step", "watches": ["t"], …}`), and the turn line records the advance;
/// a `time` breakpoint before the wake stops the Block there instead, with
/// no turn. Under `Live` no clock moves: a wake not yet due is not found.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_of_an_idle_block_reaches_its_time_wake() {
    // Idle on a 50 s `iso/time/after` wake, four turns in all.
    let wat = clocker(
        r#"{"watches":[{"path":"iso/time/after/50000","tag":"t"}]}"#,
        4,
    );
    let start = |determinism: Determinism| {
        let wat = wat.clone();
        async move {
            let dir = tempfile::tempdir().unwrap();
            let (transcripts, provider) = shared_transcripts();
            let runtime = runtime_with(
                config()
                    .with_determinism(determinism)
                    .with_transcripts(TranscriptMode::Record(provider)),
                ScriptedStdio::interactive(),
            );
            let (mut mgmt, _assembly, handle) =
                instantiate_managed(&runtime, dir.path(), &wat, &[]).await;
            let idle = turn_when(&mut mgmt, "turns/c", |turn| {
                status_is("idle")(turn) && turns_of(turn) == 1
            })
            .await;
            put(
                &mut mgmt,
                &format!("{handle}/paused"),
                serde_json::json!(true),
            )
            .await
            .unwrap();
            (dir, runtime, mgmt, handle, transcripts, idle)
        }
    };
    let step = |mgmt: &mut ManagementStore| {
        let mut mgmt = mgmt.clone();
        async move {
            put(
                &mut mgmt,
                &block_at("turns/c", "step"),
                serde_json::json!({"budget": 1}),
            )
            .await
            .unwrap();
            get(&mut mgmt, &block_at("turns/c", "turn")).await.unwrap()
        }
    };

    // Seeded: the step reaches the wake 50 s on, at once.
    let (_dir, _runtime, mut mgmt, handle, transcripts, idle) =
        start(Determinism::Seeded { seed: 3 }).await;
    let began = std::time::Instant::now();
    let turn = step(&mut mgmt).await;
    assert!(began.elapsed() < Duration::from_secs(10));
    assert_eq!(turns_of(&turn), 2, "{turn:?}");
    assert!(
        time_of(&turn) >= time_of(&idle) + 50_000 * TICK,
        "{idle:?} {turn:?}"
    );
    let woke = wokes(&transcripts).await.pop().unwrap();
    assert_eq!(field(&woke, "reason"), Some(Value::from("step")));
    assert_eq!(
        field(&woke, "watches"),
        Some(Value::Array(vec![Value::from("t")]))
    );
    // Each step reaches the next wake.
    let again = step(&mut mgmt).await;
    assert_eq!(turns_of(&again), 3);
    assert!(time_of(&again) >= time_of(&turn) + 50_000 * TICK);
    // A `time` breakpoint before the next wake: the step stops there.
    let at = time_of(&again) + 10_000 * TICK;
    put(
        &mut mgmt,
        &block_at("turns/c", "breakpoints"),
        serde_json::json!({"unit": "time", "at": at}),
    )
    .await
    .unwrap();
    let stopped = step(&mut mgmt).await;
    assert_eq!(turns_of(&stopped), 3, "no turn ran: {stopped:?}");
    assert_eq!(time_of(&stopped), at);
    assert_eq!(field(&stopped, "hit/0/unit"), Some(Value::from("time")));
    put(&mut mgmt, &handle, serde_json::Value::Null)
        .await
        .unwrap();

    // Live: the host's clock is not moved; the wake is not due.
    let (_dir, _runtime, mut mgmt, handle, transcripts, _) = start(Determinism::Live).await;
    let turn = step(&mut mgmt).await;
    assert_eq!(turns_of(&turn), 2);
    let woke = wokes(&transcripts).await.pop().unwrap();
    assert_eq!(
        woke,
        Value::Map([("reason".to_string(), Value::from("step"))].into())
    );
    put(&mut mgmt, &handle, serde_json::Value::Null)
        .await
        .unwrap();
}

/// Spec 16, *Stepping an idle Block* (review round 1, finding 3): under
/// `Simulation` a step moves no clock, as under `Live`. Two instances share
/// the scheduler, each idle on a 50 s `time/after` wake; the first, held,
/// is stepped: its turn begins with no wake and its clock stands where it
/// was (moving it alone would put it ahead of its peer's for good).
#[tokio::test(flavor = "multi_thread")]
async fn a_simulated_step_moves_no_clock() {
    let dir = tempfile::tempdir().unwrap();
    let (transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Simulation { seed: 5 })
            .with_transcripts(TranscriptMode::Record(provider)),
        ScriptedStdio::interactive(),
    );
    let wat = clocker(
        r#"{"watches":[{"path":"iso/time/after/50000","tag":"t"}]}"#,
        4,
    );
    std::fs::write(dir.path().join("clock.wasm"), wat::parse_str(&wat).unwrap()).unwrap();
    let mut mgmt = runtime.management_store(dir.path());
    // `a` held from its start, stopping (idle) at its first boundary.
    for name in ["a", "b"] {
        let definition = serde_json::json!({
            "assembly": format!("clock{name}"),
            "blocks": {name: {"artifact": "clock.wasm"}},
            "public": name,
        });
        let def = match name {
            "a" => serde_json::json!({"definition": definition, "start": "held"}),
            _ => definition,
        };
        put(&mut mgmt, "instances", def).await.unwrap();
    }
    let turn_at = |leaf: &str| {
        format!(
            "instances/outstanding/0/blocks/{}/{leaf}",
            PathComponent::encode("clocka/a")
        )
    };
    put(
        &mut mgmt,
        &turn_at("breakpoints"),
        serde_json::json!({"at": 1}),
    )
    .await
    .unwrap();
    put(
        &mut mgmt,
        "instances/outstanding/0/paused",
        serde_json::json!(false),
    )
    .await
    .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let idle = loop {
        let turn = get(&mut mgmt, &turn_at("turn")).await.unwrap();
        if field(&turn, "status") == Some(Value::from("idle"))
            && field(&turn, "held") == Some(Value::Bool(true))
        {
            break turn;
        }
        assert!(tokio::time::Instant::now() < deadline, "{turn:?}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    put(
        &mut mgmt,
        &turn_at("step"),
        serde_json::json!({"budget": 1}),
    )
    .await
    .unwrap();
    let stepped = get(&mut mgmt, &turn_at("turn")).await.unwrap();
    assert_eq!(turns_of(&stepped), turns_of(&idle) + 1, "{stepped:?}");
    // One tick for the step's own clock read, no more.
    assert!(
        time_of(&stepped) < time_of(&idle) + 50_000 * TICK,
        "{idle:?} {stepped:?}"
    );
    let log = transcripts.lock().unwrap()["clocka/a"].clone();
    let lines = read_log(&log).await.unwrap();
    let woke = operations(&lines)
        .unwrap()
        .filter(|(_, line)| op_of(line) == "turn")
        .map(|(_, line)| field(&line, "woke").unwrap())
        .last()
        .unwrap();
    assert_eq!(field(&woke, "reason"), Some(Value::from("step")));
    assert_eq!(field(&woke, "watches"), None, "{woke:?}");
    for id in [0, 1] {
        put(
            &mut mgmt,
            &format!("instances/outstanding/{id}"),
            serde_json::Value::Null,
        )
        .await
        .unwrap();
    }
}

/// Under `Seeded`, a `time` breakpoint deleted while an idle Block's wait
/// keeps it among its time wakes wakes nothing: no turn runs, and the
/// clock does not move to the deleted instant.
#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_time_breakpoint_wakes_no_idle_block() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(
        config().with_determinism(Determinism::Seeded { seed: 2 }),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = runtime.management_store(dir.path());
    // A timer of 50 s: the Block stays idle well past the test.
    std::fs::write(
        dir.path().join("t.wasm"),
        wat::parse_str(timer_idler_ms(50_000)).unwrap(),
    )
    .unwrap();
    let def = serde_json::json!({
        "assembly": "a", "blocks": {"t": {"artifact": "t.wasm"}}, "public": "t",
    });
    let handle = put(&mut mgmt, "instances", def).await.unwrap().to_string();
    counter_held(&mut mgmt, &handle, status_is("stopped")).await;
    let turn_at = format!("{handle}/blocks/{}/turn", PathComponent::encode("a/t"));
    put(&mut mgmt, &turn_at, serde_json::json!({"resume": true}))
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + HANG_GUARD;
    let idle = loop {
        let turn = units_turn(&mut mgmt, &handle, "a/t").await;
        if field(&turn, "status") == Some(Value::from("idle")) && turns_of(&turn) == 2 {
            break turn;
        }
        assert!(tokio::time::Instant::now() < deadline, "{turn:?}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    let breakpoints = format!(
        "{handle}/blocks/{}/breakpoints",
        PathComponent::encode("a/t")
    );
    let id = put(
        &mut mgmt,
        &breakpoints,
        serde_json::json!({"unit": "time", "at": time_of(&idle) + 150 * TICK}),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    put(&mut mgmt, &id.to_string(), serde_json::Value::Null)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let later = units_turn(&mut mgmt, &handle, "a/t").await;
    assert_eq!(turns_of(&later), 2, "{later:?}");
    assert_eq!(field(&later, "status"), Some(Value::from("idle")));
    assert_eq!(time_of(&later), time_of(&idle));
    assert_eq!(field(&later, "hit"), None);
}

/// Under `Seeded`, a far `time` breakpoint changes nothing an idle Block
/// reads: woken by its mailbox (a timer's event) before it, the Block's
/// clock advances as without it, and the run records the same lines.
#[tokio::test(flavor = "multi_thread")]
async fn a_pending_time_breakpoint_leaves_an_input_wake_unchanged() {
    async fn run(breakpoint: bool) -> Vec<Value> {
        let dir = tempfile::tempdir().unwrap();
        let (transcripts, provider) = shared_transcripts();
        let runtime = runtime_with(
            config()
                .with_determinism(Determinism::Seeded { seed: 2 })
                .with_transcripts(TranscriptMode::Record(provider.clone())),
            ScriptedStdio::interactive(),
        );
        let mut mgmt = runtime
            .management_store(dir.path())
            .with_transcripts(provider);
        std::fs::write(
            dir.path().join("t.wasm"),
            wat::parse_str(timer_idler_ms(300)).unwrap(),
        )
        .unwrap();
        let def = serde_json::json!({
            "assembly": "a", "blocks": {"t": {"artifact": "t.wasm"}}, "public": "t",
        });
        let handle = put(&mut mgmt, "instances", def).await.unwrap().to_string();
        counter_held(&mut mgmt, &handle, status_is("stopped")).await;
        let block = PathComponent::encode("a/t");
        put(
            &mut mgmt,
            &format!("{handle}/blocks/{block}/turn"),
            serde_json::json!({"resume": true}),
        )
        .await
        .unwrap();
        let deadline = tokio::time::Instant::now() + HANG_GUARD;
        let idle = loop {
            let turn = units_turn(&mut mgmt, &handle, "a/t").await;
            if field(&turn, "status") == Some(Value::from("idle")) {
                break turn;
            }
            assert!(tokio::time::Instant::now() < deadline, "{turn:?}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        if breakpoint {
            put(
                &mut mgmt,
                &format!("{handle}/blocks/{block}/breakpoints"),
                serde_json::json!({"unit": "time", "at": time_of(&idle) + 10_000 * TICK}),
            )
            .await
            .unwrap();
        }
        finished(&mut mgmt, &handle, "a/t").await;
        ops_of(&transcripts, "a/t").await
    }
    assert_eq!(run(true).await, run(false).await);
}

/// Wait until the Block `key` of instance `handle` has finished.
async fn finished(mgmt: &mut ManagementStore, handle: &str, key: &str) {
    let deadline = tokio::time::Instant::now() + HANG_GUARD;
    loop {
        let turn = units_turn(mgmt, handle, key).await;
        if field(&turn, "status") == Some(Value::from("finished")) {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "{turn:?}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Spec 16 test 46: under `Seeded`, a `time` breakpoint that a turn's own
/// clock reads pass is hit at the boundary ending that turn — the Block
/// stopped after a `0`, idle after a `1`. Under `Simulation`, a `time`
/// breakpoint at the instant of its instance's timers holds the instance
/// before any of them fires — another Block's of the instance, first in
/// key order, included (a checkpoint there holds both timers armed, no
/// event unread) — while a second instance's timer at that instant fires.
#[tokio::test(flavor = "multi_thread")]
async fn a_time_breakpoint_hits_at_a_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let (mut mgmt, assembly, handle, _transcripts, _runtime) =
        units_stopped_at_one(dir.path(), "1000000").await;
    let turn = get(&mut mgmt, &block_at(UNITS, "turn")).await.unwrap();
    let now = time_of(&turn);
    // The turn from tick 1 to 1001 reads the clock at 500 and at 1000.
    set_breakpoint(
        &mut mgmt,
        &handle,
        serde_json::json!({"unit": "time", "at": now + 1}),
    )
    .await
    .unwrap();
    resume_block(&mut mgmt, &handle, UNITS).await;
    let turn = held_turn(&mut mgmt, |turn| tb(turn).0 > 1).await;
    assert_eq!(tb(&turn).0, 1001);
    assert_eq!(field(&turn, "status"), Some(Value::from("stopped")));
    assert_eq!(field(&turn, "hit/0/unit"), Some(Value::from("time")));
    assert_eq!(time_of(&turn), now + 2 * TICK);
    // The turn from 4001 to its idle return at 5000 reads it at 4500 and
    // in its idle bookkeeping.
    set_breakpoint(&mut mgmt, &handle, serde_json::json!({"at": 4001}))
        .await
        .unwrap();
    resume_block(&mut mgmt, &handle, UNITS).await;
    let turn = held_turn(&mut mgmt, |turn| tb(turn).0 > 1001).await;
    assert_eq!(tb(&turn).0, 4001);
    let now = time_of(&turn);
    set_breakpoint(
        &mut mgmt,
        &handle,
        serde_json::json!({"unit": "time", "at": now + 1}),
    )
    .await
    .unwrap();
    resume_block(&mut mgmt, &handle, UNITS).await;
    let turn = held_turn(&mut mgmt, |turn| tb(turn).0 > 4001).await;
    assert_eq!(tb(&turn).0, 5000);
    assert_eq!(field(&turn, "status"), Some(Value::from("idle")));
    assert_eq!(field(&turn, "hit/0/unit"), Some(Value::from("time")));
    release(&mut mgmt).await;
    drop(assembly);

    // Under `Simulation`, two instances of the timer idler on one
    // scheduler — the first with two Blocks, `t` and `u` — every timer at
    // one instant, and a breakpoint at that instant on `u`, the second in
    // key order: the instance is held before either of its Blocks' timers
    // fires.
    let runtime = runtime_with(
        config().with_determinism(Determinism::Simulation { seed: 2 }),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = runtime.management_store(dir.path());
    std::fs::write(
        dir.path().join("t.wasm"),
        wat::parse_str(timer_idler()).unwrap(),
    )
    .unwrap();
    let mut handles = Vec::new();
    for (name, blocks) in [("a", &["t", "u"][..]), ("b", &["t"][..])] {
        let blocks: serde_json::Map<_, _> = blocks
            .iter()
            .map(|b| (b.to_string(), serde_json::json!({"artifact": "t.wasm"})))
            .collect();
        let def = serde_json::json!({"assembly": name, "blocks": blocks, "public": "t"});
        handles.push(put(&mut mgmt, "instances", def).await.unwrap().to_string());
    }
    let turn_of =
        |handle: &str, key: &str| format!("{handle}/blocks/{}/turn", PathComponent::encode(key));
    let stopped = |mgmt: &mut ManagementStore, handle: String, key: &'static str| {
        let mut mgmt = mgmt.clone();
        async move {
            let deadline = tokio::time::Instant::now() + HANG_GUARD;
            loop {
                let turn = units_turn(&mut mgmt, &handle, key).await;
                if field(&turn, "status") == Some(Value::from("stopped")) {
                    return;
                }
                assert!(tokio::time::Instant::now() < deadline, "{turn:?}");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    };
    // Each Block's first turn stops it; `u`'s waits for `t`'s release. Time
    // stands still while the instance is held, so both arm their timers at
    // the same clock.
    let resume = |mgmt: &mut ManagementStore, handle: String, key: &'static str| {
        let mut mgmt = mgmt.clone();
        let at = turn_of(&handle, key);
        async move {
            put(&mut mgmt, &at, serde_json::json!({"resume": true}))
                .await
                .unwrap();
        }
    };
    stopped(&mut mgmt, handles[1].clone(), "b/t").await;
    // Whichever of `t` and `u` the schedule ran first stopped; the other
    // waits, created, for its release.
    let deadline = tokio::time::Instant::now() + HANG_GUARD;
    let (first, second) = loop {
        let t = units_turn(&mut mgmt, &handles[0], "a/t").await;
        let u = units_turn(&mut mgmt, &handles[0], "a/u").await;
        match (field(&t, "status"), field(&u, "status")) {
            (Some(s), _) if s == Value::from("stopped") => break ("a/t", "a/u"),
            (_, Some(s)) if s == Value::from("stopped") => break ("a/u", "a/t"),
            _ => {}
        }
        assert!(tokio::time::Instant::now() < deadline, "{t:?} {u:?}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    resume(&mut mgmt, handles[0].clone(), first).await;
    stopped(&mut mgmt, handles[0].clone(), second).await;
    put(
        &mut mgmt,
        &format!(
            "{}/blocks/{}/breakpoints",
            handles[0],
            PathComponent::encode("a/u")
        ),
        serde_json::json!({"unit": "time", "at": 50 * TICK}),
    )
    .await
    .unwrap();
    resume(&mut mgmt, handles[0].clone(), second).await;
    resume(&mut mgmt, handles[1].clone(), "b/t").await;
    // `u`: held idle at 50 ms; `t` beside it idle too. Neither timer fired.
    let deadline = tokio::time::Instant::now() + HANG_GUARD;
    let turn = loop {
        let turn = units_turn(&mut mgmt, &handles[0], "a/u").await;
        if field(&turn, "hit").is_some() {
            break turn;
        }
        assert!(tokio::time::Instant::now() < deadline, "{turn:?}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    assert_eq!(time_of(&turn), 50 * TICK);
    assert_eq!(field(&turn, "status"), Some(Value::from("idle")));
    assert_eq!(turns_of(&turn), 2);
    let checkpoint = put(
        &mut mgmt,
        &format!("{}/checkpoints", handles[0]),
        serde_json::json!({}),
    )
    .await
    .unwrap();
    let value = get(&mut mgmt, &checkpoint.to_string()).await.unwrap();
    let Some(Value::Map(captured)) = field(&value, "blocks") else {
        panic!("{value:?}");
    };
    for key in ["a/t", "a/u"] {
        let held = captured[key].clone();
        assert_eq!(field(&held, "status"), Some(Value::from("idle")), "{key}");
        assert_eq!(turns_of(&held), 2, "{key}");
        assert_ne!(
            field(&held, "iso/timers"),
            Some(Value::Map(BTreeMap::new())),
            "{key}"
        );
        let unread = match field(&held, "iso/unread") {
            Some(Value::Array(unread)) => unread.len(),
            _ => 0,
        };
        assert_eq!(unread, 0, "{key}: {held:?}");
    }
    // The other instance: its timer fired at that instant, and it finished.
    finished(&mut mgmt, &handles[1], "b/t").await;
    // Released, both timers fire and both Blocks finish.
    put(
        &mut mgmt,
        &turn_of(&handles[0], "a/u"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    finished(&mut mgmt, &handles[0], "a/t").await;
    finished(&mut mgmt, &handles[0], "a/u").await;
}

/// Spec 16, *The manifest*: the host chooses each budget. With a host
/// quantum, every ordinary turn's budget is the host's, not the
/// manifest's `turn.quantum` (1000 for the counter).
#[tokio::test(flavor = "multi_thread")]
async fn a_host_quantum_replaces_the_manifests() {
    let (transcripts, provider) = shared_transcripts();
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(
        config()
            .with_transcripts(TranscriptMode::Record(provider))
            .with_turn_quantum(700),
        ScriptedStdio::interactive(),
    );
    let cell = finish(instantiate(&runtime, dir.path(), &counter_wat(), &["3000"])).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    let budgets: Vec<Value> = lines_of(&transcripts)
        .await
        .iter()
        .filter(|line| op_of(line) == "turn")
        .filter_map(|line| field(line, "budget"))
        .collect();
    assert!(!budgets.is_empty());
    assert!(
        budgets
            .iter()
            .all(|b| *b == Value::Unsigned(700) || *b == Value::Integer(700)),
        "{budgets:?}"
    );
}
