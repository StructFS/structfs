//! Watches end to end (spec 09): a block arms `iso/watches` on a parking
//! path of a wired store, the watch's read crosses the block's own
//! namespace, and the one-shot `ready` event lands on the mailbox — live,
//! recorded, and replayed from the transcript with the world absent.
//! Watchability is the store's declaration (its meta lens says `blocking`
//! and not `consuming`), not the path's name.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use featherweight_runtime::{
    async_host_store, host_store, AssemblyDef, BlockState, BlockView, HostStore, Namespace,
    NativeBlock, Runtime, RuntimeConfig, TranscriptMode, TranscriptProvider,
};
use structfs_core_store::{
    path, DetachedFuture, DetachedReader, DetachedWriter, Error, Path, Reader, Record, Value,
    Writer,
};
use structfs_json_store::{LogStore, MemoryAppendBacking};

/// A store with parking paths: `ready` and `opened` park until `open` is
/// written; `broken/ready` fails; anything else is absent. Its meta lens
/// declares what a watch may wait on: every `ready` path but
/// `inbox/ready` (which declares itself consuming), and `opened`, which is
/// named like no readiness path at all; `value` declares nothing.
struct GateStore {
    open: Arc<tokio::sync::watch::Sender<bool>>,
}

/// `{blocking: true, consuming}`.
fn parking(consuming: bool) -> Value {
    Value::Map(BTreeMap::from([
        ("blocking".to_string(), Value::Bool(true)),
        ("consuming".to_string(), Value::Bool(consuming)),
    ]))
}

impl GateStore {
    /// The descriptor at `meta/{rest}`.
    fn meta(rest: &[&str]) -> Option<Value> {
        match rest {
            [] => Some(Value::Map(BTreeMap::from([
                ("ready".to_string(), parking(false)),
                ("opened".to_string(), parking(false)),
                ("inbox/ready".to_string(), parking(true)),
            ]))),
            ["inbox", "ready"] => Some(parking(true)),
            ["opened"] | ["ready"] | [_, "ready"] => Some(parking(false)),
            _ => None,
        }
    }
}

impl DetachedReader for GateStore {
    fn read_detached(&mut self, from: &Path) -> DetachedFuture<Option<Record>> {
        let parts: Vec<&str> = from.iter().collect();
        match parts.as_slice() {
            ["meta", rest @ ..] => {
                let found = Self::meta(rest).map(Record::parsed);
                Box::pin(async move { Ok(found) })
            }
            ["ready"] | ["opened"] => {
                let mut open = self.open.subscribe();
                Box::pin(async move {
                    open.wait_for(|open| *open)
                        .await
                        .map_err(|_| Error::cancelled("gate dropped"))?;
                    Ok(Some(Record::parsed(Value::Bool(true))))
                })
            }
            ["broken", "ready"] => Box::pin(async { Err(Error::conflict("the gate is broken")) }),
            // A provider's oversized message: truncated to fit the event.
            ["long", "ready"] => Box::pin(async { Err(Error::conflict("x".repeat(1000))) }),
            _ => Box::pin(async { Ok(None) }),
        }
    }
}

impl DetachedWriter for GateStore {
    fn write_detached(&mut self, to: &Path, _data: Record) -> DetachedFuture<Path> {
        let to = to.clone();
        let open = self.open.clone();
        Box::pin(async move {
            if to == path!("open") {
                open.send_replace(true);
                Ok(to)
            } else {
                Err(Error::permission_denied("only open is writable"))
            }
        })
    }
}

/// The gate, opted in: the host vouches that its `meta` is a meta lens.
fn gate() -> HostStore {
    plain_gate().with_meta_lens()
}

/// The same store, not opted in: its `meta` is never read, so it offers no
/// watch targets.
fn plain_gate() -> HostStore {
    async_host_store(GateStore {
        open: Arc::new(tokio::sync::watch::channel(false).0),
    })
}

type Seen = Arc<Mutex<Vec<String>>>;

/// Arms watches of every outcome, opens the gate, and notes what the
/// mailbox delivers.
struct Watcher {
    seen: Seen,
}

impl Watcher {
    fn note(&self, line: String) {
        self.seen.lock().unwrap().push(line);
    }

