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

use std::collections::{BTreeSet, VecDeque};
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

    /// The next line for a reader whose input is ending (its block was
    /// asked to shut down), without parking: a whole line if one is
    /// queued, else what is left (a partial line) as its last line; `None`
    /// when nothing is queued before the next EOF (a one-shot EOF at the
    /// front is consumed: it ends the input all the same).
    pub fn take_last_line(&self) -> Option<String> {
        let mut input = self.input();
        let line = if input.at_mark() {
            input.marks.pop_front();
            None
        } else {
            let readable = input.readable().min(self.capacity);
            if readable == 0 {
                return None;
            }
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
        line.map(|line| String::from_utf8_lossy(&line).into_owned())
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

/// Which stream a [`ConsoleOutput`] segment goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lane {
    /// Standard output: bounded.
    Out,
    /// Standard error: unbounded, but ordered after the output queued
    /// before it.
    Err,
}

/// Where a [`ConsoleOutput`] delivers bytes synchronously (a scripted
/// console's capture); without one, a writer thread drains it.
type OutputSink = Box<dyn Fn(Lane, &[u8]) + Send + Sync>;

struct OutState {
    /// Segments not yet taken, in the order written.
    queue: VecDeque<(Lane, Vec<u8>)>,
    /// Standard-output bytes in `queue`.
    queued: usize,
    /// Standard-error bytes in `queue`: at most the capacity, beyond
    /// which stderr goes straight out ([`ConsoleOutput::write_err`]).
    err_queued: usize,
    /// Standard-output bytes a writer took and has not finished writing:
    /// still not room.
    in_flight: usize,
    /// Delivery paused ([`ConsoleOutput::hold`]): writes queue.
    held: bool,
    /// Parked writers take turns ([`ConsoleOutput::write_blocking`]): the
    /// next ticket to hand out, and the one whose turn it is.
    next_ticket: u64,
    serving: u64,
    /// Tickets whose writer gave up before its turn came (a cancelled
    /// [`ConsoleOutput::write_parked`]): skipped when the turn reaches them.
    abandoned: BTreeSet<u64>,
}

impl OutState {
    fn empty(&self) -> bool {
        self.queue.is_empty() && self.in_flight == 0
    }

    /// Pass the turn to the next writer still waiting for it.
    fn advance(&mut self) {
        self.serving += 1;
        while self.abandoned.remove(&self.serving) {
            self.serving += 1;
        }
    }

    /// A parked writer waits its turn: non-parking writes yield to it.
    fn waiting(&self) -> bool {
        self.next_ticket != self.serving
    }
}

/// A console's output, bounded like a network connection's transmit
/// (spec 09, *Console*): `iso/console/tx` moves a whole chunk (at most the
/// capacity, 64 KiB for a host) or answers `Overloaded`, `tx/room` says how
/// much fits, and `tx/ready` parks until something does — so a
/// single-threaded block is never parked by a slow standard output.
///
/// Bytes leave through a sink, synchronously ([`Self::with_sink`]), or
/// through a writer thread ([`Self::take_blocking`] and
/// [`Self::written`]). Writes that may park — `iso/stdio/stdout` lines —
/// go through the same queue in turn ([`Self::write_blocking`]; a parked
/// line is never starved by small non-parking writes), and standard error
/// ([`Self::write_err`]) in its own lane of it, so stderr does not
/// overtake stdout written before it — up to a capacity of queued stderr,
/// past which it goes straight out (out of order, but never lost or piled
/// up unseen behind a stuck stdout).
pub struct ConsoleOutput {
    state: Mutex<OutState>,
    capacity: usize,
    sink: Option<OutputSink>,
    /// Wakes async waiters for room.
    gate: Gate,
    /// Wakes the writer, blocking writers and drain waiters.
    changed: Condvar,
}

impl ConsoleOutput {
    fn build(capacity: usize, sink: Option<OutputSink>) -> Self {
        Self {
            state: Mutex::new(OutState {
                queue: VecDeque::new(),
                queued: 0,
                err_queued: 0,
                in_flight: 0,
                held: false,
                next_ticket: 0,
                serving: 0,
                abandoned: BTreeSet::new(),
            }),
            capacity: capacity.max(1),
            sink,
            gate: Gate::new(),
            changed: Condvar::new(),
        }
    }

    /// An output of `capacity` bytes drained by a writer thread.
    pub fn new(capacity: usize) -> Self {
        Self::build(capacity, None)
    }

    /// An output of `capacity` bytes that delivers to `sink` as it is
    /// written, unless [`held`](Self::hold).
    pub fn with_sink(capacity: usize, sink: impl Fn(Lane, &[u8]) + Send + Sync + 'static) -> Self {
        Self::build(capacity, Some(Box::new(sink)))
    }

    /// The largest chunk one non-parking write may move.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    fn room_in(&self, state: &OutState) -> usize {
        self.capacity.saturating_sub(state.queued + state.in_flight)
    }

    /// The bytes a write takes now (0 while a parked writer waits its
    /// turn).
    pub fn room(&self) -> usize {
        let state = lock(&self.state);
        if state.waiting() {
            0
        } else {
            self.room_in(&state)
        }
    }

    /// Queue (or deliver) one segment.
    fn put(&self, state: &mut OutState, lane: Lane, bytes: &[u8]) {
        match &self.sink {
            Some(sink) if !state.held && state.queue.is_empty() => sink(lane, bytes),
            _ => {
                match lane {
                    Lane::Out => state.queued += bytes.len(),
                    Lane::Err => state.err_queued += bytes.len(),
                }
                state.queue.push_back((lane, bytes.to_vec()));
                self.changed.notify_all();
            }
        }
    }

    /// Move the whole of `bytes`, or nothing: `Overloaded` when it does not
    /// fit the room (or a parked writer has the turn), `InvalidArgument`
    /// past [`Self::capacity`] — it could never fit. An empty write moves
    /// nothing and succeeds.
    pub fn try_write(&self, bytes: &[u8]) -> Result<(), Error> {
        if bytes.is_empty() {
            return Ok(());
        }
        if bytes.len() > self.capacity {
            return Err(Error::invalid_argument(format!(
                "console/tx: a write is at most {} bytes ({} given)",
                self.capacity,
                bytes.len()
            )));
        }
        let mut state = lock(&self.state);
        if state.waiting() || bytes.len() > self.room_in(&state) {
            return Err(Error::overloaded(format!(
                "console/tx: {} bytes do not fit the room of {} (read tx/room, or wait on tx/ready)",
                bytes.len(),
                if state.waiting() { 0 } else { self.room_in(&state) }
            )));
        }
        self.put(&mut state, Lane::Out, bytes);
        Ok(())
    }

    /// Move all of `bytes`, parking the calling thread for room as needed:
    /// parked writers go in the order they came, each moving its whole
    /// write (in capacity-sized pieces) before the next, and non-parking
    /// writes wait behind them.
    pub fn write_blocking(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        // The turn passes however this write ends — a sink that panics
        // included — so the queue is never wedged behind it.
        let turn = self.take_turn();
        let mut state = lock(&self.state);
        for chunk in bytes.chunks(self.capacity) {
            while state.serving != turn.ticket || chunk.len() > self.room_in(&state) {
                state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            self.put(&mut state, Lane::Out, chunk);
        }
    }

    /// [`Self::write_blocking`] for async callers: parks the task, not the
    /// thread, in the same turn order. Dropping the future (a cancelled
    /// write) gives up its turn: what it had not yet moved is never
    /// written, and the writers behind it go on.
    pub async fn write_parked(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let turn = self.take_turn();
        for chunk in bytes.chunks(self.capacity) {
            self.gate
                .wait_until(|| {
                    let mut state = lock(&self.state);
                    if state.serving != turn.ticket || chunk.len() > self.room_in(&state) {
                        return None;
                    }
                    self.put(&mut state, Lane::Out, chunk);
                    Some(())
                })
                .await;
        }
    }

    /// The next turn among parked writers.
    fn take_turn(&self) -> Turn<'_> {
        let mut state = lock(&self.state);
        state.next_ticket += 1;
        Turn {
            output: self,
            ticket: state.next_ticket - 1,
        }
    }

    /// Standard error, never waiting for room: queued behind the output
    /// written before it, so it does not overtake it — while at most
    /// [`Self::capacity`] bytes of it wait. Past that (behind a stuck
    /// stdout) it goes straight out, ahead of the queue: out of order, but
    /// never lost and never piling up unseen. That direct write blocks
    /// as long as the host's stderr does (spec 09: `err` may park).
    pub fn write_err(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut state = lock(&self.state);
        let queues = !state.queue.is_empty() || state.held;
        if queues && state.err_queued + bytes.len() > self.capacity {
            match &self.sink {
                Some(sink) => sink(Lane::Err, bytes),
                None => {
                    drop(state);
                    let _ = std::io::Write::write_all(&mut std::io::stderr(), bytes);
                }
            }
            return;
        }
        self.put(&mut state, Lane::Err, bytes);
    }

    /// Park until a write would move something; the room then.
    pub async fn ready(&self) -> usize {
        self.gate
            .wait_until(|| {
                let state = lock(&self.state);
                let room = self.room_in(&state);
                (!state.waiting() && room > 0).then_some(room)
            })
            .await
    }

    /// Writer side: park until there are segments (and delivery is not
    /// held), and take them, in order; report their standard-output bytes
    /// [`written`](Self::written) once out.
    pub fn take_blocking(&self) -> Vec<(Lane, Vec<u8>)> {
        let mut state = lock(&self.state);
        while state.queue.is_empty() || state.held {
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        let segments: Vec<(Lane, Vec<u8>)> = state.queue.drain(..).collect();
        state.in_flight += state.queued;
        state.queued = 0;
        state.err_queued = 0;
        segments
    }

    /// Writer side: `count` standard-output bytes taken are out; their
    /// room is free.
    pub fn written(&self, count: usize) {
        let mut state = lock(&self.state);
        state.in_flight = state.in_flight.saturating_sub(count);
        drop(state);
        self.changed.notify_all();
        self.gate.notify();
    }

    /// Pause (`true`) or resume delivery: while held, writes queue and the
    /// room shrinks, as behind a slow terminal. Resuming a sink output
    /// delivers what queued, in order.
    pub fn hold(&self, held: bool) {
        let mut state = lock(&self.state);
        state.held = held;
        if !held {
            if let Some(sink) = &self.sink {
                for (lane, bytes) in state.queue.drain(..) {
                    sink(lane, &bytes);
                }
                state.queued = 0;
                state.err_queued = 0;
            }
        }
        drop(state);
        self.changed.notify_all();
        self.gate.notify();
    }

    /// Park until everything written is out, at most `timeout`; whether it
    /// all went. A parked write still moving its pieces
    /// ([`Self::write_blocking`]) counts: drained means the whole of it
    /// is out, not the pieces that happened to be queued.
    pub fn drain(&self, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut state = lock(&self.state);
        while !state.empty() || state.waiting() {
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            state = self
                .changed
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }
}

/// A parked writer's turn: passed on when dropped, however the write ends
/// — or, dropped before it came, skipped when it does.
struct Turn<'a> {
    output: &'a ConsoleOutput,
    ticket: u64,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut state = lock(&self.output.state);
        if state.serving == self.ticket {
            state.advance();
        } else {
            state.abandoned.insert(self.ticket);
        }
        drop(state);
        self.output.changed.notify_all();
        self.output.gate.notify();
    }
}

