//! The `/iso/` system store
//! ([spec 04](https://github.com/StructFS/structfs/blob/main/isotope/spec/04-system-paths.md)
//! and
//! [spec 09](https://github.com/StructFS/structfs/blob/main/isotope/spec/09-posix-closure.md)).
//!
//! Every block's namespace mounts this surface at `iso/`. It is Isotope's
//! syscall interface: identity, lifecycle, time, randomness, logging,
//! stdio, the console, timers, watches, process control (when granted), and the
//! server-protocol mailbox — all served as reads and writes. A path the
//! surface does not serve — an unknown section (`iso/net/events`), or a
//! path off a fixed-shape section's `meta` templates (`iso/console/stderr`)
//! — is refused at routing (`NoRoute`; an ungranted `proc` is
//! `PermissionDenied`), never answered absent: absent means "nothing yet"
//! on a served path.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use structfs_core_store::{
    path, DetachedReader, DetachedWriter, Error, Path, PathComponent, Record, Value,
};

use crate::block::{BlockCell, BlockEvent, EventOrigin};
use crate::console::{Console, ConsoleOutput, TtyMode, CONSOLE_BUFFER, MAX_CONSOLE_READ};
use crate::meta::{Described, Descriptor, MetaLens};
use crate::spawn::ProcStore;
use crate::stdio::Stdio;
use crate::turn::{IdleExit, Turns, WakeSet, Wakes};

/// Where `iso/log/{level}` writes go.
pub trait LogSink: Send + Sync {
    /// Receive one log write from a block.
    fn log(&self, block: &str, level: &str, message: &Value);
}

/// The text a value written to `stdio/stdout`, `stdio/stderr` or a log
/// level prints: a string as itself, anything else as its canonical JSON
/// (sorted keys, no whitespace; bytes as an array of numbers) — the
/// rendering the browser host's `canonicalText` gives, so both hosts print
/// the same bytes.
pub(crate) fn value_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_else(|_| "null".to_string()),
    }
}

/// Default sink: format to stderr.
pub struct StderrLog;

impl LogSink for StderrLog {
    fn log(&self, block: &str, level: &str, message: &Value) {
        let text = match message {
            Value::Map(map) => match map.get("msg") {
                Some(Value::String(s)) => s.clone(),
                _ => value_text(message),
            },
            other => value_text(other),
        };
        // While a block holds the terminal raw — and stderr is that
        // terminal — nothing returns the carriage, so the line ends `\r\n`
        // itself.
        let end = if crate::console::host_terminal_is_raw()
            && std::io::IsTerminal::is_terminal(&std::io::stderr())
        {
            "\r\n"
        } else {
            "\n"
        };
        // Behind what blocks wrote to stdout before it, never ahead.
        crate::console::host_err(format!("[{level}] {block}: {text}{end}").as_bytes());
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
    /// A turn-driven Block's turn state (spec 16): `iso/turn` is served
    /// only when present.
    pub turns: Option<Arc<Turns>>,
}

/// The per-block `/iso/` surface. Paths are relative to the `iso` mount.
///
/// Registered timers and armed watches belong to the surface: they are
/// cancelled, and their event reservations refunded, when the block's run
/// ends for any reason.
pub struct IsoSurface {
    cell: Arc<BlockCell>,
    log: Arc<dyn LogSink>,
    stdio: Arc<dyn Stdio>,
    /// `iso/console`: the backend's console, or one at EOF with no
    /// terminal when it has none.
    console: Arc<Console>,
    /// Whether the backend has a console: then `stdio/stdin` reads its
    /// lines, and `read iso` lists the section.
    console_attached: bool,
    /// The bounded standard output `console/tx` writes into, when the
    /// backend has one (otherwise `tx` writes straight through, always
    /// with room).
    output: Option<Arc<ConsoleOutput>>,
    /// Whether this block holds the terminal raw: its run's end lets go
    /// (the terminal is cooked again once no block holds it).
    holding: AtomicBool,
    /// Latched once this block, asked to shut down, has read all the
    /// input that was queued: from then on its input is at EOF for good
    /// (`stdio/stdin` null, `console/rx` empty, `console/ready` eof),
    /// whatever arrives later. Per block: the queue itself is shared
    /// with the other blocks granted the console, whose input goes on.
    input_ended: AtomicBool,
    env: Arc<BTreeMap<String, String>>,
    args: Arc<Vec<String>>,
    proc: Option<ProcStore>,
    handle: tokio::runtime::Handle,
    /// Pending timers by id: a timer leaves the table as it posts its
    /// event (both under the table's lock), so a cancel either finds it
    /// pending or withdraws its queued event.
    timers: Arc<Mutex<HashMap<u64, Arm<SimTimer>>>>,
    /// A live timer's span, when it was armed, how long the instance had
    /// stood still then, and its tag: what a checkpoint holds of it (its
    /// remaining span; spec 16, *What a checkpoint holds*).
    timer_spans: Mutex<HashMap<u64, TimerSpan>>,
    next_timer: AtomicU64,
    watches: Arc<Mutex<BTreeMap<u64, ArmedWatch>>>,
    next_watch: AtomicU64,
    /// How watches reach targets outside `iso/`, and read their
    /// descriptors: attached by the block's [`crate::Namespace`] once it
    /// has built its routing. A surface with none (a bare surface in tests)
    /// has nothing wired.
    watch_route: OnceLock<Arc<MetaLens>>,
    sources: crate::determinism::IsoSources,
    capabilities: Vec<String>,
    calls: Arc<crate::CallBudget>,
    execution: Option<crate::ExecutionScope>,
    turns: Option<Arc<Turns>>,
}

impl Drop for IsoSurface {
    fn drop(&mut self) {
        // However the run ended — returned, failed, shut down or panicked
        // (unwinding drops the namespace) — a raw hold it kept is let go.
        if self.holding.load(Ordering::SeqCst) {
            if let Err(error) = self.console.lower() {
                tracing::warn!(block = %self.cell.name, %error, "the terminal was not restored");
            }
        }
        for (_, task) in self
            .timers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
        {
            task.abort();
        }
        for (_, watch) in
            std::mem::take(&mut *self.watches.lock().unwrap_or_else(|e| e.into_inner()))
        {
            watch.task.abort();
        }
    }
}

/// One armed watch: what `iso/watches/{id}` reads as, and what fires it.
/// Aborting it refunds the event reservation it owns.
struct ArmedWatch {
    path: Path,
    tag: Value,
    task: Arm<SimWait>,
}

/// How an armed timer or watch fires: a background task, or — for a
/// turn-driven Block under `Simulation` (spec 16, *Turns Under
/// Determinism*) — the scheduler, at a scheduling point, holding the
/// event's reservation until then.
enum Arm<T> {
    Task(tokio::task::JoinHandle<()>),
    Simulated {
        what: T,
        charge: crate::admission::CallCharge,
    },
}

impl<T> Arm<T> {
    /// Whether it has fired (a simulated arm leaves its table as it fires).
    fn is_finished(&self) -> bool {
        match self {
            Arm::Task(task) => task.is_finished(),
            Arm::Simulated { .. } => false,
        }
    }

    /// Cancel it: a task is aborted; a simulated arm's reservation is
    /// refunded as it is dropped.
    fn abort(&self) {
        if let Arm::Task(task) = self {
            task.abort();
        }
    }
}

/// What a simulated wait is ready on: a virtual instant on the Block's
/// `iso/time/monotonic` scale (`iso/time/after/{ms}`), or a target whose
/// wait is polled at each evaluation.
#[derive(Clone)]
enum SimWait {
    At(i64),
    Poll(Arc<PollWait>),
}

type BoxedWait = std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), Error>> + Send>>;

/// A simulated wait on a target: one wait, kept from the first evaluation
/// that polls it until it completes, polled only at scheduling points with
/// a waker that asks the scheduler for one. Readiness is sampled only
/// there; the waker is how live input (the console, a host socket) revives
/// a quiet schedule.
struct PollWait {
    target: WatchTarget,
    at: Path,
    execution: Option<crate::ExecutionScope>,
    wait: Mutex<Option<BoxedWait>>,
}

impl PollWait {
    fn new(target: WatchTarget, at: Path, execution: Option<crate::ExecutionScope>) -> Arc<Self> {
        Arc::new(Self {
            target,
            at,
            execution,
            wait: Mutex::new(None),
        })
    }

    /// Poll the wait once with `waker`: its outcome once it completes
    /// (after which a later poll starts a new wait), `None` while pending.
    /// The wait is taken out of its slot while it is polled, so no lock is
    /// held across the store's poll (the `IdleWakes` contract). Polls are
    /// serialized by the scheduler's decisions, the only callers; were two
    /// to overlap, the second would find the slot empty and start a second
    /// read, and the slot would keep whichever was put back last.
    fn poll(&self, waker: &std::task::Waker) -> Option<Result<(), Error>> {
        let taken = self.wait.lock().unwrap_or_else(|e| e.into_inner()).take();
        let mut wait = taken.unwrap_or_else(|| {
            // Unconstrained: a scheduling decision may run inside a task
            // whose cooperative budget is spent, and a budget-exhausted
            // poll wakes its waker at once, which would ask for decisions
            // without end.
            Box::pin(tokio::task::unconstrained(wait_for(
                self.target.clone(),
                self.at.clone(),
                self.execution.clone(),
            )))
        });
        match wait
            .as_mut()
            .poll(&mut std::task::Context::from_waker(waker))
        {
            std::task::Poll::Ready(outcome) => Some(outcome),
            std::task::Poll::Pending => {
                *self.wait.lock().unwrap_or_else(|e| e.into_inner()) = Some(wait);
                None
            }
        }
    }
}

/// A live `iso/timers` timer, as a checkpoint reads it.
struct TimerSpan {
    ms: u64,
    armed: std::time::Instant,
    /// How long the instance had stood still when it was armed.
    stood: std::time::Duration,
    tag: Value,
}

/// A simulated `iso/timers` timer: its virtual instant and its tag.
struct SimTimer {
    at: i64,
    tag: Value,
}

impl ArmedWatch {
    fn to_value(&self) -> Value {
        Value::Map(BTreeMap::from([
            ("path".to_string(), Value::String(self.path.to_string())),
            ("tag".to_string(), self.tag.clone()),
        ]))
    }
}

/// What a watch waits on.
#[derive(Clone)]
enum WatchTarget {
    /// `iso/time/after/{ms}`: a wall-clock wait, exactly an `iso/timers`
    /// timer.
    After(u64),
    /// A parking read beneath `iso/proc` (a child's `wait`), read through
    /// the granted process store at the path beneath it.
    Proc(ProcStore, Path),
    /// A path outside `iso/`, read through the namespace.
    Routed(structfs_service::Client),
    /// `iso/console/ready`: input (or EOF) to take.
    ConsoleReady(Arc<Console>),
    /// `iso/console/tty/size/changed/{rev}`: a size past revision `rev`.
    Resized(Arc<Console>, u64),
    /// `iso/console/tx/ready`: room in standard output (`None`: an output
    /// that is never full).
    OutputRoom(Option<Arc<ConsoleOutput>>),
}

/// The longest message a failed watch's event carries, in bytes; a
/// provider's longer message is truncated (at a character boundary) so
/// the event fits the reservation taken when the watch was armed.
const MAX_WATCH_ERROR_MESSAGE: usize = 256;
/// The longest error `type` label a reservation covers (the taxonomy's
/// labels are far shorter).
const MAX_WATCH_ERROR_TYPE: usize = 32;

/// The spec 07 error map for `error` as a failed watch reports it,
/// bounded: `{type, message, retryable}` only, the message at most
/// [`MAX_WATCH_ERROR_MESSAGE`] bytes — so it never outgrows
/// [`error_envelope_bound`], which the watch's reservation covers.
fn error_map(error: &Error) -> Value {
    let Value::Map(mut map) = crate::protocol::error_to_response(error) else {
        return Value::Null;
    };
    let Some(Value::Map(mut fields)) = map.remove("error") else {
        return Value::Null;
    };
    let mut bounded = BTreeMap::new();
    for key in ["type", "retryable"] {
        if let Some(value) = fields.remove(key) {
            bounded.insert(key.to_string(), value);
        }
    }
    if let Some(Value::String(mut message)) = fields.remove("message") {
        if message.len() > MAX_WATCH_ERROR_MESSAGE {
            let mut end = MAX_WATCH_ERROR_MESSAGE;
            while !message.is_char_boundary(end) {
                end -= 1;
            }
            message.truncate(end);
        }
        bounded.insert("message".to_string(), Value::String(message));
    }
    Value::Map(bounded)
}

/// The largest error map [`error_map`] makes: what a watch reserves for.
fn error_envelope_bound() -> Value {
    Value::Map(BTreeMap::from([
        (
            "type".to_string(),
            Value::String("x".repeat(MAX_WATCH_ERROR_TYPE)),
        ),
        (
            "message".to_string(),
            Value::String("x".repeat(MAX_WATCH_ERROR_MESSAGE)),
        ),
        ("retryable".to_string(), Value::Bool(false)),
    ]))
}

/// Wait until `target` is ready. Its answer is discarded: the event says
/// only that the path is ready (or why the wait failed).
/// One wake-set watch's wait in an idle Block's wall-time wait.
type IdleWait = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

async fn wait_for(
    target: WatchTarget,
    at: Path,
    execution: Option<crate::ExecutionScope>,
) -> Result<(), Error> {
    match target {
        WatchTarget::After(ms) => {
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            Ok(())
        }
        WatchTarget::Proc(mut proc, rel) => {
            // In the instance execution scope, as a direct read would be.
            let read = proc.read_detached(&rel);
            match match &execution {
                Some(scope) => scope.run(read).await,
                None => read.await,
            }? {
                Some(_) => Ok(()),
                None => Err(Error::not_found(at)),
            }
        }
        WatchTarget::Routed(client) => {
            // As the namespace runs a direct read: under the instance
            // execution scope, whose deadline fails it.
            let read = client.read(&at);
            // An absent target (an unknown or released handle) is no
            // readiness: the watch fails `not_found`.
            match match &execution {
                Some(scope) => scope.run(read).await,
                None => read.await,
            }? {
                Some(_) => Ok(()),
                None => Err(Error::not_found(at)),
            }
        }
        WatchTarget::ConsoleReady(console) => {
            console.ready().await;
            Ok(())
        }
        WatchTarget::Resized(console, rev) => console.size_changed(rev).await.map(|_| ()),
        WatchTarget::OutputRoom(output) => {
            if let Some(output) = output {
                output.ready().await;
            }
            Ok(())
        }
    }
}

/// A watch's whole life: wait, then — unless it was cancelled first —
/// leave the table and post its one event on the reservation taken when
/// it was armed.
async fn run_watch(
    id: u64,
    wait: impl std::future::Future<Output = Result<(), Error>>,
    path: Path,
    tag: Value,
    watches: Arc<Mutex<BTreeMap<u64, ArmedWatch>>>,
    cell: Arc<BlockCell>,
    charge: crate::admission::CallCharge,
) {
    let outcome = tokio::select! {
        outcome = wait => Some(outcome),
        // Immediate shutdown: the watch ends unfired.
        _ = cell.cancel.cancelled() => None,
    };
    // Disarmed while the instance is held (spec 16): the event is posted
    // once the last hold is released.
    if outcome.is_some() && cell.wait_released().await.is_err() {
        return;
    }
    // One-shot: the id leaves the table as the event is posted, both
    // under the table's lock (or before the reservation is refunded,
    // unfired). A cancel that removed it first wins, and nothing is
    // delivered; one that comes after withdraws the queued event.
    let mut table = watches.lock().unwrap_or_else(|e| e.into_inner());
    let armed = table.remove(&id).is_some();
    let Some(outcome) = outcome.filter(|_| armed) else {
        return;
    };
    let error = outcome.err().map(|error| error_map(&error));
    // Fails only when the block has stopped, and then nobody is reading.
    let _ = cell.deliver_event_from(
        BlockEvent::Ready { tag, path, error },
        charge,
        Some(EventOrigin::Watch(id)),
    );
    drop(table);
}

const SECTIONS: [(&str, &str); 13] = [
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
    (
        "watches",
        "Mailbox watches: write {path, tag}; one ready event when path is ready",
    ),
    (
        "meta",
        "Path descriptors: readable/writable/blocking/consuming",
    ),
];

/// The sections whose children are named by data — environment
/// variables, armed timer and watch ids, the granted `proc` handle store —
/// so a name they do not hold reads absent. Every other section has a
/// fixed shape its `meta` templates spell, and a path off it is refused.
const OPEN_SECTIONS: [&str; 4] = ["env", "timers", "watches", "proc"];

/// Readable lenses beneath a fixed node that `meta` describes only as the
/// node: the fields of `console/tty` and of its `size` (absent with no
/// terminal).
const LENSES: [&str; 6] = [
    "console/tty/tty",
    "console/tty/rows",
    "console/tty/cols",
    "console/tty/size/rows",
    "console/tty/size/cols",
    "console/tty/size/rev",
];

/// What `iso/timers` lists for a pending timer, and `timers/{id}` reads.
const ARMED_TIMER: &str = "armed: write Null to cancel";

/// The templates whose value is a container that reads take nothing from
/// and never park: lens nodes. A path beneath one is served — the node is
/// built, then the rest of the path is `Value::get` in it — so each key
/// or index the node holds reads back beneath it (read consistency), and
/// one it does not hold reads absent. (A container a read takes from or
/// parks on, such as `server/requests/pending`, is not a lens.)
const CONTAINERS: [&str; 5] = [
    "self/args",
    "self/interface",
    "capabilities",
    "execution/budget",
    "meta",
];

/// The lens node `rel` lies strictly beneath, as its component count.
fn container_of(rel: &Path) -> Option<usize> {
    let parts: Vec<&str> = rel.iter().collect();
    CONTAINERS.iter().find_map(|template| {
        let spelled: Vec<&str> = template.split('/').collect();
        (parts.len() > spelled.len() && parts[..spelled.len()] == spelled[..])
            .then_some(spelled.len())
    })
}

/// One meta descriptor: `{readable, writable, blocking, consuming}`.
/// `consuming` means a read takes something away — a later read cannot
/// see what this one returned (the mailbox, stdin). A path that is
/// `blocking` and not `consuming` is what a watch can wait on.
fn descriptor(readable: bool, writable: bool, blocking: bool, consuming: bool) -> Value {
    Value::Map(BTreeMap::from([
        ("readable".to_string(), Value::Bool(readable)),
        ("writable".to_string(), Value::Bool(writable)),
        ("blocking".to_string(), Value::Bool(blocking)),
        ("consuming".to_string(), Value::Bool(consuming)),
    ]))
}

/// A watch on `path` is refused, for `reason`: its descriptor does not say
/// a watch can wait on it without consuming it, or there is none.
fn not_watchable(path: &Path, reason: &str) -> Error {
    Error::invalid_argument(format!("watches: {path} is not watchable: {reason}"))
}

/// Why a watch on a path with `descriptor` is refused, if it is.
fn watchability(path: &Path, described: Described) -> Result<(), Error> {
    let descriptor = match described {
        Described::Found {
            descriptor,
            pinned: true,
        } => descriptor,
        // An arm whose descriptor cannot be pinned could not be re-armed
        // by a seek (which judges by pins): refused up front, so a
        // recording and its seek agree.
        Described::Found { pinned: false, .. } => {
            return Err(Error::resource_limit(format!(
                "watches: {path}: its mount already pins {} descriptors",
                crate::meta::MAX_TEMPLATES
            )))
        }
        Described::Unrouted => {
            return Err(Error::permission_denied(format!(
                "path is not wired into this namespace: {path}"
            )))
        }
        Described::NoLens => return Err(not_watchable(path, "the mount declares no meta lens")),
        Described::Undescribed => return Err(not_watchable(path, "the target declares no meta")),
    };
    match descriptor.unwatchable() {
        Some(reason) => Err(not_watchable(path, reason)),
        None => Ok(()),
    }
}

