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
