//! Certify a `structfs.network` provider.
//!
//! [`check_network`] runs every check against a provider under test: the
//! `server` (where listeners and sockets are opened) and a `client` (where
//! connections start), which may be clones of one store. [`Target`] says how
//! the client names the server. Each check panics with a description of the
//! violation; await them from a test on any executor.
//!
//! The checks wait only through the profile's own `ready` paths, so they
//! need no timers, and work against providers whose transport runs
//! elsewhere (the host edge). They leave nothing open behind them.
//!
//! What is certified:
//!
//! - the skeleton, `docs` and `meta` (every descriptor well-formed; action
//!   paths read as their descriptor; `ready` paths blocking and not
//!   consuming; `accept`, `rx`, `recv` consuming and not blocking);
//! - self-description ([`check_self_description`]): `meta` describes every
//!   template of [`TEMPLATES`], by key and by concrete path, with the
//!   `blocking`, `consuming` and `class` spec 15 declares; and a read or
//!   write of a path outside the profile ([`outside_paths`]) is
//!   `InvalidArgument` rather than absent (`meta` lists templates; a path
//!   beneath a node no template covers reads inside the node's value);
//! - store conventions: listings are maps of canonical decimal id →
//!   Reference, a null write closes a handle and is a no-op on an unknown
//!   one, a live handle is not overwritten, a non-canonical id names
//!   nothing, read-only paths refuse writes, and the whole tree is
//!   read-consistent (`structfs_core_store::conformance::check_read_consistency`,
//!   through [`BlockingReader`]);
//! - `policy` ([`check_policy`]): read-only, a non-blocking `input`, a
//!   map whatever it holds;
//! - nothing parks outside `ready`, and a `tcp/connect` answers on its
//!   first poll;
//! - the aggregate lenses (`tcp/ready`, `udp/ready`): exactly the handles
//!   with something to do, connections by their `interest` (an EOF until
//!   it is read, then not for reading: a wait parks); `*/ready/wait`
//!   parks until they list something;
//! - the connect state machine (`connecting` → `open`, `failed` with reason
//!   `refused`), data in both directions, half-close and EOF, graceful
//!   close;
//! - the error taxonomy (`InvalidArgument`, `Conflict`, `Overloaded`,
//!   `NotFound`, `PermissionDenied`);
//! - the listener budget (`ResourceLimit`), when [`Target::listener_budget`]
//!   is set;
//! - UDP send, receive and reply.

use std::task::Poll;

use structfs_core_store::{
    DetachedReader, DetachedStore, DetachedWriter, Error, NoCodec, Path, PathComponent, Reader,
    Record, Reference, Value,
};

use crate::schema::{map, Endpoint, FIXED_NODES, TEMPLATES};
use crate::util::{block_on, poll_once};

/// How a run reaches the provider under test.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Target {
    /// The host the client names to reach the server (`127.0.0.1`, `web`).
    pub host: String,
    /// The `addr` the server listens and binds on; `None` omits it.
    pub addr: Option<String>,
    /// The server's listener budget; `None` skips [`check_listener_budget`].
    pub listener_budget: Option<usize>,
    /// A port on the target host that refuses connections and stays that
    /// way for the run (a host socket bound but not listening, held by the
    /// caller); `None` makes [`check_refused`] close a listener and connect
    /// to its port — deterministic only where nothing else can take the
    /// port meanwhile (in-process providers).
    pub refused_port: Option<u16>,
}

impl Target {
    /// Reach the server as `host`, listening on every address.
    pub fn new(host: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            addr: None,
            listener_budget: None,
            refused_port: None,
        }
    }

    /// Check refusal against `port`, which the caller keeps refusing (see
    /// [`refused_port`](Self::refused_port)).
    #[must_use]
    pub fn with_refused_port(mut self, port: u16) -> Self {
        self.refused_port = Some(port);
        self
    }

    /// Listen and bind on `addr`.
    #[must_use]
    pub fn with_addr(mut self, addr: impl Into<String>) -> Self {
        self.addr = Some(addr.into());
        self
    }

    /// Check that the server refuses listener `budget + 1`.
    #[must_use]
    pub fn with_listener_budget(mut self, budget: usize) -> Self {
        self.listener_budget = Some(budget);
        self
    }

    fn open(&self, port: u16) -> Value {
        let mut request = map([("port", Value::from(port as i64))]);
        if let (Some(addr), Value::Map(fields)) = (&self.addr, &mut request) {
            fields.insert("addr".into(), Value::from(addr.as_str()));
        }
        request
    }

    fn to(&self, port: u16) -> Value {
        Value::from(Endpoint::new(self.host.clone(), port).to_string())
    }
}

/// A sync [`Reader`] over a detached store, for the core read-consistency
/// check. Each read is driven with [`block_on`]; every non-parking read of
/// this crate's providers completes on its first poll.
pub struct BlockingReader<S>(std::sync::Mutex<S>);

impl<S> BlockingReader<S> {
    /// Read `store` synchronously.
    pub fn new(store: S) -> Self {
        Self(std::sync::Mutex::new(store))
    }
}

impl<S: DetachedReader> Reader for BlockingReader<S> {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        let store = self.0.get_mut().unwrap_or_else(|e| e.into_inner());
        block_on(store.read_detached(from))
    }
}

/// Run every check (see the module docs).
pub async fn check_network<S, C>(server: &S, client: &C, target: &Target)
where
    S: DetachedStore + Clone,
    C: DetachedStore + Clone,
{
    check_skeleton(server).await;
    check_skeleton(client).await;
    check_connect_and_data(server, client, target).await;
    check_half_close(server, client, target).await;
    check_graceful_close(server, client, target).await;
    check_refused(server, client, target).await;
    check_errors(server, client, target).await;
    check_nothing_parks(server, client, target).await;
    check_aggregate_readiness(server, client, target).await;
    check_udp(server, client, target).await;
    check_listings_and_read_consistency(server, client, target).await;
    if let Some(budget) = target.listener_budget {
        check_listener_budget(server, target, budget).await;
    }
}

// ── Helpers ─────────────────────────────────────────────────────────

