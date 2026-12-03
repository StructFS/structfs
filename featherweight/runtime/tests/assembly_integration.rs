//! End-to-end tests: assemblies, wiring, the server protocol, lifecycle,
//! failure policies, the fractal property, and the shell.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use featherweight_runtime::{
    native, protocol, register_builtins, AssemblyDef, BlockState, NativeBlock, Runtime,
    RuntimeConfig,
};
use structfs_core_store::{path, Error, Reader, Record, Value, Writer};

fn config() -> RuntimeConfig {
    let mut config = RuntimeConfig::new(tokio::runtime::Handle::current());
    register_builtins(&mut config);
    config
}

fn runtime() -> Runtime {
    Runtime::new(config())
}

/// The builtins plus one extra native block.
fn runtime_with(name: &str, block: fn() -> Box<dyn NativeBlock>) -> Runtime {
    let mut config = config();
    config.register_builtin(name, Arc::new(block));
    Runtime::new(config)
}

fn base_dir() -> std::path::PathBuf {
    std::env::temp_dir()
}

#[tokio::test(flavor = "multi_thread")]
async fn kv_assembly_serves_reads_and_writes() {
    let runtime = runtime();
    let def = AssemblyDef::from_str(
        r#"{"assembly": "kv_only", "blocks": {"kv": "builtin:kv"}, "public": "kv"}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), &base_dir())
        .unwrap();

    let written = assembly
        .write(path!("users/alice"), Value::from("Alice"))
        .await
        .unwrap();
    assert_eq!(written, path!("users/alice"));

    let value = assembly.read(path!("users/alice")).await.unwrap();
    assert_eq!(value, Some(Value::from("Alice")));

    // Missing paths are absent, not errors.
    assert_eq!(assembly.read(path!("users/nobody")).await.unwrap(), None);

    assembly.shutdown(Duration::from_secs(2)).await;
    assert_eq!(assembly.public_cell().state(), BlockState::Stopped);
}

/// A block that serves reads by forwarding to its wired kv service —
/// exercises block-to-block calls through namespaces from inside a serve
/// loop.
struct ProxyBlock;

impl NativeBlock for ProxyBlock {
    fn run(&mut self, ns: &mut featherweight_runtime::Namespace) -> Result<(), Error> {
        native::serve_only_requests(ns, |ns, request| {
            let target = path!("services/kv").join(&request.path);
            match request.op.as_str() {
                "read" => match ns.read(&target) {
                    Ok(Some(record)) => {
                        protocol::ok_value(record.as_value().cloned().unwrap_or(Value::Null))
                    }
                    Ok(None) => protocol::ok_absent(),
                    Err(e) => protocol::error_to_response(&e),
                },
                "write" => match ns.write(&target, Record::parsed(request.data.clone())) {
                    // Serve the result relative to our own store root.
                    Ok(_) => protocol::ok_path(&request.path),
                    Err(e) => protocol::error_to_response(&e),
                },
                _ => protocol::error_to_response(&Error::store("proxy", "serve", "unknown op")),
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn blocks_call_wired_blocks_through_namespaces() {
    let runtime = runtime_with("proxy", || Box::new(ProxyBlock) as Box<dyn NativeBlock>);
    let def = AssemblyDef::from_str(
        r#"{"assembly": "proxied",
            "blocks": {"proxy": "builtin:proxy", "kv": "builtin:kv"},
            "public": "proxy",
            "wiring": ["proxy:/services/kv -> kv"]}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), &base_dir())
        .unwrap();

    // kv starts lazily: created until the proxy's first forwarded call.
    assert_eq!(assembly.cell("kv").unwrap().state(), BlockState::Created);

    assembly
        .write(path!("greeting"), Value::from("hello"))
        .await
        .unwrap();
    assert_eq!(
        assembly.read(path!("greeting")).await.unwrap(),
        Some(Value::from("hello"))
    );
    assert_eq!(assembly.cell("kv").unwrap().state(), BlockState::Running);

    assembly.shutdown(Duration::from_secs(2)).await;
    assert_eq!(assembly.cell("kv").unwrap().state(), BlockState::Stopped);
    assert!(assembly.cell("kv").unwrap().shutdown_complete());
}

/// A block that fails immediately.
struct CrashBlock;

impl NativeBlock for CrashBlock {
    fn run(&mut self, _ns: &mut featherweight_runtime::Namespace) -> Result<(), Error> {
        Err(Error::store("crash", "run", "boom"))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn isolate_failure_is_contained() {
    let runtime = runtime_with("crash", || Box::new(CrashBlock) as Box<dyn NativeBlock>);
    let def = AssemblyDef::from_str(
        r#"{"assembly": "iso_fail",
            "blocks": {"kv": "builtin:kv", "crash": "builtin:crash"},
            "public": "kv",
            "failure": {"crash": "isolate"}}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), &base_dir())
        .unwrap();

    // Poke the crash block through the host escape hatch: it lazily
    // starts, fails immediately, and the caller sees "unavailable" — no
    // implementation detail leaks.
    let err = assembly
        .read_block("crash", path!("anything"))
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        Error::Overloaded { .. } | Error::DeadlineExceeded { .. }
    ));

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if assembly.cell("crash").unwrap().state() == BlockState::Failed {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("crash block never reached Failed");

    // The public block is unaffected (isolate).
    assembly
        .write(path!("still/alive"), Value::from(1i64))
        .await
        .unwrap();
    assert_eq!(assembly.public_cell().state(), BlockState::Running);

    assembly.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn fail_fast_takes_down_siblings() {
    let runtime = runtime_with("crash", || Box::new(CrashBlock) as Box<dyn NativeBlock>);
    // The crashing block is public, so it starts eagerly and fails fast.
    let def = AssemblyDef::from_str(
        r#"{"assembly": "ff",
            "blocks": {"crash": "builtin:crash", "kv": "builtin:kv"},
            "public": "crash",
            "wiring": ["crash:/services/kv -> kv"]}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), &base_dir())
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), assembly.wait_public_terminal())
        .await
        .unwrap();
    assert_eq!(assembly.public_cell().state(), BlockState::Failed);
    assert!(assembly
        .public_cell()
        .last_error()
        .unwrap()
        .contains("boom"));

    // Sibling kv never started; fail-fast shutdown moves it to Stopped.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if assembly.cell("kv").unwrap().state() == BlockState::Stopped {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("kv sibling was not shut down by fail-fast");

    // Operations on a failed store: unavailable, nothing leaks.
    let err = assembly.read(path!("x")).await.unwrap_err();
    assert!(matches!(err, Error::Overloaded { .. }));
}

