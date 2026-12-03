//! `fw --control SOCKET` and `fw ctl` (Isotope spec 16, open questions 6
//! and 14): a running `fw`'s management store, driven from another process
//! through a Unix-domain socket.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fw"))
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn success(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// An `fw` running in the background: a failed test leaves none behind.
struct Fw(Child);

impl Fw {
    fn spawn(dir: &Path, args: &[&str]) -> Fw {
        Fw(Command::new(env!("CARGO_BIN_EXE_fw"))
            .current_dir(dir)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap())
    }

    /// Until `socket` exists (fw serving it).
    fn serving(&mut self, socket: &Path) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !socket.exists() {
            if let Some(status) = self.0.try_wait().unwrap() {
                panic!("fw ended before serving: {status:?}");
            }
            assert!(Instant::now() < deadline, "no control socket");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Its output, once it has exited (within 20 s).
    fn exits(&mut self) -> Output {
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.0.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "fw did not exit");
            std::thread::sleep(Duration::from_millis(20));
        }
        let read = |pipe: Option<&mut dyn std::io::Read>| {
            let mut out = Vec::new();
            if let Some(pipe) = pipe {
                pipe.read_to_end(&mut out).unwrap();
            }
            out
        };
        Output {
            status: self.0.wait().unwrap(),
            stdout: read(self.0.stdout.as_mut().map(|p| p as &mut dyn std::io::Read)),
            stderr: read(self.0.stderr.as_mut().map(|p| p as &mut dyn std::io::Read)),
        }
    }
}

