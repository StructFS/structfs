//! `fw --control SOCKET` and `fw ctl` (Isotope spec 16, open questions 6
//! and 14): a running `fw`'s management store, driven from another process
//! through a Unix-domain socket.
//!
//! Every `fw` here, `fw ctl` included, runs through [`Fw`]: bounded by a
//! deadline and killed when dropped, so a hang fails the test instead of
//! leaving processes behind.
#![cfg(unix)]

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long any one `fw` may take.
const PATIENCE: Duration = Duration::from_secs(30);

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

/// An `fw` child: its output drained as it comes (so a chatty one never
/// blocks on a full pipe), waited for within [`PATIENCE`], and killed if
/// it is still running when dropped.
struct Fw {
    child: Child,
    stdout: Option<JoinHandle<Vec<u8>>>,
    stderr: Option<JoinHandle<Vec<u8>>>,
}

fn drain(pipe: impl Read + Send + 'static) -> JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut pipe = pipe;
        let mut out = Vec::new();
        let _ = pipe.read_to_end(&mut out);
        out
    })
}

impl Fw {
    fn spawn(dir: &Path, args: &[&str]) -> Fw {
        Fw::spawn_with(dir, args, &[], None)
    }

    /// `fw ARGS` in `dir`, with `env` set and `input` (then EOF) on its
    /// stdin when given.
    fn spawn_with(dir: &Path, args: &[&str], env: &[(&str, &str)], input: Option<&[u8]>) -> Fw {
        let mut command = Command::new(env!("CARGO_BIN_EXE_fw"));
        command
            .current_dir(dir)
            .args(args)
            .envs(env.iter().copied())
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        if let Some(input) = input {
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(input).unwrap();
        }
        let stdout = child.stdout.take().map(drain);
        let stderr = child.stderr.take().map(drain);
        Fw {
            child,
            stdout,
            stderr,
        }
    }

