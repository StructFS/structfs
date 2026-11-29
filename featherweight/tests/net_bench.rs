//! Loopback TCP echo through the whole network stack, against a plain
//! Tokio echo: a native block granted `$net` serves echo from its mailbox
//! (runtime watches on the profile's `ready` paths), reached by host
//! clients through a published port — `Resume(Union(switch, Policy(Edge)))`
//! end to end.
//!
//! Ignored by default (it measures, it does not check). Run it in release:
//!
//! ```text
//! cargo test --release -p featherweight --test net_bench -- --ignored --nocapture
//! ```
//!
//! For each server and N concurrent connections (1, 16, 128) it reports
//! bulk throughput (MB/s echoed: every connection streams its share of the
//! bytes and reads the echo back concurrently) and request/response
//! latency (p50/p99 of 64-byte round trips, every connection in lockstep
//! with its own echo). `NET_BENCH_MB` scales the bulk volume (default 64;
//! 512 gives steadier numbers), and `NET_BENCH_ONLY` runs only the servers
//! whose names contain it (`tokio`, `per-conn`, `aggregate`).
//!
//! Two echo blocks: one arms a watch per connection on its `ready/read`
//! (`ready/write` while an echo waits for room); the other arms one watch,
//! on `tcp/ready/wait`, and serves whatever `tcp/ready` lists.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use featherweight::network::{self, NetworkGrant, Publication};
use featherweight_runtime::protocol::{ok_absent, EventEnvelope};
use featherweight_runtime::{
    AssemblyDef, AssemblyInstance, HostStore, Namespace, NativeBlock, Runtime, RuntimeConfig,
};
use structfs_core_store::{Error, Path, Reader, Record, Reference, Value, Writer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const CONNS: [usize; 3] = [1, 16, 128];
const MESSAGE: usize = 64;
const CHUNK: usize = 64 * 1024;

fn at(text: &str) -> Path {
    Path::parse(text).unwrap()
}

fn net(rest: &str) -> String {
    format!("services/network/{rest}")
}

fn read(ns: &mut Namespace, path: &str) -> Result<Option<Value>, Error> {
    ns.read(&at(path))?
        .map(|record| record.into_value(&structfs_serde_store::MultiCodec::standard()))
        .transpose()
}

fn write(ns: &mut Namespace, path: &str, value: Value) -> Result<Path, Error> {
    ns.write(&at(path), Record::parsed(value))
}

fn map<const N: usize>(entries: [(&str, Value); N]) -> Value {
    Value::Map(
        entries
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect::<BTreeMap<_, _>>(),
    )
}

fn arm(ns: &mut Namespace, path: &str, tag: &str) -> Result<(), Error> {
    write(
        ns,
        "iso/watches",
        map([("path", Value::from(path)), ("tag", Value::from(tag))]),
    )?;
    Ok(())
}

/// What a connection is waiting for after a pump.
enum Wait {
    Read,
    Write,
    Closed,
}

/// Move what one connection has: echo everything readable, as far as the
/// transmit room allows. Bytes read but not yet sent wait in `pending`.
fn pump(ns: &mut Namespace, conn: &str, pending: &mut Vec<u8>) -> Result<Wait, Error> {
    loop {
        if !pending.is_empty() {
            match write(ns, &format!("{conn}/tx"), Value::Bytes(pending.clone())) {
                Ok(_) => pending.clear(),
                Err(Error::Overloaded { .. }) => {
                    let room = match read(ns, &format!("{conn}/room"))? {
                        Some(Value::Integer(n)) => n.max(0) as usize,
                        _ => 0,
                    };
                    if room == 0 {
                        return Ok(Wait::Write);
                    }
                    let rest = pending.split_off(room.min(pending.len()));
                    write(ns, &format!("{conn}/tx"), Value::Bytes(pending.clone()))?;
                    *pending = rest;
                    continue;
                }
                Err(_) => return Ok(Wait::Closed),
            }
        }
        match read(ns, &format!("{conn}/rx/{CHUNK}")) {
            Ok(None) => return Ok(Wait::Read),
            Ok(Some(Value::Bytes(bytes))) if bytes.is_empty() => return Ok(Wait::Closed),
            Ok(Some(Value::Bytes(bytes))) => *pending = bytes,
            Ok(Some(_)) | Err(_) => return Ok(Wait::Closed),
        }
    }
}

/// Echo on `config/port` until shutdown, from the mailbox alone: a watch
/// on the listener's `ready` accepts, and a watch per connection on
/// `ready/read` (or `ready/write`, while its echo waits for room) pumps it.
struct PerConnEcho;

impl NativeBlock for PerConnEcho {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        let port = read(ns, "config/port")?.unwrap_or(Value::from(80i64));
        let listener = write(ns, &net("tcp/listen"), map([("port", port)]))?.to_string();
        arm(ns, &format!("{listener}/ready"), "accept")?;
        let mut pending: HashMap<String, Vec<u8>> = HashMap::new();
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
                    let Value::String(tag) = tag else { continue };
                    if tag == "accept" {
                        while let Some(link) = read(ns, &format!("{listener}/accept"))? {
                            let conn = net(&Reference::from_value(&link).expect("a link").path);
                            arm(ns, &format!("{conn}/ready/read"), &conn)?;
                            pending.insert(conn, Vec::new());
                        }
                        arm(ns, &format!("{listener}/ready"), "accept")?;
                        continue;
                    }
                    let conn = tag;
                    let Some(buffer) = pending.get_mut(&conn) else {
                        continue;
                    };
                    let wait = if error.is_some() {
                        Wait::Closed
                    } else {
                        pump(ns, &conn, buffer)?
                    };
                    match wait {
                        Wait::Read => arm(ns, &format!("{conn}/ready/read"), &conn)?,
                        Wait::Write => arm(ns, &format!("{conn}/ready/write"), &conn)?,
                        Wait::Closed => {
                            pending.remove(&conn);
                            write(ns, &conn, Value::Null)?;
                        }
                    }
                }
                _ => {}
            }
        }
        write(ns, "iso/shutdown/complete", Value::map())?;
        Ok(())
    }
}

