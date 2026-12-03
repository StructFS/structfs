//! The network grant end to end (spec 15): native blocks granted `$net`
//! listen, arm watches on `ready` paths, park on the mailbox and echo —
//! reached from a host TCP client through the edge and a published port,
//! and from another block over the switch by name. Recorded runs replay
//! with nothing mounted; a seek's handoff resets connections and re-binds
//! listeners (or loses them); an ungranted block is refused.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use featherweight::network::{self, NetworkGrant, Publication};
use featherweight_runtime::protocol::{ok_absent, EventEnvelope};
use featherweight_runtime::{
    host_store, AssemblyDef, BlockState, BlockView, ErrorKind, HostStore, Namespace, NativeBlock,
    Runtime, RuntimeConfig, TranscriptMode, TranscriptProvider,
};
use structfs_core_store::{Error, Path, Reader, Record, Reference, Value, Writer};
use structfs_json_store::{LogStore, MemoryAppendBacking};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type Seen = Arc<Mutex<Vec<String>>>;

fn at(text: &str) -> Path {
    Path::parse(text).unwrap()
}

fn net(rest: &str) -> String {
    format!("services/network/{rest}")
}

fn map<const N: usize>(entries: [(&str, Value); N]) -> Value {
    Value::Map(
        entries
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect::<BTreeMap<_, _>>(),
    )
}

fn read(ns: &mut Namespace, path: &str) -> Result<Option<Value>, Error> {
    ns.read(&at(path))?
        .map(|record| record.into_value(&structfs_serde_store::MultiCodec::standard()))
        .transpose()
}

fn write(ns: &mut Namespace, path: &str, value: Value) -> Result<Path, Error> {
    ns.write(&at(path), Record::parsed(value))
}

fn field(node: &Option<Value>, key: &str) -> String {
    match node.as_ref().and_then(|n| n.get(&at(key))) {
        Some(Value::String(s)) => s.clone(),
        other => format!("{other:?}"),
    }
}

fn label(error: &Error) -> &'static str {
    ErrorKind::of(error).label()
}

fn arm(ns: &mut Namespace, path: &str, tag: &str) -> Result<(), Error> {
    write(
        ns,
        "iso/watches",
        map([("path", Value::from(path)), ("tag", Value::from(tag))]),
    )?;
    Ok(())
}

/// Listens on `config/port`, then serves from the mailbox alone: a watch
/// on the listener's `ready` accepts, a watch on each connection's
/// `ready/read` echoes, and EOF closes. Ends after `config/conns`
/// connections.
struct EchoServer {
    seen: Seen,
}

impl EchoServer {
    fn note(&self, line: impl Into<String>) {
        self.seen.lock().unwrap().push(line.into());
    }
}

impl NativeBlock for EchoServer {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        let port = read(ns, "config/port")?.unwrap_or(Value::from(80i64));
        let conns = match read(ns, "config/conns")? {
            Some(Value::Integer(n)) => n,
            _ => 1,
        };
        let listener = write(ns, &net("tcp/listen"), map([("port", port)]))?.to_string();
        self.note(format!("listening at {listener}"));
        arm(ns, &format!("{listener}/ready"), "accept")?;
        let mut done = 0;
        loop {
            let Some(event) = read(ns, "iso/server/requests")? else {
                break;
            };
            match EventEnvelope::from_value(&event)? {
                EventEnvelope::Shutdown => break,
                EventEnvelope::Request(request) => {
                    write(ns, &request.respond_to.to_string(), ok_absent())?;
                }
                EventEnvelope::Ready { tag, error, .. } => {
                    if let Some(error) = error {
                        self.note(format!("watch {tag:?} failed: {error:?}"));
                        continue;
                    }
                    let Value::String(tag) = tag else { continue };
                    if tag == "accept" {
                        while let Some(link) = read(ns, &format!("{listener}/accept"))? {
                            let reference = Reference::from_value(&link).expect("a link");
                            let conn = net(&reference.path);
                            // The guest's own view of its address, never
                            // the host's.
                            let local = read(ns, &format!("{conn}/local"))?;
                            self.note(format!("accepted {} at {local:?}", reference.path));
                            arm(ns, &format!("{conn}/ready/read"), &conn)?;
                        }
                        arm(ns, &format!("{listener}/ready"), "accept")?;
                        continue;
                    }
                    let conn = tag;
                    match read(ns, &format!("{conn}/rx/65536"))? {
                        Some(Value::Bytes(bytes)) if bytes.is_empty() => {
                            self.note("eof");
                            write(ns, &conn, Value::Null)?;
                            done += 1;
                            if done == conns {
                                break;
                            }
                        }
                        Some(Value::Bytes(bytes)) => {
                            self.note(format!("echo {}", String::from_utf8_lossy(&bytes)));
                            write(ns, &format!("{conn}/tx"), Value::Bytes(bytes))?;
                            arm(ns, &format!("{conn}/ready/read"), &conn)?;
                        }
                        _ => arm(ns, &format!("{conn}/ready/read"), &conn)?,
                    }
                }
                _ => {}
            }
        }
        write(ns, "iso/shutdown/complete", Value::map())?;
        Ok(())
    }
}

/// Echo with one watch, on `tcp/ready/wait` (the aggregate lens), armed
/// before it listens; serves what `tcp/ready` lists; ends after
/// `config/conns` connections end.
struct OneWatchEcho {
    seen: Seen,
}