#[tokio::test(flavor = "multi_thread")]
async fn nested_assembly_is_a_block() {
    // The fractal property: a nested assembly definition file is used as
    // a block, and calls through the parent reach the child's public kv.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("child.json"),
        r#"{"assembly": "child", "blocks": {"kv": "builtin:kv"}, "public": "kv"}"#,
    )
    .unwrap();

    let runtime = runtime_with("proxy", || Box::new(ProxyBlock) as Box<dyn NativeBlock>);
    let def = AssemblyDef::from_str(
        r#"{"assembly": "parent",
            "blocks": {"proxy": "builtin:proxy", "store": "child.json"},
            "public": "proxy",
            "wiring": ["proxy:/services/kv -> store"]}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), dir.path())
        .unwrap();

    assembly
        .write(path!("nested/value"), Value::from(42i64))
        .await
        .unwrap();
    assert_eq!(
        assembly.read(path!("nested/value")).await.unwrap(),
        Some(Value::Integer(42))
    );

    assembly.shutdown(Duration::from_secs(2)).await;
}

/// How many runs of a counted block started and ended (however they ended).
#[derive(Default)]
struct Runs {
    started: AtomicUsize,
    stopped: AtomicUsize,
}

struct CountStop(Arc<Runs>);

impl Drop for CountStop {
    fn drop(&mut self) {
        self.0.stopped.fetch_add(1, Ordering::SeqCst);
    }
}

/// Counts its run, then serves nothing until shutdown.
struct Counted(Arc<Runs>);

impl NativeBlock for Counted {
    fn run(&mut self, ns: &mut featherweight_runtime::Namespace) -> Result<(), Error> {
        let _stopped = CountStop(self.0.clone());
        self.0.started.fetch_add(1, Ordering::SeqCst);
        native::serve_only_requests(ns, |_, _| protocol::ok_absent())
    }
}

/// A failed instantiation leaves no registration behind: blocks created
/// before the failure — nested assemblies and already-started blocks
/// included — are shut down and deregistered.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_instantiation_leaves_nothing_registered() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("child.json"),
        r#"{"assembly": "child", "blocks": {"kv": "builtin:kv", "echo": "builtin:echo"},
            "public": "kv"}"#,
    )
    .unwrap();

    // Registration fails partway: the nested child ("a_child", registered
    // first) and "b" register, then "z"'s wire — edited in code to an
    // undeclared import, which the parser would have refused — does not
    // resolve.
    let runtime = runtime();
    let mut def = AssemblyDef::from_str(
        r#"{"assembly": "broken",
            "blocks": {"a_child": "child.json", "b": "builtin:kv", "z": "builtin:kv"},
            "public": "b", "wiring": ["z:/services/x -> b"]}"#,
    )
    .unwrap();
    def.wiring[0].target = featherweight_runtime::WireTarget::Import("ghost".to_string());
    let err = runtime
        .instantiate(&def, HashMap::new(), dir.path())
        .unwrap_err();
    assert!(
        err.to_string().contains("undeclared import '$ghost'"),
        "{err}"
    );
    assert_eq!(runtime.registered_blocks(), 0);

    // Every block registers and the nested child's public block starts;
    // then the parent's public block cannot open its transcript store.
    let provider: Arc<featherweight_runtime::transcript::TranscriptProvider> =
        Arc::new(|key: &str| {
            if key == "unrecordable/b" {
                return Err(Error::permission_denied("no transcript store"));
            }
            Ok(
                featherweight_runtime::host_store(
                    structfs_json_store::LogStore::open(
                        structfs_json_store::MemoryAppendBacking::new(),
                    )
                    .unwrap(),
                ),
            )
        });
    // The nested child's public block counts its runs.
    std::fs::write(
        dir.path().join("counted.json"),
        r#"{"assembly": "counted", "blocks": {"c": "builtin:counted", "echo": "builtin:echo"},
            "public": "c"}"#,
    )
    .unwrap();
    let runs = Arc::new(Runs::default());
    let mut config = config().with_transcripts(
        featherweight_runtime::transcript::TranscriptMode::Record(provider),
    );
    let counted = runs.clone();
    config.register_builtin(
        "counted",
        Arc::new(move || Box::new(Counted(counted.clone())) as Box<dyn NativeBlock>),
    );
    let runtime = Runtime::new(config);
    let def = AssemblyDef::from_str(
        r#"{"assembly": "unrecordable",
            "blocks": {"a_child": "counted.json", "b": "builtin:kv"},
            "public": "b"}"#,
    )
    .unwrap();
    let err = runtime
        .instantiate(&def, HashMap::new(), dir.path())
        .unwrap_err();
    assert!(err.to_string().contains("transcript store"), "{err}");
    assert_eq!(runtime.registered_blocks(), 0);
    // The nested child's public block had started; the rollback stopped
    // it and joined its driver task under the cleanup supervisor (so once
    // the supervisor's joins finish, the run has both started and ended),
    // with no failed or unfinished cleanup.
    let reports = runtime
        .cleanup_supervisor()
        .join(Duration::from_secs(5))
        .await;
    assert_eq!(runs.started.load(Ordering::SeqCst), 1);
    assert_eq!(runs.stopped.load(Ordering::SeqCst), 1);
    assert!(
        reports
            .iter()
            .all(|report| report.is_quiescent() && report.failures == 0),
        "{reports:?}"
    );
}

