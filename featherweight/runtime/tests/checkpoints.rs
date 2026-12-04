//! Checkpoints (spec 16, *Checkpoints*), against the `turn-counter`
//! fixture guest and small scripted guests. Tests are named after the
//! spec's numbered list (*The tests*).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use featherweight_runtime::transcript::{operations, read_log};
use featherweight_runtime::{
    host_store, Determinism, HostStore, ManagementStore, Runtime, RuntimeConfig, ScriptedStdio,
    Stdio, TranscriptMode, TranscriptProvider,
};
use structfs_core_store::{
    path, DetachedReader, DetachedWriter, Error, Path, PathComponent, Reader, Record, Reference,
    Value,
};
use structfs_json_store::{LogStore, MemoryAppendBacking};

fn fixtures_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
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
/// writes): an under-reporting hint verification catches.
fn counter_underreporting() -> String {
    let wat = counter_wat();
    assert!(wat.contains(REPORT));
    wat.replace(REPORT, &format!("(i32.and {REPORT} (i32.const 0xfb))"))
}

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

/// The counter with a two-page arena (pages 6 and 7) whose observation
/// turns, once they have answered, write a byte of page 7 — a page of its
/// arena that neither its hint nor the host's deliveries name, so only the
/// runtime's arena restore puts it back — and which answers `leak` with
/// that byte as the turn found it (review W2).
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

/// The counter, also answering `report` in its observation turns: the
/// byte its `written_pages` last reported at 2704 (review N1).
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

fn config() -> RuntimeConfig {
    RuntimeConfig::new(tokio::runtime::Handle::current())
}

fn runtime_with(config: RuntimeConfig, stdio: ScriptedStdio) -> Runtime {
    Runtime::new(config.with_stdio_provider(Arc::new(move |_: &str| {
        Some(Arc::new(stdio.clone()) as Arc<dyn Stdio>)
    })))
}

type Transcripts = Arc<Mutex<HashMap<String, HostStore>>>;

fn shared_transcripts() -> (Transcripts, Arc<TranscriptProvider>) {
    let transcripts: Transcripts = Arc::default();
    let provider: Arc<TranscriptProvider> = {
        let transcripts = transcripts.clone();
        Arc::new(move |key: &str| {
            Ok(transcripts
                .lock()
                .unwrap()
                .entry(key.to_string())
                .or_insert_with(|| host_store(LogStore::open(MemoryAppendBacking::new()).unwrap()))
                .clone())
        })
    };
    (transcripts, provider)
}

/// Every operation line of `key`'s transcript (repeats expanded).
async fn ops_of(transcripts: &Transcripts, key: &str) -> Vec<Value> {
    let log = transcripts.lock().unwrap()[key].clone();
    let lines = read_log(&log).await.unwrap();
    operations(&lines).unwrap().map(|(_, line)| line).collect()
}

fn field(value: &Value, at: &str) -> Option<Value> {
    value.get(&Path::parse(at).unwrap()).cloned()
}

fn number(value: Option<Value>) -> u64 {
    match value {
        Some(Value::Unsigned(n)) => n,
        Some(Value::Integer(n)) => n as u64,
        other => panic!("not a number: {other:?}"),
    }
}

fn at(text: &str) -> Path {
    Path::parse(text).unwrap()
}

async fn get(mgmt: &mut ManagementStore, text: &str) -> Option<Value> {
    mgmt.read_detached(&at(text))
        .await
        .unwrap()
        .map(|record| record.as_value().unwrap().clone())
}

async fn put_value(mgmt: &mut ManagementStore, text: &str, value: Value) -> Result<Path, Error> {
    tokio::time::timeout(
        Duration::from_secs(20),
        mgmt.write_detached(&at(text), Record::parsed(value)),
    )
    .await
    .unwrap_or_else(|_| panic!("write {text} wedged"))
}

async fn put(
    mgmt: &mut ManagementStore,
    text: &str,
    json: serde_json::Value,
) -> Result<Path, Error> {
    put_value(
        mgmt,
        text,
        structfs_serde_store::json_to_value(json).unwrap(),
    )
    .await
}

/// Spawn `blocks` (name → wat, args, extra definition fields) as assembly
/// `name`, public block `c`: its instance id.
async fn spawn(
    mgmt: &mut ManagementStore,
    dir: &std::path::Path,
    name: &str,
    blocks: &[(&str, &str, &[&str], serde_json::Value)],
    wiring: &[&str],
    imports: &[&str],
) -> u64 {
    let mut defs = serde_json::Map::new();
    for (block, wat, args, extra) in blocks {
        let file = format!("{name}-{block}.wasm");
        std::fs::write(dir.join(&file), wat::parse_str(wat).unwrap()).unwrap();
        let mut def = serde_json::json!({"artifact": file, "args": args});
        if let serde_json::Value::Object(extra) = extra {
            for (k, v) in extra {
                def[k] = v.clone();
            }
        }
        defs.insert(block.to_string(), def);
    }
    let imports: serde_json::Map<_, _> = imports
        .iter()
        .map(|name| (name.to_string(), serde_json::json!("an import")))
        .collect();
    let def = serde_json::json!({
        "assembly": name, "blocks": defs, "public": "c",
        "wiring": wiring, "imports": imports,
    });
    instance_of(&put(mgmt, "instances", def).await.unwrap())
}

/// The id an `instances/outstanding/<i>` answer names.
fn instance_of(path: &Path) -> u64 {
    let parts: Vec<&str> = path.iter().collect();
    match parts.as_slice() {
        ["instances", "outstanding", id] => id.parse().unwrap(),
        _ => panic!("not an instance: {path}"),
    }
}

fn block_at(inst: u64, key: &str, leaf: &str) -> String {
    format!(
        "instances/outstanding/{inst}/blocks/{}/{leaf}",
        PathComponent::encode(key)
    )
}

/// Wait until instance `inst`'s Block `key`'s `turn` satisfies `check`.
async fn turn_when(
    mgmt: &mut ManagementStore,
    inst: u64,
    key: &str,
    check: impl Fn(&Value) -> bool,
) -> Value {
    let path = block_at(inst, key, "turn");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let turn = get(mgmt, &path).await.expect("the block's turn");
        if check(&turn) {
            return turn;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{key}'s turn never got there: {turn:?}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// The turn reads `status`. For `stopped`, also held: the status is
/// published before the stop hold, and a write that acts on the stop (a
/// resume, a step) made in between would find nothing to release.
fn status_is(status: &str) -> impl Fn(&Value) -> bool + '_ {
    move |turn| {
        field(turn, "status") == Some(Value::from(status))
            && (status != "stopped" || field(turn, "held") == Some(Value::Bool(true)))
    }
}

/// Take a checkpoint of instance `inst`: its id.
async fn checkpoint(mgmt: &mut ManagementStore, inst: u64) -> Result<u64, Error> {
    let written = put(
        mgmt,
        &format!("instances/outstanding/{inst}/checkpoints"),
        serde_json::json!({}),
    )
    .await?;
    let parts: Vec<&str> = written.iter().collect();
    match parts.as_slice() {
        ["checkpoints", id] => Ok(id.parse().unwrap()),
        _ => panic!("not a checkpoint: {written}"),
    }
}

/// Restore checkpoint `id` with the request's other fields: the new
/// instance's id.
async fn restore(
    mgmt: &mut ManagementStore,
    id: u64,
    rest: serde_json::Value,
) -> Result<u64, Error> {
    let mut request = serde_json::json!({"from": {"path": format!("checkpoints/{id}")}});
    if let serde_json::Value::Object(rest) = rest {
        for (k, v) in rest {
            request[k] = v;
        }
    }
    put(mgmt, "instances", request)
        .await
        .map(|path| instance_of(&path))
}

/// Block `key`'s entry in checkpoint `id`.
async fn entry(mgmt: &mut ManagementStore, id: u64, key: &str) -> Value {
    let value = get(mgmt, &format!("checkpoints/{id}")).await.unwrap();
    match field(&value, "blocks") {
        Some(Value::Map(blocks)) => blocks[key].clone(),
        other => panic!("no blocks: {other:?}"),
    }
}

async fn names(mgmt: &mut ManagementStore, collection: &str) -> Vec<String> {
    match get(mgmt, collection).await {
        Some(Value::Map(map)) => map.keys().cloned().collect(),
        other => panic!("{collection}: {other:?}"),
    }
}

async fn release(mgmt: &mut ManagementStore, inst: u64) {
    put(
        mgmt,
        &format!("instances/outstanding/{inst}"),
        serde_json::Value::Null,
    )
    .await
    .unwrap();
}

/// A scripted turn-driven guest: each listed turn makes its writes (path,
/// JSON) and returns its result; past the script it is idle, with no wake
/// set. Its mutable globals are exported, so it is checkpointable unless
/// `extra` (more module fields) says otherwise.
fn scripted(turns: &[(&[(&str, &str)], i32)], extra: &str) -> String {
    let ops: Vec<Vec<Op>> = turns
        .iter()
        .map(|(writes, _)| writes.iter().map(|(p, d)| Op::Write(p, d)).collect())
        .collect();
    let turns: Vec<(&[Op], i32, bool)> = ops
        .iter()
        .zip(turns)
        .map(|(ops, (_, result))| (ops.as_slice(), *result, false))
        .collect();
    scripted_ops(&turns, extra)
}

/// One operation of a [`scripted_ops`] turn.
enum Op<'a> {
    /// Write the JSON text to the path.
    Write(&'a str, &'a str),
    /// Read the path and append what it answered to `services/out`.
    Echo(&'a str),
}

/// [`scripted`], with reads echoed to `services/out/append`. A turn whose
/// third field is set first reads `iso/turn/woke`, and while that reads
/// `{"reason":"budget"}` it returns `0` doing nothing else (the same turn
/// comes next): it runs until something else (a restore) calls it.
fn scripted_ops(turns: &[(&[Op], i32, bool)], extra: &str) -> String {
    scripted_ops_with(turns, extra, false)
}

fn scripted_ops_with(turns: &[(&[Op], i32, bool)], extra: &str, stamped: bool) -> String {
    let (stamp, spend) = match stamped {
        true => (
            "\n  (global $stamp (export \"turn_stamp\") (mut i64) (i64.const 0))",
            "    (global.set $stamp (i64.add (global.get $stamp) (local.get $budget)))\n",
        ),
        false => ("", ""),
    };
    let extra = format!("{extra}{stamp}");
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
    let (out, outl) = place("services/out/append");
    let (woke, wokel) = place("iso/turn/woke");
    let budget = r#"{"reason":"budget"}"#.len();
    let mut code = String::new();
    for (n, (ops, result, spin)) in turns.iter().enumerate() {
        code.push_str(&format!(
            "    (if (i32.eq (global.get $n) (i32.const {n})) (then\n"
        ));
        if *spin {
            code.push_str(&format!(
                "      (global.set $bump (i32.const 65536))
      (drop (call $read (i32.const {woke}) (i32.const {wokel}) (i32.const 24)))
      (if (i32.eq (i32.load (i32.const 28)) (i32.const {budget})) (then (return (i32.const 0))))\n"
            ));
        }
        for op in *ops {
            match op {
                Op::Write(path, json) => {
                    let (p, l) = place(path);
                    let (d, dl) = place(json);
                    code.push_str(&format!(
                        "      (call $wr (i32.const {p}) (i32.const {l}) (i32.const {d}) (i32.const {dl}))\n"
                    ));
                }
                Op::Echo(path) => {
                    let (p, l) = place(path);
                    code.push_str(&format!(
                        "      (global.set $bump (i32.const 65536))
      (if (i32.eqz (call $read (i32.const {p}) (i32.const {l}) (i32.const 24)))
        (then (drop (call $write (i32.const {out}) (i32.const {outl})
          (i32.load (i32.const 24)) (i32.load (i32.const 28)) (i32.const 40)))))\n"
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
  (func $script (param i64) (result i32)
{code}    (i32.const 1))
  (func (export "turn") (param $budget i64) (result i32)
    (local $result i32)
    (local.set $result (call $script (local.get $budget)))
{spend}    (local.get $result))
  {extra})"#
    )
}

/// [`scripted_ops`], exporting `turn_stamp`: each turn spends its whole
/// budget, after its operations (so they are stamped where it began).
/// Not split invariant: seek it, or restore it `until`, only to stamps at
/// turn boundaries.
fn scripted_stamped(turns: &[(&[Op], i32, bool)]) -> String {
    scripted_ops_with(turns, "", true)
}

fn none() -> serde_json::Value {
    serde_json::json!({})
}

// === 8. Incremental capture ===

/// Spec 16 test 8: the second checkpoint adds at most the counter pages and
/// the pages imports wrote, with and without the hint, under verification.
/// A capture that fails after `written_pages` loses no dirty page: the next
/// capture is complete under verification. An under-reporting hint is
/// caught.
#[tokio::test(flavor = "multi_thread")]
async fn incremental_capture_writes_only_changed_pages() {
    for (wat, hinted) in [(counter_wat(), true), (counter_nohint(), false)] {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_with(config(), ScriptedStdio::interactive());
        let mut mgmt = runtime
            .management_store(dir.path())
            .with_verification(true)
            .with_max_checkpoints(2);
        let inst = spawn(
            &mut mgmt,
            dir.path(),
            "held",
            &[("c", &wat, &["100000", "600000", "3000"], none())],
            &[],
            &[],
        )
        .await;
        turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
        let first = checkpoint(&mut mgmt, inst).await.unwrap();
        let before = names(&mut mgmt, "pages").await.len();
        let step = block_at(inst, "held/c", "step");
        put(&mut mgmt, &step, serde_json::json!({"budget": 150}))
            .await
            .unwrap();
        let second = checkpoint(&mut mgmt, inst).await.unwrap();
        let added = names(&mut mgmt, "pages").await.len() - before;
        // Pages 0 (state), 1 (replies), 2, 3 and 4 (counters) at most.
        assert!((1..=5).contains(&added), "{added} pages added");
        let pages = |entry: &Value| match field(entry, "memory/pages") {
            Some(Value::Map(pages)) => pages.len(),
            other => panic!("{other:?}"),
        };
        let one = entry(&mut mgmt, first, "held/c").await;
        let two = entry(&mut mgmt, second, "held/c").await;
        assert_eq!(field(&two, "memory/size"), Some(Value::Unsigned(8)));
        assert_eq!(field(&two, "stamp"), Some(Value::Unsigned(3150)));
        assert_eq!(pages(&one), pages(&two), "hinted {hinted}");

        // The bound refuses a third, after the Block was asked (and its
        // hint called); its reported pages stay dirty.
        put(&mut mgmt, &step, serde_json::json!({"budget": 40}))
            .await
            .unwrap();
        let refused = checkpoint(&mut mgmt, inst).await.unwrap_err();
        assert!(matches!(refused, Error::ResourceLimit { .. }), "{refused}");
        put_value(&mut mgmt, &format!("checkpoints/{first}"), Value::Null)
            .await
            .unwrap();
        // Complete under verification: the lost bits were kept.
        let third = checkpoint(&mut mgmt, inst).await.unwrap();
        let three = entry(&mut mgmt, third, "held/c").await;
        assert_eq!(field(&three, "stamp"), Some(Value::Unsigned(3190)));
        release(&mut mgmt, inst).await;
    }

    // A hint that under-reports a page fails the capture under
    // verification, naming the page; the Block keeps running.
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let mut mgmt = runtime.management_store(dir.path()).with_verification(true);
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[(
            "c",
            &counter_underreporting(),
            &["100000", "600000", "3000"],
            none(),
        )],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    checkpoint(&mut mgmt, inst).await.unwrap();
    put(
        &mut mgmt,
        &block_at(inst, "held/c", "step"),
        serde_json::json!({"budget": 3}),
    )
    .await
    .unwrap();
    let refused = checkpoint(&mut mgmt, inst).await.unwrap_err();
    assert!(
        matches!(&refused, Error::Conflict { message } if message.contains("under-reported page 2")),
        "{refused}"
    );
    let turn = get(&mut mgmt, &block_at(inst, "held/c", "turn"))
        .await
        .unwrap();
    assert_eq!(field(&turn, "status"), Some(Value::from("running")));
    release(&mut mgmt, inst).await;
}

// === 10. Retention ===

/// Spec 16 test 10: deleting a referenced page is `conflict`; releasing
/// every checkpoint leaves every page and blob unreferenced (each deletes).
/// (A capture's provisional references surviving a concurrent release is
/// covered by the archive's unit tests.)
#[tokio::test(flavor = "multi_thread")]
async fn released_checkpoints_release_their_pages() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let mut mgmt = runtime.management_store(dir.path());
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &counter_wat(), &["100000", "600000", "3000"], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    let a = checkpoint(&mut mgmt, inst).await.unwrap();
    put(
        &mut mgmt,
        &block_at(inst, "held/c", "step"),
        serde_json::json!({"budget": 10}),
    )
    .await
    .unwrap();
    let b = checkpoint(&mut mgmt, inst).await.unwrap();
    // The instance lists what was taken from it.
    let taken = get(
        &mut mgmt,
        &format!("instances/outstanding/{inst}/checkpoints"),
    )
    .await
    .unwrap();
    assert_eq!(
        field(&taken, &format!("{b}/path")),
        Some(Value::from(format!("checkpoints/{b}")))
    );
    assert_eq!(
        number(field(
            &get(&mut mgmt, &format!("checkpoints/{b}")).await.unwrap(),
            "parent"
        )),
        a
    );
    let page = names(&mut mgmt, "pages").await[0].clone();
    let refused = put_value(&mut mgmt, &format!("pages/{page}"), Value::Null)
        .await
        .unwrap_err();
    assert!(matches!(refused, Error::Conflict { .. }), "{refused}");
    // Releasing the instance releases none of its checkpoints.
    release(&mut mgmt, inst).await;
    assert!(get(&mut mgmt, &format!("checkpoints/{a}")).await.is_some());
    for id in [a, b] {
        put_value(&mut mgmt, &format!("checkpoints/{id}"), Value::Null)
            .await
            .unwrap();
    }
    for collection in ["pages", "blobs"] {
        for name in names(&mut mgmt, collection).await {
            put_value(&mut mgmt, &format!("{collection}/{name}"), Value::Null)
                .await
                .unwrap();
        }
        assert!(names(&mut mgmt, collection).await.is_empty());
    }
}

// === 17. Checkpointable modules ===

/// Spec 16 test 17: an unexported mutable global, a table write and an
/// importing start function each make the checkpoint write `conflict` with
/// the reason, and the Block keeps running; `turn` reads `checkpointable:
/// false` with the reason. A Block holding a live `iso/proc` child is
/// refused the same way.
#[tokio::test(flavor = "multi_thread")]
async fn non_checkpointable_modules_are_refused() {
    let stop: &[(&[(&str, &str)], i32)] = &[(&[], 3)];
    for (extra, reason) in [
        (
            "(global $hidden (mut i32) (i32.const 0))",
            "is not exported",
        ),
        (
            "(table 1 funcref) (func (table.set 0 (i32.const 0) (ref.null func)))",
            "changes a table",
        ),
        (
            "(func $s (drop (call $read (i32.const 0) (i32.const 0) (i32.const 0)))) (start $s)",
            "start function calls an import",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_with(config(), ScriptedStdio::interactive());
        let mut mgmt = runtime.management_store(dir.path());
        let inst = spawn(
            &mut mgmt,
            dir.path(),
            "held",
            &[("c", &scripted(stop, extra), &[], none())],
            &[],
            &[],
        )
        .await;
        let turn = turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
        assert_eq!(field(&turn, "checkpointable"), Some(Value::Bool(false)));
        assert!(
            matches!(field(&turn, "reason"), Some(Value::String(r)) if r.contains(reason)),
            "{turn:?}"
        );
        let refused = checkpoint(&mut mgmt, inst).await.unwrap_err();
        assert!(
            matches!(&refused, Error::Conflict { message } if message.contains(reason)),
            "{refused}"
        );
        let turn = get(&mut mgmt, &block_at(inst, "held/c", "turn"))
            .await
            .unwrap();
        assert_eq!(field(&turn, "status"), Some(Value::from("stopped")));
        release(&mut mgmt, inst).await;
    }

    // A live `iso/proc` child.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("kid.wasm"),
        wat::parse_str(scripted(&[], "")).unwrap(),
    )
    .unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let mut mgmt = runtime.management_store(dir.path());
    let kid = r#"{"assembly":"kid","blocks":{"k":"kid.wasm"},"public":"k"}"#;
    let parent = scripted(&[(&[("iso/proc", kid)], 3)], "");
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &parent, &[], serde_json::json!({"spawn": true}))],
        &[],
        &[],
    )
    .await;
    let turn = turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    assert_eq!(field(&turn, "checkpointable"), Some(Value::Bool(true)));
    let refused = checkpoint(&mut mgmt, inst).await.unwrap_err();
    assert!(
        matches!(&refused, Error::Conflict { message } if message.contains("iso/proc")),
        "{refused}"
    );
    release(&mut mgmt, inst).await;
}

// === 7. Restore is fresh ===

/// A guest whose data segment fills page 1, which its first turn zeroes,
/// growing its memory to 4 pages and writing page 3; it then stops.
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
    (i32.const 1)))"#;

/// Spec 16 test 7: the restored memory's size equals the checkpoint's,
/// every page absent from the map reads zero — the data segment's page
/// included — and the original instance is unaffected. (The fork's memory
/// is read by capturing it: its page map equals the original's.)
#[tokio::test(flavor = "multi_thread")]
async fn restore_is_fresh_and_zeroes_absent_pages() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let mut mgmt = runtime.management_store(dir.path());
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", ZEROER, &[], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    let id = checkpoint(&mut mgmt, inst).await.unwrap();
    let captured = entry(&mut mgmt, id, "held/c").await;
    assert_eq!(field(&captured, "memory/size"), Some(Value::Unsigned(4)));
    assert!(field(&captured, "memory/pages/1").is_none(), "{captured:?}");
    assert!(field(&captured, "memory/pages/3").is_some(), "{captured:?}");
    assert_eq!(
        field(&captured, "globals/n"),
        Some(Value::Map(BTreeMap::from([(
            "i32".to_string(),
            Value::Integer(1)
        )])))
    );

    let fork = restore(&mut mgmt, id, serde_json::json!({"start": "held"}))
        .await
        .unwrap();
    assert_ne!(fork, inst, "a restore is a fresh instance");
    assert_eq!(
        get(&mut mgmt, &format!("instances/outstanding/{fork}/paused")).await,
        Some(Value::Bool(true))
    );
    let turn = turn_when(&mut mgmt, fork, "held/c#2", |_| true).await;
    assert_eq!(field(&turn, "status"), Some(Value::from("stopped")));
    assert_eq!(number(field(&turn, "turns")), 1);
    let again = checkpoint(&mut mgmt, fork).await.unwrap();
    let recaptured = entry(&mut mgmt, again, "held/c#2").await;
    assert_eq!(field(&recaptured, "memory"), field(&captured, "memory"));
    assert_eq!(field(&recaptured, "globals"), field(&captured, "globals"));
    // The original: still stopped after its one turn.
    let original = get(&mut mgmt, &block_at(inst, "held/c", "turn"))
        .await
        .unwrap();
    assert_eq!(number(field(&original, "turns")), 1);
    assert_eq!(field(&original, "status"), Some(Value::from("stopped")));
    release(&mut mgmt, fork).await;
    release(&mut mgmt, inst).await;
}

// === 6. Checkpoint and restore continue a recorded run ===

