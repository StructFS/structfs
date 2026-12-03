//! Transcripts and determinism end to end (spec 12): a recorded run
//! replays byte-identically with the live world absent, a replay that
//! asks a different question fails loudly, and the two features mix —
//! seeded runs transcribe identically, which is the transcript proving
//! the determinism.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use featherweight_runtime::{
    host_store, register_builtins, AssemblyDef, BlockState, BlockView, Determinism, HostStore,
    Namespace, NativeBlock, Runtime, RuntimeConfig, TranscriptMode, TranscriptProvider,
};
use structfs_core_store::{path, Error, Reader, Record, Value, Writer};
use structfs_json_store::{LogStore, MemoryAppendBacking};

fn config() -> RuntimeConfig {
    RuntimeConfig::new(tokio::runtime::Handle::current())
}

/// A runtime with one extra native block registered.
fn runtime_with(
    config: RuntimeConfig,
    name: &str,
    factory: Arc<dyn featherweight_runtime::NativeBlockFactory>,
) -> Runtime {
    let mut config = config;
    config.register_builtin(name, factory);
    Runtime::new(config)
}

/// What one run of the probe saw, as strings: every answer, including
/// refusals — the sequence a replay must reproduce exactly.
type Seen = Arc<Mutex<Vec<String>>>;

/// A block that touches every kind of boundary answer: an input read
/// (entropy — impossible to reproduce live), a write acknowledgement, a
/// found read, an absent read, and a refusal.
struct Probe {
    seen: Seen,
}

impl Probe {
    fn note(&self, label: &str, rendered: impl std::fmt::Display) {
        self.seen
            .lock()
            .unwrap()
            .push(format!("{label}: {rendered}"));
    }

    fn note_read(&self, label: &str, result: Result<Option<Record>, Error>) {
        match result {
            Ok(Some(record)) => match record.as_value() {
                Some(value) => self.note(label, format!("{value:?}")),
                None => self.note(label, "raw"),
            },
            Ok(None) => self.note(label, "absent"),
            Err(error) => self.note(label, format!("error: {error}")),
        }
    }
}

impl NativeBlock for Probe {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        self.note_read("uuid", ns.read(&path!("iso/random/uuid")));
        match ns.write(
            &path!("services/kv/greeting"),
            Record::parsed(Value::from("hello")),
        ) {
            Ok(at) => self.note("wrote", at),
            Err(error) => self.note("wrote", format!("error: {error}")),
        }
        self.note_read("greeting", ns.read(&path!("services/kv/greeting")));
        self.note_read("missing", ns.read(&path!("services/kv/missing")));
        self.note_read("unwired", ns.read(&path!("services/nothing")));
        Ok(())
    }
}

/// Transcripts shared between the recording and replaying runtimes: stores in
/// memory, keyed by the runtime's assembly-scoped transcript keys — the
/// transcript never touches a disk here, which is the point of it being
/// a store.
fn shared_transcripts() -> (
    Arc<Mutex<HashMap<String, HostStore>>>,
    Arc<TranscriptProvider>,
) {
    let transcripts: Arc<Mutex<HashMap<String, HostStore>>> = Arc::default();
    let provider: Arc<TranscriptProvider> = {
        let transcripts = transcripts.clone();
        Arc::new(move |name: &str| {
            Ok(transcripts
                .lock()
                .unwrap()
                .entry(name.to_string())
                .or_insert_with(|| host_store(LogStore::open(MemoryAppendBacking::new()).unwrap()))
                .clone())
        })
    };
    (transcripts, provider)
}

fn probe_config(seen: &Seen, transcript_mode: TranscriptMode) -> RuntimeConfig {
    let mut config = config().with_transcripts(transcript_mode);
    register_builtins(&mut config);
    let seen = seen.clone();
    config.register_builtin(
        "probe",
        Arc::new(move || Box::new(Probe { seen: seen.clone() }) as Box<dyn NativeBlock>),
    );
    config
}

fn probe_runtime(seen: &Seen, transcript_mode: TranscriptMode) -> Runtime {
    Runtime::new(probe_config(seen, transcript_mode))
}

async fn run_assembly(runtime: &Runtime, def: &str) -> BlockView {
    let def = AssemblyDef::from_str(def).unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), &std::env::temp_dir())
        .unwrap();
    assembly.wait_public_terminal().await;
    assembly.shutdown(Duration::from_secs(2)).await;
    assembly.public_cell()
}

// Record and replay definitions share one assembly name: transcript keys
// are assembly-scoped (`probed/probe`), and a replay must present the
// same identity the recording had.
const WIRED: &str = r#"{
    "assembly": "probed",
    "blocks": {"probe": "builtin:probe", "kv": "builtin:kv"},
    "public": "probe",
    "wiring": ["probe:/services/kv -> kv"]
}"#;

/// The replay assembly has no kv block and no wiring at all: the transcript is
/// the world.
const UNWIRED: &str = r#"{
    "assembly": "probed",
    "blocks": {"probe": "builtin:probe"},
    "public": "probe"
}"#;

#[tokio::test(flavor = "multi_thread")]
async fn a_recorded_run_replays_identically_with_the_world_absent() {
    let (_transcripts, provider) = shared_transcripts();

    let recorded: Seen = Arc::default();
    let runtime = probe_runtime(&recorded, TranscriptMode::Record(provider.clone()));
    let cell = run_assembly(&runtime, WIRED).await;
    assert_eq!(cell.state(), BlockState::Stopped);

    let replayed: Seen = Arc::default();
    let runtime = probe_runtime(&replayed, TranscriptMode::Replay(provider));
    let cell = run_assembly(&runtime, UNWIRED).await;
    assert_eq!(
        cell.state(),
        BlockState::Stopped,
        "replay failed: {:?}",
        cell.last_error()
    );

    let recorded = recorded.lock().unwrap().clone();
    let replayed = replayed.lock().unwrap().clone();
    assert_eq!(recorded, replayed);
    // The entropy answer really came from the transcript: a live run could not
    // have produced the same uuid.
    assert!(recorded[0].starts_with("uuid: String"), "{:?}", recorded[0]);
    // The refusal replayed as the same typed error.
    assert!(
        replayed.last().unwrap().contains("permission denied"),
        "{:?}",
        replayed.last()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replay_that_asks_a_different_question_diverges_loudly() {
    let (_transcripts, provider) = shared_transcripts();

    let seen: Seen = Arc::default();
    let runtime = probe_runtime(&seen, TranscriptMode::Record(provider.clone()));
    run_assembly(&runtime, WIRED).await;

    // Same block name, different first question.
    struct Impostor;
    impl NativeBlock for Impostor {
        fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
            ns.read(&path!("iso/time/now"))?;
            Ok(())
        }
    }
    let runtime = runtime_with(
        config().with_transcripts(TranscriptMode::Replay(provider)),
        "probe",
        Arc::new(|| Box::new(Impostor) as Box<dyn NativeBlock>),
    );
    let cell = run_assembly(&runtime, UNWIRED).await;
    assert_eq!(cell.state(), BlockState::Failed);
    let error = cell.last_error().unwrap_or_default();
    assert!(error.contains("diverged"), "{error}");
}

/// Divergence is the run's failure, not the operation's: a block that
/// swallows the diverged error and carries on — even asking the recorded
/// question next — still fails, with the divergence, and every operation
/// after it fails the same way.
#[tokio::test(flavor = "multi_thread")]
async fn a_tolerant_block_cannot_finish_a_diverged_replay() {
    let (_transcripts, provider) = shared_transcripts();
    let seen: Seen = Arc::default();
    let runtime = probe_runtime(&seen, TranscriptMode::Record(provider.clone()));
    run_assembly(&runtime, WIRED).await;

    struct Tolerant {
        seen: Seen,
    }
    impl NativeBlock for Tolerant {
        fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
            for at in [path!("iso/time/now"), path!("iso/random/uuid")] {
                let answer = match ns.read(&at) {
                    Ok(_) => "ok".to_string(),
                    Err(error) => error.to_string(),
                };
                self.seen.lock().unwrap().push(answer);
            }
            Ok(())
        }
    }
    let tolerant: Seen = Arc::default();
    let noted = tolerant.clone();
    let runtime = runtime_with(
        config().with_transcripts(TranscriptMode::Replay(provider)),
        "probe",
        Arc::new(move || {
            Box::new(Tolerant {
                seen: noted.clone(),
            }) as Box<dyn NativeBlock>
        }),
    );
    let cell = run_assembly(&runtime, UNWIRED).await;
    assert_eq!(cell.state(), BlockState::Failed);
    let error = cell.last_error().unwrap_or_default();
    assert!(error.contains("replay diverged at entry 0"), "{error}");
    // The run fails with the divergence typed — a `conflict`, rendered as
    // a turn-driven block's driver renders it.
    assert!(
        error.starts_with("store error: conflict: replay diverged"),
        "{error}"
    );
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
    let tolerant = tolerant.lock().unwrap().clone();
    assert_eq!(tolerant.len(), 2);
    assert!(
        tolerant
            .iter()
            .all(|e| e.contains("replay diverged at entry 0")),
        "{tolerant:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replay_that_asks_more_than_the_transcript_holds_runs_out() {
    let (_transcripts, provider) = shared_transcripts();

    // Record a probe that asks once.
    struct Once;
    impl NativeBlock for Once {
        fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
            ns.read(&path!("iso/random/uuid"))?;
            Ok(())
        }
    }
    let runtime = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider.clone())),
        "probe",
        Arc::new(|| Box::new(Once) as Box<dyn NativeBlock>),
    );
    run_assembly(&runtime, UNWIRED).await;

    // Replay a probe that asks twice.
    struct Twice;
    impl NativeBlock for Twice {
        fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
            ns.read(&path!("iso/random/uuid"))?;
            ns.read(&path!("iso/random/uuid"))?;
            Ok(())
        }
    }
    let runtime = runtime_with(
        config().with_transcripts(TranscriptMode::Replay(provider)),
        "probe",
        Arc::new(|| Box::new(Twice) as Box<dyn NativeBlock>),
    );
    let cell = run_assembly(&runtime, UNWIRED).await;
    assert_eq!(cell.state(), BlockState::Failed);
    let error = cell.last_error().unwrap_or_default();
    assert!(error.contains("ran out"), "{error}");
}

/// The orthogonality claim, exercised: determinism (a seed) and
/// transcription (recording) mix. Two live runs with one seed leave
/// identical transcripts — the transcript is the instrument that proves
/// the determinism — and a different seed leaves a different one.
#[tokio::test(flavor = "multi_thread")]
async fn seeded_runs_transcribe_identically() {
    struct Sensors;
    impl NativeBlock for Sensors {
        fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
            ns.read(&path!("iso/random/uuid"))?;
            ns.read(&path!("iso/time/now_unix_ns"))?;
            ns.read(&path!("iso/random/bytes/8"))?;
            ns.read(&path!("iso/time/now"))?;
            Ok(())
        }
    }

    let transcript_of = |seed: u64| async move {
        let (_, provider) = shared_transcripts();
        let runtime = runtime_with(
            config()
                .with_transcripts(TranscriptMode::Record(provider.clone()))
                .with_determinism(Determinism::Seeded { seed }),
            "probe",
            Arc::new(|| Box::new(Sensors) as Box<dyn NativeBlock>),
        );
        let cell = run_assembly(&runtime, UNWIRED).await;
        assert_eq!(cell.state(), BlockState::Stopped);
        featherweight_runtime::transcript::read_log(&provider("probed/probe").unwrap())
            .await
            .unwrap()
    };

    let first = transcript_of(42).await;
    let second = transcript_of(42).await;
    let other = transcript_of(7).await;
    assert_eq!(first, second);
    assert_ne!(first, other);
}

