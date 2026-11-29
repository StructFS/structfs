//! Determinism classes are load-bearing (spec 12): a wired store declares
//! each path's `class` in its meta lens, and the transcript obeys it — an
//! `observation` stays off the transcript and is served live even under
//! replay, an `effect` write keeps its payload only when asked to, and an
//! `input` (or a path that declares nothing) is recorded whole.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use featherweight_runtime::{
    async_host_store, host_store, AssemblyDef, BlockState, BlockView, HostStore, Namespace,
    NativeBlock, Runtime, RuntimeConfig, SessionEntry, TranscriptEntry, TranscriptMode,
    TranscriptProvider,
};
use structfs_core_store::{
    path, DetachedFuture, DetachedReader, DetachedWriter, Error, Path, Reader, Record, Value,
    Writer,
};
use structfs_json_store::{LogStore, MemoryAppendBacking};

/// What the probe store saw: every meta path read, and how often its
/// observation path was read.
#[derive(Default)]
struct Probed {
    meta_reads: Mutex<Vec<String>>,
    looks: AtomicU64,
}

/// A store whose meta lens declares classes: `debug` is an observation (a
/// counter of looks), `send` and `conns/{id}/note` are effects (the latter
/// naming its template, so one descriptor serves every id), `value` is an
/// input, and `plain` declares nothing.
struct Probe(Arc<Probed>);

fn descriptor(class: &str, template: Option<&str>) -> Value {
    let mut map = BTreeMap::from([("class".to_string(), Value::from(class))]);
    if let Some(template) = template {
        map.insert("template".to_string(), Value::from(template));
    }
    Value::Map(map)
}

impl DetachedReader for Probe {
    fn read_detached(&mut self, from: &Path) -> DetachedFuture<Option<Record>> {
        let parts: Vec<&str> = from.iter().collect();
        let found = match parts.as_slice() {
            ["meta", rest @ ..] => {
                self.0.meta_reads.lock().unwrap().push(rest.join("/"));
                match rest {
                    [] => Some(Value::Map(BTreeMap::from([(
                        "debug".to_string(),
                        descriptor("observation", None),
                    )]))),
                    ["debug"] => Some(descriptor("observation", None)),
                    ["send"] => Some(descriptor("effect", Some("send"))),
                    ["conns", _, "note"] => Some(descriptor("effect", Some("conns/{id}/note"))),
                    ["value"] => Some(descriptor("input", Some("value"))),
                    _ => None,
                }
            }
            ["debug"] => Some(Value::from(
                self.0.looks.fetch_add(1, Ordering::SeqCst) as i64
            )),
            ["value"] => Some(Value::from("world")),
            ["plain"] => Some(Value::from("plain")),
            _ => None,
        };
        Box::pin(async move { Ok(found.map(Record::parsed)) })
    }
}

impl DetachedWriter for Probe {
    fn write_detached(&mut self, to: &Path, _: Record) -> DetachedFuture<Path> {
        let to = to.clone();
        Box::pin(async move { Ok(to) })
    }
}

type Seen = Arc<Mutex<Vec<String>>>;

/// Looks (the observation), sends effects, reads an input and a plain
/// path, writes stdout, and notes what it saw — except the looks' answers,
/// which an observation's invisibility leaves out of the computation.
struct Prober {
    seen: Seen,
}

impl NativeBlock for Prober {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        let note = |line: String| self.seen.lock().unwrap().push(line);
        let looked = ns.read(&path!("services/probe/debug"));
        note(format!("looked: {}", looked.is_ok()));
        for (to, data) in [
            ("services/probe/send", Value::from("payload")),
            ("services/probe/conns/1/note", Value::Bytes(vec![1, 2, 3])),
            ("services/probe/conns/2/note", Value::Bytes(vec![4, 5])),
            ("services/probe/plain", Value::from("kept? no")),
            ("iso/stdio/stdout", Value::from("hi")),
        ] {
            let at = ns.write(&Path::parse(to).unwrap(), Record::parsed(data))?;
            note(format!("wrote {at}"));
        }
        ns.write(&path!("services/probe/debug"), Record::parsed(Value::Null))?;
        for at in ["services/probe/value", "services/probe/plain"] {
            let value = ns.read(&Path::parse(at).unwrap())?;
            note(format!(
                "{at}: {:?}",
                value.and_then(|r| r.as_value().cloned())
            ));
        }
        Ok(())
    }
}

