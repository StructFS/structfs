//! The `/iso/` system store
//! ([spec 04](https://github.com/StructFS/structfs/blob/main/isotope/spec/04-system-paths.md)
//! and
//! [spec 09](https://github.com/StructFS/structfs/blob/main/isotope/spec/09-posix-closure.md)).
//!
//! Every block's namespace mounts this surface at `iso/`. It is Isotope's
//! syscall interface: identity, lifecycle, time, randomness, logging,
//! stdio, timers, process control (when granted), and the server-protocol
//! mailbox — all served as reads and writes.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use structfs_core_store::{path, DetachedReader, DetachedWriter, Error, Path, Record, Value};

use crate::block::{BlockCell, BlockEvent};
use crate::spawn::ProcStore;
use crate::stdio::Stdio;

/// Where `iso/log/{level}` writes go.
pub trait LogSink: Send + Sync {
    /// Receive one log write from a block.
    fn log(&self, block: &str, level: &str, message: &Value);
}

/// Default sink: format to stderr.
pub struct StderrLog;

impl LogSink for StderrLog {
    fn log(&self, block: &str, level: &str, message: &Value) {
        let text = match message {
            Value::String(s) => s.clone(),
            Value::Map(map) => match map.get("msg") {
                Some(Value::String(s)) => s.clone(),
                _ => format!("{:?}", map),
            },
            other => format!("{:?}", other),
        };
        eprintln!("[{level}] {block}: {text}");
    }
}

/// Everything the `/iso/` surface of one block is built from.
pub(crate) struct IsoConfig {
    pub cell: Arc<BlockCell>,
    pub log: Arc<dyn LogSink>,
    pub stdio: Arc<dyn Stdio>,
    pub env: Arc<BTreeMap<String, String>>,
    pub args: Arc<Vec<String>>,
    /// Present only when the block's definition grants `spawn`.
    pub proc: Option<ProcStore>,
    pub handle: tokio::runtime::Handle,
    /// Time and entropy providers (spec 12): virtual under
    /// `Determinism::Seeded`, the world under `Determinism::Live`.
    pub sources: crate::determinism::IsoSources,
    /// Granted mount prefixes, served at `iso/capabilities`.
    pub capabilities: Vec<String>,
    /// The runtime's shared call budget, reported at `iso/execution/budget`.
    pub calls: Arc<crate::CallBudget>,
    /// The instance execution scope, if the runtime has one.
    pub execution: Option<crate::ExecutionScope>,
}

/// The per-block `/iso/` surface. Paths are relative to the `iso` mount.
///
/// Registered timers belong to the surface: they are cancelled, and their
/// event reservations refunded, when the block's run ends for any reason.
pub struct IsoSurface {
    cell: Arc<BlockCell>,
    log: Arc<dyn LogSink>,
    stdio: Arc<dyn Stdio>,
    env: Arc<BTreeMap<String, String>>,
    args: Arc<Vec<String>>,
    proc: Option<ProcStore>,
    handle: tokio::runtime::Handle,
    timers: Mutex<HashMap<u64, tokio::task::JoinHandle<()>>>,
    next_timer: AtomicU64,
    sources: crate::determinism::IsoSources,
    capabilities: Vec<String>,
    calls: Arc<crate::CallBudget>,
    execution: Option<crate::ExecutionScope>,
}

impl Drop for IsoSurface {
    fn drop(&mut self) {
        for (_, task) in self
            .timers
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
        {
            task.abort();
        }
    }
}

const SECTIONS: [(&str, &str); 12] = [
    ("server", "Server protocol: the event mailbox, responses"),
    ("execution", "Instance budget and measured usage"),
    (
        "capabilities",
        "Granted mount prefixes; listing grants no authority",
    ),
    ("self", "Block identity: id, state, args, interface"),
    ("shutdown", "Lifecycle control: requested, mode, complete"),
    (
        "time",
        "Time services: now, now_unix_ns, monotonic, zone, after/{ms}",
    ),
    ("random", "Randomness: uuid, int, bytes/{n}"),
    ("log", "Logging: debug, info, warn, error"),
    ("env", "Environment variables"),
    ("stdio", "Standard streams: stdin, stdout, stderr"),
    ("timers", "Mailbox timers: write {ms, tag}"),
    ("meta", "Path descriptors: readable/writable/blocking"),
];

/// One meta descriptor: `{readable, writable, blocking}`.
fn descriptor(readable: bool, writable: bool, blocking: bool) -> Value {
    Value::Map(BTreeMap::from([
        ("readable".to_string(), Value::Bool(readable)),
        ("writable".to_string(), Value::Bool(writable)),
        ("blocking".to_string(), Value::Bool(blocking)),
    ]))
}

/// A numeric path argument: `Err` (invalid argument, `malformed`) unless
/// it is all ASCII digits; `Ok(None)` for digits too large for a u64, which
/// callers refuse as past their limit; `Ok(Some(n))` otherwise.
fn decimal_argument(component: &str, malformed: &'static str) -> Result<Option<u64>, Error> {
    if component.is_empty() || !component.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::invalid_argument(malformed));
    }
    Ok(component.parse().ok())
}

/// A section listing of child descriptions.
fn docs(entries: &[(&str, &str)]) -> Value {
    Value::Map(
        entries
            .iter()
            .map(|(name, doc)| (name.to_string(), Value::from(*doc)))
            .collect(),
    )
}

impl IsoSurface {
    pub(crate) fn new(config: IsoConfig) -> Self {
        Self {
            cell: config.cell,
            log: config.log,
            stdio: config.stdio,
            env: config.env,
            args: config.args,
            proc: config.proc,
            handle: config.handle,
            timers: Mutex::new(HashMap::new()),
            next_timer: AtomicU64::new(0),
            sources: config.sources,
            capabilities: config.capabilities,
            calls: config.calls,
            execution: config.execution,
        }
    }