fn at(text: &str) -> Path {
    Path::parse(text).unwrap_or_else(|e| panic!("bad path {text}: {e}"))
}

async fn try_read<S: DetachedReader + ?Sized>(
    s: &mut S,
    path: &str,
) -> Result<Option<Value>, Error> {
    match s.read_detached(&at(path)).await? {
        Some(record) => record.into_value(&NoCodec).map(Some),
        None => Ok(None),
    }
}

async fn read<S: DetachedReader + ?Sized>(s: &mut S, path: &str) -> Option<Value> {
    try_read(s, path)
        .await
        .unwrap_or_else(|e| panic!("read {path} failed: {e}"))
}

async fn write<S: DetachedWriter>(s: &mut S, path: &str, value: Value) -> Result<Path, Error> {
    s.write_detached(&at(path), Record::parsed(value)).await
}

async fn must_write<S: DetachedWriter>(s: &mut S, path: &str, value: Value) -> Path {
    write(s, path, value)
        .await
        .unwrap_or_else(|e| panic!("write {path} failed: {e}"))
}

fn assert_err(result: Result<impl std::fmt::Debug, Error>, expected: &str, what: &str) {
    let ok = match &result {
        Err(Error::InvalidArgument { .. }) => expected == "InvalidArgument",
        Err(Error::Conflict { .. }) => expected == "Conflict",
        Err(Error::PermissionDenied { .. }) => expected == "PermissionDenied",
        Err(Error::ResourceLimit { .. }) => expected == "ResourceLimit",
        Err(Error::Overloaded { .. }) => expected == "Overloaded",
        Err(Error::NotFound { .. }) => expected == "NotFound",
        _ => false,
    };
    assert!(ok, "{what} must fail {expected}, got {result:?}");
}

fn string(value: Option<Value>, what: &str) -> String {
    match value {
        Some(Value::String(s)) => s,
        other => panic!("{what} must be a string, got {other:?}"),
    }
}

async fn state<S: DetachedReader>(s: &mut S, conn: &Path) -> String {
    string(read(s, &format!("{conn}/state")).await, "state")
}

/// Listen on a free port: the listener path and the port.
async fn listen<S: DetachedStore>(server: &mut S, target: &Target) -> (Path, u16) {
    let listener = must_write(server, "tcp/listen", target.open(0)).await;
    let local = string(read(server, &format!("{listener}/local")).await, "local");
    let port = Endpoint::parse(&local)
        .unwrap_or_else(|e| panic!("listener local {local} must be host:port: {e}"))
        .port;
    assert_ne!(port, 0, "a port-0 listen must report the port it got");
    (listener, port)
}

/// Await `ready/write` on a connection, then return its state.
async fn settle<S: DetachedStore>(client: &mut S, conn: &Path) -> String {
    read(client, &format!("{conn}/ready/write"))
        .await
        .unwrap_or_else(|| panic!("{conn}/ready/write must answer the node"));
    state(client, conn).await
}

/// Accept the next connection, parking on `ready` first.
async fn accept<S: DetachedStore>(server: &mut S, listener: &Path) -> Path {
    read(server, &format!("{listener}/ready")).await;
    let link = read(server, &format!("{listener}/accept"))
        .await
        .unwrap_or_else(|| panic!("{listener}/accept must yield after ready"));
    let reference = Reference::from_value(&link)
        .unwrap_or_else(|| panic!("accept must answer a Reference, got {link:?}"));
    let conn = at(&reference.path);
    assert!(
        conn.len() == 3 && &conn[0] == "tcp" && &conn[1] == "conns",
        "accept must link to tcp/conns/{{id}}, got {conn}"
    );
    conn
}

/// A listener and a connected pair: (listener, server conn, client conn).
async fn established<S: DetachedStore, C: DetachedStore>(
    server: &mut S,
    client: &mut C,
    target: &Target,
) -> (Path, Path, Path) {
    let (listener, port) = listen(server, target).await;
    let conn = must_write(client, "tcp/connect", map([("to", target.to(port))])).await;
    let first = state(client, &conn).await;
    assert!(
        first == "connecting" || first == "open",
        "a new connection is connecting or open, got {first}"
    );
    assert_eq!(settle(client, &conn).await, "open", "connect must open");
    let accepted = accept(server, &listener).await;
    (listener, accepted, conn)
}

/// Receive exactly `n` bytes, parking on `ready/read` between reads.
async fn recv_exact<S: DetachedStore>(s: &mut S, conn: &Path, n: usize) -> Vec<u8> {
    let mut got = Vec::new();
    while got.len() < n {
        match read(s, &format!("{conn}/rx/{}", n - got.len())).await {
            Some(Value::Bytes(bytes)) if bytes.is_empty() => {
                panic!("EOF after {} of {n} bytes on {conn}", got.len())
            }
            Some(Value::Bytes(bytes)) => got.extend(bytes),
            None => {
                read(s, &format!("{conn}/ready/read")).await;
            }
            Some(other) => panic!("rx must answer Bytes, got {other:?}"),
        }
    }
    got
}

/// Read until EOF, which must come with no further bytes.
async fn expect_eof<S: DetachedStore>(s: &mut S, conn: &Path) {
    loop {
        match read(s, &format!("{conn}/rx/64")).await {
            Some(Value::Bytes(bytes)) if bytes.is_empty() => return,
            Some(other) => panic!("expected EOF on {conn}, got {other:?}"),
            None => {
                read(s, &format!("{conn}/ready/read")).await;
            }
        }
    }
}

async fn close<S: DetachedWriter>(s: &mut S, handle: &Path) {
    must_write(s, &handle.to_string(), Value::Null).await;
}

// ── Checks ──────────────────────────────────────────────────────────

