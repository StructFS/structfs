//! End-to-end checks of the shipped entry point, including file-loaded prepared
//! code and recording/replay. These exercise a runtime built from an explicit
//! handle outside block_on.
use std::{
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};
fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fw"))
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}
/// The runtime's `turn-counter` fixture (Isotope spec 16), as this crate
/// carries it: `tests/fixtures/turn-counter.wat` is packaged with `fw`,
/// where `runtime/tests/fixtures` (featherweight-runtime's) is not.
fn turn_counter() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/turn-counter.wat")
}
/// The packaged copy stays byte-identical to the runtime's, wherever both
/// are present (a workspace checkout; an extracted `.crate` has only its
/// own).
#[test]
fn the_turn_counter_fixture_is_the_runtimes() {
    let runtime =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("runtime/tests/fixtures/turn-counter.wat");
    let Ok(runtime) = std::fs::read(runtime) else {
        return;
    };
    assert!(
        std::fs::read(turn_counter()).unwrap() == runtime,
        "tests/fixtures/turn-counter.wat drifted: copy runtime/tests/fixtures/turn-counter.wat"
    );
}
fn success(output: Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
fn fixture(dir: &Path) {
    std::fs::write(
        dir.join("guest.wasm"),
        r#"(module
      (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
      (memory (export "memory") 1)
      (data (i32.const 0) "{\"serialization\":\"application/json\"}")
      (data (i32.const 128) "iso/self/id")
      (func (export "block_alloc") (param i32) (result i32) i32.const 4096)
      (func (export "manifest") (param $p i32) (result i32)
        local.get $p i32.const 0 i32.store
        local.get $p i32.const 4 i32.add i32.const 36 i32.store i32.const 0)
      (func (export "run") (result i32)
        i32.const 128 i32.const 11 i32.const 1024 call $read))"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("assembly.json"),
        r#"{"assembly":"cli_test","blocks":{"main":"guest.wasm"},"public":"main"}"#,
    )
    .unwrap();
}
#[test]
fn cli_loads_prepared_code_and_records_replays_and_seeks() {
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path());
    std::fs::create_dir(dir.path().join("recording")).unwrap();
    success(run(dir.path(), &["run", "assembly.json"]));
    success(run(
        dir.path(),
        &[
            "run",
            "assembly.json",
            "--seed",
            "7",
            "--record",
            "recording",
        ],
    ));
    assert!(dir.path().join("recording/session.jsonl").exists());
    // Observation turns are witnessed apart (spec 16): none ran here.
    assert_eq!(
        std::fs::read_to_string(dir.path().join("recording/observation.jsonl")).unwrap_or_default(),
        ""
    );
    // Keeping effect payloads changes nothing a replay reads.
    std::fs::create_dir(dir.path().join("with-effects")).unwrap();
    success(run(
        dir.path(),
        &[
            "run",
            "assembly.json",
            "--record",
            "with-effects",
            "--record-effects",
        ],
    ));
    success(run(
        dir.path(),
        &["run", "assembly.json", "--replay", "with-effects"],
    ));
    success(run(
        dir.path(),
        &["run", "assembly.json", "--replay", "recording"],
    ));
    success(run(
        dir.path(),
        &["run", "assembly.json", "--seek", "recording"],
    ));
    success(run(
        dir.path(),
        &["run", "assembly.json", "--seek", "recording", "--at", "0"],
    ));
    success(run(
        dir.path(),
        &[
            "run",
            "assembly.json",
            "--sim",
            "3",
            "--session",
            "session.jsonl",
        ],
    ));
}
#[test]
fn cli_rejects_invalid_flags_and_files_with_nonzero_exit() {
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path());
    for args in [
        vec![],
        vec!["run"],
        vec!["--record"],
        vec!["--replay"],
        vec!["--seek"],
        vec!["--session"],
        vec!["--seed"],
        vec!["--seed", "bad"],
        vec!["--sim"],
        vec!["--sim", "bad"],
        vec!["--record", "a", "--replay", "b"],
        vec!["--record", "a", "--seek", "b"],
        vec!["--seed", "1", "--sim", "2"],
        vec!["--seek", "missing", "--at", "bad"],
        vec!["--seek", "missing", "--at", "1"],
        // --record-effects is meaningful only with --record.
        vec!["run", "assembly.json", "--record-effects"],
    ] {
        assert_eq!(run(dir.path(), &args).status.code(), Some(2), "{args:?}");
    }
    std::fs::write(dir.path().join("invalid.json"), "not an assembly").unwrap();
    std::fs::create_dir(dir.path().join("bad_recording")).unwrap();
    std::fs::write(dir.path().join("bad_recording/session.jsonl"), "invalid").unwrap();
    assert_eq!(
        run(dir.path(), &["--seek", "bad_recording", "--at", "1"])
            .status
            .code(),
        Some(2)
    );
    for args in [
        vec!["run", "missing.json"],
        vec!["run", "invalid.json"],
        vec!["run", "assembly.json", "--session", "/dev/null/impossible"],
        vec!["run", "assembly.json", "--replay", "missing"],
    ] {
        assert_eq!(run(dir.path(), &args).status.code(), Some(1), "{args:?}");
    }
    std::fs::write(dir.path().join("guest.wasm"), "invalid wasm").unwrap();
    assert_eq!(
        run(dir.path(), &["run", "assembly.json"]).status.code(),
        Some(1)
    );
}
/// Spec 16, *Seek to a unit*: `--at BLOCK@N` seeks a turn-driven block to
/// stamp N of its own unit; a stamp its recording never reaches, a block
/// with no such transcript, and `--pause` with a session `seq` are usage
/// errors.
#[test]
fn seeks_land_at_a_unit() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(turn_counter(), dir.path().join("counter.wasm")).unwrap();
    std::fs::write(
        dir.path().join("counter.json"),
        r#"{"assembly":"counted","blocks":{"c":{"artifact":"counter.wasm","args":["3000"]}},"public":"c"}"#,
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("recording")).unwrap();
    success(run(
        dir.path(),
        &[
            "run",
            "counter.json",
            "--seed",
            "3",
            "--record",
            "recording",
        ],
    ));
    for at in [
        "counted/c@0",
        "counted/c@1500",
        "counted/c@2000",
        "counted/c@3000",
        // Spec 16 test 48: the primary unit named, as BLOCK@UNIT=N.
        "counted/c@ticks=2500",
    ] {
        success(run(
            dir.path(),
            &[
                "run",
                "counter.json",
                "--seed",
                "3",
                "--seek",
                "recording",
                "--at",
                at,
            ],
        ));
    }
    for at in [
        "counted/c@3001",
        "nobody/c@10",
        "counted/c@x",
        // A malformed N, or an empty unit, is a usage error.
        "counted/c@ticks=x",
        "counted/c@=10",
    ] {
        let output = run(
            dir.path(),
            &["run", "counter.json", "--seek", "recording", "--at", at],
        );
        assert_eq!(output.status.code(), Some(2), "{at}: {output:?}");
    }
    let output = run(
        dir.path(),
        &[
            "run",
            "counter.json",
            "--seek",
            "recording",
            "--at",
            "3",
            "--pause",
        ],
    );
    assert_eq!(output.status.code(), Some(2), "{output:?}");
}

