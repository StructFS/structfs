//! The browser host's network (featherweight/host/browser/net-store.ts) is
//! a TypeScript port of structfs-net's providers. These tests keep the two
//! honest from this side:
//!
//! - **Schema.** `host/browser/net-schema.ts` — the profile's templates and
//!   descriptors, docs, options and default limits — is generated from the
//!   crate, and must be current (`the_browser_network_schema_is_current`).
//! - **Parity.** A fixed operation script (`net-parity-ops.json`) run
//!   against the crate's `Switch` endpoints and `MemoryNetwork` answers
//!   `net-parity.jsonl`; the browser host's tests run the same script
//!   against its port and must reproduce it byte for byte. Here it must
//!   still be what the crate answers (`the_network_parity_fixture_is_current`).
//! - **Transcripts.** A networked guest (`net-probe.wat`, speaking the
//!   tagged Value JSON profile so it can read bytes) recorded here under
//!   `fw`'s own `$net` grant (`net-rust-recorded.jsonl`, in `fw --record`'s
//!   tagged line format) replays in the browser host, and the browser
//!   host's recording of it (`net-js-recorded.jsonl`) replays here.
//!
//! Regenerate everything (after changing the crate's schema, the script or
//! the probe) with
//!
//!   cargo test -p featherweight --test browser_network -- --ignored regenerate
//!
//! then `node test/record-fixture.ts` in the browser host (it records
//! `net-js-recorded.jsonl`). Fixtures are written to both the native and
//! the browser fixture directories, which must stay byte-identical.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use featherweight::network::{self, NetworkGrant};
use featherweight_runtime::{
    host_store, AssemblyDef, BlockState, ErrorKind, Runtime, RuntimeConfig, TranscriptMode,
    TranscriptProvider,
};
use structfs_core_store::{
    Codec, DetachedReader, DetachedWriter, Error, Format, NoCodec, Path, Record, Value,
};
use structfs_json_store::{JsonlFileBacking, LogStore};
use structfs_net::{poll_once, Limits, MemoryNetwork, Switch, SwitchEndpoint, TEMPLATES};
use structfs_serde_store::{Bytes, MultiCodec, ValueJsonCodec};

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn browser_dir() -> PathBuf {
    manifest_dir().join("host/browser")
}

/// The native fixture directory, and the browser host's mirror of it.
fn fixture_dirs() -> [PathBuf; 2] {
    [
        manifest_dir().join("runtime/tests/fixtures"),
        browser_dir().join("test/fixtures"),
    ]
}

fn native_fixture(name: &str) -> PathBuf {
    fixture_dirs()[0].join(name)
}

/// Write a regenerated fixture into both directories.
fn publish(name: &str, contents: &[u8]) {
    for dir in fixture_dirs() {
        std::fs::write(dir.join(name), contents).unwrap();
    }
}

/// Canonical JSON for a serde_json value: keys sorted (serde_json's
/// default map), no whitespace — the browser host's `canonicalText`.
fn canonical(value: &serde_json::Value) -> String {
    serde_json::to_string(value).unwrap()
}

fn json_of(value: &Value) -> serde_json::Value {
    serde_json::to_value(value).unwrap()
}

// ── The schema ───────────────────────────────────────────────────────

fn read_now(store: &mut impl DetachedReader, path: &str) -> Option<Value> {
    match poll_once(store.read_detached(&Path::parse(path).unwrap())) {
        Poll::Ready(Ok(record)) => record.map(|r| r.into_value(&NoCodec).unwrap()),
        other => panic!("read {path}: {other:?}"),
    }
}

