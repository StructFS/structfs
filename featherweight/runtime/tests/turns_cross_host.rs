//! The turns half of spec 16's cross-host fixture (test 23,
//! `turns-recorded.jsonl`): a seeded `turn-counter` run recorded here in
//! spec 12's interchange form replays in the browser host
//! (featherweight/host/browser, `test/turns.test.ts`), which records the
//! same run byte-identically; its own recording (`turns-js-recorded.jsonl`,
//! written by the browser host's `test/record-fixture.ts`) replays here.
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
use structfs_core_store::{Error, Value};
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
            .map(|line| {
                serde_json::from_str(line)
                    .map_err(|e| Error::decode(structfs_core_store::Format::JSON, e.to_string()))
            })
            .collect()
    }

    fn append(&mut self, entry: &Value) -> Result<(), Error> {
        use std::io::Write as _;
        let line = serde_json::to_string(entry)
            .map_err(|e| Error::encode(structfs_core_store::Format::JSON, e.to_string()))?;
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

#[tokio::test(flavor = "multi_thread")]
#[ignore = "regenerates committed fixtures; run by hand"]
async fn regenerate_turns_fixture() {
    let wat = std::fs::read_to_string(fixtures_dir().join("turn-counter.wat")).unwrap();
    // The source is mirrored (spec 16, *The fixture guest*), and the
    // browser host, which compiles no text format, runs the binary.
    publish("turn-counter.wat", wat.as_bytes());
    publish("turn-counter.wasm", &wat::parse_str(&wat).unwrap());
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
