//! A block's console: its standard input as bytes, and its terminal
//! ([spec 09](https://github.com/StructFS/structfs/blob/main/isotope/spec/09-posix-closure.md),
//! *Console*).
//!
//! `iso/console` serves a [`Console`]: `rx/{max}` takes bytes without
//! parking, `ready` parks until `rx` would answer (so a watch can wait on
//! it), and `tty` reports — and, for a block granted the host terminal,
//! sets — the terminal's mode and size.
//!
//! **One input queue.** `iso/stdio/stdin` reads lines from the same queue
//! `rx/{max}` takes bytes from, so the two never duplicate or reorder
//! input: a line read takes everything through the next newline (or what
//! is left before an EOF), a byte read takes up to `max` bytes from the
//! front. A line read that is still waiting for its newline has taken
//! nothing, so a byte read meanwhile takes from the front, and the line
//! read later answers with what remains through the newline.
//!
//! **EOF.** A console's input ends for good when its source does (a pipe
//! or file at its end, [`Console::finish`]). A terminal's EOF (Ctrl-D in
//! cooked mode) is one-shot instead ([`Console::push_eof`]): it sits in the
//! queue at the point it was typed, one read (a byte read's empty answer,
//! or a line read's end of input) consumes it, and input continues after
//! it — as a terminal's `read(2)` returns 0 once, then reads on.
//!
//! The queue is bounded ([`CONSOLE_BUFFER`] bytes): the host's pump stops
//! reading stdin while it is full, so input backs up into the terminal (or
//! pipe) instead of the block's memory. A line longer than the queue is
//! answered in queue-sized pieces, so a full queue never wedges a line
//! read. A [`DuplexStream`](structfs_service::handles::DuplexStream) would
//! serve the bytes alone, but line reads need to look for the newline
//! before taking anything, which a consuming stream cannot do; the queue
//! reuses its [`Gate`] for lost-wakeup-proof readiness instead.
//!
//! **Raw mode is held.** Several blocks may share one terminal (every
//! `stdio: host` block shares the host's). Each that sets it raw holds it
//! raw ([`Console::raise`]) until it sets it cooked again or its run ends
//! ([`Console::lower`]); the terminal is cooked again only when the last
//! holder lets go. Every change is applied to the terminal, never skipped
//! on what the console last applied: something outside the console (a
//! host's own restore) may have changed it since.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use structfs_core_store::{Error, Value};
use structfs_service::handles::Gate;

/// The console input queue's capacity, in bytes.
pub const CONSOLE_BUFFER: usize = 64 * 1024;

/// The most bytes one `iso/console/rx/{max}` read may ask for.
pub const MAX_CONSOLE_READ: usize = CONSOLE_BUFFER;

/// How often a terminal that reports its size ([`Terminal::size`]) is
/// sampled while a read (or watch) waits on `tty/size/changed/{rev}`.
/// Polling only while someone waits, rather than a SIGWINCH handler, keeps
/// the runtime free of process-wide signal state.
pub const SIZE_POLL: Duration = Duration::from_millis(250);

/// A terminal's input mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TtyMode {
    /// The terminal's own line discipline: input arrives a line at a time,
    /// echoed, with signals and editing keys interpreted.
    Cooked,
    /// No line discipline (`cfmakeraw`): every byte arrives as typed,
    /// unechoed — Enter as `\r`, Ctrl-C as `0x03` — and output is not
    /// processed (a newline does not return the carriage).
    Raw,
}

impl TtyMode {
    /// `"cooked"` or `"raw"`.
    pub fn as_str(self) -> &'static str {
        match self {
            TtyMode::Cooked => "cooked",
            TtyMode::Raw => "raw",
        }
    }

    /// The mode a `tty/mode` write names; `InvalidArgument` otherwise.
    pub fn from_value(value: &Value) -> Result<TtyMode, Error> {
        match value {
            Value::String(mode) if mode == "cooked" => Ok(TtyMode::Cooked),
            Value::String(mode) if mode == "raw" => Ok(TtyMode::Raw),
            _ => Err(Error::invalid_argument(
                "console/tty/mode: expected \"raw\" or \"cooked\"",
            )),
        }
    }
}

/// A terminal's size in character cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TtySize {
    /// Rows (lines).
    pub rows: u16,
    /// Columns.
    pub cols: u16,
}

/// What a console with a terminal drives.
pub trait Terminal: Send + Sync {
    /// Put the terminal in `mode`.
    fn set_mode(&self, mode: TtyMode) -> Result<(), Error>;

    /// The terminal's size now, when it can be sampled: then a `tty` read
    /// samples it, and a wait for a change polls it ([`SIZE_POLL`]).
    /// `None` (the default) for a terminal whose changes are reported
    /// with [`Console::resize`].
    fn size(&self) -> Option<TtySize> {
        None
    }
}

/// A terminal's state as `iso/console/tty` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TtyState {
    /// Raw while any holder holds it raw.
    pub mode: TtyMode,
    /// The size now.
    pub size: TtySize,
    /// The size's revision: it counts the changes this console has seen.
    /// It is this console's alone — a new process, or a seek's live
    /// terminal, counts from 0 again.
    pub rev: u64,
}

impl TtyState {
    /// `{rows, cols, rev}`, as `iso/console/tty/size` reads.
    pub fn size_value(&self) -> Value {
        Value::Map(std::collections::BTreeMap::from([
            ("rows".to_string(), Value::Integer(self.size.rows.into())),
            ("cols".to_string(), Value::Integer(self.size.cols.into())),
            (
                "rev".to_string(),
                Value::Integer(i64::try_from(self.rev).unwrap_or(i64::MAX)),
            ),
        ]))
    }
}

