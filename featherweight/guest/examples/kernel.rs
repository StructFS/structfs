//! A single-threaded "kernel": one wasm thread multiplexing a TCP server's
//! many connections, the console and a timer — the shape of a guest
//! kernel that runs many processes on one thread (spec 09, *The Unified
//! Mailbox* and *Console*; spec 15).
//!
//! It parks only on its mailbox. Three watches feed it: one on the
//! network's aggregate lens `services/network/tcp/ready/wait` (every
//! connection and the listener, `epoll_wait` as one read), one on
//! `iso/console/ready`, and a tick on `iso/time/after/{ms}`; each is re-armed
//! after its event. On a wakeup it reads what is ready without parking —
//! `tcp/ready` for the handles, `rx/{max}` until absent — and sets each
//! connection's `interest` so a connection it cannot serve (output backed
//! up) stops waking it.
//!
//! Connections speak a line protocol: `PING` answers `PONG`, `STATS` the
//! counters, `QUIT` closes; any other line is echoed. EOF flushes and
//! closes; a reset connection is released. The console takes commands —
//! `stats`, `uuid`, `dial HOST:PORT`, `flood N HOST:PORT`, `quit` — and, on a
//! terminal, holds it raw and runs its own line discipline (echo, `\r`).
//! Shutdown, `quit`, Ctrl-C or Ctrl-D (raw) end the run: connections and
//! the listener closed, the terminal cooked again.
//!
//! Configuration: `config/port` (default 7000), `config/tick_ms` (default
//! 250). Reading the block's own `stats` returns the counters.
//!
//! ```bash
//! cargo build -p featherweight-guest --example kernel --features value-codecs \
//!     --target wasm32-unknown-unknown --release
//! ```

use std::collections::BTreeMap;

use featherweight_guest::mailbox::{self, Event, Request};
use featherweight_guest::sdk::{self, status, ValueError};
use structfs_serde_store::{CodecProfile, Value, ValueCodec};

const MANIFEST: &str = r#"{"name":"kernel","version":"0.1.0","serialization":"application/vnd.structfs.value+json;version=1","paths":{"/stats":{"read":"The kernel's counters"}}}"#;

const NET: &str = "services/network";
const READ_MAX: &str = "65536";
/// Reads one connection gets per wakeup.
const READS_PER_WAKEUP: usize = 4;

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
    match Kernel::boot(codec).and_then(|mut kernel| kernel.serve()) {
        Ok(()) => 0,
        Err(error) => {
            let _ = sdk::write_typed("iso/console/err", format!("kernel: {error}\n").as_bytes());
            1
        }
    }
}

/// The spec 11 status's error label, as a block reports it.
fn label(error: &ValueError) -> String {
    match error.host_status() {
        Some(status::NOT_FOUND) => "not_found".into(),
        Some(status::PERMISSION_DENIED) => "permission_denied".into(),
        Some(status::CONFLICT) => "conflict".into(),
        Some(status::OVERLOADED) => "overloaded".into(),
        Some(status::DEADLINE_EXCEEDED) => "deadline_exceeded".into(),
        Some(status::CANCELLED) => "cancelled".into(),
        Some(status::INVALID_PATH) => "invalid_path".into(),
        Some(status::RESOURCE_LIMIT) => "resource_limit".into(),
        Some(status::INVALID_ARGUMENT) => "invalid_argument".into(),
        Some(other) => format!("status {other}"),
        None => format!("{error}"),
    }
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
    wakeups: u64,
    idle: u64,
    ticks: u64,
    rx: u64,
    tx: u64,
    lines: u64,
    console: u64,
    interest: u64,
    signals: u64,
    requests: u64,
}

struct Kernel {
    codec: ValueCodec,
    listener: Option<String>,
    tick: String,
    conns: BTreeMap<String, Conn>,
    stats: Stats,
    /// The console line being typed.
    line: Vec<u8>,
    console_open: bool,
    raw: bool,
    quit: bool,
}

impl Kernel {
    fn boot(codec: ValueCodec) -> Result<Self, ValueError> {
        let config = |key: &str, default: i64| -> Result<i64, ValueError> {
            Ok(match sdk::read_value(&format!("config/{key}"), &codec)? {
                Some(Value::Integer(n)) => n,
                Some(Value::Unsigned(n)) => n as i64,
                _ => default,
            })
        };
        let port = config("port", 7000)?;
        let tick = format!("iso/time/after/{}", config("tick_ms", 250)?);
        let mut kernel = Kernel {
            codec,
            listener: None,
            tick,
            conns: BTreeMap::new(),
            stats: Stats::default(),
            line: Vec::new(),
            console_open: true,
            raw: false,
            quit: false,
        };
        // A terminal: run our own line discipline.
        let tty = sdk::read_value("iso/console/tty", &kernel.codec)?;
        if let Some(Value::Map(tty)) = tty {
            if tty.get("tty") == Some(&Value::Bool(true)) {
                sdk::write_value("iso/console/tty/mode", &Value::from("raw"), &kernel.codec)?;
                kernel.raw = true;
            }
        }
        // Armed before the listener opens: whatever arrives wakes us.
        kernel.arm(&format!("{NET}/tcp/ready/wait"), "net")?;
        let listener = sdk::write_value(
            &format!("{NET}/tcp/listen"),
            &map([("port", Value::Integer(port))]),
            &kernel.codec,
        )?;
        kernel.listener = Some(listener);
        kernel.arm("iso/console/ready", "console")?;
        kernel.arm(&kernel.tick.clone(), "tick")?;
        kernel.say(&format!("kernel: listening on {port}"))?;
        Ok(kernel)
    }

