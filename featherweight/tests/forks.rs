//! Forks of a networked instance (Isotope spec 16, *Restoring*; spec 15),
//! in process: the `$net` grant serves every fork made in the run that
//! took the checkpoint, each fork on its own switch scope and publishing
//! nothing, and `network::unmounted()` holds a checkpoint's network state
//! for inspection, refusing to let the fork go live.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use featherweight::network::{self, NetworkGrant};
use featherweight_runtime::{AssemblyDef, HostStore, ManagementStore, Runtime, RuntimeConfig};
use structfs_core_store::{
    DetachedReader, DetachedWriter, Error, Path, PathComponent, Record, Reference, Value,
};

/// Where a [`counter_writing`] variant makes its network write.
#[derive(Clone, Copy)]
enum When {
    /// In its first turn.
    First,
    /// Each time it idles (every 5000 ticks), before writing its wake set.
    Idle,
}

/// The runtime's `turn-counter` fixture, also writing `body` (JSON, no
/// quotes needing escapes beyond `"`) to `services/network/{path}` `when`
/// says: a turn-driven, checkpointable Block whose checkpoints hold
/// network state.
fn counter_writing(when: When, path: &str, body: &str) -> String {
    let wat = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/turn-counter.wat"),
    )
    .unwrap();
    let data = r#"  (data (i32.const 1840) "services/peer/count")"#;
    let at = match when {
        When::First => "  (func $init\n",
        When::Idle => "  (func $idle\n    (local $now i64) (local $n i32)\n",
    };
    assert!(wat.contains(data) && wat.contains(at));
    let path = format!("services/network/{path}");
    assert!(path.len() < 40 && body.len() < 40);
    wat.replace(
        data,
        &format!(
            "{data}\n  (data (i32.const 1900) \"{path}\")\n  (data (i32.const 1940) \"{}\")",
            body.replace('"', "\\22")
        ),
    )
    .replace(
        at,
        &format!(
            "{at}    (drop (call $wr (i32.const 1900) (i32.const {}) (i32.const 1940) \
             (i32.const {})))\n",
            path.len(),
            body.len()
        ),
    )
}

/// [`counter_writing`]: its first turn listens on port 80.
fn net_counter() -> String {
    counter_writing(When::First, "tcp/listen", r#"{"port":80}"#)
}

/// `net.wasm` in `dir`, run by [`NET`]: it stops at tick 1000 (a
/// breakpoint), listening.
const NET: &str = r#"{"assembly":"n","blocks":{"c":{"artifact":"net.wasm",
    "args":["100000","10","1000"]}},"public":"c","imports":{"net":"the network"},
    "wiring":["c:/services/network -> $net"]}"#;

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn at(text: &str) -> Path {
    Path::parse(text).unwrap()
}

async fn read(mgmt: &mut ManagementStore, path: &str) -> Result<Option<Value>, Error> {
    Ok(mgmt
        .read_detached(&at(path))
        .await?
        .and_then(|record| record.as_value().cloned()))
}

async fn write(mgmt: &mut ManagementStore, path: &str, value: Value) -> Result<String, Error> {
    Ok(mgmt
        .write_detached(&at(path), Record::parsed(value))
        .await?
        .to_string())
}

fn json(text: &str) -> Value {
    structfs_serde_store::json_to_value(serde_json::from_str(text).unwrap()).unwrap()
}

/// A restore of `checkpoints/{id}`, `held` or running.
fn restore(id: u64, held: bool) -> Value {
    let mut request = std::collections::BTreeMap::from([(
        "from".to_string(),
        Reference::new(format!("checkpoints/{id}")).to_value(),
    )]);
    if held {
        request.insert("start".to_string(), Value::from("held"));
    }
    Value::Map(request)
}

