//! Nested assemblies that declare imports, bound by their parent's wiring
//! (spec 02, "Binding a Nested Assembly's Imports"): `block:/import ->
//! target` on a nesting block hands the child's import to a sibling block
//! or to one of the parent's own imports.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use featherweight_runtime::{
    native, protocol, register_builtins, AssemblyDef, BlockState, NativeBlock, Runtime,
    RuntimeConfig,
};
use structfs_core_store::{path, Error, MemoryStore, Path, Reader, Record, Shared, Value, Writer};

/// Forwards every request into its namespace: `local/...` to
/// `services/kv/...`, `remote/...` to `services/peer/local/...` (the same
/// gateway on the other side of the `peer` wire), anything else to
/// `services/kv/...`.
struct Gateway;

impl NativeBlock for Gateway {
    fn run(&mut self, ns: &mut featherweight_runtime::Namespace) -> Result<(), Error> {
        native::serve_only_requests(ns, |ns, request| {
            let path = &request.path;
            let rest = || path.slice(1, path.len());
            let target = match path.iter().next() {
                Some("local") => path!("services/kv").join(&rest()),
                Some("remote") => path!("services/peer/local").join(&rest()),
                _ => path!("services/kv").join(path),
            };
            match request.op.as_str() {
                "read" => match ns.read(&target) {
                    Ok(Some(record)) => {
                        protocol::ok_value(record.as_value().cloned().unwrap_or(Value::Null))
                    }
                    Ok(None) => protocol::ok_absent(),
                    Err(e) => protocol::error_to_response(&e),
                },
                "write" => match ns.write(&target, Record::parsed(request.data.clone())) {
                    Ok(_) => protocol::ok_path(path),
                    Err(e) => protocol::error_to_response(&e),
                },
                _ => protocol::error_to_response(&Error::store("gateway", "serve", "unknown op")),
            }
        })
    }
}

fn runtime() -> Runtime {
    let mut config = RuntimeConfig::new(tokio::runtime::Handle::current());
    register_builtins(&mut config);
    config.register_builtin(
        "gateway",
        Arc::new(|| Box::new(Gateway) as Box<dyn NativeBlock>),
    );
    Runtime::new(config)
}

/// A child whose public gateway forwards to its declared `kv` import.
const PROXY_CHILD: &str = r#"{"assembly": "proxy_child",
    "blocks": {"gw": "builtin:gateway"}, "public": "gw",
    "imports": {"kv": "where the gateway keeps its data"},
    "wiring": ["gw:/services/kv -> $kv"]}"#;

/// A child with its own kv behind a gateway, and a `peer` import the
/// gateway reaches through `remote/...`.
const PEER_CHILD: &str = r#"{"assembly": "peer_child",
    "blocks": {"gw": "builtin:gateway", "kv": "builtin:kv"}, "public": "gw",
    "imports": {"peer": "another peer_child"},
    "wiring": ["gw:/services/kv -> kv", "gw:/services/peer -> $peer"]}"#;

/// A plain nested kv.
const KV_CHILD: &str =
    r#"{"assembly": "kv_child", "blocks": {"kv": "builtin:kv"}, "public": "kv"}"#;

fn dir_with(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, source) in files {
        std::fs::write(dir.path().join(name), source).unwrap();
    }
    dir
}