    /// Until `socket` exists (fw serving it).
    fn serving(&mut self, socket: &Path) {
        let deadline = Instant::now() + PATIENCE;
        while !socket.exists() {
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("fw ended before serving: {status:?}");
            }
            assert!(Instant::now() < deadline, "no control socket");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Its output, once it has exited (within [`PATIENCE`]).
    fn exits(mut self) -> Output {
        let deadline = Instant::now() + PATIENCE;
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "fw did not exit");
            std::thread::sleep(Duration::from_millis(10));
        };
        let joined = |pipe: Option<JoinHandle<Vec<u8>>>| {
            pipe.map(|pipe| pipe.join().unwrap()).unwrap_or_default()
        };
        Output {
            status,
            stdout: joined(self.stdout.take()),
            stderr: joined(self.stderr.take()),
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

/// `fw ARGS` in `dir`, to its end.
fn run(dir: &Path, args: &[&str]) -> Output {
    Fw::spawn(dir, args).exits()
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

/// The runtime's `turn-counter` fixture, as `counter.wasm` in `dir`.
fn counter(dir: &Path) {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/turn-counter.wat");
    std::fs::copy(fixture, dir.join("counter.wasm")).unwrap();
}

/// The counter in `dir`, run by `counter.json` to 3000 ticks, and a seeded
/// recording of it.
fn recorded_counter(dir: &Path) {
    counter(dir);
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
    let held = run(dir, &["restore", "saved", "0", "--seed", "3"]);
    assert_eq!(held.status.code(), Some(2), "{held:?}");
    assert!(stderr(&held).contains("--control"), "{}", stderr(&held));
    assert!(
        stderr(&held).contains("block counted/c stopped"),
        "{}",
        stderr(&held)
    );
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

/// Review findings 3 and 8: with two blocks, a restore refused for a
/// stopped block names the one that stopped (`b`), not the first listed
/// (`a`), though `turn.held` is the instance's; and a checkpoint a client
/// takes that cannot be written to --checkpoints DIR is refused to that
/// client with the reason, then written by the run's end once it can be.
#[test]
fn a_held_restore_names_the_stopped_block_and_a_failed_export_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    counter(dir);
    // The public `b` stops itself at tick 500, its third argument being a
    // breakpoint; `a`, listed first, is never called, so never starts.
    std::fs::write(
        dir.join("two.json"),
        r#"{"assembly":"two","public":"b","blocks":{
            "a":{"artifact":"counter.wasm","args":["20000"]},
            "b":{"artifact":"counter.wasm","args":["20000","10","500"]}}}"#,
    )
    .unwrap();
    // DIR/pages a file: no export can write there.
    std::fs::create_dir(dir.join("saved")).unwrap();
    std::fs::write(dir.join("saved/pages"), b"in the way").unwrap();

    let mut fw = Fw::spawn(
        dir,
        &[
            "run",
            "two.json",
            "--control",
            "ctl.sock",
            "--checkpoints",
            "saved",
        ],
    );
    fw.serving(&dir.join("ctl.sock"));
    let blocks = read(dir, "instances/outstanding/0/blocks");
    let names: Vec<String> = blocks.as_object().unwrap().keys().cloned().collect();
    assert_eq!(names.len(), 2, "{names:?}");
    let turn_of = |name: &str| format!("instances/outstanding/0/blocks/{name}/turn");
    let deadline = Instant::now() + Duration::from_secs(20);
    let stopped = loop {
        let found = names
            .iter()
            .find(|name| read(dir, &turn_of(name))["status"] == "stopped");
        if let Some(found) = found {
            break found.clone();
        }
        assert!(Instant::now() < deadline, "b never stopped");
        std::thread::sleep(Duration::from_millis(20));
    };

    let refused = ctl(dir, &["write", "instances/outstanding/0/checkpoints", "{}"]);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    let said = stderr(&refused);
    assert!(
        said.contains("checkpoint 0 was taken") && said.contains("not written to saved"),
        "{said}"
    );
    assert!(!dir.join("saved/checkpoints/0.json").exists());
    std::fs::remove_file(dir.join("saved/pages")).unwrap();

    write(dir, &turn_of(&stopped), r#"{"resume": true}"#);
    success(&fw.exits());
    // The run's end wrote it, once it could.
    assert!(dir.join("saved/checkpoints/0.json").exists());

    let held = run(dir, &["restore", "saved", "0"]);
    assert_eq!(held.status.code(), Some(2), "{held:?}");
    let said = stderr(&held);
    assert!(
        said.contains("holds block two/b stopped") && !said.contains("two/a"),
        "{said}"
    );
}

/// `--pause` without `--control` is a usage error (nothing could release
/// it), as are `--control` beside `fw restore --observe`, `fw ctl`'s
/// malformed values and run flags given to it; `fw ctl` to no socket
/// fails, and to a socket that never answers gives up at its --timeout.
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

    // Run flags, before or after the subcommand, are refused by name.
    for (args, flag) in [
        (
            &["ctl", "ctl.sock", "read", "instances", "--seed", "3"][..],
            "--seed",
        ),
        (
            &["--checkpoints", "d", "ctl", "ctl.sock", "read", "instances"],
            "--checkpoints",
        ),
        (
            &["ctl", "--control", "x", "ctl.sock", "read", "instances"],
            "--control",
        ),
        (
            &["ctl", "ctl.sock", "read", "x", "--stop-timeout", "3"],
            "--stop-timeout",
        ),
    ] {
        let refused = run(dir, args);
        assert_eq!(refused.status.code(), Some(2), "{args:?}: {refused:?}");
        assert!(stderr(&refused).contains(flag), "{}", stderr(&refused));
    }
    assert!(!dir.join("d").exists());

    // A socket that accepts (its backlog does) but never answers.
    let _mute = std::os::unix::net::UnixListener::bind(dir.join("mute.sock")).unwrap();
    let started = Instant::now();
    let silent = run(
        dir,
        &["ctl", "--timeout", "1", "mute.sock", "read", "instances"],
    );
    assert_eq!(silent.status.code(), Some(1), "{silent:?}");
    assert!(
        stderr(&silent).contains("no reply within 1 s"),
        "{}",
        stderr(&silent)
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    // A write waits as long as it takes by default (a capture, a step or
    // a pause may take long, and giving up would abandon it).
    let mut waiting = Fw::spawn(dir, &["ctl", "mute.sock", "write", "x", "1"]);
    std::thread::sleep(Duration::from_secs(2));
    assert!(
        waiting.child.try_wait().unwrap().is_none(),
        "a write gave up by default"
    );
    drop(waiting);

    // A SOCKET too long for a socket address is refused before anything
    // runs (never served where no client could reach it, held forever by
    // a --pause).
    let long = "s".repeat(120);
    let mut args = PAUSED_SEEK.to_vec();
    args.extend(["--control", &long]);
    let refused = run(dir, &args);
    assert_eq!(refused.status.code(), Some(2), "{refused:?}");
    assert!(
        stderr(&refused).contains("a Unix-domain socket's path holds at most"),
        "{}",
        stderr(&refused)
    );
    assert!(!dir.join(&long).exists());
}

/// Review finding 1: a panic on `fw`'s main thread, which unwinds out of
/// `main` without passing its exits, still removes the control socket.
#[test]
fn a_fatal_panic_removes_the_control_socket() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    recorded_counter(dir);
    let panicked = Fw::spawn_with(
        dir,
        &["run", "counter.json", "--control", "ctl.sock"],
        &[("FW_TEST_PANIC_WHEN_SERVING", "1")],
        None,
    )
    .exits();
    assert_eq!(panicked.status.code(), Some(101), "{panicked:?}");
    assert!(
        stderr(&panicked).contains("FW_TEST_PANIC_WHEN_SERVING"),
        "{}",
        stderr(&panicked)
    );
    assert!(!dir.join("ctl.sock").exists(), "the socket outlived fw");
}

/// The runtime's `turn-counter-units` fixture (units `ticks`, primary, and
/// `beats`) as `units.wasm` in `dir`, run by `units.json`: it stops at tick
/// 1000 (its own breakpoint) and would finish at 20000. The copy packaged
/// with `fw` (`tests/fixtures`), since the runtime's is not in this crate's
/// archive; `cli.rs` holds the two byte-identical.
fn units_counter(dir: &Path) {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/turn-counter-units.wat");
    std::fs::copy(fixture, dir.join("units.wasm")).unwrap();
    std::fs::write(
        dir.join("units.json"),
        r#"{"assembly":"units","blocks":{"c":{"artifact":"units.wasm",
            "args":["20000","10","1000"]}},"public":"c"}"#,
    )
    .unwrap();
}