/// Spec 16 tests 34 and 48: `--at BLOCK@UNIT=N` seeks the runtime's
/// `turn-counter-units` fixture in its second unit, `beats` (and in `time`,
/// its virtual clock); a unit it does not declare fails the run. Where only
/// this crate is present (an extracted `.crate`), the fixture is not, and
/// the test has nothing to run.
#[test]
fn seeks_land_in_a_second_unit() {
    let units = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("runtime/tests/fixtures/turn-counter-units.wasm");
    if !units.exists() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(units, dir.path().join("counter.wasm")).unwrap();
    std::fs::write(
        dir.path().join("counter.json"),
        r#"{"assembly":"counted","blocks":{"c":{"artifact":"counter.wasm","args":["3000"]}},"public":"c"}"#,
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("recording")).unwrap();
    success(run(
        dir.path(),
        &[
            "run",
            "counter.json",
            "--seed",
            "3",
            "--record",
            "recording",
        ],
    ));
    for at in ["counted/c@beats=1502", "counted/c@time=1000000"] {
        success(run(
            dir.path(),
            &[
                "run",
                "counter.json",
                "--seed",
                "3",
                "--seek",
                "recording",
                "--at",
                at,
            ],
        ));
    }
    let output = run(
        dir.path(),
        &[
            "run",
            "counter.json",
            "--seed",
            "3",
            "--seek",
            "recording",
            "--at",
            "counted/c@bars=10",
        ],
    );
    // An undeclared unit is `invalid_argument`, the `--at` echoed as given.
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("cannot seek to --at counted/c@bars=10: invalid argument")
            && stderr.contains("declares no unit 'bars' (its units: ticks, beats)"),
        "{stderr}"
    );
}

/// A run-driven public block that reads `count` from counters `c` and `d`
/// until each has finished (its read fails), so both run and are called
/// while they run.
const POLLER: &str = r#"(module
  (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (global $bump (mut i32) (i32.const 65536))
  (func (export "block_alloc") (param $len i32) (result i32)
    (global.set $bump (i32.const 65536)) (global.get $bump))
  (data (i32.const 1024) "services/c/count")
  (data (i32.const 1056) "services/d/count")
  (data (i32.const 1100) "{\22serialization\22:\22application/json\22}")
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1100))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 36))
    (i32.const 0))
  (func (export "run") (result i32)
    ;; Start d, so both count at once.
    (drop (call $read (i32.const 1056) (i32.const 16) (i32.const 16)))
    (loop $c (br_if $c (i32.ge_s (call $read (i32.const 1024) (i32.const 16) (i32.const 16))
                               (i32.const 0))))
    (loop $d (br_if $d (i32.ge_s (call $read (i32.const 1056) (i32.const 16) (i32.const 16))
                               (i32.const 0))))
    (i32.const 0)))"#;

/// The session log at `file`.
fn session_at(file: &Path) -> Vec<featherweight_runtime::SessionEntry> {
    let mut log =
        structfs_json_store::LogStore::open(structfs_json_store::JsonlFileBacking::new(file))
            .unwrap();
    featherweight_runtime::transcript::read_log_sync(&mut log)
        .unwrap()
        .into_iter()
        .map(|item| structfs_serde_store::from_value(item).unwrap())
        .collect()
}

/// Spec 16, *Seek to a unit*, other Blocks: `--at BLOCK@N` lands the
/// target where its transcript says stamp N is, and replays every other
/// block exactly as far as the session log puts it at the target's last
/// operation before the landing — checked against the seek's own session
/// log, whose replayed witnesses link transcript entries.
#[test]
fn a_seek_to_a_unit_places_every_other_block() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(turn_counter(), dir.path().join("counter.wasm")).unwrap();
    std::fs::write(dir.path().join("poller.wasm"), POLLER).unwrap();
    std::fs::write(
        dir.path().join("counters.json"),
        r#"{"assembly":"counted","blocks":{
            "main":"poller.wasm",
            "c":{"artifact":"counter.wasm","args":["3000"]},
            "d":{"artifact":"counter.wasm","args":["2000"]}},
          "public":"main",
          "wiring":["main:/services/c -> c","main:/services/d -> d"]}"#,
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("recording")).unwrap();
    success(run(
        dir.path(),
        &[
            "run",
            "counters.json",
            "--seed",
            "3",
            "--record",
            "recording",
        ],
    ));
    let recorded = session_at(&dir.path().join("recording/session.jsonl"));
    let mut c_log =
        structfs_json_store::LogStore::open(structfs_json_store::JsonlFileBacking::new(
            dir.path().join("recording/counted/c.transcript.jsonl"),
        ))
        .unwrap();
    let c_lines = featherweight_runtime::transcript::read_log_sync(&mut c_log).unwrap();
    for stamp in [1500u64, 2000, 2950] {
        let seeked = dir.path().join(format!("seek-{stamp}.jsonl"));
        let at = format!("counted/c@{stamp}");
        success(run(
            dir.path(),
            &[
                "run",
                "counters.json",
                "--seed",
                "3",
                "--seek",
                "recording",
                "--at",
                &at,
                "--session",
                seeked.to_str().unwrap(),
            ],
        ));
        // Where each block should have handed off.
        let landing = featherweight_runtime::transcript::unit_horizon(&c_lines, stamp).unwrap();
        let seq = recorded
            .iter()
            .filter(|e| e.block == "counted/c" && !e.observation)
            .nth(landing as usize - 1)
            .unwrap()
            .seq;
        let expected = featherweight_runtime::SessionEntry::cursors_at(&recorded, seq).unwrap();
        // Where each did: its witnesses that consumed a transcript entry.
        let seek = session_at(&seeked);
        for block in ["counted/c", "counted/d", "counted/main"] {
            let replayed = seek
                .iter()
                .filter(|e| e.block == block && e.entry.is_some())
                .count() as u64;
            let wanted = match block {
                "counted/c" => landing,
                _ => expected.get(block).copied().unwrap_or(0),
            };
            assert_eq!(replayed, wanted, "{at}: {block}");
            // Every block had run by then: the check is not vacuous.
            assert!(wanted > 0, "{at}: {block} had not run");
        }
    }
}