fn def(source: &str) -> AssemblyDef {
    AssemblyDef::from_str(source).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_nested_import_binds_to_the_parents_import() {
    let dir = dir_with(&[("proxy.json", PROXY_CHILD)]);
    let runtime = runtime();
    let parent = def(r#"{"assembly": "parent", "blocks": {"front": "proxy.json"},
        "public": "front", "imports": {"data": "the host's store"},
        "wiring": ["front:/kv -> $data"]}"#);
    let host = Shared::new(MemoryStore::new());
    let imports = HashMap::from([(
        "data".to_string(),
        featherweight_runtime::host_store(host.clone()),
    )]);
    let assembly = runtime.instantiate(&parent, imports, dir.path()).unwrap();

    // The child's block writes through its import into the host's store…
    assembly
        .write(path!("users/alice"), Value::from("Alice"))
        .await
        .unwrap();
    let mut observed = host.clone();
    assert_eq!(
        observed
            .read(&path!("users/alice"))
            .unwrap()
            .and_then(|r| r.as_value().cloned()),
        Some(Value::from("Alice"))
    );
    // …and reads what the host put there.
    observed
        .write(&path!("users/bob"), Record::parsed(Value::from("Bob")))
        .unwrap();
    assert_eq!(
        assembly.read(path!("users/bob")).await.unwrap(),
        Some(Value::from("Bob"))
    );
    assert!(assembly.shutdown(Duration::from_secs(2)).await.complete());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_nested_import_binds_to_a_sibling_block_started_lazily() {
    let dir = dir_with(&[("proxy.json", PROXY_CHILD)]);
    let runtime = runtime();
    let parent = def(r#"{"assembly": "parent",
        "blocks": {"front": "proxy.json", "store": "builtin:kv"},
        "public": "front", "wiring": ["front:/kv -> store"]}"#);
    let assembly = runtime
        .instantiate(&parent, HashMap::new(), dir.path())
        .unwrap();
    assert_eq!(assembly.cell("store").unwrap().state(), BlockState::Created);

    assembly
        .write(path!("greeting"), Value::from("hello"))
        .await
        .unwrap();
    assert_eq!(assembly.cell("store").unwrap().state(), BlockState::Running);
    // The child saw paths relative to the sibling's root.
    assert_eq!(
        assembly
            .read_block("store", path!("greeting"))
            .await
            .unwrap(),
        Some(Value::from("hello"))
    );
    assert_eq!(
        assembly.read(path!("greeting")).await.unwrap(),
        Some(Value::from("hello"))
    );
    assert!(assembly.shutdown(Duration::from_secs(2)).await.complete());
    assert_eq!(runtime.registered_blocks(), 0);
}

/// A nested import may name another nested assembly, whichever of the two
/// is declared (here: sorted) first.
#[tokio::test(flavor = "multi_thread")]
async fn a_nested_import_binds_to_a_nested_sibling_in_either_order() {
    let dir = dir_with(&[("proxy.json", PROXY_CHILD), ("kv.json", KV_CHILD)]);
    for (front, back) in [("a_front", "z_back"), ("z_front", "a_back")] {
        let runtime = runtime();
        let parent = def(&format!(
            r#"{{"assembly": "parent",
                "blocks": {{"{front}": "proxy.json", "{back}": "kv.json"}},
                "public": "{front}", "wiring": ["{front}:/kv -> {back}"]}}"#
        ));
        let assembly = runtime
            .instantiate(&parent, HashMap::new(), dir.path())
            .unwrap();
        assembly
            .write(path!("k"), Value::from(front))
            .await
            .unwrap();
        assert_eq!(
            assembly.read_block(back, path!("k")).await.unwrap(),
            Some(Value::from(front))
        );
        assert!(assembly.shutdown(Duration::from_secs(2)).await.complete());
        assert_eq!(runtime.registered_blocks(), 0);
    }
}

/// Two nested assemblies whose imports name each other: a wiring cycle,
/// which spec 02 allows.
#[tokio::test(flavor = "multi_thread")]
async fn two_nested_siblings_may_import_each_other() {
    let dir = dir_with(&[("peer.json", PEER_CHILD)]);
    let runtime = runtime();
    let parent = def(r#"{"assembly": "parent",
        "blocks": {"a": "peer.json", "b": "peer.json"}, "public": "a",
        "wiring": ["a:/peer -> b", "b:/peer -> a"]}"#);
    let assembly = runtime
        .instantiate(&parent, HashMap::new(), dir.path())
        .unwrap();

    // a forwards to b's own kv…
    assembly
        .write(path!("remote/x"), Value::from(1i64))
        .await
        .unwrap();
    assert_eq!(
        assembly.read_block("b", path!("local/x")).await.unwrap(),
        Some(Value::Integer(1))
    );
    // …and b forwards back to a's.
    assembly
        .write_block("b", path!("remote/y"), Value::from(2i64))
        .await
        .unwrap();
    assert_eq!(
        assembly.read(path!("local/y")).await.unwrap(),
        Some(Value::Integer(2))
    );
    assert!(assembly.shutdown(Duration::from_secs(2)).await.complete());
    assert_eq!(runtime.registered_blocks(), 0);
}

