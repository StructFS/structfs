//! The console end to end (spec 09, *Console*): a single-threaded native
//! block arms watches on `iso/console/ready`, a `services/network` listener
//! and an `iso/time/after` timer, plus the terminal's
//! `tty/size/changed/{rev}`, and wakes for whichever comes first — reading
//! console bytes without parking, seeing EOF and a resize. The recorded
//! run replays identically with no stdin, no terminal and no network; a
//! seek hands the terminal mode its prefix left to the live terminal.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use featherweight_runtime::protocol::EventEnvelope;
use featherweight_runtime::{
    async_host_store, host_store, AssemblyDef, BlockState, HostStore, Namespace, NativeBlock,
    Runtime, RuntimeConfig, ScriptedStdio, Stdio, TranscriptMode, TranscriptProvider, TtyMode,
};
use structfs_core_store::{DetachedWriter, Error, Path, Reader, Record, Reference, Value, Writer};
use structfs_json_store::{LogStore, MemoryAppendBacking};
use structfs_net::MemoryNetwork;

type Seen = Arc<Mutex<Vec<String>>>;

fn at(text: &str) -> Path {
    Path::parse(text).unwrap()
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

fn arm(ns: &mut Namespace, path: &str, tag: &str) -> Result<(), Error> {
    write(
        ns,
        "iso/watches",
        map([("path", Value::from(path)), ("tag", Value::from(tag))]),
    )?;
    Ok(())
}

fn note(seen: &Seen, line: impl Into<String>) {
    seen.lock().unwrap().push(line.into());
}

/// Console bytes as text, for the notes.
fn text(value: &Value) -> String {
    match value {
        Value::Bytes(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        other => format!("{other:?}"),
    }
}

/// One thread, one mailbox: every source of work is a watch, and every
/// read it then makes answers at once.
struct Multiplexer {
    seen: Seen,
}

impl NativeBlock for Multiplexer {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        let seen = &self.seen;
        let tty = read(ns, "iso/console/tty")?.unwrap();
        note(seen, format!("tty {tty:?}"));
        write(ns, "iso/console/tty/mode", Value::from("raw"))?;
        let listener = write(
            ns,
            "services/network/tcp/listen",
            map([("port", Value::Integer(7))]),
        )?
        .to_string();
        arm(ns, "iso/console/ready", "console")?;
        arm(ns, &format!("{listener}/ready"), "accept")?;
        arm(ns, "iso/time/after/100", "timer")?;
        arm(ns, "iso/console/tty/size/changed/0", "resize")?;
        note(seen, "armed");
        let (mut eof, mut accepted, mut timer, mut resized) = (false, false, false, false);
        while !(eof && accepted && timer && resized) {
            let event = read(ns, "iso/server/requests")?.unwrap_or(Value::Null);
            let EventEnvelope::Ready { tag, error, .. } = EventEnvelope::from_value(&event)? else {
                continue;
            };
            let Value::String(tag) = tag else { continue };
            note(seen, format!("woke {tag} {error:?}"));
            match tag.as_str() {
                "console" => {
                    // Everything there is, without parking: absent ends it.
                    while let Some(bytes) = read(ns, "iso/console/rx/3")? {
                        if bytes == Value::Bytes(Vec::new()) {
                            eof = true;
                            note(seen, "eof");
                            break;
                        }
                        note(seen, format!("rx {}", text(&bytes)));
                    }
                    if !eof {
                        note(seen, "drained");
                        arm(ns, "iso/console/ready", "console")?;
                    }
                }
                "accept" => {
                    let link = read(ns, &format!("{listener}/accept"))?.unwrap();
                    let conn = Reference::from_value(&link).expect("a link");
                    note(seen, format!("accepted {}", conn.path));
                    accepted = true;
                }
                "timer" => timer = true,
                "resize" => {
                    let size = read(ns, "iso/console/tty/size")?.unwrap();
                    note(seen, format!("size {size:?}"));
                    resized = true;
                }
                _ => {}
            }
        }
        // EOF stays EOF.
        let again = read(ns, "iso/console/rx/3")?;
        note(seen, format!("after eof {again:?}"));
        Ok(())
    }
}

/// Sets the terminal raw, takes one wakeup's bytes, then — at the
/// `iso/self/id` marker a seek hands off at — reports the live mode and
/// takes one more.
struct Seeker {
    seen: Seen,
}

impl NativeBlock for Seeker {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        let seen = &self.seen;
        write(ns, "iso/console/tty/mode", Value::from("raw"))?;
        for round in 0..2 {
            if round == 1 {
                read(ns, "iso/self/id")?;
                let mode = read(ns, "iso/console/tty/mode")?;
                note(seen, format!("mode {mode:?}"));
            }
            arm(ns, "iso/console/ready", "in")?;
            read(ns, "iso/server/requests")?;
            let bytes = read(ns, "iso/console/rx/16")?.unwrap();
            note(seen, format!("rx {}", text(&bytes)));
        }
        Ok(())
    }
}

/// Arms a console watch, passes the `iso/self/id` marker a seek hands off
/// at, then takes the event and the bytes.
struct Rearmer {
    seen: Seen,
}

impl NativeBlock for Rearmer {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        arm(ns, "iso/console/ready", "in")?;
        read(ns, "iso/self/id")?;
        let event = read(ns, "iso/server/requests")?.unwrap();
        let bytes = read(ns, "iso/console/rx/16")?.unwrap();
        note(
            &self.seen,
            format!("{:?} rx {}", event.get(&at("tag")), text(&bytes)),
        );
        Ok(())
    }
}

/// Writes standard output faster than it drains, never parked by it: 16
/// KiB chunks until `tx` answers `Overloaded`, then the room, then a watch
/// on `tx/ready` and the mailbox — and the rest once there is room.
struct Flooder {
    seen: Seen,
}

impl NativeBlock for Flooder {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        let seen = &self.seen;
        note(seen, format!("room {:?}", read(ns, "iso/console/tx/room")?));
        let chunk = Value::Bytes(vec![b'.'; 16 * 1024]);
        let mut written = 0;
        let refused = loop {
            match write(ns, "iso/console/tx", chunk.clone()) {
                Ok(_) => written += 1,
                Err(error) => break error,
            }
        };
        note(
            seen,
            format!(
                "wrote {written} then {}",
                featherweight_runtime::ErrorKind::of(&refused).label()
            ),
        );
        note(seen, format!("room {:?}", read(ns, "iso/console/tx/room")?));
        arm(ns, "iso/console/tx/ready", "out")?;
        note(seen, "parked");
        let event = read(ns, "iso/server/requests")?.unwrap();
        note(seen, format!("woke {:?}", event.get(&at("tag"))));
        write(ns, "iso/console/tx", chunk)?;
        note(seen, "wrote the rest");
        Ok(())
    }
}

/// Holds the terminal raw, then serves until shut down.
struct RawServer;

impl NativeBlock for RawServer {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        write(ns, "iso/console/tty/mode", Value::from("raw"))?;
        featherweight_runtime::native::serve_only_requests(ns, |_ns, _request| {
            featherweight_runtime::protocol::ok_value(Value::Bool(true))
        })
    }
}

/// Holds the terminal raw, starts the raw server (a request does), lets go
/// of its own hold, and reports the mode the shared terminal is in.
struct RawClient {
    seen: Seen,
}

impl NativeBlock for RawClient {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        write(ns, "iso/console/tty/mode", Value::from("raw"))?;
        read(ns, "services/peer/x")?;
        write(ns, "iso/console/tty/mode", Value::from("cooked"))?;
        let mode = read(ns, "iso/console/tty/mode")?;
        note(&self.seen, format!("mode {mode:?}"));
        Ok(())
    }
}