static HOST_OUT: OnceLock<Arc<ConsoleOutput>> = OnceLock::new();

/// The host process's standard output (bounded) and standard error (its
/// own lane, ordered with it): written by one `fw-stdout` thread, started
/// on first use.
pub(crate) fn host_output() -> Arc<ConsoleOutput> {
    HOST_OUT
        .get_or_init(|| {
            let output = Arc::new(ConsoleOutput::new(CONSOLE_BUFFER));
            let writer = output.clone();
            let _ = std::thread::Builder::new()
                .name("fw-stdout".into())
                .spawn(move || loop {
                    let mut out = 0;
                    for (lane, bytes) in writer.take_blocking() {
                        // A failed terminal write is not the block's concern.
                        match lane {
                            Lane::Out => {
                                out += bytes.len();
                                let mut stdout = std::io::stdout();
                                let _ = std::io::Write::write_all(&mut stdout, &bytes);
                                let _ = std::io::Write::flush(&mut stdout);
                            }
                            Lane::Err => {
                                let _ = std::io::Write::write_all(&mut std::io::stderr(), &bytes);
                            }
                        }
                    }
                    writer.written(out);
                });
            output
        })
        .clone()
}

/// Write `bytes` to the host's standard error behind whatever blocks wrote
/// to its standard output before (never parking): how the runtime's own
/// diagnostics keep their place.
pub fn host_err(bytes: &[u8]) {
    host_output().write_err(bytes);
}

