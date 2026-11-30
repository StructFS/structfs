//! `fw` on a real terminal: a pseudo-terminal whose termios and window
//! size the test reads and sets, driving the demo shell (`fw shell`),
//! whose commands reach `iso/console` — `write iso/console/tty/mode
//! "raw"` holds the host terminal raw through crossterm, as any block
//! granted `stdio: host` does (spec 09, *Console*).
//!
//! Each `fw` runs in a session of its own, so `/dev/tty` is never the
//! terminal running the tests: without a controlling terminal, crossterm
//! sizes the pty through stdout; with one (the hang-up case), closing the
//! master sends `fw` SIGHUP.
//!
//! Everything waits by polling for the condition, with generous deadlines:
//! these run beside the suite's heavy tests.
#![cfg(unix)]

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::BorrowedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal};
use rustix::termios::{LocalModes, Winsize};

/// How long any one condition may take to hold.
const PATIENCE: Duration = Duration::from_secs(60);

/// The shell's prompt (`fw shell`'s demo config).
const PROMPT: &str = "iso> ";

/// A pseudo-terminal pair: the master (close-on-exec, so no other test's
/// child holds it open) and the slave the child gets as its stdin.
fn open_pty(rows: u16, cols: u16) -> (File, File) {
    let noctty = rustix::fs::OFlags::NOCTTY.bits() as i32;
    let master = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(noctty)
        .open("/dev/ptmx")
        .expect("a pseudo-terminal");
    rustix::pty::grantpt(&master).unwrap();
    rustix::pty::unlockpt(&master).unwrap();
    let name = rustix::pty::ptsname(&master, Vec::new()).unwrap();
    let slave = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(noctty)
        .open(std::ffi::OsStr::from_bytes(name.as_bytes()))
        .expect("the pseudo-terminal's slave");
    resize(&master, rows, cols);
    (master, slave)
}

/// Set the terminal's window size (`TIOCSWINSZ`).
fn resize(master: &File, rows: u16, cols: u16) {
    rustix::termios::tcsetwinsize(
        master,
        Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )
    .unwrap();
}

/// Where `fw`'s output goes, and whether the pty is its controlling
/// terminal.
#[derive(Clone, Copy, PartialEq)]
enum Wiring {
    /// stdin, stdout and stderr on the pty; no controlling terminal.
    Terminal,
    /// stdin on the pty, output to a pipe: the master has one handle,
    /// the test's, so closing it hangs the terminal up.
    InputOnly {
        /// The pty is the session's controlling terminal.
        controlling: bool,
    },
}

/// `fw shell` on a pseudo-terminal.
struct Fw {
    child: Child,
    /// The terminal's keyboard and screen side.
    master: Option<File>,
    /// The terminal itself, for its termios (kept open after `fw` ends).
    slave: File,
    /// Everything `fw` wrote, as it arrives.
    output: Arc<Mutex<Vec<u8>>>,
    /// How much of `output` the test has looked past.
    seen: usize,
}

/// Copy `source` into `into` until it ends.
fn collect(mut source: impl Read + Send + 'static, into: Arc<Mutex<Vec<u8>>>) {
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match source.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => into.lock().unwrap().extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                // A pty master reads EIO once nothing holds the slave.
                Err(_) => break,
            }
        }
    });
}