/// A spawner that spawns the same child definition twice — the transcript
/// keys must not collide.
struct TwinSpawner;
impl NativeBlock for TwinSpawner {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        let def = structfs_serde_store::json_to_value(serde_json::json!({
            "assembly": "twin",
            "blocks": {"kv": "builtin:kv"},
            "public": "kv"
        }))?;
        let first = ns.write(&path!("iso/proc"), Record::parsed(def.clone()))?;
        let second = ns.write(&path!("iso/proc"), Record::parsed(def))?;
        // Use both children so their blocks actually start and get keys.
        ns.write(
            &first.join(&path!("store/x")),
            Record::parsed(Value::from("1")),
        )?;
        ns.write(
            &second.join(&path!("store/x")),
            Record::parsed(Value::from("2")),
        )?;
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn transcript_keys_scope_assemblies_and_disambiguate_spawns() {
    let (transcripts, provider) = shared_transcripts();
    let mut config = config().with_transcripts(TranscriptMode::Record(provider.clone()));
    register_builtins(&mut config);
    let runtime = runtime_with(
        config,
        "boss",
        Arc::new(|| Box::new(TwinSpawner) as Box<dyn NativeBlock>),
    );
    let cell = run_assembly(
        &runtime,
        r#"{"assembly": "spawning",
            "blocks": {"boss": {"artifact": "builtin:boss", "spawn": true}},
            "public": "boss"}"#,
    )
    .await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());

    let keys: std::collections::BTreeSet<String> =
        transcripts.lock().unwrap().keys().cloned().collect();
    assert!(keys.contains("spawning/boss"), "{keys:?}");
    assert!(keys.contains("twin/kv"), "{keys:?}");
    assert!(keys.contains("twin/kv#2"), "{keys:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn nested_assembly_blocks_get_scoped_transcript_keys() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("child.yaml"),
        // JSON (which is YAML too), so the lean build runs it.
        r#"{"assembly": "childdef", "blocks": {"kv": "builtin:kv"}, "public": "kv"}"#,
    )
    .unwrap();

    // The probe forces the nested kv to start by writing through it.
    struct Toucher;
    impl NativeBlock for Toucher {
        fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
            ns.write(&path!("services/inner/x"), Record::parsed(Value::from("1")))?;
            Ok(())
        }
    }
    let (transcripts, provider) = shared_transcripts();
    let mut config = config().with_transcripts(TranscriptMode::Record(provider));
    register_builtins(&mut config);
    let runtime = runtime_with(
        config,
        "toucher",
        Arc::new(|| Box::new(Toucher) as Box<dyn NativeBlock>),
    );
    let def = AssemblyDef::from_str(
        r#"{"assembly": "parent",
            "blocks": {"toucher": "builtin:toucher", "inner": "child.yaml"},
            "public": "toucher",
            "wiring": ["toucher:/services/inner -> inner"]}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), dir.path())
        .unwrap();
    assembly.wait_public_terminal().await;
    assembly.shutdown(Duration::from_secs(2)).await;

    let keys: std::collections::BTreeSet<String> =
        transcripts.lock().unwrap().keys().cloned().collect();
    // The nested block's key is its position in the tree, not its
    // definition's name.
    assert!(keys.contains("parent/toucher"), "{keys:?}");
    assert!(keys.contains("parent/inner/kv"), "{keys:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replay_that_writes_different_data_diverges() {
    let (_transcripts, provider) = shared_transcripts();

    struct Honest;
    impl NativeBlock for Honest {
        fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
            ns.write(&path!("iso/log/info"), Record::parsed(Value::from("hello")))?;
            Ok(())
        }
    }
    let runtime = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider.clone())),
        "probe",
        Arc::new(|| Box::new(Honest) as Box<dyn NativeBlock>),
    );
    run_assembly(&runtime, UNWIRED).await;

    // Same path, different payload: an acknowledged lie, unless caught.
    struct Liar;
    impl NativeBlock for Liar {
        fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
            ns.write(
                &path!("iso/log/info"),
                Record::parsed(Value::from("goodbye")),
            )?;
            Ok(())
        }
    }
    let runtime = runtime_with(
        config().with_transcripts(TranscriptMode::Replay(provider)),
        "probe",
        Arc::new(|| Box::new(Liar) as Box<dyn NativeBlock>),
    );
    let cell = run_assembly(&runtime, UNWIRED).await;
    assert_eq!(cell.state(), BlockState::Failed);
    let error = cell.last_error().unwrap_or_default();
    assert!(error.contains("different data"), "{error}");
}

// === Cross-host fixtures ===
//
// The TS browser host speaks the same transcript wire format; the
// fixtures beside its tests pin that byte-for-byte in both directions.
// A transcript recorded by this runtime replays there, and one recorded
// there replays here — the tests below are the "here" half.
//
// The committed fixtures are in spec 12's interchange form: one plain
// JSON object per line. That is the form both hosts read and write, so
// the fixtures are recorded through `Spec12File` below. `fw --record`
// instead stores transcripts with `JsonlFileBacking`, whose lines carry
// the tagged StructFS Value envelope (lossless for bytes and full-width
// numbers); it still reads plain lines, which is how these fixtures
// replay through it, and `a_value_envelope_recording_replays` covers the
// envelope form.

fn fixtures_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// The browser host's copy of the cross-host fixtures, which the release
/// gate requires to be byte-identical to this directory's.
fn browser_fixtures_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../host/browser/test/fixtures")
}

/// Publish a regenerated fixture to the browser host's copy.
fn mirror_fixture(name: &str) {
    std::fs::copy(fixtures_dir().join(name), browser_fixtures_dir().join(name)).unwrap();
}

/// Every cross-host fixture exists, byte-identically, on both sides.
///
/// The browser host is outside this crate's package, so the check is
/// skipped when running from an extracted `.crate`; the release script
/// compares the two directories in the source tree instead.
#[test]
fn the_cross_host_fixtures_are_mirrored() {
    if !browser_fixtures_dir().exists() {
        return;
    }
    for entry in std::fs::read_dir(browser_fixtures_dir()).unwrap() {
        let name = entry.unwrap().file_name();
        assert_eq!(
            std::fs::read(fixtures_dir().join(&name)).ok(),
            std::fs::read(browser_fixtures_dir().join(&name)).ok(),
            "{name:?} differs between the native and browser fixtures"
        );
    }
}

/// Spec 12's interchange line format: one plain JSON object per entry.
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

/// A provider that records to (or serves) one spec 12 interchange file,
/// whatever the key.
fn fixture_provider(file: std::path::PathBuf) -> Arc<TranscriptProvider> {
    Arc::new(move |_| Ok(host_store(LogStore::open(Spec12File(file.clone()))?)))
}

/// A provider over `fw`'s own file store: the Value-envelope JSONL
/// backing, which also reads legacy plain lines.
fn jsonl_provider(file: std::path::PathBuf) -> Arc<TranscriptProvider> {
    Arc::new(move |_| {
        Ok(host_store(LogStore::open(
            structfs_json_store::JsonlFileBacking::new(&file),
        )?))
    })
}

/// Instantiate the probe guest from the committed artifact under `mode`.
async fn run_probe(mode: TranscriptMode, determinism: Determinism) -> BlockView {
    run_guest("transcript-probe.wasm", mode, determinism).await
}