impl NativeBlock for OneWatchEcho {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        let port = read(ns, "config/port")?.unwrap_or(Value::from(7i64));
        let conns = match read(ns, "config/conns")? {
            Some(Value::Integer(n)) => n,
            _ => 1,
        };
        // Armed first: whatever arrives as the listener opens wakes it.
        arm(ns, &net("tcp/ready/wait"), "net")?;
        let listener = write(ns, &net("tcp/listen"), map([("port", port)]))?.to_string();
        let mut done = 0;
        loop {
            let Some(event) = read(ns, "iso/server/requests")? else {
                break;
            };
            match EventEnvelope::from_value(&event)? {
                EventEnvelope::Shutdown => break,
                EventEnvelope::Request(request) => {
                    write(ns, &request.respond_to.to_string(), ok_absent())?;
                }
                EventEnvelope::Ready { .. } => {
                    let ready = read(ns, &net("tcp/ready"))?;
                    let accepts = matches!(
                        ready.as_ref().and_then(|r| r.get(&at("listeners"))),
                        Some(Value::Map(listeners)) if !listeners.is_empty()
                    );
                    if accepts {
                        while let Some(link) = read(ns, &format!("{listener}/accept"))? {
                            let path = Reference::from_value(&link).expect("a link").path;
                            self.seen.lock().unwrap().push(format!("accepted {path}"));
                        }
                    }
                    let conns_ready = match ready.as_ref().and_then(|r| r.get(&at("conns"))) {
                        Some(Value::Map(conns)) => conns.keys().cloned().collect(),
                        _ => Vec::new(),
                    };
                    for id in conns_ready {
                        let conn = net(&format!("tcp/conns/{id}"));
                        match read(ns, &format!("{conn}/rx/65536"))? {
                            Some(Value::Bytes(bytes)) if bytes.is_empty() => {
                                write(ns, &conn, Value::Null)?;
                                done += 1;
                            }
                            Some(Value::Bytes(bytes)) => {
                                self.seen
                                    .lock()
                                    .unwrap()
                                    .push(format!("echo {}", String::from_utf8_lossy(&bytes)));
                                write(ns, &format!("{conn}/tx"), Value::Bytes(bytes))?;
                            }
                            _ => {}
                        }
                    }
                    if done == conns {
                        break;
                    }
                    arm(ns, &net("tcp/ready/wait"), "net")?;
                }
                _ => {}
            }
        }
        write(ns, "iso/shutdown/complete", Value::map())?;
        Ok(())
    }
}

/// Connects to `echo:7` over the switch (retrying until the server
/// listens), sends `ping`, half-closes, and reads the echo to EOF.
struct Client {
    seen: Seen,
}

impl NativeBlock for Client {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        let conn = loop {
            let conn = write(
                ns,
                &net("tcp/connect"),
                map([("to", Value::from("echo:7"))]),
            )?;
            let conn = conn.to_string();
            let node = read(ns, &format!("{conn}/ready/write"))?;
            if field(&node, "state") == "open" {
                break conn;
            }
            write(ns, &conn, Value::Null)?;
            read(ns, "iso/time/after/10")?;
        };
        write(ns, &format!("{conn}/tx"), Value::from("ping"))?;
        write(ns, &format!("{conn}/shutdown"), Value::Null)?;
        let mut got = Vec::new();
        loop {
            read(ns, &format!("{conn}/ready/read"))?;
            match read(ns, &format!("{conn}/rx/100"))? {
                Some(Value::Bytes(bytes)) if bytes.is_empty() => break,
                Some(Value::Bytes(bytes)) => got.extend(bytes),
                _ => {}
            }
        }
        let remote = read(ns, &format!("{conn}/remote"))?;
        self.seen.lock().unwrap().push(format!(
            "client got {} from {remote:?}",
            String::from_utf8_lossy(&got)
        ));
        write(ns, &conn, Value::Null)?;
        Ok(())
    }
}

fn runtime(seen: &Seen, mode: TranscriptMode) -> Runtime {
    runtime_with(seen, mode, false)
}

/// [`runtime`], keeping effect payloads on recorded transcripts when
/// `effect_payloads`.
fn runtime_with(seen: &Seen, mode: TranscriptMode, effect_payloads: bool) -> Runtime {
    let config = RuntimeConfig::new(tokio::runtime::Handle::current())
        .with_transcripts(mode)
        .with_effect_payloads(effect_payloads);
    Runtime::new(with_builtins(config, seen))
}

/// `config` with every test block registered as a builtin.
fn with_builtins(mut config: RuntimeConfig, seen: &Seen) -> RuntimeConfig {
    for name in [
        "echo",
        "client",
        "seeker",
        "parker",
        "netparent",
        "netkid",
        "quitter",
        "waiter",
        "namer",
        "prober",
        "onewatch",
        "needy",
    ] {
        let seen = seen.clone();
        config.register_builtin(
            name,
            Arc::new(move || -> Box<dyn NativeBlock> {
                let seen = seen.clone();
                match name {
                    "echo" => Box::new(EchoServer { seen }),
                    "client" => Box::new(Client { seen }),
                    "seeker" => Box::new(Seeker { seen }),
                    "parker" => Box::new(Parker { seen }),
                    "netparent" => Box::new(NetParent { seen }),
                    "netkid" => Box::new(NetKid { seen }),
                    "quitter" => Box::new(Quitter { seen }),
                    "waiter" => Box::new(Waiter { seen }),
                    "namer" => Box::new(Namer { seen }),
                    "onewatch" => Box::new(OneWatchEcho { seen }),
                    "needy" => Box::new(Needy { seen }),
                    _ => Box::new(Prober { seen }),
                }
            }),
        );
    }
    config
}

async fn run(runtime: &Runtime, def: &str, imports: HashMap<String, HostStore>) -> BlockView {
    let def = AssemblyDef::from_str(def).unwrap();
    let assembly = runtime
        .instantiate(&def, imports, &std::env::temp_dir())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), assembly.wait_public_terminal())
        .await
        .expect("the public block finished");
    assembly.shutdown(Duration::from_secs(5)).await;
    let public = assembly.public_cell();
    assert_eq!(
        public.state(),
        BlockState::Stopped,
        "{:?}",
        public.last_error()
    );
    public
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

/// The seek horizon just before the first operation on `path`: a count of
/// operation entries, as a session log's horizons are (class records —
/// pinned descriptors — occupy no index).
fn horizon_at(entries: &[Value], path: &str) -> u64 {
    entries
        .iter()
        .filter(|entry| entry.get(&at("op")) != Some(&Value::from("class")))
        .position(|entry| entry.get(&at("path")) == Some(&Value::from(path)))
        .unwrap() as u64
}

/// Transcripts as `fw --record` keeps them: one JSONL file per block in
/// `dir`, so a recording's size is what lands on disk.
fn file_transcripts(dir: &std::path::Path) -> Arc<TranscriptProvider> {
    let dir = dir.to_path_buf();
    Arc::new(move |name: &str| {
        let file = dir.join(format!("{}.jsonl", name.replace('/', "_")));
        Ok(host_store(LogStore::open(
            structfs_json_store::JsonlFileBacking::new(file),
        )?))
    })
}