/// A grandchild's import is passed through its parent (`-> $kv` at each
/// level) to the top assembly's kv.
#[tokio::test(flavor = "multi_thread")]
async fn imports_pass_through_two_levels_of_nesting() {
    let dir = dir_with(&[
        ("proxy.json", PROXY_CHILD),
        (
            "middle.json",
            r#"{"assembly": "middle", "blocks": {"inner": "proxy.json"},
                "public": "inner", "imports": {"kv": "passed to inner"},
                "wiring": ["inner:/kv -> $kv"]}"#,
        ),
    ]);
    let runtime = runtime();
    let top = def(r#"{"assembly": "top",
        "blocks": {"mid": "middle.json", "store": "builtin:kv"},
        "public": "mid", "wiring": ["mid:/kv -> store"]}"#);
    let assembly = runtime
        .instantiate(&top, HashMap::new(), dir.path())
        .unwrap();
    assembly
        .write(path!("deep"), Value::from(true))
        .await
        .unwrap();
    assert_eq!(
        assembly.read_block("store", path!("deep")).await.unwrap(),
        Some(Value::Bool(true))
    );
    assert!(assembly.shutdown(Duration::from_secs(2)).await.complete());
    assert_eq!(runtime.registered_blocks(), 0);
}

/// Misbound imports fail the instantiation, naming the block, and leave
/// nothing registered (an earlier nested sibling, `a_ok`, was prepared).
#[tokio::test(flavor = "multi_thread")]
async fn misbound_nested_imports_are_refused_and_roll_back() {
    let dir = dir_with(&[("proxy.json", PROXY_CHILD), ("kv.json", KV_CHILD)]);
    for (wiring, diagnostic) in [
        // Unbound.
        (r#"[]"#, "requires import '$kv'"),
        // A wire naming an import the child does not declare.
        (
            r#"["front:/kv -> store", "front:/nope -> store"]"#,
            "wire 'front:/nope'",
        ),
        // More than one component.
        (r#"["front:/kv/sub -> store"]"#, "wire 'front:/kv/sub'"),
        // Any wire on a nested assembly that declares no imports.
        (
            r#"["front:/kv -> store", "a_ok:/kv -> store"]"#,
            "declared: none",
        ),
    ] {
        let runtime = runtime();
        let parent = def(&format!(
            r#"{{"assembly": "parent",
                "blocks": {{"a_ok": "kv.json", "front": "proxy.json", "store": "builtin:kv"}},
                "public": "store", "wiring": {wiring}}}"#
        ));
        let error = runtime
            .instantiate(&parent, HashMap::new(), dir.path())
            .unwrap_err()
            .to_string();
        assert!(error.contains(diagnostic), "{error}");
        assert!(error.contains("block '"), "{error}");
        assert_eq!(runtime.registered_blocks(), 0, "{error}");
    }
}

