//! `fw check split` end to end (Isotope spec 16, *Conformance*): it passes
//! the runtime's `turn-counter` through limits and exits 0; it exits 1
//! naming the split, the operation and what differed for a guest that
//! breaks split invariance; it checks a guest that never finishes up to
//! `--until`, and refuses it without (exit 2); and it refuses run flags
//! it does not take (exit 2).

use std::path::Path;
use std::process::{Command, Output, Stdio};

fn fw(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fw"))
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// The runtime's `turn-counter`, as this crate carries it (tests/cli.rs
/// keeps the copy current).
fn counter() -> String {
    std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/turn-counter.wat"),
    )
    .unwrap()
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn the_counter_passes() {
    let dir = tempfile::tempdir().unwrap();
    // An artifact named `.wasm` may hold the text format.
    std::fs::write(dir.path().join("counter.wasm"), counter()).unwrap();
    let output = fw(
        dir.path(),
        &[
            "check",
            "split",
            "counter.wasm",
            "--arg",
            "3000",
            "--seed",
            "7",
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("split invariant at every point"),
        "{stdout}"
    );
    // Every drain before the late hold (2999), the near counts, the
    // sample and the counts past the horizon (2900), split both ways.
    assert!(stdout.contains("115 point(s) split"), "{stdout}");
    assert!(stdout.contains("horizon 2900 (held"), "{stdout}");
    assert!(stdout.contains("quanta [47, 415, 999, 1000]"), "{stdout}");
}

#[test]
fn a_guest_redoing_work_at_a_split_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let at = "    (local.set $end (i64.add (global.get $ticks) (local.get $budget)))";
    let wat = counter();
    assert!(wat.contains(at));
    let eager = wat.replacen(
        at,
        &format!(
            "    (if (i32.and (i64.ne (global.get $ticks) (i64.const 0))
                 (i64.eqz (i64.rem_u (global.get $ticks) (i64.const 100))))
      (then (call $drain)))\n{at}"
        ),
        1,
    );
    std::fs::write(dir.path().join("eager.wasm"), eager).unwrap();
    let output = fw(
        dir.path(),
        &[
            "check",
            "split",
            "eager.wasm",
            "--arg",
            "3000",
            "--via",
            "limits",
            "--quantum",
            "0",
        ],
    );
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("split at 100 (via limits) diverged at operation"),
        "{stdout}"
    );
    assert!(stdout.contains("\"stamp\":100"), "{stdout}");
}

/// A server-shaped guest, never finishing (zaqaru's rerun, R1): checked up
/// to `--until`, every run stopping there; without `--until`, exit 2
/// naming it once the probe has not finished within `--timeout`.
#[test]
fn a_guest_that_never_finishes_is_checked_up_to_until() {
    let dir = tempfile::tempdir().unwrap();
    let finish = "(i64.ge_u (global.get $ticks) (i64.load (i32.const 520)))";
    let wat = counter();
    assert!(wat.contains(finish));
    std::fs::write(
        dir.path().join("endless.wasm"),
        wat.replacen(finish, "(i32.const 0)", 1),
    )
    .unwrap();
    let output = fw(
        dir.path(),
        &[
            "check",
            "split",
            "endless.wasm",
            "--until",
            "2500",
            "--max-work",
            "10",
            "--sample",
            "4",
            "--timeout",
            "60",
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("horizon 2500 (held"), "{stdout}");

    let output = fw(
        dir.path(),
        &["check", "split", "endless.wasm", "--timeout", "2"],
    );
    assert_eq!(output.status.code(), Some(2), "{}", text(&output));
    assert!(text(&output).contains("--until"), "{}", text(&output));
}

#[test]
fn run_flags_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("counter.wasm"), counter()).unwrap();
    let output = fw(
        dir.path(),
        &["--record", "rec", "check", "split", "counter.wasm"],
    );
    assert_eq!(output.status.code(), Some(2), "{}", text(&output));
    assert!(
        text(&output).contains("--record does not apply"),
        "{}",
        text(&output)
    );
    // A Block named in a bare artifact is a usage error too.
    let output = fw(
        dir.path(),
        &["check", "split", "counter.wasm", "--block", "c"],
    );
    assert_eq!(output.status.code(), Some(2), "{}", text(&output));
}