/// The root, `tcp`, `udp`, `docs` and `meta`.
pub async fn check_skeleton<S: DetachedStore + Clone>(store: &S) {
    let mut s = store.clone();
    let Some(Value::Map(root)) = read(&mut s, "").await else {
        panic!("the root must read as a map")
    };
    for section in [
        "interfaces",
        "resolve",
        "tcp",
        "udp",
        "policy",
        "docs",
        "meta",
    ] {
        assert!(root.contains_key(section), "the root must list {section}");
    }
    check_policy(&mut s).await;
    assert!(
        matches!(read(&mut s, "docs/title").await, Some(Value::String(_))),
        "docs must have a title"
    );
    let Some(Value::Map(meta)) = read(&mut s, "meta").await else {
        panic!("meta must read as a map")
    };
    for template in TEMPLATES {
        let Some(Value::Map(descriptor)) = meta.get(template.path) else {
            panic!("meta must describe {}", template.path)
        };
        for flag in ["readable", "writable", "blocking", "consuming"] {
            assert!(
                matches!(descriptor.get(flag), Some(Value::Bool(_))),
                "meta {} needs a boolean {flag}",
                template.path
            );
        }
        let class = descriptor.get("class");
        assert!(
            class == Some(&Value::from("input")) || class == Some(&Value::from("effect")),
            "meta {} class must be input or effect, got {class:?}",
            template.path
        );
        let is = |flag: &str| descriptor.get(flag) == Some(&Value::Bool(true));
        // The aggregate lenses read without parking; beneath them, `wait`
        // parks. Every parking path is watchable: blocking, not consuming.
        let lens = template.path.starts_with("tcp/ready") || template.path.starts_with("udp/ready");
        let parks = if lens {
            template.path.ends_with("/ready/wait")
        } else {
            template.path.ends_with("/ready") || template.path.contains("/ready/")
        };
        if parks {
            assert!(
                is("blocking") && !is("consuming"),
                "{} parks, non-consuming",
                template.path
            );
        } else {
            assert!(
                !is("blocking"),
                "only ready paths park, not {}",
                template.path
            );
        }
        if ["/accept", "/rx/{max}", "/recv"]
            .iter()
            .any(|s| template.path.ends_with(s))
        {
            assert!(is("consuming"), "{} consumes", template.path);
        }
    }
    for action in ["tcp/listen", "tcp/connect", "udp/bind"] {
        assert_eq!(
            read(&mut s, action).await,
            read(&mut s, &format!("meta/{action}")).await,
            "{action} must read as its descriptor"
        );
    }
    check_self_description(&mut s).await;
}

/// A concrete path of `template`: `{id}` 0, `{max}` 1, `{name}` a host
/// name, `{key}` an option.
fn instance(template: &str) -> String {
    template
        .replace("{id}", "0")
        .replace("{max}", "1")
        .replace("{name}", "example")
        .replace("{key}", "nodelay")
}

/// What spec 15's *Descriptors* section declares, pinned here rather than
/// taken from [`TEMPLATES`], so a wrong row there fails the suite: the
/// paths that park, ...
const BLOCKING: [&str; 9] = [
    "resolve/{name}/ready",
    "tcp/ready/wait",
    "tcp/listeners/{id}/ready",
    "tcp/conns/{id}/ready/read",
    "tcp/conns/{id}/ready/write",
    "tcp/conns/{id}/ready/both",
    "udp/ready/wait",
    "udp/sockets/{id}/ready/read",
    "udp/sockets/{id}/ready/write",
];
/// ... the paths that take something away, ...
const CONSUMING: [&str; 3] = [
    "tcp/listeners/{id}/accept",
    "tcp/conns/{id}/rx/{max}",
    "udp/sockets/{id}/recv",
];
/// ... and the `effect` paths (every other is an `input`).
const EFFECTS: [&str; 6] = [
    "tcp/listen",
    "tcp/connect",
    "tcp/conns/{id}/tx",
    "tcp/conns/{id}/shutdown",
    "udp/bind",
    "udp/sockets/{id}/send",
];

/// Paths outside the profile, derived from it: beneath each parking or
/// consuming path, a child of each fixed-shape node that is neither a
/// template nor a field ([`FIXED_NODES`]), and each part of a template
/// that is not one itself; and some misspellings.
pub fn outside_paths() -> Vec<String> {
    let mut paths = vec!["nope".to_string()];
    for template in TEMPLATES {
        if template.blocking || template.consuming {
            paths.push(format!("{}/x", instance(template.path)));
        }
        let components: Vec<&str> = template.path.split('/').collect();
        for n in 1..components.len() {
            let prefix = components[..n].join("/");
            if !TEMPLATES.iter().any(|t| t.path == prefix) {
                paths.push(instance(&prefix));
            }
        }
    }
    for (node, _) in FIXED_NODES {
        // Beneath a collection any child is an id (`nope` names nothing).
        let collection = format!("{node}/{{id}}");
        if !TEMPLATES.iter().any(|t| t.path == collection) {
            paths.push(format!("{}/nope", instance(node)));
        }
    }
    for typo in [
        "tcp/ready/waits",
        "udp/ready/wiat",
        "tcp/conns/0/redy/read",
        "tcp/listeners/0/accpet",
        "udp/sockets/0/recieve",
        "resolve/example/raedy",
    ] {
        paths.push(typo.to_string());
    }
    paths.sort();
    paths.dedup();
    paths
}

