//! The split check both ways (spec 16, *The split check*): it passes the
//! reference fixtures, `turn-counter` and its several-unit variant
//! `turn-counter-units`, through limits, steps and host quanta; and it
//! catches, and names, guests that break split invariance:
//!
//! - one that redoes the work at the count it stands at when a turn
//!   begins (an operation a replay cannot place), through limits and
//!   through steps;
//! - one that does so only on the Block's own quantum grid, where every
//!   run with that quantum begins a turn (caught by the reference's own
//!   quantum, and named at a boundary);
//! - one that counts its turns in a global (state no operation shows), and
//!   one that does so only late in its run;
//! - one that hangs in a continuation (a divergence, not a failed check).
//!
//! A guest that never finishes is checked up to `until`, and refused
//! without one.
//!
//! `tests/fixtures` holds copies of featherweight-runtime's fixtures, so
//! the tests run from this crate's package alone;
//! `the_fixtures_are_the_runtimes` keeps them current in a checkout.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use featherweight_conformance::{CheckError, Point, SplitCheck, Via};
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

/// Where a turn's ticking begins, in `turn-counter`.
const END: &str = "    (local.set $end (i64.add (global.get $ticks) (local.get $budget)))";

/// `turn-counter` changed by one substitution.
fn counter_with(from: &str, to: &str) -> String {
    let wat = fixture("turn-counter.wat");
    assert!(wat.contains(from), "the fixture moved: {from}");
    wat.replacen(from, to, 1)
}

/// A counter that redoes the drain due at the count it stands at whenever
/// a turn begins at a multiple of `every` — its continuation included.
fn eager_counter(every: u64) -> String {
    counter_with(
        END,
        &format!(
            "    (if (i32.and (i64.ne (global.get $ticks) (i64.const 0))
                 (i64.eqz (i64.rem_u (global.get $ticks) (i64.const {every}))))
      (then (call $drain)))\n{END}"
        ),
    )
}

