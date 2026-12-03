//! The split check both ways (spec 16, *Conformance*, open question 7): it
//! passes on the reference fixtures, `turn-counter` and its several-unit
//! variant `turn-counter-units`, split at every count where they do work,
//! through limits and through steps; and it catches, and names, two guests
//! that break split invariance — one that redoes the work at the count it
//! stands at when a turn begins (an operation a replay cannot place), and
//! one that counts its turns in a global (state no operation shows).
//!
//! `tests/fixtures` holds copies of featherweight-runtime's fixtures, so
//! the tests run from this crate's package alone;
//! `the_fixtures_are_the_runtimes` keeps them current in a checkout.

use std::path::{Path, PathBuf};

use featherweight_conformance::{Point, SplitCheck, Via};
use structfs_core_store::Value;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn fixture(name: &str) -> String {
    std::fs::read_to_string(fixtures().join(name)).unwrap()
}

/// `wat`, assembled into `dir/name.wasm`.
fn artifact(dir: &Path, name: &str, wat: &str) -> PathBuf {
    let path = dir.join(format!("{name}.wasm"));
    std::fs::write(&path, wat::parse_str(wat).unwrap()).unwrap();
    path
}

/// `turn-counter` changed by one substitution.
fn counter_with(from: &str, to: &str) -> String {
    let wat = fixture("turn-counter.wat");
    assert!(wat.contains(from), "the fixture moved: {from}");
    wat.replacen(from, to, 1)
}

/// A counter that redoes the work due at the count it stands at whenever
/// a turn begins there — its continuation included, so a turn split at a
/// drain count drains twice. Turns that begin where the straight run's
/// began (every 1000 ticks) do it in both runs; only a split elsewhere
/// shows it.
fn eager_counter() -> String {
    counter_with(
        "    (local.set $end (i64.add (global.get $ticks) (local.get $budget)))",
        "    (if (i32.and (i64.ne (global.get $ticks) (i64.const 0))
                 (i64.eqz (i64.rem_u (global.get $ticks) (i64.const 100))))
      (then (call $drain)))
    (local.set $end (i64.add (global.get $ticks) (local.get $budget)))",
    )
}