/// Self-description: `meta` describes every template of the profile, by
/// template key and by concrete path, with the `blocking`, `consuming`
/// and `class` spec 15 declares (so a client can check a path before it
/// waits on it); a read or a write of a path outside the profile
/// ([`outside_paths`]) is `InvalidArgument`, never absent (absent reads
/// as "nothing yet", and a client waiting on a misspelled `ready` path
/// would spin); absent stays the answer on served paths; and a write
/// beneath an unknown handle is `NotFound`. `meta` lists templates only:
/// a path beneath a node that no template covers reads inside the node's
/// value.
pub async fn check_self_description<S: DetachedStore>(s: &mut S) {
    let Some(Value::Map(meta)) = read(s, "meta").await else {
        panic!("meta must read as a map")
    };
    assert_eq!(
        meta.len(),
        TEMPLATES.len(),
        "meta describes exactly the templates"
    );
    for listed in BLOCKING.iter().chain(&CONSUMING).chain(&EFFECTS) {
        assert!(meta.contains_key(*listed), "meta must describe {listed}");
    }
    for template in TEMPLATES {
        let want = template.descriptor();
        assert_eq!(
            meta.get(template.path),
            Some(&want),
            "meta must describe {} as the profile does",
            template.path
        );
        let flag = |name: &str| want.get(&at(name)) == Some(&Value::Bool(true));
        assert_eq!(
            flag("blocking"),
            BLOCKING.contains(&template.path),
            "{}: blocking as spec 15 declares",
            template.path
        );
        assert_eq!(
            flag("consuming"),
            CONSUMING.contains(&template.path),
            "{}: consuming as spec 15 declares",
            template.path
        );
        let class = if EFFECTS.contains(&template.path) {
            "effect"
        } else {
            "input"
        };
        assert_eq!(
            want.get(&at("class")),
            Some(&Value::from(class)),
            "{}: class as spec 15 declares",
            template.path
        );
        let key = PathComponent::encode(template.path);
        assert_eq!(
            read(s, &format!("meta/{key}")).await.as_ref(),
            Some(&want),
            "meta/{key} must read {}'s descriptor",
            template.path
        );
        let concrete = instance(template.path);
        assert_eq!(
            read(s, &format!("meta/{concrete}")).await.as_ref(),
            Some(&want),
            "meta/{concrete} must read {}'s descriptor",
            template.path
        );
    }
    for outside in outside_paths() {
        assert_err(
            try_read(s, &outside).await,
            "InvalidArgument",
            &format!("a read of {outside}, outside the profile,"),
        );
        assert_err(
            write(s, &outside, Value::Null).await,
            "InvalidArgument",
            &format!("a write to {outside}, outside the profile,"),
        );
    }
    for absent in [
        "tcp/conns/4000000000",
        "tcp/conns/4000000000/state",
        "tcp/listeners/4000000000/accept",
        "tcp/ready/conns/4000000000",
        "tcp/ready/conns/nope",
        "docs/nope",
        "meta/nope",
    ] {
        assert_eq!(
            read(s, absent).await,
            None,
            "{absent} is served: absent, not refused"
        );
    }
    assert_err(
        write(s, "tcp/conns/4000000000/tx", Value::from("x")).await,
        "NotFound",
        "a write beneath an unknown handle",
    );
    assert_err(
        write(s, "tcp/conns/4000000000/state", Value::from("x")).await,
        "NotFound",
        "a write beneath an unknown handle",
    );
}

/// `policy`: the guest's effective policy reads as a map (whatever it
/// holds), is described as a non-blocking `input`, and refuses writes at
/// and beneath it.
pub async fn check_policy<S: DetachedStore>(s: &mut S) {
    let Some(Value::Map(policy)) = read(s, "policy").await else {
        panic!("policy must read as a map")
    };
    if let Some(links) = policy.get("links") {
        assert!(
            matches!(links, Value::Map(_)),
            "policy/links is a map of names"
        );
    }
    // Each allow rule says what it can admit: `{rule, admits: [class]}`,
    // never a rule that admits nothing.
    if let Some(allow) = policy.get("allow") {
        let Value::Array(rules) = allow else {
            panic!("policy/allow is an array of rules")
        };
        for rule in rules {
            assert!(
                matches!(rule.get(&at("rule")), Some(Value::String(_))),
                "policy/allow entry {rule:?} has its rule"
            );
            match rule.get(&at("admits")) {
                Some(Value::Array(classes)) if !classes.is_empty() => {
                    for class in classes {
                        assert!(
                            matches!(class, Value::String(_)),
                            "policy/allow entry {rule:?}: classes are names"
                        );
                    }
                }
                other => panic!("policy/allow entry {rule:?} admits {other:?}"),
            }
        }
    }
    let descriptor = read(s, "meta/policy").await;
    for (flag, expected) in [
        ("readable", Value::Bool(true)),
        ("writable", Value::Bool(false)),
        ("blocking", Value::Bool(false)),
        ("consuming", Value::Bool(false)),
        ("class", Value::from("input")),
    ] {
        assert_eq!(
            descriptor.as_ref().and_then(|d| d.get(&at(flag))),
            Some(&expected),
            "meta/policy {flag}"
        );
    }
    for path in ["policy", "policy/allow", "policy/links/x"] {
        assert_err(
            write(s, path, Value::Null).await,
            "PermissionDenied",
            &format!("writing {path}"),
        );
    }
}

/// Connect, accept, move bytes both ways, close.
pub async fn check_connect_and_data<S, C>(server: &S, client: &C, target: &Target)
where
    S: DetachedStore + Clone,
    C: DetachedStore + Clone,
{
    let (mut s, mut c) = (server.clone(), client.clone());
    let (listener, accepted, conn) = established(&mut s, &mut c, target).await;
    assert_eq!(state(&mut s, &accepted).await, "open");
    for field in ["local", "remote"] {
        let address = string(read(&mut c, &format!("{conn}/{field}")).await, field);
        assert!(
            Endpoint::parse(&address).is_ok(),
            "{field} {address} must be host:port"
        );
    }
    assert_eq!(
        read(&mut c, &format!("{conn}/tx")).await,
        read(&mut c, &format!("meta/{conn}/tx")).await,
        "tx must read as its descriptor"
    );
    must_write(
        &mut c,
        &format!("{conn}/tx"),
        Value::Bytes(b"hello".to_vec()),
    )
    .await;
    assert_eq!(recv_exact(&mut s, &accepted, 5).await, b"hello");
    must_write(&mut s, &format!("{accepted}/tx"), Value::from("world")).await;
    assert_eq!(recv_exact(&mut c, &conn, 5).await, b"world");
    close(&mut c, &conn).await;
    close(&mut s, &accepted).await;
    close(&mut s, &listener).await;
    assert!(
        read(&mut c, &conn.to_string()).await.is_none(),
        "{conn} closed"
    );
    assert!(read(&mut s, &listener.to_string()).await.is_none());
    // Closing twice, or an unknown handle, is a no-op.
    close(&mut c, &conn).await;
    close(&mut s, &at("tcp/listeners/18446744073709551614")).await;
}

