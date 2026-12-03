//! The reference runner of the Isotope host conformance kit (spec 16,
//! *Conformance*, *The host conformance kit*).
//!
//! The kit is this crate's `tests/fixtures/` directory, indexed by
//! `tests/fixtures/kit.json` and mirrored byte for byte into the browser
//! host (`featherweight/host/browser/test/fixtures/`, whose
//! `test/kit.test.ts` runs the same kit there). Every case is run from its
//! fields alone, with no per-case code, so a third host can run the kit
//! from the index and the spec's case format:
//!
//! - `transcript`: the guest runs as the one Block of an assembly whose
//!   transcript key is the case's `block`, with its `args`, `determinism`
//!   and `console`. A `record` run's recording is the committed file, byte
//!   for byte; each `replay` file replays to the end without divergence;
//!   every run ends `Stopped` with `exit_code`.
//! - `checkpoint`: each export's items and checkpoint import into a fresh
//!   management store under the checkpoint's own determinism, and a fork
//!   restored running answers each of its `answers`.
//! - `table` and `guest`: data and binaries the named suites check; here
//!   each file exists and, when JSON or JSONL, parses.
//!
//! The index names every file in the fixture directory (completeness).
//! The runner reads nothing outside `tests/fixtures`, so it runs from an
//! extracted `featherweight-runtime` package too:
//!
//!   cargo test -p featherweight-runtime --test kit

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use featherweight_runtime::{
    host_store, AssemblyDef, BlockState, Determinism, ManagementStore, Runtime, RuntimeConfig,
    ScriptedStdio, Stdio, TranscriptMode, TranscriptProvider,
};
use structfs_core_store::{
    Codec, DetachedReader, DetachedWriter, Error, Format, Path, Record, Value,
};
use structfs_json_store::{JsonlFileBacking, LogStore};

fn fixtures_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// Fixtures in this directory that are not part of the kit: test sources
/// only the native suites assemble (not mirrored into the browser host).
const NATIVE_ONLY: &[&str] = &["turn-caller.wat"];

fn kit() -> serde_json::Value {
    let text = std::fs::read_to_string(fixtures_dir().join("kit.json")).unwrap();
    let kit: serde_json::Value = serde_json::from_str(&text).expect("kit.json parses");
    assert_eq!(kit["kit"], "isotope-host-conformance");
    assert_eq!(kit["version"], 1);
    kit
}