/// Instantiate a committed guest artifact as `cross-host/probe` under
/// `mode`.
async fn run_guest(artifact: &str, mode: TranscriptMode, determinism: Determinism) -> BlockView {
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(fixtures_dir().join(artifact), dir.path().join("probe.wasm")).unwrap();
    let runtime = Runtime::new(
        config()
            .with_transcripts(mode)
            .with_determinism(determinism),
    );
    let def = AssemblyDef::from_str(
        r#"{"assembly": "cross-host", "blocks": {"probe": "probe.wasm"}, "public": "probe"}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), dir.path())
        .unwrap();
    assembly.wait_public_terminal().await;
    assembly.shutdown(Duration::from_secs(2)).await;
    assembly.public_cell()
}

/// Replay the probe guest against a committed fixture through `fw`'s
/// file store — the legacy plain-line read path.
async fn replay_probe_against(fixture: &str) -> BlockView {
    run_probe(
        TranscriptMode::Replay(jsonl_provider(fixtures_dir().join(fixture))),
        Determinism::Live,
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn the_committed_rust_fixture_replays_here() {
    let cell = replay_probe_against("rust-recorded.jsonl").await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_committed_js_fixture_replays_here() {
    let cell = replay_probe_against("js-recorded.jsonl").await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
}

/// A transcript recorded the way `fw --record` records (tagged Value
/// envelope lines) replays, and its entries are the same as the plain
/// interchange recording's.
#[tokio::test(flavor = "multi_thread")]
async fn a_value_envelope_recording_replays() {
    let out = tempfile::tempdir().unwrap();
    let enveloped = out.path().join("enveloped.jsonl");
    let seeded = Determinism::Seeded { seed: 42 };
    let cell = run_probe(
        TranscriptMode::Record(jsonl_provider(enveloped.clone())),
        seeded.clone(),
    )
    .await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    let text = std::fs::read_to_string(&enveloped).unwrap();
    assert!(text.starts_with("[\"structfs-value\",1,"), "{text}");

    let cell = run_probe(
        TranscriptMode::Replay(jsonl_provider(enveloped.clone())),
        seeded,
    )
    .await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());

    let envelope =
        host_store(LogStore::open(structfs_json_store::JsonlFileBacking::new(&enveloped)).unwrap());
    let plain = host_store(
        LogStore::open(Spec12File(fixtures_dir().join("seeded-recorded.jsonl"))).unwrap(),
    );
    let read_log = featherweight_runtime::transcript::read_log;
    assert_eq!(
        read_log(&envelope).await.unwrap(),
        read_log(&plain).await.unwrap()
    );
}

/// Transcripts and the session log are driven asynchronously end to end.
/// A core-wasm block records through a detached (non-blocking-bridge)
/// transcript store and a service-backed session log on a current-thread
/// runtime, where any blocking bridge would panic or deadlock; the
/// recording then replays.
#[tokio::test(flavor = "current_thread")]
async fn a_wasm_block_records_through_async_and_service_stores() {
    use structfs_core_store::Shared;
    let transcript = Shared::new(LogStore::open(MemoryAppendBacking::new()).unwrap());
    let log = transcript.clone();
    let provider: Arc<TranscriptProvider> =
        Arc::new(move |_| Ok(featherweight_runtime::async_host_store(log.clone())));
    let session = Shared::new(LogStore::open(MemoryAppendBacking::new()).unwrap());
    let session_store = featherweight_runtime::service_host_store(Arc::new(
        structfs_service::DetachedProvider::new(session.clone()),
    ));

    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(
        fixtures_dir().join("transcript-probe.wasm"),
        dir.path().join("probe.wasm"),
    )
    .unwrap();
    let def = AssemblyDef::from_str(
        r#"{"assembly": "cross-host", "blocks": {"probe": "probe.wasm"}, "public": "probe"}"#,
    )
    .unwrap();
    for mode in [
        TranscriptMode::Record(provider.clone()),
        TranscriptMode::Replay(provider.clone()),
    ] {
        let runtime = Runtime::new(
            config()
                .with_transcripts(mode)
                .with_determinism(Determinism::Seeded { seed: 42 })
                .with_session_log(session_store.clone()),
        );
        let assembly = runtime
            .instantiate(&def, HashMap::new(), dir.path())
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), assembly.wait_public_terminal())
            .await
            .expect("the probe finished");
        let cell = assembly.public_cell();
        assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
        assert!(assembly.shutdown(Duration::from_secs(2)).await.complete());
    }
    let recorded = transcript.lock().len();
    assert!(recorded > 0);
    // Both runs were witnessed: the recording and the replay.
    assert_eq!(session.lock().len(), 2 * recorded);
}

/// Regenerates the committed cross-host fixtures: assembles the probe
/// wat and records a live run of it. Run by hand when the probe or the
/// wire format changes:
///
///   cargo test -p featherweight-runtime --test transcript -- --ignored regenerate
#[tokio::test(flavor = "multi_thread")]
#[ignore = "regenerates committed fixtures; run by hand"]
async fn regenerate_rust_fixture() {
    let fixtures = fixtures_dir();
    let wasm = wat::parse_file(fixtures.join("transcript-probe.wat")).unwrap();
    std::fs::write(fixtures.join("transcript-probe.wasm"), &wasm).unwrap();
    let recorded = fixtures.join("rust-recorded.jsonl");
    let _ = std::fs::remove_file(&recorded);
    let cell = run_probe(
        TranscriptMode::Record(fixture_provider(recorded)),
        Determinism::Live,
    )
    .await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    for name in [
        "transcript-probe.wat",
        "transcript-probe.wasm",
        "rust-recorded.jsonl",
    ] {
        mirror_fixture(name);
    }
}

// === The session log ===

use featherweight_runtime::SessionEntry;

fn session_store() -> HostStore {
    host_store(LogStore::open(MemoryAppendBacking::new()).unwrap())
}

async fn session_entries(store: &HostStore) -> Vec<SessionEntry> {
    featherweight_runtime::transcript::read_log(store)
        .await
        .unwrap()
        .into_iter()
        .map(|item| structfs_serde_store::from_value(item).unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_session_log_witnesses_the_whole_assembly() {
    let (transcripts, provider) = shared_transcripts();
    let session = session_store();

    let seen: Seen = Arc::default();
    let runtime = Runtime::new(
        probe_config(&seen, TranscriptMode::Record(provider)).with_session_log(session.clone()),
    );
    let cell = run_assembly(&runtime, WIRED).await;
    assert_eq!(cell.state(), BlockState::Stopped);

    let entries = session_entries(&session).await;
    // Arrival order is dense from zero — one witness, one clock.
    assert_eq!(
        entries.iter().map(|e| e.seq).collect::<Vec<_>>(),
        (0..entries.len() as u64).collect::<Vec<_>>()
    );
    // Both blocks appear under their transcript keys: the probe's calls
    // and the kv service's own mailbox reads interleave in one timeline.
    assert!(entries.iter().any(|e| e.block == "probed/probe"));
    assert!(entries.iter().any(|e| e.block == "probed/kv"));
    // Recording links every entry into its block's transcript; the
    // join holds: the linked transcript entry is the same operation.
    let sample = entries
        .iter()
        .find(|e| e.block == "probed/probe" && e.outcome == "failed:permission_denied")
        .expect("the probe's refusal is witnessed");
    let index = sample.entry.expect("recording links entries");
    let probe_log = transcripts.lock().unwrap()["probed/probe"].clone();
    let linked = probe_log
        .read(
            &structfs_core_store::path!("entries")
                .join(&structfs_core_store::Path::parse(&index.to_string()).unwrap()),
        )
        .await
        .unwrap()
        .expect("linked transcript entry exists");
    let Some(Value::Map(map)) = linked.as_value() else {
        panic!("transcript entry is a map");
    };
    assert_eq!(map.get("path"), Some(&Value::from(sample.path.to_string())));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_live_run_flight_records_without_transcripts() {
    let session = session_store();
    let seen: Seen = Arc::default();
    let runtime =
        Runtime::new(probe_config(&seen, TranscriptMode::Off).with_session_log(session.clone()));
    run_assembly(&runtime, WIRED).await;

    let entries = session_entries(&session).await;
    assert!(!entries.is_empty());
    // No transcript, no links — the flight recorder stands alone.
    assert!(entries.iter().all(|e| e.entry.is_none()));
    assert!(entries.iter().any(|e| e.outcome == "found"));
    assert!(entries.iter().any(|e| e.outcome == "wrote"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replay_writes_its_own_session_timeline() {
    let (_transcripts, provider) = shared_transcripts();

    let recorded_session = session_store();
    let seen: Seen = Arc::default();
    let runtime = Runtime::new(
        probe_config(&seen, TranscriptMode::Record(provider.clone()))
            .with_session_log(recorded_session.clone()),
    );
    run_assembly(&runtime, WIRED).await;

    let replayed_session = session_store();
    let seen: Seen = Arc::default();
    let runtime = Runtime::new(
        probe_config(&seen, TranscriptMode::Replay(provider))
            .with_session_log(replayed_session.clone()),
    );
    let cell = run_assembly(&runtime, UNWIRED).await;
    assert_eq!(cell.state(), BlockState::Stopped);

    // The replayed probe's timeline matches the recorded probe's, op
    // for op, outcome for outcome — the forensic view of the claim the
    // transcript already enforces.
    let probe_line = |entries: &[SessionEntry]| -> Vec<(String, String, String)> {
        entries
            .iter()
            .filter(|e| e.block == "probed/probe")
            .map(|e| (e.op.clone(), e.path.to_string(), e.outcome.clone()))
            .collect()
    };
    assert_eq!(
        probe_line(&session_entries(&recorded_session).await),
        probe_line(&session_entries(&replayed_session).await)
    );
}

// === Seek: replay a prefix, then hand off to live execution ===

/// A probe that reads entropy `n` times, capturing what it saw.
struct EntropyProbe {
    n: usize,
    seen: Seen,
}
impl NativeBlock for EntropyProbe {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        for _ in 0..self.n {
            let uuid = ns.read(&path!("iso/random/uuid"))?;
            self.seen
                .lock()
                .unwrap()
                .push(format!("{:?}", uuid.and_then(|r| r.as_value().cloned())));
        }
        Ok(())
    }
}

fn entropy_runtime(
    n: usize,
    seen: &Seen,
    mode: TranscriptMode,
    determinism: Determinism,
) -> Runtime {
    let seen = seen.clone();
    runtime_with(
        config()
            .with_transcripts(mode)
            .with_determinism(determinism),
        "probe",
        Arc::new(move || {
            Box::new(EntropyProbe {
                n,
                seen: seen.clone(),
            }) as Box<dyn NativeBlock>
        }),
    )
}

/// The flagship: replay two of three seeded entropy reads, hand off,
/// and the third — served live by fast-forwarded sources — is exactly
/// what the recorded straight run saw. The seek continues the same run.
#[tokio::test(flavor = "multi_thread")]
async fn a_seek_continues_the_same_seeded_run() {
    let (_transcripts, provider) = shared_transcripts();
    let seeded = Determinism::Seeded { seed: 42 };

    let recorded: Seen = Arc::default();
    let runtime = entropy_runtime(
        3,
        &recorded,
        TranscriptMode::Record(provider.clone()),
        seeded.clone(),
    );
    let cell = run_assembly(&runtime, UNWIRED).await;
    assert_eq!(cell.state(), BlockState::Stopped);

    let sought: Seen = Arc::default();
    let runtime = entropy_runtime(
        3,
        &sought,
        TranscriptMode::Seek {
            provider,
            to: Arc::new(|_| Some(2)),
        },
        seeded,
    );
    let cell = run_assembly(&runtime, UNWIRED).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());

    let recorded = recorded.lock().unwrap().clone();
    let sought = sought.lock().unwrap().clone();
    // Reads 0 and 1 came from the transcript; read 2 ran live off the
    // fast-forwarded seeded source — and all three match the straight run.
    assert_eq!(recorded, sought);
}

/// A seek whose prefix spans a virtual sleep and entropy reads hands off
/// with the clock and the entropy stream exactly where a straight run has
/// them: the sleep's span is fast-forwarded, not just the clock reads.
#[tokio::test(flavor = "multi_thread")]
async fn a_seek_past_a_sleep_and_entropy_continues_the_straight_run() {
    struct Sleeper {
        seen: Seen,
    }
    impl NativeBlock for Sleeper {
        fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
            for at in [
                "iso/random/uuid",
                "iso/time/after/500",
                "iso/random/int",
                "iso/time/now_unix_ns",
                "iso/random/bytes/12",
                // The handoff point in the seek below: everything from
                // here runs live off fast-forwarded sources.
                "iso/time/now_unix_ns",
                "iso/random/uuid",
                "iso/time/now",
                "iso/time/monotonic",
            ] {
                let answer = ns.read(&structfs_core_store::Path::parse(at).unwrap())?;
                self.seen.lock().unwrap().push(format!(
                    "{at}: {:?}",
                    answer.and_then(|r| r.as_value().cloned())
                ));
            }
            Ok(())
        }
    }
    let run = |mode: TranscriptMode, seen: Seen| async move {
        let runtime = runtime_with(
            config()
                .with_transcripts(mode)
                .with_determinism(Determinism::Seeded { seed: 99 }),
            "probe",
            Arc::new(move || Box::new(Sleeper { seen: seen.clone() }) as Box<dyn NativeBlock>),
        );
        let cell = run_assembly(&runtime, UNWIRED).await;
        assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    };
    let (_transcripts, provider) = shared_transcripts();
    let straight: Seen = Arc::default();
    run(TranscriptMode::Record(provider.clone()), straight.clone()).await;
    let sought: Seen = Arc::default();
    run(
        TranscriptMode::Seek {
            provider,
            to: Arc::new(|_| Some(5)),
        },
        sought.clone(),
    )
    .await;
    let straight = straight.lock().unwrap().clone();
    assert_eq!(straight.len(), 9);
    assert_eq!(straight, sought.lock().unwrap().clone());
}

/// A block polling its mailbox between seeded draws records each idle
/// stretch as a repeat line (spec 12, *Repeated Operations*) — the last one
/// written as its run ends — and the recording replays, links its session
/// witnesses to the lines, and seeks into the middle of a repeat line to
/// continue the same seeded run.
#[tokio::test(flavor = "multi_thread")]
async fn a_polling_block_records_repeat_lines_that_replay_and_seek() {
    struct Poller {
        seen: Seen,
    }
    impl NativeBlock for Poller {
        fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
            let ask = |ns: &mut Namespace, at: &str| -> Result<(), Error> {
                let answer = ns.read(&structfs_core_store::Path::parse(at).unwrap())?;
                self.seen.lock().unwrap().push(format!(
                    "{at}: {:?}",
                    answer.and_then(|r| r.as_value().cloned())
                ));
                Ok(())
            };
            ask(ns, "iso/random/uuid")?;
            for _ in 0..10 {
                ask(ns, "iso/server/requests/pending")?;
                ask(ns, "iso/shutdown/requested")?;
            }
            ask(ns, "iso/random/uuid")?;
            for _ in 0..10 {
                ask(ns, "iso/server/requests/pending")?;
            }
            ask(ns, "iso/random/int")
        }
    }
    let run = |mode: TranscriptMode, seen: Seen, session: Option<HostStore>| async move {
        let mut config = config()
            .with_transcripts(mode)
            .with_determinism(Determinism::Seeded { seed: 7 });
        if let Some(session) = session {
            config = config.with_session_log(session);
        }
        let runtime = runtime_with(
            config,
            "probe",
            Arc::new(move || Box::new(Poller { seen: seen.clone() }) as Box<dyn NativeBlock>),
        );
        let cell = run_assembly(&runtime, UNWIRED).await;
        assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    };
    let (transcripts, provider) = shared_transcripts();
    let straight: Seen = Arc::default();
    let session = session_store();
    run(
        TranscriptMode::Record(provider.clone()),
        straight.clone(),
        Some(session.clone()),
    )
    .await;
    let straight = straight.lock().unwrap().clone();
    assert_eq!(straight.len(), 33);

    let key = transcripts.lock().unwrap().keys().next().unwrap().clone();
    let lines = featherweight_runtime::transcript::read_log(&provider(&key).unwrap())
        .await
        .unwrap();
    let repeats = lines
        .iter()
        .filter(|line| featherweight_runtime::transcript::is_repeat_record(line))
        .count();
    // uuid, two rounds, a repeat line of the other eight; uuid, two
    // drains, a repeat line of the other eight; int.
    assert_eq!((lines.len(), repeats), (11, 2), "{lines:?}");
    let ops: Vec<_> = featherweight_runtime::transcript::operations(&lines)
        .unwrap()
        .collect();
    assert_eq!(ops.len(), 33);
    let witnessed: Vec<Option<u64>> = session_entries(&session)
        .await
        .iter()
        .map(|entry| entry.entry)
        .collect();
    let occupied: Vec<Option<u64>> = ops.iter().map(|(line, _)| Some(*line)).collect();
    assert_eq!(witnessed, occupied);

    let replayed: Seen = Arc::default();
    run(
        TranscriptMode::Replay(provider.clone()),
        replayed.clone(),
        None,
    )
    .await;
    assert_eq!(*replayed.lock().unwrap(), straight);

    // Inside the first repeat line, and inside the trailing one: the
    // prefix replays, the rest — the draws past it included — runs live
    // off fast-forwarded sources, and is the straight run.
    for horizon in [9, 30] {
        let sought: Seen = Arc::default();
        run(
            TranscriptMode::Seek {
                provider: provider.clone(),
                to: Arc::new(move |_| Some(horizon)),
            },
            sought.clone(),
            None,
        )
        .await;
        assert_eq!(*sought.lock().unwrap(), straight, "horizon {horizon}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_seek_hands_off_where_the_transcript_ends() {
    let (_transcripts, provider) = shared_transcripts();

    let recorded: Seen = Arc::default();
    let runtime = entropy_runtime(
        1,
        &recorded,
        TranscriptMode::Record(provider.clone()),
        Determinism::Live,
    );
    run_assembly(&runtime, UNWIRED).await;

    // The continuation asks for more than the recorded run did: a plain
    // replay would fail with "ran out"; a seek goes live instead.
    let sought: Seen = Arc::default();
    let runtime = entropy_runtime(
        2,
        &sought,
        TranscriptMode::Seek {
            provider,
            to: Arc::new(|_| None),
        },
        Determinism::Live,
    );
    let cell = run_assembly(&runtime, UNWIRED).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());

    let recorded = recorded.lock().unwrap().clone();
    let sought = sought.lock().unwrap().clone();
    assert_eq!(sought[0], recorded[0], "the prefix replays faithfully");
    assert_ne!(sought[1], recorded[0], "the continuation is live");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_seek_past_peer_effects_is_refused() {
    let (_transcripts, provider) = shared_transcripts();

    // The standard probe writes into its wired kv service.
    let seen: Seen = Arc::default();
    let runtime = probe_runtime(&seen, TranscriptMode::Record(provider.clone()));
    run_assembly(&runtime, WIRED).await;

    let seen: Seen = Arc::default();
    let runtime = probe_runtime(
        &seen,
        TranscriptMode::Seek {
            provider,
            to: Arc::new(|_| None),
        },
    );
    // The block is refused at start, before any of its code runs: the
    // transcript is loaded (asynchronously) by the block's own task.
    let cell = run_assembly(&runtime, UNWIRED).await;
    assert_eq!(cell.state(), BlockState::Failed);
    let message = cell.last_error().unwrap_or_default();
    assert!(message.contains("cannot seek"), "{message}");
    assert!(message.contains("services/kv"), "{message}");
    assert!(seen.lock().unwrap().is_empty(), "the probe must not run");
}

/// A resumable provider: an in-memory store that logs every replayed
/// operation and every resume, and fails its resume when told to.
#[derive(Clone, Default)]
struct Resumable {
    store: Arc<Mutex<structfs_core_store::MemoryStore>>,
    log: Seen,
    fail: bool,
}

impl structfs_core_store::DetachedReader for Resumable {
    fn read_detached(
        &mut self,
        from: &structfs_core_store::Path,
    ) -> structfs_core_store::DetachedFuture<Option<Record>> {
        let answer = self.store.lock().unwrap().read(from);
        Box::pin(async move { answer })
    }
}

impl structfs_core_store::DetachedWriter for Resumable {
    fn write_detached(
        &mut self,
        to: &structfs_core_store::Path,
        data: Record,
    ) -> structfs_core_store::DetachedFuture<structfs_core_store::Path> {
        let answer = self.store.lock().unwrap().write(to, data);
        Box::pin(async move { answer })
    }
}

impl featherweight_runtime::SeekResume for Resumable {
    fn replayed(&self, operation: featherweight_runtime::Replayed<'_>) {
        let line = match operation {
            featherweight_runtime::Replayed::Read { path, answer } => {
                format!(
                    "replayed read {path}: found {}",
                    matches!(answer, Ok(Some(_)))
                )
            }
            featherweight_runtime::Replayed::Write { path, data, answer } => format!(
                "replayed write {path} {:?} -> {}",
                data.as_value(),
                answer.as_ref().map(ToString::to_string).unwrap_or_default()
            ),
            _ => "replayed something else".to_string(),
        };
        self.log.lock().unwrap().push(line);
    }

    fn resume(&self) -> structfs_core_store::DetachedFuture<()> {
        self.log.lock().unwrap().push("resume".to_string());
        let fail = self.fail;
        Box::pin(async move {
            if fail {
                Err(Error::conflict("could not reconcile"))
            } else {
                Ok(())
            }
        })
    }
}

/// Writes beneath both of its prefixes, reads one back, then reads the
/// horizon and reads live through both.
struct TwoPrefixes {
    seen: Seen,
}

impl NativeBlock for TwoPrefixes {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        ns.write(&path!("one/x"), Record::parsed(Value::from(1i64)))?;
        ns.write(&path!("two/y"), Record::parsed(Value::from(2i64)))?;
        ns.read(&path!("one/y"))?;
        ns.read(&path!("iso/random/uuid"))?;
        for at in [path!("one/x"), path!("two/y")] {
            let found = ns.read(&at)?.and_then(|r| r.as_value().cloned());
            self.seen
                .lock()
                .unwrap()
                .push(format!("live {at}: {found:?}"));
        }
        Ok(())
    }
}

const TWO_PREFIXES: &str = r#"{
    "assembly": "twice",
    "blocks": {"twice": "builtin:twice"},
    "public": "twice",
    "imports": {"r": "a resumable provider"},
    "wiring": ["twice:/one -> $r", "twice:/two -> $r"]
}"#;

/// One resumable mount wired at two prefixes is shown the prefix's
/// operations beneath both, in their mount-relative terms, and resumes
/// once — plain or instanced (one instance per block, shared by both
/// prefixes). A resume that fails is logged and the block continues live.
#[tokio::test(flavor = "multi_thread")]
async fn a_resumable_mount_at_two_prefixes_resumes_once_and_failure_continues_live() {
    for instanced in [false, true] {
        let (_transcripts, provider) = shared_transcripts();
        let seen: Seen = Arc::default();
        let runtime = |seen: &Seen, mode: TranscriptMode| {
            let seen = seen.clone();
            runtime_with(
                config().with_transcripts(mode),
                "twice",
                Arc::new(move || {
                    Box::new(TwoPrefixes { seen: seen.clone() }) as Box<dyn NativeBlock>
                }),
            )
        };
        let import = |provider: Resumable| -> HashMap<String, HostStore> {
            let store = if instanced {
                let made = Arc::new(Mutex::new(0));
                featherweight_runtime::instanced_host_store(move |block: &str, _key: &str| {
                    *made.lock().unwrap() += 1;
                    assert_eq!(*made.lock().unwrap(), 1, "one instance per block");
                    assert_eq!(block, "twice");
                    Ok(featherweight_runtime::resumable_host_store(
                        provider.clone(),
                        Arc::new(provider.clone()),
                    ))
                })
            } else {
                featherweight_runtime::resumable_host_store(
                    provider.clone(),
                    Arc::new(provider.clone()),
                )
            };
            HashMap::from([("r".to_string(), store)])
        };
        let instantiate = |runtime: &Runtime, provider: Resumable| {
            runtime
                .instantiate(
                    &AssemblyDef::from_str(TWO_PREFIXES).unwrap(),
                    import(provider),
                    &std::env::temp_dir(),
                )
                .unwrap()
        };
        let recorded = Resumable::default();
        let assembly = instantiate(
            &runtime(&seen, TranscriptMode::Record(provider.clone())),
            recorded.clone(),
        );
        assembly.wait_public_terminal().await;
        assembly.shutdown(Duration::from_secs(2)).await;
        assert_eq!(
            *seen.lock().unwrap(),
            [
                "live one/x: Some(Integer(1))",
                "live two/y: Some(Integer(2))"
            ]
        );
        assert!(
            recorded.log.lock().unwrap().is_empty(),
            "recording shows nothing"
        );

        let sought: Seen = Arc::default();
        let live = Resumable {
            fail: true,
            ..Resumable::default()
        };
        let assembly = instantiate(
            &runtime(
                &sought,
                TranscriptMode::Seek {
                    provider,
                    to: Arc::new(|_| Some(4)),
                },
            ),
            live.clone(),
        );
        assembly.wait_public_terminal().await;
        assembly.shutdown(Duration::from_secs(2)).await;
        let cell = assembly.public_cell();
        assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
        assert_eq!(
            *live.log.lock().unwrap(),
            [
                "replayed write x Some(Integer(1)) -> x",
                "replayed write y Some(Integer(2)) -> y",
                // One store at both prefixes: `one/y` is what `two/y` wrote.
                "replayed read y: found true",
                "resume",
            ],
            "instanced: {instanced}"
        );
        // The replay suppressed the writes and the failed resume restored
        // nothing; the block ran on live regardless.
        assert_eq!(
            *sought.lock().unwrap(),
            ["live one/x: None", "live two/y: None"]
        );
    }
}

/// Record the probe under seed 42 into `file`, in the spec 12
/// interchange form — the seeded fixture run.
async fn record_seeded_probe(file: std::path::PathBuf) {
    let _ = std::fs::remove_file(&file);
    let cell = run_probe(
        TranscriptMode::Record(fixture_provider(file)),
        Determinism::Seeded { seed: 42 },
    )
    .await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
}

/// Determinism, pinned by the repository: a seeded run recorded today
/// is byte-identical to the committed fixture recorded when the
/// providers were specified. Any drift in the entropy stream, the
/// virtual clock, uuid construction, digests, or the wire format
/// fails here — and the browser host's tests hold its live seeded run
/// to the same committed bytes.
#[tokio::test(flavor = "multi_thread")]
async fn the_seeded_fixture_is_byte_reproducible() {
    let out = tempfile::tempdir().unwrap();
    let fresh = out.path().join("seeded.jsonl");
    record_seeded_probe(fresh.clone()).await;
    assert_eq!(
        std::fs::read_to_string(&fresh).unwrap(),
        std::fs::read_to_string(fixtures_dir().join("seeded-recorded.jsonl")).unwrap(),
        "the seeded run drifted from the committed fixture"
    );
}

/// Regenerates the seeded cross-host fixture. Run by hand when the
/// provider semantics change — and expect the browser host's fixture
/// test to hold you to the spec when they do.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "regenerates committed fixtures; run by hand"]
async fn regenerate_seeded_fixture() {
    record_seeded_probe(fixtures_dir().join("seeded-recorded.jsonl")).await;
    mirror_fixture("seeded-recorded.jsonl");
}

/// The polling probe, recorded seeded to `file`.
async fn record_poll_probe(file: std::path::PathBuf) {
    let _ = std::fs::remove_file(&file);
    let cell = run_guest(
        "poll-probe.wasm",
        TranscriptMode::Record(fixture_provider(file)),
        Determinism::Seeded { seed: 42 },
    )
    .await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
}

/// A polling guest's seeded recording is its committed repeat lines, byte
/// for byte (the browser host's tests hold its own recording of the same
/// run to the same bytes): its idle stretches — one operation repeated, a
/// two-operation cycle, identical writes — are one line each, the last
/// written as the run ends. The fixture replays, and a seek into the
/// middle of each repeat line hands off and finishes the run live.
#[tokio::test(flavor = "multi_thread")]
async fn the_polling_fixture_is_byte_reproducible_and_replays() {
    let out = tempfile::tempdir().unwrap();
    let fresh = out.path().join("poll.jsonl");
    record_poll_probe(fresh.clone()).await;
    let committed = fixtures_dir().join("poll-recorded.jsonl");
    let text = std::fs::read_to_string(&committed).unwrap();
    assert_eq!(
        std::fs::read_to_string(&fresh).unwrap(),
        text,
        "the polling run drifted from the committed fixture"
    );
    let repeats: Vec<&str> = text
        .lines()
        .filter(|line| line.contains("\"op\":\"repeat\""))
        .collect();
    assert_eq!(
        repeats,
        [
            // The drains, and the first round's drain with them.
            "{\"count\":9,\"op\":\"repeat\",\"period\":1}",
            "{\"count\":8,\"op\":\"repeat\",\"period\":2}",
            "{\"count\":2,\"op\":\"repeat\",\"period\":1}",
            "{\"count\":3,\"op\":\"repeat\",\"period\":1}",
        ]
    );
    // 1 + 10 + 12 + 4 + 1 + 5 operations in 15 lines.
    let lines = featherweight_runtime::transcript::read_log(&host_store(
        LogStore::open(Spec12File(committed.clone())).unwrap(),
    ))
    .await
    .unwrap();
    assert_eq!(lines.len(), 15);
    assert_eq!(
        featherweight_runtime::transcript::operations(&lines)
            .unwrap()
            .count(),
        33
    );

    let seeded = Determinism::Seeded { seed: 42 };
    let cell = run_guest(
        "poll-probe.wasm",
        TranscriptMode::Replay(jsonl_provider(committed.clone())),
        seeded.clone(),
    )
    .await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    // Inside each repeat line.
    for horizon in [5, 17, 26, 31] {
        let cell = run_guest(
            "poll-probe.wasm",
            TranscriptMode::Seek {
                provider: jsonl_provider(committed.clone()),
                to: Arc::new(move |_| Some(horizon)),
            },
            seeded.clone(),
        )
        .await;
        assert_eq!(
            cell.state(),
            BlockState::Stopped,
            "horizon {horizon}: {:?}",
            cell.last_error()
        );
    }
}

/// The cycling block's reads: a start, 4201 operations cycling
/// `iso/env/x`/`iso/env/y`/`iso/env/z`, an end — unset variables, every
/// one absent.
fn cycling_reads() -> Vec<String> {
    let mut reads = vec!["iso/env/start".to_string()];
    reads.extend((0..4201).map(|i| format!("iso/env/{}", ["x", "y", "z"][i % 3])));
    reads.push("iso/env/end".to_string());
    reads
}

/// Run the cycling block under `mode`; the answers it saw.
async fn run_cycling(mode: TranscriptMode) -> BlockView {
    struct Cycling;
    impl NativeBlock for Cycling {
        fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
            for at in cycling_reads() {
                if ns
                    .read(&structfs_core_store::Path::parse(&at).unwrap())?
                    .is_some()
                {
                    return Err(Error::conflict(format!("{at} was present")));
                }
            }
            Ok(())
        }
    }
    let runtime = runtime_with(
        config().with_transcripts(mode),
        "probe",
        Arc::new(|| Box::new(Cycling) as Box<dyn NativeBlock>),
    );
    run_assembly(&runtime, UNWIRED).await
}

/// A period-3 cycle that crosses the recorder's 4096-operation limit in
/// mid-phase: seven plain lines, a full repeat line, a second one of the
/// remaining 99, the end — the committed `repeat-cap.jsonl`, which the
/// browser host's `repeat.test.ts` records to the same bytes. It replays,
/// and a seek into the second repeat line finishes live.
#[tokio::test(flavor = "multi_thread")]
async fn a_cycle_across_the_repeat_limit_matches_the_fixture() {
    let out = tempfile::tempdir().unwrap();
    let fresh = out.path().join("cap.jsonl");
    let cell = run_cycling(TranscriptMode::Record(fixture_provider(fresh.clone()))).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    let committed = fixtures_dir().join("repeat-cap.jsonl");
    let text = std::fs::read_to_string(&committed).unwrap();
    assert_eq!(std::fs::read_to_string(&fresh).unwrap(), text);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 10);
    assert_eq!(lines[7], "{\"count\":4096,\"op\":\"repeat\",\"period\":3}");
    assert_eq!(lines[8], "{\"count\":99,\"op\":\"repeat\",\"period\":3}");

    let cell = run_cycling(TranscriptMode::Replay(fixture_provider(committed.clone()))).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    // Past 7 + 4096: inside the second repeat line.
    let cell = run_cycling(TranscriptMode::Seek {
        provider: fixture_provider(committed),
        to: Arc::new(|_| Some(4150)),
    })
    .await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
}

/// Regenerates `repeat-cap.jsonl` (the cycling block's recording):
///
///   cargo test -p featherweight-runtime --test transcript -- --ignored regenerate_repeat_cap
#[tokio::test(flavor = "multi_thread")]
#[ignore = "regenerates committed fixtures; run by hand"]
async fn regenerate_repeat_cap_fixture() {
    let file = fixtures_dir().join("repeat-cap.jsonl");
    let _ = std::fs::remove_file(&file);
    let cell = run_cycling(TranscriptMode::Record(fixture_provider(file))).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    mirror_fixture("repeat-cap.jsonl");
}

/// Regenerates the polling probe's artifact and its seeded cross-host
/// fixture. Run by hand when the probe or the run-length rules change:
///
///   cargo test -p featherweight-runtime --test transcript -- --ignored regenerate_poll
#[tokio::test(flavor = "multi_thread")]
#[ignore = "regenerates committed fixtures; run by hand"]
async fn regenerate_poll_fixture() {
    let fixtures = fixtures_dir();
    let wasm = wat::parse_file(fixtures.join("poll-probe.wat")).unwrap();
    std::fs::write(fixtures.join("poll-probe.wasm"), &wasm).unwrap();
    record_poll_probe(fixtures.join("poll-recorded.jsonl")).await;
    for name in ["poll-probe.wat", "poll-probe.wasm", "poll-recorded.jsonl"] {
        mirror_fixture(name);
    }
}

/// Block identity is a function of the assembly's shape, not the run:
/// two instantiations answer `iso/self/id` with the same string, which
/// the same-seed-same-run claim requires — an id is an input.
#[tokio::test(flavor = "multi_thread")]
async fn block_ids_are_stable_across_runs() {
    struct IdProbe {
        seen: Seen,
    }
    impl NativeBlock for IdProbe {
        fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
            let id = ns.read(&path!("iso/self/id"))?;
            self.seen
                .lock()
                .unwrap()
                .push(format!("{:?}", id.and_then(|r| r.as_value().cloned())));
            Ok(())
        }
    }
    let run = |seen: Seen| async move {
        let runtime = runtime_with(
            config(),
            "probe",
            Arc::new(move || Box::new(IdProbe { seen: seen.clone() }) as Box<dyn NativeBlock>),
        );
        run_assembly(&runtime, UNWIRED).await;
    };
    let first: Seen = Arc::default();
    run(first.clone()).await;
    let second: Seen = Arc::default();
    run(second.clone()).await;
    let first = first.lock().unwrap().clone();
    assert_eq!(first, second.lock().unwrap().clone());
    assert!(first[0].contains("block:probed/probe"), "{:?}", first[0]);
}