/// A recorded transcript's size: its entry count and its bytes on disk.
async fn transcript_size(
    provider: &Arc<TranscriptProvider>,
    dir: &std::path::Path,
    key: &str,
) -> (usize, u64) {
    let entries = featherweight_runtime::transcript::read_log(&provider(key).unwrap())
        .await
        .unwrap();
    let file = dir.join(format!("{}.jsonl", key.replace('/', "_")));
    (entries.len(), std::fs::metadata(file).unwrap().len())
}

/// A host port nothing listens on (bound, then released).
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn grant(publish: &[(u16, u16)]) -> NetworkGrant {
    NetworkGrant::new(
        publish
            .iter()
            .map(|(guest, host)| Publication {
                block: None,
                guest: *guest,
                host: format!("127.0.0.1:{host}"),
            })
            .collect(),
        Vec::new(),
    )
}

/// `$net` for the assembly `def`.
fn net_import(grant: &NetworkGrant, def: &str) -> HashMap<String, HostStore> {
    let def = AssemblyDef::from_str(def).unwrap();
    HashMap::from([(
        network::IMPORT.to_string(),
        grant
            .import(
                tokio::runtime::Handle::current(),
                &def,
                &std::env::temp_dir(),
            )
            .unwrap(),
    )])
}

const SERVED: &str = r#"{
    "assembly": "served",
    "blocks": {"echo": "builtin:echo"},
    "public": "echo",
    "imports": {"net": "the network"},
    "wiring": ["echo:/services/network -> $net"],
    "config": {"echo": {"port": 80, "conns": 1}}
}"#;

/// Record SERVED while a host TCP client sends `hello` through the edge at
/// the published port, reads the echo and closes; what the block noted.
async fn record_an_echo(provider: &Arc<TranscriptProvider>, effect_payloads: bool) -> Vec<String> {
    let port = free_port();
    let recorded: Seen = Arc::default();
    let rt = runtime_with(
        &recorded,
        TranscriptMode::Record(provider.clone()),
        effect_payloads,
    );
    let def = AssemblyDef::from_str(SERVED).unwrap();
    let assembly = rt
        .instantiate(
            &def,
            net_import(&grant(&[(80, port)]), SERVED),
            &std::env::temp_dir(),
        )
        .unwrap();

    let mut stream = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                Ok(stream) => return stream,
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .expect("the block listens on its published port");
    stream.write_all(b"hello").await.unwrap();
    let mut echoed = [0u8; 5];
    stream.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"hello");
    stream.shutdown().await.unwrap();
    let mut rest = Vec::new();
    stream.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty(), "the block closed after EOF");

    tokio::time::timeout(Duration::from_secs(10), assembly.wait_public_terminal())
        .await
        .expect("the echo block finished");
    assembly.shutdown(Duration::from_secs(5)).await;
    assert_eq!(assembly.public_cell().state(), BlockState::Stopped);
    drop(assembly);
    let recorded = recorded.lock().unwrap().clone();
    assert_eq!(
        recorded,
        [
            "listening at services/network/tcp/listeners/0",
            "accepted tcp/conns/0 at Some(String(\"echo:80\"))",
            "echo hello",
            "eof"
        ]
    );
    recorded
}

/// Replay SERVED from `provider` with `$net` unmounted (every operation but
/// its descriptors would be refused): the block must see what it saw live.
async fn replay_the_echo(provider: Arc<TranscriptProvider>, recorded: &[String]) {
    let replayed: Seen = Arc::default();
    run(
        &runtime(&replayed, TranscriptMode::Replay(provider)),
        SERVED,
        HashMap::from([(network::IMPORT.to_string(), network::unmounted())]),
    )
    .await;
    assert_eq!(*replayed.lock().unwrap(), recorded);
}

/// (a) A host TCP client reaches the block through the edge at its
/// published port; (c) the recorded run replays with nothing mounted and
/// the block sees exactly what it saw live.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_client_reaches_a_published_block_and_the_run_replays() {
    let dir = tempfile::tempdir().unwrap();
    let provider = file_transcripts(dir.path());
    let recorded = record_an_echo(&provider, false).await;
    let (entries, bytes) = transcript_size(&provider, dir.path(), "served/echo").await;
    eprintln!("echo transcript: {entries} entries, {bytes} bytes");
    // Effects (`listen`, `tx`, close) are acknowledged with a digest, never
    // their payloads.
    let log = featherweight_runtime::transcript::read_log(&provider("served/echo").unwrap())
        .await
        .unwrap();
    assert!(log.iter().all(|entry| entry.get(&at("payload")).is_none()));
    replay_the_echo(provider, &recorded).await;
}

/// With effect payloads kept, the network's `effect` writes (`tx`,
/// `listen`) carry their payloads for inspection — and the run replays the
/// same, since replay never reads them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn kept_effect_payloads_are_for_inspection_only() {
    let dir = tempfile::tempdir().unwrap();
    let provider = file_transcripts(dir.path());
    let recorded = record_an_echo(&provider, true).await;
    let (entries, bytes) = transcript_size(&provider, dir.path(), "served/echo").await;
    eprintln!("echo transcript with effect payloads: {entries} entries, {bytes} bytes");
    let log = featherweight_runtime::transcript::read_log(&provider("served/echo").unwrap())
        .await
        .unwrap();
    let payload = |path: &str| {
        log.iter()
            .find(|entry| entry.get(&at("path")) == Some(&Value::from(path)))
            .and_then(|entry| entry.get(&at("payload/parsed")).cloned())
    };
    assert_eq!(
        payload("services/network/tcp/conns/0/tx"),
        Some(Value::Bytes(b"hello".to_vec()))
    );
    assert!(payload("services/network/tcp/listen").is_some());
    // An input declares no payload to keep: the request read has none.
    assert_eq!(payload("config/port"), None);
    replay_the_echo(provider, &recorded).await;
}

/// (b) Two blocks of one assembly over the switch, by block name; the
/// server starts with the assembly because it is granted the network.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blocks_reach_each_other_over_the_switch_by_name() {
    let seen: Seen = Arc::default();
    let def = r#"{
        "assembly": "pair",
        "blocks": {"client": "builtin:client", "echo": "builtin:echo"},
        "public": "client",
        "imports": {"net": "the network"},
        "wiring": ["client:/services/network -> $net", "echo:/services/network -> $net"],
        "config": {"echo": {"port": 7, "conns": 1}}
    }"#;
    run(
        &runtime(&seen, TranscriptMode::Off),
        def,
        net_import(&grant(&[]), def),
    )
    .await;
    let seen = seen.lock().unwrap().clone();
    assert!(
        seen.contains(&"client got ping from Some(String(\"echo:7\"))".to_string()),
        "{seen:#?}"
    );
    assert!(seen.contains(&"echo ping".to_string()), "{seen:#?}");
}