    fn arm(&self, ns: &mut Namespace, at: &str, tag: &str) {
        let request = Value::Map(
            [
                ("path".to_string(), Value::from(at)),
                ("tag".to_string(), Value::from(tag)),
            ]
            .into(),
        );
        match ns.write(&path!("iso/watches"), Record::parsed(request)) {
            Ok(armed) => self.note(format!("armed {tag}: {armed}")),
            Err(error) => self.note(format!(
                "refused {tag}: {}: {}",
                featherweight_runtime::ErrorKind::of(&error).label(),
                error
            )),
        }
    }
}

impl NativeBlock for Watcher {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        self.arm(ns, "services/gate/ready", "gate");
        self.arm(ns, "services/gate/broken/ready", "broken");
        self.arm(ns, "services/gate/value", "unwatchable");
        self.arm(ns, "services/elsewhere/ready", "ungranted");
        // An absent target (an unknown handle) fails `not_found`.
        self.arm(ns, "services/gate/absent/ready", "absent");
        self.arm(ns, "services/gate/long/ready", "long");
        // The store's declaration decides, not the name: `opened` is
        // watchable, `inbox/ready` (consuming) is not.
        self.arm(ns, "services/gate/opened", "opened");
        self.arm(ns, "services/gate/inbox/ready", "consuming");
        // A store the host did not opt in declares nothing, `ready` or not.
        self.arm(ns, "services/plain/ready", "unlensed");
        // Armed, not fired: the gate is still shut.
        let listed = ns.read(&path!("iso/watches"))?;
        self.note(format!(
            "listed: {:?}",
            listed.and_then(|r| r.as_value().cloned())
        ));
        ns.write(&path!("services/gate/open"), Record::parsed(Value::Null))?;
        let mut events = Vec::new();
        for _ in 0..5 {
            let event = ns
                .read(&path!("iso/server/requests"))?
                .and_then(|r| r.as_value().cloned());
            events.push(format!("{event:?}"));
        }
        // The two watches race; their events are a set.
        events.sort();
        for event in events {
            self.note(event);
        }
        let left = ns.read(&path!("iso/watches"))?;
        self.note(format!(
            "left: {:?}",
            left.and_then(|r| r.as_value().cloned())
        ));
        Ok(())
    }
}

fn runtime(seen: &Seen, mode: TranscriptMode) -> Runtime {
    let mut config = RuntimeConfig::new(tokio::runtime::Handle::current()).with_transcripts(mode);
    let seen = seen.clone();
    config.register_builtin(
        "watcher",
        Arc::new(move || Box::new(Watcher { seen: seen.clone() }) as Box<dyn NativeBlock>),
    );
    Runtime::new(config)
}

const WIRED: &str = r#"{
    "assembly": "watching",
    "blocks": {"watcher": "builtin:watcher"},
    "public": "watcher",
    "imports": {"gate": "A store with a parking ready path", "plain": "The same, not opted in"},
    "wiring": ["watcher:/services/gate -> $gate", "watcher:/services/plain -> $plain"]
}"#;

fn imports() -> HashMap<String, HostStore> {
    HashMap::from([
        ("gate".to_string(), gate()),
        ("plain".to_string(), plain_gate()),
    ])
}

/// Replay needs no gate: the transcript is the world.
const UNWIRED: &str = r#"{
    "assembly": "watching",
    "blocks": {"watcher": "builtin:watcher"},
    "public": "watcher"
}"#;

async fn run(runtime: &Runtime, def: &str, imports: HashMap<String, HostStore>) -> BlockView {
    let def = AssemblyDef::from_str(def).unwrap();
    let assembly = runtime
        .instantiate(&def, imports, &std::env::temp_dir())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), assembly.wait_public_terminal())
        .await
        .expect("the watcher finished");
    assembly.shutdown(Duration::from_secs(2)).await;
    assembly.public_cell()
}

fn transcripts() -> Arc<TranscriptProvider> {
    let stores: Arc<Mutex<HashMap<String, HostStore>>> = Arc::default();
    Arc::new(move |name: &str| {
        Ok(stores
            .lock()
            .unwrap()
            .entry(name.to_string())
            .or_insert_with(|| host_store(LogStore::open(MemoryAppendBacking::new()).unwrap()))
            .clone())
    })
}