/// The one Block of instance `i`, as `blocks/<b>` names it.
async fn block(mgmt: &mut ManagementStore, i: u64) -> String {
    match read(mgmt, &format!("instances/outstanding/{i}/blocks")).await {
        Ok(Some(Value::Map(blocks))) if blocks.len() == 1 => blocks.keys().next().unwrap().clone(),
        other => panic!("instance {i}'s blocks: {other:?}"),
    }
}

/// Read `path` until `check` holds of it (20 s at most).
async fn read_until(
    mgmt: &mut ManagementStore,
    path: &str,
    check: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let value = read(mgmt, path).await.unwrap().unwrap_or(Value::Null);
        if check(&value) {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "{path} never got there: {value:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn field<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Map(map) => map.get(key),
        _ => None,
    }
}

fn number(value: Option<&Value>) -> Option<u64> {
    match value {
        Some(Value::Unsigned(n)) => Some(*n),
        Some(Value::Integer(n)) => u64::try_from(*n).ok(),
        _ => None,
    }
}

/// A management store over a fresh runtime in `dir`, `$net` as given.
fn managed(dir: &std::path::Path, net: HostStore) -> (Runtime, ManagementStore) {
    let runtime = Runtime::new(RuntimeConfig::new(tokio::runtime::Handle::current()));
    let mgmt = runtime
        .management_store(dir)
        .with_imports(HashMap::from([(network::IMPORT.to_string(), net)]));
    (runtime, mgmt)
}

/// Run [`NET`] in `mgmt` to its breakpoint at tick 1000 and checkpoint it
/// there: `checkpoints/0`, holding its listener.
async fn stopped_and_checkpointed(mgmt: &mut ManagementStore, def: &AssemblyDef) -> String {
    assert_eq!(
        write(mgmt, "instances", def.to_value()).await.unwrap(),
        "instances/outstanding/0"
    );
    let b = block(mgmt, 0).await;
    let turn = format!("instances/outstanding/0/blocks/{b}/turn");
    read_until(mgmt, &turn, |turn| {
        field(turn, "status") == Some(&Value::from("stopped"))
            && number(field(turn, "stamp")) == Some(1000)
    })
    .await;
    assert_eq!(
        write(mgmt, "instances/outstanding/0/checkpoints", json("{}"))
            .await
            .unwrap(),
        "checkpoints/0"
    );
    b
}

/// The listeners `observation` (an [`network::NetworkGrant::observer`]
/// endpoint) reports, as values.
fn listeners(observation: &structfs_net::Observation) -> Vec<Value> {
    let value = observation.to_value();
    match field(&value, "tcp").and_then(|tcp| field(tcp, "listeners")) {
        Some(Value::Map(listeners)) => listeners.values().cloned().collect(),
        other => panic!("no listeners: {other:?}"),
    }
}