fn runtime(seen: &Seen, mode: TranscriptMode, payloads: bool, session: &HostStore) -> Runtime {
    let mut config = RuntimeConfig::new(tokio::runtime::Handle::current())
        .with_transcripts(mode)
        .with_effect_payloads(payloads)
        .with_session_log(session.clone());
    let seen = seen.clone();
    config.register_builtin(
        "prober",
        Arc::new(move || Box::new(Prober { seen: seen.clone() }) as Box<dyn NativeBlock>),
    );
    Runtime::new(config)
}

const WIRED: &str = r#"{
    "assembly": "classes",
    "blocks": {"prober": "builtin:prober"},
    "public": "prober",
    "imports": {"probe": "a store that declares classes"},
    "wiring": ["prober:/services/probe -> $probe"]
}"#;

const UNWIRED: &str = r#"{
    "assembly": "classes",
    "blocks": {"prober": "builtin:prober"},
    "public": "prober"
}"#;

async fn run(runtime: &Runtime, def: &str, imports: HashMap<String, HostStore>) -> BlockView {
    let def = AssemblyDef::from_str(def).unwrap();
    let assembly = runtime
        .instantiate(&def, imports, &std::env::temp_dir())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), assembly.wait_public_terminal())
        .await
        .expect("the prober finished");
    assembly.shutdown(Duration::from_secs(2)).await;
    assembly.public_cell()
}

fn memory_log() -> HostStore {
    host_store(LogStore::open(MemoryAppendBacking::new()).unwrap())
}

fn transcripts() -> (Arc<TranscriptProvider>, HostStore) {
    let log = memory_log();
    let store = log.clone();
    (Arc::new(move |_: &str| Ok(store.clone())), log)
}

async fn entries(log: &HostStore) -> Vec<TranscriptEntry> {
    featherweight_runtime::transcript::read_log(log)
        .await
        .unwrap()
        .into_iter()
        .map(|item| structfs_serde_store::from_value(item).unwrap())
        .collect()
}

async fn sessions(log: &HostStore) -> Vec<SessionEntry> {
    featherweight_runtime::transcript::read_log(log)
        .await
        .unwrap()
        .into_iter()
        .map(|item| structfs_serde_store::from_value(item).unwrap())
        .collect()
}

fn probe() -> (HashMap<String, HostStore>, Arc<Probed>) {
    let probed = Arc::new(Probed::default());
    (
        HashMap::from([("probe".to_string(), async_host_store(Probe(probed.clone())))]),
        probed,
    )
}

