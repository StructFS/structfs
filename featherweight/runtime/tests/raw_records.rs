//! A block's namespace decodes raw records before any store sees them:
//! a `Record::raw` in a standard transport writes like the value it
//! encodes, beneath `iso/` and to a wired block alike, and one it cannot
//! decode is refused with the real cause.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use featherweight_runtime::{
    register_builtins, AssemblyDef, BlockState, Namespace, NativeBlock, Runtime, RuntimeConfig,
};
use structfs_core_store::{
    path, Codec, CodecOperation, Error, Format, Reader, Record, Value, Writer,
};
use structfs_serde_store::CborCodec;

type Seen = Arc<Mutex<Vec<String>>>;

struct RawWriter {
    seen: Seen,
}

impl NativeBlock for RawWriter {
    fn run(&mut self, ns: &mut Namespace) -> Result<(), Error> {
        let value = Value::Map(BTreeMap::from([("name".to_string(), Value::from("raw"))]));
        let cbor = CborCodec.encode(&value, &Format::CBOR)?;
        let mut seen = Vec::new();

        // Beneath `iso/` (the system surface takes values) ...
        ns.write(
            &path!("iso/self/interface"),
            Record::raw(cbor.clone(), Format::CBOR),
        )?;
        seen.push("iso write: ok".to_string());
        // ... and to a wired block, which reads back the value.
        ns.write(&path!("peer/k"), Record::raw(cbor, Format::CBOR))?;
        let back = ns.read(&path!("peer/k"))?;
        seen.push(format!(
            "peer/k: {:?}",
            back.and_then(|r| r.as_value().cloned()) == Some(value)
        ));

        // A format no standard transport reads names that format.
        let unsupported = ns
            .write(
                &path!("peer/k"),
                Record::raw(vec![1u8, 2, 3], Format::OCTET_STREAM),
            )
            .unwrap_err();
        seen.push(format!(
            "octet-stream: {}",
            matches!(&unsupported, Error::UnsupportedFormat(f) if *f == Format::OCTET_STREAM)
        ));
        // CBOR that does not decode is a decode failure, not a format
        // problem.
        let garbled = ns
            .write(
                &path!("iso/self/interface"),
                Record::raw(vec![0xffu8, 0xff], Format::CBOR),
            )
            .unwrap_err();
        seen.push(format!(
            "garbled cbor: {}",
            matches!(
                &garbled,
                Error::Codec { operation: CodecOperation::Decode, format, .. }
                    if *format == Format::CBOR
            )
        ));
        self.seen.lock().unwrap().extend(seen);
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn raw_records_decode_before_any_store_sees_them() {
    let seen: Seen = Arc::default();
    let captured = seen.clone();
    let mut config = RuntimeConfig::new(tokio::runtime::Handle::current());
    register_builtins(&mut config);
    config.register_builtin(
        "raw",
        Arc::new(move || {
            Box::new(RawWriter {
                seen: captured.clone(),
            }) as Box<dyn NativeBlock>
        }),
    );
    let runtime = Runtime::new(config);
    let def = AssemblyDef::from_str(
        r#"{"assembly": "raw",
            "blocks": {"writer": "builtin:raw", "kv": "builtin:kv"},
            "public": "writer",
            "wiring": ["writer:/peer -> kv"]}"#,
    )
    .unwrap();
    let assembly = runtime
        .instantiate(&def, HashMap::new(), &std::env::temp_dir())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), assembly.wait_public_terminal())
        .await
        .expect("the writer finished");
    let cell = assembly.public_cell();
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    assert_eq!(
        seen.lock().unwrap().clone(),
        vec![
            "iso write: ok",
            "peer/k: true",
            "octet-stream: true",
            "garbled cbor: true",
        ]
    );
    assert!(assembly.shutdown(Duration::from_secs(2)).await.complete());
}
