//! The checkpoint half of spec 16's cross-host fixtures (test 23, stage 2:
//! checkpoints as values that round-trip between hosts). A seeded
//! `turn-counter` is checkpointed idle here, and the checkpoint is exported
//! with its pages and blobs (`checkpoint-recorded.json`); the browser host
//! (featherweight/host/browser, `test/checkpoints.test.ts`) imports and
//! restores it, and its own export of the same run
//! (`checkpoint-js.json`, written by its `test/record-fixture.ts`) restores
//! here. Both answer the counter's `count` and `hash` as the original
//! would. A second pair holds network state: `turn-net` checkpointed
//! holding a listener and a connection on its own `MemoryNetwork` (its
//! `providers`, `checkpoint-net-recorded.json` and the browser's
//! `checkpoint-net-js.json`, byte-identical), each restored running on the
//! other host and reconciled as the original's fork was.
//!
//! The browser host compiles no text format, so the guests its checkpoint
//! tests run are published here as binaries too: the counter's
//! `written_pages` variants, a guest whose restore must zero its data
//! segment, and one that writes through a host mount and a sink.
//!
//! Regenerate, after changing the counter or the checkpoint format:
//!
//!   cargo test -p featherweight-runtime --test checkpoints_cross_host -- --ignored regenerate_checkpoint_fixtures
//!
//! then `node test/record-fixture.ts` in the browser host. Both fixture
//! directories must stay byte-identical (`the_cross_host_fixtures_are_mirrored`).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use featherweight_runtime::{
    Determinism, ManagementStore, Runtime, RuntimeConfig, ScriptedStdio, Stdio,
};
use structfs_core_store::{
    Codec, DetachedReader, DetachedWriter, Format, Path, PathComponent, Record, Reference, Value,
};

fn fixtures_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn browser_fixtures_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../host/browser/test/fixtures")
}

/// Write a regenerated fixture into both fixture directories.
fn publish(name: &str, contents: &[u8]) {
    for dir in [fixtures_dir(), browser_fixtures_dir()] {
        std::fs::write(dir.join(name), contents).unwrap();
    }
}

fn counter_wat() -> String {
    std::fs::read_to_string(fixtures_dir().join("turn-counter.wat")).unwrap()
}

/// `turn-counter-nohint`: the counter without its `written_pages` export.
fn counter_nohint() -> String {
    let wat = counter_wat();
    let export = "(func (export \"written_pages\") (result i32)";
    assert!(wat.contains(export));
    wat.replace(export, "(func $written_pages (result i32)")
}

/// The counter, but its hint never reports page 2 (which every tick
/// writes): an under-reporting hint verification catches (spec 16 test 8).
/// The counter always reports page 0 and page 6, its observation arena.
fn counter_underreporting() -> String {
    let wat = counter_wat();
    let report = "(i32.or (i32.load8_u (i32.const 2700)) (i32.const 65))";
    assert!(wat.contains(report));
    wat.replace(report, &format!("(i32.and {report} (i32.const 0xfb))"))
}

/// A guest whose data segment fills page 1, which its first turn zeroes,
/// growing its memory to 4 pages and writing page 3; it then stops (spec
/// 16 test 7). As featherweight-runtime's `tests/checkpoints.rs` has it.
const ZEROER: &str = r#"(module
  (memory (export "memory") 3)
  (global $n (export "n") (mut i32) (i32.const 0))
  (data (i32.const 65536) "\01\02\03")
  (data (i32.const 1024) "{\22turn\22:{\22unit\22:\22steps\22}}")
  (func (export "block_alloc") (param i32) (result i32) (i32.const 131072))
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1024))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 25))
    (i32.const 0))
  (func (export "turn") (param i64) (result i32)
    (if (i32.eqz (global.get $n)) (then
      (memory.fill (i32.const 65536) (i32.const 0) (i32.const 65536))
      (drop (memory.grow (i32.const 1)))
      (i32.store (i32.const 200000) (i32.const 7))
      (global.set $n (i32.const 1))
      (return (i32.const 3))))
    (i32.const 1)))
"#;

/// A guest whose first turn writes `1` to `services/out/x` (a plain host
/// mount: an effect) and `"hi"` to `services/sink/log` (a sink), then
/// idles with no wake set (spec 16 test 22).
const EFFECTS: &str = r#"(module
  (import "structfs" "write" (func $write (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (global $n (export "n") (mut i32) (i32.const 0))
  (global $bump (export "bump") (mut i32) (i32.const 65536))
  (data (i32.const 1024) "{\22turn\22:{\22unit\22:\22steps\22}}")
  (data (i32.const 1100) "services/out/x")
  (data (i32.const 1120) "1")
  (data (i32.const 1130) "services/sink/log")
  (data (i32.const 1150) "\22hi\22")
  (func (export "block_alloc") (param $len i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (i32.add (local.get $len) (i32.const 8))))
    (local.get $p))
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1024))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 25))
    (i32.const 0))
  (func $wr (param $p i32) (param $l i32) (param $d i32) (param $dl i32)
    (global.set $bump (i32.const 65536))
    (drop (call $write (local.get $p) (local.get $l) (local.get $d) (local.get $dl) (i32.const 24))))
  (func (export "turn") (param i64) (result i32)
    (if (i32.eqz (global.get $n)) (then
      (call $wr (i32.const 1100) (i32.const 14) (i32.const 1120) (i32.const 1))
      (call $wr (i32.const 1130) (i32.const 17) (i32.const 1150) (i32.const 4))
      (global.set $n (i32.const 1))))
    (i32.const 1)))
"#;

/// One operation of a scripted turn: a write of JSON text, or a read.
enum Op<'a> {
    Write(&'a str, &'a str),
    Read(&'a str),
}

/// A scripted turn-driven guest: turn `i` makes `turns[i].0`'s operations
/// in order and returns `turns[i].1`; past the script every turn returns
/// `after`, doing nothing. Its turn count `n` and allocation pointer are
/// exported mutable globals, so it is checkpointable.
fn scripted(turns: &[(&[Op], i32)], after: i32) -> String {
    let mut data = String::new();
    let mut next = 1024usize;
    let mut place = |text: &str| {
        let offset = next;
        let escaped = text.replace('\\', "\\5c").replace('"', "\\22");
        data.push_str(&format!("  (data (i32.const {offset}) \"{escaped}\")\n"));
        next += text.len() + 1;
        (offset, text.len())
    };
    let (mp, ml) = place(r#"{"turn":{"unit":"steps"}}"#);
    let mut code = String::new();
    for (n, (ops, result)) in turns.iter().enumerate() {
        code.push_str(&format!(
            "    (if (i32.eq (global.get $n) (i32.const {n})) (then\n"
        ));
        for op in *ops {
            match op {
                Op::Write(path, json) => {
                    let (p, l) = place(path);
                    let (d, dl) = place(json);
                    code.push_str(&format!(
                        "      (call $wr (i32.const {p}) (i32.const {l}) (i32.const {d}) (i32.const {dl}))\n"
                    ));
                }
                Op::Read(path) => {
                    let (p, l) = place(path);
                    code.push_str(&format!(
                        "      (call $rd (i32.const {p}) (i32.const {l}))\n"
                    ));
                }
            }
        }
        code.push_str(&format!(
            "      (global.set $n (i32.const {}))\n      (return (i32.const {result}))))\n",
            n + 1
        ));
    }
    format!(
        r#"(module
  (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
  (import "structfs" "write" (func $write (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (global $n (export "n") (mut i32) (i32.const 0))
  (global $bump (export "bump") (mut i32) (i32.const 65536))
{data}
  (func (export "block_alloc") (param $len i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (i32.add (local.get $len) (i32.const 8))))
    (local.get $p))
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const {mp}))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const {ml}))
    (i32.const 0))
  (func $wr (param $p i32) (param $l i32) (param $d i32) (param $dl i32)
    (global.set $bump (i32.const 65536))
    (drop (call $write (local.get $p) (local.get $l) (local.get $d) (local.get $dl) (i32.const 24))))
  (func $rd (param $p i32) (param $l i32)
    (global.set $bump (i32.const 65536))
    (drop (call $read (local.get $p) (local.get $l) (i32.const 16))))
  (func (export "turn") (param i64) (result i32)
{code}    (i32.const {after})))
"#
    )
}

const PENDING: &str = "iso/server/requests/pending";

/// `turn-timers`: arms a 300 ms timer and returns idle; the next turn (a
/// step, in the browser's tests) drains the mailbox and arms a 5 s timer;
/// every later scripted turn drains the mailbox (spec 16, *Time stands
/// still while held*).
fn timers() -> String {
    let drain: &[Op] = &[Op::Read(PENDING)];
    scripted(
        &[
            (&[Op::Write("iso/timers", r#"{"ms":300,"tag":"t"}"#)], 1),
            (
                &[
                    Op::Read(PENDING),
                    Op::Write("iso/timers", r#"{"ms":5000,"tag":"late"}"#),
                ],
                1,
            ),
            (drain, 1),
            (drain, 1),
            (drain, 1),
            (drain, 1),
        ],
        1,
    )
}

/// `turn-trapper`: idle, but a turn of budget 7 traps.
const TRAPPER: &str = r#"(module
  (memory (export "memory") 1)
  (data (i32.const 1024) "{\22turn\22:{\22unit\22:\22steps\22}}")
  (func (export "block_alloc") (param i32) (result i32) (i32.const 4096))
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1024))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 25))
    (i32.const 0))
  (func (export "turn") (param $budget i64) (result i32)
    (if (i64.eq (local.get $budget) (i64.const 7)) (then unreachable))
    (i32.const 1)))