fn payload_of(entries: &[TranscriptEntry], at: &str) -> Option<Value> {
    entries
        .iter()
        .find(|entry| entry.path.to_string() == at)
        .unwrap_or_else(|| panic!("{at} is recorded"))
        .payload
        .as_ref()
        .and_then(|payload| payload.as_value().cloned())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_transcript_records_by_each_paths_declared_class() {
    let (provider, log) = transcripts();
    let session = memory_log();
    let recorded: Seen = Arc::default();
    let (imports, probed) = probe();
    let cell = run(
        &runtime(
            &recorded,
            TranscriptMode::Record(provider.clone()),
            true,
            &session,
        ),
        WIRED,
        imports,
    )
    .await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    let recorded = recorded.lock().unwrap().clone();
    assert_eq!(recorded[0], "looked: true");
    assert_eq!(probed.looks.load(Ordering::SeqCst), 1);

    let entries = entries(&log).await;
    let paths: Vec<String> = entries.iter().map(|e| e.path.to_string()).collect();
    // The observation's read and write are on no transcript.
    assert!(!paths.iter().any(|p| p.ends_with("debug")), "{paths:?}");
    assert_eq!(paths.len(), 7, "{paths:?}");
    // Effects keep their payloads (asked for), digests always.
    assert_eq!(
        payload_of(&entries, "services/probe/send"),
        Some(Value::from("payload"))
    );
    assert_eq!(
        payload_of(&entries, "services/probe/conns/2/note"),
        Some(Value::Bytes(vec![4, 5]))
    );
    assert_eq!(
        payload_of(&entries, "iso/stdio/stdout"),
        Some(Value::from("hi"))
    );
    // A path that declares no class is recorded as before: digest only.
    assert_eq!(payload_of(&entries, "services/probe/plain"), None);
    assert!(entries
        .iter()
        .filter(|e| e.op == "write")
        .all(|e| e.wrote.is_some()));
    // One probe of the mount's lens; a template-named descriptor serves
    // every id, so `conns/2/note` needed no read of its own.
    let meta_reads = probed.meta_reads.lock().unwrap().clone();
    assert_eq!(meta_reads.iter().filter(|p| p.is_empty()).count(), 1);
    assert!(meta_reads.contains(&"conns/1/note".to_string()));
    assert!(
        !meta_reads.contains(&"conns/2/note".to_string()),
        "{meta_reads:?}"
    );
    // The session log keeps the observations on the timeline, flagged, and
    // linked to no transcript entry.
    let timeline = sessions(&session).await;
    let observed: Vec<&SessionEntry> = timeline.iter().filter(|e| e.observation).collect();
    assert_eq!(observed.len(), 2);
    assert!(observed.iter().all(|e| e.entry.is_none()));
    let horizon = SessionEntry::cursors_at(&timeline, timeline.len() as u64 - 1).unwrap();
    assert_eq!(horizon.get("classes/prober"), Some(&(entries.len() as u64)));

    // Replay with the store mounted: the observation is served live (the
    // store counts the looks), everything else from the transcript.
    let replayed: Seen = Arc::default();
    let (imports, probed) = probe();
    let cell = run(
        &runtime(
            &replayed,
            TranscriptMode::Replay(provider.clone()),
            false,
            &memory_log(),
        ),
        WIRED,
        imports,
    )
    .await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    assert_eq!(*replayed.lock().unwrap(), recorded);
    assert_eq!(probed.looks.load(Ordering::SeqCst), 1);

    // Replay with nothing mounted: no lens declares the observation, so
    // it is answered from the transcript, which holds no entry for it — a
    // divergence, loudly.
    let unwired: Seen = Arc::default();
    let cell = run(
        &runtime(
            &unwired,
            TranscriptMode::Replay(provider),
            false,
            &memory_log(),
        ),
        UNWIRED,
        HashMap::new(),
    )
    .await;
    assert_eq!(cell.state(), BlockState::Failed);
    let error = cell.last_error().unwrap_or_default();
    assert!(error.contains("diverged"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn effect_payloads_stay_off_the_transcript_by_default() {
    let (provider, log) = transcripts();
    let seen: Seen = Arc::default();
    let (imports, _) = probe();
    let cell = run(
        &runtime(
            &seen,
            TranscriptMode::Record(provider),
            false,
            &memory_log(),
        ),
        WIRED,
        imports,
    )
    .await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    let entries = entries(&log).await;
    assert!(entries.iter().all(|e| e.payload.is_none()));
    assert!(entries
        .iter()
        .filter(|e| e.op == "write")
        .all(|e| e.wrote.is_some()));
}

/// Without transcripts nothing is classified: no lens is read at all.
#[tokio::test(flavor = "multi_thread")]
async fn an_untranscribed_run_reads_no_meta() {
    let seen: Seen = Arc::default();
    let (imports, probed) = probe();
    let cell = run(
        &runtime(&seen, TranscriptMode::Off, false, &memory_log()),
        WIRED,
        imports,
    )
    .await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    assert!(probed.meta_reads.lock().unwrap().is_empty());
}