/// Half-close: the peer drains, reads EOF, and can still send back.
pub async fn check_half_close<S, C>(server: &S, client: &C, target: &Target)
where
    S: DetachedStore + Clone,
    C: DetachedStore + Clone,
{
    let (mut s, mut c) = (server.clone(), client.clone());
    let (listener, accepted, conn) = established(&mut s, &mut c, target).await;
    must_write(&mut s, &format!("{accepted}/tx"), Value::from("last")).await;
    must_write(&mut s, &format!("{accepted}/shutdown"), Value::Null).await;
    assert_eq!(state(&mut s, &accepted).await, "half_closed");
    assert_err(
        write(&mut s, &format!("{accepted}/tx"), Value::from("x")).await,
        "Conflict",
        "tx after shutdown",
    );
    assert_eq!(recv_exact(&mut c, &conn, 4).await, b"last");
    expect_eof(&mut c, &conn).await;
    assert_eq!(state(&mut c, &conn).await, "peer_closed");
    must_write(&mut c, &format!("{conn}/tx"), Value::from("back")).await;
    assert_eq!(recv_exact(&mut s, &accepted, 4).await, b"back");
    must_write(&mut c, &format!("{conn}/shutdown"), Value::Null).await;
    expect_eof(&mut s, &accepted).await;
    assert_eq!(state(&mut s, &accepted).await, "closed");
    assert_eq!(state(&mut c, &conn).await, "closed");
    close(&mut c, &conn).await;
    close(&mut s, &accepted).await;
    close(&mut s, &listener).await;
}

/// A close delivers what was sent, then EOF.
pub async fn check_graceful_close<S, C>(server: &S, client: &C, target: &Target)
where
    S: DetachedStore + Clone,
    C: DetachedStore + Clone,
{
    let (mut s, mut c) = (server.clone(), client.clone());
    let (listener, accepted, conn) = established(&mut s, &mut c, target).await;
    must_write(&mut c, &format!("{conn}/tx"), Value::from("bye")).await;
    close(&mut c, &conn).await;
    assert_eq!(recv_exact(&mut s, &accepted, 3).await, b"bye");
    expect_eof(&mut s, &accepted).await;
    assert_eq!(state(&mut s, &accepted).await, "peer_closed");
    close(&mut s, &accepted).await;
    close(&mut s, &listener).await;
}

/// A connect to a closed port fails `refused`, and `ready/write` says so.
pub async fn check_refused<S, C>(server: &S, client: &C, target: &Target)
where
    S: DetachedStore + Clone,
    C: DetachedStore + Clone,
{
    let (mut s, mut c) = (server.clone(), client.clone());
    let port = match target.refused_port {
        Some(port) => port,
        None => {
            let (listener, port) = listen(&mut s, target).await;
            close(&mut s, &listener).await;
            port
        }
    };
    let conn = must_write(&mut c, "tcp/connect", map([("to", target.to(port))])).await;
    assert_eq!(settle(&mut c, &conn).await, "failed");
    assert_eq!(
        read(&mut c, &format!("{conn}/reason")).await,
        Some(Value::from("refused"))
    );
    assert_err(
        write(&mut c, &format!("{conn}/tx"), Value::from("x")).await,
        "Conflict",
        "tx on a failed connection",
    );
    assert_err(
        write(
            &mut c,
            &format!("{conn}/options/nodelay"),
            Value::Bool(true),
        )
        .await,
        "Conflict",
        "an option write on a failed connection",
    );
    close(&mut c, &conn).await;
}

/// The error taxonomy.
pub async fn check_errors<S, C>(server: &S, client: &C, target: &Target)
where
    S: DetachedStore + Clone,
    C: DetachedStore + Clone,
{
    let (mut s, mut c) = (server.clone(), client.clone());
    for bad in [
        map([("port", Value::from(70_000i64))]),
        map([("port", Value::from("80"))]),
        map([("port", Value::from(0i64)), ("bogus", Value::Null)]),
        map([("port", Value::from(0i64)), ("backlog", Value::from(0i64))]),
        Value::from(80i64),
    ] {
        assert_err(
            write(&mut s, "tcp/listen", bad.clone()).await,
            "InvalidArgument",
            &format!("listen {bad:?}"),
        );
    }
    for bad in [
        Value::from("nohost"),
        Value::from(format!("{}:0", target.host)),
        Value::from(5i64),
        map([
            ("host", Value::from(target.host.as_str())),
            ("port", Value::from(99_999i64)),
        ]),
    ] {
        assert_err(
            write(&mut c, "tcp/connect", map([("to", bad.clone())])).await,
            "InvalidArgument",
            &format!("connect to {bad:?}"),
        );
    }
    assert_err(
        write(
            &mut c,
            "tcp/connect",
            map([
                ("to", target.to(1)),
                ("options", map([("ttl", Value::from(1i64))])),
            ]),
        )
        .await,
        "InvalidArgument",
        "an unknown connect option",
    );

    let (listener, port) = listen(&mut s, target).await;
    assert_err(
        write(&mut s, "tcp/listen", target.open(port)).await,
        "Conflict",
        "listening on a taken port",
    );
    let conn = must_write(&mut c, "tcp/connect", map([("to", target.to(port))])).await;
    assert_eq!(settle(&mut c, &conn).await, "open");
    let accepted = accept(&mut s, &listener).await;
    let options = format!("{conn}/options");
    assert_err(
        write(&mut c, &format!("{options}/ttl"), Value::from(1i64)).await,
        "InvalidArgument",
        "an unknown option",
    );
    assert_err(
        write(&mut c, &format!("{options}/nodelay"), Value::from("yes")).await,
        "InvalidArgument",
        "a bad option value",
    );
    must_write(&mut c, &format!("{options}/nodelay"), Value::Bool(true)).await;
    assert_eq!(
        read(&mut c, &format!("{options}/nodelay")).await,
        Some(Value::Bool(true))
    );

    let room = match read(&mut c, &format!("{conn}/room")).await {
        Some(Value::Integer(n)) if n > 0 => n as usize,
        other => panic!("an open connection has positive room, got {other:?}"),
    };
    assert_err(
        write(
            &mut c,
            &format!("{conn}/tx"),
            Value::Bytes(vec![0; room + 1]),
        )
        .await,
        "Overloaded",
        "tx beyond room",
    );
    assert_err(
        write(&mut c, &conn.to_string(), Value::from("clobber")).await,
        "Conflict",
        "overwriting a live connection",
    );
    assert_err(
        write(&mut c, &format!("{conn}/shutdown"), Value::from(1i64)).await,
        "InvalidArgument",
        "a non-null shutdown",
    );
    for size in ["0", "05"] {
        assert_err(
            try_read(&mut c, &format!("{conn}/rx/{size}")).await,
            "InvalidArgument",
            &format!("rx/{size}"),
        );
    }
    assert_err(
        write(
            &mut c,
            "tcp/conns/18446744073709551614/tx",
            Value::from("x"),
        )
        .await,
        "NotFound",
        "tx on an unknown connection",
    );
    assert_err(
        write(&mut c, "interfaces", Value::Null).await,
        "PermissionDenied",
        "writing interfaces",
    );
    assert_err(
        write(&mut c, "tcp/nowhere", Value::Null).await,
        "InvalidArgument",
        "writing outside the profile",
    );

    // One spelling per id.
    let alias = format!("tcp/conns/0{}", &conn[2]);
    assert!(
        read(&mut c, &alias).await.is_none(),
        "{alias} must name nothing"
    );
    let _ = write(&mut c, &alias, Value::Null).await;
    assert!(
        read(&mut c, &conn.to_string()).await.is_some(),
        "{alias} closed {conn}"
    );

    close(&mut c, &conn).await;
    close(&mut s, &accepted).await;
    close(&mut s, &listener).await;
}

