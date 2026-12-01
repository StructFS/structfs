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
        tokio::time::sleep(Duration::from_millis(300)).await;
        match kind {
            "mailbox" => {
                // The request wakes it; the turn it begins serves it, and
                // what it read at `iso/turn/woke` names the mailbox.
                let woke =
                    tokio::time::timeout(Duration::from_secs(5), assembly.read(path!("woke")))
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
/// Holds and observation are later stages, so the held state is read
/// from the driver's counters (`stamp`, `turns`) rather than from memory;
/// split invariance (test 1) is what makes the split turn's state the
/// straight run's.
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
        let assembly = instantiate(&seek, dir.path(), &counter_wat(), &["12000"]);
        let cell = assembly.public_cell();
        let held = |cell: &BlockView| {
            let usage = cell.usage();
            (
                usage.counters.get("stamp").map_or(0, |c| c.value),
                usage.counters.get("turns").map_or(0, |c| c.value),
            )
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            while held(&cell) != (stamp, turns) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("stamp {stamp}: reached {:?}", held(&cell)));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(held(&cell), (stamp, turns), "stamp {stamp}: not held");
        assert_eq!(cell.state(), BlockState::Running, "stamp {stamp}");
        // Released by its shutdown, it hands off and runs on live.
        assert!(assembly.shutdown(Duration::from_secs(10)).await.complete());
        let cell = assembly.public_cell();
        assert_eq!(
            cell.state(),
            BlockState::Stopped,
            "stamp {stamp}: {:?}",
            cell.last_error()
        );
        assert_eq!(held(&cell).0, 12000, "stamp {stamp}");
    }

    // A stamp the recorded run never reaches refuses the seek.
    let seek = seek_runtime(&provider, 12001, false);
    let cell = finish(instantiate(&seek, dir.path(), &counter_wat(), &["12000"])).await;
    assert_eq!(cell.state(), BlockState::Failed);
    let error = cell.last_error().unwrap();
    assert!(error.contains("cannot seek to stamp 12001"), "{error}");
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
/// by its shutdown: its transcript lines.
async fn record_a_stop(dir: &std::path::Path) -> (Transcripts, Arc<TranscriptProvider>) {
    let (transcripts, provider) = shared_transcripts();
    let record = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let assembly = instantiate(&record, dir, &counter_wat(), &["12000"]);
    let at = Value::Map(BTreeMap::from([("at".to_string(), Value::Integer(11000))]));
    tokio::time::timeout(Duration::from_secs(5), assembly.write(path!("break"), at))
        .await
        .unwrap()
        .unwrap();
    let cell = assembly.public_cell();
    stamp_reaches(&cell, 11000).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(cell.state(), BlockState::Running, "held at the breakpoint");
    assert!(assembly.shutdown(Duration::from_secs(5)).await.complete());
    let cell = assembly.public_cell();
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    (transcripts, provider)
}

/// Wait until the Block's `stamp` counter reads `stamp`.
async fn stamp_reaches(cell: &BlockView, stamp: u64) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while cell.usage().counters.get("stamp").map_or(0, |c| c.value) != stamp {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the stamp never reached {stamp}"));
}

/// Spec 16, *The export*: a stopped Block gets no ordinary turns until its
/// stop hold is released. A seek that goes live just after a replayed
/// `stopped` turn — by operation count, or landing at the stop's stamp —
/// keeps the hold; only the Block's shutdown releases it here.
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
        let assembly = instantiate(&seek, dir.path(), &counter_wat(), &["12000"]);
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
        assert!(assembly.shutdown(Duration::from_secs(5)).await.complete());
        let cell = assembly.public_cell();
        assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
        assert_eq!(cell.usage().counters["stamp"].value, 12000, "seek {i}");
    }
}