/// Spec 16 test 6: record a run, checkpoint it at its stop (turn k),
/// and restore with `replay` from the cursor: the restored run consumes
/// the rest of the transcript without divergence.
#[tokio::test(flavor = "multi_thread")]
async fn checkpoint_and_restore_continue_the_recorded_run() {
    let dir = tempfile::tempdir().unwrap();
    let (transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = runtime
        .management_store(dir.path())
        .with_transcripts(provider);
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &counter_wat(), &["12000", "5", "3000"], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    let id = checkpoint(&mut mgmt, inst).await.unwrap();
    let captured = entry(&mut mgmt, id, "held/c").await;
    let cursor = number(field(&captured, "cursor/operations"));
    assert!(cursor > 0);
    put(
        &mut mgmt,
        &block_at(inst, "held/c", "turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    turn_when(&mut mgmt, inst, "held/c", status_is("finished")).await;
    release(&mut mgmt, inst).await;
    let recorded = ops_of(&transcripts, "held/c").await;
    assert!(recorded.len() as u64 > cursor);

    let fork = restore(
        &mut mgmt,
        id,
        serde_json::json!({"replay": {"held/c": "held/c"}}),
    )
    .await
    .unwrap();
    let status = tokio::time::timeout(
        Duration::from_secs(20),
        mgmt.read_detached(&at(&format!("instances/outstanding/{fork}/wait"))),
    )
    .await
    .expect("the replay ended")
    .unwrap()
    .unwrap();
    assert_eq!(
        field(status.as_value().unwrap(), "state"),
        Some(Value::from("stopped")),
        "{status:?}"
    );
    release(&mut mgmt, fork).await;
}

// === Restoring with `replay` and `until` ===

/// A recorded counter (transcript `held/c`, seeded) for restores that
/// replay `until` a point (spec 16, *Restoring*): stopped at its
/// breakpoint at 3000 (checkpoint `before`), stepped 1234 ticks to 4234
/// (checkpoint `after`, the straight run's state there, a random draw at
/// 4000 included), then resumed to its end at 12000.
struct Stepped {
    _runtime: Runtime,
    mgmt: ManagementStore,
    transcripts: Transcripts,
    before: u64,
    after: u64,
}

async fn record_stepped(dir: &std::path::Path) -> Stepped {
    let (transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 5 })
            .with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = runtime.management_store(dir).with_transcripts(provider);
    let inst = spawn(
        &mut mgmt,
        dir,
        "held",
        &[("c", &counter_wat(), &["12000", "5", "3000"], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    let before = checkpoint(&mut mgmt, inst).await.unwrap();
    put(
        &mut mgmt,
        &block_at(inst, "held/c", "step"),
        serde_json::json!({"budget": 1234}),
    )
    .await
    .unwrap();
    let after = checkpoint(&mut mgmt, inst).await.unwrap();
    put(
        &mut mgmt,
        &block_at(inst, "held/c", "turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    turn_when(&mut mgmt, inst, "held/c", status_is("finished")).await;
    release(&mut mgmt, inst).await;
    Stepped {
        _runtime: runtime,
        mgmt,
        transcripts,
        before,
        after,
    }
}

/// The key of instance `inst`'s one Block.
async fn only_block(mgmt: &mut ManagementStore, inst: u64) -> String {
    let keys = names(mgmt, &format!("instances/outstanding/{inst}/blocks")).await;
    assert_eq!(keys.len(), 1, "{keys:?}");
    PathComponent::key_of(&keys[0]).map_or_else(|| keys[0].clone(), |key| key.to_string())
}

/// Restore checkpoint `id` held, its Block replaying `held/c` until
/// `until`: the fork and its Block's key.
async fn fork_until(
    mgmt: &mut ManagementStore,
    id: u64,
    until: serde_json::Value,
) -> Result<(u64, String), Error> {
    let fork = restore(
        mgmt,
        id,
        serde_json::json!({
            "start": "held",
            "replay": {"held/c": {"transcript": "held/c", "until": until}},
        }),
    )
    .await?;
    Ok((fork, only_block(mgmt, fork).await))
}

/// Once the fork's Block reports `stamp`, a checkpoint of the fork (the
/// capture is answered where the Block waits, held): its id.
async fn landed(mgmt: &mut ManagementStore, fork: u64, key: &str, stamp: u64) -> u64 {
    turn_when(mgmt, fork, key, |turn| {
        field(turn, "stamp") == Some(Value::Unsigned(stamp))
    })
    .await;
    checkpoint(mgmt, fork).await.unwrap()
}

/// [`landed`], and the Block's memory and globals there.
async fn landed_image(
    mgmt: &mut ManagementStore,
    fork: u64,
    key: &str,
    stamp: u64,
) -> (Value, Value) {
    let id = landed(mgmt, fork, key, stamp).await;
    image(mgmt, id, key).await
}

/// Where Block `key`'s seeded sources stand in checkpoint `id`: its
/// entropy stream and its clock's tick count.
async fn sources(mgmt: &mut ManagementStore, id: u64, key: &str) -> (Value, Value) {
    let entry = entry(mgmt, id, key).await;
    (
        field(&entry, "iso/sources/entropy").unwrap(),
        field(&entry, "iso/sources/clock_ticks").unwrap(),
    )
}

/// `count` and `hash`, observed in place.
async fn count_and_hash(mgmt: &mut ManagementStore, inst: u64, key: &str) -> (u64, Value) {
    let count = observe(mgmt, inst, key, "count").await.unwrap();
    let hash = observe(mgmt, inst, key, "hash").await.unwrap().unwrap();
    (number(count), hash)
}

/// Spec 16, *Restoring*: a held restore whose Block replays `until` a
/// stamp lands at exactly that stamp and stays held there. Its memory and
/// globals equal the straight run's at that stamp (checkpoint `after`),
/// and observation at the landing reads what the straight run's state
/// reads (a held fork of `after`).
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_replays_until_a_stamp_and_lands_there() {
    let dir = tempfile::tempdir().unwrap();
    let Stepped {
        _runtime,
        mut mgmt,
        before,
        after,
        ..
    } = record_stepped(dir.path()).await;
    let straight = image(&mut mgmt, after, "held/c").await;
    let (fork, key) = fork_until(&mut mgmt, before, serde_json::json!({"stamp": 4234}))
        .await
        .unwrap();
    let id = landed(&mut mgmt, fork, &key, 4234).await;
    assert_eq!(image(&mut mgmt, id, &key).await, straight);
    // Its seeded sources stand where the straight run's do.
    assert_eq!(
        sources(&mut mgmt, id, &key).await,
        sources(&mut mgmt, after, "held/c").await
    );
    assert_eq!(
        get(&mut mgmt, &format!("instances/outstanding/{fork}/paused")).await,
        Some(Value::Bool(true))
    );
    let landed = count_and_hash(&mut mgmt, fork, &key).await;
    assert_eq!(landed.0, 4234);
    let reference = restore(&mut mgmt, after, serde_json::json!({"start": "held"}))
        .await
        .unwrap();
    let reference_key = only_block(&mut mgmt, reference).await;
    assert_eq!(
        count_and_hash(&mut mgmt, reference, &reference_key).await,
        landed
    );
    release(&mut mgmt, reference).await;
    release(&mut mgmt, fork).await;
}

/// Once a fork's `until` landing is readable (its `turn` reads the stamp
/// there), the Block no longer counts as replaying: a capture ordered then
/// is taken, never refused — at a turn boundary and inside a split turn.
/// The runtime's landing hook holds each fork between its landing being
/// reported and the landing itself, so the capture arrives in that window
/// every time.
#[tokio::test(flavor = "multi_thread")]
async fn a_landing_readable_is_capturable_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let (entered, release_hook) = (
        Arc::new(tokio::sync::Semaphore::new(0)),
        Arc::new(tokio::sync::Semaphore::new(0)),
    );
    let hook: featherweight_runtime::LandingHook = {
        let (entered, release_hook) = (entered.clone(), release_hook.clone());
        Arc::new(move |_: &str| {
            let (entered, release_hook) = (entered.clone(), release_hook.clone());
            Box::pin(async move {
                entered.add_permits(1);
                release_hook.acquire().await.unwrap().forget();
            })
        })
    };
    let (_transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 5 })
            .with_transcripts(TranscriptMode::Record(provider.clone()))
            .with_landing_hook(hook),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = runtime
        .management_store(dir.path())
        .with_transcripts(provider);
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &counter_wat(), &["12000", "5", "3000"], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    let before = checkpoint(&mut mgmt, inst).await.unwrap();
    put(
        &mut mgmt,
        &block_at(inst, "held/c", "turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    turn_when(&mut mgmt, inst, "held/c", status_is("finished")).await;
    release(&mut mgmt, inst).await;
    // 5000 ends a recorded turn; 4234 splits one.
    for stamp in [5000, 4234] {
        let (fork, key) = fork_until(&mut mgmt, before, serde_json::json!({"stamp": stamp}))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), entered.acquire())
            .await
            .expect("the fork reached its landing")
            .unwrap()
            .forget();
        let turn = get(&mut mgmt, &block_at(fork, &key, "turn")).await.unwrap();
        assert_eq!(field(&turn, "stamp"), Some(Value::Unsigned(stamp)));
        // In the window: `paused true` (which a capture's check shares) is
        // taken, the fork's management hold already being held.
        put(
            &mut mgmt,
            &format!("instances/outstanding/{fork}/paused"),
            serde_json::json!(true),
        )
        .await
        .unwrap_or_else(|e| panic!("{stamp}: refused at the landing: {e}"));
        // And a capture ordered there is taken once the fork lands.
        let capture = {
            let mut mgmt = mgmt.clone();
            tokio::spawn(async move { checkpoint(&mut mgmt, fork).await })
        };
        release_hook.add_permits(1);
        let id = capture.await.unwrap().expect("a landed fork is capturable");
        let held = entry(&mut mgmt, id, &key).await;
        assert_eq!(number(field(&held, "stamp")), stamp);
        release(&mut mgmt, fork).await;
    }
}

/// A fork's `turn` reads its checkpoint's `time`, stamp and status from
/// the moment the restore answers — before its driver applies the
/// checkpoint, which the runtime's restore hook holds off here — and the
/// same once it has.
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_reads_its_checkpoint_from_the_restore_on() {
    let dir = tempfile::tempdir().unwrap();
    let (entered, release_hook) = (
        Arc::new(tokio::sync::Semaphore::new(0)),
        Arc::new(tokio::sync::Semaphore::new(0)),
    );
    let hook: featherweight_runtime::LandingHook = {
        let (entered, release_hook) = (entered.clone(), release_hook.clone());
        Arc::new(move |_: &str| {
            let (entered, release_hook) = (entered.clone(), release_hook.clone());
            Box::pin(async move {
                entered.add_permits(1);
                release_hook.acquire().await.unwrap().forget();
            })
        })
    };
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 5 })
            .with_restore_hook(hook),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = runtime.management_store(dir.path());
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        // It reads its clock every 500 ticks, and stops at 3000.
        &[("c", &units_wat(), &["1000000", "10", "3000"], none())],
        &[],
        &[],
    )
    .await;
    let original = turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    let read = |turn: &Value| {
        (
            field(turn, "time"),
            field(turn, "stamp"),
            field(turn, "status"),
        )
    };
    let expected = read(&original);
    assert!(number(field(&original, "time")) > 0, "{original:?}");
    assert_eq!(ticks_of(&original), 3000);
    let id = checkpoint(&mut mgmt, inst).await.unwrap();
    release(&mut mgmt, inst).await;
    let fork = restore(&mut mgmt, id, serde_json::json!({})).await.unwrap();
    let key = only_block(&mut mgmt, fork).await;
    tokio::time::timeout(Duration::from_secs(10), entered.acquire())
        .await
        .expect("the fork's driver started")
        .unwrap()
        .forget();
    // Held off before the checkpoint is applied.
    let turn = get(&mut mgmt, &block_at(fork, &key, "turn")).await.unwrap();
    assert_eq!(read(&turn), expected, "{turn:?}");
    release_hook.add_permits(1);
    // Applied: its stop hold keeps it there, reading the same.
    let turn = turn_when(&mut mgmt, fork, &key, |turn| {
        field(turn, "held") == Some(Value::Bool(true))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    let turn = get(&mut mgmt, &block_at(fork, &key, "turn"))
        .await
        .unwrap_or(turn);
    assert_eq!(read(&turn), expected, "{turn:?}");
    // Released, its clock reads on from there.
    put(
        &mut mgmt,
        &block_at(fork, &key, "turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    let on = turn_when(&mut mgmt, fork, &key, |turn| ticks_of(turn) > 3500).await;
    assert!(
        number(field(&on, "time")) > number(expected.0.clone()),
        "{on:?}"
    );
    release(&mut mgmt, fork).await;
}

/// Spec 16, *Restoring*: the same with an operation horizon, the straight
/// run's own cursor at `after`. Restored running instead, the fork hands
/// off live there and runs on to the recorded run's end.
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_replays_until_an_operation_and_lands_there() {
    let dir = tempfile::tempdir().unwrap();
    let Stepped {
        _runtime,
        mut mgmt,
        before,
        after,
        ..
    } = record_stepped(dir.path()).await;
    let cursor = number(field(
        &entry(&mut mgmt, after, "held/c").await,
        "cursor/operations",
    ));
    let straight = image(&mut mgmt, after, "held/c").await;
    let until = serde_json::json!({"operations": cursor});
    let (fork, key) = fork_until(&mut mgmt, before, until.clone()).await.unwrap();
    let id = landed(&mut mgmt, fork, &key, 4234).await;
    assert_eq!(image(&mut mgmt, id, &key).await, straight);
    // Its seeded sources stand where the straight run's do: the
    // checkpoint's, fast-forwarded past the replayed operations.
    assert_eq!(
        sources(&mut mgmt, id, &key).await,
        sources(&mut mgmt, after, "held/c").await
    );
    assert_ne!(
        sources(&mut mgmt, before, "held/c").await,
        sources(&mut mgmt, after, "held/c").await
    );
    assert_eq!(count_and_hash(&mut mgmt, fork, &key).await.0, 4234);
    release(&mut mgmt, fork).await;

    let running = restore(
        &mut mgmt,
        before,
        serde_json::json!({"replay": {"held/c": {"transcript": "held/c", "until": until}}}),
    )
    .await
    .unwrap();
    let key = only_block(&mut mgmt, running).await;
    let turn = turn_when(&mut mgmt, running, &key, status_is("finished")).await;
    assert_eq!(number(field(&turn, "stamp")), 12000);
    release(&mut mgmt, running).await;
}

/// Spec 16, *Restoring* and *Seek to a unit*: an `until` stamp inside a
/// recorded turn (the step from 3000 to 4234) splits it, and the fork
/// lands at the stamp with the state a straight run stepped there has (a
/// held fork of `before`, stepped 500 ticks live).
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_until_inside_a_turn_splits_it() {
    let dir = tempfile::tempdir().unwrap();
    let Stepped {
        _runtime,
        mut mgmt,
        before,
        ..
    } = record_stepped(dir.path()).await;
    let (fork, key) = fork_until(&mut mgmt, before, serde_json::json!({"stamp": 3500}))
        .await
        .unwrap();
    let id = landed(&mut mgmt, fork, &key, 3500).await;
    let split = image(&mut mgmt, id, &key).await;
    // Inside a turn the fork stands at no point of the transcript: its
    // checkpoint holds no cursor, so no replay continues from it.
    assert_eq!(field(&entry(&mut mgmt, id, &key).await, "cursor"), None);
    let landed = count_and_hash(&mut mgmt, fork, &key).await;
    assert_eq!(landed.0, 3500);

    let stepped = restore(&mut mgmt, before, serde_json::json!({"start": "held"}))
        .await
        .unwrap();
    let stepped_key = only_block(&mut mgmt, stepped).await;
    put(
        &mut mgmt,
        &block_at(stepped, &stepped_key, "step"),
        serde_json::json!({"budget": 500}),
    )
    .await
    .unwrap();
    assert_eq!(
        landed_image(&mut mgmt, stepped, &stepped_key, 3500).await,
        split
    );
    assert_eq!(
        count_and_hash(&mut mgmt, stepped, &stepped_key).await,
        landed
    );
    release(&mut mgmt, stepped).await;
    release(&mut mgmt, fork).await;
}

/// Spec 16, *Restoring*: an `until` before the checkpoint's own cursor or
/// stamp, or past the transcript's end, is `conflict`; a malformed
/// `replay` entry or `until` is `invalid_argument`. Each is refused at the
/// restore write.
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_refuses_an_until_it_cannot_reach() {
    let dir = tempfile::tempdir().unwrap();
    let Stepped {
        _runtime,
        mut mgmt,
        transcripts,
        before,
        ..
    } = record_stepped(dir.path()).await;
    let cursor = number(field(
        &entry(&mut mgmt, before, "held/c").await,
        "cursor/operations",
    ));
    let total = ops_of(&transcripts, "held/c").await.len() as u64;
    for until in [
        serde_json::json!({"operations": cursor - 1}),
        serde_json::json!({"operations": total + 1}),
        serde_json::json!({"stamp": 2999}),
        serde_json::json!({"stamp": 12001}),
    ] {
        let refused = fork_until(&mut mgmt, before, until.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, Error::Conflict { message } if message.contains("until")),
            "{until}: {refused}"
        );
    }
    let entry_with =
        |until: serde_json::Value| serde_json::json!({"transcript": "held/c", "until": until});
    for malformed in [
        entry_with(serde_json::json!(5)),
        entry_with(serde_json::json!({})),
        entry_with(serde_json::json!({"operations": -1})),
        entry_with(serde_json::json!({"operations": "5"})),
        entry_with(serde_json::json!({"operations": 1, "stamp": 1})),
        entry_with(serde_json::json!({"ticks": 5})),
        serde_json::json!(5),
        serde_json::json!({"until": {"stamp": 3500}}),
        serde_json::json!({"transcript": "held/c", "from": 0}),
    ] {
        let refused = restore(
            &mut mgmt,
            before,
            serde_json::json!({"replay": {"held/c": malformed.clone()}}),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(refused, Error::InvalidArgument { .. }),
            "{malformed}: {refused}"
        );
    }
}

// === 9. Checkpoints are values ===

/// Spec 16 test 9: export a checkpoint with its pages and blobs, import
/// them into a second runtime that has never seen the definition or the
/// artifact, restore, and read the same `count` and `hash`.
#[tokio::test(flavor = "multi_thread")]
async fn checkpoints_round_trip_between_processes() {
    let seeded = || config().with_determinism(Determinism::Seeded { seed: 11 });
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(seeded(), ScriptedStdio::interactive());
    let mut source = runtime.management_store(dir.path());
    let inst = spawn(
        &mut source,
        dir.path(),
        "held",
        &[("c", &counter_wat(), &["100000", "600000"], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut source, inst, "held/c", status_is("idle")).await;
    let id = checkpoint(&mut source, inst).await.unwrap();
    let value = get(&mut source, &format!("checkpoints/{id}"))
        .await
        .unwrap();
    // Each answer from a fork of its own: an idle counter answers its
    // first Request at the boundary it was captured at (later ones at a
    // tick the Request's arrival decides).
    let mut answers = Vec::new();
    for leaf in ["count", "hash"] {
        let fork = restore(&mut source, id, none()).await.unwrap();
        answers.push(
            get(
                &mut source,
                &format!("instances/outstanding/{fork}/store/{leaf}"),
            )
            .await,
        );
        release(&mut source, fork).await;
    }
    assert_eq!(answers[0], Some(Value::Integer(5000)));

    // Another runtime, another directory: nothing but the values.
    let elsewhere = tempfile::tempdir().unwrap();
    let other = runtime_with(seeded(), ScriptedStdio::interactive());
    let mut target = other.management_store(elsewhere.path());
    let mut items = Vec::new();
    collect_links(&value, &mut items);
    assert!(items.len() > 2, "{items:?}");
    for item in &items {
        let (collection, _) = item.split_once('/').unwrap();
        let bytes = get(&mut source, item).await.unwrap();
        let written = put_value(&mut target, collection, bytes).await.unwrap();
        assert_eq!(written.to_string(), *item);
    }
    // A checkpoint naming a missing item is refused, naming it.
    let imported = put_value(&mut target, "checkpoints", value.clone())
        .await
        .unwrap();
    assert_eq!(imported, path!("checkpoints/0"));
    for (leaf, answer) in ["count", "hash"].iter().zip(answers) {
        let fork = restore(&mut target, 0, none()).await.unwrap();
        assert_eq!(
            get(
                &mut target,
                &format!("instances/outstanding/{fork}/store/{leaf}")
            )
            .await,
            answer,
            "{leaf}"
        );
        release(&mut target, fork).await;
    }
    release(&mut source, inst).await;

    // Under another determinism the checkpoint does not restore.
    let live = runtime_with(config(), ScriptedStdio::interactive());
    let mut live_mgmt = live.management_store(elsewhere.path());
    for item in &items {
        let (collection, _) = item.split_once('/').unwrap();
        let bytes = get(&mut target, item).await.unwrap();
        put_value(&mut live_mgmt, collection, bytes).await.unwrap();
    }
    put_value(&mut live_mgmt, "checkpoints", value)
        .await
        .unwrap();
    let refused = restore(&mut live_mgmt, 0, none()).await.unwrap_err();
    assert!(matches!(refused, Error::Conflict { .. }), "{refused}");
}

/// Every page and blob path a value's References name.
fn collect_links(value: &Value, out: &mut Vec<String>) {
    if let Some(link) = Reference::from_value(value) {
        if (link.path.starts_with("pages/") || link.path.starts_with("blobs/"))
            && !out.contains(&link.path)
        {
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

// === 21. Time and entropy ===

/// Spec 16 test 21: under `Live`, a captured deadline fires after its
/// remaining span, not the whole span, and the restored clock is past the
/// captured instant. Under `Seeded`, a restored instance run live gives the
/// same transcript tail as the original continuing.
#[tokio::test(flavor = "multi_thread")]
async fn time_and_entropy_continue_across_restore() {
    // Live: idle with a 4 s deadline, captured 2 s in. The margins are
    // wide on purpose, for a loaded machine: the capture has 2 s to come
    // before the deadline, and the fork 2 s beyond the remaining span to
    // restore and wake before it has waited the whole span.
    let span = Duration::from_millis(4000);
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let mut mgmt = runtime.management_store(dir.path());
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &counter_wat(), &["100000", "4000"], none())],
        &[],
        &[],
    )
    .await;
    let idle = turn_when(&mut mgmt, inst, "held/c", status_is("idle")).await;
    tokio::time::sleep(span / 2).await;
    let id = checkpoint(&mut mgmt, inst).await.unwrap();
    let captured = entry(&mut mgmt, id, "held/c").await;
    let monotonic = number(field(&captured, "iso/clock/monotonic_ns"));
    let deadline = number(field(&captured, "wake/deadline/monotonic_ns"));
    assert!(deadline > monotonic, "{captured:?}");
    let started = std::time::Instant::now();
    let fork = restore(&mut mgmt, id, none()).await.unwrap();
    let turns = number(field(&idle, "turns"));
    turn_when(&mut mgmt, fork, "held/c#2", |t| {
        number(field(t, "turns")) > turns
    })
    .await;
    let woke = started.elapsed();
    assert!(
        woke < span,
        "the restored deadline waited {woke:?}, the whole span"
    );
    release(&mut mgmt, fork).await;
    release(&mut mgmt, inst).await;

    // Seeded: the tail of the original's transcript after the cursor is
    // the fork's.
    let dir = tempfile::tempdir().unwrap();
    let (transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 3 })
            .with_transcripts(TranscriptMode::Record(provider)),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = runtime.management_store(dir.path());
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &counter_wat(), &["12000", "5", "3000"], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    let id = checkpoint(&mut mgmt, inst).await.unwrap();
    let cursor = number(field(
        &entry(&mut mgmt, id, "held/c").await,
        "cursor/operations",
    ));
    let resume = serde_json::json!({"resume": true});
    put(&mut mgmt, &block_at(inst, "held/c", "turn"), resume.clone())
        .await
        .unwrap();
    turn_when(&mut mgmt, inst, "held/c", status_is("finished")).await;
    let fork = restore(&mut mgmt, id, none()).await.unwrap();
    put(&mut mgmt, &block_at(fork, "held/c#2", "turn"), resume)
        .await
        .unwrap();
    turn_when(&mut mgmt, fork, "held/c#2", status_is("finished")).await;
    release(&mut mgmt, fork).await;
    release(&mut mgmt, inst).await;
    drop(mgmt);
    drop(runtime);
    let original = ops_of(&transcripts, "held/c").await;
    let tail = ops_of(&transcripts, "held/c#2").await;
    // A Block captured stopped continues, once resumed, as the original
    // did (`budget`): only one captured running turns for `restore`.
    assert_eq!(
        field(&tail[0], "woke/reason"),
        Some(Value::from("budget")),
        "{:?}",
        tail[0]
    );
    assert_eq!(original[cursor as usize..].to_vec(), tail);
}

// === 22, 29. Effects ===

/// A host store whose `log` is a checkpoint-safe sink: write-only, class
/// `observation`, always acknowledged.
struct Sink;

impl structfs_core_store::DetachedReader for Sink {
    fn read_detached(
        &mut self,
        from: &Path,
    ) -> structfs_core_store::DetachedFuture<Option<Record>> {
        let descriptor = || {
            structfs_serde_store::json_to_value(serde_json::json!({
                "readable": false, "writable": true, "blocking": false,
                "consuming": false, "class": "observation", "template": "log",
            }))
            .unwrap()
        };
        let parts: Vec<&str> = from.iter().collect();
        let found = match parts.as_slice() {
            ["meta"] => Some(Value::Map(BTreeMap::from([(
                "log".to_string(),
                descriptor(),
            )]))),
            ["meta", "log"] => Some(descriptor()),
            _ => None,
        };
        Box::pin(async move { Ok(found.map(Record::parsed)) })
    }
}

impl structfs_core_store::DetachedWriter for Sink {
    fn write_detached(
        &mut self,
        to: &Path,
        _: Record,
    ) -> structfs_core_store::DetachedFuture<Path> {
        let to = to.clone();
        Box::pin(async move { Ok(to) })
    }
}

/// A management store offering `out` (a plain host store) and `sink`, and
/// an instance of a Block that writes through both, then idles.
async fn effectful(dir: &std::path::Path, runtime: &Runtime) -> (ManagementStore, u64) {
    let imports = HashMap::from([
        (
            "out".to_string(),
            host_store(structfs_core_store::MemoryStore::new()),
        ),
        (
            "sink".to_string(),
            featherweight_runtime::async_host_store(Sink).with_meta_lens(),
        ),
    ]);
    let mut mgmt = runtime.management_store(dir).with_imports(imports);
    let wat = scripted(
        &[(
            &[("services/out/x", "1"), ("services/sink/log", "\"hi\"")],
            1,
        )],
        "",
    );
    let inst = spawn(
        &mut mgmt,
        dir,
        "held",
        &[("c", &wat, &[], none())],
        &["c:/services/out -> $out", "c:/services/sink -> $sink"],
        &["out", "sink"],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("idle")).await;
    (mgmt, inst)
}

/// Spec 16 test 22: a checkpoint of a Block that wrote through a
/// non-resumable host mount restores `held` freely; it refuses a `running`
/// restore (`conflict`, naming the mount) without `accept` and allows one
/// with it. Writes through a sink are not listed.
#[tokio::test(flavor = "multi_thread")]
async fn restore_accepts_or_refuses_effects() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let (mut mgmt, inst) = effectful(dir.path(), &runtime).await;
    let id = checkpoint(&mut mgmt, inst).await.unwrap();
    let captured = entry(&mut mgmt, id, "held/c").await;
    assert_eq!(
        field(&captured, "effects"),
        Some(Value::Array(vec![Value::from("services/out")]))
    );
    let refused = restore(&mut mgmt, id, none()).await.unwrap_err();
    assert!(
        matches!(&refused, Error::Conflict { message } if message.contains("services/out")),
        "{refused}"
    );
    let held = restore(&mut mgmt, id, serde_json::json!({"start": "held"}))
        .await
        .unwrap();
    let running = restore(
        &mut mgmt,
        id,
        serde_json::json!({"accept": ["services/out"]}),
    )
    .await
    .unwrap();
    for fork in [held, running, inst] {
        release(&mut mgmt, fork).await;
    }
}

/// Spec 16 test 29: a fork restored held with unaccepted `effects` refuses
/// `paused false` (`conflict`), then releases after `write <inst>/accept
/// [mount]`.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_fork_accepts_effects_later() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let (mut mgmt, inst) = effectful(dir.path(), &runtime).await;
    let id = checkpoint(&mut mgmt, inst).await.unwrap();
    let fork = restore(&mut mgmt, id, serde_json::json!({"start": "held"}))
        .await
        .unwrap();
    let paused = format!("instances/outstanding/{fork}/paused");
    let refused = put(&mut mgmt, &paused, serde_json::json!(false))
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, Error::Conflict { message } if message.contains("services/out")),
        "{refused}"
    );
    let accept = format!("instances/outstanding/{fork}/accept");
    put(&mut mgmt, &accept, serde_json::json!(["services/out"]))
        .await
        .unwrap();
    assert_eq!(
        get(&mut mgmt, &accept).await,
        Some(Value::Array(vec![Value::from("services/out")]))
    );
    put(&mut mgmt, &paused, serde_json::json!(false))
        .await
        .unwrap();
    assert_eq!(get(&mut mgmt, &paused).await, Some(Value::Bool(false)));
    assert!(matches!(
        put(&mut mgmt, &accept, serde_json::json!("services/out")).await,
        Err(Error::InvalidArgument { .. })
    ));
    release(&mut mgmt, fork).await;
    release(&mut mgmt, inst).await;
}

// === 16. The network ===

/// A Block's view of the network, resumable: a seek's feed, and a
/// checkpoint's export and import.
/// A Block's network view; with `false`, it keeps no state across a
/// checkpoint (its `export` answers none), so only what a replay showed it
/// reconciles.
struct NetView(structfs_net::Resume<structfs_net::MemoryNetwork>, bool);

impl featherweight_runtime::SeekResume for NetView {
    /// A replay that hands off shows its view what it replayed (as `fw`'s
    /// network grant does).
    fn replayed(&self, operation: featherweight_runtime::Replayed<'_>) {
        let value = |record: &Record| record.as_value().cloned();
        match operation {
            featherweight_runtime::Replayed::Read { path, answer } => {
                let found = answer.as_ref().ok().and_then(|found| found.as_ref());
                self.0.observe_read(path, found.and_then(value).as_ref());
            }
            featherweight_runtime::Replayed::Write { path, data, answer } => {
                if let Some(request) = value(data) {
                    self.0.observe_write(path, &request, answer.as_ref().ok());
                }
            }
            _ => {}
        }
    }

    fn resume(&self) -> structfs_core_store::DetachedFuture<()> {
        let resume = self.0.resume();
        Box::pin(async move {
            resume.await;
            Ok(())
        })
    }

    fn export(&self) -> structfs_core_store::DetachedFuture<Option<Value>> {
        let export = self.0.export();
        let exports = self.1;
        Box::pin(async move {
            let state = export.await?;
            Ok(exports.then_some(state))
        })
    }

    fn import(&self, state: &Value) -> Result<(), Error> {
        self.0.import(state)
    }
}

type Views = Arc<Mutex<HashMap<String, structfs_net::Resume<structfs_net::MemoryNetwork>>>>;

/// An instanced network import: each Block gets its own view of its own
/// in-memory network, kept in `views` by transcript key.
fn network(views: &Views) -> HostStore {
    network_with(views, true)
}

/// [`network`], its views exporting their state or not.
fn network_with(views: &Views, exports: bool) -> HostStore {
    let views = views.clone();
    featherweight_runtime::instanced_host_store(move |_, key| {
        let view = structfs_net::Resume::new(structfs_net::MemoryNetwork::new());
        views.lock().unwrap().insert(key.to_string(), view.clone());
        Ok(featherweight_runtime::resumable_host_store(
            view.clone(),
            Arc::new(NetView(view, exports)),
        ))
    })
}

async fn net_read(views: &Views, key: &str, at: &str) -> Option<Value> {
    let mut view = views.lock().unwrap()[key].clone();
    view.read_detached(&Path::parse(at).unwrap())
        .await
        .unwrap()
        .map(|record| record.as_value().unwrap().clone())
}

/// Spec 16 test 16: a Block holds a listener and a connection on
/// `MemoryNetwork`. After a `running` restore, the connection reads
/// `reset`, the listener is re-bound at its port, and new ids follow the
/// held ones. A `held` restore reconciles nothing until released.
#[tokio::test(flavor = "multi_thread")]
async fn restore_reconciles_the_network() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let views: Views = Arc::default();
    let mut mgmt = runtime
        .management_store(dir.path())
        .with_imports(HashMap::from([("net".to_string(), network(&views))]));
    let wat = scripted(
        &[(
            &[
                ("services/net/tcp/listen", r#"{"port":80}"#),
                ("services/net/tcp/connect", r#"{"to":"127.0.0.1:80"}"#),
            ],
            3,
        )],
        "",
    );
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &wat, &[], none())],
        &["c:/services/net -> $net"],
        &["net"],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    assert!(net_read(&views, "held/c", "tcp/conns/0").await.is_some());
    let id = checkpoint(&mut mgmt, inst).await.unwrap();
    let captured = entry(&mut mgmt, id, "held/c").await;
    assert!(
        matches!(field(&captured, "providers"), Some(Value::Map(p)) if p.contains_key("services/net")),
        "{captured:?}"
    );
    // A resumable mount is no effect.
    assert_eq!(field(&captured, "effects"), Some(Value::Array(vec![])));

    let fork = restore(&mut mgmt, id, none()).await.unwrap();
    turn_when(&mut mgmt, fork, "held/c#2", |_| true).await;
    // The fork is stopped (its stop hold), but live: reconciled.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while net_read(&views, "held/c#2", "tcp/listeners/0/state").await
        != Some(Value::from("listening"))
    {
        assert!(tokio::time::Instant::now() < deadline, "never reconciled");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        net_read(&views, "held/c#2", "tcp/listeners/0/local").await,
        Some(Value::from("0.0.0.0:80"))
    );
    assert_eq!(
        net_read(&views, "held/c#2", "tcp/conns/0/state").await,
        Some(Value::from("reset"))
    );
    let mut view = views.lock().unwrap()["held/c#2"].clone();
    let next = view
        .write_detached(
            &path!("tcp/connect"),
            Record::parsed(
                structfs_serde_store::json_to_value(serde_json::json!({"to": "127.0.0.1:80"}))
                    .unwrap(),
            ),
        )
        .await
        .unwrap();
    assert_eq!(next, path!("tcp/conns/1"));

    // Held: nothing reconciles until the release.
    let held = restore(&mut mgmt, id, serde_json::json!({"start": "held"}))
        .await
        .unwrap();
    turn_when(&mut mgmt, held, "held/c#3", |_| true).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(net_read(&views, "held/c#3", "tcp/listeners/0").await, None);
    // Released, its stop hold keeps it held; resumed, it goes live.
    put(
        &mut mgmt,
        &format!("instances/outstanding/{held}/paused"),
        serde_json::json!(false),
    )
    .await
    .unwrap();
    put(
        &mut mgmt,
        &block_at(held, "held/c#3", "turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while net_read(&views, "held/c#3", "tcp/listeners/0/state").await
        != Some(Value::from("listening"))
    {
        assert!(tokio::time::Instant::now() < deadline, "never reconciled");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    for id in [held, fork, inst] {
        release(&mut mgmt, id).await;
    }
}

/// Spec 16, *Restoring*: a held restore whose Block replays `until` a
/// point hands off there but goes live only at its release, as any held
/// fork does. The Block listens, stops (the checkpoint), connects in the
/// replayed turn and stops again (the `until`): held at the landing,
/// nothing is reconciled; released and resumed, the listener is re-bound
/// and the connection the replay made reads `reset`.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_restore_until_reconciles_nothing_until_released() {
    let dir = tempfile::tempdir().unwrap();
    let (_transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let views: Views = Arc::default();
    let mut mgmt = runtime
        .management_store(dir.path())
        .with_imports(HashMap::from([("net".to_string(), network(&views))]))
        .with_transcripts(provider);
    let wat = scripted(
        &[
            (&[("services/net/tcp/listen", r#"{"port":80}"#)], 3),
            (
                &[("services/net/tcp/connect", r#"{"to":"127.0.0.1:80"}"#)],
                3,
            ),
        ],
        "",
    );
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &wat, &[], none())],
        &["c:/services/net -> $net"],
        &["net"],
    )
    .await;
    let turns_are = |n: u64| move |turn: &Value| number(field(turn, "turns")) == n;
    turn_when(&mut mgmt, inst, "held/c", turns_are(1)).await;
    let listening = checkpoint(&mut mgmt, inst).await.unwrap();
    let resume = |inst: u64, key: &str| {
        (
            block_at(inst, key, "turn"),
            serde_json::json!({"resume": true}),
        )
    };
    let (at, body) = resume(inst, "held/c");
    put(&mut mgmt, &at, body).await.unwrap();
    turn_when(&mut mgmt, inst, "held/c", turns_are(2)).await;
    let connected = checkpoint(&mut mgmt, inst).await.unwrap();
    let until = number(field(
        &entry(&mut mgmt, connected, "held/c").await,
        "cursor/operations",
    ));
    release(&mut mgmt, inst).await;

    let (fork, key) = fork_until(
        &mut mgmt,
        listening,
        serde_json::json!({"operations": until}),
    )
    .await
    .unwrap();
    turn_when(&mut mgmt, fork, &key, turns_are(2)).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(net_read(&views, &key, "tcp/listeners/0").await, None);
    assert_eq!(net_read(&views, &key, "tcp/conns/0").await, None);
    put(
        &mut mgmt,
        &format!("instances/outstanding/{fork}/paused"),
        serde_json::json!(false),
    )
    .await
    .unwrap();
    let (at, body) = resume(fork, &key);
    put(&mut mgmt, &at, body).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while net_read(&views, &key, "tcp/listeners/0/state").await != Some(Value::from("listening")) {
        assert!(tokio::time::Instant::now() < deadline, "never reconciled");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        net_read(&views, &key, "tcp/conns/0/state").await,
        Some(Value::from("reset"))
    );
    release(&mut mgmt, fork).await;
}

/// Each Block's `services/out` log, by transcript key: what its
/// [`Op::Echo`]s read.
type Outs = Arc<Mutex<HashMap<String, HostStore>>>;

/// An instanced `out` import: a log of its own for each Block.
fn out_import(outs: &Outs) -> HostStore {
    let outs = outs.clone();
    featherweight_runtime::instanced_host_store(move |_, key| {
        let log = host_store(LogStore::open(MemoryAppendBacking::new()).unwrap());
        outs.lock().unwrap().insert(key.to_string(), log.clone());
        Ok(log)
    })
}

/// Block `key`'s `out` log once it holds at least `n` entries.
async fn echoed(outs: &Outs, key: &str, n: usize) -> Vec<Value> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let log = outs.lock().unwrap().get(key).cloned();
        if let Some(log) = log {
            let lines = read_log(&log).await.unwrap();
            if lines.len() >= n {
                return lines;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{key} never echoed {n}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// The tags of the events a `pending` read answered, in order.
fn tags(pending: &Value) -> Vec<Value> {
    match pending {
        Value::Array(events) => events.iter().filter_map(|e| field(e, "tag")).collect(),
        other => panic!("not a pending listing: {other:?}"),
    }
}

/// Spec 16, *What a checkpoint holds*: a held fork that has not gone live
/// still holds the timers, watches and unread events it was restored
/// with, and a checkpoint of it holds them as its checkpoint did, the
/// unread events in mailbox order. Released, a fork of that second
/// checkpoint gets exactly what releasing the first fork gets: the same
/// `woke`, and the same events in the same order.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_fork_is_captured_with_the_arms_it_waits_to_arm() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let outs: Outs = Arc::default();
    let mut mgmt = runtime
        .management_store(dir.path())
        .with_imports(HashMap::from([("out".to_string(), out_import(&outs))]));
    // Two short timers fire while the Block runs on without reading its
    // mailbox (they stay unread); a long timer and a watch stay armed.
    let wat = scripted_ops(
        &[
            (
                &[
                    Op::Write("iso/timers", r#"{"ms":1,"tag":"s1"}"#),
                    Op::Write("iso/timers", r#"{"ms":5,"tag":"s2"}"#),
                    Op::Write("iso/timers", r#"{"ms":600000,"tag":"long"}"#),
                    Op::Write(
                        "iso/watches",
                        r#"{"path":"iso/time/after/600000","tag":"w"}"#,
                    ),
                ],
                0,
                false,
            ),
            (
                &[
                    Op::Echo("iso/turn/woke"),
                    Op::Echo("iso/server/requests/pending"),
                ],
                1,
                true,
            ),
        ],
        "",
    );
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &wat, &[], none())],
        &["c:/services/out -> $out"],
        &["out"],
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let first = checkpoint(&mut mgmt, inst).await.unwrap();
    release(&mut mgmt, inst).await;
    let arms = |entry: &Value| {
        ["timers", "watches", "unread", "next_timer", "next_watch"]
            .map(|key| field(entry, &format!("iso/{key}")))
    };
    let captured = arms(&entry(&mut mgmt, first, "held/c").await);
    let unread = captured[2].clone().unwrap();
    // Both fired unread. Which came first is the wall clock's (a loaded
    // machine can deliver the 5 ms timer before the 1 ms one); what this
    // test pins is that every fork keeps the order the capture recorded.
    let order = tags(&unread);
    let mut fired = order.clone();
    fired.sort_by_key(|tag| format!("{tag:?}"));
    assert_eq!(
        fired,
        [Value::from("s1"), Value::from("s2")],
        "{captured:?}"
    );
    assert!(
        field(&captured[0].clone().unwrap(), "2").is_some(),
        "{captured:?}"
    );
    assert!(
        field(&captured[1].clone().unwrap(), "0").is_some(),
        "{captured:?}"
    );

    let one = restore(&mut mgmt, first, serde_json::json!({"start": "held"}))
        .await
        .unwrap();
    let one_key = only_block(&mut mgmt, one).await;
    turn_when(&mut mgmt, one, &one_key, |_| true).await;
    let second = checkpoint(&mut mgmt, one).await.unwrap();
    assert_eq!(arms(&entry(&mut mgmt, second, &one_key).await), captured);
    let two = restore(&mut mgmt, second, serde_json::json!({"start": "held"}))
        .await
        .unwrap();
    let two_key = only_block(&mut mgmt, two).await;
    for fork in [one, two] {
        put(
            &mut mgmt,
            &format!("instances/outstanding/{fork}/paused"),
            serde_json::json!(false),
        )
        .await
        .unwrap();
    }
    let released = echoed(&outs, &one_key, 2).await;
    assert_eq!(field(&released[0], "reason"), Some(Value::from("restore")));
    assert_eq!(tags(&released[1]), order);
    assert_eq!(echoed(&outs, &two_key, 2).await, released);
    release(&mut mgmt, one).await;
    release(&mut mgmt, two).await;
}

/// A checkpoint's timers, unread events and next timer id for `key`.
async fn timer_state(mgmt: &mut ManagementStore, id: u64, key: &str) -> [Option<Value>; 3] {
    let entry = entry(mgmt, id, key).await;
    ["iso/timers", "iso/unread", "iso/next_timer"].map(|at| field(&entry, at))
}

/// Pass virtual time under `Simulation`: another instance whose idle
/// deadline (400 ms) the scheduler reaches when nothing else can run.
async fn pass_time(mgmt: &mut ManagementStore, dir: &std::path::Path, name: &str) {
    let clock = spawn(
        mgmt,
        dir,
        name,
        &[("c", &counter_wat(), &["6000", "400"], none())],
        &[],
        &[],
    )
    .await;
    turn_when(mgmt, clock, &format!("{name}/c"), status_is("finished")).await;
    release(mgmt, clock).await;
}

/// Spec 16, *Restoring*: timers whose state crosses a restore's `until`.
/// In the replayed prefix the Block arms `a` and `b` and cancels `b`, and
/// stops at the `until`. A held fork landed there holds exactly the
/// straight run's timers at that point (`a` alone, as id 0, the next id
/// 2, nothing unread), checked in checkpoints with no clock involved.
/// Released under
/// `Simulation`, with virtual time passed by another instance's idle
/// deadline, `a` fires and wakes the Block, which echoes its `woke` and
/// its mailbox and finishes: exactly as the straight run did, `a` alone.
#[tokio::test(flavor = "multi_thread")]
async fn timers_cross_an_until_as_in_the_straight_run() {
    let dir = tempfile::tempdir().unwrap();
    let outs: Outs = Arc::default();
    let (_runtime, mut mgmt) = recording(
        dir.path(),
        config().with_determinism(Determinism::Simulation { seed: 3 }),
        HashMap::from([("out".to_string(), out_import(&outs))]),
        ScriptedStdio::interactive(),
    );
    let wat = scripted_ops(
        &[
            (&[], 3, false),
            (
                &[
                    Op::Write("iso/timers", r#"{"ms":300,"tag":"a"}"#),
                    Op::Write("iso/timers", r#"{"ms":300,"tag":"b"}"#),
                    Op::Write("iso/timers/1", "null"),
                ],
                3,
                false,
            ),
            (&[], 1, false),
            (
                &[
                    Op::Echo("iso/turn/woke"),
                    Op::Echo("iso/server/requests/pending"),
                ],
                2,
                false,
            ),
        ],
        "",
    );
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &wat, &[], none())],
        &["c:/services/out -> $out"],
        &["out"],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", stopped_after(1)).await;
    let before = checkpoint(&mut mgmt, inst).await.unwrap();
    resume_stop(&mut mgmt, inst, "held/c").await;
    turn_when(&mut mgmt, inst, "held/c", stopped_after(2)).await;
    let after = checkpoint(&mut mgmt, inst).await.unwrap();
    let armed = timer_state(&mut mgmt, after, "held/c").await;
    assert_eq!(
        field(armed[0].as_ref().unwrap(), "0/tag"),
        Some(Value::from("a")),
        "{armed:?}"
    );
    assert_eq!(field(armed[0].as_ref().unwrap(), "1"), None, "{armed:?}");
    assert_eq!(armed[1], Some(Value::Array(Vec::new())));
    assert_eq!(armed[2], Some(Value::Unsigned(2)));
    let until = cursor_of(&mut mgmt, after, "held/c").await;
    resume_stop(&mut mgmt, inst, "held/c").await;
    pass_time(&mut mgmt, dir.path(), "clock1").await;
    let straight = echoed(&outs, "held/c", 2).await;
    turn_when(&mut mgmt, inst, "held/c", status_is("finished")).await;
    assert_eq!(straight.len(), 2, "{straight:?}");
    assert_eq!(tags(&straight[1]), [Value::from("a")]);
    release(&mut mgmt, inst).await;

    let (fork, key) = fork_until(
        &mut mgmt,
        before,
        serde_json::json!({ "operations": until }),
    )
    .await
    .unwrap();
    turn_when(&mut mgmt, fork, &key, stopped_after(2)).await;
    let landed = checkpoint(&mut mgmt, fork).await.unwrap();
    assert_eq!(timer_state(&mut mgmt, landed, &key).await, armed);
    unpause(&mut mgmt, fork).await;
    resume_stop(&mut mgmt, fork, &key).await;
    pass_time(&mut mgmt, dir.path(), "clock2").await;
    let forked = echoed(&outs, &key, 2).await;
    turn_when(&mut mgmt, fork, &key, status_is("finished")).await;
    assert_eq!(forked, straight);
    release(&mut mgmt, fork).await;
}

/// A recording runtime (`config`, its transcripts by key) and its
/// management store, which offers `imports` and reads those transcripts.
fn recording(
    dir: &std::path::Path,
    config: RuntimeConfig,
    imports: HashMap<String, HostStore>,
    stdio: ScriptedStdio,
) -> (Runtime, ManagementStore) {
    let (_, provider) = shared_transcripts();
    let runtime = runtime_with(
        config.with_transcripts(TranscriptMode::Record(provider.clone())),
        stdio,
    );
    let mgmt = runtime
        .management_store(dir)
        .with_imports(imports)
        .with_transcripts(provider);
    (runtime, mgmt)
}

/// A Block's turn report once it has returned `n` turns and is stopped.
fn stopped_after(n: u64) -> impl Fn(&Value) -> bool {
    move |turn: &Value| {
        number(field(turn, "turns")) == n && field(turn, "status") == Some(Value::from("stopped"))
    }
}

/// Release Block `key`'s stop hold.
async fn resume_stop(mgmt: &mut ManagementStore, inst: u64, key: &str) {
    put(
        mgmt,
        &block_at(inst, key, "turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
}

/// Release instance `inst`'s management hold.
async fn unpause(mgmt: &mut ManagementStore, inst: u64) {
    put(
        mgmt,
        &format!("instances/outstanding/{inst}/paused"),
        serde_json::json!(false),
    )
    .await
    .unwrap();
}

/// Step Block `key` one turn of `budget`.
async fn step(mgmt: &mut ManagementStore, inst: u64, key: &str, budget: u64) {
    put(
        mgmt,
        &block_at(inst, key, "step"),
        serde_json::json!({ "budget": budget }),
    )
    .await
    .unwrap();
}

/// Block `key`'s `cursor` in checkpoint `id`.
async fn cursor_of(mgmt: &mut ManagementStore, id: u64, key: &str) -> u64 {
    number(field(&entry(mgmt, id, key).await, "cursor/operations"))
}

/// What Block `key`'s `out` log holds now (nothing, before it exists).
async fn echoes_now(outs: &Outs, key: &str) -> Vec<Value> {
    let log = outs.lock().unwrap().get(key).cloned();
    match log {
        Some(log) => read_log(&log).await.unwrap(),
        None => Vec::new(),
    }
}

/// Restore checkpoint `id` with `rest`, its Block `key` replaying the
/// transcript `key` until `until`.
async fn restore_until(
    mgmt: &mut ManagementStore,
    id: u64,
    key: &str,
    until: serde_json::Value,
    held: bool,
) -> Result<(u64, String), Error> {
    let mut request = serde_json::json!({
        "replay": {key: {"transcript": key, "until": until}},
    });
    if held {
        request["start"] = serde_json::json!("held");
    }
    let fork = restore(mgmt, id, request).await?;
    Ok((fork, only_block(mgmt, fork).await))
}

/// Spec 16, *Restoring*: an operation `until` inside a recorded turn of a
/// turn-driven Block is refused at the restore write (`conflict`), naming
/// the turn boundaries before and after it; one exactly at a boundary is
/// accepted.
#[tokio::test(flavor = "multi_thread")]
async fn an_operation_until_inside_a_turn_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, mut mgmt) = recording(
        dir.path(),
        config(),
        HashMap::new(),
        ScriptedStdio::interactive(),
    );
    let wat = scripted_ops(
        &[
            (&[], 3, false),
            (
                &[
                    Op::Write("iso/timers", r#"{"ms":300,"tag":"a"}"#),
                    Op::Write("iso/timers", r#"{"ms":300,"tag":"b"}"#),
                    Op::Write("iso/timers/1", "null"),
                ],
                3,
                false,
            ),
        ],
        "",
    );
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &wat, &[], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", stopped_after(1)).await;
    let before = checkpoint(&mut mgmt, inst).await.unwrap();
    resume_stop(&mut mgmt, inst, "held/c").await;
    turn_when(&mut mgmt, inst, "held/c", stopped_after(2)).await;
    let after = checkpoint(&mut mgmt, inst).await.unwrap();
    release(&mut mgmt, inst).await;
    let (b, a) = (
        cursor_of(&mut mgmt, before, "held/c").await,
        cursor_of(&mut mgmt, after, "held/c").await,
    );
    // Before the cancel, inside the turn that arms and cancels.
    let refused = fork_until(&mut mgmt, before, serde_json::json!({"operations": a - 2}))
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, Error::Conflict { message }
            if message.contains(&format!("operation {b} before it"))
                && message.contains(&format!("operation {a} after it"))),
        "{refused}"
    );
    let (fork, _) = fork_until(&mut mgmt, before, serde_json::json!({"operations": a}))
        .await
        .unwrap();
    release(&mut mgmt, fork).await;
}

/// Spec 16, *What a checkpoint holds*: the timer ids a held fork holds
/// but has not armed are taken, so a timer a step arms before it goes live
/// is numbered past them, and both are captured. For a fork landed at an
/// `until`, the ids are those its replay minted; for a held restore, its
/// checkpoint's.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_before_go_live_numbers_past_the_waiting_ids() {
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, mut mgmt) = recording(
        dir.path(),
        config(),
        HashMap::new(),
        ScriptedStdio::interactive(),
    );
    let wat = scripted_ops(
        &[
            (&[], 3, false),
            (
                &[Op::Write("iso/timers", r#"{"ms":600000,"tag":"A"}"#)],
                3,
                false,
            ),
            (
                &[Op::Write("iso/timers", r#"{"ms":600000,"tag":"B"}"#)],
                3,
                false,
            ),
        ],
        "",
    );
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &wat, &[], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", stopped_after(1)).await;
    let before = checkpoint(&mut mgmt, inst).await.unwrap();
    resume_stop(&mut mgmt, inst, "held/c").await;
    turn_when(&mut mgmt, inst, "held/c", stopped_after(2)).await;
    let armed = checkpoint(&mut mgmt, inst).await.unwrap();
    release(&mut mgmt, inst).await;
    let until = cursor_of(&mut mgmt, armed, "held/c").await;
    let tags = |entry: &Value| match field(entry, "iso/timers") {
        Some(Value::Map(timers)) => timers
            .iter()
            .map(|(id, timer)| (id.clone(), field(timer, "tag").unwrap()))
            .collect::<Vec<_>>(),
        other => panic!("{other:?}"),
    };
    let both = vec![
        ("0".to_string(), Value::from("A")),
        ("1".to_string(), Value::from("B")),
    ];

    // Landed at the `until`: A was armed by the replay.
    let (fork, key) = fork_until(&mut mgmt, before, serde_json::json!({"operations": until}))
        .await
        .unwrap();
    turn_when(&mut mgmt, fork, &key, stopped_after(2)).await;
    step(&mut mgmt, fork, &key, 1).await;
    let id = checkpoint(&mut mgmt, fork).await.unwrap();
    let captured = entry(&mut mgmt, id, &key).await;
    assert_eq!(tags(&captured), both, "landed: {captured:?}");
    assert_eq!(number(field(&captured, "iso/next_timer")), 2);
    release(&mut mgmt, fork).await;

    // Restored held: A was armed in its checkpoint.
    let held = restore(&mut mgmt, armed, serde_json::json!({"start": "held"}))
        .await
        .unwrap();
    let key = only_block(&mut mgmt, held).await;
    turn_when(&mut mgmt, held, &key, |_| true).await;
    step(&mut mgmt, held, &key, 1).await;
    let id = checkpoint(&mut mgmt, held).await.unwrap();
    let captured = entry(&mut mgmt, id, &key).await;
    assert_eq!(tags(&captured), both, "held: {captured:?}");
    assert_eq!(number(field(&captured, "iso/next_timer")), 2);
    release(&mut mgmt, held).await;
}

/// Spec 16, *Restoring*: once a landed fork runs a live turn (a step),
/// its state is no point of the transcript: a checkpoint of it holds no
/// `cursor`, and a `replay` from that checkpoint is `conflict`.
#[tokio::test(flavor = "multi_thread")]
async fn a_landed_fork_that_steps_holds_no_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let Stepped {
        _runtime,
        mut mgmt,
        before,
        ..
    } = record_stepped(dir.path()).await;
    let (fork, key) = fork_until(&mut mgmt, before, serde_json::json!({"stamp": 4234}))
        .await
        .unwrap();
    turn_when(&mut mgmt, fork, &key, |turn| {
        field(turn, "stamp") == Some(Value::Unsigned(4234))
    })
    .await;
    step(&mut mgmt, fork, &key, 100).await;
    let id = checkpoint(&mut mgmt, fork).await.unwrap();
    let stepped = entry(&mut mgmt, id, &key).await;
    assert_eq!(number(field(&stepped, "stamp")), 4334);
    assert_eq!(field(&stepped, "cursor"), None, "{stepped:?}");
    let refused = restore(
        &mut mgmt,
        id,
        serde_json::json!({"replay": {"held/c": "held/c"}}),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&refused, Error::Conflict { message } if message.contains("no transcript cursor")),
        "{refused}"
    );
    release(&mut mgmt, fork).await;
}

/// Spec 16, *Restoring*: a checkpoint of a fork landed at an `until` holds
/// the cursor the straight run held there, whether the `until` was a stamp
/// or an operation horizon, so a restore of it can replay on to a later
/// `until` (here 4234, then 5000). A checkpoint without a cursor (its
/// instance was not recorded) is refused `replay` (`conflict`).
#[tokio::test(flavor = "multi_thread")]
async fn a_landed_fork_checkpoints_its_cursor_and_chains_another_until() {
    let dir = tempfile::tempdir().unwrap();
    let Stepped {
        _runtime,
        mut mgmt,
        before,
        after,
        ..
    } = record_stepped(dir.path()).await;
    let cursor = cursor_of(&mut mgmt, after, "held/c").await;
    // The same landing, by a stamp and by an operation horizon.
    for until in [
        serde_json::json!({"stamp": 4234}),
        serde_json::json!({ "operations": cursor }),
    ] {
        let (fork, key) = fork_until(&mut mgmt, before, until.clone()).await.unwrap();
        let id = landed(&mut mgmt, fork, &key, 4234).await;
        assert_eq!(cursor_of(&mut mgmt, id, &key).await, cursor, "{until}");
        let (chained, chained_key) = restore_until(
            &mut mgmt,
            id,
            "held/c",
            serde_json::json!({"stamp": 5000}),
            true,
        )
        .await
        .unwrap();
        turn_when(&mut mgmt, chained, &chained_key, |turn| {
            field(turn, "stamp") == Some(Value::Unsigned(5000))
        })
        .await;
        release(&mut mgmt, chained).await;
        release(&mut mgmt, fork).await;
    }

    let (_, provider) = shared_transcripts();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let mut mgmt = runtime
        .management_store(dir.path())
        .with_transcripts(provider);
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "plain",
        &[("c", &counter_wat(), &["12000", "5", "3000"], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "plain/c", status_is("stopped")).await;
    let id = checkpoint(&mut mgmt, inst).await.unwrap();
    assert_eq!(
        field(&entry(&mut mgmt, id, "plain/c").await, "cursor"),
        None
    );
    let refused = restore(
        &mut mgmt,
        id,
        serde_json::json!({"replay": {"plain/c": "plain/c"}}),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&refused, Error::Conflict { message } if message.contains("no transcript cursor")),
        "{refused}"
    );
    release(&mut mgmt, inst).await;
}

/// Spec 16, *Restoring*: under `Simulation`, a checkpoint holding a clock
/// advance not yet on the transcript, restored with `until`, lands with
/// the straight run's clock: the advance is counted once, though the
/// first replayed line carries it too. Its clock reads after the landing
/// are the straight run's.
#[tokio::test(flavor = "multi_thread")]
async fn an_until_counts_a_pending_clock_advance_once() {
    let dir = tempfile::tempdir().unwrap();
    let stdio = ScriptedStdio::interactive();
    let outs: Outs = Arc::default();
    let (_runtime, mut mgmt) = recording(
        dir.path(),
        config().with_determinism(Determinism::Simulation { seed: 5 }),
        HashMap::from([("out".to_string(), out_import(&outs))]),
        stdio.clone(),
    );
    let wake = r#"{"watches":[{"path":"iso/console/ready","tag":"tty"}]}"#;
    let wat = scripted_stamped(&[
        (&[Op::Write("iso/turn/wake", wake)], 1, false),
        (&[], 3, false),
        (&[Op::Echo("iso/time/monotonic")], 2, false),
    ]);
    let a = spawn(
        &mut mgmt,
        dir.path(),
        "a",
        &[("c", &wat, &[], none())],
        &["c:/services/out -> $out"],
        &["out"],
    )
    .await;
    turn_when(&mut mgmt, a, "a/c", status_is("idle")).await;
    // Another instance's idle deadlines pass time for every Block.
    let b = spawn(
        &mut mgmt,
        dir.path(),
        "b",
        &[("c", &counter_wat(), &["15000", "10"], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, b, "b/c", status_is("finished")).await;
    release(&mut mgmt, b).await;
    let pending = checkpoint(&mut mgmt, a).await.unwrap();
    assert!(
        number(field(
            &entry(&mut mgmt, pending, "a/c").await,
            "iso/sources/advance_ns"
        )) > 0,
        "no advance pending"
    );
    stdio.push("x");
    turn_when(&mut mgmt, a, "a/c", stopped_after(2)).await;
    let stop = checkpoint(&mut mgmt, a).await.unwrap();
    let operations = cursor_of(&mut mgmt, stop, "a/c").await;
    let stamp = number(field(&entry(&mut mgmt, stop, "a/c").await, "stamp"));
    resume_stop(&mut mgmt, a, "a/c").await;
    let straight = echoed(&outs, "a/c", 1).await;
    release(&mut mgmt, a).await;

    // An operation horizon and a stamp: the same boundary.
    for until in [
        serde_json::json!({ "operations": operations }),
        serde_json::json!({ "stamp": stamp }),
    ] {
        let (fork, key) = restore_until(&mut mgmt, pending, "a/c", until.clone(), true)
            .await
            .unwrap();
        turn_when(&mut mgmt, fork, &key, stopped_after(2)).await;
        let landed = checkpoint(&mut mgmt, fork).await.unwrap();
        assert_eq!(
            sources(&mut mgmt, landed, &key).await,
            sources(&mut mgmt, stop, "a/c").await,
            "{until}"
        );
        unpause(&mut mgmt, fork).await;
        resume_stop(&mut mgmt, fork, &key).await;
        assert_eq!(echoed(&outs, &key, 1).await, straight, "{until}");
        release(&mut mgmt, fork).await;
    }
}

/// Spec 16, *Holds*: a held fork's step that cancels a timer its
/// checkpoint holds, still waiting to be armed, cancels it: released, the
/// fork never gets its event (cancel wins).
#[tokio::test(flavor = "multi_thread")]
async fn a_step_before_go_live_cancels_a_waiting_timer() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(
        config().with_determinism(Determinism::Simulation { seed: 3 }),
        ScriptedStdio::interactive(),
    );
    let outs: Outs = Arc::default();
    let mut mgmt = runtime
        .management_store(dir.path())
        .with_imports(HashMap::from([("out".to_string(), out_import(&outs))]));
    // After the cancel it idles on a 500 ms time wake: had timer `t`
    // (300 ms) stayed armed, its event would wake it first.
    let tick = r#"{"watches":[{"path":"iso/time/after/500","tag":"tick"}]}"#;
    let wat = scripted_ops(
        &[
            (
                &[Op::Write("iso/timers", r#"{"ms":300,"tag":"t"}"#)],
                3,
                false,
            ),
            (&[Op::Write("iso/timers/0", "null")], 3, false),
            (&[Op::Write("iso/turn/wake", tick)], 1, false),
            (
                &[
                    Op::Echo("iso/turn/woke"),
                    Op::Echo("iso/server/requests/pending"),
                ],
                2,
                false,
            ),
        ],
        "",
    );
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &wat, &[], none())],
        &["c:/services/out -> $out"],
        &["out"],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", stopped_after(1)).await;
    let armed = checkpoint(&mut mgmt, inst).await.unwrap();
    release(&mut mgmt, inst).await;
    let fork = restore(&mut mgmt, armed, serde_json::json!({"start": "held"}))
        .await
        .unwrap();
    let key = only_block(&mut mgmt, fork).await;
    turn_when(&mut mgmt, fork, &key, |_| true).await;
    let waiting = timer_state(&mut mgmt, armed, "held/c").await;
    assert_eq!(
        field(waiting[0].as_ref().unwrap(), "0/tag"),
        Some(Value::from("t"))
    );
    // The step cancels timer 0, which waits in the fork's restored arms:
    // a checkpoint after it holds no timer and nothing unread.
    step(&mut mgmt, fork, &key, 1).await;
    let cancelled = checkpoint(&mut mgmt, fork).await.unwrap();
    assert_eq!(
        timer_state(&mut mgmt, cancelled, &key).await,
        [
            Some(Value::Map(BTreeMap::new())),
            Some(Value::Array(Vec::new())),
            Some(Value::Unsigned(1)),
        ]
    );
    // Released, it wakes on its time wake alone, its mailbox empty.
    unpause(&mut mgmt, fork).await;
    resume_stop(&mut mgmt, fork, &key).await;
    let echoes = echoed(&outs, &key, 2).await;
    assert!(
        matches!(field(&echoes[0], "watches"), Some(Value::Array(w)) if !w.is_empty()),
        "{echoes:?}"
    );
    assert_eq!(field(&echoes[0], "mailbox"), Some(Value::Bool(false)));
    assert_eq!(echoes[1], Value::Array(Vec::new()));
    release(&mut mgmt, fork).await;
}

/// Spec 16, *Restoring*: a restore whose replay writes to a wired peer
/// (a non-resumable host mount) before its `until` is accepted at the
/// write, and its Block then fails (`conflict`) as a seek's would.
#[tokio::test(flavor = "multi_thread")]
async fn an_until_past_a_peer_write_fails_the_block() {
    let dir = tempfile::tempdir().unwrap();
    let outs: Outs = Arc::default();
    let (_runtime, mut mgmt) = recording(
        dir.path(),
        config(),
        HashMap::from([("out".to_string(), out_import(&outs))]),
        ScriptedStdio::interactive(),
    );
    let wat = scripted_ops(
        &[
            (&[], 3, false),
            (&[Op::Write("services/out/append", r#"{"x":1}"#)], 3, false),
        ],
        "",
    );
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &wat, &[], none())],
        &["c:/services/out -> $out"],
        &["out"],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", stopped_after(1)).await;
    let before = checkpoint(&mut mgmt, inst).await.unwrap();
    resume_stop(&mut mgmt, inst, "held/c").await;
    turn_when(&mut mgmt, inst, "held/c", stopped_after(2)).await;
    let after = checkpoint(&mut mgmt, inst).await.unwrap();
    release(&mut mgmt, inst).await;
    let until = cursor_of(&mut mgmt, after, "held/c").await;
    let (fork, _) = restore_until(
        &mut mgmt,
        before,
        "held/c",
        serde_json::json!({ "operations": until }),
        false,
    )
    .await
    .unwrap();
    let status = tokio::time::timeout(
        Duration::from_secs(20),
        mgmt.read_detached(&at(&format!("instances/outstanding/{fork}/wait"))),
    )
    .await
    .expect("the fork's Block ended")
    .unwrap()
    .unwrap();
    assert_eq!(
        field(status.as_value().unwrap(), "state"),
        Some(Value::from("failed")),
        "{status:?}"
    );
    release(&mut mgmt, fork).await;
}

/// Spec 16, *Restoring*: a resumable mount the Block first used in the
/// replayed prefix (its checkpoint holds no state of it) reconciles with
/// what the replay showed it when the fork goes live.
#[tokio::test(flavor = "multi_thread")]
async fn a_mount_first_used_in_the_replay_reconciles_at_release() {
    let dir = tempfile::tempdir().unwrap();
    let views: Views = Arc::default();
    let (_runtime, mut mgmt) = recording(
        dir.path(),
        config(),
        HashMap::from([("net".to_string(), network_with(&views, false))]),
        ScriptedStdio::interactive(),
    );
    let wat = scripted_ops(
        &[
            (&[], 3, false),
            (
                &[
                    Op::Write("services/net/tcp/listen", r#"{"port":80}"#),
                    Op::Write("services/net/tcp/connect", r#"{"to":"127.0.0.1:80"}"#),
                ],
                3,
                false,
            ),
        ],
        "",
    );
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &wat, &[], none())],
        &["c:/services/net -> $net"],
        &["net"],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", stopped_after(1)).await;
    let before = checkpoint(&mut mgmt, inst).await.unwrap();
    assert_eq!(
        field(
            &entry(&mut mgmt, before, "held/c").await,
            "providers/services/net"
        ),
        None
    );
    resume_stop(&mut mgmt, inst, "held/c").await;
    turn_when(&mut mgmt, inst, "held/c", stopped_after(2)).await;
    let after = checkpoint(&mut mgmt, inst).await.unwrap();
    release(&mut mgmt, inst).await;
    let until = cursor_of(&mut mgmt, after, "held/c").await;
    let (fork, key) = fork_until(
        &mut mgmt,
        before,
        serde_json::json!({ "operations": until }),
    )
    .await
    .unwrap();
    turn_when(&mut mgmt, fork, &key, stopped_after(2)).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(net_read(&views, &key, "tcp/listeners/0").await, None);
    unpause(&mut mgmt, fork).await;
    resume_stop(&mut mgmt, fork, &key).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while net_read(&views, &key, "tcp/listeners/0/state").await != Some(Value::from("listening")) {
        assert!(tokio::time::Instant::now() < deadline, "never reconciled");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        net_read(&views, &key, "tcp/conns/0/state").await,
        Some(Value::from("reset"))
    );
    release(&mut mgmt, fork).await;
}

/// Spec 16, *Restoring*: a stamp `until` for a Block whose checkpoint
/// holds no stamp, and any `until` for a Block the checkpoint holds no
/// state of (one never started), are refused (`conflict`).
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_refuses_an_until_without_a_stamp_or_state() {
    let dir = tempfile::tempdir().unwrap();
    let (_runtime, mut mgmt) = recording(
        dir.path(),
        config(),
        HashMap::new(),
        ScriptedStdio::interactive(),
    );
    let stop: &[(&[(&str, &str)], i32)] = &[(&[], 3)];
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[
            ("c", &scripted(stop, ""), &[], none()),
            ("p", &scripted(&[], ""), &[], none()),
        ],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    let id = checkpoint(&mut mgmt, inst).await.unwrap();
    release(&mut mgmt, inst).await;
    for (key, until, why) in [
        ("held/c", serde_json::json!({"stamp": 1}), "holds no stamp"),
        (
            "held/p",
            serde_json::json!({"operations": 0}),
            "holds no state",
        ),
    ] {
        let refused = restore_until(&mut mgmt, id, key, until, true)
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, Error::Conflict { message } if message.contains(why)),
            "{key}: {refused}"
        );
    }
}

/// Spec 16, *Holds*: a fork shut down while held at its `until` runs
/// nothing more: its Block ends at its gate and never goes live.
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_shut_down_at_its_landing_runs_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let outs: Outs = Arc::default();
    let (_runtime, mut mgmt) = recording(
        dir.path(),
        config(),
        HashMap::from([("out".to_string(), out_import(&outs))]),
        ScriptedStdio::interactive(),
    );
    let wat = scripted_ops(
        &[
            (&[], 3, false),
            (&[], 3, false),
            (&[Op::Echo("iso/turn/woke")], 1, false),
        ],
        "",
    );
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &wat, &[], none())],
        &["c:/services/out -> $out"],
        &["out"],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", stopped_after(1)).await;
    let before = checkpoint(&mut mgmt, inst).await.unwrap();
    resume_stop(&mut mgmt, inst, "held/c").await;
    turn_when(&mut mgmt, inst, "held/c", stopped_after(2)).await;
    let after = checkpoint(&mut mgmt, inst).await.unwrap();
    release(&mut mgmt, inst).await;
    let until = cursor_of(&mut mgmt, after, "held/c").await;
    let (fork, key) = fork_until(
        &mut mgmt,
        before,
        serde_json::json!({ "operations": until }),
    )
    .await
    .unwrap();
    turn_when(&mut mgmt, fork, &key, stopped_after(2)).await;
    release(&mut mgmt, fork).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(echoes_now(&outs, &key).await, Vec::<Value>::new());
}

/// Spec 16, *What a checkpoint holds*: a pausing seek's capture at its
/// landing holds the timers its replayed prefix armed, which wait for its
/// handoff.
#[tokio::test(flavor = "multi_thread")]
async fn a_pausing_seek_is_captured_with_its_prefix_arms() {
    let dir = tempfile::tempdir().unwrap();
    let (_, provider) = shared_transcripts();
    let record = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = record.management_store(dir.path());
    let wat = scripted_stamped(&[
        (
            &[Op::Write("iso/timers", r#"{"ms":600000,"tag":"L"}"#)],
            3,
            false,
        ),
        (&[], 3, false),
    ]);
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &wat, &[], none())],
        &[],
        &[],
    )
    .await;
    let turn = turn_when(&mut mgmt, inst, "held/c", stopped_after(1)).await;
    let stamp = number(field(&turn, "stamp"));
    resume_stop(&mut mgmt, inst, "held/c").await;
    turn_when(&mut mgmt, inst, "held/c", stopped_after(2)).await;
    release(&mut mgmt, inst).await;

    let seek = runtime_with(
        config().with_transcripts(TranscriptMode::SeekStamp {
            unit: None,
            provider,
            target: "held/c".into(),
            stamp,
            pause: true,
            to: Arc::new(|_: &str| None),
        }),
        ScriptedStdio::interactive(),
    );
    let mut seeking = seek.management_store(dir.path());
    let inst = spawn(
        &mut seeking,
        dir.path(),
        "held",
        &[("c", &wat, &[], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut seeking, inst, "held/c", stopped_after(1)).await;
    let id = checkpoint(&mut seeking, inst).await.unwrap();
    let captured = entry(&mut seeking, id, "held/c").await;
    assert_eq!(
        field(&captured, "iso/timers/0/tag"),
        Some(Value::from("L")),
        "{captured:?}"
    );
    assert_eq!(number(field(&captured, "iso/next_timer")), 1);
    release(&mut seeking, inst).await;
}

// === Clock advances ===

/// A guest that goes idle waiting only on the console (no deadline), then
/// finishes in the turn it wakes in.
fn sleeper() -> String {
    let wake = r#"{"watches":[{"path":"iso/console/ready","tag":"tty"}]}"#;
    scripted(&[(&[("iso/turn/wake", wake)], 1), (&[], 2)], "")
}

/// Spec 16, *What a checkpoint holds*: a checkpoint holds the clock advance
/// not yet on the transcript (the `advance_ns` the Block's next operation
/// line carries), and a restore continues it. Under `Simulation`, an idle
/// Block's clock passes with another instance's deadlines; captured then,
/// the restored Block's next line carries the advance the straight run's
/// does.
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_continues_a_pending_clock_advance() {
    let dir = tempfile::tempdir().unwrap();
    let stdio = ScriptedStdio::interactive();
    let (transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Simulation { seed: 5 })
            .with_transcripts(TranscriptMode::Record(provider)),
        stdio.clone(),
    );
    let mut mgmt = runtime.management_store(dir.path());
    let a = spawn(
        &mut mgmt,
        dir.path(),
        "a",
        &[("c", &sleeper(), &[], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, a, "a/c", status_is("idle")).await;
    // Another instance's idle deadlines pass time for every Block.
    let b = spawn(
        &mut mgmt,
        dir.path(),
        "b",
        &[("c", &counter_wat(), &["15000", "10"], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, b, "b/c", status_is("finished")).await;
    release(&mut mgmt, b).await;
    let id = checkpoint(&mut mgmt, a).await.unwrap();
    let pending = number(field(
        &entry(&mut mgmt, id, "a/c").await,
        "iso/sources/advance_ns",
    ));
    assert!(pending > 0, "no advance pending");
    // The straight run wakes on the console: its next line carries it.
    stdio.push("x");
    turn_when(&mut mgmt, a, "a/c", status_is("finished")).await;
    let fork = restore(&mut mgmt, id, none()).await.unwrap();
    turn_when(&mut mgmt, fork, "a/c#2", status_is("finished")).await;
    release(&mut mgmt, fork).await;
    release(&mut mgmt, a).await;
    drop(mgmt);
    drop(runtime);
    let straight = ops_of(&transcripts, "a/c").await;
    let next = straight
        .iter()
        .filter(|line| field(line, "op") == Some(Value::from("turn")))
        .nth(1)
        .expect("the straight run's second turn")
        .clone();
    let restored = ops_of(&transcripts, "a/c#2").await;
    let first = restored
        .iter()
        .find(|line| field(line, "op") == Some(Value::from("turn")))
        .expect("the fork's first turn")
        .clone();
    assert_eq!(
        number(field(&next, "advance_ns")),
        pending,
        "the straight run: {next:?}"
    );
    assert_eq!(
        field(&first, "advance_ns"),
        field(&next, "advance_ns"),
        "{first:?}"
    );
}

// === 20. Concurrent captures ===

/// Spec 16 test 20 (the checkpoint half): two checkpoint writes at once,
/// and a `paused false` during a capture, each produce checkpoints that
/// pass verification, and the instance resumes only after the last hold
/// is released.
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_captures_do_not_tear() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let mut mgmt = runtime.management_store(dir.path()).with_verification(true);
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &counter_wat(), &["100000", "600000", "3000"], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    let (mut a, mut b, mut d) = (mgmt.clone(), mgmt.clone(), mgmt.clone());
    let paused = format!("instances/outstanding/{inst}/paused");
    let (one, two, released) =
        tokio::join!(checkpoint(&mut a, inst), checkpoint(&mut b, inst), async {
            put(&mut d, &paused, serde_json::json!(true)).await?;
            put(&mut d, &paused, serde_json::json!(false)).await
        },);
    let (one, two) = (one.unwrap(), two.unwrap());
    released.unwrap();
    assert_ne!(one, two);
    // Both at the one boundary: the same counter pages (page 0 differs by
    // the hint's own report).
    for page in ["memory/pages/2", "memory/pages/3", "memory/size", "stamp"] {
        assert_eq!(
            field(&entry(&mut mgmt, one, "held/c").await, page),
            field(&entry(&mut mgmt, two, "held/c").await, page),
            "{page}"
        );
    }
    // Still held by the stop hold.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let turn = get(&mut mgmt, &block_at(inst, "held/c", "turn"))
        .await
        .unwrap();
    assert_eq!(number(field(&turn, "stamp")), 3000);
    assert_eq!(field(&turn, "held"), Some(Value::Bool(true)));
    release(&mut mgmt, inst).await;
}

// === The management store ===

/// A sync view of the management store, for the conformance walk.
struct Blocking<'a>(&'a mut ManagementStore);

impl Reader for Blocking<'_> {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        let read = self.0.read_detached(from);
        tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(read))
    }
}

/// Spec 16, *The Management Store*: with a checkpoint taken, every listed
/// path reads back and every Reference resolves (checkpoints, pages,
/// blobs, an instance's checkpoints), and `meta` describes the new paths.
#[tokio::test(flavor = "multi_thread")]
async fn the_archive_is_read_consistent() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let mut mgmt = runtime.management_store(dir.path());
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", ZEROER, &[], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    let id = checkpoint(&mut mgmt, inst).await.unwrap();
    structfs_core_store::conformance::check_read_consistency(
        &mut Blocking(&mut mgmt),
        &path!(""),
        10,
    );
    for template in [
        "meta/checkpoints/writable",
        &format!("meta/checkpoints/{id}/accepts"),
        &format!("meta/instances/outstanding/{inst}/checkpoints/returns"),
        &format!("meta/instances/outstanding/{inst}/accept/writable"),
    ] {
        assert!(get(&mut mgmt, template).await.is_some(), "{template}");
    }
    let page = names(&mut mgmt, "pages").await[0].clone();
    assert_eq!(
        get(&mut mgmt, &format!("meta/pages/{page}/writable")).await,
        Some(Value::Bool(true))
    );
    // Malformed requests.
    for (bad, json) in [
        ("instances/outstanding/0/checkpoints", serde_json::json!(5)),
        (
            "instances/outstanding/0/checkpoints",
            serde_json::json!({"labell": "x"}),
        ),
        ("instances", serde_json::json!({"from": "checkpoints/0"})),
    ] {
        let refused = put(&mut mgmt, bad, json.clone()).await.unwrap_err();
        assert!(
            matches!(refused, Error::InvalidArgument { .. }),
            "{bad} {json}: {refused}"
        );
    }
    let missing = restore(&mut mgmt, 99, none()).await.unwrap_err();
    assert!(matches!(missing, Error::NotFound { .. }), "{missing}");
    // The instance lists what was taken from it.
    let taken = get(
        &mut mgmt,
        &format!("instances/outstanding/{inst}/checkpoints"),
    )
    .await
    .unwrap();
    assert_eq!(
        field(&taken, &format!("{id}/path")),
        Some(Value::from(format!("checkpoints/{id}")))
    );
    // Released, its checkpoint still reads, and the store stays
    // read-consistent.
    release(&mut mgmt, inst).await;
    assert!(get(&mut mgmt, &format!("checkpoints/{id}")).await.is_some());
    structfs_core_store::conformance::check_read_consistency(
        &mut Blocking(&mut mgmt),
        &path!(""),
        10,
    );
}

// === Review round: capture and restore semantics ===

/// Copy checkpoint `id` with its pages and blobs from `from` to `to`: its
/// id there.
async fn transfer(from: &mut ManagementStore, to: &mut ManagementStore, id: u64) -> u64 {
    let value = get(from, &format!("checkpoints/{id}")).await.unwrap();
    let mut items = Vec::new();
    collect_links(&value, &mut items);
    for item in &items {
        let (collection, _) = item.split_once('/').unwrap();
        let bytes = get(from, item).await.unwrap();
        put_value(to, collection, bytes).await.unwrap();
    }
    let minted = put_value(to, "checkpoints", value).await.unwrap();
    minted[1].parse().unwrap()
}

/// Spec 16 (semantics F2, F13): a pausing seek that landed inside a turn is
/// checkpointed where it waits — the capture is answered, not wedged — and
/// the checkpoint holds the rest of the split turn, which a restore's next
/// turn takes as its budget.
#[tokio::test(flavor = "multi_thread")]
async fn a_landed_seek_is_checkpointed_with_its_remainder() {
    let seeded = || config().with_determinism(Determinism::Seeded { seed: 7 });
    let dir = tempfile::tempdir().unwrap();
    let (_transcripts, provider) = shared_transcripts();
    let recorder = runtime_with(
        seeded().with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = recorder.management_store(dir.path());
    let blocks = [("c", counter_wat(), ["12000", "5"])];
    let blocks: Vec<(&str, &str, &[&str], serde_json::Value)> = blocks
        .iter()
        .map(|(n, w, a)| (*n, w.as_str(), &a[..], none()))
        .collect();
    let inst = spawn(&mut mgmt, dir.path(), "held", &blocks, &[], &[]).await;
    turn_when(&mut mgmt, inst, "held/c", status_is("finished")).await;
    release(&mut mgmt, inst).await;
    drop(mgmt);
    drop(recorder);

    let seeker = runtime_with(
        seeded().with_transcripts(TranscriptMode::SeekStamp {
            unit: None,
            provider,
            target: "held/c".to_string(),
            stamp: 3050,
            pause: true,
            to: Arc::new(|_: &str| None),
        }),
        ScriptedStdio::interactive(),
    );
    let mut seeking = seeker.management_store(dir.path());
    let inst = spawn(&mut seeking, dir.path(), "held", &blocks, &[], &[]).await;
    turn_when(&mut seeking, inst, "held/c", |t| {
        field(t, "stamp") == Some(Value::Unsigned(3050))
            && field(t, "held") == Some(Value::Bool(true))
    })
    .await;
    let id = checkpoint(&mut seeking, inst).await.unwrap();
    let captured = entry(&mut seeking, id, "held/c").await;
    assert_eq!(field(&captured, "status"), Some(Value::from("running")));
    assert_eq!(field(&captured, "remainder"), Some(Value::Unsigned(950)));

    // Restored elsewhere, its next turn is the rest of the split turn.
    let elsewhere = tempfile::tempdir().unwrap();
    let (forked, fork_provider) = shared_transcripts();
    let fresh = runtime_with(
        seeded().with_transcripts(TranscriptMode::Record(fork_provider)),
        ScriptedStdio::interactive(),
    );
    let mut target = fresh.management_store(elsewhere.path());
    let imported = transfer(&mut seeking, &mut target, id).await;
    let fork = restore(&mut target, imported, none()).await.unwrap();
    turn_when(&mut target, fork, "held/c", status_is("finished")).await;
    release(&mut target, fork).await;
    release(&mut seeking, inst).await;
    drop(target);
    drop(fresh);
    let first = ops_of(&forked, "held/c")
        .await
        .into_iter()
        .find(|line| field(line, "op") == Some(Value::from("turn")))
        .unwrap();
    assert_eq!(
        field(&first, "budget"),
        Some(Value::Integer(950)),
        "{first:?}"
    );
    assert_eq!(field(&first, "woke/reason"), Some(Value::from("restore")));
}

/// A guest that arms a 10 ms timer and goes idle, never reading its
/// mailbox: the timer's event is delivered and stays unread.
fn timer_arming() -> String {
    scripted(&[(&[("iso/timers", r#"{"ms":10,"tag":"t"}"#)], 1)], "")
}

/// Spec 16 (semantics F1): a timer event delivered but not read is in the
/// checkpoint (`remaining_ms` 0), and the restored Block gets it, under
/// `Live` and under `Simulation`.
#[tokio::test(flavor = "multi_thread")]
async fn an_unread_timer_event_crosses_a_restore() {
    for determinism in [Determinism::Live, Determinism::Simulation { seed: 3 }] {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_with(
            config().with_determinism(determinism),
            ScriptedStdio::interactive(),
        );
        let mut mgmt = runtime.management_store(dir.path());
        let inst = spawn(
            &mut mgmt,
            dir.path(),
            "held",
            &[("c", &timer_arming(), &[], none())],
            &[],
            &[],
        )
        .await;
        // The event is delivered: the Block idles on, its mailbox full.
        turn_when(&mut mgmt, inst, "held/c", |t| number(field(t, "turns")) > 2).await;
        let id = checkpoint(&mut mgmt, inst).await.unwrap();
        let captured = entry(&mut mgmt, id, "held/c").await;
        assert_eq!(
            field(&captured, "iso/unread/0/timer"),
            Some(Value::Unsigned(0)),
            "{captured:?}"
        );
        assert_eq!(field(&captured, "iso/unread/0/tag"), Some(Value::from("t")));
        assert_eq!(field(&captured, "iso/next_timer"), Some(Value::Unsigned(1)));
        // The fork has it: its own capture finds it again, unread.
        let fork = restore(&mut mgmt, id, none()).await.unwrap();
        turn_when(&mut mgmt, fork, "held/c#2", |t| {
            number(field(t, "turns")) > 2
        })
        .await;
        let again = checkpoint(&mut mgmt, fork).await.unwrap();
        let recaptured = entry(&mut mgmt, again, "held/c#2").await;
        assert_eq!(
            field(&recaptured, "iso/unread/0/tag"),
            Some(Value::from("t")),
            "{recaptured:?}"
        );
        release(&mut mgmt, fork).await;
        release(&mut mgmt, inst).await;
    }
}

/// Spec 16 (archive R2-N4): a restore's definition holds only the
/// checkpoint's Blocks — a `builtin:` Block it adds is refused before any
/// builtin is made.
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_adds_no_block_the_checkpoint_does_not_hold() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config();
    featherweight_runtime::register_builtins(&mut config);
    let runtime = runtime_with(config, ScriptedStdio::interactive());
    let mut mgmt = runtime.management_store(dir.path());
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &counter_wat(), &["100000", "600000", "3000"], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    let id = checkpoint(&mut mgmt, inst).await.unwrap();
    let value = get(&mut mgmt, &format!("checkpoints/{id}")).await.unwrap();
    let Some(Value::String(definition)) = field(&value, "definition/path") else {
        panic!("{value:?}")
    };
    let Some(Value::Bytes(bytes)) = get(&mut mgmt, &definition).await else {
        panic!("no definition")
    };
    let original: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    // Archive R3-N1: nor may a builtin stand in for a captured Block.
    let mut added = original.clone();
    added["blocks"]["extra"] = serde_json::json!("builtin:echo");
    let mut substituted = original.clone();
    substituted["blocks"]["c"] = serde_json::json!("builtin:echo");
    for (json, why) in [(added, "does not hold"), (substituted, "a builtin")] {
        let blob = put_value(
            &mut mgmt,
            "blobs",
            Value::Bytes(serde_json::to_vec(&json).unwrap()),
        )
        .await
        .unwrap();
        let mut edited = value.clone();
        if let Value::Map(map) = &mut edited {
            map.insert(
                "definition".to_string(),
                Reference::new(blob.to_string()).to_value(),
            );
        }
        let other = put_value(&mut mgmt, "checkpoints", edited).await.unwrap();
        let refused = restore(&mut mgmt, other[1].parse().unwrap(), none())
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, Error::Conflict { message } if message.contains(why)),
            "{why}: {refused}"
        );
    }
    release(&mut mgmt, inst).await;
}

/// A guest that arms timers 0 to 3 and watches 0 and 1 and idles, never
/// reading its mailbox: only timer 3 (10 ms) and watch 1 (`watch_ms`)
/// fire.
fn unread_ordering(watch_ms: u64) -> String {
    let watch = format!(r#"{{"path":"iso/time/after/{watch_ms}","tag":"w1"}}"#);
    scripted(
        &[(
            &[
                ("iso/timers", r#"{"ms":600000,"tag":"t0"}"#),
                ("iso/timers", r#"{"ms":600000,"tag":"t1"}"#),
                ("iso/timers", r#"{"ms":600000,"tag":"t2"}"#),
                ("iso/timers", r#"{"ms":10,"tag":"t3"}"#),
                (
                    "iso/watches",
                    r#"{"path":"iso/time/after/600000","tag":"w0"}"#,
                ),
                ("iso/watches", &watch),
            ],
            1,
        )],
        "",
    )
}

/// The `(kind, id)` of each unread event a captured Block entry holds, in
/// order.
fn unread_of(entry: &Value) -> Vec<(String, u64)> {
    let Some(Value::Array(unread)) = field(entry, "iso/unread") else {
        return Vec::new();
    };
    unread
        .iter()
        .map(
            |event| match (field(event, "timer"), field(event, "watch")) {
                (Some(id), _) => ("timer".to_string(), number(Some(id))),
                (_, Some(id)) => ("watch".to_string(), number(Some(id))),
                _ => panic!("{event:?}"),
            },
        )
        .collect()
}

/// Spec 16 (semantics R2-1, R2-2): unread timer and watch events cross a
/// restore in mailbox order — `[timer 3, watch 1]`, not grouped by kind or
/// sorted by id — under `Seeded` and `Simulation`, so a fork reads them
/// as the original's continuation would. (A simulated Block stays runnable
/// on its unread first event, and its virtual clock with it, so there the
/// two are due at one instant; the scheduler fires the timer first.) Under
/// `Seeded` the two fire on wall time, 20 ms apart, so a stalled host may
/// post them either way round: there the fork must keep whichever order the
/// original captured.
#[tokio::test(flavor = "multi_thread")]
async fn unread_events_cross_a_restore_in_order() {
    let expected = vec![("timer".to_string(), 3), ("watch".to_string(), 1)];
    for (mode, determinism, watch_ms) in [
        ("seeded", Determinism::Seeded { seed: 5 }, 30),
        ("simulation", Determinism::Simulation { seed: 5 }, 10),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_with(
            config().with_determinism(determinism),
            ScriptedStdio::interactive(),
        );
        let mut mgmt = runtime.management_store(dir.path());
        let inst = spawn(
            &mut mgmt,
            dir.path(),
            "held",
            &[("c", &unread_ordering(watch_ms), &[], none())],
            &[],
            &[],
        )
        .await;
        // Captures until both events are delivered.
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let id = loop {
            let id = checkpoint(&mut mgmt, inst).await.unwrap();
            let captured = entry(&mut mgmt, id, "held/c").await;
            if unread_of(&captured).len() == 2 {
                break id;
            }
            put(
                &mut mgmt,
                &format!("checkpoints/{id}"),
                serde_json::Value::Null,
            )
            .await
            .unwrap();
            assert!(
                std::time::Instant::now() < deadline,
                "{mode}: {:?}",
                field(&captured, "iso")
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let captured = unread_of(&entry(&mut mgmt, id, "held/c").await);
        let expected = if mode == "simulation" {
            assert_eq!(captured, expected, "{mode}");
            expected.clone()
        } else {
            let mut sorted = captured.clone();
            sorted.sort();
            let mut both = expected.clone();
            both.sort();
            assert_eq!(sorted, both, "{mode}: {captured:?}");
            captured
        };
        let fork = restore(&mut mgmt, id, none()).await.unwrap();
        turn_when(&mut mgmt, fork, "held/c#2", |t| {
            number(field(t, "turns")) > 2
        })
        .await;
        let again = checkpoint(&mut mgmt, fork).await.unwrap();
        assert_eq!(
            unread_of(&entry(&mut mgmt, again, "held/c#2").await),
            expected,
            "{mode}"
        );
        release(&mut mgmt, fork).await;
        release(&mut mgmt, inst).await;
    }
}

/// A guest that arms a 10 s timer, a watch on the console, sets the
/// terminal raw, and idles (its timer running: an idle instance is not
/// held).
fn arming() -> String {
    scripted(
        &[(
            &[
                ("iso/timers", r#"{"ms":10000,"tag":"long"}"#),
                ("iso/watches", r#"{"path":"iso/console/ready","tag":"tty"}"#),
                ("iso/console/tty/mode", r#""raw""#),
            ],
            1,
        )],
        "",
    )
}

/// Spec 16 (semantics F7): a checkpoint holds the `/iso` state — a live
/// timer's remaining span (below its whole span), a watch, the next ids
/// and the terminal mode — and the restored Block holds it again.
#[tokio::test(flavor = "multi_thread")]
async fn iso_timers_watches_and_the_terminal_cross_a_restore() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::terminal(24, 80));
    let mut mgmt = runtime.management_store(dir.path());
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &arming(), &[], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("idle")).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let id = checkpoint(&mut mgmt, inst).await.unwrap();
    let iso = field(&entry(&mut mgmt, id, "held/c").await, "iso").unwrap();
    let remaining = number(field(&iso, "timers/0/remaining_ms"));
    assert!(remaining > 0 && remaining < 10000, "{iso:?}");
    assert_eq!(field(&iso, "timers/0/tag"), Some(Value::from("long")));
    assert_eq!(
        field(&iso, "watches/0/path"),
        Some(Value::from("iso/console/ready"))
    );
    assert_eq!(field(&iso, "next_timer"), Some(Value::Unsigned(1)));
    assert_eq!(field(&iso, "next_watch"), Some(Value::Unsigned(1)));
    assert_eq!(field(&iso, "tty_mode"), Some(Value::from("raw")));
    // The fork holds it all again; its timer never earlier than the
    // original's.
    let fork = restore(&mut mgmt, id, none()).await.unwrap();
    turn_when(&mut mgmt, fork, "held/c#2", status_is("idle")).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let again = checkpoint(&mut mgmt, fork).await.unwrap();
    let forked = field(&entry(&mut mgmt, again, "held/c#2").await, "iso").unwrap();
    assert!(number(field(&forked, "timers/0/remaining_ms")) <= remaining);
    assert_eq!(field(&forked, "watches/0/tag"), Some(Value::from("tty")));
    assert_eq!(field(&forked, "next_timer"), Some(Value::Unsigned(1)));
    assert_eq!(field(&forked, "next_watch"), Some(Value::Unsigned(1)));
    assert_eq!(field(&forked, "tty_mode"), Some(Value::from("raw")));
    release(&mut mgmt, fork).await;
    release(&mut mgmt, inst).await;
}

/// Spec 16 (archive S1): a guest-chosen value shaped like a Reference — a
/// timer tag naming a page that is not there, a path out of the store, an
/// item name — is held encoded: the capture commits, counts nothing for
/// it, and the fork holds the guest's tags again.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_tag_shaped_like_a_reference_is_only_data() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let mut mgmt = runtime.management_store(dir.path());
    let item = format!("pages/sha256_{}", "0".repeat(64));
    let wat = scripted(
        &[(
            &[
                ("iso/timers", r#"{"ms":10000,"tag":{"path":"pages/x"}}"#),
                (
                    "iso/timers",
                    r#"{"ms":10000,"tag":{"path":"blobs/../../dev/zero"}}"#,
                ),
                (
                    "iso/timers",
                    &format!(r#"{{"ms":10000,"tag":{{"path":"{item}"}}}}"#),
                ),
            ],
            1,
        )],
        "",
    );
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &wat, &[], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("idle")).await;
    let id = checkpoint(&mut mgmt, inst).await.unwrap();
    let iso = field(&entry(&mut mgmt, id, "held/c").await, "iso").unwrap();
    let Some(Value::String(timers)) = field(&iso, "timers/encoded") else {
        panic!("the tags are not held encoded: {iso:?}")
    };
    for tag in ["pages/x", "blobs/../../dev/zero", item.as_str()] {
        assert!(timers.contains(tag), "{timers}");
    }
    let fork = restore(&mut mgmt, id, none()).await.unwrap();
    turn_when(&mut mgmt, fork, "held/c#2", status_is("idle")).await;
    let again = checkpoint(&mut mgmt, fork).await.unwrap();
    let forked = field(&entry(&mut mgmt, again, "held/c#2").await, "iso").unwrap();
    let Some(Value::String(timers)) = field(&forked, "timers/encoded") else {
        panic!("{forked:?}")
    };
    for tag in ["pages/x", "blobs/../../dev/zero", item.as_str()] {
        assert!(timers.contains(tag), "{timers}");
    }
    release(&mut mgmt, fork).await;
    release(&mut mgmt, inst).await;
}

/// Spec 16 (semantics F6): the pages replies are written into count, with
/// no help from the hint: under verification, a capture after a reply
/// changed page 1 (the counter's `iso/random/int` answer at tick 4000),
/// which the counter's hint never reports, is complete.
#[tokio::test(flavor = "multi_thread")]
async fn replies_count_as_written_pages() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let mut mgmt = runtime.management_store(dir.path()).with_verification(true);
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &counter_wat(), &["100000", "600000", "3000"], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    let first = checkpoint(&mut mgmt, inst).await.unwrap();
    put(
        &mut mgmt,
        &block_at(inst, "held/c", "step"),
        serde_json::json!({"budget": 1000}),
    )
    .await
    .unwrap();
    let second = checkpoint(&mut mgmt, inst).await.unwrap();
    assert_ne!(
        field(&entry(&mut mgmt, first, "held/c").await, "memory/pages/1"),
        field(&entry(&mut mgmt, second, "held/c").await, "memory/pages/1"),
        "page 1 did not change"
    );
    release(&mut mgmt, inst).await;
}

/// Spec 16 (semantics F3): a fork restored held with unaccepted effects
/// runs no ordinary turn until they are accepted — even captured stopped,
/// when releasing the management hold and the stop hold would leave it
/// unheld.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_fork_never_runs_its_unaccepted_effects() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let imports = HashMap::from([(
        "out".to_string(),
        host_store(structfs_core_store::MemoryStore::new()),
    )]);
    let mut mgmt = runtime.management_store(dir.path()).with_imports(imports);
    let wat = scripted(
        &[
            (&[("services/out/x", "1")], 3),
            (&[("services/out/y", "2")], 1),
        ],
        "",
    );
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &wat, &[], none())],
        &["c:/services/out -> $out"],
        &["out"],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    let id = checkpoint(&mut mgmt, inst).await.unwrap();
    let fork = restore(&mut mgmt, id, serde_json::json!({"start": "held"}))
        .await
        .unwrap();
    let paused = format!("instances/outstanding/{fork}/paused");
    let refused = put(&mut mgmt, &paused, serde_json::json!(false))
        .await
        .unwrap_err();
    assert!(matches!(refused, Error::Conflict { .. }), "{refused}");
    // Resuming the stop hold leaves it held by its unaccepted effects.
    put(
        &mut mgmt,
        &block_at(fork, "held/c#2", "turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let turn = get(&mut mgmt, &block_at(fork, "held/c#2", "turn"))
        .await
        .unwrap();
    assert_eq!(number(field(&turn, "turns")), 1, "{turn:?}");
    assert_eq!(field(&turn, "held"), Some(Value::Bool(true)));
    // Accepted and released, it runs.
    put(
        &mut mgmt,
        &format!("instances/outstanding/{fork}/accept"),
        serde_json::json!(["services/out"]),
    )
    .await
    .unwrap();
    put(&mut mgmt, &paused, serde_json::json!(false))
        .await
        .unwrap();
    turn_when(&mut mgmt, fork, "held/c#2", |t| {
        number(field(t, "turns")) > 1
    })
    .await;
    release(&mut mgmt, fork).await;
    release(&mut mgmt, inst).await;
}

/// A guest whose wake set waits 1 s of `iso/time/after`, then finishes.
fn after_sleeper() -> String {
    let wake = r#"{"watches":[{"path":"iso/time/after/1000","tag":"a"}]}"#;
    scripted(&[(&[("iso/turn/wake", wake)], 1), (&[], 2)], "")
}

/// Spec 16 (semantics F5): under the virtual clock a wake-set time wake is
/// due at the instant fixed when the Block went idle; a checkpoint holds
/// that instant and a restore keeps it, rather than measuring the span again
/// from the restore, so the fork wakes when the original would. (`Seeded`
/// waits a time wake in wall time, which leaves the 1 s to checkpoint in.)
#[tokio::test(flavor = "multi_thread")]
async fn a_restored_time_wake_keeps_its_instant() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(
        config().with_determinism(Determinism::Seeded { seed: 4 }),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = runtime.management_store(dir.path());
    let a = spawn(
        &mut mgmt,
        dir.path(),
        "a",
        &[("c", &after_sleeper(), &[], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, a, "a/c", status_is("idle")).await;
    // Checkpointed while its wake is pending.
    put(
        &mut mgmt,
        &format!("instances/outstanding/{a}/paused"),
        serde_json::json!(true),
    )
    .await
    .unwrap();
    let id = checkpoint(&mut mgmt, a).await.unwrap();
    let captured = entry(&mut mgmt, id, "a/c").await;
    let due = match field(&captured, "wake_after") {
        Some(Value::Array(instants)) => instants[0].clone(),
        other => panic!("no fixed instant: {other:?} in {captured:?}"),
    };
    let fork = restore(&mut mgmt, id, serde_json::json!({"start": "held"}))
        .await
        .unwrap();
    let again = checkpoint(&mut mgmt, fork).await.unwrap();
    let recaptured = entry(&mut mgmt, again, "a/c#2").await;
    assert_eq!(
        field(&recaptured, "wake_after"),
        Some(Value::Array(vec![due])),
        "{recaptured:?}"
    );
    release(&mut mgmt, fork).await;
    release(&mut mgmt, a).await;
}

/// `value` with `edit` applied to block `key`'s entry.
fn edited_block(
    value: &Value,
    key: &str,
    edit: impl FnOnce(&mut BTreeMap<String, Value>),
) -> Value {
    let mut value = value.clone();
    if let Value::Map(map) = &mut value {
        if let Some(Value::Map(blocks)) = map.get_mut("blocks") {
            if let Some(Value::Map(entry)) = blocks.get_mut(key) {
                edit(entry);
            }
        }
    }
    value
}

/// Spec 16 (semantics F12, archive S8): a restore checks the artifact's
/// replay key against the checkpoint's before anything runs, and loads each
/// Block's artifact from its blob in the checkpoint — a definition naming
/// anything else is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_checks_the_replay_key_and_the_artifact() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let mut mgmt = runtime.management_store(dir.path());
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &counter_wat(), &["100000", "600000", "3000"], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    let id = checkpoint(&mut mgmt, inst).await.unwrap();
    let value = get(&mut mgmt, &format!("checkpoints/{id}")).await.unwrap();
    let rekeyed = edited_block(&value, "held/c", |entry| {
        entry.insert("replay_key".to_string(), Value::from("turn-counter/2"));
    });
    let other = put_value(&mut mgmt, "checkpoints", rekeyed).await.unwrap();
    let refused = restore(&mut mgmt, other[1].parse().unwrap(), none())
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, Error::Conflict { message } if message.contains("replay key")),
        "{refused}"
    );
    // Another blob as the block's artifact than its definition names.
    let blob = put_value(&mut mgmt, "blobs", Value::Bytes(b"(module)".to_vec()))
        .await
        .unwrap();
    let swapped = edited_block(&value, "held/c", |entry| {
        entry.insert(
            "artifact".to_string(),
            Reference::new(blob.to_string()).to_value(),
        );
    });
    let other = put_value(&mut mgmt, "checkpoints", swapped).await.unwrap();
    let refused = restore(&mut mgmt, other[1].parse().unwrap(), none())
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, Error::Conflict { message } if message.contains("artifact")),
        "{refused}"
    );
    release(&mut mgmt, inst).await;
}

// === Observation (spec 16, *Observation*) ===

/// Read `observe/<path>` of instance `inst`'s Block `key`.
async fn observe(
    mgmt: &mut ManagementStore,
    inst: u64,
    key: &str,
    path: &str,
) -> Result<Option<Value>, Error> {
    let at = block_at(inst, key, &format!("observe/{path}"));
    tokio::time::timeout(Duration::from_secs(20), mgmt.read_detached(&self::at(&at)))
        .await
        .unwrap_or_else(|_| panic!("observe {at} wedged"))
        .map(|found| found.map(|record| record.as_value().unwrap().clone()))
}

/// Block `key`'s memory and globals as checkpoint `id` holds them.
async fn image(mgmt: &mut ManagementStore, id: u64, key: &str) -> (Value, Value) {
    let entry = entry(mgmt, id, key).await;
    (
        field(&entry, "memory").unwrap(),
        field(&entry, "globals").unwrap(),
    )
}

/// The counter's four counter pages as `observe/pages` reads them, at
/// stamp `n`.
fn counters_at(n: i64) -> Value {
    Value::Array(
        [n, n - n % 16, n - n % 256, n - n % 4096]
            .into_iter()
            .map(Value::Integer)
            .collect(),
    )
}

/// Spec 16, *Inspecting a held instance in place*: an instance never
/// captured pays a full capture for its first rollback base only. Each
/// later base, after the Block ran on, is incremental against the one
/// before (zaqaru's prototype paid a full image hash at every pause), and
/// every observation still sees the state at its own boundary — checked
/// with verification too, which hashes every page and holds the hint to
/// the previous base.
#[tokio::test(flavor = "multi_thread")]
async fn observing_a_never_captured_instance_again_is_incremental() {
    for verify in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_with(config(), ScriptedStdio::interactive());
        let mut mgmt = runtime
            .management_store(dir.path())
            .with_verification(verify);
        let inst = spawn(
            &mut mgmt,
            dir.path(),
            "held",
            &[("c", &counter_wat(), &["100000", "600000", "3000"], none())],
            &[],
            &[],
        )
        .await;
        turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
        let hashed = |mgmt: &ManagementStore| {
            mgmt.instance(&at(&format!("instances/outstanding/{inst}")))
                .and_then(|instance| instance.cell("c"))
                .map(|cell| cell.usage().counters["observation_base_pages_hashed"].value)
                .unwrap()
        };
        assert_eq!(
            observe(&mut mgmt, inst, "held/c", "count").await.unwrap(),
            Some(Value::Integer(3000))
        );
        let full = hashed(&mgmt);
        assert!(full >= 4, "{full}");
        let mut total = full;
        for count in [3007, 3014, 3021] {
            put(
                &mut mgmt,
                &block_at(inst, "held/c", "step"),
                serde_json::json!({"budget": 7}),
            )
            .await
            .unwrap();
            assert_eq!(
                observe(&mut mgmt, inst, "held/c", "count").await.unwrap(),
                Some(Value::Integer(count)),
                "verify {verify}"
            );
            assert_eq!(
                observe(&mut mgmt, inst, "held/c", "pages").await.unwrap(),
                Some(counters_at(count)),
                "verify {verify}"
            );
            let now = hashed(&mgmt);
            match verify {
                // Verification hashes every page, every time.
                true => assert_eq!(now - total, full, "verify"),
                false => assert!(
                    now - total < full,
                    "a later base hashed {} pages, as many as the first ({full})",
                    now - total
                ),
            }
            total = now;
        }
        // A capture since: the next base is incremental against it.
        checkpoint(&mut mgmt, inst).await.unwrap();
        put(
            &mut mgmt,
            &block_at(inst, "held/c", "step"),
            serde_json::json!({"budget": 7}),
        )
        .await
        .unwrap();
        assert_eq!(
            observe(&mut mgmt, inst, "held/c", "pages").await.unwrap(),
            Some(counters_at(3028))
        );
        release(&mut mgmt, inst).await;
    }
}

/// Spec 16 test 11, `observation_in_place_rolls_back`: on a held instance,
/// `observe/count` and `observe/pages` answer; the Block's memory and
/// globals are unchanged afterwards (two checkpoints, before and after,
/// hold the same image), the transcript is unchanged, and verification
/// passes. The first observation of an instance never captured takes a
/// full capture first. With `turn-counter-badhint` verification fails the
/// observation `conflict`; with `turn-counter-nohint` the observation
/// rolls back by comparing every page.
#[tokio::test(flavor = "multi_thread")]
async fn observation_in_place_rolls_back() {
    for (wat, hinted) in [(counter_wat(), true), (counter_nohint(), false)] {
        let dir = tempfile::tempdir().unwrap();
        let (transcripts, provider) = shared_transcripts();
        let runtime = runtime_with(
            config().with_transcripts(TranscriptMode::Record(provider)),
            ScriptedStdio::interactive(),
        );
        let mut mgmt = runtime.management_store(dir.path()).with_verification(true);
        let inst = spawn(
            &mut mgmt,
            dir.path(),
            "held",
            &[("c", &wat, &["100000", "600000", "3000"], none())],
            &[],
            &[],
        )
        .await;
        let held = turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
        let recorded = ops_of(&transcripts, "held/c").await;
        // Never captured: the first observation's base is a full capture.
        assert!(names(&mut mgmt, "pages").await.is_empty());
        assert_eq!(
            observe(&mut mgmt, inst, "held/c", "count").await.unwrap(),
            Some(Value::Integer(3000)),
            "hinted {hinted}"
        );
        assert!(names(&mut mgmt, "pages").await.len() >= 4);
        // Two checkpoints, so the hint's own report in page 0 is settled.
        checkpoint(&mut mgmt, inst).await.unwrap();
        let before = checkpoint(&mut mgmt, inst).await.unwrap();
        assert_eq!(
            observe(&mut mgmt, inst, "held/c", "pages").await.unwrap(),
            Some(counters_at(3000))
        );
        let hash = observe(&mut mgmt, inst, "held/c", "hash").await.unwrap();
        assert!(matches!(hash, Some(Value::Integer(_))), "{hash:?}");
        assert_eq!(
            observe(&mut mgmt, inst, "held/c", "nothing").await.unwrap(),
            None
        );
        let after = checkpoint(&mut mgmt, inst).await.unwrap();
        assert_eq!(
            image(&mut mgmt, before, "held/c").await,
            image(&mut mgmt, after, "held/c").await,
            "hinted {hinted}: the observations left a trace"
        );
        // Nothing recorded, nothing changed in the Block's turns.
        assert_eq!(ops_of(&transcripts, "held/c").await, recorded);
        assert_eq!(
            get(&mut mgmt, &block_at(inst, "held/c", "turn")).await,
            Some(held)
        );
        // It goes on from where it was: the next step's count follows.
        put(
            &mut mgmt,
            &block_at(inst, "held/c", "step"),
            serde_json::json!({"budget": 7}),
        )
        .await
        .unwrap();
        assert_eq!(
            observe(&mut mgmt, inst, "held/c", "count").await.unwrap(),
            Some(Value::Integer(3007))
        );
        // And the step's own writes survive that observation (its base is
        // the step's boundary, not the one before).
        assert_eq!(
            observe(&mut mgmt, inst, "held/c", "pages").await.unwrap(),
            Some(counters_at(3007))
        );
        release(&mut mgmt, inst).await;
    }

    // A hint that never reports the arena: verification fails the
    // observation `conflict`, and the Block is rolled back all the same.
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let mut mgmt = runtime.management_store(dir.path()).with_verification(true);
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[(
            "c",
            &counter_badhint(),
            &["100000", "600000", "3000"],
            none(),
        )],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    checkpoint(&mut mgmt, inst).await.unwrap();
    let before = checkpoint(&mut mgmt, inst).await.unwrap();
    let refused = observe(&mut mgmt, inst, "held/c", "count")
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, Error::Conflict { message } if message.contains("under-reported page 6")),
        "{refused}"
    );
    let after = checkpoint(&mut mgmt, inst).await.unwrap();
    assert_eq!(
        image(&mut mgmt, before, "held/c").await,
        image(&mut mgmt, after, "held/c").await
    );
    release(&mut mgmt, inst).await;
}

/// Spec 16 test 12, `observation_turns_are_confined`: an observation
/// turn's write to `iso/console/tx`, read of `iso/random/int` and call to
/// its peer are refused `permission_denied` (status -2), and its
/// `memory.grow` returns -1, held or running. A write to `observe/…` is
/// refused `permission_denied`, and a run-driven Block has no observation
/// turns.
#[tokio::test(flavor = "multi_thread")]
async fn observation_turns_are_confined() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let mut mgmt = runtime.management_store(dir.path());
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[
            ("c", &counter_wat(), &["100000", "600000", "3000"], none()),
            ("p", &counter_wat(), &["100000", "600000"], none()),
        ],
        &["c:/services/peer -> p"],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    let refused = Value::Array([-2, -2, -2, -1].into_iter().map(Value::Integer).collect());
    assert_eq!(
        observe(&mut mgmt, inst, "held/c", "probe").await.unwrap(),
        Some(refused.clone())
    );
    // A running Block's live view is confined alike.
    let live = spawn(
        &mut mgmt,
        dir.path(),
        "live",
        &[("c", &counter_wat(), &["1000000000"], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, live, "live/c", status_is("running")).await;
    assert_eq!(
        observe(&mut mgmt, live, "live/c", "probe").await.unwrap(),
        Some(refused)
    );
    let ran = observe(&mut mgmt, live, "live/c", "count").await.unwrap();
    assert!(matches!(ran, Some(Value::Integer(n)) if n > 0), "{ran:?}");
    release(&mut mgmt, live).await;
    // A Block that has not started has no observation turns yet.
    let lazy = observe(&mut mgmt, inst, "held/p", "count")
        .await
        .unwrap_err();
    assert!(matches!(lazy, Error::Conflict { .. }), "{lazy}");
    let written = put(
        &mut mgmt,
        &block_at(inst, "held/c", "observe/count"),
        serde_json::json!(1),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(written, Error::PermissionDenied { .. }),
        "{written}"
    );
    release(&mut mgmt, inst).await;
}

/// Spec 16, *Inspecting the past: forks*: a checkpoint is observed through
/// a held fork, which answers as the original did at the checkpoint, and
/// is then released; the original is untouched.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_fork_observes_the_past() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let mut mgmt = runtime.management_store(dir.path()).with_verification(true);
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &counter_wat(), &["100000", "600000", "3000"], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    let hash = observe(&mut mgmt, inst, "held/c", "hash").await.unwrap();
    let id = checkpoint(&mut mgmt, inst).await.unwrap();
    // The original moves on.
    put(
        &mut mgmt,
        &block_at(inst, "held/c", "step"),
        serde_json::json!({"budget": 2000}),
    )
    .await
    .unwrap();
    assert_eq!(
        observe(&mut mgmt, inst, "held/c", "count").await.unwrap(),
        Some(Value::Integer(5000))
    );
    let fork = restore(&mut mgmt, id, serde_json::json!({"start": "held"}))
        .await
        .unwrap();
    for _ in 0..2 {
        assert_eq!(
            observe(&mut mgmt, fork, "held/c#2", "count").await.unwrap(),
            Some(Value::Integer(3000))
        );
        assert_eq!(
            observe(&mut mgmt, fork, "held/c#2", "pages").await.unwrap(),
            Some(counters_at(3000))
        );
        assert_eq!(
            observe(&mut mgmt, fork, "held/c#2", "hash").await.unwrap(),
            hash
        );
    }
    release(&mut mgmt, fork).await;
    assert_eq!(
        observe(&mut mgmt, inst, "held/c", "count").await.unwrap(),
        Some(Value::Integer(5000))
    );
    release(&mut mgmt, inst).await;
}

/// Spec 16 test 28, `references_never_have_effects`: walking the whole
/// management store with `check_read_consistency`, which dereferences every
/// `Reference` it returns, sends no Request to any Block and runs no turn —
/// no observation turn either. `store` and `observe` are reachable only
/// through their `endpoints` strings.
#[tokio::test(flavor = "multi_thread")]
async fn references_never_have_effects() {
    let dir = tempfile::tempdir().unwrap();
    let (transcripts, provider) = shared_transcripts();
    let observations = host_store(LogStore::open(MemoryAppendBacking::new()).unwrap());
    let runtime = runtime_with(
        config()
            .with_transcripts(TranscriptMode::Record(provider))
            .with_observation_log(observations.clone()),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = runtime.management_store(dir.path());
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &counter_wat(), &["100000", "600000", "3000"], none())],
        &[],
        &[],
    )
    .await;
    let held = turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    checkpoint(&mut mgmt, inst).await.unwrap();
    let recorded = ops_of(&transcripts, "held/c").await;
    structfs_core_store::conformance::check_read_consistency(
        &mut Blocking(&mut mgmt),
        &path!(""),
        12,
    );
    assert_eq!(ops_of(&transcripts, "held/c").await, recorded);
    assert_eq!(
        get(&mut mgmt, &block_at(inst, "held/c", "turn")).await,
        Some(held)
    );
    assert!(read_log(&observations).await.unwrap().is_empty());
    // Named, never linked.
    let block = get(&mut mgmt, &block_at(inst, "held/c", "")).await.unwrap();
    let observe_at = block_at(inst, "held/c", "observe");
    assert_eq!(
        field(&block, "endpoints/observe"),
        Some(Value::String(observe_at.clone()))
    );
    for descriptor in ["", "/count", "/a/b"] {
        let meta = get(&mut mgmt, &format!("meta/{observe_at}{descriptor}"))
            .await
            .unwrap();
        assert_eq!(field(&meta, "class"), Some(Value::from("observation")));
        assert_eq!(field(&meta, "writable"), Some(Value::Bool(false)));
    }
    // Following the string runs one observation turn, witnessed apart.
    assert_eq!(
        get(&mut mgmt, &format!("{observe_at}/count")).await,
        Some(Value::Integer(3000))
    );
    let witnessed = read_log(&observations).await.unwrap();
    // Every operation of the turn, its read of `iso/turn/woke` included.
    for path in ["iso/turn/woke", "iso/server/observe/pending"] {
        assert!(
            witnessed
                .iter()
                .any(|entry| field(entry, "path") == Some(Value::from(path))),
            "{path}: {witnessed:?}"
        );
    }
    assert_eq!(ops_of(&transcripts, "held/c").await, recorded);
    release(&mut mgmt, inst).await;
}

