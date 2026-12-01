//! `fw` on a real terminal: a pseudo-terminal whose termios and window
//! size the test reads and sets, driving the demo shell (`fw shell`),
//! whose commands reach `iso/console` — `write iso/console/tty/mode
//! "raw"` holds the host terminal raw through crossterm, as any block
//! granted `stdio: host` does (spec 09, *Console*).
//!
//! Each `fw` runs in a session of its own, so `/dev/tty` is never the
//! terminal running the tests: without a controlling terminal, crossterm
//! sizes the pty through stdout; with one, `fw` leads the terminal's
//! foreground process group — Ctrl-C at it sends SIGINT, and closing the
//! master SIGHUP. Cores are off in every child (SIGQUIT dumps one).
//!
//! Everything waits by polling for the condition, with generous deadlines:
//! these run beside the suite's heavy tests.
#![cfg(unix)]

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal};
use rustix::termios::{LocalModes, Winsize};

/// How long any one condition may take to hold.
const PATIENCE: Duration = Duration::from_secs(60);

/// The shell's prompt (`fw shell`'s demo config).
const PROMPT: &str = "iso> ";

/// How often the host polls the terminal's size while a read waits on a
/// change (`featherweight_runtime::console::SIZE_POLL`).
const SIZE_POLL: Duration = Duration::from_millis(250);

/// A pseudo-terminal pair: the master (close-on-exec, so no other test's
/// child holds it open) and the slave the child gets as its stdin.
fn try_open_pty() -> std::io::Result<(File, File)> {
    let noctty = rustix::fs::OFlags::NOCTTY.bits() as i32;
    let master = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(noctty)
        .open("/dev/ptmx")?;
    rustix::pty::grantpt(&master)?;
    rustix::pty::unlockpt(&master)?;
    let name = rustix::pty::ptsname(&master, Vec::new())?;
    let slave = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(noctty)
        .open(std::ffi::OsStr::from_bytes(name.as_bytes()))?;
    Ok((master, slave))
}