/// Echo on `config/port` until shutdown with one watch: on
/// `tcp/ready/wait`, re-armed after each event. The event's `tcp/ready`
/// read names every connection with something to do and the listener when
/// an accept is pending. A connection whose echo waits for room switches
/// its interest to `write` (so its unread bytes do not keep it listed),
/// and back to `read` once drained.
struct AggregateEcho;

impl NativeBlock for AggregateEcho {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        let port = read(ns, "config/port")?.unwrap_or(Value::from(80i64));
        let listener = write(ns, &net("tcp/listen"), map([("port", port)]))?;
        let listener_id = listener.iter().last().unwrap_or_default().to_string();
        let listener = listener.to_string();
        let wait = net("tcp/ready/wait");
        let lens = net("tcp/ready");
        arm(ns, &wait, "net")?;
        // Connection id → bytes read, not yet echoed; and those waiting
        // for room.
        let mut pending: HashMap<String, Vec<u8>> = HashMap::new();
        let mut writing: std::collections::HashSet<String> = Default::default();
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
                    let Some(Value::Map(mut ready)) = read(ns, &lens)? else {
                        arm(ns, &wait, "net")?;
                        continue;
                    };
                    if let Some(Value::Map(listeners)) = ready.remove("listeners") {
                        if listeners.contains_key(&listener_id) {
                            while let Some(link) = read(ns, &format!("{listener}/accept"))? {
                                let conn = Reference::from_value(&link).expect("a link").path;
                                let id = conn.rsplit('/').next().unwrap_or_default().to_string();
                                pending.insert(id, Vec::new());
                            }
                        }
                    }
                    let Some(Value::Map(conns)) = ready.remove("conns") else {
                        arm(ns, &wait, "net")?;
                        continue;
                    };
                    for id in conns.keys() {
                        let Some(buffer) = pending.get_mut(id) else {
                            continue;
                        };
                        let conn = net(&format!("tcp/conns/{id}"));
                        match pump(ns, &conn, buffer)? {
                            Wait::Read => {
                                if writing.remove(id) {
                                    write(ns, &format!("{conn}/interest"), Value::from("read"))?;
                                }
                            }
                            Wait::Write => {
                                if writing.insert(id.clone()) {
                                    write(ns, &format!("{conn}/interest"), Value::from("write"))?;
                                }
                            }
                            Wait::Closed => {
                                pending.remove(id);
                                writing.remove(id);
                                write(ns, &conn, Value::Null)?;
                            }
                        }
                    }
                    arm(ns, &wait, "net")?;
                }
                _ => {}
            }
        }
        write(ns, "iso/shutdown/complete", Value::map())?;
        Ok(())
    }
}

