use super::*;
use structfs_core_store::{path, MemoryStore, Shared, SyncToAsync, Value};
use structfs_serde_store::JsonCodec;

/// A complete spec 11 guest, hand-written in wat (~40 lines): a bump
/// allocator, a static manifest, and a run() that reads `input`,
/// verifies `missing` is absent, and echoes the data to `output`.
/// This is the "an SDK is an afternoon" claim, demonstrated in the
/// least ergonomic language available.
const ECHO_GUEST: &str = r#"
    (module
      (import "structfs" "read"
        (func $read (param i32 i32 i32) (result i32)))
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
      (data (i32.const 1040) "input")
      (data (i32.const 1056) "missing")
      (data (i32.const 1072) "output")
      (data (i32.const 1088)
        "{\"name\":\"wat-echo\",\"serialization\":\"application/json\"}")
      (func (export "manifest") (param $ret i32) (result i32)
        (i32.store (local.get $ret) (i32.const 1088))
        (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 54))
        (i32.const 0))
      (func (export "run") (result i32)
        (local $st i32)
        ;; read "input" -> ret record at 1024
        (local.set $st
          (call $read (i32.const 1040) (i32.const 5) (i32.const 1024)))
        (if (i32.ne (local.get $st) (i32.const 0))
          (then (return (i32.const 1))))
        ;; read "missing" -> must be status 1 (absent)
        (local.set $st
          (call $read (i32.const 1056) (i32.const 7) (i32.const 1032)))
        (if (i32.ne (local.get $st) (i32.const 1))
          (then (return (i32.const 2))))
        ;; write the input bytes to "output"
        (local.set $st
          (call $write (i32.const 1072) (i32.const 6)
            (i32.load (i32.const 1024)) (i32.load (i32.const 1028))
            (i32.const 1032)))
        (if (i32.ne (local.get $st) (i32.const 0))
          (then (return (i32.const 3))))
        (i32.const 0)))
"#;

/// A guest that reads `secret` and returns the status it saw as its
/// exit code (negated, so it is a positive integer).
const STATUS_GUEST: &str = r#"
    (module
      (import "structfs" "read"
        (func $read (param i32 i32 i32) (result i32)))
      (memory (export "memory") 1)
      (global $bump (mut i32) (i32.const 4096))
      (func (export "block_alloc") (param $len i32) (result i32)
        (local $ptr i32)
        (local.set $ptr (global.get $bump))
        (global.set $bump (i32.and (i32.add (i32.add (global.get $bump) (local.get $len))
                                            (i32.const 7)) (i32.const -8)))
        (local.get $ptr))
      (data (i32.const 1040) "secret")
      (data (i32.const 1088) "{\"serialization\":\"application/json\"}")
      (func (export "manifest") (param $ret i32) (result i32)
        (i32.store (local.get $ret) (i32.const 1088))
        (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 36))
        (i32.const 0))
      (func (export "run") (result i32)
        (i32.sub (i32.const 0)
          (call $read (i32.const 1040) (i32.const 6) (i32.const 1024)))))
"#;

/// The byte-payload imports (spec 11, *Byte payloads*): copies `input`'s
/// bytes to `output`, checks `missing` is absent, copies `number` (not a
/// byte string: status 2, in the declared serialization) to `echo`, and
/// writes and reads back an empty `empty`. Its exit code is the failed
/// step's number.
const BYTES_GUEST: &str = r#"
    (module
      (import "structfs" "read_bytes"
        (func $read (param i32 i32 i32) (result i32)))
      (import "structfs" "write_bytes"
        (func $write (param i32 i32 i32 i32 i32) (result i32)))
      (memory (export "memory") 1)
      (global $bump (mut i32) (i32.const 4096))
      (func (export "block_alloc") (param $len i32) (result i32)
        (local $ptr i32)
        (local.set $ptr (global.get $bump))
        (global.set $bump (i32.and (i32.add (i32.add (global.get $bump) (local.get $len))
                                            (i32.const 7)) (i32.const -8)))
        (local.get $ptr))
      (data (i32.const 1040) "input")
      (data (i32.const 1056) "missing")
      (data (i32.const 1072) "output")
      (data (i32.const 1080) "number")
      (data (i32.const 1096) "echo")
      (data (i32.const 1104) "empty")
      (data (i32.const 1120) "{\"serialization\":\"application/json\"}")
      (func (export "manifest") (param $ret i32) (result i32)
        (i32.store (local.get $ret) (i32.const 1120))
        (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 36))
        (i32.const 0))
      (func (export "run") (result i32)
        (if (i32.ne (call $read (i32.const 1040) (i32.const 5) (i32.const 1024)) (i32.const 0))
          (then (return (i32.const 1))))
        (if (i32.ne (call $write (i32.const 1072) (i32.const 6)
                      (i32.load (i32.const 1024)) (i32.load (i32.const 1028)) (i32.const 1032))
                    (i32.const 0))
          (then (return (i32.const 2))))
        (if (i32.ne (call $read (i32.const 1056) (i32.const 7) (i32.const 1024)) (i32.const 1))
          (then (return (i32.const 3))))
        (if (i32.ne (call $read (i32.const 1080) (i32.const 6) (i32.const 1024)) (i32.const 2))
          (then (return (i32.const 4))))
        (if (i32.ne (call $write (i32.const 1096) (i32.const 4)
                      (i32.load (i32.const 1024)) (i32.load (i32.const 1028)) (i32.const 1032))
                    (i32.const 0))
          (then (return (i32.const 5))))
        (if (i32.ne (call $write (i32.const 1104) (i32.const 5) (i32.const 0) (i32.const 0)
                      (i32.const 1032))
                    (i32.const 0))
          (then (return (i32.const 6))))
        (if (i32.ne (call $read (i32.const 1104) (i32.const 5) (i32.const 1024)) (i32.const 0))
          (then (return (i32.const 7))))
        (if (i32.ne (i32.load (i32.const 1028)) (i32.const 0))
          (then (return (i32.const 8))))
        (i32.const 0)))