fn runtime(seen: &Seen, mode: TranscriptMode, stdio: Option<ScriptedStdio>) -> Runtime {
    let mut config = RuntimeConfig::new(tokio::runtime::Handle::current())
        .with_transcripts(mode)
        .with_stdio_provider(Arc::new(move |_: &str| {
            stdio.clone().map(|s| Arc::new(s) as Arc<dyn Stdio>)
        }));
    let noted = seen.clone();
    config.register_builtin(
        "mux",
        Arc::new(move || {
            Box::new(Multiplexer {
                seen: noted.clone(),
            }) as Box<dyn NativeBlock>
        }),
    );
    let noted = seen.clone();
    config.register_builtin(
        "seeker",
        Arc::new(move || {
            Box::new(Seeker {
                seen: noted.clone(),
            }) as Box<dyn NativeBlock>
        }),
    );
    let noted = seen.clone();
    config.register_builtin(
        "rearmer",
        Arc::new(move || {
            Box::new(Rearmer {
                seen: noted.clone(),
            }) as Box<dyn NativeBlock>
        }),
    );
    let noted = seen.clone();
    config.register_builtin(
        "rawclient",
        Arc::new(move || {
            Box::new(RawClient {
                seen: noted.clone(),
            }) as Box<dyn NativeBlock>
        }),
    );
    let noted = seen.clone();
    config.register_builtin(
        "flooder",
        Arc::new(move || {
            Box::new(Flooder {
                seen: noted.clone(),
            }) as Box<dyn NativeBlock>
        }),
    );
    config.register_builtin(
        "rawserver",
        Arc::new(|| Box::new(RawServer) as Box<dyn NativeBlock>),
    );
    Runtime::new(config)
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

/// Wait until some note starts with `prefix`.
async fn until(seen: &Seen, prefix: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !seen.lock().unwrap().iter().any(|n| n.starts_with(prefix)) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never noted {prefix:?}: {:?}", seen.lock().unwrap()));
}

async fn finish(runtime: Runtime, def: &str, imports: HashMap<String, HostStore>, seen: &Seen) {
    let def = AssemblyDef::from_str(def).unwrap();
    let assembly = runtime
        .instantiate(&def, imports, &std::env::temp_dir())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), assembly.wait_public_terminal())
        .await
        .unwrap_or_else(|_| panic!("the block finished: {:?}", seen.lock().unwrap()));
    assembly.shutdown(Duration::from_secs(2)).await;
    let cell = assembly.public_cell();
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
}

const WIRED: &str = r#"{
    "assembly": "console", "blocks": {"mux": "builtin:mux"}, "public": "mux",
    "imports": {"net": "the in-memory network"},
    "wiring": ["mux:/services/network -> $net"]
}"#;

/// Replay needs no network: the transcript is the world.
const UNWIRED: &str =
    r#"{"assembly": "console", "blocks": {"mux": "builtin:mux"}, "public": "mux"}"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_thread_wakes_for_whichever_of_console_socket_timer_or_resize_comes_first() {
    let provider = transcripts();
    let stdio = ScriptedStdio::terminal(24, 80);
    let net = MemoryNetwork::new();
    let seen: Seen = Arc::default();
    let rt = runtime(
        &seen,
        TranscriptMode::Record(provider.clone()),
        Some(stdio.clone()),
    );
    let imports = HashMap::from([(
        "net".to_string(),
        async_host_store(net.clone()).with_meta_lens(),
    )]);
    let run = tokio::spawn({
        let seen = seen.clone();
        async move { finish(rt, WIRED, imports, &seen).await }
    });
    // Nothing else is ready: the timer comes first.
    until(&seen, "woke timer").await;
    assert_eq!(stdio.mode(), Some(TtyMode::Raw));
    // Then each source alone, the block idle on its mailbox between them.
    stdio.push("hello");
    until(&seen, "drained").await;
    let mut dialer = net.clone();
    dialer
        .write_detached(
            &at("tcp/connect"),
            Record::parsed(map([("to", Value::from("127.0.0.1:7"))])),
        )
        .await
        .unwrap();
    until(&seen, "accepted").await;
    stdio.resize(30, 100);
    until(&seen, "size").await;
    stdio.finish();
    run.await.unwrap();
    // The run's end restored the terminal it left raw.
    assert_eq!(stdio.mode(), Some(TtyMode::Cooked));

    let recorded = seen.lock().unwrap().clone();
    let none = "None".to_string();
    let expected = [
        "tty Map({\"cols\": Integer(80), \"mode\": String(\"cooked\"), \"rows\": Integer(24), \
         \"tty\": Bool(true)})"
            .to_string(),
        "armed".to_string(),
        format!("woke timer {none}"),
        format!("woke console {none}"),
        // At most three bytes a read, never parked: absent ends the drain.
        "rx hel".to_string(),
        "rx lo".to_string(),
        "drained".to_string(),
    ];
    assert_eq!(recorded[..expected.len()], expected, "{recorded:#?}");
    let rest = &recorded[expected.len()..];
    assert_eq!(rest[0], format!("woke accept {none}"));
    assert!(rest[1].starts_with("accepted tcp/conns/"), "{rest:?}");
    assert_eq!(rest[2], format!("woke resize {none}"));
    assert_eq!(
        rest[3],
        "size Map({\"cols\": Integer(100), \"rev\": Integer(1), \"rows\": Integer(30)})"
    );
    assert_eq!(
        rest[4..],
        [
            format!("woke console {none}"),
            "eof".to_string(),
            "after eof Some(Bytes([]))".to_string()
        ]
    );

    // Replay: no stdin, no terminal, no network — the same run.
    let replayed: Seen = Arc::default();
    finish(
        runtime(&replayed, TranscriptMode::Replay(provider), None),
        UNWIRED,
        HashMap::new(),
        &replayed,
    )
    .await;
    assert_eq!(*replayed.lock().unwrap(), recorded);
}

const SEEKING: &str =
    r#"{"assembly": "seeking", "blocks": {"s": "builtin:seeker"}, "public": "s"}"#;

/// The seek horizon just before the first operation on `path`, counted in
/// operation entries (class records occupy no index).
fn horizon_at(entries: &[Value], path: &str) -> u64 {
    entries
        .iter()
        .filter(|entry| entry.get(&at("op")) != Some(&Value::from("class")))
        .position(|entry| entry.get(&at("path")) == Some(&Value::from(path)))
        .unwrap() as u64
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_seek_hands_the_prefixs_raw_mode_to_the_live_terminal() {
    let provider = transcripts();
    let stdio = ScriptedStdio::terminal(24, 80);
    let seen: Seen = Arc::default();
    let rt = runtime(
        &seen,
        TranscriptMode::Record(provider.clone()),
        Some(stdio.clone()),
    );
    let run = tokio::spawn({
        let seen = seen.clone();
        async move { finish(rt, SEEKING, HashMap::new(), &seen).await }
    });
    stdio.push("a");
    until(&seen, "mode").await;
    stdio.push("b");
    run.await.unwrap();
    let recorded = seen.lock().unwrap().clone();
    assert_eq!(
        recorded,
        ["rx a", "mode Some(String(\"raw\"))", "rx b"].map(String::from)
    );
    assert_eq!(stdio.mode(), Some(TtyMode::Cooked));

    // Seek to the marker: the prefix replays (the live terminal untouched),
    // then the handoff sets the mode the prefix left, and the block reads
    // live input from there.
    let entries = featherweight_runtime::transcript::read_log(&provider("seeking/s").unwrap())
        .await
        .unwrap();
    let horizon = horizon_at(&entries, "iso/self/id");
    let live = ScriptedStdio::terminal(24, 80);
    let sought: Seen = Arc::default();
    let rt = runtime(
        &sought,
        TranscriptMode::Seek {
            provider,
            to: Arc::new(move |_: &str| Some(horizon)),
        },
        Some(live.clone()),
    );
    let run = tokio::spawn({
        let sought = sought.clone();
        async move { finish(rt, SEEKING, HashMap::new(), &sought).await }
    });
    until(&sought, "mode").await;
    assert_eq!(live.mode(), Some(TtyMode::Raw));
    live.push("z");
    run.await.unwrap();
    assert_eq!(
        *sought.lock().unwrap(),
        ["rx a", "mode Some(String(\"raw\"))", "rx z"].map(String::from)
    );
    assert_eq!(live.mode(), Some(TtyMode::Cooked));
}

const REARMING: &str =
    r#"{"assembly": "rearming", "blocks": {"r": "builtin:rearmer"}, "public": "r"}"#;

/// A console watch the prefix armed and never saw fire is re-armed at the
/// handoff, against the live console: live input fires it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_seek_rearms_the_prefixs_console_watch() {
    let provider = transcripts();
    let stdio = ScriptedStdio::terminal(24, 80);
    stdio.push("a");
    let seen: Seen = Arc::default();
    finish(
        runtime(&seen, TranscriptMode::Record(provider.clone()), Some(stdio)),
        REARMING,
        HashMap::new(),
        &seen,
    )
    .await;
    assert_eq!(
        *seen.lock().unwrap(),
        ["Some(String(\"in\")) rx a".to_string()]
    );

    let entries = featherweight_runtime::transcript::read_log(&provider("rearming/r").unwrap())
        .await
        .unwrap();
    let horizon = horizon_at(&entries, "iso/self/id");
    let live = ScriptedStdio::terminal(24, 80);
    live.push("z");
    let sought: Seen = Arc::default();
    finish(
        runtime(
            &sought,
            TranscriptMode::Seek {
                provider,
                to: Arc::new(move |_: &str| Some(horizon)),
            },
            Some(live),
        ),
        REARMING,
        HashMap::new(),
        &sought,
    )
    .await;
    assert_eq!(
        *sought.lock().unwrap(),
        ["Some(String(\"in\")) rx z".to_string()]
    );
}