"#;

/// `turn-declared`: idle, and its manifest declares 2 GiB of linear memory
/// at most (the browser's default archive quota grows to 4 × that).
fn declared() -> String {
    let manifest = r#"{"turn":{"unit":"steps"},"memory":{"max":2147483648}}"#;
    format!(
        r#"(module
  (memory (export "memory") 1)
  (data (i32.const 1024) "{}")
  (func (export "block_alloc") (param i32) (result i32) (i32.const 4096))
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1024))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const {}))
    (i32.const 0))
  (func (export "turn") (param i64) (result i32) (i32.const 1)))
"#,
        manifest.replace('"', "\\22"),
        manifest.len()
    )
}

/// `turn-nan`: idle, with an exported mutable f64 global holding a NaN
/// whose payload is not the canonical one.
const NAN: &str = r#"(module
  (memory (export "memory") 1)
  (global (export "f") (mut f64) (f64.const nan:0x4000000000001))
  (data (i32.const 1024) "{\22turn\22:{\22unit\22:\22steps\22}}")
  (func (export "block_alloc") (param i32) (result i32) (i32.const 4096))
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1024))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 25))
    (i32.const 0))
  (func (export "turn") (param i64) (result i32) (i32.const 1)))
"#;

/// `turn-effects-stop`: writes through a host mount and stops; every later
/// turn runs on (spec 16, *Restoring*: a fork's unaccepted effects hold it
/// whatever other holds are released).
fn effects_stop() -> String {
    scripted(&[(&[Op::Write("services/out/x", "1")], 3)], 0)
}

/// `turn-selfmanage`: wired its own management store at
/// `services/manage`, its second turn takes the management hold, a
/// checkpoint and a step from inside, reading each back pending, and
/// tries another instance's hold; then it runs on.
fn selfmanage() -> String {
    let block = PathComponent::encode("held/c").to_string();
    let step = format!("services/manage/instances/self/blocks/{block}/step");
    let turn = format!("services/manage/instances/self/blocks/{block}/turn/step");
    let ops = [
        Op::Write("services/manage/instances/self/paused", "true"),
        Op::Read("services/manage/instances/self/paused"),
        Op::Write("services/manage/instances/self/checkpoints", "{}"),
        Op::Read("services/manage/checkpoints/0"),
        Op::Write(&step, r#"{"budget":1}"#),
        Op::Read(&turn),
        Op::Write("services/manage/instances/outstanding/99/paused", "true"),
    ];
    // Not in its first turn: a Block whose first turn has not returned
    // cannot be stepped.
    scripted(&[(&[], 0), (&ops, 0)], 0)
}

/// `turn-net`: wired the network at `services/net`, its first turn listens
/// on port 80 and connects to it, and stops; every later turn idles with
/// no wake set (spec 16 test 16, and the network checkpoint both hosts
/// export).
fn net() -> String {
    scripted(
        &[(
            &[
                Op::Write("services/net/tcp/listen", r#"{"port":80}"#),
                Op::Write("services/net/tcp/connect", r#"{"to":"127.0.0.1:80"}"#),
            ],
            3,
        )],
        1,
    )
}

/// `turn-net-later`: `turn-net` one turn later — its first turn does
/// nothing (so a checkpoint can come before its handles), its second
/// listens on port 80, connects to it and stops. A restore's `until`
/// replays that second turn, and its network reconciles what the prefix
/// opened (the browser host's `test/until.test.ts`).
fn net_later() -> String {
    scripted(
        &[
            (&[], 0),
            (
                &[
                    Op::Write("services/net/tcp/listen", r#"{"port":80}"#),
                    Op::Write("services/net/tcp/connect", r#"{"to":"127.0.0.1:80"}"#),
                ],
                3,
            ),
        ],
        1,
    )
}

/// `turn-sleeper`: its first turn waits on its console alone (a wake set
/// with no deadline) and idles; the turn it wakes in finishes. An idle
/// instance driven on the page's thread wakes on the console's own nudge.
fn sleeper() -> String {
    let wake = r#"{"watches":[{"path":"iso/console/ready","tag":"tty"}]}"#;
    scripted(&[(&[Op::Write("iso/turn/wake", wake)], 1)], 2)
}

/// `turn-sleeper-twice`: as `turn-sleeper`, but the turn its console wakes
/// it in reads what was typed and idles on the console again; the next
/// wake finishes. Its second wake comes only if the console nudges again.
fn sleeper_twice() -> String {
    let wake = r#"{"watches":[{"path":"iso/console/ready","tag":"tty"}]}"#;
    scripted(
        &[
            (&[Op::Write("iso/turn/wake", wake)], 1),
            (&[Op::Read("iso/console/rx/64")], 1),
        ],
        2,
    )
}

/// `turn-after-sleeper`: its wake set is `iso/time/after/100` alone; it
/// idles three times, and finishes in the turn after the third wake. A
/// viewer pulling faster than every 100 ms must not keep it idle (native
/// review B1: an idle wait an observation breaks is resumed).
fn after_sleeper() -> String {
    let wake = r#"{"watches":[{"path":"iso/time/after/100","tag":"t"}]}"#;
    scripted(
        &[(&[Op::Write("iso/turn/wake", wake)], 1), (&[], 1), (&[], 1)],
        2,
    )
}

/// `turn-counter-grower`: every ordinary turn first grows its memory by
/// nothing, trapping if the grow is refused: an observation's pin left
/// set would fail its next turn.
fn counter_grower() -> String {
    let wat = counter_wat();
    let at = "    ;; Every other turn writes its state in page 0.\n";
    assert!(wat.contains(at));
    wat.replace(
        at,
        &format!("{at}    (if (i32.lt_s (memory.grow (i32.const 0)) (i32.const 0)) (then unreachable))\n"),
    )
}

/// `turn-counter-netprobe`: its `probe` reads `services/net/policy`, a
/// network path of class `input`, where the counter reads its peer's
/// `count`.
fn counter_netprobe() -> String {
    let wat = counter_wat();
    let peer = r#"(data (i32.const 1840) "services/peer/count")"#;
    assert!(wat.contains(peer));
    wat.replace(peer, r#"(data (i32.const 1840) "services/net/policy")"#)
}

/// `turn-counter-strayret`: its `probe`'s read of `iso/random/int` and its
/// write to `iso/console/tx` put their ret records outside the arena (at
/// 4096 and 4104, in page 0).
fn counter_strayret() -> String {
    let wat = counter_wat();
    let read = "(i32.const 1096) (i32.const 14) (i32.const 393248)";
    let write = "(i32.const 393240)";
    assert_eq!(wat.matches(read).count(), 1);
    assert_eq!(wat.matches(write).count(), 1);
    wat.replace(read, "(i32.const 1096) (i32.const 14) (i32.const 4096)")
        .replace(write, "(i32.const 4104)")
}

/// `turn-observe-one`: stops in its first ordinary turn; each observation
/// turn takes one Request (`iso/server/observe`, through its arena, page
/// 1) and answers none, so a batch of several spans several turns.
fn observe_one() -> String {
    let manifest = r#"{"turn":{"unit":"steps"},"observation_arena":{"first":1,"pages":1}}"#;
    format!(
        r#"(module
  (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (global $bump (export "bump") (mut i32) (i32.const 65544))
  (data (i32.const 1024) "{}")
  (data (i32.const 1200) "iso/server/observe")
  (func (export "block_alloc") (param $len i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (i32.add (local.get $len) (i32.const 8))))
    (local.get $p))
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1024))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const {}))
    (i32.const 0))
  (func (export "turn") (param $budget i64) (result i32)
    (if (i64.eqz (local.get $budget)) (then
      (global.set $bump (i32.const 65544))
      (drop (call $read (i32.const 1200) (i32.const 18) (i32.const 65536)))
      (return (i32.const 1))))
    (i32.const 3)))
"#,
        manifest.replace('"', "\\22"),
        manifest.len()
    )
}

