//! `fw run` and real signals: SIGTERM, SIGINT and SIGHUP ask the assembly
//! to stop gracefully (its blocks read `iso/shutdown/requested` true), and
//! `fw` exits with the code the public block declares at
//! `iso/shutdown/complete`. Repeating a signal never escalates; only
//! `--stop-timeout` does, after which the assembly is stopped forcibly and
//! `fw` dies of the signal.
#![cfg(unix)]

use std::io::Read;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long any one condition may take to hold.
const PATIENCE: Duration = Duration::from_secs(60);

/// The core-wasm boilerplate every probe shares: the two imports, a bump
/// allocator, and a JSON manifest.
const PRELUDE: &str = r#"
  (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
  (import "structfs" "write" (func $write (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (global $bump (mut i32) (i32.const 16384))
  (func (export "block_alloc") (param $len i32) (result i32)
    (local $ptr i32)
    (local.set $ptr (global.get $bump))
    (global.set $bump (i32.and (i32.add (i32.add (global.get $bump) (local.get $len))
                                        (i32.const 7)) (i32.const -8)))
    (local.get $ptr))
  (data (i32.const 0) "{\22serialization\22:\22application/json\22}")
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 0))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 36))
    (i32.const 0))
  (data (i32.const 100) "iso/stdio/stdout")         ;; 16
  (data (i32.const 120) "\22waiting\\n\22")         ;; 11
  (data (i32.const 140) "iso/server/requests")      ;; 19
  (data (i32.const 160) "iso/shutdown/requested")   ;; 22
  (data (i32.const 190) "iso/shutdown/complete")    ;; 21
  (data (i32.const 220) "7")                        ;; 1
  (func $waiting
    (drop (call $write (i32.const 100) (i32.const 16)
      (i32.const 120) (i32.const 11) (i32.const 1024))))
"#;

/// How many bytes of output a [`cooperative`] block writes as its
/// clean-up when asked to: 32 lines of 8 KiB, more than a pipe (64 KiB)
/// and `fw`'s console queue (64 KiB) hold, so it cannot finish while
/// nobody reads `fw`'s stdout.
const CLEANUP_LINES: u32 = 32;
const CLEANUP_LINE: usize = 8 * 1024;

/// A block that says it is waiting, parks on its mailbox until
/// `iso/shutdown/requested` reads `true`, then — with `cleanup` — writes
/// [`CLEANUP_LINES`] lines to stdout (its clean-up, which waits for a
/// reader), and completes its shutdown with exit code 7.
fn cooperative(cleanup: bool) -> String {
    let line = "c".repeat(CLEANUP_LINE - 1);
    let lines = if cleanup { CLEANUP_LINES } else { 0 };
    format!(
        r#"(module {PRELUDE}
  (data (i32.const 2048) "\22{line}\\n\22")
  (func (export "run") (result i32)
    (local $i i32)
    (call $waiting)
    (block $requested
      (loop $park
        ;; Parks until a request comes, or a shutdown is requested.
        (drop (call $read (i32.const 140) (i32.const 19) (i32.const 1024)))
        ;; `true` is 4 bytes, `false` 5.
        (br_if $requested
          (i32.and
            (i32.eqz (call $read (i32.const 160) (i32.const 22) (i32.const 1024)))
            (i32.eq (i32.load (i32.const 1028)) (i32.const 4))))
        (br $park)))
    (block $done
      (loop $write
        (br_if $done (i32.ge_u (local.get $i) (i32.const {lines})))
        (if (call $write (i32.const 100) (i32.const 16)
              (i32.const 2048) (i32.const {len}) (i32.const 1024))
          (then (return (i32.const 9))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $write)))
    (if (call $write (i32.const 190) (i32.const 21) (i32.const 220) (i32.const 1)
          (i32.const 1024))
      (then (return (i32.const 8))))
    (i32.const 0)))"#,
        // The quoted JSON string: quotes, the line, and `\n` (2 bytes).
        len = CLEANUP_LINE - 1 + 4,
    )
}

/// A block that says it is waiting and then sleeps for ten minutes at a
/// time, never looking at `iso/shutdown/requested`.
fn stubborn() -> String {
    format!(
        r#"(module {PRELUDE}
  (data (i32.const 300) "iso/time/after/600000")   ;; 21
  (func (export "run") (result i32)
    (call $waiting)
    (loop $sleep
      (if (call $read (i32.const 300) (i32.const 21) (i32.const 1024))
        (then (return (i32.const 9))))
      (br $sleep))
    (i32.const 0)))"#
    )
}