    /// The instance budget view (spec 13): call, event, and reply budgets
    /// plus measured execution usage.
    fn budget(&self) -> Value {
        let view = serde_json::json!({
            "scope": "instance",
            "calls": self.calls.hierarchy(),
            "events": self.cell.events.snapshot(),
            "replies": self.cell.replies.snapshot(),
            "execution": self.cell.usage.snapshot(),
            "deadline_remaining_ms": self.execution.as_ref().map(|scope|
                scope.deadline().saturating_duration_since(tokio::time::Instant::now()).as_millis()),
            "units": { "calls_bytes": "logical_payload_bytes", "linear_memory_bytes": "wasm_linear_memory_bytes",
                "wasm_fuel_consumed": "wasmtime_fuel" },
        });
        // A shallow view far inside the default conversion limits; should a
        // hierarchy ever outgrow them, report that instead of panicking.
        structfs_serde_store::json_to_value(view).unwrap_or_else(|e| {
            Value::Map([("error".to_string(), Value::from(e.to_string()))].into())
        })
    }

    fn directory(&self) -> Value {
        let mut map: BTreeMap<String, Value> = SECTIONS
            .iter()
            .map(|(name, doc)| (name.to_string(), Value::from(*doc)))
            .collect();
        if self.proc.is_some() {
            map.insert(
                "proc".to_string(),
                Value::from("Process control: spawn/wait/kill (granted)"),
            );
        }
        Value::Map(map)
    }

    fn value_to_text(value: &Value) -> String {
        match value {
            Value::String(s) => s.clone(),
            other => format!("{other:?}"),
        }
    }

    /// The meta lens: which paths exist, and — the part callers need to
    /// set deadlines sanely — which ones may legitimately park.
    fn meta(&self) -> Value {
        let mut map = BTreeMap::from([
            // Parking reads: the reason per-operation deadlines can't be
            // one global number.
            ("server/requests".to_string(), descriptor(true, false, true)),
            ("stdio/stdin".to_string(), descriptor(true, false, true)),
            ("time/after/{ms}".to_string(), descriptor(true, false, true)),
            // Immediate surface.
            (
                "server/requests/pending".to_string(),
                descriptor(true, false, false),
            ),
            (
                "server/responses/{token}".to_string(),
                descriptor(false, true, false),
            ),
            (
                "server/cancelled/{token}".to_string(),
                descriptor(true, false, false),
            ),
            ("self/id".to_string(), descriptor(true, false, false)),
            (
                "self/last_error".to_string(),
                descriptor(true, false, false),
            ),
            ("shutdown/mode".to_string(), descriptor(true, false, false)),
            ("time/monotonic".to_string(), descriptor(true, false, false)),
            ("time/zone".to_string(), descriptor(true, false, false)),
            ("random/int".to_string(), descriptor(true, false, false)),
            (
                "random/bytes/{n}".to_string(),
                descriptor(true, false, false),
            ),
            ("timers/{id}".to_string(), descriptor(false, true, false)),
            (
                "execution/budget".to_string(),
                descriptor(true, false, false),
            ),
            ("capabilities".to_string(), descriptor(true, false, false)),
            ("self/state".to_string(), descriptor(true, false, false)),
            ("self/args".to_string(), descriptor(true, false, false)),
            ("self/interface".to_string(), descriptor(true, true, false)),
            (
                "shutdown/requested".to_string(),
                descriptor(true, false, false),
            ),
            (
                "shutdown/complete".to_string(),
                descriptor(false, true, false),
            ),
            ("time/now".to_string(), descriptor(true, false, false)),
            (
                "time/now_unix_ns".to_string(),
                descriptor(true, false, false),
            ),
            ("random/uuid".to_string(), descriptor(true, false, false)),
            ("env".to_string(), descriptor(true, false, false)),
            ("stdio/stdout".to_string(), descriptor(false, true, false)),
            ("stdio/stderr".to_string(), descriptor(false, true, false)),
            ("timers".to_string(), descriptor(false, true, false)),
            ("log/{level}".to_string(), descriptor(false, true, false)),
        ]);
        if self.proc.is_some() {
            map.insert("proc".to_string(), descriptor(true, true, false));
            map.insert(
                "proc/outstanding/{id}/wait".to_string(),
                descriptor(true, false, true),
            );
            map.insert(
                "proc/outstanding/{id}/store".to_string(),
                descriptor(true, true, true),
            );
        }
        Value::Map(map)
    }

