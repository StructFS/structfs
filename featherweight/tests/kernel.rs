//! A zaqaru-shaped kernel through the real core-wasm Block ABI: the
//! `kernel` example of `featherweight-guest`, built for wasm32, multiplexes
//! a published TCP line server, the console and a timer on one wasm thread
//! — one watch on `tcp/ready/wait`, one on `iso/console/ready`, a tick on
//! `iso/time/after/{ms}`, parked only on `iso/server/requests` — using
//! nothing but what `fw` grants (`$net`) and `/iso`.
//!
//! Live: many host TCP clients at once beside scripted console input, with
//! the kernel's wakeups bounded by the work it did. Recorded runs replay
//! with no network and no stdin, operation for operation. A seek to the
//! middle resets the connections, re-binds the listener and serves new
//! clients live. Policy refusals and budgets reach the guest as typed
//! errors and leave it serving.

use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use featherweight::network::{self, NetworkGrant, Publication};
use featherweight_runtime::{
    host_store, AssemblyDef, AssemblyInstance, BlockState, HostStore, Runtime, RuntimeConfig,
    ScriptedStdio, SessionEntry, Stdio, TranscriptMode, TranscriptProvider, TtyMode,
};
use structfs_core_store::{Error, Path, Value};
use structfs_json_store::{LogStore, MemoryAppendBacking};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// The guest port the kernel listens on (published on a free host port).
const GUEST_PORT: u16 = 7000;

const ASSEMBLY: &str = r#"{
    "assembly": "kernel",
    "blocks": {"kernel": {"artifact": "kernel.wasm", "stdio": "host"}},
    "public": "kernel",
    "imports": {"net": "the network"},
    "wiring": ["kernel:/services/network -> $net"],
    "config": {"kernel": {"port": 7000, "tick_ms": 20}}
}"#;

/// The kernel example, built once per test process for
/// `wasm32-unknown-unknown` with the cargo running these tests, into a
/// target directory of its own (the outer build's flags — coverage
/// instrumentation among them — are not the guest's).
fn kernel_wasm() -> &'static PathBuf {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    BUILT.get_or_init(|| {
        let workspace = FsPath::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let target = FsPath::new(env!("CARGO_TARGET_TMPDIR")).join("kernel-guest");
        let mut build = Command::new(env!("CARGO"));
        for (key, _) in std::env::vars_os() {
            let key = key.to_string_lossy().into_owned();
            let inherited = (key.starts_with("CARGO_") && key != "CARGO_HOME")
                || key.starts_with("RUST")
                || key == "LLVM_PROFILE_FILE";
            if inherited && key != "RUSTUP_HOME" && key != "RUSTUP_TOOLCHAIN" {
                build.env_remove(&key);
            }
        }
        let output = build
            .current_dir(&workspace)
            .env("CARGO_TARGET_DIR", &target)
            .args([
                "build",
                "--locked",
                "--release",
                "-p",
                "featherweight-guest",
                "--example",
                "kernel",
                "--features",
                "value-codecs",
                "--target",
                "wasm32-unknown-unknown",
            ])
            .output()
            .expect("cargo runs");
        assert!(
            output.status.success(),
            "building the kernel guest for wasm32-unknown-unknown failed \
             (is the target installed? `rustup target add wasm32-unknown-unknown`):\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        target.join("wasm32-unknown-unknown/release/examples/kernel.wasm")
    })
}

/// A directory holding the assembly's `kernel.wasm`.
fn guest_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(kernel_wasm(), dir.path().join("kernel.wasm")).unwrap();
    dir
}

fn at(text: &str) -> Path {
    Path::parse(text).unwrap()
}

/// A host port nothing listens on (bound, then released).
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn grant(host_port: u16) -> NetworkGrant {
    NetworkGrant::new(
        vec![Publication {
            block: None,
            guest: GUEST_PORT,
            host: format!("127.0.0.1:{host_port}"),
        }],
        Vec::new(),
    )
}

fn net_import(grant: &NetworkGrant, dir: &FsPath) -> HashMap<String, HostStore> {
    let def = AssemblyDef::from_str(ASSEMBLY).unwrap();
    HashMap::from([(
        network::IMPORT.to_string(),
        grant
            .import(tokio::runtime::Handle::current(), &def, dir)
            .unwrap(),
    )])
}

fn memory_log() -> HostStore {
    host_store(LogStore::open(MemoryAppendBacking::new()).unwrap())
}

