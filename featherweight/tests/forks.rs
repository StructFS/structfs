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

/// The runtime's `turn-counter` fixture, its first turn also listening on
/// `services/network` port 80: a turn-driven, checkpointable Block whose
/// checkpoints hold network state.
fn net_counter() -> String {
    let wat = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/turn-counter.wat"),
    )
    .unwrap();
    let data = r#"  (data (i32.const 1840) "services/peer/count")"#;
    let init = "  (func $init\n";
    assert!(wat.contains(data) && wat.contains(init));
    wat.replace(
        data,
        &format!(
            "{data}\n  (data (i32.const 1900) \"services/network/tcp/listen\")\n  \
             (data (i32.const 1940) \"{{\\22port\\22:80}}\")"
        ),
    )
    .replace(
        init,
        &format!(
            "{init}    (drop (call $wr (i32.const 1900) (i32.const 27) (i32.const 1940) \
             (i32.const 11)))\n"
        ),
    )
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