impl Drop for Fw {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

/// `fw ctl ctl.sock ARGS…` in `dir`.
fn ctl(dir: &Path, args: &[&str]) -> Output {
    let mut all = vec!["ctl", "ctl.sock"];
    all.extend_from_slice(args);
    run(dir, &all)
}

/// A successful `fw ctl ctl.sock read PATH`'s value.
fn read(dir: &Path, path: &str) -> serde_json::Value {
    let output = ctl(dir, &["read", path]);
    success(&output);
    serde_json::from_str(&stdout(&output)).unwrap()
}

/// A successful `fw ctl ctl.sock write PATH VALUE`'s answered path.
fn write(dir: &Path, path: &str, value: &str) -> String {
    let output = ctl(dir, &["write", path, value]);
    success(&output);
    stdout(&output)
}

/// Read `path` until `check` holds of it (20 s at most).
fn read_until(
    dir: &Path,
    path: &str,
    check: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let value = read(dir, path);
        if check(&value) {
            return value;
        }
        assert!(Instant::now() < deadline, "{path} never got there: {value}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The runtime's `turn-counter` fixture in `dir`, as `counter.wasm` run by
/// `counter.json` to 3000 ticks, and a seeded recording of it.
fn recorded_counter(dir: &Path) {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/turn-counter.wat");
    std::fs::copy(fixture, dir.join("counter.wasm")).unwrap();
    std::fs::write(
        dir.join("counter.json"),
        r#"{"assembly":"counted","blocks":{"c":{"artifact":"counter.wasm","args":["3000"]}},"public":"c"}"#,
    )
    .unwrap();
    std::fs::create_dir(dir.join("recording")).unwrap();
    success(&run(
        dir,
        &[
            "run",
            "counter.json",
            "--seed",
            "3",
            "--record",
            "recording",
        ],
    ));
}

const PAUSED_SEEK: [&str; 9] = [
    "run",
    "counter.json",
    "--seed",
    "3",
    "--seek",
    "recording",
    "--at",
    "counted/c@1500",
    "--pause",
];

/// Spec 16 open questions 6 and 14: `fw run --seek DIR --at B@N --pause
/// --control SOCK` holds its instance at the landing, and another process
/// drives it there through `fw ctl`: it reads the landing's stamp, sets a
/// breakpoint and releases the pause, sees the hit and observes the block
/// there, takes a checkpoint (written to --checkpoints DIR at once), and
/// lets the run finish. The socket is owner-only, a second `fw` refuses
/// its path, a refusal is reported with its kind, and the socket is gone
/// once `fw` exits.
#[test]
fn a_paused_seek_is_driven_through_its_control_socket() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    recorded_counter(dir);

    let mut args = PAUSED_SEEK.to_vec();
    args.extend(["--control", "ctl.sock", "--checkpoints", "saved"]);
    let mut fw = Fw::spawn(dir, &args);
    let socket = dir.join("ctl.sock");
    fw.serving(&socket);
    let mode = std::fs::symlink_metadata(&socket)
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600, "{mode:o}");

    // A second fw refuses the socket path, before it runs anything.
    let second = run(dir, &["run", "counter.json", "--control", "ctl.sock"]);
    assert_eq!(second.status.code(), Some(2), "{second:?}");
    assert!(stderr(&second).contains("exists"), "{}", stderr(&second));
    assert!(socket.exists(), "the second fw removed the first's socket");

    // 1, 2: connected, the paused landing.
    let blocks = read(dir, "instances/outstanding/0/blocks");
    let block = blocks.as_object().unwrap().keys().next().unwrap().clone();
    let at = |rest: &str| format!("instances/outstanding/0/blocks/{block}/{rest}");
    read_until(dir, &at("turn"), |turn| {
        turn["held"] == true && turn["stamp"] == 1500
    });
    assert_eq!(read(dir, "instances/outstanding/0/paused"), true);

    // A refusal, with its kind: a breakpoint the block has passed.
    let passed = ctl(dir, &["write", &at("breakpoints"), r#"{"at": 1000}"#]);
    assert_eq!(passed.status.code(), Some(1), "{passed:?}");
    assert!(
        stderr(&passed).contains("fw: conflict: ") && stderr(&passed).contains("already passed"),
        "{}",
        stderr(&passed)
    );

    // 3: a breakpoint, and the pause released.
    assert_eq!(
        write(dir, &at("breakpoints"), r#"{"at": 2000}"#),
        at("breakpoints/0")
    );
    write(dir, "instances/outstanding/0/paused", "false");

    // 4: the hit, and the block observed there.
    let turn = read_until(dir, &at("turn"), |turn| {
        turn.get("hit").is_some() && turn["stamp"] == 2000
    });
    assert_eq!(turn["held"], true, "{turn}");
    assert_eq!(read(dir, &at("observe/count")), 2000);

    // 5, 6: a checkpoint, written to the directory as soon as it is taken.
    assert_eq!(
        write(dir, "instances/outstanding/0/checkpoints", "{}"),
        "checkpoints/0"
    );
    assert!(dir.join("saved/checkpoints/0.json").exists());

    // An absent path reads as nothing (and says so), not as an error.
    let absent = ctl(dir, &["read", "checkpoints/7"]);
    success(&absent);
    assert_eq!(stdout(&absent), "");
    assert!(stderr(&absent).contains("absent"), "{}", stderr(&absent));

    // 7: released from its breakpoint, the run finishes, and the socket
    // goes with it.
    write(dir, &at("turn"), r#"{"resume": true}"#);
    success(&fw.exits());
    assert!(!socket.exists(), "the socket outlived fw");
    let gone = ctl(dir, &["read", "instances"]);
    assert_eq!(gone.status.code(), Some(1), "{gone:?}");

    // The checkpoint holds the block stopped at its breakpoint, so its
    // restore holds too: refused without --control, which nothing could
    // release ...
    let held = Fw::spawn(dir, &["restore", "saved", "0", "--seed", "3"]).exits();
    assert_eq!(held.status.code(), Some(2), "{held:?}");
    assert!(stderr(&held).contains("--control"), "{}", stderr(&held));
    // ... and, served, released by a client: it runs on to its end.
    let mut restored = Fw::spawn(
        dir,
        &[
            "restore",
            "saved",
            "0",
            "--seed",
            "3",
            "--control",
            "ctl.sock",
        ],
    );
    restored.serving(&socket);
    let turn = read_until(dir, &at("turn"), |turn| turn["held"] == true);
    assert_eq!(turn["stamp"], 2000, "{turn}");
    write(dir, &at("turn"), r#"{"resume": true}"#);
    success(&restored.exits());
}

/// `--pause` without `--control` is a usage error (nothing could release
/// it), as are `--control` beside `fw restore --observe` and `fw ctl`'s
/// malformed values; `fw ctl` to no socket fails.
#[test]
fn control_is_refused_where_it_could_not_serve() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    recorded_counter(dir);
    let paused = run(dir, &PAUSED_SEEK);
    assert_eq!(paused.status.code(), Some(2), "{paused:?}");
    assert!(stderr(&paused).contains("--control"), "{}", stderr(&paused));
    assert!(!dir.join("saved").exists());

    let observed = run(
        dir,
        &[
            "restore",
            "saved",
            "0",
            "--observe",
            "count",
            "--control",
            "ctl.sock",
        ],
    );
    assert_eq!(observed.status.code(), Some(2), "{observed:?}");
    assert!(!dir.join("ctl.sock").exists());

    let bad = ctl(dir, &["write", "instances", "{not json"]);
    assert_eq!(bad.status.code(), Some(2), "{bad:?}");
    let unreachable = ctl(dir, &["read", "instances"]);
    assert_eq!(unreachable.status.code(), Some(1), "{unreachable:?}");
}

/// `fw shell` mounts the management store it runs through at
/// `/ctx/manage`: its own instance is there (`instances/self`), and its
/// blocks are run-driven, so a hold on it is refused `conflict`.
#[test]
fn the_demo_shell_mounts_its_management_store() {
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_fw"))
        .arg("shell")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            b"read /ctx/manage/instances/self/paused\n\
              write /ctx/manage/instances/self/paused true\n\
              exit\n",
        )
        .unwrap();
    let output = child.wait_with_output().unwrap();
    success(&output);
    let shown = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(shown.contains("iso> false\n"), "{shown}");
    assert!(shown.contains("error: conflict"), "{shown}");
}