/// A counter that counts the turns it is called for in an exported
/// mutable global: no operation shows it, its checkpoint does.
fn turn_counting_counter() -> String {
    let wat = counter_with(
        "  (global $arena (export \"arena\") (mut i32) (i32.const 0))",
        "  (global $arena (export \"arena\") (mut i32) (i32.const 0))
  (global $calls (export \"calls\") (mut i32) (i32.const 0))",
    );
    let from = "(func $ticking (param $budget i64) (result i32)\n    (local $end i64)";
    assert!(wat.contains(from));
    wat.replacen(
        from,
        &format!("{from}\n    (global.set $calls (i32.add (global.get $calls) (i32.const 1)))"),
        1,
    )
}

/// A counter (either) that keeps no `woke` for `read woke`: what a turn
/// does no longer depends on whether `woke` read `budget` or `step`.
fn woke_blind(wat: &str) -> String {
    let keep = "(then (memory.copy (i32.const 2048) (local.get $p) (local.get $n))";
    let length = "(i32.store (i32.const 2560) (local.get $n))))))";
    assert!(
        wat.contains(keep) && wat.contains(length),
        "the fixture moved"
    );
    wat.replacen(keep, "(then (nop)", 1)
        .replacen(length, "(nop)))))", 1)
}

/// The copies are featherweight-runtime's, wherever both are present.
#[test]
fn the_fixtures_are_the_runtimes() {
    let runtime = Path::new(env!("CARGO_MANIFEST_DIR")).join("../runtime/tests/fixtures");
    for name in ["turn-counter.wat", "turn-counter-units.wat"] {
        let Ok(theirs) = std::fs::read_to_string(runtime.join(name)) else {
            continue;
        };
        assert!(
            fixture(name) == theirs,
            "tests/fixtures/{name} drifted: copy featherweight-runtime's"
        );
    }
}

/// The counter splits at every drain and draw count through limits (as a
/// seek or `until` by unit splits a turn), and every run matches:
/// operations, the checkpoint at the horizon (the boundary its last turn
/// began at), and its end.
#[tokio::test(flavor = "multi_thread")]
async fn the_counter_is_split_invariant() {
    let dir = tempfile::tempdir().unwrap();
    let wasm = artifact(dir.path(), "counter", &fixture("turn-counter.wat"));
    let report = SplitCheck::new(wasm)
        .args(["6000"])
        .seed(7)
        .via([Via::Limits])
        .run()
        .await
        .unwrap();
    assert!(report.passed(), "{report}");
    assert_eq!(report.units, ["ticks"]);
    // The straight run's last turn began at the idle return at 5000.
    assert_eq!(report.horizon, Point::primary(5000));
    assert!(report.held_at_horizon, "{report}");
    // Every drain count, the last turn's included.
    let points: Vec<u64> = report.points.iter().map(|p| p.at).collect();
    assert_eq!(points, (1..60).map(|n| n * 100).collect::<Vec<_>>());
    // A straight run, the reference, and two batches.
    assert_eq!(report.runs, 4, "{report}");
}

/// Through steps, the check finds the one way the reference counters are
/// not split invariant: a stepped continuation's `iso/turn/woke` reads
/// `step`, and they keep any `woke` but `budget` in page 0 for their
/// `read woke` answer, so the memory differs from the straight run's
/// (spec 16 forbids acting differently because `woke` reads `budget` or
/// `step`). The divergence is named at the first step's target.
#[tokio::test(flavor = "multi_thread")]
async fn stepped_counters_keep_their_woke() {
    for (name, wat) in [
        ("counter", fixture("turn-counter.wat")),
        ("units", fixture("turn-counter-units.wat")),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let wasm = artifact(dir.path(), name, &wat);
        let report = SplitCheck::new(wasm)
            .args(["3000"])
            .seed(7)
            .via([Via::Steps])
            .units(["ticks"])
            .run()
            .await
            .unwrap();
        let divergence = report.divergence.clone().expect("a stepped split diverged");
        assert_eq!(divergence.what, "memory page 0", "{name}: {divergence}");
        assert_eq!(divergence.operation, None, "{name}: {divergence}");
        assert_eq!(divergence.via, Via::Steps);
        // A breakpoint at the batch's first point, a step to its second.
        assert_eq!(
            divergence.point,
            report.points.get(1).cloned(),
            "{name}: {divergence}"
        );
    }
}

/// Keeping no `woke`, both counters are split invariant through steps
/// too, in every unit: a breakpoint at each batch's first point, then a
/// step to each next one.
#[tokio::test(flavor = "multi_thread")]
async fn woke_blind_counters_are_split_invariant_through_steps() {
    for (name, wat) in [
        ("counter", fixture("turn-counter.wat")),
        ("units", fixture("turn-counter-units.wat")),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let wasm = artifact(dir.path(), name, &woke_blind(&wat));
        let report = SplitCheck::new(wasm)
            .args(["6000"])
            .seed(7)
            .work(40)
            .run()
            .await
            .unwrap();
        assert!(report.passed(), "{name}: {report}");
        assert!(report.held_at_horizon, "{name}: {report}");
    }
}

/// Spec 16, *Split invariance holds in every unit*: the units counter
/// splits in `ticks` and in `beats` (inside the wake turn's beat run, and
/// on coarse steps), explicitly and at a seeded sample, and every run
/// matches.
#[tokio::test(flavor = "multi_thread")]
async fn the_units_counter_is_split_invariant_in_every_unit() {
    let dir = tempfile::tempdir().unwrap();
    let wasm = artifact(dir.path(), "units", &fixture("turn-counter-units.wat"));
    let report = SplitCheck::new(wasm)
        .args(["6000"])
        .seed(7)
        .via([Via::Limits])
        .work(24)
        .sample(6, 11)
        .at(Point::in_unit("beats", 5300))
        .at(Point::primary(999_999))
        .run()
        .await
        .unwrap();
    assert!(report.passed(), "{report}");
    assert_eq!(report.units, ["ticks", "beats"]);
    let in_beats = |at: u64| report.points.contains(&Point::in_unit("beats", at));
    assert!(in_beats(5300), "{report}");
    assert!(report.points.iter().any(|p| p.unit.is_none()));
    // Past the end: skipped, and said so.
    assert_eq!(report.skipped, [Point::primary(999_999)]);
}

/// A guest that redoes count-N work at a turn's start is caught at a
/// drain count no straight turn begins at, and the divergence names the
/// unit and count, the operation, and the extra drain the split made.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_redoing_work_at_its_count_is_caught() {
    let dir = tempfile::tempdir().unwrap();
    let wasm = artifact(dir.path(), "eager", &eager_counter());
    let report = SplitCheck::new(wasm)
        .args(["3000"])
        .seed(7)
        .via([Via::Limits])
        .run()
        .await
        .unwrap();
    let divergence = report.divergence.clone().expect("the split diverged");
    let point = divergence.point.clone().expect("narrowed to one point");
    assert_eq!(point.unit, None);
    assert!(point.at % 100 == 0 && point.at % 1000 != 0, "{divergence}");
    assert_eq!(divergence.what, "operation", "{divergence}");
    assert!(divergence.operation.is_some());
    // The split run drained again, stamped at the split's count.
    let split = divergence.split.clone().unwrap();
    let field = |v: &Value, k: &str| match v {
        Value::Map(m) => m.get(k).cloned(),
        _ => None,
    };
    assert_eq!(
        field(&split, "path"),
        Some(Value::from("iso/server/requests/pending"))
    );
    assert_eq!(
        field(&split, "stamp").and_then(|s| match s {
            Value::Integer(n) => u64::try_from(n).ok(),
            Value::Unsigned(n) => Some(n),
            _ => None,
        }),
        Some(point.at)
    );
    let text = report.to_string();
    assert!(text.contains(&format!("split at {}", point.at)), "{text}");
}

/// A guest whose state counts its turns is caught at the horizon, by its
/// checkpoint: its operations all match, its global does not.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_counting_its_turns_is_caught_by_its_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let wasm = artifact(dir.path(), "calls", &turn_counting_counter());
    let report = SplitCheck::new(wasm)
        .args(["6000"])
        .seed(7)
        .until(Point::primary(2500))
        .via([Via::Limits])
        .run()
        .await
        .unwrap();
    let divergence = report.divergence.clone().expect("the split diverged");
    assert_eq!(divergence.what, "global calls", "{divergence}");
    assert_eq!(divergence.operation, None);
    assert!(divergence.point.is_some(), "{divergence}");
    assert!(report.held_at_horizon);
    // Stopped at the horizon the caller gave: no point at or past it.
    assert!(report.points.iter().all(|p| p.at < 2500), "{report}");
}
