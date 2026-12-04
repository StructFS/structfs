//! A zaqaru-shaped kernel through the real core-wasm Block ABI: the
//! `kernel` example of `featherweight-guest`, built for wasm32, multiplexes
//! a published TCP line server, the console and a timer on one wasm thread
//! — one watch on `tcp/ready/wait`, one on `iso/console/ready`, one on
//! `iso/console/tx/ready` while its output waits, a tick on
//! `iso/time/after/{ms}`; draining `iso/server/requests/pending` while work
//! is runnable and parking on `iso/server/requests` only when idle — using
//! nothing but what `fw` grants (`$net`) and `/iso`.
//!
//! Live: many host TCP clients at once beside scripted console input, the
//! kernel's operations bounded by work, as the session log (not the guest)
//! counts them — and a kernel that never parks fails that bound. Recorded
//! runs replay with no network and no stdin, operation for operation, and a
//! corrupted recording does not. A seek to the middle resets the
//! connections, re-binds the listener and serves new clients live. A
//! stalled stdout never parks the kernel. Policy refusals and budgets reach
//! the guest as typed errors and leave it serving.
//!
//! The guest is built by a nested `cargo build --target
//! wasm32-unknown-unknown`: the target must be installed (the test fails,
//! saying so, when it is not).

use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use featherweight::network::{self, NetworkGrant, Publication};
use featherweight_runtime::{
    host_store, AssemblyDef, AssemblyInstance, BlockState, HostStore, Runtime, RuntimeConfig,
    ScriptedStdio, SessionEntry, Stdio, TranscriptMode, TranscriptProvider, TtyMode,
};
use structfs_core_store::{Error, Path, Reader, Value};
use structfs_json_store::{LogStore, MemoryAppendBacking};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};

/// The guest port the kernel listens on (published on a free host port).
const GUEST_PORT: u16 = 7000;
/// The kernel's tick.
const TICK_MS: u64 = 20;

/// The assembly, its kernel configured with `extra` config fields too.
fn assembly(extra: &str) -> String {
    format!(
        r#"{{
    "assembly": "kernel",
    "blocks": {{"kernel": {{"artifact": "kernel.wasm", "stdio": "host"}}}},
    "public": "kernel",
    "imports": {{"net": "the network"}},
    "wiring": ["kernel:/services/network -> $net"],
    "config": {{"kernel": {{"port": {GUEST_PORT}, "tick_ms": {TICK_MS}{extra}}}}}
}}"#
    )
}

/// Environment the outer build sets that would change how the guest is
/// built (coverage instrumentation, a wrapper, another target dir); the
/// rest — network and registry settings among it — is kept.
fn affects_the_build(key: &str) -> bool {
    matches!(
        key,
        "CARGO_TARGET_DIR"
            | "CARGO_ENCODED_RUSTFLAGS"
            | "RUSTFLAGS"
            | "RUSTDOCFLAGS"
            | "RUSTC_WRAPPER"
            | "RUSTC_WORKSPACE_WRAPPER"
            | "LLVM_PROFILE_FILE"
    ) || key.starts_with("CARGO_BUILD_")
        || key.starts_with("CARGO_LLVM_COV")
        || key.starts_with("CARGO_PROFILE_")
}

/// The kernel example, built once per test process for
/// `wasm32-unknown-unknown` with the cargo running these tests, into a
/// target directory of its own.
fn kernel_wasm() -> &'static PathBuf {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    BUILT.get_or_init(|| guest_example("kernel", &["--features", "value-codecs"]))
}

/// A `featherweight-guest` example, built for `wasm32-unknown-unknown`
/// with `features` (cargo arguments), into a target directory of its own.
/// One per example: the tests build `kernel` (`value-codecs`) and
/// `bytes_echo` (no default features) at once, and two builds of the SDK
/// with different features sharing a target directory could link one's
/// example against the other's library.
fn guest_example(name: &str, features: &[&str]) -> PathBuf {
    let workspace = FsPath::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let target = FsPath::new(env!("CARGO_TARGET_TMPDIR")).join(format!("guest-{name}"));
    let mut build = Command::new(env!("CARGO"));
    for (key, _) in std::env::vars_os() {
        let key = key.to_string_lossy().into_owned();
        if affects_the_build(&key) {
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
            name,
            "--target",
            "wasm32-unknown-unknown",
        ])
        .args(features)
        .output()
        .expect("cargo runs");
    assert!(
        output.status.success(),
        "building the {name} guest for wasm32-unknown-unknown failed \
         (is the target installed? `rustup target add wasm32-unknown-unknown`):\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    target.join(format!(
        "wasm32-unknown-unknown/release/examples/{name}.wasm"
    ))
}

/// The lean SDK end to end (spec 11, *Byte payloads*): `bytes_echo`, built
/// with the SDK's default features off (no serde), declares plain JSON and
/// echoes the console byte for byte — bytes no JSON string holds, through
/// `read_bytes` and `write_bytes` — until its EOF.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_lean_guest_echoes_console_bytes_without_a_codec() {
    let wasm = guest_example("bytes_echo", &["--no-default-features"]);
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(wasm, dir.path().join("echo.wasm")).unwrap();
    let stdio = ScriptedStdio::terminal(24, 80);
    let input: &[u8] = b"hello \0\xff\xfe bytes\n";
    stdio.push(input);
    stdio.push_eof();
    let provided = stdio.clone();
    let runtime = Runtime::new(
        RuntimeConfig::new(tokio::runtime::Handle::current()).with_stdio_provider(Arc::new(
            move |_: &str| Some(Arc::new(provided.clone()) as Arc<dyn Stdio>),
        )),
    );
    let def = AssemblyDef::from_str(
        r#"{"assembly": "echo", "blocks": {"echo": {"artifact": "echo.wasm", "stdio": "host"}}, "public": "echo"}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), dir.path())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), assembly.wait_public_terminal())
        .await
        .expect("the echo finished");
    assembly.shutdown(Duration::from_secs(5)).await;
    let cell = assembly.public_cell();
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    assert_eq!(cell.exit_code(), 0);
    assert_eq!(stdio.output_bytes(), input);
}