#[test]
fn flags_are_position_free_and_documented() {
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path());
    success(run(dir.path(), &["--seed", "7", "run", "assembly.json"]));
    success(run(dir.path(), &["run", "--sim", "3", "assembly.json"]));
    let help = run(dir.path(), &["--help"]);
    assert!(help.status.success());
    let text = String::from_utf8_lossy(&help.stdout);
    for flag in [
        "--record",
        "--record-effects",
        "--replay",
        "--seek",
        "--at",
        "--seed",
        "--sim",
        "--session",
        "--stop-timeout",
    ] {
        assert!(text.contains(flag), "{flag} missing from:\n{text}");
    }
    // --at is meaningful only with --seek.
    assert_eq!(
        run(dir.path(), &["run", "assembly.json", "--at", "1"])
            .status
            .code(),
        Some(2)
    );
}

/// The network and memory flags: parsed strictly (usage errors exit 2),
/// checked against the assembly, and accepted live, recording, replaying
/// and seeking an assembly that imports `$net`.
#[test]
fn network_and_memory_flags_parse_and_apply() {
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path());
    std::fs::write(
        dir.path().join("netted.json"),
        r#"{"assembly":"netted","blocks":{"main":"guest.wasm"},"public":"main",
            "imports":{"net":"the network"},"wiring":["main:/services/network -> $net"]}"#,
    )
    .unwrap();
    for args in [
        vec!["run", "netted.json", "-p", "80"],
        vec!["run", "netted.json", "-p", "0:80"],
        vec!["run", "netted.json", "--publish", "ghost=8080:80"],
        vec!["run", "netted.json", "--allow-connect", "nope"],
        vec!["run", "netted.json", "--memory-limit", "0"],
        vec!["run", "netted.json", "--memory-limit", "lots"],
        // No $net import: nothing to publish from.
        vec!["run", "assembly.json", "-p", "8080:80"],
        vec!["run", "assembly.json", "--allow-connect", "*:443"],
        // --replay runs with the network unmounted: a grant would be ignored.
        vec!["run", "netted.json", "--replay", "netrec", "-p", "8080:80"],
        vec![
            "run",
            "netted.json",
            "--replay",
            "netrec",
            "--allow-connect",
            "*:443",
        ],
    ] {
        assert_eq!(run(dir.path(), &args).status.code(), Some(2), "{args:?}");
    }
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
        .to_string();
    let publish = format!("main=127.0.0.1:{port}:80");
    std::fs::create_dir(dir.path().join("netrec")).unwrap();
    for args in [
        vec!["run", "assembly.json", "--memory-limit", "128M"],
        vec![
            "run",
            "netted.json",
            "-p",
            &publish,
            "--allow-connect",
            "*:443",
            "--memory-limit",
            "1G",
            "--record",
            "netrec",
        ],
        vec!["run", "netted.json", "--replay", "netrec"],
        vec!["run", "netted.json", "--seek", "netrec"],
    ] {
        success(run(dir.path(), &args));
    }
    let help = run(dir.path(), &["--help"]);
    let text = String::from_utf8_lossy(&help.stdout);
    for flag in ["--publish", "-p", "--allow-connect", "--memory-limit"] {
        assert!(text.contains(flag), "{flag} missing from:\n{text}");
    }
}

/// A block's declared network needs bound what the host may grant it: a
/// `-p` for a guest port it does not `expose` is a usage error (exit 2)
/// naming the port, one it exposes runs, and a malformed declaration or a
/// link to no peer is a usage error too.
#[test]
fn publishing_an_unexposed_port_is_a_usage_error() {
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path());
    std::fs::write(
        dir.path().join("exposed.json"),
        r#"{"assembly":"exposed","blocks":{"main":{"artifact":"guest.wasm",
            "network":{"expose":[80],"connect":["api.example:443"]}}},"public":"main",
            "imports":{"net":"the network"},"wiring":["main:/services/network -> $net"]}"#,
    )
    .unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let unexposed = run(
        dir.path(),
        &["run", "exposed.json", "-p", &format!("{port}:81")],
    );
    assert_eq!(unexposed.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&unexposed.stderr);
    assert!(stderr.contains("does not expose guest port 81"), "{stderr}");
    success(run(
        dir.path(),
        &[
            "run",
            "exposed.json",
            "-p",
            &format!("{port}:80"),
            "--allow-connect",
            "*:443",
        ],
    ));
    for (name, network) in [
        ("bad-field", r#"{"exposes":[80]}"#),
        ("bad-port", r#"{"expose":[0]}"#),
        ("bad-pattern", r#"{"connect":["nope"]}"#),
        ("bad-link", r#"{"links":{"db":"ghost"}}"#),
        ("ip-link", r#"{"links":{"10.0.0.5":"main"}}"#),
        ("star-link", r#"{"links":{"*":"main"}}"#),
    ] {
        std::fs::write(
            dir.path().join(format!("{name}.json")),
            format!(
                r#"{{"assembly":"{name}","blocks":{{"main":{{"artifact":"guest.wasm",
                    "network":{network}}}}},"public":"main","imports":{{"net":"n"}},
                    "wiring":["main:/services/network -> $net"]}}"#
            ),
        )
        .unwrap();
        let output = run(dir.path(), &["run", &format!("{name}.json")]);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    // A block of a networked assembly named as an address is a usage error.
    std::fs::write(
        dir.path().join("ip-block.json"),
        r#"{"assembly":"ip","blocks":{"main":"guest.wasm","10.0.5":"guest.wasm"},
            "public":"main","imports":{"net":"n"},
            "wiring":["main:/services/network -> $net"]}"#,
    )
    .unwrap();
    let output = run(dir.path(), &["run", "ip-block.json"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("block '10.0.5'"));
}

/// `fw run` exits with the public block's exit code.
#[test]
fn the_public_blocks_exit_code_is_the_process_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("exit.wasm"),
        r#"(module
      (memory (export "memory") 1)
      (data (i32.const 0) "{\"serialization\":\"application/json\"}")
      (func (export "block_alloc") (param i32) (result i32) i32.const 4096)
      (func (export "manifest") (param $p i32) (result i32)
        local.get $p i32.const 0 i32.store
        local.get $p i32.const 4 i32.add i32.const 36 i32.store i32.const 0)
      (func (export "run") (result i32) i32.const 3))"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("exit.json"),
        r#"{"assembly":"exits","blocks":{"main":"exit.wasm"},"public":"main"}"#,
    )
    .unwrap();
    assert_eq!(
        run(dir.path(), &["run", "exit.json"]).status.code(),
        Some(3)
    );
}