"#;

/// Spins forever: the metering test subject.
const SPIN_GUEST: &str = r#"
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

/// Fails every operation with one fixed error.
struct FailStore(fn() -> StoreError);

impl Reader for FailStore {
    fn read(&mut self, _: &Path) -> std::result::Result<Option<Record>, StoreError> {
        Err((self.0)())
    }
}

impl Writer for FailStore {
    fn write(&mut self, _: &Path, _: Record) -> std::result::Result<Path, StoreError> {
        Err((self.0)())
    }
}

async fn prepared(guest: &str) -> Arc<CoreWasmBlock> {
    Arc::new(
        CoreWasmEngine::new(1)
            .unwrap()
            .prepare(guest.as_bytes().to_vec())
            .await
            .unwrap(),
    )
}

fn run<S, C>(
    host: S,
    codec: C,
    format: Format,
    policy: ExecutionPolicy,
    cancel: CancelToken,
) -> HostRun<S, C> {
    HostRun {
        host,
        codec,
        format,
        policy,
        cancel,
        meter: ExecutionMeter::default(),
        stamp: None,
        quantum: None,
    }
}

async fn run_sync<S: Reader + Writer + Send + 'static>(
    block: &Arc<CoreWasmBlock>,
    host: S,
    policy: ExecutionPolicy,
    cancel: CancelToken,
) -> ExecutionOutcome<S> {
    block
        .run_host_sync(run(host, JsonCodec, Format::JSON, policy, cancel))
        .await
        .expect("host recovered")
}

#[tokio::test]
async fn manifest_crosses_the_boundary() {
    let block = prepared(ECHO_GUEST).await;
    let json: serde_json::Value = serde_json::from_slice(block.manifest()).unwrap();
    assert_eq!(json["name"], "wat-echo");
    assert_eq!(json["serialization"], "application/json");
}

#[tokio::test]
async fn every_transport_crosses_the_boundary_on_both_linkers() {
    use structfs_serde_store::MultiCodec;

    // The echo guest moves the payload bytes verbatim, so a
    // round trip proves host encode -> guest -> host decode for
    // each transport. The binary transports carry Value::Bytes
    // faithfully — the JSON tier cannot.
    let block = prepared(ECHO_GUEST).await;
    let cases = [
        (Format::JSON, Value::from("hello over json")),
        (Format::CBOR, Value::Bytes(vec![0, 159, 146, 150])),
        (Format::FLEXBUFFERS, Value::Bytes(vec![255, 0, 7])),
        (
            Format::VALUE_JSON,
            Value::Array(vec![
                Value::Unsigned(u64::MAX),
                Value::Bytes(vec![0, 255]),
                Value::Null,
                Value::Float(-0.0),
                Value::Float(f64::NAN),
            ]),
        ),
    ];
    for (format, value) in cases {
        for asynchronous in [false, true] {
            let mut store = Shared::new(MemoryStore::new());
            store
                .write(&path!("input"), Record::parsed(value.clone()))
                .unwrap();
            let host = run(
                store.clone(),
                MultiCodec::standard(),
                format.clone(),
                ExecutionPolicy::default(),
                CancelToken::new(),
            );
            let code = if asynchronous {
                let host = HostRun {
                    host: SyncToAsync::new(host.host),
                    codec: host.codec,
                    format: host.format,
                    policy: host.policy,
                    cancel: host.cancel,
                    meter: host.meter,
                    stamp: None,
                    quantum: None,
                };
                block.run_host_async(host).await.result
            } else {
                block.run_host_sync(host).await.unwrap().result
            };
            assert_eq!(code.unwrap(), 0, "guest failed under {format}");
            let output = store.read(&path!("output")).unwrap().unwrap();
            assert!(
                output.as_value().unwrap().semantic_eq(&value),
                "mangled by {format}"
            );
        }
    }
}