/// An `iso/` descriptor (or none) as a lookup's outcome.
fn described(descriptor: Option<Descriptor>) -> Described {
    match descriptor {
        Some(descriptor) => Described::Found {
            descriptor,
            pinned: true,
        },
        None => Described::Undescribed,
    }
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

/// `console/rx/{max}`'s size: a canonical decimal in
/// `1..=MAX_CONSOLE_READ`, `InvalidArgument` otherwise (`01`, `0`, too big,
/// not a number) — malformed whatever the console holds.
fn console_read_size(component: &str) -> Result<usize, Error> {
    PathComponent::id_of(component)
        .filter(|max| (1..=MAX_CONSOLE_READ as u64).contains(max))
        .map(|max| max as usize)
        .ok_or_else(|| {
            Error::invalid_argument(format!(
                "console/rx: read size '{component}' is not a decimal in 1..={MAX_CONSOLE_READ}"
            ))
        })
}

/// The path the components `parts` spell.
fn beneath(parts: &[&str]) -> Path {
    Path::from_components(parts.iter().map(|part| part.to_string()).collect())
}

/// `console/tty/size/changed/{rev}`'s revision: a canonical decimal.
fn size_revision(component: &str) -> Result<u64, Error> {
    PathComponent::id_of(component).ok_or_else(|| {
        Error::invalid_argument(format!(
            "console/tty/size/changed: bad revision '{component}'"
        ))
    })
}

/// What `console/tx` reads as (and the console listing holds).
const CONSOLE_TX: &str = "write: Bytes or a string to standard output (at most 65536 bytes), \
     whole or unavailable (overloaded) beyond tx/room; tx/ready parks until it has room \
     (watchable)";
/// What `console/err` reads as.
const CONSOLE_ERR: &str = "write: Bytes or a string to standard error, whole";

/// What `console/tx` and `console/err` send: Bytes, or a string's UTF-8.
fn console_bytes(value: Value, what: &str) -> Result<Vec<u8>, Error> {
    match value {
        Value::Bytes(bytes) => Ok(bytes),
        Value::String(text) => Ok(text.into_bytes()),
        _ => Err(Error::invalid_argument(format!(
            "console/{what} expects Bytes (or a string)"
        ))),
    }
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
        let attached = config.stdio.console();
        Self {
            cell: config.cell,
            log: config.log,
            console_attached: attached.is_some(),
            output: config.stdio.console_output(),
            console: attached.unwrap_or_else(|| Arc::new(Console::null())),
            holding: AtomicBool::new(false),
            input_ended: AtomicBool::new(false),
            stdio: config.stdio,
            env: config.env,
            args: config.args,
            proc: config.proc,
            handle: config.handle,
            timers: Arc::new(Mutex::new(HashMap::new())),
            timer_spans: Mutex::new(HashMap::new()),
            next_timer: AtomicU64::new(0),
            watches: Arc::default(),
            next_watch: AtomicU64::new(0),
            watch_route: OnceLock::new(),
            sources: config.sources,
            capabilities: config.capabilities,
            calls: config.calls,
            execution: config.execution,
            turns: config.turns,
        }
    }

    /// The Block's turn state, when it is turn-driven.
    pub(crate) fn turns(&self) -> Option<&Arc<Turns>> {
        self.turns.as_ref()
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
                scope.deadline().saturating_duration_since(structfs_service::now()).as_millis()),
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
        // Served to every block (at EOF, with no terminal, when none is
        // attached); listed where a console is attached, as `proc` is
        // where it is granted.
        if self.console_attached {
            map.insert(
                "console".to_string(),
                Value::from("Console: rx/{max}, ready, tx, err, tty"),
            );
        }
        // A turn-driven Block's own section (spec 16).
        if self.turns.is_some() {
            map.insert(
                "turn".to_string(),
                Value::from("Turns: unit, wake (the wake set), woke (why this turn began)"),
            );
        }
        Value::Map(map)
    }

    /// Refuse, at routing, a path beneath `iso/` (`rel`) this surface does
    /// not serve this block, for reads, writes and watches alike: absent is
    /// "nothing yet" on a served path, so an unserved one must not answer
    /// it (spec 04, *Routing*). An unknown section, or a path inside a
    /// fixed-shape section that its `meta` templates do not spell
    /// (`console/stderr`), is `NoRoute`: no block is served such a path
    /// (status -1, spec 11's "no route"); unlike an unwired path, it is not
    /// a capability this block lacks. An ungranted `proc` is
    /// `PermissionDenied`, as an ungranted wiring is.
    fn route(&self, rel: &Path) -> Result<(), Error> {
        let Some(section) = rel.iter().next() else {
            return Ok(());
        };
        let served = match section {
            "proc" if self.proc.is_none() => {
                return Err(Error::permission_denied(
                    "spawn capability not granted to this block",
                ))
            }
            // Turn-driven Blocks only (spec 16): a run-driven Block must
            // not mistake "no turn" for "no wake set".
            "turn" if self.turns.is_none() => {
                return Err(Error::not_found(path!("iso").join(rel)));
            }
            "turn" => self.spells(rel),
            // Children named by data: absent is a name they do not hold.
            _ if OPEN_SECTIONS.contains(&section) => true,
            // Served to every block, listed only where one is attached.
            "console" => self.spells(rel),
            _ if SECTIONS.iter().any(|(name, _)| *name == section) => self.spells(rel),
            _ => false,
        };
        if served {
            Ok(())
        } else {
            Err(Error::NoRoute {
                path: path!("iso").join(rel),
            })
        }
    }

    /// Whether `rel`, in a fixed-shape section, is the section itself, a
    /// `meta` template or a node on the way to one (`time/after`), or a
    /// lens beneath a served node ([`LENSES`]).
    fn spells(&self, rel: &Path) -> bool {
        let parts: Vec<&str> = rel.iter().collect();
        let leads_to = |template: &str| {
            let spelled: Vec<&str> = template.split('/').collect();
            spelled.len() >= parts.len()
                && spelled
                    .iter()
                    .zip(&parts)
                    .all(|(t, c)| crate::meta::placeholder(t) || t == c)
        };
        parts.len() == 1
            || container_of(rel).is_some()
            || self
                .meta_entries()
                .iter()
                .map(|(template, ..)| *template)
                .chain(LENSES)
                .any(leads_to)
    }

    /// `iso/console/tty`: `{tty, mode, rows?, cols?}` — the size only for a
    /// terminal.
    fn tty_node(&self) -> Value {
        let mut map = BTreeMap::from([
            ("tty".to_string(), Value::Bool(self.console.is_tty())),
            (
                "mode".to_string(),
                Value::from(self.console.mode().as_str()),
            ),
        ]);
        if let Some(state) = self.console.tty() {
            map.insert("rows".into(), Value::Integer(state.size.rows.into()));
            map.insert("cols".into(), Value::Integer(state.size.cols.into()));
        }
        Value::Map(map)
    }

    /// Whether this block's input has ended for good ([`Self::input_ended`]).
    fn input_ended(&self) -> bool {
        self.input_ended.load(Ordering::SeqCst)
    }

    /// A read found nothing left: once the block is asked to shut down,
    /// that is its input's end, latched.
    fn end_input_if_stopping(&self) {
        if self.cell.shutdown_requested() {
            self.input_ended.store(true, Ordering::SeqCst);
        }
    }

    /// Serve a read beneath `iso/console` (`rest` is beneath it).
    async fn read_console(&self, rest: &[&str]) -> Result<Option<Value>, Error> {
        Ok(match rest {
            [] => Some(Value::Map(BTreeMap::from([
                (
                    "rx".to_string(),
                    Value::from(format!(
                        "read rx/{{max}}: at most max bytes (1..={MAX_CONSOLE_READ}); \
                         empty is EOF, absent is nothing yet; never parks (consuming)"
                    )),
                ),
                (
                    "ready".to_string(),
                    // After a shutdown request this answers
                    // `{readable: 0, eof: true}` for good (spec 09).
                    Value::from("read: park until rx would answer (blocking; watchable)"),
                ),
                ("tx".to_string(), Value::from(CONSOLE_TX)),
                ("err".to_string(), Value::from(CONSOLE_ERR)),
                // Reading the terminal's state takes nothing: by value.
                ("tty".to_string(), self.tty_node()),
            ]))),
            // Write-only actions read as their description.
            ["tx"] => Some(Value::from(CONSOLE_TX)),
            ["tx", "room"] => Some(Value::Integer(self.output_room() as i64)),
            ["tx", "ready"] => {
                let room = match &self.output {
                    None => CONSOLE_BUFFER,
                    Some(output) => tokio::select! {
                        room = output.ready() => room,
                        _ = self.cell.cancel.cancelled() => {
                            return Err(Error::cancelled("console wait interrupted by shutdown"));
                        }
                    },
                };
                Some(Value::Map(BTreeMap::from([(
                    "room".to_string(),
                    Value::Integer(room as i64),
                )])))
            }
            ["err"] => Some(Value::from(CONSOLE_ERR)),
            ["rx", max] => {
                let max = console_read_size(max)?;
                if self.input_ended() {
                    return Ok(Some(Value::Bytes(Vec::new())));
                }
                match self.console.try_read(max) {
                    Some(bytes) if !bytes.is_empty() => Some(Value::Bytes(bytes)),
                    // EOF, or nothing queued while the block is asked to
                    // stop: its input has ended (empty), for good.
                    read if read.is_some() || self.cell.shutdown_requested() => {
                        self.end_input_if_stopping();
                        Some(Value::Bytes(Vec::new()))
                    }
                    _ => None,
                }
            }
            ["ready"] => {
                let (readable, eof) = if self.input_ended() {
                    (0, true)
                } else {
                    // Immediate shutdown fails the wait first; a graceful
                    // request ends it with what is queued now.
                    let ready = tokio::select! {
                        biased;
                        _ = self.cell.cancel.cancelled() => {
                            return Err(Error::cancelled("console wait interrupted by shutdown"));
                        }
                        ready = self.console.ready() => ready,
                        () = self.cell.wait_shutdown_requested() => self.console.readiness(),
                    };
                    // An immediate shutdown can land after the biased
                    // check: it still fails the wait, never latches EOF.
                    if self.cell.cancel.is_cancelled() {
                        return Err(Error::cancelled("console wait interrupted by shutdown"));
                    }
                    match ready {
                        // Asked to stop, with nothing left: the end.
                        (0, _) if self.cell.shutdown_requested() => {
                            self.end_input_if_stopping();
                            (0, true)
                        }
                        ready => ready,
                    }
                };
                Some(Value::Map(BTreeMap::from([
                    (
                        "readable".to_string(),
                        Value::Integer(i64::try_from(readable).unwrap_or(i64::MAX)),
                    ),
                    ("eof".to_string(), Value::Bool(eof)),
                ])))
            }
            ["tty", "size", "changed", rev] => {
                let rev = size_revision(rev)?;
                let state = tokio::select! {
                    state = self.console.size_changed(rev) => state?,
                    _ = self.cell.cancel.cancelled() => {
                        return Err(Error::cancelled("console wait interrupted by shutdown"));
                    }
                };
                Some(state.size_value())
            }
            // Lenses: the node, then the rest of the path in it.
            ["tty", "size", sub @ ..] => self
                .console
                .tty()
                .and_then(|state| state.size_value().get(&beneath(sub)).cloned()),
            ["tty", sub @ ..] => self.tty_node().get(&beneath(sub)).cloned(),
            _ => None,
        })
    }

    /// The bytes a `console/tx` write takes now.
    fn output_room(&self) -> usize {
        self.output
            .as_ref()
            .map_or(CONSOLE_BUFFER, |output| output.room())
    }

    /// Serve a write beneath `iso/console`.
    fn write_console(&self, rest: &[&str], value: Value) -> Result<(), Error> {
        match rest {
            ["tx"] => {
                let bytes = console_bytes(value, "tx")?;
                // The cap is the path's, whatever backend serves it.
                if bytes.len() > CONSOLE_BUFFER {
                    return Err(Error::invalid_argument(format!(
                        "console/tx: a write is at most {CONSOLE_BUFFER} bytes ({} given)",
                        bytes.len()
                    )));
                }
                match &self.output {
                    Some(output) => output.try_write(&bytes)?,
                    None => self.stdio.write_out_bytes(&bytes),
                }
            }
            ["err"] => self.stdio.write_err_bytes(&console_bytes(value, "err")?),
            ["tty", "mode"] => self.set_tty_mode(TtyMode::from_value(&value)?)?,
            _ => {
                return Err(Error::permission_denied(format!(
                    "iso path is not writable: iso/console/{}",
                    rest.join("/")
                )))
            }
        }
        Ok(())
    }

    /// Raw takes this block's hold on the terminal (once), cooked lets it
    /// go; either way the mode the holds call for is applied again, so a
    /// terminal changed behind the console's back is put right. While
    /// another block holds it raw, cooked from this one leaves it raw.
    fn set_tty_mode(&self, mode: TtyMode) -> Result<(), Error> {
        let holding = self.holding.load(Ordering::SeqCst);
        match (mode, holding) {
            (TtyMode::Raw, false) => {
                self.console.raise()?;
                self.holding.store(true, Ordering::SeqCst);
                Ok(())
            }
            (TtyMode::Cooked, true) => {
                self.holding.store(false, Ordering::SeqCst);
                self.console.lower()
            }
            _ => self.console.reassert(),
        }
    }

    /// The meta lens: which paths exist, and — the part callers need to
    /// set deadlines sanely — which ones may legitimately park.
    fn meta(&self) -> Value {
        Value::Map(
            self.meta_entries()
                .into_iter()
                .map(|(at, readable, writable, blocking, consuming)| {
                    (
                        at.to_string(),
                        descriptor(readable, writable, blocking, consuming),
                    )
                })
                .collect(),
        )
    }

    /// The descriptor of `rel` (a path beneath `iso/`): its template's in
    /// [`Self::meta`], a placeholder matching any one component.
    fn describe(&self, rel: &Path) -> Option<Descriptor> {
        let parts: Vec<&str> = rel.iter().collect();
        self.meta_entries()
            .into_iter()
            .find(|(at, ..)| crate::meta::template_matches(at, &parts))
            .map(|(_, _, _, blocking, consuming)| Descriptor {
                blocking: Some(blocking),
                consuming: Some(consuming),
                class: crate::meta::iso_class(rel),
                // The `/iso` surface answers every expired wait absent.
                expired: None,
                readable: None,
            })
    }

    /// `(template, readable, writable, blocking, consuming)` for every
    /// path this surface serves.
    fn meta_entries(&self) -> Vec<(&'static str, bool, bool, bool, bool)> {
        // (path, readable, writable, blocking, consuming). Consuming reads
        // take something away: the mailbox event, the stdin line, console
        // bytes, the pending drain. Clock and entropy reads sample afresh; they take
        // nothing another read would have seen.
        let mut entries = vec![
            // Parking reads: the reason per-operation deadlines can't be
            // one global number.
            ("server/requests", true, false, true, true),
            ("stdio/stdin", true, false, true, true),
            // Park without consuming: watch targets.
            ("time/after/{ms}", true, false, true, false),
            ("console/ready", true, false, true, false),
            ("console/tty/size/changed/{rev}", true, false, true, false),
            // Takes input away, never parks (the network profile's rx).
            ("console/rx/{max}", true, false, false, true),
            ("console", true, false, false, false),
            ("console/tx", true, true, false, false),
            // Standard output's room, as a connection's: a count that never
            // parks, and readiness a watch can wait on.
            ("console/tx/room", true, false, false, false),
            ("console/tx/ready", true, false, true, false),
            ("console/err", true, true, false, false),
            ("console/tty", true, false, false, false),
            ("console/tty/mode", true, true, false, false),
            ("console/tty/size", true, false, false, false),
            // Immediate surface.
            ("server/requests/pending", true, false, false, true),
            ("server/responses/{token}", false, true, false, false),
            ("server/cancelled/{token}", true, false, false, false),
            // The observation path (spec 16): delivered only in
            // observation turns, absent otherwise; never parks.
            ("server/observe", true, false, false, true),
            ("server/observe/pending", true, false, false, true),
            (
                "server/observe/responses/{token}",
                false,
                true,
                false,
                false,
            ),
            ("self/id", true, false, false, false),
            ("self/last_error", true, false, false, false),
            ("shutdown/mode", true, false, false, false),
            ("time/monotonic", true, false, false, false),
            ("time/zone", true, false, false, false),
            ("random/int", true, false, false, false),
            ("random/bytes/{n}", true, false, false, false),
            ("timers/{id}", true, true, false, false),
            ("watches/{id}", true, true, false, false),
            ("execution/budget", true, false, false, false),
            ("capabilities", true, false, false, false),
            ("self/state", true, false, false, false),
            ("self/args", true, false, false, false),
            ("self/interface", true, true, false, false),
            ("shutdown/requested", true, false, false, false),
            ("shutdown/complete", false, true, false, false),
            ("time/now", true, false, false, false),
            ("time/now_unix_ns", true, false, false, false),
            ("random/uuid", true, false, false, false),
            ("env", true, false, false, false),
            ("stdio/stdout", false, true, false, false),
            ("stdio/stderr", false, true, false, false),
            // Both list what is armed; writing arms one.
            ("timers", true, true, false, false),
            ("watches", true, true, false, false),
            ("log/{level}", false, true, false, false),
        ];
        if self.proc.is_some() {
            entries.extend([
                ("proc", true, true, false, false),
                ("proc/outstanding/{id}/wait", true, false, true, false),
                // A read is a request to the child, parked until it
                // answers (or the call's deadline); it takes nothing a
                // later read would have seen. So it is watchable: the
                // watch fires when the child answers.
                ("proc/outstanding/{id}/store", true, true, true, false),
            ]);
        }
        if self.turns.is_some() {
            // Spec 16: none parks. `turn/woke` is recorded on the turn
            // line, not as an entry.
            entries.extend([
                ("turn/unit", true, false, false, false),
                ("turn/wake", true, true, false, false),
                ("turn/woke", true, false, false, false),
            ]);
        }
        entries
    }

    /// Give watches the block namespace's routing and meta lens. Set
    /// once, by the namespace that mounts this surface.
    pub(crate) fn attach_watch_route(&self, route: Arc<MetaLens>) {
        let _ = self.watch_route.set(route);
    }

    /// The wired route to `at`, refusing what this namespace does not
    /// route (`PermissionDenied`, as the read would be).
    fn routed(&self, at: &Path) -> Result<&MetaLens, Error> {
        self.watch_route
            .get()
            .map(Arc::as_ref)
            .filter(|route| route.wiring().resolve(at).is_some())
            .ok_or_else(|| {
                Error::permission_denied(format!("path is not wired into this namespace: {at}"))
            })
    }

    /// Refuse — before anything is reserved — what this namespace does not
    /// route (`PermissionDenied`, as the read would be), and what no watch
    /// can wait on (`InvalidArgument`): a target is watchable exactly when
    /// its own descriptor says `blocking: true` and `consuming: false` —
    /// the `/iso` surface's own `meta` for `iso/` paths, for everything
    /// else the meta lens of the store the path reaches (only a host store
    /// the host opted in, or another block; an un-opted store "declares no
    /// meta lens").
    async fn check_watchable(&self, at: &Path) -> Result<(), Error> {
        match at.iter().next() {
            Some("iso") => self.check_iso_watchable(at),
            // The namespace root describes nothing.
            None => watchability(at, Described::Undescribed),
            Some(_) => {
                let route = self.routed(at)?;
                self.refuse_peer_wait(route, at)?;
                watchability(at, route.describe(at).await)
            }
        }
    }

    /// Under `Simulation`, a wait on a path another Block serves is
    /// refused `conflict` (spec 16, *The wake set*), before its descriptor
    /// is asked for: the scheduler evaluates waits at scheduling points by
    /// trying them once, and trying a peer's would be a call.
    fn refuse_peer_wait(&self, route: &MetaLens, at: &Path) -> Result<(), Error> {
        if self.cell.simulated() && Self::peer_served(route, at) {
            return Err(Error::conflict(format!(
                "a peer-served wait cannot be evaluated at a scheduling point: {at}"
            )));
        }
        Ok(())
    }

    /// Whether `at` is served by another Block (not the host).
    fn peer_served(route: &MetaLens, at: &Path) -> bool {
        route
            .wiring()
            .lens_route(at)
            .is_some_and(|route| !route.to_host())
    }

    /// Whether this is a turn-driven Block under `Simulation`, whose
    /// timers, watches and wake set the scheduler fires (spec 16, *Turns
    /// Under Determinism*).
    fn simulates_turns(&self) -> bool {
        self.cell.simulated() && self.turns.is_some()
    }

    /// Whether this is a run-driven Block under `Simulation`, which is
    /// refused timers and watches (spec 09).
    fn refuses_simulated_arms(&self) -> bool {
        self.cell.simulated() && self.turns.is_none()
    }

    /// The virtual `iso/time/monotonic` now, peeked (it does not tick).
    fn virtual_now(&self) -> i64 {
        self.sources.peek_monotonic().unwrap_or_default()
    }

    /// A seek's re-armed watch, judged as its arm was — by the `/iso` table,
    /// or by the descriptor the prefix pinned — consulting no store.
    fn recheck_watchable(&self, at: &Path) -> Result<(), Error> {
        match at.iter().next() {
            Some("iso") => self.check_iso_watchable(at),
            None => watchability(at, Described::Undescribed),
            Some(_) => {
                let route = self.routed(at)?;
                self.refuse_peer_wait(route, at)?;
                watchability(at, route.pinned(at))
            }
        }
    }

    /// An `iso/` target: refused as its read would be where this surface
    /// does not serve it ([`Self::route`]), else judged by its descriptor.
    fn check_iso_watchable(&self, at: &Path) -> Result<(), Error> {
        let rel = at.slice(1, at.len());
        self.route(&rel)?;
        watchability(at, described(self.describe(&rel)))
    }

    /// How to wait on a watchable target.
    fn watch_target(&self, at: &Path) -> Result<WatchTarget, Error> {
        let components: Vec<&str> = at.iter().collect();
        match components.as_slice() {
            ["iso", "time", "after", ms] => {
                let ms = decimal_argument(ms, "time/after: bad duration")?
                    .filter(|ms| *ms <= crate::determinism::MAX_AFTER_MS)
                    .ok_or_else(crate::determinism::after_too_long)?;
                Ok(WatchTarget::After(ms))
            }
            ["iso", "console", "ready"] => Ok(WatchTarget::ConsoleReady(self.console.clone())),
            ["iso", "console", "tx", "ready"] => Ok(WatchTarget::OutputRoom(self.output.clone())),
            ["iso", "console", "tty", "size", "changed", rev] => Ok(WatchTarget::Resized(
                self.console.clone(),
                size_revision(rev)?,
            )),
            // Both callers check first, through `route`, which refuses an
            // ungranted `proc`; refused the same way here regardless.
            ["iso", "proc", ..] => match &self.proc {
                Some(proc) => Ok(WatchTarget::Proc(proc.clone(), at.slice(2, at.len()))),
                None => Err(Error::permission_denied(
                    "spawn capability not granted to this block",
                )),
            },
            ["iso", ..] => Err(not_watchable(at, "the target declares no meta")),
            _ => Ok(WatchTarget::Routed(self.routed(at)?.client())),
        }
    }

    /// `write iso/watches {path, tag}`: reserve the event, then wait on
    /// `path` in the background. The reservation is what makes delivery
    /// infallible; an exhausted event budget refuses the arm (`Overloaded`).
    async fn arm_watch(&self, value: Value) -> Result<Path, Error> {
        // As for timers: a run-driven block's delivery would come from a
        // task no turn governs, so its arrival order would be the host's,
        // not the seed's. A turn-driven block's watch is fired by the
        // scheduler instead (spec 16).
        if self.refuses_simulated_arms() {
            return Err(Error::conflict(
                "iso watches: watches are not supported under deterministic \
                 simulation: their delivery order would be wall-clock, not seeded",
            ));
        }
        let (at, tag) = watch_request(&value)?;
        self.check_watchable(&at).await?;
        let target = self.watch_target(&at)?;
        let charge = self.reserve_ready(&at, &tag)?;
        let id = self.next_watch.fetch_add(1, Ordering::SeqCst);
        if self.simulates_turns() {
            self.start_simulated_watch(id, at, tag, target, charge);
        } else {
            self.start_watch(id, at, tag, target, charge);
        }
        Ok(path!("watches").join(&Path::from_components(vec![id.to_string()])))
    }

    /// Arm watch `id` for the scheduler to fire (spec 16, *Turns Under
    /// Determinism*): an `iso/time/after/{ms}` watch at the virtual instant
    /// `ms` from now, any other tried once at each evaluation of the Block's
    /// wakes. The reservation is held until it fires or is cancelled.
    fn start_simulated_watch(
        &self,
        id: u64,
        at: Path,
        tag: Value,
        target: WatchTarget,
        charge: crate::admission::CallCharge,
    ) {
        let what = self.simulated_wait(target, &at);
        self.watches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                id,
                ArmedWatch {
                    path: at,
                    tag,
                    task: Arm::Simulated { what, charge },
                },
            );
    }

    /// What a simulated wait on `target` (at `at`) is ready on, armed now.
    fn simulated_wait(&self, target: WatchTarget, at: &Path) -> SimWait {
        match target {
            WatchTarget::After(ms) => SimWait::At(
                self.virtual_now().saturating_add(
                    i64::try_from(ms)
                        .unwrap_or(i64::MAX)
                        .saturating_mul(1_000_000),
                ),
            ),
            target => SimWait::Poll(PollWait::new(target, at.clone(), self.execution.clone())),
        }
    }

    /// What simulated waits are polled with: a waker that asks this
    /// Block's scheduler for a scheduling point (a no-op without one).
    fn scheduler_waker(&self) -> std::task::Waker {
        match self.cell.sim() {
            Some((_, turnstile)) => turnstile.waker(),
            None => std::task::Waker::noop().clone(),
        }
    }

    /// Arm timer `id` for the scheduler to fire at the virtual instant `ms`
    /// from now (spec 16, *Turns Under Determinism*).
    fn start_simulated_timer(
        &self,
        id: u64,
        ms: u64,
        tag: Value,
        charge: crate::admission::CallCharge,
    ) {
        let at = self.virtual_now().saturating_add(
            i64::try_from(ms)
                .unwrap_or(i64::MAX)
                .saturating_mul(1_000_000),
        );
        self.timers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                id,
                Arm::Simulated {
                    what: SimTimer { at, tag },
                    charge,
                },
            );
    }

    /// Reserve the one event a watch on `at` tagged `tag` will deliver —
    /// sized for the failure envelope, the larger of its two outcomes.
    fn reserve_ready(&self, at: &Path, tag: &Value) -> Result<crate::admission::CallCharge, Error> {
        self.cell.reserve_event(
            &BlockEvent::Ready {
                tag: tag.clone(),
                path: at.clone(),
                error: Some(error_envelope_bound()),
            }
            .to_value(),
        )
    }

    /// Arm watch `id` on its reservation `charge`.
    fn start_watch(
        &self,
        id: u64,
        at: Path,
        tag: Value,
        target: WatchTarget,
        charge: crate::admission::CallCharge,
    ) {
        // The table is held across the spawn: a watch whose target is
        // already ready must find itself armed when it fires.
        let mut watches = self.watches.lock().unwrap_or_else(|e| e.into_inner());
        watches.retain(|_, watch| !watch.task.is_finished());
        let task = self.handle.spawn(run_watch(
            id,
            wait_for(target, at.clone(), self.execution.clone()),
            at.clone(),
            tag.clone(),
            self.watches.clone(),
            self.cell.clone(),
            charge,
        ));
        watches.insert(
            id,
            ArmedWatch {
                path: at,
                tag,
                task: Arm::Task(task),
            },
        );
    }

    /// Arm timer `id`: deliver `tag` after `ms` on its reservation `charge`.
    /// The table is held across the spawn, so a timer that fires at once
    /// finds itself pending; it leaves the table as it posts its event.
    fn start_timer(&self, id: u64, ms: u64, tag: Value, charge: crate::admission::CallCharge) {
        let cell = self.cell.clone();
        let table = self.timers.clone();
        let span = TimerSpan {
            ms,
            armed: std::time::Instant::now(),
            stood: cell.stood_still(),
            tag: tag.clone(),
        };
        let mut timers = self.timers.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut spans = self.timer_spans.lock().unwrap_or_else(|e| e.into_inner());
            spans.retain(|id, _| timers.contains_key(id));
            spans.insert(id, span);
        }
        let task = self.handle.spawn(async move {
            // The block's clock stands still while its instance is held
            // (spec 16): a timer keeps its remaining span across a hold —
            // it is pushed back by however long the instance stood still —
            // and fires only once the hold is released. The span is measured
            // on tokio's clock and the held time on the std clock: the two
            // agree unless tokio's time is paused (a test harness), where
            // only an instance that is never held keeps exact timers.
            let mut until = tokio::time::Instant::now() + std::time::Duration::from_millis(ms);
            let mut counted = cell.stood_still();
            loop {
                tokio::select! {
                    _ = tokio::time::sleep_until(until) => {}
                    _ = cell.cancel.cancelled() => return,
                }
                if cell.wait_released().await.is_err() {
                    return;
                }
                let stood = cell.stood_still();
                if stood <= counted {
                    break;
                }
                until += stood - counted;
                counted = stood;
            }
            let mut timers = table.lock().unwrap_or_else(|e| e.into_inner());
            // A cancel that came first wins: nothing is posted.
            if timers.remove(&id).is_some() {
                let _ = cell.deliver_event_from(
                    BlockEvent::Timer { tag },
                    charge,
                    Some(EventOrigin::Timer(id)),
                );
            }
        });
        timers.retain(|_, task| !task.is_finished());
        timers.insert(id, Arm::Task(task));
    }

    /// A seek's handoff (spec 12): re-arm every timer and watch the
    /// replayed prefix left armed — armed, and neither fired (its event
    /// read) nor cancelled by the handoff — with the ids, paths and tags
    /// the block holds, against the live namespace; and number new ones
    /// past every id the prefix minted.
    ///
    /// A watch's target is read live, so one that is already ready (a
    /// `reset` connection, a `lost` listener) fires at once. A re-armed
    /// timer, or watch on `iso/time/after/{ms}`, waits its whole span from
    /// the handoff: the transcript holds no wall-clock times, so the part
    /// that elapsed before the seek is unknown, and a timer never fires
    /// early. A target the live namespace refuses delivers its `ready`
    /// event at once with the error, as a failed read would.
    pub(crate) fn rearm(&self, arms: PrefixArms) {
        // The terminal mode the prefix left (a replay never touched the
        // live terminal): set live, so the block reads the input it set
        // the terminal up for — and its run's end restores it.
        if let Some(mode) = arms.console_mode {
            if let Err(error) = self.set_tty_mode(mode) {
                tracing::warn!(block = %self.cell.name, %error,
                    "a seek's terminal mode was not re-established");
            }
        }
        // The wake set the prefix left in force (spec 16): armed when the
        // Block next goes idle, judged then as a live wake set is.
        if let (Some(wake), Some(turns)) = (arms.wake, &self.turns) {
            let wake = wake.and_then(|wake| WakeSet::parse(&wake).ok());
            // Installed already at the landing (its time wakes fixed then):
            // kept as it is.
            if turns.wake() != wake {
                turns.set_wake(wake);
            }
        }
        self.next_timer.fetch_max(arms.next_timer, Ordering::SeqCst);
        self.next_watch.fetch_max(arms.next_watch, Ordering::SeqCst);
        // A restored Block's unread events first, in the order its mailbox
        // held them (spec 16), on the reservations its restore took.
        let mut charges = arms.unread_charges.into_iter();
        for (origin, event) in arms.unread {
            let charge = match charges.next() {
                Some(charge) => charge,
                None => match &event {
                    BlockEvent::Ready { path, tag, .. } => match self.reserve_ready(path, tag) {
                        Ok(charge) => charge,
                        Err(_) => continue,
                    },
                    other => match self.cell.reserve_event(&other.to_value()) {
                        Ok(charge) => charge,
                        Err(_) => continue,
                    },
                },
            };
            let _ = self.cell.deliver_event_from(event, charge, Some(origin));
        }
        if self.refuses_simulated_arms() && !(arms.timers.is_empty() && arms.watches.is_empty()) {
            tracing::warn!(block = %self.cell.name,
                "a seek's armed timers and watches are not re-armed under deterministic simulation");
            return;
        }
        // A turn-driven Block's are re-armed for the scheduler to fire.
        let simulated = self.simulates_turns();
        let mut timer_charges = arms.timer_charges;
        let mut watch_charges = arms.watch_charges;
        for (id, (ms, tag)) in arms.timers {
            let reserved = match timer_charges.remove(&id) {
                Some(charge) => Ok(charge),
                None => self.cell.reserve_timer(&tag),
            };
            match reserved {
                Ok(charge) if simulated => self.start_simulated_timer(id, ms, tag, charge),
                Ok(charge) => self.start_timer(id, ms, tag, charge),
                Err(error) => {
                    tracing::warn!(block = %self.cell.name, id, %error, "a seek's timer was not re-armed")
                }
            }
        }
        for (id, (at, tag)) in arms.watches {
            let reserved = match watch_charges.remove(&id) {
                Some(charge) => Ok(charge),
                None => self.reserve_ready(&at, &tag),
            };
            let charge = match reserved {
                Ok(charge) => charge,
                Err(error) => {
                    tracing::warn!(block = %self.cell.name, id, %error, "a seek's watch was not re-armed");
                    continue;
                }
            };
            match self
                .recheck_watchable(&at)
                .and_then(|()| self.watch_target(&at))
            {
                // A restored simulated time watch keeps its instant.
                Ok(WatchTarget::After(_)) if simulated && arms.due.contains_key(&id) => {
                    let what = SimWait::At(arms.due[&id]);
                    self.watches
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(
                            id,
                            ArmedWatch {
                                path: at,
                                tag,
                                task: Arm::Simulated { what, charge },
                            },
                        );
                }
                Ok(target) if simulated => self.start_simulated_watch(id, at, tag, target, charge),
                Ok(target) => self.start_watch(id, at, tag, target, charge),
                Err(error) => {
                    let error = Some(error_map(&error));
                    let _ = self.cell.deliver_event_from(
                        BlockEvent::Ready {
                            tag,
                            path: at,
                            error,
                        },
                        charge,
                        Some(EventOrigin::Watch(id)),
                    );
                }
            }
        }
    }
}