/// A counter that counts the turns it is called for, past tick `after`,
/// in an exported mutable global: no operation shows it, its checkpoint
/// does.
fn turn_counting_counter(after: u64) -> String {
    let wat = counter_with(
        "  (global $arena (export \"arena\") (mut i32) (i32.const 0))",
        "  (global $arena (export \"arena\") (mut i32) (i32.const 0))
  (global $calls (export \"calls\") (mut i32) (i32.const 0))",
    );
    let from = "(func $ticking (param $budget i64) (result i32)\n    (local $end i64)";
    assert!(wat.contains(from));
    wat.replacen(
        from,
        &format!(
            "{from}
    (if (i64.ge_u (global.get $ticks) (i64.const {after}))
      (then (global.set $calls (i32.add (global.get $calls) (i32.const 1)))))"
        ),
        1,
    )
}

/// The counter's manifest, its replay key traded for `caches` (the same
/// page room): page 7 declared a cache.
const CACHE_MANIFEST: (&str, &str) = (
    "\\22replay_key\\22:\\22turn-counter/1\\22,",
    "\\22caches\\22:[{\\22first\\22:7,\\22pages\\22:1}],",
);

/// A counter that counts the turns it is called for in page 7, as an
/// engine keeps a cache whose contents depend on where turns end (and
/// reports the page written), declaring page 7 a cache when `declared`.
/// `leak` is more of its turn's code: what it does with the count.
fn cache_counter(declared: bool, leak: &str) -> String {
    let mut wat = fixture("turn-counter.wat");
    if declared {
        let (from, to) = CACHE_MANIFEST;
        assert!(wat.contains(from), "the fixture's manifest moved");
        wat = wat
            .replacen(from, to, 1)
            .replacen("(i32.const 147))", "(i32.const 150))", 1);
    }
    let from = "(func $ticking (param $budget i64) (result i32)\n    (local $end i64)";
    assert!(wat.contains(from));
    wat.replacen(
        from,
        &format!(
            "{from}
    (i32.store (i32.const 458752) (i32.add (i32.load (i32.const 458752)) (i32.const 1)))
    (call $mark (i32.const 128))
    {leak}"
        ),
        1,
    )
}

/// A counter whose turn spins for ever when it begins at a count 50 past a
/// multiple of 100, as no straight turn does.
fn hanging_counter() -> String {
    counter_with(
        END,
        &format!(
            "    (if (i64.eq (i64.rem_u (global.get $ticks) (i64.const 100)) (i64.const 50))
      (then (loop $spin (br $spin))))\n{END}"
        ),
    )
}

fn field(value: &Value, key: &str) -> Option<Value> {
    match value {
        Value::Map(map) => map.get(key).cloned(),
        _ => None,
    }
}

fn int(value: Option<Value>) -> Option<u64> {
    match value? {
        Value::Integer(n) => u64::try_from(n).ok(),
        Value::Unsigned(n) => Some(n),
        _ => None,
    }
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

/// The counter splits at every drain and draw count before its end, near
/// them, at a sample, past the horizon and in close pairs, through limits
/// and through steps, and under its own quantum and others, and every run
/// matches: operations, the checkpoints at the horizon and one count
/// before the end, and the end.
#[tokio::test(flavor = "multi_thread")]
async fn the_counter_is_split_invariant() {
    let dir = tempfile::tempdir().unwrap();
    let wasm = artifact(dir.path(), "counter", &fixture("turn-counter.wat"));
    let report = SplitCheck::new(wasm)
        .args(["6000"])
        .seed(7)
        .run()
        .await
        .unwrap();
    assert!(report.passed(), "{report}");
    assert_eq!(report.units, ["ticks"]);
    // Its last drain short of its end (6000, where it finishes) is at
    // 5900: the horizon, held there.
    assert_eq!(report.horizon, Point::primary(5900));
    assert!(report.held_at_horizon, "{report}");
    assert_eq!(report.quantum, Some(1000));
    // Its own, one less, about seven turns, and the largest prime at or
    // below 5900 / 60.
    assert_eq!(report.quanta, [97, 843, 999, 1000]);
    // Every drain count before the late hold (5999), split both ways,
    // and the counts past the horizon.
    let points: BTreeSet<u64> = report.points.iter().map(|p| p.at).collect();
    for at in (1..60).map(|n| n * 100).chain([5901, 5949]) {
        assert!(points.contains(&at), "{at} not split: {report}");
    }
    // Between them: the near counts and the sample.
    assert!(points.len() > 100, "{report}");
    assert!(report.skipped.is_empty(), "{report}");
}

/// Spec 16, *Split invariance holds in every unit*: the units counter
/// splits in `ticks` and in `beats` (inside the wake turn's beat run, and
/// on coarse steps), explicitly and at a seeded sample, through limits and
/// steps, and every run matches. A point not before the horizon is
/// reported skipped.
#[tokio::test(flavor = "multi_thread")]
async fn the_units_counter_is_split_invariant_in_every_unit() {
    let dir = tempfile::tempdir().unwrap();
    let wasm = artifact(dir.path(), "units", &fixture("turn-counter-units.wat"));
    let report = SplitCheck::new(wasm)
        .args(["6000"])
        .seed(7)
        .work(40)
        .sample(6, 11)
        .at(Point::in_unit("beats", 5300))
        .at(Point::primary(999_999))
        .run()
        .await
        .unwrap();
    assert!(report.passed(), "{report}");
    assert_eq!(report.units, ["ticks", "beats"]);
    assert!(
        report.points.contains(&Point::in_unit("beats", 5300)),
        "{report}"
    );
    assert!(report.points.iter().any(|p| p.unit.is_none()));
    assert!(
        report
            .skipped
            .iter()
            .any(|s| s.point == Point::primary(999_999)),
        "{report}"
    );
}

/// A guest that redoes count-N work at a turn's start is caught through
/// limits at a drain count, and the divergence names the unit and count,
/// the operation, and the extra drain the split made.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_redoing_work_at_its_count_is_caught_through_limits() {
    let dir = tempfile::tempdir().unwrap();
    let wasm = artifact(dir.path(), "eager", &eager_counter(100));
    let report = SplitCheck::new(wasm)
        .args(["3000"])
        .seed(7)
        .quanta([])
        .via([Via::Limits])
        .run()
        .await
        .unwrap();
    let divergence = report.divergence.clone().expect("the split diverged");
    let point = divergence.point.clone().expect("narrowed to one point");
    assert_eq!(point.unit, None);
    assert_eq!(point.at % 100, 0, "{divergence}");
    assert_eq!(divergence.what, "operation", "{divergence}");
    assert!(divergence.operation.is_some());
    // The split run drained again, stamped at the split's count.
    let split = divergence.split.clone().unwrap();
    assert_eq!(
        field(&split, "path"),
        Some(Value::from("iso/server/requests/pending"))
    );
    assert_eq!(int(field(&split, "stamp")), Some(point.at));
    let text = report.to_string();
    assert!(
        text.contains(&format!(
            "split at {} (via limits) diverged at operation",
            point.at
        )),
        "{text}"
    );
}

/// The same guest through steps alone, at two points whose step is the
/// split (the review's probe p3): the step to 3100 lands there and its
/// continuation drains again. A step trimmed short is resumed, never lost.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_redoing_work_at_its_count_is_caught_through_steps() {
    let dir = tempfile::tempdir().unwrap();
    let wasm = artifact(dir.path(), "eager", &eager_counter(100));
    let report = SplitCheck::new(wasm)
        .args(["4000"])
        .seed(7)
        .quanta([])
        .singles(0)
        .via([Via::Steps])
        .work(0)
        .at(Point::primary(3020))
        .at(Point::primary(3100))
        .run()
        .await
        .unwrap();
    let divergence = report.divergence.clone().expect("the step diverged");
    assert_eq!(divergence.via, Via::Steps);
    assert_eq!(divergence.point, Some(Point::primary(3100)), "{divergence}");
    assert_eq!(divergence.what, "operation", "{divergence}");
}