/// A seeded counter run to 12000 through a management store (verifying),
/// recorded or replayed, its session log and observation log kept; with a
/// viewer pulling `observe/count`, `pages` and `probe` at random wall-clock
/// times while it runs, when `viewed`. Its transcript lines, its session
/// log, and the observation log.
async fn viewed_run(
    transcripts: &Transcripts,
    mode: TranscriptMode,
    viewed: bool,
    seed: u64,
) -> (Vec<Value>, Vec<Value>, Vec<Value>) {
    let dir = tempfile::tempdir().unwrap();
    let session = host_store(LogStore::open(MemoryAppendBacking::new()).unwrap());
    let observations = host_store(LogStore::open(MemoryAppendBacking::new()).unwrap());
    let runtime = runtime_with(
        config()
            .with_transcripts(mode)
            .with_determinism(Determinism::Seeded { seed: 7 })
            .with_session_log(session.clone())
            .with_observation_log(observations.clone()),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = runtime.management_store(dir.path()).with_verification(true);
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "v",
        &[("c", &counter_wat(), &["12000"], none())],
        &[],
        &[],
    )
    .await;
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let viewer = viewed.then(|| {
        let (mut mgmt, done) = (mgmt.clone(), done.clone());
        tokio::spawn(async move {
            let mut rng = seed;
            let mut answered = 0;
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                rng = rng
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let path = ["count", "pages", "probe"][(rng >> 33) as usize % 3];
                if let Ok(Some(_)) = observe(&mut mgmt, inst, "v/c", path).await {
                    answered += 1;
                }
                tokio::time::sleep(Duration::from_micros((rng >> 40) % 3000)).await;
            }
            answered
        })
    });
    let status = tokio::time::timeout(
        Duration::from_secs(60),
        get(&mut mgmt, &format!("instances/outstanding/{inst}/wait")),
    )
    .await
    .expect("the viewed run never finished")
    .unwrap();
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        field(&status, "state"),
        Some(Value::from("stopped")),
        "{status:?}"
    );
    assert_eq!(field(&status, "code"), Some(Value::Integer(0)));
    if let Some(viewer) = viewer {
        assert!(viewer.await.unwrap() > 0, "the viewer saw nothing");
    }
    release(&mut mgmt, inst).await;
    let log = transcripts.lock().unwrap()["v/c"].clone();
    (
        read_log(&log).await.unwrap(),
        read_log(&session).await.unwrap(),
        read_log(&observations).await.unwrap(),
    )
}