/// A block that grows its memory past the 64 MiB default (to 80 MiB),
/// in all four combinations: declared, it runs under `fw`'s defaults and
/// is refused when the need exceeds `--memory-limit`; undeclared, it gets
/// 64 MiB without the flag and the flag's limit with it (0.5's meaning).
#[test]
fn a_declared_memory_need_is_admitted_against_memory_limit() {
    let dir = tempfile::tempdir().unwrap();
    let guest = |manifest: &str| {
        format!(
            r#"(module
      (memory (export "memory") 1)
      (data (i32.const 0) "{escaped}")
      (func (export "block_alloc") (param i32) (result i32) i32.const 4096)
      (func (export "manifest") (param $p i32) (result i32)
        local.get $p i32.const 0 i32.store
        local.get $p i32.const 4 i32.add i32.const {len} i32.store i32.const 0)
      (func (export "run") (result i32)
        ;; 1279 more 64 KiB pages: 80 MiB in all (exit 7 should growth
        ;; return -1 rather than trap).
        (if (result i32) (i32.eq (memory.grow (i32.const 1279)) (i32.const -1))
          (then i32.const 7)
          (else i32.const 0))))"#,
            escaped = manifest.replace('"', "\\\""),
            len = manifest.len()
        )
    };
    std::fs::write(
        dir.path().join("grow.wasm"),
        guest(r#"{"serialization":"application/json"}"#),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("declared.wasm"),
        guest(r#"{"serialization":"application/json","memory":{"max":83886080}}"#),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("grow.json"),
        r#"{"assembly":"grows","blocks":{"main":"grow.wasm"},"public":"main"}"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("declared.json"),
        r#"{"assembly":"declares","blocks":{"main":"declared.wasm"},"public":"main"}"#,
    )
    .unwrap();
    // Undeclared, no flag: 64 MiB, and the binding traps growth past it.
    let refused = run(dir.path(), &["run", "grow.json"]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("'grows' failed"));
    // Undeclared, with the flag: the limit is its grant, as in 0.5.
    success(run(
        dir.path(),
        &["run", "grow.json", "--memory-limit", "128M"],
    ));
    let short = run(dir.path(), &["run", "grow.json", "--memory-limit", "72M"]);
    assert_eq!(short.status.code(), Some(1));
    // Declared, no flag: admitted under the 4 GiB default ceiling.
    success(run(dir.path(), &["run", "declared.json"]));
    // Declared, with the flag: admitted when it fits the limit ...
    success(run(
        dir.path(),
        &["run", "declared.json", "--memory-limit", "128M"],
    ));
    // ... and a need above it refuses instantiation, naming both numbers.
    let short = run(
        dir.path(),
        &["run", "declared.json", "--memory-limit", "72M"],
    );
    assert_ne!(short.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&short.stderr);
    assert!(
        stderr.contains("83886080") && stderr.contains(&(72usize << 20).to_string()),
        "{stderr}"
    );
}

/// `fw run`'s public block prints to the terminal unless it says not to:
/// left out, its `stdio` is the host's, so what it writes to
/// `iso/console/tx` and `iso/stdio/stdout` reaches `fw`'s stdout; an
/// explicit `"stdio": "null"` keeps it silent.
#[test]
fn the_public_block_of_fw_run_prints_unless_it_says_not_to() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("hello.wasm"),
        r#"(module
      (import "structfs" "write" (func $write (param i32 i32 i32 i32 i32) (result i32)))
      (memory (export "memory") 1)
      (data (i32.const 0) "{\"serialization\":\"application/json\"}")
      (data (i32.const 100) "iso/console/tx")
      (data (i32.const 120) "\"hello from tx\\n\"")
      (data (i32.const 160) "iso/stdio/stdout")
      (data (i32.const 180) "\"hello from stdout\"")
      (func (export "block_alloc") (param i32) (result i32) i32.const 4096)
      (func (export "manifest") (param $p i32) (result i32)
        local.get $p i32.const 0 i32.store
        local.get $p i32.const 4 i32.add i32.const 36 i32.store i32.const 0)
      (func (export "run") (result i32)
        (if (call $write (i32.const 100) (i32.const 14) (i32.const 120) (i32.const 17)
              (i32.const 1024))
          (then (return (i32.const 3))))
        (if (call $write (i32.const 160) (i32.const 16) (i32.const 180) (i32.const 19)
              (i32.const 1024))
          (then (return (i32.const 4))))
        i32.const 0))"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("default.json"),
        r#"{"assembly":"hello","blocks":{"main":"hello.wasm"},"public":"main"}"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("silent.yaml"),
        "assembly: hello\nblocks:\n  main:\n    artifact: hello.wasm\n    stdio: \"null\"\n\
         public: main\n",
    )
    .unwrap();
    let printed = run(dir.path(), &["run", "default.json"]);
    let stdout = String::from_utf8_lossy(&printed.stdout).into_owned();
    success(printed);
    assert!(stdout.contains("hello from tx\n"), "{stdout:?}");
    assert!(stdout.contains("hello from stdout"), "{stdout:?}");
    let silent = run(dir.path(), &["run", "silent.yaml"]);
    let stdout = String::from_utf8_lossy(&silent.stdout).into_owned();
    success(silent);
    assert!(!stdout.contains("hello"), "{stdout:?}");
}

#[test]
fn demo_shell_exits_cleanly() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_fw"))
        .arg("shell")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"exit\n").unwrap();
    success(child.wait_with_output().unwrap());
}

/// A turn-driven guest wired its own management store: its first turn
/// checkpoints its instance and prints `A`, its second prints `B` and
/// finishes. Its globals are exported, so it is checkpointable.
const SAVER: &str = r#"(module
  (import "structfs" "write" (func $write (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (global $n (export "n") (mut i32) (i32.const 0))
  (data (i32.const 1024) "{\22turn\22:{\22unit\22:\22steps\22}}")
  (data (i32.const 1100) "services/manage/instances/self/checkpoints")
  (data (i32.const 1200) "{}")
  (data (i32.const 1300) "iso/stdio/stdout")
  (data (i32.const 1400) "\22A\22")
  (data (i32.const 1500) "\22B\22")
  (func (export "block_alloc") (param i32) (result i32) (i32.const 65536))
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1024))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 25))
    (i32.const 0))
  (func (export "turn") (param i64) (result i32)
    (if (i32.eqz (global.get $n)) (then
      (drop (call $write (i32.const 1100) (i32.const 42) (i32.const 1200) (i32.const 2) (i32.const 24)))
      (drop (call $write (i32.const 1300) (i32.const 16) (i32.const 1400) (i32.const 3) (i32.const 24)))
      (global.set $n (i32.const 1))
      (return (i32.const 0))))
    (drop (call $write (i32.const 1300) (i32.const 16) (i32.const 1500) (i32.const 3) (i32.const 24)))
    (i32.const 2)))"#;