/// The input queue. Offsets are absolute: `taken` bytes have left the
/// front, and each one-shot EOF in `marks` sits at the offset it arrived.
struct Input {
    bytes: VecDeque<u8>,
    taken: u64,
    marks: VecDeque<u64>,
    eof: bool,
}

impl Input {
    /// A one-shot EOF is at the front.
    fn at_mark(&self) -> bool {
        self.marks.front() == Some(&self.taken)
    }

    /// A read would answer EOF.
    fn at_eof(&self) -> bool {
        self.at_mark() || (self.eof && self.bytes.is_empty())
    }

    /// The bytes before the next EOF: what one read may take.
    fn readable(&self) -> usize {
        match self.marks.front() {
            Some(mark) => (mark - self.taken) as usize,
            None => self.bytes.len(),
        }
    }

    fn take(&mut self, count: usize) -> Vec<u8> {
        self.taken += count as u64;
        self.bytes.drain(..count).collect()
    }

    /// A line read would answer now.
    fn has_line(&self, capacity: usize) -> bool {
        self.eof
            || !self.marks.is_empty()
            || self.bytes.len() >= capacity
            || self.bytes.iter().take(self.readable()).any(|b| *b == b'\n')
    }
}

struct TtyInner {
    size: TtySize,
    rev: u64,
    /// How many hold the terminal raw.
    holders: usize,
}

impl TtyInner {
    fn mode(&self) -> TtyMode {
        if self.holders > 0 {
            TtyMode::Raw
        } else {
            TtyMode::Cooked
        }
    }
}

struct Tty {
    terminal: Arc<dyn Terminal>,
    state: Mutex<TtyInner>,
    gate: Gate,
}

/// What a host console does on its first input read: start its pump.
type Activation = Mutex<Option<Box<dyn FnOnce() + Send>>>;

/// A console: one bounded input queue (bytes and lines alike), and the
/// terminal it may have.
pub struct Console {
    input: Mutex<Input>,
    /// Wakes async readers (and watches) when input arrives or ends.
    gate: Gate,
    /// Wakes a blocking producer when room frees or an EOF is consumed,
    /// and blocking line readers when input arrives.
    changed: Condvar,
    capacity: usize,
    tty: Option<Tty>,
    start_input: Activation,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

const NO_RAW: &str = "console/tty/mode: not a terminal, so it has no raw mode";

impl Console {
    /// A console with an open, empty input queue of `capacity` bytes, and
    /// `terminal` (at `size`) when it has one.
    pub fn new(capacity: usize, terminal: Option<(Arc<dyn Terminal>, TtySize)>) -> Self {
        Self {
            input: Mutex::new(Input {
                bytes: VecDeque::new(),
                taken: 0,
                marks: VecDeque::new(),
                eof: false,
            }),
            gate: Gate::new(),
            changed: Condvar::new(),
            capacity: capacity.max(1),
            tty: terminal.map(|(terminal, size)| Tty {
                terminal,
                state: Mutex::new(TtyInner {
                    size,
                    rev: 0,
                    holders: 0,
                }),
                gate: Gate::new(),
            }),
            start_input: Mutex::new(None),
        }
    }

    /// No terminal, and input already at EOF: the console of a block with
    /// none attached.
    pub fn null() -> Self {
        let console = Self::new(1, None);
        console.finish();
        console
    }

    /// Run `start` the first time this console's input is read (the host
    /// console starts its stdin pump then, so a block that never reads —
    /// or whose reads a replay answers — never takes the host's stdin).
    pub fn on_first_input(&self, start: impl FnOnce() + Send + 'static) {
        *lock(&self.start_input) = Some(Box::new(start));
    }

    fn input(&self) -> MutexGuard<'_, Input> {
        let start = lock(&self.start_input).take();
        if let Some(start) = start {
            start();
        }
        lock(&self.input)
    }

    /// After input changed: wake everything that waits on it.
    fn notify_input(&self) {
        self.changed.notify_all();
        self.gate.notify();
    }

    // === producer side ===

    /// Room left in the queue, in bytes.
    pub fn room(&self) -> usize {
        let input = lock(&self.input);
        self.capacity.saturating_sub(input.bytes.len())
    }

    /// Append `bytes` to the input, whatever the room (a scripted console's
    /// input is not bounded; the host pump asks for room first). Ignored
    /// after [`Self::finish`].
    pub fn push(&self, bytes: &[u8]) {
        let mut input = lock(&self.input);
        if input.eof {
            return;
        }
        input.bytes.extend(bytes);
        drop(input);
        self.notify_input();
    }

    /// A one-shot EOF after what has arrived so far: one read answers EOF
    /// there, and input continues after it (a terminal's Ctrl-D). Ignored
    /// after [`Self::finish`].
    pub fn push_eof(&self) {
        let mut input = lock(&self.input);
        if input.eof {
            return;
        }
        let at = input.taken + input.bytes.len() as u64;
        input.marks.push_back(at);
        drop(input);
        self.notify_input();
    }

    /// Park the calling thread until the queue has room; the room then, or
    /// `None` once the input has ended.
    pub fn wait_for_room(&self) -> Option<usize> {
        let mut input = lock(&self.input);
        while !input.eof && input.bytes.len() >= self.capacity {
            input = self.changed.wait(input).unwrap_or_else(|e| e.into_inner());
        }
        (!input.eof).then(|| self.capacity - input.bytes.len())
    }

