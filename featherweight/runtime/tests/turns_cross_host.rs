//! The turns half of spec 16's cross-host fixture (test 23,
//! `turns-recorded.jsonl`): a seeded `turn-counter` run recorded here in
//! spec 12's interchange form replays in the browser host
//! (featherweight/host/browser, `test/turns.test.ts`), which records the
//! same run byte-identically; its own recording (`turns-js-recorded.jsonl`,
//! written by the browser host's `test/record-fixture.ts`) replays here.
//! The idle-step recordings (`turns-step-{watch,deadline}-recorded.jsonl`)
//! are recorded the same here and in the browser host's
//! `test/breakpoints.test.ts`.
//!
//! Regenerate after changing the counter or the transcript lines it
//! makes, in order:
//!
//!   cargo test -p featherweight-runtime --test turns_cross_host -- --ignored regenerate_turns_fixture
//!
//! then `node test/record-fixture.ts` in the browser host. Both fixture
//! directories must stay byte-identical (`the_cross_host_fixtures_are_mirrored`).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use featherweight_runtime::{
    host_store, AssemblyDef, BlockState, BlockView, Determinism, Runtime, RuntimeConfig,
    ScriptedStdio, Stdio, TranscriptMode, TranscriptProvider,
};
use structfs_core_store::{DetachedReader, DetachedWriter, Error, Value};
use structfs_json_store::LogStore;

fn fixtures_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn browser_fixtures_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../host/browser/test/fixtures")
}

/// Write a regenerated fixture into both fixture directories.
fn publish(name: &str, contents: &[u8]) {
    for dir in [fixtures_dir(), browser_fixtures_dir()] {
        std::fs::write(dir.join(name), contents).unwrap();
    }
}

/// The run both hosts record: seed 7, block `cross-host/counter`, counting
/// to 12000 (two idle phases, each woken by its deadline in virtual time).
const SEED: u64 = 7;
const ASSEMBLY: &str = r#"{"assembly": "cross-host",
  "blocks": {"counter": {"artifact": "counter.wasm", "args": ["12000"]}},
  "public": "counter"}"#;

/// Spec 12's interchange line format: one plain JSON object per line.
struct Spec12File(std::path::PathBuf);

impl structfs_json_store::AppendBacking for Spec12File {
    fn load(&mut self) -> Result<Vec<Value>, Error> {
        let text = match std::fs::read_to_string(&self.0) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(Error::Io(e)),
        };
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(featherweight_runtime::transcript::parse_line)
            .collect()
    }

    fn append(&mut self, entry: &Value) -> Result<(), Error> {
        use std::io::Write as _;
        let line = featherweight_runtime::transcript::interchange_line(entry)?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.0)?;
        writeln!(file, "{line}")?;
        Ok(())
    }
}

fn provider(file: std::path::PathBuf) -> Arc<TranscriptProvider> {
    Arc::new(move |_| Ok(host_store(LogStore::open(Spec12File(file.clone()))?)))
}

/// Run the committed counter under `mode`, seeded. With `quiet`, the
/// counter has a console nobody types into, so its `iso/console/ready`
/// watch never fires and each idle phase waits out its deadline: the
/// Seeded idle rule's time wake (spec 16, *Turns Under Determinism*),
/// recorded as `advance_ns`. Without, no console is attached, the watch
/// is ready at once (EOF), and no virtual time passes.
async fn run_counter(mode: TranscriptMode, quiet: bool) -> BlockView {
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(
        fixtures_dir().join("turn-counter.wasm"),
        dir.path().join("counter.wasm"),
    )
    .unwrap();
    let mut config = RuntimeConfig::new(tokio::runtime::Handle::current())
        .with_transcripts(mode)
        .with_determinism(Determinism::Seeded { seed: SEED });
    if quiet {
        let stdio = ScriptedStdio::interactive();
        config = config.with_stdio_provider(Arc::new(move |_: &str| {
            Some(Arc::new(stdio.clone()) as Arc<dyn Stdio>)
        }));
    }
    let runtime = Runtime::new(config);
    let assembly = runtime
        .instantiate(
            &AssemblyDef::from_str(ASSEMBLY).unwrap(),
            HashMap::new(),
            dir.path(),
        )
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), assembly.wait_public_terminal())
        .await
        .expect("the counter finished");
    assembly.shutdown(Duration::from_secs(2)).await;
    assembly.public_cell()
}

