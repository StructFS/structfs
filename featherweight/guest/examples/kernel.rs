//! A single-threaded "kernel": one wasm thread multiplexing a TCP server's
//! many connections, the console and a timer — the shape of a guest
//! kernel that runs many processes on one thread (spec 09, *The Unified
//! Mailbox* and *Console*; spec 15).
//!
//! Its scheduler runs what is runnable and sleeps when nothing is: while a
//! connection or the console still has work its per-wakeup budget left, it
//! drains `mailbox::pending` without parking and goes round again; idle, it
//! parks on `mailbox::next_event`. Watches feed it — one on the network's
//! aggregate lens `services/network/tcp/ready/wait` (every connection and
//! the listener: `epoll_wait` as one read), one on `iso/console/ready`, one
//! on `iso/console/tx/ready` while console output waits for room, and a
//! tick on `iso/time/after/{ms}`. Each is re-armed after its event, and
//! after a failed one only once a backoff timer fires. On a wakeup it reads
//! without parking — `tcp/ready` for the handles, `rx/{max}` until absent
//! or the budget is spent — sends at most each output's `room`, and sets a
//! connection's `interest` to `write` while its output waits, so a
//! connection it cannot serve stops waking it.
//!
//! Connections speak a line protocol: `PING` answers `PONG`, `STATS` the
//! counters, `QUIT` closes; any other line is echoed (a line longer than
//! 4 KiB is echoed in pieces). EOF flushes and closes; a reset connection
//! is released. The console takes commands — `stats`, `uuid`,
//! `dial HOST:PORT`, `flood N HOST:PORT`, `watch PATH`, `quit` — and, on a terminal,
//! holds it raw and runs its own line discipline (echo, `\r`, backspace).
//! Shutdown, `quit`, Ctrl-C or Ctrl-D (raw) end the run: connections and
//! the listener closed, the terminal cooked again. The console's end
//! (EOF) lets the terminal go and stops watching it; the network is
//! served on.
//!
//! Configuration: `config/port` (default 7000), `config/tick_ms` (default
//! 250), `config/sndbuf` (a send buffer asked of each accepted
//! connection), and `config/spin` — a deliberately broken scheduler that
//! never parks, polling the mailbox, the lens and the console in a loop
//! (the negative control of the tests' no-spin bound; its idle rounds ask
//! and are answered alike, so a recording keeps them as repeat lines and
//! stays proportional to events — spec 12, *Repeated Operations*). Its
//! store serves
//! `stats` (the counters, read-only), and `marks`: a write there is a
//! submit, answered with the `marks/{n}` it opened, which reads back.
//!
//! ```bash
//! cargo build -p featherweight-guest --example kernel --features value-codecs \
//!     --target wasm32-unknown-unknown --release
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};

use featherweight_guest::mailbox::{self, Event, Request};
use featherweight_guest::sdk::{self, status, ValueError};
use featherweight_guest::{stream, watch};
use structfs_serde_store::{CodecProfile, Value, ValueCodec};

const MANIFEST: &str = r#"{"name":"kernel","version":"0.1.0","serialization":"application/vnd.structfs.value+json;version=1","paths":{"/stats":{"read":"The kernel's counters"}}}"#;

const NET: &str = "services/network";
const READ_MAX: usize = 65536;
/// Reads one connection gets per round.
const READS_PER_ROUND: usize = 4;
/// Console reads per round, of [`CONSOLE_READ`] bytes.
const CONSOLE_READS_PER_ROUND: usize = 4;
const CONSOLE_READ: usize = 4096;
/// The longest line a connection may hold unanswered: longer is echoed in
/// pieces.
const MAX_LINE: usize = 4096;
/// Console output waiting for room, at most; beyond, it is dropped (and
/// counted).
const MAX_CONSOLE_BACKLOG: usize = 1 << 20;
const BACKOFF_MS: u64 = 10;
/// How many 10 ms waits the last words get for room, at most.
const LAST_WORDS_TRIES: usize = 20;
const MAX_BACKOFF_MS: u64 = 1000;