/// Spec 16 test 27, `viewers_leave_recordings_and_replays_alone`: a
/// recorded seeded run of `turn-counter` with a live viewer pulling
/// `observe/…` throughout, and its replay with a viewer pulling at other
/// times: the transcript and session log equal an unviewed run's byte for
/// byte, the replay does not diverge, and the refused operations inside
/// observation turns appear in no transcript (only in the observation
/// log). Every run verifies its live views: no page outside the arena
/// changed across any observation turn. With `turn-counter-leaky` under
/// verification the first observation turn fails the Block `conflict`;
/// with `turn-counter-heapalloc` every observation import is refused, so
/// nothing is answered.
#[tokio::test(flavor = "multi_thread")]
async fn viewers_leave_recordings_and_replays_alone() {
    let (plain, plain_provider) = shared_transcripts();
    let (lines, session, unwatched) =
        viewed_run(&plain, TranscriptMode::Record(plain_provider), false, 1).await;
    assert!(unwatched.is_empty());
    let (viewed, provider) = shared_transcripts();
    let (viewed_lines, viewed_session, watched) =
        viewed_run(&viewed, TranscriptMode::Record(provider.clone()), true, 2).await;
    assert_eq!(viewed_lines, lines, "a viewer changed the transcript");
    assert_eq!(viewed_session, session, "a viewer changed the session log");
    // The refusals are witnessed apart, never recorded.
    let refused = |log: &[Value]| {
        log.iter()
            .any(|e| field(e, "outcome") == Some(Value::from("failed:permission_denied")))
    };
    assert!(refused(&watched), "{watched:?}");
    assert!(!lines.iter().any(|line| {
        field(line, "path").is_some_and(|p| {
            p == Value::from("iso/console/tx") || p == Value::from("iso/server/observe/pending")
        })
    }));
    // Replayed, viewed at other times: no divergence, nothing recorded.
    let (replayed, _, _) = viewed_run(&viewed, TranscriptMode::Replay(provider), true, 3).await;
    assert_eq!(replayed, lines);

    // A leaky viewer's first observation turn fails the Block.
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let mut mgmt = runtime.management_store(dir.path()).with_verification(true);
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "leaky",
        &[("c", &counter_leaky(), &["1000000000"], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "leaky/c", status_is("running")).await;
    let failed = observe(&mut mgmt, inst, "leaky/c", "count")
        .await
        .unwrap_err();
    assert!(
        matches!(&failed, Error::Conflict { message } if message.contains("outside its arena")),
        "{failed}"
    );
    let status = get(&mut mgmt, &format!("instances/outstanding/{inst}/wait"))
        .await
        .unwrap();
    assert_eq!(field(&status, "state"), Some(Value::from("failed")));
    release(&mut mgmt, inst).await;

    // One that keeps its heap allocator is refused every delivery: its
    // Requests go unanswered, and (unverified: its allocator's own state
    // is outside the arena) it runs on.
    let mut mgmt = runtime.management_store(dir.path());
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "heap",
        &[("c", &counter_heapalloc(), &["1000000000"], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "heap/c", status_is("running")).await;
    let unanswered = observe(&mut mgmt, inst, "heap/c", "count")
        .await
        .unwrap_err();
    assert!(
        matches!(unanswered, Error::DeadlineExceeded { .. }),
        "{unanswered}"
    );
    release(&mut mgmt, inst).await;
}

// === Observation: the review round ===

/// The counter spawned as `held/c` with `args`, through a fresh runtime and
/// management store (`verify`ing), transcripts recorded.
async fn counter_instance(
    wat: &str,
    args: &[&str],
    verify: bool,
) -> (
    Runtime,
    ManagementStore,
    tempfile::TempDir,
    Transcripts,
    u64,
) {
    let dir = tempfile::tempdir().unwrap();
    let (transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config().with_transcripts(TranscriptMode::Record(provider)),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = runtime
        .management_store(dir.path())
        .with_verification(verify);
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", wat, args, none())],
        &[],
        &[],
    )
    .await;
    (runtime, mgmt, dir, transcripts, inst)
}

/// The turn lines `key`'s transcript holds.
async fn turn_lines(transcripts: &Transcripts, key: &str) -> usize {
    ops_of(transcripts, key)
        .await
        .iter()
        .filter(|line| field(line, "op") == Some(Value::from("turn")))
        .count()
}

/// Review W2: a page of the arena that only the arena restore covers (the
/// hint does not name it, no delivery lands in it) is put back after an
/// observation turn — held, from the base, and running, from the copy taken
/// before the turn: the next observation finds it as it was.
#[tokio::test(flavor = "multi_thread")]
async fn an_arena_page_is_put_back_held_and_live() {
    for (args, status) in [
        (&["100000", "600000", "3000"][..], "stopped"),
        (&["1000000000"][..], "running"),
    ] {
        let (_runtime, mut mgmt, _dir, _, inst) =
            counter_instance(&counter_arena_writer(), args, false).await;
        turn_when(&mut mgmt, inst, "held/c", status_is(status)).await;
        for _ in 0..2 {
            assert_eq!(
                observe(&mut mgmt, inst, "held/c", "leak").await.unwrap(),
                Some(Value::Integer(0)),
                "{status}: the arena kept an observation turn's write"
            );
        }
        release(&mut mgmt, inst).await;
    }
}

/// Review S1: an observation turn that moves `turn_stamp` (rolled back as
/// a global) leaves the stamp a checkpoint at the same boundary holds.
#[tokio::test(flavor = "multi_thread")]
async fn an_observation_leaves_the_stamp_alone() {
    let wat = counter_wat();
    assert!(wat.contains(OBSERVE_LOCALS));
    let wat = wat.replace(
        OBSERVE_LOCALS,
        &format!("{OBSERVE_LOCALS}\n    (global.set $ticks (i64.const 999999))"),
    );
    let (_runtime, mut mgmt, _dir, _, inst) =
        counter_instance(&wat, &["100000", "600000", "3000"], false).await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    let before = checkpoint(&mut mgmt, inst).await.unwrap();
    observe(&mut mgmt, inst, "held/c", "count").await.unwrap();
    let after = checkpoint(&mut mgmt, inst).await.unwrap();
    let stamp = |entry: &Value| field(entry, "stamp");
    assert_eq!(
        stamp(&entry(&mut mgmt, before, "held/c").await),
        Some(Value::Unsigned(3000))
    );
    assert_eq!(
        stamp(&entry(&mut mgmt, after, "held/c").await),
        Some(Value::Unsigned(3000))
    );
    release(&mut mgmt, inst).await;
}

/// Review S2: a debugger loop of steps and observations leaves no pages
/// behind: each rollback base's pages go with it, when the next base is
/// taken (the last base is kept across a step, for the next to be
/// incremental against), and the last when the Block ends. (R2-N1: each
/// step's observation reads the memory the step left — a base still in use
/// across the step would roll the counter pages back to the last one's.)
#[tokio::test(flavor = "multi_thread")]
async fn rollback_bases_leave_no_pages_behind() {
    let (_runtime, mut mgmt, _dir, _, inst) =
        counter_instance(&counter_wat(), &["100000", "600000", "3000"], false).await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    let step = block_at(inst, "held/c", "step");
    let mut counts = Vec::new();
    for n in 1..=6 {
        put(&mut mgmt, &step, serde_json::json!({"budget": 7}))
            .await
            .unwrap();
        observe(&mut mgmt, inst, "held/c", "count").await.unwrap();
        assert_eq!(
            observe(&mut mgmt, inst, "held/c", "pages").await.unwrap(),
            Some(counters_at(3000 + 7 * n)),
            "after step {n}"
        );
        counts.push(names(&mut mgmt, "pages").await.len());
    }
    // The last base is kept when the Block next runs, and goes with it.
    put(&mut mgmt, &step, serde_json::json!({"budget": 7}))
        .await
        .unwrap();
    assert!(counts.iter().all(|n| *n <= 6), "{counts:?}");
    let kept = names(&mut mgmt, "pages").await.len();
    assert!((1..=6).contains(&kept), "{kept}");
    end(&mut mgmt, inst).await;
    assert!(names(&mut mgmt, "pages").await.is_empty());
}

/// Release instance `inst` and wait until its public Block has ended (its
/// rollback bases go with its run, after the release answers).
async fn end(mgmt: &mut ManagementStore, inst: u64) {
    let instance = mgmt
        .instance(&at(&format!("instances/outstanding/{inst}")))
        .expect("the instance");
    release(mgmt, inst).await;
    tokio::time::timeout(Duration::from_secs(20), instance.wait_public_terminal())
        .await
        .expect("the instance ended");
}

/// Review R2-N3: a page two Blocks' bases share (identical counters, in two
/// instances of one runtime) goes once neither base names it, whichever
/// base stored it; and a page a user uploaded (`write pages`) is never a
/// base's to delete, whether the upload came after the base stored the
/// same bytes or before.
#[tokio::test(flavor = "multi_thread")]
async fn base_pages_go_with_the_last_base_and_uploads_stay() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let mut mgmt = runtime.management_store(dir.path());
    let wat = counter_wat();
    let args: &[&str] = &["100000", "600000", "3000"];
    let mut insts = Vec::new();
    // The second instance's Block is keyed `held/c#2`, the third's
    // `held/c#3`. A base goes with its Block's end here (a later base, or
    // a capture, would drop it too).
    for key in ["held/c", "held/c#2", "held/c#3"] {
        let inst = spawn(
            &mut mgmt,
            dir.path(),
            "held",
            &[("c", &wat, args, none())],
            &[],
            &[],
        )
        .await;
        turn_when(&mut mgmt, inst, key, status_is("stopped")).await;
        insts.push((inst, key));
    }
    let (one, two, three) = (insts[0], insts[1], insts[2]);
    // Two bases; the second stores only the pages the first did not.
    observe(&mut mgmt, one.0, one.1, "count").await.unwrap();
    let first = names(&mut mgmt, "pages").await;
    observe(&mut mgmt, two.0, two.1, "count").await.unwrap();
    let all = names(&mut mgmt, "pages").await;
    assert!(first.iter().all(|page| all.contains(page)));
    // The first base goes; the pages the second names stay, those the
    // first stored among them (shared) included.
    end(&mut mgmt, one.0).await;
    let left = names(&mut mgmt, "pages").await;
    assert!(all
        .iter()
        .filter(|page| !first.contains(page))
        .all(|page| left.contains(page)));
    let shared: Vec<String> = left
        .iter()
        .filter(|page| first.contains(page))
        .cloned()
        .collect();
    assert!(shared.len() >= 2, "{first:?} {left:?}");
    // A user uploads one of the shared ones while the second base holds it.
    let pages = shared;
    let Some(Value::Bytes(bytes)) = get(&mut mgmt, &format!("pages/{}", pages[0])).await else {
        panic!("no page bytes")
    };
    put_value(&mut mgmt, "pages", Value::Bytes(bytes))
        .await
        .unwrap();
    // The second base goes too: only the upload stays.
    end(&mut mgmt, two.0).await;
    assert_eq!(names(&mut mgmt, "pages").await, vec![pages[0].clone()]);
    // A base that stores the uploaded bytes again (the third instance's,
    // at the same count) leaves them too.
    observe(&mut mgmt, three.0, three.1, "count").await.unwrap();
    assert!(names(&mut mgmt, "pages").await.len() > 1);
    end(&mut mgmt, three.0).await;
    assert_eq!(names(&mut mgmt, "pages").await, vec![pages[0].clone()]);
}

/// Review R2-N5: tight viewers cannot keep a running Block from its turns.
/// A boundary serves one batch — the Requests pending as it began — and
/// one posted meanwhile waits for the next, after an ordinary turn. Each
/// viewer has one Request outstanding at a time, so a batch answers at most
/// `viewers`, and the Block runs at least one ordinary turn per batch but
/// the last: `answered <= viewers * (turns + 1)` over any window (slack of
/// one batch at each edge). The counter's idle waits end at once (a 0 ms
/// deadline): an idle boundary whose wake is due serves one batch too —
/// sixteen viewers keep a Request pending at every check, so an idle Block
/// that served them before its due wake would never run again.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn tight_viewers_leave_a_running_block_its_turns() {
    for viewers in [1u64, 4, 16] {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_with(config(), ScriptedStdio::interactive());
        let mut mgmt = runtime.management_store(dir.path());
        let inst = spawn(
            &mut mgmt,
            dir.path(),
            "live",
            &[("c", &counter_wat(), &["1000000000", "0"], none())],
            &[],
            &[],
        )
        .await;
        turn_when(&mut mgmt, inst, "live/c", |turn| {
            number(field(turn, "turns")) > 0
        })
        .await;
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let answered = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let mut tasks = Vec::new();
        for _ in 0..viewers {
            let (mut mgmt, done, answered) = (mgmt.clone(), done.clone(), answered.clone());
            tasks.push(tokio::spawn(async move {
                while !done.load(std::sync::atomic::Ordering::SeqCst) {
                    if let Ok(Some(_)) = observe(&mut mgmt, inst, "live/c", "count").await {
                        answered.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                }
            }));
        }
        let turns_now = |mut mgmt: ManagementStore| async move {
            let turn = get(&mut mgmt, &block_at(inst, "live/c", "turn"))
                .await
                .unwrap();
            number(field(&turn, "turns"))
        };
        let answered_now = || answered.load(std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(200)).await;
        // The window's answers are counted within its turns: the turns
        // first at its start, last at its end.
        let turns0 = turns_now(mgmt.clone()).await;
        let answered0 = answered_now();
        tokio::time::sleep(Duration::from_millis(800)).await;
        let answered1 = answered_now();
        let turns1 = turns_now(mgmt.clone()).await;
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        for task in tasks {
            task.await.unwrap();
        }
        let (turns, answered) = (turns1 - turns0, answered1 - answered0);
        assert!(answered > 0, "viewers {viewers}: nothing answered");
        assert!(
            answered <= viewers * (turns + 2),
            "viewers {viewers}: {answered} answered over {turns} ordinary turns"
        );
        release(&mut mgmt, inst).await;
    }
}

/// Review S3: an observation turn's read of its own Block's observation
/// path (a management store wired with its meta lens declares it class
/// `observation`) is refused at once: it never waits on itself.
#[tokio::test(flavor = "multi_thread")]
async fn an_observation_turn_cannot_observe_itself() {
    let me = format!(
        "services/manage/instances/outstanding/0/blocks/{}/observe/count",
        PathComponent::encode("held/c")
    );
    let wat = counter_wat();
    assert!(wat.contains(OBSERVE_LOCALS));
    let wat = wat
        .replace(
            "(memory (export \"memory\") 8)",
            &format!("(memory (export \"memory\") 8)\n  (data (i32.const 60000) \"{me}\")"),
        )
        .replace(
            OBSERVE_LOCALS,
            &format!(
                "{OBSERVE_LOCALS}\n    (drop (call $read (i32.const 60000) (i32.const {}) \
                 (i32.const 393264)))",
                me.len()
            ),
        );
    let dir = tempfile::tempdir().unwrap();
    let observations = host_store(LogStore::open(MemoryAppendBacking::new()).unwrap());
    let runtime = runtime_with(
        config().with_observation_log(observations.clone()),
        ScriptedStdio::interactive(),
    );
    let mgmt = runtime.management_store(dir.path());
    let mut mgmt = mgmt.clone().with_imports(HashMap::from([(
        "manage".to_string(),
        mgmt.host_store().with_meta_lens(),
    )]));
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &wat, &["100000", "600000", "3000"], none())],
        &["c:/services/manage -> $manage"],
        &["manage"],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    assert_eq!(
        observe(&mut mgmt, inst, "held/c", "count").await.unwrap(),
        Some(Value::Integer(3000))
    );
    let log = read_log(&observations).await.unwrap();
    assert!(
        log.iter().any(
            |entry| field(entry, "path") == Some(Value::String(me.clone()))
                && field(entry, "outcome") == Some(Value::from("failed:permission_denied"))
        ),
        "{log:?}"
    );
    release(&mut mgmt, inst).await;
}