/// A guest that redoes count-N work only where its own quantum begins a
/// turn (the review's probe p1) misbehaves in a run with that quantum, and
/// the reference's turns do not end there: the quantum run diverges, named
/// at the boundary that diverges alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_misbehaving_on_its_own_quantum_grid_is_caught() {
    let dir = tempfile::tempdir().unwrap();
    let wasm = artifact(dir.path(), "grid", &eager_counter(1000));
    let report = SplitCheck::new(wasm)
        .args(["6000"])
        .seed(7)
        .run()
        .await
        .unwrap();
    let divergence = report.divergence.clone().expect("a quantum diverged");
    assert!(matches!(divergence.via, Via::Quantum(_)), "{divergence}");
    let point = divergence.point.clone().expect("named at a boundary");
    assert_eq!(point.at % 1000, 0, "{divergence}");
    assert!(divergence.operation.is_some(), "{divergence}");
    let text = report.to_string();
    assert!(text.contains("quantum"), "{text}");
}

/// A guest whose state counts its turns is caught at the horizon, by its
/// checkpoint: its operations all match, its global does not.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_counting_its_turns_is_caught_by_its_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let wasm = artifact(dir.path(), "calls", &turn_counting_counter(0));
    let report = SplitCheck::new(wasm)
        .args(["6000"])
        .seed(7)
        .until(Point::primary(2500))
        .quanta([])
        .via([Via::Limits])
        .run()
        .await
        .unwrap();
    let divergence = report.divergence.clone().expect("the split diverged");
    assert_eq!(divergence.what, "global calls", "{divergence}");
    assert_eq!(divergence.operation, None);
    assert!(divergence.point.is_some(), "{divergence}");
    assert!(report.held_at_horizon);
}