/// Isotope spec 16 test 9 across processes: one `fw` run checkpoints its
/// instance and writes the checkpoint, its pages and blobs to a directory;
/// a second `fw` process restores it from nothing but that directory and
/// continues where the first was (it prints only `B`).
#[test]
fn checkpoints_round_trip_between_fw_processes() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("c.wasm"), wat::parse_str(SAVER).unwrap()).unwrap();
    std::fs::write(
        dir.path().join("saver.json"),
        r#"{"assembly":"saver","blocks":{"c":"c.wasm"},"public":"c",
            "imports":{"manage":"the management store"},
            "wiring":["c:/services/manage -> $manage"]}"#,
    )
    .unwrap();
    let first = run(
        dir.path(),
        &[
            "run",
            "saver.json",
            "--checkpoints",
            "saved",
            "--verify-pages",
        ],
    );
    assert_eq!(String::from_utf8_lossy(&first.stdout), "AB");
    success(first);
    let saved = dir.path().join("saved");
    assert!(saved.join("checkpoints/0.json").exists());

    // Elsewhere, with neither the definition nor the artifact.
    let elsewhere = tempfile::tempdir().unwrap();
    let copied = elsewhere.path().join("saved");
    for sub in ["checkpoints", "pages", "blobs"] {
        std::fs::create_dir_all(copied.join(sub)).unwrap();
        for file in std::fs::read_dir(saved.join(sub)).unwrap() {
            let file = file.unwrap();
            std::fs::copy(file.path(), copied.join(sub).join(file.file_name())).unwrap();
        }
    }
    let second = run(elsewhere.path(), &["restore", "saved", "0"]);
    assert_eq!(String::from_utf8_lossy(&second.stdout), "B");
    success(second);
    let missing = run(elsewhere.path(), &["restore", "saved", "7"]);
    assert!(!missing.status.success());
}

/// The runtime's `turn-counter` fixture (Isotope spec 16), which also
/// checkpoints its own instance in its first turn (through the management
/// store it is wired at `services/manage`).
fn self_checkpointing_counter() -> String {
    let wat = std::fs::read_to_string(turn_counter()).unwrap();
    let data = r#"(data (i32.const 1840) "services/peer/count")"#;
    let init = "  (func $init\n";
    assert!(wat.contains(data) && wat.contains(init));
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
}

/// Isotope spec 16, *Inspecting the past: forks*, through `fw`: `fw
/// restore DIR ID --observe [BLOCK=]PATH` restores the checkpoint held,
/// reads each path on the block's observation path in order, prints one
/// JSON line per read, releases the fork and exits 0 — nothing runs.
#[test]
fn fw_restore_observes_a_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("counter.wasm"),
        wat::parse_str(self_checkpointing_counter()).unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("counter.json"),
        r#"{"assembly":"counted","blocks":{"c":{"artifact":"counter.wasm","args":["2000"]}},
            "public":"c","imports":{"manage":"the management store"},
            "wiring":["c:/services/manage -> $manage"]}"#,
    )
    .unwrap();
    success(run(
        dir.path(),
        &["run", "counter.json", "--checkpoints", "saved"],
    ));
    std::fs::create_dir(dir.path().join("rec")).unwrap();
    let observed = run(
        dir.path(),
        &[
            "restore",
            "saved",
            "0",
            "--observe",
            "count",
            "--observe",
            "c=pages",
            "--observe",
            "nothing",
            "--observe",
            "x=count",
            "--record",
            "rec",
        ],
    );
    let lines: Vec<serde_json::Value> = String::from_utf8_lossy(&observed.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        lines[..3],
        [
            serde_json::json!({"path": "count", "value": 1000}),
            serde_json::json!({"path": "c=pages", "value": [1000, 992, 768, 0]}),
            serde_json::json!({"path": "nothing", "present": false}),
        ]
    );
    let error = lines[3]["error"].as_str().unwrap();
    assert!(error.contains("a path from the top assembly"), "{error}");
    // One read failed (no block `x`): exit 1.
    assert_eq!(observed.status.code(), Some(1));
    // Nothing ran: the session log holds no turn (the fork, shut down held,
    // ended at its gate) ...
    let session = std::fs::read_to_string(dir.path().join("rec/session.jsonl")).unwrap_or_default();
    assert_eq!(session.trim(), "", "the inspected fork ran");
    // ... and the observation log holds what the observation turns did.
    let observations = std::fs::read_to_string(dir.path().join("rec/observation.jsonl")).unwrap();
    for needle in [
        "iso/server/observe/pending",
        "iso/server/observe/responses/",
    ] {
        assert!(observations.contains(needle), "{needle}: {observations}");
    }

    // An empty PATH, and --checkpoints beside --observe, are usage errors.
    for args in [
        &["restore", "saved", "0", "--observe", "c="][..],
        &[
            "restore",
            "saved",
            "0",
            "--observe",
            "count",
            "--checkpoints",
            "out",
        ],
    ] {
        assert_eq!(run(dir.path(), args).status.code(), Some(2), "{args:?}");
    }
    assert!(!dir.path().join("out").exists());
}