/// Review S6: a module that is not checkpointable (here, an unexported
/// mutable global) is never observed, a live view included: what an
/// observation turn did could not all be put back.
#[tokio::test(flavor = "multi_thread")]
async fn a_module_that_is_not_checkpointable_is_never_observed() {
    let wat = counter_wat().replace(
        "(memory (export \"memory\") 8)",
        "(memory (export \"memory\") 8)\n  (global $hidden (mut i32) (i32.const 0))",
    );
    let (_runtime, mut mgmt, _dir, _, inst) = counter_instance(&wat, &["1000000000"], false).await;
    turn_when(&mut mgmt, inst, "held/c", status_is("running")).await;
    let refused = observe(&mut mgmt, inst, "held/c", "count")
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, Error::Conflict { message } if message.contains("not checkpointable")),
        "{refused}"
    );
    release(&mut mgmt, inst).await;
}

/// Review N1: a capture calls into the guest (its `written_pages` rewrites
/// the tracking report), so an observation after it takes a fresh base:
/// the report it reads is the capture's, and stays so.
#[tokio::test(flavor = "multi_thread")]
async fn a_capture_drops_the_rollback_base() {
    let (_runtime, mut mgmt, _dir, _, inst) =
        counter_instance(&counter_reporting(), &["100000", "600000", "3000"], false).await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    put(
        &mut mgmt,
        &block_at(inst, "held/c", "step"),
        serde_json::json!({"budget": 7}),
    )
    .await
    .unwrap();
    // The base's own call reported the step's pages besides 0 and 6.
    let first = observe(&mut mgmt, inst, "held/c", "report").await.unwrap();
    assert_ne!(first, Some(Value::Integer(65)), "{first:?}");
    checkpoint(&mut mgmt, inst).await.unwrap();
    for _ in 0..2 {
        assert_eq!(
            observe(&mut mgmt, inst, "held/c", "report").await.unwrap(),
            Some(Value::Integer(65))
        );
    }
    release(&mut mgmt, inst).await;
}