/// The same, counting only past tick 5000, in what was a straight run's
/// last turn (the review's probe p2): every point is below the default
/// horizon (the last count the guest works at), so the late count shows
/// in the checkpoint there, through steps as through limits.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_counting_its_late_turns_is_caught() {
    let dir = tempfile::tempdir().unwrap();
    let wasm = artifact(dir.path(), "late", &turn_counting_counter(5001));
    for via in [Via::Limits, Via::Steps] {
        let report = SplitCheck::new(&wasm)
            .args(["6000"])
            .seed(7)
            .quanta([])
            .via([via])
            .run()
            .await
            .unwrap();
        let divergence = report.divergence.clone().expect("the split diverged");
        assert_eq!(divergence.what, "global calls", "{via}: {divergence}");
        let point = divergence.point.clone().expect("named at a point");
        assert!(point.at > 5000, "{via}: {divergence}");
    }
}

/// Spec 16, *Declared caches*: memory a Block declares a cache may differ
/// between split and straight runs, and the check leaves those pages out
/// and nothing else. A counter that counts its turns in page 7 passes with
/// page 7 declared, through limits and through steps; undeclared, the same
/// guest is caught at page 7 (the rule stays strict); and one whose cache
/// changes its state elsewhere (the count copied into page 5) is caught
/// there, declared or not.
#[tokio::test(flavor = "multi_thread")]
async fn declared_caches_may_differ_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let check = |wasm: PathBuf| async move {
        SplitCheck::new(wasm)
            .args(["6000"])
            .seed(7)
            .until(Point::primary(2500))
            .quanta([])
            .work(24)
            .sample(4, 3)
            .run()
            .await
    };
    let declared = artifact(dir.path(), "declared", &cache_counter(true, ""));
    let report = check(declared).await.unwrap();
    assert!(report.passed(), "{report}");
    // What was left out is said.
    assert_eq!(report.cache_pages, BTreeSet::from([7]));
    assert!(
        report
            .to_string()
            .contains("1 page(s) left out as declared caches: 7"),
        "{report}"
    );

    let undeclared = artifact(dir.path(), "undeclared", &cache_counter(false, ""));
    let report = check(undeclared).await.unwrap();
    let divergence = report.divergence.clone().expect("the split diverged");
    assert_eq!(divergence.what, "memory page 7", "{divergence}");

    let leak = "(i32.store (i32.const 327680) (i32.load (i32.const 458752)))
    (call $mark (i32.const 32))";
    let leaky = artifact(dir.path(), "leaky", &cache_counter(true, leak));
    let report = check(leaky).await.unwrap();
    let divergence = report.divergence.clone().expect("the split diverged");
    assert_eq!(divergence.what, "memory page 5", "{divergence}");
}

/// A split that sends the guest into a loop it never leaves diverges
/// (`end`, "did not finish"), rather than failing the check.
#[tokio::test(flavor = "multi_thread")]
async fn a_split_that_hangs_diverges() {
    let dir = tempfile::tempdir().unwrap();
    let wasm = artifact(dir.path(), "hang", &hanging_counter());
    let report = SplitCheck::new(wasm)
        .args(["3000"])
        .seed(7)
        .quanta([])
        .singles(0)
        .work(0)
        .via([Via::Limits])
        .at(Point::primary(150))
        .timeout(Duration::from_secs(3))
        .run()
        .await
        .unwrap();
    let divergence = report.divergence.clone().expect("the hang diverged");
    assert_eq!(divergence.what, "end", "{divergence}");
    assert_eq!(divergence.point, Some(Point::primary(150)));
    let text = report.to_string();
    assert!(text.contains("did not finish"), "{text}");
    assert!(text.contains("--timeout"), "{text}");
}

/// Where the counter finishes, at the tick count `iso/self/args[0]` names.
const FINISH: &str = "(i64.ge_u (global.get $ticks) (i64.load (i32.const 520)))";

