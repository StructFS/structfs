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
//! is left at EOF), a byte read takes up to `max` bytes from the front.
//! A line read that is still waiting for its newline has taken nothing,
//! so a byte read meanwhile takes from the front, and the line read later
//! answers with what remains through the newline.
//!
//! The queue is bounded ([`CONSOLE_BUFFER`] bytes): the host's pump stops
//! reading stdin while it is full, so input backs up into the terminal (or
//! pipe) instead of the block's memory. A line longer than the queue is
//! answered in queue-sized pieces, so a full queue never wedges a line
//! read. A [`DuplexStream`](structfs_service::handles::DuplexStream) would
//! serve the bytes alone, but line reads need to look for the newline
//! before taking anything, which a consuming stream cannot do; the queue
//! reuses its [`Gate`] for lost-wakeup-proof readiness instead.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use structfs_core_store::{Error, Value};
use structfs_service::handles::Gate;

/// The console input queue's capacity, in bytes.
pub const CONSOLE_BUFFER: usize = 64 * 1024;

/// The most bytes one `iso/console/rx/{max}` read may ask for.
pub const MAX_CONSOLE_READ: usize = CONSOLE_BUFFER;

/// A terminal's input mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TtyMode {
    /// The terminal's own line discipline: input arrives a line at a time,
    /// echoed, with signals and editing keys interpreted.
    Cooked,
    /// No line discipline: every byte arrives as typed, unechoed.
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

/// What a console with a terminal drives: the terminal's mode. Its size is
/// reported to the console ([`Console::resize`]) by whoever watches it.
pub trait Terminal: Send + Sync {
    /// Put the terminal in `mode`.
    fn set_mode(&self, mode: TtyMode) -> Result<(), Error>;
}

/// A terminal's state as `iso/console/tty` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TtyState {
    /// The mode last set.
    pub mode: TtyMode,
    /// The size now.
    pub size: TtySize,
    /// The size's revision: it counts the changes since the console began.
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

struct Input {
    bytes: VecDeque<u8>,
    eof: bool,
}

struct Tty {
    terminal: Arc<dyn Terminal>,
    state: Mutex<TtyState>,
    gate: Gate,
}

/// Started on first use: what a host console does to begin reading its
/// input, or watching its terminal's size.
type Activation = Mutex<Option<Box<dyn FnOnce() + Send>>>;