/// Review F1 (spec 16, *Holds*): shutting down a held instance runs
/// nothing — its Blocks end at their gates. A held fork released (`write
/// <inst> null`) runs no turn, and neither does a held instance the
/// runtime shuts down.
#[tokio::test(flavor = "multi_thread")]
async fn shutting_down_a_held_instance_runs_nothing() {
    let (runtime, mut mgmt, _dir, transcripts, inst) =
        counter_instance(&counter_wat(), &["100000", "600000", "3000"], false).await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    let id = checkpoint(&mut mgmt, inst).await.unwrap();
    let fork = restore(&mut mgmt, id, serde_json::json!({"start": "held"}))
        .await
        .unwrap();
    assert_eq!(
        observe(&mut mgmt, fork, "held/c#2", "count").await.unwrap(),
        Some(Value::Integer(3000))
    );
    release(&mut mgmt, fork).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        turn_lines(&transcripts, "held/c#2").await,
        0,
        "{:?}",
        ops_of(&transcripts, "held/c#2").await
    );

    // The original, held by its stop and paused, shut down by the runtime.
    put(
        &mut mgmt,
        &format!("instances/outstanding/{inst}/paused"),
        serde_json::json!(true),
    )
    .await
    .unwrap();
    let before = turn_lines(&transcripts, "held/c").await;
    let instance = mgmt
        .instance(&at(&format!("instances/outstanding/{inst}")))
        .unwrap();
    instance.shutdown(Duration::from_secs(5)).await;
    assert_eq!(turn_lines(&transcripts, "held/c").await, before);
    // Its holds ended with it.
    assert_eq!(
        get(&mut mgmt, &format!("instances/outstanding/{inst}/paused")).await,
        Some(Value::Bool(false))
    );
    assert_eq!(
        instance.public_cell().state(),
        featherweight_runtime::BlockState::Stopped
    );
    release(&mut mgmt, inst).await;
    drop(runtime);
}