/// A turn-driven guest that grows to 1 GiB, writes every page (each
/// distinct), checkpoints its own instance and finishes; it answers every
/// observation Request `7` from its arena, page 1.
const GIB_SAVER: &str = r#"(module
  (import "structfs" "write" (func $write (param i32 i32 i32 i32 i32) (result i32)))
  (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
  (memory (export "memory") 2 16384)
  (global $n (export "n") (mut i32) (i32.const 0))
  (global $arena (export "arena") (mut i32) (i32.const 0))
  (data (i32.const 1024) "{\22turn\22:{\22unit\22:\22turns\22},\22memory\22:{\22max\22:1073741824},\22observation_arena\22:{\22first\22:1,\22pages\22:1}}")
  (data (i32.const 1200) "iso/server/observe/pending")
  (data (i32.const 1240) "\22respond_to\22:\22")
  (data (i32.const 1260) "{\22present\22:true,\22result\22:\22ok\22,\22value\22:7}")
  (data (i32.const 1320) "services/manage/instances/self/checkpoints")
  (data (i32.const 1370) "{}")
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1024))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 95))
    (i32.const 0))
  (func (export "block_alloc") (param $len i32) (result i32)
    (local $p i32)
    (if (i32.eqz (global.get $arena)) (then (return (i32.const 512))))
    (local.set $p (global.get $arena))
    (global.set $arena (i32.and (i32.add (i32.add (local.get $p) (local.get $len)) (i32.const 7))
                                (i32.const -8)))
    (local.get $p))
  (func $observe
    (local $p i32) (local $end i32) (local $tok i32) (local $tn i32)
    (global.set $arena (i32.const 66560))
    (if (call $read (i32.const 1200) (i32.const 26) (i32.const 65536)) (then (return)))
    (local.set $p (i32.load (i32.const 65536)))
    (local.set $end (i32.add (local.get $p) (i32.load (i32.const 65540))))
    (block $done
      (loop $scan
        (br_if $done (i32.ge_u (i32.add (local.get $p) (i32.const 14)) (local.get $end)))
        (if (i32.and
              (i64.eq (i64.load (local.get $p)) (i64.load (i32.const 1240)))
              (i32.eq (i32.load (i32.add (local.get $p) (i32.const 8)))
                      (i32.load (i32.const 1248))))
          (then
            (local.set $tok (i32.add (local.get $p) (i32.const 14)))
            (local.set $tn (i32.const 0))
            (block $q (loop $c
              (br_if $q (i32.eq (i32.load8_u (i32.add (local.get $tok) (local.get $tn)))
                                (i32.const 34)))
              (local.set $tn (i32.add (local.get $tn) (i32.const 1)))
              (br $c)))
            (drop (call $write (local.get $tok) (local.get $tn) (i32.const 1260) (i32.const 40)
              (i32.const 65544)))))
        (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (br $scan))))
  (func (export "turn") (param $budget i64) (result i32)
    (local $page i32)
    (if (i64.eqz (local.get $budget)) (then (call $observe) (return (i32.const 1))))
    (global.set $n (i32.add (global.get $n) (i32.const 1)))
    (if (i32.gt_u (global.get $n) (i32.const 1)) (then (return (i32.const 2))))
    (drop (memory.grow (i32.const 16382)))
    (memory.fill (i32.const 131072) (i32.const 90) (i32.const 1073610752))
    (local.set $page (i32.const 2))
    (loop $each
      (i32.store (i32.mul (local.get $page) (i32.const 65536)) (local.get $page))
      (local.set $page (i32.add (local.get $page) (i32.const 1)))
      (br_if $each (i32.lt_u (local.get $page) (i32.const 16384))))
    (drop (call $write (i32.const 1320) (i32.const 42) (i32.const 1370) (i32.const 2)
      (i32.const 16)))
    (i32.const 0)))"#;

/// Spec 16's cost gate, measured across processes (a cold restore, which
/// the gate does not define): one `fw` checkpoints a 1 GiB instance to a
/// directory, and a second restores it from nothing but that directory —
/// reading and verifying 16,384 page files — and observes it. Prints the
/// second process's wall time; run it in release:
/// `cargo test --release -p featherweight --test cli -- --ignored
/// a_cold_restore_of_one_gib --nocapture`.
#[test]
#[ignore = "a benchmark: writes 1 GiB of page files; run by hand in release"]
fn a_cold_restore_of_one_gib() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("gib.wasm"),
        wat::parse_str(GIB_SAVER).unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("gib.json"),
        r#"{"assembly":"gib","blocks":{"c":"gib.wasm"},"public":"c",
            "imports":{"manage":"the management store"},
            "wiring":["c:/services/manage -> $manage"]}"#,
    )
    .unwrap();
    let started = std::time::Instant::now();
    success(run(
        dir.path(),
        &[
            "run",
            "gib.json",
            "--checkpoints",
            "saved",
            "--checkpoint-quota",
            "3G",
        ],
    ));
    let saved = started.elapsed();
    let started = std::time::Instant::now();
    let observed = run(
        dir.path(),
        &[
            "restore",
            "saved",
            "0",
            "--observe",
            "x",
            "--checkpoint-quota",
            "3G",
        ],
    );
    let cold = started.elapsed();
    assert_eq!(
        String::from_utf8_lossy(&observed.stdout).trim(),
        r#"{"path":"x","value":7}"#
    );
    success(observed);
    println!(
        "1 GiB checkpoint written to a directory by one fw: {saved:?}; restored from it and \
         observed by a second fw (process start, import and verify, restore, observe): {cold:?}"
    );
}

/// `saver.json` and its artifact in `dir`, and one `fw run --checkpoints
/// saved` of it: the directory's path.
fn saved_run(dir: &std::path::Path) -> std::path::PathBuf {
    std::fs::write(dir.join("c.wasm"), wat::parse_str(SAVER).unwrap()).unwrap();
    std::fs::write(
        dir.join("saver.json"),
        r#"{"assembly":"saver","blocks":{"c":"c.wasm"},"public":"c",
            "imports":{"manage":"the management store"},
            "wiring":["c:/services/manage -> $manage"]}"#,
    )
    .unwrap();
    success(run(dir, &["run", "saver.json", "--checkpoints", "saved"]));
    dir.join("saved")
}

/// Every file beneath `dir`, by relative path, with its bytes.
fn files(dir: &std::path::Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut out = std::collections::BTreeMap::new();
    for sub in ["checkpoints", "pages", "blobs"] {
        let Ok(entries) = std::fs::read_dir(dir.join(sub)) else {
            continue;
        };
        for file in entries {
            let file = file.unwrap();
            out.insert(
                format!("{sub}/{}", file.file_name().to_string_lossy()),
                std::fs::read(file.path()).unwrap(),
            );
        }
    }
    out
}

/// Spec 16 across processes (archive B1): a directory's checkpoints keep
/// their ids. A second run into it continues after them, and a restore of
/// a non-zero id that writes into the same directory overwrites nothing.
#[test]
fn checkpoint_ids_continue_and_nothing_is_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_run(dir.path());
    success(run(
        dir.path(),
        &["run", "saver.json", "--checkpoints", "saved"],
    ));
    let before = files(&saved);
    assert!(
        before.contains_key("checkpoints/0.json"),
        "{:?}",
        before.keys()
    );
    assert!(
        before.contains_key("checkpoints/1.json"),
        "{:?}",
        before.keys()
    );
    let restored = run(
        dir.path(),
        &["restore", "saved", "1", "--checkpoints", "saved"],
    );
    assert_eq!(String::from_utf8_lossy(&restored.stdout), "B");
    success(restored);
    let after = files(&saved);
    for (name, bytes) in &before {
        assert_eq!(after.get(name), Some(bytes), "{name} changed");
    }
    // No temporary file is left behind.
    assert!(
        after.keys().all(|name| !name.contains(".tmp-")),
        "{after:?}"
    );
}