/// `turn-net-waiter`: its first turn listens on port 80 and waits on
/// `tcp/ready/wait` alone, and idles; the turn a connection wakes it in
/// finishes. An instance's routed wake watch posts its firing and wakes it.
fn net_waiter() -> String {
    let wake = r#"{"watches":[{"path":"services/net/tcp/ready/wait","tag":"net"}]}"#;
    scripted(
        &[(
            &[
                Op::Write("services/net/tcp/listen", r#"{"port":80}"#),
                Op::Write("iso/turn/wake", wake),
            ],
            1,
        )],
        2,
    )
}

// === Observation's variants (as featherweight-runtime's tests/checkpoints.rs
// derives them) ===

/// What the counter's `written_pages` reports: its bitmap, page 0 and page
/// 6 (its observation arena).
const REPORT: &str = "(i32.or (i32.load8_u (i32.const 2700)) (i32.const 65))";

/// `turn-counter-badhint`: its hint never reports page 6, the arena its
/// observation turns write (spec 16, *The fixture guest*).
fn counter_badhint() -> String {
    let wat = counter_wat();
    assert!(wat.contains(REPORT));
    wat.replace(REPORT, &format!("(i32.and {REPORT} (i32.const 0xbf))"))
}

/// The locals line of the counter's observation turn, where its variants
/// change it.
const OBSERVE_LOCALS: &str =
    "(func $observe (result i32)\n    (local $p i32) (local $end i32) (local $path i32) (local $pn i32) (local $tok i32)";

/// `turn-counter-leaky`: its observation turns also write page 7, outside
/// the arena.
fn counter_leaky() -> String {
    let wat = counter_wat();
    assert!(wat.contains(OBSERVE_LOCALS));
    wat.replace(
        OBSERVE_LOCALS,
        &format!("{OBSERVE_LOCALS}\n    (i32.store8 (i32.const 458800) (i32.const 1))"),
    )
}

/// `turn-counter-heapalloc`: its `block_alloc` stays the ordinary one in
/// observation turns.
fn counter_heapalloc() -> String {
    let wat = counter_wat();
    let arena = "    (if (global.get $arena)\n      (then";
    assert!(wat.contains(arena));
    wat.replace(arena, "    (if (i32.const 0)\n      (then")
}

/// The counter's last answer, for anything else it is asked.
const OBSERVED_ELSE: &str = "    (drop (call $write (local.get $tok) (local.get $tn) (i32.const 1392) (i32.const 31)\n      (i32.const 393232))))";

/// `turn-counter-arena-writer`: a two-page arena (pages 6 and 7) whose
/// observation turns, once they have answered, write a byte of page 7 —
/// which neither its hint nor the host's deliveries name, so only the
/// arena restore puts it back — and which answers `leak` with that byte as
/// the turn found it.
fn counter_arena_writer() -> String {
    let wat = counter_wat();
    let arena = r#"\22observation_arena\22:{\22first\22:6,\22pages\22:1}"#;
    let end = "        (br $scan)))\n    (i32.const 2))";
    assert!(wat.contains(arena) && wat.contains(OBSERVED_ELSE));
    assert_eq!(wat.matches(end).count(), 1);
    wat.replace(arena, &arena.replace("pages\\22:1", "pages\\22:2"))
        .replace(
            end,
            "        (br $scan)))\n    (i32.store8 (i32.const 458800) (i32.const 1))\n    \
             (i32.const 2))",
        )
        .replace(
            OBSERVED_ELSE,
            &format!(
                "    (if (i32.eq (local.get $c) (i32.const 108)) (then
      (call $obs_send (local.get $tok) (local.get $tn)
        (call $obs_num (i64.load8_u (i32.const 458800)) (call $obs_begin)))
      (return)))
{OBSERVED_ELSE}"
            ),
        )
}

/// `turn-counter-reporting`: also answers `report` in its observation
/// turns: the byte its `written_pages` last reported at 2704.
fn counter_reporting() -> String {
    let wat = counter_wat();
    assert!(wat.contains(OBSERVED_ELSE));
    wat.replace(
        OBSERVED_ELSE,
        &format!(
            "    (if (i32.eq (local.get $c) (i32.const 114)) (then
      (call $obs_send (local.get $tok) (local.get $tn)
        (call $obs_num (i64.load8_u (i32.const 2704)) (call $obs_begin)))
      (return)))
{OBSERVED_ELSE}"
        ),
    )
}

/// `turn-counter-stamper`: its observation turns move `turn_stamp` (a
/// global put back after the turn).
fn counter_stamper() -> String {
    let wat = counter_wat();
    assert!(wat.contains(OBSERVE_LOCALS));
    wat.replace(
        OBSERVE_LOCALS,
        &format!("{OBSERVE_LOCALS}\n    (global.set $ticks (i64.const 999999))"),
    )
}

/// `turn-selfobserve`: wired its own management store at
/// `services/manage`, its second turn reads its own `observe/count`
/// (refused at once: observation is the management side's), and it
/// finishes.
fn selfobserve() -> String {
    let block = PathComponent::encode("held/c").to_string();
    let observe = format!("services/manage/instances/self/blocks/{block}/observe/count");
    scripted(&[(&[], 0), (&[Op::Read(&observe)], 2)], 2)
}

/// The guests the browser host's checkpoint tests run, by fixture name.
fn guests() -> Vec<(&'static str, String)> {
    vec![
        ("turn-counter-badhint.wasm", counter_badhint()),
        ("turn-counter-leaky.wasm", counter_leaky()),
        ("turn-counter-heapalloc.wasm", counter_heapalloc()),
        ("turn-counter-arena-writer.wasm", counter_arena_writer()),
        ("turn-counter-reporting.wasm", counter_reporting()),
        ("turn-counter-stamper.wasm", counter_stamper()),
        ("turn-selfobserve.wasm", selfobserve()),
        ("turn-counter-grower.wasm", counter_grower()),
        ("turn-counter-netprobe.wasm", counter_netprobe()),
        ("turn-counter-strayret.wasm", counter_strayret()),
        ("turn-observe-one.wasm", observe_one()),
        ("turn-after-sleeper.wasm", after_sleeper()),
        ("turn-sleeper-twice.wasm", sleeper_twice()),
        ("turn-net.wasm", net()),
        ("turn-net-later.wasm", net_later()),
        ("turn-sleeper.wasm", sleeper()),
        ("turn-net-waiter.wasm", net_waiter()),
        ("turn-counter-nohint.wasm", counter_nohint()),
        ("turn-counter-underreporting.wasm", counter_underreporting()),
        ("turn-zeroer.wasm", ZEROER.to_string()),
        ("turn-effects.wasm", EFFECTS.to_string()),
        ("turn-timers.wasm", timers()),
        ("turn-trapper.wasm", TRAPPER.to_string()),
        ("turn-effects-stop.wasm", effects_stop()),
        ("turn-selfmanage.wasm", selfmanage()),
        ("turn-declared.wasm", declared()),
        ("turn-nan.wasm", NAN.to_string()),
    ]
}

/// A turn-driven module with `body` added, for the checkpointability
/// cases (as featherweight-runtime's `core_wasm/checkpointable.rs` tests
/// its rules).
fn case(body: &str, memory: &str) -> String {
    format!(
        r#"(module
  (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
  {memory}
  (data (i32.const 1024) "{{\22turn\22:{{\22unit\22:\22steps\22}}}}")
  (func (export "block_alloc") (param i32) (result i32) (i32.const 4096))
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1024))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 25))
    (i32.const 0))
  (func (export "turn") (param i64) (result i32) (i32.const 1))
  {body})"#
    )
}

const MEMORY: &str = r#"(memory (export "memory") 1)"#;

/// Every operator family the browser's decoder must step over, then a
/// `data.drop`: a decoder that misreads an immediate loses its place and
/// misses the drop.
const DECODED: &str = r#"(data $d "x")
  (type $t (func (param i32) (result i32)))
  (table 2 funcref)
  (func $id (type $t) (local.get 0))
  (elem (i32.const 0) $id)
  (func (param $x i32) (result i32) (local $v v128) (local $l i64)
    (block $b
      (loop $l1
        (br_table $l1 $b $b (i32.const 2))))
    (local.set $v (v128.const i32x4 1 2 3 4))
    (local.set $v (i8x16.shuffle 0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 (local.get $v) (local.get $v)))
    (drop (i32x4.extract_lane 2 (local.get $v)))
    (local.set $v (v128.load32_lane offset=8 1 (i32.const 0) (local.get $v)))
    (v128.store offset=16 (i32.const 0) (local.get $v))
    (local.set $l (i64.const -9223372036854775808))
    (drop (f64.const 1.5))
    (drop (f32.const 2.5))
    (memory.copy (i32.const 0) (i32.const 8) (i32.const 4))
    (memory.fill (i32.const 0) (i32.const 0) (i32.const 4))
    (memory.init $d (i32.const 0) (i32.const 0) (i32.const 1))
    (drop (table.get 0 (i32.const 0)))
    (drop (table.size 0))
    (drop (select (result i32) (i32.const 1) (i32.const 2) (i32.const 0)))
    (drop (call_indirect (type $t) (i32.const 5) (i32.const 0)))
    (drop (i32.load8_u offset=65535 (i32.const 0)))
    (drop (i32.trunc_sat_f32_s (f32.const 1)))
    (drop (ref.is_null (ref.func $id)))
    (data.drop $d)
    (local.get $x))"#;