/// A turn-driven guest grown to 1 GiB of memory (spec 16, *Acceptance
/// Criteria*, the cost gate). Its first turn grows its memory from 2 pages,
/// writes every page (each one distinct) and stops; every later turn
/// writes 16 pages and stops. It tracks the pages it writes
/// (`written_pages`, page 0 and its arena always reported), and in a
/// zero-budget turn — it is given no other — writes three pages and
/// answers every observation Request `7` from its arena, page 1.
const GIB_GUEST: &str = r#"(module
  (import "structfs" "write" (func $write (param i32 i32 i32 i32 i32) (result i32)))
  (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
  (memory (export "memory") 2 16384)
  (global $n (export "n") (mut i32) (i32.const 0))
  (global $arena (export "arena") (mut i32) (i32.const 0))
  (data (i32.const 1024) "{\22turn\22:{\22unit\22:\22turns\22},\22memory\22:{\22max\22:1073741824},\22observation_arena\22:{\22first\22:1,\22pages\22:1}}")
  (data (i32.const 1200) "iso/server/observe/pending")
  (data (i32.const 1240) "\22respond_to\22:\22")
  (data (i32.const 1260) "{\22present\22:true,\22result\22:\22ok\22,\22value\22:7}")
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1024))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 95))
    (i32.const 0))
  (func (export "block_alloc") (param $len i32) (result i32)
    (local $p i32)
    ;; Outside an observation turn only the manifest's ret record.
    (if (i32.eqz (global.get $arena)) (then (return (i32.const 512))))
    (local.set $p (global.get $arena))
    (global.set $arena (i32.and (i32.add (i32.add (local.get $p) (local.get $len)) (i32.const 7))
                                (i32.const -8)))
    (local.get $p))
  ;; Tracking: a bitmap of 16384 pages at 8192, reported at 16384.
  (func $mark (param $page i32)
    (i32.store8 (i32.add (i32.const 8192) (i32.shr_u (local.get $page) (i32.const 3)))
      (i32.or (i32.load8_u (i32.add (i32.const 8192) (i32.shr_u (local.get $page) (i32.const 3))))
              (i32.shl (i32.const 1) (i32.and (local.get $page) (i32.const 7))))))
  (func (export "written_pages") (result i32)
    (memory.copy (i32.const 16384) (i32.const 8192) (i32.const 2048))
    (i32.store8 (i32.const 16384) (i32.or (i32.load8_u (i32.const 16384)) (i32.const 3)))
    (memory.fill (i32.const 8192) (i32.const 0) (i32.const 2048))
    (i32.const 16384))
  (func $observe
    (local $p i32) (local $end i32) (local $tok i32) (local $tn i32)
    ;; A few pages written besides its arena (held, they are rolled back):
    ;; the gate's "the observation turn writes a few pages".
    (local.set $p (i32.const 200))
    (loop $few
      (i32.store (i32.mul (local.get $p) (i32.const 65536)) (i32.const -1))
      (call $mark (local.get $p))
      (local.set $p (i32.add (local.get $p) (i32.const 1)))
      (br_if $few (i32.lt_u (local.get $p) (i32.const 203))))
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
    (if (i32.eqz (global.get $n))
      (then
        ;; Grown to 1 GiB, as a real image grows (a fork grows too).
        (drop (memory.grow (i32.const 16382)))
        ;; Every page from 2 on: distinct, and written.
        (memory.fill (i32.const 131072) (i32.const 90) (i32.const 1073610752))
        (local.set $page (i32.const 2))
        (loop $each
          (i32.store (i32.mul (local.get $page) (i32.const 65536)) (local.get $page))
          (local.set $page (i32.add (local.get $page) (i32.const 1)))
          (br_if $each (i32.lt_u (local.get $page) (i32.const 16384))))
        (memory.fill (i32.const 8192) (i32.const 255) (i32.const 2048)))
      (else
        (local.set $page (i32.const 0))
        (loop $each
          (i32.store (i32.mul (i32.add (local.get $page) (i32.const 100)) (i32.const 65536))
            (global.get $n))
          (call $mark (i32.add (local.get $page) (i32.const 100)))
          (local.set $page (i32.add (local.get $page) (i32.const 1)))
          (br_if $each (i32.lt_u (local.get $page) (i32.const 16))))))
    (call $mark (i32.const 0))
    (global.set $n (i32.add (global.get $n) (i32.const 1)))
    (i32.const 3)))"#;

/// In-place observation of a held 1 GiB instance never captured, measured
/// at five boundaries, each after a step that wrote 16 pages: the first
/// base is a full capture, and each later one is incremental against the
/// one before (zaqaru's prototype paid about 3 s for every pause of its
/// 688 MiB image). Prints the timings; run it in release:
/// `cargo test --release -p featherweight-runtime --test checkpoints --
/// --ignored observation_cost_never_captured --nocapture`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a benchmark: needs several GiB of memory; run by hand in release"]
async fn observation_cost_never_captured() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let mut mgmt = runtime.management_store(dir.path());
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "gib",
        &[("c", GIB_GUEST, &[], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "gib/c", |t| {
        status_is("stopped")(t) && field(t, "turns") == Some(Value::Unsigned(1))
    })
    .await;
    let step = block_at(inst, "gib/c", "step");
    let mut timings = Vec::new();
    for round in 0..6 {
        if round > 0 {
            put(&mut mgmt, &step, serde_json::json!({"budget": 1}))
                .await
                .unwrap();
        }
        let started = std::time::Instant::now();
        let seen = observe(&mut mgmt, inst, "gib/c", "x").await.unwrap();
        timings.push(started.elapsed());
        assert_eq!(seen, Some(Value::Integer(7)));
    }
    let hashed = mgmt
        .instance(&at(&format!("instances/outstanding/{inst}")))
        .and_then(|instance| instance.cell("c"))
        .map(|cell| cell.usage().counters["observation_base_pages_hashed"].value)
        .unwrap();
    println!(
        "in-place observation of a held 1 GiB instance never captured: first {:?} (a full \
         capture), then after each 16-page step {:?}; {hashed} pages hashed by the bases in all",
        timings[0],
        &timings[1..]
    );
    release(&mut mgmt, inst).await;
}

/// Spec 16's cost gate (*Acceptance Criteria*), measured: in-place
/// observation of a held 1 GiB instance that wrote 16 pages since its last
/// capture, with the hint on and verification off (target: under 50 ms),
/// and a fork of a 1 GiB checkpoint ready to observe (target: under 2 s).
/// Prints both; run it in release:
/// `cargo test --release -p featherweight-runtime --test checkpoints --
/// --ignored observation_cost_at_one_gib --nocapture`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a benchmark: needs several GiB of memory; run by hand in release"]
async fn observation_cost_at_one_gib() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(config(), ScriptedStdio::interactive());
    let mut mgmt = runtime.management_store(dir.path());
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "gib",
        &[("c", GIB_GUEST, &[], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "gib/c", |t| {
        status_is("stopped")(t) && field(t, "turns") == Some(Value::Unsigned(1))
    })
    .await;
    let started = std::time::Instant::now();
    checkpoint(&mut mgmt, inst).await.unwrap();
    println!("full capture of 1 GiB: {:?}", started.elapsed());
    let step = block_at(inst, "gib/c", "step");
    let mut in_place = Vec::new();
    for _ in 0..5 {
        // 16 pages written since the last capture.
        put(&mut mgmt, &step, serde_json::json!({"budget": 1}))
            .await
            .unwrap();
        checkpoint(&mut mgmt, inst).await.unwrap();
        put(&mut mgmt, &step, serde_json::json!({"budget": 1}))
            .await
            .unwrap();
        let started = std::time::Instant::now();
        let seen = observe(&mut mgmt, inst, "gib/c", "x").await.unwrap();
        in_place.push(started.elapsed());
        assert_eq!(seen, Some(Value::Integer(7)));
    }
    let again = std::time::Instant::now();
    observe(&mut mgmt, inst, "gib/c", "x").await.unwrap();
    let reused = again.elapsed();
    let id = checkpoint(&mut mgmt, inst).await.unwrap();
    let started = std::time::Instant::now();
    let fork = restore(&mut mgmt, id, serde_json::json!({"start": "held"}))
        .await
        .unwrap();
    let restored = started.elapsed();
    let seen = observe(&mut mgmt, fork, "gib/c#2", "x").await.unwrap();
    let ready = started.elapsed();
    assert_eq!(seen, Some(Value::Integer(7)));
    let best = in_place.iter().min().unwrap();
    let worst = in_place.iter().max().unwrap();
    let observations = in_place.len() as u64 + 1;
    let rolled_back = mgmt
        .instance(&at(&format!("instances/outstanding/{inst}")))
        .and_then(|instance| instance.cell("c"))
        .map(|cell| cell.usage().counters["observation_pages_rolled_back"].value)
        .unwrap();
    // Resident memory now: the original, the fork and the page store.
    let resident = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .ok()
        .and_then(|out| {
            String::from_utf8_lossy(&out.stdout)
                .trim()
                .parse::<u64>()
                .ok()
        })
        .map_or("unknown".to_string(), |kib| format!("{} MiB", kib / 1024));
    println!(
        "in-place observation of a held 1 GiB instance, 16 pages written since its last \
         capture: best {best:?}, worst {worst:?} (target < 50 ms); at the same boundary \
         again: {reused:?}; {:.1} pages rolled back per observation",
        rolled_back as f64 / observations as f64
    );
    println!(
        "fork of a 1 GiB checkpoint (grown from 2 pages): restored {restored:?}, ready to \
         observe {ready:?} (target < 2 s); resident memory {resident}"
    );
    release(&mut mgmt, fork).await;
    release(&mut mgmt, inst).await;
    assert!(
        *worst < Duration::from_millis(50),
        "in-place observation took {worst:?}"
    );
    assert!(ready < Duration::from_secs(2), "the fork took {ready:?}");
}

// === Units (spec 16, *In any unit*, *What a checkpoint holds*) ===

/// `turn-counter-units`: the counter with a second, coarse unit, `beats`.
fn units_wat() -> String {
    std::fs::read_to_string(fixtures_dir().join("turn-counter-units.wat")).unwrap()
}

/// A stamp map's `beats`.
fn beats_of(stamp: Option<Value>) -> u64 {
    number(stamp.and_then(|stamp| field(&stamp, "beats")))
}