/// Whether the kernel holds the terminal raw: its last words, should it
/// fail, need `\r\n` then.
static RAW: AtomicBool = AtomicBool::new(false);

/// Guest export: the manifest.
///
/// # Safety
///
/// `ret` must point to a valid, writable ret record (spec 11).
#[no_mangle]
pub unsafe extern "C" fn manifest(ret: *mut sdk::Ret) -> i32 {
    (*ret).ptr = MANIFEST.as_ptr() as u32;
    (*ret).len = MANIFEST.len() as u32;
    0
}

/// Guest export: the kernel's main.
#[no_mangle]
pub extern "C" fn run() -> i32 {
    let codec = ValueCodec::new(CodecProfile::ValueJson);
    match Kernel::boot(codec.clone()).and_then(|mut kernel| kernel.serve()) {
        Ok(()) => 0,
        Err(error) => {
            let raw = RAW.load(Ordering::SeqCst);
            let end = if raw { "\r\n" } else { "\n" };
            let _ = stream::write(
                "iso/console/err",
                format!("kernel: {error}{end}").as_bytes(),
                &codec,
            );
            if raw {
                let _ = sdk::write_value("iso/console/tty/mode", &Value::from("cooked"), &codec);
            }
            1
        }
    }
}

/// A failure's label: the host's status name, or the local error.
fn label(error: &ValueError) -> String {
    match error.host_status() {
        Some(code) => status::name(code).to_string(),
        None => format!("{error}"),
    }
}

fn is(error: &ValueError, code: i32) -> bool {
    error.host_status() == Some(code)
}

fn map<const N: usize>(entries: [(&str, Value); N]) -> Value {
    Value::Map(
        entries
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}

fn keys(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Map(entries)) => entries.keys().cloned().collect(),
        _ => Vec::new(),
    }
}

fn tag(text: &str) -> Value {
    Value::from(text)
}

#[derive(Default)]
struct Conn {
    /// Bytes received, not yet a whole line.
    pending: Vec<u8>,
    /// Bytes to send that `tx` had no room for.
    out: Vec<u8>,
    /// Read EOF (or `QUIT`): close once `out` is sent.
    closing: bool,
    /// The `interest` last written (`read` when accepted).
    interest: &'static str,
}

#[derive(Default)]
struct Stats {
    accepted: u64,
    closed: u64,
    resets: u64,
    eofs: u64,
    /// Mailbox parks that returned (an event, or the shutdown).
    wakeups: u64,
    /// Parks that found nothing to do.
    idle: u64,
    /// Non-parking drains of the mailbox, while work was runnable.
    drains: u64,
    ticks: u64,
    rx: u64,
    tx: u64,
    lines: u64,
    console: u64,
    interest: u64,
    signals: u64,
    requests: u64,
    strays: u64,
    dropped: u64,
    failed_watches: u64,
}

struct Kernel {
    codec: ValueCodec,
    listener: Option<String>,
    tick: String,
    conns: BTreeMap<String, Conn>,
    /// Connections whose round ended with their budget spent.
    hot: BTreeSet<String>,
    stats: Stats,
    /// The console line being typed.
    line: Vec<u8>,
    console_open: bool,
    /// The console's round ended with its budget spent.
    console_hot: bool,
    /// Console output waiting for room.
    console_out: Vec<u8>,
    /// A watch on `iso/console/tx/ready` is armed.
    tx_armed: bool,
    raw: bool,
    quit: bool,
    /// The next failed watch's re-arm delay.
    backoff: u64,
    /// The negative control: never park.
    spin: bool,
    /// Values written to `marks`, by mark.
    marks: Vec<Value>,
    /// The send buffer asked of each accepted connection, if any.
    sndbuf: Option<i64>,
    /// The most one connection read takes.
    read_max: i64,
}