/// Reads that are not `ready` answer on their first poll.
pub async fn check_nothing_parks<S, C>(server: &S, client: &C, target: &Target)
where
    S: DetachedStore + Clone,
    C: DetachedStore + Clone,
{
    let (mut s, mut c) = (server.clone(), client.clone());
    let (listener, accepted, conn) = established(&mut s, &mut c, target).await;
    let socket = must_write(&mut s, "udp/bind", target.open(0)).await;
    let immediate = [
        format!("{listener}/accept"),
        format!("{accepted}/rx/16"),
        format!("{socket}/recv"),
        format!("{accepted}"),
        "tcp/conns".to_string(),
        "interfaces".to_string(),
        "resolve".to_string(),
        "tcp/ready".to_string(),
        "udp/ready".to_string(),
        "policy".to_string(),
    ];
    for path in &immediate {
        match poll_once(s.read_detached(&at(path))) {
            Poll::Ready(Ok(value)) => {
                if path.ends_with("accept") || path.ends_with("rx/16") || path.ends_with("recv") {
                    assert!(
                        value.is_none(),
                        "{path} must be absent with nothing pending"
                    );
                }
            }
            Poll::Ready(Err(e)) => panic!("{path} failed: {e}"),
            Poll::Pending => panic!("{path} parked; only ready paths may park"),
        }
    }
    for path in [
        format!("{accepted}/ready/read"),
        format!("{listener}/ready"),
        format!("{socket}/ready/read"),
    ] {
        assert!(
            poll_once(s.read_detached(&at(&path))).is_pending(),
            "{path} must park with nothing to report"
        );
    }
    // A connect is issued, never awaited: it answers its handle on the
    // first poll (what a `Policy` over the provider relies on).
    let port = Endpoint::parse(&string(
        read(&mut s, &format!("{listener}/local")).await,
        "local",
    ))
    .expect("host:port")
    .port;
    let request = Record::parsed(map([("to", target.to(port))]));
    let issued = match poll_once(c.write_detached(&at("tcp/connect"), request)) {
        Poll::Ready(Ok(issued)) => issued,
        Poll::Ready(Err(e)) => panic!("tcp/connect failed: {e}"),
        Poll::Pending => panic!("tcp/connect parked; a connect answers on its first poll"),
    };
    close(&mut c, &issued).await;
    close(&mut c, &conn).await;
    close(&mut s, &accepted).await;
    close(&mut s, &listener).await;
    close(&mut s, &socket).await;
}

/// A count field of a node or lens entry.
fn count_of(node: &Option<Value>, key: &str) -> i64 {
    match node.as_ref().and_then(|node| node.get(&at(key))) {
        Some(Value::Integer(n)) => *n,
        Some(Value::Unsigned(n)) => i64::try_from(*n).unwrap_or(i64::MAX),
        other => panic!("{key} must be a count, got {other:?}"),
    }
}

/// Assert `path` parks: its first poll is pending.
fn assert_parks<S: DetachedReader>(s: &mut S, path: &str, why: &str) {
    assert!(
        poll_once(s.read_detached(&at(path))).is_pending(),
        "{path} must park {why}"
    );
}

