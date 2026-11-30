//! Determinism classes are load-bearing (spec 12): a wired store the host
//! opted in (`HostStore::with_meta_lens`) declares each path's `class` in
//! its meta lens, and the transcript obeys it — an `observation` stays off
//! the transcript and is served live even under replay, an `effect` write
//! keeps its payload only when asked to, and an `input` (or a path that
//! declares nothing, or a store not opted in) is recorded whole. Classes
//! are pinned in the transcript as they are learned, and a replay uses
//! those pins alone.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use featherweight_runtime::transcript::is_class_record;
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
/// observation path was read. `drift` makes its lens declare different
/// classes (as a store might between a recording and its replay).
#[derive(Default)]
struct Probed {
    meta_reads: Mutex<Vec<String>>,
    looks: AtomicU64,
    drift: AtomicBool,
}

/// A store whose meta lens declares classes: `debug` is an observation (a
/// counter of looks), `send` and `conns/{id}/note` are effects (the latter
/// naming its template, so one descriptor serves every id), `value` is an
/// input, `conns/{id}/ready` is watchable, and `plain` declares nothing.
struct Probe(Arc<Probed>);

fn descriptor(class: &str, template: Option<&str>) -> Value {
    let mut map = BTreeMap::from([("class".to_string(), Value::from(class))]);
    if let Some(template) = template {
        map.insert("template".to_string(), Value::from(template));
    }
    Value::Map(map)
}

impl Probe {
    fn meta(&self, rest: &[&str]) -> Option<Value> {
        let drift = self.0.drift.load(Ordering::SeqCst);
        match rest {
            [] => Some(Value::Map(BTreeMap::from([(
                "debug".to_string(),
                descriptor("observation", None),
            )]))),
            ["debug"] if drift => Some(descriptor("input", None)),
            ["debug"] => Some(descriptor("observation", None)),
            ["send"] if drift => Some(descriptor("observation", None)),
            ["send"] => Some(descriptor("effect", Some("send"))),
            ["conns", _, "note"] => Some(descriptor("effect", Some("conns/{id}/note"))),
            ["conns", _, "ready"] => Some(Value::Map(BTreeMap::from([
                ("blocking".to_string(), Value::Bool(true)),
                ("consuming".to_string(), Value::Bool(false)),
                ("class".to_string(), Value::from("input")),
                ("template".to_string(), Value::from("conns/{id}/ready")),
            ]))),
            ["value"] => Some(descriptor("input", Some("value"))),
            // Overlaps `{name}/status` and disagrees with it, which breaks
            // the general template's promise: honoured only if learned
            // first.
            ["static", "status"] => Some(descriptor("input", Some("static/status"))),
            [_, "status"] => Some(descriptor("observation", Some("{name}/status"))),
            _ => None,
        }
    }
}

impl DetachedReader for Probe {
    fn read_detached(&mut self, from: &Path) -> DetachedFuture<Option<Record>> {
        let parts: Vec<&str> = from.iter().collect();
        let found = match parts.as_slice() {
            ["meta", rest @ ..] => {
                self.0.meta_reads.lock().unwrap().push(rest.join("/"));
                self.meta(rest)
            }
            ["debug"] => Some(Value::from(
                self.0.looks.fetch_add(1, Ordering::SeqCst) as i64
            )),
            ["value"] => Some(Value::from("world")),
            ["plain"] => Some(Value::from("plain")),
            ["conns", _, "ready"] => Some(Value::Bool(true)),
            [_, "status"] => Some(Value::from("status")),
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
/// path, writes stdout, looks at a store that was not opted in, and notes
/// what it saw — except the looks' answers, which an observation's
/// invisibility leaves out of the computation.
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
        for at in [
            "services/probe/value",
            "services/probe/plain",
            // Not opted in: its lens is never read, so this is recorded.
            "services/raw/debug",
        ] {
            let value = ns.read(&Path::parse(at).unwrap())?;
            note(format!(
                "{at}: {:?}",
                value.and_then(|r| r.as_value().cloned())
            ));
        }
        Ok(())
    }
}

/// Makes the Prober's first two operations and stops.
struct Short;

impl NativeBlock for Short {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        let _ = ns.read(&path!("services/probe/debug"));
        ns.write(
            &path!("services/probe/send"),
            Record::parsed(Value::from("payload")),
        )?;
        Ok(())
    }
}

/// Spawns a child granted the sub-tree `services/probe/conns` as its
/// `notes`, and waits for it.
struct Granter;