/// One watch serves a server: an echo armed on `tcp/ready/wait` before it
/// listens hears the client that retries until it is up, and its echo.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_aggregate_watch_serves_a_retrying_client() {
    let seen: Seen = Arc::default();
    let def = r#"{
        "assembly": "onewatch",
        "blocks": {"client": "builtin:client", "echo": "builtin:onewatch"},
        "public": "client",
        "imports": {"net": "the network"},
        "wiring": ["client:/services/network -> $net", "echo:/services/network -> $net"],
        "config": {"echo": {"port": 7, "conns": 1}}
    }"#;
    run(
        &runtime(&seen, TranscriptMode::Off),
        def,
        net_import(&grant(&[]), def),
    )
    .await;
    let seen = seen.lock().unwrap().clone();
    assert!(
        seen.contains(&"client got ping from Some(String(\"echo:7\"))".to_string()),
        "{seen:#?}"
    );
    assert!(seen.contains(&"echo ping".to_string()), "{seen:#?}");
}

/// Opens a switch listener (port 7), a published one (port 80), connects
/// to itself and accepts; then reads `iso/random/uuid` — the seek horizon
/// — and reports what its handles are, and whether a new connection works.
struct Seeker {
    seen: Seen,
}

impl NativeBlock for Seeker {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        let note = |line: String| self.seen.lock().unwrap().push(line);
        let local = write(ns, &net("tcp/listen"), map([("port", Value::from(7i64))]))?;
        let published = write(ns, &net("tcp/listen"), map([("port", Value::from(80i64))]))?;
        let dialed = write(
            ns,
            &net("tcp/connect"),
            map([("to", Value::from("127.0.0.1:7"))]),
        )?;
        read(ns, &format!("{local}/ready"))?;
        let accepted = read(ns, &format!("{local}/accept"))?.expect("a pending connection");
        let accepted = net(&Reference::from_value(&accepted).unwrap().path);
        // The horizon: everything above replays, everything below is live.
        read(ns, "iso/random/uuid")?;
        for handle in [
            &dialed.to_string(),
            &accepted,
            &local.to_string(),
            &published.to_string(),
        ] {
            let node = read(ns, handle)?;
            note(format!("{handle}: {}", field(&node, "state")));
        }
        match read(ns, &format!("{dialed}/rx/10")) {
            Ok(answer) => note(format!("rx: {answer:?}")),
            Err(error) => note(format!("rx: {}", label(&error))),
        }
        let again = write(
            ns,
            &net("tcp/connect"),
            map([("to", Value::from("127.0.0.1:7"))]),
        )?;
        read(ns, &format!("{local}/ready"))?;
        let link = read(ns, &format!("{local}/accept"))?.expect("a pending connection");
        note(format!(
            "again {again} accepted {}",
            Reference::from_value(&link).unwrap().path
        ));
        Ok(())
    }
}

const SEEKING: &str = r#"{
    "assembly": "seek",
    "blocks": {"seeker": "builtin:seeker"},
    "public": "seeker",
    "imports": {"net": "the network"},
    "wiring": ["seeker:/services/network -> $net"]
}"#;

/// (d) The seek rule: a prefix that wrote into the network is not refused;
/// at the handoff its connections read `reset` (their I/O `Conflict`), its
/// switch listener is re-bound and keeps its id, its published listener —
/// whose host port is now taken — is `lost`, and new handles never reuse
/// an id the block holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_seek_resets_connections_and_rebinds_or_loses_listeners() {
    let port = free_port();
    let provider = transcripts();
    let live: Seen = Arc::default();
    run(
        &runtime(&live, TranscriptMode::Record(provider.clone())),
        SEEKING,
        net_import(&grant(&[(80, port)]), SEEKING),
    )
    .await;
    let handles = [
        "services/network/tcp/conns/0",
        "services/network/tcp/conns/1",
        "services/network/tcp/listeners/0",
        "services/network/tcp/listeners/1",
    ];
    let expect = |states: [&str; 4], rx: &str| {
        let mut lines: Vec<String> = handles
            .iter()
            .zip(states)
            .map(|(handle, state)| format!("{handle}: {state}"))
            .collect();
        lines.push(format!("rx: {rx}"));
        lines.push("again services/network/tcp/conns/2 accepted tcp/conns/3".to_string());
        lines
    };
    assert_eq!(
        *live.lock().unwrap(),
        expect(["open", "open", "listening", "listening"], "None")
    );

    // The horizon is the uuid read: replay what came before it.
    let entries = featherweight_runtime::transcript::read_log(&provider("seek/seeker").unwrap())
        .await
        .unwrap();
    let horizon = horizon_at(&entries, "iso/random/uuid");

    // The published host port is someone else's now (once the recorded
    // run's edge has let go of it).
    let _squatter = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match std::net::TcpListener::bind(("127.0.0.1", port)) {
                Ok(listener) => return listener,
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .expect("the recorded run released its published port");
    let sought: Seen = Arc::default();
    run(
        &runtime(
            &sought,
            TranscriptMode::Seek {
                provider,
                to: Arc::new(move |_: &str| Some(horizon)),
            },
        ),
        SEEKING,
        net_import(&grant(&[(80, port)]), SEEKING),
    )
    .await;
    assert_eq!(
        *sought.lock().unwrap(),
        expect(["reset", "reset", "listening", "lost"], "conflict")
    );
}

/// Arms a watch on an accepted connection's `ready/read`, a timer, and a
/// watch on `iso/time/after`; lets one watch fire and cancels another; then
/// reads `iso/random/uuid` — the seek horizon — and, without re-arming
/// anything, parks on the mailbox until every armed wakeup arrives.
struct Parker {
    seen: Seen,
}