/// Two blocks share one terminal: the first letting go of raw leaves it
/// raw for the second, and it is cooked once the second's run ends too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blocks_sharing_a_terminal_keep_it_raw_until_the_last_lets_go() {
    let stdio = ScriptedStdio::terminal(24, 80);
    let seen: Seen = Arc::default();
    finish(
        runtime(&seen, TranscriptMode::Off, Some(stdio.clone())),
        r#"{"assembly": "shared", "blocks": {"a": "builtin:rawclient", "b": "builtin:rawserver"},
            "public": "a", "wiring": ["a:/services/peer -> b"]}"#,
        HashMap::new(),
        &seen,
    )
    .await;
    assert_eq!(
        *seen.lock().unwrap(),
        ["mode Some(String(\"raw\"))".to_string()]
    );
    assert_eq!(stdio.mode(), Some(TtyMode::Cooked));
}

const FLOODING: &str =
    r#"{"assembly": "flooding", "blocks": {"f": "builtin:flooder"}, "public": "f"}"#;

/// Standard output is bounded like a connection's transmit: behind a
/// stalled terminal `console/tx` answers `Overloaded` (whole chunks only),
/// `tx/room` says what fits, and a watch on `tx/ready` wakes the block once
/// the output drains — nothing parks it. The run replays as recorded, with
/// no console at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalled_stdout_refuses_tx_and_its_readiness_wakes_the_block() {
    let provider = transcripts();
    let stdio = ScriptedStdio::interactive();
    stdio.stall_output();
    let seen: Seen = Arc::default();
    let rt = runtime(
        &seen,
        TranscriptMode::Record(provider.clone()),
        Some(stdio.clone()),
    );
    let run = tokio::spawn({
        let seen = seen.clone();
        async move { finish(rt, FLOODING, HashMap::new(), &seen).await }
    });
    until(&seen, "parked").await;
    // Parked on its mailbox, not on the output.
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!seen.lock().unwrap().iter().any(|n| n.starts_with("woke")));
    assert_eq!(stdio.output(), "");
    stdio.resume_output();
    run.await.unwrap();
    let recorded = seen.lock().unwrap().clone();
    assert_eq!(
        recorded,
        [
            "room Some(Integer(65536))",
            "wrote 4 then overloaded",
            "room Some(Integer(0))",
            "parked",
            "woke Some(String(\"out\"))",
            "wrote the rest",
        ]
    );
    assert_eq!(stdio.output().len(), 5 * 16 * 1024);

    let replayed: Seen = Arc::default();
    finish(
        runtime(&replayed, TranscriptMode::Replay(provider), None),
        FLOODING,
        HashMap::new(),
        &replayed,
    )
    .await;
    assert_eq!(*replayed.lock().unwrap(), recorded);
}

// ── The cross-host console probe ─────────────────────────────────────
//
// The browser host (featherweight/host/browser, console.ts) serves
// `iso/console` too. A wasm guest (`console-probe.wat`, generated below
// from `probe_ops`) runs the console's whole surface — listings, the tty
// and its size, a resize's revision, raw mode, watches on `tx/ready`,
// `ready` and `size/changed/0`, bytes and a one-shot EOF, a stdin line from
// the same queue, bounded output (whole chunks or `overloaded`), stderr,
// and the error taxonomy — against a scripted terminal, checking each
// answer's status and, where it pins one, its bytes. Recorded here
// (`console-rust-recorded.jsonl`, `fw --record`'s tagged lines) it replays
// in the browser host, which records it byte-identically; the browser's
// own recording (`console-js-recorded.jsonl`) replays here; and both hosts
// seek either one past the raw-mode write and the `ready` arm, handing the
// mode and the watch to a live console.
//
// Regenerate (after changing the op list) with
//
//   cargo test -p featherweight-runtime --test console -- --ignored regenerate_console_probe
//
// then `node test/record-fixture.ts` in the browser host.

fn fixtures_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn browser_fixtures_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../host/browser/test/fixtures")
}

/// Write a regenerated fixture into both directories.
fn publish(name: &str, contents: &[u8]) {
    for dir in [fixtures_dir(), browser_fixtures_dir()] {
        std::fs::write(dir.join(name), contents).unwrap();
    }
}

/// One probe operation: a read (no payload) or a write, the status it
/// must answer, and — where it pins one — the answer's value. A `raw` one
/// uses the byte-payload imports (`read_bytes`, `write_bytes`; spec 11,
/// *Byte payloads*): its payload, and a byte string it answers, cross as
/// the bytes themselves.
struct ProbeOp {
    path: &'static str,
    data: Option<Value>,
    status: i32,
    expect: Option<Value>,
    raw: bool,
    /// A write whose data range lies outside the guest's memory (an
    /// invalid path must be answered before the data is read).
    wild: bool,
}

const fn op(path: &'static str, status: i32) -> ProbeOp {
    ProbeOp {
        path,
        data: None,
        status,
        expect: None,
        raw: false,
        wild: false,
    }
}

/// An operation through the byte-payload imports.
const fn raw(path: &'static str, status: i32) -> ProbeOp {
    ProbeOp {
        path,
        data: None,
        status,
        expect: None,
        raw: true,
        wild: false,
    }
}