    /// Park the calling thread until every one-shot EOF has been read (or
    /// the input has ended).
    pub fn wait_for_eof_read(&self) {
        let mut input = lock(&self.input);
        while !input.eof && !input.marks.is_empty() {
            input = self.changed.wait(input).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// End the input for good: once the queue drains, reads answer EOF.
    pub fn finish(&self) {
        lock(&self.input).eof = true;
        self.notify_input();
    }

    // === consumer side ===

    /// Take up to `max` bytes without parking: `None` when nothing has
    /// arrived yet, an empty vector at EOF (consuming a one-shot one).
    pub fn try_read(&self, max: usize) -> Option<Vec<u8>> {
        let mut input = self.input();
        let bytes = if input.at_mark() {
            input.marks.pop_front();
            Vec::new()
        } else if input.bytes.is_empty() {
            return input.eof.then(Vec::new);
        } else {
            let count = max.min(input.readable());
            input.take(count)
        };
        drop(input);
        self.notify_input();
        Some(bytes)
    }

    /// `(readable, eof)`: the bytes a read would take now, and whether a
    /// read would answer EOF instead.
    pub fn readiness(&self) -> (usize, bool) {
        let input = self.input();
        if input.at_eof() {
            return (0, true);
        }
        (input.readable(), false)
    }

    /// Park until [`Self::try_read`] would answer (bytes or EOF), without
    /// taking anything; the readiness then.
    pub async fn ready(&self) -> (usize, bool) {
        self.gate
            .wait_until(|| {
                let (readable, eof) = self.readiness();
                (readable > 0 || eof).then_some((readable, eof))
            })
            .await
    }

    /// The next line without parking: `None` while no whole line has
    /// arrived, `Some(None)` at EOF (consuming a one-shot one),
    /// `Some(Some(line))` otherwise — without its LF or CRLF, invalid UTF-8
    /// replaced. What is left before an EOF is a last line; a line as long
    /// as the queue is answered as it stands.
    pub fn try_line(&self) -> Option<Option<String>> {
        let mut input = self.input();
        if !input.has_line(self.capacity) {
            return None;
        }
        let line = if input.at_mark() {
            input.marks.pop_front();
            None
        } else if input.bytes.is_empty() {
            // Ended for good, with nothing left.
            return Some(None);
        } else {
            let readable = input.readable();
            match input.bytes.iter().take(readable).position(|b| *b == b'\n') {
                Some(newline) => {
                    let mut line = input.take(newline + 1);
                    line.pop();
                    if line.last() == Some(&b'\r') {
                        line.pop();
                    }
                    Some(line)
                }
                None => Some(input.take(readable)),
            }
        };
        drop(input);
        self.notify_input();
        Some(line.map(|line| String::from_utf8_lossy(&line).into_owned()))
    }

    /// Park until a line (or EOF) is available, and take it.
    pub async fn read_line(&self) -> Option<String> {
        self.gate.wait_until(|| self.try_line()).await
    }

    /// [`Self::read_line`] for a thread outside any async runtime.
    pub fn read_line_blocking(&self) -> Option<String> {
        loop {
            if let Some(line) = self.try_line() {
                return line;
            }
            let input = lock(&self.input);
            // Re-checked under the lock the producer notifies under, so a
            // line arriving between the check and the wait is not missed.
            if !input.has_line(self.capacity) {
                drop(self.changed.wait(input).unwrap_or_else(|e| e.into_inner()));
            }
        }
    }

    // === the terminal ===

    /// Whether this console has a terminal.
    pub fn is_tty(&self) -> bool {
        self.tty.is_some()
    }

    /// Sample a terminal that reports its size; whether it does.
    fn sample(&self, tty: &Tty) -> bool {
        match tty.terminal.size() {
            Some(size) => {
                self.resize(size);
                true
            }
            None => false,
        }
    }

    fn state_of(tty: &Tty) -> TtyState {
        let state = lock(&tty.state);
        TtyState {
            mode: state.mode(),
            size: state.size,
            rev: state.rev,
        }
    }

    /// The terminal's state, its size sampled now where it can be; `None`
    /// when there is no terminal.
    pub fn tty(&self) -> Option<TtyState> {
        let tty = self.tty.as_ref()?;
        self.sample(tty);
        Some(Self::state_of(tty))
    }

    /// The mode now: raw while anything holds it raw; always cooked
    /// without a terminal.
    pub fn mode(&self) -> TtyMode {
        self.tty
            .as_ref()
            .map_or(TtyMode::Cooked, |tty| lock(&tty.state).mode())
    }

    /// Hold the terminal raw (applying raw to it, whatever was applied
    /// before). Without a terminal: `Conflict`.
    pub fn raise(&self) -> Result<(), Error> {
        let tty = self.tty.as_ref().ok_or_else(|| Error::conflict(NO_RAW))?;
        let mut state = lock(&tty.state);
        tty.terminal.set_mode(TtyMode::Raw)?;
        state.holders += 1;
        Ok(())
    }

    /// Let go of one hold; the last to let go applies cooked. Nothing to
    /// do without a terminal.
    pub fn lower(&self) -> Result<(), Error> {
        let Some(tty) = &self.tty else { return Ok(()) };
        let mut state = lock(&tty.state);
        state.holders = state.holders.saturating_sub(1);
        if state.holders == 0 {
            tty.terminal.set_mode(TtyMode::Cooked)?;
        }
        Ok(())
    }

    /// Apply the mode the holds call for again — raw while held, cooked
    /// otherwise — whatever the terminal is now.
    pub fn reassert(&self) -> Result<(), Error> {
        let Some(tty) = &self.tty else { return Ok(()) };
        let state = lock(&tty.state);
        tty.terminal.set_mode(state.mode())
    }

    /// The terminal is now `size`: a different size takes the next
    /// revision and wakes what waits for a change. Ignored without one.
    pub fn resize(&self, size: TtySize) {
        let Some(tty) = &self.tty else { return };
        let mut state = lock(&tty.state);
        if state.size == size {
            return;
        }
        state.size = size;
        state.rev += 1;
        drop(state);
        tty.gate.notify();
    }

    /// Park until the size's revision differs from `rev`; the state then.
    /// A terminal that reports its size is polled meanwhile (and only
    /// meanwhile). Without a terminal the size never changes: a
    /// `Conflict`.
    pub async fn size_changed(&self, rev: u64) -> Result<TtyState, Error> {
        let Some(tty) = &self.tty else {
            return Err(Error::conflict(
                "console/tty/size/changed: not a terminal, so its size never changes",
            ));
        };
        loop {
            let polled = self.sample(tty);
            let state = Self::state_of(tty);
            if state.rev != rev {
                return Ok(state);
            }
            let changed = tty
                .gate
                .wait_until(|| (lock(&tty.state).rev != rev).then_some(()));
            if polled {
                tokio::select! {
                    _ = changed => {}
                    _ = tokio::time::sleep(SIZE_POLL) => {}
                }
            } else {
                changed.await;
            }
        }
    }
}

static HOST: OnceLock<Arc<Console>> = OnceLock::new();

/// The host process's terminal: the console every `stdio: host` block
/// shares, its stdin pumped into the queue by one thread started on the
/// first input read.
pub(crate) fn host_console() -> Arc<Console> {
    HOST.get_or_init(|| {
        let console = Arc::new(Console::new(CONSOLE_BUFFER, host::terminal()));
        let pumped = console.clone();
        console.on_first_input(move || {
            let terminal = host::stdin_is_terminal();
            let _ = std::thread::Builder::new()
                .name("fw-stdin".into())
                .spawn(move || {
                    let tty = terminal.then(|| TtySource {
                        now: Box::new(std::time::Instant::now),
                        still_terminal: Box::new(host::stdin_is_terminal),
                    });
                    pump(&pumped, &mut std::io::stdin(), tty)
                });
        });
        console
    })
    .clone()
}

/// A 0-byte read from a terminal that returned within this long of being
/// issued did not wait for anyone to type: a human's Ctrl-D blocks the
/// read until it is pressed, a hung-up terminal answers at once.
pub const HANGUP_WINDOW: Duration = Duration::from_millis(5);

/// What the pump needs, for a source that is a terminal, to tell an EOF
/// someone typed from a terminal that hung up.
pub(crate) struct TtySource {
    /// The clock reads are timed by.
    pub(crate) now: Box<dyn FnMut() -> std::time::Instant + Send>,
    /// Whether the source is still a terminal.
    pub(crate) still_terminal: Box<dyn Fn() -> bool + Send>,
}

/// Read `source` into `console`, never holding more than the queue's room:
/// while the queue is full, nothing is read.
///
/// A source that is a terminal (`tty`) reads 0 for each EOF typed and then
/// reads on, so each is a one-shot EOF, and the pump waits for it to be
/// read before reading again — Ctrl-D pressed any number of times, a beat
/// apart, is that many EOFs. A hung-up terminal reads 0 forever, though,
/// and a block that reads on past EOF must not spin on it: the input ends
/// for good when the source is no longer a terminal, or when two 0-byte
/// reads running, after an EOF already delivered, each returned within
/// [`HANGUP_WINDOW`] (nobody typed them; Ctrl-D pressed twice in quick
/// succession, buffered, gives one such read, which is still an EOF). Any
/// other source's EOF, or a read error (a hung-up terminal's `EIO`), ends
/// the input.
fn pump(console: &Console, source: &mut impl std::io::Read, mut tty: Option<TtySource>) {
    let mut buf = vec![0u8; 4096];
    let mut after_eof = false;
    let mut unblocked = 0;
    // Ended by someone else: nothing more is wanted.
    while let Some(room) = console.wait_for_room() {
        let want = room.min(buf.len());
        let started = tty.as_mut().map(|tty| (tty.now)());
        let read = source.read(&mut buf[..want]);
        match (read, tty.as_mut()) {
            (Ok(0), Some(tty)) => {
                if !(tty.still_terminal)() {
                    break;
                }
                let took = started.map(|at| (tty.now)().saturating_duration_since(at));
                if after_eof && took.is_some_and(|took| took < HANGUP_WINDOW) {
                    unblocked += 1;
                    if unblocked >= 2 {
                        break;
                    }
                } else {
                    unblocked = 0;
                }
                after_eof = true;
                console.push_eof();
                console.wait_for_eof_read();
            }
            (Ok(0), None) => break,
            (Ok(n), _) => {
                after_eof = false;
                unblocked = 0;
                console.push(&buf[..n]);
            }
            (Err(e), _) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            (Err(_), _) => break,
        }
    }
    console.finish();
}

/// Put the host terminal back in cooked mode if anything left it raw. The
/// `fw` CLI calls this on every exit path; blocks let go of their holds
/// themselves when their run ends. The host console's holds are kept: a
/// block still holding the terminal that writes `"raw"` again raises it
/// again, and its run's end lowers it (applying cooked) harmlessly.
pub fn restore_host_terminal() {
    host::restore();
}

/// Whether a block holds the host terminal raw: then output the host
/// writes itself (its log lines) must end in `\r\n`, as nothing adds the
/// carriage return.
pub fn host_terminal_is_raw() -> bool {
    HOST.get()
        .is_some_and(|console| console.mode() == TtyMode::Raw)
}

/// Whether a panic on the thread named `thread` ends the process, for an
/// embedder that — as `fw` does — drives its runtime from the main thread
/// and runs blocks only on runtime worker threads (a multi-thread Tokio
/// runtime and its blocking pool): then only the main thread's panic does.
/// The runtime catches panics in blocks (tokio tasks, the blocking pool,
/// wasm traps), and those blocks let go of the terminal when their runs
/// end. An embedder that runs blocks on its main thread (a current-thread
/// runtime) passes its own predicate.
pub fn panic_ends_process(thread: Option<&str>) -> bool {
    thread == Some("main")
}

/// The previous panic hook, shared so it can be both called and put back.
type PanicHook = Arc<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send + 'static>;

/// Install a hook that runs `restore` before reporting a panic on a thread
/// `ends_process` names, then reports every panic as the previous hook
/// did; the previous hook, to put back.
fn install_restoring_hook(
    ends_process: impl Fn(Option<&str>) -> bool + Send + Sync + 'static,
    restore: impl Fn() + Send + Sync + 'static,
) -> PanicHook {
    let report: PanicHook = Arc::from(std::panic::take_hook());
    let previous = report.clone();
    std::panic::set_hook(Box::new(move |info| {
        if ends_process(std::thread::current().name()) {
            restore();
        }
        report(info);
    }));
    previous
}

/// Install a panic hook that restores the host terminal before reporting a
/// panic that `ends_process` says ends the process (by the panicking
/// thread's name; `fw` passes [`panic_ends_process`]), so the report lands
/// in a cooked terminal; other panics — ones a block's run catches — are
/// reported as before, the terminal left to the blocks' holds.
pub fn restore_host_terminal_on_fatal_panic(
    ends_process: impl Fn(Option<&str>) -> bool + Send + Sync + 'static,
) {
    install_restoring_hook(ends_process, restore_host_terminal);
}

#[cfg(unix)]
mod host {
    use std::io::IsTerminal;
    use std::sync::Arc;

    use structfs_core_store::Error;

    use super::{Terminal, TtyMode, TtySize};

    struct HostTerminal;

    impl Terminal for HostTerminal {
        fn set_mode(&self, mode: TtyMode) -> Result<(), Error> {
            match mode {
                TtyMode::Raw => crossterm::terminal::enable_raw_mode(),
                TtyMode::Cooked => crossterm::terminal::disable_raw_mode(),
            }
            .map_err(|e| Error::store("iso", "console/tty/mode", e.to_string()))
        }

        fn size(&self) -> Option<TtySize> {
            size()
        }
    }

    fn size() -> Option<TtySize> {
        crossterm::terminal::size()
            .ok()
            .filter(|(cols, rows)| *cols > 0 && *rows > 0)
            .map(|(cols, rows)| TtySize { rows, cols })
    }

    pub(super) fn stdin_is_terminal() -> bool {
        std::io::stdin().is_terminal()
    }

    /// The host terminal, when stdin is one.
    pub(super) fn terminal() -> Option<(Arc<dyn Terminal>, TtySize)> {
        if !stdin_is_terminal() {
            return None;
        }
        let size = size().unwrap_or(TtySize { rows: 24, cols: 80 });
        Some((Arc::new(HostTerminal), size))
    }

    pub(super) fn restore() {
        if crossterm::terminal::is_raw_mode_enabled().unwrap_or(false) {
            let _ = crossterm::terminal::disable_raw_mode();
        }
    }
}

#[cfg(not(unix))]
mod host {
    use std::sync::Arc;

    use super::{Terminal, TtySize};

    /// No terminal control off unix: a host console is never a tty.
    pub(super) fn terminal() -> Option<(Arc<dyn Terminal>, TtySize)> {
        None
    }

    pub(super) fn stdin_is_terminal() -> bool {
        false
    }

    pub(super) fn restore() {}
}

/// A scripted terminal: records the mode it is put in, and (optionally)
/// reports a size to sample.
pub(crate) struct ScriptedTerminal {
    pub(crate) mode: Mutex<TtyMode>,
    pub(crate) size: Mutex<Option<TtySize>>,
}

impl ScriptedTerminal {
    pub(crate) fn new() -> Self {
        Self {
            mode: Mutex::new(TtyMode::Cooked),
            size: Mutex::new(None),
        }
    }
}

impl Terminal for ScriptedTerminal {
    fn set_mode(&self, mode: TtyMode) -> Result<(), Error> {
        *lock(&self.mode) = mode;
        Ok(())
    }

    fn size(&self) -> Option<TtySize> {
        *lock(&self.size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_and_lines_share_one_queue_in_order() {
        let console = Console::new(64, None);
        assert_eq!(console.try_read(4), None);
        assert_eq!(console.try_line(), None);
        console.push(b"ab");
        // A line still waiting for its newline has taken nothing.
        assert_eq!(console.try_line(), None);
        assert_eq!(console.try_read(1), Some(b"a".to_vec()));
        console.push(b"c\r\nde\nf");
        assert_eq!(console.try_line(), Some(Some("bc".to_string())));
        assert_eq!(console.readiness(), (4, false));
        assert_eq!(console.try_read(10), Some(b"de\nf".to_vec()));
        console.push(b"last");
        console.finish();
        // Ignored once ended.
        console.push(b"more");
        console.push_eof();
        assert_eq!(console.try_line(), Some(Some("last".to_string())));
        assert_eq!(console.try_line(), Some(None));
        assert_eq!(console.try_read(1), Some(Vec::new()));
        assert_eq!(console.readiness(), (0, true));
    }

    #[test]
    fn a_one_shot_eof_is_read_once_where_it_was_typed() {
        let console = Console::new(64, None);
        console.push(b"ab");
        console.push_eof();
        console.push(b"cd\n");
        console.push_eof();
        console.push_eof();
        // Bytes stop at the EOF; the EOF is one empty read; input goes on.
        assert_eq!(console.readiness(), (2, false));
        assert_eq!(console.try_read(8), Some(b"ab".to_vec()));
        assert_eq!(console.readiness(), (0, true));
        assert_eq!(console.try_read(8), Some(Vec::new()));
        assert_eq!(console.try_line(), Some(Some("cd".to_string())));
        // Two EOFs typed are two reads' worth, by bytes or lines alike.
        assert_eq!(console.try_line(), Some(None));
        assert_eq!(console.try_read(8), Some(Vec::new()));
        assert_eq!(console.try_read(8), None);
        // A partial line before an EOF is a line of its own.
        console.push(b"xy");
        assert_eq!(console.try_line(), None);
        console.push_eof();
        assert_eq!(console.read_line_blocking().as_deref(), Some("xy"));
        assert_eq!(console.read_line_blocking(), None);
        assert_eq!(console.try_line(), None);
    }

    #[test]
    fn a_line_as_long_as_the_queue_is_answered_as_it_stands() {
        let console = Console::new(4, None);
        console.push(b"abcd");
        assert_eq!(console.room(), 0);
        assert_eq!(console.try_line(), Some(Some("abcd".to_string())));
        console.push(&[0xff, b'\n']);
        assert_eq!(console.try_line(), Some(Some("\u{fffd}".to_string())));
    }

    #[test]
    fn the_null_console_is_at_eof_with_no_terminal() {
        let console = Console::null();
        assert_eq!(console.try_read(8), Some(Vec::new()));
        assert_eq!(console.read_line_blocking(), None);
        assert!(!console.is_tty());
        assert_eq!(console.tty(), None);
        assert_eq!(console.mode(), TtyMode::Cooked);
        console.lower().unwrap();
        console.reassert().unwrap();
        let err = console.raise().unwrap_err();
        assert!(matches!(err, Error::Conflict { .. }), "{err}");
        // Without a terminal, a resize is ignored.
        console.resize(TtySize { rows: 1, cols: 1 });
        restore_host_terminal();
        assert!(!host_terminal_is_raw());
    }

    #[tokio::test]
    async fn ready_parks_until_bytes_or_eof_and_takes_nothing() {
        let console = Arc::new(Console::new(64, None));
        let waiter = {
            let console = console.clone();
            tokio::spawn(async move { console.ready().await })
        };
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        console.push(b"xy");
        assert_eq!(waiter.await.unwrap(), (2, false));
        assert_eq!(console.try_read(8), Some(b"xy".to_vec()));
        let waiter = {
            let console = console.clone();
            tokio::spawn(async move { console.ready().await })
        };
        tokio::task::yield_now().await;
        console.push_eof();
        assert_eq!(waiter.await.unwrap(), (0, true));
        assert_eq!(console.try_read(8), Some(Vec::new()));
        let waiter = {
            let console = console.clone();
            tokio::spawn(async move { console.ready().await })
        };
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished(), "the one-shot EOF was read");
        console.finish();
        assert_eq!(waiter.await.unwrap(), (0, true));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_parked_line_read_answers_when_its_newline_arrives() {
        let console = Arc::new(Console::new(64, None));
        let reader = {
            let console = console.clone();
            tokio::spawn(async move { console.read_line().await })
        };
        let blocking = {
            let console = console.clone();
            std::thread::spawn(move || console.read_line_blocking())
        };
        console.push(b"one\ntwo\n");
        let mut lines = vec![reader.await.unwrap(), blocking.join().unwrap()];
        lines.sort();
        assert_eq!(lines, [Some("one".to_string()), Some("two".to_string())]);
    }

    #[test]
    fn the_pump_stops_reading_while_the_queue_is_full() {
        let console = Arc::new(Console::new(4, None));
        let pumping = {
            let console = console.clone();
            std::thread::spawn(move || {
                pump(
                    &console,
                    &mut std::io::Cursor::new(b"abcdefgh".to_vec()),
                    None,
                )
            })
        };
        let mut taken = Vec::new();
        while taken.len() < 8 {
            // Never more than the queue holds.
            assert!(console.readiness().0 <= 4);
            if let Some(bytes) = console.try_read(3) {
                taken.extend(bytes);
            } else {
                std::thread::yield_now();
            }
        }
        pumping.join().unwrap();
        assert_eq!(taken, b"abcdefgh");
        assert_eq!(console.try_read(3), Some(Vec::new()));
    }

    /// A terminal's reads: a line, an EOF (Ctrl-D), another line, EOF, and
    /// then a failure (the terminal went away).
    /// Each read answers the next chunk after blocking for its duration on
    /// a virtual clock, the one its [`TtySource`] times reads by.
    struct Typed {
        chunks: Vec<(&'static [u8], Duration)>,
        clock: Arc<Mutex<std::time::Instant>>,
    }

    /// A pause a human makes: long past [`HANGUP_WINDOW`].
    const TYPED: Duration = Duration::from_secs(1);
    /// A read that did not block.
    const AT_ONCE: Duration = Duration::from_micros(10);

    /// A terminal source reading `chunks`, still a terminal while
    /// `terminal` says so.
    fn typed(
        chunks: Vec<(&'static [u8], Duration)>,
        terminal: Arc<std::sync::atomic::AtomicBool>,
    ) -> (Typed, TtySource) {
        let clock = Arc::new(Mutex::new(std::time::Instant::now()));
        let now = clock.clone();
        let tty = TtySource {
            now: Box::new(move || *now.lock().unwrap()),
            still_terminal: Box::new(move || terminal.load(std::sync::atomic::Ordering::SeqCst)),
        };
        (Typed { chunks, clock }, tty)
    }

    /// Chunks a human typed, a beat apart.
    fn human(chunks: Vec<&'static [u8]>) -> (Typed, TtySource) {
        typed(
            chunks.into_iter().map(|c| (c, TYPED)).collect(),
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
        )
    }

    impl std::io::Read for Typed {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.chunks.is_empty() {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            let (chunk, blocked) = self.chunks.remove(0);
            *self.clock.lock().unwrap() += blocked;
            buf[..chunk.len()].copy_from_slice(chunk);
            Ok(chunk.len())
        }
    }

    /// Pump `source` on a thread; the handle to join.
    fn pumping(
        console: &Arc<Console>,
        (mut source, tty): (Typed, TtySource),
    ) -> std::thread::JoinHandle<()> {
        let console = console.clone();
        std::thread::spawn(move || pump(&console, &mut source, Some(tty)))
    }

    /// Ctrl-D pressed twice, and again after a buffered double press: every
    /// one is an EOF, and input goes on after them.
    #[test]
    fn ctrl_d_pressed_repeatedly_never_ends_stdin() {
        let console = Arc::new(Console::new(64, None));
        let (source, tty) = typed(
            vec![
                (b"a\n", TYPED),
                (b"", TYPED),
                (b"", TYPED),
                // Pressed twice quickly: the second was buffered.
                (b"", TYPED),
                (b"", AT_ONCE),
                (b"b\n", TYPED),
            ],
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
        );
        let pump = pumping(&console, (source, tty));
        let lines: Vec<_> = (0..7).map(|_| console.read_line_blocking()).collect();
        pump.join().unwrap();
        assert_eq!(
            lines,
            [
                Some("a".to_string()),
                None,
                None,
                None,
                None,
                Some("b".to_string()),
                // The source then failed: ended for good.
                None,
            ]
        );
    }

    /// A hung-up terminal answers 0 at once, read after read: two such
    /// reads past an EOF end the input, and nothing after is read.
    #[test]
    fn a_terminal_answering_eof_without_blocking_has_hung_up() {
        let console = Arc::new(Console::new(64, None));
        let (source, tty) = typed(
            vec![
                (b"a", TYPED),
                (b"", AT_ONCE),
                (b"", AT_ONCE),
                (b"", AT_ONCE),
                (b"never", TYPED),
            ],
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
        );
        let pump = pumping(&console, (source, tty));
        assert_eq!(console.read_line_blocking().as_deref(), Some("a"));
        assert_eq!(console.read_line_blocking(), None);
        assert_eq!(console.read_line_blocking(), None);
        pump.join().unwrap();
        for _ in 0..3 {
            assert_eq!(console.try_read(8), Some(Vec::new()));
        }
    }

    /// A source that is no longer a terminal ends at its next EOF.
    #[test]
    fn an_eof_from_what_is_no_longer_a_terminal_is_final() {
        let console = Arc::new(Console::new(64, None));
        let terminal = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (source, tty) = typed(vec![(b"", TYPED), (b"never", TYPED)], terminal);
        pumping(&console, (source, tty)).join().unwrap();
        assert_eq!(console.try_read(8), Some(Vec::new()));
        assert_eq!(console.try_read(8), Some(Vec::new()));
    }

    #[test]
    fn a_terminals_eof_is_one_shot_and_the_pump_reads_on() {
        let console = Arc::new(Console::new(64, None));
        let pump = pumping(&console, human(vec![b"one\n", b"", b"two\n", b""]));
        let mut lines = Vec::new();
        while lines.len() < 5 {
            lines.push(console.read_line_blocking());
        }
        pump.join().unwrap();
        assert_eq!(
            lines,
            [
                Some("one".to_string()),
                None,
                Some("two".to_string()),
                None,
                // The read error ended it for good.
                None,
            ]
        );
        assert_eq!(console.try_read(1), Some(Vec::new()));
        assert_eq!(console.try_read(1), Some(Vec::new()));
    }

    /// A source that is interrupted once, then fails.
    struct Flaky(u8);

    impl std::io::Read for Flaky {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            self.0 += 1;
            match self.0 {
                1 => Err(std::io::ErrorKind::Interrupted.into()),
                _ => Err(std::io::ErrorKind::Other.into()),
            }
        }
    }

    #[test]
    fn a_read_error_ends_the_input_and_an_interruption_does_not() {
        let console = Console::new(4, None);
        let mut source = Flaky(0);
        pump(&console, &mut source, None);
        assert_eq!(source.0, 2);
        assert_eq!(console.try_read(1), Some(Vec::new()));
        // An ended queue wants nothing more.
        assert_eq!(console.wait_for_room(), None);
        console.wait_for_eof_read();
        pump(&console, &mut std::io::Cursor::new(b"late".to_vec()), None);
        assert_eq!(console.try_read(4), Some(Vec::new()));
    }

    fn scripted(rows: u16, cols: u16) -> (Arc<ScriptedTerminal>, Arc<Console>) {
        let terminal = Arc::new(ScriptedTerminal::new());
        let console = Arc::new(Console::new(
            8,
            Some((terminal.clone(), TtySize { rows, cols })),
        ));
        (terminal, console)
    }

    #[tokio::test]
    async fn a_terminal_reports_its_mode_and_size_changes() {
        let (terminal, console) = scripted(24, 80);
        let state = console.tty().unwrap();
        assert_eq!((state.mode, state.rev), (TtyMode::Cooked, 0));
        console.raise().unwrap();
        assert_eq!(*terminal.mode.lock().unwrap(), TtyMode::Raw);
        assert_eq!(console.mode(), TtyMode::Raw);
        let waiter = {
            let console = console.clone();
            tokio::spawn(async move { console.size_changed(0).await })
        };
        // The same size is no change.
        console.resize(TtySize { rows: 24, cols: 80 });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        console.resize(TtySize {
            rows: 40,
            cols: 100,
        });
        let changed = waiter.await.unwrap().unwrap();
        assert_eq!(changed.rev, 1);
        assert_eq!(
            changed.size_value(),
            Value::Map(std::collections::BTreeMap::from([
                ("rows".to_string(), Value::Integer(40)),
                ("cols".to_string(), Value::Integer(100)),
                ("rev".to_string(), Value::Integer(1)),
            ]))
        );
        // An older revision answers at once.
        assert_eq!(console.size_changed(0).await.unwrap().rev, 1);
        let err = Console::null().size_changed(0).await.unwrap_err();
        assert!(matches!(err, Error::Conflict { .. }), "{err}");
    }

    /// A terminal that reports its size is sampled on a `tty` read and
    /// polled only while a change is awaited.
    #[tokio::test]
    async fn a_sampled_terminal_is_polled_only_while_a_change_is_awaited() {
        let (terminal, console) = scripted(24, 80);
        *terminal.size.lock().unwrap() = Some(TtySize { rows: 30, cols: 80 });
        // Sampled at the read, not at creation.
        let state = console.tty().unwrap();
        assert_eq!((state.size.rows, state.rev), (30, 1));
        let waiter = {
            let console = console.clone();
            tokio::spawn(async move { console.size_changed(1).await })
        };
        tokio::time::sleep(SIZE_POLL + SIZE_POLL / 2).await;
        assert!(!waiter.is_finished());
        *terminal.size.lock().unwrap() = Some(TtySize { rows: 31, cols: 80 });
        // Seen by the next poll, with no resize reported.
        let changed = tokio::time::timeout(SIZE_POLL * 8, waiter)
            .await
            .expect("polled")
            .unwrap()
            .unwrap();
        assert_eq!((changed.size.rows, changed.rev), (31, 2));
    }

    /// Holds are counted: the terminal is cooked only when the last holder
    /// lets go, and every change is applied — a terminal restored behind
    /// the console's back is raised again by the next raise.
    #[test]
    fn raw_holds_are_counted_and_always_applied() {
        let (terminal, console) = scripted(24, 80);
        let mode = || *terminal.mode.lock().unwrap();
        console.raise().unwrap();
        console.raise().unwrap();
        console.lower().unwrap();
        assert_eq!((mode(), console.mode()), (TtyMode::Raw, TtyMode::Raw));
        // Restored outside the console: its holds still say raw.
        *terminal.mode.lock().unwrap() = TtyMode::Cooked;
        console.reassert().unwrap();
        assert_eq!(mode(), TtyMode::Raw);
        *terminal.mode.lock().unwrap() = TtyMode::Cooked;
        console.raise().unwrap();
        assert_eq!(mode(), TtyMode::Raw);
        console.lower().unwrap();
        console.lower().unwrap();
        assert_eq!((mode(), console.mode()), (TtyMode::Cooked, TtyMode::Cooked));
        // Letting go more than was held applies cooked again, harmlessly.
        console.lower().unwrap();
        assert_eq!(mode(), TtyMode::Cooked);
        // A hold outlives a host's restore: re-asserting it applies raw.
        console.raise().unwrap();
        *terminal.mode.lock().unwrap() = TtyMode::Cooked;
        assert_eq!(console.mode(), TtyMode::Raw);
        console.reassert().unwrap();
        assert_eq!(mode(), TtyMode::Raw);
    }

    #[test]
    fn only_the_main_threads_panic_ends_the_process() {
        assert!(panic_ends_process(Some("main")));
        assert!(!panic_ends_process(Some("tokio-runtime-worker")));
        assert!(!panic_ends_process(None));
    }

    /// The hook restores only for a panic on a thread the predicate names
    /// fatal — never for one a block's run catches — and reports every
    /// panic through the previous hook, which the test puts back.
    #[test]
    fn the_panic_hook_restores_only_for_fatal_panics() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let restored = Arc::new(AtomicUsize::new(0));
        let reported = Arc::new(AtomicUsize::new(0));
        // A known previous hook, counting what it is shown from the
        // test's own threads (other tests may panic meanwhile).
        let original: PanicHook = Arc::from(std::panic::take_hook());
        let counting = reported.clone();
        let forward = original.clone();
        std::panic::set_hook(Box::new(move |info| {
            if std::thread::current()
                .name()
                .is_some_and(|name| name.starts_with("hook-test-"))
            {
                counting.fetch_add(1, Ordering::SeqCst);
            }
            forward(info);
        }));
        let count = restored.clone();
        let counting_hook = install_restoring_hook(
            |name| name == Some("hook-test-fatal"),
            move || {
                count.fetch_add(1, Ordering::SeqCst);
            },
        );
        let panic_on = |name: &str| {
            std::thread::Builder::new()
                .name(name.into())
                .spawn(|| std::panic::catch_unwind(|| panic!("caught")).is_err())
                .unwrap()
                .join()
                .unwrap()
        };
        assert!(panic_on("hook-test-block"));
        assert_eq!(restored.load(Ordering::SeqCst), 0, "a caught panic");
        assert!(panic_on("hook-test-fatal"));
        assert_eq!(restored.load(Ordering::SeqCst), 1);
        assert_eq!(reported.load(Ordering::SeqCst), 2, "both reported");
        // Put the original hook back: no process-wide hook leaks.
        drop(std::panic::take_hook());
        drop(counting_hook);
        std::panic::set_hook(Box::new(move |info| original(info)));
        assert!(panic_on("hook-test-after"));
        assert_eq!(restored.load(Ordering::SeqCst), 1);
        assert_eq!(reported.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn modes_parse_from_their_names_only() {
        assert_eq!(
            TtyMode::from_value(&Value::from("raw")).unwrap(),
            TtyMode::Raw
        );
        assert_eq!(
            TtyMode::from_value(&Value::from("cooked")).unwrap(),
            TtyMode::Cooked
        );
        for bad in [Value::from("RAW"), Value::Null, Value::Bool(true)] {
            let err = TtyMode::from_value(&bad).unwrap_err();
            assert!(matches!(err, Error::InvalidArgument { .. }), "{bad:?}");
        }
        assert_eq!(TtyMode::Raw.as_str(), "raw");
    }
}