fn cases(kind: &str) -> Vec<serde_json::Value> {
    kit()["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|case| case["kind"] == kind)
        .cloned()
        .collect()
}

fn name(case: &serde_json::Value) -> &str {
    case["name"].as_str().expect("every case has a name")
}

fn strings(value: &serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| item.as_str().unwrap().to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// Every file a case names.
fn files_of(case: &serde_json::Value) -> Vec<String> {
    let mut files = Vec::new();
    for field in ["guest", "source"] {
        if let Some(file) = case[field].as_str() {
            files.push(file.to_string());
        }
    }
    if let Some(file) = case["record"]["file"].as_str() {
        files.push(file.to_string());
    }
    for (file, _) in replays(case) {
        files.push(file);
    }
    for field in ["exports", "files"] {
        files.extend(strings(&case[field]));
    }
    files
}

/// A transcript case's `replay` entries: each `{file, format}`.
fn replays(case: &serde_json::Value) -> Vec<(String, String)> {
    case["replay"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    let field = |key: &str| {
                        item[key]
                            .as_str()
                            .unwrap_or_else(|| {
                                panic!("{}: a replay entry has no {key}", name(case))
                            })
                            .to_string()
                    };
                    (field("file"), field("format"))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The browser host's copy of the kit, which must be this one's byte for
/// byte (absent from an extracted package, which has only this one).
#[test]
fn the_kit_index_is_mirrored() {
    let browser =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../host/browser/test/fixtures");
    let Ok(theirs) = std::fs::read(browser.join("kit.json")) else {
        return;
    };
    assert!(
        std::fs::read(fixtures_dir().join("kit.json")).unwrap() == theirs,
        "kit.json differs from the browser host's test/fixtures/kit.json"
    );
}

/// The kit names every fixture, and every file it names exists; each case
/// has a known kind, a name of its own and what it pins.
#[test]
fn the_kit_names_every_fixture() {
    let kit = kit();
    let mut named = BTreeSet::new();
    let mut names = BTreeSet::new();
    for case in kit["cases"].as_array().unwrap() {
        let case_name = name(case);
        assert!(
            names.insert(case_name.to_string()),
            "{case_name}: named twice"
        );
        assert!(
            matches!(
                case["kind"].as_str(),
                Some("transcript" | "checkpoint" | "table" | "guest")
            ),
            "{case_name}: unknown kind {}",
            case["kind"]
        );
        assert!(
            case["pins"].is_string(),
            "{case_name}: says nothing it pins"
        );
        for file in files_of(case) {
            assert!(
                fixtures_dir().join(&file).is_file(),
                "{case_name}: {file} is missing"
            );
            named.insert(file);
        }
    }
    for entry in std::fs::read_dir(fixtures_dir()).unwrap() {
        let file = entry.unwrap().file_name().into_string().unwrap();
        if file == "kit.json" || NATIVE_ONLY.contains(&file.as_str()) {
            continue;
        }
        assert!(named.contains(&file), "kit.json names no case for {file}");
    }
}

/// `table` and `guest` files exist and parse: JSON documents, JSONL lines,
/// and wasm binaries starting with the module magic.
#[test]
fn the_kits_tables_and_guests_parse() {
    for case in cases("table").into_iter().chain(cases("guest")) {
        assert!(case["checked_by"]["native"].is_string(), "{}", name(&case));
        assert!(case["checked_by"]["browser"].is_string(), "{}", name(&case));
        for file in files_of(&case) {
            let bytes = std::fs::read(fixtures_dir().join(&file)).unwrap();
            let what = format!("{}: {file}", name(&case));
            if file.ends_with(".json") {
                serde_json::from_slice::<serde_json::Value>(&bytes)
                    .unwrap_or_else(|e| panic!("{what}: {e}"));
            } else if file.ends_with(".jsonl") {
                for line in std::str::from_utf8(&bytes).unwrap().lines() {
                    serde_json::from_str::<serde_json::Value>(line)
                        .unwrap_or_else(|e| panic!("{what}: {e}"));
                }
            } else if file.ends_with(".wasm") {
                assert!(bytes.starts_with(b"\0asm"), "{what}: not a wasm module");
            }
        }
    }
}

// === transcript cases ===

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
                serde_json::from_str(line).map_err(|e| Error::decode(Format::JSON, e.to_string()))
            })
            .collect()
    }

    fn append(&mut self, entry: &Value) -> Result<(), Error> {
        use std::io::Write as _;
        let line =
            serde_json::to_string(entry).map_err(|e| Error::encode(Format::JSON, e.to_string()))?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.0)?;
        writeln!(file, "{line}")?;
        Ok(())
    }
}

/// A transcript over one file, whatever the key: spec 12's plain lines, or
/// `fw --record`'s tagged Value lines (which also reads plain ones).
fn provider(file: std::path::PathBuf, format: &str) -> Arc<TranscriptProvider> {
    let spec12 = match format {
        "spec12" => true,
        "value-json" => false,
        other => panic!("unknown record format {other}"),
    };
    Arc::new(move |_| {
        Ok(if spec12 {
            host_store(LogStore::open(Spec12File(file.clone()))?)
        } else {
            host_store(LogStore::open(JsonlFileBacking::new(&file))?)
        })
    })
}

fn determinism(value: &serde_json::Value, case: &str) -> Determinism {
    match value {
        serde_json::Value::String(mode) if mode == "live" => Determinism::Live,
        serde_json::Value::Object(map) if map.len() == 1 => Determinism::Seeded {
            seed: map["seed"]
                .as_u64()
                .unwrap_or_else(|| panic!("{case}: seed")),
        },
        other => panic!("{case}: unknown determinism {other}"),
    }
}

/// A console per the case: `none` attaches nothing; `quiet` attaches an
/// interactive console nobody types into.
fn with_console(config: RuntimeConfig, console: &str, case: &str) -> RuntimeConfig {
    match console {
        "none" => config,
        "quiet" => {
            let stdio = ScriptedStdio::interactive();
            config.with_stdio_provider(Arc::new(move |_: &str| {
                Some(Arc::new(stdio.clone()) as Arc<dyn Stdio>)
            }))
        }
        other => panic!("{case}: unknown console {other}"),
    }
}

