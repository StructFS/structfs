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
  (global $bump (mut i32) (i32.const 8192))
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

/// A block that says it is waiting, parks on its mailbox until
/// `iso/shutdown/requested` reads `true`, sleeps `linger_ms` (cleaning
/// up), and then completes its shutdown with exit code 7.
fn cooperative(linger_ms: u32) -> String {
    let sleep = format!("iso/time/after/{linger_ms}");
    format!(
        r#"(module {PRELUDE}
  (data (i32.const 300) "{sleep}")
  (func (export "run") (result i32)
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
    (if (call $read (i32.const 300) (i32.const {len}) (i32.const 1024))
      (then (return (i32.const 9))))
    (if (call $write (i32.const 190) (i32.const 21) (i32.const 220) (i32.const 1)
          (i32.const 1024))
      (then (return (i32.const 8))))
    (i32.const 0)))"#,
        len = sleep.len(),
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
}

fn collect(mut source: impl Read + Send + 'static) -> Arc<Mutex<Vec<u8>>> {
    let into = Arc::new(Mutex::new(Vec::new()));
    let sink = into.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = source.read(&mut buf) {
            if n == 0 {
                break;
            }
            sink.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    });
    into
}

impl Fw {
    fn spawn(dir: &Path, flags: &[&str]) -> Fw {
        let mut command = Command::new(env!("CARGO_BIN_EXE_fw"));
        command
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
        let stdout = collect(child.stdout.take().unwrap());
        let stderr = collect(child.stderr.take().unwrap());
        let fw = Fw {
            child,
            stdout,
            stderr,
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

    fn exits(&mut self) -> ExitStatus {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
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
        assembly(dir.path(), &cooperative(0));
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

/// A second (and third) signal does not escalate: while the block takes
/// its time cleaning up, resent signals only log how long the stop has
/// left, and the block's own exit code still stands.
#[test]
fn a_repeated_signal_does_not_escalate() {
    let dir = tempfile::tempdir().unwrap();
    assembly(dir.path(), &cooperative(1500));
    let mut fw = Fw::spawn(dir.path(), &[]);
    fw.signal(libc::SIGTERM);
    fw.until("the stop to begin", |fw| fw.stderr().contains("stopping"));
    fw.signal(libc::SIGTERM);
    fw.signal(libc::SIGINT);
    fw.until("the repeats to be logged", |fw| {
        fw.stderr().matches("already stopping").count() == 2
    });
    let status = fw.exits();
    assert_eq!(status.code(), Some(7), "{status:?}: {}", fw.stderr());
    assert!(fw.stderr().contains("s left"), "{}", fw.stderr());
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
    assert!(took < Duration::from_secs(30), "forced after {took:?}");
    let stderr = fw.stderr();
    assert!(stderr.contains("already stopping"), "{stderr}");
    assert!(stderr.contains("stopped forcibly"), "{stderr}");
}