/// Instantiate a parent whose nested block `front` (a plain kv child, after
/// a nested sibling `a_ok`) is written as `front` with `extra` top-level
/// fields; assert the refusal names `field`, the parent and the block, and
/// that nothing stays registered.
fn assert_nested_field_refused(front: &str, extra: &str, field: &str) {
    let dir = dir_with(&[("kv.json", KV_CHILD)]);
    let runtime = runtime();
    let parent = def(&format!(
        r#"{{"assembly": "parent",
            "blocks": {{"a_ok": "kv.json", "front": {front}, "store": "builtin:kv"}},
            "public": "store"{extra}}}"#
    ));
    let error = runtime
        .instantiate(&parent, HashMap::new(), dir.path())
        .unwrap_err()
        .to_string();
    for needle in [
        format!("cannot take '{field}'"),
        "block 'front' of assembly 'parent'".to_string(),
        "own definition configures its blocks".to_string(),
    ] {
        assert!(error.contains(&needle), "{error}");
    }
    assert_eq!(runtime.registered_blocks(), 0, "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_nested_block_refuses_config() {
    assert_nested_field_refused(
        r#""kv.json""#,
        r#", "config": {"front": {"k": 1}}"#,
        "config",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_nested_block_refuses_env() {
    assert_nested_field_refused(
        r#"{"artifact": "kv.json", "env": {"HOME": "/x"}}"#,
        "",
        "env",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_nested_block_refuses_args() {
    assert_nested_field_refused(r#"{"artifact": "kv.json", "args": ["a"]}"#, "", "args");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_nested_block_refuses_stdio() {
    assert_nested_field_refused(r#"{"artifact": "kv.json", "stdio": "host"}"#, "", "stdio");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_nested_block_refuses_spawn() {
    assert_nested_field_refused(r#"{"artifact": "kv.json", "spawn": true}"#, "", "spawn");
}

/// Fields written at their defaults are indistinguishable from absence,
/// and accepted.
#[tokio::test(flavor = "multi_thread")]
async fn a_nested_block_accepts_default_fields() {
    let dir = dir_with(&[("kv.json", KV_CHILD)]);
    let runtime = runtime();
    let parent = def(r#"{"assembly": "parent",
        "blocks": {"front": {"artifact": "kv.json", "env": {}, "args": [],
                             "stdio": "null", "spawn": false}},
        "public": "front"}"#);
    let assembly = runtime
        .instantiate(&parent, HashMap::new(), dir.path())
        .unwrap();
    assert!(assembly.shutdown(Duration::from_secs(2)).await.complete());
}

/// A failure after the bound tree registered (the parent's public block
/// cannot start, after the nested publics started) rolls the whole tree
/// back, bindings included, and joins the started tasks cleanly.
#[tokio::test(flavor = "multi_thread")]
async fn a_failure_after_binding_rolls_back_the_whole_tree() {
    let dir = dir_with(&[("peer.json", PEER_CHILD)]);
    let provider: Arc<featherweight_runtime::transcript::TranscriptProvider> =
        Arc::new(|key: &str| {
            if key == "parent/z" {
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
    let mut config = RuntimeConfig::new(tokio::runtime::Handle::current()).with_transcripts(
        featherweight_runtime::transcript::TranscriptMode::Record(provider),
    );
    register_builtins(&mut config);
    config.register_builtin(
        "gateway",
        Arc::new(|| Box::new(Gateway) as Box<dyn NativeBlock>),
    );
    let runtime = Runtime::new(config);
    let parent = def(r#"{"assembly": "parent",
        "blocks": {"a": "peer.json", "b": "peer.json", "z": "builtin:kv"}, "public": "z",
        "wiring": ["a:/peer -> b", "b:/peer -> a"]}"#);
    let error = runtime
        .instantiate(&parent, HashMap::new(), dir.path())
        .unwrap_err();
    assert!(error.to_string().contains("transcript store"), "{error}");
    assert_eq!(runtime.registered_blocks(), 0);
    let reports = runtime
        .cleanup_supervisor()
        .join(Duration::from_secs(5))
        .await;
    assert!(
        reports
            .iter()
            .all(|report| report.is_quiescent() && report.failures == 0),
        "{reports:?}"
    );
}

/// Writes through a nested import land in the target, never in a path
/// outside the slice the wire names.
#[tokio::test(flavor = "multi_thread")]
async fn nested_import_results_come_back_relative() {
    let dir = dir_with(&[("proxy.json", PROXY_CHILD)]);
    let runtime = runtime();
    let parent = def(r#"{"assembly": "parent",
        "blocks": {"front": "proxy.json", "store": "builtin:kv"},
        "public": "front", "wiring": ["front:/kv -> store"]}"#);
    let assembly = runtime
        .instantiate(&parent, HashMap::new(), dir.path())
        .unwrap();
    let written: Path = assembly
        .write(path!("a/b"), Value::from(1i64))
        .await
        .unwrap();
    assert_eq!(written, path!("a/b"));
    assert_eq!(
        assembly
            .read_block("store", path!("services"))
            .await
            .unwrap(),
        None
    );
    assert!(assembly.shutdown(Duration::from_secs(2)).await.complete());
}
