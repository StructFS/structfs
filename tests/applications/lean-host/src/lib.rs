//! Independent lean host: `featherweight-runtime` with `default-features =
//! false`, driven from plain synchronous code. It loads a core-wasm guest,
//! mounts one host store into the guest's namespace, steps the guest's
//! turns and takes a checkpoint, all through the management store's paths
//! (`ManagementStore::blocking`). No YAML, no host terminal, no async code:
//! the host builds the executor the runtime runs on and never enters it.

/// A turn-driven guest (spec 16) in the core binding (spec 11). Each turn
/// counts itself in the exported global `n` and writes the count (one
/// digit, as JSON) to `services/out/tick`; its first turn then stops it
/// (returns 3), every later one continues (returns 0). Its state is its
/// memory and exported mutable global, so it is checkpointable.
pub const GUEST: &str = r#"(module
  (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
  (import "structfs" "write" (func $write (param i32 i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (global $n (export "n") (mut i32) (i32.const 0))
  (data (i32.const 1024) "{\22turn\22:{\22unit\22:\22turns\22}}")
  (data (i32.const 1100) "services/out/tick")
  (func (export "block_alloc") (param i32) (result i32) (i32.const 4096))
  (func (export "manifest") (param $ret i32) (result i32)
    (i32.store (local.get $ret) (i32.const 1024))
    (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 25))
    (i32.const 0))
  (func (export "turn") (param i64) (result i32)
    (global.set $n (i32.add (global.get $n) (i32.const 1)))
    (i32.store8 (i32.const 1200) (i32.add (i32.const 48) (global.get $n)))
    (drop (call $write (i32.const 1100) (i32.const 17) (i32.const 1200) (i32.const 1)
      (i32.const 1300)))
    (select (i32.const 3) (i32.const 0) (i32.eq (global.get $n) (i32.const 1)))))"#;

#[cfg(test)]
mod tests {
    use super::GUEST;
    use featherweight_runtime::{host_store, BlockingManagement, Runtime, RuntimeConfig};
    use std::collections::{BTreeMap, HashMap};
    use std::time::{Duration, Instant};
    use structfs_core_store::{
        path, MemoryStore, Path, Reader, Record, Reference, Shared, Value, Writer,
    };

    fn at(text: &str) -> Path {
        Path::parse(text).unwrap()
    }

    fn read(mgmt: &mut BlockingManagement, text: &str) -> Value {
        let record = mgmt.read(&at(text)).unwrap().expect(text);
        record.as_value().unwrap().clone()
    }

    fn write(mgmt: &mut BlockingManagement, text: &str, value: Value) -> Path {
        mgmt.write(&at(text), Record::parsed(value)).unwrap()
    }

    fn map(entries: &[(&str, Value)]) -> Value {
        Value::Map(
            entries
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }

    /// The whole lean embedding, synchronously: spawn an assembly of one
    /// core-wasm Block wired to a host store, wait for its first turn,
    /// step two more, checkpoint it, and release it.
    #[test]
    fn a_lean_host_steps_and_checkpoints_a_block() {
        let executor = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let dir = std::env::temp_dir().join(format!("lean-host-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("guest.wasm"), wat::parse_str(GUEST).unwrap()).unwrap();

        // The host store the guest writes to, and the host reads back.
        let out = Shared::new(MemoryStore::new());
        let runtime = Runtime::new(RuntimeConfig::new(executor.handle().clone()));
        let mut mgmt = runtime
            .management_store(&dir)
            .with_imports(HashMap::from([(
                "out".to_string(),
                host_store(out.clone()),
            )]))
            .blocking();

        // A definition is a Value: JSON text would do as well, YAML would
        // need the `yaml` feature.
        let definition = map(&[
            ("assembly", Value::from("lean")),
            ("blocks", map(&[("guest", Value::from("guest.wasm"))])),
            ("public", Value::from("guest")),
            ("imports", map(&[("out", Value::from("where ticks go"))])),
            (
                "wiring",
                Value::Array(vec![Value::from("guest:/services/out -> $out")]),
            ),
        ]);
        let instance = write(&mut mgmt, "instances", definition);
        assert_eq!(instance, at("instances/outstanding/0"));

        // The Block, found by listing (name → Reference).
        let blocks = match read(&mut mgmt, &format!("{instance}/blocks")) {
            Value::Map(blocks) => blocks,
            other => panic!("blocks: {other:?}"),
        };
        assert_eq!(blocks.len(), 1, "{blocks:?}");
        let (_, link) = blocks.into_iter().next().unwrap();
        let block = Reference::from_value(&link).expect("a Reference").path;

        // Its first turn stops it (held in its stop hold).
        let turn = format!("{block}/turn");
        let deadline = Instant::now() + Duration::from_secs(20);
        while read(&mut mgmt, &turn).get(&path!("status")) != Some(&Value::from("stopped")) {
            assert!(Instant::now() < deadline, "the block never stopped");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            out.clone()
                .read(&path!("tick"))
                .unwrap()
                .unwrap()
                .as_value(),
            Some(&Value::Integer(1))
        );

        // Two steps: one turn each, answered once it ran.
        for expected in [2, 3] {
            write(
                &mut mgmt,
                &format!("{block}/step"),
                map(&[("budget", Value::Integer(1))]),
            );
            assert_eq!(
                out.clone()
                    .read(&path!("tick"))
                    .unwrap()
                    .unwrap()
                    .as_value(),
                Some(&Value::Integer(expected))
            );
        }
        let turns = read(&mut mgmt, &turn);
        assert_eq!(turns.get(&path!("turns")), Some(&Value::Unsigned(3)));

        // A checkpoint: the Block's memory as pages, its global with it.
        let checkpoint = write(
            &mut mgmt,
            &format!("{instance}/checkpoints"),
            Value::Map(BTreeMap::new()),
        );
        let value = read(&mut mgmt, &checkpoint.to_string());
        let entries = match value.get(&path!("blocks")) {
            Some(Value::Map(entries)) => entries.clone(),
            other => panic!("no blocks: {other:?}"),
        };
        assert_eq!(entries.len(), 1);
        let entry = entries.into_values().next().unwrap();
        assert!(entry.get(&path!("memory/pages")).is_some(), "{entry:?}");
        let pages = match read(&mut mgmt, "pages") {
            Value::Map(pages) => pages,
            other => panic!("pages: {other:?}"),
        };
        assert!(!pages.is_empty());

        // Release the instance, then the runtime and its executor.
        write(&mut mgmt, &instance.to_string(), Value::Null);
        drop((mgmt, runtime));
        executor.shutdown_timeout(Duration::from_secs(5));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