/// Wait (at most `timeout`) until everything written to the host's
/// standard output and error is out; whether it all went. Output is
/// written by a thread of its own, so an embedder whose blocks write to
/// the host's stdout calls this before its process exits — `fw` does, on
/// every exit path and on a panic that ends the process.
pub fn flush_host_output(timeout: Duration) -> bool {
    HOST_OUT.get().is_none_or(|output| output.drain(timeout))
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
    install_restoring_hook(ends_process, || {
        // What blocks wrote is out first (briefly: the report must not
        // wait on a stuck stdout), then the terminal is cooked.
        flush_host_output(Duration::from_secs(1));
        restore_host_terminal();
    });
}

#[cfg(all(unix, feature = "terminal"))]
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

#[cfg(not(all(unix, feature = "terminal")))]
mod host {
    use std::sync::Arc;

    use super::{Terminal, TtySize};

    /// No terminal control off unix, or without the `terminal` feature: a
    /// host console is never a tty.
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

    type Captured = Arc<Mutex<Vec<(Lane, Vec<u8>)>>>;

    fn captured() -> (Captured, ConsoleOutput) {
        let seen: Captured = Arc::default();
        let sink = seen.clone();
        let output = ConsoleOutput::with_sink(8, move |lane, bytes| {
            sink.lock().unwrap().push((lane, bytes.to_vec()))
        });
        (seen, output)
    }