impl ProbeOp {
    fn write(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    /// A write of 64 bytes at -16: outside the guest's memory.
    fn wild_write(mut self) -> Self {
        self.data = Some(Value::Bytes(Vec::new()));
        self.wild = true;
        self
    }

    fn answers(mut self, expect: Value) -> Self {
        self.expect = Some(expect);
        self
    }
}

fn int(n: i64) -> Value {
    Value::Integer(n)
}

fn watch(path: &str, tag: &str) -> Value {
    map([("path", Value::from(path)), ("tag", Value::from(tag))])
}

fn event(path: &str, tag: &str) -> Value {
    map([
        ("op", Value::from("ready")),
        ("path", Value::from(path)),
        ("tag", Value::from(tag)),
    ])
}

/// The seek horizon both hosts test: past the raw-mode write and the
/// `ready` arm, before the mailbox read that arm fires.
const PROBE_HORIZON: u64 = 13;

/// The probe's operations, in order (its exit code is the index + 1 of the
/// first that answers otherwise). The console it expects: a 24x80 terminal
/// resized to 30x100 (revision 1), input `hello`, a one-shot EOF, `x\n`,
/// and a stdout nobody drains.
fn probe_ops() -> Vec<ProbeOp> {
    const OK: i32 = 0;
    const ABSENT: i32 = 1;
    const NO_ROUTE: i32 = -1;
    const DENIED: i32 = -2;
    const OVERLOADED: i32 = -4;
    const INVALID: i32 = -10;
    let tty = |mode: &str| {
        map([
            ("cols", int(100)),
            ("mode", Value::from(mode)),
            ("rows", int(30)),
            ("tty", Value::Bool(true)),
        ])
    };
    let size = map([("cols", int(100)), ("rev", int(1)), ("rows", int(30))]);
    let bytes = |text: &[u8]| Value::Bytes(text.to_vec());
    vec![
        op("iso", OK),
        op("iso/console", OK),
        op("iso/console/tty", OK).answers(tty("cooked")),
        op("iso/console/tty/size", OK).answers(size.clone()),
        op("iso/console/tty/size/changed/0", OK).answers(size),
        op("iso/console/tx", OK),
        op("iso/console/tx/room", OK).answers(int(65536)),
        op("iso/watches", OK).write(watch("iso/console/tx/ready", "tx")),
        op("iso/server/requests", OK).answers(event("iso/console/tx/ready", "tx")),
        op("iso/console/tty/mode", OK).write(Value::from("raw")),
        op("iso/console/tty/mode", OK).answers(Value::from("raw")),
        op("iso/watches", OK).write(watch("iso/console/ready", "in")),
        op("iso/console/tty", OK).answers(tty("raw")),
        // PROBE_HORIZON: a seek hands off here.
        op("iso/server/requests", OK).answers(event("iso/console/ready", "in")),
        op("iso/console/tty/mode", OK).answers(Value::from("raw")),
        op("iso/console/ready", OK)
            .answers(map([("eof", Value::Bool(false)), ("readable", int(5))])),
        op("iso/console/rx/3", OK).answers(bytes(b"hel")),
        op("iso/console/rx/16", OK).answers(bytes(b"lo")),
        op("iso/console/ready", OK)
            .answers(map([("eof", Value::Bool(true)), ("readable", int(0))])),
        op("iso/console/rx/16", OK).answers(bytes(b"")),
        op("iso/stdio/stdin", OK).answers(Value::from("x")),
        op("iso/console/rx/16", ABSENT),
        op("iso/watches", OK).write(watch("iso/console/tty/size/changed/0", "size")),
        op("iso/server/requests", OK).answers(event("iso/console/tty/size/changed/0", "size")),
        op("iso/watches", OK).answers(Value::map()),
        op("iso/console/tx", OK).write(Value::from("hi\r\n")),
        op("iso/console/tx", OK).write(bytes(&[0, 0xff, b'\n'])),
        op("iso/console/tx/room", OK).answers(int(65536 - 7)),
        op("iso/console/tx", OVERLOADED).write(Value::from("y".repeat(65536))),
        op("iso/console/tx", INVALID).write(Value::from("y".repeat(65537))),
        op("iso/console/err", OK).write(Value::from("oops\n")),
        op("iso/console/tx", INVALID).write(int(1)),
        op("iso/console/rx/0", INVALID),
        op("iso/console/rx/65537", INVALID),
        op("iso/console/rx/01", INVALID),
        op("iso/console/rx/x", INVALID),
        op("iso/console/tty/size/changed/01", INVALID),
        op("iso/console/tty/mode", INVALID).write(Value::from("bogus")),
        // Off the console's templates: no route (spec 04, *Routing*).
        op("iso/console/bogus", NO_ROUTE).write(Value::from("x")),
        op("iso/console/bogus", NO_ROUTE),
        op("iso/console/tx/room", DENIED).write(Value::from("x")),
        op("iso/console/tty/size/rows", OK).answers(int(30)),
        op("iso/console/tty/mode", OK).write(Value::from("cooked")),
        op("iso/console/tty/mode", OK).answers(Value::from("cooked")),
        op("iso/shutdown/complete", OK).write(Value::map()),
    ]
}

/// Guest memory laid out for the probe's strings: data segments, and a
/// `memory.fill` for each long run of one byte (the 64 KiB payloads).
struct Layout {
    at: u32,
    segments: Vec<(u32, Vec<u8>)>,
    fills: Vec<(u32, u8, u32)>,
}

impl Layout {
    fn place(&mut self, bytes: &[u8]) -> (u32, u32) {
        let start = self.at;
        let mut rest = bytes;
        let mut at = start;
        // The longest run of one byte, filled at run time when it is long.
        let (mut best, mut best_len, mut i) = (0, 0, 0);
        while i < rest.len() {
            let mut j = i;
            while j < rest.len() && rest[j] == rest[i] {
                j += 1;
            }
            if j - i > best_len {
                (best, best_len) = (i, j - i);
            }
            i = j;
        }
        if best_len >= 256 {
            let (head, tail) = rest.split_at(best);
            let (run, tail) = tail.split_at(best_len);
            self.segments.push((at, head.to_vec()));
            at += head.len() as u32;
            self.fills.push((at, run[0], best_len as u32));
            at += best_len as u32;
            rest = tail;
        }
        self.segments.push((at, rest.to_vec()));
        at += rest.len() as u32;
        // 8-aligned, with a gap: no string runs into the next.
        self.at = (at + 15) & !7;
        (start, bytes.len() as u32)
    }
}

/// A wat string literal for `bytes`.
fn wat_string(bytes: &[u8]) -> String {
    let mut out = String::from("\"");
    for byte in bytes {
        match byte {
            b'"' | b'\\' => out.push_str(&format!("\\{byte:02x}")),
            0x20..=0x7e => out.push(*byte as char),
            _ => out.push_str(&format!("\\{byte:02x}")),
        }
    }
    out.push('"');
    out
}

/// A probe guest's source: its manifest, its header comment, the codec of
/// its declared serialization, and its operations.
struct Probe {
    manifest: &'static [u8],
    header: &'static str,
    encode: fn(&Value) -> Vec<u8>,
    ops: Vec<ProbeOp>,
}

/// The bytes a raw operation's byte string crosses as.
fn raw_bytes(value: &Value) -> Vec<u8> {
    match value {
        Value::Bytes(bytes) => bytes.clone(),
        other => panic!("a raw payload is a byte string, not {other:?}"),
    }
}

/// The console probe guest's text, generated from `probe_ops`.
fn console_probe_wat() -> String {
    use structfs_core_store::Format;
    use structfs_serde_store::{Codec, ValueJsonCodec};
    probe_wat(Probe {
        manifest: br#"{"name":"console-probe","serialization":"application/vnd.structfs.value+json;version=1"}"#,
        header: ";; The cross-host console probe (GENERATED by featherweight-runtime's\n\
         ;; tests/console.rs from `probe_ops`; regenerate with\n\
         ;;   cargo test -p featherweight-runtime --test console -- --ignored regenerate_console_probe).\n\
         ;; A spec 11 guest speaking the tagged Value JSON profile, so it reads\n\
         ;; byte strings: it runs iso/console's whole surface against a scripted\n\
         ;; terminal and checks each answer's status and, where pinned, its\n\
         ;; bytes. Its exit code is the index + 1 of the first operation that\n\
         ;; answers otherwise.\n",
        encode: |value| {
            ValueJsonCodec
                .encode(value, &Format::VALUE_JSON)
                .unwrap()
                .to_vec()
        },
        ops: probe_ops(),
    })
}

/// A probe guest's text: each operation, its status checked and, where
/// pinned, its answer's bytes.
fn probe_wat(probe: Probe) -> String {
    let encode = probe.encode;
    let mut layout = Layout {
        at: 4096,
        segments: Vec::new(),
        fills: Vec::new(),
    };
    let manifest = layout.place(probe.manifest);
    let mut body = String::new();
    for (index, op) in probe.ops.iter().enumerate() {
        let failed = index + 1;
        let (path, path_len) = layout.place(op.path.as_bytes());
        let suffix = if op.raw { "_bytes" } else { "" };
        body.push_str(&format!(
            "    ;; {failed}: {}{suffix} {}\n    (i64.store (i32.const 1024) (i64.const 0))\n",
            if op.data.is_some() { "write" } else { "read" },
            op.path
        ));
        match &op.data {
            None => body.push_str(&format!(
                "    (local.set $s (call $read{suffix} (i32.const {path}) (i32.const {path_len}) (i32.const 1024)))\n"
            )),
            Some(_) if op.wild => body.push_str(&format!(
                "    (local.set $s (call $write{suffix} (i32.const {path}) (i32.const {path_len}) \
                 (i32.const -16) (i32.const 64) (i32.const 1024)))\n"
            )),
            Some(data) => {
                let payload = if op.raw { raw_bytes(data) } else { encode(data) };
                let (data, data_len) = layout.place(&payload);
                body.push_str(&format!(
                    "    (local.set $s (call $write{suffix} (i32.const {path}) (i32.const {path_len}) \
                     (i32.const {data}) (i32.const {data_len}) (i32.const 1024)))\n"
                ));
            }
        }
        body.push_str(&format!(
            "    (if (i32.ne (local.get $s) (i32.const {})) (then (return (i32.const {failed}))))\n",
            op.status
        ));
        if let Some(expect) = &op.expect {
            // A raw read answers a byte string's bytes (status 0); a value
            // the declared serialization cannot carry is in Value JSON v1
            // (status 3); anything else is in the declared serialization.
            let answer = if op.raw && op.status == 0 {
                raw_bytes(expect)
            } else if op.status == 3 {
                use structfs_serde_store::{Codec, ValueJsonCodec};
                ValueJsonCodec
                    .encode(expect, &structfs_core_store::Format::VALUE_JSON)
                    .unwrap()
                    .to_vec()
            } else {
                encode(expect)
            };
            let (expect, expect_len) = layout.place(&answer);
            body.push_str(&format!(
                "    (if (i32.eqz (call $eq (i32.load (i32.const 1024)) (i32.load (i32.const 1028)) \
                 (i32.const {expect}) (i32.const {expect_len}))) (then (return (i32.const {failed}))))\n"
            ));
        }
    }
    // The heap (never freed) starts past the strings, with room for every
    // answer the probe takes.
    let heap = (layout.at + 0xffff) & !0xffff;
    let pages = heap / 0x10000 + 4;
    let mut wat = String::from(probe.header);
    wat.push_str(
        "(module\n\
         \x20 (import \"structfs\" \"read\" (func $read (param i32 i32 i32) (result i32)))\n\
         \x20 (import \"structfs\" \"write\" (func $write (param i32 i32 i32 i32 i32) (result i32)))\n",
    );
    if probe.ops.iter().any(|op| op.raw) {
        wat.push_str(
            "  (import \"structfs\" \"read_bytes\" (func $read_bytes (param i32 i32 i32) (result i32)))\n\
             \x20 (import \"structfs\" \"write_bytes\" (func $write_bytes (param i32 i32 i32 i32 i32) (result i32)))\n",
        );
    }
    wat.push_str(&format!("  (memory (export \"memory\") {pages})\n"));
    wat.push_str(&format!("  (global $bump (mut i32) (i32.const {heap}))\n"));
    wat.push_str(
        "  (func (export \"block_alloc\") (param $len i32) (result i32)\n\
         \x20   (local $ptr i32)\n\
         \x20   (local.set $ptr (global.get $bump))\n\
         \x20   (global.set $bump (i32.add (global.get $bump) (local.get $len)))\n\
         \x20   (local.get $ptr))\n\
         \x20 ;; Whether the `al` bytes at `a` are the `bl` bytes at `b`.\n\
         \x20 (func $eq (param $a i32) (param $al i32) (param $b i32) (param $bl i32) (result i32)\n\
         \x20   (local $i i32)\n\
         \x20   (if (i32.ne (local.get $al) (local.get $bl)) (then (return (i32.const 0))))\n\
         \x20   (block $done\n\
         \x20     (loop $next\n\
         \x20       (br_if $done (i32.ge_u (local.get $i) (local.get $al)))\n\
         \x20       (if (i32.ne (i32.load8_u (i32.add (local.get $a) (local.get $i)))\n\
         \x20                   (i32.load8_u (i32.add (local.get $b) (local.get $i))))\n\
         \x20         (then (return (i32.const 0))))\n\
         \x20       (local.set $i (i32.add (local.get $i) (i32.const 1)))\n\
         \x20       (br $next)))\n\
         \x20   (i32.const 1))\n",
    );
    wat.push_str(&format!(
        "  (func (export \"manifest\") (param $ret i32) (result i32)\n\
         \x20   (i32.store (local.get $ret) (i32.const {}))\n\
         \x20   (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const {}))\n\
         \x20   (i32.const 0))\n",
        manifest.0, manifest.1
    ));
    for (at, bytes) in &layout.segments {
        if !bytes.is_empty() {
            wat.push_str(&format!(
                "  (data (i32.const {at}) {})\n",
                wat_string(bytes)
            ));
        }
    }
    wat.push_str("  (func (export \"run\") (result i32)\n    (local $s i32)\n");
    for (at, byte, len) in &layout.fills {
        wat.push_str(&format!(
            "    (memory.fill (i32.const {at}) (i32.const {byte}) (i32.const {len}))\n"
        ));
    }
    wat.push_str(&body);
    wat.push_str("    (i32.const 0))\n)\n");
    wat
}

const PROBE_ASSEMBLY: &str =
    r#"{"assembly": "cross-host", "blocks": {"probe": "probe.wasm"}, "public": "probe"}"#;

/// [`PROBE_ASSEMBLY`] with the in-memory network at `services/network`.
const WIRED_PROBE_ASSEMBLY: &str = r#"{
    "assembly": "cross-host", "blocks": {"probe": "probe.wasm"}, "public": "probe",
    "imports": {"net": "the in-memory network"},
    "wiring": ["probe:/services/network -> $net"]
}"#;