/// [`try_open_pty`], one at a time in this process and retried: macOS
/// has failed an allocation that races another (`/dev/ptmx` answering
/// `Os { code: -6 }`, a negative errno, under 20-way concurrency).
fn open_pty(rows: u16, cols: u16) -> (File, File) {
    static OPENING: Mutex<()> = Mutex::new(());
    let _one = OPENING.lock().unwrap_or_else(PoisonError::into_inner);
    let mut attempt = 0;
    let (master, slave) = loop {
        match try_open_pty() {
            Ok(pair) => break pair,
            Err(error) if attempt < 20 => {
                attempt += 1;
                eprintln!("pty allocation failed ({error}); retrying");
                std::thread::sleep(Duration::from_millis(10 * attempt));
            }
            Err(error) => panic!("no pseudo-terminal: {error}"),
        }
    };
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

/// How `fw` is started on the pty.
#[derive(Clone, Copy)]
struct Setup {
    rows: u16,
    cols: u16,
    /// Output to a pipe instead of the pty: then the master has one
    /// handle, the test's, so closing it hangs the terminal up.
    piped_output: bool,
    /// The pty is the session's controlling terminal (and `fw`'s process
    /// group its foreground).
    controlling: bool,
    /// Signals `fw` starts ignoring, as `nohup` or a shell's `&` leave
    /// them.
    ignoring: &'static [libc::c_int],
}

impl Default for Setup {
    fn default() -> Self {
        Setup {
            rows: 24,
            cols: 80,
            piped_output: false,
            controlling: false,
            ignoring: &[],
        }
    }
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
    /// While set, nobody reads the terminal: its output backs up.
    paused: Arc<AtomicBool>,
    /// How much of `output` the test has looked past.
    seen: usize,
}

/// Copy `source` into `into` until it ends, holding off while `paused`.
fn collect(
    mut source: impl Read + Send + 'static,
    into: Arc<Mutex<Vec<u8>>>,
    paused: Arc<AtomicBool>,
) {
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            while paused.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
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

/// Start `fw shell` in a session of its own, with no core dumps, and the
/// ending signals at their defaults but for the `ignoring` ones, ignored.
fn fw_command(setup: Setup) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_fw"));
    command.arg("shell");
    let Setup {
        controlling,
        ignoring,
        ..
    } = setup;
    // SAFETY: only async-signal-safe calls (setsid, ioctl, signal,
    // getrlimit/setrlimit) between fork and exec; nothing allocates.
    unsafe {
        command.pre_exec(move || {
            rustix::process::setsid()?;
            if controlling {
                rustix::process::ioctl_tiocsctty(BorrowedFd::borrow_raw(0))?;
            }
            // Whatever the tests inherited (a non-interactive shell's `&`
            // ignores SIGINT and SIGQUIT), `fw` starts with the defaults.
            for signal in [libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM] {
                let action = if ignoring.contains(&signal) {
                    libc::SIG_IGN
                } else {
                    libc::SIG_DFL
                };
                libc::signal(signal, action);
            }
            let mut core: libc::rlimit = std::mem::zeroed();
            if libc::getrlimit(libc::RLIMIT_CORE, &mut core) == 0 {
                core.rlim_cur = 0;
                libc::setrlimit(libc::RLIMIT_CORE, &core);
            }
            Ok(())
        });
    }
    command
}

impl Fw {
    fn spawn(setup: Setup) -> Fw {
        let (master, slave) = open_pty(setup.rows, setup.cols);
        let mut command = fw_command(setup);
        command.stdin(slave.try_clone().unwrap());
        if setup.piped_output {
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
        } else {
            command
                .stdout(slave.try_clone().unwrap())
                .stderr(slave.try_clone().unwrap());
        }
        let mut child = command.spawn().expect("fw runs");
        let output = Arc::new(Mutex::new(Vec::new()));
        let paused = Arc::new(AtomicBool::new(false));
        if setup.piped_output {
            collect(child.stdout.take().unwrap(), output.clone(), paused.clone());
            collect(child.stderr.take().unwrap(), output.clone(), paused.clone());
        } else {
            collect(master.try_clone().unwrap(), output.clone(), paused.clone());
        }
        let mut fw = Fw {
            child,
            master: Some(master),
            slave,
            output,
            paused,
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

    /// Where `needle` ends past what was already seen, if it is there.
    fn find(&self, needle: &str) -> Option<usize> {
        let output = self.output.lock().unwrap();
        let at = output[self.seen..]
            .windows(needle.len())
            .position(|window| window == needle.as_bytes())?;
        Some(self.seen + at + needle.len())
    }

    /// Wait until `needle` appears past what was already seen, and look
    /// past it.
    fn shows(&mut self, needle: &str) {
        let shown: String = needle.chars().take(80).collect();
        self.seen = self.until(&format!("{shown:?}"), |fw| fw.find(needle));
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

    /// Wait for the terminal to echo `needle` back to the master, reading
    /// the master directly (for a `piped_output` setup, where nothing else
    /// reads it). The echo means the line discipline has the typed bytes:
    /// on Linux a master's writes reach it asynchronously, so until then
    /// the terminal can report no input pending that is still on its way.
    fn echoed(&mut self, needle: &str) {
        let master = self.master.as_mut().expect("the terminal is open");
        let mut echo = Vec::new();
        let mut buf = [0u8; 4096];
        let deadline = Instant::now() + PATIENCE;
        while !echo
            .windows(needle.len())
            .any(|window| window == needle.as_bytes())
        {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for the echo of {needle:?}; echoed {:?}",
                String::from_utf8_lossy(&echo)
            );
            let mut ready = libc::pollfd {
                fd: master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd, for the call's duration.
            if unsafe { libc::poll(&mut ready, 1, 10) } > 0 {
                let n = master.read(&mut buf).unwrap();
                echo.extend_from_slice(&buf[..n]);
            }
        }
    }

    /// Wait until the terminal holds no typed input: the console's pump
    /// has taken it, in order, into the console's queue.
    fn input_taken(&mut self) {
        self.until("the typed input to be taken", |fw| {
            (rustix::io::ioctl_fionread(&fw.slave).unwrap() == 0).then_some(())
        })
    }

    /// Whether the terminal is cooked (canonical, echoing) — or raw
    /// (neither) — now. Read through the master while it is open: when a
    /// session leader with a controlling terminal exits, macOS revokes the
    /// terminal's other descriptors (the slave reads ENOTTY).
    fn mode(&self) -> Mode {
        let termios = match &self.master {
            Some(master) => rustix::termios::tcgetattr(master),
            None => rustix::termios::tcgetattr(&self.slave),
        }
        .unwrap();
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

    fn running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    /// Close the terminal's master: the terminal hangs up.
    fn hang_up(&mut self) {
        self.master = None;
    }

    /// Wait for `fw` to exit.
    fn exits(&mut self) -> ExitStatus {
        self.until("fw to exit", |fw| fw.child.try_wait().unwrap())
    }

    /// Wait for `fw` to die of `signal`, with the terminal cooked.
    fn dies_of(&mut self, signal: Signal) {
        let status = self.exits();
        assert_eq!(self.mode(), Mode::Cooked, "{status:?}");
        assert_eq!(
            status.signal(),
            Some(signal.as_raw()),
            "{status:?}: {}",
            self.text()
        );
    }

    /// Wait for a graceful stop: the shell, asked to stop while waiting
    /// for a line, sees its input end and exits 0 within `within` of
    /// `since` — never at the 10 s stop timeout — with the terminal cooked.
    fn stops_promptly(&mut self, since: Instant, within: Duration) {
        let status = self.exits();
        let took = since.elapsed();
        assert_eq!(status.code(), Some(0), "{status:?}: {}", self.text());
        assert!(took < within, "stopped after {took:?}: {}", self.text());
        assert_eq!(self.mode(), Mode::Cooked, "{status:?}");
    }
}

/// How soon a graceful stop of the waiting shell ends `fw`: well inside
/// the default stop timeout (10 s). Generous beside the suite's heavy
/// tests; a stop the deadline forced would take 10 s.
const PROMPTLY: Duration = Duration::from_secs(3);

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
    let mut fw = Fw::spawn(Setup::default());
    fw.raw();
    // Raw: no echo, no line discipline; `\n` still ends the shell's line.
    fw.types("read iso/console/tty/mode\n");
    fw.shows("\"raw\"");
    fw.shows(PROMPT);
    fw.types("exit\n");
    assert_eq!(fw.exits().code(), Some(0), "{}", fw.text());
    assert_eq!(fw.mode(), Mode::Cooked);
}

/// A signal while a block holds the terminal raw: the terminal is cooked
/// again. SIGTERM, SIGHUP and SIGINT ask the assembly to stop: the
/// shell's wait for a line ends as EOF, and it exits 0 at once (with the
/// default stop timeout). SIGQUIT ends `fw` at once, dying of it.
fn a_signal_cooks_the_terminal(signal: Signal) {
    let mut fw = Fw::spawn(Setup::default());
    fw.raw();
    let sent = Instant::now();
    fw.signal(signal);
    if signal == Signal::QUIT {
        fw.dies_of(signal);
    } else {
        fw.stops_promptly(sent, PROMPTLY);
    }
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

/// Ctrl-C typed at a cooked controlling terminal is SIGINT to `fw`, its
/// foreground process group: a graceful stop, which ends the shell's wait
/// for a line — `fw` exits 0 within a second or so, the terminal cooked,
/// never waiting out the stop timeout.
#[test]
fn ctrl_c_at_a_cooked_terminal_stops_fw_promptly() {
    let mut fw = Fw::spawn(Setup {
        controlling: true,
        ..Setup::default()
    });
    let typed = Instant::now();
    fw.types("\x03");
    fw.stops_promptly(typed, PROMPTLY);
}

/// Raw, the same key is input: the shell reads it as a command, and `fw`
/// runs on.
#[test]
fn ctrl_c_at_a_raw_terminal_is_input() {
    let mut fw = Fw::spawn(Setup {
        controlling: true,
        ..Setup::default()
    });
    fw.raw();
    fw.types("\x03\n");
    fw.shows("unknown command: \x03");
    fw.shows(PROMPT);
    assert!(fw.running());
    fw.types("exit\n");
    assert_eq!(fw.exits().code(), Some(0), "{}", fw.text());
    assert_eq!(fw.mode(), Mode::Cooked);
}

/// What a block wrote is out before `fw` exits on a signal: the shell's
/// answer is still being written to a terminal nobody reads (so it backs
/// up) when SIGTERM arrives, and all of it reaches the terminal once it
/// is read again. The answer (~264 KiB, one write) is larger than any
/// platform's pty buffer (Linux holds ~64 KiB) plus `fw`'s own 64 KiB
/// output queue, so most of it is still `fw`'s to write when the signal
/// arrives. The signal asks for a graceful stop: the shell finishes its
/// answer, sees the request before its next prompt, and ends — so `fw`
/// exits as the shell does, 0.
#[test]
fn output_written_before_a_signal_is_out_before_fw_exits() {
    let mut fw = Fw::spawn(Setup::default());
    // Raw: no echo, and no limit on a line's length but the console's
    // 64 KiB queue — so the answer is a map of six values that each fit.
    fw.raw();
    let values: Vec<String> = (0..6)
        .map(|i| format!("{}<end {i}>", "a".repeat(44 * 1024)))
        .collect();
    for (i, value) in values.iter().enumerate() {
        fw.command(&format!("write services/kv/big/{i} \"{value}\""));
    }
    fw.paused.store(true, Ordering::SeqCst);
    fw.types("read services/kv/big\n");
    // The answer has started out: bytes wait in the terminal, unread —
    // on Linux readable at the master, elsewhere in the slave's output
    // queue (a BSD master's FIONREAD counts the typed input instead).
    #[cfg(target_os = "linux")]
    let (fd, request) = (fw.master.as_ref().unwrap().as_raw_fd(), libc::FIONREAD);
    #[cfg(not(target_os = "linux"))]
    let (fd, request) = (fw.slave.as_raw_fd(), libc::TIOCOUTQ);
    fw.until("the answer to back up", |_| {
        let mut waiting: libc::c_int = 0;
        // SAFETY: the ioctl only writes one int.
        unsafe { libc::ioctl(fd, request, &mut waiting) };
        (waiting > 0).then_some(())
    });
    fw.signal(Signal::TERM);
    fw.paused.store(false, Ordering::SeqCst);
    let status = fw.exits();
    assert_eq!(status.code(), Some(0), "{status:?}: {}", fw.text());
    assert_eq!(fw.mode(), Mode::Cooked);
    for (i, value) in values.iter().enumerate() {
        fw.shows(&format!("\"{i}\": \"{value}\""));
    }
}

/// A signal `fw` was started ignoring (`nohup`, a non-interactive shell's
/// `&`) stays ignored: `fw` runs on, and exits as its run says.
#[test]
fn ignored_signals_stay_ignored() {
    let mut fw = Fw::spawn(Setup {
        ignoring: &[libc::SIGHUP, libc::SIGINT],
        ..Setup::default()
    });
    fw.raw();
    fw.signal(Signal::HUP);
    fw.signal(Signal::INT);
    // Answered after both were sent (and so discarded).
    fw.types("read iso/console/tty/mode\n");
    fw.shows("\"raw\"");
    fw.shows(PROMPT);
    assert!(fw.running());
    fw.types("exit\n");
    assert_eq!(fw.exits().code(), Some(0), "{}", fw.text());
    assert_eq!(fw.mode(), Mode::Cooked);
}

/// Without a terminal, likewise: the shell waiting on a pipe that stays
/// open is asked to stop, its read ends as EOF, and `fw` exits 0 promptly.
#[test]
fn a_signal_stops_a_run_without_a_terminal_promptly() {
    let mut child = fw_command(Setup::default())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("fw runs");
    let mut stdin = child.stdin.take().unwrap();
    // The prompt shows again once a command has been answered.
    stdin.write_all(b"read iso/console/tty\n").unwrap();
    let output = Arc::new(Mutex::new(Vec::new()));
    collect(
        child.stdout.take().unwrap(),
        output.clone(),
        Arc::new(AtomicBool::new(false)),
    );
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
    let sent = Instant::now();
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
    let took = sent.elapsed();
    drop(stdin);
    assert_eq!(status.code(), Some(0), "{status:?}");
    assert!(took < PROMPTLY, "stopped after {took:?}");
}

/// `tty/size` is the pty's window size; a `TIOCSWINSZ` change wakes a
/// read parked on `tty/size/changed/{rev}`, with the next revision.
#[test]
fn the_size_is_the_windows_and_a_resize_is_seen() {
    let mut fw = Fw::spawn(Setup {
        rows: 33,
        cols: 101,
        ..Setup::default()
    });
    fw.types("read iso/console/tty/size\n");
    fw.shows("size\r\n");
    for field in [r#""cols": 101"#, r#""rev": 0"#, r#""rows": 33"#] {
        fw.shows(field);
    }
    fw.shows(PROMPT);
    fw.types("read iso/console/tty/size/changed/0\n");
    fw.shows("changed/0\r\n");
    fw.input_taken();
    // Nothing can be seen of the read parking, so give it several of the
    // host's polls to: unanswered after them, it is parked, and the
    // resize wakes it. (Were it slower to start, it would sample the new
    // size first and answer the same — a read never misses a change.)
    std::thread::sleep(SIZE_POLL * 3);
    assert!(fw.find("\"rev\"").is_none(), "{}", fw.text());
    resize(fw.master.as_ref().unwrap(), 41, 132);
    for field in [r#""cols": 132"#, r#""rev": 1"#, r#""rows": 41"#] {
        fw.shows(field);
    }
    fw.shows(PROMPT);
    fw.types("exit\n");
    assert_eq!(fw.exits().code(), Some(0), "{}", fw.text());
}

/// Ctrl-D in cooked mode is a one-shot EOF: the read it ends answers
/// absent, and input goes on after it — until the next Ctrl-D, at the
/// shell's prompt, ends the shell.
#[test]
fn ctrl_d_when_cooked_is_a_one_shot_eof() {
    let mut fw = Fw::spawn(Setup::default());
    // The shell reads a line of its own; the terminal's EOF ends that read.
    fw.types("read iso/stdio/stdin\n");
    fw.shows("read iso/stdio/stdin");
    fw.types("\x04");
    fw.shows("(absent)");
    fw.shows(PROMPT);
    // Input goes on.
    fw.types("read iso/console/tty/mode\n");
    fw.shows("mode\r\n");
    fw.shows("\"cooked\"");
    fw.shows(PROMPT);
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
    let mut fw = Fw::spawn(Setup {
        piped_output: true,
        ..Setup::default()
    });
    fw.types("read iso/stdio/stdin\n");
    // The line is in the console's queue once the terminal has it (its
    // echo is back) and then holds no input: the shell takes it before
    // anything the hang-up brings.
    fw.echoed("read iso/stdio/stdin");
    fw.input_taken();
    fw.hang_up();
    fw.shows("(absent)");
    assert_eq!(fw.exits().code(), Some(0), "{}", fw.text());
}

/// A controlling terminal that vanishes while held raw sends `fw` SIGHUP,
/// a graceful stop: the terminal's input ends too, so the shell ends at
/// its input's end and `fw` exits as it does, 0 — neither hanging on
/// flushing output to the terminal nor on restoring it.
#[test]
fn a_vanished_controlling_terminal_stops_fw_gracefully() {
    let mut fw = Fw::spawn(Setup {
        piped_output: true,
        controlling: true,
        ..Setup::default()
    });
    fw.raw();
    let gone = Instant::now();
    fw.hang_up();
    let status = fw.exits();
    assert_eq!(status.code(), Some(0), "{status:?}: {}", fw.text());
    assert!(fw.text().contains("SIGHUP: stopping"), "{}", fw.text());
    // Bounded by the brief flush, not by a terminal nobody answers.
    assert!(
        gone.elapsed() < Duration::from_secs(30),
        "{:?}",
        gone.elapsed()
    );
}