fn memory_transcripts() -> Arc<TranscriptProvider> {
    let stores: Arc<Mutex<HashMap<String, HostStore>>> = Arc::default();
    Arc::new(move |name: &str| {
        Ok(stores
            .lock()
            .unwrap()
            .entry(name.to_string())
            .or_insert_with(memory_log)
            .clone())
    })
}

/// Transcripts as `fw --record` keeps them: a JSONL file per block.
fn file_transcripts(dir: &FsPath) -> Arc<TranscriptProvider> {
    let dir = dir.to_path_buf();
    Arc::new(move |name: &str| {
        let file = dir.join(format!("{}.jsonl", name.replace('/', "_")));
        Ok(host_store(LogStore::open(
            structfs_json_store::JsonlFileBacking::new(file),
        )?))
    })
}

struct Harness {
    mode: TranscriptMode,
    effects: bool,
    stdio: Option<ScriptedStdio>,
    session: HostStore,
}

impl Harness {
    fn new(mode: TranscriptMode, stdio: Option<ScriptedStdio>) -> Self {
        Self {
            mode,
            effects: false,
            stdio,
            session: memory_log(),
        }
    }

    fn runtime(&self) -> Runtime {
        let stdio = self.stdio.clone();
        Runtime::new(
            RuntimeConfig::new(tokio::runtime::Handle::current())
                .with_transcripts(self.mode.clone())
                .with_effect_payloads(self.effects)
                .with_session_log(self.session.clone())
                .with_stdio_provider(Arc::new(move |_: &str| {
                    stdio.clone().map(|s| Arc::new(s) as Arc<dyn Stdio>)
                })),
        )
    }
}

/// The session log's entries.
async fn session(log: &HostStore) -> Vec<SessionEntry> {
    featherweight_runtime::transcript::read_log(log)
        .await
        .unwrap()
        .into_iter()
        .map(|v| structfs_serde_store::from_value(v).unwrap())
        .collect()
}

/// The kernel's operations as the session saw them: `op path outcome`.
fn timeline(entries: &[SessionEntry]) -> Vec<String> {
    entries
        .iter()
        .filter(|e| e.block == "kernel/kernel")
        .map(|e| format!("{} {} {}", e.op, e.path, e.outcome))
        .collect()
}

/// Wait until the console output contains `needle` `count` times.
async fn console_shows(stdio: &ScriptedStdio, needle: &str, count: usize) -> String {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let output = stdio.output();
            if output.matches(needle).count() >= count {
                return output;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "console never showed {needle:?} x{count}:\n{}",
            stdio.output()
        )
    })
}

/// The last `stats` line's counters.
fn counters(output: &str) -> HashMap<String, u64> {
    let line = output
        .lines()
        .rev()
        .find(|l| l.starts_with("stats "))
        .expect("a stats line");
    line.split_whitespace()
        .skip(1)
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (k.to_string(), v.trim().parse().unwrap()))
        .collect()
}

async fn connect(port: u16) -> TcpStream {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match TcpStream::connect(("127.0.0.1", port)).await {
                Ok(stream) => return stream,
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .expect("the kernel listens on its published port")
}

/// Send `line` and read exactly `expect` back.
async fn exchange(stream: &mut TcpStream, line: &str, expect: &str) {
    stream.write_all(line.as_bytes()).await.unwrap();
    let mut got = vec![0u8; expect.len()];
    tokio::time::timeout(Duration::from_secs(10), stream.read_exact(&mut got))
        .await
        .unwrap_or_else(|_| panic!("no answer to {line:?}"))
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&got), expect, "answer to {line:?}");
}

/// How client `i` behaves.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    /// Echo, PING, then half-close: the kernel answers what is left and
    /// closes.
    HalfClose,
    /// `QUIT`: the kernel says BYE and closes.
    Quit,
    /// Sends a partial line, then resets the connection.
    Reset,
    /// Streams [`BULK_LINES`] long lines while reading the echo slowly, so
    /// the kernel's transmit backs up: it must stop reading and wait for
    /// room (its `interest`), never spin.
    Bulk,
}

const BULK_LINES: usize = 4096;
const BULK_LINE: usize = 1024;

fn kind(i: usize) -> Kind {
    match i % 8 {
        _ if i == 0 => Kind::Bulk,
        3 => Kind::Quit,
        5 => Kind::Reset,
        _ => Kind::HalfClose,
    }
}