impl Fw {
    fn spawn(wiring: Wiring, rows: u16, cols: u16) -> Fw {
        let (master, slave) = open_pty(rows, cols);
        let controlling = wiring == Wiring::InputOnly { controlling: true };
        let mut command = Command::new(env!("CARGO_BIN_EXE_fw"));
        command.arg("shell").stdin(slave.try_clone().unwrap());
        let output = Arc::new(Mutex::new(Vec::new()));
        match wiring {
            Wiring::Terminal => {
                command
                    .stdout(slave.try_clone().unwrap())
                    .stderr(slave.try_clone().unwrap());
            }
            Wiring::InputOnly { .. } => {
                command.stdout(Stdio::piped()).stderr(Stdio::piped());
            }
        }
        // SAFETY: only async-signal-safe calls (setsid, ioctl) between
        // fork and exec; nothing allocates.
        unsafe {
            command.pre_exec(move || {
                rustix::process::setsid()?;
                if controlling {
                    rustix::process::ioctl_tiocsctty(BorrowedFd::borrow_raw(0))?;
                }
                Ok(())
            });
        }
        let mut child = command.spawn().expect("fw runs");
        match wiring {
            Wiring::Terminal => collect(master.try_clone().unwrap(), output.clone()),
            Wiring::InputOnly { .. } => {
                collect(child.stdout.take().unwrap(), output.clone());
                collect(child.stderr.take().unwrap(), output.clone());
            }
        }
        let mut fw = Fw {
            child,
            master: Some(master),
            slave,
            output,
            seen: 0,
        };
        fw.shows(PROMPT);
        fw
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.output.lock().unwrap()).into_owned()
    }

    /// Poll until `probe` answers, or fail with what `fw` wrote.
    fn until<T>(&mut self, what: &str, mut probe: impl FnMut(&mut Fw) -> Option<T>) -> T {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(found) = probe(self) {
                return found;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; fw wrote:\n{}",
                self.text()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Wait until `needle` appears past what was already seen, and look
    /// past it.
    fn shows(&mut self, needle: &str) {
        self.until(&format!("{needle:?}"), |fw| {
            let output = fw.output.lock().unwrap();
            let at = output[fw.seen..]
                .windows(needle.len())
                .position(|window| window == needle.as_bytes())?;
            let end = fw.seen + at + needle.len();
            drop(output);
            fw.seen = end;
            Some(())
        })
    }

    /// Type `bytes` at the terminal.
    fn types(&mut self, bytes: &str) {
        let master = self.master.as_mut().expect("the terminal is open");
        master.write_all(bytes.as_bytes()).unwrap();
        master.flush().unwrap();
    }

    /// Run one shell command and wait for its next prompt.
    fn command(&mut self, line: &str) {
        self.types(&format!("{line}\n"));
        self.shows(PROMPT);
    }

    /// Whether the terminal is cooked (canonical, echoing) — or raw
    /// (neither) — now.
    fn mode(&self) -> Mode {
        let termios = rustix::termios::tcgetattr(&self.slave).unwrap();
        let canonical = termios.local_modes.contains(LocalModes::ICANON);
        let echo = termios.local_modes.contains(LocalModes::ECHO);
        match (canonical, echo) {
            (true, true) => Mode::Cooked,
            (false, false) => Mode::Raw,
            _ => Mode::Neither,
        }
    }

    fn becomes(&mut self, mode: Mode) {
        self.until(&format!("the terminal {mode:?}"), |fw| {
            (fw.mode() == mode).then_some(())
        })
    }

    /// Hold the terminal raw from the shell.
    fn raw(&mut self) {
        assert_eq!(self.mode(), Mode::Cooked);
        self.command(r#"write iso/console/tty/mode "raw""#);
        self.becomes(Mode::Raw);
    }

    fn signal(&self, signal: Signal) {
        rustix::process::kill_process(Pid::from_child(&self.child), signal).unwrap();
    }

    /// Close the terminal's master: the terminal hangs up.
    fn hang_up(&mut self) {
        self.master = None;
    }

    /// Wait for `fw` to exit.
    fn exits(&mut self) -> ExitStatus {
        self.until("fw to exit", |fw| fw.child.try_wait().unwrap())
    }
}

impl Drop for Fw {
    fn drop(&mut self) {
        // A failed test leaves no `fw` behind.
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Cooked,
    Raw,
    Neither,
}

/// A block holding the terminal raw leaves it raw; when its run ends (the
/// shell's `exit`), `fw` exits 0 with the terminal cooked again.
#[test]
fn the_terminal_is_raw_while_held_and_cooked_after_a_clean_exit() {
    let mut fw = Fw::spawn(Wiring::Terminal, 24, 80);
    fw.raw();
    // Raw: no echo, no line discipline; `\n` still ends the shell's line.
    fw.command("read iso/console/tty/mode");
    assert!(fw.text().contains("\"raw\""), "{}", fw.text());
    fw.types("exit\n");
    assert_eq!(fw.exits().code(), Some(0), "{}", fw.text());
    assert_eq!(fw.mode(), Mode::Cooked);
}

/// A signal that ends `fw` while a block holds the terminal raw: the
/// terminal is cooked, and `fw` exits with 128 + the signal's number.
fn a_signal_cooks_the_terminal(signal: Signal) {
    let mut fw = Fw::spawn(Wiring::Terminal, 24, 80);
    fw.raw();
    fw.signal(signal);
    let status = fw.exits();
    assert_eq!(fw.mode(), Mode::Cooked, "{status:?}");
    assert_eq!(
        status.code(),
        Some(128 + signal.as_raw()),
        "{status:?}: {}",
        fw.text()
    );
}

#[test]
fn sigterm_cooks_the_terminal() {
    a_signal_cooks_the_terminal(Signal::TERM);
}

#[test]
fn sighup_cooks_the_terminal() {
    a_signal_cooks_the_terminal(Signal::HUP);
}

#[test]
fn sigint_cooks_the_terminal() {
    a_signal_cooks_the_terminal(Signal::INT);
}

#[test]
fn sigquit_cooks_the_terminal() {
    a_signal_cooks_the_terminal(Signal::QUIT);
}

/// Without a terminal nothing changes but the exit: what was written is
/// out, and the status is 128 + the signal's number.
#[test]
fn a_signal_ends_a_run_without_a_terminal_with_its_status() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_fw"))
        .arg("shell")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("fw runs");
    let mut stdin = child.stdin.take().unwrap();
    // The prompt shows once a command has been answered.
    stdin.write_all(b"read iso/console/tty\n").unwrap();
    let output = Arc::new(Mutex::new(Vec::new()));
    collect(child.stdout.take().unwrap(), output.clone());
    let deadline = Instant::now() + PATIENCE;
    let shows = |needle: &str| {
        String::from_utf8_lossy(&output.lock().unwrap())
            .matches(needle)
            .count()
    };
    while shows(PROMPT) < 2 {
        assert!(Instant::now() < deadline, "no prompt");
        std::thread::sleep(Duration::from_millis(10));
    }
    let text = String::from_utf8_lossy(&output.lock().unwrap()).into_owned();
    assert!(text.contains("\"tty\": false"), "{text}");
    rustix::process::kill_process(Pid::from_child(&child), Signal::TERM).unwrap();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("fw did not exit on SIGTERM");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    drop(stdin);
    assert_eq!(
        status.code(),
        Some(128 + Signal::TERM.as_raw()),
        "{status:?}"
    );
}

/// `tty/size` is the pty's window size; a `TIOCSWINSZ` change is seen by
/// a read parked on `tty/size/changed/{rev}`, with the next revision.
#[test]
fn the_size_is_the_windows_and_a_resize_is_seen() {
    let mut fw = Fw::spawn(Wiring::Terminal, 33, 101);
    fw.command("read iso/console/tty/size");
    let text = fw.text();
    for field in [r#""rows": 33"#, r#""cols": 101"#, r#""rev": 0"#] {
        assert!(text.contains(field), "{field}: {text}");
    }
    // Parked until the size changes: the host polls it meanwhile.
    fw.types("read iso/console/tty/size/changed/0\n");
    fw.shows("changed/0");
    resize(fw.master.as_ref().unwrap(), 41, 132);
    fw.shows(r#""cols": 132"#);
    fw.shows(r#""rev": 1"#);
    fw.shows(r#""rows": 41"#);
    fw.shows(PROMPT);
    fw.types("exit\n");
    assert_eq!(fw.exits().code(), Some(0), "{}", fw.text());
}

/// Ctrl-D in cooked mode is a one-shot EOF: the read it ends answers
/// absent, and input goes on after it — until the next Ctrl-D, at the
/// shell's prompt, ends the shell.
#[test]
fn ctrl_d_when_cooked_is_a_one_shot_eof() {
    let mut fw = Fw::spawn(Wiring::Terminal, 24, 80);
    // The shell reads a line of its own; the terminal's EOF ends that read.
    fw.types("read iso/stdio/stdin\n");
    fw.shows("read iso/stdio/stdin");
    fw.types("\x04");
    fw.shows("(absent)");
    fw.shows(PROMPT);
    // Input goes on.
    fw.command("read iso/console/tty/mode");
    assert!(
        fw.text().ends_with(&format!("\"cooked\"\r\n{PROMPT}")),
        "{}",
        fw.text()
    );
    fw.types("\x04");
    assert_eq!(fw.exits().code(), Some(0), "{}", fw.text());
    assert_eq!(fw.mode(), Mode::Cooked);
}

/// Closing the master of a terminal that is not `fw`'s controlling
/// terminal sends no signal: the console's pump finds the hang-up, so the
/// input ends — the read parked on it, and then the shell's own — and
/// `fw` exits 0.
#[test]
fn closing_the_master_is_seen_as_a_hang_up() {
    let mut fw = Fw::spawn(Wiring::InputOnly { controlling: false }, 24, 80);
    fw.types("read iso/stdio/stdin\n");
    // The line is in the console's queue once the terminal holds no
    // input: then the shell takes it before anything the hang-up brings.
    fw.until("the line to be taken", |fw| {
        (rustix::io::ioctl_fionread(&fw.slave).unwrap() == 0).then_some(())
    });
    fw.hang_up();
    fw.shows("(absent)");
    assert_eq!(fw.exits().code(), Some(0), "{}", fw.text());
}

/// A controlling terminal that vanishes while held raw sends `fw` SIGHUP:
/// it neither hangs flushing output to it nor restoring it, and exits 129.
#[test]
fn a_vanished_controlling_terminal_ends_fw_with_sighup() {
    let mut fw = Fw::spawn(Wiring::InputOnly { controlling: true }, 24, 80);
    fw.raw();
    let gone = Instant::now();
    fw.hang_up();
    let status = fw.exits();
    assert_eq!(
        status.code(),
        Some(128 + Signal::HUP.as_raw()),
        "{status:?}: {}",
        fw.text()
    );
    // Bounded by the brief flush, not by a terminal nobody answers.
    assert!(
        gone.elapsed() < Duration::from_secs(30),
        "{:?}",
        gone.elapsed()
    );
}