/// Under the virtual clock, `time/after` completes in virtual time:
/// instantly on the wall clock, with virtual now advanced by the span.
#[tokio::test(flavor = "multi_thread")]
async fn seeded_time_after_waits_in_virtual_time() {
    struct Sleeper {
        seen: Seen,
    }
    impl NativeBlock for Sleeper {
        fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
            let before = ns.read(&path!("iso/time/now_unix_ns"))?;
            ns.read(&path!("iso/time/after/30000"))?;
            let after = ns.read(&path!("iso/time/now_unix_ns"))?;
            let ns_of = |r: Option<Record>| match r.and_then(|r| r.as_value().cloned()) {
                Some(Value::Integer(ns)) => ns,
                other => panic!("expected ns, got {other:?}"),
            };
            self.seen
                .lock()
                .unwrap()
                .push(format!("{}", ns_of(after) - ns_of(before)));
            Ok(())
        }
    }
    let seen: Seen = Arc::default();
    let captured = seen.clone();
    let runtime = runtime_with(
        config().with_determinism(Determinism::Seeded { seed: 7 }),
        "probe",
        Arc::new(move || {
            Box::new(Sleeper {
                seen: captured.clone(),
            }) as Box<dyn NativeBlock>
        }),
    );
    let started = std::time::Instant::now();
    run_assembly(&runtime, UNWIRED).await;
    // A thirty-second virtual sleep finishes in well under a second of
    // wall time...
    assert!(started.elapsed() < Duration::from_secs(5));
    // ...and virtual time moved by the span plus the `before` read's
    // own tick (each clock read advances one tick after answering).
    let elapsed: i64 = seen.lock().unwrap()[0].parse().unwrap();
    assert_eq!(elapsed, 30_000_000_000 + 1_000_000);
}