/// Record the counter to a fresh file: the recording's text.
async fn record_counter(quiet: bool) -> String {
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("recorded.jsonl");
    let cell = run_counter(TranscriptMode::Record(provider(file.clone())), quiet).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    assert_eq!(cell.exit_code(), 0);
    std::fs::read_to_string(&file).unwrap()
}

/// A turn-driven guest whose first turn returns `3` (stopped) and every
/// later one returns `2` (finished) once `iso/shutdown/requested` reads
/// `true`, `3` again otherwise. Shut down while stopped, it gets no later
/// turn on either host: it ends at its gate.
const STOPPER: &str = r#";; turn-stopper: a turn-driven guest that stops, and finishes once its
;; shutdown is requested (featherweight-runtime tests/turns_cross_host.rs).
(module
  (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (global $turns (mut i32) (i32.const 0))
  (global (export "turn_stamp") (mut i64) (i64.const 0))
  (data (i32.const 1024) "iso/shutdown/requested")
  (data (i32.const 1100) "{\22turn\22:{\22unit\22:\22turns\22}}")
  (func (export "block_alloc") (param i32) (result i32) (i32.const 4096))
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1100))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 25))
    (i32.const 0))
  (func (export "turn") (param i64) (result i32)
    (global.set $turns (i32.add (global.get $turns) (i32.const 1)))
    (if (i32.eq (global.get $turns) (i32.const 1)) (then (return (i32.const 3))))
    ;; `true` is the only answer starting with `t`.
    (if (i32.eqz (call $read (i32.const 1024) (i32.const 22) (i32.const 16)))
      (then (if (i32.eq (i32.load8_u (i32.load (i32.const 16))) (i32.const 116))
        (then (return (i32.const 2))))))
    (i32.const 3)))
"#;

/// A turn-driven guest whose turns each read `iso/time/monotonic`; its
/// first writes the wake set `iso/time/after/50000` (tag `t`), every turn
/// returns `1` (idle) and the fourth `2` (finished). Its stamp counts its
/// turns. Steps of it, held idle, reach its 50 s watch wake (spec 16,
/// *Stepping an idle Block*).
const CLOCKER: &str = r#";; turn-clocker: idles on a 50 s `iso/time/after` watch, reading its clock
;; every turn (featherweight-runtime tests/turns_cross_host.rs).
(module
  (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
  (import "structfs" "write" (func $write (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (global $bump (mut i32) (i32.const 65536))
  (global $turns (mut i32) (i32.const 0))
  (global $stamp (export "turn_stamp") (mut i64) (i64.const 0))
  (data (i32.const 1024) "{\22turn\22:{\22unit\22:\22turns\22}}")
  (data (i32.const 1056) "iso/turn/wake")
  (data (i32.const 1072) "{\22watches\22:[{\22path\22:\22iso/time/after/50000\22,\22tag\22:\22t\22}]}")
  (data (i32.const 1152) "iso/time/monotonic")
  (func (export "block_alloc") (param $len i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (i32.and (i32.add (local.get $len) (i32.const 15)) (i32.const -8))))
    (local.get $p))
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1024))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 25))
    (i32.const 0))
  (func (export "turn") (param i64) (result i32)
    (global.set $bump (i32.const 65536))
    (global.set $turns (i32.add (global.get $turns) (i32.const 1)))
    (global.set $stamp (i64.extend_i32_u (global.get $turns)))
    (drop (call $read (i32.const 1152) (i32.const 18) (i32.const 16)))
    (if (i32.eq (global.get $turns) (i32.const 1))
      (then (drop (call $write (i32.const 1056) (i32.const 13)
        (i32.const 1072) (i32.const 55) (i32.const 24)))))
    (select (i32.const 2) (i32.const 1) (i32.eq (global.get $turns) (i32.const 4)))))
"#;