/// Run a transcript case's guest under `mode`: its end state, failure and
/// exit code.
async fn run_case(case: &serde_json::Value, mode: TranscriptMode) -> (BlockState, String, i64) {
    let case_name = name(case);
    let (assembly, block) = case["block"]
        .as_str()
        .and_then(|key| key.rsplit_once('/'))
        .unwrap_or_else(|| panic!("{case_name}: block is a transcript key assembly/block"));
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(
        fixtures_dir().join(case["guest"].as_str().unwrap()),
        dir.path().join("guest.wasm"),
    )
    .unwrap();
    let config = RuntimeConfig::new(tokio::runtime::Handle::current())
        .with_transcripts(mode)
        .with_determinism(determinism(&case["determinism"], case_name));
    let config = with_console(config, case["console"].as_str().unwrap(), case_name);
    let def = serde_json::json!({
        "assembly": assembly,
        "blocks": {block: {"artifact": "guest.wasm", "args": strings(&case["args"])}},
        "public": block,
    });
    let runtime = Runtime::new(config);
    let instance = runtime
        .instantiate(
            &AssemblyDef::from_str(&def.to_string()).unwrap(),
            HashMap::new(),
            dir.path(),
        )
        .unwrap_or_else(|e| panic!("{case_name}: {e}"));
    tokio::time::timeout(Duration::from_secs(30), instance.wait_public_terminal())
        .await
        .unwrap_or_else(|_| panic!("{case_name}: the run never ended"));
    instance.shutdown(Duration::from_secs(5)).await;
    let cell = instance.public_cell();
    (
        cell.state(),
        cell.last_error().unwrap_or_default(),
        cell.exit_code(),
    )
}

fn assert_ended(
    case: &serde_json::Value,
    what: &str,
    (state, error, code): (BlockState, String, i64),
) {
    let case_name = name(case);
    assert_eq!(state, BlockState::Stopped, "{case_name} ({what}): {error}");
    assert_eq!(
        Some(code),
        case["exit_code"].as_i64(),
        "{case_name} ({what}): exit code"
    );
}

/// Every `transcript` case: a `record` run records the committed bytes,
/// and every `replay` file replays to the end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_transcript_case_records_and_replays() {
    let cases = cases("transcript");
    assert!(!cases.is_empty());
    for case in &cases {
        let case_name = name(case);
        if case["record"].is_object() {
            let file = case["record"]["file"].as_str().unwrap();
            let format = case["record"]["format"].as_str().unwrap();
            let out = tempfile::tempdir().unwrap();
            let recorded = out.path().join("recorded.jsonl");
            let end = run_case(
                case,
                TranscriptMode::Record(provider(recorded.clone(), format)),
            )
            .await;
            assert_ended(case, "record", end);
            assert_eq!(
                std::fs::read_to_string(&recorded).unwrap(),
                std::fs::read_to_string(fixtures_dir().join(file)).unwrap(),
                "{case_name}: the recording is not {file}"
            );
        }
        let replays = replays(case);
        assert!(!replays.is_empty(), "{case_name}: nothing to replay");
        for (file, format) in replays {
            // A copy: a replay never writes, but the store opens the file.
            // Read in the entry's own format, so the format is checked.
            let out = tempfile::tempdir().unwrap();
            let copy = out.path().join("replayed.jsonl");
            std::fs::copy(fixtures_dir().join(&file), &copy).unwrap();
            for line in std::fs::read_to_string(&copy).unwrap().lines() {
                assert_eq!(
                    line.starts_with("[\"structfs-value\","),
                    format == "value-json",
                    "{case_name}: {file} is not {format}"
                );
            }
            let end = run_case(case, TranscriptMode::Replay(provider(copy, &format))).await;
            assert_ended(case, &format!("replay {file}"), end);
        }
    }
}

// === checkpoint cases ===