/// Stream [`BULK_LINES`] lines and read the echo back, slowly.
async fn bulk(stream: TcpStream) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (mut rx, mut tx) = stream.into_split();
    let line = format!("{}\n", "x".repeat(BULK_LINE - 1));
    let sent = Arc::new(AtomicUsize::new(0));
    let writer = tokio::spawn({
        let sent = sent.clone();
        async move {
            for _ in 0..BULK_LINES {
                tx.write_all(line.as_bytes()).await.unwrap();
                sent.fetch_add(1, Ordering::SeqCst);
            }
            tx.shutdown().await.unwrap();
        }
    });
    // Read nothing until the writer stalls for good — not merely slowed by
    // a kernel busy reading: every buffer between here and the kernel is
    // full, so the kernel's transmit has backed up and it stopped reading.
    let mut last = usize::MAX;
    loop {
        tokio::time::sleep(Duration::from_millis(400)).await;
        let now = sent.load(Ordering::SeqCst);
        if now == last || now == BULK_LINES {
            break;
        }
        last = now;
    }
    assert!(
        sent.load(Ordering::SeqCst) < BULK_LINES,
        "the stream never backed up: raise BULK_LINES"
    );
    let mut got = 0usize;
    let mut buf = vec![0u8; 8192];
    loop {
        let n = rx.read(&mut buf).await.unwrap();
        if n == 0 {
            break;
        }
        assert!(buf[..n].iter().all(|b| *b == b'x' || *b == b'\n'));
        got += n;
    }
    writer.await.unwrap();
    assert_eq!(got, BULK_LINES * BULK_LINE, "the whole stream echoed");
}

/// Client `i`'s whole conversation with the kernel.
async fn client(port: u16, i: usize) {
    let mut stream = connect(port).await;
    exchange(
        &mut stream,
        &format!("hello {i}\n"),
        &format!("hello {i}\n"),
    )
    .await;
    tokio::time::sleep(Duration::from_millis((i % 7) as u64)).await;
    exchange(&mut stream, "PING\n", "PONG\n").await;
    match kind(i) {
        Kind::Bulk => bulk(stream).await,
        Kind::HalfClose => {
            // A partial line, then EOF: the kernel echoes it and closes.
            stream
                .write_all(format!("tail {i}").as_bytes())
                .await
                .unwrap();
            stream.shutdown().await.unwrap();
            let mut rest = Vec::new();
            stream.read_to_end(&mut rest).await.unwrap();
            assert_eq!(String::from_utf8_lossy(&rest), format!("tail {i}"));
        }
        Kind::Quit => {
            exchange(&mut stream, "QUIT\n", "BYE\n").await;
            let mut rest = Vec::new();
            stream.read_to_end(&mut rest).await.unwrap();
            assert!(rest.is_empty(), "{rest:?}");
        }
        Kind::Reset => {
            stream.write_all(b"never finished").await.unwrap();
            stream.set_linger(Some(Duration::ZERO)).unwrap();
            drop(stream);
        }
    }
}

/// Read the kernel's `stats` (a served request) until it has accepted
/// `accepted` connections and holds none.
async fn stats_until_served(assembly: &AssemblyInstance, accepted: i64) {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let stats = assembly.read(at("stats")).await.unwrap().expect("stats");
            if stats.get(&at("accepted")) == Some(&Value::Integer(accepted))
                && stats.get(&at("conns")) == Some(&Value::Integer(0))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the kernel served them all");
}

/// What one run of the scenario saw.
struct Ran {
    output: String,
    stats: HashMap<String, u64>,
}