/// The checkpointability cases: name, body, memory, and the reason both
/// hosts give (`None`: checkpointable).
fn cases() -> Vec<(&'static str, String, Option<&'static str>)> {
    let table_change = "it has an instruction that changes a table (table.set, table.grow, \
                        table.fill, table.copy, table.init or elem.drop)";
    let rows: Vec<(&str, &str, &str, Option<&str>)> = vec![
        (
            "plain",
            r#"(global (export "turn_stamp") (mut i64) (i64.const 0)) (global i32 (i32.const 3))
               (table 1 funcref) (func $f) (elem (i32.const 0) $f)
               (func $start (call $f)) (start $start)"#,
            MEMORY,
            None,
        ),
        (
            "hidden-global",
            "(global $g (mut i32) (i32.const 0))",
            MEMORY,
            Some(
                "its mutable global 0 is not exported, and a host reads only exported globals \
                 (a Rust guest adds -C link-arg=--export=__stack_pointer)",
            ),
        ),
        (
            "reference-global",
            r#"(global $r (export "r") (mut funcref) (ref.null func))"#,
            MEMORY,
            Some("its mutable global 0 holds a reference, which a checkpoint cannot capture"),
        ),
        (
            "table-set",
            "(table 1 funcref) (func (table.set 0 (i32.const 0) (ref.null func)))",
            MEMORY,
            Some(table_change),
        ),
        (
            "table-grow",
            "(table 1 funcref) (func (drop (table.grow 0 (ref.null func) (i32.const 1))))",
            MEMORY,
            Some(table_change),
        ),
        (
            "table-fill",
            "(table 1 funcref) (func (table.fill 0 (i32.const 0) (ref.null func) (i32.const 1)))",
            MEMORY,
            Some(table_change),
        ),
        (
            "table-copy",
            "(table 2 funcref) (func (table.copy (i32.const 0) (i32.const 1) (i32.const 1)))",
            MEMORY,
            Some(table_change),
        ),
        (
            "table-init",
            "(table 1 funcref) (func $f) (elem $e func $f) (func (table.init $e (i32.const 0) (i32.const 0) (i32.const 1)))",
            MEMORY,
            Some(table_change),
        ),
        (
            "elem-drop",
            "(func $f) (elem $e func $f) (func (elem.drop $e))",
            MEMORY,
            Some(table_change),
        ),
        (
            "data-drop",
            r#"(data $d "x") (func (data.drop $d))"#,
            MEMORY,
            Some("it has a data.drop, whose dropped-segment state cannot be read"),
        ),
        (
            "decoded",
            DECODED,
            MEMORY,
            Some("it has a data.drop, whose dropped-segment state cannot be read"),
        ),
        (
            "exported-table",
            r#"(table (export "t") 1 funcref)"#,
            MEMORY,
            Some("it exports a table ('t'), whose contents are not captured"),
        ),
        (
            "start-import",
            "(func $s (drop (call $read (i32.const 0) (i32.const 0) (i32.const 0)))) (start $s)",
            MEMORY,
            Some("its start function calls an import, which a restore would call again"),
        ),
        (
            "start-reaches-import",
            "(func $i (drop (call $read (i32.const 0) (i32.const 0) (i32.const 0)))) (func $s (call $i)) (start $s)",
            MEMORY,
            Some("its start function calls an import, which a restore would call again"),
        ),
        (
            "start-indirect",
            "(type $v (func)) (table 1 funcref) (func $f) (elem (i32.const 0) $f) \
             (func $s (call_indirect (type $v) (i32.const 0))) (start $s)",
            MEMORY,
            Some(
                "its start function makes an indirect call, which may reach an import a restore \
                 would call again",
            ),
        ),
        (
            "decoded-typed-blocks",
            r#"(data $d "x") (type $b (func (param i32) (result i32)))
               (func (param $x i32) (result i32)
                 (i32.const 1)
                 (block (type $b) (i32.add (i32.const 2)))
                 (if (result i32) (local.get $x)
                   (then (i32.const 3))
                   (else (i32.const 4)))
                 (drop)
                 (data.drop $d))"#,
            MEMORY,
            Some("it has a data.drop, whose dropped-segment state cannot be read"),
        ),
        (
            "decoded-try-table",
            r#"(data $d "x") (tag $e (param i32))
               (func
                 (block $h (result i32)
                   (try_table (result i32) (catch $e $h)
                     (throw $e (i32.const 1))))
                 (drop)
                 (block $all
                   (try_table (catch_all $all) (nop)))
                 (data.drop $d))"#,
            MEMORY,
            Some("it has a data.drop, whose dropped-segment state cannot be read"),
        ),
        (
            "decoded-atomics",
            r#"(data $d "x")
               (func
                 (drop (i32.atomic.load offset=4 (i32.const 0)))
                 (i64.atomic.store (i32.const 8) (i64.const 1))
                 (drop (i32.atomic.rmw.add (i32.const 0) (i32.const 1)))
                 (drop (i32.atomic.rmw.cmpxchg (i32.const 0) (i32.const 1) (i32.const 2)))
                 (atomic.fence)
                 (data.drop $d))"#,
            r#"(memory (export "memory") 1 1 shared)"#,
            Some("it has a data.drop, whose dropped-segment state cannot be read"),
        ),
        (
            "decoded-memory-index",
            r#"(memory $m1 1)
               (data $d "x")
               (func
                 (drop (i32.load $m1 offset=4 (i32.const 0)))
                 (i32.store $m1 (i32.const 0) (i32.const 1))
                 (data.drop $d))"#,
            r#"(memory $m0 (export "memory") 1)"#,
            Some("it has a data.drop, whose dropped-segment state cannot be read"),
        ),
        (
            "start-return-call",
            "(func $i (drop (call $read (i32.const 0) (i32.const 0) (i32.const 0)))) \
             (func $s (return_call $i)) (start $s)",
            MEMORY,
            Some("its start function calls an import, which a restore would call again"),
        ),
        (
            "start-call-ref",
            "(type $v (func)) (func $f (type $v)) (elem declare func $f) \
             (func $s (call_ref $v (ref.func $f))) (start $s)",
            MEMORY,
            Some(
                "its start function makes an indirect call, which may reach an import a restore \
                 would call again",
            ),
        ),
        (
            "unexported-memory",
            "",
            "(memory 1)",
            Some("it does not have exactly one memory, exported as `memory`"),
        ),
    ];
    rows.into_iter()
        .map(|(name, body, memory, reason)| (name, case(body, memory), reason))
        .collect()
}

/// The cases as both hosts read them: `{name: {wasm, reason}}` (`reason`
/// null when checkpointable).
fn cases_value() -> Value {
    Value::Map(
        cases()
            .into_iter()
            .map(|(name, wat, reason)| {
                (
                    name.to_string(),
                    Value::Map(BTreeMap::from([
                        (
                            "wasm".to_string(),
                            Value::Bytes(wat::parse_str(&wat).unwrap()),
                        ),
                        (
                            "reason".to_string(),
                            reason.map_or(Value::Null, Value::from),
                        ),
                    ])),
                )
            })
            .collect(),
    )
}

/// The run both hosts checkpoint: seed 7, block `held/c`, counting toward
/// 100000 with a 600 s deadline, captured idle at tick 5000 (its console
/// watch never fires: nobody types into it).
const SEED: u64 = 7;
const DEFINITION: &str = r#"{"assembly": "held",
  "blocks": {"c": {"artifact": "counter.wasm", "args": ["100000", "600000"]}},
  "public": "c"}"#;

fn runtime() -> Runtime {
    let stdio = ScriptedStdio::interactive();
    Runtime::new(
        RuntimeConfig::new(tokio::runtime::Handle::current())
            .with_determinism(Determinism::Seeded { seed: SEED })
            .with_stdio_provider(Arc::new(move |_: &str| {
                Some(Arc::new(stdio.clone()) as Arc<dyn Stdio>)
            })),
    )
}

async fn get(mgmt: &mut ManagementStore, at: &str) -> Option<Value> {
    tokio::time::timeout(
        Duration::from_secs(20),
        mgmt.read_detached(&Path::parse(at).unwrap()),
    )
    .await
    .unwrap_or_else(|_| panic!("read {at} wedged"))
    .unwrap()
    .map(|record| record.as_value().unwrap().clone())
}

async fn put(mgmt: &mut ManagementStore, at: &str, value: Value) -> Path {
    tokio::time::timeout(
        Duration::from_secs(20),
        mgmt.write_detached(&Path::parse(at).unwrap(), Record::parsed(value)),
    )
    .await
    .unwrap_or_else(|_| panic!("write {at} wedged"))
    .unwrap()
}

fn json(text: &str) -> Value {
    structfs_serde_store::json_to_value(serde_json::from_str(text).unwrap()).unwrap()
}

/// Every page and blob path a value's References name.
fn collect_links(value: &Value, out: &mut Vec<String>) {
    if let Some(link) = Reference::from_value(value) {
        if !out.contains(&link.path) {
            out.push(link.path);
        }
        return;
    }
    match value {
        Value::Map(map) => map.values().for_each(|v| collect_links(v, out)),
        Value::Array(items) => items.iter().for_each(|v| collect_links(v, out)),
        _ => {}
    }
}