/// The idle-step cases both hosts record the same (spec 16, *Stepping an
/// idle Block*), seed 7, each Block held idle at a breakpoint:
///
/// - `watch`: the clocker (its 50 s watch wake): a step reaches the wake;
///   a `time` breakpoint 10 s on stops the next step there, with no turn;
///   the step after reaches the wake again, and one more finishes it.
/// - `deadline`: the counter to 5002, quiet, held idle at 5000 on its
///   60 s deadline: a step reaches the deadline, the next finishes it.
async fn record_idle_steps(case: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let (args, hold_at): (Vec<&str>, u64) = match case {
        "watch" => {
            std::fs::write(
                dir.path().join("block.wasm"),
                wat::parse_str(CLOCKER).unwrap(),
            )
            .unwrap();
            (vec![], 1)
        }
        _ => {
            std::fs::copy(
                fixtures_dir().join("turn-counter.wasm"),
                dir.path().join("block.wasm"),
            )
            .unwrap();
            (vec!["5002", "60000"], 5000)
        }
    };
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("recorded.jsonl");
    let stdio = ScriptedStdio::interactive();
    let runtime = Runtime::new(
        RuntimeConfig::new(tokio::runtime::Handle::current())
            .with_transcripts(TranscriptMode::Record(provider(file.clone())))
            .with_determinism(Determinism::Seeded { seed: SEED })
            .with_stdio_provider(Arc::new(move |_: &str| {
                Some(Arc::new(stdio.clone()) as Arc<dyn Stdio>)
            })),
    );
    let mut mgmt = runtime.management_store(dir.path());
    let put =
        |mgmt: &mut featherweight_runtime::ManagementStore, at: &str, json: serde_json::Value| {
            let value = structfs_serde_store::json_to_value(json).unwrap();
            mgmt.write_detached(
                &structfs_core_store::Path::parse(at).unwrap(),
                structfs_core_store::Record::parsed(value),
            )
        };
    let block = format!(
        "instances/outstanding/0/blocks/{}",
        structfs_core_store::PathComponent::encode("cross-host/block")
    );
    put(
        &mut mgmt,
        "instances",
        serde_json::json!({"definition": {"assembly": "cross-host",
            "blocks": {"block": {"artifact": "block.wasm", "args": args}},
            "public": "block"}, "start": "held"}),
    )
    .await
    .unwrap();
    put(
        &mut mgmt,
        &format!("{block}/breakpoints"),
        serde_json::json!({"at": hold_at}),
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
    let turn = |mgmt: &mut featherweight_runtime::ManagementStore| {
        let read = mgmt
            .read_detached(&structfs_core_store::Path::parse(&format!("{block}/turn")).unwrap());
        async move {
            read.await
                .unwrap()
                .and_then(|record| record.as_value().cloned())
                .unwrap_or(Value::Null)
        }
    };
    let field = |value: &Value, at: &str| {
        value
            .get(&structfs_core_store::Path::parse(at).unwrap())
            .cloned()
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let now = turn(&mut mgmt).await;
        if field(&now, "status") == Some(Value::from("idle"))
            && field(&now, "held") == Some(Value::Bool(true))
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "never held: {now:?}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let step = |mgmt: &mut featherweight_runtime::ManagementStore| {
        put(
            mgmt,
            &format!("{block}/step"),
            serde_json::json!({"budget": 1}),
        )
    };
    step(&mut mgmt).await.unwrap();
    if case == "watch" {
        let time = match field(&turn(&mut mgmt).await, "time") {
            Some(Value::Unsigned(t)) => t,
            other => panic!("no time: {other:?}"),
        };
        put(
            &mut mgmt,
            &format!("{block}/breakpoints"),
            serde_json::json!({"unit": "time", "at": time + 10_000_000_000u64}),
        )
        .await
        .unwrap();
        step(&mut mgmt).await.unwrap();
        step(&mut mgmt).await.unwrap();
    }
    step(&mut mgmt).await.unwrap();
    let assembly = mgmt
        .instance(&structfs_core_store::Path::parse("instances/outstanding/0").unwrap())
        .unwrap();
    put(
        &mut mgmt,
        &format!("{block}/turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(20), assembly.wait_public_terminal())
        .await
        .expect("the block finished");
    assembly.shutdown(Duration::from_secs(2)).await;
    std::fs::read_to_string(&file).unwrap()
}

/// `turn-counter-units` (spec 16, *The fixture guest*): the counter with
/// a second, coarse unit, `beats`.
fn units_wat() -> String {
    std::fs::read_to_string(fixtures_dir().join("turn-counter-units.wat")).unwrap()
}

/// `turn-counter-units-limittrap`: the units counter trapping in
/// `turn_limit`, by substitution.
fn limittrap_wat() -> String {
    let check = "(if (i32.ne (local.get $unit) (i32.const 1)) (then (unreachable)))";
    let wat = units_wat();
    assert!(wat.contains(check));
    wat.replace(check, "(unreachable)")
}

/// The units counter's cross-host run (spec 16 test 39): seed 7, block
/// `cross-host/counter`, to 12000 ticks, its own breakpoint stopping it at
/// tick 1; there it is given breakpoints at tick 2500 and at beat 9123
/// (inside the wake's beat run after the idle at 5000), and at each stop a
/// step of 333 beats before its release. Turn lines with `limits`, stamp
/// maps, a compat record with `units`, and idle phases waited out in
/// virtual time.
async fn record_units() -> String {
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(
        fixtures_dir().join("turn-counter-units.wasm"),
        dir.path().join("counter.wasm"),
    )
    .unwrap();
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("recorded.jsonl");
    let stdio = ScriptedStdio::interactive();
    let runtime = Runtime::new(
        RuntimeConfig::new(tokio::runtime::Handle::current())
            .with_transcripts(TranscriptMode::Record(provider(file.clone())))
            .with_determinism(Determinism::Seeded { seed: SEED })
            .with_stdio_provider(Arc::new(move |_: &str| {
                Some(Arc::new(stdio.clone()) as Arc<dyn Stdio>)
            })),
    );
    let mut mgmt = runtime.management_store(dir.path());
    let put =
        |mgmt: &mut featherweight_runtime::ManagementStore, at: &str, json: serde_json::Value| {
            let value = structfs_serde_store::json_to_value(json).unwrap();
            mgmt.write_detached(
                &structfs_core_store::Path::parse(at).unwrap(),
                structfs_core_store::Record::parsed(value),
            )
        };
    let block = format!(
        "instances/outstanding/0/blocks/{}",
        structfs_core_store::PathComponent::encode("cross-host/counter")
    );
    put(
        &mut mgmt,
        "instances",
        serde_json::json!({"assembly": "cross-host",
            "blocks": {"counter": {"artifact": "counter.wasm", "args": ["12000", "10", "1"]}},
            "public": "counter"}),
    )
    .await
    .unwrap();
    let turn = |mgmt: &mut featherweight_runtime::ManagementStore| {
        let read = mgmt
            .read_detached(&structfs_core_store::Path::parse(&format!("{block}/turn")).unwrap());
        async move {
            read.await
                .unwrap()
                .and_then(|record| record.as_value().cloned())
                .unwrap_or(Value::Null)
        }
    };
    let field = |value: &Value, at: &str| {
        value
            .get(&structfs_core_store::Path::parse(at).unwrap())
            .cloned()
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while field(&turn(&mut mgmt).await, "status") != Some(Value::from("stopped")) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "never stopped at tick 1"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    for breakpoint in [
        serde_json::json!({"at": 2500}),
        serde_json::json!({"unit": "beats", "at": 9123}),
    ] {
        put(&mut mgmt, &format!("{block}/breakpoints"), breakpoint)
            .await
            .unwrap();
    }
    put(
        &mut mgmt,
        &format!("{block}/turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    loop {
        let now = turn(&mut mgmt).await;
        if field(&now, "status") == Some(Value::from("finished")) {
            break;
        }
        if field(&now, "held") == Some(Value::Bool(true)) {
            put(
                &mut mgmt,
                &format!("{block}/step"),
                serde_json::json!({"budget": 333, "unit": "beats"}),
            )
            .await
            .unwrap();
            put(
                &mut mgmt,
                &format!("{block}/turn"),
                serde_json::json!({"resume": true}),
            )
            .await
            .unwrap();
        }
        assert!(tokio::time::Instant::now() < deadline, "never finished");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let assembly = mgmt
        .instance(&structfs_core_store::Path::parse("instances/outstanding/0").unwrap())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), assembly.wait_public_terminal())
        .await
        .expect("the counter finished");
    assembly.shutdown(Duration::from_secs(2)).await;
    std::fs::read_to_string(&file).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "regenerates committed fixtures; run by hand"]
async fn regenerate_turns_fixture() {
    let wat = std::fs::read_to_string(fixtures_dir().join("turn-counter.wat")).unwrap();
    // The source is mirrored (spec 16, *The fixture guest*), and the
    // browser host, which compiles no text format, runs the binary.
    publish("turn-counter.wat", wat.as_bytes());
    publish("turn-counter.wasm", &wat::parse_str(&wat).unwrap());
    // The units counter and its limittrap variant (spec 16, tests 33–49):
    // the browser host's port reads them as its oracle.
    let units = units_wat();
    publish("turn-counter-units.wat", units.as_bytes());
    publish("turn-counter-units.wasm", &wat::parse_str(&units).unwrap());
    let trap = limittrap_wat();
    publish("turn-counter-units-limittrap.wat", trap.as_bytes());
    publish(
        "turn-counter-units-limittrap.wasm",
        &wat::parse_str(&trap).unwrap(),
    );
    publish(
        "turns-units-recorded.jsonl",
        record_units().await.as_bytes(),
    );
    publish(
        "turns-recorded.jsonl",
        record_counter(false).await.as_bytes(),
    );
    publish(
        "turns-waited-recorded.jsonl",
        record_counter(true).await.as_bytes(),
    );
    publish("turn-stopper.wat", STOPPER.as_bytes());
    publish("turn-stopper.wasm", &wat::parse_str(STOPPER).unwrap());
    publish("turn-clocker.wat", CLOCKER.as_bytes());
    publish("turn-clocker.wasm", &wat::parse_str(CLOCKER).unwrap());
    for case in ["watch", "deadline"] {
        publish(
            &format!("turns-step-{case}-recorded.jsonl"),
            record_idle_steps(case).await.as_bytes(),
        );
    }
}

/// Spec 16, *Stepping an idle Block*, across hosts: each idle-step case
/// records exactly the committed recording, which the browser host's
/// `test/breakpoints.test.ts` records the same, byte for byte.
#[tokio::test(flavor = "multi_thread")]
async fn the_idle_steps_record_the_committed_recordings() {
    assert_eq!(
        std::fs::read(fixtures_dir().join("turn-clocker.wasm")).unwrap(),
        wat::parse_str(CLOCKER).unwrap(),
        "turn-clocker.wasm is stale: regenerate"
    );
    for case in ["watch", "deadline"] {
        let fixture = format!("turns-step-{case}-recorded.jsonl");
        let recorded = record_idle_steps(case).await;
        assert_eq!(
            recorded,
            std::fs::read_to_string(fixtures_dir().join(&fixture)).unwrap(),
            "the {case} steps drifted from the committed {fixture}"
        );
        // A step's line carries the wake and the advance to it.
        assert!(recorded.contains(r#""reason":"step""#), "{recorded}");
        assert!(recorded.contains("advance_ns"), "{recorded}");
    }
}

/// The committed binaries are the committed sources'.
#[test]
fn the_turn_fixture_binaries_are_current() {
    let wat = std::fs::read_to_string(fixtures_dir().join("turn-counter.wat")).unwrap();
    assert_eq!(
        std::fs::read(fixtures_dir().join("turn-counter.wasm")).unwrap(),
        wat::parse_str(&wat).unwrap(),
        "regenerate the turns fixture (see tests/turns_cross_host.rs)"
    );
    assert_eq!(
        std::fs::read_to_string(fixtures_dir().join("turn-stopper.wat")).unwrap(),
        STOPPER
    );
    assert_eq!(
        std::fs::read(fixtures_dir().join("turn-stopper.wasm")).unwrap(),
        wat::parse_str(STOPPER).unwrap()
    );
    for (name, wat) in [
        ("turn-counter-units", units_wat()),
        ("turn-counter-units-limittrap", limittrap_wat()),
    ] {
        assert_eq!(
            std::fs::read_to_string(fixtures_dir().join(format!("{name}.wat"))).unwrap(),
            wat,
            "regenerate the turns fixture (see tests/turns_cross_host.rs)"
        );
        assert_eq!(
            std::fs::read(fixtures_dir().join(format!("{name}.wasm"))).unwrap(),
            wat::parse_str(&wat).unwrap(),
            "regenerate the turns fixture (see tests/turns_cross_host.rs)"
        );
    }
}

/// Spec 16 test 39's cross-host half: the units counter records exactly
/// the committed `turns-units-recorded.jsonl` (breakpoints, steps in
/// `beats`, idle phases), and the committed recording replays here without
/// divergence. The browser host's port replays it too.
#[tokio::test(flavor = "multi_thread")]
async fn the_units_counter_records_and_replays_the_committed_recording() {
    let committed =
        std::fs::read_to_string(fixtures_dir().join("turns-units-recorded.jsonl")).unwrap();
    assert_eq!(
        record_units().await,
        committed,
        "the seeded units counter drifted from the committed turns-units-recorded.jsonl"
    );
    assert!(committed.lines().next().unwrap().contains("\"units\""));
    assert!(committed.contains("\"limits\""));
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("replayed.jsonl");
    std::fs::write(&file, &committed).unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(
        fixtures_dir().join("turn-counter-units.wasm"),
        dir.path().join("counter.wasm"),
    )
    .unwrap();
    let runtime = Runtime::new(
        RuntimeConfig::new(tokio::runtime::Handle::current())
            .with_transcripts(TranscriptMode::Replay(provider(file)))
            .with_determinism(Determinism::Seeded { seed: SEED }),
    );
    let assembly = runtime
        .instantiate(
            &AssemblyDef::from_str(
                r#"{"assembly": "cross-host",
                  "blocks": {"counter": {"artifact": "counter.wasm",
                                         "args": ["12000", "10", "1"]}},
                  "public": "counter"}"#,
            )
            .unwrap(),
            HashMap::new(),
            dir.path(),
        )
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), assembly.wait_public_terminal())
        .await
        .expect("the replay finished");
    assembly.shutdown(Duration::from_secs(2)).await;
    let cell = assembly.public_cell();
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
}

/// The stopper stops, and its shutdown ends it where it stands: its stop
/// hold holds its instance, and a held instance shut down runs no turn
/// (spec 16, *Holds*). The browser host's `driveTurns` ends it the same
/// way (`test/turns.test.ts`, "a stopped block shut down ends at its
/// gate").
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_block_shut_down_ends_at_its_gate() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("stopper.wasm"),
        wat::parse_str(STOPPER).unwrap(),
    )
    .unwrap();
    let runtime = Runtime::new(RuntimeConfig::new(tokio::runtime::Handle::current()));
    let def = r#"{"assembly": "stops", "blocks": {"s": "stopper.wasm"}, "public": "s"}"#;
    let assembly = runtime
        .instantiate(
            &AssemblyDef::from_str(def).unwrap(),
            HashMap::new(),
            dir.path(),
        )
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(assembly.public_cell().state(), BlockState::Running);
    assert!(assembly.shutdown(Duration::from_secs(5)).await.complete());
    let cell = assembly.public_cell();
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    assert_eq!(cell.exit_code(), 0);
    // One turn, the one that stopped: none ran after the shutdown.
    assert_eq!(cell.usage().counters["turns"].value, 1);
}

/// Live and seeded, the counter records exactly the committed recording.
#[tokio::test(flavor = "multi_thread")]
async fn the_counter_records_the_committed_recording() {
    for (quiet, fixture) in [
        (false, "turns-recorded.jsonl"),
        (true, "turns-waited-recorded.jsonl"),
    ] {
        assert_eq!(
            record_counter(quiet).await,
            std::fs::read_to_string(fixtures_dir().join(fixture)).unwrap(),
            "the seeded counter drifted from the committed {fixture}"
        );
    }
}

/// Both hosts' recordings replay here, turn lines, stamps, repeat
/// progressions, clock advances and compat record included, without
/// divergence.
#[tokio::test(flavor = "multi_thread")]
async fn either_hosts_turns_recording_replays_here() {
    for fixture in [
        "turns-recorded.jsonl",
        "turns-js-recorded.jsonl",
        "turns-waited-recorded.jsonl",
        "turns-waited-js-recorded.jsonl",
    ] {
        let out = tempfile::tempdir().unwrap();
        let file = out.path().join("replayed.jsonl");
        std::fs::copy(fixtures_dir().join(fixture), &file).unwrap();
        let cell = run_counter(TranscriptMode::Replay(provider(file)), false).await;
        assert_eq!(
            cell.state(),
            BlockState::Stopped,
            "{fixture}: {:?}",
            cell.last_error()
        );
        assert_eq!(cell.exit_code(), 0, "{fixture}");
    }
}