/// `read_bytes` and `write_bytes` carry byte strings with no codec in any
/// declared serialization, on both linkers: bytes as they are (empty
/// included), absent as absent, and a value that is not a byte string as
/// status 2 with the value in the declared serialization.
#[tokio::test]
async fn byte_payloads_cross_without_a_codec_on_both_linkers() {
    use structfs_serde_store::{Codec, MultiCodec};

    let block = prepared(BYTES_GUEST).await;
    for format in [Format::JSON, Format::CBOR, Format::VALUE_JSON] {
        for asynchronous in [false, true] {
            let mut store = Shared::new(MemoryStore::new());
            store
                .write(
                    &path!("input"),
                    Record::parsed(Value::Bytes(vec![0, 255, 10])),
                )
                .unwrap();
            store
                .write(&path!("number"), Record::parsed(Value::Integer(30)))
                .unwrap();
            let host = run(
                store.clone(),
                MultiCodec::standard(),
                format.clone(),
                ExecutionPolicy::default(),
                CancelToken::new(),
            );
            let code = if asynchronous {
                let host = HostRun {
                    host: SyncToAsync::new(host.host),
                    codec: host.codec,
                    format: host.format,
                    policy: host.policy,
                    cancel: host.cancel,
                    meter: host.meter,
                    stamp: None,
                    quantum: None,
                };
                block.run_host_async(host).await.result
            } else {
                block.run_host_sync(host).await.unwrap().result
            };
            assert_eq!(code.unwrap(), 0, "the guest failed a step under {format}");
            let read = |store: &mut Shared<MemoryStore>, at: Path| {
                store.read(&at).unwrap().unwrap().as_value().cloned()
            };
            assert_eq!(
                read(&mut store, path!("output")),
                Some(Value::Bytes(vec![0, 255, 10]))
            );
            let encoded = MultiCodec::standard()
                .encode(&Value::Integer(30), &format)
                .unwrap();
            assert_eq!(
                read(&mut store, path!("echo")),
                Some(Value::Bytes(encoded.to_vec())),
                "{format}"
            );
            assert_eq!(read(&mut store, path!("empty")), Some(Value::Bytes(vec![])));
        }
    }
}

/// Every typed error crosses the boundary as its spec 11 status.
#[tokio::test]
async fn typed_errors_cross_as_status_codes() {
    let block = prepared(STATUS_GUEST).await;
    let cases: [(fn() -> StoreError, i32); 9] = [
        (|| StoreError::not_found(path!("x")), status::NOT_FOUND),
        (
            || StoreError::permission_denied("unwired"),
            status::PERMISSION_DENIED,
        ),
        (|| StoreError::conflict("stale"), status::CONFLICT),
        (|| StoreError::overloaded("busy"), status::OVERLOADED),
        (
            || StoreError::deadline_exceeded("late"),
            status::DEADLINE_EXCEEDED,
        ),
        (|| StoreError::cancelled("stop"), status::CANCELLED),
        (|| StoreError::resource_limit("big"), status::RESOURCE_LIMIT),
        (|| StoreError::store("x", "y", "z"), status::OTHER),
        (
            || StoreError::invalid_argument("bad"),
            status::INVALID_ARGUMENT,
        ),
    ];
    for (error, expected) in cases {
        let outcome = run_sync(
            &block,
            FailStore(error),
            ExecutionPolicy::default(),
            CancelToken::new(),
        )
        .await;
        assert_eq!(outcome.result.unwrap(), -expected, "{}", error());
    }
}

#[tokio::test]
async fn fuel_cap_stops_a_spinning_guest() {
    let block = prepared(SPIN_GUEST).await;
    let outcome = run_sync(
        &block,
        NoOpStore,
        ExecutionPolicy::default().with_fuel(1_000_000),
        CancelToken::new(),
    )
    .await;
    let err = outcome.result.unwrap_err();
    assert!(err.to_string().contains("fuel"), "{err}");
    assert!(outcome.usage.wasm_fuel_consumed.unwrap() >= 1_000_000);
}

#[tokio::test(flavor = "multi_thread")]
async fn cancellation_interrupts_a_spinning_guest_through_the_engine_ticker() {
    let engine = CoreWasmEngine::with_epoch_interval(
        1,
        4,
        64 * 1024 * 1024,
        std::time::Duration::from_millis(2),
    )
    .unwrap();
    let block = Arc::new(
        engine
            .prepare(SPIN_GUEST.as_bytes().to_vec())
            .await
            .unwrap(),
    );
    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        trigger.cancel();
    });
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        run_sync(&block, NoOpStore, ExecutionPolicy::default(), cancel),
    )
    .await
    .expect("the ticker interrupted the guest");
    let err = outcome.result.unwrap_err();
    assert!(err.to_string().contains("cancelled"), "{err}");
}

#[test]
fn no_op_store_read_returns_none() {
    let mut store = NoOpStore;
    assert!(store.read(&path!("some/path")).unwrap().is_none());
}

#[test]
fn no_op_store_write_echoes_path() {
    let mut store = NoOpStore;
    let record = Record::raw(bytes::Bytes::from_static(b"data"), Format::OCTET_STREAM);
    assert_eq!(
        store.write(&path!("some/path"), record).unwrap(),
        path!("some/path")
    );
}

#[tokio::test]
async fn malformed_import_ranges_trap_on_both_execution_paths() {
    for (ptr, len) in [(0, -1), (-1, 1), (65535, 2)] {
        let guest = format!(
            r#"(module
            (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 512) "{{}}")
            (func (export "block_alloc") (param i32) (result i32) i32.const 1024)
            (func (export "manifest") (param $ret i32) (result i32)
                local.get $ret i32.const 512 i32.store
                local.get $ret i32.const 4 i32.add i32.const 2 i32.store i32.const 0)
            (func (export "run") (result i32)
                (call $read (i32.const {ptr}) (i32.const {len}) (i32.const 0))))"#
        );
        let block = prepared(&guest).await;
        let sync = run_sync(
            &block,
            NoOpStore,
            ExecutionPolicy::default(),
            CancelToken::new(),
        )
        .await
        .result
        .unwrap_err();
        let asynchronous = block
            .run_host_async(run(
                SyncToAsync::new(NoOpStore),
                JsonCodec,
                Format::JSON,
                ExecutionPolicy::default(),
                CancelToken::new(),
            ))
            .await
            .result
            .unwrap_err();
        for err in [sync, asynchronous] {
            assert!(
                err.to_string().contains("guest transfer")
                    || err.to_string().contains("out of bounds"),
                "{err}"
            );
        }
    }
}