impl Kernel {
    fn boot(codec: ValueCodec) -> Result<Self, ValueError> {
        let config = |key: &str| sdk::read_value(&format!("config/{key}"), &codec);
        let number = |key: &str, default: i64| -> Result<i64, ValueError> {
            Ok(match config(key)? {
                Some(Value::Integer(n)) => n,
                Some(Value::Unsigned(n)) => n as i64,
                _ => default,
            })
        };
        let port = number("port", 7000)?;
        let tick = format!("iso/time/after/{}", number("tick_ms", 250)?);
        let spin = config("spin")? == Some(Value::Bool(true));
        let read_max = number("read_max", READ_MAX as i64)?.clamp(1, READ_MAX as i64);
        let sndbuf = match number("sndbuf", 0)? {
            0 => None,
            bytes => Some(bytes),
        };
        let mut kernel = Kernel {
            codec,
            listener: None,
            tick,
            conns: BTreeMap::new(),
            hot: BTreeSet::new(),
            stats: Stats::default(),
            line: Vec::new(),
            console_open: true,
            console_hot: false,
            console_out: Vec::new(),
            tx_armed: false,
            raw: false,
            quit: false,
            backoff: BACKOFF_MS,
            spin,
            marks: Vec::new(),
            sndbuf,
            read_max,
        };
        // A terminal: run our own line discipline.
        let tty = sdk::read_value("iso/console/tty", &kernel.codec)?;
        if let Some(Value::Map(tty)) = tty {
            if tty.get("tty") == Some(&Value::Bool(true)) {
                sdk::write_value("iso/console/tty/mode", &Value::from("raw"), &kernel.codec)?;
                kernel.raw = true;
                RAW.store(true, Ordering::SeqCst);
            }
        }
        if !spin {
            // Armed before the listener opens: whatever arrives wakes us.
            kernel.arm(&format!("{NET}/tcp/ready/wait"), "net")?;
        }
        let listener = sdk::write_value(
            &format!("{NET}/tcp/listen"),
            &map([("port", Value::Integer(port))]),
            &kernel.codec,
        )?;
        kernel.listener = Some(listener);
        if !spin {
            kernel.arm("iso/console/ready", "console")?;
            kernel.arm(&kernel.tick.clone(), "tick")?;
        }
        kernel.say(&format!("kernel: listening on {port}"))?;
        if spin {
            kernel.say("kernel: spinning")?;
        }
        Ok(kernel)
    }

    fn spinning(&self) -> bool {
        self.spin
    }

    fn arm(&self, path: &str, name: &str) -> Result<(), ValueError> {
        watch::arm(path, &tag(name), &self.codec).map(drop)
    }

    /// The path a watch tagged `name` waits on.
    fn watched(&self, name: &str) -> String {
        match name {
            "net" => format!("{NET}/tcp/ready/wait"),
            "console" => "iso/console/ready".into(),
            "tx" => "iso/console/tx/ready".into(),
            // The console's `watch PATH`.
            probe if probe.starts_with("probe:") => probe["probe:".len()..].to_string(),
            _ => self.tick.clone(),
        }
    }

    /// One console line (`\r\n` on a raw terminal).
    fn say(&mut self, text: &str) -> Result<(), ValueError> {
        let end = if self.raw { "\r\n" } else { "\n" };
        self.emit(format!("{text}{end}").as_bytes())
    }

    /// Console output, as far as `tx/room` allows; the rest waits on
    /// `tx/ready` (bounded).
    fn emit(&mut self, bytes: &[u8]) -> Result<(), ValueError> {
        let room = MAX_CONSOLE_BACKLOG.saturating_sub(self.console_out.len());
        let kept = bytes.len().min(room);
        self.stats.dropped += (bytes.len() - kept) as u64;
        self.console_out.extend_from_slice(&bytes[..kept]);
        self.flush_console()
    }

    fn flush_console(&mut self) -> Result<(), ValueError> {
        while !self.console_out.is_empty() {
            let sent = match stream::send(
                "iso/console/tx",
                "iso/console/tx/room",
                &self.console_out,
                &self.codec,
            ) {
                Ok(sent) => sent,
                // Someone else took the room first.
                Err(error) if is(&error, status::OVERLOADED) => 0,
                Err(error) => return Err(error),
            };
            if sent == 0 {
                if !self.tx_armed && !self.spinning() {
                    self.arm("iso/console/tx/ready", "tx")?;
                    self.tx_armed = true;
                }
                return Ok(());
            }
            self.console_out.drain(..sent);
        }
        Ok(())
    }