impl NativeBlock for Parker {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        let note = |line: String| self.seen.lock().unwrap().push(line);
        let local = write(ns, &net("tcp/listen"), map([("port", Value::from(7i64))]))?;
        let dialed = write(
            ns,
            &net("tcp/connect"),
            map([("to", Value::from("127.0.0.1:7"))]),
        )?;
        read(ns, &format!("{local}/ready"))?;
        let accepted = read(ns, &format!("{local}/accept"))?.expect("a pending connection");
        let accepted = net(&Reference::from_value(&accepted).unwrap().path);
        arm(ns, &format!("{accepted}/ready/read"), "conn")?;
        // Fires, and is read, inside the prefix: never again.
        arm(ns, "iso/time/after/1", "early")?;
        let early = read(ns, "iso/server/requests")?;
        note(format!("prefix event {}", field(&early, "tag")));
        // Cancelled inside the prefix: never fires.
        arm(ns, "iso/time/after/60000", "cancelled")?;
        write(ns, "iso/watches/2", Value::Null)?;
        arm(ns, "iso/time/after/300", "after")?;
        write(
            ns,
            "iso/timers",
            map([("ms", Value::from(300i64)), ("tag", Value::from("timer"))]),
        )?;
        // The horizon: everything above replays, everything below is live.
        read(ns, "iso/random/uuid")?;
        // The prefix's watch and timer are armed under the ids it saw.
        note(format!(
            "watch 3 {:?}, timer 0 armed {}",
            read(ns, "iso/watches/3/tag")?,
            read(ns, "iso/timers")?.is_some_and(|t| t.get(&at("0")).is_some())
        ));
        match write(ns, &format!("{dialed}/tx"), Value::from("ping")) {
            Ok(_) => note("tx ok".into()),
            Err(error) => note(format!("tx {}", label(&error))),
        }
        let fresh = write(
            ns,
            "iso/watches",
            map([
                ("path", Value::from("iso/time/after/1")),
                ("tag", Value::from("new")),
            ]),
        )?;
        note(format!("new {fresh}"));
        let mut tags = Vec::new();
        while tags.len() < 4 {
            let event = read(ns, "iso/server/requests")?.expect("an event");
            let mut tag = field(&Some(event.clone()), "tag");
            if event.get(&at("error")).is_some() {
                tag.push_str(" (error)");
            }
            tags.push(tag);
        }
        tags.sort();
        note(format!("events {}", tags.join(", ")));
        Ok(())
    }
}

const PARKED: &str = r#"{
    "assembly": "parked",
    "blocks": {"parker": "builtin:parker"},
    "public": "parker",
    "imports": {"net": "the network"},
    "wiring": ["parker:/services/network -> $net"]
}"#;

/// Watches and timers armed in a seek's prefix are re-armed at the
/// handoff, under the ids the block holds: a block parked on its mailbox
/// receives its wakeups without re-arming — the reset connection's watch
/// at once — while a watch that fired (and was read) or was cancelled in
/// the prefix stays gone, and new ids continue past the prefix's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_seek_rearms_the_prefixs_watches_and_timers() {
    let provider = transcripts();
    let live: Seen = Arc::default();
    run(
        &runtime(&live, TranscriptMode::Record(provider.clone())),
        PARKED,
        net_import(&grant(&[]), PARKED),
    )
    .await;
    let expect = |tx: &str| {
        vec![
            "prefix event early".to_string(),
            "watch 3 Some(String(\"after\")), timer 0 armed true".to_string(),
            format!("tx {tx}"),
            "new iso/watches/4".to_string(),
            "events after, conn, new, timer".to_string(),
        ]
    };
    assert_eq!(*live.lock().unwrap(), expect("ok"));

    let entries = featherweight_runtime::transcript::read_log(&provider("parked/parker").unwrap())
        .await
        .unwrap();
    let horizon = horizon_at(&entries, "iso/random/uuid");
    let sought: Seen = Arc::default();
    run(
        &runtime(
            &sought,
            TranscriptMode::Seek {
                provider,
                to: Arc::new(move |_: &str| Some(horizon)),
            },
        ),
        PARKED,
        net_import(&grant(&[]), PARKED),
    )
    .await;
    assert_eq!(*sought.lock().unwrap(), expect("conflict"));
}

/// Listens on port 9, then spawns a child granted its `services/network`;
/// the child lists the parent's listeners and dials the parent's loopback.
/// The parent accepts the child's connection in its own view.
struct NetParent {
    seen: Seen,
}

impl NativeBlock for NetParent {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        let note = |line: String| self.seen.lock().unwrap().push(line);
        let listener = write(ns, &net("tcp/listen"), map([("port", Value::from(9i64))]))?;
        let request = map([
            (
                "definition",
                map([
                    ("assembly", Value::from("kid")),
                    ("blocks", map([("kid", Value::from("builtin:netkid"))])),
                    ("public", Value::from("kid")),
                    (
                        "imports",
                        map([("net", Value::from("the spawner's network"))]),
                    ),
                    (
                        "wiring",
                        Value::Array(vec![Value::from("kid:/services/network -> $net")]),
                    ),
                ]),
            ),
            ("grants", map([("net", Value::from("services/network"))])),
        ]);
        let child = write(ns, "iso/proc", request)?;
        read(ns, &format!("{child}/wait"))?;
        read(ns, &format!("{listener}/ready"))?;
        let accepted = read(ns, &format!("{listener}/accept"))?.expect("the child's connection");
        note(format!(
            "parent accepted {}",
            Reference::from_value(&accepted).unwrap().path
        ));
        let conns = read(ns, &net("tcp/conns"))?;
        let Some(Value::Map(conns)) = conns else {
            panic!("conns is a map: {conns:?}")
        };
        note(format!(
            "parent conns {}",
            conns.keys().cloned().collect::<Vec<_>>().join(",")
        ));
        write(ns, &child.to_string(), Value::Null)?;
        Ok(())
    }
}

/// The spawned child: sees its parent's listener and dials it.
struct NetKid {
    seen: Seen,
}

impl NativeBlock for NetKid {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        let note = |line: String| self.seen.lock().unwrap().push(line);
        let listeners = read(ns, &net("tcp/listeners"))?;
        let Some(Value::Map(listeners)) = listeners else {
            panic!("listeners is a map: {listeners:?}")
        };
        note(format!(
            "kid sees listeners {}",
            listeners.keys().cloned().collect::<Vec<_>>().join(",")
        ));
        let conn = write(
            ns,
            &net("tcp/connect"),
            map([("to", Value::from("127.0.0.1:9"))]),
        )?;
        let node = read(ns, &format!("{conn}/ready/write"))?;
        note(format!("kid dialed {conn}: {}", field(&node, "state")));
        Ok(())
    }
}