#[test]
fn only_build_affecting_variables_are_dropped() {
    for kept in [
        "CARGO_HOME",
        "CARGO_NET_OFFLINE",
        "CARGO_HTTP_PROXY",
        "RUSTUP_TOOLCHAIN",
    ] {
        assert!(!affects_the_build(kept), "{kept}");
    }
    for dropped in [
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_TARGET",
        "CARGO_ENCODED_RUSTFLAGS",
        "RUSTFLAGS",
        "RUSTC_WRAPPER",
        "CARGO_LLVM_COV_TARGET_DIR",
        "LLVM_PROFILE_FILE",
    ] {
        assert!(affects_the_build(dropped), "{dropped}");
    }
}

/// The SDK's `block_alloc(8)` is 8-aligned (spec 11), so a host may take
/// the `manifest` call's ret record from it; and the manifest it fills
/// there points at the guest's own bytes. (wasm32's allocator aligns to 8
/// anyway, so this cannot catch a lost alignment request: the SDK's
/// `alloc_tests` pin the layout under a misaligning allocator.)
#[test]
fn the_sdk_block_alloc_is_8_aligned() {
    use featherweight_runtime::adapter::{self, wasmtime};
    use featherweight_runtime::core_wasm::{self, CoreImports};
    use featherweight_runtime::NoOpStore;
    use structfs_core_store::{Format, NoCodec};

    struct Host(CoreImports<NoOpStore, NoCodec>);
    let mut config = wasmtime::Config::new();
    adapter::configure_engine(&mut config);
    let engine = wasmtime::Engine::new(&config).unwrap();
    let mut linker = wasmtime::Linker::<Host>::new(&engine);
    core_wasm::add_to_linker(&mut linker, |host| &mut host.0).unwrap();
    let module = wasmtime::Module::from_file(&engine, kernel_wasm()).unwrap();
    let imports = CoreImports::new(NoOpStore, NoCodec, Format::OCTET_STREAM);
    let mut store = wasmtime::Store::new(&engine, Host(imports));
    adapter::arm_store(&mut store, Some(100_000_000), false, || Ok(())).unwrap();
    let instance = linker.instantiate(&mut store, &module).unwrap();
    let alloc = instance
        .get_typed_func::<i32, i32>(&mut store, "block_alloc")
        .unwrap();
    for len in [1, 3, 13, 100, 4097] {
        // Between other sizes, so an 8-byte request is not 8-aligned by
        // the allocator's habit alone.
        alloc.call(&mut store, len).unwrap();
        let ptr = alloc.call(&mut store, 8).unwrap();
        assert!(ptr != 0 && ptr % 8 == 0, "block_alloc(8) = {ptr}");
    }
    let ret = alloc.call(&mut store, 8).unwrap();
    let manifest = instance
        .get_typed_func::<i32, i32>(&mut store, "manifest")
        .unwrap();
    assert_eq!(manifest.call(&mut store, ret).unwrap(), 0);
    let memory = instance.get_memory(&mut store, "memory").unwrap();
    let mut record = [0u8; 8];
    memory.read(&store, ret as usize, &mut record).unwrap();
    let ptr = u32::from_le_bytes(record[..4].try_into().unwrap()) as usize;
    let len = u32::from_le_bytes(record[4..].try_into().unwrap()) as usize;
    let json: serde_json::Value =
        serde_json::from_slice(&memory.data(&store)[ptr..ptr + len]).unwrap();
    assert!(json.get("serialization").is_some(), "{json}");
}

/// A directory holding the assembly's `kernel.wasm`.
fn guest_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(kernel_wasm(), dir.path().join("kernel.wasm")).unwrap();
    // The kernels run in this process, serving dozens of host sockets
    // each, several tests at once: raise the open-file limit as `fw`
    // does at startup (a shell's default is 256 on macOS).
    featherweight::raise_open_file_limit();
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