    fn stats_line(&self) -> String {
        let s = &self.stats;
        format!(
            "stats conns={} accepted={} closed={} resets={} eofs={} lines={} rx={} tx={} \
             console={} ticks={} wakeups={} idle={} drains={} interest={} signals={} \
             requests={} strays={} dropped={} failed_watches={}",
            self.conns.len(),
            s.accepted,
            s.closed,
            s.resets,
            s.eofs,
            s.lines,
            s.rx,
            s.tx,
            s.console,
            s.ticks,
            s.wakeups,
            s.idle,
            s.drains,
            s.interest,
            s.signals,
            s.requests,
            s.strays,
            s.dropped,
            s.failed_watches
        )
    }

    fn stats_value(&self) -> Value {
        let s = &self.stats;
        let n = |v: u64| Value::Integer(v as i64);
        map([
            ("conns", n(self.conns.len() as u64)),
            ("accepted", n(s.accepted)),
            ("closed", n(s.closed)),
            ("resets", n(s.resets)),
            ("eofs", n(s.eofs)),
            ("lines", n(s.lines)),
            ("rx", n(s.rx)),
            ("tx", n(s.tx)),
            ("console", n(s.console)),
            ("ticks", n(s.ticks)),
            ("wakeups", n(s.wakeups)),
            ("idle", n(s.idle)),
            ("drains", n(s.drains)),
            ("interest", n(s.interest)),
            ("signals", n(s.signals)),
            ("requests", n(s.requests)),
            ("failed_watches", n(s.failed_watches)),
            (
                "backed_up",
                n(self
                    .conns
                    .values()
                    .filter(|c| c.interest == "write")
                    .count() as u64),
            ),
        ])
    }

    /// Whether anything is runnable without waiting.
    fn runnable(&self) -> bool {
        !self.hot.is_empty() || self.console_hot
    }

    /// The scheduler: drain the mailbox while work is runnable, park on it
    /// when idle, and serve what is runnable each round.
    fn serve(&mut self) -> Result<(), ValueError> {
        if self.spinning() {
            return self.spin();
        }
        let shutdown = loop {
            let parked = !self.runnable();
            let events = if parked {
                self.stats.wakeups += 1;
                vec![mailbox::next_event(&self.codec)?]
            } else {
                // A drain never carries the shutdown: ask, or a kernel that
                // always has work would never hear it.
                if mailbox::shutdown_requested(&self.codec)? {
                    break true;
                }
                self.stats.drains += 1;
                mailbox::pending(&self.codec)?
            };
            let mut worked = false;
            let mut shutdown = false;
            for event in events {
                match self.handle(event)? {
                    Some(did) => worked |= did,
                    None => shutdown = true,
                }
            }
            if shutdown {
                break true;
            }
            worked |= self.run_hot()?;
            if parked && !worked {
                self.stats.idle += 1;
            }
            if self.quit {
                break false;
            }
        };
        self.halt(shutdown)
    }