impl NativeBlock for Granter {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        let request = structfs_serde_store::json_to_value(serde_json::json!({
            "definition": {
                "assembly": "child",
                "blocks": {"child": "builtin:noter"},
                "public": "child",
                "imports": {"notes": "a slice of the spawner's probe"},
                "wiring": ["child:/notes -> $notes"]
            },
            "grants": {"notes": "services/probe/conns"}
        }))
        .unwrap();
        let handle = ns.write(&path!("iso/proc"), Record::parsed(request))?;
        ns.read(&handle.join(&path!("wait")))?;
        Ok(())
    }
}

/// Through its grant: writes an effect, and watches a readiness path.
struct Noter {
    seen: Seen,
}

impl NativeBlock for Noter {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        ns.write(
            &path!("notes/1/note"),
            Record::parsed(Value::from("granted")),
        )?;
        let watch = structfs_serde_store::json_to_value(serde_json::json!({
            "path": "notes/1/ready", "tag": "t"
        }))
        .unwrap();
        let armed = ns.write(&path!("iso/watches"), Record::parsed(watch));
        self.seen
            .lock()
            .unwrap()
            .push(format!("armed: {}", armed.is_ok()));
        if armed.is_ok() {
            let event = ns.read(&path!("iso/server/requests"))?;
            let op = event.and_then(|e| e.as_value()?.get(&path!("op")).cloned());
            self.seen.lock().unwrap().push(format!("event: {op:?}"));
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
        Arc::new({
            let seen = seen.clone();
            move || Box::new(Prober { seen: seen.clone() }) as Box<dyn NativeBlock>
        }),
    );
    config.register_builtin(
        "short",
        Arc::new(|| Box::new(Short) as Box<dyn NativeBlock>),
    );
    config.register_builtin(
        "granter",
        Arc::new(|| Box::new(Granter) as Box<dyn NativeBlock>),
    );
    config.register_builtin(
        "noter",
        Arc::new(move || Box::new(Noter { seen: seen.clone() }) as Box<dyn NativeBlock>),
    );
    Runtime::new(config)
}

fn assembly(block: &str, wired: bool) -> String {
    let artifact = match block {
        "granter" => r#"{"artifact": "builtin:granter", "spawn": true}"#.to_string(),
        other => format!("\"builtin:{other}\""),
    };
    let wiring = if wired {
        r#","imports": {"probe": "classes", "raw": "classes, not opted in"},
           "wiring": ["prober:/services/probe -> $probe", "prober:/services/raw -> $raw"]"#
    } else {
        ""
    };
    format!(
        r#"{{"assembly": "classes", "blocks": {{"prober": {artifact}}},
            "public": "prober"{wiring}}}"#
    )
}

async fn run(runtime: &Runtime, def: &str, imports: HashMap<String, HostStore>) -> BlockView {
    let def = AssemblyDef::from_str(def).unwrap();
    let assembly = runtime
        .instantiate(&def, imports, &std::env::temp_dir())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), assembly.wait_public_terminal())
        .await
        .expect("the block finished");
    assembly.shutdown(Duration::from_secs(2)).await;
    assembly.public_cell()
}

fn memory_log() -> HostStore {
    host_store(LogStore::open(MemoryAppendBacking::new()).unwrap())
}

/// One transcript store per key, shared across runs.
fn transcripts() -> (
    Arc<TranscriptProvider>,
    Arc<Mutex<HashMap<String, HostStore>>>,
) {
    let stores: Arc<Mutex<HashMap<String, HostStore>>> = Arc::default();
    let held = stores.clone();
    (
        Arc::new(move |key: &str| {
            Ok(held
                .lock()
                .unwrap()
                .entry(key.to_string())
                .or_insert_with(memory_log)
                .clone())
        }),
        stores,
    )
}

/// A transcript's lines, and its operation entries.
async fn lines(log: &HostStore) -> (Vec<Value>, Vec<TranscriptEntry>) {
    let lines = featherweight_runtime::transcript::read_log(log)
        .await
        .unwrap();
    let ops = lines
        .iter()
        .filter(|line| !is_class_record(line))
        .map(|line| structfs_serde_store::from_value(line.clone()).unwrap())
        .collect();
    (lines, ops)
}

async fn entries(log: &HostStore) -> Vec<TranscriptEntry> {
    lines(log).await.1
}