/// A spawn-time grant of `services/network` hands the child the spawner's
/// own view: its handles, its loopback, one id space.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_spawned_child_granted_the_network_shares_the_spawners_view() {
    let seen: Seen = Arc::default();
    let def = r#"{
        "assembly": "spawning",
        "blocks": {"parent": {"artifact": "builtin:netparent", "spawn": true}},
        "public": "parent",
        "imports": {"net": "the network"},
        "wiring": ["parent:/services/network -> $net"]
    }"#;
    run(
        &runtime(&seen, TranscriptMode::Off),
        def,
        net_import(&grant(&[]), def),
    )
    .await;
    assert_eq!(
        *seen.lock().unwrap(),
        [
            "kid sees listeners 0",
            "kid dialed services/network/tcp/conns/0: open",
            "parent accepted tcp/conns/1",
            "parent conns 0,1",
        ]
    );
}

/// Listens on (published) port 80, says so, and exits at once.
struct Quitter {
    seen: Seen,
}

impl NativeBlock for Quitter {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        write(ns, &net("tcp/listen"), map([("port", Value::from(80i64))]))?;
        self.seen.lock().unwrap().push("srv listening".into());
        Ok(())
    }
}

/// Keeps the assembly alive until the test says `done`.
struct Waiter {
    seen: Seen,
}

impl NativeBlock for Waiter {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        while !self.seen.lock().unwrap().iter().any(|line| line == "done") {
            read(ns, "iso/time/after/10")?;
        }
        Ok(())
    }
}

const QUITTING: &str = r#"{
    "assembly": "quitting",
    "blocks": {"main": "builtin:waiter", "srv": "builtin:quitter"},
    "public": "main",
    "imports": {"net": "the network"},
    "wiring": ["srv:/services/network -> $net"]
}"#;

/// A networked block that stops releases what it held — while its
/// assembly runs on: its published host port refuses connections.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stopped_block_frees_its_published_port() {
    let port = free_port();
    let seen: Seen = Arc::default();
    let grant = NetworkGrant::new(
        vec![Publication {
            block: Some("srv".into()),
            guest: 80,
            host: format!("127.0.0.1:{port}"),
        }],
        Vec::new(),
    );
    let def = AssemblyDef::from_str(QUITTING).unwrap();
    let assembly = runtime(&seen, TranscriptMode::Off)
        .instantiate(&def, net_import(&grant, QUITTING), &std::env::temp_dir())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !seen.lock().unwrap().iter().any(|l| l == "srv listening") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Listening, then stopped: the port is soon refused for good.
        while tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the stopped block's host port was released");
    assert_eq!(assembly.public_cell().state(), BlockState::Running);
    seen.lock().unwrap().push("done".into());
    tokio::time::timeout(Duration::from_secs(10), assembly.wait_public_terminal())
        .await
        .unwrap();
    assembly.shutdown(Duration::from_secs(5)).await;
}

/// Listens on port 80 and notes whether it could and whether the
/// listener is published, under its block id.
struct Namer {
    seen: Seen,
}

impl NativeBlock for Namer {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        let id = field(&read(ns, "iso/self")?, "id");
        let line = match write(ns, &net("tcp/listen"), map([("port", Value::from(80i64))])) {
            Ok(listener) => format!(
                "{id} listening, published {:?}",
                read(ns, &format!("{listener}/published"))?
            ),
            Err(error) => format!("{id} refused: {}", label(&error)),
        };
        self.seen.lock().unwrap().push(line);
        Ok(())
    }
}

/// A synchronous embedder on a standalone runtime gives the network grant
/// the runtime's own executor (`Runtime::handle`): from a plain thread,
/// with no Tokio runtime of its own, its Block listens on a published
/// port.
#[test]
fn a_standalone_runtime_hands_the_grant_its_executor() {
    assert!(tokio::runtime::Handle::try_current().is_err());
    let dir = tempfile::tempdir().unwrap();
    let def = AssemblyDef::from_str(
        r#"{"assembly": "top", "blocks": {"web": "builtin:namer"}, "public": "web",
            "imports": {"net": "the network"}, "wiring": ["web:/services/network -> $net"]}"#,
    )
    .unwrap();
    let seen: Seen = Arc::default();
    let runtime = Runtime::new(with_builtins(RuntimeConfig::standalone().unwrap(), &seen));
    let import = grant(&[(80, free_port())])
        .import(runtime.handle(), &def, dir.path())
        .unwrap();
    let assembly = runtime
        .instantiate(
            &def,
            HashMap::from([(network::IMPORT.to_string(), import)]),
            dir.path(),
        )
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while seen.lock().unwrap().is_empty() {
        assert!(std::time::Instant::now() < deadline, "the block never ran");
        std::thread::sleep(Duration::from_millis(5));
    }
    runtime
        .handle()
        .block_on(assembly.shutdown(Duration::from_secs(5)));
    assert_eq!(
        *seen.lock().unwrap(),
        ["block:top/web listening, published Some(Bool(true))"]
    );
}

/// Two blocks named `web` — the top assembly's and a nested one's — are
/// two hosts of the switch, each with its own port 80; an unqualified
/// `--publish` is the top public block's alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn same_named_blocks_in_nested_assemblies_stay_apart() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("svc.json"),
        r#"{"assembly": "svc", "blocks": {"web": "builtin:namer"}, "public": "web",
            "imports": {"network": "the parent's network"},
            "wiring": ["web:/services/network -> $network"]}"#,
    )
    .unwrap();
    let text = r#"{"assembly": "top",
        "blocks": {"web": "builtin:namer", "svc": "svc.json"},
        "public": "web", "imports": {"net": "the network"},
        "wiring": ["web:/services/network -> $net", "svc:/network -> $net"]}"#;
    let def = AssemblyDef::from_str(text).unwrap();
    let port = free_port();
    let grant = grant(&[(80, port)]);
    grant.check(&def, dir.path()).unwrap();
    assert_eq!(
        network::networked_blocks(&def, dir.path())
            .unwrap()
            .into_iter()
            .collect::<Vec<_>>(),
        ["svc/web", "web"]
    );
    let seen: Seen = Arc::default();
    let import = grant
        .import(tokio::runtime::Handle::current(), &def, dir.path())
        .unwrap();
    let assembly = runtime(&seen, TranscriptMode::Off)
        .instantiate(
            &def,
            HashMap::from([(network::IMPORT.to_string(), import)]),
            dir.path(),
        )
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while seen.lock().unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("both blocks ran");
    assembly.shutdown(Duration::from_secs(5)).await;
    let mut seen = seen.lock().unwrap().clone();
    seen.sort();
    assert_eq!(
        seen,
        [
            "block:top/svc/web listening, published Some(Bool(false))",
            "block:top/web listening, published Some(Bool(true))",
        ]
    );
}