/// A held restore of `checkpoints/0` replaying the recording's `units/c`
/// to `beats` = `at`.
fn replayed_to_beats(at: u64) -> String {
    format!(
        r#"{{"from": {{"path": "checkpoints/0"}}, "start": "held", "replay": {{"units/c":
            {{"transcript": "units/c", "until": {{"unit": "beats", "at": {at}}}}}}}}}"#
    )
}

/// zaqaru prototype report, problem 3: a recorded `fw --control` run's
/// management store reads its own recording, so a client restores a
/// checkpoint held and replays it from there to an `until` in a second
/// unit (`beats`), the recording's transcript named by its key; and `fw
/// restore DIR ID --transcripts REC` in a second process does the same
/// with the recording named. Without a recording to read, `--transcripts`
/// is refused where no management store would read it.
#[test]
fn a_restore_through_control_replays_the_recording_to_an_until() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    units_counter(dir);
    let mut fw = Fw::spawn(
        dir,
        &[
            "run",
            "units.json",
            "--seed",
            "3",
            "--record",
            "rec",
            "--control",
            "ctl.sock",
            "--checkpoints",
            "saved",
        ],
    );
    fw.serving(&dir.join("ctl.sock"));
    let blocks = read(dir, "instances/outstanding/0/blocks");
    let block = blocks.as_object().unwrap().keys().next().unwrap().clone();
    let at = |i: u64, rest: &str| format!("instances/outstanding/{i}/blocks/{block}/{rest}");
    let stopped = read_until(dir, &at(0, "turn"), |turn| {
        turn["status"] == "stopped" && turn["stamp"]["ticks"] == 1000
    });
    let from = stopped["stamp"]["beats"].as_u64().unwrap();
    assert_eq!(
        write(dir, "instances/outstanding/0/checkpoints", "{}"),
        "checkpoints/0"
    );
    // On to tick 3000, recorded.
    write(dir, &at(0, "breakpoints"), r#"{"at": 3000}"#);
    write(dir, &at(0, "turn"), r#"{"resume": true}"#);
    let later = read_until(dir, &at(0, "turn"), |turn| {
        turn.get("hit").is_some() && turn["stamp"]["ticks"] == 3000
    });
    let to = later["stamp"]["beats"].as_u64().unwrap();
    assert!(to > from + 100, "{from} .. {to}");
    let target = (from + to) / 2;

    // A fork replayed from the checkpoint to `beats` = target, held there.
    assert_eq!(
        write(dir, "instances", &replayed_to_beats(target)),
        "instances/outstanding/1"
    );
    let fork = read(dir, "instances/outstanding/1/blocks");
    let forked = fork.as_object().unwrap().keys().next().unwrap().clone();
    let landed = read_until(
        dir,
        &format!("instances/outstanding/1/blocks/{forked}/turn"),
        |turn| turn["stamp"]["beats"].as_u64().is_some_and(|b| b >= target),
    );
    assert_eq!(landed["held"], true, "{landed}");
    let ticks = landed["stamp"]["ticks"].as_u64().unwrap();
    assert!(ticks > 1000 && ticks < 3000, "{landed}");
    write(dir, "instances/outstanding/1", "null");
    write(dir, &at(0, "turn"), r#"{"resume": true}"#);
    success(&fw.exits());

    // A second process restores the checkpoint, and reads the recording
    // named.
    let mut restored = Fw::spawn(
        dir,
        &[
            "restore",
            "saved",
            "0",
            "--seed",
            "3",
            "--transcripts",
            "rec",
            "--control",
            "ctl.sock",
        ],
    );
    restored.serving(&dir.join("ctl.sock"));
    assert_eq!(
        write(dir, "instances", &replayed_to_beats(target)),
        "instances/outstanding/1"
    );
    let again = read_until(
        dir,
        &format!("instances/outstanding/1/blocks/{forked}/turn"),
        |turn| turn["stamp"]["beats"].as_u64().is_some_and(|b| b >= target),
    );
    assert_eq!(again["stamp"], landed["stamp"], "{again}");
    write(dir, "instances/outstanding/1", "null");
    write(dir, &at(0, "turn"), r#"{"resume": true}"#);
    success(&restored.exits());

    // --transcripts is only where something can issue a restore: not
    // without a management store, nor through one no client reaches.
    for args in [
        &["run", "units.json", "--transcripts", "rec"][..],
        &[
            "run",
            "units.json",
            "--transcripts",
            "rec",
            "--checkpoints",
            "other",
        ],
        &[
            "restore",
            "saved",
            "0",
            "--transcripts",
            "rec",
            "--observe",
            "count",
        ],
    ] {
        let refused = run(dir, args);
        assert_eq!(refused.status.code(), Some(2), "{args:?}: {refused:?}");
        assert!(
            stderr(&refused).contains("--transcripts"),
            "{}",
            stderr(&refused)
        );
    }

    // `fw restore`'s own --record is a fresh recording, never what its
    // restores read: without --transcripts, `replay` is refused.
    let mut restored = Fw::spawn(
        dir,
        &[
            "restore",
            "saved",
            "0",
            "--seed",
            "3",
            "--record",
            "again",
            "--control",
            "ctl.sock",
        ],
    );
    restored.serving(&dir.join("ctl.sock"));
    let refused = ctl(dir, &["write", "instances", &replayed_to_beats(target)]);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert!(
        stderr(&refused).contains("reads no transcripts"),
        "{}",
        stderr(&refused)
    );
    write(dir, &at(0, "turn"), r#"{"resume": true}"#);
    success(&restored.exits());
}

/// The runtime's `turn-counter` fixture, its first turn also listening on
/// `services/network` port 80, as `net.wasm` in `dir`, run by `net.json`
/// (granted `$net`): it stops at tick 1000 (its own breakpoint), listening.
fn net_counter(dir: &Path) {
    let wat = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/turn-counter.wat"),
    )
    .unwrap();
    let data = r#"  (data (i32.const 1840) "services/peer/count")"#;
    let init = "  (func $init\n";
    assert!(wat.contains(data) && wat.contains(init));
    let wat = wat
        .replace(
            data,
            &format!(
                "{data}\n  (data (i32.const 1900) \"services/network/tcp/listen\")\n  \
                 (data (i32.const 1940) \"{{\\22port\\22:80}}\")"
            ),
        )
        .replace(
            init,
            &format!(
                "{init}    (drop (call $wr (i32.const 1900) (i32.const 27) (i32.const 1940) \
                 (i32.const 11)))\n"
            ),
        );
    std::fs::write(dir.join("net.wasm"), wat).unwrap();
    std::fs::write(
        dir.join("net.json"),
        r#"{"assembly":"n","blocks":{"c":{"artifact":"net.wasm",
            "args":["100000","10","1000"]}},"public":"c","imports":{"net":"the network"},
            "wiring":["c:/services/network -> $net"]}"#,
    )
    .unwrap();
}