/// The console the probe expects: a 24x80 terminal resized to 30x100,
/// `hello`, a one-shot EOF, `x\n`, and a stdout nobody drains.
fn probe_console() -> ScriptedStdio {
    let stdio = ScriptedStdio::terminal(24, 80);
    stdio.stall_output();
    stdio.push("hello");
    stdio.push_eof();
    stdio.push("x\n");
    stdio.resize(30, 100);
    stdio
}

/// A provider over one file in `fw --record`'s own format, whatever the
/// key.
fn file_provider(file: std::path::PathBuf) -> Arc<TranscriptProvider> {
    Arc::new(move |_| {
        Ok(host_store(LogStore::open(
            structfs_json_store::JsonlFileBacking::new(&file),
        )?))
    })
}

/// Run the committed probe under `mode` with `stdio` (none: no console, as
/// a replay runs it); its exit code.
async fn run_console_probe(mode: TranscriptMode, stdio: Option<ScriptedStdio>) -> i64 {
    run_probe("console-probe.wasm", mode, stdio).await
}

/// Run the committed probe `wasm` (a fixture's name) under `mode` with
/// `stdio`; its exit code.
async fn run_probe(wasm: &str, mode: TranscriptMode, stdio: Option<ScriptedStdio>) -> i64 {
    run_wired_probe(wasm, mode, stdio, None).await
}

/// [`run_probe`], its `services/network` wired to `network` when given (a
/// replay needs none: the transcript is the world).
async fn run_wired_probe(
    wasm: &str,
    mode: TranscriptMode,
    stdio: Option<ScriptedStdio>,
    network: Option<MemoryNetwork>,
) -> i64 {
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(fixtures_dir().join(wasm), dir.path().join("probe.wasm")).unwrap();
    let config = RuntimeConfig::new(tokio::runtime::Handle::current())
        .with_transcripts(mode)
        .with_stdio_provider(Arc::new(move |_: &str| {
            stdio.clone().map(|s| Arc::new(s) as Arc<dyn Stdio>)
        }));
    let runtime = Runtime::new(config);
    let (def, imports) = match network {
        None => (PROBE_ASSEMBLY, HashMap::new()),
        Some(net) => (
            WIRED_PROBE_ASSEMBLY,
            HashMap::from([("net".to_string(), async_host_store(net).with_meta_lens())]),
        ),
    };
    let assembly = runtime
        .instantiate(&AssemblyDef::from_str(def).unwrap(), imports, dir.path())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), assembly.wait_public_terminal())
        .await
        .expect("the probe finished");
    assembly.shutdown(Duration::from_secs(5)).await;
    let cell = assembly.public_cell();
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    cell.exit_code()
}

