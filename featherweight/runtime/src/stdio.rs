//! Standard streams for blocks
//! ([spec 09](https://github.com/StructFS/structfs/blob/main/isotope/spec/09-posix-closure.md)).
//!
//! `iso/stdio/{stdin,stdout,stderr}` are served through one of these
//! backends. Which block gets which backend is a runtime decision: the
//! `fw` CLI attaches the host terminal to blocks declaring
//! `stdio: host`; tests inject [`ScriptedStdio`]; everything else gets
//! [`NullStdio`] (EOF on stdin, output to the log).

use std::collections::VecDeque;
use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};

/// A block's standard streams. Line/value-oriented at this layer.
pub trait Stdio: Send + Sync {
    /// Blocking: the next input line (without the newline); `None` at EOF.
    fn read_line(&self) -> Option<String>;

    /// Append to standard output.
    fn write_out(&self, text: &str);

    /// Append to standard error.
    fn write_err(&self, text: &str);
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

/// The host process's terminal.
pub struct HostStdio;

/// One input line without its LF or CRLF terminator; `None` at EOF or on
/// a read error (including input that is not UTF-8).
fn read_trimmed_line(reader: &mut impl BufRead) -> Option<String> {
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => {
            if line.ends_with('\n') {
                line.pop();
                if line.ends_with('\r') {
                    line.pop();
                }
            }
            Some(line)
        }
    }
}

/// Write `text` and flush, so interactive output appears immediately.
/// Terminal write failures are not the block's concern and are ignored.
fn write_flushed(writer: &mut impl Write, text: &str) {
    let _ = writer.write_all(text.as_bytes());
    let _ = writer.flush();
}

impl Stdio for HostStdio {
    fn read_line(&self) -> Option<String> {
        read_trimmed_line(&mut std::io::stdin().lock())
    }

    fn write_out(&self, text: &str) {
        write_flushed(&mut std::io::stdout(), text);
    }

    fn write_err(&self, text: &str) {
        write_flushed(&mut std::io::stderr(), text);
    }
}

/// Scripted streams for tests: canned input lines, captured output.
#[derive(Clone, Default)]
pub struct ScriptedStdio {
    input: Arc<Mutex<VecDeque<String>>>,
    output: Arc<Mutex<String>>,
}

impl ScriptedStdio {
    /// Create with input lines to feed the block.
    pub fn with_input(lines: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            input: Arc::new(Mutex::new(lines.into_iter().map(Into::into).collect())),
            output: Arc::new(Mutex::new(String::new())),
        }
    }

    /// Everything written to stdout and stderr so far.
    pub fn output(&self) -> String {
        self.output
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl Stdio for ScriptedStdio {
    fn read_line(&self) -> Option<String> {
        self.input
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
    }

    fn write_out(&self, text: &str) {
        self.output
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_str(text);
    }

    fn write_err(&self, text: &str) {
        self.output
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_str(text);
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
    }

    #[test]
    fn lines_are_trimmed_of_lf_and_crlf_until_eof() {
        let mut input = std::io::Cursor::new("unix\ndos\r\nlast");
        assert_eq!(read_trimmed_line(&mut input).as_deref(), Some("unix"));
        assert_eq!(read_trimmed_line(&mut input).as_deref(), Some("dos"));
        assert_eq!(read_trimmed_line(&mut input).as_deref(), Some("last"));
        assert_eq!(read_trimmed_line(&mut input), None);
    }

    #[test]
    fn a_blank_line_is_empty_not_eof() {
        let mut input = std::io::Cursor::new("\n\r\n");
        assert_eq!(read_trimmed_line(&mut input).as_deref(), Some(""));
        assert_eq!(read_trimmed_line(&mut input).as_deref(), Some(""));
        assert_eq!(read_trimmed_line(&mut input), None);
    }

    #[test]
    fn unreadable_input_is_eof() {
        let mut input = std::io::Cursor::new(vec![0xff, b'\n']);
        assert_eq!(read_trimmed_line(&mut input), None);
    }

    #[test]
    fn writes_land_whole_and_flushed() {
        let mut sink = std::io::BufWriter::new(Vec::new());
        write_flushed(&mut sink, "hello ");
        write_flushed(&mut sink, "world");
        // Flushed per write: the buffer holds nothing back.
        assert_eq!(sink.buffer(), b"");
        assert_eq!(sink.get_ref(), b"hello world");
    }

    #[test]
    fn scripted_stdio_feeds_lines_and_captures_both_streams() {
        let stdio = ScriptedStdio::with_input(["one", "two"]);
        let shared = stdio.clone();
        assert_eq!(stdio.read_line().as_deref(), Some("one"));
        assert_eq!(shared.read_line().as_deref(), Some("two"));
        assert_eq!(stdio.read_line(), None);
        stdio.write_out("out;");
        shared.write_err("err");
        assert_eq!(stdio.output(), "out;err");
        assert_eq!(ScriptedStdio::default().output(), "");
    }
}