    fn text(seen: &Captured) -> String {
        seen.lock()
            .unwrap()
            .iter()
            .map(|(lane, bytes)| match lane {
                Lane::Out => String::from_utf8_lossy(bytes).into_owned(),
                Lane::Err => format!("<{}>", String::from_utf8_lossy(bytes)),
            })
            .collect()
    }

    /// Output moves whole chunks or answers `Overloaded` within the room;
    /// a chunk past the capacity is `InvalidArgument` (it could never
    /// fit); held, it queues and its room shrinks, and resuming delivers
    /// in order — stderr in its place among it.
    #[test]
    fn output_moves_whole_chunks_within_its_room() {
        let (seen, output) = captured();
        assert_eq!((output.capacity(), output.room()), (8, 8));
        output.try_write(b"").unwrap();
        output.try_write(b"flowing").unwrap();
        assert_eq!(text(&seen), "flowing");
        let huge = output.try_write(b"0123456789").unwrap_err();
        assert!(matches!(huge, Error::InvalidArgument { .. }), "{huge}");
        output.hold(true);
        output.try_write(b"abc").unwrap();
        output.write_err(b"oops");
        assert_eq!(output.room(), 5);
        let refused = output.try_write(b"defghi").unwrap_err();
        assert!(matches!(refused, Error::Overloaded { .. }), "{refused}");
        output.try_write(b"defgh").unwrap();
        assert_eq!(output.room(), 0);
        output.write_err(b"");
        assert!(!output.drain(Duration::from_millis(1)));
        assert_eq!(text(&seen), "flowing");
        output.hold(false);
        assert!(output.drain(Duration::from_millis(1)));
        // stderr kept its place: after the stdout written before it.
        assert_eq!(text(&seen), "flowingabc<oops>defgh");
        assert_eq!(output.room(), 8);
    }

    /// Behind a stuck stdout, stderr queues in order up to the capacity,
    /// then goes straight out: never lost, never piling up unseen.
    #[test]
    fn stderr_past_its_cap_goes_straight_out() {
        let (seen, output) = captured();
        output.hold(true);
        output.try_write(b"stuck").unwrap();
        output.write_err(b"12345678");
        assert_eq!(text(&seen), "");
        // The lane is full (8 bytes): this one is not held back.
        output.write_err(b"urgent");
        assert_eq!(text(&seen), "<urgent>");
        output.hold(false);
        assert_eq!(text(&seen), "<urgent>stuck<12345678>");
        // Drained, the lane takes its fill again.
        output.hold(true);
        output.try_write(b"x").unwrap();
        output.write_err(b"in order");
        output.hold(false);
        assert!(text(&seen).ends_with("x<in order>"), "{}", text(&seen));
    }