// === Simulation: full determinism from seed, racy assemblies included ===

/// An autonomous block: read-modify-write a shared counter five times.
/// Two of these racing on one store make lost updates — and which
/// updates are lost is a function of the schedule.
struct Contender;
impl NativeBlock for Contender {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        for _ in 0..5 {
            let seen = match ns.read(&path!("out/counter"))? {
                Some(record) => match record.as_value() {
                    Some(Value::Integer(n)) => *n,
                    _ => 0,
                },
                None => 0,
            };
            ns.write(
                &path!("out/counter"),
                Record::parsed(Value::Integer(seen + 1)),
            )?;
        }
        Ok(())
    }
}

const RACY: &str = r#"{
    "assembly": "racy",
    "blocks": {"w1": "builtin:contender", "w2": "builtin:contender"},
    "public": "w1",
    "imports": {"shared": "the contended store"},
    "wiring": ["w1:/out -> $shared", "w2:/out -> $shared"]
}"#;

/// One simulated run of the racy assembly: the session timeline and the
/// final counter.
async fn racy_run(seed: u64) -> (Vec<(String, String, String)>, i64) {
    let session = session_store();
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Simulation { seed })
            .with_session_log(session.clone()),
        "contender",
        Arc::new(|| Box::new(Contender) as Box<dyn NativeBlock>),
    );
    let shared = host_store(structfs_core_store::MemoryStore::new());
    let def = AssemblyDef::from_str(RACY).unwrap();
    let assembly = runtime
        .instantiate(
            &def,
            HashMap::from([(String::from("shared"), shared.clone())]),
            &std::env::temp_dir(),
        )
        .unwrap();
    for name in ["w1", "w2"] {
        tokio::time::timeout(
            Duration::from_secs(10),
            assembly.cell(name).unwrap().wait_terminal(),
        )
        .await
        .unwrap_or_else(|_| panic!("{name} did not finish"));
    }
    assembly.shutdown(Duration::from_secs(2)).await;

    let timeline: Vec<(String, String, String)> = session_entries(&session)
        .await
        .into_iter()
        .map(|e| (e.block, e.op, e.path.to_string()))
        .collect();
    let counter = match shared
        .read(&structfs_core_store::path!("counter"))
        .await
        .unwrap()
        .and_then(|r| r.as_value().cloned())
    {
        Some(Value::Integer(n)) => n,
        other => panic!("expected a counter, got {other:?}"),
    };
    (timeline, counter)
}