// === Checkpoints (spec 16) ===

/// An unread timer or watch event as a checkpoint holds it (`{timer, tag}`
/// or `{watch, path, tag, error?}`); `None` for any other event.
fn unread_value(origin: EventOrigin, event: BlockEvent) -> Option<Value> {
    match (origin, event) {
        (EventOrigin::Timer(id), BlockEvent::Timer { tag }) => Some(Value::Map(BTreeMap::from([
            ("timer".to_string(), Value::Unsigned(id)),
            ("tag".to_string(), tag),
        ]))),
        (EventOrigin::Watch(id), BlockEvent::Ready { tag, path, error }) => {
            let mut fired = BTreeMap::from([
                ("watch".to_string(), Value::Unsigned(id)),
                ("path".to_string(), Value::String(path.to_string())),
                ("tag".to_string(), tag),
            ]);
            if let Some(error) = error {
                fired.insert("error".to_string(), error);
            }
            Some(Value::Map(fired))
        }
        _ => None,
    }
}

impl IsoSurface {
    /// The `/iso` state a checkpoint holds of this Block (spec 16, *What a
    /// checkpoint holds*), read at a boundary of a held instance without
    /// changing anything: armed timers by id (`{remaining_ms, tag}`) and
    /// watches (`{path, tag}`), the next ids, the terminal mode, the
    /// declared interface, the clock (`{monotonic_ns}`) and the seeded
    /// sources (`pending` ns of clock advance still on the Block's
    /// recording counted in). A live `iso/proc` child refuses the capture
    /// (`conflict`): it is outside the instance.
    ///
    /// `waiting` are arms the Block holds but has not armed yet: a held
    /// fork's, restored and waiting for it to go live, or a seek's prefix
    /// waiting for its handoff. They are captured as if armed: their
    /// timers with their spans, their watches, and their unread events
    /// first in the mailbox, as going live posts them before anything else.
    pub(crate) fn capture(&self, pending: u64, waiting: &[&PrefixArms]) -> Result<Value, Error> {
        if let Some(proc) = &self.proc {
            if let Some(id) = proc.handle_ids().first() {
                return Err(Error::conflict(format!(
                    "block '{}' holds the live iso/proc child proc/outstanding/{id}, which is \
                     outside its instance",
                    self.cell.name
                )));
            }
        }
        let now = self.sources.peek_monotonic();
        let timers: BTreeMap<String, Value> = {
            let table = self.timers.lock().unwrap_or_else(|e| e.into_inner());
            let spans = self.timer_spans.lock().unwrap_or_else(|e| e.into_inner());
            let stood = self.cell.stood_still();
            table
                .iter()
                .filter_map(|(id, arm)| {
                    let (remaining, tag) = match arm {
                        Arm::Simulated { what, .. } => {
                            let left = what.at.saturating_sub(now.unwrap_or(0)).max(0);
                            // Whole milliseconds, rounded up: never early.
                            (((left + 999_999) / 1_000_000) as u64, what.tag.clone())
                        }
                        Arm::Task(task) if !task.is_finished() => {
                            let span = spans.get(id)?;
                            let held = stood.saturating_sub(span.stood);
                            let ran = span.armed.elapsed().saturating_sub(held);
                            let left =
                                std::time::Duration::from_millis(span.ms).saturating_sub(ran);
                            (left.as_nanos().div_ceil(1_000_000) as u64, span.tag.clone())
                        }
                        Arm::Task(_) => return None,
                    };
                    Some((
                        id.to_string(),
                        Value::Map(BTreeMap::from([
                            ("remaining_ms".to_string(), Value::Unsigned(remaining)),
                            ("tag".to_string(), tag),
                        ])),
                    ))
                })
                .collect()
        };
        let watches: BTreeMap<String, Value> = self
            .watches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(_, watch)| !watch.task.is_finished())
            .map(|(id, watch)| {
                let mut value = watch.to_value();
                // A simulated `iso/time/after/{ms}` watch is due at a
                // virtual instant: kept, so a fork fires when the original
                // would (the clock continues across a restore).
                if let (
                    Arm::Simulated {
                        what: SimWait::At(due),
                        ..
                    },
                    Value::Map(map),
                ) = (&watch.task, &mut value)
                {
                    map.insert("due_ns".to_string(), Value::Integer(*due));
                }
                (id.to_string(), value)
            })
            .collect();
        // The timer and watch events delivered but not read, in mailbox
        // order (spec 16, *What a checkpoint holds*): a restore posts them
        // again, in that order, before anything else.
        // Arms not armed yet come first: going live posts their unread
        // events before anything else, and their ids were minted before
        // any live one (a restore reserves its ids at once).
        let mut timers = timers;
        let mut watches = watches;
        let mut unread: Vec<Value> = Vec::new();
        let mut next_timer = self.next_timer.load(Ordering::SeqCst);
        let mut next_watch = self.next_watch.load(Ordering::SeqCst);
        let mut mode = match self.holding.load(Ordering::SeqCst) {
            true => TtyMode::Raw,
            false => TtyMode::Cooked,
        };
        for arms in waiting {
            for (id, (ms, tag)) in &arms.timers {
                timers.insert(
                    id.to_string(),
                    Value::Map(BTreeMap::from([
                        ("remaining_ms".to_string(), Value::Unsigned(*ms)),
                        ("tag".to_string(), tag.clone()),
                    ])),
                );
            }
            for (id, (at, tag)) in &arms.watches {
                let mut value = BTreeMap::from([
                    ("path".to_string(), Value::String(at.to_string())),
                    ("tag".to_string(), tag.clone()),
                ]);
                if let Some(due) = arms.due.get(id) {
                    value.insert("due_ns".to_string(), Value::Integer(*due));
                }
                watches.insert(id.to_string(), Value::Map(value));
            }
            unread.extend(
                arms.unread
                    .iter()
                    .filter_map(|(origin, event)| unread_value(*origin, event.clone())),
            );
            next_timer = next_timer.max(arms.next_timer);
            next_watch = next_watch.max(arms.next_watch);
            if let Some(waiting) = arms.console_mode {
                mode = waiting;
            }
        }
        // The timer and watch events delivered but not read, in mailbox
        // order (spec 16, *What a checkpoint holds*): a restore posts them
        // again, in that order, before anything else.
        unread.extend(
            self.cell
                .unread_arms()
                .into_iter()
                .filter_map(|(origin, event)| unread_value(origin, event)),
        );
        let monotonic = now.unwrap_or_else(|| self.cell.monotonic_nanos());
        Ok(Value::Map(BTreeMap::from([
            ("timers".to_string(), Value::Map(timers)),
            ("watches".to_string(), Value::Map(watches)),
            ("unread".to_string(), Value::Array(unread)),
            ("next_timer".to_string(), Value::Unsigned(next_timer)),
            ("next_watch".to_string(), Value::Unsigned(next_watch)),
            ("tty_mode".to_string(), Value::from(mode.as_str())),
            (
                "interface".to_string(),
                self.cell.interface().unwrap_or(Value::Null),
            ),
            (
                "clock".to_string(),
                Value::Map(BTreeMap::from([(
                    "monotonic_ns".to_string(),
                    Value::Integer(monotonic),
                )])),
            ),
            (
                "sources".to_string(),
                self.sources.export(pending).unwrap_or(Value::Null),
            ),
        ])))
    }

    /// A restored Block continues from captured `/iso` state (spec 16,
    /// *Restoring*, 3): its sources, clock and interface now; its timers,
    /// watches, ids and terminal mode as the [`PrefixArms`] re-armed when
    /// it goes live.
    pub(crate) fn restore(&self, iso: &Value) -> Result<PrefixArms, Error> {
        let field = |key: &str| match iso {
            Value::Map(map) => map.get(key),
            _ => None,
        };
        self.sources
            .import(field("sources").filter(|v| !v.is_null()))?;
        if let Some(Value::Map(clock)) = field("clock") {
            if let Some(Value::Integer(ns)) = clock.get("monotonic_ns") {
                // Live time continues from the captured instant (virtual
                // time from the captured tick count).
                if self.sources.peek_monotonic().is_none() {
                    self.cell.continue_monotonic_from(*ns);
                }
            }
        }
        if let Some(interface) = field("interface").filter(|v| !v.is_null()) {
            self.cell.set_interface(interface.clone());
        }
        let number = |value: Option<&Value>| match value {
            Some(Value::Unsigned(n)) => Some(*n),
            Some(Value::Integer(n)) if *n >= 0 => Some(*n as u64),
            _ => None,
        };
        let mut arms = PrefixArms::default();
        if let Some(Value::Map(timers)) = field("timers") {
            for (id, timer) in timers {
                let (Some(id), Some(ms)) = (
                    structfs_core_store::PathComponent::id_of(id),
                    number(timer.get(&path!("remaining_ms"))),
                ) else {
                    continue;
                };
                let tag = timer.get(&path!("tag")).cloned().unwrap_or(Value::Null);
                arms.timers.insert(id, (ms, tag));
            }
        }
        if let Some(Value::Map(watches)) = field("watches") {
            for (id, watch) in watches {
                let Some(id) = structfs_core_store::PathComponent::id_of(id) else {
                    continue;
                };
                let Ok((at, tag)) = watch_request(watch) else {
                    continue;
                };
                if let Some(Value::Integer(due)) = watch.get(&path!("due_ns")) {
                    arms.due.insert(id, *due);
                }
                arms.watches.insert(id, (at, tag));
            }
        }
        // The unread events, in mailbox order.
        if let Some(Value::Array(unread)) = field("unread") {
            for entry in unread {
                let bad = || Error::invalid_argument(format!("an unread event: {entry:?}"));
                let tag = entry.get(&path!("tag")).cloned().unwrap_or(Value::Null);
                let event = match (
                    number(entry.get(&path!("timer"))),
                    number(entry.get(&path!("watch"))),
                ) {
                    (Some(id), None) => (EventOrigin::Timer(id), BlockEvent::Timer { tag }),
                    (None, Some(id)) => {
                        let path = match entry.get(&path!("path")) {
                            Some(Value::String(at)) => Path::parse(at).map_err(|_| bad())?,
                            _ => return Err(bad()),
                        };
                        let error = entry.get(&path!("error")).cloned();
                        (
                            EventOrigin::Watch(id),
                            BlockEvent::Ready { tag, path, error },
                        )
                    }
                    _ => return Err(bad()),
                };
                arms.unread.push(event);
            }
        }
        arms.next_timer = number(field("next_timer")).unwrap_or(0);
        arms.next_watch = number(field("next_watch")).unwrap_or(0);
        arms.console_mode = field("tty_mode")
            .and_then(|mode| TtyMode::from_value(mode).ok())
            .filter(|mode| *mode == TtyMode::Raw);
        self.reserve_arms(&mut arms)?;
        // Its ids are taken now: a timer or watch armed before it goes live
        // (a step of a held fork) is numbered past the restored ones.
        self.reserve_ids(&arms);
        Ok(arms)
    }

    /// Take the timer and watch ids `arms` minted, before they are armed:
    /// new ones are numbered past them.
    pub(crate) fn reserve_ids(&self, arms: &PrefixArms) {
        self.next_timer.fetch_max(arms.next_timer, Ordering::SeqCst);
        self.next_watch.fetch_max(arms.next_watch, Ordering::SeqCst);
    }

    /// Reserve, now, the event each restored timer, watch and unread event
    /// will deliver (spec 16, *Restoring*): a limit that refuses one fails
    /// the restore with its error, rather than dropping the event when the
    /// Block goes live.
    fn reserve_arms(&self, arms: &mut PrefixArms) -> Result<(), Error> {
        for (id, (_, tag)) in &arms.timers {
            arms.timer_charges
                .insert(*id, self.cell.reserve_timer(tag)?);
        }
        for (id, (at, tag)) in &arms.watches {
            arms.watch_charges.insert(*id, self.reserve_ready(at, tag)?);
        }
        for (_, event) in &arms.unread {
            let charge = match event {
                BlockEvent::Timer { tag } => self.cell.reserve_timer(tag)?,
                BlockEvent::Ready { path, tag, .. } => self.reserve_ready(path, tag)?,
                _ => continue,
            };
            arms.unread_charges.push(charge);
        }
        Ok(())
    }
}

