//! What moving a 1 GiB checkpoint through a directory costs (Isotope spec
//! 16, *Checkpoints are values*): one `fw` exports it, a second restores
//! it cold. A benchmark, ignored by default; run it in release:
//! `cargo test --release -p featherweight --test checkpoint_cost --
//! --ignored --nocapture`.
use std::{
    io::Read,
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

/// One `fw` process's cost.
struct Cost {
    wall: Duration,
    /// Its largest resident set, in MiB.
    rss_mib: f64,
}

/// `fw args` in `dir`, which must succeed: what it cost.
fn timed(dir: &Path, args: &[&str]) -> Cost {
    let started = Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_fw"))
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let errors = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });
    let (ok, rss_mib) = wait(child);
    let wall = started.elapsed();
    let errors = errors.join().unwrap();
    assert!(ok, "{args:?}: {errors}");
    Cost { wall, rss_mib }
}

/// Wait for `child`: whether it exited 0, and its largest resident set.
#[cfg(unix)]
fn wait(child: Child) -> (bool, f64) {
    let pid = child.id() as libc::pid_t;
    let mut status = 0;
    // SAFETY: wait4(2) on our own child, filling the structs it is handed.
    let usage = unsafe {
        let mut usage = std::mem::zeroed::<libc::rusage>();
        assert_eq!(libc::wait4(pid, &mut status, 0, &mut usage), pid);
        usage
    };
    // Bytes on macOS, KiB elsewhere.
    let bytes = if cfg!(target_os = "macos") {
        usage.ru_maxrss as f64
    } else {
        usage.ru_maxrss as f64 * 1024.0
    };
    let ok = libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0;
    (ok, bytes / (1024.0 * 1024.0))
}

#[cfg(not(unix))]
fn wait(mut child: Child) -> (bool, f64) {
    (child.wait().unwrap().success(), f64::NAN)
}

/// A turn-driven guest whose first turn grows its memory to 1 GiB, writes
/// every page (each distinct), and checkpoints its own instance; its
/// second turn (the one a restore runs) finishes.
const GIB_SAVER: &str = r#"(module
  (import "structfs" "write" (func $write (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2 16384)
  (global $n (export "n") (mut i32) (i32.const 0))
  (data (i32.const 1024) "{\22turn\22:{\22unit\22:\22turns\22},\22memory\22:{\22max\22:1073741824}}")
  (data (i32.const 1320) "services/manage/instances/self/checkpoints")
  (data (i32.const 1370) "{}")
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1024))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 53))
    (i32.const 0))
  (func (export "block_alloc") (param $len i32) (result i32) (i32.const 512))
  (func (export "turn") (param $budget i64) (result i32)
    (local $page i32)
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

/// One `fw` runs [`GIB_SAVER`] and exports its 1 GiB checkpoint to a
/// directory (16,383 page files, made durable); a second restores it from
/// that directory alone (reading and verifying every page) and runs it to
/// its end. The same run without the export first, so the export's own
/// cost is the difference. Prints each process's wall time and largest
/// resident set.
#[test]
#[ignore = "a benchmark: writes 1 GiB of page files; run by hand in release"]
fn a_one_gib_checkpoint_exported_and_restored_cold() {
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
    let quota = ["--checkpoint-quota", "3G"];
    let mut args = vec!["run", "gib.json", "--checkpoints", "saved"];
    args.extend_from_slice(&quota);
    let exported = timed(dir.path(), &args);
    let pages = std::fs::read_dir(dir.path().join("saved/pages"))
        .unwrap()
        .count();
    // Every page but page 1 (all zero, so never stored) is its own file.
    assert_eq!(pages, 16_383);
    let mut args = vec!["restore", "saved", "0"];
    args.extend_from_slice(&quota);
    let restored = timed(dir.path(), &args);
    let show = |what: &str, cost: &Cost| {
        println!(
            "{what}: {:.2} s, max RSS {:.0} MiB",
            cost.wall.as_secs_f64(),
            cost.rss_mib
        )
    };
    show("fw run: grow, fill, capture, export", &exported);
    show(
        "fw restore: import, verify, restore, run to the end",
        &restored,
    );
}

/// [`GIB_SAVER`]'s checkpoint exported and imported in this process, each
/// timed alone: `featherweight::checkpoints::export` to a fresh directory,
/// `import` into a fresh management store, and that store's export back
/// into the directory (every item there already).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a benchmark: writes 1 GiB of page files; run by hand in release"]
async fn a_one_gib_export_and_import_in_process() {
    use featherweight::checkpoints;
    use structfs_core_store::{DetachedReader, DetachedWriter, Path, Record};
    let work = tempfile::tempdir().unwrap();
    std::fs::write(
        work.path().join("gib.wasm"),
        wat::parse_str(GIB_SAVER).unwrap(),
    )
    .unwrap();
    let def = featherweight_runtime::AssemblyDef::from_str(
        r#"{"assembly":"gib","blocks":{"c":"gib.wasm"},"public":"c",
            "imports":{"manage":"the management store"},
            "wiring":["c:/services/manage -> $manage"]}"#,
    )
    .unwrap();
    let runtime = featherweight_runtime::Runtime::new(featherweight_runtime::RuntimeConfig::new(
        tokio::runtime::Handle::current(),
    ));
    let store = || {
        runtime
            .management_store(work.path())
            .with_archive_quota(3 << 30)
    };
    let mgmt = store();
    let host = mgmt.host_store();
    let mut mgmt = mgmt.with_imports([("manage".to_string(), host)].into());
    mgmt.write_detached(
        &Path::parse("instances").unwrap(),
        Record::parsed(def.to_value()),
    )
    .await
    .unwrap();
    let taken = Path::parse("checkpoints/0/blocks").unwrap();
    let started = Instant::now();
    while mgmt.read_detached(&taken).await.unwrap().is_none() {
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "no checkpoint"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    println!(
        "grow, fill, capture: {:.2} s",
        started.elapsed().as_secs_f64()
    );
    let dir = work.path().join("saved");
    let held = checkpoints::DirLock::take(&dir).unwrap();
    let started = Instant::now();
    let exported = checkpoints::export(&mut mgmt, &dir, &held).await.unwrap();
    println!("export: {:.2} s", started.elapsed().as_secs_f64());
    assert_eq!(exported.written, [0]);
    let mut fresh = store();
    let started = Instant::now();
    checkpoints::import(&mut fresh, &dir, 0, true)
        .await
        .unwrap();
    println!("import: {:.2} s", started.elapsed().as_secs_f64());
    // As `fw restore saved 0 --checkpoints saved` ends.
    let started = Instant::now();
    checkpoints::export(&mut fresh, &dir, &held).await.unwrap();
    println!(
        "the import's export into its own directory (every item there): {:.2} s",
        started.elapsed().as_secs_f64()
    );
}