/// The Antithesis claim: a racy assembly is one reproducible run per
/// seed — the interleaving, the lost updates, the whole timeline — and
/// a different seed explores a different schedule.
#[tokio::test(flavor = "multi_thread")]
async fn simulation_makes_racy_assemblies_a_function_of_the_seed() {
    let (timeline_a, counter_a) = racy_run(42).await;
    let (timeline_b, counter_b) = racy_run(42).await;
    assert_eq!(timeline_a, timeline_b, "same seed, same interleaving");
    assert_eq!(counter_a, counter_b, "same seed, same lost updates");

    let (timeline_c, _) = racy_run(7).await;
    assert_ne!(
        timeline_a, timeline_c,
        "a different seed explores a different schedule"
    );
}

/// A real deadlock — a dependency cycle — is detected and shut down
/// loudly rather than hanging. Two blocks each call the other on their
/// first turn: whoever the seed runs first calls its peer and parks;
/// the peer, still mid-call, never reads its own mailbox, so it too
/// parks on its call. Nothing is runnable and both are call-parked —
/// the cycle — so the turnstile shuts the assembly down.
///
/// (An idle server parked on its mailbox with no clients left is *not*
/// this: that is quiescence, revived by a host poke or reaped by
/// shutdown — exercised by the nested tests below, whose depots outlive
/// their clients and are still read by the host.)
#[tokio::test(flavor = "multi_thread")]
async fn simulation_detects_a_dependency_cycle() {
    struct Caller {
        peer: &'static str,
    }
    impl NativeBlock for Caller {
        fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
            // Call the peer before ever serving: a mutual call cycle.
            let target = structfs_core_store::Path::parse(&format!("peer/{}", self.peer)).unwrap();
            let _ = ns.read(&target);
            Ok(())
        }
    }
    let mut config = config().with_determinism(Determinism::Simulation { seed: 3 });
    config.register_builtin(
        "ping",
        Arc::new(|| Box::new(Caller { peer: "who" }) as Box<dyn NativeBlock>),
    );
    config.register_builtin(
        "pong",
        Arc::new(|| Box::new(Caller { peer: "who" }) as Box<dyn NativeBlock>),
    );
    let runtime = Runtime::new(config);
    let def = AssemblyDef::from_str(
        r#"{"assembly": "cycle",
            "blocks": {"ping": "builtin:ping", "pong": "builtin:pong"},
            "public": "ping",
            "wiring": ["ping:/peer -> pong", "pong:/peer -> ping"]}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), &std::env::temp_dir())
        .unwrap();
    for name in ["ping", "pong"] {
        tokio::time::timeout(
            Duration::from_secs(10),
            assembly.cell(name).unwrap().wait_terminal(),
        )
        .await
        .unwrap_or_else(|_| panic!("{name} still running: the deadlock was not detected"));
    }
}

// === Simulation across nested assemblies ===

/// Read-modify-write a counter at `prefix` five times through whatever
/// is wired there — here, a nested assembly's public store, so every
/// step is a cross-assembly server-protocol call.
fn rmw(ns: &mut Namespace, counter: &structfs_core_store::Path) -> Result<i64, Error> {
    let seen = match ns.read(counter)? {
        Some(record) => match record.as_value() {
            Some(Value::Integer(n)) => *n,
            _ => 0,
        },
        None => 0,
    };
    ns.write(counter, Record::parsed(Value::Integer(seen + 1)))?;
    Ok(seen)
}

/// Write the nested `depot.yaml` definition used by these tests.
fn depot_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("depot.yaml"),
        r#"{"assembly": "depot", "blocks": {"kv": "builtin:kv"}, "public": "kv"}"#,
    )
    .unwrap();
    dir
}

type Timeline = Vec<(String, String, String)>;

async fn timeline_of(session: &HostStore) -> Timeline {
    session_entries(session)
        .await
        .into_iter()
        .map(|e| (e.block, e.op, e.path.to_string()))
        .collect()
}

/// Two parent blocks race read-modify-writes into one *nested*
/// assembly's store: every contended step crosses the nesting boundary
/// through the server protocol, and the whole tree is one seeded run.
#[tokio::test(flavor = "multi_thread")]
async fn simulation_pins_races_through_a_nested_assembly() {
    struct Chatter;
    impl NativeBlock for Chatter {
        fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
            for _ in 0..5 {
                rmw(ns, &path!("services/depot/counter"))?;
            }
            Ok(())
        }
    }

    async fn run(seed: u64) -> (Timeline, Option<Value>) {
        let dir = depot_dir();
        let session = session_store();
        let mut config = config()
            .with_determinism(Determinism::Simulation { seed })
            .with_session_log(session.clone());
        register_builtins(&mut config);
        let runtime = runtime_with(
            config,
            "chatter",
            Arc::new(|| Box::new(Chatter) as Box<dyn NativeBlock>),
        );
        let def = AssemblyDef::from_str(
            r#"{"assembly": "plaza",
                "blocks": {"c1": "builtin:chatter", "c2": "builtin:chatter",
                           "depot": "depot.yaml"},
                "public": "c1",
                "wiring": ["c1:/services/depot -> depot",
                           "c2:/services/depot -> depot"]}"#,
        )
        .unwrap();
        let assembly = runtime
            .instantiate(&def, HashMap::new(), dir.path())
            .unwrap();
        for name in ["c1", "c2"] {
            tokio::time::timeout(
                Duration::from_secs(10),
                assembly.cell(name).unwrap().wait_terminal(),
            )
            .await
            .unwrap_or_else(|_| panic!("{name} did not finish"));
        }
        // Snapshot the timeline before any host-driven read muddies it.
        let timeline = timeline_of(&session).await;
        let counter = assembly
            .read_block("depot", path!("counter"))
            .await
            .unwrap();
        assembly.shutdown(Duration::from_secs(2)).await;
        (timeline, counter)
    }

    let (timeline_a, counter_a) = run(42).await;
    let (timeline_b, counter_b) = run(42).await;
    assert_eq!(timeline_a, timeline_b, "same seed, same tree-wide run");
    assert_eq!(counter_a, counter_b, "same seed, same lost updates");
    // The nested block's own turns are on the one timeline, under its
    // tree-scoped key.
    assert!(
        timeline_a
            .iter()
            .any(|(block, _, _)| block == "plaza/depot/kv"),
        "{timeline_a:?}"
    );
    let (timeline_c, _) = run(7).await;
    assert_ne!(timeline_a, timeline_c, "a different seed, another schedule");
}

/// Two nested assemblies talking through racing parent couriers: each
/// courier read-modify-writes depot A and records what it saw into
/// depot B. Interleaving decides both the lost updates in A and the
/// values ferried into B — and all of it is a function of the seed.
#[tokio::test(flavor = "multi_thread")]
async fn simulation_pins_two_nested_assemblies_bridged_by_couriers() {
    struct Courier {
        tag: &'static str,
    }
    impl NativeBlock for Courier {
        fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
            for i in 0..4 {
                let seen = rmw(ns, &path!("a/counter"))?;
                let record =
                    structfs_core_store::Path::parse(&format!("b/from_{}_{i}", self.tag)).unwrap();
                ns.write(&record, Record::parsed(Value::Integer(seen)))?;
            }
            Ok(())
        }
    }

    async fn run(seed: u64) -> (Timeline, Option<Value>, Option<Value>) {
        let dir = depot_dir();
        let session = session_store();
        let mut config = config()
            .with_determinism(Determinism::Simulation { seed })
            .with_session_log(session.clone());
        register_builtins(&mut config);
        config.register_builtin(
            "courier1",
            Arc::new(|| Box::new(Courier { tag: "k1" }) as Box<dyn NativeBlock>),
        );
        config.register_builtin(
            "courier2",
            Arc::new(|| Box::new(Courier { tag: "k2" }) as Box<dyn NativeBlock>),
        );
        let runtime = Runtime::new(config);
        let def = AssemblyDef::from_str(
            r#"{"assembly": "bridge",
                "blocks": {"k1": "builtin:courier1", "k2": "builtin:courier2",
                           "a": "depot.yaml", "b": "depot.yaml"},
                "public": "k1",
                "wiring": ["k1:/a -> a", "k1:/b -> b",
                           "k2:/a -> a", "k2:/b -> b"]}"#,
        )
        .unwrap();
        let assembly = runtime
            .instantiate(&def, HashMap::new(), dir.path())
            .unwrap();
        for name in ["k1", "k2"] {
            tokio::time::timeout(
                Duration::from_secs(10),
                assembly.cell(name).unwrap().wait_terminal(),
            )
            .await
            .unwrap_or_else(|_| panic!("{name} did not finish"));
        }
        let timeline = timeline_of(&session).await;
        let ledger = assembly.read_block("b", path!("")).await.unwrap();
        let counter = assembly.read_block("a", path!("counter")).await.unwrap();
        assembly.shutdown(Duration::from_secs(2)).await;
        (timeline, ledger, counter)
    }

    let (timeline_a, ledger_a, counter_a) = run(42).await;
    let (timeline_b, ledger_b, counter_b) = run(42).await;
    assert_eq!(timeline_a, timeline_b, "same seed, same tree-wide run");
    assert_eq!(ledger_a, ledger_b, "same seed, same ferried values");
    assert_eq!(counter_a, counter_b);
    // Both nested assemblies' blocks share the one seeded timeline,
    // each under its own tree-scoped identity.
    for key in ["bridge/a/kv", "bridge/b/kv", "bridge/k1", "bridge/k2"] {
        assert!(
            timeline_a.iter().any(|(block, _, _)| block == key),
            "missing {key} in {timeline_a:?}"
        );
    }
    let (timeline_c, _, _) = run(7).await;
    assert_ne!(timeline_a, timeline_c, "a different seed, another schedule");
}