/// zaqaru prototype report, problem 2: through `fw --control`, a run
/// granted `$net` (a published port included) forks its own checkpoint —
/// held, observed; and a second fork, released, runs live to a breakpoint
/// of its own — while the original keeps its published port.
#[test]
fn forks_of_a_networked_run_are_granted_the_network() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    net_counter(dir);
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let publish = format!("{port}:80");
    let mut fw = Fw::spawn(
        dir,
        &["run", "net.json", "-p", &publish, "--control", "ctl.sock"],
    );
    fw.serving(&dir.join("ctl.sock"));
    let blocks = read(dir, "instances/outstanding/0/blocks");
    let block = blocks.as_object().unwrap().keys().next().unwrap().clone();
    let at = |i: u64, rest: &str| format!("instances/outstanding/{i}/blocks/{block}/{rest}");
    read_until(dir, &at(0, "turn"), |turn| {
        turn["status"] == "stopped" && turn["stamp"] == 1000
    });
    assert_eq!(
        write(dir, "instances/outstanding/0/checkpoints", "{}"),
        "checkpoints/0"
    );

    // Held: the first fork.
    assert_eq!(
        write(
            dir,
            "instances",
            r#"{"from": {"path": "checkpoints/0"}, "start": "held"}"#
        ),
        "instances/outstanding/1"
    );
    let first = read(dir, "instances/outstanding/1/blocks");
    let first = first.as_object().unwrap().keys().next().unwrap().clone();
    assert_eq!(
        read(
            dir,
            &format!("instances/outstanding/1/blocks/{first}/observe/count")
        ),
        1000
    );

    // Running: the second, live from its release to its own breakpoint.
    assert_eq!(
        write(dir, "instances", r#"{"from": {"path": "checkpoints/0"}}"#),
        "instances/outstanding/2"
    );
    let second = read(dir, "instances/outstanding/2/blocks");
    let second = second.as_object().unwrap().keys().next().unwrap().clone();
    let turn = format!("instances/outstanding/2/blocks/{second}/turn");
    write(
        dir,
        &format!("instances/outstanding/2/blocks/{second}/breakpoints"),
        r#"{"at": 2000}"#,
    );
    write(dir, &turn, r#"{"resume": true}"#);
    read_until(dir, &turn, |turn| {
        turn.get("hit").is_some() && turn["stamp"] == 2000
    });
    // The original still holds its published port.
    std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();

    for fork in [1, 2] {
        write(dir, &format!("instances/outstanding/{fork}"), "null");
    }
    write(dir, &at(0, "turn"), r#"{"resume": true}"#);
    success(&fw.exits());
}

/// `fw shell` mounts the management store it runs through at
/// `/ctx/manage`: its own instance is there (`instances/self`), and its
/// blocks are run-driven, so a hold on it is refused `conflict`.
#[test]
fn the_demo_shell_mounts_its_management_store() {
    let dir = tempfile::tempdir().unwrap();
    let output = Fw::spawn_with(
        dir.path(),
        &["shell"],
        &[],
        Some(
            b"read /ctx/manage/instances/self/paused\n\
              write /ctx/manage/instances/self/paused true\n\
              exit\n",
        ),
    )
    .exits();
    success(&output);
    let shown = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(shown.contains("iso> false\n"), "{shown}");
    assert!(shown.contains("error: conflict"), "{shown}");
}