/// `wat` (a `turn-counter` variant) never finishing: it ticks on, draining
/// every 100th tick and idling on its deadline every 5000th, for ever, as
/// a server does.
fn endless(wat: &str) -> String {
    assert!(wat.contains(FINISH), "the fixture moved: {FINISH}");
    wat.replacen(FINISH, "(i32.const 0)", 1)
}

/// zaqaru's prototype rerun (R1): a guest that never finishes is checked
/// up to `until`, every run (the probe included) stopping there, held,
/// and passes when it is split invariant; one that is not is caught
/// before the target. Without `until`, the check is refused once the
/// probe has not finished in time, naming `--until`.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_that_never_finishes_is_checked_up_to_until() {
    let dir = tempfile::tempdir().unwrap();
    let wasm = artifact(
        dir.path(),
        "endless",
        &endless(&fixture("turn-counter.wat")),
    );
    let report = SplitCheck::new(&wasm)
        .seed(7)
        .until(Point::primary(7500))
        .work(40)
        .sample(8, 1)
        .timeout(Duration::from_secs(60))
        .run()
        .await
        .unwrap();
    assert!(report.passed(), "{report}");
    assert_eq!(report.horizon, Point::primary(7500));
    assert!(report.held_at_horizon, "{report}");
    assert_eq!(report.quantum, Some(1000));
    // Split across its idle return at 5000 too.
    assert!(report.points.iter().any(|p| p.at > 5000), "{report}");

    // Counting its turns from tick 3000, below the target: caught there.
    let counting = artifact(
        dir.path(),
        "counting",
        &endless(&turn_counting_counter(3000)),
    );
    let report = SplitCheck::new(&counting)
        .seed(7)
        .until(Point::primary(7500))
        .quanta([])
        .via([Via::Limits])
        .work(40)
        .sample(8, 1)
        .timeout(Duration::from_secs(60))
        .run()
        .await
        .unwrap();
    let divergence = report.divergence.clone().expect("the split diverged");
    assert_eq!(divergence.what, "global calls", "{divergence}");
    let point = divergence.point.clone().expect("named at a point");
    assert!(point.at >= 3000 && point.at < 7500, "{divergence}");

    // No horizon: refused after the probe's bounded wait, naming --until.
    let refused = SplitCheck::new(&wasm)
        .seed(7)
        .timeout(Duration::from_secs(2))
        .run()
        .await
        .unwrap_err();
    assert!(
        matches!(refused, CheckError::Unfinished { .. }),
        "{refused}"
    );
    assert!(refused.to_string().contains("--until"), "{refused}");
}

/// A counter that drains again at the start of a turn when `when` (a wat
/// condition on `$budget` and `$ticks`) holds.
fn drains_when(when: &str) -> String {
    counter_with(
        END,
        &format!("    (if {when}\n      (then (call $drain)))\n{END}"),
    )
}

/// The review's probe p5: counting its turns only past tick 5900, the
/// default horizon, in the stretch before its end. A split there is
/// compared at the hold one count before the end, with the defaults.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_changing_state_past_the_horizon_is_caught() {
    let dir = tempfile::tempdir().unwrap();
    let wasm = artifact(dir.path(), "p5", &turn_counting_counter(5901));
    let report = SplitCheck::new(wasm)
        .args(["6000"])
        .seed(7)
        .run()
        .await
        .unwrap();
    let divergence = report.divergence.clone().expect("a run diverged");
    assert_eq!(
        divergence.what, "global calls (before the end)",
        "{divergence}"
    );
    let point = divergence.point.clone().expect("named at a point");
    assert!(point.at > 5900 && point.at < 5999, "{divergence}");
}