    /// One mailbox event: whether it was work, `None` for shutdown.
    fn handle(&mut self, event: Event) -> Result<Option<bool>, ValueError> {
        let tagged = event.tag().map(str::to_string);
        Ok(Some(match event {
            Event::Shutdown => return Ok(None),
            Event::Request(request) => {
                self.stats.requests += 1;
                self.answer(&request)?;
                true
            }
            Event::Ready {
                error: Some(error), ..
            } => {
                // The target failed: re-arm only after a backoff, so a
                // failing target cannot spin us.
                self.stats.failed_watches += 1;
                let name = tagged.unwrap_or_default();
                self.say(&format!("kernel: watch {name} failed: {error:?}"))?;
                if name == "tx" {
                    self.tx_armed = false;
                }
                let wait = format!("iso/time/after/{}", self.backoff);
                self.backoff = (self.backoff * 2).min(MAX_BACKOFF_MS);
                watch::arm(&wait, &tag(&format!("rearm:{name}")), &self.codec)?;
                true
            }
            Event::Ready { .. } => match tagged.as_deref() {
                Some("net") => {
                    self.backoff = BACKOFF_MS;
                    let worked = self.service_net()?;
                    self.arm(&self.watched("net"), "net")?;
                    worked
                }
                Some("console") => {
                    let worked = self.service_console()?;
                    if self.console_open {
                        self.arm(&self.watched("console"), "console")?;
                    }
                    worked
                }
                Some("tx") => {
                    self.tx_armed = false;
                    self.flush_console()?;
                    true
                }
                Some("tick") => {
                    self.stats.ticks += 1;
                    self.arm(&self.watched("tick"), "tick")?;
                    true
                }
                Some(other) if other.starts_with("rearm:") => {
                    let name = &other["rearm:".len()..];
                    if name != "console" || self.console_open {
                        match self.arm(&self.watched(name), name) {
                            Ok(()) => self.tx_armed |= name == "tx",
                            Err(error) => {
                                let why = label(&error);
                                self.say(&format!("kernel: watch {name} not re-armed: {why}"))?;
                            }
                        }
                    }
                    true
                }
                _ => false,
            },
            Event::Signal { name, .. } => {
                self.stats.signals += 1;
                self.say(&format!("kernel: signal {name}"))?;
                true
            }
            _ => false,
        }))
    }

    /// Serve what a spent budget left runnable; whether anything was done.
    fn run_hot(&mut self) -> Result<bool, ValueError> {
        let mut worked = false;
        for id in std::mem::take(&mut self.hot) {
            if self.conns.contains_key(&id) {
                worked |= self.service_conn(&id)?;
            }
        }
        if self.console_hot {
            self.console_hot = false;
            worked |= self.service_console()?;
        }
        Ok(worked)
    }

    /// The negative control: never parks.
    fn spin(&mut self) -> Result<(), ValueError> {
        loop {
            self.stats.drains += 1;
            for event in mailbox::pending(&self.codec)? {
                self.handle(event)?;
            }
            if mailbox::shutdown_requested(&self.codec)? {
                break;
            }
            self.service_net()?;
            self.service_console()?;
            self.run_hot()?;
            if self.quit {
                return self.halt(false);
            }
        }
        self.halt(true)
    }

    /// Close everything, give the terminal back, and say goodbye.
    fn halt(&mut self, shutdown: bool) -> Result<(), ValueError> {
        for id in self.conns.keys().cloned().collect::<Vec<_>>() {
            self.close(&id)?;
        }
        if let Some(listener) = self.listener.take() {
            sdk::write_value(&listener, &Value::Null, &self.codec)?;
        }
        let line = self.stats_line();
        self.say(&format!("kernel: halted, {line}"))?;
        // The last words wait a little for room — never past a short
        // deadline, nor a shutdown that cancels the wait: then they are
        // dropped, and the terminal and the shutdown still are seen to.
        for _ in 0..LAST_WORDS_TRIES {
            if self.console_out.is_empty() {
                break;
            }
            if sdk::read_value("iso/time/after/10", &self.codec).is_err() {
                break;
            }
            if self.flush_console().is_err() {
                break;
            }
        }
        self.stats.dropped += self.console_out.len() as u64;
        self.console_out.clear();
        self.release_terminal()?;
        if shutdown {
            sdk::write_value("iso/shutdown/complete", &Value::map(), &self.codec)?;
        }
        Ok(())
    }

    fn release_terminal(&mut self) -> Result<(), ValueError> {
        if self.raw {
            sdk::write_value("iso/console/tty/mode", &Value::from("cooked"), &self.codec)?;
            self.raw = false;
            RAW.store(false, Ordering::SeqCst);
        }
        Ok(())
    }