/// Each class record as `"<mount> <template>"`.
fn pinned(lines: &[Value]) -> Vec<String> {
    let text = |line: &Value, key: &str| match line.get(&Path::parse(key).unwrap()) {
        Some(Value::String(text)) => text.clone(),
        _ => String::new(),
    };
    lines
        .iter()
        .filter(|line| is_class_record(line))
        .map(|line| format!("{} {}", text(line, "path"), text(line, "template")))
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

/// The probe, opted in at `$probe`, and the same store not opted in at
/// `$raw`.
fn probe() -> (HashMap<String, HostStore>, Arc<Probed>, Arc<Probed>) {
    let probed = Arc::new(Probed::default());
    let raw = Arc::new(Probed::default());
    (
        HashMap::from([
            (
                "probe".to_string(),
                async_host_store(Probe(probed.clone())).with_meta_lens(),
            ),
            ("raw".to_string(), async_host_store(Probe(raw.clone()))),
        ]),
        probed,
        raw,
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
async fn the_transcript_records_by_each_paths_pinned_class() {
    let (provider, stores) = transcripts();
    let session = memory_log();
    let recorded: Seen = Arc::default();
    let (imports, probed, raw) = probe();
    let cell = run(
        &runtime(
            &recorded,
            TranscriptMode::Record(provider.clone()),
            true,
            &session,
        ),
        &assembly("prober", true),
        imports,
    )
    .await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    let recorded = recorded.lock().unwrap().clone();
    assert_eq!(recorded[0], "looked: true");
    assert_eq!(probed.looks.load(Ordering::SeqCst), 1);
    // The store that was not opted in was never asked for its meta, and its
    // `debug` read is on the transcript.
    assert!(raw.meta_reads.lock().unwrap().is_empty());
    assert_eq!(raw.looks.load(Ordering::SeqCst), 1);

    let log = stores.lock().unwrap()["classes/prober"].clone();
    let (all, ops) = lines(&log).await;
    let paths: Vec<String> = ops.iter().map(|e| e.path.to_string()).collect();
    // The observation's read and write are on no transcript.
    assert!(
        !paths.iter().any(|p| p == "services/probe/debug"),
        "{paths:?}"
    );
    assert!(paths.iter().any(|p| p == "services/raw/debug"), "{paths:?}");
    assert_eq!(paths.len(), 8, "{paths:?}");
    // Each learned descriptor is pinned once, ahead of the operation it
    // classified; neither mount is enclosed by another, so neither needs a
    // marker.
    assert_eq!(
        pinned(&all),
        [
            "services/probe debug",
            "services/probe send",
            "services/probe conns/{id}/note",
            "services/probe value",
        ]
    );
    // Session entries link the lines their operations occupy.
    let timeline = sessions(&session).await;
    for witnessed in timeline.iter().filter(|e| !e.observation) {
        let line = &all[witnessed.entry.expect("a recorded operation") as usize];
        assert!(!is_class_record(line));
        assert_eq!(
            line.get(&path!("path")),
            Some(&Value::from(witnessed.path.to_string())),
            "{witnessed:?}"
        );
    }
    // Effects keep their payloads (asked for), digests always.
    assert_eq!(
        payload_of(&ops, "services/probe/send"),
        Some(Value::from("payload"))
    );
    assert_eq!(
        payload_of(&ops, "services/probe/conns/2/note"),
        Some(Value::Bytes(vec![4, 5]))
    );
    assert_eq!(
        payload_of(&ops, "iso/stdio/stdout"),
        Some(Value::from("hi"))
    );
    // A path that declares no class is recorded as before: digest only.
    assert_eq!(payload_of(&ops, "services/probe/plain"), None);
    assert!(ops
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
    // `plain`, written then read, describes nothing: asked once, and
    // remembered.
    assert_eq!(
        meta_reads.iter().filter(|p| *p == "plain").count(),
        1,
        "{meta_reads:?}"
    );
    // The session log keeps the observations on the timeline, flagged, and
    // linked to no transcript entry.
    let timeline = sessions(&session).await;
    let observed: Vec<&SessionEntry> = timeline.iter().filter(|e| e.observation).collect();
    assert_eq!(observed.len(), 2);
    assert!(observed.iter().all(|e| e.entry.is_none()));
    let horizon = SessionEntry::cursors_at(&timeline, timeline.len() as u64 - 1).unwrap();
    assert_eq!(horizon.get("classes/prober"), Some(&(ops.len() as u64)));

    // Replay with the store mounted, its lens drifted: the pins decide, and
    // no lens is read. The observation is served live (the store counts the
    // look); everything else comes from the transcript.
    let replayed: Seen = Arc::default();
    let (imports, probed, raw) = probe();
    probed.drift.store(true, Ordering::SeqCst);
    let cell = run(
        &runtime(
            &replayed,
            TranscriptMode::Replay(provider.clone()),
            false,
            &memory_log(),
        ),
        &assembly("prober", true),
        imports,
    )
    .await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    assert_eq!(*replayed.lock().unwrap(), recorded);
    assert_eq!(probed.looks.load(Ordering::SeqCst), 1);
    assert!(probed.meta_reads.lock().unwrap().is_empty());
    assert_eq!(raw.looks.load(Ordering::SeqCst), 0);

    // Replay with nothing mounted: the pins still say observation, so it is
    // served live — and fails as unrouted.
    let unwired: Seen = Arc::default();
    let cell = run(
        &runtime(
            &unwired,
            TranscriptMode::Replay(provider.clone()),
            false,
            &memory_log(),
        ),
        &assembly("prober", false),
        HashMap::new(),
    )
    .await;
    assert_eq!(cell.state(), BlockState::Failed);
    let error = cell.last_error().unwrap_or_default();
    assert!(error.contains("not wired"), "{error}");
    assert_eq!(unwired.lock().unwrap()[0], "looked: false");

    // A replay that ends on its own short of its transcript fails.
    let (imports, ..) = probe();
    let cell = run(
        &runtime(
            &Seen::default(),
            TranscriptMode::Replay(provider),
            false,
            &memory_log(),
        ),
        &assembly("short", true),
        imports,
    )
    .await;
    assert_eq!(cell.state(), BlockState::Failed);
    let error = cell.last_error().unwrap_or_default();
    assert!(error.contains("7 transcript entries unconsumed"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn effect_payloads_stay_off_the_transcript_by_default() {
    let (provider, stores) = transcripts();
    let seen: Seen = Arc::default();
    let (imports, ..) = probe();
    let cell = run(
        &runtime(
            &seen,
            TranscriptMode::Record(provider),
            false,
            &memory_log(),
        ),
        &assembly("prober", true),
        imports,
    )
    .await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    let log = stores.lock().unwrap()["classes/prober"].clone();
    let entries = entries(&log).await;
    assert!(entries.iter().all(|e| e.payload.is_none()));
    assert!(entries
        .iter()
        .filter(|e| e.op == "write")
        .all(|e| e.wrote.is_some()));
}

/// Reads two `status` paths, in the given order.
struct Statuses(&'static [&'static str]);

impl NativeBlock for Statuses {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        for at in self.0 {
            ns.read(&Path::parse(at).unwrap())?;
        }
        Ok(())
    }
}

/// A template's descriptor covers every path it matches: once
/// `{name}/status` (an observation) is pinned, `static/status` is
/// classified by it and its own lens entry (an input) is never read. A
/// more specific overlapping template is honoured only when it is learned
/// first, so overlapping templates must agree (docs/patterns/meta.md).
#[tokio::test(flavor = "multi_thread")]
async fn a_pinned_general_template_covers_a_more_specific_path() {
    for (order, recorded, pins, specific_read) in [
        (
            &["services/probe/a/status", "services/probe/static/status"][..],
            &[][..],
            &["services/probe {name}/status"][..],
            false,
        ),
        (
            &["services/probe/static/status", "services/probe/a/status"][..],
            &["services/probe/static/status"][..],
            &[
                "services/probe static/status",
                "services/probe {name}/status",
            ][..],
            true,
        ),
    ] {
        let (provider, stores) = transcripts();
        let mut config = RuntimeConfig::new(tokio::runtime::Handle::current())
            .with_transcripts(TranscriptMode::Record(provider));
        config.register_builtin(
            "prober",
            Arc::new(move || Box::new(Statuses(order)) as Box<dyn NativeBlock>),
        );
        let (imports, probed, _) = probe();
        let cell = run(&Runtime::new(config), &assembly("prober", true), imports).await;
        assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
        let log = stores.lock().unwrap()["classes/prober"].clone();
        let (all, ops) = lines(&log).await;
        let paths: Vec<String> = ops.iter().map(|e| e.path.to_string()).collect();
        assert_eq!(paths, recorded, "{order:?}");
        assert_eq!(pinned(&all), pins, "{order:?}");
        let meta_reads = probed.meta_reads.lock().unwrap().clone();
        assert_eq!(
            meta_reads.contains(&"static/status".to_string()),
            specific_read,
            "{order:?}: {meta_reads:?}"
        );
    }
}

/// Without transcripts nothing is classified: no lens is read at all.
#[tokio::test(flavor = "multi_thread")]
async fn an_untranscribed_run_reads_no_meta() {
    let seen: Seen = Arc::default();
    let (imports, probed, _) = probe();
    let cell = run(
        &runtime(&seen, TranscriptMode::Off, false, &memory_log()),
        &assembly("prober", true),
        imports,
    )
    .await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    assert!(probed.meta_reads.lock().unwrap().is_empty());
}

/// Through a sub-tree grant (`services/probe/conns` mounted as a child's
/// `notes`), the lens is read on the store at `meta/conns/<id>/...` — not
/// at `conns/meta/...` — so the child's effects are classified and its
/// watches armed, and the child's pins are relative to its own mount.
#[tokio::test(flavor = "multi_thread")]
async fn classes_and_watches_cross_a_sub_tree_grant() {
    let (provider, stores) = transcripts();
    let seen: Seen = Arc::default();
    let (imports, probed, _) = probe();
    let cell = run(
        &runtime(&seen, TranscriptMode::Record(provider), true, &memory_log()),
        &assembly("granter", true),
        imports,
    )
    .await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    assert_eq!(
        *seen.lock().unwrap(),
        ["armed: true", "event: Some(String(\"ready\"))"]
    );
    let meta_reads = probed.meta_reads.lock().unwrap().clone();
    assert!(
        meta_reads.contains(&"conns/1/note".to_string()),
        "{meta_reads:?}"
    );
    assert!(
        meta_reads.contains(&"conns/1/ready".to_string()),
        "{meta_reads:?}"
    );
    let child = stores
        .lock()
        .unwrap()
        .iter()
        .find(|(key, _)| key.contains("child"))
        .map(|(_, log)| log.clone())
        .expect("the child is transcribed");
    let (lines, entries) = lines(&child).await;
    assert_eq!(
        payload_of(&entries, "notes/1/note"),
        Some(Value::from("granted"))
    );
    assert_eq!(pinned(&lines), ["notes {id}/note", "notes {id}/ready"]);
}

/// A block serving `status` beneath the probe's mount.
struct StatusPeer;

impl NativeBlock for StatusPeer {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        featherweight_runtime::native::serve_only_requests(ns, |_ns, request| {
            if request.path == path!("status") {
                featherweight_runtime::protocol::ok_value(Value::from("peer"))
            } else {
                featherweight_runtime::protocol::ok_absent()
            }
        })
    }
}

/// Looks at `svc/x/status` (an observation the probe declares for
/// `{name}/status`), then reads `svc/peer/status` — another block's path,
/// nested beneath the probe's mount, which no pin of the probe's covers.
struct Nested {
    seen: Seen,
}

impl NativeBlock for Nested {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        let _ = ns.read(&path!("svc/x/status"));
        let peer = ns.read(&path!("svc/peer/status"))?;
        self.seen
            .lock()
            .unwrap()
            .push(format!("{:?}", peer.and_then(|r| r.as_value().cloned())));
        Ok(())
    }
}

/// A peer block's mount nested beneath a host mount is marked in the
/// transcript, so its operations never take the host mount's pins on
/// replay: `svc/peer/status` is answered from the transcript even though
/// the probe's `{name}/status` (an observation) would match it.
#[tokio::test(flavor = "multi_thread")]
async fn a_nested_peer_mount_keeps_out_of_the_enclosing_mounts_pins() {
    let (provider, stores) = transcripts();
    let config = |seen: &Seen, mode| {
        let mut config =
            RuntimeConfig::new(tokio::runtime::Handle::current()).with_transcripts(mode);
        let seen = seen.clone();
        config.register_builtin(
            "nested",
            Arc::new(move || Box::new(Nested { seen: seen.clone() }) as Box<dyn NativeBlock>),
        );
        config.register_builtin(
            "statuspeer",
            Arc::new(|| Box::new(StatusPeer) as Box<dyn NativeBlock>),
        );
        Runtime::new(config)
    };
    let recorded: Seen = Arc::default();
    let (mut imports, ..) = probe();
    imports.insert("svc".into(), imports["probe"].clone());
    let cell = run(
        &config(&recorded, TranscriptMode::Record(provider.clone())),
        r#"{"assembly": "nested", "blocks": {"main": "builtin:nested", "peer": "builtin:statuspeer"},
            "public": "main", "imports": {"svc": "the probe"},
            "wiring": ["main:/svc -> $svc", "main:/svc/peer -> peer"]}"#,
        imports,
    )
    .await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    let recorded = recorded.lock().unwrap().clone();
    assert_eq!(recorded, ["Some(String(\"peer\"))"]);
    let log = stores.lock().unwrap()["nested/main"].clone();
    let (lines, ops) = lines(&log).await;
    assert_eq!(pinned(&lines), ["svc {name}/status", "svc/peer "]);
    assert_eq!(ops.len(), 1);

    // Replay with the probe mounted and the peer gone: the peer's read
    // comes from the transcript, not live as an observation.
    let replayed: Seen = Arc::default();
    let (mut imports, ..) = probe();
    imports.insert("svc".into(), imports["probe"].clone());
    let cell = run(
        &config(&replayed, TranscriptMode::Replay(provider)),
        r#"{"assembly": "nested", "blocks": {"main": "builtin:nested"}, "public": "main",
            "imports": {"svc": "the probe"}, "wiring": ["main:/svc -> $svc"]}"#,
        imports,
    )
    .await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    assert_eq!(*replayed.lock().unwrap(), recorded);
}

type Gate = Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>;

/// Reads an input, looks at an observation (pinning `{name}/status`),
/// says so, waits until its execution scope has been cancelled, then looks
/// at another `status` path — which the pin covers.
struct Cancelled {
    looked: std::sync::mpsc::Sender<()>,
    resume: Gate,
}

impl NativeBlock for Cancelled {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        let _ = ns.read(&path!("services/probe/value"));
        let _ = ns.read(&path!("services/probe/a/status"));
        if let Some(resume) = self.resume.lock().unwrap().take() {
            let _ = self.looked.send(());
            let _ = resume.recv();
        }
        let _ = ns.read(&path!("services/probe/b/status"));
        Ok(())
    }
}