#[tokio::test]
async fn malformed_manifest_range_is_rejected_before_allocation() {
    let guest = ECHO_GUEST.replace("(i32.const 54)", "(i32.const -1)");
    let err = CoreWasmEngine::new(1)
        .unwrap()
        .prepare(guest.into_bytes())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("guest transfer"), "{err}");
}

#[test]
fn async_echo_runs_with_one_blocking_worker() {
    // A guest occupying the sole blocking worker would deadlock when
    // SyncToAsync dispatches the guest's provider operation to that pool.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut store = Shared::new(MemoryStore::new());
        let value = Value::from("fresh async guest");
        store
            .write(&path!("input"), Record::parsed(value.clone()))
            .unwrap();
        let block = prepared(ECHO_GUEST).await;
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            block.run_host_async(run(
                SyncToAsync::new(store.clone()),
                JsonCodec,
                Format::JSON,
                ExecutionPolicy::default(),
                CancelToken::new(),
            )),
        )
        .await
        .expect("guest held the blocking worker");
        assert_eq!(outcome.result.unwrap(), 0);
        assert_eq!(
            store.read(&path!("output")).unwrap().unwrap().as_value(),
            Some(&value)
        );
    });
}

#[tokio::test]
async fn async_spin_yields_to_cancellation_on_current_thread() {
    let block = prepared(SPIN_GUEST).await;
    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    let timer = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        trigger.cancel();
    });
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        block.run_host_async(run(
            SyncToAsync::new(NoOpStore),
            JsonCodec,
            Format::JSON,
            ExecutionPolicy::default(),
            cancel,
        )),
    )
    .await
    .expect("guest starved the executor");
    timer.await.unwrap();
    let err = outcome.result.unwrap_err();
    assert!(
        err.to_string().contains("interrupted") || err.to_string().contains("cancelled"),
        "{err}"
    );
}

#[tokio::test]
async fn prepared_memory_limits_cover_instantiation_and_growth() {
    let engine = CoreWasmEngine::with_limits(1, 1, 65536).unwrap();
    let too_large = SPIN_GUEST.replace(
        "(memory (export \"memory\") 1)",
        "(memory (export \"memory\") 2)",
    );
    assert!(engine.prepare(too_large.into_bytes()).await.is_err());
    let guest = SPIN_GUEST.replace(
        "(loop $spin (br $spin))",
        r#"
        (if (i32.ne (memory.grow (i32.const 1)) (i32.const -1))
            (then unreachable))"#,
    );
    let prepared = Arc::new(engine.prepare(guest.into_bytes()).await.unwrap());
    let outcome = prepared
        .run_host_async(run(
            NoOpStore,
            JsonCodec,
            Format::JSON,
            ExecutionPolicy::default(),
            CancelToken::new(),
        ))
        .await;
    assert!(outcome.result.is_err());
    let policy = ExecutionPolicy::default().with_memory_bytes(2 * 65536);
    let refused = prepared
        .run_host_async(run(
            NoOpStore,
            JsonCodec,
            Format::JSON,
            policy,
            CancelToken::new(),
        ))
        .await;
    assert!(matches!(refused.result, Err(RuntimeError::Policy(_))));
}

/// A guest whose initial memory is 81 MiB (1296 pages, zaqaru's size),
/// with `manifest` as its manifest; its `run` exits 0.
fn large_guest(manifest: &str) -> Vec<u8> {
    let escaped = manifest.replace('"', "\\\"");
    format!(
        r#"(module
          (memory (export "memory") 1296)
          (func (export "block_alloc") (param i32) (result i32) (i32.const 4096))
          (data (i32.const 1088) "{escaped}")
          (func (export "manifest") (param $ret i32) (result i32)
            (i32.store (local.get $ret) (i32.const 1088))
            (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const {len}))
            (i32.const 0))
          (func (export "run") (result i32) (i32.const 0)))"#,
        len = manifest.len()
    )
    .into_bytes()
}

const DECLARES_128_MIB: &str = r#"{"serialization":"application/json","memory":{"max":134217728}}"#;

fn resource_limit(error: &RuntimeError) -> bool {
    matches!(error, RuntimeError::Store(e) if crate::ErrorKind::of(e) == crate::ErrorKind::ResourceLimit)
}