    fn answer(&mut self, request: &Request) -> Result<(), ValueError> {
        let mark = request
            .path
            .strip_prefix("marks/")
            .and_then(|n| n.parse::<usize>().ok());
        match (request.op.as_str(), request.path.as_str()) {
            ("read", "stats") => {
                mailbox::respond_read(request, Some(self.stats_value()), &self.codec)
            }
            // A submit: each write opens a mark, answered with its path.
            ("write", "marks") => {
                self.marks.push(request.data.clone());
                let path = format!("marks/{}", self.marks.len() - 1);
                mailbox::respond_write(request, &path, &self.codec)
            }
            ("read", _) if mark.is_some() => {
                let value = mark.and_then(|n| self.marks.get(n)).cloned();
                mailbox::respond_read(request, value, &self.codec)
            }
            ("read", _) => mailbox::respond_read(request, None, &self.codec),
            ("write", "stats") => mailbox::respond_error(
                request,
                status::PERMISSION_DENIED,
                "the kernel's stats are read-only",
                &self.codec,
            ),
            _ => mailbox::respond_error(
                request,
                status::NOT_FOUND,
                "the kernel serves only stats",
                &self.codec,
            ),
        }
    }

    fn conn_path(id: &str) -> String {
        format!("{NET}/tcp/conns/{id}")
    }

    /// Everything `tcp/ready` lists: accepts, then each connection.
    fn service_net(&mut self) -> Result<bool, ValueError> {
        let ready = sdk::read_value(&format!("{NET}/tcp/ready"), &self.codec)?;
        let ready = ready.as_ref();
        let field = |key: &str| match ready {
            Some(Value::Map(entries)) => entries.get(key),
            _ => None,
        };
        let listeners = keys(field("listeners"));
        let mut ids = keys(field("conns"));
        let mut worked = false;
        if !listeners.is_empty() {
            worked = true;
            ids.extend(self.accept_all()?);
        }
        for id in ids {
            if self.conns.contains_key(&id) {
                worked |= self.service_conn(&id)?;
            } else {
                // Not ours to serve: keep it from waking us again.
                self.stats.strays += 1;
                let _ = sdk::write_value(
                    &format!("{}/interest", Self::conn_path(&id)),
                    &Value::from("none"),
                    &self.codec,
                );
            }
        }
        Ok(worked)
    }

    /// Accept until `accept` answers absent; the new connections' ids.
    fn accept_all(&mut self) -> Result<Vec<String>, ValueError> {
        let mut fresh = Vec::new();
        let Some(listener) = self.listener.clone() else {
            return Ok(fresh);
        };
        loop {
            match sdk::read_value(&format!("{listener}/accept"), &self.codec) {
                Ok(None) => break,
                Ok(Some(Value::Map(link))) => {
                    let Some(Value::String(path)) = link.get("path") else {
                        break;
                    };
                    let id = path.rsplit('/').next().unwrap_or_default().to_string();
                    self.stats.accepted += 1;
                    if let Some(bytes) = self.sndbuf {
                        sdk::write_value(
                            &format!("{}/options/sndbuf", Self::conn_path(&id)),
                            &Value::Integer(bytes),
                            &self.codec,
                        )?;
                    }
                    self.conns.insert(
                        id.clone(),
                        Conn {
                            interest: "read",
                            ..Conn::default()
                        },
                    );
                    fresh.push(id);
                }
                Ok(Some(_)) => break,
                // A listener a seek could not re-bind: let it go.
                Err(error) if is(&error, status::CONFLICT) => {
                    self.say(&format!("kernel: listener lost ({})", label(&error)))?;
                    sdk::write_value(&listener, &Value::Null, &self.codec)?;
                    self.listener = None;
                    break;
                }
                // Over the accepted budget: the connection stays pending.
                Err(error) if is(&error, status::RESOURCE_LIMIT) => break,
                Err(error) => return Err(error),
            }
        }
        Ok(fresh)
    }