/// An operation whose execution scope has already ended is classified from
/// the pins all the same — as its replay classifies it — so a recording
/// and its replay agree on what is on the transcript.
#[tokio::test(flavor = "multi_thread")]
async fn an_operation_past_its_scope_is_classified_from_the_pins() {
    let (provider, stores) = transcripts();
    let (looked, looked_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    let gate: Gate = Arc::new(Mutex::new(Some(resume_rx)));
    let scope = featherweight_runtime::ExecutionScope::new(Duration::from_secs(60));
    let mut config = RuntimeConfig::new(tokio::runtime::Handle::current())
        .with_transcripts(TranscriptMode::Record(provider.clone()))
        .with_execution_scope(scope.clone());
    let factory_gate = gate.clone();
    config.register_builtin(
        "prober",
        Arc::new(move || {
            Box::new(Cancelled {
                looked: looked.clone(),
                resume: factory_gate.clone(),
            }) as Box<dyn NativeBlock>
        }),
    );
    let runtime = Runtime::new(config);
    let (imports, ..) = probe();
    let def = AssemblyDef::from_str(&assembly("prober", true)).unwrap();
    let instance = runtime
        .instantiate(&def, imports, &std::env::temp_dir())
        .unwrap();
    tokio::task::spawn_blocking(move || looked_rx.recv())
        .await
        .unwrap()
        .unwrap();
    scope.cancel();
    resume_tx.send(()).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(10), instance.wait_public_terminal()).await;
    instance.shutdown(Duration::from_secs(2)).await;
    drop(instance);

    let log = stores.lock().unwrap()["classes/prober"].clone();
    let paths: Vec<String> = entries(&log)
        .await
        .iter()
        .map(|e| e.path.to_string())
        .collect();
    // Both looks are observations, the cancelled one included.
    assert_eq!(paths, ["services/probe/value"]);

    // The replay (no scope) serves both looks live and consumes the whole
    // transcript.
    let mut config = RuntimeConfig::new(tokio::runtime::Handle::current())
        .with_transcripts(TranscriptMode::Replay(provider));
    let (looked, _) = std::sync::mpsc::channel();
    config.register_builtin(
        "prober",
        Arc::new(move || {
            Box::new(Cancelled {
                looked: looked.clone(),
                resume: Arc::default(),
            }) as Box<dyn NativeBlock>
        }),
    );
    let (imports, ..) = probe();
    let cell = run(&Runtime::new(config), &assembly("prober", true), imports).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
}