const ECHO: &str = r#"{
    "assembly": "bench",
    "blocks": {"echo": "builtin:echo"},
    "public": "echo",
    "imports": {"net": "the network"},
    "wiring": ["echo:/services/network -> $net"],
    "config": {"echo": {"port": 80}}
}"#;

/// A host port nothing listens on (bound, then released).
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The echo block, published at a host port; the running assembly and the
/// port.
async fn fw_echo(block: fn() -> Box<dyn NativeBlock>) -> (Arc<AssemblyInstance>, u16) {
    let port = free_port();
    let mut config = RuntimeConfig::new(tokio::runtime::Handle::current());
    config.register_builtin("echo", Arc::new(block));
    let runtime = Runtime::new(config);
    let def = AssemblyDef::from_str(ECHO).unwrap();
    let grant = NetworkGrant::new(
        vec![Publication {
            block: None,
            guest: 80,
            host: format!("127.0.0.1:{port}"),
        }],
        Vec::new(),
    );
    let imports: HashMap<String, HostStore> = HashMap::from([(
        network::IMPORT.to_string(),
        grant
            .import(
                tokio::runtime::Handle::current(),
                &def,
                &std::env::temp_dir(),
            )
            .unwrap(),
    )]);
    let assembly = runtime
        .instantiate(&def, imports, &std::env::temp_dir())
        .unwrap();
    // Wait until the block listens.
    connect(port).await;
    (assembly, port)
}

/// A plain Tokio echo server: one task per connection.
async fn tokio_echo() -> (tokio::task::JoinHandle<()>, u16) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; CHUNK];
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            if stream.write_all(&buf[..n]).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            });
        }
    });
    (task, port)
}