    /// Serve one connection for a round: flush, read until absent (or the
    /// budget is spent), answer lines, and say what it should wake us for.
    fn service_conn(&mut self, id: &str) -> Result<bool, ValueError> {
        let path = Self::conn_path(id);
        let queued = self.conns[id].out.len();
        if !self.flush(id)? {
            return Ok(true);
        }
        // Woken for room: sending what was queued is the work.
        let mut worked = self.conns[id].out.len() < queued;
        let backed_up = |kernel: &Self| kernel.conns.get(id).is_some_and(|c| !c.out.is_empty());
        let mut budget = READS_PER_ROUND;
        let rx = format!("{path}/rx/{}", self.read_max);
        loop {
            if backed_up(self) || self.conns[id].closing {
                break;
            }
            if budget == 0 {
                // Still streaming: our turn ends, and comes round again.
                self.hot.insert(id.to_string());
                break;
            }
            budget -= 1;
            match stream::read(&rx, &self.codec) {
                Ok(None) => break,
                Ok(Some(bytes)) if bytes.is_empty() => {
                    worked = true;
                    self.stats.eofs += 1;
                    let conn = self.conns.get_mut(id).expect("held");
                    let rest = std::mem::take(&mut conn.pending);
                    conn.out.extend(rest);
                    conn.closing = true;
                }
                Ok(Some(bytes)) => {
                    worked = true;
                    self.stats.rx += bytes.len() as u64;
                    self.conns.get_mut(id).expect("held").pending.extend(bytes);
                    self.lines(id);
                }
                Err(error) if is(&error, status::CONFLICT) => {
                    // Reset (by the peer, or a seek's handoff): release it.
                    self.stats.resets += 1;
                    self.release(id)?;
                    return Ok(true);
                }
                Err(error) => return Err(error),
            }
            if !self.flush(id)? {
                return Ok(true);
            }
        }
        let conn = &self.conns[id];
        if conn.closing && conn.out.is_empty() {
            self.close(id)?;
            return Ok(true);
        }
        // Backed up: wake us for room, not for bytes we could not answer.
        let want = if conn.out.is_empty() { "read" } else { "write" };
        if conn.interest != want {
            sdk::write_value(&format!("{path}/interest"), &Value::from(want), &self.codec)?;
            self.conns.get_mut(id).expect("held").interest = want;
            self.stats.interest += 1;
        }
        Ok(worked)
    }

    /// Turn whole received lines into answers; a line past [`MAX_LINE`]
    /// with no end in sight is echoed as it stands.
    fn lines(&mut self, id: &str) {
        let live = self.conns.len();
        let stats = self.stats_line();
        let conn = self.conns.get_mut(id).expect("held");
        loop {
            let end = match conn.pending.iter().position(|b| *b == b'\n') {
                Some(end) => end + 1,
                None if conn.pending.len() > MAX_LINE => MAX_LINE,
                None => break,
            };
            let line: Vec<u8> = conn.pending.drain(..end).collect();
            let text = String::from_utf8_lossy(&line);
            let text = text.trim_end_matches(['\r', '\n']);
            self.stats.lines += 1;
            match text {
                "PING" => conn.out.extend(b"PONG\n"),
                "STATS" => conn.out.extend(format!("{stats} live={live}\n").as_bytes()),
                "QUIT" => {
                    conn.out.extend(b"BYE\n");
                    conn.closing = true;
                    conn.pending.clear();
                    break;
                }
                _ => conn.out.extend(&line),
            }
        }
    }