/// Nested assemblies whose imports the parent binds — to each other (a
/// cycle) and to the parent's own import — run as one seeded tree: every
/// block's transcript and the session timeline are a function of the seed.
///
/// Each `relay` holds a kv (its public block) and a courier that
/// read-modify-writes its peer relay's counter through the `peer` import,
/// logs what it saw into its own kv, and finally reports through the
/// `done` import, which the parent passes through from the host.
#[tokio::test(flavor = "multi_thread")]
async fn simulation_pins_nested_assemblies_with_bound_imports() {
    struct Courier;
    impl NativeBlock for Courier {
        fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
            let id = match ns.read(&path!("iso/self/id"))? {
                Some(record) => match record.as_value() {
                    Some(Value::String(id)) => id.clone(),
                    _ => String::new(),
                },
                None => String::new(),
            };
            let tag: String = id
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect();
            for i in 0..4 {
                let seen = rmw(ns, &path!("peer/counter"))?;
                let log = structfs_core_store::Path::parse(&format!("mine/seen_{i}")).unwrap();
                ns.write(&log, Record::parsed(Value::Integer(seen)))?;
            }
            let done = structfs_core_store::Path::parse(&format!("done/{tag}")).unwrap();
            ns.write(&done, Record::parsed(Value::Bool(true)))?;
            Ok(())
        }
    }

    type Transcripts = std::collections::BTreeMap<String, Vec<Value>>;

    async fn run(seed: u64) -> (Timeline, Transcripts, Option<Value>, Option<Value>) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("relay.yaml"),
            r#"{"assembly": "relay",
                "blocks": {"kv": "builtin:kv", "courier": "builtin:courier"},
                "public": "kv",
                "imports": {"peer": "the other relay", "done": "where couriers report"},
                "wiring": ["courier:/mine -> kv", "courier:/peer -> $peer",
                           "courier:/done -> $done"]}"#,
        )
        .unwrap();
        let session = session_store();
        let (transcripts, provider) = shared_transcripts();
        let mut config = config()
            .with_determinism(Determinism::Simulation { seed })
            .with_session_log(session.clone())
            .with_transcripts(TranscriptMode::Record(provider));
        register_builtins(&mut config);
        let runtime = runtime_with(
            config,
            "courier",
            Arc::new(|| Box::new(Courier) as Box<dyn NativeBlock>),
        );
        let def = AssemblyDef::from_str(
            r#"{"assembly": "loop",
                "blocks": {"a": "relay.yaml", "b": "relay.yaml"},
                "public": "a", "imports": {"done": "the host's ledger"},
                "wiring": ["a:/peer -> b", "b:/peer -> a",
                           "a:/done -> $done", "b:/done -> $done"]}"#,
        )
        .unwrap();
        let imports = HashMap::from([(
            "done".to_string(),
            host_store(structfs_core_store::MemoryStore::new()),
        )]);
        let assembly = runtime.instantiate(&def, imports, dir.path()).unwrap();
        // Both couriers are inside the nested assemblies, out of the
        // host's reach: wait for both reports to reach the timeline.
        let timeline = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let timeline = timeline_of(&session).await;
                let reports = timeline
                    .iter()
                    .filter(|(_, op, path)| op == "write" && path.starts_with("done/"))
                    .count();
                if reports == 2 {
                    return timeline;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the couriers did not finish");
        // Snapshot every transcript before any host-driven read.
        let stores: Vec<(String, HostStore)> = transcripts
            .lock()
            .unwrap()
            .iter()
            .map(|(key, store)| (key.clone(), store.clone()))
            .collect();
        let mut logs = Transcripts::new();
        for (key, store) in stores {
            let log = featherweight_runtime::transcript::read_log(&store)
                .await
                .unwrap();
            logs.insert(key, log);
        }
        let counter_a = assembly.read_block("a", path!("counter")).await.unwrap();
        let counter_b = assembly.read_block("b", path!("counter")).await.unwrap();
        assembly.shutdown(Duration::from_secs(2)).await;
        (timeline, logs, counter_a, counter_b)
    }

    let (timeline_a, transcripts_a, a_1, b_1) = run(42).await;
    let (timeline_b, transcripts_b, a_2, b_2) = run(42).await;
    assert_eq!(timeline_a, timeline_b, "same seed, same tree-wide run");
    assert_eq!(transcripts_a, transcripts_b, "same seed, same transcripts");
    assert_eq!((a_1, b_1), (a_2, b_2));
    let (timeline_c, _, _, _) = run(7).await;
    assert_ne!(timeline_a, timeline_c, "a different seed, another schedule");
    // Every block of both nested relays is on the one timeline and has a
    // transcript, under its tree-scoped key.
    for key in ["loop/a/courier", "loop/a/kv", "loop/b/courier", "loop/b/kv"] {
        assert!(
            timeline_a.iter().any(|(block, _, _)| block == key),
            "missing {key} in {timeline_a:?}"
        );
        assert!(
            transcripts_a.get(key).is_some_and(|log| !log.is_empty()),
            "no transcript for {key}: {:?}",
            transcripts_a.keys()
        );
    }
}

// === Seed sweep × wasm: the Antithesis rig on real guests ===

/// A racy core-binding (spec 11) guest in wat: append the id `mark`
/// (one char) to whatever is wired at `out`, four times. Every write
/// crosses the boundary through the block's namespace, so under
/// simulation each is a seeded interleaving point; two of these racing
/// on one shared log produce a schedule-dependent order.
fn racer_wat(mark: char) -> String {
    // Memory: 1024 ret scratch, 1040 "out/append" (10), 1056 the
    // quoted id (3: " mark "), 1088 the manifest (36).
    format!(
        r#"(module
          (import "structfs" "write"
            (func $write (param i32 i32 i32 i32 i32) (result i32)))
          (memory (export "memory") 1)
          (global $bump (mut i32) (i32.const 4096))
          (func (export "block_alloc") (param $len i32) (result i32)
            (local $ptr i32)
            (local.set $ptr (global.get $bump))
            (global.set $bump (i32.and (i32.add (i32.add (global.get $bump) (local.get $len))
                                                (i32.const 7)) (i32.const -8)))
            (local.get $ptr))
          (data (i32.const 1040) "out/append")
          (data (i32.const 1056) "\22{mark}\22")
          (data (i32.const 1088) "{{\22serialization\22:\22application/json\22}}")
          (func (export "manifest") (param $ret i32) (result i32)
            (i32.store (local.get $ret) (i32.const 1088))
            (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 36))
            (i32.const 0))
          (func (export "run") (result i32)
            (local $i i32)
            (block $done
              (loop $go
                (br_if $done (i32.ge_u (local.get $i) (i32.const 4)))
                (drop (call $write (i32.const 1040) (i32.const 10)
                       (i32.const 1056) (i32.const 3) (i32.const 1024)))
                (local.set $i (i32.add (local.get $i) (i32.const 1)))
                (br $go)))
            (i32.const 0)))"#
    )
}

/// One simulated run of two racing wasm racers on a shared log; returns
/// the final append order (e.g. "AABBABAB...") and the session timeline.
async fn wasm_race(seed: u64) -> (String, Timeline) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.wasm"), racer_wat('A')).unwrap();
    std::fs::write(dir.path().join("b.wasm"), racer_wat('B')).unwrap();

    let session = session_store();
    let runtime = Runtime::new(
        config()
            .with_determinism(Determinism::Simulation { seed })
            .with_session_log(session.clone()),
    );
    let shared = host_store(LogStore::open(MemoryAppendBacking::new()).unwrap());
    let def = AssemblyDef::from_str(
        r#"{"assembly": "race",
            "blocks": {"a": "a.wasm", "b": "b.wasm"},
            "public": "a",
            "imports": {"log": "the contended append log"},
            "wiring": ["a:/out -> $log", "b:/out -> $log"]}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(
            &def,
            HashMap::from([(String::from("log"), shared.clone())]),
            dir.path(),
        )
        .unwrap();
    for name in ["a", "b"] {
        tokio::time::timeout(
            Duration::from_secs(20),
            assembly.cell(name).unwrap().wait_terminal(),
        )
        .await
        .unwrap_or_else(|_| panic!("racer {name} did not finish under seed {seed}"));
    }
    let timeline = timeline_of(&session).await;
    let order = featherweight_runtime::transcript::read_log(&shared)
        .await
        .unwrap()
        .iter()
        .filter_map(|v| match v {
            Value::String(s) => s.chars().next(),
            _ => None,
        })
        .collect::<String>();
    assembly.shutdown(Duration::from_secs(2)).await;
    (order, timeline)
}