// === Turns (spec 16) ===
impl IsoSurface {
    /// `write iso/turn/wake`: replace the wake set, or clear it with Null.
    /// Each watch is checked as an `iso/watches` arm is, in order, with the
    /// arm's refusals; a refused wake set leaves the previous one in place.
    async fn set_wake(&self, turns: &Turns, value: Value) -> Result<(), Error> {
        if value.is_null() {
            turns.set_wake(None);
            return Ok(());
        }
        let wake = WakeSet::parse(&value)?;
        for (at, _) in &wake.watches {
            self.check_watchable(at).await?;
            self.watch_target(at)?;
        }
        turns.set_wake(Some(wake));
        Ok(())
    }

    /// Fast-forward seeded sources past a replayed prefix (a seek to a
    /// unit, once it lands).
    pub(crate) fn fast_forward(&self, words: u64, ticks: u64) {
        self.sources.fast_forward(words, ticks);
    }

    /// The virtual `iso/time/monotonic` now, peeked (`None` when live).
    pub(crate) fn peek_monotonic(&self) -> Option<i64> {
        self.sources.peek_monotonic()
    }

    /// Move the virtual clock to `monotonic_ns` (rounded up to a whole
    /// tick), an advance no line carries yet: a landing inside an idle
    /// stretch (spec 16, *The `time` unit*).
    pub(crate) fn advance_clock_to(&self, monotonic_ns: i64) {
        self.sources.advance_monotonic_to(monotonic_ns);
    }

    /// Fix the wake set's time wakes again, from the clock now: a landing
    /// after a replayed idle return, whose own fixing saw the clock before
    /// the replay's fast-forward.
    pub(crate) fn refix_wake(&self, turns: &Turns) {
        turns.set_fixed_afters(None);
        self.fix_wake(turns);
    }

    /// The clock's advances no operation accounts for (the scheduler's
    /// passages, virtual wake-set deadlines) not yet on the transcript, in
    /// nanoseconds, now taken (spec 16, *Clock advances*).
    pub(crate) fn take_unrecorded_passage(&self) -> i64 {
        self.sources.take_unrecorded()
    }

    /// Hold the scheduler's passage of time off this Block's clock while
    /// it replays (a seek's landing sets the clock), or let go of it.
    pub(crate) fn hold_passage(&self, held: bool) {
        self.sources.hold_passage(held);
    }

    /// Whether `rel` (beneath `iso/`) is a path this surface serves and
    /// declares `blocking`.
    pub(crate) fn declares_blocking(&self, rel: &Path) -> bool {
        self.route(rel).is_ok()
            && self
                .describe(rel)
                .is_some_and(|descriptor| descriptor.blocking == Some(true))
    }

    /// A declared-blocking read inside a turn (spec 16, *A turn never
    /// waits on a declared wait*): tried once, and absent — its wait timed
    /// out at once — unless it would answer at once. A host stdin line
    /// cannot be tried without taking it, so without a console it is
    /// absent (nothing yet).
    pub(crate) async fn read_without_waiting(&self, rel: &Path) -> Result<Option<Record>, Error> {
        let parts: Vec<&str> = rel.iter().collect();
        if parts == ["stdio", "stdin"] && !self.console_attached {
            return Ok(None);
        }
        // Under `Simulation` virtual time passes only at scheduling points
        // (spec 16), never inside a turn: a wait for any of it is absent.
        if let (true, ["time", "after", ms]) = (self.cell.simulated(), parts.as_slice()) {
            let ms = decimal_argument(ms, "time/after: bad duration")?
                .filter(|ms| *ms <= crate::determinism::MAX_AFTER_MS)
                .ok_or_else(crate::determinism::after_too_long)?;
            return Ok((ms == 0).then(|| Record::parsed(Value::Integer(0))));
        }
        crate::turn::poll_once(self.read(rel)).unwrap_or(Ok(None))
    }

    /// Whether an input is ready before an idle Block waits: a mailbox
    /// event, a shutdown request, or a wake-set watch whose wait completes
    /// on its first poll (taken out of `waits`, marked in `fired`). Every
    /// watch is polled, so each ready one is listed.
    fn ready_inputs(&self, waits: &mut [Option<IdleWait>], fired: &mut [bool]) -> bool {
        let mut ready = self.cell.has_events() || self.cell.shutdown_requested();
        for (wait, fired) in waits.iter_mut().zip(fired.iter_mut()) {
            if wait
                .as_mut()
                .is_some_and(|f| crate::turn::poll_once(f.as_mut()).is_some())
            {
                *wait = None;
                *fired = true;
                ready = true;
            }
        }
        ready
    }

    /// An idle turn-driven Block's wait (spec 16, *The wake set*): until a
    /// mailbox event, a shutdown request, a watch of its wake set, or its
    /// deadline. The watches wait as `iso/watches` watches do, without a
    /// mailbox event. Under the virtual clock (`Seeded`) the deadline and
    /// each `iso/time/after/{ms}` watch (`ms` past now) are time wakes on
    /// the virtual clock: an input already ready wakes at once and advances
    /// nothing; otherwise the wait lasts at most the wall time of the span
    /// to the earliest time wake. A wait that lasted the span fires that
    /// wake, the clock reaching its instant (rounded up to a whole tick);
    /// an input that came sooner advances it by the wall time waited, kept
    /// below the instant (`determinism::seeded_idle_until`). The advance is
    /// recorded on the next
    /// operation line (spec 16, *Clock advances*). Every wake found ready
    /// is listed in
    /// the `woke` it answers. Immediate shutdown ends the wait `cancelled`.
    /// The idle return that armed the wake set: under the virtual clock its
    /// time wakes are fixed now, `ms` past this instant.
    pub(crate) fn fix_wake(&self, turns: &Turns) {
        let Some(now) = self.sources.peek_monotonic() else {
            return;
        };
        let watches = turns.wake().map(|w| w.watches).unwrap_or_default();
        turns.after_instants(|| self.after_instants(&watches, now));
    }

    /// The instant each of `watches` is due when it is `iso/time/after/{ms}`
    /// (`ms` past `now` on the virtual clock), `None` for any other.
    fn after_instants(&self, watches: &[(Path, Value)], now: i64) -> Vec<Option<i64>> {
        watches
            .iter()
            .map(|(at, _)| match self.watch_target(at) {
                Ok(WatchTarget::After(ms)) => {
                    Some(now.saturating_add((ms as i64).saturating_mul(1_000_000)))
                }
                _ => None,
            })
            .collect()
    }

    pub(crate) async fn idle_wait(&self, turns: &Turns) -> Result<IdleExit, Error> {
        self.wait_idle(turns, false).await
    }

    /// The wakes a `step` of the idle held Block begins with (spec 16,
    /// *Controlling turns*): [`Self::idle_wait`] that never waits. Under the
    /// virtual clock, when the Block's wake set holds a time wake of its
    /// own, the clock moves to the earliest (or to a `time` breakpoint
    /// before it, answering [`IdleExit::Held`]) as the wait would, without
    /// the wall time standing in for the span; under `Live` the clock
    /// (standing still while held) is not moved, nor under `Simulation`
    /// (whose clocks move together, at the scheduler's passages), and only
    /// what is due already is found.
    pub(crate) async fn step_wakes(&self, turns: &Turns) -> Result<IdleExit, Error> {
        self.wait_idle(turns, true).await
    }

    async fn wait_idle(&self, turns: &Turns, step: bool) -> Result<IdleExit, Error> {
        let wake = turns.wake();
        let watches = wake.as_ref().map(|w| w.watches.clone()).unwrap_or_default();
        let deadline = wake.as_ref().and_then(|w| w.deadline);
        let mut waits: Vec<Option<IdleWait>> = watches
            .iter()
            .map(|(at, _)| -> Option<IdleWait> {
                Some(match self.watch_target(at) {
                    Ok(target) => {
                        let at = at.clone();
                        let execution = self.execution.clone();
                        Box::pin(async move {
                            // Ready or refused, the watch wakes the Block.
                            let _ = wait_for(target, at, execution).await;
                        })
                    }
                    Err(_) => Box::pin(std::future::ready(())),
                })
            })
            .collect();
        let mut fired = vec![false; waits.len()];
        // The virtual now, under the virtual clock (`None` when live).
        let start = self.sources.peek_monotonic();
        // Under the virtual clock an `iso/time/after/{ms}` watch is a time
        // wake at the virtual instant `ms` past the idle return, kept by the
        // clock below rather than waited on as a sleep. Its instant is fixed
        // once: a wait a hold broke resumes with it.
        let afters: Vec<Option<i64>> = match start {
            Some(now) => turns.after_instants(|| self.after_instants(&watches, now)),
            None => vec![None; watches.len()],
        };
        for (wait, after) in waits.iter_mut().zip(&afters) {
            if after.is_some() {
                *wait = None;
            }
        }
        // Under `Live` an `iso/time/after/{ms}` watch is due at the wall
        // instant `ms` past the first wait after the idle return, fixed
        // then: a wait an observation turn broke resumes with it, so a
        // viewer never delays the wake (spec 16).
        if start.is_none() {
            let now = tokio::time::Instant::now();
            let instants = turns.live_after_instants(|| {
                watches
                    .iter()
                    .map(|(at, _)| match self.watch_target(at) {
                        Ok(WatchTarget::After(ms)) => {
                            Some(now + std::time::Duration::from_millis(ms))
                        }
                        _ => None,
                    })
                    .collect()
            });
            for (wait, at) in waits.iter_mut().zip(instants) {
                if let Some(at) = at {
                    *wait = Some(Box::pin(tokio::time::sleep_until(at)));
                }
            }
        }
        // A `time` breakpoint is a time wake of the runtime's own (spec 16,
        // *Units and breakpoints under determinism*): reached by the wait,
        // it holds the Block idle and wakes no turn.
        let time_break = start.and_then(|_| {
            let (holds, key) = self.cell.holds()?;
            holds.time_break(key)
        });
        // The earliest of the Block's own virtual time wakes (deadline,
        // `time/after`): what the clock advances by. A `time` breakpoint
        // only bounds the wait — the clock moves to it only when it is the
        // instant reached, so a breakpoint never changes what the Block
        // reads (spec 16, *Units and breakpoints under determinism*).
        let own = start.and(afters.iter().flatten().copied().chain(deadline).min());
        let earliest = start.and(own.into_iter().chain(time_break).min());
        // An input already ready wakes the Block at once, advancing nothing.
        let ready = self.ready_inputs(&mut waits, &mut fired);
        // A wait an observation turn broke off resumes from where it began.
        let waited_from = match start {
            Some(now) => turns.idle_started(now, tokio::time::Instant::now()),
            None => tokio::time::Instant::now(),
        };
        // Wall time stands in for the virtual span to the earliest time
        // wake (spec 16, *Turns Under Determinism*): a Seeded idle never
        // spins ahead of its inputs.
        let span = start
            .zip(earliest)
            .map(|(now, at)| at.saturating_sub(now).max(0));
        let wall_deadline = match span {
            Some(span) => Some(waited_from + std::time::Duration::from_nanos(span as u64)),
            None if start.is_none() => deadline.map(|ns| {
                let left = ns.saturating_sub(self.cell.monotonic_nanos()).max(0);
                waited_from + std::time::Duration::from_nanos(left as u64)
            }),
            None => None,
        };
        // A deadline already past answers at once, as a Seeded span of 0
        // does (a sleep to it would wait for the timer's next tick).
        let mut timed_out = span == Some(0)
            || (start.is_none()
                && wall_deadline.is_some_and(|at| at <= tokio::time::Instant::now()))
            // A step reaches the Block's earliest time wake at once: the
            // span has passed, on the virtual clock alone. Not under
            // `Simulation`, whose clocks move together, only at the
            // scheduler's passages of time (spec 16, *Stepping an idle
            // Block*): there a step moves no clock, as under `Live`.
            || (step && !ready && own.is_some() && self.cell.sim().is_none());
        if !ready && !timed_out && !step {
            let any_watch = std::future::poll_fn(|cx| {
                for (wait, fired) in waits.iter_mut().zip(fired.iter_mut()) {
                    if let Some(future) = wait {
                        if future.as_mut().poll(cx).is_ready() {
                            *wait = None;
                            *fired = true;
                            return std::task::Poll::Ready(());
                        }
                    }
                }
                std::task::Poll::Pending
            });
            let sleep = async {
                match wall_deadline {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                _ = self.cell.cancel.cancelled() => {
                    return Err(Error::cancelled("idle wait interrupted by shutdown"));
                }
                () = self.cell.wait_mailbox_or_shutdown() => {}
                () = any_watch => {}
                () = sleep => timed_out = true,
            }
        }
        // The wait reached a `time` breakpoint's instant before any wake of
        // the Block's own.
        let at_break =
            timed_out && time_break.is_some() && earliest == time_break && own != earliest;
        // Deleted (or moved) while the wait slept to it: it is no wake, and
        // the wait goes on where it began, the clock untouched.
        if at_break
            && self
                .cell
                .holds()
                .is_some_and(|(holds, key)| holds.time_break(key) != time_break)
        {
            return Box::pin(self.wait_idle(turns, step)).await;
        }
        // The wait ended: the next counts afresh.
        turns.idle_ended();
        // The virtual clock moves by the wait (spec 16, *Clock advances*):
        // to the breakpoint reached, or by the Block's own time wakes.
        // A step that reached no time wake waited no time: nothing moves.
        let advance_to = match (at_break, step && !timed_out) {
            (_, true) => None,
            (true, false) => time_break,
            (false, false) => own,
        };
        if let (Some(now), Some(at)) = (start, advance_to) {
            let waited = if timed_out {
                i64::MAX
            } else {
                i64::try_from(waited_from.elapsed().as_nanos()).unwrap_or(i64::MAX)
            };
            self.sources
                .advance_monotonic_to(crate::determinism::seeded_idle_until(
                    now, at, waited, ready,
                ));
        }
        let virtual_now = start.and(self.sources.peek_monotonic());
        // The clock reached a `time` breakpoint: the Block's stop hold, idle;
        // what woke with it waits for the release.
        if let (Some(at), Some(now)) = (time_break, virtual_now) {
            if now >= at {
                if let Some((holds, key)) = self.cell.holds() {
                    if holds.hit_time(key) {
                        return Ok(IdleExit::Held);
                    }
                }
            }
        }
        // Every watch ready now is listed, not only the one that fired.
        for ((wait, fired), after) in waits.iter_mut().zip(fired.iter_mut()).zip(&afters) {
            let reached = after.zip(virtual_now).is_some_and(|(at, now)| at <= now);
            if reached
                || wait
                    .as_mut()
                    .is_some_and(|f| crate::turn::poll_once(f.as_mut()).is_some())
            {
                *fired = true;
            }
        }
        let wakes = Wakes {
            mailbox: self.cell.has_events(),
            shutdown: self.cell.shutdown_requested(),
            deadline: match virtual_now {
                Some(now) => deadline.is_some_and(|at| at <= now),
                None => wall_deadline.is_some_and(|at| tokio::time::Instant::now() >= at),
            },
            watches: watches
                .into_iter()
                .zip(fired)
                .filter(|(_, fired)| *fired)
                .map(|((_, tag), _)| tag)
                .collect(),
        };
        Ok(IdleExit::Woke(wakes.to_value()))
    }

    /// An idle turn-driven Block's wakes under `Simulation` (spec 16,
    /// *Turns Under Determinism*), for the scheduler to evaluate: the wake
    /// set in force, its `iso/time/after/{ms}` watches fixed to virtual
    /// instants now (when the Block goes idle).
    pub(crate) fn simulated_idle(self: &Arc<Self>, turns: &Turns) -> Arc<SimIdle> {
        let wake = turns.wake();
        let listed = wake
            .as_ref()
            .map(|wake| wake.watches.clone())
            .unwrap_or_default();
        // Fixed once per idle return: a wait a hold broke keeps them.
        let afters = turns.after_instants(|| self.after_instants(&listed, self.virtual_now()));
        let watches = listed
            .into_iter()
            .zip(afters)
            .map(|((at, tag), after)| {
                // A target refused now (unwired, a peer's, unwatchable)
                // counts as fired, as a refused live wait does.
                let peer = self
                    .watch_route
                    .get()
                    .is_some_and(|route| Self::peer_served(route, &at));
                let wait = match (after, self.watch_target(&at)) {
                    (Some(due), Ok(_)) => Some(SimWait::At(due)),
                    (None, Ok(target)) if !peer => Some(self.simulated_wait(target, &at)),
                    _ => None,
                };
                (tag, wait)
            })
            .collect();
        Arc::new(SimIdle {
            iso: self.clone(),
            watches,
            deadline: wake.and_then(|wake| wake.deadline),
            woke: Mutex::new(None),
        })
    }

    /// Whether a simulated wait is ready at virtual `now`, and how: an
    /// instant by the clock; a target's wait polled once with `waker`.
    /// `None` while it is not.
    fn simulated_ready(
        wait: &SimWait,
        now: i64,
        waker: &std::task::Waker,
    ) -> Option<Result<(), Error>> {
        match wait {
            SimWait::At(at) => (now >= *at).then_some(Ok(())),
            SimWait::Poll(wait) => wait.poll(waker),
        }
    }

    /// Deliver the `ready` event of every simulated `iso/watches` watch
    /// ready at `now`, in arming order (spec 16, step 2). The waits are
    /// polled without the table's lock (a store read may call back into
    /// this surface), and the events are delivered after it is let go
    /// (delivery wakes the scheduler). Evaluation runs only while the Block
    /// is idle, so no cancel of its own races it.
    fn fire_ready_watches(&self, now: i64) {
        let armed: Vec<(u64, SimWait)> = self
            .watches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(|(id, watch)| match &watch.task {
                Arm::Simulated { what, .. } => Some((*id, what.clone())),
                Arm::Task(_) => None,
            })
            .collect();
        let waker = self.scheduler_waker();
        let ready: Vec<(u64, Result<(), Error>)> = armed
            .into_iter()
            .filter_map(|(id, wait)| Some((id, Self::simulated_ready(&wait, now, &waker)?)))
            .collect();
        let fired: Vec<_> = {
            let mut table = self.watches.lock().unwrap_or_else(|e| e.into_inner());
            ready
                .into_iter()
                .filter_map(|(id, outcome)| match table.remove(&id) {
                    Some(ArmedWatch {
                        path,
                        tag,
                        task: Arm::Simulated { charge, .. },
                    }) => Some((id, path, tag, charge, outcome)),
                    _ => None,
                })
                .collect()
        };
        for (id, path, tag, charge, outcome) in fired {
            let error = outcome.err().map(|error| error_map(&error));
            let _ = self.cell.deliver_event_from(
                BlockEvent::Ready { tag, path, error },
                charge,
                Some(EventOrigin::Watch(id)),
            );
        }
    }

    /// Deliver the event of every simulated `iso/timers` timer due at
    /// `now`, earliest first (ties by id), after the table's lock is let go
    /// (spec 16, steps 2 and 4).
    fn fire_due_timers(&self, now: i64) {
        let fired: Vec<_> = {
            let mut table = self.timers.lock().unwrap_or_else(|e| e.into_inner());
            let mut due: Vec<(i64, u64)> = table
                .iter()
                .filter_map(|(id, timer)| match timer {
                    Arm::Simulated { what, .. } if what.at <= now => Some((what.at, *id)),
                    _ => None,
                })
                .collect();
            due.sort_unstable();
            due.into_iter()
                .filter_map(|(_, id)| match table.remove(&id) {
                    Some(Arm::Simulated { what, charge }) => Some((id, what.tag, charge)),
                    _ => None,
                })
                .collect()
        };
        for (id, tag, charge) in fired {
            let _ = self.cell.deliver_event_from(
                BlockEvent::Timer { tag },
                charge,
                Some(EventOrigin::Timer(id)),
            );
        }
    }

    /// The earliest virtual instant a simulated timer or `iso/time/after`
    /// watch is armed for.
    fn next_simulated_instant(&self) -> Option<i64> {
        let timers = self
            .timers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter_map(|timer| match timer {
                Arm::Simulated { what, .. } => Some(what.at),
                Arm::Task(_) => None,
            })
            .min();
        let watches = self
            .watches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter_map(|watch| match &watch.task {
                Arm::Simulated {
                    what: SimWait::At(at),
                    ..
                } => Some(*at),
                _ => None,
            })
            .min();
        timers.into_iter().chain(watches).min()
    }
}

/// An idle turn-driven Block's wakes under `Simulation`, as the scheduler
/// evaluates them (spec 16, *Turns Under Determinism*): its mailbox,
/// shutdown, its wake set's watches and deadline, and its armed
/// `iso/watches`, at its virtual now. The `woke` of the turn a satisfied
/// evaluation begins is fixed then.
pub(crate) struct SimIdle {
    iso: Arc<IsoSurface>,
    /// The wake set's watches, `(tag, wait)` in wake-set order; `None` for
    /// one whose target was refused (it counts as fired).
    watches: Vec<(Value, Option<SimWait>)>,
    deadline: Option<i64>,
    woke: Mutex<Option<Value>>,
}

impl SimIdle {
    /// The `woke` the evaluation that made the Block runnable fixed.
    pub(crate) fn take_woke(&self) -> Option<Value> {
        self.woke.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// Before anything of the instance fires: every idle Block of it whose
    /// clock reached a `time` breakpoint takes its stop hold (spec 16,
    /// *Units and breakpoints under determinism*). Answers whether the
    /// instance is held: then nothing of it fires now — what is due fires
    /// at the release. Taking the hold is a management action: each Block
    /// is granted again without a draw (its hold wake is urgent).
    fn held(&self) -> bool {
        self.iso
            .cell
            .holds()
            .is_some_and(|(holds, _)| holds.hit_due_times())
    }

    /// The instant of its nearest `time` breakpoint, read now: an instant
    /// of the scheduler's step 4 like any other.
    fn time_break(&self) -> Option<i64> {
        let (holds, key) = self.iso.cell.holds()?;
        holds.time_break(key)
    }
}

impl crate::turnstile::IdleWakes for SimIdle {
    fn evaluate(&self) -> bool {
        let iso = &self.iso;
        let now = iso.virtual_now();
        if self.held() {
            return false;
        }
        // A timer already due (the clock passed it while the Block was
        // running or parked on a call) fires as the Block goes idle: a
        // mailbox wake, as an overdue deadline is a wake.
        iso.fire_due_timers(now);
        let shutdown = iso.cell.shutdown_requested();
        let waker = iso.scheduler_waker();
        let watches: Vec<Value> = self
            .watches
            .iter()
            .filter(|(_, wait)| match wait {
                Some(wait) => IsoSurface::simulated_ready(wait, now, &waker).is_some(),
                None => true,
            })
            .map(|(tag, _)| tag.clone())
            .collect();
        let deadline = self.deadline.is_some_and(|at| now >= at);
        // A ready `iso/watches` watch delivers its event now, which is a
        // mailbox wake.
        iso.fire_ready_watches(now);
        let mailbox = iso.cell.has_events();
        if !(mailbox || shutdown || deadline || !watches.is_empty()) {
            return false;
        }
        *self.woke.lock().unwrap_or_else(|e| e.into_inner()) = Some(
            Wakes {
                mailbox,
                shutdown,
                deadline,
                watches,
            }
            .to_value(),
        );
        true
    }