/// The aggregate lenses: `tcp/ready` and `udp/ready` list exactly the
/// handles with something to do (connections by their `interest`), never
/// park, and refuse writes; `*/ready/wait` parks until they list something
/// and answers them.
///
/// Expects each view to hold nothing else that is ready.
pub async fn check_aggregate_readiness<S, C>(server: &S, client: &C, target: &Target)
where
    S: DetachedStore + Clone,
    C: DetachedStore + Clone,
{
    let (mut s, mut c) = (server.clone(), client.clone());
    for (lens, sections) in [
        ("tcp/ready", &["conns", "listeners"][..]),
        ("udp/ready", &["sockets"][..]),
    ] {
        let Some(Value::Map(ready)) = read(&mut s, lens).await else {
            panic!("{lens} must read as a map")
        };
        for section in sections {
            assert!(
                matches!(ready.get(*section), Some(Value::Map(_))),
                "{lens} must have a {section} map, got {ready:?}"
            );
        }
        assert_err(
            write(&mut s, lens, Value::Null).await,
            "PermissionDenied",
            &format!("writing {lens}"),
        );
    }

    // A completed connect is listed (a connecting side's interest is
    // `write` until it is first used), and so is a listener with an accept
    // pending.
    let (listener, port) = listen(&mut s, target).await;
    let conn = must_write(&mut c, "tcp/connect", map([("to", target.to(port))])).await;
    assert_eq!(settle(&mut c, &conn).await, "open");
    assert_eq!(
        read(&mut c, &format!("{conn}/interest")).await,
        Some(Value::from("write"))
    );
    let entry = read(&mut c, &format!("tcp/ready/conns/{}", &conn[2])).await;
    assert_eq!(
        string(
            entry.as_ref().and_then(|e| e.get(&at("state"))).cloned(),
            "state"
        ),
        "open",
        "a completed connect is listed"
    );
    assert!(count_of(&entry, "room") > 0, "with its room: {entry:?}");
    read(&mut s, &format!("{listener}/ready")).await;
    let pending = read(&mut s, &format!("tcp/ready/listeners/{}", &listener[2])).await;
    assert!(
        count_of(&pending, "pending") > 0,
        "a listener with an accept pending is listed: {pending:?}"
    );
    let accepted = accept(&mut s, &listener).await;
    assert_eq!(
        read(&mut s, &format!("{accepted}/interest")).await,
        Some(Value::from("read")),
        "an accepted connection's interest is read"
    );
    assert!(
        read(&mut s, &format!("tcp/ready/listeners/{}", &listener[2]))
            .await
            .is_none(),
        "an accepted listener has nothing to do"
    );

    // Quiet: nothing listed, and the waits park.
    must_write(&mut c, &format!("{conn}/interest"), Value::from("read")).await;
    assert!(
        read(&mut c, &format!("tcp/ready/conns/{}", &conn[2]))
            .await
            .is_none(),
        "{conn} has nothing to read"
    );
    assert!(
        read(&mut s, &format!("tcp/ready/conns/{}", &accepted[2]))
            .await
            .is_none(),
        "{accepted} has nothing to read"
    );
    assert_parks(&mut s, "tcp/ready/wait", "with nothing ready");
    assert_parks(&mut c, "tcp/ready/wait", "with nothing ready");

    // Bytes arrive: listed for read, and the wait answers the lens.
    must_write(&mut c, &format!("{conn}/tx"), Value::from("ping")).await;
    let ready = read(&mut s, "tcp/ready/wait")
        .await
        .expect("tcp/ready/wait answers the lens");
    let listed = ready.get(&at(&format!("conns/{}", &accepted[2]))).cloned();
    assert!(
        count_of(&listed, "readable") > 0,
        "the wait lists the readable connection: {ready:?}"
    );
    assert_eq!(recv_exact(&mut s, &accepted, 4).await, b"ping");
    assert!(
        read(&mut s, &format!("tcp/ready/conns/{}", &accepted[2]))
            .await
            .is_none(),
        "drained, it has nothing to do"
    );

    // Interest: `write` lists it for its room, `none` never.
    must_write(
        &mut s,
        &format!("{accepted}/interest"),
        Value::from("write"),
    )
    .await;
    let writable = read(&mut s, &format!("tcp/ready/conns/{}", &accepted[2])).await;
    assert!(count_of(&writable, "room") > 0, "{writable:?}");
    must_write(&mut s, &format!("{accepted}/interest"), Value::from("none")).await;
    assert!(read(&mut s, &format!("tcp/ready/conns/{}", &accepted[2]))
        .await
        .is_none());
    assert_err(
        write(&mut s, &format!("{accepted}/interest"), Value::from("all")).await,
        "InvalidArgument",
        "an unknown interest",
    );
    must_write(&mut s, &format!("{accepted}/interest"), Value::from("read")).await;

    // The peer's close is something to read: EOF.
    close(&mut c, &conn).await;
    let eof = loop {
        read(&mut s, "tcp/ready/wait").await;
        let entry = read(&mut s, &format!("tcp/ready/conns/{}", &accepted[2])).await;
        if entry.is_some() {
            break entry;
        }
    };
    assert_eq!(
        string(
            eof.as_ref().and_then(|e| e.get(&at("state"))).cloned(),
            "state"
        ),
        "peer_closed",
        "EOF is listed: {eof:?}"
    );
    // Once the guest has read EOF it is not listed for reading again, so a
    // guest that reads EOF and waits parks rather than spinning; its own
    // `ready/read` still answers, and its write side still counts.
    expect_eof(&mut s, &accepted).await;
    assert!(
        read(&mut s, &format!("tcp/ready/conns/{}", &accepted[2]))
            .await
            .is_none(),
        "EOF read, {accepted} has nothing to read"
    );
    assert_parks(&mut s, "tcp/ready/wait", "once EOF was read");
    assert!(
        read(&mut s, &format!("{accepted}/ready/read"))
            .await
            .is_some(),
        "{accepted}/ready/read answers at EOF"
    );
    must_write(
        &mut s,
        &format!("{accepted}/interest"),
        Value::from("write"),
    )
    .await;
    assert!(
        read(&mut s, &format!("tcp/ready/conns/{}", &accepted[2]))
            .await
            .is_some(),
        "EOF read, {accepted}'s write side still counts"
    );
    must_write(&mut s, &format!("{accepted}/interest"), Value::from("read")).await;
    assert_parks(&mut s, "tcp/ready/wait", "once EOF was read");
    close(&mut s, &accepted).await;
    close(&mut s, &listener).await;

    // A datagram waiting is listed; received, it is not.
    let socket = must_write(&mut s, "udp/bind", target.open(0)).await;
    let local = string(read(&mut s, &format!("{socket}/local")).await, "local");
    let port = Endpoint::parse(&local).expect("host:port").port;
    let peer = must_write(&mut c, "udp/bind", target.open(0)).await;
    assert_parks(&mut s, "udp/ready/wait", "with nothing received");
    must_write(
        &mut c,
        &format!("{peer}/send"),
        map([("to", target.to(port)), ("bytes", Value::from("ping"))]),
    )
    .await;
    let ready = read(&mut s, "udp/ready/wait")
        .await
        .expect("udp/ready/wait answers the lens");
    let listed = ready.get(&at(&format!("sockets/{}", &socket[2]))).cloned();
    assert_eq!(count_of(&listed, "pending"), 1, "{ready:?}");
    assert!(read(&mut s, &format!("{socket}/recv")).await.is_some());
    assert!(read(&mut s, &format!("udp/ready/sockets/{}", &socket[2]))
        .await
        .is_none());
    close(&mut s, &socket).await;
    close(&mut c, &peer).await;
}

