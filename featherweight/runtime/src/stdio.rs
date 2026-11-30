//! Standard streams for blocks
//! ([spec 09](https://github.com/StructFS/structfs/blob/main/isotope/spec/09-posix-closure.md)).
//!
//! `iso/stdio/{stdin,stdout,stderr}` and `iso/console` are served through
//! one of these backends. Which block gets which backend is a runtime
//! decision: the `fw` CLI attaches the host terminal to blocks declaring
//! `stdio: host`; tests inject [`ScriptedStdio`]; everything else gets
//! [`NullStdio`] (EOF on stdin, output to the log, no terminal).
//!
//! A backend with a [`Console`] ([`Stdio::console`]) serves `stdio/stdin`
//! lines and `console/rx/{max}` bytes from the console's one input queue,
//! so the two never duplicate or reorder input.

use std::sync::{Arc, Mutex};

use crate::console::{Console, ConsoleOutput, ScriptedTerminal, TtyMode, TtySize, CONSOLE_BUFFER};

/// A block's standard streams. Line/value-oriented at this layer; bytes
/// and the terminal through [`Stdio::console`].
pub trait Stdio: Send + Sync {
    /// Blocking: the next input line (without the newline); `None` at EOF.
    fn read_line(&self) -> Option<String>;

    /// Append to standard output.
    fn write_out(&self, text: &str);

    /// Append to standard error.
    fn write_err(&self, text: &str);

    /// Append bytes to standard output (`iso/console/tx`); by default the
    /// text they decode to, invalid UTF-8 replaced.
    fn write_out_bytes(&self, bytes: &[u8]) {
        self.write_out(&String::from_utf8_lossy(bytes));
    }

    /// Append bytes to standard error (`iso/console/err`).
    fn write_err_bytes(&self, bytes: &[u8]) {
        self.write_err(&String::from_utf8_lossy(bytes));
    }

    /// The console the input comes from, when this backend has one: then
    /// `stdio/stdin` reads its lines, and `iso/console` its bytes and
    /// terminal. `None` (the default) serves stdin through
    /// [`Self::read_line`] and `iso/console` as a console at EOF with no
    /// terminal.
    fn console(&self) -> Option<Arc<Console>> {
        None
    }

    /// The bounded standard output `iso/console/tx` writes into, when this
    /// backend has one: then `tx` moves a whole chunk or answers
    /// `Overloaded`, `tx/room` and `tx/ready` report its room, and
    /// `stdio/stdout` lines go into it directly
    /// ([`ConsoleOutput::write_parked`], parking the block's task, never a
    /// runtime thread), not through [`Self::write_out`]. `None` (the
    /// default) writes `tx` through [`Self::write_out_bytes`], always with
    /// room, and lines through [`Self::write_out`].
    fn console_output(&self) -> Option<Arc<ConsoleOutput>> {
        None
    }
}

/// No terminal: stdin is at EOF; output is discarded (the runtime's log
/// sink already carries `iso/log`).
pub struct NullStdio;

impl Stdio for NullStdio {
    fn read_line(&self) -> Option<String> {
        None
    }

    fn write_out(&self, _text: &str) {}

    fn write_err(&self, _text: &str) {}
}

/// The host process's terminal. Every block given one shares the host
/// console: one input queue, filled from the process's stdin by a pump
/// thread started on the first input read, and — when stdin is a terminal
/// — the terminal's mode and size.
pub struct HostStdio;

impl Stdio for HostStdio {
    fn read_line(&self) -> Option<String> {
        crate::console::host_console().read_line_blocking()
    }

    fn write_out(&self, text: &str) {
        self.write_out_bytes(text.as_bytes());
    }

    fn write_err(&self, text: &str) {
        self.write_err_bytes(text.as_bytes());
    }

    /// Through the bounded output `console/tx` writes into, so the two
    /// keep their order; parks while it is full.
    fn write_out_bytes(&self, bytes: &[u8]) {
        crate::console::host_output().write_blocking(bytes);
    }

    /// Behind the stdout written before it (its own unbounded lane of the
    /// same writer), so it never overtakes it.
    fn write_err_bytes(&self, bytes: &[u8]) {
        crate::console::host_err(bytes);
    }

    fn console(&self) -> Option<Arc<Console>> {
        Some(crate::console::host_console())
    }

    fn console_output(&self) -> Option<Arc<ConsoleOutput>> {
        Some(crate::console::host_output())
    }
}