    fn next_span(&self) -> Option<i64> {
        let now = self.iso.virtual_now();
        let waits = self.watches.iter().filter_map(|(_, wait)| match wait {
            Some(SimWait::At(at)) => Some(*at),
            _ => None,
        });
        self.deadline
            .into_iter()
            .chain(waits)
            .chain(self.iso.next_simulated_instant())
            .chain(self.time_break())
            .min()
            .map(|at| at.saturating_sub(now).max(0))
    }

    fn fire_due(&self) {
        let now = self.iso.virtual_now();
        // A `time` breakpoint at this instant, on any Block of the
        // instance, holds the instance first.
        if self.held() {
            return;
        }
        self.iso.fire_due_timers(now);
    }
}

/// `{path, tag}`, as `iso/watches` takes it.
fn watch_request(value: &Value) -> Result<(Path, Value), Error> {
    let Value::Map(map) = value else {
        return Err(Error::invalid_argument("watches: expected {path, tag}"));
    };
    let at = match map.get("path") {
        Some(Value::String(at)) => Path::parse(at)
            .map_err(|e| Error::invalid_argument(format!("watches: bad path: {e}")))?,
        _ => return Err(Error::invalid_argument("watches: missing path")),
    };
    Ok((at, map.get("tag").cloned().unwrap_or(Value::Null)))
}

/// The request a `server/responses/{token}` or `server/cancelled/{token}`
/// component names: only its canonical decimal (`1`, never `01` or `+1`);
/// any other spelling names no request and is `InvalidArgument`.
pub(crate) fn response_token(component: &str) -> Result<u64, Error> {
    structfs_core_store::PathComponent::id_of(component)
        .ok_or_else(|| Error::invalid_argument(format!("bad response token '{component}'")))
}

/// `{ms, tag}`, as `iso/timers` takes it.
fn timer_request(value: &Value) -> Result<(u64, Value), Error> {
    let Value::Map(map) = value else {
        return Err(Error::invalid_argument("timers: expected {ms, tag}"));
    };
    let ms = match map.get("ms") {
        Some(Value::Integer(ms)) if *ms >= 0 => *ms as u64,
        Some(Value::Unsigned(ms)) => *ms,
        _ => return Err(Error::invalid_argument("timers: missing ms")),
    };
    Ok((ms, map.get("tag").cloned().unwrap_or(Value::Null)))
}

/// What a seek's replayed prefix left armed at `iso/timers` and
/// `iso/watches`, reconstructed from the operations the replaying block
/// makes: an acknowledged arm (whose payload the block writes again) adds
/// one, an acknowledged cancel removes it, and an event the block read
/// from its mailbox removes an armed timer or watch it could be: for a
/// watch the oldest with the same tag and path (twins wait identically),
/// for a timer the shortest with the same tag (so what stays armed never
/// fires early). What remains at the handoff is
/// re-armed live ([`IsoSurface::rearm`]), and the terminal mode the last
/// acknowledged `iso/console/tty/mode` write set is set live.
#[derive(Default)]
pub(crate) struct PrefixArms {
    timers: BTreeMap<u64, (u64, Value)>,
    watches: BTreeMap<u64, (Path, Value)>,
    /// A restored simulated time watch's instant, by id.
    due: BTreeMap<u64, i64>,
    /// A restored Block's timer and watch events delivered and not read,
    /// in mailbox order.
    unread: Vec<(EventOrigin, BlockEvent)>,
    /// A restore's reservations, taken when it was planned: for each
    /// timer, each watch, and each unread event (in order).
    timer_charges: BTreeMap<u64, crate::admission::CallCharge>,
    watch_charges: BTreeMap<u64, crate::admission::CallCharge>,
    unread_charges: Vec<crate::admission::CallCharge>,
    next_timer: u64,
    next_watch: u64,
    console_mode: Option<TtyMode>,
    /// The last acknowledged `iso/turn/wake` write (`None` inside: a
    /// clear): the wake set in force at the handoff.
    wake: Option<Option<Value>>,
}

impl PrefixArms {
    /// The wake set the prefix left in force, when it wrote one (`Some(None)`:
    /// it cleared it).
    pub(crate) fn wake_set(&self) -> Option<Option<Value>> {
        self.wake.clone()
    }

    /// A live write the Block made before these arms were armed (a step
    /// of a held fork): a cancel (`iso/timers/<id>` or `iso/watches/<id>`)
    /// of one of them cancels it here, with any event of it not yet read,
    /// as it would have cancelled it armed (cancel wins).
    pub(crate) fn cancel(&mut self, at: &Path) {
        let components: Vec<&str> = at.iter().collect();
        let id = |id: &str| structfs_core_store::PathComponent::id_of(id);
        let origin = match components.as_slice() {
            ["iso", "timers", n] => {
                let Some(n) = id(n) else { return };
                self.timers.remove(&n);
                self.timer_charges.remove(&n);
                EventOrigin::Timer(n)
            }
            ["iso", "watches", n] => {
                let Some(n) = id(n) else { return };
                self.watches.remove(&n);
                self.watch_charges.remove(&n);
                self.due.remove(&n);
                EventOrigin::Watch(n)
            }
            _ => return,
        };
        while let Some(i) = self.unread.iter().position(|(o, _)| *o == origin) {
            self.unread.remove(i);
            if i < self.unread_charges.len() {
                self.unread_charges.remove(i);
            }
        }
    }

    /// One replayed read and the transcript's answer.
    pub(crate) fn observe_read(&mut self, at: &Path, answer: &Result<Option<Record>, Error>) {
        let components: Vec<&str> = at.iter().collect();
        let Ok(Some(record)) = answer else { return };
        let Ok(value) = record.clone().into_value(&structfs_core_store::NoCodec) else {
            return;
        };
        match (components.as_slice(), value) {
            (["iso", "server", "requests"], event) => self.observe_event(&event),
            (["iso", "server", "requests", "pending"], Value::Array(events)) => {
                events.iter().for_each(|event| self.observe_event(event))
            }
            _ => {}
        }
    }

    fn observe_event(&mut self, event: &Value) {
        let field = |key: &str| match event {
            Value::Map(map) => map.get(key).cloned(),
            _ => None,
        };
        let tag = field("tag").unwrap_or(Value::Null);
        // A restored Block's unread events come first in its mailbox, so a
        // replayed read of one takes it: it is delivered again at no
        // handoff.
        let unread = self
            .unread
            .iter()
            .position(|(_, event)| match (field("op"), event) {
                (Some(Value::String(op)), BlockEvent::Timer { tag: t }) => {
                    op == "timer" && *t == tag
                }
                (Some(Value::String(op)), BlockEvent::Ready { path, tag: t, .. }) => {
                    op == "ready"
                        && *t == tag
                        && field("path") == Some(Value::String(path.to_string()))
                }
                _ => false,
            });
        if let Some(i) = unread {
            self.unread.remove(i);
            if i < self.unread_charges.len() {
                self.unread_charges.remove(i);
            }
            return;
        }
        let fired = match field("op") {
            // Of the armed timers with this tag, the shortest is taken to
            // have fired: keeping the longer ones means every re-armed
            // timer's span (waited again in full) is at least the true
            // remainder of some timer still armed, so none fires early.
            Some(Value::String(op)) if op == "timer" => self
                .timers
                .iter()
                .filter(|(_, (_, t))| *t == tag)
                .min_by_key(|(id, (ms, _))| (*ms, **id))
                .map(|(id, _)| *id),
            Some(Value::String(op)) if op == "ready" => {
                let Some(Value::String(at)) = field("path") else {
                    return;
                };
                let Ok(at) = Path::parse(&at) else { return };
                let id = self
                    .watches
                    .iter()
                    .find(|(_, (p, t))| *p == at && *t == tag)
                    .map(|(id, _)| *id);
                if let Some(id) = id {
                    self.watches.remove(&id);
                }
                return;
            }
            _ => None,
        };
        if let Some(id) = fired {
            self.timers.remove(&id);
        }
    }

    /// One replayed write, the payload the block wrote, and the
    /// transcript's acknowledgement.
    pub(crate) fn observe_write(&mut self, at: &Path, data: &Record, answer: &Result<Path, Error>) {
        let Ok(acknowledged) = answer else { return };
        let components: Vec<&str> = at.iter().collect();
        let minted = || {
            let ack: Vec<&str> = acknowledged.iter().collect();
            match ack.as_slice() {
                ["iso", _, id] => structfs_core_store::PathComponent::id_of(id),
                _ => None,
            }
        };
        let value = || data.clone().into_value(&structfs_core_store::NoCodec).ok();
        match components.as_slice() {
            ["iso", "timers"] => {
                let (Some(id), Some(Ok((ms, tag)))) =
                    (minted(), value().map(|v| timer_request(&v)))
                else {
                    return;
                };
                self.next_timer = self.next_timer.max(id.saturating_add(1));
                self.timers.insert(id, (ms, tag));
            }
            ["iso", "watches"] => {
                let (Some(id), Some(Ok((path, tag)))) =
                    (minted(), value().map(|v| watch_request(&v)))
                else {
                    return;
                };
                self.next_watch = self.next_watch.max(id.saturating_add(1));
                self.watches.insert(id, (path, tag));
            }
            ["iso", "timers", id] => {
                if let Some(id) = structfs_core_store::PathComponent::id_of(id) {
                    self.timers.remove(&id);
                }
            }
            ["iso", "watches", id] => {
                if let Some(id) = structfs_core_store::PathComponent::id_of(id) {
                    self.watches.remove(&id);
                }
            }
            ["iso", "console", "tty", "mode"] => {
                if let Some(Ok(mode)) = value().map(|v| TtyMode::from_value(&v)) {
                    self.console_mode = Some(mode);
                }
            }
            ["iso", "turn", "wake"] => {
                if let Some(wake) = value() {
                    self.wake = Some((!wake.is_null()).then_some(wake));
                }
            }
            _ => {}
        }
    }
}

impl IsoSurface {
    /// Serve a read. May park (the mailbox, stdin, `time/after`,
    /// `console/ready`, `console/tty/size/changed/{rev}`, proc
    /// waits), so this is async; the namespace bridges it onto the
    /// block's thread.
    pub async fn read(&self, path: &Path) -> Result<Option<Record>, Error> {
        if path.is_empty() {
            return Ok(Some(Record::parsed(self.directory())));
        }
        self.route(path)?;
        // A lens node: build it, then the rest of the path in it.
        if let Some(depth) = container_of(path) {
            let node = Box::pin(self.read(&path.slice(0, depth))).await?;
            let rest = path.slice(depth, path.len());
            return Ok(node
                .map(|record| record.into_value(&structfs_core_store::NoCodec))
                .transpose()?
                .and_then(|node| node.get(&rest).cloned())
                .map(Record::parsed));
        }
        // Process control (granted capability; `route` refused it
        // ungranted): delegate to the handle store.
        if let (Some("proc"), Some(proc)) = (path.iter().next(), &self.proc) {
            let rel = path.slice(1, path.len());
            return proc.clone().read_detached(&rel).await;
        }
        if &path[0] == "console" {
            let rest: Vec<&str> = path.iter().skip(1).collect();
            return Ok(self.read_console(&rest).await?.map(Record::parsed));
        }
        // `route` refused `turn` to a run-driven Block.
        if let (Some("turn"), Some(turns)) = (path.iter().next(), &self.turns) {
            let rest = path.slice(1, path.len());
            return Ok(turns.node().get(&rest).cloned().map(Record::parsed));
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
            // Every child `meta` describes is named, the observation
            // path (spec 16) included.
            (1, "server") => Some(Value::Map(BTreeMap::from([
                (
                    "cancelled".to_string(),
                    Value::from("read cancelled/{token}: whether the caller gave up"),
                ),
                (
                    "observe".to_string(),
                    Value::from(
                        "read: next observation Request, in an observation turn; \
                         write observe/responses/{token}",
                    ),
                ),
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
            // === the observation path (spec 16) ===
            // Observation Requests, taken only in an observation turn.
            (2, "server") if &path[1] == "observe" => self.cell.take_observation(),
            (3, "server") if &path[1] == "observe" && &path[2] == "pending" => {
                Some(Value::Array(self.cell.take_observations()))
            }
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
                let token = response_token(&path[2])?;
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
            (2, "stdio") if &path[1] == "stdin" && self.console_attached => {
                // The console's queue, shared with `console/rx/{max}`. Once
                // a shutdown is requested (spec 05: the block is asked to
                // stop) the block's input ends: what is queued is still
                // read — a partial line as a last line — and then EOF, for
                // good. Immediate shutdown fails the wait instead.
                if self.input_ended() {
                    return Ok(None);
                }
                if !self.cell.shutdown_requested() {
                    let line = tokio::select! {
                        biased;
                        _ = self.cell.cancel.cancelled() => {
                            return Err(Error::cancelled("stdin read interrupted by shutdown"));
                        }
                        line = self.console.read_line() => Some(line),
                        () = self.cell.wait_shutdown_requested() => None,
                    };
                    if let Some(line) = line {
                        return Ok(line.map(|line| Record::parsed(Value::String(line))));
                    }
                }
                if self.cell.cancel.is_cancelled() {
                    return Err(Error::cancelled("stdin read interrupted by shutdown"));
                }
                let line = self.console.take_last_line();
                if line.is_none() {
                    self.end_input_if_stopping();
                }
                return Ok(line.map(|line| Record::parsed(Value::String(line))));
            }
            (2, "stdio") if &path[1] == "stdin" => {
                // A parked read: the line (or EOF) is awaited on the
                // blocking pool, never on a runtime worker. Immediate
                // shutdown interrupts the wait; a blocking stdin read
                // already in progress cannot be interrupted and finishes
                // on its worker, its line discarded. A graceful request
                // ends the wait as EOF, likewise, and for good; a read
                // after it never starts (so it takes nothing).
                if self.input_ended() {
                    return Ok(None);
                }
                if self.cell.shutdown_requested() {
                    if self.cell.cancel.is_cancelled() {
                        return Err(Error::cancelled("stdin read interrupted by shutdown"));
                    }
                    self.end_input_if_stopping();
                    return Ok(None);
                }
                let stdio = self.stdio.clone();
                let read = crate::turnstile::blocking(move || stdio.read_line());
                let line = tokio::select! {
                    biased;
                    _ = self.cell.cancel.cancelled() => {
                        return Err(Error::cancelled("stdin read interrupted by shutdown"));
                    }
                    line = read => line.map_err(|e| Error::store("iso", "stdin", e.to_string()))?,
                    () = self.cell.wait_shutdown_requested() => {
                        if self.cell.cancel.is_cancelled() {
                            return Err(Error::cancelled("stdin read interrupted by shutdown"));
                        }
                        self.end_input_if_stopping();
                        None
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
                        .map(|id| (id.to_string(), Value::from(ARMED_TIMER)))
                        .collect(),
                ))
            }
            // A pending timer reads as its listing value (read
            // consistency); a fired, cancelled or unknown one is absent.
            // Only the canonical id names one.
            (2, "timers") => structfs_core_store::PathComponent::id_of(&path[1])
                .filter(|id| {
                    self.timers
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(id)
                        .is_some_and(|task| !task.is_finished())
                })
                .map(|_| Value::from(ARMED_TIMER)),
            // === watches ===
            // Armed watches by value: each entry reads back beneath it.
            (1, "watches") => {
                let mut watches = self.watches.lock().unwrap_or_else(|e| e.into_inner());
                watches.retain(|_, watch| !watch.task.is_finished());
                Some(Value::Map(
                    watches
                        .iter()
                        .map(|(id, watch)| (id.to_string(), watch.to_value()))
                        .collect(),
                ))
            }
            (_, "watches") => {
                let watch = structfs_core_store::PathComponent::id_of(&path[1]).and_then(|id| {
                    self.watches
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&id)
                        .filter(|watch| !watch.task.is_finished())
                        .map(ArmedWatch::to_value)
                });
                watch.and_then(|node| node.get(&path.slice(2, path.len())).cloned())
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
                let now = self
                    .sources
                    .now_unix_ns()
                    .unwrap_or_else(crate::determinism::live_unix_ns);
                Some(Value::String(crate::determinism::iso8601_millis(now)))
            }
            (2, "time") if &path[1] == "now_unix_ns" => Some(Value::Integer(
                self.sources
                    .now_unix_ns()
                    .unwrap_or_else(crate::determinism::live_unix_ns),
            )),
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
                Some(Value::String(crate::determinism::uuid_v4(bytes)))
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
        self.route(path)?;
        // Process control (`route` refused it ungranted).
        if let (Some("proc"), Some(proc)) = (path.iter().next(), &self.proc) {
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
                let token = response_token(token)?;
                self.cell.respond(token, value);
                Ok(path.clone())
            }
            // An observation token's answer (spec 16); one the Block was not
            // given in this observation turn is acknowledged and dropped.
            ["server", "observe", "responses", token] => {
                let token = response_token(token)?;
                self.cell.respond_observation(token, value);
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
                let text = value_text(&value);
                match &self.output {
                    // A line parks this block's task for room, never a
                    // runtime worker; immediate shutdown interrupts the
                    // wait, and what the line had not moved is dropped.
                    Some(output) => tokio::select! {
                        () = output.write_parked(text.as_bytes()) => {}
                        _ = self.cell.cancel.cancelled() => {
                            return Err(Error::cancelled("stdout write interrupted by shutdown"));
                        }
                    },
                    None => self.stdio.write_out(&text),
                }
                Ok(path.clone())
            }
            ["stdio", "stderr"] => {
                self.stdio.write_err(&value_text(&value));
                Ok(path.clone())
            }
            ["console", rest @ ..] => {
                self.write_console(rest, value)?;
                Ok(path.clone())
            }
            ["timers"] => {
                // A wall-clock timer delivers from a tokio task no turn
                // governs — arrival order would be the host's, not the
                // seed's. Refused loudly rather than quietly racy, as a
                // `Conflict`: the request is well formed, but does not fit
                // the runtime's current (simulated) mode. A turn-driven
                // block's timer is fired by the scheduler instead, in
                // virtual time (spec 16).
                if self.refuses_simulated_arms() {
                    return Err(Error::conflict(
                        "iso timers: mailbox timers are not supported under \
                         deterministic simulation: their delivery order would \
                         be wall-clock, not seeded",
                    ));
                }
                let (ms, tag) = timer_request(&value)?;
                let charge = self.cell.reserve_timer(&tag)?;
                let id = self.next_timer.fetch_add(1, Ordering::SeqCst);
                if self.simulates_turns() {
                    self.start_simulated_timer(id, ms, tag, charge);
                } else {
                    self.start_timer(id, ms, tag, charge);
                }
                Ok(path!("timers").join(&Path::from_components(vec![id.to_string()])))
            }
            ["timers", id] => {
                // Null-write cancels a timer (idempotent). Cancel wins: a
                // pending timer never fires, and one that fired but whose
                // event the block has not read is withdrawn — so an
                // acknowledged cancel means no event will come.
                if !value.is_null() {
                    return Err(Error::invalid_argument("timers accept only Null (cancel)"));
                }
                // Only the canonical spelling names a timer: `timers/01`
                // is no timer, so it cancels nothing.
                if let Some(id) = structfs_core_store::PathComponent::id_of(id) {
                    let mut timers = self.timers.lock().unwrap_or_else(|e| e.into_inner());
                    match timers.remove(&id) {
                        Some(task) => task.abort(),
                        None => {
                            self.cell.withdraw(EventOrigin::Timer(id));
                        }
                    }
                }
                Ok(path.clone())
            }
            ["watches"] => self.arm_watch(value).await,
            ["turn", "wake"] => match &self.turns {
                Some(turns) => {
                    self.set_wake(turns, value).await?;
                    Ok(path.clone())
                }
                None => Err(Error::not_found(path!("iso").join(path))),
            },
            ["watches", id] => {
                // Null-write cancels a watch (idempotent) and refunds its
                // reservation. Cancel wins: an armed watch never fires,
                // and one that fired but whose event the block has not
                // read is withdrawn.
                if !value.is_null() {
                    return Err(Error::invalid_argument("watches accept only Null (cancel)"));
                }
                if let Some(id) = structfs_core_store::PathComponent::id_of(id) {
                    let mut watches = self.watches.lock().unwrap_or_else(|e| e.into_inner());
                    match watches.remove(&id) {
                        Some(watch) => watch.task.abort(),
                        None => {
                            self.cell.withdraw(EventOrigin::Watch(id));
                        }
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
    use crate::block::{FailurePolicy, ShutdownMode};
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
            turns: None,
        });
        (cell, iso)
    }

    /// The `/iso` surface as a synchronous [`structfs_core_store::Reader`],
    /// for the core-store conformance walk (on a multi-thread runtime).
    struct SyncIso<'a>(&'a IsoSurface);

    impl structfs_core_store::Reader for SyncIso<'_> {
        fn read(&mut self, at: &Path) -> Result<Option<Record>, Error> {
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(self.0.read(at))
            })
        }
    }

    /// Every lens the surface serves by value passes the core-store
    /// read-consistency walk: each key or index of a map or array it reads
    /// reads back the same beneath it — container values such as
    /// `self/args`, a declared `self/interface`, `capabilities`,
    /// `execution/budget` and `meta` included. (Listings that describe a
    /// child that parks, consumes or samples afresh — `server`, `time`,
    /// `random`, `stdio`, `execution`, `console` — hold descriptions by
    /// design.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn value_lenses_pass_the_read_consistency_walk() {
        let env = BTreeMap::from([("HOME".to_string(), "/h".to_string())]);
        let (_cell, iso) = surface_with(Arc::new(NullStdio), env, vec!["a".into(), "b".into()]);
        iso.write(
            &path!("self/interface"),
            Value::Map(BTreeMap::from([
                ("x".to_string(), Value::Integer(1)),
                (
                    "paths".to_string(),
                    Value::Array(vec![Value::from("a/b"), Value::Null]),
                ),
                ("a b".to_string(), Value::Bool(true)),
            ])),
        )
        .await
        .unwrap();
        iso.write(&path!("watches"), watch("iso/time/after/60000", "w"))
            .await
            .unwrap();
        for tag in ["a", "b"] {
            iso.write(&path!("timers"), timer(60000, tag))
                .await
                .unwrap();
        }
        for root in [
            "self",
            "capabilities",
            "execution/budget",
            "meta",
            "shutdown",
            "env",
            "watches",
            "timers",
            "console/tty",
        ] {
            structfs_core_store::conformance::check_read_consistency(
                &mut SyncIso(&iso),
                &Path::parse(root).unwrap(),
                6,
            );
        }
        assert_eq!(
            read_value(&iso, &path!("self/args/1")).await,
            Some(Value::from("b"))
        );
        assert_eq!(
            read_value(&iso, &path!("self/interface/paths/0")).await,
            Some(Value::from("a/b"))
        );
        // Beneath a scalar or a parking or consuming path stays refused.
        for at in ["self/id/x", "server/requests/pending/0", "time/after/5/x"] {
            let err = iso.read(&Path::parse(at).unwrap()).await.unwrap_err();
            assert!(matches!(err, Error::NoRoute { .. }), "{at}: {err}");
        }
    }