fn net_import(grant: &NetworkGrant, def: &AssemblyDef, dir: &FsPath) -> HashMap<String, HostStore> {
    HashMap::from([(
        network::IMPORT.to_string(),
        grant
            .import(tokio::runtime::Handle::current(), def, dir)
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

    /// Start `text` live with `grant`'s network.
    fn start(&self, text: &str, grant: &NetworkGrant, dir: &FsPath) -> Arc<AssemblyInstance> {
        let def = AssemblyDef::from_str(text).unwrap();
        self.runtime()
            .instantiate(&def, net_import(grant, &def, dir), dir)
            .unwrap()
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

/// What the session log — never the guest — says the kernel did.
#[derive(Debug, Default)]
struct Ops {
    total: u64,
    /// Parked mailbox reads.
    parks: u64,
    /// Non-parking mailbox drains.
    drains: u64,
    /// `tcp/ready` lens reads.
    lens: u64,
    /// Byte reads (`rx/{max}`, connections and console) that took bytes
    /// or EOF, and that found nothing.
    rx_found: u64,
    rx_absent: u64,
    /// Accepts that took a connection.
    accepted: u64,
}

fn ops(entries: &[SessionEntry]) -> Ops {
    let mut ops = Ops::default();
    for entry in entries.iter().filter(|e| e.block == "kernel/kernel") {
        ops.total += 1;
        let path = entry.path.to_string();
        let found = entry.outcome == "found";
        match path.as_str() {
            "iso/server/requests" => ops.parks += 1,
            "iso/server/requests/pending" => ops.drains += 1,
            "services/network/tcp/ready" => ops.lens += 1,
            _ if path.contains("/rx/") && entry.op == "read" => {
                if found {
                    ops.rx_found += 1;
                } else if entry.outcome == "absent" {
                    ops.rx_absent += 1;
                }
            }
            _ if path.ends_with("/accept") && found => ops.accepted += 1,
            _ => {}
        }
    }
    ops
}

/// The no-spin bound, over the session log alone: parks are bounded by
/// what the clients and the clock gave the kernel to do, and every kind of
/// operation that finds nothing by the operations that found something.
/// A kernel that polls instead of parking breaks it many times over.
fn spin_bound(ops: &Ops, clients: u64, elapsed: Duration) -> Result<(), String> {
    let ticks = elapsed.as_millis() as u64 / TICK_MS + 2;
    let slack = 32;
    let checks = [
        // Each client connects, sends at most three times and ends: at
        // most four wakeups each, however unbatched they arrive.
        ("parks", ops.parks, clients * 4 + ticks + slack),
        (
            "absent rx reads",
            ops.rx_absent,
            ops.rx_found + ops.parks + slack,
        ),
        ("mailbox drains", ops.drains, ops.rx_found + slack),
        ("lens reads", ops.lens, ops.parks + ops.drains + slack),
        (
            "operations",
            ops.total,
            8 * (ops.rx_found + ops.accepted + ops.parks + ops.drains) + 8 * slack,
        ),
    ];
    let broken: Vec<String> = checks
        .iter()
        .filter(|(_, got, bound)| got > bound)
        .map(|(what, got, bound)| format!("{what}: {got} > {bound}"))
        .collect();
    if broken.is_empty() {
        Ok(())
    } else {
        Err(format!("{} ({ops:?})", broken.join("; ")))
    }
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

/// Ask for `stats` on the console until `done` holds of them.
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

/// Read the kernel's `stats` (a served request) until `done` holds.
async fn served_until(assembly: &AssemblyInstance, done: impl Fn(&Value) -> bool) {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let stats = assembly.read(at("stats")).await.unwrap().expect("stats");
            if done(&stats) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the kernel's stats settled");
}

fn count(stats: &Value, key: &str) -> i64 {
    match stats.get(&at(key)) {
        Some(Value::Integer(n)) => *n,
        other => panic!("{key}: {other:?}"),
    }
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
    /// Streams [`BULK_BYTES`] through small socket buffers, reading
    /// nothing until the kernel's transmit backs up.
    Bulk,
}

const BULK_BYTES: usize = 512 * 1024;
const BULK_LINE: usize = 1024;

fn kind(i: usize) -> Kind {
    match i % 8 {
        _ if i == 0 => Kind::Bulk,
        3 => Kind::Quit,
        5 => Kind::Reset,
        _ => Kind::HalfClose,
    }
}

/// Whether the host sees a connection of the kernel's waiting for room
/// (`interest: write`) — read through the host's observer, never the
/// guest's namespace.
fn backed_up(observer: &structfs_net::Observer) -> bool {
    let mut observer = observer.clone();
    let read = |observer: &mut structfs_net::Observer, path: &str| {
        observer
            .read(&at(path))
            .ok()
            .flatten()
            .and_then(|record| record.into_value(&structfs_core_store::NoCodec).ok())
    };
    let Some(Value::Map(conns)) = read(&mut observer, "endpoints/kernel/tcp/conns") else {
        return false;
    };
    conns.keys().any(|id| {
        read(
            &mut observer,
            &format!("endpoints/kernel/tcp/conns/{id}/interest"),
        ) == Some(Value::from("write"))
    })
}

/// A stream with small socket buffers, so backpressure reaches the kernel
/// after little data.
async fn small_buffered(port: u16) -> TcpStream {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let socket = TcpSocket::new_v4().unwrap();
            socket.set_send_buffer_size(4096).unwrap();
            socket.set_recv_buffer_size(4096).unwrap();
            match socket.connect(([127, 0, 0, 1], port).into()).await {
                Ok(stream) => return stream,
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .expect("the kernel listens on its published port")
}

/// Stream [`BULK_BYTES`] of lines, reading nothing back until the host
/// observes the kernel waiting for room on this connection (it asked for
/// a small send buffer, and the client's is small too): then every byte
/// must come back. Deterministic: the kernel backs up because nothing
/// reads, whatever the timing.
async fn bulk(port: u16, observer: structfs_net::Observer) {
    let stream = small_buffered(port).await;
    let (mut rx, mut tx) = stream.into_split();
    let line = format!("{}\n", "x".repeat(BULK_LINE - 1));
    let writer = tokio::spawn(async move {
        for _ in 0..BULK_BYTES / BULK_LINE {
            tx.write_all(line.as_bytes()).await.unwrap();
        }
        tx.shutdown().await.unwrap();
    });
    tokio::time::timeout(Duration::from_secs(20), async {
        while !backed_up(&observer) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the kernel's transmit backed up");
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
    assert_eq!(got, BULK_BYTES, "the whole stream echoed");
}

/// Client `i`'s whole conversation with the kernel.
async fn client(port: u16, i: usize, observer: structfs_net::Observer) {
    if kind(i) == Kind::Bulk {
        return bulk(port, observer).await;
    }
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
        Kind::HalfClose | Kind::Bulk => {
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

/// What one run of the scenario saw.
struct Ran {
    output: String,
    stats: HashMap<String, u64>,
    elapsed: Duration,
}

/// The live scenario: `clients` host clients at once through the published
/// port while the console takes a command; a served `stats` read, a
/// submitted mark, refused writes and a signal on the same mailbox; `stats`
/// on the console once they are done (the counters `Ran` keeps); the
/// console's EOF — which gives the terminal back — after which one more
/// client is served; and shutdown, which the kernel answers by closing up.
async fn live_scenario(harness: &Harness, dir: &FsPath, clients: usize) -> Ran {
    let stdio = harness.stdio.clone().expect("a console");
    let port = free_port();
    let grant = grant(port);
    let observer = grant.observer();
    let started = Instant::now();
    let assembly = harness.start(&assembly(r#", "sndbuf": 4096"#), &grant, dir);
    console_shows(&stdio, "kernel: listening on 7000", 1).await;
    assert_eq!(
        stdio.mode(),
        Some(TtyMode::Raw),
        "the kernel holds the terminal raw"
    );

    let tasks: Vec<_> = (0..clients)
        .map(|i| tokio::spawn(client(port, i, observer.clone())))
        .collect();
    // Typed while the clients run, as one write (as a terminal delivers a
    // pasted line), and answered before anything else is said.
    stdio.push("stats\r");
    console_shows(&stdio, "stats conns=", 1).await;
    // Served requests and signals arrive on the same mailbox, meanwhile.
    let served = assembly.read(at("stats")).await.unwrap().expect("stats");
    assert!(
        matches!(served.get(&at("accepted")), Some(Value::Integer(_))),
        "{served:?}"
    );
    assert!(assembly.signal("kernel", "usr1", Value::Null));
    console_shows(&stdio, "kernel: signal usr1", 1).await;
    stdio.push("bogus\r");
    for task in tasks {
        task.await.unwrap();
    }
    // Every connection released (resets are seen once the kernel reads).
    let resets = (0..clients).filter(|i| kind(*i) == Kind::Reset).count() as u64;
    stats_until(&stdio, |s| s["conns"] == 0 && s["resets"] == resets).await;
    let served = assembly.read(at("stats")).await.unwrap().expect("stats");
    assert_eq!(count(&served, "accepted"), clients as i64);
    assert_eq!(assembly.read(at("nothing")).await.unwrap(), None);
    // A submit's answer is the path it opened, and reads back.
    let mark = assembly
        .write(at("marks"), Value::from("first"))
        .await
        .unwrap();
    assert_eq!(mark, at("marks/0"));
    assert_eq!(
        assembly.read(at("marks/0")).await.unwrap(),
        Some(Value::from("first"))
    );
    assert!(matches!(
        assembly.write(at("stats"), Value::Null).await,
        Err(Error::PermissionDenied { .. })
    ));
    match assembly.write(at("nowhere"), Value::Null).await {
        Err(Error::NotFound { path }) => assert_eq!(path, at("nowhere")),
        other => panic!("{other:?}"),
    }
    // The console ends: the kernel lets the terminal go, and serves on.
    stdio.finish();
    console_shows(&stdio, "kernel: console closed", 1).await;
    assert_eq!(stdio.mode(), Some(TtyMode::Cooked));
    short_client(port, clients).await;
    served_until(&assembly, |s| {
        count(s, "accepted") == clients as i64 + 1 && count(s, "conns") == 0
    })
    .await;

    assembly.shutdown(Duration::from_secs(5)).await;
    let elapsed = started.elapsed();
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
    Ran {
        stats: counters(&output),
        output,
        elapsed,
    }
}

/// Live: 64 host clients at once, half-closing, quitting, resetting and
/// one streaming until its transmit backs up, beside console input — every
/// echo and answer right — and the kernel's operations within the no-spin
/// bound, as the session log counts them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_wasm_thread_serves_many_connections_and_the_console_without_spinning() {
    let dir = guest_dir();
    let clients = 64;
    let harness = Harness::new(TranscriptMode::Off, Some(ScriptedStdio::terminal(24, 80)));
    let ran = live_scenario(&harness, dir.path(), clients).await;
    let stats = &ran.stats;
    assert_eq!(stats["accepted"], clients as u64);
    assert_eq!(stats["conns"], 0);
    // The bulk stream backed the kernel's transmit up: it waited for room
    // (interest `write`) rather than reading what it could not answer.
    assert!(stats["interest"] >= 1, "{stats:?}");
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
    let entries = session(&harness.session).await;
    let ops = ops(&entries);
    eprintln!("{ops:?} in {:?}", ran.elapsed);
    spin_bound(&ops, clients as u64, ran.elapsed).unwrap();
    assert!(ops.parks > 0 && ops.rx_found > 0, "{ops:?}");
}

/// The negative control: the same kernel told to poll instead of park
/// (`config/spin`) serves the same clients — and breaks the no-spin bound,
/// so the bound measures something.
///
/// Its recording does not grow with its spinning (spec 12, *Repeated
/// Operations*): an idle round of the loop asks the same questions and is
/// answered the same, so the rounds between two events are one repeat
/// line, and the transcript's lines are bounded by what happened — the
/// session log's operations that found something — however long it spun.
/// The recording replays operation for operation.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kernel_that_never_parks_breaks_the_spin_bound() {
    let dir = guest_dir();
    let stdio = ScriptedStdio::terminal(24, 80);
    let provider = memory_transcripts();
    let harness = Harness::new(
        TranscriptMode::Record(provider.clone()),
        Some(stdio.clone()),
    );
    let port = free_port();
    let started = Instant::now();
    let spin = r#", "spin": true"#;
    let assembly = harness.start(&assembly(spin), &grant(port), dir.path());
    console_shows(&stdio, "kernel: spinning", 1).await;
    let clients: Vec<_> = (0..4)
        .map(|i| tokio::spawn(short_client(port, i)))
        .collect();
    for client in clients {
        client.await.unwrap();
    }
    // Spinning idle, well past the clients.
    let deadline = Instant::now() + Duration::from_secs(30);
    while ops(&session(&harness.session).await).drains < 400 {
        assert!(Instant::now() < deadline, "the kernel stopped spinning");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assembly.shutdown(Duration::from_secs(5)).await;
    let elapsed = started.elapsed();
    assert_eq!(assembly.public_cell().exit_code(), 0);
    let entries = session(&harness.session).await;
    let ops = ops(&entries);
    let broken = spin_bound(&ops, 4, elapsed).expect_err("a spinning kernel passed the bound");
    eprintln!("spinning: {broken}");

    // What the spinning cost the recording.
    let log = featherweight_runtime::transcript::read_log(&provider("kernel/kernel").unwrap())
        .await
        .unwrap();
    let operations: Vec<(u64, Value)> = featherweight_runtime::transcript::operations(&log)
        .unwrap()
        .collect();
    let repeats: Vec<&Value> = log
        .iter()
        .filter(|line| featherweight_runtime::transcript::is_repeat_record(line))
        .collect();
    let drains = operations
        .iter()
        .filter(|(_, op)| op.get(&at("path")) == Some(&Value::from("iso/server/requests/pending")))
        .count();
    // What happened: connections accepted and reads that took bytes.
    let events = (ops.accepted + ops.rx_found) as usize;
    eprintln!(
        "spinning transcript: {} lines ({} repeat lines) for {} operations, {drains} drains; \
         {events} events, in {elapsed:?}",
        log.len(),
        repeats.len(),
        operations.len()
    );
    assert_eq!(
        operations.len() as u64,
        ops.total,
        "an operation per witness"
    );
    // Each witness links the line its operation occupies — a repeat line
    // for every operation it stands for.
    let linked: Vec<Option<u64>> = entries
        .iter()
        .filter(|e| e.block == "kernel/kernel")
        .map(|e| e.entry)
        .collect();
    let lines: Vec<Option<u64>> = operations.iter().map(|(line, _)| Some(*line)).collect();
    assert_eq!(linked, lines);
    assert!(drains >= 400, "{drains} drains: the kernel did not spin");
    assert!(!repeats.is_empty());
    // Each event breaks the idle cycle once: the operations serving it, two
    // rounds of the loop written out again, and a repeat line — a bound in
    // events, with none of the drains in it.
    assert!(
        log.len() <= 16 * events + 64,
        "{} lines for {events} events",
        log.len()
    );
    assert!(
        log.len() * 10 < operations.len(),
        "{} lines for {} operations",
        log.len(),
        operations.len()
    );
    // Every operation of the recorded run, in a fraction of the lines.
    let replayed = replay_with(provider, dir.path(), spin).await.unwrap();
    assert_eq!(replayed, timeline(&entries));
}

/// Run the assembly to its end with `$net` unmounted and no console: the
/// transcript is the world. The kernel's timeline, or its failure.
async fn replay(provider: Arc<TranscriptProvider>, dir: &FsPath) -> Result<Vec<String>, String> {
    replay_with(provider, dir, r#", "sndbuf": 4096"#).await
}

/// [`replay`], the kernel configured with `extra` config fields.
async fn replay_with(
    provider: Arc<TranscriptProvider>,
    dir: &FsPath,
    extra: &str,
) -> Result<Vec<String>, String> {
    let harness = Harness::new(TranscriptMode::Replay(provider), None);
    let def = AssemblyDef::from_str(&assembly(extra)).unwrap();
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
    if public.state() != BlockState::Stopped || public.exit_code() != 0 {
        return Err(format!(
            "{:?} (exit {}): {:?}",
            public.state(),
            public.exit_code(),
            public.last_error()
        ));
    }
    Ok(timeline(&session(&harness.session).await))
}

/// Record the live scenario into files (as `fw --record` does).
async fn record(effects: bool, dir: &FsPath, recording: &FsPath) -> (Ran, Vec<String>) {
    let provider = file_transcripts(recording);
    let mut harness = Harness::new(
        TranscriptMode::Record(provider),
        Some(ScriptedStdio::terminal(24, 80)),
    );
    harness.effects = effects;
    let ran = live_scenario(&harness, dir, 64).await;
    let recorded = timeline(&session(&harness.session).await);
    assert!(recorded.len() > 500, "{} operations", recorded.len());
    (ran, recorded)
}

/// Record the live scenario (with or without `--record-effects`), then
/// replay it with no network and no stdin: the kernel makes the same
/// operations with the same outcomes, every write's digest checked against
/// the recording; kept payloads are what the console showed.
async fn record_then_replay(effects: bool) {
    let dir = guest_dir();
    let recording = tempfile::tempdir().unwrap();
    let (ran, recorded) = record(effects, dir.path(), recording.path()).await;
    let provider = file_transcripts(recording.path());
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

    // What drains cost the recording: every one is a recorded input, the
    // empty ones too. A kernel that drains only while work is runnable
    // records a drain per round of work, not per unit of time.
    let drains: Vec<&Value> = log
        .iter()
        .filter(|entry| entry.get(&at("path")) == Some(&Value::from("iso/server/requests/pending")))
        .collect();
    let empty = drains
        .iter()
        .filter(|entry| {
            entry
                .get(&at("answer"))
                .is_some_and(|a| format!("{a:?}").contains("Array([])"))
        })
        .count();
    let checks = log
        .iter()
        .filter(|entry| entry.get(&at("path")) == Some(&Value::from("iso/shutdown/requested")))
        .count();
    let bytes = std::fs::metadata(recording.path().join("kernel_kernel.jsonl"))
        .unwrap()
        .len();
    eprintln!(
        "transcript: {} entries, {bytes} bytes; {} drains ({empty} empty), {checks} shutdown checks",
        log.len(),
        drains.len()
    );
    assert!(
        drains.len() + checks <= log.len() / 4,
        "drains dominate the transcript: {} + {checks} of {}",
        drains.len(),
        log.len()
    );

    let replayed = replay(provider, dir.path()).await.unwrap();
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

/// The replay's negative control: one recorded `rx` answer changed — the
/// bytes a client sent — and the replayed kernel echoes what the recording
/// says it never wrote; the replay refuses to go on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replay_of_a_tampered_recording_fails() {
    let dir = guest_dir();
    let recording = tempfile::tempdir().unwrap();
    record(false, dir.path(), recording.path()).await;
    let file = recording.path().join("kernel_kernel.jsonl");
    let text = std::fs::read_to_string(&file).unwrap();
    // "hello " in the recorded bytes, as base64: `aGVsbG8g`, "jello ".
    let (hello, jello) = ("aGVsbG8g", "amVsbG8g");
    let index = text
        .lines()
        .position(|line| line.contains("/rx/") && line.contains(hello))
        .unwrap_or_else(|| panic!("no rx answer carrying 'hello ' was recorded:\n{text}"));
    let lines: Vec<String> = text
        .lines()
        .enumerate()
        .map(|(i, line)| match i == index {
            true => line.replacen(hello, jello, 1),
            false => line.to_string(),
        })
        .collect();
    std::fs::write(&file, lines.join("\n") + "\n").unwrap();
    let failure = replay(file_transcripts(recording.path()), dir.path())
        .await
        .expect_err("a tampered recording replayed");
    assert!(failure.contains("Failed"), "{failure}");
    // The kernel's own handling of the refused write is beside the point:
    // the run failed with the divergence.
    assert!(failure.contains("replay diverged"), "{failure}");
}

/// The seek horizon just before the first operation on `path`, counted in
/// operations (class records occupy none; a repeat line stands for its
/// count).
fn horizon_at(entries: &[Value], path: &str) -> u64 {
    featherweight_runtime::transcript::operations(entries)
        .unwrap()
        .position(|(_, entry)| entry.get(&at("path")) == Some(&Value::from(path)))
        .unwrap() as u64
}

/// Seek to the middle of a run — eight connections open, the console's
/// `uuid` the horizon — and go live: the connections read `reset` (the
/// kernel's re-armed `tcp/ready/wait` watch fires for them at once, and it
/// releases them), the published listener is re-bound under its id, and
/// new host clients are served live; the terminal is raw again for the
/// live console, Ctrl-D ends the kernel, and the terminal is cooked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_seek_to_the_middle_resets_connections_and_keeps_serving() {
    let dir = guest_dir();
    let provider = memory_transcripts();
    let port = free_port();
    let text = assembly("");

    // The recorded run.
    let stdio = ScriptedStdio::terminal(24, 80);
    let harness = Harness::new(
        TranscriptMode::Record(provider.clone()),
        Some(stdio.clone()),
    );
    let assembly = harness.start(&text, &grant(port), dir.path());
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
    let assembly = sought.start(&text, &grant(port), dir.path());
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
    // Ctrl-D on a raw terminal ends the kernel.
    live.push([0x04]);
    tokio::time::timeout(Duration::from_secs(10), assembly.wait_public_terminal())
        .await
        .expect("Ctrl-D ended the kernel");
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
    let assembly = harness.start(&assembly(""), &grant(port), dir.path());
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

/// Standard output that nobody reads never parks the kernel: behind a
/// stalled terminal it keeps its console output to itself (sending at most
/// `tx/room`, then a watch on `tx/ready`), serves connections and requests
/// meanwhile, and delivers everything, in order, once output flows.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalled_stdout_never_parks_the_kernel() {
    let dir = guest_dir();
    let stdio = ScriptedStdio::terminal(24, 80);
    let harness = Harness::new(TranscriptMode::Off, Some(stdio.clone()));
    let port = free_port();
    let assembly = harness.start(&assembly(""), &grant(port), dir.path());
    console_shows(&stdio, "kernel: listening on 7000", 1).await;
    stdio.stall_output();
    // Far more than the output's 64 KiB of room.
    let commands = 600;
    stdio.push("stats\r".repeat(commands));
    served_until(&assembly, |s| count(s, "console") == 6 * commands as i64).await;
    // Still serving: connections and requests, while stdout is stuck.
    let clients: Vec<_> = (0..4)
        .map(|i| tokio::spawn(short_client(port, i)))
        .collect();
    for client in clients {
        client.await.unwrap();
    }
    served_until(&assembly, |s| {
        count(s, "accepted") == 4 && count(s, "conns") == 0
    })
    .await;
    let stuck = stdio.output();
    assert!(
        stuck.matches("stats conns=").count() < commands,
        "{}",
        stuck.len()
    );
    stdio.resume_output();
    let output = console_shows(&stdio, "stats conns=", commands).await;
    // In order: every echo directly before its answer.
    assert_eq!(output.matches("stats\r\nstats conns=").count(), commands);

    // Stalled again, and shut down: the last words cannot go out, so the
    // kernel drops them after a short wait — and still cooks the terminal
    // and completes its shutdown, well inside the deadline.
    stdio.stall_output();
    let before = stdio.output().matches("stats conns=").count();
    stdio.push("stats\r".repeat(commands));
    served_until(&assembly, |s| count(s, "console") == 12 * commands as i64).await;
    let asked = Instant::now();
    let report = assembly.shutdown(Duration::from_secs(5)).await;
    assert!(report.complete());
    assert!(
        asked.elapsed() < Duration::from_secs(3),
        "{:?}",
        asked.elapsed()
    );
    assert_eq!(assembly.public_cell().exit_code(), 0);
    assert_eq!(stdio.mode(), Some(TtyMode::Cooked));
    let entries = session(&harness.session).await;
    assert!(
        entries
            .iter()
            .any(|e| e.path == at("iso/shutdown/complete") && e.outcome == "wrote"),
        "no shutdown/complete"
    );
    stdio.resume_output();
    let after = stdio.output();
    assert!(
        after.matches("stats conns=").count() > before,
        "nothing queued went out"
    );
    assert!(
        !after.contains("kernel: halted"),
        "the last words were not dropped"
    );
}

/// A firehose client — writing and reading as fast as it can — keeps the
/// kernel's scheduler always runnable, so it drains its mailbox without
/// ever parking; a shutdown, which a drain never carries, still reaches it
/// (`mailbox::shutdown_requested`): it closes the connection in order and
/// completes its shutdown promptly.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shutdown_reaches_a_kernel_that_always_has_work() {
    let dir = guest_dir();
    let stdio = ScriptedStdio::terminal(24, 80);
    let provider = memory_transcripts();
    let harness = Harness::new(
        TranscriptMode::Record(provider.clone()),
        Some(stdio.clone()),
    );
    let port = free_port();
    // Small reads: a streaming connection always spends its round's budget
    // (4 reads of 1 KiB), however little the client keeps buffered.
    let assembly = harness.start(&assembly(r#", "read_max": 1024"#), &grant(port), dir.path());
    console_shows(&stdio, "kernel: listening on 7000", 1).await;
    let started = Instant::now();

    let stream = connect(port).await;
    let (mut rx, mut tx) = stream.into_split();
    let writer = tokio::spawn(async move {
        let chunk = vec![b'z'; 64 * 1024];
        let mut sent = 0usize;
        while tx.write_all(&chunk).await.is_ok() {
            sent += chunk.len();
        }
        sent
    });
    let reader = tokio::spawn(async move {
        let mut buf = vec![0u8; 64 * 1024];
        let mut got = 0usize;
        loop {
            match rx.read(&mut buf).await {
                Ok(0) => return Ok(got),
                Ok(n) => got += n,
                Err(error) => return Err(error),
            }
        }
    });
    // Streaming without pause: the kernel's rounds are drains, not parks.
    served_until(&assembly, |s| count(s, "drains") >= 1).await;
    eprintln!("draining after {:?}", started.elapsed());
    let asked = Instant::now();
    let report = assembly.shutdown(Duration::from_secs(5)).await;
    eprintln!("shut down in {:?}", asked.elapsed());
    assert!(report.complete());
    assert!(
        asked.elapsed() < Duration::from_secs(3),
        "{:?}",
        asked.elapsed()
    );
    let public = assembly.public_cell();
    assert_eq!(
        public.state(),
        BlockState::Stopped,
        "{:?}",
        public.last_error()
    );
    assert_eq!(public.exit_code(), 0);
    // The connection was closed, not abandoned: the client sees it end
    // (EOF, or a reset for the bytes it sent that the kernel never read).
    let got = tokio::time::timeout(Duration::from_secs(10), reader)
        .await
        .expect("the client saw the connection end")
        .unwrap();
    eprintln!(
        "firehose echoed {got:?} bytes, ended after {:?}",
        asked.elapsed()
    );
    writer.abort();
    let output = console_shows(&stdio, "kernel: halted", 1).await;
    assert!(output.contains("conns=0"), "{output}");
    assert_eq!(stdio.mode(), Some(TtyMode::Cooked));
    let entries = session(&harness.session).await;
    assert!(entries
        .iter()
        .any(|e| e.path == at("iso/shutdown/complete") && e.outcome == "wrote"));

    // The transcript cost of draining: each drain (and its shutdown check)
    // is a recorded input, but this kernel drains only while a round of
    // work is runnable — so drains are bounded by the reads that found
    // bytes, and grow with traffic, not with time.
    let log = featherweight_runtime::transcript::read_log(&provider("kernel/kernel").unwrap())
        .await
        .unwrap();
    let on = |path: &str| {
        log.iter()
            .filter(|entry| entry.get(&at("path")) == Some(&Value::from(path)))
            .count()
    };
    let drains = on("iso/server/requests/pending");
    let empty = log
        .iter()
        .filter(|entry| {
            entry.get(&at("path")) == Some(&Value::from("iso/server/requests/pending"))
                && entry.get(&at("answer/found/parsed")) == Some(&Value::Array(Vec::new()))
        })
        .count();
    let checks = on("iso/shutdown/requested");
    let ops = ops(&entries);
    eprintln!(
        "firehose transcript: {} entries over {:?}; {drains} drains ({empty} empty), \
         {checks} shutdown checks, {} rx reads with bytes",
        log.len(),
        asked.elapsed(),
        ops.rx_found
    );
    assert!(
        drains > 0 && drains <= ops.rx_found as usize + 2,
        "{drains} drains"
    );
    assert!(checks <= drains + 1, "{checks} checks for {drains} drains");
    // The shutdown was heard in a drain round: the last check answered
    // true, and no parked mailbox read came after it.
    let last_check = log
        .iter()
        .rposition(|entry| entry.get(&at("path")) == Some(&Value::from("iso/shutdown/requested")))
        .expect("the kernel checked for shutdown");
    assert_eq!(
        log[last_check].get(&at("answer/found/parsed")),
        Some(&Value::Bool(true)),
        "{:?}",
        log[last_check]
    );
    assert!(!log[last_check..]
        .iter()
        .any(|entry| entry.get(&at("path")) == Some(&Value::from("iso/server/requests"))));
}

/// A kernel that fails after taking the terminal raw says why in `\r\n`
/// (the carriage would not return otherwise) and gives the terminal back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failing_kernel_reports_raw_and_cooks_the_terminal() {
    let dir = guest_dir();
    let stdio = ScriptedStdio::terminal(24, 80);
    let harness = Harness::new(TranscriptMode::Off, Some(stdio.clone()));
    let text = assembly("").replace("\"port\": 7000", "\"port\": 70000");
    let def = AssemblyDef::from_str(&text).unwrap();
    let port = free_port();
    let assembly = harness
        .runtime()
        .instantiate(&def, net_import(&grant(port), &def, dir.path()), dir.path())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), assembly.wait_public_terminal())
        .await
        .expect("the kernel ended");
    assembly.shutdown(Duration::from_secs(5)).await;
    assert_eq!(assembly.public_cell().exit_code(), 1);
    let output = stdio.output();
    assert!(output.starts_with("kernel: "), "{output:?}");
    assert!(output.ends_with("\r\n"), "{output:?}");
    assert_eq!(stdio.mode(), Some(TtyMode::Cooked));
}

/// Bounds a guest keeps for itself: a line with no end is echoed in pieces
/// rather than held without limit, and a watch whose target keeps failing
/// is re-armed only after a growing backoff — not in a loop.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn endless_lines_and_failing_watches_stay_bounded() {
    let dir = guest_dir();
    let stdio = ScriptedStdio::terminal(24, 80);
    let harness = Harness::new(TranscriptMode::Off, Some(stdio.clone()));
    let port = free_port();
    let assembly = harness.start(&assembly(""), &grant(port), dir.path());
    console_shows(&stdio, "kernel: listening on 7000", 1).await;

    let mut stream = connect(port).await;
    let endless = vec![b'y'; 20 * 1024];
    stream.write_all(&endless).await.unwrap();
    // No newline was sent: what comes back is the line, in pieces.
    let mut got = vec![0u8; 16 * 1024];
    tokio::time::timeout(Duration::from_secs(10), stream.read_exact(&mut got))
        .await
        .expect("an endless line is echoed before it ends")
        .unwrap();
    assert!(got.iter().all(|b| *b == b'y'));
    drop(stream);

    // A connection id that names nothing: every arm fails `not_found`.
    let target = "services/network/tcp/conns/999/ready/read";
    stdio.push(format!("watch {target}\r"));
    console_shows(&stdio, &format!("watch {target}: iso/watches/"), 1).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    let failed = assembly.read(at("stats")).await.unwrap().expect("stats");
    let failed = count(&failed, "failed_watches");
    // 10, 20, 40, 80, 160 ms apart, then 320: a handful, never a flood.
    assert!((2..=8).contains(&failed), "{failed} failed watch events");
    assembly.shutdown(Duration::from_secs(5)).await;
    assert_eq!(assembly.public_cell().exit_code(), 0);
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
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let output = self.output();
            if output.matches(needle).count() >= count {
                return output;
            }
            assert!(
                Instant::now() < deadline,
                "fw never printed {needle:?} x{count}:\n{output}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Type `stats` until `done` holds of the answer.
    fn stats_until(&mut self, done: impl Fn(&HashMap<String, u64>) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let seen = self.output().matches("stats conns=").count();
            self.type_line("stats");
            let output = self.shows("stats conns=", seen + 1);
            if done(&counters(&output)) {
                return;
            }
            assert!(Instant::now() < deadline, "{output}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait for the exit; its code and everything printed.
    fn finish(mut self) -> (Option<i32>, String) {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(
                Instant::now() < deadline,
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

/// A blocking client: `hello`, PING.
fn blocking_client(port: u16, i: usize) -> std::net::TcpStream {
    use std::io::{Read, Write};
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut stream = loop {
        match std::net::TcpStream::connect(("127.0.0.1", port)) {
            Ok(stream) => break stream,
            Err(error) => {
                assert!(Instant::now() < deadline, "{error}");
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

/// Half-close, then the kernel's EOF.
fn finish_client(mut stream: std::net::TcpStream) {
    use std::io::Read;
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    let mut rest = Vec::new();
    stream.read_to_end(&mut rest).unwrap();
    assert!(rest.is_empty(), "{rest:?}");
}

/// The kernel under the shipped `fw` binary, its console the process's
/// piped stdin (not a terminal: cooked, so `fw`'s console does the line
/// handling and the kernel never echoes), its stdout `fw`'s own bounded
/// output. Recorded live with clients held open across a `uuid`; replayed
/// with no stdin and no network; sought to just before the `uuid` read
/// with `--at`, where the held connections are reset and a new client is
/// served live.
#[test]
fn fw_runs_records_replays_and_seeks_the_kernel() {
    let dir = guest_dir();
    std::fs::write(dir.path().join("kernel.json"), assembly("")).unwrap();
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
    // The last words, written as the kernel ended, are out before fw is.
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