    /// Serve a read. May park (the mailbox, stdin, `time/after`, proc
    /// waits), so this is async; the namespace bridges it onto the
    /// block's thread.
    pub async fn read(&self, path: &Path) -> Result<Option<Record>, Error> {
        if path.is_empty() {
            return Ok(Some(Record::parsed(self.directory())));
        }
        // Process control (granted capability): delegate to the handle store.
        if &path[0] == "proc" {
            let Some(proc) = &self.proc else {
                return Ok(None);
            };
            let rel = path.slice(1, path.len());
            return proc.clone().read_detached(&rel).await;
        }
        let value = match (path.len(), &path[0]) {
            // === meta lens ===
            (1, "meta") => Some(self.meta()),
            // === discovery and accounting ===
            (1, "capabilities") => Some(Value::Array(
                self.capabilities
                    .iter()
                    .map(|prefix| Value::String(prefix.clone()))
                    .collect(),
            )),
            (1, "execution") => Some(Value::Map(BTreeMap::from([(
                "budget".to_string(),
                Value::from("read: instance budget and measured usage"),
            )]))),
            (2, "execution") if &path[1] == "budget" => Some(self.budget()),
            // === server (the mailbox) ===
            (1, "server") => Some(Value::Map(BTreeMap::from([
                (
                    "requests".to_string(),
                    Value::from("read: next mailbox event (blocking)"),
                ),
                (
                    "responses".to_string(),
                    Value::from("write responses/{token}"),
                ),
            ]))),
            (2, "server") if &path[1] == "requests" => {
                return match self.cell.next_event().await? {
                    Some(event) => Ok(Some(Record::parsed(event.to_value()))),
                    // Shutdown: unblock with Null (spec 07).
                    None => Ok(Some(Record::parsed(Value::Null))),
                };
            }
            (3, "server") if &path[1] == "requests" && &path[2] == "pending" => Some(Value::Array(
                self.cell
                    .pending_events()
                    .iter()
                    .map(BlockEvent::to_value)
                    .collect(),
            )),
            // === self ===
            // Every readable child, by value: each entry reads back the
            // same beneath `self/` (read consistency).
            (1, "self") => {
                let mut map = BTreeMap::from([
                    ("id".to_string(), Value::from(self.cell.id.as_str())),
                    ("state".to_string(), Value::from(self.cell.state().as_str())),
                    (
                        "args".to_string(),
                        Value::Array(self.args.iter().map(|a| Value::from(a.as_str())).collect()),
                    ),
                ]);
                if let Some(interface) = self.cell.interface() {
                    map.insert("interface".to_string(), interface);
                }
                if let Some(error) = self.cell.last_error() {
                    map.insert("last_error".to_string(), Value::from(error));
                }
                Some(Value::Map(map))
            }
            (3, "server") if &path[1] == "cancelled" => {
                let token = path[2]
                    .parse()
                    .map_err(|_| Error::invalid_argument("invalid response token"))?;
                Some(Value::Bool(
                    self.cell.request_cancellation(token).is_cancelled(),
                ))
            }
            (2, "self") if &path[1] == "id" => Some(Value::from(self.cell.id.as_str())),
            (2, "self") if &path[1] == "state" => Some(Value::from(self.cell.state().as_str())),
            (2, "self") if &path[1] == "args" => Some(Value::Array(
                self.args.iter().map(|a| Value::String(a.clone())).collect(),
            )),
            (2, "self") if &path[1] == "interface" => self.cell.interface(),
            (2, "self") if &path[1] == "last_error" => self.cell.last_error().map(Value::from),
            // === env ===
            (1, "env") => Some(Value::Map(
                self.env
                    .iter()
                    .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                    .collect(),
            )),
            (2, "env") => self.env.get(&path[1]).map(|v| Value::String(v.clone())),
            // === stdio ===
            (2, "stdio") if &path[1] == "stdin" => {
                // A parked read: the line (or EOF) is awaited on the
                // blocking pool, never on a runtime worker. Immediate
                // shutdown interrupts the wait; a blocking stdin read
                // already in progress cannot be interrupted and finishes
                // on its worker, its line discarded.
                let stdio = self.stdio.clone();
                let read = crate::turnstile::blocking(move || stdio.read_line());
                let line = tokio::select! {
                    line = read => line.map_err(|e| Error::store("iso", "stdin", e.to_string()))?,
                    _ = self.cell.cancel.cancelled() => {
                        return Err(Error::cancelled("stdin read interrupted by shutdown"));
                    }
                };
                return Ok(line.map(|line| Record::parsed(Value::String(line))));
            }
            // === section listings ===
            // Every section the directory advertises reads as a map. Where
            // reading a child has no effect (`shutdown`), the listing holds
            // the values; where it would consume an input (a clock tick,
            // entropy) or park, it holds the child's description instead.
            (1, "shutdown") => {
                let mut map = BTreeMap::from([(
                    "requested".to_string(),
                    Value::Bool(self.cell.shutdown_requested()),
                )]);
                if let Some(mode) = self.cell.shutdown_mode() {
                    map.insert("mode".to_string(), Value::from(mode.as_str()));
                }
                Some(Value::Map(map))
            }
            (1, "time") => Some(docs(&[
                ("now", "read: ISO 8601 UTC, millisecond precision"),
                ("now_unix_ns", "read: nanoseconds since the unix epoch"),
                ("monotonic", "read: nanoseconds since block start"),
                ("zone", "read: the time zone (UTC)"),
                ("after", "read after/{ms}: wait ms milliseconds (blocking)"),
            ])),
            (1, "random") => Some(docs(&[
                ("uuid", "read: a random v4 uuid"),
                ("int", "read: a random signed 64-bit integer"),
                ("bytes", "read bytes/{n}: n random bytes (n <= 1MiB)"),
            ])),
            (1, "log") => Some(docs(&[
                ("debug", "write: a debug log line"),
                ("info", "write: an info log line"),
                ("warn", "write: a warning log line"),
                ("error", "write: an error log line"),
            ])),
            (1, "stdio") => Some(docs(&[
                ("stdin", "read: the next input line (blocking)"),
                ("stdout", "write: text to standard output"),
                ("stderr", "write: text to standard error"),
            ])),
            (1, "timers") => {
                let mut timers = self.timers.lock().unwrap_or_else(|e| e.into_inner());
                timers.retain(|_, task| !task.is_finished());
                Some(Value::Map(
                    timers
                        .keys()
                        .map(|id| (id.to_string(), Value::from("armed: write Null to cancel")))
                        .collect(),
                ))
            }
            // === shutdown ===
            (2, "shutdown") if &path[1] == "requested" => {
                Some(Value::Bool(self.cell.shutdown_requested()))
            }
            (2, "shutdown") if &path[1] == "mode" => self
                .cell
                .shutdown_mode()
                .map(|mode| Value::from(mode.as_str())),
            // === time ===
            (2, "time") if &path[1] == "now" => {
                // Millisecond ISO 8601 UTC with a Z, live and seeded: the
                // one rendering both hosts pin (spec 04, spec 12), so a
                // block reads the same shape here and in the browser host.
                let now = match self.sources.now_unix_ns() {
                    Some(ns) => chrono::DateTime::from_timestamp_nanos(ns),
                    None => chrono::Utc::now(),
                };
                Some(Value::String(
                    now.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
                ))
            }
            (2, "time") if &path[1] == "now_unix_ns" => {
                Some(Value::Integer(match self.sources.now_unix_ns() {
                    Some(ns) => ns,
                    None => chrono::Utc::now().timestamp_nanos_opt().unwrap_or(i64::MAX),
                }))
            }
            (2, "time") if &path[1] == "monotonic" => {
                Some(Value::Integer(match self.sources.monotonic_ns() {
                    Some(ns) => ns,
                    None => self.cell.monotonic_nanos(),
                }))
            }
            (2, "time") if &path[1] == "zone" => Some(Value::from("UTC")),
            (3, "time") if &path[1] == "after" => {
                let ms = decimal_argument(&path[2], "time/after: bad duration")?
                    .filter(|ms| *ms <= crate::determinism::MAX_AFTER_MS)
                    .ok_or_else(crate::determinism::after_too_long)?;
                // Simulation semantics under the virtual clock: the wait
                // completes at once, having advanced virtual time.
                if self.sources.advance_after(ms) {
                    return Ok(Some(Record::parsed(Value::Integer(ms as i64))));
                }
                let sleep = tokio::time::sleep(std::time::Duration::from_millis(ms));
                tokio::pin!(sleep);
                tokio::select! {
                    _ = &mut sleep => Some(Value::Integer(ms as i64)),
                    _ = self.cell.cancel.cancelled() => {
                        return Err(Error::cancelled("sleep interrupted by shutdown"));
                    }
                }
            }
            // === random ===
            // Live entropy is the OS CSPRNG; seeded entropy is the
            // pinned splitmix64 stream (spec 12). Either way a uuid is
            // sixteen entropy bytes with the v4 version/variant bits set.
            (2, "random") if &path[1] == "uuid" => {
                let bytes: [u8; 16] = self.sources.bytes(16).try_into().expect("16 bytes");
                Some(Value::String(
                    uuid::Builder::from_random_bytes(bytes)
                        .into_uuid()
                        .to_string(),
                ))
            }
            (2, "random") if &path[1] == "int" => {
                let bytes: [u8; 8] = self.sources.bytes(8).try_into().expect("8 bytes");
                Some(Value::Integer(i64::from_le_bytes(bytes)))
            }
            (3, "random") if &path[1] == "bytes" => {
                // A count of any size that is not a number is malformed;
                // a number past the limit — however many digits — is the
                // limit (the browser host answers the same).
                let n = decimal_argument(&path[2], "random/bytes: bad byte count")?
                    .filter(|n| *n <= 1 << 20)
                    .ok_or_else(|| Error::resource_limit("random/bytes limited to 1MiB"))?;
                Some(Value::Bytes(self.sources.bytes(n as usize)))
            }
            _ => None,
        };
        Ok(value.map(Record::parsed))
    }