/// A block whose initial memory is above the 64 MiB default starts when
/// its manifest declares the need, under the default ceiling; the same
/// module undeclared gets 64 MiB and cannot instantiate.
#[tokio::test]
async fn a_declared_need_above_64_mib_starts() {
    let engine = CoreWasmEngine::new(1).unwrap();
    let block = Arc::new(engine.prepare(large_guest(DECLARES_128_MIB)).await.unwrap());
    assert_eq!(block.declared_memory(), Some(128 << 20));
    let outcome = block
        .run_host_async(run(
            NoOpStore,
            JsonCodec,
            Format::JSON,
            ExecutionPolicy::default(),
            CancelToken::new(),
        ))
        .await;
    assert_eq!(outcome.result.unwrap(), 0);
    assert_eq!(outcome.usage.linear_memory_limit_bytes, Some(128 << 20));

    // Undeclared, it gets 64 MiB, below its initial 81 MiB: refused at
    // preparation, typed, naming both numbers.
    let err = engine
        .prepare(large_guest(r#"{"serialization":"application/json"}"#))
        .await
        .unwrap_err();
    assert!(resource_limit(&err), "{err}");
    let message = err.to_string();
    assert!(
        message.contains(&(1296usize * 65536).to_string()),
        "{message}"
    );
    assert!(
        message.contains(&adapter::DEFAULT_MEMORY_LIMIT.to_string()),
        "{message}"
    );
}

/// An initial memory above the declared need is refused at preparation,
/// typed, naming both numbers — not at instantiation as an engine error.
#[tokio::test]
async fn an_initial_memory_above_the_declared_need_is_refused_at_prepare() {
    let err = CoreWasmEngine::new(1)
        .unwrap()
        .prepare(large_guest(
            r#"{"serialization":"application/json","memory":{"max":67108864}}"#,
        ))
        .await
        .unwrap_err();
    assert!(resource_limit(&err), "{err}");
    let message = err.to_string();
    assert!(message.contains("84934656"), "{message}");
    assert!(message.contains("67108864"), "{message}");
}

/// Append a data section of active segments (`(offset, bytes)`) to a
/// module that has none of its own. Built by hand: a 64 MiB segment
/// spelled in wat would be a 192 MiB string.
pub(crate) fn with_data_section(module: Vec<u8>, segments: &[(u32, &[u8])]) -> Vec<u8> {
    fn uleb(mut n: u64, out: &mut Vec<u8>) {
        loop {
            let byte = (n & 0x7f) as u8;
            n >>= 7;
            if n == 0 {
                out.push(byte);
                return;
            }
            out.push(byte | 0x80);
        }
    }
    fn sleb(mut n: i64, out: &mut Vec<u8>) {
        loop {
            let byte = (n & 0x7f) as u8;
            n >>= 7;
            let done = (n == 0 && byte & 0x40 == 0) || (n == -1 && byte & 0x40 != 0);
            out.push(if done { byte } else { byte | 0x80 });
            if done {
                return;
            }
        }
    }
    let mut body = Vec::new();
    uleb(segments.len() as u64, &mut body);
    for (offset, bytes) in segments {
        // Active, memory 0, offset `i32.const offset; end`.
        body.extend_from_slice(&[0, 0x41]);
        sleb(i64::from(*offset as i32), &mut body);
        body.push(0x0b);
        uleb(bytes.len() as u64, &mut body);
        body.extend_from_slice(bytes);
    }
    let mut out = module;
    out.push(11);
    uleb(body.len() as u64, &mut out);
    out.extend_from_slice(&body);
    out
}

/// A guest holding a 64 MiB data segment, as zaqaru's images hold their
/// root filesystems. Its `run` exits 0 when the segment's last byte was
/// initialized, 3 otherwise.
fn big_data_guest() -> Vec<u8> {
    let manifest = r#"{"serialization":"application/json","memory":{"max":134217728}}"#;
    let segment = 64usize << 20;
    let module = wat::parse_str(format!(
        r#"(module
          (memory (export "memory") 1040)
          (func (export "block_alloc") (param i32) (result i32) (i32.const 4096))
          (func (export "manifest") (param i32) (result i32)
            (i32.store (local.get 0) (i32.const 1088))
            (i32.store (i32.add (local.get 0) (i32.const 4)) (i32.const {len}))
            (i32.const 0))
          (func (export "run") (result i32)
            (if (result i32) (i32.eq (i32.load8_u (i32.const {last})) (i32.const 0xa5))
              (then (i32.const 0))
              (else (i32.const 3)))))"#,
        len = manifest.len(),
        last = 65536 + segment - 1,
    ))
    .unwrap();
    with_data_section(
        module,
        &[(1088, manifest.as_bytes()), (65536, &vec![0xa5; segment])],
    )
}

/// Instantiation is not metered by the manifest's fuel, nor by a run's: a
/// module whose data segments hold more bytes than
/// [`adapter::MANIFEST_FUEL`] loads, and runs under a cap far below its
/// size, on both linkers, with none of instantiation's fuel counted.
/// (Without a copy-on-write image, as on macOS, Wasmtime charges about one
/// unit of fuel per byte of an active segment it copies.)
#[tokio::test]
async fn a_64_mib_data_segment_loads_and_runs() {
    let block = Arc::new(
        CoreWasmEngine::new(1)
            .unwrap()
            .prepare(big_data_guest())
            .await
            .unwrap(),
    );
    let capped = || ExecutionPolicy::default().with_fuel(1_000);
    let outcome = block
        .run_host_async(run(
            NoOpStore,
            JsonCodec,
            Format::JSON,
            capped(),
            CancelToken::new(),
        ))
        .await;
    assert_eq!(outcome.result.unwrap(), 0);
    assert!(outcome.usage.wasm_fuel_consumed.unwrap() < 1_000);
    let outcome = run_sync(&block, NoOpStore, capped(), CancelToken::new()).await;
    assert_eq!(outcome.result.unwrap(), 0);
    assert!(outcome.usage.wasm_fuel_consumed.unwrap() < 1_000);
}

/// A guest with no `start` whose data covers `extent` bytes from address 0
/// (unaligned), `data` bytes of it: its manifest at 0, the rest one
/// segment ending at `extent`. Its `run` exits 0.
fn edge_guest(extent: usize, data: usize) -> Vec<u8> {
    let manifest = r#"{"serialization":"application/json"}"#;
    let pages = extent.div_ceil(65536) + 1;
    let module = wat::parse_str(format!(
        r#"(module
          (memory (export "memory") {pages})
          (func (export "block_alloc") (param i32) (result i32) (i32.const {alloc}))
          (func (export "manifest") (param i32) (result i32)
            (i32.store (local.get 0) (i32.const 0))
            (i32.store (i32.add (local.get 0) (i32.const 4)) (i32.const {len}))
            (i32.const 0))
          (func (export "run") (result i32) (i32.const 0)))"#,
        alloc = (pages - 1) * 65536,
        len = manifest.len(),
    ))
    .unwrap();
    let rest = data - manifest.len();
    with_data_section(
        module,
        &[
            (0, manifest.as_bytes()),
            ((extent - rest) as u32, &vec![0x5a; rest]),
        ],
    )
}