    fn arm(&self, path: &str, tag: &str) -> Result<(), ValueError> {
        mailbox::arm(path, tag, &self.codec).map(drop)
    }

    /// One console line (`\r\n` on a raw terminal).
    fn say(&self, text: &str) -> Result<(), ValueError> {
        let end = if self.raw { "\r\n" } else { "\n" };
        mailbox::write_bytes(
            "iso/console/tx",
            format!("{text}{end}").as_bytes(),
            &self.codec,
        )
        .map(drop)
    }

    fn stats_line(&self) -> String {
        let s = &self.stats;
        format!(
            "stats conns={} accepted={} closed={} resets={} eofs={} lines={} rx={} tx={} \
             console={} ticks={} wakeups={} idle={} interest={} signals={} requests={}",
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
            s.interest,
            s.signals,
            s.requests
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
            ("interest", n(s.interest)),
            ("signals", n(s.signals)),
            ("requests", n(s.requests)),
        ])
    }

    /// The event loop: park on the mailbox, serve what woke us, re-arm.
    fn serve(&mut self) -> Result<(), ValueError> {
        let shutdown = loop {
            let event = mailbox::next_event(&self.codec)?;
            self.stats.wakeups += 1;
            let worked = match event {
                Event::Shutdown => break true,
                Event::Request(request) => {
                    self.stats.requests += 1;
                    self.answer(&request)?;
                    true
                }
                Event::Ready { tag, error, .. } => {
                    if let Some(error) = error {
                        self.say(&format!("kernel: watch {tag:?} failed: {error:?}"))?;
                    }
                    match tag {
                        Value::String(tag) if tag == "net" => {
                            let worked = self.service_net()?;
                            self.arm(&format!("{NET}/tcp/ready/wait"), "net")?;
                            worked
                        }
                        Value::String(tag) if tag == "console" => {
                            let worked = self.service_console()?;
                            if self.console_open {
                                self.arm("iso/console/ready", "console")?;
                            }
                            worked
                        }
                        Value::String(tag) if tag == "tick" => {
                            self.stats.ticks += 1;
                            self.arm(&self.tick.clone(), "tick")?;
                            true
                        }
                        _ => false,
                    }
                }
                Event::Signal { name, .. } => {
                    self.stats.signals += 1;
                    self.say(&format!("kernel: signal {name}"))?;
                    true
                }
                _ => false,
            };
            if !worked {
                self.stats.idle += 1;
            }
            if self.quit {
                break false;
            }
        };
        self.halt()?;
        if shutdown {
            sdk::write_value("iso/shutdown/complete", &Value::map(), &self.codec)?;
        }
        Ok(())
    }

    /// Close everything and give the terminal back.
    fn halt(&mut self) -> Result<(), ValueError> {
        for id in self.conns.keys().cloned().collect::<Vec<_>>() {
            self.close(&id)?;
        }
        if let Some(listener) = self.listener.take() {
            sdk::write_value(&listener, &Value::Null, &self.codec)?;
        }
        let line = self.stats_line();
        self.say(&format!("kernel: halted, {line}"))?;
        if self.raw {
            sdk::write_value("iso/console/tty/mode", &Value::from("cooked"), &self.codec)?;
            self.raw = false;
        }
        Ok(())
    }

    fn answer(&mut self, request: &Request) -> Result<(), ValueError> {
        match (request.op.as_str(), request.path.as_str()) {
            ("read", "stats") => mailbox::respond(request, Some(self.stats_value()), &self.codec),
            ("read", _) => mailbox::respond(request, None, &self.codec),
            _ => mailbox::respond_error(
                request,
                status::PERMISSION_DENIED,
                "the kernel's store is read-only",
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
            worked |= self.service_conn(&id)?;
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
                Err(error) if error.host_status() == Some(status::CONFLICT) => {
                    self.say(&format!("kernel: listener lost ({})", label(&error)))?;
                    sdk::write_value(&listener, &Value::Null, &self.codec)?;
                    self.listener = None;
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(fresh)
    }

    /// Serve one connection: flush, read until absent, answer lines, and
    /// say what it should wake us for.
    fn service_conn(&mut self, id: &str) -> Result<bool, ValueError> {
        let path = Self::conn_path(id);
        // A handle we hold but never accepted here (adopted after a seek).
        self.conns.entry(id.to_string()).or_insert_with(|| Conn {
            interest: "read",
            ..Conn::default()
        });
        let queued = self.conns[id].out.len();
        if !self.flush(id)? {
            return Ok(true);
        }
        // Woken for room: sending what was queued is the work.
        let mut worked = self.conns[id].out.len() < queued;
        let backed_up = |kernel: &Self| kernel.conns.get(id).is_some_and(|c| !c.out.is_empty());
        // A fair share per wakeup: a connection streaming without pause
        // stays listed (the lens is level-triggered) and is served again
        // after everything else that is ready.
        let mut budget = READS_PER_WAKEUP;
        while budget > 0 && !backed_up(self) && !self.conns[id].closing {
            budget -= 1;
            match mailbox::read_bytes(&format!("{path}/rx/{READ_MAX}"), &self.codec) {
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
                Err(error) if error.host_status() == Some(status::CONFLICT) => {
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

    /// Turn whole received lines into answers.
    fn lines(&mut self, id: &str) {
        let live = self.conns.len();
        let stats = self.stats_line();
        let conn = self.conns.get_mut(id).expect("held");
        while let Some(end) = conn.pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = conn.pending.drain(..=end).collect();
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

    /// Send what is queued, as far as `room` allows. `false` when the
    /// connection was reset (and released).
    fn flush(&mut self, id: &str) -> Result<bool, ValueError> {
        let path = Self::conn_path(id);
        loop {
            let out = &self.conns[id].out;
            if out.is_empty() {
                return Ok(true);
            }
            match mailbox::write_bytes(&format!("{path}/tx"), out, &self.codec) {
                Ok(_) => {
                    self.stats.tx += out.len() as u64;
                    self.conns.get_mut(id).expect("held").out.clear();
                    return Ok(true);
                }
                Err(error) if error.host_status() == Some(status::OVERLOADED) => {
                    // The whole chunk or nothing: send what fits.
                    let room = match sdk::read_value(&format!("{path}/room"), &self.codec)? {
                        Some(Value::Integer(n)) => n.max(0) as usize,
                        Some(Value::Unsigned(n)) => n as usize,
                        _ => 0,
                    };
                    if room == 0 {
                        return Ok(true);
                    }
                    let conn = self.conns.get_mut(id).expect("held");
                    let chunk: Vec<u8> = conn.out.drain(..room.min(conn.out.len())).collect();
                    mailbox::write_bytes(&format!("{path}/tx"), &chunk, &self.codec)?;
                    self.stats.tx += chunk.len() as u64;
                }
                Err(error) if error.host_status() == Some(status::CONFLICT) => {
                    self.stats.resets += 1;
                    self.release(id)?;
                    return Ok(false);
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Close gracefully (the peer drains, then reads EOF).
    fn close(&mut self, id: &str) -> Result<(), ValueError> {
        self.stats.closed += 1;
        self.release(id)
    }

    fn release(&mut self, id: &str) -> Result<(), ValueError> {
        self.conns.remove(id);
        sdk::write_value(&Self::conn_path(id), &Value::Null, &self.codec).map(drop)
    }

    /// Take console input until `rx` answers absent.
    fn service_console(&mut self) -> Result<bool, ValueError> {
        let mut worked = false;
        while self.console_open && !self.quit {
            let Some(bytes) = mailbox::read_bytes("iso/console/rx/4096", &self.codec)? else {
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
                        self.flush_echo(&mut echo)?;
                        let line = std::mem::take(&mut self.line);
                        self.command(&String::from_utf8_lossy(&line))?;
                    }
                    // Ctrl-C and Ctrl-D, which a raw terminal hands us.
                    0x03 if self.raw => self.quit = true,
                    0x04 if self.raw => {
                        self.flush_echo(&mut echo)?;
                        self.console_eof()?;
                    }
                    0x7f | 0x08 if self.raw => {
                        if self.line.pop().is_some() {
                            echo.extend(b"\x08 \x08");
                        }
                    }
                    byte => {
                        if self.raw {
                            echo.push(byte);
                        }
                        self.line.push(byte);
                    }
                }
                if self.quit || !self.console_open {
                    break;
                }
            }
            self.flush_echo(&mut echo)?;
        }
        Ok(worked)
    }

    fn flush_echo(&self, echo: &mut Vec<u8>) -> Result<(), ValueError> {
        if !echo.is_empty() {
            mailbox::write_bytes("iso/console/tx", echo, &self.codec)?;
            echo.clear();
        }
        Ok(())
    }

    fn console_eof(&mut self) -> Result<(), ValueError> {
        let line = std::mem::take(&mut self.line);
        if !line.is_empty() {
            self.command(&String::from_utf8_lossy(&line))?;
        }
        self.console_open = false;
        self.say("kernel: console closed")
    }

    fn command(&mut self, line: &str) -> Result<(), ValueError> {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            [] => Ok(()),
            ["stats"] => self.say(&self.stats_line()),
            ["uuid"] => match sdk::read_value("iso/random/uuid", &self.codec)? {
                Some(Value::String(uuid)) => self.say(&format!("uuid {uuid}")),
                other => self.say(&format!("uuid: {other:?}")),
            },
            ["quit"] => {
                self.quit = true;
                Ok(())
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