/// `net-schema.ts`, as the crate defines the profile today.
fn schema_ts() -> String {
    let templates: Vec<serde_json::Value> = TEMPLATES
        .iter()
        .map(|t| {
            serde_json::json!({
                "path": t.path,
                "readable": t.readable,
                "writable": t.writable,
                "blocking": t.blocking,
                "consuming": t.consuming,
                "class": t.class.as_str(),
                "description": t.description,
                "accepts": t.accepts.iter().map(|(f, d)| [*f, *d]).collect::<Vec<_>>(),
                "returns": t.returns,
            })
        })
        .collect();
    let options: Vec<[&str; 2]> = structfs_net::OPTIONS
        .iter()
        .map(|(k, d)| [*k, *d])
        .collect();
    let mut net = MemoryNetwork::new();
    let docs = read_now(&mut net, "docs").expect("docs");
    // The keys any descriptor may hold: those the descriptors use.
    let mut fields = std::collections::BTreeSet::new();
    if let Some(Value::Map(meta)) = read_now(&mut net, "meta") {
        for descriptor in meta.values() {
            if let Value::Map(d) = descriptor {
                fields.extend(d.keys().cloned());
            }
        }
    }
    let pretty = |v: &serde_json::Value| serde_json::to_string_pretty(v).unwrap();
    format!(
        "// Generated from the structfs-net crate (packages/net/src/schema.rs and\n\
         // engine.rs) by featherweight/tests/browser_network.rs:\n\
         //\n\
         //   cargo test -p featherweight --test browser_network -- --ignored regenerate\n\
         //\n\
         // Do not edit: `the_browser_network_schema_is_current` holds it to the\n\
         // crate. net-store.ts serves these templates, descriptors and docs.\n\
         \n\
         export interface NetTemplate {{\n  path: string;\n  readable: boolean;\n  writable: boolean;\n  blocking: boolean;\n  consuming: boolean;\n  class: string;\n  description: string;\n  accepts: readonly (readonly [string, string])[];\n  returns: string | null;\n}}\n\
         \n\
         /// Every path of the profile (`structfs_net::TEMPLATES`).\n\
         export const TEMPLATES: readonly NetTemplate[] = {};\n\
         \n\
         /// The connection options (`structfs_net::OPTIONS`).\n\
         export const OPTIONS: readonly (readonly [string, string])[] = {};\n\
         \n\
         /// The keys a descriptor may hold.\n\
         export const DESCRIPTOR_FIELDS: readonly string[] = {};\n\
         \n\
         /// The `docs` node.\n\
         export const DOCS: Record<string, unknown> = {};\n\
         \n\
         /// `structfs_net::Limits::default()`.\n\
         export const LIMITS = {};\n",
        pretty(&serde_json::Value::from(templates)),
        pretty(&serde_json::to_value(options).unwrap()),
        pretty(&serde_json::to_value(fields).unwrap()),
        pretty(&json_of(&docs)),
        pretty(&serde_json::to_value(Limits::default()).unwrap()),
    )
}

#[test]
fn the_browser_network_schema_is_current() {
    let file = browser_dir().join("net-schema.ts");
    if !browser_dir().exists() {
        return;
    }
    assert_eq!(
        std::fs::read_to_string(&file).ok().as_deref(),
        Some(schema_ts().as_str()),
        "net-schema.ts is stale: regenerate it (see this file's docs)"
    );
}

// ── The parity script ────────────────────────────────────────────────

/// The limits every view of the script is bounded by: small, so the
/// budgets and buffers are reached.
fn parity_limits() -> Limits {
    Limits::default()
        .with_listeners(3)
        .with_conns(4)
        .with_accepted(3)
        .with_connecting(2)
        .with_sockets(2)
        .with_backlog(2)
        .with_stream_capacity(16)
        .with_datagram_queue(2)
        .with_datagram_bytes(64)
        .with_buffer_bytes(600_000)
}

/// One operation: view, op, path, and a write's payload as JSON text.
type Op = (
    &'static str,
    &'static str,
    &'static str,
    Option<&'static str>,
);

const fn r(view: &'static str, path: &'static str) -> Op {
    (view, "read", path, None)
}

const fn w(view: &'static str, path: &'static str, data: &'static str) -> Op {
    (view, "write", path, Some(data))
}