/// Review round 2, finding 1: Wasmtime merges a memory's segments into one
/// image when the span they cover, unaligned, is under 16 MiB or under
/// twice their data, and copies the image whole (charging fuel for every
/// byte where no copy-on-write image is used). Two edge modules, whose
/// span rounded to pages misses either threshold while the unaligned span
/// meets it, are allowed the whole image: a run capped at 1,000 fuel is
/// charged none of the copy, on every platform.
#[tokio::test]
async fn the_data_copy_allowance_meets_wasmtimes_image_edges() {
    const MIB: usize = 1 << 20;
    for (extent, data) in [(16 * MIB - 1, 64), (18 * MIB - 1, 9 * MIB)] {
        let bytes = edge_guest(extent, data);
        // The decision: the whole image, rounded out to pages, not the data.
        assert!(
            adapter::instantiation_fuel(&bytes) >= extent.div_ceil(65536) as u64 * 65536,
            "{extent}: {}",
            adapter::instantiation_fuel(&bytes)
        );
        // And the real spend (copied whole on this platform, or mapped).
        let block = Arc::new(
            CoreWasmEngine::new(1)
                .unwrap()
                .prepare(bytes)
                .await
                .unwrap(),
        );
        let capped = ExecutionPolicy::default().with_fuel(1_000);
        let outcome = run_sync(&block, NoOpStore, capped, CancelToken::new()).await;
        assert_eq!(outcome.result.unwrap(), 0, "{extent}");
        assert!(outcome.usage.wasm_fuel_consumed.unwrap() < 1_000);
    }
}

/// The module's `start` function is the guest's work: it is charged to a
/// run's fuel and counted (only the data copy is not), so one that loops
/// 200,000 times fails a run capped at 1,000, and an uncapped run counts it.
#[tokio::test]
async fn a_start_function_is_metered() {
    let manifest = r#"{"serialization":"application/json"}"#;
    let module = wat::parse_str(format!(
        r#"(module
          (memory (export "memory") 1)
          (global $n (mut i32) (i32.const 0))
          (func $start
            (loop $spin
              (global.set $n (i32.add (global.get $n) (i32.const 1)))
              (br_if $spin (i32.lt_u (global.get $n) (i32.const 200000)))))
          (start $start)
          (func (export "block_alloc") (param i32) (result i32) (i32.const 4096))
          (func (export "manifest") (param i32) (result i32)
            (i32.store (local.get 0) (i32.const 1088))
            (i32.store (i32.add (local.get 0) (i32.const 4)) (i32.const {len}))
            (i32.const 0))
          (func (export "run") (result i32) (i32.const 0)))"#,
        len = manifest.len(),
    ))
    .unwrap();
    let block = Arc::new(
        CoreWasmEngine::new(1)
            .unwrap()
            .prepare(with_data_section(module, &[(1088, manifest.as_bytes())]))
            .await
            .unwrap(),
    );
    let capped = ExecutionPolicy::default().with_fuel(1_000);
    let outcome = block
        .run_host_async(run(
            NoOpStore,
            JsonCodec,
            Format::JSON,
            capped.clone(),
            CancelToken::new(),
        ))
        .await;
    let err = outcome.result.unwrap_err();
    assert!(err.to_string().contains("fuel"), "{err}");
    let outcome = run_sync(&block, NoOpStore, capped, CancelToken::new()).await;
    assert!(outcome.result.is_err());
    let outcome = run_sync(
        &block,
        NoOpStore,
        ExecutionPolicy::default(),
        CancelToken::new(),
    )
    .await;
    assert_eq!(outcome.result.unwrap(), 0);
    assert!(outcome.usage.wasm_fuel_consumed.unwrap() >= 200_000);
}