fn expected() -> Vec<String> {
    let ready = |tag: &str, at: &str, error: &str| {
        format!(
            "Some(Map({{{error}\"op\": String(\"ready\"), \"path\": String(\"{at}\"), \"tag\": String(\"{tag}\")}}))"
        )
    };
    let listed = "listed: Some(Map({\"0\": Map({\"path\": String(\"services/gate/ready\"), \
                  \"tag\": String(\"gate\")})";
    vec![
        "armed gate: iso/watches/0".to_string(),
        "armed broken: iso/watches/1".to_string(),
        "refused unwatchable: invalid_argument: invalid argument: watches: \
         services/gate/value is not watchable: the target declares no meta"
            .to_string(),
        "refused ungranted: permission_denied: permission denied: path is not wired \
         into this namespace: services/elsewhere/ready"
            .to_string(),
        "armed absent: iso/watches/2".to_string(),
        "armed long: iso/watches/3".to_string(),
        "armed opened: iso/watches/4".to_string(),
        "refused consuming: invalid_argument: invalid argument: watches: \
         services/gate/inbox/ready is not watchable: its meta declares it consuming"
            .to_string(),
        "refused unlensed: invalid_argument: invalid argument: watches: \
         services/plain/ready is not watchable: the mount declares no meta lens"
            .to_string(),
        listed.to_string(),
        ready(
            "absent",
            "services/gate/absent/ready",
            "\"error\": Map({\"message\": String(\"not found: services/gate/absent/ready\"), \
             \"retryable\": Bool(false), \"type\": String(\"not_found\")}), ",
        ),
        ready(
            "broken",
            "services/gate/broken/ready",
            "\"error\": Map({\"message\": String(\"the gate is broken\"), \"retryable\": Bool(false), \
             \"type\": String(\"conflict\")}), ",
        ),
        ready(
            "long",
            "services/gate/long/ready",
            &format!(
                "\"error\": Map({{\"message\": String(\"{}\"), \"retryable\": Bool(false), \
                 \"type\": String(\"conflict\")}}), ",
                "x".repeat(256)
            ),
        ),
        ready("opened", "services/gate/opened", ""),
        ready("gate", "services/gate/ready", ""),
        "left: Some(Map({}))".to_string(),
    ]
}

#[tokio::test(flavor = "multi_thread")]
async fn a_watch_fires_through_the_namespace_and_replays_from_the_transcript() {
    let provider = transcripts();

    let recorded: Seen = Arc::default();
    let cell = run(
        &runtime(&recorded, TranscriptMode::Record(provider.clone())),
        WIRED,
        imports(),
    )
    .await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    let recorded = recorded.lock().unwrap().clone();
    let expected = expected();
    assert_eq!(recorded.len(), expected.len(), "{recorded:#?}");
    for (ours, theirs) in recorded.iter().zip(&expected) {
        // The listing may also show the broken watch if it had not
        // fired yet; it always shows the gate's.
        if theirs.starts_with("listed") {
            assert!(ours.starts_with(theirs), "{ours}");
        } else {
            assert_eq!(ours, theirs);
        }
    }

    // Replay: no gate, no wiring — the arms are acknowledged and the
    // events delivered from the transcript, identically.
    let replayed: Seen = Arc::default();
    let cell = run(
        &runtime(&replayed, TranscriptMode::Replay(provider)),
        UNWIRED,
        HashMap::new(),
    )
    .await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    assert_eq!(*replayed.lock().unwrap(), recorded);
}

/// Transcripts are a mode, not a mandate: an untranscribed run fires the
/// same events.
#[tokio::test(flavor = "multi_thread")]
async fn a_live_run_without_transcripts_fires_the_same_events() {
    let seen: Seen = Arc::default();
    let cell = run(&runtime(&seen, TranscriptMode::Off), WIRED, imports()).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    let seen = seen.lock().unwrap().clone();
    // Past the racy listing.
    assert_eq!(seen[10..], expected()[10..]);
}

/// A block serving `ready`, declaring it (in its own meta lens) blocking
/// and not consuming.
struct Peer;

impl NativeBlock for Peer {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        featherweight_runtime::native::serve_only_requests(ns, |_ns, request| {
            let parts: Vec<&str> = request.path.iter().collect();
            match parts.as_slice() {
                ["meta"] => featherweight_runtime::protocol::ok_value(Value::Map(BTreeMap::from(
                    [("ready".to_string(), parking(false))],
                ))),
                ["meta", "ready"] => featherweight_runtime::protocol::ok_value(parking(false)),
                ["ready"] => featherweight_runtime::protocol::ok_value(Value::Bool(true)),
                _ => featherweight_runtime::protocol::ok_absent(),
            }
        })
    }
}