/// Record the probe live: its exit code, the recording's text, and the
/// console it ran against.
async fn record_console_probe() -> (i64, String, ScriptedStdio) {
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("recorded.jsonl");
    let stdio = probe_console();
    let code = run_console_probe(
        TranscriptMode::Record(file_provider(file.clone())),
        Some(stdio.clone()),
    )
    .await;
    (code, std::fs::read_to_string(&file).unwrap(), stdio)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn regenerate_console_probe() {
    let wat = console_probe_wat();
    publish("console-probe.wat", wat.as_bytes());
    publish("console-probe.wasm", &wat::parse_str(&wat).unwrap());
    let (code, recorded, _) = record_console_probe().await;
    assert_eq!(code, 0, "the probe failed its operation #{code}");
    publish("console-rust-recorded.jsonl", recorded.as_bytes());
}

/// The committed probe is what `probe_ops` generates.
#[test]
fn the_console_probe_is_current() {
    let wat = console_probe_wat();
    assert_eq!(
        std::fs::read_to_string(fixtures_dir().join("console-probe.wat")).unwrap(),
        wat,
        "regenerate the console probe (see tests/console.rs)"
    );
    assert_eq!(
        std::fs::read(fixtures_dir().join("console-probe.wasm")).unwrap(),
        wat::parse_str(&wat).unwrap()
    );
}

/// Live, the probe passes every check and records exactly the committed
/// native recording; its output is what it wrote, stderr after stdout, and
/// the run's end cooked the terminal it held raw.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_console_probe_records_the_committed_recording() {
    let (code, recorded, stdio) = record_console_probe().await;
    assert_eq!(code, 0, "the probe failed its operation #{code}");
    assert_eq!(stdio.mode(), Some(TtyMode::Cooked));
    assert_eq!(
        recorded,
        std::fs::read_to_string(fixtures_dir().join("console-rust-recorded.jsonl")).unwrap()
    );
    stdio.resume_output();
    assert_eq!(stdio.output_bytes(), b"hi\r\n\0\xff\noops\n");
}

/// Both hosts' recordings replay here with no console at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn either_hosts_console_recording_replays_here() {
    for fixture in ["console-rust-recorded.jsonl", "console-js-recorded.jsonl"] {
        let out = tempfile::tempdir().unwrap();
        let file = out.path().join("replayed.jsonl");
        std::fs::copy(fixtures_dir().join(fixture), &file).unwrap();
        let code = run_console_probe(TranscriptMode::Replay(file_provider(file)), None).await;
        assert_eq!(code, 0, "{fixture}: operation #{code} answered otherwise");
    }
}

/// A seek past the raw-mode write and the `ready` arm hands both to a
/// live console: the probe reads the mode raw (its operation 15 checks)
/// and the re-armed watch fires on live input — as in the browser host.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn seeks_of_either_console_recording_hand_the_terminal_on() {
    for fixture in ["console-rust-recorded.jsonl", "console-js-recorded.jsonl"] {
        let out = tempfile::tempdir().unwrap();
        let file = out.path().join("sought.jsonl");
        std::fs::copy(fixtures_dir().join(fixture), &file).unwrap();
        let live = probe_console();
        let mode = TranscriptMode::Seek {
            provider: file_provider(file),
            to: Arc::new(|_: &str| Some(PROBE_HORIZON)),
        };
        let code = run_console_probe(mode, Some(live.clone())).await;
        assert_eq!(code, 0, "{fixture}: operation #{code} answered otherwise");
        assert_eq!(live.mode(), Some(TtyMode::Cooked));
    }
}

// ── The cross-host bytes probe ───────────────────────────────────────
//
// Byte payloads without a codec (spec 11, *Byte payloads*): a guest that
// declares plain `application/json` — which has no byte strings — moves
// console bytes with `read_bytes` and `write_bytes` (`bytes-probe.wat`,
// generated below from `bytes_probe_ops`): bytes in, empty at the EOF,
// absent, a value that is not a byte string (status 2, in JSON), bytes
// out on stdout and stderr, and the errors. Recorded here
// (`bytes-rust-recorded.jsonl`) the browser host records it
// byte-identically; the browser's own recording (`bytes-js-recorded.jsonl`)
// replays here, and both replay in the browser host.
//
// Regenerate (after changing the op list) with
//
//   cargo test -p featherweight-runtime --test console -- --ignored regenerate_bytes_probe
//
// then `node test/record-fixture.ts` in the browser host.

/// The probe's operations against `probe_console`'s terminal.
fn bytes_probe_ops() -> Vec<ProbeOp> {
    const OK: i32 = 0;
    const ABSENT: i32 = 1;
    const NOT_BYTES: i32 = 2;
    const NO_ROUTE: i32 = -1;
    const INVALID_PATH: i32 = -7;
    const INVALID: i32 = -10;
    let bytes = |text: &[u8]| Value::Bytes(text.to_vec());
    vec![
        op("iso/watches", OK).write(watch("iso/console/ready", "in")),
        op("iso/server/requests", OK).answers(event("iso/console/ready", "in")),
        raw("iso/console/rx/3", OK).answers(bytes(b"hel")),
        raw("iso/console/rx/16", OK).answers(bytes(b"lo")),
        // The one-shot EOF: present and empty, not absent.
        raw("iso/console/rx/16", OK).answers(bytes(b"")),
        op("iso/watches", OK).write(watch("iso/console/ready", "in")),
        op("iso/server/requests", OK).answers(event("iso/console/ready", "in")),
        raw("iso/console/rx/16", OK).answers(bytes(b"x\n")),
        raw("iso/console/rx/16", ABSENT),
        // Not byte strings: answered in the declared JSON.
        raw("iso/console/tty/size/rows", NOT_BYTES).answers(int(30)),
        raw("iso/console/tty/mode", NOT_BYTES).answers(Value::from("cooked")),
        raw("iso/console/tty", NOT_BYTES).answers(map([
            ("cols", int(100)),
            ("mode", Value::from("cooked")),
            ("rows", int(30)),
            ("tty", Value::Bool(true)),
        ])),
        raw("iso/console/tx", OK).write(bytes(&[0, 0xff, b'\n'])),
        raw("iso/console/tx", OK).write(bytes(b"")),
        raw("iso/console/err", OK).write(bytes(b"oops\n")),
        op("iso/console/tx/room", OK).answers(int(65536 - 3)),
        // A byte string where the store wants a string.
        raw("iso/console/tty/mode", INVALID).write(bytes(b"raw")),
        raw("iso/console/bogus", NO_ROUTE).write(bytes(b"x")),
        raw("iso/console/bogus", NO_ROUTE),
        raw("iso/console/rx/01", INVALID),
        raw("iso/console/rx x", INVALID_PATH),
        // An invalid path is answered before the data is read: a data range
        // outside memory is never looked at (both imports).
        raw("iso/console/tx x", INVALID_PATH).wild_write(),
        op("iso/console/tx x", INVALID_PATH).wild_write(),
        op("iso/shutdown/complete", OK).write(Value::map()),
    ]
}

/// The bytes probe guest's text, generated from `bytes_probe_ops`.
fn bytes_probe_wat() -> String {
    use structfs_core_store::Format;
    use structfs_serde_store::{Codec, JsonCodec};
    probe_wat(Probe {
        manifest: br#"{"name":"bytes-probe","serialization":"application/json"}"#,
        header: ";; The cross-host bytes probe (GENERATED by featherweight-runtime's\n\
         ;; tests/console.rs from `bytes_probe_ops`; regenerate with\n\
         ;;   cargo test -p featherweight-runtime --test console -- --ignored regenerate_bytes_probe).\n\
         ;; A spec 11 guest declaring plain JSON that moves console bytes with\n\
         ;; read_bytes and write_bytes (spec 11, *Byte payloads*), against a\n\
         ;; scripted terminal, checking each answer's status and, where pinned,\n\
         ;; its bytes. Its exit code is the index + 1 of the first operation\n\
         ;; that answers otherwise.\n",
        encode: |value| JsonCodec.encode(value, &Format::JSON).unwrap().to_vec(),
        ops: bytes_probe_ops(),
    })
}