/// zaqaru prototype report, problem 2: the network grant serves forks
/// made in the run that took the checkpoint — a held fork, observed, and
/// a second fork, released to run to its end — each on its own switch
/// scope (a view named with its `#n`), and only the first instance
/// publishes: a fork's listener stays on the switch, so the original keeps
/// its host port.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_network_grant_serves_forks() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("net.wasm"), net_counter()).unwrap();
    let def = AssemblyDef::from_str(NET).unwrap();
    let port = free_port();
    let grant = NetworkGrant::new(vec![format!("{port}:80").parse().unwrap()], Vec::new());
    let net = grant
        .import(tokio::runtime::Handle::current(), &def, dir.path())
        .unwrap();
    let (_runtime, mut mgmt) = managed(dir.path(), net);
    stopped_and_checkpointed(&mut mgmt, &def).await;
    // The original listens on its published port.
    tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();

    // A held fork: restored, and observed where the checkpoint stood.
    assert_eq!(
        write(&mut mgmt, "instances", restore(0, true))
            .await
            .unwrap(),
        "instances/outstanding/1"
    );
    let b1 = block(&mut mgmt, 1).await;
    let count = read(
        &mut mgmt,
        &format!("instances/outstanding/1/blocks/{b1}/observe/count"),
    )
    .await
    .unwrap();
    assert_eq!(number(count.as_ref()), Some(1000), "{count:?}");

    // A second fork, released: it goes live (its listener re-bound on its
    // own switch scope) and runs on, to a breakpoint of its own.
    assert_eq!(
        write(&mut mgmt, "instances", restore(0, false))
            .await
            .unwrap(),
        "instances/outstanding/2"
    );
    let b2 = block(&mut mgmt, 2).await;
    assert_eq!(
        PathComponent::key_of(&b2).map(|k| k.to_string()),
        Some("n/c#3".to_string())
    );
    let at2 = |rest: &str| format!("instances/outstanding/2/blocks/{b2}/{rest}");
    write(&mut mgmt, &at2("breakpoints"), json(r#"{"at": 2000}"#))
        .await
        .unwrap();
    write(&mut mgmt, &at2("turn"), json(r#"{"resume": true}"#))
        .await
        .unwrap();
    read_until(&mut mgmt, &at2("turn"), |turn| {
        field(turn, "hit").is_some() && number(field(turn, "stamp")) == Some(2000)
    })
    .await;

    // One view per instance, named with its count; the live fork's
    // listener is on its switch scope alone, the original's on the host.
    let observed = grant.observer().observations();
    for name in ["c", "c#2", "c#3"] {
        assert!(observed.contains_key(name), "{name}: {observed:?}");
    }
    let hosted = |name: &str| {
        listeners(&observed[name])
            .iter()
            .filter(|listener| field(listener, "published") == Some(&Value::Bool(true)))
            .count()
    };
    assert_eq!(hosted("c"), 1, "{:?}", observed["c"].to_value());
    assert_eq!(listeners(&observed["c#3"]).len(), 1);
    assert_eq!(hosted("c#3"), 0, "{:?}", observed["c#3"].to_value());
    tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
}

/// zaqaru prototype report, problem 5: beside `network::unmounted()` (a
/// host that only inspects), a checkpoint holding network state restores
/// held, is observed, and checkpoints again with that state unchanged; it
/// never goes live — releasing it, and restoring it running, are
/// `conflict` naming the mount.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unmounted_network_holds_a_fork_for_inspection() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("net.wasm"), net_counter()).unwrap();
    let def = AssemblyDef::from_str(NET).unwrap();
    let saved = dir.path().join("saved");
    {
        let grant = NetworkGrant::default();
        let net = grant
            .import(tokio::runtime::Handle::current(), &def, dir.path())
            .unwrap();
        let (_runtime, mut mgmt) = managed(dir.path(), net);
        stopped_and_checkpointed(&mut mgmt, &def).await;
        let held = featherweight::checkpoints::DirLock::take(&saved).unwrap();
        featherweight::checkpoints::export(&mut mgmt, &saved, &held)
            .await
            .unwrap();
        write(&mut mgmt, "instances/outstanding/0", Value::Null)
            .await
            .unwrap();
    }

    let (_runtime, mut mgmt) = managed(dir.path(), network::unmounted());
    let id = featherweight::checkpoints::import(&mut mgmt, &saved, 0, true)
        .await
        .unwrap();
    assert_eq!(id, 0);
    let providers = |checkpoint: &Value| match field(checkpoint, "blocks") {
        Some(Value::Map(blocks)) => blocks
            .values()
            .map(|block| field(block, "providers").cloned())
            .collect::<Vec<_>>(),
        other => panic!("no blocks: {other:?}"),
    };
    let original = read(&mut mgmt, "checkpoints/0").await.unwrap().unwrap();
    assert!(
        matches!(&providers(&original)[..], [Some(Value::Map(p))] if p.contains_key("services/network")),
        "{original:?}"
    );

    // Running, it would go live at once: refused, naming the mount.
    let refused = write(&mut mgmt, "instances", restore(0, false))
        .await
        .unwrap_err();
    assert!(
        matches!(refused, Error::Conflict { .. })
            && refused.to_string().contains("services/network"),
        "{refused}"
    );

    // Held: restored, observed, checkpointed again.
    let fork = write(&mut mgmt, "instances", restore(0, true))
        .await
        .unwrap();
    let i = fork.rsplit('/').next().unwrap().parse::<u64>().unwrap();
    let b = block(&mut mgmt, i).await;
    // The refused restore was refused before it claimed anything: this is
    // the runtime's first instance of the block.
    assert_eq!(
        PathComponent::key_of(&b).map(|k| k.to_string()),
        Some("n/c".to_string())
    );
    // Why it is held, beside `paused`.
    assert_eq!(
        read(&mut mgmt, &format!("instances/outstanding/{i}/inert"))
            .await
            .unwrap(),
        Some(json(r#"["services/network"]"#))
    );
    let count = read(
        &mut mgmt,
        &format!("instances/outstanding/{i}/blocks/{b}/observe/count"),
    )
    .await
    .unwrap();
    assert_eq!(number(count.as_ref()), Some(1000), "{count:?}");
    let again = write(
        &mut mgmt,
        &format!("instances/outstanding/{i}/checkpoints"),
        json("{}"),
    )
    .await
    .unwrap();
    let again = read(&mut mgmt, &again).await.unwrap().unwrap();
    assert_eq!(providers(&again), providers(&original));

    // Released: refused, naming the mount; it stays held.
    let refused = write(
        &mut mgmt,
        &format!("instances/outstanding/{i}/paused"),
        Value::Bool(false),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(refused, Error::Conflict { .. })
            && refused.to_string().contains("services/network"),
        "{refused}"
    );
    write(
        &mut mgmt,
        &format!("instances/outstanding/{i}/blocks/{b}/turn"),
        json(r#"{"resume": true}"#),
    )
    .await
    .unwrap();
    let turn = read(
        &mut mgmt,
        &format!("instances/outstanding/{i}/blocks/{b}/turn"),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(field(&turn, "held"), Some(&Value::Bool(true)), "{turn:?}");
    assert_eq!(number(field(&turn, "stamp")), Some(1000), "{turn:?}");
    write(&mut mgmt, &fork, Value::Null).await.unwrap();
}

/// Review of the fix for problem 5, round 2, finding 2: a fork beside
/// `unmounted()` is held for good even when its checkpoint holds no
/// network state at all (one taken beside `unmounted()`, whose listen was
/// refused): restored, it would go live into no network.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unmounted_network_holds_a_fork_without_network_state() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("net.wasm"), net_counter()).unwrap();
    let def = AssemblyDef::from_str(NET).unwrap();
    let (_runtime, mut mgmt) = managed(dir.path(), network::unmounted());
    stopped_and_checkpointed(&mut mgmt, &def).await;
    let checkpoint = read(&mut mgmt, "checkpoints/0").await.unwrap().unwrap();
    let Some(Value::Map(blocks)) = field(&checkpoint, "blocks") else {
        panic!("no blocks: {checkpoint:?}");
    };
    let providers = field(blocks.values().next().unwrap(), "providers");
    assert!(
        !matches!(providers, Some(Value::Map(p)) if p.contains_key("services/network")),
        "{providers:?}"
    );
    let refused = write(&mut mgmt, "instances", restore(0, false))
        .await
        .unwrap_err();
    assert!(
        matches!(refused, Error::Conflict { .. })
            && refused.to_string().contains("services/network"),
        "{refused}"
    );
    let fork = write(&mut mgmt, "instances", restore(0, true))
        .await
        .unwrap();
    assert_eq!(
        read(&mut mgmt, &format!("{fork}/inert")).await.unwrap(),
        Some(json(r#"["services/network"]"#))
    );
    let refused = write(&mut mgmt, &format!("{fork}/paused"), Value::Bool(false))
        .await
        .unwrap_err();
    assert!(matches!(refused, Error::Conflict { .. }), "{refused}");
    write(&mut mgmt, &fork, Value::Null).await.unwrap();
}

/// The listeners a checkpoint's one Block holds in its network state.
fn checkpointed_listeners(checkpoint: &Value) -> usize {
    let Some(Value::Map(blocks)) = field(checkpoint, "blocks") else {
        panic!("no blocks: {checkpoint:?}");
    };
    let block = blocks.values().next().unwrap();
    let listeners = field(block, "providers")
        .and_then(|p| field(p, "services/network"))
        .and_then(|n| field(n, "state"))
        .and_then(|s| field(s, "listeners"));
    match listeners {
        Some(Value::Map(listeners)) => listeners.len(),
        other => panic!("no network state: {other:?} in {block:?}"),
    }
}

/// Review of the fix for problem 5, finding 1: beside `unmounted()`, a
/// held restore that replays its recording to an `until` keeps the
/// network state true — the listener the replayed stretch opened is in
/// the fork's checkpoint, as a live view's would be, not the state the
/// restore imported.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unmounted_network_tracks_what_a_replay_opens() {
    use featherweight_runtime::{host_store, TranscriptMode, TranscriptProvider};
    use std::sync::{Arc, Mutex};
    let dir = tempfile::tempdir().unwrap();
    // It listens only when it first idles, at tick 5000.
    std::fs::write(
        dir.path().join("net.wasm"),
        counter_writing(When::Idle, "tcp/listen", r#"{"port":80}"#),
    )
    .unwrap();
    let def = AssemblyDef::from_str(NET).unwrap();
    let stores: Arc<Mutex<HashMap<String, HostStore>>> = Arc::default();
    let transcripts: Arc<TranscriptProvider> = Arc::new(move |name: &str| {
        Ok(stores
            .lock()
            .unwrap()
            .entry(name.to_string())
            .or_insert_with(|| {
                host_store(
                    structfs_json_store::LogStore::open(
                        structfs_json_store::MemoryAppendBacking::new(),
                    )
                    .unwrap(),
                )
            })
            .clone())
    });
    let saved = dir.path().join("saved");
    {
        // Recorded live: checkpointed at tick 1000, before the listen, and
        // run on past it to a breakpoint at 6000.
        let runtime = Runtime::new(
            RuntimeConfig::new(tokio::runtime::Handle::current())
                .with_transcripts(TranscriptMode::Record(transcripts.clone())),
        );
        let net = NetworkGrant::default()
            .import(tokio::runtime::Handle::current(), &def, dir.path())
            .unwrap();
        let mut mgmt = runtime
            .management_store(dir.path())
            .with_imports(HashMap::from([(network::IMPORT.to_string(), net)]));
        let b = stopped_and_checkpointed(&mut mgmt, &def).await;
        let original = read(&mut mgmt, "checkpoints/0").await.unwrap().unwrap();
        assert_eq!(checkpointed_listeners(&original), 0);
        let at = |rest: &str| format!("instances/outstanding/0/blocks/{b}/{rest}");
        write(&mut mgmt, &at("breakpoints"), json(r#"{"at": 6000}"#))
            .await
            .unwrap();
        write(&mut mgmt, &at("turn"), json(r#"{"resume": true}"#))
            .await
            .unwrap();
        read_until(&mut mgmt, &at("turn"), |turn| {
            field(turn, "hit").is_some() && number(field(turn, "stamp")) == Some(6000)
        })
        .await;
        let held = featherweight::checkpoints::DirLock::take(&saved).unwrap();
        featherweight::checkpoints::export(&mut mgmt, &saved, &held)
            .await
            .unwrap();
        write(&mut mgmt, "instances/outstanding/0", Value::Null)
            .await
            .unwrap();
    }

    let (_runtime, mgmt) = managed(dir.path(), network::unmounted());
    let mut mgmt = mgmt.with_transcripts(transcripts);
    featherweight::checkpoints::import(&mut mgmt, &saved, 0, true)
        .await
        .unwrap();
    let fork = write(
        &mut mgmt,
        "instances",
        json(
            r#"{"from": {"path": "checkpoints/0"}, "start": "held",
                "replay": {"n/c": {"transcript": "n/c", "until": {"stamp": 5500}}}}"#,
        ),
    )
    .await
    .unwrap();
    let i = fork.rsplit('/').next().unwrap().parse::<u64>().unwrap();
    let b = block(&mut mgmt, i).await;
    read_until(
        &mut mgmt,
        &format!("instances/outstanding/{i}/blocks/{b}/turn"),
        |turn| number(field(turn, "stamp")) == Some(5500),
    )
    .await;
    let again = write(
        &mut mgmt,
        &format!("instances/outstanding/{i}/checkpoints"),
        json("{}"),
    )
    .await
    .unwrap();
    let again = read(&mut mgmt, &again).await.unwrap().unwrap();
    assert_eq!(checkpointed_listeners(&again), 1, "{again:?}");
    write(&mut mgmt, &fork, Value::Null).await.unwrap();
}

/// Review of the fix for problem 2, finding 2: two forks of a two-block
/// networked assembly restored at once keep to their own switch scopes,
/// whatever `#n` counts their blocks' keys got: each fork's `a` connects
/// to `b` by name and reaches its own fork's `b`, never the other's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forks_restored_at_once_keep_their_own_scopes() {
    let dir = tempfile::tempdir().unwrap();
    // `b` listens in its first turn; `a` connects to `b:80` each time it
    // idles (every 5000 ticks, for 10 ms), so it retries until `b` is up.
    std::fs::write(dir.path().join("b.wasm"), net_counter()).unwrap();
    std::fs::write(
        dir.path().join("a.wasm"),
        counter_writing(When::Idle, "tcp/connect", r#"{"to":"b:80"}"#),
    )
    .unwrap();
    let def = AssemblyDef::from_str(
        r#"{"assembly":"pair","public":"a","imports":{"net":"the network"},
            "blocks":{"a":{"artifact":"a.wasm","args":["100000000","10"]},
                      "b":{"artifact":"b.wasm","args":["100000000","1000"]}},
            "wiring":["a:/services/network -> $net","b:/services/network -> $net"]}"#,
    )
    .unwrap();
    let grant = NetworkGrant::default();
    let net = grant
        .import(tokio::runtime::Handle::current(), &def, dir.path())
        .unwrap();
    let (_runtime, mut mgmt) = managed(dir.path(), net);
    // Held from the start, `a` given a breakpoint at tick 10 (long before
    // it first idles and connects), released, and checkpointed when `a`
    // stops there; the original never runs on.
    let mut spawn = std::collections::BTreeMap::new();
    spawn.insert("definition".to_string(), def.to_value());
    spawn.insert("start".to_string(), Value::from("held"));
    write(&mut mgmt, "instances", Value::Map(spawn))
        .await
        .unwrap();
    let a = PathComponent::encode("pair/a").to_string();
    write(
        &mut mgmt,
        &format!("instances/outstanding/0/blocks/{a}/breakpoints"),
        json(r#"{"at": 10}"#),
    )
    .await
    .unwrap();
    write(
        &mut mgmt,
        "instances/outstanding/0/paused",
        Value::Bool(false),
    )
    .await
    .unwrap();
    read_until(
        &mut mgmt,
        &format!("instances/outstanding/0/blocks/{a}/turn"),
        |turn| field(turn, "hit").is_some(),
    )
    .await;
    write(&mut mgmt, "instances/outstanding/0/checkpoints", json("{}"))
        .await
        .unwrap();
    // Another definition named `pair`, of `a` alone, spawned held (never
    // run): `pair/a` is counted once more than `pair/b`, so a fork's two
    // blocks get different `#n` counts (`pair/a#3`, `pair/b#2`).
    let mut other = std::collections::BTreeMap::new();
    other.insert(
        "definition".to_string(),
        json(
            r#"{"assembly":"pair","public":"a","imports":{"net":"the network"},
                "blocks":{"a":{"artifact":"a.wasm","args":["1"]}},
                "wiring":["a:/services/network -> $net"]}"#,
        ),
    );
    other.insert("start".to_string(), Value::from("held"));
    write(&mut mgmt, "instances", Value::Map(other))
        .await
        .unwrap();

    // Two held restores at once, whose blocks' key counts may interleave
    // besides.
    let (mut one, mut two) = (mgmt.clone(), mgmt.clone());
    let (first, second) = tokio::join!(
        write(&mut one, "instances", restore(0, true)),
        write(&mut two, "instances", restore(0, true)),
    );
    let forks = [first.unwrap(), second.unwrap()];
    // The first released alone: its `a` connects until its own `b`, live
    // now, has the connection waiting; the other fork's views stay quiet.
    write(
        &mut mgmt,
        &format!("{}/paused", forks[0]),
        Value::Bool(false),
    )
    .await
    .unwrap();
    let forked_a = match read(&mut mgmt, &format!("{}/blocks", forks[0])).await {
        Ok(Some(Value::Map(blocks))) => blocks
            .into_keys()
            .find(|name| PathComponent::key_of(name).is_some_and(|key| key.starts_with("pair/a")))
            .unwrap(),
        other => panic!("the fork's blocks: {other:?}"),
    };
    write(
        &mut mgmt,
        &format!("{}/blocks/{forked_a}/turn", forks[0]),
        json(r#"{"resume": true}"#),
    )
    .await
    .unwrap();
    let pending = |observation: &structfs_net::Observation| -> u64 {
        listeners(observation)
            .iter()
            .map(|listener| number(field(listener, "pending")).unwrap_or(0))
            .sum()
    };
    let conns = |observation: &structfs_net::Observation| -> usize {
        match field(&observation.to_value(), "tcp").and_then(|tcp| field(tcp, "conns")) {
            Some(Value::Map(conns)) => conns.len(),
            _ => 0,
        }
    };
    // Each fork's views, named by its blocks' keys from the top assembly
    // (`a#3`, `b#2`: their counts disagree, by the other definition).
    let mut views = Vec::new();
    for fork in &forks {
        let Ok(Some(Value::Map(blocks))) = read(&mut mgmt, &format!("{fork}/blocks")).await else {
            panic!("{fork}'s blocks");
        };
        let keys: Vec<String> = blocks
            .keys()
            .map(|name| {
                let key = PathComponent::key_of(name).unwrap();
                key.strip_prefix("pair/").unwrap().to_string()
            })
            .collect();
        let view = |block: &str| {
            keys.iter()
                .find(|key| key.starts_with(block))
                .unwrap()
                .clone()
        };
        views.push((view("a#"), view("b#")));
    }
    let (live, quiet) = (&views[0], &views[1]);
    assert!(
        views.iter().any(|(a, b)| a[1..] != b[1..]),
        "one fork's counts disagree: {views:?}"
    );
    // The released fork's `b` gets its own `a`'s connections; the other
    // fork's blocks, and the original's `b`, see none.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let observed = grant.observer().observations();
        if pending(&observed[&live.1]) > 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no connection reached {}: {observed:?}",
            live.1
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let observed = grant.observer().observations();
    assert!(conns(&observed[&live.0]) > 0, "{observed:?}");
    assert_eq!(conns(&observed[&quiet.0]), 0, "{observed:?}");
    assert_eq!(pending(&observed[&quiet.1]), 0, "{observed:?}");
    assert_eq!(pending(&observed["b"]), 0, "{observed:?}");
    for fork in forks {
        write(&mut mgmt, &fork, Value::Null).await.unwrap();
    }
}