/// An assembly of one block, `guest`, running `wat`, granted the host's
/// stdio so its "waiting" line shows.
fn assembly(dir: &Path, wat: &str) {
    std::fs::write(dir.join("guest.wasm"), wat).unwrap();
    std::fs::write(
        dir.join("assembly.json"),
        r#"{"assembly":"stopping","blocks":{"guest":{"artifact":"guest.wasm","stdio":"host"}},
            "public":"guest"}"#,
    )
    .unwrap();
}

/// `fw run` of the assembly in a directory, its output collected.
struct Fw {
    child: Child,
    stdout: Arc<Mutex<Vec<u8>>>,
    stderr: Arc<Mutex<Vec<u8>>>,
    /// Set once `fw`'s stderr is read to its end: everything it said is
    /// in `stderr`.
    stderr_closed: Arc<AtomicBool>,
    /// While set, nobody reads `fw`'s stdout: its output backs up.
    stdout_paused: Arc<AtomicBool>,
}

/// Read `source` into the returned buffer until its end, then set `ended`.
fn collect(
    mut source: impl Read + Send + 'static,
    paused: Arc<AtomicBool>,
    ended: Arc<AtomicBool>,
) -> Arc<Mutex<Vec<u8>>> {
    let into = Arc::new(Mutex::new(Vec::new()));
    let sink = into.clone();
    std::thread::spawn(move || {
        let _ended = SetOnDrop(ended);
        let mut buf = [0u8; 4096];
        loop {
            while paused.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            let Ok(n) = source.read(&mut buf) else {
                break;
            };
            if n == 0 {
                break;
            }
            sink.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    });
    into
}

/// Sets its flag when dropped, however the reader ends.
struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl Fw {
    fn spawn(dir: &Path, flags: &[&str]) -> Fw {
        Self::spawn_with(dir, flags, &[], false)
    }

    /// With `stderr_closed`, `fw`'s stderr is a pipe nobody can read: its
    /// writes fail (EPIPE).
    fn spawn_with(dir: &Path, flags: &[&str], env: &[(&str, &str)], stderr_closed: bool) -> Fw {
        let mut command = Command::new(env!("CARGO_BIN_EXE_fw"));
        command
            .envs(env.iter().copied())
            .current_dir(dir)
            .arg("run")
            .arg("assembly.json")
            .args(flags)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            command.pre_exec(|| {
                // Whatever the tests inherited, `fw` starts with the
                // defaults (a non-interactive shell's `&` ignores SIGINT).
                for signal in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM] {
                    libc::signal(signal, libc::SIG_DFL);
                }
                Ok(())
            });
        }
        let mut child = command.spawn().expect("fw runs");
        let stdout_paused = Arc::new(AtomicBool::new(false));
        let stdout = collect(
            child.stdout.take().unwrap(),
            stdout_paused.clone(),
            Arc::default(),
        );
        let stderr_ended = Arc::new(AtomicBool::new(false));
        let stderr = if stderr_closed {
            drop(child.stderr.take());
            stderr_ended.store(true, Ordering::SeqCst);
            Arc::default()
        } else {
            collect(
                child.stderr.take().unwrap(),
                Arc::new(AtomicBool::new(false)),
                stderr_ended.clone(),
            )
        };
        let fw = Fw {
            child,
            stdout,
            stderr,
            stderr_closed: stderr_ended,
            stdout_paused,
        };
        fw.until("the block to wait", |fw| fw.says_out("waiting"));
        fw
    }

    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.stderr.lock().unwrap()).into_owned()
    }

    fn says_out(&self, needle: &str) -> bool {
        String::from_utf8_lossy(&self.stdout.lock().unwrap()).contains(needle)
    }

    fn until(&self, what: &str, mut done: impl FnMut(&Fw) -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !done(self) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; fw wrote:\n{}",
                self.stderr()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn signal(&self, signal: libc::c_int) {
        // SAFETY: a plain kill(2) of our own child.
        assert_eq!(
            unsafe { libc::kill(self.child.id() as libc::pid_t, signal) },
            0
        );
    }

    /// `fw`'s exit status, once it has exited and everything it wrote to
    /// stderr has been read (the reader can lag behind the exit).
    fn exits(&mut self) -> ExitStatus {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                self.until("fw's stderr to be read to its end", |fw| {
                    fw.stderr_closed.load(Ordering::SeqCst)
                });
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "fw did not exit; it wrote:\n{}",
                self.stderr()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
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

/// Each of SIGTERM, SIGINT and SIGHUP requests a graceful stop: the block
/// sees `iso/shutdown/requested` turn true, completes with code 7, and
/// that is `fw`'s exit status.
#[test]
fn a_signal_requests_a_graceful_stop_and_the_exit_code_propagates() {
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        let dir = tempfile::tempdir().unwrap();
        assembly(dir.path(), &cooperative(false));
        let mut fw = Fw::spawn(dir.path(), &[]);
        fw.signal(signal);
        let status = fw.exits();
        assert_eq!(
            status.code(),
            Some(7),
            "{signal}: {status:?}: {}",
            fw.stderr()
        );
        assert!(fw.stderr().contains("stopping"), "{}", fw.stderr());
    }
}

/// `fw` says it is stopping before it exits, however late the signal
/// thread's logger gets to the line: the run, ended by the stop the line
/// reports, waits for it. (A run that ended first used to exit with the
/// line unsaid, as on a loaded Linux runner.)
#[test]
fn the_stopping_line_is_said_before_fw_exits() {
    let dir = tempfile::tempdir().unwrap();
    assembly(dir.path(), &cooperative(false));
    let mut fw = Fw::spawn_with(
        dir.path(),
        &[],
        &[("FW_TEST_DELAY_SIGNAL_LOG", "500")],
        false,
    );
    fw.signal(libc::SIGTERM);
    let status = fw.exits();
    assert_eq!(status.code(), Some(7), "{status:?}: {}", fw.stderr());
    assert!(fw.stderr().contains("SIGTERM: stopping"), "{}", fw.stderr());
}

/// A second (and third) signal does not escalate: the block's clean-up
/// cannot finish until the test reads `fw`'s stdout, which it does only
/// once the resent signals have been logged — they only say how long the
/// stop has left — and then the block's own exit code still stands.
#[test]
fn a_repeated_signal_does_not_escalate() {
    let dir = tempfile::tempdir().unwrap();
    assembly(dir.path(), &cooperative(true));
    let mut fw = Fw::spawn(dir.path(), &[]);
    fw.stdout_paused.store(true, Ordering::SeqCst);
    fw.signal(libc::SIGTERM);
    fw.until("the stop to begin", |fw| fw.stderr().contains("stopping"));
    fw.signal(libc::SIGTERM);
    fw.signal(libc::SIGINT);
    fw.until("the repeats to be logged", |fw| {
        fw.stderr().matches("already stopping").count() == 2
    });
    assert!(fw.child.try_wait().unwrap().is_none(), "{}", fw.stderr());
    fw.stdout_paused.store(false, Ordering::SeqCst);
    let status = fw.exits();
    assert_eq!(status.code(), Some(7), "{status:?}: {}", fw.stderr());
    assert!(fw.stderr().contains("s left"), "{}", fw.stderr());
    let written = fw.stdout.lock().unwrap().len();
    assert!(
        written >= CLEANUP_LINES as usize * CLEANUP_LINE,
        "{written} bytes"
    );
}

/// A stop timeout too large for a deadline (`u64::MAX` seconds) means no
/// deadline: the signal still asks the block to stop, and its code stands.
#[test]
fn a_huge_stop_timeout_means_no_deadline() {
    let dir = tempfile::tempdir().unwrap();
    assembly(dir.path(), &cooperative(false));
    let max = u64::MAX.to_string();
    let mut fw = Fw::spawn(dir.path(), &["--stop-timeout", &max]);
    fw.signal(libc::SIGTERM);
    let status = fw.exits();
    assert_eq!(status.code(), Some(7), "{status:?}: {}", fw.stderr());
    assert!(!fw.stderr().contains("panicked"), "{}", fw.stderr());

    // A repeat says so, and SIGQUIT still ends `fw` at once.
    let dir = tempfile::tempdir().unwrap();
    assembly(dir.path(), &stubborn());
    let mut fw = Fw::spawn(dir.path(), &["--stop-timeout", &max]);
    fw.signal(libc::SIGTERM);
    fw.until("the stop to begin", |fw| fw.stderr().contains("stopping"));
    fw.signal(libc::SIGTERM);
    fw.until("the repeat", |fw| fw.stderr().contains("no deadline"));
    fw.signal(libc::SIGQUIT);
    let status = fw.exits();
    assert_eq!(
        status.signal(),
        Some(libc::SIGQUIT),
        "{status:?}: {}",
        fw.stderr()
    );
}

/// A stderr nobody reads (a closed pipe, a vanished terminal) fails the
/// signal thread's log lines, and never takes the thread down: a later
/// SIGQUIT still ends `fw` at once.
#[test]
fn a_failing_stderr_never_stops_signals_being_served() {
    let dir = tempfile::tempdir().unwrap();
    assembly(dir.path(), &stubborn());
    let mut fw = Fw::spawn_with(dir.path(), &["--stop-timeout", "60"], &[], true);
    fw.signal(libc::SIGTERM);
    // Served one at a time: each log line has failed before the next.
    std::thread::sleep(Duration::from_millis(500));
    fw.signal(libc::SIGTERM);
    std::thread::sleep(Duration::from_millis(500));
    let sent = Instant::now();
    fw.signal(libc::SIGQUIT);
    let status = fw.exits();
    assert_eq!(status.signal(), Some(libc::SIGQUIT), "{status:?}");
    assert!(
        sent.elapsed() < Duration::from_secs(10),
        "{:?}",
        sent.elapsed()
    );
}

/// The watchdog: a run that does not exit after the deadline's forced
/// stop (held there by `fw`'s test hook, as a run stuck in a host call
/// would be) is ended by it, `FORCED_STOP_GRACE` (5 s) later, dying of
/// the signal.
#[test]
fn the_watchdog_ends_a_run_stuck_past_the_deadline() {
    let dir = tempfile::tempdir().unwrap();
    assembly(dir.path(), &stubborn());
    let mut fw = Fw::spawn_with(
        dir.path(),
        &["--stop-timeout", "1"],
        &[("FW_TEST_STALL_FORCED_STOP", "1")],
        false,
    );
    let sent = Instant::now();
    fw.signal(libc::SIGTERM);
    let status = fw.exits();
    let took = sent.elapsed();
    assert_eq!(
        status.signal(),
        Some(libc::SIGTERM),
        "{status:?}: {}",
        fw.stderr()
    );
    // The run reached its forced stop, then stalled: the watchdog ended it.
    assert!(fw.stderr().contains("stopped forcibly"), "{}", fw.stderr());
    assert!(took >= Duration::from_secs(6), "ended after {took:?}");
    assert!(took < Duration::from_secs(30), "ended after {took:?}");
}

/// A run through a management store (`--checkpoints`) stops as any run
/// does: a signal asks the assembly to stop and `fw` exits with the public
/// block's code; past `--stop-timeout` the stop is forced and `fw` dies of
/// the signal.
#[test]
fn a_managed_run_stops_as_any_run_does() {
    let dir = tempfile::tempdir().unwrap();
    assembly(dir.path(), &cooperative(false));
    let mut fw = Fw::spawn(dir.path(), &["--checkpoints", "saved"]);
    fw.signal(libc::SIGTERM);
    let status = fw.exits();
    assert_eq!(status.code(), Some(7), "{status:?}: {}", fw.stderr());

    let dir = tempfile::tempdir().unwrap();
    assembly(dir.path(), &stubborn());
    let mut fw = Fw::spawn(
        dir.path(),
        &["--checkpoints", "saved", "--stop-timeout", "2"],
    );
    let sent = Instant::now();
    fw.signal(libc::SIGTERM);
    let status = fw.exits();
    let took = sent.elapsed();
    assert_eq!(
        status.signal(),
        Some(libc::SIGTERM),
        "{status:?}: {}",
        fw.stderr()
    );
    assert!(took >= Duration::from_secs(2), "forced after {took:?}");
    assert!(took < Duration::from_secs(7), "forced after {took:?}");
    assert!(fw.stderr().contains("stopped forcibly"), "{}", fw.stderr());
}

/// Only the deadline escalates: a block that never looks at the request
/// is stopped forcibly once `--stop-timeout` has passed, and `fw` dies of
/// the signal that began the stop.
#[test]
fn the_stop_timeout_forces_the_stop() {
    let dir = tempfile::tempdir().unwrap();
    assembly(dir.path(), &stubborn());
    let mut fw = Fw::spawn(dir.path(), &["--stop-timeout", "2"]);
    let sent = Instant::now();
    fw.signal(libc::SIGTERM);
    // Resent before the deadline: still no kill.
    std::thread::sleep(Duration::from_millis(500));
    fw.signal(libc::SIGTERM);
    let status = fw.exits();
    let took = sent.elapsed();
    assert_eq!(
        status.signal(),
        Some(libc::SIGTERM),
        "{status:?}: {}",
        fw.stderr()
    );
    assert!(took >= Duration::from_secs(2), "forced after {took:?}");
    // The run's own forced stop, before the watchdog's (deadline + 5 s).
    assert!(took < Duration::from_secs(7), "forced after {took:?}");
    let stderr = fw.stderr();
    assert!(stderr.contains("already stopping"), "{stderr}");
    assert!(stderr.contains("stopped forcibly"), "{stderr}");
}

/// The runtime's `turn-counter` fixture (Isotope spec 16), checkpointing
/// its own instance in its first turn, and whose observation turns never
/// end (a guest stuck serving a view).
fn stuck_observer() -> String {
    // The crate's own copy (see `cli.rs`'s `turn_counter`): the runtime's
    // fixtures are not packaged with `fw`.
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/turn-counter.wat");
    let wat = std::fs::read_to_string(fixture).unwrap();
    let data = r#"(data (i32.const 1840) "services/peer/count")"#;
    let init = "  (func $init\n";
    let observe = "(func $observe (result i32)\n    (local $p i32) (local $end i32) (local $path i32) (local $pn i32) (local $tok i32)";
    assert!(wat.contains(data) && wat.contains(init) && wat.contains(observe));
    wat.replace(
        data,
        &format!(
            "{data}\n  (data (i32.const 1880) \"services/manage/instances/self/checkpoints\")\n  \
             (data (i32.const 1928) \"{{}}\")"
        ),
    )
    .replace(
        init,
        &format!(
            "{init}    (drop (call $wr (i32.const 1880) (i32.const 42) (i32.const 1928) \
             (i32.const 2)))\n"
        ),
    )
    .replace(
        observe,
        &format!("{observe}\n    (loop $forever (br $forever))"),
    )
}

/// `fw restore --observe` stops on a signal as any run does, promptly: a
/// signal during the reads — here one that never answers, its block stuck
/// in its observation turn — ends them, the fork is stopped, and `fw` dies
/// of the signal long before `--stop-timeout` or the watchdog.
#[test]
fn an_inspection_stops_on_a_signal() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("counter.wasm"), stuck_observer()).unwrap();
    std::fs::write(
        dir.path().join("counter.json"),
        r#"{"assembly":"counted","blocks":{"c":{"artifact":"counter.wasm","args":["2000"]}},
            "public":"c","imports":{"manage":"the management store"},
            "wiring":["c:/services/manage -> $manage"]}"#,
    )
    .unwrap();
    let saved = Command::new(env!("CARGO_BIN_EXE_fw"))
        .current_dir(dir.path())
        .args(["run", "counter.json", "--checkpoints", "saved"])
        .output()
        .unwrap();
    assert!(saved.status.success(), "{saved:?}");
    let mut command = Command::new(env!("CARGO_BIN_EXE_fw"));
    command
        .current_dir(dir.path())
        .args([
            "restore",
            "saved",
            "0",
            "--observe",
            "count",
            "--stop-timeout",
            "60",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        command.pre_exec(|| {
            for signal in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM] {
                libc::signal(signal, libc::SIG_DFL);
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    let stdout = collect(
        child.stdout.take().unwrap(),
        Arc::new(AtomicBool::new(false)),
        Arc::default(),
    );
    let stderr_closed = Arc::new(AtomicBool::new(false));
    let stderr = collect(
        child.stderr.take().unwrap(),
        Arc::new(AtomicBool::new(false)),
        stderr_closed.clone(),
    );
    let mut fw = Fw {
        child,
        stdout,
        stderr,
        stderr_closed,
        stdout_paused: Arc::new(AtomicBool::new(false)),
    };
    // The read is under way (the fork restored, its observation turn spun).
    std::thread::sleep(Duration::from_millis(1500));
    assert!(fw.child.try_wait().unwrap().is_none(), "{}", fw.stderr());
    let sent = Instant::now();
    fw.signal(libc::SIGINT);
    let status = fw.exits();
    assert_eq!(
        status.signal(),
        Some(libc::SIGINT),
        "{status:?}: {}",
        fw.stderr()
    );
    assert!(
        sent.elapsed() < Duration::from_secs(10),
        "{:?}",
        sent.elapsed()
    );
}