/// [`record_stepped`] for `turn-counter-units`, stepped `beats` beats (a
/// step in another unit: `turn_limit` and an unbounded primary budget).
async fn record_stepped_units(dir: &std::path::Path, beats: u64) -> Stepped {
    let (transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 5 })
            .with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = runtime.management_store(dir).with_transcripts(provider);
    let inst = spawn(
        &mut mgmt,
        dir,
        "held",
        &[("c", &units_wat(), &["12000", "5", "3000"], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    let before = checkpoint(&mut mgmt, inst).await.unwrap();
    put(
        &mut mgmt,
        &block_at(inst, "held/c", "step"),
        serde_json::json!({"budget": beats, "unit": "beats"}),
    )
    .await
    .unwrap();
    let after = checkpoint(&mut mgmt, inst).await.unwrap();
    put(
        &mut mgmt,
        &block_at(inst, "held/c", "turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    turn_when(&mut mgmt, inst, "held/c", status_is("finished")).await;
    release(&mut mgmt, inst).await;
    Stepped {
        _runtime: runtime,
        mgmt,
        transcripts,
        before,
        after,
    }
}

/// Once fork `fork`'s Block reports `beats` at `at` or past it, a
/// checkpoint of the fork: its id.
async fn landed_in_beats(mgmt: &mut ManagementStore, fork: u64, key: &str, at: u64) -> u64 {
    turn_when(mgmt, fork, key, |turn| {
        field(turn, "held") == Some(Value::Bool(true))
            && field(turn, "stamp").is_some_and(|_| beats_of(field(turn, "stamp")) >= at)
    })
    .await;
    checkpoint(mgmt, fork).await.unwrap()
}

/// Spec 16 test 34 (the `until` half): a held restore with `until:
/// {"unit": "beats", "at": N}` lands at the first stopping point with
/// `beats` at N or past it — at a recorded step's end (the recorded turn
/// itself) and inside it, inside a coarse step — its memory, globals and
/// stamps equal to the straight run's stepped there. A checkpoint holds
/// the Block's `units` and a stamp map; one at a landing inside the turn
/// holds the rest as `{budget, limits}` (spec 16 test 38: imported in
/// that form, it restores to a continuation with that budget and those
/// limits). A unit the Block does not declare is `invalid_argument`.
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_until_a_second_unit_lands_there() {
    let dir = tempfile::tempdir().unwrap();
    let Stepped {
        _runtime,
        mut mgmt,
        transcripts,
        before,
        after,
    } = record_stepped_units(dir.path(), 600).await;
    let held_before = entry(&mut mgmt, before, "held/c").await;
    assert_eq!(
        field(&held_before, "units"),
        Some(Value::Array(vec![
            Value::from("ticks"),
            Value::from("beats")
        ]))
    );
    let start = beats_of(field(&held_before, "stamp"));
    let end = beats_of(field(&entry(&mut mgmt, after, "held/c").await, "stamp"));
    assert!((start + 600..start + 605).contains(&end), "{start} → {end}");

    // At the step's end: the recorded turn itself, the straight run's
    // state there.
    let straight = image(&mut mgmt, after, "held/c").await;
    let (fork, key) = fork_until(
        &mut mgmt,
        before,
        serde_json::json!({"unit": "beats", "at": start + 600}),
    )
    .await
    .unwrap();
    let id = landed_in_beats(&mut mgmt, fork, &key, start + 600).await;
    assert_eq!(image(&mut mgmt, id, &key).await, straight);
    assert_eq!(field(&entry(&mut mgmt, id, &key).await, "remainder"), None);
    release(&mut mgmt, fork).await;

    // Inside the recorded step, inside a coarse step: where a step of 302
    // beats from `before` stands.
    let inside = start + 302;
    let reference = restore(&mut mgmt, before, serde_json::json!({"start": "held"}))
        .await
        .unwrap();
    let reference_key = only_block(&mut mgmt, reference).await;
    put(
        &mut mgmt,
        &block_at(reference, &reference_key, "step"),
        serde_json::json!({"budget": 302, "unit": "beats"}),
    )
    .await
    .unwrap();
    let stepped = checkpoint(&mut mgmt, reference).await.unwrap();
    release(&mut mgmt, reference).await;
    let (fork, key) = fork_until(
        &mut mgmt,
        before,
        serde_json::json!({"unit": "beats", "at": inside}),
    )
    .await
    .unwrap();
    let id = landed_in_beats(&mut mgmt, fork, &key, inside).await;
    let landed = entry(&mut mgmt, id, &key).await;
    let key_at_capture = key.clone();
    let reached = beats_of(field(&landed, "stamp"));
    assert!(
        (inside..inside + 5).contains(&reached),
        "{inside}: {reached}"
    );
    assert_eq!(
        field(&landed, "stamp"),
        field(&entry(&mut mgmt, stepped, &reference_key).await, "stamp")
    );
    assert_eq!(
        image(&mut mgmt, id, &key).await,
        image(&mut mgmt, stepped, &reference_key).await
    );
    // The rest of the recorded step: its unbounded budget and its limit,
    // less what the short turn spent.
    let spent_ticks =
        number(field(&landed, "stamp/ticks")) - number(field(&held_before, "stamp/ticks"));
    let rest = field(&landed, "remainder").expect("a split landing's rest");
    assert_eq!(
        number(field(&rest, "budget")),
        i64::MAX as u64 - spent_ticks
    );
    assert_eq!(
        number(field(&rest, "limits/beats")),
        600 - (reached - start)
    );
    release(&mut mgmt, fork).await;

    // Imported in that form and restored running, its first turn is that
    // continuation (its turn line records the rest's budget and limits).
    let value = get(&mut mgmt, &format!("checkpoints/{id}")).await.unwrap();
    let imported = put_value(&mut mgmt, "checkpoints", value.clone())
        .await
        .unwrap();
    let imported: u64 = imported.iter().nth(1).unwrap().parse().unwrap();
    let fork = restore(&mut mgmt, imported, serde_json::json!({}))
        .await
        .unwrap();
    let key = only_block(&mut mgmt, fork).await;
    turn_when(&mut mgmt, fork, &key, |turn| {
        number(field(turn, "turns")) > 1 + 3
    })
    .await;
    let first = ops_of(&transcripts, &key)
        .await
        .into_iter()
        .find(|op| field(op, "op") == Some(Value::from("turn")))
        .unwrap();
    assert_eq!(
        number(field(&first, "budget")),
        number(field(&rest, "budget"))
    );
    assert_eq!(
        number(field(&first, "limits/beats")),
        number(field(&rest, "limits/beats"))
    );
    assert_eq!(field(&first, "woke/reason"), Some(Value::from("restore")));
    release(&mut mgmt, fork).await;

    // Imports refused: a remainder limiting the primary, or limiting to 0
    // (no `turn_limit` call the runtime makes), and a `unit` other than
    // `units[0]`.
    let limited = |limits: Value| {
        edited_block(&value, &key_at_capture, |entry| {
            entry.insert(
                "remainder".to_string(),
                Value::Map(BTreeMap::from([
                    ("budget".to_string(), Value::Unsigned(5)),
                    ("limits".to_string(), limits),
                ])),
            );
        })
    };
    let one =
        |unit: &str, n: u64| Value::Map(BTreeMap::from([(unit.to_string(), Value::Unsigned(n))]));
    let renamed = edited_block(&value, &key_at_capture, |entry| {
        entry.insert("unit".to_string(), Value::from("beats"));
    });
    for bad in [limited(one("ticks", 3)), limited(one("beats", 0)), renamed] {
        let refused = put_value(&mut mgmt, "checkpoints", bad).await;
        assert!(
            matches!(refused, Err(Error::InvalidArgument { .. })),
            "{refused:?}"
        );
    }

    // An undeclared unit.
    let refused = fork_until(
        &mut mgmt,
        before,
        serde_json::json!({"unit": "bars", "at": start + 1}),
    )
    .await;
    assert!(
        matches!(refused, Err(Error::InvalidArgument { .. })),
        "{refused:?}"
    );
}

// === Breakpoints (spec 16, *Breakpoints*) ===

/// Set a breakpoint on Block `key` of instance `inst`.
async fn set_breakpoint(
    mgmt: &mut ManagementStore,
    inst: u64,
    key: &str,
    breakpoint: serde_json::Value,
) -> Result<Path, Error> {
    put(mgmt, &block_at(inst, key, "breakpoints"), breakpoint).await
}

/// The ids Block `key` of instance `inst` lists in `breakpoints`.
async fn breakpoint_ids(mgmt: &mut ManagementStore, inst: u64, key: &str) -> Vec<String> {
    match get(mgmt, &block_at(inst, key, "breakpoints")).await {
        Some(Value::Map(map)) => map.keys().cloned().collect(),
        other => panic!("not a listing: {other:?}"),
    }
}

/// A `turn` read's ticks.
fn ticks_of(turn: &Value) -> u64 {
    number(field(turn, "stamp/ticks"))
}

/// A rest a trimming hit owed ends when a step returns `1`: the Block is
/// idle, so a checkpoint holds no `remainder`, and the original's next
/// turn is a wake turn with the quantum — what a fork of that checkpoint
/// runs too.
#[tokio::test(flavor = "multi_thread")]
async fn an_idle_return_ends_a_rest_owed() {
    let dir = tempfile::tempdir().unwrap();
    let (transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 5 })
            .with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = runtime
        .management_store(dir.path())
        .with_transcripts(provider);
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &units_wat(), &["1000000", "10", "1"], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    // The turn from 4001 trimmed to 4500: one tick of it owed.
    set_breakpoint(&mut mgmt, inst, "held/c", serde_json::json!({"at": 4500}))
        .await
        .unwrap();
    put(
        &mut mgmt,
        &block_at(inst, "held/c", "turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    turn_when(&mut mgmt, inst, "held/c", |turn| {
        field(turn, "hit").is_some()
    })
    .await;
    // A step to 5000, where the Block returns `1`.
    put(
        &mut mgmt,
        &block_at(inst, "held/c", "step"),
        serde_json::json!({"budget": 500}),
    )
    .await
    .unwrap();
    let turn = turn_when(&mut mgmt, inst, "held/c", |turn| ticks_of(turn) == 5000).await;
    assert_eq!(field(&turn, "status"), Some(Value::from("idle")));
    let id = checkpoint(&mut mgmt, inst).await.unwrap();
    let idle = entry(&mut mgmt, id, "held/c").await;
    assert_eq!(field(&idle, "status"), Some(Value::from("idle")));
    assert_eq!(field(&idle, "remainder"), None, "{idle:?}");
    // Released, its wake turn takes the quantum.
    put(
        &mut mgmt,
        &block_at(inst, "held/c", "turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    turn_when(&mut mgmt, inst, "held/c", |turn| ticks_of(turn) > 5000).await;
    let wake = ops_of(&transcripts, "held/c")
        .await
        .into_iter()
        .filter(|op| field(op, "op") == Some(Value::from("turn")))
        .find(|op| field(op, "woke/reason") == Some(Value::from("wake")))
        .unwrap();
    assert_eq!(number(field(&wake, "budget")), 1000, "{wake:?}");
    release(&mut mgmt, inst).await;
}

/// Spec 16 test 38: a checkpoint of a Block with breakpoints set, and one
/// of a Block stopped at a hit, restore with the same ids and `hit`; the
/// fork mints past `next`, the stopped fork holds its stop hold from its
/// instantiation, and deleting a breakpoint in the fork leaves the
/// original's. An imported checkpoint whose breakpoint names an undeclared
/// unit, or `time` in a `live` checkpoint, is `invalid_argument`.
#[tokio::test(flavor = "multi_thread")]
async fn a_checkpoint_carries_breakpoints() {
    let dir = tempfile::tempdir().unwrap();
    let (transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 5 })
            .with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = runtime
        .management_store(dir.path())
        .with_transcripts(provider);
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &units_wat(), &["1000000", "10", "1"], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    set_breakpoint(&mut mgmt, inst, "held/c", serde_json::json!({"at": 2000}))
        .await
        .unwrap();
    set_breakpoint(
        &mut mgmt,
        inst,
        "held/c",
        serde_json::json!({"unit": "beats", "at": 9000}),
    )
    .await
    .unwrap();
    let set = checkpoint(&mut mgmt, inst).await.unwrap();
    let held = entry(&mut mgmt, set, "held/c").await;
    assert_eq!(number(field(&held, "breakpoints/next")), 2);
    assert_eq!(
        field(&held, "breakpoints/set/0/unit"),
        Some(Value::from("ticks"))
    );
    assert_eq!(
        field(&held, "breakpoints/set/1/unit"),
        Some(Value::from("beats"))
    );
    assert_eq!(field(&held, "breakpoints/hit"), None);
    // Stopped at a hit.
    put(
        &mut mgmt,
        &block_at(inst, "held/c", "turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    turn_when(&mut mgmt, inst, "held/c", |turn| {
        field(turn, "hit").is_some() && field(turn, "held") == Some(Value::Bool(true))
    })
    .await;
    let stopped = checkpoint(&mut mgmt, inst).await.unwrap();
    let at_hit = entry(&mut mgmt, stopped, "held/c").await;
    assert_eq!(
        field(&at_hit, "breakpoints/hit/0/id"),
        Some(Value::from("0"))
    );
    assert_eq!(field(&at_hit, "breakpoints/set/0"), None);
    // The turn from 1001 was trimmed to 999 ticks: the tick it owes is the
    // checkpoint's `remainder`.
    assert_eq!(field(&at_hit, "status"), Some(Value::from("stopped")));
    assert_eq!(field(&at_hit, "remainder"), Some(Value::Unsigned(1)));

    // Restored: the same ids, minting past `next`; deleting one in the
    // fork leaves the original's.
    let fork = restore(&mut mgmt, set, serde_json::json!({"start": "held"}))
        .await
        .unwrap();
    let key = only_block(&mut mgmt, fork).await;
    assert_eq!(breakpoint_ids(&mut mgmt, fork, &key).await, ["0", "1"]);
    let minted = set_breakpoint(&mut mgmt, fork, &key, serde_json::json!({"at": 7000}))
        .await
        .unwrap();
    assert_eq!(minted.iter().last(), Some("2"));
    put(
        &mut mgmt,
        &format!("{}/1", block_at(fork, &key, "breakpoints")),
        serde_json::Value::Null,
    )
    .await
    .unwrap();
    assert_eq!(breakpoint_ids(&mut mgmt, fork, &key).await, ["0", "2"]);
    assert_eq!(breakpoint_ids(&mut mgmt, inst, "held/c").await, ["1"]);
    release(&mut mgmt, fork).await;
    // Restored running from the stop at its hit: stopped from its
    // instantiation, reading the same `hit`, running no turn.
    let fork = restore(&mut mgmt, stopped, serde_json::json!({}))
        .await
        .unwrap();
    let key = only_block(&mut mgmt, fork).await;
    let turn = turn_when(&mut mgmt, fork, &key, |turn| {
        field(turn, "held") == Some(Value::Bool(true))
    })
    .await;
    assert_eq!(field(&turn, "status"), Some(Value::from("stopped")));
    assert_eq!(field(&turn, "hit/0/id"), Some(Value::from("0")));
    tokio::time::sleep(Duration::from_millis(50)).await;
    let later = get(&mut mgmt, &block_at(fork, &key, "turn")).await.unwrap();
    assert_eq!(field(&later, "turns"), field(&turn, "turns"));
    assert_eq!(ticks_of(&later), 2000);
    // Released, its first turn is the rest the original owes: 1 tick.
    put(
        &mut mgmt,
        &block_at(fork, &key, "turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    turn_when(&mut mgmt, fork, &key, |turn| ticks_of(turn) > 2001).await;
    let first = ops_of(&transcripts, &key)
        .await
        .into_iter()
        .find(|op| field(op, "op") == Some(Value::from("turn")))
        .unwrap();
    assert_eq!(number(field(&first, "budget")), 1, "{first:?}");
    release(&mut mgmt, fork).await;

    // Imports refused: a breakpoint in an undeclared unit, or in `time` in
    // a `live` checkpoint.
    let value = get(&mut mgmt, &format!("checkpoints/{set}")).await.unwrap();
    let mut bars = value.clone();
    let mut timed = value.clone();
    // Map keys as written (the Block's key holds a `/`).
    let swap = |value: &mut Value, at: &[&str], to: Value| {
        let (last, parts) = at.split_last().unwrap();
        let mut node = value;
        for part in parts {
            let Value::Map(map) = node else { panic!() };
            node = map.get_mut(*part).unwrap();
        }
        let Value::Map(map) = node else { panic!() };
        map.insert(last.to_string(), to);
    };
    let unit = ["blocks", "held/c", "breakpoints", "set", "1", "unit"];
    swap(&mut bars, &unit, Value::from("bars"));
    swap(&mut timed, &unit, Value::from("time"));
    swap(
        &mut timed,
        &["determinism"],
        Value::Map(BTreeMap::from([("mode".to_string(), Value::from("live"))])),
    );
    for bad in [bars, timed] {
        let refused = put_value(&mut mgmt, "checkpoints", bad).await;
        assert!(
            matches!(refused, Err(Error::InvalidArgument { .. })),
            "{refused:?}"
        );
    }
    release(&mut mgmt, inst).await;
}

/// A Block's writes on its own instance named by its handle
/// (`instances/outstanding/<id>/…`) are sinks as `instances/self/…` ones
/// are: a fork's `until` lands past them, the handle being the one its
/// checkpoint names as the instance it was taken of.
#[tokio::test(flavor = "multi_thread")]
async fn an_until_lands_past_writes_on_the_instance_by_its_handle() {
    let dir = tempfile::tempdir().unwrap();
    let (_transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 5 })
            .with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let mgmt = runtime.management_store(dir.path());
    let mut mgmt = mgmt
        .clone()
        .with_imports(HashMap::from([("manage".to_string(), mgmt.host_store())]))
        .with_transcripts(provider);
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[(
            "c",
            &units_writing_through("held/c", "instances/outstanding/0"),
            &["8000", "10", "1"],
            none(),
        )],
        &["c:/services/manage -> $manage"],
        &["manage"],
    )
    .await;
    assert_eq!(inst, 0);
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    let before = checkpoint(&mut mgmt, inst).await.unwrap();
    put(
        &mut mgmt,
        &block_at(inst, "held/c", "turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    // Its own writes stop it at 1700.
    let turn = turn_when(&mut mgmt, inst, "held/c", |turn| {
        field(turn, "hit").is_some()
    })
    .await;
    assert_eq!(ticks_of(&turn), 1700);
    // Where the run stands there, by operations: past the writes.
    let at_hit = checkpoint(&mut mgmt, inst).await.unwrap();
    let operations = number(field(
        &entry(&mut mgmt, at_hit, "held/c").await,
        "cursor/operations",
    ));
    put(
        &mut mgmt,
        &block_at(inst, "held/c", "turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    turn_when(&mut mgmt, inst, "held/c", status_is("finished")).await;
    release(&mut mgmt, inst).await;

    // An operation horizon past them is accepted at the restore too.
    let (fork, key) = fork_until(
        &mut mgmt,
        before,
        serde_json::json!({"operations": operations}),
    )
    .await
    .expect("the writes by its own handle are sinks");
    let turn = turn_when(&mut mgmt, fork, &key, |turn| {
        field(turn, "stamp").is_some_and(|_| ticks_of(turn) == 1700)
    })
    .await;
    assert_ne!(field(&turn, "status"), Some(Value::from("finished")));
    release(&mut mgmt, fork).await;

    // Landed, held, and checkpointed there (a refused landing fails the
    // Block).
    let (fork, key) = fork_until(&mut mgmt, before, serde_json::json!({"stamp": 4000}))
        .await
        .unwrap();
    let turn = turn_when(&mut mgmt, fork, &key, |turn| {
        field(turn, "stamp").is_some_and(|_| ticks_of(turn) == 4000)
    })
    .await;
    assert_eq!(field(&turn, "held"), Some(Value::Bool(true)));
    assert_ne!(field(&turn, "status"), Some(Value::from("finished")));
    checkpoint(&mut mgmt, fork).await.unwrap();
    release(&mut mgmt, fork).await;
}

/// A Block's recorded write by handle on a peer instance stays a peer's
/// write however the handle stands at the landing: refused once the peer
/// is gone, and refused in a fresh runtime where the fork itself holds
/// that id — "own" is the recording instance's handle, which the
/// checkpoint names, never what holds an id now (spec 16, *Sinks*).
#[tokio::test(flavor = "multi_thread")]
async fn an_until_refuses_writes_on_a_peer_by_its_handle() {
    let dir = tempfile::tempdir().unwrap();
    let (_transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 5 })
            .with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let managed = |mgmt: ManagementStore| {
        mgmt.clone()
            .with_imports(HashMap::from([("manage".to_string(), mgmt.host_store())]))
            .with_transcripts(provider.clone())
    };
    let mut mgmt = managed(runtime.management_store(dir.path()));
    // The writer, id 0, sets breakpoints on the peer's Block, id 1.
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[(
            "c",
            &units_writing_through("peer/c", "instances/outstanding/1"),
            &["8000", "10", "1"],
            none(),
        )],
        &["c:/services/manage -> $manage"],
        &["manage"],
    )
    .await;
    assert_eq!(inst, 0);
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    let peer = spawn(
        &mut mgmt,
        dir.path(),
        "peer",
        &[("c", &units_wat(), &["1000000", "10", "1"], none())],
        &[],
        &[],
    )
    .await;
    assert_eq!(peer, 1);
    turn_when(&mut mgmt, peer, "peer/c", status_is("stopped")).await;
    let before = checkpoint(&mut mgmt, inst).await.unwrap();
    put(
        &mut mgmt,
        &block_at(inst, "held/c", "turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    turn_when(&mut mgmt, inst, "held/c", status_is("finished")).await;
    // The writes reached the peer.
    assert_eq!(breakpoint_ids(&mut mgmt, peer, "peer/c").await, ["0", "1"]);
    release(&mut mgmt, inst).await;
    release(&mut mgmt, peer).await;

    // The peer gone: a fork's `until` past the writes is refused at its
    // landing (the Block fails there).
    let refused_at_landing = |mgmt: &mut ManagementStore, cp: u64| {
        let mut mgmt = mgmt.clone();
        async move {
            let (fork, key) = fork_until(&mut mgmt, cp, serde_json::json!({"stamp": 4000}))
                .await
                .unwrap();
            // Failed, and why: the refusal, typed.
            let turn = turn_when(&mut mgmt, fork, &key, status_is("failed")).await;
            assert_eq!(ticks_of(&turn), 4000, "{turn:?}");
            let error = field(&turn, "error").expect("why it failed");
            assert_eq!(field(&error, "kind"), Some(Value::from("conflict")));
            release(&mut mgmt, fork).await;
            fork
        }
    };
    refused_at_landing(&mut mgmt, before).await;

    // Another runtime, another archive: the checkpoint and its items, a
    // first instance there (id 0), and the fork, id 1 — the peer's id.
    let elsewhere = tempfile::tempdir().unwrap();
    let other = runtime_with(
        config().with_determinism(Determinism::Seeded { seed: 5 }),
        ScriptedStdio::interactive(),
    );
    let mut target = managed(other.management_store(elsewhere.path()));
    let value = get(&mut mgmt, &format!("checkpoints/{before}"))
        .await
        .unwrap();
    let mut items = Vec::new();
    collect_links(&value, &mut items);
    for item in &items {
        let (collection, _) = item.split_once('/').unwrap();
        let bytes = get(&mut mgmt, item).await.unwrap();
        put_value(&mut target, collection, bytes).await.unwrap();
    }
    let imported = put_value(&mut target, "checkpoints", value).await.unwrap();
    let imported: u64 = imported.iter().nth(1).unwrap().parse().unwrap();
    let first = spawn(
        &mut target,
        elsewhere.path(),
        "first",
        &[("c", &units_wat(), &["1000000", "10", "1"], none())],
        &[],
        &[],
    )
    .await;
    assert_eq!(first, 0);
    let fork = refused_at_landing(&mut target, imported).await;
    assert_eq!(fork, 1);
    release(&mut target, first).await;
}

/// A `time` `until` lands where the recorded run stands, whichever of its
/// checkpoints the fork starts from: one taken inside an idle stretch,
/// its clock advance pending (the first replayed line carries it again),
/// lands exactly as one taken at the run's start.
#[tokio::test(flavor = "multi_thread")]
async fn a_time_until_lands_alike_from_any_checkpoint_of_a_run() {
    let dir = tempfile::tempdir().unwrap();
    let (_transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 5 })
            .with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = runtime
        .management_store(dir.path())
        .with_transcripts(provider);
    // Idle at every 5000 ticks for 10 ms; stopped first at tick 1.
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &counter_wat(), &["12000", "10", "1"], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    let before = checkpoint(&mut mgmt, inst).await.unwrap();
    // Held at 5 ms, inside the first idle stretch, its advance pending.
    set_breakpoint(
        &mut mgmt,
        inst,
        "held/c",
        serde_json::json!({"unit": "time", "at": 5_000_000}),
    )
    .await
    .unwrap();
    put(
        &mut mgmt,
        &block_at(inst, "held/c", "turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    let turn = turn_when(&mut mgmt, inst, "held/c", |turn| {
        field(turn, "hit").is_some()
    })
    .await;
    assert_eq!(field(&turn, "status"), Some(Value::from("idle")));
    let pending = checkpoint(&mut mgmt, inst).await.unwrap();
    let held = entry(&mut mgmt, pending, "held/c").await;
    assert!(
        number(field(&held, "iso/sources/advance_ns")) > 0,
        "{held:?}"
    );
    put(
        &mut mgmt,
        &block_at(inst, "held/c", "turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    turn_when(&mut mgmt, inst, "held/c", status_is("finished")).await;
    release(&mut mgmt, inst).await;

    let mut landings = Vec::new();
    for from in [before, pending] {
        let (fork, key) = fork_until(
            &mut mgmt,
            from,
            serde_json::json!({"unit": "time", "at": 12_000_000}),
        )
        .await
        .unwrap();
        // Captured once it has landed (refused while it still replays).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let id = loop {
            match checkpoint(&mut mgmt, fork).await {
                Ok(id) => break id,
                Err(Error::Conflict { message }) if message.contains("being replayed") => {
                    assert!(tokio::time::Instant::now() < deadline, "{message}");
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(other) => panic!("{other}"),
            }
        };
        let landed = entry(&mut mgmt, id, &key).await;
        landings.push((
            field(&landed, "stamp"),
            field(&landed, "turns"),
            field(&landed, "status"),
            field(&landed, "iso/clock"),
        ));
        release(&mut mgmt, fork).await;
    }
    // Inside the second idle stretch (10 ms after the first ended).
    assert_eq!(landings[0].0, Some(Value::Unsigned(10000)));
    assert_eq!(landings[0], landings[1]);
}

/// A restored Block's breakpoints take effect at its handoff, before its
/// first live boundary: one in `time` whose instant falls inside the idle
/// stretch it hands off into is hit there, at its instant, not missed at
/// the turn that ends the stretch.
#[tokio::test(flavor = "multi_thread")]
async fn a_time_breakpoint_takes_effect_where_a_replay_hands_off_idle() {
    let dir = tempfile::tempdir().unwrap();
    let (_transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 5 })
            .with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let mut mgmt = runtime
        .management_store(dir.path())
        .with_transcripts(provider);
    // Idle at 5000 for 300 ms (its deadline), then on to 6000.
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[("c", &counter_wat(), &["6000", "300", "1"], none())],
        &[],
        &[],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    let before = checkpoint(&mut mgmt, inst).await.unwrap();
    put(
        &mut mgmt,
        &block_at(inst, "held/c", "turn"),
        serde_json::json!({"resume": true}),
    )
    .await
    .unwrap();
    turn_when(&mut mgmt, inst, "held/c", status_is("finished")).await;
    release(&mut mgmt, inst).await;
    // Where the idle stretch begins.
    let (fork, key) = fork_until(&mut mgmt, before, serde_json::json!({"stamp": 5000}))
        .await
        .unwrap();
    let turn = turn_when(&mut mgmt, fork, &key, |turn| {
        field(turn, "stamp") == Some(Value::Unsigned(5000))
    })
    .await;
    let idle_at = number(field(&turn, "time"));
    release(&mut mgmt, fork).await;

    // `before` holding a `time` breakpoint 50 ms into that stretch.
    let at = idle_at + 50_000_000;
    let value = get(&mut mgmt, &format!("checkpoints/{before}"))
        .await
        .unwrap();
    let timed = edited_block(&value, "held/c", |entry| {
        entry.insert(
            "breakpoints".to_string(),
            Value::Map(BTreeMap::from([
                (
                    "set".to_string(),
                    Value::Map(BTreeMap::from([(
                        "0".to_string(),
                        Value::Map(BTreeMap::from([
                            ("unit".to_string(), Value::from("time")),
                            ("at".to_string(), Value::Unsigned(at)),
                        ])),
                    )])),
                ),
                ("next".to_string(), Value::Unsigned(1)),
            ])),
        );
    });
    let timed = put_value(&mut mgmt, "checkpoints", timed).await.unwrap();
    let timed: u64 = timed.iter().nth(1).unwrap().parse().unwrap();
    let (fork, key) = fork_until(&mut mgmt, timed, serde_json::json!({"stamp": 5000}))
        .await
        .unwrap();
    turn_when(&mut mgmt, fork, &key, |turn| {
        field(turn, "stamp") == Some(Value::Unsigned(5000))
    })
    .await;
    unpause(&mut mgmt, fork).await;
    let turn = turn_when(&mut mgmt, fork, &key, |turn| {
        field(turn, "hit").is_some() || field(turn, "missed").is_some()
    })
    .await;
    assert_eq!(
        field(&turn, "hit/0/unit"),
        Some(Value::from("time")),
        "{turn:?}"
    );
    assert_eq!(field(&turn, "status"), Some(Value::from("idle")));
    assert_eq!(number(field(&turn, "time")), at);
    assert_eq!(number(field(&turn, "stamp")), 5000);
    release(&mut mgmt, fork).await;
}

/// The units counter writing breakpoints on itself, through its own
/// instance's management store (`services/manage`), from inside its turn
/// at tick 500: `{"at": 600}` and `{"at": 1700}`.
fn units_writing_on_itself(key: &str) -> String {
    units_writing_through(key, "instances/self")
}

/// [`units_writing_on_itself`], naming its instance `instance` (such as
/// `instances/outstanding/0`, its handle).
fn units_writing_through(key: &str, instance: &str) -> String {
    let wat = units_wat();
    let clock = "  (func $clock\n    (drop (call $rd (i32.const 1140) (i32.const 18))))";
    assert!(wat.contains(clock));
    let path = format!(
        "services/manage/{instance}/blocks/{}/breakpoints",
        PathComponent::encode(key)
    );
    let (early, late) = (r#"{"at":600}"#, r#"{"at":1700}"#);
    let escaped = |text: &str| text.replace('"', "\\22");
    wat.replace(
        clock,
        &format!(
            r#"  (data (i32.const 3100) "{path}")
  (data (i32.const 3400) "{early_text}")
  (data (i32.const 3440) "{late_text}")
  (func $clock
    (drop (call $rd (i32.const 1140) (i32.const 18)))
    (if (i64.eq (global.get $ticks) (i64.const 500))
      (then
        (drop (call $wr (i32.const 3100) (i32.const {pl}) (i32.const 3400) (i32.const {el})))
        (drop (call $wr (i32.const 3100) (i32.const {pl}) (i32.const 3440) (i32.const {ll}))))))"#,
            early_text = escaped(early),
            late_text = escaped(late),
            pl = path.len(),
            el = early.len(),
            ll = late.len(),
        ),
    )
}

/// Spec 16 test 42: breakpoints a restored Block holds while it replays are
/// not hit in the replay; at its handoff, those the replay passed are
/// removed and listed in `turn.missed`, and the first after it stops the
/// live continuation exactly. The breakpoints the Block set on itself in
/// the replayed prefix are not set in the continuation.
#[tokio::test(flavor = "multi_thread")]
async fn breakpoints_wait_for_the_handoff_under_replay() {
    let dir = tempfile::tempdir().unwrap();
    let (_transcripts, provider) = shared_transcripts();
    let runtime = runtime_with(
        config()
            .with_determinism(Determinism::Seeded { seed: 5 })
            .with_transcripts(TranscriptMode::Record(provider.clone())),
        ScriptedStdio::interactive(),
    );
    let mgmt = runtime.management_store(dir.path());
    let mut mgmt = mgmt
        .clone()
        .with_imports(HashMap::from([("manage".to_string(), mgmt.host_store())]))
        .with_transcripts(provider);
    let inst = spawn(
        &mut mgmt,
        dir.path(),
        "held",
        &[(
            "c",
            &units_writing_on_itself("held/c"),
            &["8000", "10", "1"],
            none(),
        )],
        &["c:/services/manage -> $manage"],
        &["manage"],
    )
    .await;
    turn_when(&mut mgmt, inst, "held/c", status_is("stopped")).await;
    set_breakpoint(&mut mgmt, inst, "held/c", serde_json::json!({"at": 2000}))
        .await
        .unwrap();
    set_breakpoint(&mut mgmt, inst, "held/c", serde_json::json!({"at": 5500}))
        .await
        .unwrap();
    let before = checkpoint(&mut mgmt, inst).await.unwrap();
    // The straight run: its own breakpoint at 1700 (and 600, missed), then
    // 2000; then, 5500 deleted, to its end.
    let resume = |mgmt: &mut ManagementStore| {
        let at = block_at(inst, "held/c", "turn");
        let mut mgmt = mgmt.clone();
        async move {
            put(&mut mgmt, &at, serde_json::json!({"resume": true}))
                .await
                .unwrap();
        }
    };
    resume(&mut mgmt).await;
    for at in [1700, 2000] {
        // Held, not only stopped: a resume written before the stop hold is
        // in place has nothing to release, and the Block would stay here.
        let turn = turn_when(&mut mgmt, inst, "held/c", |turn| {
            field(turn, "hit").is_some()
                && field(turn, "held") == Some(Value::Bool(true))
                && field(turn, "stamp").is_some_and(|_| ticks_of(turn) == at)
        })
        .await;
        assert_eq!(ticks_of(&turn), at);
        if at == 1700 {
            assert!(
                field(&turn, "missed/0").is_some(),
                "600 was missed: {turn:?}"
            );
        }
        resume(&mut mgmt).await;
    }
    put(
        &mut mgmt,
        &format!("{}/1", block_at(inst, "held/c", "breakpoints")),
        serde_json::Value::Null,
    )
    .await
    .unwrap();
    turn_when(&mut mgmt, inst, "held/c", status_is("finished")).await;
    release(&mut mgmt, inst).await;

    // A held fork of `before` replays until stamp 4000: its breakpoints wait.
    let (fork, key) = fork_until(&mut mgmt, before, serde_json::json!({"stamp": 4000}))
        .await
        .unwrap();
    let turn = turn_when(&mut mgmt, fork, &key, |turn| {
        field(turn, "stamp").is_some_and(|_| ticks_of(turn) == 4000)
    })
    .await;
    assert_eq!(field(&turn, "hit"), None);
    assert_eq!(field(&turn, "missed"), None);
    assert_eq!(breakpoint_ids(&mut mgmt, fork, &key).await, ["0", "1"]);
    // A capture at the landing holds what is in force once they take
    // effect: 2000, passed, is not; an import with one at or below the
    // stamp is refused.
    let landed = checkpoint(&mut mgmt, fork).await.unwrap();
    let value = get(&mut mgmt, &format!("checkpoints/{landed}"))
        .await
        .unwrap();
    let held = entry(&mut mgmt, landed, &key).await;
    let Some(Value::Map(set)) = field(&held, "breakpoints/set") else {
        panic!("{held:?}");
    };
    assert_eq!(set.keys().collect::<Vec<_>>(), ["1"]);
    let passed = edited_block(&value, &key, |entry| {
        if let Some(Value::Map(breakpoints)) = entry.get_mut("breakpoints") {
            if let Some(Value::Map(set)) = breakpoints.get_mut("set") {
                set.insert(
                    "0".to_string(),
                    Value::Map(BTreeMap::from([
                        ("unit".to_string(), Value::from("ticks")),
                        ("at".to_string(), Value::Unsigned(4000)),
                    ])),
                );
            }
        }
    });
    let refused = put_value(&mut mgmt, "checkpoints", passed).await;
    assert!(
        matches!(refused, Err(Error::InvalidArgument { .. })),
        "{refused:?}"
    );
    // Released: it hands off; 2000 was passed (missed at 4000), 5500 stops
    // it exactly, and nothing it set on itself in the prefix is set.
    unpause(&mut mgmt, fork).await;
    let turn = turn_when(&mut mgmt, fork, &key, |turn| field(turn, "hit").is_some()).await;
    assert_eq!(ticks_of(&turn), 5500);
    assert_eq!(field(&turn, "hit/0/id"), Some(Value::from("1")));
    assert_eq!(field(&turn, "missed/0/id"), Some(Value::from("0")));
    assert_eq!(number(field(&turn, "missed/0/stamp")), 4000);
    assert_eq!(field(&turn, "missed/1"), None);
    assert!(breakpoint_ids(&mut mgmt, fork, &key).await.is_empty());
    release(&mut mgmt, fork).await;
}