/// Probes `services/network` without being wired to it.
struct Prober {
    seen: Seen,
}

impl NativeBlock for Prober {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        let note = |line: String| self.seen.lock().unwrap().push(line);
        match write(ns, &net("tcp/listen"), map([("port", Value::from(80i64))])) {
            Ok(path) => note(format!("listened at {path}")),
            Err(error) => note(format!("listen: {}", label(&error))),
        }
        match read(ns, &net("tcp/listeners")) {
            Ok(found) => note(format!("listeners: {found:?}")),
            Err(error) => note(format!("listeners: {}", label(&error))),
        }
        match arm(ns, &net("tcp/listeners/0/ready"), "never") {
            Ok(()) => note("armed".into()),
            Err(error) => note(format!("watch: {}", label(&error))),
        }
        Ok(())
    }
}

/// (e) No grant, no network: a block of an assembly that imports `$net`
/// but is not wired to it is refused as for any unwired path.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ungranted_block_has_no_network() {
    let seen: Seen = Arc::default();
    let def = r#"{
        "assembly": "ungranted",
        "blocks": {"prober": "builtin:prober", "echo": "builtin:echo"},
        "public": "prober",
        "imports": {"net": "the network"},
        "wiring": ["echo:/services/network -> $net"],
        "config": {"echo": {"port": 7}}
    }"#;
    run(
        &runtime(&seen, TranscriptMode::Off),
        def,
        net_import(&grant(&[]), def),
    )
    .await;
    let seen = seen.lock().unwrap().clone();
    let probes: Vec<&String> = seen
        .iter()
        .filter(|line| !line.starts_with("listening"))
        .collect();
    assert_eq!(
        probes,
        [
            "listen: permission_denied",
            "listeners: permission_denied",
            "watch: permission_denied"
        ]
    );
}

/// A block the network cannot name — a loopback name, an address literal
/// in any spelling, a pattern — is refused when the grant is checked,
/// before anything runs, naming the block; so is a non-networked block of
/// a networked assembly (every block name is the switch's).
#[tokio::test(flavor = "multi_thread")]
async fn a_block_the_switch_cannot_name_is_refused_at_check() {
    for (name, wired) in [
        ("localhost", true),
        ("10.0.0.5", true),
        ("10.0.5", true),
        ("2130706433", true),
        ("*.example", true),
        ("10.0.0.6", false),
    ] {
        let text = format!(
            r#"{{"assembly": "named", "blocks": {{"{name}": "builtin:echo", "web": "builtin:echo"}},
                "public": "web", "imports": {{"net": "the network"}},
                "wiring": ["{}:/services/network -> $net"]}}"#,
            if wired { name } else { "web" }
        );
        let def = AssemblyDef::from_str(&text).unwrap();
        let error = grant(&[])
            .import(
                tokio::runtime::Handle::current(),
                &def,
                &std::env::temp_dir(),
            )
            .err()
            .unwrap_or_else(|| panic!("{name}: accepted"));
        assert!(
            error.contains(&format!("block '{name}'")),
            "{name}: {error}"
        );
    }
    // The switch itself refuses such names too.
    let switch = structfs_net::Switch::new();
    for name in ["localhost", "10.0.0.5", "10.0.5", "*", "*.example"] {
        assert!(switch.endpoint(name).is_err(), "{name}");
    }
}

/// Fail closed: an import checked for one assembly gives a block it was
/// not checked for no network at all — never the grant undeclared.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_the_grant_was_not_checked_for_gets_no_network() {
    let checked = AssemblyDef::from_str(SERVED).unwrap();
    let import = NetworkGrant::new(Vec::new(), vec!["*:443".parse().unwrap()])
        .import(
            tokio::runtime::Handle::current(),
            &checked,
            &std::env::temp_dir(),
        )
        .unwrap();
    let other = r#"{"assembly": "served", "blocks": {"stranger": "builtin:echo"},
        "public": "stranger", "imports": {"net": "the network"},
        "wiring": ["stranger:/services/network -> $net"]}"#;
    let def = AssemblyDef::from_str(other).unwrap();
    let Err(error) = runtime(&Seen::default(), TranscriptMode::Off).instantiate(
        &def,
        HashMap::from([(network::IMPORT.to_string(), import)]),
        &std::env::temp_dir(),
    ) else {
        panic!("a block the grant was not checked for got a network");
    };
    assert!(
        error.to_string().contains("not among the blocks"),
        "{error}"
    );
}

/// The instanced imports are never called directly, only per block.
#[tokio::test]
async fn the_imports_themselves_serve_nothing() {
    let def = AssemblyDef::from_str(SERVED).unwrap();
    for import in [
        grant(&[])
            .import(
                tokio::runtime::Handle::current(),
                &def,
                &std::env::temp_dir(),
            )
            .unwrap(),
        network::unmounted(),
    ] {
        assert!(matches!(
            import.read(&at("tcp")).await,
            Err(Error::PermissionDenied { .. })
        ));
        assert!(matches!(
            import
                .write(&at("tcp/listen"), Record::parsed(Value::Null))
                .await,
            Err(Error::PermissionDenied { .. })
        ));
    }
}

/// Reads its effective policy, tries to write it, connects where its
/// declaration leaves out (refused) and to a peer by its link (open).
struct Needy {
    seen: Seen,
}