/// The live scenario: `clients` host clients at once through the published
/// port, console input typed in pieces, a served `stats` read and a signal
/// while they run; `stats` on the console once they are done (the counters
/// `Ran` keeps); the console's EOF, after which one more client is served;
/// and shutdown — which the kernel answers by closing up and giving the
/// terminal back.
async fn live_scenario(harness: &Harness, dir: &FsPath, clients: usize) -> Ran {
    let stdio = harness.stdio.clone().expect("a console");
    let port = free_port();
    let def = AssemblyDef::from_str(ASSEMBLY).unwrap();
    let assembly = harness
        .runtime()
        .instantiate(&def, net_import(&grant(port), dir), dir)
        .unwrap();
    console_shows(&stdio, "kernel: listening on 7000", 1).await;
    assert_eq!(
        stdio.mode(),
        Some(TtyMode::Raw),
        "the kernel holds the terminal raw"
    );

    let tasks: Vec<_> = (0..clients)
        .map(|i| tokio::spawn(client(port, i)))
        .collect();
    // Typed while the clients run, in pieces, as a terminal delivers it.
    stdio.push("sta");
    tokio::time::sleep(Duration::from_millis(3)).await;
    stdio.push("ts\r");
    // Served requests and signals arrive on the same mailbox, meanwhile.
    let served = assembly.read(at("stats")).await.unwrap().expect("stats");
    assert!(
        matches!(served.get(&at("accepted")), Some(Value::Integer(_))),
        "{served:?}"
    );
    assert!(assembly.signal("kernel", "usr1", Value::Null));
    stdio.push("bogus\r");
    for task in tasks {
        task.await.unwrap();
    }
    console_shows(&stdio, "stats conns=", 1).await;
    // Every connection released (resets are seen once the kernel reads).
    let resets = (0..clients).filter(|i| kind(*i) == Kind::Reset).count() as u64;
    stats_until(&stdio, |s| s["conns"] == 0 && s["resets"] == resets).await;
    let served = assembly.read(at("stats")).await.unwrap().expect("stats");
    assert_eq!(
        served.get(&at("accepted")),
        Some(&Value::Integer(clients as i64))
    );
    assert_eq!(assembly.read(at("nothing")).await.unwrap(), None);
    assert!(matches!(
        assembly.write(at("stats"), Value::Null).await,
        Err(Error::PermissionDenied { .. })
    ));
    // The console ends; the network is still served.
    stdio.finish();
    console_shows(&stdio, "kernel: console closed", 1).await;
    short_client(port, clients).await;
    stats_until_served(&assembly, clients as i64 + 1).await;

    assembly.shutdown(Duration::from_secs(5)).await;
    let public = assembly.public_cell();
    assert_eq!(
        public.state(),
        BlockState::Stopped,
        "{:?}\n{}",
        public.last_error(),
        stdio.output()
    );
    assert_eq!(public.exit_code(), 0);
    let output = stdio.output();
    assert!(output.contains("kernel: halted"), "{output}");
    assert_eq!(stdio.mode(), Some(TtyMode::Cooked));
    Ran {
        stats: counters(&stdio.output()),
        output: stdio.output(),
    }
}

/// Live: 64 host clients at once, half-closing, quitting and resetting,
/// beside console input — every echo and answer right, the console's
/// commands answered (with the kernel's own raw-mode echo), and the kernel
/// woken no more often than it had work: it never spins.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_wasm_thread_serves_many_connections_and_the_console_without_spinning() {
    let dir = guest_dir();
    let clients = 64;
    let harness = Harness::new(TranscriptMode::Off, Some(ScriptedStdio::terminal(24, 80)));
    let ran = live_scenario(&harness, dir.path(), clients).await;
    eprintln!("{}", ran.output);
    let stats = &ran.stats;
    assert_eq!(stats["accepted"], clients as u64);
    assert_eq!(stats["conns"], 0);
    // The kernel's echo of what was typed, and its answers.
    assert!(
        ran.output.contains("stats\r\nstats conns="),
        "{}",
        ran.output
    );
    assert!(
        ran.output.contains("bogus\r\nunknown command: bogus"),
        "{}",
        ran.output
    );

    // No spinning: every mailbox wakeup is a ready event (or the
    // shutdown), and nearly all of them found work.
    let entries = session(&harness.session).await;
    let parks = entries
        .iter()
        .filter(|e| e.block == "kernel/kernel" && e.path == at("iso/server/requests"))
        .count() as u64;
    let wakeups = stats["wakeups"];
    // The last stats line was printed before the shutdown wakeup.
    assert!(parks >= wakeups, "{parks} mailbox reads, {wakeups} wakeups");
    // Work the clients gave it: three sends and an end each, plus accepts,
    // and at most one wakeup per line of the bulk stream.
    let work = clients as u64 * 5 + BULK_LINES as u64 + stats["ticks"] + 16;
    // The bulk stream backed the kernel's transmit up: it waited for room
    // (interest `write`) rather than reading what it could not answer.
    assert!(stats["interest"] >= 1, "{stats:?}");
    assert!(stats["ticks"] > 0, "{stats:?}");
    assert!(
        wakeups <= work,
        "{wakeups} wakeups for at most {work} events: {stats:?}"
    );
    assert!(
        stats["idle"] * 10 <= wakeups,
        "{} of {wakeups} wakeups found nothing to do: {stats:?}",
        stats["idle"]
    );
}