/// A guest that declares `max` bytes and whose `run` grows its memory by
/// `pages`, exiting 7 when growth fails (returns -1).
fn growing_guest(max: usize, pages: u32) -> Vec<u8> {
    let manifest = format!(r#"{{"serialization":"application/json","memory":{{"max":{max}}}}}"#);
    let escaped = manifest.replace('"', "\\\"");
    format!(
        r#"(module
          (memory (export "memory") 1)
          (func (export "block_alloc") (param i32) (result i32) (i32.const 4096))
          (data (i32.const 1088) "{escaped}")
          (func (export "manifest") (param $ret i32) (result i32)
            (i32.store (local.get $ret) (i32.const 1088))
            (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const {len}))
            (i32.const 0))
          (func (export "run") (result i32)
            (if (result i32) (i32.eq (memory.grow (i32.const {pages})) (i32.const -1))
              (then (i32.const 7))
              (else (i32.const 0)))))"#,
        len = manifest.len()
    )
    .into_bytes()
}

/// A declared need caps growth, not just admission: a block declaring
/// 1 MiB cannot grow to 2 MiB, under either growth-failure policy, though
/// the engine's ceiling is 4 GiB; within its need it grows.
#[tokio::test]
async fn a_declared_need_caps_growth() {
    let engine = CoreWasmEngine::new(1).unwrap();
    let past = Arc::new(engine.prepare(growing_guest(1 << 20, 31)).await.unwrap());
    let returned = past
        .run_host_async(run(
            NoOpStore,
            JsonCodec,
            Format::JSON,
            ExecutionPolicy::default().with_growth_failure(GrowthFailure::ReturnFailure),
            CancelToken::new(),
        ))
        .await;
    assert_eq!(returned.result.unwrap(), 7);
    let trapped = past
        .run_host_async(run(
            NoOpStore,
            JsonCodec,
            Format::JSON,
            ExecutionPolicy::default(),
            CancelToken::new(),
        ))
        .await;
    let err = trapped.result.unwrap_err();
    assert!(err.to_string().contains("2097152"), "{err}");
    let within = Arc::new(engine.prepare(growing_guest(1 << 20, 15)).await.unwrap());
    let grew = within
        .run_host_async(run(
            NoOpStore,
            JsonCodec,
            Format::JSON,
            ExecutionPolicy::default(),
            CancelToken::new(),
        ))
        .await;
    assert_eq!(grew.result.unwrap(), 0);
}

/// Manifest inspection runs under the initial memory plus the undeclared
/// grant, not the engine's ceiling: a `manifest` that grows its memory to
/// 128 MiB fails preparation under the default engine, and the error says
/// why (the limiter's refusal).
#[tokio::test]
async fn manifest_inspection_runs_under_the_initial_memory_plus_the_grant() {
    let guest = r#"(module
      (memory (export "memory") 1)
      (func (export "block_alloc") (param i32) (result i32) (i32.const 4096))
      (data (i32.const 1088) "{}")
      (func (export "manifest") (param $ret i32) (result i32)
        (drop (memory.grow (i32.const 2047)))
        (i32.store (local.get $ret) (i32.const 1088))
        (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 2))
        (i32.const 0))
      (func (export "run") (result i32) (i32.const 0)))"#;
    let err = CoreWasmEngine::new(1)
        .unwrap()
        .prepare(guest.as_bytes().to_vec())
        .await
        .unwrap_err();
    let message = err.to_string();
    assert!(message.contains("manifest"), "{message}");
    assert!(message.contains("growing memory"), "{message}");
    // Within the headroom it may grow: 32 MiB is accepted.
    let small = guest.replace("2047", "511");
    CoreWasmEngine::new(1)
        .unwrap()
        .prepare(small.into_bytes())
        .await
        .unwrap();
}

/// The motivating case: an 81 MiB module declaring 128 MiB whose
/// `manifest` allocates (grows a page) prepares and runs. Inspection has
/// headroom above the initial memory, though that is above the grant.
#[tokio::test]
async fn a_large_declared_block_whose_manifest_allocates_prepares() {
    let guest = String::from_utf8(large_guest(DECLARES_128_MIB))
        .unwrap()
        .replace(
            "(func (export \"manifest\") (param $ret i32) (result i32)",
            "(func (export \"manifest\") (param $ret i32) (result i32)\n\
             (drop (memory.grow (i32.const 1)))",
        );
    assert!(guest.contains("memory.grow"));
    let block = Arc::new(
        CoreWasmEngine::new(1)
            .unwrap()
            .prepare(guest.into_bytes())
            .await
            .unwrap(),
    );
    let outcome = block
        .run_host_async(run(
            NoOpStore,
            JsonCodec,
            Format::JSON,
            ExecutionPolicy::default(),
            CancelToken::new(),
        ))
        .await;
    assert_eq!(outcome.result.unwrap(), 0);
}

/// A run policy only tightens: it cannot raise an undeclared block's grant
/// past the engine's, and it caps it below.
#[tokio::test]
async fn a_policy_only_tightens_an_undeclared_grant() {
    let block = Arc::new(
        CoreWasmEngine::new(1)
            .unwrap()
            .prepare(SPIN_GUEST.as_bytes().to_vec())
            .await
            .unwrap(),
    );
    assert_eq!(
        block
            .run_memory(&ExecutionPolicy::default().with_memory_bytes(128 << 20))
            .unwrap(),
        adapter::DEFAULT_MEMORY_LIMIT
    );
    assert_eq!(
        block
            .run_memory(&ExecutionPolicy::default().with_memory_bytes(1 << 20))
            .unwrap(),
        1 << 20
    );
}