/// The script: the skeleton, listen/connect/accept, data and its bounds,
/// interest and the lenses, options, half-close and close, refusals and
/// the error taxonomy, budgets, UDP, listings, a MemoryNetwork's
/// interfaces and names. Views `web` and `db` are endpoints of one switch
/// (`web` links `database` to `db` and reserves `cache`); `mem` is a
/// MemoryNetwork.
const OPS: &[Op] = &[
    // The skeleton.
    r("web", ""),
    r("web", "tcp"),
    r("web", "udp"),
    r("web", "docs"),
    r("web", "docs/title"),
    r("web", "docs/states/reset"),
    r("web", "meta"),
    r("web", "meta/tcp/conns/3/ready/read"),
    r("web", "meta/tcp/conns/3/ready/read/blocking"),
    r("web", "meta/tcp/conns/3/readable"),
    r("web", "meta/tcp/conns/3/rx/05"),
    r("web", "meta/tcp/conns/03"),
    r("web", "meta/resolve/web"),
    r("web", "meta/resolve/blocking"),
    r("web", "meta/tcp/conns/3/options/nodelay"),
    r("web", "meta/tcp/conns/3/options/nope"),
    r("web", "meta/nope"),
    r("web", "meta/policy"),
    r("web", "tcp/listen"),
    r("web", "tcp/listen/accepts/port"),
    r("web", "tcp/connect"),
    r("web", "udp/bind"),
    r("web", "tcp/conns/0/tx"),
    r("web", "nope"),
    r("web", "tcp/nope"),
    r("web", "udp/nope"),
    r("web", "interfaces"),
    r("web", "interfaces/switch/addrs/0"),
    r("web", "interfaces/lo/mtu"),
    r("web", "interfaces/nope"),
    r("web", "resolve"),
    r("web", "resolve/db"),
    r("web", "resolve/database"),
    r("web", "resolve/DB"),
    r("web", "resolve/cache"),
    r("web", "resolve/localhost"),
    r("web", "resolve/nowhere"),
    r("web", "resolve/db/ready"),
    r("web", "resolve/nowhere/ready"),
    r("web", "resolve/db/addrs/0"),
    r("web", "resolve/_N_plain"),
    r("web", "policy"),
    r("web", "policy/links"),
    r("db", "policy"),
    w("web", "policy", "{}"),
    w("web", "policy/links/x", "true"),
    w("web", "docs", "null"),
    w("web", "meta", "1"),
    w("web", "meta/x", "1"),
    w("web", "nope", "1"),
    w("web", "tcp/conns", "1"),
    w("web", "tcp/ready", "1"),
    w("web", "interfaces", "1"),
    // Listening.
    w("db", "tcp/listen", r#"{"port": 5432}"#),
    w("db", "tcp/listen", r#"{"port": 5432}"#),
    w("db", "tcp/listen", r#"{"port": 0, "backlog": 9}"#),
    r("db", "tcp/listeners"),
    r("db", "tcp/listeners/1"),
    r("db", "tcp/listeners/1/local"),
    r("db", "tcp/listeners/01"),
    w("db", "tcp/listen", r#"{"port": 70000}"#),
    w("db", "tcp/listen", r#"{"port": "80"}"#),
    w("db", "tcp/listen", "{}"),
    w("db", "tcp/listen", r#"{"port": -1}"#),
    w("db", "tcp/listen", r#"{"port": 1.0}"#),
    w("db", "tcp/listen", r#"{"port": 1, "backlog": 0}"#),
    w("db", "tcp/listen", r#"{"port": 1, "zz": 1, "nope": 1}"#),
    w("db", "tcp/listen", r#""80""#),
    w("db", "tcp/listen", r#"{"port": 1, "addr": "10.9.9.9"}"#),
    w("db", "tcp/listen", r#"{"port": 1, "addr": "a b"}"#),
    w("db", "tcp/listen", r#"{"port": 1, "addr": 5}"#),
    w("db", "tcp/listen", r#"{"port": 6000, "addr": "db"}"#),
    w("db", "tcp/listen", r#"{"port": 6001}"#),
    w("db", "tcp/listeners/2", "null"),
    w("db", "tcp/listen", r#"{"port": 6001, "addr": "localhost"}"#),
    r("db", "tcp/listeners/3/local"),
    w("db", "tcp/listeners/3", "1"),
    w("db", "tcp/listeners/3/accept", "1"),
    w("db", "tcp/listeners/3/nope", "1"),
    w("db", "tcp/listeners/9", "1"),
    w("db", "tcp/listeners/9", "null"),
    w("db", "tcp/listeners/3", "null"),
    r("db", "tcp/listeners/0/ready"),
    r("db", "tcp/listeners/0/accept"),
    r("db", "tcp/ready"),
    r("db", "tcp/ready/wait"),
    // Connecting, through a link.
    w("web", "tcp/connect", r#"{"to": "database:5432"}"#),
    r("web", "tcp/conns/0"),
    r("web", "tcp/conns/0/state"),
    r("web", "tcp/conns/0/local"),
    r("web", "tcp/conns/0/interest"),
    r("web", "tcp/ready"),
    r("web", "tcp/ready/conns/0"),
    r("web", "tcp/ready/conns/0/room"),
    r("web", "tcp/ready/nope"),
    r("web", "tcp/ready/wait"),
    r("web", "tcp/ready/wait/x"),
    r("db", "tcp/listeners/0"),
    r("db", "tcp/ready"),
    r("db", "tcp/ready/listeners/0/pending"),
    r("db", "tcp/listeners/0/ready"),
    r("db", "tcp/listeners/0/accept"),
    r("db", "tcp/listeners/0/accept"),
    r("db", "tcp/conns"),
    r("db", "tcp/conns/0"),
    r("db", "tcp/ready"),
    r("db", "tcp/ready/wait"),
    r("db", "tcp/conns/0/ready/read"),
    r("db", "tcp/conns/0/ready/write"),
    // Data, and its bounds.
    w("web", "tcp/conns/0/tx", r#""hello""#),
    r("web", "tcp/conns/0/interest"),
    r("web", "tcp/conns/0/room"),
    w("web", "tcp/conns/0/tx", r#""0123456789abcdef""#),
    w("web", "tcp/conns/0/tx", r#""""#),
    w("web", "tcp/conns/0/tx", "5"),
    r("db", "tcp/conns/0/readable"),
    r("db", "tcp/ready"),
    r("db", "tcp/ready/wait"),
    r("db", "tcp/conns/0/ready/read"),
    r("db", "tcp/conns/0/rx/0"),
    r("db", "tcp/conns/0/rx/05"),
    r("db", "tcp/conns/0/rx/x"),
    r("db", "tcp/conns/0/rx/2"),
    r("db", "tcp/conns/0/rx/18446744073709551615"),
    r("db", "tcp/conns/0/rx/100"),
    r("db", "tcp/conns/0/ready/read"),
    // Interest and the lens.
    w("db", "tcp/conns/0/interest", r#""both""#),
    r("db", "tcp/ready"),
    w("db", "tcp/conns/0/interest", r#""all""#),
    w("db", "tcp/conns/0/interest", "null"),
    w("db", "tcp/conns/0/interest", r#""none""#),
    r("db", "tcp/ready"),
    w("db", "tcp/conns/0/interest", r#""read""#),
    // Options.
    r("db", "tcp/conns/0/options"),
    r("db", "tcp/conns/0/options/nodelay"),
    w("db", "tcp/conns/0/options/nodelay", "true"),
    w("db", "tcp/conns/0/options/nodelay", "1"),
    w("db", "tcp/conns/0/options/keepalive", r#""yes""#),
    w("db", "tcp/conns/0/options/rcvbuf", "0"),
    w("db", "tcp/conns/0/options/rcvbuf", "5000000"),
    w("db", "tcp/conns/0/options/rcvbuf", "1024"),
    w("db", "tcp/conns/0/options/sndbuf", "-5"),
    w("db", "tcp/conns/0/options/linger", "9"),
    w("db", "tcp/conns/0/options/linger", "3"),
    w("db", "tcp/conns/0/options/linger", "null"),
    w("db", "tcp/conns/0/options/nope", "1"),
    r("db", "tcp/conns/0/options"),
    // Half-close, EOF and close.
    w("web", "tcp/conns/0/shutdown", "1"),
    w("web", "tcp/conns/0/shutdown", "null"),
    w("web", "tcp/conns/0/shutdown", "null"),
    r("web", "tcp/conns/0/state"),
    w("web", "tcp/conns/0/tx", r#""x""#),
    r("db", "tcp/conns/0/state"),
    r("db", "tcp/ready"),
    r("db", "tcp/conns/0/rx/10"),
    r("db", "tcp/conns/0/state"),
    w("db", "tcp/conns/0/tx", r#""bye""#),
    r("web", "tcp/ready"),
    r("web", "tcp/conns/0/rx/10"),
    w("db", "tcp/conns/0", "null"),
    r("web", "tcp/conns/0/state"),
    r("web", "tcp/conns/0/rx/10"),
    r("web", "tcp/conns/0/state"),
    w("db", "tcp/conns/0", "null"),
    w("db", "tcp/conns/0", "5"),
    r("db", "tcp/conns/0"),
    w("web", "tcp/conns/0", "5"),
    w("web", "tcp/conns/0/nope", "1"),
    w("web", "tcp/conns/9/tx", r#""x""#),
    w("web", "tcp/conns/03", "null"),
    r("web", "tcp/conns/9"),
    r("web", "tcp/conns/03"),
    r("web", "tcp/conns/9/ready/read"),
    // Refusals and failures.
    w("web", "tcp/connect", r#"{"to": "db:9"}"#),
    r("web", "tcp/conns/1"),
    r("web", "tcp/conns/1/ready/write"),
    r("web", "tcp/conns/1/rx/1"),
    w("web", "tcp/conns/1/tx", r#""x""#),
    w("web", "tcp/conns/1/shutdown", "null"),
    r("web", "tcp/ready"),
    w("web", "tcp/conns/1", "null"),
    w("web", "tcp/connect", r#"{"to": "nowhere:80"}"#),
    r("web", "tcp/conns/2/reason"),
    w("web", "tcp/conns/2", "null"),
    w("web", "tcp/connect", r#"{"to": "CACHE.:80"}"#),
    r("web", "tcp/conns/3/reason"),
    w("web", "tcp/conns/3", "null"),
    w("web", "tcp/connect", r#"{"to": "db:0"}"#),
    w("web", "tcp/connect", r#"{"to": "db"}"#),
    w("web", "tcp/connect", r#"{"to": "[db]:1"}"#),
    w("web", "tcp/connect", r#"{"to": "db:080"}"#),
    w("web", "tcp/connect", "{}"),
    w("web", "tcp/connect", r#"{"to": 5}"#),
    w("web", "tcp/connect", r#"{"to": {"host": "db"}}"#),
    w("web", "tcp/connect", r#"{"to": {"host": 1, "port": 1}}"#),
    w(
        "web",
        "tcp/connect",
        r#"{"to": "db:1", "options": {"nodelay": 2}}"#,
    ),
    w("web", "tcp/connect", r#"{"to": "db:1", "options": 5}"#),
    w("web", "tcp/connect", r#"{"to": "db:1", "extra": 1}"#),
    // Budgets: conns (4), backlog (2), accepted (3), listeners (3).
    w(
        "web",
        "tcp/connect",
        r#"{"to": {"host": "db", "port": 5432}}"#,
    ),
    w(
        "web",
        "tcp/connect",
        r#"{"to": "db:5432", "options": {"rcvbuf": 1, "sndbuf": 1}}"#,
    ),
    w("web", "tcp/connect", r#"{"to": "db:5432"}"#),
    r("web", "tcp/conns/6/state"),
    r("web", "tcp/conns/6/reason"),
    w("web", "tcp/connect", r#"{"to": "db:5432"}"#),
    w("web", "tcp/connect", r#"{"to": "db:5432"}"#),
    r("web", "tcp/conns"),
    r("db", "tcp/listeners/0/pending"),
    r("db", "tcp/listeners/0/accept"),
    r("db", "tcp/listeners/0/accept"),
    w("web", "tcp/connect", r#"{"to": "db:5432"}"#),
    w("web", "tcp/conns/6", "null"),
    w("web", "tcp/connect", r#"{"to": "db:5432"}"#),
    r("db", "tcp/listeners/0/accept"),
    r("db", "tcp/listeners/0/accept"),
    r("db", "tcp/conns"),
    w("db", "tcp/listen", r#"{"port": 7000}"#),
    w("db", "tcp/listen", r#"{"port": 7001}"#),
    w("db", "tcp/listen", r#"{"port": 7002}"#),
    r("db", "tcp/listeners"),
    // Loopback within a view.
    w("web", "tcp/listen", r#"{"port": 80}"#),
    w("web", "tcp/conns/4", "null"),
    w("web", "tcp/conns/5", "null"),
    w("web", "tcp/conns/7", "null"),
    w("web", "tcp/conns/8", "null"),
    w("web", "tcp/connect", r#"{"to": "localhost:80"}"#),
    r("web", "tcp/conns/9"),
    w("web", "tcp/connect", r#"{"to": "127.1:80"}"#),
    r("web", "tcp/conns/10/remote"),
    w("web", "tcp/connect", r#"{"to": "web:80"}"#),
    r("web", "tcp/conns/11/remote"),
    r("web", "tcp/listeners/0"),
    r("web", "tcp/listeners/0/accept"),
    r("web", "tcp/conns/12"),
    r("web", "tcp/ready"),
    // UDP.
    w("db", "udp/bind", r#"{"port": 53}"#),
    w("db", "udp/bind", r#"{"port": 53}"#),
    w("db", "udp/bind", r#"{"port": 53, "addr": "nowhere"}"#),
    w("db", "udp/bind", "{}"),
    w("web", "udp/bind", r#"{"port": 0}"#),
    r("web", "udp/sockets/0"),
    r("db", "udp/sockets/0/ready/read"),
    r("db", "udp/sockets/0/ready/write"),
    r("db", "udp/ready"),
    r("db", "udp/ready/wait"),
    w(
        "web",
        "udp/sockets/0/send",
        r#"{"to": "db:53", "bytes": "q1"}"#,
    ),
    w(
        "web",
        "udp/sockets/0/send",
        r#"{"to": "database:53", "bytes": "q2"}"#,
    ),
    w(
        "web",
        "udp/sockets/0/send",
        r#"{"to": "db:53", "bytes": "q3"}"#,
    ),
    w(
        "web",
        "udp/sockets/0/send",
        r#"{"to": "nowhere:53", "bytes": "lost"}"#,
    ),
    w(
        "web",
        "udp/sockets/0/send",
        r#"{"to": "db:0", "bytes": "x"}"#,
    ),
    w("web", "udp/sockets/0/send", r#"{"to": "db:53"}"#),
    w(
        "web",
        "udp/sockets/0/send",
        r#"{"to": "db:53", "bytes": 5}"#,
    ),
    w("web", "udp/sockets/0/send", r#"{"bytes": "x"}"#),
    w(
        "web",
        "udp/sockets/0/send",
        r#"{"to": "db:53", "bytes": "x", "n": 1}"#,
    ),
    w("web", "udp/sockets/0/recv", "1"),
    w(
        "web",
        "udp/sockets/9/send",
        r#"{"to": "db:53", "bytes": "x"}"#,
    ),
    r("db", "udp/sockets/0"),
    r("db", "udp/ready"),
    r("db", "udp/ready/sockets/0/pending"),
    r("db", "udp/ready/wait"),
    r("db", "udp/sockets/0/ready/read"),
    r("db", "udp/sockets/0/recv"),
    r("db", "udp/sockets/0/recv"),
    r("db", "udp/sockets/0/recv"),
    r("db", "udp/ready"),
    w(
        "db",
        "udp/sockets/0/send",
        r#"{"to": "web:49163", "bytes": "reply"}"#,
    ),
    r("web", "udp/sockets/0/recv"),
    w("db", "udp/bind", r#"{"port": 54}"#),
    w("db", "udp/bind", r#"{"port": 55}"#),
    r("db", "udp/sockets"),
    w("db", "udp/sockets/0", "null"),
    r("db", "udp/sockets/0"),
    w("db", "udp/bind", r#"{"port": 55}"#),
    // A memory network: interfaces, scripted names, loopback.
    r("mem", "interfaces"),
    r("mem", "interfaces/eth0/addrs/0"),
    r("mem", "resolve"),
    r("mem", "resolve/db/addrs/0"),
    r("mem", "resolve/far"),
    r("mem", "resolve/DB"),
    r("mem", "policy"),
    w("mem", "tcp/listen", r#"{"port": 0, "addr": "10.0.0.2"}"#),
    r("mem", "tcp/listeners/0/local"),
    w("mem", "tcp/connect", r#"{"to": "db:49152"}"#),
    r("mem", "tcp/conns/0"),
    w("mem", "tcp/connect", r#"{"to": "far:49152"}"#),
    r("mem", "tcp/conns/1/reason"),
    w("mem", "tcp/connect", r#"{"to": "[::1]:49152"}"#),
    r("mem", "tcp/conns/2/remote"),
    r("mem", "tcp/listeners/0/accept"),
    r("mem", "tcp/listeners/0/accept"),
    r("mem", "tcp/conns/3/remote"),
];

/// Everything the script's views are, as the ops file declares them.
fn parity_header() -> serde_json::Value {
    serde_json::json!({
        "limits": serde_json::to_value(parity_limits()).unwrap(),
        "switch": [
            {"name": "web", "links": {"database": "db"}, "reserve": ["cache"]},
            {"name": "db"},
        ],
        "memory": {
            "interfaces": {"eth0": ["10.0.0.2"]},
            "names": {"db": ["10.0.0.2"], "far": ["10.9.9.9"]},
        },
    })
}

/// The ops file: the header and the script.
fn parity_ops_json() -> String {
    let ops: Vec<String> = OPS
        .iter()
        .map(|(view, op, path, data)| {
            let mut entry = serde_json::json!({"view": view, "op": op, "path": path});
            if let Some(data) = data {
                entry["data"] = serde_json::Value::from(*data);
            }
            canonical(&entry)
        })
        .collect();
    format!(
        "{{\"header\":{},\n\"ops\":[\n{}\n]}}\n",
        canonical(&parity_header()),
        ops.join(",\n")
    )
}

/// An error as the fixture holds it: the transcript's kind label and
/// message (a typed not-found holds its path instead).
fn failed(error: &Error) -> serde_json::Value {
    let kind = ErrorKind::of(error).label();
    let message = match error {
        Error::NotFound { path } => {
            return serde_json::json!({"failed": {"kind": kind, "message": "", "path": path.to_string()}})
        }
        Error::PermissionDenied { message }
        | Error::Conflict { message }
        | Error::InvalidArgument { message }
        | Error::Overloaded { message }
        | Error::DeadlineExceeded { message }
        | Error::ResourceLimit { message }
        | Error::Cancelled { message } => message.clone(),
        other => other.to_string(),
    };
    serde_json::json!({"failed": {"kind": kind, "message": message}})
}

/// A found value as the fixture holds it: its canonical tagged form
/// (`C1`), so byte strings and number kinds are exact.
fn found(value: &Value) -> serde_json::Value {
    let tagged = ValueJsonCodec.encode(value, &Format::VALUE_JSON).unwrap();
    serde_json::json!({"found": String::from_utf8(tagged.to_vec()).unwrap()})
}

enum View {
    Endpoint(SwitchEndpoint),
    Memory(MemoryNetwork),
}

impl View {
    fn read(&mut self, path: &Path) -> Poll<Result<Option<Record>, Error>> {
        match self {
            View::Endpoint(e) => poll_once(e.read_detached(path)),
            View::Memory(m) => poll_once(m.read_detached(path)),
        }
    }

    fn write(&mut self, path: &Path, value: Value) -> Poll<Result<Path, Error>> {
        match self {
            View::Endpoint(e) => poll_once(e.write_detached(path, Record::parsed(value))),
            View::Memory(m) => poll_once(m.write_detached(path, Record::parsed(value))),
        }
    }
}

/// Run the script against the crate's providers: one canonical line per
/// operation, `{view, op, path, answer}`. A `ready` read that would park
/// answers `"pending"` (it is polled once, never awaited).
fn parity_answers() -> String {
    let switch = Switch::with_limits(parity_limits());
    let web = switch.endpoint("web").unwrap();
    web.link("database", "db").unwrap();
    web.reserve(["cache"]).unwrap();
    let db = switch.endpoint("db").unwrap();
    let mem = MemoryNetwork::with_limits(parity_limits())
        .with_interface("eth0", ["10.0.0.2"])
        .with_name("db", ["10.0.0.2"])
        .with_name("far", ["10.9.9.9"]);
    let mut views = HashMap::from([
        ("web", View::Endpoint(web)),
        ("db", View::Endpoint(db)),
        ("mem", View::Memory(mem)),
    ]);
    let codec = MultiCodec::standard();
    let mut lines = String::new();
    for (name, op, path, data) in OPS {
        let view = views.get_mut(name).expect("a view of the script");
        let at = Path::parse(path).unwrap();
        let answer = if *op == "read" {
            match view.read(&at) {
                Poll::Pending => serde_json::Value::from("pending"),
                Poll::Ready(Ok(None)) => serde_json::Value::from("absent"),
                Poll::Ready(Ok(Some(record))) => found(&record.into_value(&NoCodec).unwrap()),
                Poll::Ready(Err(error)) => failed(&error),
            }
        } else {
            let payload = data.expect("a write's payload");
            let value = codec
                .decode(&Bytes::copy_from_slice(payload.as_bytes()), &Format::JSON)
                .unwrap();
            match view.write(&at, value) {
                Poll::Pending => serde_json::Value::from("pending"),
                Poll::Ready(Ok(wrote)) => serde_json::json!({"wrote": wrote.to_string()}),
                Poll::Ready(Err(error)) => failed(&error),
            }
        };
        let line = serde_json::json!({"view": name, "op": op, "path": path, "answer": answer});
        lines.push_str(&canonical(&line));
        lines.push('\n');
    }
    lines
}

/// Whether the fixtures are here: they live outside this crate's package
/// (in featherweight-runtime's tests), so an extracted `.crate` has none.
fn fixtures_present() -> bool {
    fixture_dirs()[0].exists()
}

#[test]
fn the_network_parity_fixture_is_current() {
    if !fixtures_present() {
        return;
    }
    assert_eq!(
        std::fs::read_to_string(native_fixture("net-parity-ops.json")).ok(),
        Some(parity_ops_json()),
        "net-parity-ops.json is stale: regenerate it (see this file's docs)"
    );
    assert_eq!(
        std::fs::read_to_string(native_fixture("net-parity.jsonl")).ok(),
        Some(parity_answers()),
        "net-parity.jsonl is not what the crate answers: regenerate it"
    );
}

/// Regenerates the schema module, the parity fixture and the native
/// recording of the networked probe (see this file's docs).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn regenerate() {
    std::fs::write(browser_dir().join("net-schema.ts"), schema_ts()).unwrap();
    publish("net-parity-ops.json", parity_ops_json().as_bytes());
    publish("net-parity.jsonl", parity_answers().as_bytes());
    regenerate_probe().await;
}

// ── The networked probe ──────────────────────────────────────────────

const PROBE: &str = r#"{
    "assembly": "cross-host",
    "blocks": {"probe": "probe.wasm"},
    "public": "probe",
    "imports": {"net": "the network"},
    "wiring": ["probe:/services/network -> $net"]
}"#;

/// A provider over one file in `fw --record`'s own format (tagged Value
/// JSON lines; plain spec 12 lines are read too), whatever the key.
fn file_provider(file: PathBuf) -> Arc<TranscriptProvider> {
    Arc::new(move |_| Ok(host_store(LogStore::open(JsonlFileBacking::new(&file))?)))
}

/// Run the probe (the committed wasm) under `mode`, its `$net` the live
/// grant (no publications, no outbound rules) or, replaying, unmounted —
/// as `fw run` and `fw --replay` provide it. Answers the probe's exit.
async fn run_probe(mode: TranscriptMode, replaying: bool) -> featherweight_runtime::BlockView {
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(
        native_fixture("net-probe.wasm"),
        dir.path().join("probe.wasm"),
    )
    .unwrap();
    let def = AssemblyDef::from_str(PROBE).unwrap();
    let net = if replaying {
        network::unmounted()
    } else {
        NetworkGrant::new(Vec::new(), Vec::new())
            .import(tokio::runtime::Handle::current(), &def, dir.path())
            .unwrap()
    };
    let runtime =
        Runtime::new(RuntimeConfig::new(tokio::runtime::Handle::current()).with_transcripts(mode));
    let assembly = runtime
        .instantiate(
            &def,
            HashMap::from([(network::IMPORT.to_string(), net)]),
            dir.path(),
        )
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), assembly.wait_public_terminal())
        .await
        .expect("the probe finished");
    assembly.shutdown(Duration::from_secs(5)).await;
    let cell = assembly.public_cell();
    assert_eq!(cell.state(), BlockState::Stopped, "{:?}", cell.last_error());
    cell
}

async fn regenerate_probe() {
    let wasm = wat::parse_file(native_fixture("net-probe.wat")).unwrap();
    publish("net-probe.wasm", &wasm);
    publish(
        "net-probe.wat",
        &std::fs::read(native_fixture("net-probe.wat")).unwrap(),
    );
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("recorded.jsonl");
    run_probe(TranscriptMode::Record(file_provider(file.clone())), false).await;
    publish("net-rust-recorded.jsonl", &std::fs::read(&file).unwrap());
}

/// Replay a committed recording of the probe with the network unmounted:
/// the probe must finish as it did when recorded.
async fn replay_probe(fixture: &str) {
    if !native_fixture(fixture).exists() {
        return;
    }
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("replayed.jsonl");
    std::fs::copy(native_fixture(fixture), &file).unwrap();
    run_probe(TranscriptMode::Replay(file_provider(file)), true).await;
}

/// The native recording replays here, as it does in the browser host.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_native_network_recording_replays_here() {
    replay_probe("net-rust-recorded.jsonl").await;
}

/// The browser host's recording of the probe (plain spec 12 lines)
/// replays here with the network unmounted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_browser_network_recording_replays_here() {
    replay_probe("net-js-recorded.jsonl").await;
}

/// A live run records exactly the committed native recording: the
/// probe's network answers are deterministic.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_native_network_recording_is_reproducible() {
    if !fixtures_present() {
        return;
    }
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("recorded.jsonl");
    run_probe(TranscriptMode::Record(file_provider(file.clone())), false).await;
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        std::fs::read_to_string(native_fixture("net-rust-recorded.jsonl")).unwrap(),
    );
}