    /// Serve a write. Proc writes may await; everything else is immediate.
    pub async fn write(&self, path: &Path, value: Value) -> Result<Path, Error> {
        // Process control.
        if !path.is_empty() && &path[0] == "proc" {
            let Some(proc) = &self.proc else {
                return Err(Error::permission_denied(
                    "spawn capability not granted to this block",
                ));
            };
            let rel = path.slice(1, path.len());
            let result = proc
                .clone()
                .write_detached(&rel, Record::parsed(value))
                .await?;
            return Ok(path!("proc").join(&result));
        }
        let components: Vec<&str> = path.iter().collect();
        match components.as_slice() {
            ["server", "responses", token] => {
                let token: u64 = token
                    .parse()
                    .map_err(|_| Error::invalid_argument("bad response token"))?;
                self.cell.respond(token, value);
                Ok(path.clone())
            }
            ["self", "interface"] => {
                self.cell.set_interface(value);
                Ok(path.clone())
            }
            ["shutdown", "complete"] => {
                let code = match &value {
                    Value::Map(map) => match map.get("code") {
                        Some(Value::Integer(code)) => *code,
                        _ => 0,
                    },
                    Value::Integer(code) => *code,
                    _ => 0,
                };
                self.cell.mark_shutdown_complete(code);
                Ok(path.clone())
            }
            ["stdio", "stdout"] => {
                self.stdio.write_out(&Self::value_to_text(&value));
                Ok(path.clone())
            }
            ["stdio", "stderr"] => {
                self.stdio.write_err(&Self::value_to_text(&value));
                Ok(path.clone())
            }
            ["timers"] => {
                // A wall-clock timer delivers from a tokio task no turn
                // governs — arrival order would be the host's, not the
                // seed's. Refused loudly rather than quietly racy, as a
                // `Conflict`: the request is well formed, but does not fit
                // the runtime's current (simulated) mode.
                if self.cell.simulated() {
                    return Err(Error::conflict(
                        "iso timers: mailbox timers are not supported under \
                         deterministic simulation: their delivery order would \
                         be wall-clock, not seeded",
                    ));
                }
                let Value::Map(ref map) = value else {
                    return Err(Error::invalid_argument("timers: expected {ms, tag}"));
                };
                let ms = match map.get("ms") {
                    Some(Value::Integer(ms)) if *ms >= 0 => *ms as u64,
                    Some(Value::Unsigned(ms)) => *ms,
                    _ => return Err(Error::invalid_argument("timers: missing ms")),
                };
                let tag = map.get("tag").cloned().unwrap_or(Value::Null);
                let charge = self.cell.reserve_event(&tag)?;
                let id = self.next_timer.fetch_add(1, Ordering::SeqCst);
                let cell = self.cell.clone();
                let task = self.handle.spawn(async move {
                    tokio::select! {
                        _ = tokio::time::sleep(std::time::Duration::from_millis(ms)) => {
                            let _ = cell.deliver_event(BlockEvent::Timer { tag }, charge);
                        }
                        _ = cell.cancel.cancelled() => {}
                    }
                });
                let mut timers = self.timers.lock().unwrap_or_else(|e| e.into_inner());
                timers.retain(|_, task| !task.is_finished());
                timers.insert(id, task);
                Ok(path!("timers").join(&Path::from_components(vec![id.to_string()])))
            }
            ["timers", id] => {
                // Null-write cancels a pending timer (idempotent).
                if !value.is_null() {
                    return Err(Error::invalid_argument("timers accept only Null (cancel)"));
                }
                // Only the canonical spelling names a timer: `timers/01`
                // is no timer, so it cancels nothing.
                if let Some(id) = structfs_core_store::PathComponent::id_of(id) {
                    if let Some(task) = self
                        .timers
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id)
                    {
                        task.abort();
                    }
                }
                Ok(path.clone())
            }
            ["log", level @ ("debug" | "info" | "warn" | "error")] => {
                self.log.log(&self.cell.name, level, &value);
                Ok(path.clone())
            }
            _ => Err(Error::permission_denied(format!(
                "iso path is not writable: iso/{}",
                path
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::FailurePolicy;
    use crate::stdio::{NullStdio, ScriptedStdio};
    use structfs_core_store::path;

    fn surface_with(
        stdio: Arc<dyn Stdio>,
        env: BTreeMap<String, String>,
        args: Vec<String>,
    ) -> (Arc<BlockCell>, IsoSurface) {
        let cell = Arc::new(BlockCell::new("test", FailurePolicy::FailFast));
        let iso = IsoSurface::new(IsoConfig {
            cell: cell.clone(),
            log: Arc::new(StderrLog),
            stdio,
            env: Arc::new(env),
            args: Arc::new(args),
            proc: None,
            handle: tokio::runtime::Handle::current(),
            sources: crate::determinism::Determinism::Live.sources_for("test"),
            capabilities: vec!["services/kv".to_string()],
            calls: crate::CallBudget::shared(Default::default()),
            execution: None,
        });
        (cell, iso)
    }

    #[tokio::test]
    async fn meta_describes_every_served_path() {
        let (_cell, iso) = surface();
        let Some(Value::Map(meta)) = read_value(&iso, &path!("meta")).await else {
            panic!("meta is a map");
        };
        for described in [
            "capabilities",
            "execution/budget",
            "server/cancelled/{token}",
            "self/last_error",
        ] {
            assert!(meta.contains_key(described), "{described}");
        }
        assert_eq!(
            read_value(&iso, &path!("capabilities")).await,
            Some(Value::Array(vec![Value::from("services/kv")]))
        );
        let Some(Value::Map(budget)) = read_value(&iso, &path!("execution/budget")).await else {
            panic!("budget is a map");
        };
        assert_eq!(budget.get("scope"), Some(&Value::from("instance")));
        // Every top-level section the directory advertises reads as a
        // listing — never absent, never parked (read consistency).
        let Some(Value::Map(sections)) = read_value(&iso, &path!("")).await else {
            panic!("directory");
        };
        for section in sections.keys() {
            let at = Path::parse(section).unwrap();
            let read = tokio::time::timeout(std::time::Duration::from_secs(1), iso.read(&at))
                .await
                .unwrap_or_else(|_| panic!("{section} parked"))
                .unwrap();
            let value = read
                .unwrap_or_else(|| panic!("{section} is advertised but absent"))
                .as_value()
                .cloned()
                .unwrap();
            assert!(
                matches!(value, Value::Map(_) | Value::Array(_)),
                "{section}: {value:?}"
            );
        }
        // Listings that hold values read back the same beneath them.
        iso.write(&path!("self/interface"), Value::from("iface"))
            .await
            .unwrap();
        for listing in ["self", "shutdown"] {
            let Some(Value::Map(children)) = read_value(&iso, &Path::parse(listing).unwrap()).await
            else {
                panic!("{listing} is a map");
            };
            assert!(!children.is_empty(), "{listing}");
            for (child, value) in children {
                let at = Path::parse(&format!("{listing}/{child}")).unwrap();
                assert_eq!(read_value(&iso, &at).await, Some(value), "{at}");
            }
        }
    }

    /// Every bit position of `samples` takes both values: live entropy
    /// is uniform, with no fixed version or variant bits.
    fn every_bit_varies(samples: &[Vec<u8>]) {
        let width = samples[0].len();
        for byte in 0..width {
            for bit in 0..8 {
                let ones = samples
                    .iter()
                    .filter(|sample| sample[byte] & (1 << bit) != 0)
                    .count();
                assert!(
                    ones > 0 && ones < samples.len(),
                    "bit {bit} of byte {byte} is fixed across {} samples",
                    samples.len()
                );
            }
        }
    }

    #[tokio::test]
    async fn live_entropy_has_no_fixed_bits() {
        let (_cell, iso) = surface();
        let mut ints = Vec::new();
        let mut blocks = Vec::new();
        for _ in 0..256 {
            match read_value(&iso, &path!("random/int")).await {
                Some(Value::Integer(n)) => ints.push(n.to_le_bytes().to_vec()),
                other => panic!("random/int: {other:?}"),
            }
            match read_value(&iso, &path!("random/bytes/32")).await {
                Some(Value::Bytes(bytes)) => blocks.push(bytes),
                other => panic!("random/bytes: {other:?}"),
            }
        }
        every_bit_varies(&ints);
        every_bit_varies(&blocks);
        // The full signed range: both signs, and magnitudes past 2^53.
        let ints: Vec<i64> = ints
            .iter()
            .map(|b| i64::from_le_bytes(b[..].try_into().unwrap()))
            .collect();
        assert!(ints.iter().any(|n| *n < 0) && ints.iter().any(|n| *n > 0));
        assert!(ints.iter().any(|n| n.unsigned_abs() > 1 << 53));
        // Live uuids are still v4-shaped.
        let Some(Value::String(uuid)) = read_value(&iso, &path!("random/uuid")).await else {
            panic!("uuid");
        };
        assert_eq!(uuid.as_bytes()[14], b'4', "{uuid}");
    }

    #[tokio::test]
    async fn time_now_is_millisecond_iso_8601_live() {
        let (_cell, iso) = surface();
        let Some(Value::String(now)) = read_value(&iso, &path!("time/now")).await else {
            panic!("time/now");
        };
        // YYYY-MM-DDTHH:MM:SS.mmmZ — the browser host's toISOString shape.
        assert_eq!(now.len(), 24, "{now}");
        assert!(now.ends_with('Z') && now.as_bytes()[19] == b'.', "{now}");
    }

    /// The shared parity fixture: the browser host recorded the operation
    /// list in `iso-parity-ops.json` against its seeded `/iso` surface,
    /// each write's payload decoded from its JSON text by the host's own
    /// guest-boundary decoder (`"x"` when none is given); this surface,
    /// behind this host's decoder, must answer every line byte-for-byte
    /// the same, in spec 12's canonical interchange form.
    #[tokio::test]
    async fn the_iso_parity_fixture_matches_this_surface() {
        use crate::transcript::{digest, error_to_transcript, TranscriptAnswer, TranscriptEntry};
        use structfs_core_store::Codec as _;
        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let expected = std::fs::read_to_string(fixtures.join("iso-parity.jsonl")).unwrap();
        let ops: Vec<serde_json::Value> = serde_json::from_str(
            &std::fs::read_to_string(fixtures.join("iso-parity-ops.json")).unwrap(),
        )
        .unwrap();
        let cell = Arc::new(BlockCell::keyed(
            "probe",
            FailurePolicy::FailFast,
            "parity/probe",
        ));
        // As the browser's surface reports itself: a running block.
        assert!(cell.try_begin_start());
        cell.mark_running();
        let iso = IsoSurface::new(IsoConfig {
            cell,
            log: Arc::new(StderrLog),
            stdio: Arc::new(NullStdio),
            env: Arc::new(BTreeMap::new()),
            args: Arc::new(Vec::new()),
            proc: None,
            handle: tokio::runtime::Handle::current(),
            sources: crate::determinism::Determinism::Seeded { seed: 42 }
                .sources_for("parity/probe"),
            capabilities: Vec::new(),
            calls: crate::CallBudget::shared(Default::default()),
            execution: None,
        });
        let mut rendered = Vec::new();
        for op in &ops {
            let at = Path::parse(op["path"].as_str().unwrap()).unwrap();
            let rel = at.strip_prefix(&path!("iso")).expect("an iso path");
            let (answer, wrote) = match op["op"].as_str().unwrap() {
                "read" => (
                    match iso.read(&rel).await {
                        Ok(Some(record)) => TranscriptAnswer::Found(record),
                        Ok(None) => TranscriptAnswer::Absent,
                        Err(error) => TranscriptAnswer::Failed(error_to_transcript(&error)),
                    },
                    None,
                ),
                _ => {
                    // The guest boundary's decode (core_wasm's write
                    // import): JSON text to a Value, or a codec refusal.
                    let text = op["data"].as_str().unwrap_or("\"x\"").to_string();
                    match structfs_serde_store::MultiCodec::standard().decode(
                        &bytes::Bytes::from(text),
                        &structfs_core_store::Format::JSON,
                    ) {
                        Err(error) => (TranscriptAnswer::Failed(error_to_transcript(&error)), None),
                        Ok(data) => {
                            let wrote = digest(&Record::parsed(data.clone()));
                            (
                                match iso.write(&rel, data).await {
                                    Ok(result) => {
                                        TranscriptAnswer::Wrote(path!("iso").join(&result))
                                    }
                                    Err(error) => {
                                        TranscriptAnswer::Failed(error_to_transcript(&error))
                                    }
                                },
                                wrote,
                            )
                        }
                    }
                }
            };
            let entry = TranscriptEntry {
                op: op["op"].as_str().unwrap().to_string(),
                path: at,
                answer,
                wrote,
            };
            rendered.push(
                serde_json::to_string(&structfs_serde_store::to_value(&entry).unwrap()).unwrap(),
            );
        }
        let rendered = format!("{}\n", rendered.join("\n"));
        for (ours, theirs) in rendered.lines().zip(expected.lines()) {
            assert_eq!(ours, theirs);
        }
        assert_eq!(rendered, expected);
        assert!(ops.len() >= 40, "the fixture covers the whole surface");
    }

    #[tokio::test]
    async fn timers_are_cancelled_when_the_surface_is_dropped() {
        let (cell, iso) = surface();
        iso.write(
            &path!("timers"),
            Value::Map(BTreeMap::from([("ms".to_string(), Value::Integer(60_000))])),
        )
        .await
        .unwrap();
        assert_eq!(cell.events.usage().calls, 1);
        drop(iso);
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while cell.events.usage().calls != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the timer's reservation was refunded");
    }

    fn surface() -> (Arc<BlockCell>, IsoSurface) {
        surface_with(Arc::new(NullStdio), BTreeMap::new(), Vec::new())
    }

    async fn read_value(iso: &IsoSurface, path: &Path) -> Option<Value> {
        iso.read(path)
            .await
            .unwrap()
            .map(|r| r.as_value().unwrap().clone())
    }

    /// Under simulation a wall-clock timer is refused as a `Conflict` with
    /// the runtime's mode, not as a stringly store error.
    #[tokio::test]
    async fn simulated_timers_are_refused_as_conflict() {
        let mut cell = BlockCell::new("test", FailurePolicy::FailFast);
        cell.attach_simulation("test", crate::turnstile::Turnstile::new(7));
        let cell = Arc::new(cell);
        let iso = IsoSurface::new(IsoConfig {
            cell: cell.clone(),
            log: Arc::new(StderrLog),
            stdio: Arc::new(NullStdio),
            env: Arc::new(BTreeMap::new()),
            args: Arc::new(Vec::new()),
            proc: None,
            handle: tokio::runtime::Handle::current(),
            sources: crate::determinism::Determinism::Live.sources_for("test"),
            capabilities: Vec::new(),
            calls: crate::CallBudget::shared(Default::default()),
            execution: None,
        });
        let value = Value::Map(BTreeMap::from([("ms".into(), Value::Integer(1))]));
        let err = iso.write(&path!("timers"), value).await.unwrap_err();
        assert!(matches!(err, Error::Conflict { .. }), "{err}");
    }

    /// A timer is addressed only by its canonical id: `timers/01` is no
    /// timer, so writing Null there leaves timer 1 pending.
    #[tokio::test]
    async fn only_the_canonical_timer_id_cancels() {
        let (cell, iso) = surface();
        let value = Value::Map(BTreeMap::from([
            ("ms".into(), Value::Integer(60000)),
            ("tag".into(), Value::from("tick")),
        ]));
        let timer = iso.write(&path!("timers"), value).await.unwrap();
        let id = timer[1].to_string();
        let padded = path!("timers").join(&Path::from_components(vec![format!("0{id}")]));
        iso.write(&padded, Value::Null).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(cell.events.usage().calls, 1, "a padded id cancelled");
        iso.write(&timer, Value::Null).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while cell.events.usage().calls != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn timers_reserve_capacity_and_cancel_refunds_it() {
        let (cell, iso) = surface();
        cell.events.set_limits(
            crate::CallLimits::default()
                .with_calls(1)
                .with_calls_per_block(1),
        );
        let value = Value::Map(BTreeMap::from([
            ("ms".into(), Value::Integer(60000)),
            ("tag".into(), Value::from("tick")),
        ]));
        let timer = iso.write(&path!("timers"), value.clone()).await.unwrap();
        assert_eq!(cell.events.usage().calls, 1);
        assert!(iso.write(&path!("timers"), value).await.is_err());
        assert!(cell.deliver_signal("full", Value::Null).is_err());
        iso.write(&timer, Value::Null).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while cell.events.usage().calls != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        cell.deliver_signal("fits", Value::Null).unwrap();
        assert_eq!(cell.events.usage().calls, 1);
        assert_eq!(cell.pending_events().len(), 1);
        assert_eq!(cell.events.usage().calls, 0);
        cell.deliver_signal("cleanup", Value::Null).unwrap();
        cell.set_state(crate::BlockState::Stopped);
        assert_eq!(cell.events.usage().calls, 0);
        assert!(cell.deliver_signal("late", Value::Null).is_err());
    }

    #[tokio::test]
    async fn identity_paths() {
        let (cell, iso) = surface();
        assert_eq!(
            read_value(&iso, &path!("self/id")).await,
            Some(Value::from(cell.id.as_str()))
        );
        assert_eq!(
            read_value(&iso, &path!("self/state")).await,
            Some(Value::from("created"))
        );
    }

    #[tokio::test]
    async fn env_and_args() {
        let (_cell, iso) = surface_with(
            Arc::new(NullStdio),
            BTreeMap::from([("HOME".to_string(), "/blocks".to_string())]),
            vec!["prog".to_string(), "--flag".to_string()],
        );
        assert_eq!(
            read_value(&iso, &path!("env/HOME")).await,
            Some(Value::from("/blocks"))
        );
        assert_eq!(read_value(&iso, &path!("env/MISSING")).await, None);
        assert!(matches!(
            read_value(&iso, &path!("env")).await,
            Some(Value::Map(m)) if m.len() == 1
        ));
        assert_eq!(
            read_value(&iso, &path!("self/args")).await,
            Some(Value::Array(vec![
                Value::from("prog"),
                Value::from("--flag")
            ]))
        );
    }

    #[tokio::test]
    async fn stdio_round_trip() {
        let scripted = ScriptedStdio::with_input(["first line", "second"]);
        let (_cell, iso) = surface_with(Arc::new(scripted.clone()), BTreeMap::new(), Vec::new());

        assert_eq!(
            read_value(&iso, &path!("stdio/stdin")).await,
            Some(Value::from("first line"))
        );
        iso.write(&path!("stdio/stdout"), Value::from("out!"))
            .await
            .unwrap();
        iso.write(&path!("stdio/stderr"), Value::from("err!"))
            .await
            .unwrap();
        assert_eq!(scripted.output(), "out!err!");

        assert_eq!(
            read_value(&iso, &path!("stdio/stdin")).await,
            Some(Value::from("second"))
        );
        // EOF
        assert_eq!(read_value(&iso, &path!("stdio/stdin")).await, None);
    }

    #[tokio::test]
    async fn time_paths() {
        let (_cell, iso) = surface();
        let now = read_value(&iso, &path!("time/now")).await.unwrap();
        assert!(matches!(now, Value::String(s) if s.contains('T')));

        let ns = read_value(&iso, &path!("time/now_unix_ns")).await.unwrap();
        assert!(matches!(ns, Value::Integer(n) if n > 1_600_000_000_000_000_000));

        // A short sleep resolves.
        let slept = read_value(&iso, &path!("time/after/5")).await.unwrap();
        assert_eq!(slept, Value::Integer(5));
    }

    #[tokio::test]
    async fn sleep_is_cancelled_by_shutdown() {
        let (cell, iso) = surface();
        let iso = Arc::new(iso);
        let sleeper = {
            let iso = iso.clone();
            tokio::spawn(async move { iso.read(&path!("time/after/60000")).await })
        };
        tokio::task::yield_now().await;
        cell.cancel.cancel();
        let err = sleeper.await.unwrap().unwrap_err();
        assert!(err.is_cancelled());
    }

    /// A stdin that blocks until released: the parked read must still
    /// answer an immediate shutdown.
    struct BlockedStdin(std::sync::Mutex<std::sync::mpsc::Receiver<()>>);
    impl Stdio for BlockedStdin {
        fn read_line(&self) -> Option<String> {
            let _ = self.0.lock().unwrap().recv();
            None
        }
        fn write_out(&self, _: &str) {}
        fn write_err(&self, _: &str) {}
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_parked_stdin_read_is_cancelled_by_shutdown() {
        let (release, blocked) = std::sync::mpsc::channel();
        let (cell, iso) = surface_with(
            Arc::new(BlockedStdin(std::sync::Mutex::new(blocked))),
            BTreeMap::new(),
            Vec::new(),
        );
        let iso = Arc::new(iso);
        let reader = {
            let iso = iso.clone();
            tokio::spawn(async move { iso.read(&path!("stdio/stdin")).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        cell.cancel.cancel();
        let err = tokio::time::timeout(std::time::Duration::from_secs(5), reader)
            .await
            .expect("shutdown interrupted the stdin wait")
            .unwrap()
            .unwrap_err();
        assert!(err.is_cancelled(), "{err}");
        // Let the blocking worker finish its (discarded) read.
        release.send(()).unwrap();
    }

    #[tokio::test]
    async fn timers_deliver_to_mailbox() {
        let (cell, iso) = surface();
        let timer_path = iso
            .write(
                &path!("timers"),
                Value::Map(BTreeMap::from([
                    ("ms".to_string(), Value::Integer(5)),
                    ("tag".to_string(), Value::from("flush")),
                ])),
            )
            .await
            .unwrap();
        assert_eq!(&timer_path[0], "timers");

        let event = cell.next_event().await.unwrap().unwrap();
        assert!(matches!(
            event,
            BlockEvent::Timer { ref tag } if *tag == Value::from("flush")
        ));
    }

    #[tokio::test]
    async fn cancelled_timer_never_fires() {
        let (cell, iso) = surface();
        let timer_path = iso
            .write(
                &path!("timers"),
                Value::Map(BTreeMap::from([("ms".to_string(), Value::Integer(50_000))])),
            )
            .await
            .unwrap();
        iso.write(&timer_path, Value::Null).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(cell.pending_events().is_empty());
    }

    #[tokio::test]
    async fn exit_code_via_shutdown_complete() {
        let (cell, iso) = surface();
        iso.write(
            &path!("shutdown/complete"),
            Value::Map(BTreeMap::from([("code".to_string(), Value::Integer(7))])),
        )
        .await
        .unwrap();
        assert!(cell.shutdown_complete());
        assert_eq!(cell.exit_code(), 7);
    }

    #[tokio::test]
    async fn server_request_flow_through_iso() {
        let (cell, iso) = surface();
        let rx = cell.enqueue("read", path!("users/9"), Value::Null);

        let request = read_value(&iso, &path!("server/requests")).await.unwrap();
        let envelope = match crate::protocol::EventEnvelope::from_value(&request).unwrap() {
            crate::protocol::EventEnvelope::Request(envelope) => envelope,
            other => panic!("expected request, got {other:?}"),
        };
        assert_eq!(envelope.path, path!("users/9"));

        let respond_rel = envelope.respond_to.strip_prefix(&path!("iso")).unwrap();
        iso.write(&respond_rel, crate::protocol::ok_value(Value::from(1i64)))
            .await
            .unwrap();
        assert_eq!(
            crate::protocol::decode_read_response(rx.await.unwrap()).unwrap(),
            Some(Value::Integer(1))
        );
    }

    #[tokio::test]
    async fn meta_declares_blocking_paths() {
        let (_cell, iso) = surface();
        let meta = read_value(&iso, &path!("meta")).await.unwrap();
        let map = match meta {
            Value::Map(map) => map,
            _ => panic!("expected meta map"),
        };
        // The gateway lesson: parked reads are declared, so callers can
        // set per-operation deadlines instead of one global timeout.
        for blocking in ["server/requests", "stdio/stdin", "time/after/{ms}"] {
            assert_eq!(
                map.get(blocking)
                    .and_then(|d| d.get(&path!("blocking")))
                    .cloned(),
                Some(Value::Bool(true)),
                "{blocking} must declare blocking"
            );
        }
        assert_eq!(
            map.get("self/id")
                .and_then(|d| d.get(&path!("blocking")))
                .cloned(),
            Some(Value::Bool(false))
        );
        // No spawn grant: no proc descriptors.
        assert!(!map.contains_key("proc"));
    }

    #[tokio::test]
    async fn proc_absent_when_not_granted() {
        let (_cell, iso) = surface();
        assert_eq!(read_value(&iso, &path!("proc")).await, None);
        let err = iso.write(&path!("proc"), Value::map()).await.unwrap_err();
        assert!(matches!(err, Error::PermissionDenied { .. }));
    }

    #[tokio::test]
    async fn unwritable_paths_are_permission_denied() {
        let (_cell, iso) = surface();
        let err = iso
            .write(&path!("time/now"), Value::from("x"))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::PermissionDenied { .. }));
    }

    #[tokio::test]
    async fn shutdown_paths() {
        let (cell, iso) = surface();
        assert_eq!(
            read_value(&iso, &path!("shutdown/requested")).await,
            Some(Value::Bool(false))
        );
        cell.request_shutdown(crate::block::ShutdownMode::Graceful);
        assert_eq!(
            read_value(&iso, &path!("shutdown/requested")).await,
            Some(Value::Bool(true))
        );
        assert_eq!(
            read_value(&iso, &path!("shutdown/mode")).await,
            Some(Value::from("graceful"))
        );
        iso.write(&path!("shutdown/complete"), Value::map())
            .await
            .unwrap();
        assert!(cell.shutdown_complete());
        assert_eq!(cell.exit_code(), 0);
    }
}