/// Datagrams out and back.
pub async fn check_udp<S, C>(server: &S, client: &C, target: &Target)
where
    S: DetachedStore + Clone,
    C: DetachedStore + Clone,
{
    let (mut s, mut c) = (server.clone(), client.clone());
    let socket = must_write(&mut s, "udp/bind", target.open(0)).await;
    let local = string(read(&mut s, &format!("{socket}/local")).await, "local");
    let port = Endpoint::parse(&local)
        .expect("socket local is host:port")
        .port;
    let peer = must_write(&mut c, "udp/bind", target.open(0)).await;
    let peer_local = string(read(&mut c, &format!("{peer}/local")).await, "local");
    let peer_port = Endpoint::parse(&peer_local)
        .expect("socket local is host:port")
        .port;
    assert_eq!(
        read(&mut c, &format!("{peer}/send")).await,
        read(&mut c, &format!("meta/{peer}/send")).await,
        "send must read as its descriptor"
    );
    let send = format!("{peer}/send");
    must_write(
        &mut c,
        &send,
        map([("to", target.to(port)), ("bytes", Value::from("ping"))]),
    )
    .await;
    read(&mut s, &format!("{socket}/ready/read")).await;
    let Some(datagram) = read(&mut s, &format!("{socket}/recv")).await else {
        panic!("recv must yield after ready/read")
    };
    assert_eq!(
        datagram.get(&at("bytes")),
        Some(&Value::Bytes(b"ping".to_vec()))
    );
    let from = string(datagram.get(&at("from")).cloned(), "from");
    let from = Endpoint::parse(&from).expect("from is host:port");
    assert_eq!(from.port, peer_port, "from names the sender's port");
    assert!(
        read(&mut s, &format!("{socket}/recv")).await.is_none(),
        "recv consumed it"
    );

    read(&mut s, &format!("{socket}/ready/write")).await;
    must_write(
        &mut s,
        &format!("{socket}/send"),
        map([
            ("to", Value::from(from.to_string())),
            ("bytes", Value::from("pong")),
        ]),
    )
    .await;
    read(&mut c, &format!("{peer}/ready/read")).await;
    let reply = read(&mut c, &format!("{peer}/recv"))
        .await
        .expect("the reply");
    assert_eq!(
        reply.get(&at("bytes")),
        Some(&Value::Bytes(b"pong".to_vec()))
    );

    assert_err(
        write(
            &mut c,
            &send,
            map([
                ("to", target.to(port)),
                ("bytes", Value::Bytes(vec![0; 70_000])),
            ]),
        )
        .await,
        "InvalidArgument",
        "an oversized datagram",
    );
    assert_err(
        write(
            &mut c,
            &send,
            map([("to", target.to(0)), ("bytes", Value::from("x"))]),
        )
        .await,
        "InvalidArgument",
        "a send to port 0",
    );
    close(&mut s, &socket).await;
    close(&mut c, &peer).await;
    assert!(read(&mut s, &socket.to_string()).await.is_none());
}

async fn check_listing<S: DetachedReader>(store: &mut S, collection: &str, handle: &Path) {
    let Some(Value::Map(listing)) = read(store, collection).await else {
        panic!("{collection} must read as a map")
    };
    for (id, link) in &listing {
        assert!(
            PathComponent::id_of(id).is_some(),
            "{collection} key {id} must be a canonical id"
        );
        let reference = Reference::from_value(link).unwrap_or_else(|| {
            panic!("{collection}/{id} must be listed as a Reference, got {link:?}")
        });
        assert_eq!(reference.path, format!("{collection}/{id}"));
    }
    assert!(
        listing.contains_key(&handle[2]),
        "{collection} must list the live handle {handle}"
    );
}

/// Listings are maps of canonical id → Reference, and the tree is
/// read-consistent with handles open.
pub async fn check_listings_and_read_consistency<S, C>(server: &S, client: &C, target: &Target)
where
    S: DetachedStore + Clone,
    C: DetachedStore + Clone,
{
    let (mut s, mut c) = (server.clone(), client.clone());
    let (listener, accepted, conn) = established(&mut s, &mut c, target).await;
    let socket = must_write(&mut s, "udp/bind", target.open(0)).await;
    check_listing(&mut s, "tcp/listeners", &listener).await;
    check_listing(&mut s, "tcp/conns", &accepted).await;
    check_listing(&mut s, "udp/sockets", &socket).await;
    check_listing(&mut c, "tcp/conns", &conn).await;
    let (rs, rc) = (s.clone(), c.clone());
    structfs_core_store::conformance::check_read_consistency(
        &mut BlockingReader::new(rs),
        &at(""),
        8,
    );
    structfs_core_store::conformance::check_read_consistency(
        &mut BlockingReader::new(rc),
        &at(""),
        8,
    );
    close(&mut c, &conn).await;
    close(&mut s, &accepted).await;
    close(&mut s, &listener).await;
    close(&mut s, &socket).await;
    let Some(Value::Map(after)) = read(&mut s, "tcp/listeners").await else {
        panic!("tcp/listeners must read as a map")
    };
    assert!(
        !after.contains_key(&listener[2]),
        "a closed listener leaves the listing"
    );
}

/// Listener `budget + 1` is `ResourceLimit`; closing one makes room.
pub async fn check_listener_budget<S: DetachedStore + Clone>(
    server: &S,
    target: &Target,
    budget: usize,
) {
    let mut s = server.clone();
    let mut open = Vec::new();
    let mut refused = None;
    for _ in 0..=budget {
        match write(&mut s, "tcp/listen", target.open(0)).await {
            Ok(listener) => open.push(listener),
            Err(e) => {
                refused = Some(e);
                break;
            }
        }
    }
    let Some(refused) = refused else {
        panic!("listener {} must be refused", budget + 1)
    };
    assert_err(
        Err::<(), _>(refused),
        "ResourceLimit",
        "listening beyond the budget",
    );
    assert!(
        open.len() <= budget,
        "the budget admitted {} listeners",
        open.len()
    );
    let last = open.pop().expect("the budget admits at least one listener");
    close(&mut s, &last).await;
    open.push(must_write(&mut s, "tcp/listen", target.open(0)).await);
    for listener in &open {
        close(&mut s, listener).await;
    }
}