/// Archive S4, N4: `--checkpoint-quota` bounds what a run's management
/// store holds (a checkpoint past it is refused, and none is written), and
/// it and `--verify-pages` are refused where no management store runs.
#[test]
fn the_checkpoint_flags_bound_a_managed_run_only() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("c.wasm"), wat::parse_str(SAVER).unwrap()).unwrap();
    std::fs::write(
        dir.path().join("saver.json"),
        r#"{"assembly":"saver","blocks":{"c":"c.wasm"},"public":"c",
            "imports":{"manage":"the management store"},
            "wiring":["c:/services/manage -> $manage"]}"#,
    )
    .unwrap();
    let bounded = run(
        dir.path(),
        &[
            "run",
            "saver.json",
            "--checkpoints",
            "saved",
            "--checkpoint-quota",
            "64K",
        ],
    );
    assert_eq!(String::from_utf8_lossy(&bounded.stdout), "AB");
    // Archive R2-N1: the failed capture is said (and released).
    let said = String::from_utf8_lossy(&bounded.stderr).into_owned();
    assert!(said.contains("checkpoint 0 failed"), "{said}");
    success(bounded);
    assert!(!dir.path().join("saved/checkpoints/0.json").exists());
    for flag in [&["--verify-pages"][..], &["--checkpoint-quota", "1G"]] {
        let mut args = vec!["run", "saver.json"];
        args.extend_from_slice(flag);
        let refused = run(dir.path(), &args);
        assert_eq!(refused.status.code(), Some(2), "{flag:?}");
    }
}

/// Archive S6: an item file left damaged (as a crash mid-write once could)
/// is noticed by its hash: a later run into the directory keeps the
/// checkpoint naming it as it is, and writes the item again when one of
/// its own checkpoints names it, so the old checkpoint restores again.
#[test]
fn a_damaged_item_is_written_again() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_run(dir.path());
    // The page holding the guest's data, the same in every run.
    let (page, bytes) = files(&saved)
        .into_iter()
        .find(|(name, bytes)| {
            name.starts_with("pages/") && bytes.windows(15).any(|w| w == b"services/manage")
        })
        .unwrap();
    std::fs::write(saved.join(&page), &bytes[..1000]).unwrap();
    let broken = run(dir.path(), &["restore", "saved", "0"]);
    assert!(!broken.status.success());
    let again = run(dir.path(), &["run", "saver.json", "--checkpoints", "saved"]);
    success(again);
    assert!(
        std::fs::read(saved.join(&page)).unwrap() == bytes,
        "not written again"
    );
    let restored = run(dir.path(), &["restore", "saved", "0"]);
    assert_eq!(String::from_utf8_lossy(&restored.stdout), "B");
    success(restored);
}

/// Archive R2-S1: a run into a directory reads none of the checkpoints
/// already there — it only mints its ids past theirs — so what the
/// directory holds never counts against the run's quota: with room for
/// one run's checkpoint and not two, a second run still writes its own,
/// and a restore of it into the same directory imports only it.
#[test]
fn a_run_into_a_directory_reads_none_of_its_checkpoints() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_run(dir.path());
    let quota = ["--checkpoints", "saved", "--checkpoint-quota", "160K"];
    let mut args = vec!["run", "saver.json"];
    args.extend_from_slice(&quota);
    let second = run(dir.path(), &args);
    assert_eq!(String::from_utf8_lossy(&second.stdout), "AB");
    success(second);
    assert!(
        saved.join("checkpoints/1.json").exists(),
        "{:?}",
        files(&saved).keys()
    );
    let mut args = vec!["restore", "saved", "1"];
    args.extend_from_slice(&quota);
    let restored = run(dir.path(), &args);
    assert_eq!(String::from_utf8_lossy(&restored.stdout), "B");
    success(restored);
}

/// Archive R3-S1: a stray name in `DIR/checkpoints` — here the largest
/// u64 — is not one of DIR's checkpoints: a run into DIR goes on (no
/// overflow), and restoring that "id" is refused cleanly, not a panic.
#[test]
fn a_stray_checkpoint_name_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_run(dir.path());
    let junk = format!("{}.json", u64::MAX);
    std::fs::write(saved.join("checkpoints").join(&junk), b"x").unwrap();
    let again = run(dir.path(), &["run", "saver.json", "--checkpoints", "saved"]);
    assert_eq!(String::from_utf8_lossy(&again.stdout), "AB");
    success(again);
    assert!(saved.join("checkpoints/1.json").exists());
    let refused = run(dir.path(), &["restore", "saved", &u64::MAX.to_string()]);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("at most"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    let restored = run(
        dir.path(),
        &["restore", "saved", "1", "--checkpoints", "saved"],
    );
    assert_eq!(String::from_utf8_lossy(&restored.stdout), "B");
    success(restored);
}

/// A turn-driven guest like [`SAVER`] whose first turn also idles on a
/// 3 s wake before its second prints `B`: a run that lasts.
fn slow_saver() -> String {
    let wake = r#"{\22watches\22:[{\22path\22:\22iso/time/after/3000\22,\22tag\22:\22t\22}]}"#;
    let wake_len = wake.replace("\\22", "\"").len();
    format!(
        r#"(module
  (import "structfs" "write" (func $write (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (global $n (export "n") (mut i32) (i32.const 0))
  (data (i32.const 1024) "{{\22turn\22:{{\22unit\22:\22steps\22}}}}")
  (data (i32.const 1100) "services/manage/instances/self/checkpoints")
  (data (i32.const 1200) "{{}}")
  (data (i32.const 1300) "iso/stdio/stdout")
  (data (i32.const 1400) "\22A\22")
  (data (i32.const 1500) "\22B\22")
  (data (i32.const 1600) "iso/turn/wake")
  (data (i32.const 1700) "{wake}")
  (func (export "block_alloc") (param i32) (result i32) (i32.const 65536))
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1024))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 25))
    (i32.const 0))
  (func (export "turn") (param i64) (result i32)
    (if (i32.eqz (global.get $n)) (then
      (drop (call $write (i32.const 1100) (i32.const 42) (i32.const 1200) (i32.const 2) (i32.const 24)))
      (drop (call $write (i32.const 1300) (i32.const 16) (i32.const 1400) (i32.const 3) (i32.const 24)))
      (drop (call $write (i32.const 1600) (i32.const 13) (i32.const 1700) (i32.const {wake_len}) (i32.const 24)))
      (global.set $n (i32.const 1))
      (return (i32.const 1))))
    (drop (call $write (i32.const 1300) (i32.const 16) (i32.const 1500) (i32.const 3) (i32.const 24)))
    (i32.const 2)))"#
    )
}