async fn get(mgmt: &mut ManagementStore, at: &str) -> Option<Value> {
    tokio::time::timeout(
        Duration::from_secs(20),
        mgmt.read_detached(&Path::parse(at).unwrap()),
    )
    .await
    .unwrap_or_else(|_| panic!("read {at} wedged"))
    .unwrap_or_else(|e| panic!("read {at}: {e}"))
    .map(|record| record.as_value().unwrap().clone())
}

async fn put(mgmt: &mut ManagementStore, at: &str, value: Value) -> Path {
    tokio::time::timeout(
        Duration::from_secs(20),
        mgmt.write_detached(&Path::parse(at).unwrap(), Record::parsed(value)),
    )
    .await
    .unwrap_or_else(|_| panic!("write {at} wedged"))
    .unwrap_or_else(|e| panic!("write {at}: {e}"))
}

fn field<'a>(value: &'a Value, at: &str) -> Option<&'a Value> {
    value.get(&Path::parse(at).unwrap())
}

/// The determinism a checkpoint value names: a restore runs under it.
fn determinism_of(checkpoint: &Value, case: &str) -> Determinism {
    let mode = field(checkpoint, "determinism/mode");
    let seed = match field(checkpoint, "determinism/seed") {
        Some(Value::Integer(n)) => u64::try_from(*n).ok(),
        Some(Value::Unsigned(n)) => Some(*n),
        _ => None,
    };
    match (mode, seed) {
        (Some(Value::String(mode)), None) if mode == "live" => Determinism::Live,
        (Some(Value::String(mode)), Some(seed)) if mode == "seeded" => Determinism::Seeded { seed },
        (Some(Value::String(mode)), Some(seed)) if mode == "simulation" => {
            Determinism::Simulation { seed }
        }
        other => panic!("{case}: unknown determinism {other:?}"),
    }
}

/// Every `checkpoint` case: each export imports into a fresh store, and a
/// running fork of it answers each of `answers` (one fork per answer).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_checkpoint_case_restores_and_answers() {
    let cases = cases("checkpoint");
    assert!(!cases.is_empty());
    for case in &cases {
        let case_name = name(case);
        for file in strings(&case["exports"]) {
            let what = format!("{case_name}: {file}");
            let export = structfs_serde_store::MultiCodec::standard()
                .decode(
                    &bytes::Bytes::from(std::fs::read(fixtures_dir().join(&file)).unwrap()),
                    &Format::VALUE_JSON,
                )
                .unwrap_or_else(|e| panic!("{what}: {e}"));
            let checkpoint = field(&export, "checkpoint")
                .cloned()
                .unwrap_or_else(|| panic!("{what}: no checkpoint"));
            let config = RuntimeConfig::new(tokio::runtime::Handle::current())
                .with_determinism(determinism_of(&checkpoint, &what));
            let runtime = Runtime::new(with_console(
                config,
                case["console"].as_str().unwrap_or("none"),
                &what,
            ));
            let dir = tempfile::tempdir().unwrap();
            let mut mgmt = runtime.management_store(dir.path());
            let Some(Value::Map(items)) = field(&export, "items").cloned() else {
                panic!("{what}: no items")
            };
            for (item, bytes) in items {
                let (collection, _) = item.split_once('/').unwrap();
                let written = put(&mut mgmt, collection, bytes).await;
                assert_eq!(written.to_string(), item, "{what}");
            }
            let imported = put(&mut mgmt, "checkpoints", checkpoint).await;
            let Some(Value::Map(want)) = field(&export, "answers").cloned() else {
                panic!("{what}: no answers")
            };
            let mut got = BTreeMap::new();
            for leaf in want.keys() {
                let request = Value::Map(BTreeMap::from([(
                    "from".to_string(),
                    Value::Map(BTreeMap::from([(
                        "path".to_string(),
                        Value::from(imported.to_string()),
                    )])),
                )]));
                let fork = put(&mut mgmt, "instances", request).await;
                let answer = get(&mut mgmt, &format!("{fork}/store/{leaf}")).await;
                got.insert(leaf.clone(), answer.unwrap_or(Value::Null));
                put(&mut mgmt, &fork.to_string(), Value::Null).await;
            }
            assert_eq!(got, want, "{what}: the fork's answers");
        }
    }
}