/// A block serving `ready` with no meta lens at all.
struct Mute;

impl NativeBlock for Mute {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        featherweight_runtime::native::serve_only_requests(ns, |_ns, request| {
            if request.path == path!("ready") {
                featherweight_runtime::protocol::ok_value(Value::Bool(true))
            } else {
                featherweight_runtime::protocol::ok_absent()
            }
        })
    }
}

/// Arms a watch on each peer's `ready` and notes what came of it.
struct PeerWatcher {
    seen: Seen,
}

impl NativeBlock for PeerWatcher {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        let watcher = Watcher {
            seen: self.seen.clone(),
        };
        watcher.arm(ns, "services/peer/ready", "peer");
        watcher.arm(ns, "services/mute/ready", "mute");
        let event = ns
            .read(&path!("iso/server/requests"))?
            .and_then(|r| r.as_value().cloned());
        watcher.note(format!("{event:?}"));
        Ok(())
    }
}

/// Another block declares its own watchability (spec 09): arming sends it
/// a meta request, which it serves like any request. One whose `meta`
/// reads absent serves no lens, and is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_block_declares_its_own_watch_targets() {
    let seen: Seen = Arc::default();
    let mut config = RuntimeConfig::new(tokio::runtime::Handle::current());
    let noted = seen.clone();
    config.register_builtin(
        "peerwatcher",
        Arc::new(move || {
            Box::new(PeerWatcher {
                seen: noted.clone(),
            }) as Box<dyn NativeBlock>
        }),
    );
    config.register_builtin("peer", Arc::new(|| Box::new(Peer) as Box<dyn NativeBlock>));
    config.register_builtin("mute", Arc::new(|| Box::new(Mute) as Box<dyn NativeBlock>));
    let def = r#"{
        "assembly": "peers",
        "blocks": {"watcher": "builtin:peerwatcher", "peer": "builtin:peer", "mute": "builtin:mute"},
        "public": "watcher",
        "wiring": ["watcher:/services/peer -> peer", "watcher:/services/mute -> mute"]
    }"#;
    let cell = run(&Runtime::new(config), def, HashMap::new()).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    assert_eq!(
        *seen.lock().unwrap(),
        [
            "armed peer: iso/watches/0".to_string(),
            "refused mute: invalid_argument: invalid argument: watches: \
             services/mute/ready is not watchable: the mount declares no meta lens"
                .to_string(),
            "Some(Map({\"op\": String(\"ready\"), \"path\": String(\"services/peer/ready\"), \
             \"tag\": String(\"peer\")}))"
                .to_string(),
        ]
    );
}

/// A store with a descriptor of its own (no template) for every
/// `junk/{n}` — not blocking — and a watchable `slot`.
struct Many;

impl DetachedReader for Many {
    fn read_detached(&mut self, from: &Path) -> DetachedFuture<Option<Record>> {
        let parts: Vec<&str> = from.iter().collect();
        let found = match parts.as_slice() {
            ["meta"] => Some(Value::map()),
            ["meta", "junk", _] => Some(Value::Map(BTreeMap::from([(
                "blocking".to_string(),
                Value::Bool(false),
            )]))),
            ["meta", "slot"] => Some(parking(false)),
            _ => None,
        };
        Box::pin(async move { Ok(found.map(Record::parsed)) })
    }
}

impl DetachedWriter for Many {
    fn write_detached(&mut self, to: &Path, _: Record) -> DetachedFuture<Path> {
        let to = to.clone();
        Box::pin(async move { Err(Error::permission_denied(to.to_string())) })
    }
}

/// Fills its mount's descriptor cache with refused arms, then arms a
/// watchable target past the cap.
struct Filler {
    seen: Seen,
}

impl NativeBlock for Filler {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        let watcher = Watcher {
            seen: self.seen.clone(),
        };
        for n in 0..256 {
            watcher.arm(ns, &format!("services/many/junk/{n}"), "junk");
        }
        self.seen.lock().unwrap().clear();
        watcher.arm(ns, "services/many/slot", "slot");
        Ok(())
    }
}

