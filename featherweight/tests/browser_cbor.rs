//! The browser host's CBOR codec (featherweight/host/browser/cbor.ts) is a
//! port of `structfs-serde-store`'s CBOR profile. `cbor-parity.json` holds
//! the two to the same bytes:
//!
//! - `encode`: Values (as Value JSON v1 text) and the CBOR the native
//!   encoder writes for each. The browser host decodes the text, encodes
//!   it, and must write the same bytes; it decodes those bytes, and must
//!   read the same Value and re-encode the same bytes.
//! - `decode`: CBOR documents the native decoder reads (non-shortest
//!   heads, half and single floats, unsorted keys) with the Value it reads
//!   and its re-encoding, or refuses, with the codec failure kind.
//!
//! - `json`: JSON texts as the JSON codec reads them (`1.0` a float,
//!   u64s exact), and their CBOR: a value spliced raw (the browser
//!   host's `RawJson`) must encode the same.
//! - `probe`: `cbor-probe.wasm` (assembled from the browser host's
//!   `test/fixtures/cbor-probe.wat`, a guest declaring `application/cbor`)
//!   run here through the core binding over an empty store: each export's
//!   status and the bytes its answer delivered. The browser host runs the
//!   same calls and must deliver the same bytes.
//!
//! Regenerate them (after changing the profile, the cases or the probe) with
//!
//!   cargo test -p featherweight --test browser_cbor -- --ignored regenerate
//!
//! It is written to both the native and the browser fixture directories,
//! which must stay byte-identical.

use std::path::PathBuf;

use structfs_core_store::{Codec, Error, Format, Value};
use structfs_serde_store::{Bytes, CborCodec, JsonCodec, ValueJsonCodec};

const FIXTURE: &str = "cbor-parity.json";