/// Scripted streams for tests: canned input, captured output, and
/// optionally a scripted terminal. Clones share everything, so a test
/// keeps one to feed input ([`push`](Self::push), [`finish`](Self::finish)),
/// resize the terminal and read what the block wrote.
#[derive(Clone)]
pub struct ScriptedStdio {
    console: Arc<Console>,
    terminal: Option<Arc<ScriptedTerminal>>,
    output: Arc<Mutex<Vec<u8>>>,
    /// Standard output's bounded queue, delivering into `output`.
    out: Arc<ConsoleOutput>,
}

impl Default for ScriptedStdio {
    /// No input: stdin at EOF.
    fn default() -> Self {
        Self::with_input(Vec::<String>::new())
    }
}

impl ScriptedStdio {
    fn build(terminal: Option<TtySize>) -> Self {
        let scripted = terminal.map(|size| (Arc::new(ScriptedTerminal::new()), size));
        let console = Console::new(
            CONSOLE_BUFFER,
            scripted
                .as_ref()
                .map(|(t, size)| (t.clone() as Arc<dyn crate::console::Terminal>, *size)),
        );
        let output: Arc<Mutex<Vec<u8>>> = Arc::default();
        let captured = output.clone();
        Self {
            console: Arc::new(console),
            terminal: scripted.map(|(t, _)| t),
            output,
            out: Arc::new(ConsoleOutput::with_sink(CONSOLE_BUFFER, move |_, bytes| {
                captured
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend_from_slice(bytes)
            })),
        }
    }

    /// Stop standard output, as a terminal nobody reads: writes queue
    /// until its room runs out (`console/tx` then answers `Overloaded`).
    pub fn stall_output(&self) {
        self.out.hold(true);
    }

    /// Let standard output flow again: what queued is delivered.
    pub fn resume_output(&self) {
        self.out.hold(false);
    }

    /// Create with input lines to feed the block, then EOF.
    pub fn with_input(lines: impl IntoIterator<Item = impl Into<String>>) -> Self {
        let stdio = Self::build(None);
        for line in lines {
            stdio.push(format!("{}\n", line.into()));
        }
        stdio.finish();
        stdio
    }

    /// Open input, nothing in it yet, and no terminal: feed it with
    /// [`push`](Self::push), end it with [`finish`](Self::finish).
    pub fn interactive() -> Self {
        Self::build(None)
    }

    /// Open input and a terminal of `rows` by `cols`, in cooked mode.
    pub fn terminal(rows: u16, cols: u16) -> Self {
        Self::build(Some(TtySize { rows, cols }))
    }

    /// Feed input bytes.
    pub fn push(&self, bytes: impl AsRef<[u8]>) {
        self.console.push(bytes.as_ref());
    }

    /// End the input for good: once it drains, reads answer EOF.
    pub fn finish(&self) {
        self.console.finish();
    }

    /// Put the scripted terminal in cooked mode without telling the
    /// console, as a host's own restore would: the console's holds still
    /// say raw.
    pub fn cook_behind_the_console(&self) {
        if let Some(terminal) = &self.terminal {
            *terminal.mode.lock().unwrap_or_else(|e| e.into_inner()) = TtyMode::Cooked;
        }
    }

    /// A one-shot EOF, as a terminal's Ctrl-D: one read answers EOF, and
    /// input pushed later reads after it.
    pub fn push_eof(&self) {
        self.console.push_eof();
    }

    /// Resize the terminal (ignored without one).
    pub fn resize(&self, rows: u16, cols: u16) {
        self.console.resize(TtySize { rows, cols });
    }