/// The review's probe p6: an extra drain when a turn's budget is in
/// [2, 50), two stops close together. Caught with the defaults (the close
/// pairs and near counts).
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_misbehaving_on_a_short_turn_is_caught() {
    let dir = tempfile::tempdir().unwrap();
    let probe = drains_when(
        "(i32.and (i64.ge_u (local.get $budget) (i64.const 2))
                 (i64.lt_u (local.get $budget) (i64.const 50)))",
    );
    let wasm = artifact(dir.path(), "p6", &probe);
    let report = SplitCheck::new(wasm)
        .args(["6000"])
        .seed(7)
        .run()
        .await
        .unwrap();
    let divergence = report.divergence.clone().expect("a run diverged");
    assert_eq!(divergence.what, "operation", "{divergence}");
    // Narrowed to the close stops that diverge together, every one needed.
    assert!(divergence.batch.len() <= 2, "{divergence}");
}

/// The review's probe p7: an extra drain at a turn starting halfway
/// between two work counts, where the guest does no work. Caught with the
/// defaults (the near counts, and the sample).
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_misbehaving_between_work_counts_is_caught() {
    let dir = tempfile::tempdir().unwrap();
    let probe =
        drains_when("(i64.eq (i64.rem_u (global.get $ticks) (i64.const 100)) (i64.const 50))");
    let wasm = artifact(dir.path(), "p7", &probe);
    let report = SplitCheck::new(wasm)
        .args(["6000"])
        .seed(7)
        .run()
        .await
        .unwrap();
    let divergence = report.divergence.clone().expect("a run diverged");
    let point = divergence.point.clone().expect("named at a point");
    assert_eq!(point.at % 100, 50, "{divergence}");
}

/// The review's probe p9: an extra drain on a turn of budget exactly 100
/// (two adjacent work counts' stops) before tick 5000, at a length where
/// the interleaved batches never split adjacent work counts together. The
/// dense batch does, and the divergence is reported with the smallest
/// sub-batch that diverged.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_misbehaving_between_adjacent_splits_is_caught() {
    let dir = tempfile::tempdir().unwrap();
    let probe = drains_when(
        "(i32.and (i64.eq (local.get $budget) (i64.const 100))
          (i32.and (i64.gt_u (global.get $ticks) (i64.const 0))
                   (i64.lt_u (global.get $ticks) (i64.const 5000))))",
    );
    let wasm = artifact(dir.path(), "p9", &probe);
    for (near, sample) in [(8, 64), (0, 0)] {
        let report = SplitCheck::new(&wasm)
            .args(["12000"])
            .seed(7)
            .near(near)
            .sample(sample, 0)
            .run()
            .await
            .unwrap();
        let divergence = report.divergence.clone().expect("a run diverged");
        assert_eq!(divergence.what, "operation", "{divergence}");
        // Minimal: the two stops a work period apart, both needed.
        let batch: Vec<u64> = divergence.batch.iter().map(|p| p.at).collect();
        assert!(
            batch.len() == 2 && batch[1] - batch[0] == 100,
            "the smallest diverging batch: {divergence}"
        );
    }
}

/// The review's probe p11: an extra drain at a turn starting at a count
/// 37 past a work count, far from every work count and near point. The
/// default small prime quantum (97, at most a sixtieth of the horizon)
/// begins turns across the guest's period, and catches it.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_misbehaving_far_from_work_counts_is_caught() {
    let dir = tempfile::tempdir().unwrap();
    let probe =
        drains_when("(i64.eq (i64.rem_u (global.get $ticks) (i64.const 100)) (i64.const 37))");
    let wasm = artifact(dir.path(), "p11", &probe);
    let report = SplitCheck::new(wasm)
        .args(["6000"])
        .seed(7)
        .run()
        .await
        .unwrap();
    let divergence = report.divergence.clone().expect("a run diverged");
    assert_eq!(divergence.via, Via::Quantum(97), "{divergence}");
    let point = divergence.point.clone().expect("named at a boundary");
    assert_eq!(point.at % 100, 37, "{divergence}");
}