/// A console: one bounded input queue (bytes and lines alike), and the
/// terminal it may have.
pub struct Console {
    input: Mutex<Input>,
    /// Wakes async readers (and watches) when input arrives or ends.
    gate: Gate,
    /// Wakes a blocking producer when room frees, and blocking line readers
    /// when input arrives.
    changed: Condvar,
    capacity: usize,
    tty: Option<Tty>,
    start_input: Activation,
    start_tty: Activation,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Take the first `count` bytes of `bytes`.
fn take_front(bytes: &mut VecDeque<u8>, count: usize) -> Vec<u8> {
    bytes.drain(..count).collect()
}

impl Console {
    /// A console with an open, empty input queue of `capacity` bytes, and
    /// `terminal` (at `size`) when it has one.
    pub fn new(capacity: usize, terminal: Option<(Arc<dyn Terminal>, TtySize)>) -> Self {
        Self {
            input: Mutex::new(Input {
                bytes: VecDeque::new(),
                eof: false,
            }),
            gate: Gate::new(),
            changed: Condvar::new(),
            capacity: capacity.max(1),
            tty: terminal.map(|(terminal, size)| Tty {
                terminal,
                state: Mutex::new(TtyState {
                    mode: TtyMode::Cooked,
                    size,
                    rev: 0,
                }),
                gate: Gate::new(),
            }),
            start_input: Mutex::new(None),
            start_tty: Mutex::new(None),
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

    /// Run `start` the first time this console's terminal is consulted.
    pub fn on_first_tty(&self, start: impl FnOnce() + Send + 'static) {
        *lock(&self.start_tty) = Some(Box::new(start));
    }

    fn activate(activation: &Activation) {
        let start = lock(activation).take();
        if let Some(start) = start {
            start();
        }
    }

    fn input(&self) -> MutexGuard<'_, Input> {
        Self::activate(&self.start_input);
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
    /// input is not bounded; the host pump asks for [`Self::room`] first).
    /// Ignored after [`Self::finish`].
    pub fn push(&self, bytes: &[u8]) {
        let mut input = lock(&self.input);
        if input.eof {
            return;
        }
        input.bytes.extend(bytes);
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

    /// End the input: once the queue drains, reads answer EOF.
    pub fn finish(&self) {
        lock(&self.input).eof = true;
        self.notify_input();
    }

    // === consumer side ===

    /// Take up to `max` bytes without parking: `None` when nothing has
    /// arrived yet, an empty vector exactly at EOF.
    pub fn try_read(&self, max: usize) -> Option<Vec<u8>> {
        let mut input = self.input();
        if input.bytes.is_empty() {
            return input.eof.then(Vec::new);
        }
        let count = max.min(input.bytes.len());
        let bytes = take_front(&mut input.bytes, count);
        drop(input);
        self.notify_input();
        Some(bytes)
    }

    /// `(readable, eof)`: the bytes a read would take now, and whether the
    /// input has ended with nothing left.
    pub fn readiness(&self) -> (usize, bool) {
        let input = self.input();
        (input.bytes.len(), input.eof && input.bytes.is_empty())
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
    /// arrived, `Some(None)` at EOF, `Some(Some(line))` otherwise — without
    /// its LF or CRLF, invalid UTF-8 replaced. What is left at EOF is a
    /// last line; a line as long as the queue is answered as it stands.
    pub fn try_line(&self) -> Option<Option<String>> {
        let mut input = self.input();
        let taken = match input.bytes.iter().position(|b| *b == b'\n') {
            Some(newline) => {
                let mut line = take_front(&mut input.bytes, newline + 1);
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                line
            }
            None if input.bytes.is_empty() && input.eof => return Some(None),
            None if input.eof || input.bytes.len() >= self.capacity => {
                let count = input.bytes.len();
                take_front(&mut input.bytes, count)
            }
            None => return None,
        };
        drop(input);
        self.notify_input();
        Some(Some(String::from_utf8_lossy(&taken).into_owned()))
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
            let whole =
                input.eof || input.bytes.contains(&b'\n') || input.bytes.len() >= self.capacity;
            if !whole {
                drop(self.changed.wait(input).unwrap_or_else(|e| e.into_inner()));
            }
        }
    }

    // === the terminal ===

    fn tty_part(&self) -> Option<&Tty> {
        let tty = self.tty.as_ref()?;
        Self::activate(&self.start_tty);
        Some(tty)
    }

    /// Whether this console has a terminal.
    pub fn is_tty(&self) -> bool {
        self.tty.is_some()
    }

    /// The terminal's state; `None` when there is no terminal.
    pub fn tty(&self) -> Option<TtyState> {
        self.tty_part().map(|tty| *lock(&tty.state))
    }

    /// The mode now: always cooked without a terminal.
    pub fn mode(&self) -> TtyMode {
        self.tty().map_or(TtyMode::Cooked, |state| state.mode)
    }

    /// Put the terminal in `mode`. Without a terminal, cooked is what the
    /// console already is (`Ok`), and raw is a `Conflict`.
    pub fn set_mode(&self, mode: TtyMode) -> Result<(), Error> {
        let Some(tty) = self.tty_part() else {
            return match mode {
                TtyMode::Cooked => Ok(()),
                TtyMode::Raw => Err(Error::conflict(
                    "console/tty/mode: not a terminal, so it has no raw mode",
                )),
            };
        };
        let mut state = lock(&tty.state);
        if state.mode != mode {
            tty.terminal.set_mode(mode)?;
            state.mode = mode;
        }
        Ok(())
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
    /// Without a terminal the size never changes: a `Conflict`.
    pub async fn size_changed(&self, rev: u64) -> Result<TtyState, Error> {
        let Some(tty) = self.tty_part() else {
            return Err(Error::conflict(
                "console/tty/size/changed: not a terminal, so its size never changes",
            ));
        };
        Ok(tty
            .gate
            .wait_until(|| {
                let state = *lock(&tty.state);
                (state.rev != rev).then_some(state)
            })
            .await)
    }
}

/// The host process's terminal: the console every `stdio: host` block
/// shares, its stdin pumped into the queue by one thread started on the
/// first input read.
pub(crate) fn host_console() -> Arc<Console> {
    static HOST: std::sync::OnceLock<Arc<Console>> = std::sync::OnceLock::new();
    HOST.get_or_init(|| {
        let console = Arc::new(Console::new(CONSOLE_BUFFER, host::terminal()));
        let pumped = console.clone();
        console.on_first_input(move || {
            let _ = std::thread::Builder::new()
                .name("fw-stdin".into())
                .spawn(move || pump(&pumped, &mut std::io::stdin()));
        });
        let watched = console.clone();
        console.on_first_tty(move || host::watch_size(watched));
        console
    })
    .clone()
}

/// Read `source` into `console` until EOF (or a read error), never holding
/// more than the queue's room: while the queue is full, nothing is read.
fn pump(console: &Console, source: &mut impl std::io::Read) {
    let mut buf = vec![0u8; 4096];
    // Ended by someone else: nothing more is wanted.
    while let Some(room) = console.wait_for_room() {
        let want = room.min(buf.len());
        match source.read(&mut buf[..want]) {
            Ok(0) => break,
            Ok(n) => console.push(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    console.finish();
}

/// Put the host terminal back in cooked mode if anything left it raw. The
/// `fw` CLI calls this on every exit path and from its panic hook; blocks
/// restore it themselves when their run ends.
pub fn restore_host_terminal() {
    host::restore();
}

#[cfg(unix)]
mod host {
    use std::io::IsTerminal;
    use std::sync::Arc;

    use structfs_core_store::Error;

    use super::{Console, Terminal, TtyMode, TtySize};

    /// How often the host terminal's size is sampled while a block watches
    /// it: polling, rather than a SIGWINCH handler, keeps the runtime free
    /// of process-wide signal state.
    const SIZE_POLL: std::time::Duration = std::time::Duration::from_millis(250);

    struct HostTerminal;

    impl Terminal for HostTerminal {
        fn set_mode(&self, mode: TtyMode) -> Result<(), Error> {
            match mode {
                TtyMode::Raw => crossterm::terminal::enable_raw_mode(),
                TtyMode::Cooked => crossterm::terminal::disable_raw_mode(),
            }
            .map_err(|e| Error::store("iso", "console/tty/mode", e.to_string()))
        }
    }

    fn size() -> Option<TtySize> {
        crossterm::terminal::size()
            .ok()
            .filter(|(cols, rows)| *cols > 0 && *rows > 0)
            .map(|(cols, rows)| TtySize { rows, cols })
    }

    /// The host terminal, when stdin is one.
    pub(super) fn terminal() -> Option<(Arc<dyn Terminal>, TtySize)> {
        if !std::io::stdin().is_terminal() {
            return None;
        }
        let size = size().unwrap_or(TtySize { rows: 24, cols: 80 });
        Some((Arc::new(HostTerminal), size))
    }

    /// Sample the terminal's size from a background thread, reporting each
    /// change to `console`.
    pub(super) fn watch_size(console: Arc<Console>) {
        let _ = std::thread::Builder::new()
            .name("fw-winsize".into())
            .spawn(move || loop {
                std::thread::sleep(SIZE_POLL);
                if let Some(size) = size() {
                    console.resize(size);
                }
            });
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

    use super::{Console, Terminal, TtySize};

    /// No terminal control off unix: a host console is never a tty.
    pub(super) fn terminal() -> Option<(Arc<dyn Terminal>, TtySize)> {
        None
    }

    pub(super) fn watch_size(_console: Arc<Console>) {}

    pub(super) fn restore() {}
}

/// A scripted terminal: records the mode it is put in.
pub(crate) struct ScriptedTerminal {
    pub(crate) mode: Mutex<TtyMode>,
}

impl Terminal for ScriptedTerminal {
    fn set_mode(&self, mode: TtyMode) -> Result<(), Error> {
        *lock(&self.mode) = mode;
        Ok(())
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
        assert_eq!(console.try_line(), Some(Some("last".to_string())));
        assert_eq!(console.try_line(), Some(None));
        assert_eq!(console.try_read(1), Some(Vec::new()));
        assert_eq!(console.readiness(), (0, true));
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
        console.set_mode(TtyMode::Cooked).unwrap();
        let err = console.set_mode(TtyMode::Raw).unwrap_err();
        assert!(matches!(err, Error::Conflict { .. }), "{err}");
        // Without a terminal, a resize is ignored.
        console.resize(TtySize { rows: 1, cols: 1 });
        restore_host_terminal();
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
                pump(&console, &mut std::io::Cursor::new(b"abcdefgh".to_vec()))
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
        pump(&console, &mut source);
        assert_eq!(source.0, 2);
        assert_eq!(console.try_read(1), Some(Vec::new()));
        // An ended queue wants nothing more.
        assert_eq!(console.wait_for_room(), None);
        pump(&console, &mut std::io::Cursor::new(b"late".to_vec()));
        assert_eq!(console.try_read(4), Some(Vec::new()));
    }

    #[tokio::test]
    async fn a_terminal_reports_its_mode_and_size_changes() {
        let terminal = Arc::new(ScriptedTerminal {
            mode: Mutex::new(TtyMode::Cooked),
        });
        let console = Arc::new(Console::new(
            8,
            Some((terminal.clone(), TtySize { rows: 24, cols: 80 })),
        ));
        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = started.clone();
        console.on_first_tty(move || flag.store(true, std::sync::atomic::Ordering::SeqCst));
        let state = console.tty().unwrap();
        assert!(started.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!((state.mode, state.rev), (TtyMode::Cooked, 0));
        console.set_mode(TtyMode::Raw).unwrap();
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