    /// The mode the block last put the terminal in; `None` without one.
    pub fn mode(&self) -> Option<TtyMode> {
        self.terminal
            .as_ref()
            .map(|t| *t.mode.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Everything written to stdout and stderr so far, as text (invalid
    /// UTF-8 replaced).
    pub fn output(&self) -> String {
        String::from_utf8_lossy(&self.output_bytes()).into_owned()
    }

    /// Everything written to stdout and stderr so far.
    pub fn output_bytes(&self) -> Vec<u8> {
        self.output
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl Stdio for ScriptedStdio {
    fn read_line(&self) -> Option<String> {
        self.console.read_line_blocking()
    }

    fn write_out(&self, text: &str) {
        self.write_out_bytes(text.as_bytes());
    }

    fn write_err(&self, text: &str) {
        self.write_err_bytes(text.as_bytes());
    }

    fn write_out_bytes(&self, bytes: &[u8]) {
        self.out.write_blocking(bytes);
    }

    /// Captured with stdout, in order: behind what stdout queued.
    fn write_err_bytes(&self, bytes: &[u8]) {
        self.out.write_err(bytes);
    }

    fn console(&self) -> Option<Arc<Console>> {
        Some(self.console.clone())
    }

    fn console_output(&self) -> Option<Arc<ConsoleOutput>> {
        Some(self.out.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_stdio_is_at_eof_and_discards_output() {
        let stdio = NullStdio;
        assert_eq!(stdio.read_line(), None);
        stdio.write_out("dropped");
        stdio.write_err("dropped");
        stdio.write_out_bytes(b"dropped");
        stdio.write_err_bytes(b"dropped");
        assert!(stdio.console().is_none());
    }

    #[test]
    fn scripted_stdio_feeds_lines_and_captures_both_streams() {
        let stdio = ScriptedStdio::with_input(["one", "two"]);
        let shared = stdio.clone();
        assert_eq!(stdio.read_line().as_deref(), Some("one"));
        assert_eq!(shared.read_line().as_deref(), Some("two"));
        assert_eq!(stdio.read_line(), None);
        stdio.write_out("out;");
        shared.write_err("err;");
        stdio.write_out_bytes(&[0xff]);
        shared.write_err_bytes(b"!");
        assert_eq!(stdio.output(), "out;err;\u{fffd}!");
        assert_eq!(stdio.output_bytes(), b"out;err;\xff!");
        assert_eq!(ScriptedStdio::default().output(), "");
        assert_eq!(ScriptedStdio::default().read_line(), None);
        assert_eq!(stdio.mode(), None);
        stdio.cook_behind_the_console();
        // Lines are split on `\n` as they are read.
        let split = ScriptedStdio::with_input(["a\nb"]);
        assert_eq!(split.read_line().as_deref(), Some("a"));
        assert_eq!(split.read_line().as_deref(), Some("b"));
        assert_eq!(split.read_line(), None);
    }

    #[test]
    fn a_scripted_terminal_takes_input_resizes_and_records_its_mode() {
        let stdio = ScriptedStdio::terminal(24, 80);
        let console = stdio.console().unwrap();
        assert_eq!(console.try_read(4), None);
        stdio.push(b"k");
        assert_eq!(console.try_read(4), Some(b"k".to_vec()));
        console.raise().unwrap();
        assert_eq!(stdio.mode(), Some(TtyMode::Raw));
        stdio.resize(30, 90);
        let state = console.tty().unwrap();
        assert_eq!((state.size, state.rev), (TtySize { rows: 30, cols: 90 }, 1));
        // A Ctrl-D is one EOF; input goes on after it.
        stdio.push_eof();
        stdio.push(b"j");
        assert_eq!(console.try_read(4), Some(Vec::new()));
        assert_eq!(console.try_read(4), Some(b"j".to_vec()));
        stdio.finish();
        assert_eq!(console.try_read(4), Some(Vec::new()));
        // Interactive input without a terminal.
        let plain = ScriptedStdio::interactive();
        assert!(!plain.console().unwrap().is_tty());
        plain.resize(1, 1);
        assert_eq!(plain.mode(), None);
    }

    /// Behind a stalled terminal, stderr waits behind the stdout written
    /// before it: nothing overtakes, and resuming delivers in order.
    #[test]
    fn stderr_never_overtakes_earlier_stdout() {
        let stdio = ScriptedStdio::interactive();
        stdio.stall_output();
        stdio.write_out("first ");
        stdio.write_err("[error] ");
        assert_eq!(stdio.output(), "");
        stdio.resume_output();
        stdio.write_out("last");
        assert_eq!(stdio.output(), "first [error] last");
    }

    /// A default backend only overrides the text writes: bytes reach them
    /// as text.
    #[test]
    fn default_byte_writes_go_through_the_text_writes() {
        struct Text(Mutex<String>);
        impl Stdio for Text {
            fn read_line(&self) -> Option<String> {
                None
            }
            fn write_out(&self, text: &str) {
                self.0.lock().unwrap().push_str(text);
            }
            fn write_err(&self, text: &str) {
                self.0.lock().unwrap().push_str(text);
            }
        }
        let text = Text(Mutex::default());
        text.write_out_bytes(b"a");
        text.write_err_bytes(b"b");
        assert_eq!(*text.0.lock().unwrap(), "ab");
        assert!(text.console().is_none());
    }
}