/// An arm whose descriptor cannot be pinned (its mount already pins 256)
/// is refused, so no recording holds a watch its seek could not re-arm.
#[tokio::test(flavor = "multi_thread")]
async fn an_arm_past_the_pin_cap_is_a_resource_limit() {
    let seen: Seen = Arc::default();
    let mut config = RuntimeConfig::new(tokio::runtime::Handle::current());
    let noted = seen.clone();
    config.register_builtin(
        "filler",
        Arc::new(move || {
            Box::new(Filler {
                seen: noted.clone(),
            }) as Box<dyn NativeBlock>
        }),
    );
    let def = r#"{
        "assembly": "full", "blocks": {"filler": "builtin:filler"}, "public": "filler",
        "imports": {"many": "many descriptors"}, "wiring": ["filler:/services/many -> $many"]
    }"#;
    let imports = HashMap::from([("many".to_string(), async_host_store(Many).with_meta_lens())]);
    let cell = run(&Runtime::new(config), def, imports).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert!(
        seen[0].starts_with("refused slot: resource_limit"),
        "{seen:?}"
    );
}

/// A store whose root parks briefly, and whose root descriptor (its
/// `meta`) declares it blocking and not consuming.
struct ParkingRoot;

impl DetachedReader for ParkingRoot {
    fn read_detached(&mut self, from: &Path) -> DetachedFuture<Option<Record>> {
        let parts: Vec<&str> = from.iter().collect();
        match parts.as_slice() {
            [] => Box::pin(async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                Ok(Some(Record::parsed(Value::Bool(true))))
            }),
            ["meta"] => Box::pin(async { Ok(Some(Record::parsed(parking(false)))) }),
            _ => Box::pin(async { Ok(None) }),
        }
    }
}

impl DetachedWriter for ParkingRoot {
    fn write_detached(&mut self, to: &Path, _: Record) -> DetachedFuture<Path> {
        let to = to.clone();
        Box::pin(async move { Err(Error::permission_denied(to.to_string())) })
    }
}

/// Arms a watch on two mounts' roots and reads the event.
struct RootWatcher {
    seen: Seen,
}

impl NativeBlock for RootWatcher {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        let watcher = Watcher {
            seen: self.seen.clone(),
        };
        watcher.arm(ns, "services/root", "root");
        watcher.arm(ns, "services/many", "listing");
        let event = ns
            .read(&path!("iso/server/requests"))?
            .and_then(|r| r.as_value().cloned());
        watcher.note(format!("{event:?}"));
        Ok(())
    }
}

/// A mount's root is described by its `meta` itself, pinned under the
/// empty template: a root that declares itself watchable is, and one whose
/// `meta` is a plain listing is refused for the real reason — never as
/// past the pin cap.
#[tokio::test(flavor = "multi_thread")]
async fn a_mounts_root_is_watchable_when_it_says_so() {
    let seen: Seen = Arc::default();
    let mut config = RuntimeConfig::new(tokio::runtime::Handle::current());
    let noted = seen.clone();
    config.register_builtin(
        "rootwatcher",
        Arc::new(move || {
            Box::new(RootWatcher {
                seen: noted.clone(),
            }) as Box<dyn NativeBlock>
        }),
    );
    let def = r#"{
        "assembly": "roots", "blocks": {"w": "builtin:rootwatcher"}, "public": "w",
        "imports": {"root": "a parking root", "many": "a listing"},
        "wiring": ["w:/services/root -> $root", "w:/services/many -> $many"]
    }"#;
    let imports = HashMap::from([
        (
            "root".to_string(),
            async_host_store(ParkingRoot).with_meta_lens(),
        ),
        ("many".to_string(), async_host_store(Many).with_meta_lens()),
    ]);
    let cell = run(&Runtime::new(config), def, imports).await;
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    assert_eq!(
        *seen.lock().unwrap(),
        [
            "armed root: iso/watches/0".to_string(),
            "refused listing: invalid_argument: invalid argument: watches: services/many \
             is not watchable: its meta does not declare it blocking"
                .to_string(),
            "Some(Map({\"op\": String(\"ready\"), \"path\": String(\"services/root\"), \
             \"tag\": String(\"root\")}))"
                .to_string(),
        ]
    );
}
