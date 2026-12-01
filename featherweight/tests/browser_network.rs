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
         /// The nodes of a fixed shape and their value fields\n\
         /// (`structfs_net::FIXED_NODES`).\n\
         export const FIXED_NODES: readonly (readonly [string, readonly string[]])[] = {};\n\
         \n\
         /// The `docs` node.\n\
         export const DOCS: Record<string, unknown> = {};\n\
         \n\
         /// `structfs_net::Limits::default()`.\n\
         export const LIMITS = {};\n\
         \n\
         /// `featherweight::network::block_limits()`: what `fw` bounds each\n\
         /// block's view by — the browser host's default for a granted view.\n\
         export const BLOCK_LIMITS = {};\n",
        pretty(&serde_json::Value::from(templates)),
        pretty(&serde_json::to_value(options).unwrap()),
        pretty(&serde_json::to_value(fields).unwrap()),
        pretty(&serde_json::to_value(structfs_net::FIXED_NODES).unwrap()),
        pretty(&json_of(&docs)),
        pretty(&serde_json::to_value(Limits::default()).unwrap()),
        pretty(&serde_json::to_value(network::block_limits()).unwrap()),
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
    r("web", "meta/resolve/type/ready"),
    r("web", "meta/resolve/class/ready/blocking"),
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
    // Outside the profile: refused, never absent.
    r("web", "tcp/wait"),
    r("web", "udp/ready/wait/100"),
    r("web", "resolve/db/ready/x"),
    r("web", "tcp/conns/0/rx"),
    r("web", "tcp/conns/0/ready"),
    r("web", "tcp/conns/0/ready/sideways"),
    r("web", "tcp/conns/0/options/nope"),
    r("web", "tcp/listeners/0/accept/x"),
    r("web", "udp/sockets/0/recv/from"),
    r("web", "udp/sockets/0/ready/both"),
    r("web", "tcp/ready/waits"),
    r("web", "tcp/conns/0/redy/read"),
    r("web", "tcp/listeners/0/accpet"),
    r("web", "resolve/db/raedy"),
    w("web", "tcp/ready/wait/x", "null"),
    w("web", "tcp/conns/0/redy", "1"),
    w("web", "tcp/conns/0/state", "1"),
    r("web", "tcp/conns/0/state"),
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
    // EOF read: the lens lists the read side no more; the write side
    // still counts, per the interest.
    r("web", "tcp/ready"),
    r("web", "tcp/conns/0/rx/10"),
    r("web", "tcp/ready"),
    r("web", "tcp/ready/wait"),
    r("web", "tcp/conns/0/ready/read"),
    w("web", "tcp/conns/0/interest", r#""both""#),
    r("web", "tcp/ready"),
    w("web", "tcp/conns/0/interest", r#""read""#),
    r("web", "tcp/ready/wait"),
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
    w("web", "tcp/conns/2/options/nodelay", "true"),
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

// ── The scenarios: waits, teardown, exhaustion, and fw's own views ───

/// One step of the scenario script.
#[derive(Clone, Copy)]
enum Step {
    /// An operation, as in the parity script.
    Op(Op),
    /// The same operation `n` times; the last answer is recorded.
    Repeat(usize, Op),
    /// Start a read that may park, under an id (nothing recorded).
    Wait(&'static str, &'static str, &'static str),
    /// The started read's answer by now — `pending` while it parks.
    Await(&'static str),
    /// `Await`, recording one field of the answer (a host client's
    /// address, which the host picks, is no part of the record).
    AwaitField(&'static str, &'static str),
    /// Release a view (every handle closed; parked waits fail).
    Release(&'static str),
    /// Drop a switch view: it leaves the switch, its handles closed.
    Drop(&'static str),
    /// A host client (the page, in the browser host) connects to the host
    /// address the view's guest port is published at.
    HostConnect(&'static str, &'static str, &'static str),
    /// The host client sends text.
    HostSend(&'static str, &'static str),
    /// An operation whose refusal is recorded by kind alone (its message
    /// is the host OS's: `Address already in use (os error …)`).
    KindOnly(Op),
}

use Step::{
    Await, AwaitField, Drop as DropView, HostConnect, HostSend, KindOnly, Op as Do, Release,
    Repeat, Wait,
};

/// The limits of `fw`'s grant, as the scenario's `fw` views have them: its
/// `block_limits()`, with two outbound connections (so the budget meets
/// the policy).
fn fw_limits() -> Limits {
    network::block_limits().with_conns(2)
}

/// The memory views' limits: `eph` holds every ephemeral port in UDP
/// sockets; `buf` has a buffer budget of a few handles.
fn eph_limits() -> Limits {
    Limits::default()
        .with_sockets(20_000)
        .with_datagram_bytes(1)
        .with_buffer_bytes(1 << 20)
}

fn buf_limits() -> Limits {
    Limits::default()
        .with_datagram_bytes(100)
        .with_stream_capacity(16)
        .with_backlog(1)
        .with_buffer_bytes(300)
}

/// Views `a` and `b` are endpoints of one switch (the parity limits);
/// `api` and `cache` are built as `fw` builds a block's `$net` —
/// `Resume(Union(switch endpoint, Policy(Edge)))`, the roster's names
/// reserved, `api` publishing guest port 80 (exposing 80 and 81) and
/// linking `store` to `cache`; `eph` and `buf` are memory networks.
const STEPS: &[Step] = &[
    // Parked waits, answered by the wait itself.
    Do(w("a", "tcp/listen", r#"{"port": 1}"#)),
    Wait("w1", "a", "tcp/listeners/0/ready"),
    Await("w1"),
    Do(w("b", "tcp/connect", r#"{"to": "a:1"}"#)),
    Await("w1"),
    Wait("w2", "a", "tcp/ready/wait"),
    Await("w2"),
    Do(r("a", "tcp/listeners/0/accept")),
    Wait("w3", "a", "tcp/conns/0/ready/read"),
    Await("w3"),
    Do(w("b", "tcp/conns/0/tx", r#""hi""#)),
    Await("w3"),
    Wait("w4", "a", "tcp/listeners/0/ready"),
    Do(w("a", "tcp/listeners/0", "null")),
    Await("w4"),
    Wait("w5", "a", "udp/ready/wait"),
    Wait("w6", "a", "tcp/conns/0/ready/write"),
    Release("a"),
    Await("w5"),
    Await("w6"),
    Do(r("b", "tcp/conns/0/state")),
    Do(r("b", "tcp/conns/0/rx/10")),
    // A listener closed with a connection pending: the connector resets.
    Do(w("a", "tcp/listen", r#"{"port": 2}"#)),
    Do(w("b", "tcp/connect", r#"{"to": "a:2"}"#)),
    Do(r("b", "tcp/conns/1/state")),
    Do(w("a", "tcp/listeners/1", "null")),
    Do(r("b", "tcp/conns/1/state")),
    Do(r("b", "tcp/conns/1/rx/10")),
    Do(w("b", "tcp/conns/1/tx", r#""x""#)),
    Do(r("b", "tcp/ready")),
    // An endpoint dropped mid-connection.
    Do(w("a", "tcp/listen", r#"{"port": 3}"#)),
    Do(w("b", "tcp/connect", r#"{"to": "a:3"}"#)),
    Do(r("a", "tcp/listeners/2/accept")),
    Do(w("a", "tcp/conns/1/tx", r#""last""#)),
    Wait("w7", "b", "tcp/conns/2/ready/read"),
    DropView("a"),
    Await("w7"),
    Do(r("b", "tcp/conns/2/rx/10")),
    Do(r("b", "tcp/conns/2/state")),
    Do(r("b", "tcp/conns/2/rx/10")),
    Do(w("b", "tcp/connect", r#"{"to": "a:3"}"#)),
    Do(r("b", "tcp/conns/3/reason")),
    // Every ephemeral port, then none.
    Repeat(16_384, w("eph", "udp/bind", r#"{"port": 0}"#)),
    Do(w("eph", "udp/bind", r#"{"port": 0}"#)),
    Do(r("eph", "udp/sockets/16383/local")),
    Do(w("eph", "udp/sockets/16383", "null")),
    Do(w("eph", "udp/bind", r#"{"port": 0}"#)),
    // The buffer budget.
    Do(w("buf", "udp/bind", r#"{"port": 1}"#)),
    Do(w("buf", "udp/bind", r#"{"port": 2}"#)),
    Do(w("buf", "udp/bind", r#"{"port": 3}"#)),
    Do(w("buf", "udp/bind", r#"{"port": 4}"#)),
    Do(w("buf", "tcp/listen", r#"{"port": 5}"#)),
    Do(w("buf", "udp/sockets/0", "null")),
    Do(w("buf", "tcp/listen", r#"{"port": 5}"#)),
    Do(w("buf", "tcp/connect", r#"{"to": "localhost:5"}"#)),
    // fw's views: the merged policy, publication, refusals and budgets.
    Do(r("api", "policy")),
    Do(r("cache", "policy")),
    Do(r("api", "policy/tcp/80")),
    Do(w("api", "policy", "{}")),
    Do(w("api", "tcp/listen", r#"{"port": 80}"#)),
    Do(w("api", "tcp/listen", r#"{"port": 81}"#)),
    Do(r("api", "tcp/listeners/0")),
    Do(r("api", "tcp/listeners/1/published")),
    Do(r("api", "tcp/listeners")),
    Do(w("api", "tcp/connect", r#"{"to": "example.com:443"}"#)),
    Do(w("api", "tcp/connect", r#"{"to": "10.0.0.1:5432"}"#)),
    Do(w("api", "tcp/connect", r#"{"to": "store:6379"}"#)),
    Do(r("api", "tcp/conns/0/state")),
    Do(r("api", "tcp/conns/0/reason")),
    Do(r("api", "tcp/conns/0/remote")),
    Do(w("api", "tcp/connect", r#"{"to": "later:1"}"#)),
    Do(r("api", "tcp/conns/1/reason")),
    Do(w("api", "tcp/connect", r#"{"to": "cache:1"}"#)),
    Do(w("api", "tcp/connect", r#"{"to": "example.com:443"}"#)),
    Do(w("api", "tcp/connect", r#"{"to": "example.com:0"}"#)),
    Do(r("api", "resolve/example")),
    Do(r("api", "resolve/later")),
    Do(r("api", "resolve/store")),
    Do(r("api", "resolve/api")),
    Do(r("api", "resolve/localhost")),
    Do(w("api", "udp/bind", r#"{"port": 0}"#)),
    Do(w(
        "api",
        "udp/sockets/0/send",
        r#"{"to": "example.com:53", "bytes": "q"}"#,
    )),
    Do(w(
        "api",
        "udp/sockets/0/send",
        r#"{"to": "cache:53", "bytes": "q"}"#,
    )),
    Do(r("api", "tcp/ready")),
    // Outside the profile, through every layer: refused, never absent.
    Do(r("api", "tcp/ready/wait/100")),
    Do(r("api", "nope")),
    Do(r("api", "tcp/conns/0/ready")),
    Do(r("api", "resolve/example/ready/x")),
    Do(r("api", "tcp/ready/waits")),
    Do(w("api", "tcp/ready/wait/100", "null")),
    Do(w("api", "tcp/conns/0/redy", "1")),
    // The host reaches the published port; the block accepts.
    HostConnect("h1", "api", "80"),
    HostConnect("h2", "api", "81"),
    Wait("w8", "api", "tcp/listeners/0/ready"),
    Await("w8"),
    Do(r("api", "tcp/listeners/0/accept")),
    Do(r("api", "tcp/conns/2/local")),
    Do(r("api", "tcp/conns/2/state")),
    Do(r("api", "tcp/conns/2/interest")),
    HostSend("h1", "hello"),
    Wait("w9", "api", "tcp/conns/2/ready/read"),
    AwaitField("w9", "readable"),
    Do(r("api", "tcp/conns/2/rx/100")),
    Do(w("api", "tcp/conns/2/tx", r#""back""#)),
    Do(w("api", "tcp/conns/2", "null")),
    Do(r("api", "tcp/conns")),
    // Pass-through listens (allow_unpublished): bound on the host as the
    // edge binds them — at their address, refused when another holds it.
    // `$P1` and `$P2` are host ports picked free at run time (the browser
    // host's tests use fixed ones); only `$P1`'s listen is a wildcard bind.
    Do(w("open", "tcp/listen", r#"{"port": $P1}"#)),
    Do(r("open", "tcp/listeners/0/published")),
    Do(w(
        "open",
        "tcp/listen",
        r#"{"port": $P2, "addr": "127.0.0.1"}"#,
    )),
    Do(r("open", "tcp/listeners/1/local")),
    Do(w(
        "open",
        "tcp/listen",
        r#"{"port": 47915, "addr": "open"}"#,
    )),
    Do(r("open", "tcp/listeners")),
    Do(r("open", "policy")),
    KindOnly(w("open2", "tcp/listen", r#"{"port": $P1}"#)),
    Do(r("open2", "tcp/listeners")),
    HostConnect("h3", "open", "$P1"),
    Wait("w10", "open", "tcp/listeners/0/ready"),
    Await("w10"),
    Do(r("open", "tcp/listeners/0/accept")),
    Do(r("open", "tcp/conns/0/local")),
    HostConnect("h4", "open", "$P2"),
    Wait("w11", "open", "tcp/listeners/1/ready"),
    Await("w11"),
    Do(r("open", "tcp/listeners/1/accept")),
    Do(r("open", "tcp/conns/1/local")),
];

fn step_json(step: &Step) -> serde_json::Value {
    let op = |(view, op, path, data): &Op| {
        let mut entry = serde_json::json!({"view": view, "op": op, "path": path});
        if let Some(data) = data {
            entry["data"] = serde_json::Value::from(*data);
        }
        entry
    };
    match step {
        Do(o) => op(o),
        Repeat(n, o) => {
            let mut entry = op(o);
            entry["repeat"] = serde_json::Value::from(*n);
            entry
        }
        KindOnly(o) => {
            let mut entry = op(o);
            entry["kind_only"] = serde_json::Value::Bool(true);
            entry
        }
        Wait(id, view, path) => {
            serde_json::json!({"op": "wait", "id": id, "view": view, "path": path})
        }
        Await(id) => serde_json::json!({"op": "await", "id": id}),
        AwaitField(id, field) => serde_json::json!({"op": "await", "id": id, "field": field}),
        Release(view) => serde_json::json!({"op": "release", "view": view}),
        DropView(view) => serde_json::json!({"op": "drop", "view": view}),
        HostConnect(id, view, guest) => {
            serde_json::json!({"op": "host-connect", "id": id, "view": view, "guest": guest})
        }
        HostSend(id, text) => serde_json::json!({"op": "host-send", "id": id, "data": text}),
    }
}

fn scenario_header() -> serde_json::Value {
    serde_json::json!({
        "limits": serde_json::to_value(parity_limits()).unwrap(),
        "switch": [{"name": "a"}, {"name": "b"}],
        "fw": {
            "limits": serde_json::to_value(fw_limits()).unwrap(),
            "roster": ROSTER,
            "blocks": [
                {"name": "api", "publish": [80], "expose": [80, 81], "links": {"store": "cache"}},
                {"name": "cache"},
                {"name": "open", "allow_unpublished": true},
                {"name": "open2", "allow_unpublished": true},
            ],
        },
        "memories": [
            {"name": "eph", "limits": serde_json::to_value(eph_limits()).unwrap()},
            {"name": "buf", "limits": serde_json::to_value(buf_limits()).unwrap()},
        ],
    })
}

fn scenario_ops_json() -> String {
    let steps: Vec<String> = STEPS.iter().map(|s| canonical(&step_json(s))).collect();
    format!(
        "{{\"header\":{},\n\"steps\":[\n{}\n]}}\n",
        canonical(&scenario_header()),
        steps.join(",\n")
    )
}

type FwView = structfs_net::Resume<
    structfs_net::Union<SwitchEndpoint, structfs_net::Policy<structfs_net::Edge>>,
>;

/// A scenario view: any provider, as one store.
enum AnyView {
    Endpoint(SwitchEndpoint),
    Memory(MemoryNetwork),
    Fw(FwView),
}

impl AnyView {
    fn read(&self, path: &Path) -> structfs_core_store::DetachedFuture<Option<Record>> {
        match self {
            AnyView::Endpoint(e) => e.clone().read_detached(path),
            AnyView::Memory(m) => m.clone().read_detached(path),
            AnyView::Fw(f) => f.clone().read_detached(path),
        }
    }

    fn write(&self, path: &Path, value: Value) -> structfs_core_store::DetachedFuture<Path> {
        match self {
            AnyView::Endpoint(e) => e.clone().write_detached(path, Record::parsed(value)),
            AnyView::Memory(m) => m.clone().write_detached(path, Record::parsed(value)),
            AnyView::Fw(f) => f.clone().write_detached(path, Record::parsed(value)),
        }
    }

    fn release(&self) {
        use structfs_net::Release as _;
        match self {
            AnyView::Endpoint(e) => e.release(),
            AnyView::Memory(m) => m.release(),
            AnyView::Fw(f) => f.release(),
        }
    }
}

/// The scenario's `fw` roster: every block name of its assembly.
const ROSTER: [&str; 5] = ["api", "cache", "later", "open", "open2"];

/// The `fw` blocks whose unpublished listens pass through to the host
/// (`allow_unpublished`); their listens bind real host ports, so the
/// scenario's are high ones, assumed free.
const PASS_THROUGH: [&str; 2] = ["open", "open2"];

/// `fw`'s view of block `name` (featherweight/src/network.rs `import`):
/// its host publications at `published` (guest → host address).
fn fw_view(switch: &Switch, name: &str, published: &[(u16, String)]) -> FwView {
    use structfs_net::{Edge, EdgeConfig, LookupPool, Policy, PolicyConfig, Resume, Union};
    let limits = fw_limits();
    let budget = structfs_net::BufferBudget::new(limits.buffer_bytes);
    let endpoint = switch.budgeted_endpoint("", name, budget.clone()).unwrap();
    let roster = ROSTER;
    if name == "api" {
        endpoint.link("store", "cache").unwrap();
    }
    endpoint.reserve(roster).unwrap();
    let edge = Edge::with_config(
        tokio::runtime::Handle::current(),
        EdgeConfig::default()
            .without_host_loopback()
            .with_limits(limits.clone())
            .with_lookup_pool(LookupPool::new(network::LOOKUPS, network::lookup_share(2)))
            .with_lookup_key(name)
            .with_buffer_budget(budget.clone()),
    );
    let mut config = PolicyConfig::new().guest_addr(name);
    for (guest, host) in published {
        config = config.publish(*guest, host.clone());
    }
    if name == "api" {
        config = config.expose(80).expose(81);
    }
    if PASS_THROUGH.contains(&name) {
        config = config.allow_unpublished(true);
    }
    for reserved in roster {
        config = config.reserve(reserved);
    }
    let policy = Policy::from_config(edge, &config)
        .unwrap()
        .limits(limits)
        .buffer_budget(budget)
        .ephemeral_ports(endpoint.ephemeral_ports());
    Resume::new(Union::new(endpoint, policy))
}

/// A host port nothing listens on.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The answer an operation's outcome records.
fn read_answer(outcome: Result<Option<Record>, Error>) -> serde_json::Value {
    match outcome {
        Ok(None) => serde_json::Value::from("absent"),
        Ok(Some(record)) => found(&record.into_value(&NoCodec).unwrap()),
        Err(error) => failed(&error),
    }
}

/// Run the scenarios against the crate's providers (and `fw`'s own
/// views): one canonical line per step.
async fn scenario_answers() -> String {
    use tokio::io::AsyncWriteExt;
    let ports = Ports::pick();
    let switch = Switch::with_limits(parity_limits());
    let fw_switch = Switch::with_limits(fw_limits());
    let api_host = format!("127.0.0.1:{}", free_port());
    let mut views: HashMap<&str, AnyView> = HashMap::from([
        ("a", AnyView::Endpoint(switch.endpoint("a").unwrap())),
        ("b", AnyView::Endpoint(switch.endpoint("b").unwrap())),
        (
            "api",
            AnyView::Fw(fw_view(&fw_switch, "api", &[(80, api_host.clone())])),
        ),
        ("cache", AnyView::Fw(fw_view(&fw_switch, "cache", &[]))),
        ("open", AnyView::Fw(fw_view(&fw_switch, "open", &[]))),
        ("open2", AnyView::Fw(fw_view(&fw_switch, "open2", &[]))),
        (
            "eph",
            AnyView::Memory(MemoryNetwork::with_limits(eph_limits())),
        ),
        (
            "buf",
            AnyView::Memory(MemoryNetwork::with_limits(buf_limits())),
        ),
    ]);
    let codec = MultiCodec::standard();
    let decode = |data: &str| {
        codec
            .decode(&Bytes::copy_from_slice(data.as_bytes()), &Format::JSON)
            .unwrap()
    };
    type Started = (
        structfs_core_store::DetachedFuture<Option<Record>>,
        Poll<Result<Option<Record>, Error>>,
    );
    let mut waits: HashMap<&str, Started> = HashMap::new();
    let mut hosts: HashMap<&str, tokio::net::TcpStream> = HashMap::new();
    let mut lines = String::new();
    for step in STEPS {
        let mut line = step_json(step);
        line.as_object_mut().unwrap().remove("data");
        let answer = match step {
            Do((name, op, path, data))
            | Repeat(_, (name, op, path, data))
            | KindOnly((name, op, path, data)) => {
                let times = if let Repeat(n, _) = step { *n } else { 1 };
                let view = &views[name];
                let at = Path::parse(path).unwrap();
                let mut answer = serde_json::Value::Null;
                for _ in 0..times {
                    let parks = structfs_net::template_of(&at).is_some_and(|t| t.blocking);
                    answer = if *op == "read" && parks {
                        // Polled once: a `ready` read that would park
                        // answers `pending` (scenarios wait explicitly).
                        match poll_once(view.read(&at)) {
                            Poll::Pending => serde_json::Value::from("pending"),
                            Poll::Ready(outcome) => read_answer(outcome),
                        }
                    } else if *op == "read" {
                        // Never parks, but a union's may take a turn.
                        match tokio::time::timeout(Duration::from_secs(5), view.read(&at)).await {
                            Err(_) => serde_json::Value::from("pending"),
                            Ok(outcome) => read_answer(outcome),
                        }
                    } else {
                        let value = decode(&ports.substitute(data.expect("a write's payload")));
                        match tokio::time::timeout(Duration::from_secs(5), view.write(&at, value))
                            .await
                        {
                            Err(_) => serde_json::Value::from("pending"),
                            Ok(Ok(wrote)) => serde_json::json!({"wrote": wrote.to_string()}),
                            Ok(Err(error)) => failed(&error),
                        }
                    };
                }
                if let (KindOnly(_), Some(kind)) = (step, answer.pointer("/failed/kind").cloned()) {
                    answer = serde_json::json!({"failed": {"kind": kind}});
                }
                answer
            }
            Wait(id, name, path) => {
                // Polled once now, so the wait parks on what holds now
                // (a handle closed later fails it, never reads absent).
                let mut read = views[name].read(&Path::parse(path).unwrap());
                let first = poll_once(&mut read);
                waits.insert(id, (read, first));
                serde_json::Value::from("started")
            }
            Await(id) | AwaitField(id, _) => {
                let (mut read, first) = waits.remove(id).expect("a started wait");
                let outcome = match first {
                    Poll::Ready(outcome) => Some(outcome),
                    Poll::Pending => tokio::time::timeout(Duration::from_millis(300), &mut read)
                        .await
                        .ok(),
                };
                match (outcome, step) {
                    (None, _) => {
                        waits.insert(id, (read, Poll::Pending));
                        serde_json::Value::from("pending")
                    }
                    (Some(Ok(Some(record))), AwaitField(_, field)) => {
                        let value = record.into_value(&NoCodec).unwrap();
                        match value.get(&Path::parse(field).unwrap()) {
                            Some(field) => found(field),
                            None => serde_json::Value::from("absent"),
                        }
                    }
                    (Some(outcome), _) => read_answer(outcome),
                }
            }
            Release(name) => {
                views[name].release();
                serde_json::Value::from("done")
            }
            DropView(name) => {
                views.remove(name);
                serde_json::Value::from("done")
            }
            HostConnect(id, name, guest) => {
                // A published port at its host address; a pass-through
                // listen at its own port; anything else at a port nothing
                // holds.
                let guest = ports.substitute(guest);
                let to = if guest == "80" && *name == "api" {
                    api_host.clone()
                } else if PASS_THROUGH.contains(name) {
                    format!("127.0.0.1:{guest}")
                } else {
                    format!("127.0.0.1:{}", free_port())
                };
                match tokio::net::TcpStream::connect(&to).await {
                    Ok(stream) => {
                        hosts.insert(id, stream);
                        serde_json::Value::from("connected")
                    }
                    Err(_) => serde_json::Value::from("refused"),
                }
            }
            HostSend(id, text) => {
                hosts
                    .get_mut(id)
                    .expect("a host connection")
                    .write_all(text.as_bytes())
                    .await
                    .unwrap();
                serde_json::Value::from("sent")
            }
        };
        line["answer"] = answer;
        lines.push_str(&ports.symbolize(&canonical(&line)));
        lines.push('\n');
    }
    lines
}

/// The scenario's host ports: picked free at run time, written `$P1` and
/// `$P2` in the script and in what it records.
struct Ports {
    p1: u16,
    p2: u16,
}

impl Ports {
    /// Two ports free now — `$P1` on every address (its listen is the one
    /// wildcard bind), `$P2` on loopback — clear of the switch's ephemeral
    /// ports, which the answers also hold.
    fn pick() -> Self {
        let pick = |addr: &str| loop {
            let port = std::net::TcpListener::bind(addr)
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            if !(49_152..=50_000).contains(&port) {
                return port;
            }
        };
        let p1 = pick("0.0.0.0:0");
        let p2 = loop {
            let port = pick("127.0.0.1:0");
            if port != p1 {
                break port;
            }
        };
        Self { p1, p2 }
    }

    fn substitute(&self, text: &str) -> String {
        text.replace("$P1", &self.p1.to_string())
            .replace("$P2", &self.p2.to_string())
    }

    /// A recorded line with the ports back as symbols (they appear in
    /// addresses: `…:{port}` closing a string).
    fn symbolize(&self, line: &str) -> String {
        line.replace(&format!(":{}\\\"", self.p1), ":$P1\\\"")
            .replace(&format!(":{}\\\"", self.p2), ":$P2\\\"")
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_network_scenarios_are_current() {
    if !fixtures_present() {
        return;
    }
    assert_eq!(
        std::fs::read_to_string(native_fixture("net-scenarios-ops.json")).ok(),
        Some(scenario_ops_json()),
        "net-scenarios-ops.json is stale: regenerate it (see this file's docs)"
    );
    let expected = std::fs::read_to_string(native_fixture("net-scenarios.jsonl"))
        .expect("net-scenarios.jsonl: regenerate it");
    let got = scenario_answers().await;
    let Some((line, want, have)) = first_difference(&expected, &got) else {
        return;
    };
    // A port picked free can be taken before it is bound: that one
    // mismatch earns a retry with other ports; any other fails at once.
    assert!(
        bind_raced(&want, &have),
        "net-scenarios.jsonl is not what the crate answers (regenerate it); \
         first difference at line {line}:\n  recorded: {want}\n  answered: {have}"
    );
    eprintln!("a scenario port was taken before it was bound; retrying with other ports");
    let got = scenario_answers().await;
    if let Some((line, want, have)) = first_difference(&expected, &got) {
        panic!(
            "net-scenarios.jsonl is not what the crate answers (regenerate it); \
             first difference at line {line}:\n  recorded: {want}\n  answered: {have}"
        );
    }
}

/// The first line (1-based) where `want` and `got` differ, with both lines
/// (empty past an end).
fn first_difference(want: &str, got: &str) -> Option<(usize, String, String)> {
    let (mut w, mut g) = (want.lines(), got.lines());
    for line in 1.. {
        match (w.next(), g.next()) {
            (None, None) => return None,
            (a, b) if a == b => continue,
            (a, b) => {
                let text = |l: Option<&str>| l.unwrap_or_default().to_string();
                return Some((line, text(a), text(b)));
            }
        }
    }
    unreachable!()
}

/// Whether a recorded success became a bind finding its host port in use
/// (`Conflict`, "address in use") — the run's port race, not a change.
fn bind_raced(want: &str, have: &str) -> bool {
    let parse = |line: &str| serde_json::from_str::<serde_json::Value>(line).ok();
    let (Some(want), Some(have)) = (parse(want), parse(have)) else {
        return false;
    };
    let conflict = have.pointer("/answer/failed/kind").and_then(|k| k.as_str()) == Some("conflict");
    let in_use = have
        .pointer("/answer/failed/message")
        .and_then(|m| m.as_str())
        .is_none_or(|m| m.to_ascii_lowercase().contains("in use"));
    want.get("op") == Some(&serde_json::Value::from("write"))
        && want.pointer("/answer/wrote").is_some()
        && want.get("path") == have.get("path")
        && conflict
        && in_use
}

#[test]
fn only_a_bind_port_race_earns_a_scenario_retry() {
    let wrote =
        r#"{"answer":{"wrote":"tcp/listeners/0"},"op":"write","path":"tcp/listen","view":"a"}"#;
    let in_use = r#"{"answer":{"failed":{"kind":"conflict","message":"Address already in use (os error 48)"}},"op":"write","path":"tcp/listen","view":"a"}"#;
    let other = r#"{"answer":{"failed":{"kind":"conflict","message":"name taken"}},"op":"write","path":"tcp/listen","view":"a"}"#;
    let refused =
        r#"{"answer":{"failed":{"kind":"refused"}},"op":"write","path":"tcp/listen","view":"a"}"#;
    assert!(bind_raced(wrote, in_use));
    assert!(!bind_raced(wrote, other));
    assert!(!bind_raced(wrote, refused));
    assert!(
        !bind_raced(in_use, wrote),
        "a recorded failure is never the race"
    );
    assert_eq!(first_difference("a\nb\n", "a\nb\n"), None);
    assert_eq!(
        first_difference("a\nb\n", "a\nc\n"),
        Some((2, "b".into(), "c".into()))
    );
    assert_eq!(
        first_difference("a\n", "a\nb\n"),
        Some((2, String::new(), "b".into()))
    );
}

// ── Key addressing: Namecode ─────────────────────────────────────────

/// Strings whose addresses the browser host's Namecode port must agree on.
const NAMECODE_CORPUS: &[&str] = &[
    "",
    "_",
    "foo",
    "foo bar",
    "hello world",
    "my-account",
    "_N_foo",
    "_N_helloworld__fa0b",
    "café",
    "a/b",
    "tcp/conns/{id}",
    "123",
    "0",
    "x__y",
    "a___",
    "日本語",
    "💡idea",
    "db.internal",
    "Ünïcode ✓",
    "__init__",
    "a_",
    "-",
    "a  b",
    "\u{0}",
    "tab\there",
];

/// Components that may or may not address a key.
const NAMECODE_COMPONENTS: &[&str] = &[
    "plain",
    "_N_plain",
    "_N___",
    "_N_helloworld__FA0B",
    "_N_a-b",
    "_N_",
    "_N_helloworld__fa0b",
];

/// `namecode-parity.json`: the corpus's addresses (`PathComponent::encode`),
/// what components address (`PathComponent::key_of`), and reads through
/// encoded keys on a MemoryNetwork — every `meta` and `docs/paths` key
/// read back at its address (read consistency over the encoded keys),
/// and names that need Namecode resolved.
fn namecode_fixture() -> String {
    use structfs_core_store::PathComponent;
    let corpus: Vec<serde_json::Value> = NAMECODE_CORPUS
        .iter()
        .map(|s| serde_json::json!([s, PathComponent::encode(s).as_str()]))
        .collect();
    let components: Vec<serde_json::Value> = NAMECODE_COMPONENTS
        .iter()
        .chain(
            NAMECODE_CORPUS
                .iter()
                .map(|s| {
                    Box::leak(
                        PathComponent::encode(s)
                            .as_str()
                            .to_string()
                            .into_boxed_str(),
                    ) as &str
                })
                .collect::<Vec<_>>()
                .iter(),
        )
        .map(|c| serde_json::json!([c, PathComponent::key_of(c).map(|k| k.to_string())]))
        .collect();
    let mut net = MemoryNetwork::new()
        .with_name("db.internal", ["10.0.0.9"])
        .with_name("Ünïcode ✓", ["10.0.0.10"]);
    let mut paths: Vec<String> = Vec::new();
    for listing in ["meta", "docs/paths"] {
        if let Some(Value::Map(keys)) = read_now(&mut net, listing) {
            for (key, value) in keys {
                let at = format!("{listing}/{}", PathComponent::encode(&key).as_str());
                // Read consistency: the key reads back at its address.
                assert_eq!(read_now(&mut net, &at), Some(value), "{at}");
                paths.push(at);
            }
        }
    }
    for name in ["db.internal", "Ünïcode ✓", "DB.INTERNAL", "nowhere.example"] {
        let at = PathComponent::encode(name);
        paths.push(format!("resolve/{}", at.as_str()));
        paths.push(format!("resolve/{}/ready", at.as_str()));
    }
    paths.push(format!(
        "meta/{}/blocking",
        PathComponent::encode("tcp/ready/wait").as_str()
    ));
    paths.push("meta/_N_plain".to_string());
    paths.push("resolve".to_string());
    let reads: Vec<serde_json::Value> = paths
        .iter()
        .map(|path| {
            let answer = match read_now(&mut net, path) {
                Some(value) => found(&value),
                None => serde_json::Value::from("absent"),
            };
            serde_json::json!([path, answer])
        })
        .collect();
    let lines =
        |items: &[serde_json::Value]| items.iter().map(canonical).collect::<Vec<_>>().join(",\n");
    format!(
        "{{\"corpus\":[\n{}\n],\n\"components\":[\n{}\n],\n\"reads\":[\n{}\n]}}\n",
        lines(&corpus),
        lines(&components),
        lines(&reads)
    )
}

#[test]
fn the_namecode_fixture_is_current() {
    if !fixtures_present() {
        return;
    }
    assert_eq!(
        std::fs::read_to_string(native_fixture("namecode-parity.json")).ok(),
        Some(namecode_fixture()),
        "namecode-parity.json is stale: regenerate it (see this file's docs)"
    );
}

/// Regenerates the schema module, the parity and scenario fixtures and
/// the native recording of the networked probe (see this file's docs).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn regenerate() {
    std::fs::write(browser_dir().join("net-schema.ts"), schema_ts()).unwrap();
    publish("net-parity-ops.json", parity_ops_json().as_bytes());
    publish("net-parity.jsonl", parity_answers().as_bytes());
    publish("net-scenarios-ops.json", scenario_ops_json().as_bytes());
    publish("net-scenarios.jsonl", scenario_answers().await.as_bytes());
    publish("namecode-parity.json", namecode_fixture().as_bytes());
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
    let cell = run_probe(TranscriptMode::Replay(file_provider(file)), true).await;
    assert_eq!(
        cell.exit_code(),
        0,
        "the probe's operations answered as recorded"
    );
}

/// Seek a committed recording of the probe to `horizon` operations, then
/// run on live under the grant: its exit code.
async fn seek_probe(fixture: &str, horizon: u64) -> Option<i64> {
    if !native_fixture(fixture).exists() {
        return None;
    }
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("sought.jsonl");
    std::fs::copy(native_fixture(fixture), &file).unwrap();
    let mode = TranscriptMode::Seek {
        provider: file_provider(file),
        to: Arc::new(move |_: &str| Some(horizon)),
    };
    Some(run_probe(mode, false).await.exit_code())
}

/// A seek past `tcp/listen` hands off to the resumable view: the listener
/// is re-bound at its port under its id and the probe runs on (exit 0).
/// Past the connect and the watch (3 operations), the connection reads
/// reset and the re-armed watch fires at once; the probe's accept then
/// finds nothing, so its 6th operation answers otherwise (exit 6). The
/// browser host's tests seek both recordings to the same horizons and
/// must exit the same way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn seeks_of_either_recording_hand_off_as_the_browser_host_does() {
    for fixture in ["net-rust-recorded.jsonl", "net-js-recorded.jsonl"] {
        for (horizon, exit) in [(1, 0), (3, 6)] {
            if let Some(code) = seek_probe(fixture, horizon).await {
                assert_eq!(code, exit, "{fixture} sought to {horizon}");
            }
        }
    }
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