async fn connect(port: u16) -> TcpStream {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match TcpStream::connect(("127.0.0.1", port)).await {
                Ok(stream) => {
                    stream.set_nodelay(true).unwrap();
                    return stream;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .expect("the server listens")
}

async fn connections(port: u16, n: usize) -> Vec<TcpStream> {
    let mut streams = Vec::with_capacity(n);
    for _ in 0..n {
        streams.push(connect(port).await);
    }
    streams
}

/// Every connection streams `per_conn` bytes and reads the echo back,
/// concurrently; MB/s of echoed bytes over the wall time.
async fn bulk(port: u16, n: usize, total: usize) -> f64 {
    let per_conn = (total / n).max(CHUNK);
    let streams = connections(port, n).await;
    let start = Instant::now();
    let tasks: Vec<_> = streams
        .into_iter()
        .map(|stream| {
            tokio::spawn(async move {
                let (mut rx, mut tx) = stream.into_split();
                let writer = tokio::spawn(async move {
                    let chunk = vec![7u8; CHUNK];
                    let mut sent = 0;
                    while sent < per_conn {
                        let n = CHUNK.min(per_conn - sent);
                        tx.write_all(&chunk[..n]).await.unwrap();
                        sent += n;
                    }
                    tx
                });
                let mut buf = vec![0u8; CHUNK];
                let mut got = 0;
                while got < per_conn {
                    let n = rx.read(&mut buf).await.unwrap();
                    assert!(n > 0, "early EOF after {got} of {per_conn}");
                    got += n;
                }
                drop(writer.await.unwrap());
                got
            })
        })
        .collect();
    let mut echoed = 0;
    for task in tasks {
        echoed += task.await.unwrap();
    }
    echoed as f64 / (1024.0 * 1024.0) / start.elapsed().as_secs_f64()
}

/// Every connection does `rounds` 64-byte round trips in lockstep; the
/// sorted round-trip times and the round trips per second.
async fn latency(port: u16, n: usize, rounds: usize) -> (Vec<Duration>, f64) {
    let streams = connections(port, n).await;
    let start = Instant::now();
    let tasks: Vec<_> = streams
        .into_iter()
        .map(|mut stream| {
            tokio::spawn(async move {
                let message = [3u8; MESSAGE];
                let mut echo = [0u8; MESSAGE];
                let mut times = Vec::with_capacity(rounds);
                for _ in 0..rounds {
                    let at = Instant::now();
                    stream.write_all(&message).await.unwrap();
                    stream.read_exact(&mut echo).await.unwrap();
                    times.push(at.elapsed());
                }
                times
            })
        })
        .collect();
    let mut times = Vec::new();
    for task in tasks {
        times.extend(task.await.unwrap());
    }
    let rate = times.len() as f64 / start.elapsed().as_secs_f64();
    times.sort();
    (times, rate)
}

fn percentile(sorted: &[Duration], p: f64) -> Duration {
    sorted[((sorted.len() as f64 * p) as usize).min(sorted.len() - 1)]
}

/// Bulk and latency for one server at every N (only the servers whose
/// names contain `NET_BENCH_ONLY`, when it is set).
async fn measure(name: &str, port: u16) {
    if std::env::var("NET_BENCH_ONLY").is_ok_and(|only| !name.contains(&only)) {
        return;
    }
    let total = std::env::var("NET_BENCH_MB")
        .ok()
        .and_then(|mb| mb.parse::<usize>().ok())
        .unwrap_or(64)
        << 20;
    for n in CONNS {
        // Warm up: connections, caches, the block's tables.
        latency(port, n, 10).await;
        let mbps = bulk(port, n, total).await;
        let rounds = (4_000 / n).max(50);
        let (times, rate) = latency(port, n, rounds).await;
        println!(
            "{name:<28} N={n:<4} bulk {mbps:>9.1} MB/s   rtt p50 {:>8.1?} p99 {:>8.1?}   {rate:>9.0} rt/s",
            percentile(&times, 0.50),
            percentile(&times, 0.99),
        );
    }
}

/// What one `tcp/ready` read costs on a provider holding `idle` open
/// connections with nothing to do and one with bytes waiting: the lens
/// examines what changed, so the cost should not grow with `idle`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a benchmark: run with --release -- --ignored --nocapture"]
async fn lens_cost_against_idle_connections() {
    use structfs_core_store::{DetachedReader, DetachedWriter};
    use structfs_net::{Limits, MemoryNetwork};
    for idle in [1usize, 128, 1024] {
        let mut net = MemoryNetwork::with_limits(Limits::default().with_conns(4 * idle + 8));
        let w = |net: &mut MemoryNetwork, p: &str, v: Value| {
            net.write_detached(&at(p), Record::parsed(v))
        };
        w(&mut net, "tcp/listen", map([("port", Value::from(7i64))]))
            .await
            .unwrap();
        let mut conns = Vec::new();
        for _ in 0..=idle {
            let conn = w(
                &mut net,
                "tcp/connect",
                map([("to", Value::from("127.0.0.1:7"))]),
            )
            .await
            .unwrap();
            w(&mut net, &format!("{conn}/interest"), Value::from("read"))
                .await
                .unwrap();
            net.read_detached(&at("tcp/listeners/0/accept"))
                .await
                .unwrap();
            conns.push(conn);
        }
        w(&mut net, &format!("{}/tx", conns[0]), Value::from("x"))
            .await
            .unwrap();
        // Settle: the first read examines every new handle once.
        net.read_detached(&at("tcp/ready")).await.unwrap();
        let reads = 20_000;
        let start = Instant::now();
        for _ in 0..reads {
            net.read_detached(&at("tcp/ready")).await.unwrap();
        }
        println!(
            "tcp/ready with {idle:>5} idle connections: {:>8.2?} per read",
            start.elapsed() / reads
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a benchmark: run with --release -- --ignored --nocapture"]
async fn echo_throughput_and_latency() {
    println!(
        "machine: {} {} ({} threads available)",
        std::env::consts::OS,
        std::env::consts::ARCH,
        std::thread::available_parallelism().map_or(0, |n| n.get())
    );
    let (server, port) = tokio_echo().await;
    measure("tokio echo", port).await;
    server.abort();

    let (assembly, port) = fw_echo(|| Box::new(PerConnEcho)).await;
    measure("fw echo (per-conn watches)", port).await;
    assembly.shutdown(Duration::from_secs(5)).await;

    let (assembly, port) = fw_echo(|| Box::new(AggregateEcho)).await;
    measure("fw echo (aggregate watch)", port).await;
    assembly.shutdown(Duration::from_secs(5)).await;
}