/// Archive R3-S2: one writer per checkpoint directory. A second `fw`
/// writing to a DIR another is writing to refuses at start-up (exit 2,
/// naming DIR), and the first writes everything it took.
#[test]
fn a_second_writer_to_a_directory_refuses_at_start_up() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("slow.wasm"),
        wat::parse_str(slow_saver()).unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("slow.json"),
        r#"{"assembly":"slow","blocks":{"c":"slow.wasm"},"public":"c",
            "imports":{"manage":"the management store"},
            "wiring":["c:/services/manage -> $manage"]}"#,
    )
    .unwrap();
    let first = Command::new(env!("CARGO_BIN_EXE_fw"))
        .current_dir(dir.path())
        .args(["run", "slow.json", "--checkpoints", "saved"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Until the first holds DIR's lock.
    let saved = dir.path().join("saved");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !saved.join(".lock").exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the first run took no lock"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    std::thread::sleep(std::time::Duration::from_millis(100));
    let mut first = first;
    if let Some(status) = first.try_wait().unwrap() {
        let output = first.wait_with_output().unwrap();
        panic!("the first run ended at once: {status:?} {output:?}");
    }
    let second = run(dir.path(), &["run", "slow.json", "--checkpoints", "saved"]);
    assert_eq!(second.status.code(), Some(2), "{second:?}");
    let said = String::from_utf8_lossy(&second.stderr).into_owned();
    assert!(
        said.contains("another fw") && said.contains("saved"),
        "{said}"
    );
    assert_eq!(String::from_utf8_lossy(&second.stdout), "");
    let first = first.wait_with_output().unwrap();
    assert_eq!(String::from_utf8_lossy(&first.stdout), "AB");
    success(first);
    assert!(dir.path().join("saved/checkpoints/0.json").exists());
}

/// Archive R2-S4: `fw restore` never waits on a FIFO in the directory —
/// a page or a checkpoint file that is one is refused at once. A writer
/// opens each FIFO after a delay, so a regression that blocks in `open`
/// fails on time rather than hanging.
#[cfg(unix)]
#[test]
fn a_fifo_in_the_directory_is_refused_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_run(dir.path());
    let page = files(&saved)
        .into_keys()
        .find(|name| name.starts_with("pages/"))
        .unwrap();
    for target in [page.as_str(), "checkpoints/0.json"] {
        let copy = tempfile::tempdir().unwrap();
        let into = copy.path().join("saved");
        for (name, bytes) in files(&saved) {
            let file = into.join(&name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, bytes).unwrap();
        }
        let fifo = into.join(target);
        std::fs::remove_file(&fifo).unwrap();
        let path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a plain mkfifo(2) of a path in our own temporary directory.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        // Opening read-write never blocks, and lets a blocked reader on.
        let opener = std::thread::spawn({
            let fifo = fifo.clone();
            move || {
                std::thread::sleep(std::time::Duration::from_secs(5));
                let _held = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&fifo);
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        });
        let started = std::time::Instant::now();
        let refused = run(copy.path(), &["restore", "saved", "0"]);
        let took = started.elapsed();
        assert!(!refused.status.success(), "{target} was restored");
        assert!(
            took < std::time::Duration::from_secs(4),
            "{target}: refused after {took:?}, waiting on the FIFO"
        );
        opener.join().unwrap();
    }
}

/// Archive S2, W3: `fw restore` refuses a tampered directory before
/// running anything, and reads nothing outside it — a flipped byte in a
/// page, a page that is a symlink, an item path out of the directory, an
/// absolute definition path, an oversized checkpoint file.
#[test]
fn a_tampered_checkpoint_directory_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_run(dir.path());
    // The definition is the blob that is JSON (the other is the artifact).
    let definition = files(&saved)
        .into_iter()
        .find(|(name, bytes)| name.starts_with("blobs/") && bytes.first() == Some(&b'{'))
        .map(|(name, _)| name)
        .unwrap();
    let page = std::fs::read_dir(saved.join("pages"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .file_name()
        .to_string_lossy()
        .into_owned();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("x"), vec![1u8; 65536]).unwrap();
    type Tamper = Box<dyn Fn(&std::path::Path)>;
    let page_name = page.clone();
    let definition_path = definition.clone();
    let tampers: Vec<(&str, Tamper)> = vec![
        (
            "a flipped byte",
            Box::new(move |copy| {
                let file = copy.join("pages").join(&page_name);
                let mut bytes = std::fs::read(&file).unwrap();
                bytes[100] ^= 1;
                std::fs::write(&file, bytes).unwrap();
            }),
        ),
        ("a symlinked page", {
            let page = page.clone();
            let target = outside.path().join("x");
            Box::new(move |copy| {
                let file = copy.join("pages").join(&page);
                std::fs::remove_file(&file).unwrap();
                #[cfg(unix)]
                std::os::unix::fs::symlink(&target, &file).unwrap();
            })
        }),
        ("an item path out of the directory", {
            let page = page.clone();
            Box::new(move |copy| {
                let file = copy.join("checkpoints/0.json");
                let text = std::fs::read_to_string(&file).unwrap();
                let edited = text.replace(&format!("pages/{page}"), "pages/../../x");
                assert_ne!(edited, text);
                std::fs::write(&file, edited).unwrap();
            })
        }),
        (
            "an absolute definition path",
            Box::new(move |copy| {
                let file = copy.join("checkpoints/0.json");
                let text = std::fs::read_to_string(&file).unwrap();
                let edited = text.replace(&definition_path, "/etc/hosts");
                assert_ne!(edited, text);
                std::fs::write(&file, edited).unwrap();
            }),
        ),
        (
            "an oversized checkpoint file",
            Box::new(|copy| {
                let file = copy.join("checkpoints/0.json");
                let mut text = std::fs::read(&file).unwrap();
                text.resize(16 * 1024 * 1024 + 1, b' ');
                std::fs::write(&file, text).unwrap();
            }),
        ),
    ];
    for (what, tamper) in tampers {
        let copy = tempfile::tempdir().unwrap();
        let into = copy.path().join("saved");
        for (name, bytes) in files(&saved) {
            let file = into.join(&name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, bytes).unwrap();
        }
        tamper(&into);
        let refused = run(copy.path(), &["restore", "saved", "0"]);
        assert!(!refused.status.success(), "{what} was restored");
        assert_eq!(String::from_utf8_lossy(&refused.stdout), "", "{what} ran");
    }
}