/// Run the assembly to its end with `$net` unmounted and no console: the
/// transcript is the world. Returns the kernel's timeline.
async fn replay(provider: Arc<TranscriptProvider>, dir: &FsPath) -> Vec<String> {
    let harness = Harness::new(TranscriptMode::Replay(provider), None);
    let def = AssemblyDef::from_str(ASSEMBLY).unwrap();
    let assembly = harness
        .runtime()
        .instantiate(
            &def,
            HashMap::from([(network::IMPORT.to_string(), network::unmounted())]),
            dir,
        )
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), assembly.wait_public_terminal())
        .await
        .expect("the replay ran to its end");
    assembly.shutdown(Duration::from_secs(5)).await;
    let public = assembly.public_cell();
    assert_eq!(
        public.state(),
        BlockState::Stopped,
        "{:?}",
        public.last_error()
    );
    assert_eq!(public.exit_code(), 0);
    timeline(&session(&harness.session).await)
}

/// Record the live scenario (as `fw --record` does, with or without
/// `--record-effects`), then replay it with no network and no stdin: the
/// kernel makes the same operations with the same outcomes, every write's
/// digest checked against the recording; kept payloads are what the
/// console showed.
async fn record_then_replay(effects: bool) {
    let dir = guest_dir();
    let recording = tempfile::tempdir().unwrap();
    let provider = file_transcripts(recording.path());
    let mut harness = Harness::new(
        TranscriptMode::Record(provider.clone()),
        Some(ScriptedStdio::terminal(24, 80)),
    );
    harness.effects = effects;
    let ran = live_scenario(&harness, dir.path(), 64).await;
    let recorded = timeline(&session(&harness.session).await);
    assert!(recorded.len() > 500, "{} operations", recorded.len());

    let log = featherweight_runtime::transcript::read_log(&provider("kernel/kernel").unwrap())
        .await
        .unwrap();
    let shown: Vec<u8> = log
        .iter()
        .filter(|entry| entry.get(&at("path")) == Some(&Value::from("iso/console/tx")))
        .filter_map(|entry| match entry.get(&at("payload/parsed")) {
            Some(Value::Bytes(bytes)) => Some(bytes.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    if effects {
        assert_eq!(String::from_utf8_lossy(&shown), ran.output);
    } else {
        assert!(shown.is_empty(), "payloads kept without --record-effects");
        assert!(log.iter().all(|entry| entry.get(&at("payload")).is_none()));
    }

    let replayed = replay(provider, dir.path()).await;
    assert_eq!(replayed.len(), recorded.len());
    for (i, (live, again)) in recorded.iter().zip(&replayed).enumerate() {
        assert_eq!(live, again, "operation {i} diverged");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_recorded_kernel_run_replays_with_no_network_and_no_stdin() {
    record_then_replay(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kernel_run_recorded_with_effects_replays_the_same() {
    record_then_replay(true).await;
}

/// The seek horizon just before the first operation on `path`, counted in
/// operation entries (class records occupy no index).
fn horizon_at(entries: &[Value], path: &str) -> u64 {
    entries
        .iter()
        .filter(|entry| entry.get(&at("op")) != Some(&Value::from("class")))
        .position(|entry| entry.get(&at("path")) == Some(&Value::from(path)))
        .unwrap() as u64
}

/// A short conversation on a fresh connection: echo, PING, half-close.
async fn short_client(port: u16, i: usize) {
    let mut stream = connect(port).await;
    exchange(
        &mut stream,
        &format!("again {i}\n"),
        &format!("again {i}\n"),
    )
    .await;
    exchange(&mut stream, "PING\n", "PONG\n").await;
    stream.shutdown().await.unwrap();
    let mut rest = Vec::new();
    stream.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty(), "{rest:?}");
}

/// Ask for `stats` until `done` holds of them; the output then.
async fn stats_until(stdio: &ScriptedStdio, done: impl Fn(&HashMap<String, u64>) -> bool) {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let seen = stdio.output().matches("stats conns=").count();
            stdio.push("stats\r");
            let output = console_shows(stdio, "stats conns=", seen + 1).await;
            if done(&counters(&output)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("stats never settled:\n{}", stdio.output()));
}

/// Seek to the middle of a run — eight connections open, the console's
/// `uuid` the horizon — and go live: the connections read `reset` (the
/// kernel's re-armed `tcp/ready/wait` watch fires for them at once, and it
/// releases them), the published listener is re-bound under its id, and
/// new host clients are served live; the terminal is raw again for the
/// live console, and cooked when the kernel quits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_seek_to_the_middle_resets_connections_and_keeps_serving() {
    let dir = guest_dir();
    let provider = memory_transcripts();
    let port = free_port();
    let def = AssemblyDef::from_str(ASSEMBLY).unwrap();

    // The recorded run.
    let stdio = ScriptedStdio::terminal(24, 80);
    let harness = Harness::new(
        TranscriptMode::Record(provider.clone()),
        Some(stdio.clone()),
    );
    let assembly = harness
        .runtime()
        .instantiate(&def, net_import(&grant(port), dir.path()), dir.path())
        .unwrap();
    console_shows(&stdio, "kernel: listening on 7000", 1).await;
    let mut held = Vec::new();
    for i in 0..8 {
        let mut stream = connect(port).await;
        exchange(
            &mut stream,
            &format!("hello {i}\n"),
            &format!("hello {i}\n"),
        )
        .await;
        held.push(stream);
    }
    stdio.push("uuid\r");
    console_shows(&stdio, "uuid ", 1).await;
    for (i, stream) in held.iter_mut().enumerate() {
        exchange(stream, &format!("more {i}\n"), &format!("more {i}\n")).await;
        stream.shutdown().await.unwrap();
    }
    for mut stream in held {
        let mut rest = Vec::new();
        stream.read_to_end(&mut rest).await.unwrap();
    }
    stats_until(&stdio, |s| s["conns"] == 0).await;
    stdio.push("quit\r");
    tokio::time::timeout(Duration::from_secs(10), assembly.wait_public_terminal())
        .await
        .expect("the kernel quit");
    assembly.shutdown(Duration::from_secs(5)).await;
    assert_eq!(assembly.public_cell().exit_code(), 0);
    drop(assembly);

    // Seek to the uuid read: what came before it replays.
    let entries = featherweight_runtime::transcript::read_log(&provider("kernel/kernel").unwrap())
        .await
        .unwrap();
    let horizon = horizon_at(&entries, "iso/random/uuid");
    let live = ScriptedStdio::terminal(24, 80);
    let sought = Harness::new(
        TranscriptMode::Seek {
            provider,
            to: Arc::new(move |_: &str| Some(horizon)),
        },
        Some(live.clone()),
    );
    let assembly = sought
        .runtime()
        .instantiate(&def, net_import(&grant(port), dir.path()), dir.path())
        .unwrap();
    // The prefix printed nothing live; the handoff's first output is the
    // uuid line, on a terminal the handoff set raw.
    let output = console_shows(&live, "uuid ", 1).await;
    assert!(output.starts_with("uuid "), "{output}");
    assert_eq!(live.mode(), Some(TtyMode::Raw));
    // Every connection the prefix held is reset, and released.
    stats_until(&live, |s| s["resets"] == 8 && s["conns"] == 0).await;
    // The listener was re-bound at the published port: new clients, live.
    let clients: Vec<_> = (0..4)
        .map(|i| tokio::spawn(short_client(port, i)))
        .collect();
    for client in clients {
        client.await.unwrap();
    }
    stats_until(&live, |s| s["accepted"] == 12 && s["conns"] == 0).await;
    live.push("quit\r");
    tokio::time::timeout(Duration::from_secs(10), assembly.wait_public_terminal())
        .await
        .expect("the kernel quit");
    assembly.shutdown(Duration::from_secs(5)).await;
    let public = assembly.public_cell();
    assert_eq!(
        public.state(),
        BlockState::Stopped,
        "{:?}",
        public.last_error()
    );
    assert_eq!(public.exit_code(), 0);
    assert_eq!(live.mode(), Some(TtyMode::Cooked));
    assert!(
        live.output().contains("kernel: halted"),
        "{}",
        live.output()
    );
}

/// Refusals reach the guest as typed errors, and it keeps serving: a
/// connect `--allow-connect` never admitted is `permission_denied` (no
/// handle opened), a flood of connects runs into the view's budget as
/// `resource_limit` — and afterwards connections and the console are
/// served as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refusals_and_budgets_are_typed_errors_and_the_kernel_stays_healthy() {
    let dir = guest_dir();
    let stdio = ScriptedStdio::terminal(24, 80);
    let harness = Harness::new(TranscriptMode::Off, Some(stdio.clone()));
    let port = free_port();
    let def = AssemblyDef::from_str(ASSEMBLY).unwrap();
    let assembly = harness
        .runtime()
        .instantiate(&def, net_import(&grant(port), dir.path()), dir.path())
        .unwrap();
    console_shows(&stdio, "kernel: listening on 7000", 1).await;
    for (target, answer) in [
        ("example.com:80", "permission_denied"),
        ("10.1.2.3:5432", "permission_denied"),
        ("192.0.2.1:443", "permission_denied"),
        ("127.0.0.1:0", "invalid_argument"),
    ] {
        stdio.push(format!("dial {target}\r"));
        console_shows(&stdio, &format!("dial {target}: {answer}"), 1).await;
    }
    // Loopback is the kernel's own (the switch): admitted, until the
    // view's budget runs out.
    stdio.push("flood 1000 127.0.0.1:1\r");
    let output = console_shows(&stdio, "flood 127.0.0.1:1: opened ", 1).await;
    let line = output
        .lines()
        .find(|l| l.starts_with("flood 127.0.0.1:1"))
        .unwrap();
    assert!(
        line.trim_end().ends_with("refused resource_limit"),
        "{line}"
    );
    let opened: usize = line
        .split_whitespace()
        .nth(3)
        .unwrap()
        .trim_end_matches(',')
        .parse()
        .unwrap();
    assert!(opened > 0 && opened < 1000, "{line}");
    // Released, the budget is whole again.
    stdio.push("flood 8 127.0.0.1:1\r");
    console_shows(&stdio, "flood 127.0.0.1:1: opened 8, refused none", 1).await;

    let clients: Vec<_> = (0..8)
        .map(|i| tokio::spawn(short_client(port, i)))
        .collect();
    for client in clients {
        client.await.unwrap();
    }
    stats_until(&stdio, |s| s["accepted"] == 8 && s["conns"] == 0).await;
    let stats = counters(&stdio.output());
    // A flood's handles can wake the network watch and be closed before
    // the kernel looks: at most one stale wakeup per flood.
    assert!(stats["idle"] <= 2, "{stats:?}");
    assembly.shutdown(Duration::from_secs(5)).await;
    let public = assembly.public_cell();
    assert_eq!(
        public.state(),
        BlockState::Stopped,
        "{:?}",
        public.last_error()
    );
    assert_eq!(public.exit_code(), 0);
}

/// `fw run` as a child process, its stdout collected as it arrives.
struct Fw {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    out: Arc<Mutex<String>>,
}

impl Fw {
    fn spawn(dir: &FsPath, args: &[&str], piped: bool) -> Self {
        use std::io::Read;
        let mut child = Command::new(env!("CARGO_BIN_EXE_fw"))
            .current_dir(dir)
            .args(args)
            .stdin(if piped {
                std::process::Stdio::piped()
            } else {
                std::process::Stdio::null()
            })
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .unwrap();
        let out: Arc<Mutex<String>> = Arc::default();
        let mut stdout = child.stdout.take().unwrap();
        let sink = out.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = stdout.read(&mut buf) {
                if n == 0 {
                    break;
                }
                sink.lock()
                    .unwrap()
                    .push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        });
        Self {
            stdin: child.stdin.take(),
            child,
            out,
        }
    }

    fn type_line(&mut self, line: &str) {
        use std::io::Write;
        let stdin = self.stdin.as_mut().expect("piped stdin");
        stdin.write_all(format!("{line}\n").as_bytes()).unwrap();
        stdin.flush().unwrap();
    }

    fn output(&self) -> String {
        self.out.lock().unwrap().clone()
    }

    /// Wait until stdout contains `needle` `count` times.
    fn shows(&self, needle: &str, count: usize) -> String {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let output = self.output();
            if output.matches(needle).count() >= count {
                return output;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "fw never printed {needle:?} x{count}:\n{output}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Type `stats` until `done` holds of the answer.
    fn stats_until(&mut self, done: impl Fn(&HashMap<String, u64>) -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let seen = self.output().matches("stats conns=").count();
            self.type_line("stats");
            let output = self.shows("stats conns=", seen + 1);
            if done(&counters(&output)) {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "{output}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait for the exit; its code and everything printed.
    fn finish(mut self) -> (Option<i32>, String) {
        drop(self.stdin.take());
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "fw did not exit:\n{}",
                self.output()
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        // Let the reader thread drain what is left.
        std::thread::sleep(Duration::from_millis(50));
        (status.code(), self.output())
    }
}

/// A blocking client: `hello`, PING, half-close, EOF.
fn blocking_client(port: u16, i: usize) -> std::net::TcpStream {
    use std::io::{Read, Write};
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut stream = loop {
        match std::net::TcpStream::connect(("127.0.0.1", port)) {
            Ok(stream) => break stream,
            Err(error) => {
                assert!(std::time::Instant::now() < deadline, "{error}");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    for (send, expect) in [
        (format!("hello {i}\n"), format!("hello {i}\n")),
        ("PING\n".into(), "PONG\n".into()),
    ] {
        stream.write_all(send.as_bytes()).unwrap();
        let mut got = vec![0u8; expect.len()];
        stream.read_exact(&mut got).unwrap();
        assert_eq!(String::from_utf8_lossy(&got), expect);
    }
    stream
}

fn finish_client(mut stream: std::net::TcpStream) {
    use std::io::Read;
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    let mut rest = Vec::new();
    stream.read_to_end(&mut rest).unwrap();
    assert!(rest.is_empty(), "{rest:?}");
}

/// The kernel under the shipped `fw` binary, its console the process's
/// piped stdin (not a terminal: cooked, so `fw`'s console does the line
/// handling and the kernel never echoes). Recorded live with clients held
/// open across a `uuid`; replayed with no stdin and no network; sought to
/// just before the `uuid` read with `--at`, where the held connections are
/// reset and a new client is served live.
#[test]
fn fw_runs_records_replays_and_seeks_the_kernel() {
    let dir = guest_dir();
    std::fs::write(dir.path().join("kernel.json"), ASSEMBLY).unwrap();
    std::fs::create_dir(dir.path().join("rec")).unwrap();
    let port = free_port();
    let publish = format!("{port}:{GUEST_PORT}");

    let mut fw = Fw::spawn(
        dir.path(),
        &["run", "kernel.json", "-p", &publish, "--record", "rec"],
        true,
    );
    fw.shows("kernel: listening on 7000", 1);
    let held: Vec<_> = (0..4).map(|i| blocking_client(port, i)).collect();
    fw.type_line("uuid");
    fw.shows("uuid ", 1);
    let clients: Vec<_> = (4..12)
        .map(|i| std::thread::spawn(move || finish_client(blocking_client(port, i))))
        .collect();
    for client in clients {
        client.join().unwrap();
    }
    for stream in held {
        finish_client(stream);
    }
    fw.stats_until(|s| s["accepted"] == 12 && s["conns"] == 0);
    fw.type_line("quit");
    let (code, recorded) = fw.finish();
    assert_eq!(code, Some(0), "{recorded}");
    assert!(!recorded.contains('\r'), "cooked output: {recorded:?}");
    assert!(recorded.contains("kernel: halted"), "{recorded}");

    // Replay: no stdin, no network; every operation answered and checked
    // against the recording, so the kernel's output is the recorded one.
    let (code, replayed) = Fw::spawn(
        dir.path(),
        &["run", "kernel.json", "--replay", "rec"],
        false,
    )
    .finish();
    assert_eq!(code, Some(0), "{replayed}");
    // Effects are not re-executed (spec 12): the replay prints nothing.
    assert!(replayed.is_empty(), "{replayed}");

    // Seek to just before the uuid read, on the session timeline.
    let session = LogStore::open(structfs_json_store::JsonlFileBacking::new(
        dir.path().join("rec/session.jsonl"),
    ))
    .and_then(|mut log| featherweight_runtime::transcript::read_log_sync(&mut log))
    .unwrap();
    let uuid = session
        .iter()
        .map(|v| structfs_serde_store::from_value::<SessionEntry>(v.clone()).unwrap())
        .find(|e| e.path == at("iso/random/uuid"))
        .expect("the uuid read is on the timeline");
    let before = (uuid.seq - 1).to_string();
    let mut fw = Fw::spawn(
        dir.path(),
        &[
            "run",
            "kernel.json",
            "-p",
            &publish,
            "--seek",
            "rec",
            "--at",
            &before,
        ],
        true,
    );
    let output = fw.shows("uuid ", 1);
    assert!(
        output.starts_with("uuid "),
        "the prefix printed nothing: {output}"
    );
    fw.stats_until(|s| s["resets"] == 4 && s["conns"] == 0);
    finish_client(blocking_client(port, 99));
    fw.stats_until(|s| s["accepted"] == 5 && s["conns"] == 0);
    fw.type_line("quit");
    let (code, sought) = fw.finish();
    assert_eq!(code, Some(0), "{sought}");
    assert!(sought.contains("kernel: halted"), "{sought}");
}