    /// A sink that panics mid-write cannot wedge the queue: the turn passes
    /// anyway, and the next parked write goes through.
    #[test]
    fn a_panicking_sink_passes_the_turn_on() {
        let output = Arc::new(ConsoleOutput::with_sink(8, |_, bytes| {
            assert!(bytes != b"boom", "the sink failed");
        }));
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            output.write_blocking(b"boom");
        }));
        assert!(failed.is_err());
        let (done, finished) = std::sync::mpsc::channel();
        let next = output.clone();
        std::thread::spawn(move || {
            next.write_blocking(b"fine");
            done.send(()).unwrap();
        });
        finished
            .recv_timeout(Duration::from_secs(5))
            .expect("the next parked write was not wedged");
        output.try_write(b"ok").unwrap();
    }

    /// A parked stdout line takes its turn: small non-parking writes that
    /// would fit wait behind it (the room reads 0 while it waits) instead
    /// of starving it, and a line longer than the capacity goes out whole,
    /// in pieces, before anything else.
    #[test]
    fn a_parked_line_is_never_starved_by_small_writes() {
        let (seen, output) = captured();
        let output = Arc::new(output);
        output.hold(true);
        output.try_write(b"1234567").unwrap();
        let line = {
            let output = output.clone();
            std::thread::spawn(move || output.write_blocking(b"a long parked line"))
        };
        while !lock(&output.state).waiting() {
            std::thread::yield_now();
        }
        assert_eq!(output.room(), 0);
        // One byte of room, but the parked line has the turn.
        let yielded = output.try_write(b"x").unwrap_err();
        assert!(matches!(yielded, Error::Overloaded { .. }), "{yielded}");
        output.hold(false);
        line.join().unwrap();
        output.try_write(b"x").unwrap();
        assert_eq!(text(&seen), "1234567a long parked linex");
    }

    /// An async parked write waits its turn like a blocking one, and a
    /// cancelled one (its future dropped before its turn came) gives the
    /// turn up: the writer ahead finishes, the next one goes, nothing
    /// wedges and the dropped bytes never go out.
    #[tokio::test]
    async fn a_cancelled_parked_write_gives_up_its_turn() {
        let (seen, output) = captured();
        let output = Arc::new(output);
        output.hold(true);
        output.try_write(b"1234567").unwrap();
        let ahead = {
            let output = output.clone();
            std::thread::spawn(move || output.write_blocking(b"ahead"))
        };
        while !lock(&output.state).waiting() {
            std::thread::yield_now();
        }
        let dropped =
            tokio::time::timeout(Duration::from_millis(20), output.write_parked(b"dropped")).await;
        assert!(dropped.is_err(), "the write had no room");
        output.hold(false);
        ahead.join().unwrap();
        tokio::time::timeout(Duration::from_secs(5), output.write_parked(b"after"))
            .await
            .expect("the abandoned turn was skipped");
        assert!(!lock(&output.state).waiting());
        output.try_write(b"!").unwrap();
        assert_eq!(text(&seen), "1234567aheadafter!");
    }

    /// A drain waits for a parked write's every piece, not just those
    /// queued when it looked: it is not drained while the writer waits.
    #[test]
    fn a_drain_waits_for_a_parked_write_to_finish() {
        let (seen, output) = captured();
        let output = Arc::new(output);
        output.hold(true);
        let line = {
            let output = output.clone();
            std::thread::spawn(move || output.write_blocking(b"0123456789abcdef"))
        };
        // Its first piece queued (the turn is taken before it is), the
        // second waiting for room.
        while lock(&output.state).queued < 8 {
            std::thread::yield_now();
        }
        // Queue emptied (as a writer thread would), the write still owed.
        lock(&output.state).queue.clear();
        lock(&output.state).queued = 0;
        assert!(!output.drain(Duration::from_millis(1)));
        let drained = {
            let output = output.clone();
            std::thread::spawn(move || output.drain(Duration::from_secs(10)))
        };
        // Resumed: the write moves its last piece, and only then is the
        // output drained.
        output.hold(false);
        line.join().unwrap();
        assert!(drained.join().unwrap());
        assert_eq!(text(&seen), "89abcdef");
    }

    /// A writer thread drains an output without a sink: room comes back
    /// only once a chunk is written, `ready` parks until then, and a
    /// blocking write waits its turn.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_writer_thread_frees_room_as_it_writes() {
        let output = Arc::new(ConsoleOutput::new(4));
        output.try_write(b"abcd").unwrap();
        assert_eq!(output.room(), 0);
        let writer = output.clone();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            let mut got = Vec::new();
            while got.len() < 6 {
                let segments = writer.take_blocking();
                wait.recv().unwrap();
                let mut out = 0;
                for (lane, bytes) in segments {
                    assert_eq!(lane, Lane::Out);
                    out += bytes.len();
                    got.extend_from_slice(&bytes);
                }
                writer.written(out);
            }
            got
        });
        // Taken but not written: still no room.
        let ready = tokio::spawn({
            let output = output.clone();
            async move { output.ready().await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!ready.is_finished());
        assert_eq!(output.room(), 0);
        go.send(()).unwrap();
        assert_eq!(ready.await.unwrap(), 4);
        let blocking = {
            let output = output.clone();
            std::thread::spawn(move || output.write_blocking(b"ef"))
        };
        go.send(()).unwrap();
        blocking.join().unwrap();
        assert_eq!(thread.join().unwrap(), b"abcdef");
        assert!(output.drain(Duration::from_secs(1)));
        // Nothing queued: ready answers at once.
        assert_eq!(output.ready().await, 4);
        output.write_blocking(b"");
    }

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