/// A guest whose `block_alloc` answers 0 is refused: the manifest's ret
/// record and every payload delivery trap rather than write through null.
#[tokio::test]
async fn a_null_block_alloc_traps() {
    let null_record = SPIN_GUEST.replace(
        r#"(func (export "block_alloc") (param i32) (result i32) (i32.const 4096))"#,
        r#"(func (export "block_alloc") (param i32) (result i32) (i32.const 0))"#,
    );
    let err = CoreWasmEngine::new(1)
        .unwrap()
        .prepare(null_record.into_bytes())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("returned 0"), "{err}");

    // Answers 8 bytes to the manifest's record, then 0 for a payload.
    let null_payload = STATUS_GUEST.replace(
        r#"(local.set $ptr (global.get $bump))"#,
        r#"(local.set $ptr (if (result i32) (i32.eq (local.get $len) (i32.const 8))
              (then (global.get $bump)) (else (i32.const 0))))"#,
    );
    let block = prepared(&null_payload).await;
    let mut host = MemoryStore::new();
    host.write(&path!("secret"), Record::parsed(Value::from("shh")))
        .unwrap();
    let outcome = run_sync(&block, host, ExecutionPolicy::default(), CancelToken::new()).await;
    let err = outcome.result.unwrap_err();
    assert!(err.to_string().contains("returned 0 for"), "{err}");
}

/// An explicit limit is the ceiling for a declared need and the grant for
/// an undeclared block (0.5's single limit): both 81 MiB modules start
/// under a 128 MiB limit, each capped at what the limit gives it.
#[tokio::test]
async fn an_explicit_limit_grants_undeclared_blocks_and_caps_declared_ones() {
    let engine = CoreWasmEngine::with_limits(1, 10, 128 << 20).unwrap();
    for (manifest, limit) in [
        (r#"{"serialization":"application/json"}"#, 128 << 20),
        (
            r#"{"serialization":"application/json","memory":{"max":100663296}}"#,
            96 << 20,
        ),
    ] {
        let block = Arc::new(engine.prepare(large_guest(manifest)).await.unwrap());
        let outcome = block
            .run_host_async(run(
                NoOpStore,
                JsonCodec,
                Format::JSON,
                ExecutionPolicy::default(),
                CancelToken::new(),
            ))
            .await;
        assert_eq!(outcome.result.unwrap(), 0, "{manifest}");
        assert_eq!(outcome.usage.linear_memory_limit_bytes, Some(limit));
    }
}

/// A declared need above the engine's ceiling is refused at preparation
/// with a typed `resource_limit` error naming both numbers; one above a
/// run policy's tighter ceiling is refused at that run.
#[tokio::test]
async fn a_declared_need_above_the_ceiling_is_refused() {
    let ceiling = 96 << 20;
    let engine = CoreWasmEngine::with_limits(1, 1, ceiling).unwrap();
    let err = engine
        .prepare(large_guest(DECLARES_128_MIB))
        .await
        .unwrap_err();
    assert!(resource_limit(&err), "{err}");
    let message = err.to_string();
    assert!(message.contains("134217728"), "{message}");
    assert!(message.contains(&ceiling.to_string()), "{message}");

    let block = Arc::new(
        CoreWasmEngine::new(1)
            .unwrap()
            .prepare(large_guest(DECLARES_128_MIB))
            .await
            .unwrap(),
    );
    let outcome = block
        .run_host_async(run(
            NoOpStore,
            JsonCodec,
            Format::JSON,
            ExecutionPolicy::default().with_memory_bytes(100 << 20),
            CancelToken::new(),
        ))
        .await;
    let err = outcome.result.unwrap_err();
    assert!(resource_limit(&err), "{err}");
}

/// A malformed declaration is a manifest error at preparation.
#[tokio::test]
async fn a_malformed_memory_declaration_is_a_manifest_error() {
    let err = CoreWasmEngine::new(1)
        .unwrap()
        .prepare(large_guest(r#"{"memory":{"max":"lots"}}"#))
        .await
        .unwrap_err();
    assert!(matches!(err, RuntimeError::Manifest(_)), "{err}");
}

/// A worker that never starts (its executor shut down) is not a panic:
/// the run returns an outcome carrying the untouched host.
#[test]
fn a_run_whose_worker_never_starts_returns_the_host() {
    let engine_runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let block = engine_runtime.block_on(prepared(ECHO_GUEST));
    engine_runtime.shutdown_background();
    let caller = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut host = Shared::new(MemoryStore::new());
    host.write(&path!("kept"), Record::parsed(Value::from(true)))
        .unwrap();
    let outcome = caller
        .block_on(block.run_host_sync(run(
            host,
            JsonCodec,
            Format::JSON,
            ExecutionPolicy::default(),
            CancelToken::new(),
        )))
        .expect("the host was never moved into a worker");
    assert!(matches!(
        outcome.result,
        Err(RuntimeError::ExecutionLost(_))
    ));
    assert!(!outcome.host_panicked);
    assert!(outcome.usage.finished);
    let mut host = outcome.host;
    assert!(host.read(&path!("kept")).unwrap().is_some());
}

#[test]
fn component_sniffing() {
    // Core module: version 1, layer 0.
    assert!(!is_component(b"\0asm\x01\x00\x00\x00rest"));
    // Component: version 0x0d, layer 1.
    assert!(is_component(b"\0asm\x0d\x00\x01\x00rest"));
    assert!(!is_component(b"short"));
    assert!(!is_component(b"not wasm"));
}