fn fixture_dirs() -> [PathBuf; 2] {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    [
        root.join("runtime/tests/fixtures"),
        root.join("host/browser/test/fixtures"),
    ]
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

fn tagged(value: &Value) -> String {
    let bytes = ValueJsonCodec.encode(value, &Format::VALUE_JSON).unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn map(entries: &[(&str, Value)]) -> Value {
    Value::Map(
        entries
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
    )
}

fn nested(depth: usize) -> Value {
    (0..depth).fold(Value::Null, |v, _| Value::Array(vec![v]))
}

/// The Values the encoder is held to.
fn encode_cases() -> Vec<Value> {
    let mut values = vec![Value::Null, Value::Bool(false), Value::Bool(true)];
    for n in [
        0i64,
        1,
        23,
        24,
        255,
        256,
        65535,
        65536,
        u32::MAX as i64,
        u32::MAX as i64 + 1,
        (1 << 53) - 1,
        1 << 53,
        i64::MAX,
        -1,
        -24,
        -25,
        -256,
        -257,
        -(1 << 53),
        i64::MIN,
    ] {
        values.push(Value::Integer(n));
    }
    values.push(Value::Unsigned(u64::MAX));
    values.push(Value::Unsigned(i64::MAX as u64 + 1));
    for f in [
        0.0,
        -0.0,
        1.0,
        1.5,
        -2.25,
        0.1,
        1e300,
        5e-324,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
    ] {
        values.push(Value::Float(f));
    }
    for s in [
        "",
        "a",
        "Ünïcode ✓",
        "😀",
        "\u{0}\u{1f}\"\\",
        "\u{feff}",
        "\u{feff}a",
        &"x".repeat(23),
        &"x".repeat(24),
        &"y".repeat(256),
    ] {
        values.push(Value::from(s));
    }
    values.push(Value::Bytes(Vec::new()));
    values.push(Value::Bytes(vec![0, 1, 0x7f, 0x80, 0xff]));
    values.push(Value::Bytes(vec![0xab; 300]));
    values.push(Value::Array(vec![]));
    values.push(Value::Array(vec![
        Value::Integer(1),
        Value::from("two"),
        Value::Null,
    ]));
    values.push(Value::Array((0..24).map(Value::Integer).collect()));
    values.push(Value::Map(Default::default()));
    // UTF-8 byte order: astral characters sort after U+E000..U+FFFF, which
    // UTF-16 order puts the other way round; length does not lead.
    values.push(map(&[
        ("b", Value::Integer(1)),
        ("a", Value::Integer(2)),
        ("aa", Value::Integer(3)),
        ("é", Value::Integer(4)),
        ("\u{e000}", Value::Integer(5)),
        ("😀", Value::Integer(6)),
        ("10", Value::Integer(7)),
        ("9", Value::Integer(8)),
        ("__proto__", Value::Integer(9)),
    ]));
    values.push(map(&[
        ("path", Value::from("tcp/conns/0")),
        (
            "rx",
            map(&[
                ("bytes", Value::Bytes(b"hello".to_vec())),
                ("at", Value::Unsigned(u64::MAX)),
                ("ratio", Value::Float(0.5)),
            ]),
        ),
        ("items", Value::Array(vec![map(&[]), Value::Bool(true)])),
    ]));
    values.push(nested(64));
    values
}

/// CBOR documents the decoder is held to: read, or refused.
const DECODE_CASES: &[&str] = &[
    // Non-shortest heads read as their value.
    "1805",
    "190005",
    "1a00000005",
    "1b0000000000000005",
    "3818",
    "780161",
    "9800",
    "b800",
    // Half and single floats read as binary64.
    "f93c00",
    "f9c000",
    "f90001",
    "f97c00",
    "f9fc00",
    "f97e00",
    "fa3fc00000",
    "fa7fc00000",
    "fb3ff8000000000000",
    "fb7ff0000000000001",
    // Keys in any order.
    "a2616201616102",
    "a26161016162a0",
    // The integer range's ends.
    "1bffffffffffffffff",
    "3b7fffffffffffffff",
    "3b8000000000000000",
    // Truncated, reserved, trailing.
    "",
    "18",
    "19ff",
    "62ff",
    "1c",
    "1d",
    "1e",
    "0000",
    "8201",
    "a161",
    // Indefinite lengths, tags, other simple values.
    "1f",
    "5f",
    "7f",
    "9f",
    "bf",
    "c0",
    "c11a00000000",
    "e0",
    "f3",
    "f7",
    "f810",
    "f81f",
    "f820",
    "f8ff",
    "ff",
    // Invalid UTF-8, keys that are no text, repeated keys.
    "61ff",
    "62c328",
    "a1616100a1",
    "a10101",
    "a1410001",
    "a2616101616102",
    "a1a0f6",
    // A key with a non-shortest head reads as its text.
    "a1780161f6",
    // A leading U+FEFF is a character of a string or key, never stripped.
    "63efbbbf",
    "64efbbbf61",
    "a263efbbbf0160f6",
    "a263efbbbf6100616101",
    // A negative past i64, and simple values below 32 spelled long.
    "3bffffffffffffffff",
    "f800",
    "f817",
    "f818",
    "fc",
    "fd",
    "fe",
    // Limits: depth (64 nested arrays read; 65 do not), entries, lengths.
    "8181818181818181818181818181818181818181818181818181818181818181818181818181818181818181818181818181818181818181818181818181818100",
    "818181818181818181818181818181818181818181818181818181818181818181818181818181818181818181818181818181818181818181818181818181818100",
    "9a00010001",
    "ba00010001",
    "5b0000000100000000",
    "7b0000000100000000",
    "5bffffffffffffffff",
    "5a00800001",
    "7a00400001",
];

fn kind(error: &Error) -> String {
    match error {
        Error::Codec { kind, .. } => kind.as_str().to_string(),
        other => panic!("not a codec failure: {other}"),
    }
}

fn cbor_fixture() -> String {
    let format = Format::CBOR;
    let encode: Vec<serde_json::Value> = encode_cases()
        .iter()
        .map(|value| {
            let bytes = CborCodec.encode(value, &format).unwrap();
            // The bytes read back as the same Value and re-encode the same.
            let back = CborCodec.decode(&bytes, &format).unwrap();
            assert!(back.semantic_eq(value), "{value:?}");
            assert_eq!(CborCodec.encode(&back, &format).unwrap(), bytes);
            serde_json::json!([tagged(value), hex(&bytes)])
        })
        .collect();
    let decode: Vec<serde_json::Value> = DECODE_CASES
        .iter()
        .map(|text| {
            let answer = match CborCodec.decode(&Bytes::from(unhex(text)), &format) {
                Ok(value) => serde_json::json!({
                    "value": tagged(&value),
                    "cbor": hex(&CborCodec.encode(&value, &format).unwrap()),
                }),
                Err(error) => serde_json::json!({"error": kind(&error)}),
            };
            serde_json::json!([text, answer])
        })
        .collect();
    // Plain JSON texts as the JSON codec reads them (`1.0` a float, exact
    // u64s), then CBOR: what a JSON value spliced raw (a browser host's
    // `RawJson`, a native transcript's raw `json` record) must encode to.
    let json: Vec<serde_json::Value> = JSON_CASES
        .iter()
        .map(|text| {
            let value = JsonCodec
                .decode(&Bytes::from(text.as_bytes().to_vec()), &Format::JSON)
                .unwrap();
            serde_json::json!([text, hex(&CborCodec.encode(&value, &format).unwrap())])
        })
        .collect();
    let lines = |items: &[serde_json::Value]| {
        items
            .iter()
            .map(|item| serde_json::to_string(item).unwrap())
            .collect::<Vec<_>>()
            .join(",\n")
    };
    format!(
        "{{\"encode\":[\n{}\n],\n\"decode\":[\n{}\n],\n\"json\":[\n{}\n],\n\"probe\":[\n{}\n]}}\n",
        lines(&encode),
        lines(&decode),
        lines(&json),
        lines(&probe_answers())
    )
}

/// The probe's exports, called in order on one instance over an empty
/// store.
const PROBE_CALLS: &[&str] = &["write_map", "read_back", "read_bytes_back", "write_bad"];

/// Run `cbor-probe.wasm` through the native core binding, as a Block
/// declaring `application/cbor` is: each export's status and the bytes
/// its answer delivered (the ret record at 1024), as `[export, status,
/// hex]`.
fn probe_answers() -> Vec<serde_json::Value> {
    use featherweight_runtime::adapter::{self, wasmtime};
    use featherweight_runtime::core_wasm::{self, CoreImports};
    use structfs_core_store::MemoryStore;

    struct Host(CoreImports<MemoryStore, CborCodec>);
    let mut config = wasmtime::Config::new();
    adapter::configure_engine(&mut config);
    let engine = wasmtime::Engine::new(&config).unwrap();
    let mut linker = wasmtime::Linker::<Host>::new(&engine);
    core_wasm::add_to_linker(&mut linker, |host| &mut host.0).unwrap();
    let module = wasmtime::Module::new(&engine, probe_wasm()).unwrap();
    let imports = CoreImports::new(MemoryStore::new(), CborCodec, Format::CBOR);
    let mut store = wasmtime::Store::new(&engine, Host(imports));
    adapter::arm_store(&mut store, Some(100_000_000), false, || Ok(())).unwrap();
    let instance = linker.instantiate(&mut store, &module).unwrap();
    let memory = instance.get_memory(&mut store, "memory").unwrap();
    PROBE_CALLS
        .iter()
        .map(|export| {
            let status = instance
                .get_typed_func::<(), i32>(&mut store, export)
                .unwrap()
                .call(&mut store, ())
                .unwrap();
            let data = memory.data(&store);
            let word =
                |at: usize| u32::from_le_bytes(data[at..at + 4].try_into().unwrap()) as usize;
            let (ptr, len) = (word(1024), word(1028));
            serde_json::json!([export, status, hex(&data[ptr..ptr + len])])
        })
        .collect()
}

/// JSON texts whose numbers JavaScript's own parser would change.
const JSON_CASES: &[&str] = &[
    "1.0",
    "18446744073709551615",
    "-9223372036854775808",
    "9007199254740993",
    r#"{"a":1.0,"b":18446744073709551615,"c":[9007199254740993,1e2,-0.0]}"#,
];

#[test]
fn the_cbor_fixture_is_current() {
    let [native, browser] = fixture_dirs();
    if !native.exists() {
        return;
    }
    let expected = cbor_fixture();
    assert_eq!(
        std::fs::read_to_string(native.join(FIXTURE))
            .ok()
            .as_deref(),
        Some(expected.as_str()),
        "{FIXTURE} is stale: regenerate it (see this file's docs)"
    );
    if browser.exists() {
        assert_eq!(
            std::fs::read_to_string(browser.join(FIXTURE))
                .ok()
                .as_deref(),
            Some(expected.as_str()),
            "the browser host's {FIXTURE} differs from the native one"
        );
    }
}

/// The CBOR guest the browser host runs (`cbor-probe.wat`, kept in the
/// browser host's fixtures), assembled.
fn probe_wasm() -> Vec<u8> {
    wat::parse_file(fixture_dirs()[1].join(PROBE_WAT)).unwrap()
}

const PROBE_WAT: &str = "cbor-probe.wat";
const PROBE_WASM: &str = "cbor-probe.wasm";

#[test]
fn the_cbor_probe_is_current() {
    let [native, browser] = fixture_dirs();
    if !browser.join(PROBE_WAT).exists() {
        return;
    }
    let wasm = probe_wasm();
    for dir in [native, browser] {
        assert_eq!(
            std::fs::read(dir.join(PROBE_WASM)).ok(),
            Some(wasm.clone()),
            "{PROBE_WASM} in {} is stale: regenerate it (see this file's docs)",
            dir.display()
        );
    }
}

/// Regenerates `cbor-parity.json` and `cbor-probe.wasm` in both fixture
/// directories (the probe's wat is copied beside the native one).
#[test]
#[ignore]
fn regenerate() {
    let contents = cbor_fixture();
    let wasm = probe_wasm();
    let wat = std::fs::read(fixture_dirs()[1].join(PROBE_WAT)).unwrap();
    for dir in fixture_dirs() {
        std::fs::write(dir.join(FIXTURE), &contents).unwrap();
        std::fs::write(dir.join(PROBE_WASM), &wasm).unwrap();
        std::fs::write(dir.join(PROBE_WAT), &wat).unwrap();
    }
}