    /// Send what is queued, at most `room` (so `tx` never refuses).
    /// `false` when the connection was reset (and released).
    fn flush(&mut self, id: &str) -> Result<bool, ValueError> {
        let path = Self::conn_path(id);
        let out = &self.conns[id].out;
        if out.is_empty() {
            return Ok(true);
        }
        match stream::send(
            &format!("{path}/tx"),
            &format!("{path}/room"),
            out,
            &self.codec,
        ) {
            Ok(sent) => {
                self.stats.tx += sent as u64;
                self.conns.get_mut(id).expect("held").out.drain(..sent);
                Ok(true)
            }
            Err(error) if is(&error, status::CONFLICT) => {
                self.stats.resets += 1;
                self.release(id)?;
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    /// Close gracefully (the peer drains, then reads EOF).
    fn close(&mut self, id: &str) -> Result<(), ValueError> {
        self.stats.closed += 1;
        self.release(id)
    }

    fn release(&mut self, id: &str) -> Result<(), ValueError> {
        self.conns.remove(id);
        self.hot.remove(id);
        sdk::write_value(&Self::conn_path(id), &Value::Null, &self.codec).map(drop)
    }

    /// Take console input for a round: until `rx` answers absent, or the
    /// budget is spent (then the console is runnable next round).
    fn service_console(&mut self) -> Result<bool, ValueError> {
        let mut worked = false;
        let mut budget = CONSOLE_READS_PER_ROUND;
        let rx = format!("iso/console/rx/{CONSOLE_READ}");
        while self.console_open && !self.quit {
            if budget == 0 {
                self.console_hot = true;
                break;
            }
            budget -= 1;
            let Some(bytes) = stream::read(&rx, &self.codec)? else {
                break;
            };
            worked = true;
            if bytes.is_empty() {
                self.console_eof()?;
                break;
            }
            self.stats.console += bytes.len() as u64;
            let mut echo = Vec::new();
            for byte in bytes {
                match byte {
                    b'\r' | b'\n' => {
                        if self.raw {
                            echo.extend(b"\r\n");
                        }
                        self.emit(&std::mem::take(&mut echo))?;
                        let line = std::mem::take(&mut self.line);
                        self.command(&String::from_utf8_lossy(&line))?;
                    }
                    // Ctrl-C and Ctrl-D, which a raw terminal hands us.
                    0x03 | 0x04 if self.raw => self.quit = true,
                    0x7f | 0x08 if self.raw => {
                        if self.line.pop().is_some() {
                            echo.extend(b"\x08 \x08");
                        }
                    }
                    byte => {
                        if self.raw {
                            echo.push(byte);
                        }
                        if self.line.len() < MAX_LINE {
                            self.line.push(byte);
                        }
                    }
                }
                if self.quit || !self.console_open {
                    break;
                }
            }
            self.emit(&echo)?;
        }
        Ok(worked)
    }

    /// The console ended: run what was typed, stop watching it, and let
    /// the terminal go.
    fn console_eof(&mut self) -> Result<(), ValueError> {
        let line = std::mem::take(&mut self.line);
        if !line.is_empty() {
            self.command(&String::from_utf8_lossy(&line))?;
        }
        self.console_open = false;
        self.console_hot = false;
        // The terminal is let go before it is said: whoever reads the line
        // finds it cooked.
        self.release_terminal()?;
        self.say("kernel: console closed")
    }

    fn command(&mut self, line: &str) -> Result<(), ValueError> {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            [] => Ok(()),
            ["stats"] => {
                let line = self.stats_line();
                self.say(&line)
            }
            ["uuid"] => match sdk::read_value("iso/random/uuid", &self.codec)? {
                Some(Value::String(uuid)) => self.say(&format!("uuid {uuid}")),
                other => self.say(&format!("uuid: {other:?}")),
            },
            ["quit"] => {
                self.quit = true;
                Ok(())
            }
            // Watch any path; a failing one is re-armed with backoff.
            ["watch", path] => {
                match watch::arm(path, &tag(&format!("probe:{path}")), &self.codec) {
                    Ok(id) => self.say(&format!("watch {path}: {id}")),
                    Err(error) => self.say(&format!("watch {path}: {}", label(&error))),
                }
            }
            ["dial", target] => {
                let answer = match self.connect(target) {
                    Ok(conn) => {
                        sdk::write_value(&conn, &Value::Null, &self.codec)?;
                        "ok".to_string()
                    }
                    Err(error) => label(&error),
                };
                self.say(&format!("dial {target}: {answer}"))
            }
            ["flood", count, target] => {
                let count: usize = count.parse().unwrap_or(0);
                let mut opened = Vec::new();
                let mut refused = None;
                for _ in 0..count {
                    match self.connect(target) {
                        Ok(conn) => opened.push(conn),
                        Err(error) => {
                            refused = Some(label(&error));
                            break;
                        }
                    }
                }
                let held = opened.len();
                for conn in opened {
                    sdk::write_value(&conn, &Value::Null, &self.codec)?;
                }
                let refused = refused.unwrap_or_else(|| "none".into());
                self.say(&format!("flood {target}: opened {held}, refused {refused}"))
            }
            _ => self.say(&format!("unknown command: {line}")),
        }
    }

    fn connect(&self, target: &str) -> Result<String, ValueError> {
        sdk::write_value(
            &format!("{NET}/tcp/connect"),
            &map([("to", Value::from(target))]),
            &self.codec,
        )
    }
}