/// Record the bytes probe live: its exit code, the recording's text, and
/// the console it ran against.
async fn record_bytes_probe() -> (i64, String, ScriptedStdio) {
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("recorded.jsonl");
    let stdio = probe_console();
    let code = run_probe(
        "bytes-probe.wasm",
        TranscriptMode::Record(file_provider(file.clone())),
        Some(stdio.clone()),
    )
    .await;
    (code, std::fs::read_to_string(&file).unwrap(), stdio)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn regenerate_bytes_probe() {
    let wat = bytes_probe_wat();
    publish("bytes-probe.wat", wat.as_bytes());
    publish("bytes-probe.wasm", &wat::parse_str(&wat).unwrap());
    let (code, recorded, _) = record_bytes_probe().await;
    assert_eq!(code, 0, "the probe failed its operation #{code}");
    publish("bytes-rust-recorded.jsonl", recorded.as_bytes());
}

/// The committed bytes probe is what `bytes_probe_ops` generates.
#[test]
fn the_bytes_probe_is_current() {
    let wat = bytes_probe_wat();
    assert_eq!(
        std::fs::read_to_string(fixtures_dir().join("bytes-probe.wat")).unwrap(),
        wat,
        "regenerate the bytes probe (see tests/console.rs)"
    );
    assert_eq!(
        std::fs::read(fixtures_dir().join("bytes-probe.wasm")).unwrap(),
        wat::parse_str(&wat).unwrap()
    );
}

/// Live, the plain-JSON probe passes every check, its raw writes reach the
/// console as the bytes it wrote, and it records exactly the committed
/// recording — whose entries are Values, the bytes as byte strings.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_bytes_probe_records_the_committed_recording() {
    let (code, recorded, stdio) = record_bytes_probe().await;
    assert_eq!(code, 0, "the probe failed its operation #{code}");
    assert_eq!(
        recorded,
        std::fs::read_to_string(fixtures_dir().join("bytes-rust-recorded.jsonl")).unwrap()
    );
    stdio.resume_output();
    assert_eq!(stdio.output_bytes(), b"\0\xff\noops\n");
}

/// Both hosts' recordings of raw operations replay here with no console.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn either_hosts_bytes_recording_replays_here() {
    for fixture in ["bytes-rust-recorded.jsonl", "bytes-js-recorded.jsonl"] {
        let out = tempfile::tempdir().unwrap();
        let file = out.path().join("replayed.jsonl");
        std::fs::copy(fixtures_dir().join(fixture), &file).unwrap();
        let code = run_probe(
            "bytes-probe.wasm",
            TranscriptMode::Replay(file_provider(file)),
            None,
        )
        .await;
        assert_eq!(code, 0, "{fixture}: operation #{code} answered otherwise");
    }
}

/// Spec 12's interchange line form (`transcript::interchange_line`), one
/// file whatever the key.
struct InterchangeFile(std::path::PathBuf);

impl structfs_json_store::AppendBacking for InterchangeFile {
    fn load(&mut self) -> Result<Vec<Value>, Error> {
        match std::fs::read_to_string(&self.0) {
            Ok(text) => text
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(featherweight_runtime::transcript::parse_line)
                .collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(Error::Io(e)),
        }
    }

    fn append(&mut self, entry: &Value) -> Result<(), Error> {
        use std::io::Write as _;
        let line = featherweight_runtime::transcript::interchange_line(entry)?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.0)?;
        writeln!(file, "{line}")?;
        Ok(())
    }
}

fn interchange_provider(file: std::path::PathBuf) -> Arc<TranscriptProvider> {
    Arc::new(move |_| Ok(host_store(LogStore::open(InterchangeFile(file.clone()))?)))
}

/// Recorded in spec 12's interchange form, the bytes probe's lines holding
/// a byte string are tagged — the rest stay plain — so its replay hands
/// `read_bytes` the bytes again, not an array of numbers, and passes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interchange_recording_of_byte_payloads_replays_faithfully() {
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("recorded.jsonl");
    let code = run_probe(
        "bytes-probe.wasm",
        TranscriptMode::Record(interchange_provider(file.clone())),
        Some(probe_console()),
    )
    .await;
    assert_eq!(code, 0, "the probe failed its operation #{code}");
    let text = std::fs::read_to_string(&file).unwrap();
    let (tagged, plain): (Vec<&str>, Vec<&str>) = text
        .lines()
        .partition(|line| line.starts_with("[\"structfs-value\""));
    assert!(
        tagged.iter().all(|line| line.contains("\"bytes\"")),
        "{text}"
    );
    assert!(plain.iter().all(|line| line.starts_with('{')), "{text}");
    assert!(!tagged.is_empty() && !plain.is_empty(), "{text}");
    let code = run_probe(
        "bytes-probe.wasm",
        TranscriptMode::Replay(interchange_provider(file)),
        None,
    )
    .await;
    assert_eq!(code, 0, "the replay answered operation #{code} otherwise");
}

// ── The cross-host UDP probe ─────────────────────────────────────────
//
// A plain-JSON Block on the in-memory network (spec 15): a datagram it
// receives is a map holding a byte string, `{from, bytes}`, which plain
// JSON cannot carry. `recv` is consuming: a plain `read` keeps v1's answer,
// the codec error (-9), and the datagram is gone; `read_bytes` answers it
// in Value JSON v1, status 3 (spec 11, *Values the serialization cannot
// carry*), whole and once (`udp-probe.wat`, generated from
// `udp_probe_ops`). Both hosts record it byte-identically and replay both
// recordings. Regenerate with
//
//   cargo test -p featherweight-runtime --test console -- --ignored regenerate_udp_probe
//
// then `node test/record-fixture.ts` in the browser host.

fn udp_probe_ops() -> Vec<ProbeOp> {
    const OK: i32 = 0;
    const ABSENT: i32 = 1;
    const TAGGED: i32 = 3;
    const CODEC: i32 = -9;
    let datagram = |text: &[u8]| {
        map([
            ("bytes", Value::Bytes(text.to_vec())),
            ("from", Value::from("127.0.0.1:4000")),
        ])
    };
    let send = |text: &str| {
        map([
            ("bytes", Value::from(text)),
            ("to", Value::from("127.0.0.1:4000")),
        ])
    };
    vec![
        op("services/network/udp/bind", OK).write(map([("port", int(4000))])),
        op("services/network/udp/sockets/0/send", OK).write(send("hi")),
        // A plain `read` keeps v1's answer: the codec error — and `recv`
        // consumed the datagram, so it is gone.
        op("services/network/udp/sockets/0/recv", CODEC),
        op("services/network/udp/sockets/0/recv", ABSENT),
        // `read_bytes` hands it over whole, tagged: taken once, not lost.
        op("services/network/udp/sockets/0/send", OK).write(send("yo")),
        raw("services/network/udp/sockets/0/recv", TAGGED).answers(datagram(b"yo")),
        raw("services/network/udp/sockets/0/recv", ABSENT),
        op("iso/shutdown/complete", OK).write(Value::map()),
    ]
}

/// The UDP probe guest's text, generated from `udp_probe_ops`.
fn udp_probe_wat() -> String {
    use structfs_core_store::Format;
    use structfs_serde_store::{Codec, JsonCodec};
    probe_wat(Probe {
        manifest: br#"{"name":"udp-probe","serialization":"application/json"}"#,
        header: ";; The cross-host UDP probe (GENERATED by featherweight-runtime's\n\
         ;; tests/console.rs from `udp_probe_ops`; regenerate with\n\
         ;;   cargo test -p featherweight-runtime --test console -- --ignored regenerate_udp_probe).\n\
         ;; A spec 11 guest declaring plain JSON on the in-memory network: a\n\
         ;; datagram it receives (a map holding a byte string) fails a plain\n\
         ;; read (-9, consumed) and answers read_bytes in Value JSON v1,\n\
         ;; status 3. Its exit code is the index + 1 of the first operation\n\
         ;; that answers otherwise.\n",
        encode: |value| JsonCodec.encode(value, &Format::JSON).unwrap().to_vec(),
        ops: udp_probe_ops(),
    })
}