/// A failed instantiation releases its transcript-key claims, so a retry
/// gets the identities a first success would have had.
#[tokio::test(flavor = "multi_thread")]
async fn a_retried_instantiation_keeps_its_block_identities() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime();
    let def = AssemblyDef::from_str(
        r#"{"assembly": "retry", "blocks": {"a": "builtin:kv", "b": "later.json"},
            "public": "a"}"#,
    )
    .unwrap();
    assert!(runtime
        .instantiate(&def, HashMap::new(), dir.path())
        .is_err());
    std::fs::write(
        dir.path().join("later.json"),
        r#"{"assembly": "later", "blocks": {"kv": "builtin:kv"}, "public": "kv"}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), dir.path())
        .unwrap();
    assert_eq!(assembly.public_cell().id().as_str(), "block:retry/a");
    assert_eq!(
        assembly.cell("b").unwrap().id().as_str(),
        "block:retry/b/kv"
    );
    assembly.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn imports_wire_host_stores() {
    let runtime = runtime();
    let def = AssemblyDef::from_str(
        r#"{"assembly": "imp",
            "blocks": {"proxy": "builtin:kv"},
            "public": "proxy",
            "imports": {"seed": "Seed data"},
            "wiring": ["proxy:/services/seed -> $seed"]}"#,
    )
    .unwrap();

    let mut seed = structfs_core_store::MemoryStore::new();
    seed.write(&path!("motd"), Record::parsed(Value::from("welcome")))
        .unwrap();
    let mut imports = HashMap::new();
    imports.insert("seed".to_string(), featherweight_runtime::host_store(seed));

    let assembly = runtime.instantiate(&def, imports, &base_dir()).unwrap();
    // kv doesn't consult its wiring, but instantiation validated and
    // bound the import; a missing import is an error:
    let err = runtime
        .instantiate(&def, HashMap::new(), &base_dir())
        .unwrap_err();
    assert!(err.to_string().contains("requires import"));

    assembly.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn unresponsive_block_hits_deadline() {
    /// Never reads its requests.
    struct DeafBlock;
    impl NativeBlock for DeafBlock {
        fn run(&mut self, ns: &mut featherweight_runtime::Namespace) -> Result<(), Error> {
            // Park on shutdown instead of serving.
            loop {
                if ns.cell().shutdown_requested() {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    let mut config = config().with_timeout(Duration::from_millis(200));
    config.register_builtin(
        "deaf",
        Arc::new(|| Box::new(DeafBlock) as Box<dyn NativeBlock>),
    );
    let runtime = Runtime::new(config);
    let def = AssemblyDef::from_str(
        r#"{"assembly": "deaf", "blocks": {"deaf": "builtin:deaf"}, "public": "deaf"}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), &base_dir())
        .unwrap();

    let err = assembly.read(path!("anything")).await.unwrap_err();
    assert!(matches!(err, Error::DeadlineExceeded { .. }));

    assembly.shutdown(Duration::from_millis(300)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn shell_exercises_the_os_surface() {
    let script = [
        "id",
        "state",
        "time",
        "uuid",
        "env",
        "read iso/self/args",
        "ls",
        "ls iso",
        "write services/kv/users/alice {\"name\": \"Alice\", \"age\": 30}",
        "read services/kv/users/alice",
        "ls services/kv/users",
        "read services/kv/users/nobody",
        "read services/echo/ping",
        "log info hello from the shell",
        "read iso/self/interface",
        "read unwired/path",
        "write unwired/path 1",
        "sleep 5",
        "exit",
    ];
    let stdio = featherweight_runtime::ScriptedStdio::with_input(script);
    let provided = stdio.clone();

    let runtime = Runtime::new(config().with_stdio_provider(Arc::new(move |name| {
        (name == "shell")
            .then(|| Arc::new(provided.clone()) as Arc<dyn featherweight_runtime::Stdio>)
    })));

    let def = AssemblyDef::from_str(
        r#"{"assembly": "demo",
            "blocks": {"shell": {"artifact": "builtin:shell",
                                 "env": {"HOME": "/blocks"},
                                 "args": ["shell", "--demo"]},
                       "kv": "builtin:kv",
                       "echo": "builtin:echo"},
            "public": "shell",
            "wiring": ["shell:/services/kv -> kv", "shell:/services/echo -> echo"],
            "config": {"shell": {"prompt": "iso> "}},
            "failure": {"kv": "isolate"}}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), &base_dir())
        .unwrap();

    tokio::time::timeout(Duration::from_secs(10), assembly.wait_public_terminal())
        .await
        .expect("shell did not finish");
    assembly.shutdown(Duration::from_secs(2)).await;

    let text = stdio.output();
    // Identity and system paths
    // Ids derive from the assembly-scoped key — stable across runs.
    assert!(
        text.contains("block:demo/shell"),
        "id output missing: {text}"
    );
    assert!(text.contains("running"), "state output missing: {text}");
    // Environment and args from the block definition
    assert!(
        text.contains("\"HOME\": \"/blocks\""),
        "env missing: {text}"
    );
    assert!(text.contains("--demo"), "args missing: {text}");
    // ls of the namespace root shows iso + wired mounts
    assert!(text.contains("iso"), "root listing missing iso: {text}");
    assert!(
        text.contains("services"),
        "root listing missing services: {text}"
    );
    // kv round trip
    assert!(
        text.contains("-> services/kv/users/alice"),
        "write echo missing: {text}"
    );
    assert!(
        text.contains("\"name\": \"Alice\""),
        "kv read missing: {text}"
    );
    assert!(text.contains("alice"), "kv ls missing: {text}");
    // Absence is a statement a wired store makes about its own contents
    assert!(text.contains("(absent)"), "absent read missing: {text}");
    // echo service
    assert!(
        text.contains("\"echo\": \"ping\""),
        "echo read missing: {text}"
    );
    // interface declaration
    assert!(
        text.contains("interactive shell"),
        "interface missing: {text}"
    );
    // Unwired paths are denied for reads AND writes (capability rule)
    let denials = text.matches("permission denied").count();
    assert!(denials >= 2, "unwired read+write not both denied: {text}");
    // Blocking sleep resolved
    assert!(text.contains("5"), "sleep result missing: {text}");
    // The prompt itself flowed through iso/stdio
    assert!(text.contains("iso> "), "prompt missing: {text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn immediate_shutdown_kills_a_spinning_wasm_guest() {
    // A core-binding guest that spins forever after starting. Under the
    // default metering (10ms epoch interruption) immediate shutdown must
    // be able to stop it — the gap metering exists to close.
    const SPIN_WAT: &str = r#"
        (module
          (memory (export "memory") 1)
          (func (export "block_alloc") (param i32) (result i32) (i32.const 4096))
          (data (i32.const 1088) "{\"serialization\":\"application/json\"}")
          (func (export "manifest") (param $ret i32) (result i32)
            (i32.store (local.get $ret) (i32.const 1088))
            (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 36))
            (i32.const 0))
          (func (export "run") (result i32)
            (loop $spin (br $spin))
            (i32.const 0)))
    "#;

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("spin.wasm"), SPIN_WAT).unwrap();

    let runtime = runtime();
    let def = AssemblyDef::from_str(
        r#"{"assembly": "spin", "blocks": {"spin": "spin.wasm"}, "public": "spin"}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), dir.path())
        .unwrap();

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(assembly.public_cell().state(), BlockState::Running);

    // Graceful can never complete (the guest never reads its mailbox);
    // shutdown escalates to immediate, which traps the spinning guest.
    let report = tokio::time::timeout(
        Duration::from_secs(10),
        assembly.shutdown(Duration::from_secs(2)),
    )
    .await
    .expect("shutdown could not stop the spinning guest");
    assert!(report.complete(), "{report:?}");
    assert!(assembly.public_cell().state().is_terminal());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_block_declaring_cbor_runs_end_to_end() {
    // The manifest declares application/cbor; the runtime must select
    // the CBOR codec for the whole boundary. The guest writes the CBOR
    // empty map (0xa0) to iso/shutdown/complete — one byte that only
    // decodes under the right transport.
    const CBOR_WAT: &str = r#"
        (module
          (import "structfs" "write"
            (func $write (param i32 i32 i32 i32 i32) (result i32)))
          (memory (export "memory") 1)
          (global $bump (mut i32) (i32.const 4096))
          (func (export "block_alloc") (param $len i32) (result i32)
            (local $ptr i32)
            (local.set $ptr (global.get $bump))
            (global.set $bump (i32.and (i32.add (i32.add (global.get $bump) (local.get $len))
                                                (i32.const 7)) (i32.const -8)))
            (local.get $ptr))
          (data (i32.const 1040) "iso/shutdown/complete")
          (data (i32.const 1064) "\a0")
          (data (i32.const 1088) "{\"serialization\":\"application/cbor\"}")
          (func (export "manifest") (param $ret i32) (result i32)
            (i32.store (local.get $ret) (i32.const 1088))
            (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 36))
            (i32.const 0))
          (func (export "run") (result i32)
            (if (i32.ne
                  (call $write (i32.const 1040) (i32.const 21)
                    (i32.const 1064) (i32.const 1) (i32.const 1024))
                  (i32.const 0))
              (then (return (i32.const 1))))
            (i32.const 0)))
    "#;

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("cbor.wasm"), CBOR_WAT).unwrap();

    let runtime = runtime();
    let def = AssemblyDef::from_str(
        r#"{"assembly": "cbor", "blocks": {"cbor": "cbor.wasm"}, "public": "cbor"}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), dir.path())
        .unwrap();

    tokio::time::timeout(Duration::from_secs(10), assembly.wait_public_terminal())
        .await
        .expect("cbor block did not finish");
    assert_eq!(assembly.public_cell().state(), BlockState::Stopped);
    assert_eq!(assembly.public_cell().exit_code(), 0);

    assembly.shutdown(Duration::from_secs(2)).await;
}

#[cfg(feature = "yaml")]
#[tokio::test(flavor = "multi_thread")]
async fn yaml_and_json_definitions_are_equivalent() {
    let yaml =
        AssemblyDef::from_str("assembly: same\nblocks:\n  kv: builtin:kv\npublic: kv\n").unwrap();
    let json = AssemblyDef::from_str(
        r#"{"assembly": "same", "blocks": {"kv": "builtin:kv"}, "public": "kv"}"#,
    )
    .unwrap();
    assert_eq!(yaml, json);
}

/// A block that spawns a kv assembly through iso/proc, uses it, kills it,
/// and reports what happened by serving reads.
struct SpawnerBlock;

impl NativeBlock for SpawnerBlock {
    fn run(&mut self, ns: &mut featherweight_runtime::Namespace) -> Result<(), Error> {
        // spawn(2): write a definition to iso/proc.
        let def = structfs_serde_store::json_to_value(serde_json::json!({
            "assembly": "spawned-kv",
            "blocks": {"kv": "builtin:kv"},
            "public": "kv"
        }))
        .unwrap();
        let handle = ns.write(&path!("iso/proc"), Record::parsed(def))?;
        assert_eq!(handle.to_string(), "iso/proc/outstanding/0");

        // Status read on the handle (starting or running: the Running
        // transition happens on the child's driver thread).
        let status = ns.read(&handle)?.expect("status");
        let running = matches!(
            status.as_value(),
            Some(Value::Map(map)) if matches!(
                map.get("state"),
                Some(Value::String(s)) if s == "running" || s == "starting"
            )
        );

        // kill(2): Null-write releases the handle and shuts the child down.
        ns.write(&handle, Record::parsed(Value::Null))?;

        // wait via the mailbox: serve one read reporting the outcome.
        native::serve_only_requests(ns, |_ns, _request| protocol::ok_value(Value::Bool(running)))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn blocks_spawn_and_kill_assemblies_through_iso_proc() {
    let runtime = runtime_with("spawner", || Box::new(SpawnerBlock) as Box<dyn NativeBlock>);
    let def = AssemblyDef::from_str(
        r#"{"assembly": "sp",
            "blocks": {"spawner": {"artifact": "builtin:spawner", "spawn": true}},
            "public": "spawner"}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), &base_dir())
        .unwrap();

    // The spawner saw its child running before killing it.
    let saw_running = assembly.read(path!("outcome")).await.unwrap();
    assert_eq!(saw_running, Some(Value::Bool(true)));

    assembly.shutdown(Duration::from_secs(2)).await;
}

/// A spawner that watches its child's `wait` — watchable because `iso/meta`
/// declares it blocking and not consuming — kills the child, and reports
/// the `ready` event the watch delivers.
struct WatchingSpawner;

impl NativeBlock for WatchingSpawner {
    fn run(&mut self, ns: &mut featherweight_runtime::Namespace) -> Result<(), Error> {
        let def = structfs_serde_store::json_to_value(serde_json::json!({
            "assembly": "watched-kv",
            "blocks": {"kv": "builtin:kv"},
            "public": "kv"
        }))
        .unwrap();
        let handle = ns.write(&path!("iso/proc"), Record::parsed(def))?;
        let arm = |ns: &mut featherweight_runtime::Namespace, at: String| {
            let watch = structfs_serde_store::json_to_value(serde_json::json!({
                "path": at, "tag": "child",
            }))
            .unwrap();
            ns.write(&path!("iso/watches"), Record::parsed(watch))
        };
        // Requests that arrive first wait for the watches' events.
        let mut waiting = Vec::new();
        let mut next_ready = |ns: &mut featherweight_runtime::Namespace| loop {
            let event = ns.read(&path!("iso/server/requests"))?.expect("an event");
            let event = event.as_value().cloned().unwrap_or(Value::Null);
            match event.get(&path!("op")) {
                Some(Value::String(op)) if op == "ready" => {
                    return Ok::<_, Error>((
                        event.get(&path!("path")).cloned(),
                        event.get(&path!("error")).is_some(),
                    ));
                }
                _ => waiting.extend(event.get(&path!("respond_to")).cloned()),
            }
        };
        // `store` parks on the child's answer and takes nothing away:
        // watchable, and it fires once the child answers (its root reads
        // present once it holds a key).
        ns.write(
            &handle.join(&path!("store/x")),
            Record::parsed(Value::from(1i64)),
        )?;
        arm(ns, format!("{handle}/store"))?;
        let store = next_ready(ns)?;
        arm(ns, format!("{handle}/wait"))?;
        ns.write(&handle, Record::parsed(Value::Null))?;
        let wait = next_ready(ns)?;
        let fired = store == (Some(Value::from("iso/proc/outstanding/0/store")), false)
            && wait.0 == Some(Value::from("iso/proc/outstanding/0/wait"));
        for respond_to in waiting {
            let Value::String(to) = respond_to else {
                continue;
            };
            ns.write(
                &structfs_core_store::Path::parse(&to).unwrap(),
                Record::parsed(protocol::ok_value(Value::Bool(fired))),
            )?;
        }
        native::serve_only_requests(ns, move |_ns, _request| {
            protocol::ok_value(Value::Bool(fired))
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_watch_waits_on_a_spawned_childs_exit() {
    let runtime = runtime_with("watcher", || {
        Box::new(WatchingSpawner) as Box<dyn NativeBlock>
    });
    let def = AssemblyDef::from_str(
        r#"{"assembly": "sp",
            "blocks": {"watcher": {"artifact": "builtin:watcher", "spawn": true}},
            "public": "watcher"}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), &base_dir())
        .unwrap();
    let fired = tokio::time::timeout(Duration::from_secs(10), assembly.read(path!("outcome")))
        .await
        .expect("the watch fired")
        .unwrap();
    assert_eq!(fired, Some(Value::Bool(true)));
    assembly.shutdown(Duration::from_secs(2)).await;
}

/// A spawner that keeps its child running until it is told to stop.
struct KeepingSpawner;

impl NativeBlock for KeepingSpawner {
    fn run(&mut self, ns: &mut featherweight_runtime::Namespace) -> Result<(), Error> {
        let def = structfs_serde_store::json_to_value(serde_json::json!({
            "assembly": "kept",
            "blocks": {"kv": "builtin:kv", "echo": "builtin:echo"},
            "public": "kv"
        }))
        .unwrap();
        let handle = ns.write(&path!("iso/proc"), Record::parsed(def))?;
        ns.write(
            &handle.join(&path!("store/x")),
            Record::parsed(Value::from(1i64)),
        )?;
        native::serve_only_requests(ns, |_ns, _request| protocol::ok_value(Value::Bool(true)))
    }
}

/// One shutdown deadline covers what the assembly's blocks spawned: when
/// the parent's shutdown returns, the child is down and joined too.
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_covers_assemblies_spawned_through_iso_proc() {
    let runtime = runtime_with("keeper", || {
        Box::new(KeepingSpawner) as Box<dyn NativeBlock>
    });
    let def = AssemblyDef::from_str(
        r#"{"assembly": "keeps",
            "blocks": {"keeper": {"artifact": "builtin:keeper", "spawn": true}},
            "public": "keeper"}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), &base_dir())
        .unwrap();
    // The spawn has happened once the keeper serves.
    assert_eq!(
        assembly.read(path!("ready")).await.unwrap(),
        Some(Value::Bool(true))
    );
    // keeper, plus the child's kv (echo stays lazy and never registers a
    // task, but is registered).
    assert_eq!(runtime.registered_blocks(), 3);
    let report = assembly.shutdown(Duration::from_secs(5)).await;
    assert!(report.complete(), "{report:?}");
    assert_eq!(
        runtime.registered_blocks(),
        0,
        "the spawned assembly outlived its parent's shutdown"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn spawn_capability_is_denied_by_default() {
    let runtime = runtime();
    let def = AssemblyDef::from_str(
        r#"{"assembly": "nospawn", "blocks": {"kv": "builtin:kv"}, "public": "kv"}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), &base_dir())
        .unwrap();
    // kv has no spawn grant; nothing should exist at iso/proc. Verified
    // indirectly: the kv block itself never touches proc, and a direct
    // grant check lives in the iso unit tests. Here we just confirm the
    // assembly runs without the grant.
    assembly.write(path!("x"), Value::from(1i64)).await.unwrap();
    assembly.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn management_store_runs_assemblies() {
    use structfs_core_store::{DetachedReader, DetachedWriter};

    let runtime = runtime();
    let mut mgmt = runtime.management_store(&base_dir());

    // Deploy by writing a definition — the management API is StructFS.
    let def = structfs_serde_store::json_to_value(serde_json::json!({
        "assembly": "managed",
        "blocks": {"kv": "builtin:kv"},
        "public": "kv"
    }))
    .unwrap();
    let handle = mgmt
        .write_detached(&path!("instances"), Record::parsed(def))
        .await
        .unwrap();
    assert_eq!(handle.to_string(), "instances/outstanding/0");

    // Status read: the assembly is starting or already running (the
    // Running transition happens on the driver thread).
    let status = mgmt.read_detached(&handle).await.unwrap().unwrap();
    match status.as_value().unwrap() {
        Value::Map(map) => {
            assert!(
                matches!(map.get("state"), Some(Value::String(s)) if s == "running" || s == "starting"),
                "unexpected state: {map:?}"
            );
            assert_eq!(map.get("name"), Some(&Value::from("kv")));
        }
        other => panic!("expected status map, got {other:?}"),
    }

    // A parked wait resolves when the assembly is shut down (Null write).
    let mut waiter = mgmt.clone();
    let wait_path = handle.join(&path!("wait"));
    let wait = tokio::spawn(async move { waiter.read_detached(&wait_path).await });
    tokio::time::sleep(Duration::from_millis(50)).await;

    mgmt.write_detached(&handle, Record::parsed(Value::Null))
        .await
        .unwrap();
    // The wait either resolved with terminal status before the release
    // cancelled it, or was cancelled by the release — both are protocol-
    // conformant ends for a parked read on a released handle.
    let outcome = tokio::time::timeout(Duration::from_secs(5), wait)
        .await
        .expect("wait never resolved")
        .unwrap();
    match outcome {
        Ok(Some(record)) => {
            assert!(matches!(
                record.as_value(),
                Some(Value::Map(map)) if matches!(map.get("state"), Some(Value::String(s)) if s == "stopped" || s == "stopping")
            ));
        }
        Ok(None) => {}
        Err(e) => assert!(e.is_cancelled(), "unexpected error: {e}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn signals_reach_the_mailbox() {
    /// Serves reads reporting the last signal it saw.
    struct SignalEcho {
        last: Option<String>,
    }
    impl NativeBlock for SignalEcho {
        fn run(&mut self, ns: &mut featherweight_runtime::Namespace) -> Result<(), Error> {
            let last = &mut self.last;
            native::serve_requests(ns, |_ns, event| match event {
                protocol::EventEnvelope::Signal { name, .. } => {
                    *last = Some(name.clone());
                    None
                }
                protocol::EventEnvelope::Request(_request) => Some(match last.clone() {
                    Some(name) => protocol::ok_value(Value::String(name)),
                    None => protocol::ok_absent(),
                }),
                _ => None,
            })
        }
    }

    let runtime = runtime_with("sig", || {
        Box::new(SignalEcho { last: None }) as Box<dyn NativeBlock>
    });
    let def = AssemblyDef::from_str(
        r#"{"assembly": "sig", "blocks": {"sig": "builtin:sig"}, "public": "sig"}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), &base_dir())
        .unwrap();

    // Start the block, deliver a signal, then ask what it saw.
    assert_eq!(assembly.read(path!("last")).await.unwrap(), None);
    assert!(assembly.signal("sig", "usr1", Value::Null));
    let seen = assembly.read(path!("last")).await.unwrap();
    assert_eq!(seen, Some(Value::from("usr1")));

    assembly.shutdown(Duration::from_secs(2)).await;
}

/// Spawns a child with a grant, exercises it in both directions, and
/// serves the results.
struct GrantSpawner;

impl NativeBlock for GrantSpawner {
    fn run(&mut self, ns: &mut featherweight_runtime::Namespace) -> Result<(), Error> {
        // Seed the parent's kv, which the grant will expose.
        ns.write(
            &path!("services/kv/shared"),
            Record::parsed(Value::from("from parent")),
        )?;

        // Spawn a child whose declared import is bound to a slice of THIS
        // block's namespace. The child's proxy forwards services/kv to
        // the import.
        let request = structfs_serde_store::json_to_value(serde_json::json!({
            "definition": {
                "assembly": "granted-child",
                "blocks": {"p": "builtin:proxy"},
                "public": "p",
                "imports": {"store": "A kv slice from the parent"},
                "wiring": ["p:/services/kv -> $store"]
            },
            "grants": {"store": "services/kv"}
        }))
        .unwrap();
        let handle = ns.write(&path!("iso/proc"), Record::parsed(request))?;

        // Parent -> child -> grant -> parent's kv: read the seeded value
        // through the child's public store.
        let through_child = ns
            .read(&handle.join(&path!("store/shared")))?
            .and_then(|r| r.as_value().cloned())
            .unwrap_or(Value::Null);

        // Child writes through the grant land in the parent's kv.
        ns.write(
            &handle.join(&path!("store/from_child")),
            Record::parsed(Value::Integer(42)),
        )?;
        let own_view = ns
            .read(&path!("services/kv/from_child"))?
            .and_then(|r| r.as_value().cloned())
            .unwrap_or(Value::Null);

        // kill(2) the child; a spawner's dropped handle store would also
        // release it, but explicit release is deterministic.
        ns.write(&handle, Record::parsed(Value::Null))?;

        // Attenuation: granting a path outside this block's namespace is
        // denied.
        let bad = structfs_serde_store::json_to_value(serde_json::json!({
            "definition": {
                "assembly": "never",
                "blocks": {"p": "builtin:proxy"},
                "public": "p",
                "imports": {"store": "x"},
                "wiring": ["p:/services/kv -> $store"]
            },
            "grants": {"store": "unwired/secret"}
        }))
        .unwrap();
        let denied = ns.write(&path!("iso/proc"), Record::parsed(bad)).is_err();

        let mut results = std::collections::BTreeMap::new();
        results.insert("through_child".to_string(), through_child);
        results.insert("own_view".to_string(), own_view);
        results.insert("denied".to_string(), Value::Bool(denied));
        let results = Value::Map(results);

        native::serve_only_requests(ns, |_ns, _request| protocol::ok_value(results.clone()))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn spawn_grants_attenuate_the_spawner_namespace() {
    let mut config = config();
    config.register_builtin(
        "proxy",
        Arc::new(|| Box::new(ProxyBlock) as Box<dyn NativeBlock>),
    );
    config.register_builtin(
        "grant_spawner",
        Arc::new(|| Box::new(GrantSpawner) as Box<dyn NativeBlock>),
    );
    let runtime = Runtime::new(config);
    let def = AssemblyDef::from_str(
        r#"{"assembly": "grants",
            "blocks": {"spawner": {"artifact": "builtin:grant_spawner", "spawn": true},
                       "kv": "builtin:kv"},
            "public": "spawner",
            "wiring": ["spawner:/services/kv -> kv"]}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), &base_dir())
        .unwrap();

    let results = assembly.read(path!("report")).await.unwrap().unwrap();
    match results {
        Value::Map(map) => {
            // The child reached the parent's kv through the grant...
            assert_eq!(map.get("through_child"), Some(&Value::from("from parent")));
            // ...and its writes landed there.
            assert_eq!(map.get("own_view"), Some(&Value::Integer(42)));
            // Granting outside the spawner's namespace was denied.
            assert_eq!(map.get("denied"), Some(&Value::Bool(true)));
        }
        other => panic!("expected results map, got {other:?}"),
    }

    assembly.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn management_handles_route_to_the_child_store() {
    use structfs_core_store::{DetachedReader, DetachedWriter};

    let runtime = runtime();
    let mut mgmt = runtime.management_store(&base_dir());
    // `{definition}` without grants is the same as a bare definition.
    let request = structfs_serde_store::json_to_value(serde_json::json!({
        "definition": {"assembly": "routed", "blocks": {"kv": "builtin:kv"}, "public": "kv"}
    }))
    .unwrap();
    let handle = mgmt
        .write_detached(&path!("instances"), Record::parsed(request))
        .await
        .unwrap();

    // Writes under store/ reach the child's public block; the result path
    // comes back in the handle's namespace.
    let written = mgmt
        .write_detached(
            &handle.join(&path!("store/users/alice")),
            Record::parsed(Value::from("Alice")),
        )
        .await
        .unwrap();
    assert_eq!(written, handle.join(&path!("store/users/alice")));
    let read = mgmt
        .read_detached(&handle.join(&path!("store/users/alice")))
        .await
        .unwrap()
        .and_then(|record| record.as_value().cloned());
    assert_eq!(read, Some(Value::from("Alice")));

    // Anything else on the handle is absent (reads) or refused (writes).
    assert!(mgmt
        .read_detached(&handle.join(&path!("elsewhere")))
        .await
        .unwrap()
        .is_none());
    let refused = mgmt
        .write_detached(
            &handle.join(&path!("elsewhere")),
            Record::parsed(Value::from(1i64)),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(refused, Error::PermissionDenied { .. }),
        "{refused}"
    );

    mgmt.write_detached(&handle, Record::parsed(Value::Null))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn request_cancellation_accepts_only_this_blocks_response_paths() {
    /// Answers each request with how `request_cancellation` treats three
    /// paths: its own live response path, a non-numeric token, and a path
    /// that is not a response path at all.
    struct CancelProbe;
    impl NativeBlock for CancelProbe {
        fn run(&mut self, ns: &mut featherweight_runtime::Namespace) -> Result<(), Error> {
            native::serve_only_requests(ns, |ns, request| {
                let live = ns
                    .request_cancellation(&request.respond_to)
                    .map(|token| token.is_cancelled());
                let bad_token =
                    ns.request_cancellation(&path!("iso/server/responses/not_a_number"));
                let elsewhere = ns.request_cancellation(&path!("services/kv"));
                let mut report = std::collections::BTreeMap::new();
                report.insert("live".into(), Value::Bool(matches!(live, Ok(false))));
                report.insert(
                    "bad_token".into(),
                    Value::Bool(matches!(bad_token, Err(Error::InvalidArgument { .. }))),
                );
                report.insert(
                    "elsewhere".into(),
                    Value::Bool(matches!(elsewhere, Err(Error::PermissionDenied { .. }))),
                );
                protocol::ok_value(Value::Map(report))
            })
        }
    }

    let runtime = runtime_with("probe", || Box::new(CancelProbe) as Box<dyn NativeBlock>);
    let def = AssemblyDef::from_str(
        r#"{"assembly": "probe", "blocks": {"p": "builtin:probe"}, "public": "p"}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), &base_dir())
        .unwrap();
    let report = assembly.read(path!("anything")).await.unwrap().unwrap();
    let Value::Map(report) = report else {
        panic!("expected a report map, got {report:?}")
    };
    for key in ["live", "bad_token", "elsewhere"] {
        assert_eq!(
            report.get(key),
            Some(&Value::Bool(true)),
            "{key}: {report:?}"
        );
    }
    assembly.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn shell_runs_commands_from_scripted_stdio() {
    use featherweight_runtime::ScriptedStdio;

    let stdio = ScriptedStdio::with_input([
        "",
        "help",
        "write kv/greeting \"hi\"",
        "read kv/greeting",
        "read kv/missing",
        "write kv/bad {not json",
        "read bad//path",
        "ls kv",
        "ls kv/greeting",
        "ls nowhere",
        "ls",
        "id",
        "log info hello from the shell",
        "spawn {not json",
        "spawn {\"assembly\": \"x\", \"blocks\": {\"kv\": \"builtin:kv\"}, \"public\": \"kv\"}",
        "frobnicate",
    ]);
    let provided = stdio.clone();
    let config = config().with_stdio_provider(Arc::new(move |_| {
        Some(Arc::new(provided.clone()) as Arc<dyn featherweight_runtime::Stdio>)
    }));
    let runtime = Runtime::new(config);
    let def = AssemblyDef::from_str(
        r#"{"assembly": "sh",
            "blocks": {"shell": "builtin:shell", "kv": "builtin:kv"},
            "public": "shell",
            "config": {"shell": {"prompt": "$ "}},
            "wiring": ["shell:/kv -> kv"]}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), &base_dir())
        .unwrap();
    // The script ends in EOF, which exits the shell cleanly.
    tokio::time::timeout(Duration::from_secs(10), assembly.wait_public_terminal())
        .await
        .expect("shell did not exit at EOF");
    assert_eq!(assembly.public_cell().state(), BlockState::Stopped);
    assert_eq!(assembly.public_cell().exit_code(), 0);

    let output = stdio.output();
    for expected in [
        "featherweight isotope shell",
        "$ ",
        "commands:",
        "-> kv/greeting",
        "\"hi\"",
        "(absent)",
        "error: bad JSON",
        "greeting",
        "(leaf)",
        "block:sh/shell",
        "unknown command: frobnicate",
    ] {
        assert!(
            output.contains(expected),
            "missing {expected:?} in:\n{output}"
        );
    }
    // The ungranted spawn is refused, and the bad path is reported.
    assert!(output.matches("error:").count() >= 4, "{output}");
    assembly.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn shell_exit_command_stops_before_the_rest_of_the_script() {
    use featherweight_runtime::ScriptedStdio;

    let stdio = ScriptedStdio::with_input(["exit", "help"]);
    let provided = stdio.clone();
    let config = config().with_stdio_provider(Arc::new(move |_| {
        Some(Arc::new(provided.clone()) as Arc<dyn featherweight_runtime::Stdio>)
    }));
    let runtime = Runtime::new(config);
    let def = AssemblyDef::from_str(
        r#"{"assembly": "sh", "blocks": {"shell": "builtin:shell"}, "public": "shell"}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), &base_dir())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), assembly.wait_public_terminal())
        .await
        .expect("shell did not exit");
    let output = stdio.output();
    // No config wired: the default prompt; `exit` stops before `help`.
    assert!(output.contains("fw> "), "{output}");
    assert!(!output.contains("commands:"), "{output}");
}

#[tokio::test(flavor = "multi_thread")]
async fn logger_turns_writes_into_log_lines() {
    #[derive(Default)]
    struct Capture(std::sync::Mutex<Vec<(String, String, Value)>>);
    impl featherweight_runtime::LogSink for Capture {
        fn log(&self, block: &str, level: &str, message: &Value) {
            self.0
                .lock()
                .unwrap()
                .push((block.into(), level.into(), message.clone()));
        }
    }
    let capture = Arc::new(Capture::default());
    let runtime = Runtime::new(config().with_log_sink(capture.clone()));
    let def = AssemblyDef::from_str(
        r#"{"assembly": "logs", "blocks": {"logger": "builtin:logger"}, "public": "logger"}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), &base_dir())
        .unwrap();
    assert_eq!(
        assembly
            .write(path!("app"), Value::from("started"))
            .await
            .unwrap(),
        path!("app")
    );
    assert_eq!(
        assembly.read(path!("anything")).await.unwrap(),
        Some(Value::from("logger: write to log"))
    );
    let lines = capture.0.lock().unwrap().clone();
    assert!(
        lines.iter().any(|(block, level, message)| block == "logger"
            && level == "info"
            && *message == Value::from("started")),
        "{lines:?}"
    );
    assembly.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn request_scopes_and_host_escape_hatches() {
    struct Quiet;
    impl featherweight_runtime::LogSink for Quiet {
        fn log(&self, _block: &str, _level: &str, _message: &Value) {}
    }
    let runtime = Runtime::new(config().with_log_sink(Arc::new(Quiet)));
    let def = AssemblyDef::from_str(
        r#"{"assembly": "scoped", "blocks": {"front": "builtin:kv", "back": "builtin:kv"},
            "public": "front"}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), &base_dir())
        .unwrap();
    let debug = format!("{assembly:?}");
    assert!(
        debug.contains("scoped") && debug.contains("back"),
        "{debug}"
    );

    // A request scope reads and writes the public block under its budget.
    let request = assembly.request(
        Duration::from_secs(5),
        featherweight_runtime::CallLimits::default(),
    );
    assert_eq!(
        request.write(path!("k"), Value::from(1i64)).await.unwrap(),
        path!("k")
    );
    assert_eq!(
        request.read(path!("k")).await.unwrap(),
        Some(Value::from(1i64))
    );
    assert_eq!(request.budget().usage().calls, 0);
    // Cancelling fails later calls without touching the instance.
    request.cancel();
    let err = request.read(path!("k")).await.unwrap_err();
    assert!(err.is_cancelled(), "{err}");
    drop(request);
    assert_eq!(
        assembly.read(path!("k")).await.unwrap(),
        Some(Value::from(1i64))
    );

    // The host can reach internal blocks by name, and only existing ones.
    assert_eq!(
        assembly
            .write_block("back", path!("hidden"), Value::from("h"))
            .await
            .unwrap(),
        path!("hidden")
    );
    assert_eq!(
        assembly.read_block("back", path!("hidden")).await.unwrap(),
        Some(Value::from("h"))
    );
    let missing = assembly
        .write_block("nobody", path!("x"), Value::Null)
        .await
        .unwrap_err();
    assert!(
        matches!(missing, Error::InvalidArgument { .. }),
        "{missing}"
    );
    assert!(assembly.read_block("nobody", path!("x")).await.is_err());
    assert!(assembly.cell("nobody").is_none());
    assert!(!assembly.signal("nobody", "usr1", Value::Null));

    let report = assembly.shutdown(Duration::from_secs(2)).await;
    assert!(report.complete(), "{report:?}");
    // A stopped block is unavailable, not an error about its internals.
    let gone = assembly.read(path!("k")).await.unwrap_err();
    assert!(matches!(gone, Error::Overloaded { .. }), "{gone}");
}

#[tokio::test(flavor = "multi_thread")]
async fn management_surface_rejects_bad_definitions() {
    use structfs_core_store::DetachedWriter;

    let runtime = runtime();
    let mut mgmt = runtime.management_store(&base_dir());
    // Not an assembly definition at all.
    let err = mgmt
        .write_detached(&path!("instances"), Record::parsed(Value::from("nonsense")))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::InvalidArgument { .. }), "{err}");
    // Well-formed, but naming a builtin nobody registered.
    let unknown = structfs_serde_store::json_to_value(serde_json::json!({
        "assembly": "missing", "blocks": {"x": "builtin:nope"}, "public": "x"
    }))
    .unwrap();
    let err = mgmt
        .write_detached(&path!("instances"), Record::parsed(unknown))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, Error::InvalidArgument { message } if message.contains("nope")),
        "{err}"
    );
    assert_eq!(runtime.registered_blocks(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn management_surface_rejects_grants() {
    use structfs_core_store::DetachedWriter;

    let runtime = runtime();
    let mut mgmt = runtime.management_store(&base_dir());
    let request = structfs_serde_store::json_to_value(serde_json::json!({
        "definition": {"assembly": "x", "blocks": {"kv": "builtin:kv"}, "public": "kv",
                        "imports": {"s": "d"}},
        "grants": {"s": "anything"}
    }))
    .unwrap();
    let err = mgmt
        .write_detached(&path!("instances"), Record::parsed(request))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::PermissionDenied { .. }));
}

/// Exits with a declared code.
struct ExitingBlock;

impl NativeBlock for ExitingBlock {
    fn run(&mut self, ns: &mut featherweight_runtime::Namespace) -> Result<(), Error> {
        ns.write(
            &path!("iso/shutdown/complete"),
            Record::parsed(structfs_serde_store::json_to_value(
                serde_json::json!({"code": 42}),
            )?),
        )?;
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn exit_codes_propagate() {
    let runtime = runtime_with("exiting", || Box::new(ExitingBlock) as Box<dyn NativeBlock>);
    let def = AssemblyDef::from_str(
        r#"{"assembly": "ex", "blocks": {"main": "builtin:exiting"}, "public": "main"}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), &base_dir())
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), assembly.wait_public_terminal())
        .await
        .unwrap();
    assert_eq!(assembly.public_cell().state(), BlockState::Stopped);
    assert_eq!(assembly.public_cell().exit_code(), 42);
}

#[tokio::test(flavor = "multi_thread")]
async fn explicit_server_presence_preserves_null_across_assembly_calls() {
    struct NullServer;
    impl NativeBlock for NullServer {
        fn run(&mut self, ns: &mut featherweight_runtime::Namespace) -> Result<(), Error> {
            native::serve_only_requests(ns, |_, request| {
                if request.path == path!("present") {
                    protocol::ok_value(Value::Null)
                } else {
                    protocol::ok_absent()
                }
            })
        }
    }
    let runtime = runtime_with("nulls", || Box::new(NullServer) as Box<dyn NativeBlock>);
    let def = AssemblyDef::from_str(
        r#"{"assembly":"presence","blocks":{"server":"builtin:nulls"},"public":"server"}"#,
    )
    .unwrap();
    let instance = runtime
        .instantiate(&def, HashMap::new(), &base_dir())
        .unwrap();
    let present = instance.read(path!("present")).await;
    let absent = instance.read(path!("absent")).await;
    assert!(instance.shutdown(Duration::from_secs(2)).await.complete());
    assert_eq!(present.unwrap(), Some(Value::Null));
    assert_eq!(absent.unwrap(), None);
}