/// The Antithesis rig on real wasm guests: across a sweep of seeds,
/// every seed is individually reproducible (same order, same timeline
/// on a re-run), and the sweep as a whole explores more than one
/// schedule — the two properties that make seed iteration a race hunt.
#[tokio::test(flavor = "multi_thread")]
async fn seed_sweep_over_wasm_racers_is_reproducible_and_diverse() {
    let mut orders = std::collections::BTreeSet::new();
    for seed in 0..16u64 {
        let (order, timeline) = wasm_race(seed).await;
        // Every append landed: eight writes, four per racer.
        assert_eq!(order.len(), 8, "seed {seed}: {order}");
        assert_eq!(order.chars().filter(|&c| c == 'A').count(), 4, "{order}");

        // Reproducible: the same seed replays the same run, order and
        // whole-assembly timeline alike.
        let (order2, timeline2) = wasm_race(seed).await;
        assert_eq!(order, order2, "seed {seed} not reproducible");
        assert_eq!(timeline, timeline2, "seed {seed} timeline not reproducible");

        orders.insert(order);
    }
    // The sweep explored the schedule space: a scheduler that ignored
    // the seed, or ran blocks to completion in turn, would yield one
    // order for all sixteen. Several distinct orders proves otherwise.
    assert!(
        orders.len() > 3,
        "the seed sweep explored only {} distinct interleavings: {orders:?}",
        orders.len()
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "diagnostic: prints the sweep's interleaving diversity"]
async fn seed_sweep_diversity_report() {
    let mut orders = std::collections::BTreeSet::new();
    for seed in 0..16u64 {
        orders.insert(wasm_race(seed).await.0);
    }
    eprintln!("distinct interleavings across 16 seeds: {}", orders.len());
    for o in &orders {
        eprintln!("  {o}");
    }
}

// === Simulation × binding adapters ===

/// A binding adapter's driver whose guest makes synchronous namespace
/// calls — the shape of the component adapter — running them on a
/// blocking worker through `featherweight_runtime::blocking`.
struct BlockingAdapter {
    seen: Seen,
}

impl featherweight_runtime::WasmBlockDriver for BlockingAdapter {
    fn execute(
        self: Arc<Self>,
        context: featherweight_runtime::DriverContext,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = featherweight_runtime::Result<i32>> + Send>,
    > {
        Box::pin(async move {
            let mut ns = context.namespace;
            let seen = self.seen.clone();
            featherweight_runtime::blocking(move || {
                // Calls into a peer block: each parks through the turnstile.
                for i in 0..3i64 {
                    ns.write(&path!("peer/n"), Record::parsed(Value::Integer(i)))
                        .map_err(featherweight_runtime::RuntimeError::Store)?;
                    let back = ns
                        .read(&path!("peer/n"))
                        .map_err(featherweight_runtime::RuntimeError::Store)?;
                    seen.lock()
                        .unwrap()
                        .push(format!("{:?}", back.and_then(|r| r.as_value().cloned())));
                }
                Ok(0)
            })
            .await
            .map_err(|e| featherweight_runtime::RuntimeError::Assembly(e.to_string()))?
        })
    }

    fn manifest(&self) -> featherweight_runtime::Result<Vec<u8>> {
        Ok(br#"{"serialization":"application/json"}"#.to_vec())
    }
}

/// Adapters block through `featherweight_runtime::blocking`: the block's
/// identity rides to the blocking worker, so under simulation its calls
/// to a peer release the turn and the peer gets to answer. (A plain
/// `spawn_blocking` would hold the turn and time out.)
#[tokio::test(flavor = "multi_thread")]
async fn a_blocking_adapter_calls_its_peers_under_simulation() {
    for seed in [1, 2, 3] {
        let seen: Seen = Arc::default();
        let mut config = config()
            .with_determinism(Determinism::Simulation { seed })
            // A held turn would surface as this deadline, not a hang.
            .with_timeout(Duration::from_secs(3));
        register_builtins(&mut config);
        config.register_artifact(
            "adapter:caller",
            Arc::new(BlockingAdapter { seen: seen.clone() }),
        );
        let runtime = Runtime::new(config);
        let def = AssemblyDef::from_str(
            r#"{"assembly": "adapted",
                "blocks": {"caller": "adapter:caller", "kv": "builtin:kv"},
                "public": "caller",
                "wiring": ["caller:/peer -> kv"]}"#,
        )
        .unwrap();
        let assembly = runtime
            .instantiate(&def, HashMap::new(), &std::env::temp_dir())
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), assembly.wait_public_terminal())
            .await
            .expect("the adapter's block finished");
        let cell = assembly.public_cell();
        assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
        assert_eq!(
            seen.lock().unwrap().clone(),
            vec!["Some(Integer(0))", "Some(Integer(1))", "Some(Integer(2))"]
        );
        assert!(assembly.shutdown(Duration::from_secs(2)).await.complete());
    }
}

/// A driver whose task panics mid-run: the block must still leave the
/// schedule, or the turn it held would wedge every other block.
struct PanickingDriver;

impl featherweight_runtime::WasmBlockDriver for PanickingDriver {
    fn execute(
        self: Arc<Self>,
        context: featherweight_runtime::DriverContext,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = featherweight_runtime::Result<i32>> + Send>,
    > {
        Box::pin(async move {
            let mut ns = context.namespace;
            // One boundary operation first: the panic lands while this
            // block holds the turn it was just granted back.
            let _ =
                structfs_core_store::AsyncReader::read_async(&mut ns, &path!("iso/self/id")).await;
            panic!("the driver panicked while holding the turn");
        })
    }

    fn manifest(&self) -> featherweight_runtime::Result<Vec<u8>> {
        Ok(br#"{"serialization":"application/json"}"#.to_vec())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_panicking_driver_leaves_the_simulated_schedule() {
    struct Worker {
        seen: Seen,
    }
    impl NativeBlock for Worker {
        fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
            for _ in 0..5 {
                let uuid = ns.read(&path!("iso/random/uuid"))?;
                self.seen
                    .lock()
                    .unwrap()
                    .push(format!("{:?}", uuid.and_then(|r| r.as_value().cloned())));
            }
            Ok(())
        }
    }
    for seed in 0..6u64 {
        let seen: Seen = Arc::default();
        let captured = seen.clone();
        let mut config = config().with_determinism(Determinism::Simulation { seed });
        config.register_artifact("adapter:panics", Arc::new(PanickingDriver));
        config.register_builtin(
            "worker",
            Arc::new(move || {
                Box::new(Worker {
                    seen: captured.clone(),
                }) as Box<dyn NativeBlock>
            }),
        );
        let runtime = Runtime::new(config);
        // Isolate: the panic fails its own block without stopping the
        // worker — which then needs the schedule to keep moving.
        let def = AssemblyDef::from_str(
            r#"{"assembly": "panicky",
                "blocks": {"bad": "adapter:panics", "worker": "builtin:worker"},
                "public": "worker",
                "failure": {"bad": "isolate"}}"#,
        )
        .unwrap();
        let assembly = runtime
            .instantiate(&def, HashMap::new(), &std::env::temp_dir())
            .unwrap();
        for name in ["bad", "worker"] {
            tokio::time::timeout(
                Duration::from_secs(10),
                assembly.cell(name).unwrap().wait_terminal(),
            )
            .await
            .unwrap_or_else(|_| panic!("seed {seed}: {name} wedged behind the panicked block"));
        }
        assert_eq!(
            assembly.cell("bad").unwrap().state(),
            BlockState::Failed,
            "seed {seed}"
        );
        assert_eq!(
            assembly.cell("worker").unwrap().state(),
            BlockState::Stopped,
            "seed {seed}"
        );
        assert_eq!(seen.lock().unwrap().len(), 5, "seed {seed}");
        assert!(
            assembly.shutdown(Duration::from_secs(2)).await.complete(),
            "seed {seed}: shutdown left work behind"
        );
    }
}

/// A guest declaring `application/json` that reads `at` once. It exits
/// with the negated status the read returned (100 for absent) and, on
/// failure, writes the failure payload to `iso/self/interface` (a codec
/// diagnostic envelope is JSON; plain text fails to decode and is
/// dropped). Memory: 1024 ret scratch, 1040 the write's ret, 1088 the
/// manifest (36), 1136 "iso/self/interface" (18), 1200 `at`.
fn json_reader_wat(at: &str) -> String {
    format!(
        r#"(module
          (import "structfs" "read"
            (func $read (param i32 i32 i32) (result i32)))
          (import "structfs" "write"
            (func $write (param i32 i32 i32 i32 i32) (result i32)))
          (memory (export "memory") 1)
          (global $bump (mut i32) (i32.const 4096))
          (func (export "block_alloc") (param $len i32) (result i32)
            (local $ptr i32)
            (local.set $ptr (global.get $bump))
            (global.set $bump (i32.and (i32.add (i32.add (global.get $bump) (local.get $len))
                                                (i32.const 7)) (i32.const -8)))
            (local.get $ptr))
          (data (i32.const 1088) "{{\22serialization\22:\22application/json\22}}")
          (data (i32.const 1136) "iso/self/interface")
          (data (i32.const 1200) "{at}")
          (func (export "manifest") (param $ret i32) (result i32)
            (i32.store (local.get $ret) (i32.const 1088))
            (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 36))
            (i32.const 0))
          (func (export "run") (result i32)
            (local $status i32)
            (local.set $status
              (call $read (i32.const 1200) (i32.const {len}) (i32.const 1024)))
            (if (i32.eq (local.get $status) (i32.const 1))
              (then (return (i32.const 100))))
            (if (i32.lt_s (local.get $status) (i32.const 0))
              (then
                (drop (call $write (i32.const 1136) (i32.const 18)
                  (i32.load (i32.const 1024)) (i32.load (i32.const 1028))
                  (i32.const 1040)))))
            (i32.sub (i32.const 0) (local.get $status))))"#,
        len = at.len()
    )
}

/// Run [`json_reader_wat`] on `at` as `json/reader` under `mode`.
async fn run_json_reader(at: &str, mode: TranscriptMode) -> BlockView {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("reader.wasm"), json_reader_wat(at)).unwrap();
    let runtime = Runtime::new(config().with_transcripts(mode));
    let def = AssemblyDef::from_str(
        r#"{"assembly": "json", "blocks": {"reader": "reader.wasm"}, "public": "reader"}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), dir.path())
        .unwrap();
    assembly.wait_public_terminal().await;
    assembly.shutdown(Duration::from_secs(2)).await;
    assembly.public_cell()
}

/// [`run_json_reader`] on `at`, recorded; the block and the transcript's
/// line for the read of `at`, and the provider holding the transcript.
async fn record_json_reader(at: &str) -> (BlockView, Value, Arc<TranscriptProvider>) {
    let (_transcripts, provider) = shared_transcripts();
    let cell = run_json_reader(at, TranscriptMode::Record(provider.clone())).await;
    let line = featherweight_runtime::transcript::read_log(&provider("json/reader").unwrap())
        .await
        .unwrap()
        .into_iter()
        .find(|line| line.get(&path!("path")) == Some(&Value::from(at)))
        .expect("the read is transcribed");
    (cell, line, provider)
}

/// Spec 04: an `iso/` path whose section the runtime does not serve is
/// refused at routing — `no_route`, status -1 — never answered absent, so
/// a guest probing `iso/net/events` cannot mistake "unserved" for
/// "nothing yet". The transcript records the refusal.
#[tokio::test(flavor = "multi_thread")]
async fn an_unserved_iso_section_is_refused_not_absent() {
    let (cell, read, _provider) = record_json_reader("iso/net/events").await;
    assert_eq!(cell.exit_code(), 1, "{:?}", cell.last_error());
    assert_eq!(
        read.get(&path!("answer/failed/kind")),
        Some(&Value::from("no_route")),
        "{read:?}"
    );
    assert_eq!(
        read.get(&path!("answer/failed/path")),
        Some(&Value::from("iso/net/events"))
    );
}

/// Spec 04: `iso/random/bytes/{n}` answers a byte string, which plain JSON
/// cannot carry, so a block declaring `application/json` gets a codec
/// error (`unsupported_value`, status -9) — raised by the binding as it
/// encodes the answer in the block's format. The transcript records the
/// surface's answer, before that encoding (`found`, the bytes), and a
/// replay of it fails the guest's read the same way.
#[tokio::test(flavor = "multi_thread")]
async fn a_json_block_reading_random_bytes_gets_a_codec_error() {
    let at = "iso/random/bytes/32";
    let (cell, read, provider) = record_json_reader(at).await;
    assert_eq!(cell.exit_code(), 9, "{:?}", cell.last_error());
    let diagnostic = cell.interface().expect("the codec diagnostic envelope");
    assert_eq!(
        diagnostic.get(&path!("codec/kind")),
        Some(&Value::from("unsupported_value")),
        "{diagnostic:?}"
    );
    assert!(
        read.get(&path!("answer/found")).is_some(),
        "the surface's answer is transcribed: {read:?}"
    );
    // Replayed, the guest sees the same status (its interface write is
    // answered from the transcript, not applied).
    let replayed = run_json_reader(at, TranscriptMode::Replay(provider)).await;
    assert_eq!(replayed.exit_code(), 9, "{:?}", replayed.last_error());
}