/// Record the UDP probe live on a fresh in-memory network: its exit code
/// and the recording's text.
async fn record_udp_probe() -> (i64, String) {
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("recorded.jsonl");
    let code = run_wired_probe(
        "udp-probe.wasm",
        TranscriptMode::Record(file_provider(file.clone())),
        None,
        Some(MemoryNetwork::new()),
    )
    .await;
    (code, std::fs::read_to_string(&file).unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn regenerate_udp_probe() {
    let wat = udp_probe_wat();
    publish("udp-probe.wat", wat.as_bytes());
    publish("udp-probe.wasm", &wat::parse_str(&wat).unwrap());
    let (code, recorded) = record_udp_probe().await;
    assert_eq!(code, 0, "the probe failed its operation #{code}");
    publish("udp-rust-recorded.jsonl", recorded.as_bytes());
}

/// The committed UDP probe is what `udp_probe_ops` generates.
#[test]
fn the_udp_probe_is_current() {
    let wat = udp_probe_wat();
    assert_eq!(
        std::fs::read_to_string(fixtures_dir().join("udp-probe.wat")).unwrap(),
        wat,
        "regenerate the UDP probe (see tests/console.rs)"
    );
    assert_eq!(
        std::fs::read(fixtures_dir().join("udp-probe.wasm")).unwrap(),
        wat::parse_str(&wat).unwrap()
    );
}

/// Live, a plain-JSON Block loses a datagram to a plain `read` (-9) and
/// receives one whole through `read_bytes` (status 3, Value JSON v1), once,
/// and records the committed recording.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_plain_json_block_receives_datagrams_tagged() {
    let (code, recorded) = record_udp_probe().await;
    assert_eq!(code, 0, "the probe failed its operation #{code}");
    assert_eq!(
        recorded,
        std::fs::read_to_string(fixtures_dir().join("udp-rust-recorded.jsonl")).unwrap()
    );
}

/// Both hosts' recordings of the UDP probe replay here with no network.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn either_hosts_udp_recording_replays_here() {
    for fixture in ["udp-rust-recorded.jsonl", "udp-js-recorded.jsonl"] {
        let out = tempfile::tempdir().unwrap();
        let file = out.path().join("replayed.jsonl");
        std::fs::copy(fixtures_dir().join(fixture), &file).unwrap();
        let code = run_probe(
            "udp-probe.wasm",
            TranscriptMode::Replay(file_provider(file)),
            None,
        )
        .await;
        assert_eq!(code, 0, "{fixture}: operation #{code} answered otherwise");
    }
}

// ── The binding's guest contract, on both hosts ──────────────────────
//
// `contract-probe.wat` exports one function per case. Each answers the
// status its import returned, or traps where the guest broke the binding's
// contract (spec 11): a transfer over 64 MiB, a `block_alloc` buffer or a
// ret record outside memory, a data range outside memory — while an
// invalid path is answered (-7) before the data range is looked at. The
// browser host's `test/structfs-host.test.ts` runs the same cases.

const CONTRACT_PROBE: &str = r#";; The binding's guest-contract cases (featherweight-runtime's
;; tests/console.rs; the browser host's test/structfs-host.test.ts runs the
;; same binary). Each export answers its import's status, or traps.
(module
  (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
  (import "structfs" "write" (func $write (param i32 i32 i32 i32 i32) (result i32)))
  (import "structfs" "read_bytes" (func $read_bytes (param i32 i32 i32) (result i32)))
  (import "structfs" "write_bytes" (func $write_bytes (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (global $bump (mut i32) (i32.const 4096))
  ;; Set, block_alloc hands out the memory's last byte, whatever the length.
  (global $stray (mut i32) (i32.const 0))
  (func (export "block_alloc") (param $len i32) (result i32)
    (local $ptr i32)
    (if (global.get $stray) (then (return (i32.const 65535))))
    (local.set $ptr (global.get $bump))
    (global.set $bump (i32.and (i32.add (i32.add (global.get $bump) (local.get $len))
                                        (i32.const 7)) (i32.const -8)))
    (local.get $ptr))
  (data (i32.const 1040) "x")
  (data (i32.const 1056) "not a path")
  (data (i32.const 1088) "{\"serialization\":\"application/json\"}")
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1088))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 36))
    (i32.const 0))
  (func (export "run") (result i32) (i32.const 0))
  ;; A write of 64 MiB + 1: over the transfer cap (traps).
  (func (export "oversized") (result i32)
    (call $write_bytes (i32.const 1040) (i32.const 1)
      (i32.const 0) (i32.const 67108865) (i32.const 1024)))
  ;; An answer block_alloc places past the memory's end (traps).
  (func (export "stray_alloc") (result i32)
    (global.set $stray (i32.const 1))
    (call $read_bytes (i32.const 1040) (i32.const 1) (i32.const 1024)))
  ;; A ret record past the memory's end (traps).
  (func (export "stray_ret") (result i32)
    (call $read (i32.const 1040) (i32.const 1) (i32.const 65532)))
  ;; Data outside memory at a valid path (traps).
  (func (export "wild_data") (result i32)
    (call $write_bytes (i32.const 1040) (i32.const 1)
      (i32.const -16) (i32.const 64) (i32.const 1024)))
  ;; Data outside memory at an invalid path: -7, the data never read.
  (func (export "wild_data_invalid_path") (result i32)
    (call $write (i32.const 1056) (i32.const 10)
      (i32.const -16) (i32.const 64) (i32.const 1024))))
"#;

/// The contract cases: export, and the status it answers (`None`: it
/// traps).
const CONTRACT_CASES: [(&str, Option<i32>); 5] = [
    ("oversized", None),
    ("stray_alloc", None),
    ("stray_ret", None),
    ("wild_data", None),
    ("wild_data_invalid_path", Some(-7)),
];

#[test]
#[ignore]
fn regenerate_contract_probe() {
    publish("contract-probe.wat", CONTRACT_PROBE.as_bytes());
    publish(
        "contract-probe.wasm",
        &wat::parse_str(CONTRACT_PROBE).unwrap(),
    );
}

#[test]
fn the_contract_probe_is_current() {
    assert_eq!(
        std::fs::read_to_string(fixtures_dir().join("contract-probe.wat")).unwrap(),
        CONTRACT_PROBE,
        "regenerate the contract probe (see tests/console.rs)"
    );
    assert_eq!(
        std::fs::read(fixtures_dir().join("contract-probe.wasm")).unwrap(),
        wat::parse_str(CONTRACT_PROBE).unwrap()
    );
}

/// Each case, on a fresh instance over a store holding the byte string
/// `hello` at `x`: a broken contract traps, an invalid path is answered.
#[test]
fn the_binding_traps_a_broken_guest_contract() {
    use featherweight_runtime::adapter::{self, wasmtime};
    use featherweight_runtime::core_wasm::{self, CoreImports};
    use structfs_core_store::{Format, MemoryStore};
    use structfs_serde_store::JsonCodec;

    struct Host(CoreImports<MemoryStore, JsonCodec>);
    let mut config = wasmtime::Config::new();
    adapter::configure_engine(&mut config);
    let engine = wasmtime::Engine::new(&config).unwrap();
    let mut linker = wasmtime::Linker::<Host>::new(&engine);
    core_wasm::add_to_linker(&mut linker, |host| &mut host.0).unwrap();
    let module = wasmtime::Module::new(&engine, CONTRACT_PROBE).unwrap();
    for (case, answers) in CONTRACT_CASES {
        let mut world = MemoryStore::new();
        world
            .write(&at("x"), Record::parsed(Value::Bytes(b"hello".to_vec())))
            .unwrap();
        let imports = CoreImports::new(world, JsonCodec, Format::JSON);
        let mut store = wasmtime::Store::new(&engine, Host(imports));
        adapter::arm_store(&mut store, Some(100_000_000), false, || Ok(())).unwrap();
        let instance = linker.instantiate(&mut store, &module).unwrap();
        let call = instance
            .get_typed_func::<(), i32>(&mut store, case)
            .unwrap();
        match (call.call(&mut store, ()), answers) {
            (Ok(status), Some(expected)) => assert_eq!(status, expected, "{case}"),
            (Err(_), None) => {}
            (outcome, _) => panic!("{case}: {outcome:?}"),
        }
    }
}