/// A fork of checkpoint `id` answers `count` and `hash`, each from a fork
/// of its own (an idle counter answers its first Request at the boundary
/// it was captured at).
async fn answers(mgmt: &mut ManagementStore, id: u64) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    for leaf in ["count", "hash"] {
        let request = json(&format!(r#"{{"from": {{"path": "checkpoints/{id}"}}}}"#));
        let fork = put(mgmt, "instances", request).await;
        let answer = get(mgmt, &format!("{fork}/store/{leaf}")).await.unwrap();
        out.insert(leaf.to_string(), answer);
        put(mgmt, &fork.to_string(), Value::Null).await;
    }
    out
}

/// Checkpoint the run: the export, as both hosts write it — the
/// checkpoint value, every page and blob it names, and the answers a fork
/// of it gives.
async fn export_counter() -> Value {
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(
        fixtures_dir().join("turn-counter.wasm"),
        dir.path().join("counter.wasm"),
    )
    .unwrap();
    let runtime = runtime();
    let mut mgmt = runtime.management_store(dir.path());
    let inst = put(&mut mgmt, "instances", json(DEFINITION)).await;
    let turn = format!("{inst}/blocks/{}/turn", PathComponent::encode("held/c"));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let status = get(&mut mgmt, &turn)
            .await
            .and_then(|t| t.get(&Path::parse("status").unwrap()).cloned());
        if status == Some(Value::from("idle")) {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "never idle");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let taken = put(
        &mut mgmt,
        &format!("{inst}/checkpoints"),
        Value::Map(BTreeMap::new()),
    )
    .await;
    let value = get(&mut mgmt, &taken.to_string()).await.unwrap();
    let mut items = Vec::new();
    collect_links(&value, &mut items);
    let mut bytes = BTreeMap::new();
    for item in &items {
        bytes.insert(item.clone(), get(&mut mgmt, item).await.unwrap());
    }
    let id = taken
        .to_string()
        .rsplit('/')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let answers = answers(&mut mgmt, id).await;
    put(&mut mgmt, &inst.to_string(), Value::Null).await;
    Value::Map(BTreeMap::from([
        ("checkpoint".to_string(), value),
        ("items".to_string(), Value::Map(bytes)),
        (
            "answers".to_string(),
            Value::Map(answers.into_iter().collect()),
        ),
    ]))
}

// === A checkpoint with network state (spec 16, `providers`) ===

/// A Block's view of the network, resumable: a checkpoint's export and
/// import, and the reconcile at a restore's going live.
struct NetView(structfs_net::Resume<structfs_net::MemoryNetwork>);

impl featherweight_runtime::SeekResume for NetView {
    fn replayed(&self, _: featherweight_runtime::Replayed<'_>) {}

    fn resume(&self) -> structfs_core_store::DetachedFuture<()> {
        let resume = self.0.resume();
        Box::pin(async move {
            resume.await;
            Ok(())
        })
    }

    /// The state in fw's `$net` envelope (featherweight/src/network.rs
    /// `NetView`), `{profile: "structfs.network", state}`, so an fw
    /// checkpoint and a browser one share one shape.
    fn export(&self) -> structfs_core_store::DetachedFuture<Option<Value>> {
        let export = self.0.export();
        Box::pin(async move {
            Ok(Some(Value::Map(BTreeMap::from([
                ("profile".to_string(), Value::from("structfs.network")),
                ("state".to_string(), export.await?),
            ]))))
        })
    }

    fn import(&self, state: &Value) -> Result<(), structfs_core_store::Error> {
        let shape = || {
            structfs_core_store::Error::invalid_argument(
                "a network provider's checkpoint state is {profile: \"structfs.network\", state}",
            )
        };
        let Value::Map(map) = state else {
            return Err(shape());
        };
        if map.len() != 2 || map.get("profile") != Some(&Value::from("structfs.network")) {
            return Err(shape());
        }
        self.0.import(map.get("state").ok_or_else(shape)?)
    }
}

type Views = Arc<Mutex<HashMap<String, structfs_net::Resume<structfs_net::MemoryNetwork>>>>;

/// An instanced network import: each Block its own view of its own
/// in-memory network, kept in `views` by transcript key (the browser
/// host's `test/checkpoint-export.ts` wires the same).
fn network(views: &Views) -> featherweight_runtime::HostStore {
    let views = views.clone();
    featherweight_runtime::instanced_host_store(move |_, key| {
        let view = structfs_net::Resume::new(structfs_net::MemoryNetwork::new());
        views.lock().unwrap().insert(key.to_string(), view.clone());
        Ok(featherweight_runtime::resumable_host_store(
            view.clone(),
            Arc::new(NetView(view)),
        ))
    })
}

const NET_DEFINITION: &str = r#"{"assembly": "held",
  "blocks": {"c": {"artifact": "net.wasm"}},
  "public": "c",
  "imports": {"net": "the network"},
  "wiring": ["c:/services/net -> $net"]}"#;

/// What Block `key`'s view reads at `at`.
async fn net_read(views: &Views, key: &str, at: &str) -> Option<Value> {
    let mut view = views.lock().unwrap()[key].clone();
    view.read_detached(&Path::parse(at).unwrap())
        .await
        .unwrap()
        .map(|record| record.as_value().unwrap().clone())
}

/// A running fork of checkpoint `id` (its Block `key`), once reconciled:
/// what its listener and connection read, and where its next connect
/// lands.
async fn net_answers(
    mgmt: &mut ManagementStore,
    views: &Views,
    id: u64,
    key: &str,
) -> BTreeMap<String, Value> {
    let request = json(&format!(r#"{{"from": {{"path": "checkpoints/{id}"}}}}"#));
    let fork = put(mgmt, "instances", request).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let found = views.lock().unwrap().contains_key(key);
        if found
            && net_read(views, key, "tcp/listeners/0/state").await == Some(Value::from("listening"))
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "never reconciled");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let mut out = BTreeMap::new();
    for (name, at) in [
        ("listener", "tcp/listeners/0/state"),
        ("local", "tcp/listeners/0/local"),
        ("conn", "tcp/conns/0/state"),
    ] {
        out.insert(name.to_string(), net_read(views, key, at).await.unwrap());
    }
    let mut view = views.lock().unwrap()[key].clone();
    let next = view
        .write_detached(
            &Path::parse("tcp/connect").unwrap(),
            Record::parsed(json(r#"{"to": "127.0.0.1:80"}"#)),
        )
        .await
        .unwrap();
    out.insert("next".to_string(), Value::from(next.to_string()));
    put(mgmt, &fork.to_string(), Value::Null).await;
    out
}

/// `turn-net` checkpointed stopped, holding a listener and a connection:
/// the export — the checkpoint value (its `providers` the view's state),
/// every page and blob it names, and what a running fork's network reads.
async fn export_network() -> Value {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("net.wasm"), wat::parse_str(net()).unwrap()).unwrap();
    let runtime = runtime();
    let views: Views = Arc::default();
    let mut mgmt = runtime
        .management_store(dir.path())
        .with_imports(HashMap::from([("net".to_string(), network(&views))]));
    let inst = put(&mut mgmt, "instances", json(NET_DEFINITION)).await;
    let turn = format!("{inst}/blocks/{}/turn", PathComponent::encode("held/c"));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let status = get(&mut mgmt, &turn)
            .await
            .and_then(|t| t.get(&Path::parse("status").unwrap()).cloned());
        if status == Some(Value::from("stopped")) {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "never stopped");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let taken = put(
        &mut mgmt,
        &format!("{inst}/checkpoints"),
        Value::Map(BTreeMap::new()),
    )
    .await;
    let value = get(&mut mgmt, &taken.to_string()).await.unwrap();
    let mut items = Vec::new();
    collect_links(&value, &mut items);
    let mut bytes = BTreeMap::new();
    for item in &items {
        bytes.insert(item.clone(), get(&mut mgmt, item).await.unwrap());
    }
    let id = taken
        .to_string()
        .rsplit('/')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    // The original is released first: the fork's view is its own anyway.
    put(&mut mgmt, &inst.to_string(), Value::Null).await;
    let network = net_answers(&mut mgmt, &views, id, "held/c#2").await;
    Value::Map(BTreeMap::from([
        ("checkpoint".to_string(), value),
        ("items".to_string(), Value::Map(bytes)),
        (
            "network".to_string(),
            Value::Map(network.into_iter().collect()),
        ),
    ]))
}

/// The network run's checkpoint here is the committed one, byte for byte.
#[tokio::test(flavor = "multi_thread")]
async fn the_network_run_checkpoints_the_committed_export() {
    let committed = std::fs::read(fixtures_dir().join("checkpoint-net-recorded.json")).unwrap();
    let mut text = encode(&export_network().await);
    text.push(b'\n');
    assert_eq!(
        String::from_utf8(text).unwrap(),
        String::from_utf8(committed).unwrap(),
        "the network run's checkpoint drifted from checkpoint-net-recorded.json"
    );
}

/// Each host's network checkpoint imports into a fresh store, restores
/// running, and reconciles as the original's fork did: its listener
/// re-bound at the port it saw, its connection `reset`, new ids past the
/// held ones.
#[tokio::test(flavor = "multi_thread")]
async fn either_hosts_network_checkpoint_restores_here() {
    for fixture in ["checkpoint-net-recorded.json", "checkpoint-net-js.json"] {
        let export = decode(&std::fs::read(fixtures_dir().join(fixture)).unwrap());
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime();
        let views: Views = Arc::default();
        let mut mgmt = runtime
            .management_store(dir.path())
            .with_imports(HashMap::from([("net".to_string(), network(&views))]));
        let Some(Value::Map(items)) = export.get(&Path::parse("items").unwrap()).cloned() else {
            panic!("{fixture}: no items")
        };
        for (item, bytes) in items {
            let (collection, _) = item.split_once('/').unwrap();
            put(&mut mgmt, collection, bytes).await;
        }
        let value = export
            .get(&Path::parse("checkpoint").unwrap())
            .cloned()
            .unwrap();
        let imported = put(&mut mgmt, "checkpoints", value).await;
        let id = imported
            .to_string()
            .rsplit('/')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        // A fresh store: its first instance is the fork, keyed `held/c`.
        let got = net_answers(&mut mgmt, &views, id, "held/c").await;
        let Some(Value::Map(want)) = export.get(&Path::parse("network").unwrap()).cloned() else {
            panic!("{fixture}: no network answers")
        };
        assert_eq!(got, want, "{fixture}");
        assert_eq!(got["conn"], Value::from("reset"), "{fixture}");
        assert_eq!(got["listener"], Value::from("listening"), "{fixture}");
    }
}

// === A checkpoint with breakpoints and a stamp map (spec 16, *Breakpoints*) ===

/// Wait until `turn` (a Block's `turn` path) reads with `field` equal to
/// `want`: its value then.
async fn turn_when(mgmt: &mut ManagementStore, turn: &str, field: &str, want: Value) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let now = get(mgmt, turn).await.unwrap_or(Value::Null);
        if now.get(&Path::parse(field).unwrap()) == Some(&want) {
            return now;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{turn}: never {field}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// What a fork of checkpoint `id` (restored held, its Block `key`) reads:
/// its `turn` and breakpoints as restored, and its `turn` where it stops
/// next, once released.
async fn units_answers(mgmt: &mut ManagementStore, id: u64, key: &str) -> BTreeMap<String, Value> {
    let request = json(&format!(
        r#"{{"from": {{"path": "checkpoints/{id}"}}, "start": "held"}}"#
    ));
    let fork = put(mgmt, "instances", request).await;
    let block = format!("{fork}/blocks/{}", PathComponent::encode(key));
    let mut out = BTreeMap::new();
    out.insert(
        "restored".to_string(),
        get(mgmt, &format!("{block}/turn")).await.unwrap(),
    );
    out.insert(
        "breakpoints".to_string(),
        get(mgmt, &format!("{block}/breakpoints")).await.unwrap(),
    );
    put(mgmt, &format!("{fork}/paused"), Value::Bool(false)).await;
    put(mgmt, &format!("{block}/turn"), json(r#"{"resume": true}"#)).await;
    let next = turn_when(mgmt, &format!("{block}/turn"), "held", Value::Bool(true)).await;
    out.insert("next".to_string(), next);
    put(mgmt, &fork.to_string(), Value::Null).await;
    out
}

/// The units counter (`turn-counter-units`), seed 7, block `held/c`, to
/// 12000 ticks: its own breakpoint stops it at tick 1; there it is given
/// breakpoints at beat 4321, tick 9000 and 50 ms of `time`, released, and
/// checkpointed stopped at the first, its trimmed turn's rest owed. The
/// export, as both hosts write it: the checkpoint value (its `units`,
/// stamp map, `breakpoints` with `hit`, and `remainder`), every page and
/// blob it names, and what a fork of it reads.
async fn export_units() -> Value {
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(
        fixtures_dir().join("turn-counter-units.wasm"),
        dir.path().join("counter.wasm"),
    )
    .unwrap();
    let runtime = runtime();
    let mut mgmt = runtime.management_store(dir.path());
    let inst = put(
        &mut mgmt,
        "instances",
        json(
            r#"{"assembly": "held",
                "blocks": {"c": {"artifact": "counter.wasm", "args": ["12000", "10", "1"]}},
                "public": "c"}"#,
        ),
    )
    .await;
    let block = format!("{inst}/blocks/{}", PathComponent::encode("held/c"));
    let turn = format!("{block}/turn");
    turn_when(&mut mgmt, &turn, "status", Value::from("stopped")).await;
    for breakpoint in [
        r#"{"unit": "beats", "at": 4321}"#,
        r#"{"at": 9000}"#,
        r#"{"unit": "time", "at": 50000000}"#,
    ] {
        put(&mut mgmt, &format!("{block}/breakpoints"), json(breakpoint)).await;
    }
    put(&mut mgmt, &turn, json(r#"{"resume": true}"#)).await;
    turn_when(&mut mgmt, &turn, "held", Value::Bool(true)).await;
    let taken = put(
        &mut mgmt,
        &format!("{inst}/checkpoints"),
        Value::Map(BTreeMap::new()),
    )
    .await;
    let value = get(&mut mgmt, &taken.to_string()).await.unwrap();
    let mut items = Vec::new();
    collect_links(&value, &mut items);
    let mut bytes = BTreeMap::new();
    for item in &items {
        bytes.insert(item.clone(), get(&mut mgmt, item).await.unwrap());
    }
    let id = taken
        .to_string()
        .rsplit('/')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    put(&mut mgmt, &inst.to_string(), Value::Null).await;
    let answers = units_answers(&mut mgmt, id, "held/c#2").await;
    Value::Map(BTreeMap::from([
        ("checkpoint".to_string(), value),
        ("items".to_string(), Value::Map(bytes)),
        (
            "answers".to_string(),
            Value::Map(answers.into_iter().collect()),
        ),
    ]))
}

/// The units counter recorded (seed 7, block `held/c`, to 12000 ticks),
/// checkpointed (`before`) just before a recorded step of 1001 beats, and
/// restored held with `replay` to `until` 2503 beats past `before` (inside
/// a later quantum turn, its prefix drawing `iso/random/int` and reading
/// `iso/time/monotonic`, so the landing pins the fast-forward): the
/// export — the transcript (tagged Value JSON lines), `before` with every
/// page and blob it names, the `until`, and the checkpoint taken where
/// the fork landed. The browser host lands the same restore at the same
/// stamp map and image (`test/until.test.ts`).
async fn export_until() -> Value {
    use featherweight_runtime::{host_store, TranscriptMode, TranscriptProvider};
    use structfs_json_store::{LogStore, MemoryAppendBacking};
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(
        fixtures_dir().join("turn-counter-units.wasm"),
        dir.path().join("counter.wasm"),
    )
    .unwrap();
    let logs: Arc<Mutex<HashMap<String, featherweight_runtime::HostStore>>> = Arc::default();
    let provider: Arc<TranscriptProvider> = {
        let logs = logs.clone();
        Arc::new(move |key: &str| {
            Ok(logs
                .lock()
                .unwrap()
                .entry(key.to_string())
                .or_insert_with(|| host_store(LogStore::open(MemoryAppendBacking::new()).unwrap()))
                .clone())
        })
    };
    let stdio = ScriptedStdio::interactive();
    let runtime = Runtime::new(
        RuntimeConfig::new(tokio::runtime::Handle::current())
            .with_determinism(Determinism::Seeded { seed: SEED })
            .with_transcripts(TranscriptMode::Record(provider.clone()))
            .with_stdio_provider(Arc::new(move |_: &str| {
                Some(Arc::new(stdio.clone()) as Arc<dyn Stdio>)
            })),
    );
    let mut mgmt = runtime
        .management_store(dir.path())
        .with_transcripts(provider);
    let inst = put(
        &mut mgmt,
        "instances",
        json(
            r#"{"assembly": "held",
                "blocks": {"c": {"artifact": "counter.wasm", "args": ["12000", "10", "1"]}},
                "public": "c"}"#,
        ),
    )
    .await;
    let block = format!("{inst}/blocks/{}", PathComponent::encode("held/c"));
    // Its own breakpoint stops it at tick 1, where it is checkpointed.
    turn_when(
        &mut mgmt,
        &format!("{block}/turn"),
        "status",
        Value::from("stopped"),
    )
    .await;
    let before = put(
        &mut mgmt,
        &format!("{inst}/checkpoints"),
        Value::Map(BTreeMap::new()),
    )
    .await;
    put(
        &mut mgmt,
        &format!("{block}/step"),
        json(r#"{"budget": 1001, "unit": "beats"}"#),
    )
    .await;
    put(
        &mut mgmt,
        &format!("{block}/turn"),
        json(r#"{"resume": true}"#),
    )
    .await;
    turn_when(
        &mut mgmt,
        &format!("{block}/turn"),
        "status",
        Value::from("finished"),
    )
    .await;
    let value = get(&mut mgmt, &before.to_string()).await.unwrap();
    let mut items = Vec::new();
    collect_links(&value, &mut items);
    let mut bytes = BTreeMap::new();
    for item in &items {
        bytes.insert(item.clone(), get(&mut mgmt, item).await.unwrap());
    }
    let log = logs.lock().unwrap()["held/c"].clone();
    let lines = featherweight_runtime::transcript::read_log(&log)
        .await
        .unwrap();
    let mut transcript = String::new();
    for line in &lines {
        transcript.push_str(std::str::from_utf8(&encode(line)).unwrap());
        transcript.push('\n');
    }
    let entry = match value.get(&Path::parse("blocks").unwrap()) {
        Some(Value::Map(blocks)) => blocks.values().next().cloned().unwrap(),
        other => panic!("no blocks: {other:?}"),
    };
    let start = match entry.get(&Path::parse("stamp/beats").unwrap()) {
        Some(Value::Unsigned(n)) => *n,
        Some(Value::Integer(n)) => *n as u64,
        other => panic!("no beats stamp: {other:?}"),
    };
    let until = json(&format!(r#"{{"unit": "beats", "at": {}}}"#, start + 2503));
    let fork = put(
        &mut mgmt,
        "instances",
        Value::Map(BTreeMap::from([
            (
                "from".to_string(),
                Reference::new(before.to_string()).to_value(),
            ),
            ("start".to_string(), Value::from("held")),
            (
                "replay".to_string(),
                Value::Map(BTreeMap::from([(
                    "held/c".to_string(),
                    Value::Map(BTreeMap::from([
                        ("transcript".to_string(), Value::from("held/c")),
                        ("until".to_string(), until.clone()),
                    ])),
                )])),
            ),
        ])),
    )
    .await;
    let fork_turn = format!("{fork}/blocks/{}/turn", PathComponent::encode("held/c#2"));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let turn = get(&mut mgmt, &fork_turn).await.unwrap_or(Value::Null);
        let beats = match turn.get(&Path::parse("stamp/beats").unwrap()) {
            Some(Value::Unsigned(n)) => *n,
            Some(Value::Integer(n)) => *n as u64,
            _ => 0,
        };
        if beats >= start + 2503 {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "never landed");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let landed = put(
        &mut mgmt,
        &format!("{fork}/checkpoints"),
        Value::Map(BTreeMap::new()),
    )
    .await;
    let landed = get(&mut mgmt, &landed.to_string()).await.unwrap();
    Value::Map(BTreeMap::from([
        ("transcript".to_string(), Value::from(transcript)),
        ("checkpoint".to_string(), value),
        ("items".to_string(), Value::Map(bytes)),
        ("until".to_string(), until),
        ("landed".to_string(), landed),
    ]))
}

/// The counter recorded (seed 7, block `held/c`, to 12000 ticks, deadlines
/// 10 ms ahead), checkpointed twice: stopped by its own breakpoint at tick
/// 1 (`before`), and held at a `time` breakpoint at 5 ms inside its first
/// idle stretch (`pending`, 4 ms of clock advance pending). Each is
/// restored held with `replay` to `until` `time` 12 ms (inside the second
/// stretch) and checkpointed where it landed. The export: the transcript,
/// both checkpoints with every item they name, the `until`, and both
/// landings — which are alike, and which the browser host reproduces from
/// either checkpoint (spec 16, *The `time` unit*; `test/until.test.ts`).
async fn export_time_until() -> Value {
    use featherweight_runtime::{host_store, TranscriptMode, TranscriptProvider};
    use structfs_json_store::{LogStore, MemoryAppendBacking};
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(
        fixtures_dir().join("turn-counter.wasm"),
        dir.path().join("counter.wasm"),
    )
    .unwrap();
    let logs: Arc<Mutex<HashMap<String, featherweight_runtime::HostStore>>> = Arc::default();
    let provider: Arc<TranscriptProvider> = {
        let logs = logs.clone();
        Arc::new(move |key: &str| {
            Ok(logs
                .lock()
                .unwrap()
                .entry(key.to_string())
                .or_insert_with(|| host_store(LogStore::open(MemoryAppendBacking::new()).unwrap()))
                .clone())
        })
    };
    let stdio = ScriptedStdio::interactive();
    let runtime = Runtime::new(
        RuntimeConfig::new(tokio::runtime::Handle::current())
            .with_determinism(Determinism::Seeded { seed: SEED })
            .with_transcripts(TranscriptMode::Record(provider.clone()))
            .with_stdio_provider(Arc::new(move |_: &str| {
                Some(Arc::new(stdio.clone()) as Arc<dyn Stdio>)
            })),
    );
    let mut mgmt = runtime
        .management_store(dir.path())
        .with_transcripts(provider);
    let inst = put(
        &mut mgmt,
        "instances",
        json(
            r#"{"assembly": "held",
                "blocks": {"c": {"artifact": "counter.wasm", "args": ["12000", "10", "1"]}},
                "public": "c"}"#,
        ),
    )
    .await;
    let block = format!("{inst}/blocks/{}", PathComponent::encode("held/c"));
    let turn = format!("{block}/turn");
    turn_when(&mut mgmt, &turn, "status", Value::from("stopped")).await;
    let checkpoint = |mgmt: &mut ManagementStore| {
        let at = format!("{inst}/checkpoints");
        let write = mgmt.write_detached(
            &Path::parse(&at).unwrap(),
            Record::parsed(Value::Map(BTreeMap::new())),
        );
        async move { write.await.unwrap() }
    };
    let before = checkpoint(&mut mgmt).await;
    put(
        &mut mgmt,
        &format!("{block}/breakpoints"),
        json(r#"{"unit": "time", "at": 5000000}"#),
    )
    .await;
    put(&mut mgmt, &turn, json(r#"{"resume": true}"#)).await;
    turn_when(&mut mgmt, &turn, "held", Value::Bool(true)).await;
    let pending = checkpoint(&mut mgmt).await;
    put(&mut mgmt, &turn, json(r#"{"resume": true}"#)).await;
    turn_when(&mut mgmt, &turn, "status", Value::from("finished")).await;
    let log = logs.lock().unwrap()["held/c"].clone();
    let lines = featherweight_runtime::transcript::read_log(&log)
        .await
        .unwrap();
    let mut transcript = String::new();
    for line in &lines {
        transcript.push_str(std::str::from_utf8(&encode(line)).unwrap());
        transcript.push('\n');
    }
    let until = json(r#"{"unit": "time", "at": 12000000}"#);
    let mut items = Vec::new();
    let mut checkpoints = Vec::new();
    let mut landed = Vec::new();
    for (n, from) in [&before, &pending].into_iter().enumerate() {
        let value = get(&mut mgmt, &from.to_string()).await.unwrap();
        collect_links(&value, &mut items);
        checkpoints.push(value);
        let fork = put(
            &mut mgmt,
            "instances",
            Value::Map(BTreeMap::from([
                (
                    "from".to_string(),
                    Reference::new(from.to_string()).to_value(),
                ),
                ("start".to_string(), Value::from("held")),
                (
                    "replay".to_string(),
                    Value::Map(BTreeMap::from([(
                        "held/c".to_string(),
                        Value::Map(BTreeMap::from([
                            ("transcript".to_string(), Value::from("held/c")),
                            ("until".to_string(), until.clone()),
                        ])),
                    )])),
                ),
            ])),
        )
        .await;
        let key = format!("held/c#{}", n + 2);
        let fork_turn = format!("{fork}/blocks/{}/turn", PathComponent::encode(&key));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let now = get(&mut mgmt, &fork_turn).await.unwrap_or(Value::Null);
            let time = match now.get(&Path::parse("time").unwrap()) {
                Some(Value::Unsigned(n)) => *n,
                Some(Value::Integer(n)) => *n as u64,
                _ => 0,
            };
            if time == 12_000_000 {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "never landed");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let taken = put(
            &mut mgmt,
            &format!("{fork}/checkpoints"),
            Value::Map(BTreeMap::new()),
        )
        .await;
        landed.push(get(&mut mgmt, &taken.to_string()).await.unwrap());
    }
    let mut bytes = BTreeMap::new();
    for item in &items {
        bytes.insert(item.clone(), get(&mut mgmt, item).await.unwrap());
    }
    Value::Map(BTreeMap::from([
        ("transcript".to_string(), Value::from(transcript)),
        ("checkpoints".to_string(), Value::Array(checkpoints)),
        ("items".to_string(), Value::Map(bytes)),
        ("until".to_string(), until),
        ("landed".to_string(), Value::Array(landed)),
    ]))
}

/// Writes `until-time-recorded.json` (`export_time_until`).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "regenerates committed fixtures; run by hand"]
async fn regenerate_time_until_fixture() {
    let mut text = encode(&export_time_until().await);
    text.push(b'\n');
    publish("until-time-recorded.json", &text);
}

/// The units checkpoint and the `until` landing export exactly the
/// committed fixtures, which the browser host reproduces byte for byte:
/// they cannot go stale. Each export restores what it holds (the units
/// checkpoint's held fork, the `until` fork), so the native runtime
/// restores the browser's identical exports as its own.
#[tokio::test(flavor = "multi_thread")]
async fn the_units_and_until_exports_match_the_committed_fixtures() {
    for (name, exported) in [
        ("checkpoint-units-recorded.json", export_units().await),
        ("until-units-recorded.json", export_until().await),
        ("until-time-recorded.json", export_time_until().await),
    ] {
        let mut text = encode(&exported);
        text.push(b'\n');
        assert!(
            text == std::fs::read(fixtures_dir().join(name)).unwrap(),
            "{name} drifted: regenerate it (see this file's header)"
        );
    }
}

/// Writes `until-units-recorded.json` (`export_until`).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "regenerates committed fixtures; run by hand"]
async fn regenerate_until_fixture() {
    let mut text = encode(&export_until().await);
    text.push(b'\n');
    publish("until-units-recorded.json", &text);
}

/// Writes `checkpoint-units-recorded.json`: a checkpoint carrying
/// breakpoints, a hit, a stamp map and an owed rest, which the browser
/// host restores and reproduces byte for byte (its
/// `test/breakpoints.test.ts`, test 38's cross-host half).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "regenerates committed fixtures; run by hand"]
async fn regenerate_units_checkpoint_fixture() {
    let mut text = encode(&export_units().await);
    text.push(b'\n');
    publish("checkpoint-units-recorded.json", &text);
}

fn encode(value: &Value) -> Vec<u8> {
    structfs_serde_store::MultiCodec::standard()
        .encode(value, &Format::VALUE_JSON)
        .unwrap()
        .to_vec()
}

fn decode(bytes: &[u8]) -> Value {
    structfs_serde_store::MultiCodec::standard()
        .decode(&bytes::Bytes::copy_from_slice(bytes), &Format::VALUE_JSON)
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "regenerates committed fixtures; run by hand"]
async fn regenerate_checkpoint_fixtures() {
    for (name, wat) in guests() {
        publish(name, &wat::parse_str(&wat).unwrap());
    }
    let mut text = encode(&export_counter().await);
    text.push(b'\n');
    publish("checkpoint-recorded.json", &text);
    let mut text = encode(&export_network().await);
    text.push(b'\n');
    publish("checkpoint-net-recorded.json", &text);
    let mut cases = encode(&cases_value());
    cases.push(b'\n');
    publish("checkpointable-cases.json", &cases);
}

/// The committed guest binaries are their sources'.
#[test]
fn the_checkpoint_guest_binaries_are_current() {
    for (name, wat) in guests() {
        assert_eq!(
            std::fs::read(fixtures_dir().join(name)).unwrap(),
            wat::parse_str(&wat).unwrap(),
            "{name}: regenerate the checkpoint fixtures (see tests/checkpoints_cross_host.rs)"
        );
    }
    let mut cases = encode(&cases_value());
    cases.push(b'\n');
    assert_eq!(
        std::fs::read(fixtures_dir().join("checkpointable-cases.json")).unwrap(),
        cases,
        "regenerate the checkpoint fixtures (see tests/checkpoints_cross_host.rs)"
    );
}

/// Each checkpointability case, spawned here, reads the reason the
/// fixture gives it (the browser's `wasm-module.ts` is held to the same
/// reasons by `test/checkpoints.test.ts`). A module the binding cannot
/// load at all (no exported memory) is refused at the spawn.
#[tokio::test(flavor = "multi_thread")]
async fn the_checkpointability_cases_read_their_reasons() {
    let mut unloadable = Vec::new();
    for (name, wat, reason) in cases() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("c.wasm"), wat::parse_str(&wat).unwrap()).unwrap();
        let runtime = Runtime::new(RuntimeConfig::new(tokio::runtime::Handle::current()));
        let mut mgmt = runtime.management_store(dir.path());
        let def = json(r#"{"assembly": "held", "blocks": {"c": "c.wasm"}, "public": "c"}"#);
        let spawned = tokio::time::timeout(
            Duration::from_secs(20),
            mgmt.write_detached(&Path::parse("instances").unwrap(), Record::parsed(def)),
        )
        .await
        .unwrap();
        let inst = match spawned {
            Ok(inst) => inst,
            Err(error) => {
                unloadable.push(format!("{name}: {error}"));
                continue;
            }
        };
        let turn = get(
            &mut mgmt,
            &format!("{inst}/blocks/{}/turn", PathComponent::encode("held/c")),
        )
        .await
        .unwrap();
        let got = match turn.get(&Path::parse("reason").unwrap()) {
            Some(Value::String(reason)) => Some(reason.clone()),
            _ => None,
        };
        assert_eq!(got.as_deref(), reason, "{name}");
        put(&mut mgmt, &inst.to_string(), Value::Null).await;
    }
    let names: Vec<&str> = unloadable
        .iter()
        .map(|line| line.split(':').next().unwrap_or(""))
        .collect();
    assert_eq!(names, UNLOADABLE, "{unloadable:#?}");
    // Those the engine will not load are decoded here by the native
    // runtime's own decoder (wasmparser, every proposal enabled), operator
    // by operator, as `core_wasm/checkpointable.rs` walks code: each is
    // valid, and the first refusing operator is the one its reason names.
    for (name, wat, reason) in cases() {
        if !UNLOADABLE.contains(&name) || name == "unexported-memory" {
            continue;
        }
        let binary = wat::parse_str(&wat).unwrap();
        wasmparser::Validator::new_with_features(wasmparser::WasmFeatures::all())
            .validate_all(&binary)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let mut first = None;
        for payload in wasmparser::Parser::new(0).parse_all(&binary) {
            if let wasmparser::Payload::CodeSectionEntry(body) = payload.unwrap() {
                for op in body.get_operators_reader().unwrap() {
                    let found = match op.unwrap() {
                        wasmparser::Operator::DataDrop { .. } => Some("data.drop"),
                        wasmparser::Operator::TableSet { .. }
                        | wasmparser::Operator::TableGrow { .. }
                        | wasmparser::Operator::ElemDrop { .. } => Some("changes a table"),
                        _ => None,
                    };
                    if first.is_none() {
                        first = found;
                    }
                }
            }
        }
        let first = first.unwrap_or_else(|| panic!("{name}: no refusing operator"));
        assert!(reason.is_some_and(|r| r.contains(first)), "{name}: {first}");
    }
}

/// The cases this runtime's engine refuses to load at all, so their
/// reasons are not read from a spawn: a module with no exported memory
/// (the binding needs one), a second memory (past the engine's limit),
/// and the exception-handling and threads proposals, which it does not
/// enable.
const UNLOADABLE: &[&str] = &[
    "decoded-try-table",
    "decoded-atomics",
    "decoded-memory-index",
    "unexported-memory",
];

/// The run's checkpoint here is the committed one, byte for byte.
#[tokio::test(flavor = "multi_thread")]
async fn the_counter_checkpoints_the_committed_export() {
    let committed = std::fs::read(fixtures_dir().join("checkpoint-recorded.json")).unwrap();
    let mut text = encode(&export_counter().await);
    text.push(b'\n');
    assert_eq!(
        String::from_utf8(text).unwrap(),
        String::from_utf8(committed).unwrap(),
        "the seeded counter's checkpoint drifted from checkpoint-recorded.json"
    );
}

/// Each host's export imports into a fresh store that has never seen the
/// definition or the artifact, restores, and answers what the original's
/// fork answered.
#[tokio::test(flavor = "multi_thread")]
async fn either_hosts_checkpoint_restores_here() {
    for fixture in ["checkpoint-recorded.json", "checkpoint-js.json"] {
        let export = decode(&std::fs::read(fixtures_dir().join(fixture)).unwrap());
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime();
        let mut mgmt = runtime.management_store(dir.path());
        let Some(Value::Map(items)) = export.get(&Path::parse("items").unwrap()).cloned() else {
            panic!("{fixture}: no items")
        };
        for (item, bytes) in items {
            let (collection, _) = item.split_once('/').unwrap();
            let written = put(&mut mgmt, collection, bytes).await;
            assert_eq!(written.to_string(), item, "{fixture}");
        }
        // Exactly as written: Value JSON decodes the seed as `Integer`,
        // and a restore compares determinism by meaning.
        let value = export
            .get(&Path::parse("checkpoint").unwrap())
            .cloned()
            .unwrap();
        let imported = put(&mut mgmt, "checkpoints", value).await;
        let id = imported
            .to_string()
            .rsplit('/')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let got = answers(&mut mgmt, id).await;
        let Some(Value::Map(want)) = export.get(&Path::parse("answers").unwrap()).cloned() else {
            panic!("{fixture}: no answers")
        };
        assert_eq!(got, want, "{fixture}");
    }
}