impl NativeBlock for Needy {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        let note = |line: String| self.seen.lock().unwrap().push(line);
        note(format!("policy {:?}", read(ns, &net("policy"))?));
        note(format!(
            "policy write: {}",
            write(ns, &net("policy"), Value::Null)
                .err()
                .map_or("ok", |e| label(&e))
        ));
        let refused = write(
            ns,
            &net("tcp/connect"),
            map([("to", Value::from("other.example:443"))]),
        );
        note(format!(
            "other.example:443: {}",
            refused.err().map_or("connected", |e| label(&e))
        ));
        let conn = loop {
            let conn = write(
                ns,
                &net("tcp/connect"),
                map([("to", Value::from("database:7"))]),
            )?
            .to_string();
            if field(&read(ns, &format!("{conn}/ready/write"))?, "state") == "open" {
                break conn;
            }
            write(ns, &conn, Value::Null)?;
            read(ns, "iso/time/after/10")?;
        };
        note(format!(
            "database: open to {}",
            field(&read(ns, &conn)?, "remote")
        ));
        write(ns, &conn, Value::Null)?;
        Ok(())
    }
}

/// A block's declared needs narrow the host's grant: declaring
/// `connect: ["api.example:443"]`, it is refused another host even under
/// `--allow-connect '*:443'`; it reads its effective policy in its own
/// terms (no host port), cannot write it, and reaches a peer by a declared
/// link without any grant.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn declared_needs_narrow_the_grant_and_the_guest_reads_its_policy() {
    let seen: Seen = Arc::default();
    let port = free_port();
    let def = r#"{
        "assembly": "needs",
        "blocks": {
            "needy": {"artifact": "builtin:needy",
                      "network": {"expose": [80], "connect": ["api.example:443"],
                                  "links": {"database": "echo"}}},
            "echo": "builtin:echo"
        },
        "public": "needy",
        "imports": {"net": "the network"},
        "wiring": ["needy:/services/network -> $net", "echo:/services/network -> $net"],
        "config": {"echo": {"port": 7, "conns": 1}}
    }"#;
    let grant = NetworkGrant::new(
        vec![format!("{port}:80").parse().unwrap()],
        vec!["*:443".parse().unwrap()],
    );
    run(
        &runtime(&seen, TranscriptMode::Off),
        def,
        net_import(&grant, def),
    )
    .await;
    // What the needy block noted (the echo notes its own lines).
    let seen: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|line| !line.starts_with("listening") && !line.starts_with("accepted"))
        .filter(|line| *line != "eof")
        .cloned()
        .collect();
    let policy = map([
        (
            "allow",
            Value::Array(vec![map([
                ("rule", Value::from("api.example:443")),
                ("admits", Value::Array(vec![Value::from("global")])),
            ])]),
        ),
        // An unpublished listen opens on the switch.
        ("allow_unpublished", Value::Bool(true)),
        ("links", map([("database", Value::Bool(true))])),
        (
            "tcp",
            map([("80", map([("published", Value::Bool(true))]))]),
        ),
        ("udp", Value::map()),
    ]);
    assert_eq!(
        seen,
        [
            format!("policy {:?}", Some(policy)),
            "policy write: permission_denied".to_string(),
            "other.example:443: permission_denied".to_string(),
            "database: open to echo:7".to_string(),
        ]
    );
    assert!(!seen[0].contains(&port.to_string()), "{}", seen[0]);

    // An unexposed port is the host's usage error, before anything runs.
    let unexposed = NetworkGrant::new(vec![format!("{port}:81").parse().unwrap()], Vec::new());
    let def = AssemblyDef::from_str(def).unwrap();
    let error = unexposed
        .import(
            tokio::runtime::Handle::current(),
            &def,
            &std::env::temp_dir(),
        )
        .err()
        .expect("refused");
    assert!(error.contains("does not expose guest port 81"), "{error}");
}

/// The host observes a block's network: after a host client's echo
/// through the published port, the block's endpoint shows its listener
/// with the host's address beside the guest's, and byte counts — of the
/// closed connection, too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_host_observes_byte_counts_after_an_echo() {
    let port = free_port();
    let seen: Seen = Arc::default();
    let text = SERVED.replace("\"conns\": 1", "\"conns\": 2");
    let grant = grant(&[(80, port)]);
    let observer = grant.observer();
    let def = AssemblyDef::from_str(&text).unwrap();
    let assembly = runtime(&seen, TranscriptMode::Off)
        .instantiate(&def, net_import(&grant, &text), &std::env::temp_dir())
        .unwrap();
    let echo = |payload: &'static [u8]| async move {
        let mut stream = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                    Ok(stream) => return stream,
                    Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            }
        })
        .await
        .expect("the block listens on its published port");
        stream.write_all(payload).await.unwrap();
        let mut echoed = vec![0u8; payload.len()];
        stream.read_exact(&mut echoed).await.unwrap();
        assert_eq!(echoed, payload);
        stream.shutdown().await.unwrap();
        let mut rest = Vec::new();
        stream.read_to_end(&mut rest).await.unwrap();
    };
    echo(b"hello").await;

    let mut store = observer.clone();
    let read_observer = |store: &mut structfs_net::Observer, path: &str| {
        store
            .read(&at(path))
            .unwrap()
            .map(|r| r.into_value(&structfs_core_store::NoCodec).unwrap())
    };
    let listing = read_observer(&mut store, "endpoints").unwrap();
    assert!(listing.get(&at("echo")).is_some(), "{listing:?}");
    // The block closed the connection at EOF: its bytes are in the totals.
    let totals = read_observer(&mut store, "endpoints/echo/totals").unwrap();
    assert_eq!(totals.get(&at("rx_bytes")), Some(&Value::Unsigned(5)));
    assert_eq!(totals.get(&at("tx_bytes")), Some(&Value::Unsigned(5)));
    assert_eq!(totals.get(&at("listeners")), Some(&Value::Unsigned(1)));
    let listener = read_observer(&mut store, "endpoints/echo/tcp/listeners/0").unwrap();
    assert_eq!(
        listener.get(&at("host/local")),
        Some(&Value::from(format!("127.0.0.1:{port}")))
    );
    assert_eq!(listener.get(&at("accepted")), Some(&Value::Unsigned(1)));
    assert_eq!(
        read_observer(&mut store, "meta/endpoints/echo/class"),
        Some(Value::from("observation"))
    );
    structfs_core_store::conformance::check_read_consistency(&mut store, &at(""), 8);

    echo(b"again").await;
    tokio::time::timeout(Duration::from_secs(10), assembly.wait_public_terminal())
        .await
        .expect("the echo block finished");
    assembly.shutdown(Duration::from_secs(5)).await;
    assert_eq!(assembly.public_cell().state(), BlockState::Stopped);
    assert!(seen.lock().unwrap().contains(&"echo again".to_string()));
}