    /// `server` lists every child its `meta` templates describe — the
    /// observation path (spec 16) and `cancelled` included — and nothing
    /// else.
    #[tokio::test]
    async fn the_server_listing_names_every_described_child() {
        let (_cell, iso) = surface();
        let Some(Value::Map(meta)) = read_value(&iso, &path!("meta")).await else {
            panic!("meta is a map");
        };
        let described: std::collections::BTreeSet<&str> = meta
            .keys()
            .filter_map(|template| template.strip_prefix("server/"))
            .map(|rest| rest.split('/').next().unwrap())
            .collect();
        let Some(Value::Map(listing)) = read_value(&iso, &path!("server")).await else {
            panic!("server is a map");
        };
        let listed: std::collections::BTreeSet<&str> = listing.keys().map(String::as_str).collect();
        assert_eq!(listed, described);
        assert!(listed.contains("observe"));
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
            cell: cell.clone(),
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
            turns: None,
        });
        let mut rendered = Vec::new();
        // The callers of requests the op list sends (kept, so each stays
        // in flight until answered).
        let mut callers = Vec::new();
        for op in &ops {
            // Set-up, not lines: a request sent to the block, or waiting
            // for the armed timers to fire.
            match op["op"].as_str().unwrap() {
                "enqueue" => {
                    let data = structfs_serde_store::MultiCodec::standard()
                        .decode(
                            &bytes::Bytes::from(op["data"].as_str().unwrap().to_string()),
                            &structfs_core_store::Format::JSON,
                        )
                        .unwrap();
                    let at = Path::parse(op["path"].as_str().unwrap()).unwrap();
                    callers.push(Box::pin(cell.enqueue("read", at, data)));
                    continue;
                }
                // Until everything armed at the listing (`timers`,
                // `watches`) has fired — left its table and posted its
                // event, under the table's lock — so what is sent next is
                // queued after it, however late this thread wakes.
                "settle" => {
                    let at = Path::parse(op["path"].as_str().unwrap()).unwrap();
                    let rel = at.strip_prefix(&path!("iso")).expect("an iso path");
                    tokio::time::timeout(std::time::Duration::from_secs(10), async {
                        while !matches!(
                            read_value(&iso, &rel).await,
                            Some(Value::Map(ref armed)) if armed.is_empty()
                        ) {
                            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                        }
                    })
                    .await
                    .expect("the armed timers fired");
                    continue;
                }
                _ => {}
            }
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
                payload: None,
                stamp: None,
                advance_ns: None,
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
        drop(callers);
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
            turns: None,
        });
        let value = Value::Map(BTreeMap::from([("ms".into(), Value::Integer(1))]));
        let err = iso.write(&path!("timers"), value).await.unwrap_err();
        assert!(matches!(err, Error::Conflict { .. }), "{err}");
    }

    /// A simulated timer the clock passed while its Block was not idle
    /// (running, or parked on a call while virtual time advanced) fires as
    /// the Block goes idle: the evaluation of its wakes delivers it, a
    /// mailbox wake, without waiting for the scheduler's next advance.
    #[tokio::test]
    async fn an_overdue_simulated_timer_fires_when_its_block_goes_idle() {
        use crate::turnstile::IdleWakes as _;
        let mut cell = BlockCell::new("test", FailurePolicy::FailFast);
        cell.attach_simulation("test", crate::turnstile::Turnstile::new(7));
        let cell = Arc::new(cell);
        let sources = crate::determinism::Determinism::Simulation { seed: 7 }.sources_for("test");
        let clock = sources.shared_clock().unwrap();
        let turns = Arc::new(Turns::new("ticks".into()));
        let iso = Arc::new(IsoSurface::new(IsoConfig {
            cell: cell.clone(),
            log: Arc::new(StderrLog),
            stdio: Arc::new(ScriptedStdio::interactive()),
            env: Arc::new(BTreeMap::new()),
            args: Arc::new(Vec::new()),
            proc: None,
            handle: tokio::runtime::Handle::current(),
            sources,
            capabilities: Vec::new(),
            calls: crate::CallBudget::shared(Default::default()),
            execution: None,
            turns: Some(turns.clone()),
        }));
        iso.write(&path!("timers"), timer(5, "t")).await.unwrap();
        clock.advance_ns(20_000_000);
        let idle = iso.simulated_idle(&turns);
        assert!(idle.evaluate(), "the overdue timer is a wake");
        let woke = idle.take_woke().unwrap();
        assert_eq!(woke.get(&path!("mailbox")), Some(&Value::Bool(true)));
        assert_eq!(
            cell.pending_events()
                .into_iter()
                .map(|event| event.to_value())
                .collect::<Vec<_>>(),
            vec![event("timer", "t", None)]
        );
    }

    /// A turn-driven Block under simulation is admitted timers and watches
    /// (spec 16, *Turns Under Determinism*): armed with no background task,
    /// listed as live ones are, refunded on cancel, and fired by the
    /// scheduler's evaluation once virtual time reaches them.
    #[tokio::test]
    async fn a_simulated_turn_driven_block_arms_timers_and_watches_for_the_scheduler() {
        use crate::turnstile::IdleWakes as _;
        let mut cell = BlockCell::new("test", FailurePolicy::FailFast);
        cell.attach_simulation("test", crate::turnstile::Turnstile::new(7));
        let cell = Arc::new(cell);
        let sources = crate::determinism::Determinism::Simulation { seed: 7 }.sources_for("test");
        let clock = sources.shared_clock().unwrap();
        let turns = Arc::new(Turns::new("ticks".into()));
        let iso = Arc::new(IsoSurface::new(IsoConfig {
            cell: cell.clone(),
            log: Arc::new(StderrLog),
            stdio: Arc::new(ScriptedStdio::interactive()),
            env: Arc::new(BTreeMap::new()),
            args: Arc::new(Vec::new()),
            proc: None,
            handle: tokio::runtime::Handle::current(),
            sources,
            capabilities: Vec::new(),
            calls: crate::CallBudget::shared(Default::default()),
            execution: None,
            turns: Some(turns.clone()),
        }));
        let armed = iso.write(&path!("timers"), timer(30, "t")).await.unwrap();
        assert_eq!(armed, path!("timers/0"));
        iso.write(&path!("timers"), timer(5, "gone")).await.unwrap();
        let watched = iso
            .write(&path!("watches"), watch("iso/time/after/20", "w"))
            .await
            .unwrap();
        assert_eq!(watched, path!("watches/0"));
        assert_eq!(
            read_value(&iso, &path!("timers/0")).await,
            Some(Value::from(ARMED_TIMER))
        );
        assert!(read_value(&iso, &path!("watches/0/path")).await.is_some());
        // A cancelled one never fires.
        iso.write(&path!("timers/1"), Value::Null).await.unwrap();
        assert_eq!(read_value(&iso, &path!("timers/1")).await, None);

        // Nothing is due before virtual time passes; the earliest instant
        // is the watch's.
        let idle = iso.simulated_idle(&turns);
        assert!(!idle.evaluate());
        assert_eq!(idle.next_span(), Some(20_000_000));
        clock.advance_ns(20_000_000);
        idle.fire_due();
        assert!(idle.evaluate(), "the watch fired: a mailbox wake");
        assert_eq!(read_value(&iso, &path!("watches/0")).await, None);
        let woke = idle.take_woke().unwrap();
        assert_eq!(woke.get(&path!("mailbox")), Some(&Value::Bool(true)));
        assert_eq!(cell.pending_events().len(), 1);
        assert_eq!(idle.next_span(), Some(10_000_000));
        clock.advance_ns(10_000_000);
        idle.fire_due();
        assert_eq!(read_value(&iso, &path!("timers/0")).await, None);
        assert_eq!(
            cell.pending_events()
                .into_iter()
                .map(|event| event.to_value())
                .collect::<Vec<_>>(),
            vec![event("timer", "t", None)]
        );
        assert_eq!(idle.next_span(), None);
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
        // A pending timer reads as its listing value; only at its
        // canonical id, and not once cancelled.
        assert_eq!(
            read_value(&iso, &timer).await,
            Some(Value::from(ARMED_TIMER))
        );
        assert_eq!(read_value(&iso, &padded).await, None);
        iso.write(&timer, Value::Null).await.unwrap();
        assert_eq!(read_value(&iso, &timer).await, None);
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while cell.events.usage().calls != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    /// A request is addressed only by its canonical token: `01` names no
    /// request, so it is refused and leaves request 1 pending.
    #[tokio::test]
    async fn only_the_canonical_response_token_answers() {
        let (cell, iso) = surface();
        let _first = cell.enqueue("read", path!("a"), Value::Null);
        let second = cell.enqueue("read", path!("b"), Value::Null);
        // (`+1` is no path component, so it never reaches the surface.)
        for alias in ["01".to_string(), "001".to_string()] {
            let responses =
                path!("server/responses").join(&Path::from_components(vec![alias.clone()]));
            let err = iso.write(&responses, Value::from(1i64)).await.unwrap_err();
            assert!(
                matches!(err, Error::InvalidArgument { .. }),
                "{alias}: {err}"
            );
            let cancelled =
                path!("server/cancelled").join(&Path::from_components(vec![alias.clone()]));
            let err = iso.read(&cancelled).await.unwrap_err();
            assert!(
                matches!(err, Error::InvalidArgument { .. }),
                "{alias}: {err}"
            );
        }
        assert_eq!(
            read_value(&iso, &path!("server/cancelled/1")).await,
            Some(Value::Bool(false))
        );
        iso.write(&path!("server/responses/1"), Value::from(7i64))
            .await
            .unwrap();
        assert_eq!(second.await.unwrap(), Value::from(7i64));
    }

    /// A timer reserves the envelope it will deliver (`{op, tag}`), as
    /// signals and watches do, not its bare tag.
    #[tokio::test]
    async fn timers_reserve_their_delivered_envelope() {
        let (cell, iso) = surface();
        let tag = Value::from("t");
        let value = Value::Map(BTreeMap::from([
            ("ms".into(), Value::Integer(60000)),
            ("tag".into(), tag.clone()),
        ]));
        let timer = iso.write(&path!("timers"), value).await.unwrap();
        let charged = cell.events.usage().bytes;
        let probe = BlockCell::new("probe", FailurePolicy::FailFast);
        let _envelope = probe
            .reserve_event(&BlockEvent::Timer { tag: tag.clone() }.to_value())
            .unwrap();
        assert_eq!(charged, probe.events.usage().bytes);
        let probe = BlockCell::new("probe", FailurePolicy::FailFast);
        let _bare = probe.reserve_event(&tag).unwrap();
        assert!(charged > probe.events.usage().bytes, "{charged}");
        iso.write(&timer, Value::Null).await.unwrap();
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

        // Non-strings print as canonical JSON, as the browser host prints
        // them — never as Rust's Debug form (`Integer(5)`).
        let map = Value::Map(BTreeMap::from([
            ("b".to_string(), Value::Bool(true)),
            (
                "a".to_string(),
                Value::Array(vec![Value::Null, Value::Float(1.5)]),
            ),
        ]));
        for value in [Value::Integer(5), Value::Bool(true), Value::Null, map] {
            iso.write(&path!("stdio/stdout"), value).await.unwrap();
        }
        assert_eq!(
            scripted.output(),
            r#"out!err!5truenull{"a":[null,1.5],"b":true}"#
        );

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

    /// A stdout line waiting for room parks the block's task, not a
    /// runtime thread: on a one-thread runtime other work still runs,
    /// immediate shutdown interrupts it, and the output stays usable.
    #[tokio::test]
    async fn a_parked_stdout_write_is_cancelled_by_shutdown() {
        let scripted = ScriptedStdio::interactive();
        let output = scripted.console_output().unwrap();
        output.hold(true);
        let (cell, iso) = surface_with(Arc::new(scripted.clone()), BTreeMap::new(), Vec::new());
        let iso = Arc::new(iso);
        let line = "x".repeat(CONSOLE_BUFFER + 1);
        let writer = {
            let iso = iso.clone();
            tokio::spawn(async move { iso.write(&path!("stdio/stdout"), Value::from(line)).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!writer.is_finished(), "the line had no room to finish");
        cell.cancel.cancel();
        let err = tokio::time::timeout(std::time::Duration::from_secs(5), writer)
            .await
            .expect("shutdown interrupted the stdout wait")
            .unwrap()
            .unwrap_err();
        assert!(err.is_cancelled(), "{err}");
        output.hold(false);
        assert_eq!(scripted.output_bytes().len(), CONSOLE_BUFFER);
        output.try_write(b"!").unwrap();
    }

    /// An idle Block's inputs are checked before it waits (spec 16, *Turns
    /// Under Determinism*): a pending mailbox event, a shutdown request and
    /// a watch ready on its first poll each count, so the Block wakes with
    /// no wait and no clock advance.
    #[tokio::test]
    async fn ready_inputs_are_found_before_an_idle_waits() {
        let (_, iso) = surface();
        let pending = || -> IdleWait { Box::pin(std::future::pending()) };
        let mut waits = vec![Some(pending())];
        let mut fired = vec![false];
        assert!(!iso.ready_inputs(&mut waits, &mut fired));

        let mut waits = vec![
            Some(pending()),
            Some(Box::pin(std::future::ready(())) as IdleWait),
        ];
        let mut fired = vec![false, false];
        assert!(iso.ready_inputs(&mut waits, &mut fired));
        assert_eq!(fired, [false, true]);
        assert!(waits[0].is_some() && waits[1].is_none());

        let (cell, iso) = surface();
        iso.write(
            &path!("timers"),
            Value::Map(BTreeMap::from([("ms".to_string(), Value::Integer(1))])),
        )
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !cell.has_events() {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the timer fired");
        assert!(iso.ready_inputs(&mut [], &mut []));

        let (cell, iso) = surface();
        assert!(!iso.ready_inputs(&mut [], &mut []));
        cell.request_shutdown(ShutdownMode::Graceful);
        assert!(iso.ready_inputs(&mut [], &mut []));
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
        // Every descriptor says whether a read consumes; of the parking
        // reads, only time/after is watchable (blocking, not consuming).
        let flag = |at: &str, field: &str| {
            map.get(at)
                .and_then(|d| d.get(&Path::parse(field).unwrap()))
                .cloned()
        };
        for at in map.keys() {
            assert!(
                matches!(flag(at, "consuming"), Some(Value::Bool(_))),
                "{at}"
            );
        }
        for consuming in ["server/requests", "server/requests/pending", "stdio/stdin"] {
            assert_eq!(flag(consuming, "consuming"), Some(Value::Bool(true)));
        }
        assert_eq!(
            flag("time/after/{ms}", "consuming"),
            Some(Value::Bool(false))
        );
        for at in ["watches", "watches/{id}"] {
            assert_eq!(flag(at, "readable"), Some(Value::Bool(true)), "{at}");
            assert_eq!(flag(at, "writable"), Some(Value::Bool(true)), "{at}");
        }
    }

    fn watch(at: &str, tag: &str) -> Value {
        Value::Map(BTreeMap::from([
            ("path".to_string(), Value::from(at)),
            ("tag".to_string(), Value::from(tag)),
        ]))
    }

    async fn refunded(cell: &BlockCell) {
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while cell.events.usage().calls != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the watch's reservation was refunded");
    }

    #[tokio::test]
    async fn a_time_after_watch_fires_once_and_is_gone() {
        let (cell, iso) = surface();
        let armed = iso
            .write(&path!("watches"), watch("iso/time/after/5", "tick"))
            .await
            .unwrap();
        assert_eq!(armed, path!("watches/0"));
        let event = cell.next_event().await.unwrap().unwrap();
        assert_eq!(
            event.to_value(),
            Value::Map(BTreeMap::from([
                ("op".to_string(), Value::from("ready")),
                ("tag".to_string(), Value::from("tick")),
                ("path".to_string(), Value::from("iso/time/after/5")),
            ]))
        );
        // One-shot: the id is gone, and nothing else arrives.
        assert_eq!(read_value(&iso, &armed).await, None);
        assert_eq!(
            read_value(&iso, &path!("watches")).await,
            Some(Value::map())
        );
        assert_eq!(cell.events.usage().calls, 0);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(cell.pending_events().is_empty());
    }

    #[tokio::test]
    async fn an_armed_watch_reads_back_and_cancel_refunds_it() {
        let (cell, iso) = surface();
        let armed = iso
            .write(&path!("watches"), watch("iso/time/after/60000", "late"))
            .await
            .unwrap();
        assert_eq!(cell.events.usage().calls, 1);
        let expected = Value::Map(BTreeMap::from([
            ("path".to_string(), Value::from("iso/time/after/60000")),
            ("tag".to_string(), Value::from("late")),
        ]));
        assert_eq!(read_value(&iso, &armed).await, Some(expected.clone()));
        assert_eq!(
            read_value(&iso, &armed.join(&path!("tag"))).await,
            Some(Value::from("late"))
        );
        assert_eq!(
            read_value(&iso, &path!("watches")).await,
            Some(Value::Map(BTreeMap::from([("0".to_string(), expected)])))
        );
        // Only the canonical id names it.
        iso.write(&path!("watches/00"), Value::Null).await.unwrap();
        assert_eq!(cell.events.usage().calls, 1);
        let err = iso.write(&armed, Value::from("x")).await.unwrap_err();
        assert!(matches!(err, Error::InvalidArgument { .. }), "{err}");
        iso.write(&armed, Value::Null).await.unwrap();
        // Idempotent.
        iso.write(&armed, Value::Null).await.unwrap();
        refunded(&cell).await;
        assert_eq!(read_value(&iso, &armed).await, None);
        assert!(cell.pending_events().is_empty());
    }

    #[tokio::test]
    async fn a_cancelled_watch_never_fires() {
        let (cell, iso) = surface();
        let armed = iso
            .write(&path!("watches"), watch("iso/time/after/30", "never"))
            .await
            .unwrap();
        iso.write(&armed, Value::Null).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert!(cell.pending_events().is_empty());
        assert_eq!(cell.events.usage().calls, 0);
    }

    #[tokio::test]
    async fn an_exhausted_event_budget_refuses_the_arm_as_overloaded() {
        let (cell, iso) = surface();
        cell.events.set_limits(
            crate::CallLimits::default()
                .with_calls(1)
                .with_calls_per_block(1),
        );
        iso.write(&path!("watches"), watch("iso/time/after/60000", "a"))
            .await
            .unwrap();
        let err = iso
            .write(&path!("watches"), watch("iso/time/after/60000", "b"))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Overloaded { .. }), "{err}");
        // The armed watch still holds its slot: delivery cannot be crowded out.
        assert!(cell.deliver_signal("full", Value::Null).is_err());
    }

    #[tokio::test]
    async fn unwatchable_targets_are_invalid_arguments() {
        let (cell, iso) = surface();
        // Each refusal names its reason, from the surface's own meta.
        for (at, reason) in [
            ("iso/stdio/stdin", "its meta declares it consuming"),
            ("iso/time/now", "its meta does not declare it blocking"),
            ("iso/time/after", "the target declares no meta"),
            ("iso", "the target declares no meta"),
        ] {
            let err = iso
                .write(&path!("watches"), watch(at, "t"))
                .await
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("invalid argument: watches: {at} is not watchable: {reason}")
            );
        }
        for value in [
            watch("iso/server/requests", "t"),
            watch("iso/stdio/stdin", "t"),
            watch("iso/time/after/soon", "t"),
            watch("iso/time/after/99999999999999999999999", "t"),
            watch("", "t"),
            Value::Map(BTreeMap::from([("tag".to_string(), Value::from("t"))])),
            Value::from("services/net/ready"),
        ] {
            let err = iso
                .write(&path!("watches"), value.clone())
                .await
                .unwrap_err();
            assert!(
                matches!(err, Error::InvalidArgument { .. }),
                "{value:?}: {err}"
            );
        }
        assert_eq!(cell.events.usage().calls, 0);
    }

    /// A surface with no routing has nothing wired: a well-formed target
    /// is refused as the direct read would be, before anything is reserved.
    #[tokio::test]
    async fn unrouted_targets_are_permission_denied() {
        let (cell, iso) = surface();
        for at in [
            "services/net/ready",
            "services/net/conns/1/ready/read",
            "services/kv/value",
            "services/net/ready/read/more",
        ] {
            let err = iso
                .write(&path!("watches"), watch(at, "t"))
                .await
                .unwrap_err();
            assert!(matches!(err, Error::PermissionDenied { .. }), "{at}: {err}");
        }
        assert_eq!(cell.events.usage().calls, 0);
    }

    #[tokio::test]
    async fn shutdown_cancels_watches() {
        let (cell, iso) = surface();
        let armed = iso
            .write(&path!("watches"), watch("iso/time/after/60000", "t"))
            .await
            .unwrap();
        cell.cancel.cancel();
        refunded(&cell).await;
        assert_eq!(read_value(&iso, &armed).await, None);
        assert!(cell.pending_events().is_empty());
    }

    #[tokio::test]
    async fn watches_are_cancelled_when_the_surface_is_dropped() {
        let (cell, iso) = surface();
        iso.write(&path!("watches"), watch("iso/time/after/60000", "t"))
            .await
            .unwrap();
        assert_eq!(cell.events.usage().calls, 1);
        drop(iso);
        refunded(&cell).await;
    }

    fn timer(ms: i64, tag: &str) -> Value {
        Value::Map(BTreeMap::from([
            ("ms".to_string(), Value::from(ms)),
            ("tag".to_string(), Value::from(tag)),
        ]))
    }

    fn event(op: &str, tag: &str, at: Option<&str>) -> Value {
        let mut map = BTreeMap::from([
            ("op".to_string(), Value::from(op)),
            ("tag".to_string(), Value::from(tag)),
        ]);
        if let Some(at) = at {
            map.insert("path".to_string(), Value::from(at));
        }
        Value::Map(map)
    }

    /// The prefix's arms, cancels and delivered events reduce to what was
    /// left armed, and re-arming restores exactly that under the same ids.
    #[tokio::test]
    async fn a_prefix_leaves_armed_what_it_neither_saw_fire_nor_cancelled() {
        let mut arms = PrefixArms::default();
        let wrote = |arms: &mut PrefixArms, at: &str, data: Value, ack: Result<&str, Error>| {
            arms.observe_write(
                &Path::parse(at).unwrap(),
                &Record::parsed(data),
                &ack.map(|ack| Path::parse(ack).unwrap()),
            );
        };
        let read = |arms: &mut PrefixArms, at: &str, answer: Option<Value>| {
            arms.observe_read(&Path::parse(at).unwrap(), &Ok(answer.map(Record::parsed)));
        };
        let far = "iso/time/after/60000";
        // Watches 0..=4 (two twins), timers 0..=2.
        for (id, tag) in ["a", "twin", "twin", "gone", "kept"].iter().enumerate() {
            wrote(
                &mut arms,
                "iso/watches",
                watch(far, tag),
                Ok(&format!("iso/watches/{id}")),
            );
        }
        for (id, tag) in ["t", "t", "u"].iter().enumerate() {
            wrote(
                &mut arms,
                "iso/timers",
                timer(60000, tag),
                Ok(&format!("iso/timers/{id}")),
            );
        }
        // Refused arms and malformed acknowledgements arm nothing.
        wrote(
            &mut arms,
            "iso/watches",
            watch(far, "refused"),
            Err(Error::overloaded("full")),
        );
        wrote(
            &mut arms,
            "iso/watches",
            watch(far, "odd"),
            Ok("iso/watches/07"),
        );
        wrote(
            &mut arms,
            "iso/timers",
            Value::from("junk"),
            Ok("iso/timers/9"),
        );
        // A cancel (only its canonical id names it), events read one at a
        // time and in a pending drain; twins fire oldest first.
        wrote(
            &mut arms,
            "iso/watches/03",
            Value::Null,
            Ok("iso/watches/03"),
        );
        wrote(&mut arms, "iso/watches/3", Value::Null, Ok("iso/watches/3"));
        wrote(&mut arms, "iso/timers/2", Value::Null, Ok("iso/timers/2"));
        read(
            &mut arms,
            "iso/server/requests",
            Some(event("ready", "a", Some(far))),
        );
        read(
            &mut arms,
            "iso/server/requests/pending",
            Some(Value::Array(vec![
                event("ready", "twin", Some(far)),
                event("timer", "t", None),
                // Matches nothing armed: a different path, an unparsable
                // one, an unknown op, a non-event.
                event("ready", "kept", Some("iso/time/after/1")),
                event("ready", "kept", Some("//")),
                event("signal", "kept", None),
                Value::from("noise"),
            ])),
        );
        read(&mut arms, "iso/time/now", Some(Value::from("x")));
        read(&mut arms, "iso/server/requests", None);
        assert_eq!(arms.watches.keys().copied().collect::<Vec<_>>(), [2, 4]);
        assert_eq!(arms.timers.keys().copied().collect::<Vec<_>>(), [1]);
        assert_eq!((arms.next_watch, arms.next_timer), (5, 3));

        let (cell, iso) = surface();
        iso.rearm(arms);
        assert_eq!(cell.events.usage().calls, 3);
        let listing = read_value(&iso, &path!("watches")).await.unwrap();
        assert_eq!(listing.get(&path!("2/tag")), Some(&Value::from("twin")));
        assert_eq!(listing.get(&path!("4/tag")), Some(&Value::from("kept")));
        assert_eq!(
            read_value(&iso, &path!("timers/1")).await,
            Some(Value::from(ARMED_TIMER))
        );
        assert!(read_value(&iso, &path!("timers/2")).await.is_none());
        assert!(read_value(&iso, &path!("timers"))
            .await
            .unwrap()
            .get(&path!("1"))
            .is_some());
        // New ids continue past every id the prefix minted.
        assert_eq!(
            iso.write(&path!("watches"), watch(far, "n")).await.unwrap(),
            path!("watches/5")
        );
        assert_eq!(
            iso.write(&path!("timers"), timer(60000, "n"))
                .await
                .unwrap(),
            path!("timers/3")
        );
    }

    /// A restored Block that replays on from its checkpoint (spec 16,
    /// `replay` with `until`) reads the events its checkpoint held unread
    /// first: a replayed read of one takes it, not an armed timer or watch
    /// with the same tag, so it is not delivered again at the handoff and
    /// the armed one stays armed.
    #[test]
    fn a_replayed_read_takes_a_restored_unread_event_first() {
        let far = "iso/time/after/60000";
        let mut arms = PrefixArms::default();
        arms.timers.insert(0, (60000, Value::from("t")));
        arms.watches
            .insert(1, (Path::parse(far).unwrap(), Value::from("w")));
        arms.unread.push((
            EventOrigin::Timer(5),
            BlockEvent::Timer {
                tag: Value::from("t"),
            },
        ));
        arms.unread.push((
            EventOrigin::Watch(6),
            BlockEvent::Ready {
                tag: Value::from("w"),
                path: Path::parse(far).unwrap(),
                error: None,
            },
        ));
        let read = |arms: &mut PrefixArms, event: Value| {
            arms.observe_read(
                &path!("iso/server/requests"),
                &Ok(Some(Record::parsed(event))),
            );
        };
        read(&mut arms, event("timer", "t", None));
        read(&mut arms, event("ready", "w", Some(far)));
        assert!(arms.unread.is_empty());
        assert_eq!(arms.timers.keys().copied().collect::<Vec<_>>(), [0]);
        assert_eq!(arms.watches.keys().copied().collect::<Vec<_>>(), [1]);
        // With the unread ones taken, the next reads fire the armed ones.
        read(&mut arms, event("timer", "t", None));
        read(&mut arms, event("ready", "w", Some(far)));
        assert!(arms.timers.is_empty() && arms.watches.is_empty());
    }

    /// Cancel wins exactly: cancelling a timer (or watch) after it fired
    /// withdraws its queued event, so no event comes — and a seek's prefix
    /// reduction, which drops the timer at the cancel, does not credit
    /// that event to a sibling with the same tag, which stays armed.
    #[tokio::test]
    async fn a_cancel_after_its_timer_fired_withdraws_the_event() {
        let (cell, iso) = surface();
        let mut arms = PrefixArms::default();
        for ms in [10, 60000] {
            let at = iso.write(&path!("timers"), timer(ms, "t")).await.unwrap();
            arms.observe_write(
                &path!("iso/timers"),
                &Record::parsed(timer(ms, "t")),
                &Ok(path!("iso").join(&at)),
            );
        }
        let watch_at = iso
            .write(&path!("watches"), watch("iso/time/after/10", "w"))
            .await
            .unwrap();
        // Timer 0 and the watch fire: their events are queued, and they are
        // no longer listed. Waited for, not slept for: a loaded host may
        // take well past their 10 ms to run them. Both must have fired —
        // cancelling one still armed aborts its task, whose reservation is
        // refunded only as the task is dropped, not by the cancel itself.
        let only_one = Some(Value::Map(BTreeMap::from([(
            "1".to_string(),
            Value::from(ARMED_TIMER),
        )])));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while read_value(&iso, &path!("timers")).await != only_one
            || read_value(&iso, &path!("watches")).await != Some(Value::map())
        {
            assert!(
                std::time::Instant::now() < deadline,
                "timer 0 and the watch never fired"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(cell.events.usage().calls, 3);
        for at in [path!("timers/0"), watch_at] {
            let answer = iso.write(&at, Value::Null).await;
            arms.observe_write(
                &path!("iso").join(&at),
                &Record::parsed(Value::Null),
                &answer.map(|wrote| path!("iso").join(&wrote)),
            );
        }
        // Withdrawn, their reservations refunded: no event comes.
        let pending = read_value(&iso, &path!("server/requests/pending"))
            .await
            .unwrap();
        assert_eq!(pending, Value::Array(Vec::new()));
        assert_eq!(cell.events.usage().calls, 1);
        arms.observe_read(
            &path!("iso/server/requests/pending"),
            &Ok(Some(Record::parsed(pending))),
        );
        // The seek re-arms the sibling: nothing was credited to it.
        assert_eq!(
            arms.timers.into_iter().collect::<Vec<_>>(),
            [(1, (60000, Value::from("t")))]
        );
    }

    /// Spec 16 (semantics R2-1, R2-2, R2-3): the timer and watch events a
    /// Block was delivered and had not read cross a restore in mailbox
    /// order — `[timer 3, watch 1, timer 1]` comes back so, not sorted or
    /// grouped by kind — a watch's error with it; and a restore whose
    /// events a limit refuses fails with that limit's error.
    #[tokio::test]
    async fn unread_events_cross_a_restore_in_mailbox_order() {
        let (cell, iso) = surface();
        let error = Value::Map(BTreeMap::from([(
            "type".to_string(),
            Value::from("forbidden"),
        )]));
        let events = [
            (
                EventOrigin::Timer(3),
                BlockEvent::Timer {
                    tag: Value::from("t3"),
                },
            ),
            (
                EventOrigin::Watch(1),
                BlockEvent::Ready {
                    tag: Value::from("w1"),
                    path: path!("services/net/ready"),
                    error: Some(error.clone()),
                },
            ),
            (
                EventOrigin::Timer(1),
                BlockEvent::Timer {
                    tag: Value::from("t1"),
                },
            ),
        ];
        for (origin, event) in events {
            let charge = cell.reserve_event(&event.to_value()).unwrap();
            cell.deliver_event_from(event, charge, Some(origin))
                .unwrap();
        }
        let captured = iso.capture(0, &[]).unwrap();
        let (fork, restored) = surface();
        let arms = restored.restore(&captured).unwrap();
        restored.rearm(arms);
        for (tag, errored) in [("t3", false), ("w1", true), ("t1", false)] {
            let event = fork.next_event().await.unwrap().unwrap().to_value();
            assert_eq!(
                event.get(&path!("tag")),
                Some(&Value::from(tag)),
                "{event:?}"
            );
            assert_eq!(event.get(&path!("error")).is_some(), errored, "{event:?}");
        }
        // The fork holds them as the original did: a capture of it now
        // (its mailbox drained) holds none, and one of the original all.
        let unread = captured.get(&path!("unread")).unwrap();
        assert_eq!(
            restored.capture(0, &[]).unwrap().get(&path!("unread")),
            Some(&Value::Array(Vec::new()))
        );
        assert!(matches!(unread, Value::Array(list) if list.len() == 3));
        // A limit that cannot hold them fails the restore.
        let (limited, refusing) = surface();
        limited.events.set_limits(
            crate::CallLimits::default()
                .with_calls(1)
                .with_calls_per_block(1),
        );
        assert!(refusing.restore(&captured).is_err());
    }

    /// Same-tagged timers: the delivered event is taken to be the shorter
    /// one's, so the long one stays armed and is never re-armed short.
    #[test]
    fn a_fired_timer_is_the_shortest_of_its_tag() {
        let mut arms = PrefixArms::default();
        for (id, ms) in [(0, 60000), (1, 10)] {
            arms.observe_write(
                &path!("iso/timers"),
                &Record::parsed(timer(ms, "deadline")),
                &Ok(Path::parse(&format!("iso/timers/{id}")).unwrap()),
            );
        }
        arms.observe_read(
            &path!("iso/server/requests"),
            &Ok(Some(Record::parsed(event("timer", "deadline", None)))),
        );
        assert_eq!(
            arms.timers.into_iter().collect::<Vec<_>>(),
            [(0, (60000, Value::from("deadline")))]
        );
    }

    /// A re-armed watch whose target the live namespace refuses delivers
    /// its event at once with the error; one the budget cannot hold is
    /// dropped with a warning (the live mailbox started empty, so only a
    /// smaller budget than the recorded run's can do that).
    #[tokio::test]
    async fn a_rearmed_watch_the_live_namespace_refuses_fires_its_error() {
        let mut arms = PrefixArms::default();
        arms.observe_write(
            &path!("iso/watches"),
            &Record::parsed(watch("services/net/ready", "gone")),
            &Ok(path!("iso/watches/0")),
        );
        let (cell, iso) = surface();
        iso.rearm(arms);
        let event = cell.next_event().await.unwrap().unwrap().to_value();
        assert_eq!(event.get(&path!("tag")), Some(&Value::from("gone")));
        assert_eq!(
            event.get(&path!("error/type")),
            Some(&Value::from("forbidden"))
        );

        let mut arms = PrefixArms::default();
        for (id, kind) in ["watches", "timers"].iter().enumerate() {
            let data = if *kind == "watches" {
                watch("iso/time/after/60000", "w")
            } else {
                timer(60000, "t")
            };
            arms.observe_write(
                &Path::parse(&format!("iso/{kind}")).unwrap(),
                &Record::parsed(data),
                &Ok(Path::parse(&format!("iso/{kind}/{id}")).unwrap()),
            );
        }
        let (cell, iso) = surface();
        cell.events.set_limits(
            crate::CallLimits::default()
                .with_calls(0)
                .with_calls_per_block(0),
        );
        iso.rearm(arms);
        assert_eq!(
            read_value(&iso, &path!("watches")).await,
            Some(Value::map())
        );
        assert_eq!(read_value(&iso, &path!("timers")).await, Some(Value::map()));
    }

    #[tokio::test]
    async fn simulated_watches_are_refused_as_conflict() {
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
            turns: None,
        });
        let err = iso
            .write(&path!("watches"), watch("iso/time/after/1", "t"))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Conflict { .. }), "{err}");
        // Nor does a seek re-arm any under simulation.
        let mut arms = PrefixArms::default();
        arms.observe_write(
            &path!("iso/timers"),
            &Record::parsed(timer(1, "t")),
            &Ok(path!("iso/timers/0")),
        );
        iso.rearm(arms);
        assert_eq!(cell.events.usage().calls, 0);
    }

    fn console_surface(stdio: &ScriptedStdio) -> (Arc<BlockCell>, IsoSurface) {
        surface_with(Arc::new(stdio.clone()), BTreeMap::new(), Vec::new())
    }

    fn at(text: &str) -> Path {
        Path::parse(text).unwrap()
    }

    fn bytes(text: &str) -> Option<Value> {
        Some(Value::Bytes(text.as_bytes().to_vec()))
    }

    #[tokio::test]
    async fn console_bytes_and_stdin_lines_share_one_queue() {
        let stdio = ScriptedStdio::interactive();
        let (_cell, iso) = console_surface(&stdio);
        let iso = Arc::new(iso);
        // Nothing yet: absent, never parked.
        assert_eq!(read_value(&iso, &at("console/rx/4")).await, None);
        let ready = {
            let iso = iso.clone();
            tokio::spawn(async move { read_value(&iso, &path!("console/ready")).await })
        };
        tokio::task::yield_now().await;
        assert!(!ready.is_finished());
        stdio.push("ab\ncd");
        let answer = ready.await.unwrap().unwrap();
        assert_eq!(answer.get(&path!("readable")), Some(&Value::Integer(5)));
        assert_eq!(answer.get(&path!("eof")), Some(&Value::Bool(false)));
        // Bytes and lines take from the front of the same queue.
        assert_eq!(read_value(&iso, &at("console/rx/1")).await, bytes("a"));
        assert_eq!(
            read_value(&iso, &path!("stdio/stdin")).await,
            Some(Value::from("b"))
        );
        assert_eq!(read_value(&iso, &at("console/rx/65536")).await, bytes("cd"));
        stdio.finish();
        assert_eq!(read_value(&iso, &at("console/rx/8")).await, bytes(""));
        let answer = read_value(&iso, &path!("console/ready")).await.unwrap();
        assert_eq!(answer.get(&path!("eof")), Some(&Value::Bool(true)));
        assert_eq!(read_value(&iso, &path!("stdio/stdin")).await, None);
        // Writes land whole, bytes as bytes.
        iso.write(&path!("console/tx"), Value::Bytes(vec![0, 0xff]))
            .await
            .unwrap();
        iso.write(&path!("console/err"), Value::from("!"))
            .await
            .unwrap();
        assert_eq!(stdio.output_bytes(), b"\0\xff!");
    }

    /// A graceful shutdown request ends the block's input: a `stdio/stdin`
    /// read or `console/ready` parked on it answers EOF, and `console/rx`
    /// with nothing queued answers empty (EOF) instead of absent — while
    /// input already queued is still taken first.
    #[tokio::test]
    async fn a_graceful_shutdown_request_ends_waiting_input_as_eof() {
        let stdio = ScriptedStdio::interactive();
        let (cell, iso) = console_surface(&stdio);
        let iso = Arc::new(iso);
        let line = {
            let iso = iso.clone();
            tokio::spawn(async move { read_value(&iso, &path!("stdio/stdin")).await })
        };
        let ready = {
            let iso = iso.clone();
            tokio::spawn(async move { read_value(&iso, &path!("console/ready")).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!line.is_finished() && !ready.is_finished());
        assert_eq!(read_value(&iso, &at("console/rx/4")).await, None);
        cell.request_shutdown(ShutdownMode::Graceful);
        let wait = std::time::Duration::from_secs(5);
        assert_eq!(
            tokio::time::timeout(wait, line).await.unwrap().unwrap(),
            None
        );
        let answer = tokio::time::timeout(wait, ready)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(answer.get(&path!("eof")), Some(&Value::Bool(true)));
        assert_eq!(read_value(&iso, &at("console/rx/4")).await, bytes(""));
        // The end is final: input arriving after it is never read.
        stdio.push("late\nmore");
        assert_eq!(read_value(&iso, &path!("stdio/stdin")).await, None);
        assert_eq!(read_value(&iso, &at("console/rx/64")).await, bytes(""));
        let answer = read_value(&iso, &path!("console/ready")).await.unwrap();
        assert_eq!(answer.get(&path!("eof")), Some(&Value::Bool(true)));
        assert_eq!(answer.get(&path!("readable")), Some(&Value::Integer(0)));
    }

    /// What was queued when the request came is still read — a partial
    /// line as a last line, without a newline — and then the input ends.
    #[tokio::test]
    async fn queued_input_and_a_partial_line_are_read_before_the_end() {
        let stdio = ScriptedStdio::interactive();
        let (cell, iso) = console_surface(&stdio);
        stdio.push("one\r\ntwo\npart");
        cell.request_shutdown(ShutdownMode::Graceful);
        for line in ["one", "two", "part"] {
            assert_eq!(
                read_value(&iso, &path!("stdio/stdin")).await,
                Some(Value::from(line))
            );
        }
        assert_eq!(read_value(&iso, &path!("stdio/stdin")).await, None);
        stdio.push("after\n");
        assert_eq!(read_value(&iso, &path!("stdio/stdin")).await, None);
        assert_eq!(read_value(&iso, &at("console/rx/64")).await, bytes(""));

        // Bytes alike: queued bytes, then empty for good.
        let stdio = ScriptedStdio::interactive();
        let (cell, iso) = console_surface(&stdio);
        stdio.push("xyz");
        cell.request_shutdown(ShutdownMode::Graceful);
        let answer = read_value(&iso, &path!("console/ready")).await.unwrap();
        assert_eq!(answer.get(&path!("readable")), Some(&Value::Integer(3)));
        assert_eq!(answer.get(&path!("eof")), Some(&Value::Bool(false)));
        assert_eq!(read_value(&iso, &at("console/rx/2")).await, bytes("xy"));
        assert_eq!(read_value(&iso, &at("console/rx/2")).await, bytes("z"));
        assert_eq!(read_value(&iso, &at("console/rx/2")).await, bytes(""));
        stdio.push("w");
        assert_eq!(read_value(&iso, &at("console/rx/2")).await, bytes(""));
        assert_eq!(read_value(&iso, &path!("stdio/stdin")).await, None);
    }

    /// An immediate shutdown fails a parked input read as cancelled, as it
    /// always did — never a graceful EOF.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_immediate_shutdown_fails_parked_input_reads() {
        let stdio = ScriptedStdio::interactive();
        let (cell, iso) = console_surface(&stdio);
        let iso = Arc::new(iso);
        let parked = |path: Path| {
            let iso = iso.clone();
            tokio::spawn(async move { iso.read(&path).await })
        };
        let line = parked(path!("stdio/stdin"));
        let ready = parked(path!("console/ready"));
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        cell.request_shutdown(ShutdownMode::Immediate);
        let wait = std::time::Duration::from_secs(5);
        for read in [line, ready] {
            let err = tokio::time::timeout(wait, read)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err();
            assert!(err.is_cancelled(), "{err}");
        }

        // Without a console: the blocking-pool read fails alike.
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
        cell.request_shutdown(ShutdownMode::Immediate);
        let err = tokio::time::timeout(wait, reader)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(err.is_cancelled(), "{err}");
        release.send(()).unwrap();
    }

    /// Without a console, a stdin read on the blocking pool ends as EOF
    /// once a graceful shutdown is requested.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_parked_stdin_read_ends_on_a_graceful_shutdown_request() {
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
        cell.request_shutdown(ShutdownMode::Graceful);
        let answer = tokio::time::timeout(std::time::Duration::from_secs(5), reader)
            .await
            .expect("the shutdown request ended the stdin wait")
            .unwrap()
            .unwrap();
        assert!(answer.is_none());
        release.send(()).unwrap();
    }

    #[tokio::test]
    async fn console_refusals_follow_the_taxonomy() {
        let stdio = ScriptedStdio::interactive();
        let (cell, iso) = console_surface(&stdio);
        // Malformed whatever the console holds: invalid arguments.
        for rx in [
            "console/rx/0",
            "console/rx/01",
            "console/rx/65537",
            "console/rx/x",
            "console/rx/99999999999999999999999",
            "console/tty/size/changed/01",
            "console/tty/size/changed/soon",
        ] {
            let err = iso.read(&at(rx)).await.unwrap_err();
            assert!(matches!(err, Error::InvalidArgument { .. }), "{rx}: {err}");
        }
        for (to, value) in [
            ("console/tty/mode", Value::from("bogus")),
            ("console/tty/mode", Value::Null),
            ("console/tx", Value::Integer(1)),
            ("console/err", Value::map()),
        ] {
            let err = iso.write(&at(to), value).await.unwrap_err();
            assert!(matches!(err, Error::InvalidArgument { .. }), "{to}: {err}");
        }
        // Raw mode does not fit a console with no terminal; cooked is what
        // it already is.
        let err = iso
            .write(&path!("console/tty/mode"), Value::from("raw"))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Conflict { .. }), "{err}");
        iso.write(&path!("console/tty/mode"), Value::from("cooked"))
            .await
            .unwrap();
        // Nor does its size ever change.
        let err = iso
            .read(&path!("console/tty/size/changed/0"))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Conflict { .. }), "{err}");
        for to in ["console/rx/4", "console/ready", "console", "console/tty"] {
            let err = iso.write(&at(to), Value::Null).await.unwrap_err();
            assert!(matches!(err, Error::PermissionDenied { .. }), "{to}: {err}");
        }
        // Input taken without parking is no watch target (`ready` is);
        // a bad revision is malformed.
        for (target, reason) in [
            (
                "iso/console/rx/4",
                Some("its meta does not declare it blocking"),
            ),
            (
                "iso/console/tty",
                Some("its meta does not declare it blocking"),
            ),
            ("iso/console/tty/size/changed/x", None),
        ] {
            let err = iso
                .write(&path!("watches"), watch(target, "t"))
                .await
                .unwrap_err();
            assert!(matches!(err, Error::InvalidArgument { .. }), "{err}");
            if let Some(reason) = reason {
                assert!(err.to_string().ends_with(reason), "{err}");
            }
        }
        assert_eq!(cell.events.usage().calls, 0);
    }

    #[tokio::test]
    async fn a_terminal_reports_its_state_and_a_run_restores_cooked() {
        let stdio = ScriptedStdio::terminal(24, 80);
        let (_cell, iso) = console_surface(&stdio);
        let iso = Arc::new(iso);
        let tty = read_value(&iso, &path!("console/tty")).await.unwrap();
        assert_eq!(
            tty,
            Value::Map(BTreeMap::from([
                ("tty".to_string(), Value::Bool(true)),
                ("mode".to_string(), Value::from("cooked")),
                ("rows".to_string(), Value::Integer(24)),
                ("cols".to_string(), Value::Integer(80)),
            ]))
        );
        // Read consistency: the listing holds the terminal by value, and
        // each field reads back beneath it.
        let listing = read_value(&iso, &path!("console")).await.unwrap();
        assert_eq!(listing.get(&path!("tty")), Some(&tty));
        let Value::Map(fields) = &tty else { panic!() };
        for (key, value) in fields {
            let beneath = at(&format!("console/tty/{key}"));
            assert_eq!(read_value(&iso, &beneath).await.as_ref(), Some(value));
        }
        let size = read_value(&iso, &path!("console/tty/size")).await.unwrap();
        assert_eq!(size.get(&path!("rev")), Some(&Value::Integer(0)));
        let Value::Map(fields) = &size else { panic!() };
        for (key, value) in fields {
            let beneath = at(&format!("console/tty/size/{key}"));
            assert_eq!(read_value(&iso, &beneath).await.as_ref(), Some(value));
        }
        assert_eq!(
            read_value(&iso, &path!("console/tty/size/cols")).await,
            Some(Value::Integer(80))
        );
        // Off the console's shape: no route (spec 04, *Routing*).
        for bogus in ["console/tty/bogus", "console/bogus"] {
            let err = iso.read(&at(bogus)).await.unwrap_err();
            assert!(matches!(err, Error::NoRoute { .. }), "{bogus}: {err}");
        }

        iso.write(&path!("console/tty/mode"), Value::from("raw"))
            .await
            .unwrap();
        assert_eq!(stdio.mode(), Some(TtyMode::Raw));
        assert_eq!(
            read_value(&iso, &path!("console/tty/mode")).await,
            Some(Value::from("raw"))
        );
        let changed = {
            let iso = iso.clone();
            tokio::spawn(
                async move { read_value(&iso, &path!("console/tty/size/changed/0")).await },
            )
        };
        tokio::task::yield_now().await;
        assert!(!changed.is_finished());
        stdio.resize(30, 100);
        let size = changed.await.unwrap().unwrap();
        assert_eq!(size.get(&path!("rows")), Some(&Value::Integer(30)));
        assert_eq!(size.get(&path!("rev")), Some(&Value::Integer(1)));
        // The run's end puts the terminal back.
        drop(iso);
        assert_eq!(stdio.mode(), Some(TtyMode::Cooked));

        // A block that set it cooked again leaves it alone.
        let stdio = ScriptedStdio::terminal(24, 80);
        let (_cell, iso) = console_surface(&stdio);
        for mode in ["raw", "cooked"] {
            iso.write(&path!("console/tty/mode"), Value::from(mode))
                .await
                .unwrap();
        }
        drop(iso);
        assert_eq!(stdio.mode(), Some(TtyMode::Cooked));
    }

    /// Two blocks share one terminal: it is cooked again only when the
    /// last one holding it raw lets go, and a raw write after something
    /// cooked the terminal behind the console's back applies raw again.
    #[tokio::test]
    async fn blocks_sharing_a_terminal_count_their_raw_holds() {
        let stdio = ScriptedStdio::terminal(24, 80);
        let (_a, first) = console_surface(&stdio);
        let (_b, second) = console_surface(&stdio);
        for iso in [&first, &second] {
            iso.write(&path!("console/tty/mode"), Value::from("raw"))
                .await
                .unwrap();
        }
        // Writing raw twice holds once.
        first
            .write(&path!("console/tty/mode"), Value::from("raw"))
            .await
            .unwrap();
        drop(first);
        assert_eq!(
            stdio.mode(),
            Some(TtyMode::Raw),
            "the second still holds it"
        );
        assert_eq!(
            read_value(&second, &path!("console/tty/mode")).await,
            Some(Value::from("raw"))
        );
        // Cooked behind the console's back (a host restore): the next raw
        // write puts it right, not trusting what was applied before.
        stdio.cook_behind_the_console();
        assert_eq!(stdio.mode(), Some(TtyMode::Cooked));
        second
            .write(&path!("console/tty/mode"), Value::from("raw"))
            .await
            .unwrap();
        assert_eq!(stdio.mode(), Some(TtyMode::Raw));
        drop(second);
        assert_eq!(stdio.mode(), Some(TtyMode::Cooked));
    }

    /// A host restore (fw's exit or fatal-panic path) cooks the terminal
    /// but keeps the block's hold: the block's next raw write raises it
    /// raw again — never applies cooked — and its run's end lowers it.
    #[tokio::test]
    async fn a_raw_write_after_a_host_restore_is_raw() {
        let stdio = ScriptedStdio::terminal(24, 80);
        let (_cell, iso) = console_surface(&stdio);
        let mode = path!("console/tty/mode");
        iso.write(&mode, Value::from("raw")).await.unwrap();
        crate::console::restore_host_terminal();
        stdio.cook_behind_the_console();
        iso.write(&mode, Value::from("raw")).await.unwrap();
        assert_eq!(stdio.mode(), Some(TtyMode::Raw));
        assert_eq!(
            read_value(&iso, &path!("console/tty/mode")).await,
            Some(Value::from("raw"))
        );
        drop(iso);
        assert_eq!(stdio.mode(), Some(TtyMode::Cooked));
    }

    #[tokio::test]
    async fn console_writes_read_as_their_descriptions() {
        let (_cell, iso) = console_surface(&ScriptedStdio::default());
        let Some(Value::Map(listing)) = read_value(&iso, &path!("console")).await else {
            panic!("console listing");
        };
        for action in ["tx", "err"] {
            let at = Path::parse(&format!("console/{action}")).unwrap();
            assert_eq!(read_value(&iso, &at).await.as_ref(), listing.get(action));
        }
    }

    #[tokio::test]
    async fn without_a_console_the_section_is_served_at_eof_and_unlisted() {
        let (_cell, iso) = surface();
        let Some(Value::Map(sections)) = read_value(&iso, &path!("")).await else {
            panic!("directory");
        };
        assert!(!sections.contains_key("console"));
        let listing = read_value(&iso, &path!("console")).await.unwrap();
        assert_eq!(
            listing.get(&path!("tty")),
            Some(&Value::Map(BTreeMap::from([
                ("tty".to_string(), Value::Bool(false)),
                ("mode".to_string(), Value::from("cooked")),
            ])))
        );
        assert_eq!(read_value(&iso, &at("console/rx/8")).await, bytes(""));
        assert_eq!(read_value(&iso, &path!("console/tty/size")).await, None);
        assert_eq!(read_value(&iso, &path!("console/tty/rows")).await, None);
        iso.write(&path!("console/tx"), Value::from("dropped"))
            .await
            .unwrap();
        // The tx cap is the path's, even with no bounded output behind it.
        let huge = iso
            .write(
                &path!("console/tx"),
                Value::Bytes(vec![b'.'; CONSOLE_BUFFER + 1]),
            )
            .await
            .unwrap_err();
        assert!(matches!(huge, Error::InvalidArgument { .. }), "{huge}");
        assert_eq!(
            read_value(&iso, &path!("console/tx/room")).await,
            Some(Value::Integer(CONSOLE_BUFFER as i64))
        );

        // With one, `read iso` lists it, and it reads as a listing.
        let (_cell, iso) = console_surface(&ScriptedStdio::default());
        let Some(Value::Map(sections)) = read_value(&iso, &path!("")).await else {
            panic!("directory");
        };
        assert!(sections.contains_key("console"));
        assert!(matches!(
            read_value(&iso, &path!("console")).await,
            Some(Value::Map(_))
        ));
    }

    #[tokio::test]
    async fn console_watches_fire_for_input_and_resizes() {
        let stdio = ScriptedStdio::terminal(24, 80);
        let (cell, iso) = console_surface(&stdio);
        iso.write(&path!("watches"), watch("iso/console/ready", "input"))
            .await
            .unwrap();
        iso.write(
            &path!("watches"),
            watch("iso/console/tty/size/changed/0", "resize"),
        )
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        assert!(cell.pending_events().is_empty());
        stdio.push("k");
        let event = cell.next_event().await.unwrap().unwrap().to_value();
        assert_eq!(event.get(&path!("tag")), Some(&Value::from("input")));
        // The watch took nothing.
        assert_eq!(read_value(&iso, &at("console/rx/4")).await, bytes("k"));
        stdio.resize(25, 80);
        let event = cell.next_event().await.unwrap().unwrap().to_value();
        assert_eq!(event.get(&path!("tag")), Some(&Value::from("resize")));
        assert_eq!(event.get(&path!("error")), None);

        // Without a terminal, a resize watch fails at once.
        let (cell, iso) = surface();
        iso.write(
            &path!("watches"),
            watch("iso/console/tty/size/changed/0", "never"),
        )
        .await
        .unwrap();
        let event = cell.next_event().await.unwrap().unwrap().to_value();
        assert_eq!(
            event.get(&path!("error/type")),
            Some(&Value::from("conflict"))
        );
    }

    #[tokio::test]
    async fn parked_console_reads_are_cancelled_by_shutdown() {
        let stdio = ScriptedStdio::terminal(24, 80);
        let (cell, iso) = console_surface(&stdio);
        let iso = Arc::new(iso);
        let parked: Vec<_> = ["console/ready", "console/tty/size/changed/0", "stdio/stdin"]
            .into_iter()
            .map(|at| {
                let iso = iso.clone();
                tokio::spawn(async move { iso.read(&Path::parse(at).unwrap()).await })
            })
            .collect();
        tokio::task::yield_now().await;
        cell.cancel.cancel();
        for read in parked {
            assert!(read.await.unwrap().unwrap_err().is_cancelled());
        }
    }

    /// A seek's prefix that left the terminal raw hands that mode to the
    /// live terminal, which the run's end then restores.
    #[tokio::test]
    async fn a_seek_sets_the_mode_its_prefix_left() {
        let mut arms = PrefixArms::default();
        for (mode, ack) in [
            (Value::from("cooked"), Ok(path!("iso/console/tty/mode"))),
            (Value::from("raw"), Ok(path!("iso/console/tty/mode"))),
            // A refused write sets nothing.
            (
                Value::from("cooked"),
                Err(Error::conflict("not a terminal")),
            ),
            (Value::from("bogus"), Ok(path!("iso/console/tty/mode"))),
        ] {
            arms.observe_write(&path!("iso/console/tty/mode"), &Record::parsed(mode), &ack);
        }
        assert_eq!(arms.console_mode, Some(TtyMode::Raw));
        let stdio = ScriptedStdio::terminal(24, 80);
        let (_cell, iso) = console_surface(&stdio);
        iso.rearm(arms);
        assert_eq!(stdio.mode(), Some(TtyMode::Raw));
        drop(iso);
        assert_eq!(stdio.mode(), Some(TtyMode::Cooked));
        // A live console with no terminal cannot take it: warned, not set.
        let mut arms = PrefixArms::default();
        arms.observe_write(
            &path!("iso/console/tty/mode"),
            &Record::parsed(Value::from("raw")),
            &Ok(path!("iso/console/tty/mode")),
        );
        let (_cell, iso) = surface();
        iso.rearm(arms);
        assert_eq!(iso.console.mode(), TtyMode::Cooked);
    }

    #[tokio::test]
    async fn console_descriptors_say_what_a_watch_may_wait_on() {
        let (_cell, iso) = surface();
        for (target, watchable) in [
            ("console/ready", true),
            ("console/tty/size/changed/3", true),
            ("console/rx/16", false),
            ("console/tty/mode", false),
            ("console", false),
        ] {
            let descriptor = iso.describe(&at(target)).expect(target);
            assert_eq!(descriptor.unwatchable().is_none(), watchable, "{target}");
        }
        let Some(Value::Map(meta)) = read_value(&iso, &path!("meta")).await else {
            panic!("meta is a map");
        };
        for template in ["console/rx/{max}", "console/ready", "console/tx"] {
            assert!(meta.contains_key(template), "{template}");
        }
    }

    /// Ungranted, `proc` is refused as an ungranted wiring is — reads,
    /// writes and watches alike — never answered absent.
    #[tokio::test]
    async fn proc_is_refused_when_not_granted() {
        let (_cell, iso) = surface();
        for at in ["proc", "proc/outstanding/0/wait"] {
            let at = Path::parse(at).unwrap();
            let err = iso.read(&at).await.unwrap_err();
            assert!(matches!(err, Error::PermissionDenied { .. }), "{at}: {err}");
        }
        let err = iso.write(&path!("proc"), Value::map()).await.unwrap_err();
        assert!(matches!(err, Error::PermissionDenied { .. }));
        let err = iso
            .write(&path!("watches"), watch("iso/proc/outstanding/0/wait", "w"))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::PermissionDenied { .. }), "{err}");
    }

    /// A section this surface does not serve is refused at routing —
    /// `NoRoute`, naming the whole path — for reads, writes and watches,
    /// so a guest can tell "unserved" from "nothing yet". Beneath a served
    /// section, absent keeps its meaning.
    #[tokio::test]
    async fn unserved_sections_are_no_route() {
        let (_cell, iso) = surface();
        // Unknown sections, and paths off a fixed-shape section's `meta`
        // templates (zaqaru read `console/stderr` after its rename to
        // `err`, and saw absent).
        for at in [
            "net",
            "net/events",
            "nonexistent/a/b",
            "console/stderr",
            "console/rx/8/x",
            "console/tty/size/bogus",
            "time/nonexistent",
            "random/bytes/4/x",
            "self/bogus",
            "server/requests/bogus",
            "server/requests/pending/0",
            "shutdown/bogus",
            "shutdown/requested/x",
            "stdio/stdbogus",
            "time/now/x",
        ] {
            let rel = Path::parse(at).unwrap();
            let full = path!("iso").join(&rel);
            match iso.read(&rel).await.unwrap_err() {
                Error::NoRoute { path } => assert_eq!(path, full),
                other => panic!("read {at}: {other}"),
            }
            match iso.write(&rel, Value::from("x")).await.unwrap_err() {
                Error::NoRoute { path } => assert_eq!(path, full),
                other => panic!("write {at}: {other}"),
            }
            match iso
                .write(&path!("watches"), watch(&full.to_string(), "w"))
                .await
                .unwrap_err()
            {
                Error::NoRoute { path } => assert_eq!(path, full),
                other => panic!("watch {at}: {other}"),
            }
        }
        // Served paths keep their answers: absent is "nothing yet", or a
        // name an open section does not hold, or a lens field not there.
        assert_eq!(read_value(&iso, &path!("env/UNSET")).await, None);
        assert_eq!(read_value(&iso, &path!("watches/7")).await, None);
        assert_eq!(read_value(&iso, &path!("watches/7/tag")).await, None);
        assert_eq!(read_value(&iso, &path!("timers/7")).await, None);
        assert_eq!(read_value(&iso, &path!("console/tty/rows")).await, None);
        assert_eq!(
            read_value(&iso, &path!("console/tty/size/cols")).await,
            None
        );
        assert_eq!(
            read_value(&iso, &path!("console/tty/tty")).await,
            Some(Value::Bool(false))
        );
        assert_eq!(read_value(&iso, &at("console/rx/8")).await, bytes(""));
        // A node on the way to a template is served (as it was).
        assert_eq!(read_value(&iso, &path!("time/after")).await, None);
        // Beneath a lens node (a container a read neither parks on nor
        // takes from), a key the node does not hold reads absent.
        assert_eq!(
            read_value(&iso, &path!("capabilities/0")).await,
            Some(Value::from("services/kv"))
        );
        assert_eq!(read_value(&iso, &path!("capabilities/1")).await, None);
        assert_eq!(read_value(&iso, &path!("meta/x")).await, None);
        assert_eq!(read_value(&iso, &path!("self/interface/x")).await, None);
        let err = iso
            .write(&path!("time/now"), Value::from("x"))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::PermissionDenied { .. }), "{err}");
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
