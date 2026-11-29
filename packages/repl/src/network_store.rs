//! The `structfs.network` profile (`structfs-net`, Isotope spec 15) as a
//! REPL mount.
//!
//! ```text
//! write /ctx/mounts/net {"type": "network"}
//! write /net/tcp/listen {"port": 7}                  -> /net/tcp/listeners/0
//! write /net/tcp/connect {"to": "127.0.0.1:7"}       -> /net/tcp/conns/0
//! @s read /net/tcp/listeners/0/accept                -> {path: "tcp/conns/1"}
//! write /net/tcp/conns/0/tx "hello"
//! read  *@s/rx/64                                    -> bytes (on tcp/conns/1)
//! write /net/tcp/conns/0 null                        # close
//! read  /net/policy                                  -> what the mount may reach
//! read  /net/observe/endpoints/self/totals           -> {rx_bytes, tx_bytes, ...}
//! ```
//!
//! Beside the profile, the mount serves `observe`: the host's read-only
//! [`Observer`] of its own view (one endpoint, `self`) — every handle with
//! the host-side addresses, interest and byte counters, and totals that
//! keep what closed handles moved (`structfs_net::Observer`).
//!
//! Two providers, chosen by the [`NetworkConfig`]:
//!
//! - **In-memory** (the default): a [`MemoryNetwork`], loopback plus any
//!   configured `interfaces` and scripted `names`. It holds no host
//!   resources. Everything in it moves synchronously as commands run, so
//!   nothing else can make a `ready` path ready while the REPL waits: a
//!   `ready` read that is not ready at once is `Conflict` instead of parking
//!   the REPL forever.
//! - **Edge** (`"edge": true`): host TCP/UDP ([`Edge`]) behind a [`Policy`]
//!   that refuses everything but its `allow` (outbound `host:port`
//!   patterns), `publish` (guest TCP port → host `addr:port`),
//!   `publish_udp`, `links` and `allow_unpublished` rules — a
//!   [`PolicyConfig`]'s fields, spelt the same, and the policy surface
//!   `fw`'s `--allow-connect` and `--publish` use. Its socket
//!   tasks run on a small Tokio runtime the mount owns. A `ready` read
//!   blocks the REPL command until the host socket is ready, for at most
//!   `wait_ms` (30 s by default); then it fails `DeadlineExceeded`.
//!
//! **Loopback on the edge.** Policy rules match the host as the connect
//! names it. A wildcard (`*:443`) never matches a loopback or unspecified
//! name or literal (`localhost`, `127.0.0.1`, `::1`, `0.0.0.0`); allow one
//! explicitly (`127.0.0.1:8080`). But a *name* that resolves to loopback is
//! matched as the name: with `allow: ["*:443"]`, `connect {to:
//! "localtest.me:443"}` reaches the host's `127.0.0.1:443`. This edge keeps
//! the host's loopback reachable (the REPL user is the host), so an edge
//! mount — and `ConfinedReplStoreFactory::with_network(true)`, which allows
//! one — grants that too.
//!
//! The providers are [`DetachedStore`]s; this store drives each operation
//! to completion on the calling thread (`structfs_net::block_on` parks the
//! thread). So, like the background HTTP broker, it must not be driven
//! from inside an async executor: `block_on` would park one of its
//! workers. Unmounting releases the view: its listeners, connections and
//! sockets close, the socket tasks get at most [`UNMOUNT_DRAIN`] in all to
//! finish (connections drain) and are then shut down, so host ports are
//! free when the unmount returns. Dropped inside an async context (any
//! thread where `Handle::try_current()` succeeds, including one holding an
//! `EnterGuard` or running `spawn_blocking`), it shuts down without
//! waiting instead.

use std::collections::BTreeMap;
use std::task::Poll;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use structfs_core_store::{DetachedStore, Error, Path, Reader, Record, Value, Writer};
use structfs_net::{
    block_on, poll_once, Edge, EdgeConfig, MemoryNetwork, Observe, Observer, Policy, PolicyConfig,
    Release, UdpPublication,
};

/// A published port: a listen on guest TCP port `guest` opens on the host
/// at `host` (`addr:port`, port nonzero). The policy's own type.
pub use structfs_net::Publication;

/// Where the mount serves its host-side observer.
const OBSERVE: &str = "observe";

/// The fields of a `{"type": "network"}` mount. Unknown fields are
/// refused, so a misspelt policy rule is an error rather than ignored.
///
/// The edge's fields are a [`PolicyConfig`]'s, spelt the same
/// ([`policy_config`](Self::policy_config)).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct NetworkConfig {
    /// Host TCP/UDP behind a policy instead of the in-memory network.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub edge: bool,
    /// In-memory only: extra interfaces, name → addresses (loopback `lo`
    /// is always there).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub interfaces: BTreeMap<String, Vec<String>>,
    /// In-memory only: scripted names, name → addresses.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub names: BTreeMap<String, Vec<String>>,
    /// Edge only: outbound `host:port` patterns allowed (`*:443`,
    /// `example.com:*`, `127.0.0.1:8080`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
    /// Edge only: listens allowed, each guest TCP port opened at its host
    /// address.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub publish: Vec<Publication>,
    /// Edge only: binds allowed, each guest UDP port bound at its host
    /// address (`{guest, host, replies?}`, replies `any` or
    /// `allowlisted`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub publish_udp: Vec<UdpPublication>,
    /// Edge only: names → hosts; connecting to a linked name reaches its
    /// target and is always allowed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub links: BTreeMap<String, String>,
    /// Edge only: listens and binds on unpublished ports pass through.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_unpublished: bool,
    /// Edge only: how long one operation (in practice a `ready` read) may
    /// block the REPL before it fails `DeadlineExceeded`, in milliseconds
    /// (positive; [`DEFAULT_WAIT_MS`] when absent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
}

/// How long an edge operation blocks the REPL by default: 30 seconds.
pub const DEFAULT_WAIT_MS: u64 = 30_000;

/// How long unmounting an edge waits, in all, for its released
/// connections to drain and its socket tasks to stop. Dropped inside an
/// async context it does not wait (blocking there would panic); the
/// ports close when the tasks are gone. "Inside an async context" is
/// whenever `tokio::runtime::Handle::try_current()` succeeds, which
/// includes a thread holding a runtime's `EnterGuard` and a
/// `spawn_blocking` closure: those take the non-waiting path too.
pub const UNMOUNT_DRAIN: Duration = Duration::from_secs(1);

impl NetworkConfig {
    /// The edge's policy: the policy fields as a [`PolicyConfig`].
    pub fn policy_config(&self) -> PolicyConfig {
        let mut config = PolicyConfig::new().allow_unpublished(self.allow_unpublished);
        config.links = self.links.clone();
        config.allow = self.allow.clone();
        config.publish = self.publish.clone();
        config.publish_udp = self.publish_udp.clone();
        config
    }

    /// Whether any policy field is set.
    fn has_policy(&self) -> bool {
        self.policy_config() != PolicyConfig::new()
    }

    /// The in-memory network with only loopback.
    pub fn memory() -> Self {
        Self::default()
    }

    /// The host edge, refusing everything until rules are added.
    pub fn edge() -> Self {
        Self {
            edge: true,
            ..Self::default()
        }
    }

    /// Add an outbound allow rule (edge only).
    #[must_use]
    pub fn allow(mut self, pattern: impl Into<String>) -> Self {
        self.allow.push(pattern.into());
        self
    }

    /// Publish a guest TCP port (edge only).
    #[must_use]
    pub fn publish(mut self, guest: u16, host: impl Into<String>) -> Self {
        self.publish.push(Publication::new(guest, host));
        self
    }

    /// Add an interface (in-memory only).
    #[must_use]
    pub fn interface(mut self, name: impl Into<String>, addrs: Vec<String>) -> Self {
        self.interfaces.insert(name.into(), addrs);
        self
    }

    /// Script a name (in-memory only).
    #[must_use]
    pub fn name(mut self, name: impl Into<String>, addrs: Vec<String>) -> Self {
        self.names.insert(name.into(), addrs);
        self
    }

    /// Bound how long an edge operation blocks (edge only).
    #[must_use]
    pub fn wait_ms(mut self, wait_ms: u64) -> Self {
        self.wait_ms = Some(wait_ms);
        self
    }
}

/// A provider view the store drives: the profile plus [`Release`] and
/// [`Observe`].
trait View: DetachedStore + Release + Observe + Sync {}
impl<T: DetachedStore + Release + Observe + Sync> View for T {}

/// How operations are driven to completion.
enum Driver {
    /// Everything completes on its first poll; a pending `ready` could
    /// only be woken by a later command, so it is refused.
    Inline,
    /// Socket tasks run on this runtime (`Some` until drop); operations
    /// park the calling thread until they complete or `wait` passes.
    Edge {
        runtime: Option<tokio::runtime::Runtime>,
        wait: Duration,
    },
}

/// A network provider mounted in the REPL; see the module docs.
pub struct NetworkStore {
    view: Box<dyn View>,
    driver: Driver,
    /// The view as the host observes it, served at `observe`.
    observer: Observer,
}

impl NetworkStore {
    /// Build the provider `config` describes.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for a malformed rule or address, or fields that do
    /// not belong to the chosen provider (policy rules on the in-memory
    /// network, interfaces, names or `wait_ms` on the in-memory one), or a
    /// zero `wait_ms`; `Store` when the edge's runtime cannot start.
    pub fn new(config: &NetworkConfig) -> Result<Self, Error> {
        if config.edge {
            Self::edge(config)
        } else {
            Self::memory(config)
        }
    }

    /// The store over `view`, observing it as `self`.
    fn over(view: impl View + 'static, driver: Driver) -> Self {
        let observer = Observer::new();
        observer.register("self", &view);
        Self {
            view: Box::new(view),
            driver,
            observer: observer.with_base(OBSERVE),
        }
    }

    fn memory(config: &NetworkConfig) -> Result<Self, Error> {
        if config.has_policy() || config.wait_ms.is_some() {
            return Err(Error::invalid_argument(
                "allow, publish, publish_udp, links, allow_unpublished and wait_ms configure \
                 the host edge; add \"edge\": true (the in-memory network reaches only itself)",
            ));
        }
        let mut network = MemoryNetwork::new();
        for (name, addrs) in &config.interfaces {
            network = network.with_interface(name.clone(), addrs.clone());
        }
        for (name, addrs) in &config.names {
            network = network.with_name(name.clone(), addrs.clone());
        }
        Ok(Self::over(network, Driver::Inline))
    }

    fn edge(config: &NetworkConfig) -> Result<Self, Error> {
        if !config.interfaces.is_empty() || !config.names.is_empty() {
            return Err(Error::invalid_argument(
                "interfaces and names configure the in-memory network; \
                 the edge serves the host's",
            ));
        }
        let wait = match config.wait_ms.unwrap_or(DEFAULT_WAIT_MS) {
            0 => return Err(Error::invalid_argument("wait_ms must be positive")),
            ms => Duration::from_millis(ms),
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("structfs-repl-network")
            .enable_all()
            .build()
            .map_err(|e| Error::store("network", "mount", e.to_string()))?;
        // A closed connection drains for at most as long as an unmount
        // waits for it.
        let edge = Edge::with_config(
            runtime.handle().clone(),
            EdgeConfig::default().with_close_drain(UNMOUNT_DRAIN),
        );
        let policy = Policy::from_config(edge, &config.policy_config())?;
        Ok(Self::over(
            policy,
            Driver::Edge {
                runtime: Some(runtime),
                wait,
            },
        ))
    }

    /// The store's root: the profile's, and `observe`.
    fn root(&self, node: Option<Record>) -> Result<Option<Record>, Error> {
        let Some(Value::Map(mut root)) = node
            .map(|record| record.into_value(&structfs_core_store::NoCodec))
            .transpose()?
        else {
            return Ok(None);
        };
        root.insert(
            OBSERVE.into(),
            structfs_core_store::Reference::with_type(OBSERVE, "observer").to_value(),
        );
        Ok(Some(Record::parsed(Value::Map(root))))
    }

    /// Drive one operation's future to completion.
    fn drive<T>(
        &self,
        future: structfs_core_store::DetachedFuture<T>,
        path: &Path,
    ) -> Result<T, Error> {
        match &self.driver {
            Driver::Edge { runtime, wait } => {
                let runtime = runtime.as_ref().expect("the runtime lives until drop");
                // The timer is the runtime's; entering its context lets the
                // calling thread create one, and the runtime's worker drives
                // it, so the thread itself only parks.
                let _context = runtime.enter();
                let bounded = tokio::time::timeout(*wait, future);
                block_on(bounded).unwrap_or_else(|_| {
                    Err(Error::deadline_exceeded(format!(
                        "'{path}' did not complete within {} ms (the mount's wait_ms)",
                        wait.as_millis()
                    )))
                })
            }
            Driver::Inline => match poll_once(future) {
                Poll::Ready(result) => result,
                Poll::Pending => Err(Error::conflict(format!(
                    "'{path}' is not ready, and nothing in an in-memory network can make it \
                     ready while the REPL waits; issue the operation it waits for first"
                ))),
            },
        }
    }
}

impl Reader for NetworkStore {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        if from.iter().next() == Some(OBSERVE) {
            return Ok(self
                .observer
                .read_value(&from.slice(1, from.len()))
                .map(Record::parsed));
        }
        // `meta/observe/...` describes `observe/...`: the observer's own
        // descriptors (class observation), not the profile's.
        let mut parts = from.iter();
        if parts.next() == Some("meta") && parts.next() == Some(OBSERVE) {
            let rest = Path::parse("meta")
                .expect("valid")
                .join(&from.slice(2, from.len()));
            return Ok(self.observer.read_value(&rest).map(Record::parsed));
        }
        let future = self.view.read_detached(from);
        let node = self.drive(future, from)?;
        if from.is_empty() {
            return self.root(node);
        }
        Ok(node)
    }
}

impl Writer for NetworkStore {
    fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
        if to.iter().next() == Some(OBSERVE) {
            return Err(Error::permission_denied(format!(
                "{to}: the network observer is read-only"
            )));
        }
        let future = self.view.write_detached(to, data);
        self.drive(future, to)
    }
}

impl Drop for NetworkStore {
    fn drop(&mut self) {
        // Close every handle, give the socket tasks a bounded chance to
        // finish (listeners close at once; connections drain), then shut
        // the rest down, so host ports are free once the unmount returns.
        // The whole wait is at most UNMOUNT_DRAIN.
        self.view.release();
        let Driver::Edge { runtime, .. } = &mut self.driver else {
            return;
        };
        let Some(runtime) = runtime.take() else {
            return;
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            // Inside an async context a blocking shutdown would panic;
            // stop without waiting (ports close when the tasks are gone).
            // This also covers an `EnterGuard` holder and `spawn_blocking`,
            // where waiting would be allowed: they skip the drain too.
            runtime.shutdown_background();
            return;
        }
        let deadline = Instant::now() + UNMOUNT_DRAIN;
        let metrics = runtime.metrics();
        while metrics.num_alive_tasks() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        runtime.shutdown_timeout(deadline.saturating_duration_since(Instant::now()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use structfs_core_store::{path, Value};

    fn read(store: &mut NetworkStore, path: &Path) -> Option<Value> {
        store
            .read(path)
            .unwrap()
            .map(|record| record.into_value(&structfs_core_store::NoCodec).unwrap())
    }

    fn write(store: &mut NetworkStore, path: &Path, value: Value) -> Result<Path, Error> {
        store.write(path, Record::parsed(value))
    }

    fn map(entries: &[(&str, Value)]) -> Value {
        Value::Map(
            entries
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }

    #[test]
    fn memory_network_moves_bytes_between_its_own_handles() {
        let mut net = NetworkStore::new(&NetworkConfig::memory()).unwrap();
        let listener = write(
            &mut net,
            &path!("tcp/listen"),
            map(&[("port", Value::Integer(7))]),
        )
        .unwrap();
        assert_eq!(listener, path!("tcp/listeners/0"));
        let client = write(
            &mut net,
            &path!("tcp/connect"),
            map(&[("to", Value::from("127.0.0.1:7"))]),
        )
        .unwrap();
        assert!(read(&mut net, &path!("tcp/listeners/0/ready")).is_some());
        let accepted = read(&mut net, &path!("tcp/listeners/0/accept")).unwrap();
        let Some(Value::String(server)) = accepted.get(&path!("path")) else {
            panic!("accept answers a Reference: {accepted:?}");
        };
        let server = Path::parse(server).unwrap();
        write(&mut net, &client.join(&path!("tx")), Value::from("hi")).unwrap();
        assert_eq!(
            read(&mut net, &server.join(&path!("rx/64"))),
            Some(Value::Bytes(b"hi".to_vec()))
        );
        // Nothing more to read: absent, and `ready/read` refuses to park.
        assert_eq!(read(&mut net, &server.join(&path!("rx/64"))), None);
        let err = net.read(&server.join(&path!("ready/read"))).unwrap_err();
        assert!(matches!(err, Error::Conflict { .. }), "{err}");
    }

    /// `observe` serves the host's view of the mount: byte counts after an
    /// exchange, read-only, read-consistent with the whole store.
    #[test]
    fn the_mount_observes_itself() {
        let mut net = NetworkStore::new(&NetworkConfig::memory()).unwrap();
        let root = read(&mut net, &Path::parse("").unwrap()).unwrap();
        assert!(root.get(&path!("observe")).is_some(), "{root:?}");
        write(
            &mut net,
            &path!("tcp/listen"),
            map(&[("port", Value::Integer(7))]),
        )
        .unwrap();
        let client = write(
            &mut net,
            &path!("tcp/connect"),
            map(&[("to", Value::from("127.0.0.1:7"))]),
        )
        .unwrap();
        write(&mut net, &client.join(&path!("tx")), Value::from("hello")).unwrap();
        let observed = read(&mut net, &path!("observe/endpoints/self/totals")).unwrap();
        assert_eq!(
            observed.get(&path!("tx_bytes")),
            Some(&Value::Unsigned(5)),
            "{observed:?}"
        );
        assert_eq!(
            read(&mut net, &path!("observe/endpoints/self/totals/conns")),
            Some(Value::Unsigned(1))
        );
        assert!(matches!(
            net.write(&path!("observe/endpoints"), Record::parsed(Value::Null)),
            Err(Error::PermissionDenied { .. })
        ));
        // `meta/observe/...` is the observer's own descriptors.
        for path in [
            path!("meta/observe/endpoints/self/class"),
            path!("meta/observe/endpoints/self/totals/tx_bytes/class"),
        ] {
            assert_eq!(
                read(&mut net, &path),
                Some(Value::from("observation")),
                "{path}"
            );
        }
        // The policy a bare memory network serves: links, and any port
        // listens.
        assert_eq!(
            read(&mut net, &path!("policy")),
            Some(map(&[
                ("links", Value::map()),
                ("allow_unpublished", Value::Bool(true))
            ]))
        );
        structfs_core_store::conformance::check_read_consistency(
            &mut net,
            &Path::parse("").unwrap(),
            6,
        );
    }

    /// The edge's fields are a `PolicyConfig`'s: the old spelling works,
    /// the new fields reach the policy, and the guest reads it back.
    #[test]
    fn the_edge_config_is_a_policy_config() {
        let config: NetworkConfig = serde_json::from_value(serde_json::json!({
            "edge": true,
            "allow": ["*:443"],
            "publish": [{"guest": 80, "host": "127.0.0.1:0"}],
            "publish_udp": [{"guest": 53, "host": "127.0.0.1:0", "replies": "allowlisted"}],
            "links": {"db": "10.0.0.5"},
            "allow_unpublished": true
        }))
        .unwrap();
        assert_eq!(
            config.policy_config(),
            PolicyConfig::new()
                .allow("*:443")
                .publish(80, "127.0.0.1:0")
                .publish_udp(53, "127.0.0.1:0", structfs_net::Replies::Allowlisted)
                .link("db", "10.0.0.5")
                .allow_unpublished(true)
        );
        // A zero host port is refused by the policy.
        assert!(NetworkStore::new(&config).is_err());
        let mut net = NetworkStore::new(
            &NetworkConfig::edge()
                .allow("*:443")
                .publish(80, "127.0.0.1:8080"),
        )
        .unwrap();
        assert_eq!(
            read(&mut net, &path!("policy/tcp/80/published")),
            Some(Value::Bool(true))
        );
        assert_eq!(
            read(&mut net, &path!("policy/allow")),
            Some(Value::Array(vec![Value::from("*:443")]))
        );
        let misspelt = serde_json::from_value::<NetworkConfig>(
            serde_json::json!({"edge": true, "publish_udp": [{"guest": 1, "host": "h:1", "reply": "any"}]}),
        );
        assert!(misspelt.is_err());
    }

    #[test]
    fn memory_network_takes_interfaces_and_names() {
        let config = NetworkConfig::memory()
            .interface("eth0", vec!["10.0.0.2".into()])
            .name("web", vec!["10.0.0.2".into()]);
        let mut net = NetworkStore::new(&config).unwrap();
        let interfaces = read(&mut net, &path!("interfaces")).unwrap();
        assert!(interfaces.get(&path!("eth0")).is_some(), "{interfaces:?}");
        assert!(read(&mut net, &path!("resolve/web")).is_some());
        write(
            &mut net,
            &path!("tcp/listen"),
            map(&[("port", Value::Integer(80))]),
        )
        .unwrap();
        write(
            &mut net,
            &path!("tcp/connect"),
            map(&[("to", Value::from("web:80"))]),
        )
        .unwrap();
        assert!(read(&mut net, &path!("tcp/listeners/0/accept")).is_some());
    }

    #[test]
    fn fields_of_the_other_provider_are_refused() {
        for config in [
            NetworkConfig::memory().allow("*:*"),
            NetworkConfig::memory().publish(80, "127.0.0.1:8080"),
            NetworkConfig::edge().name("web", vec!["10.0.0.2".into()]),
            NetworkConfig::edge().interface("eth0", vec!["10.0.0.2".into()]),
            NetworkConfig::edge().allow("not a pattern"),
            NetworkConfig::edge().publish(80, "nowhere"),
        ] {
            let err = NetworkStore::new(&config).err().expect("refused");
            assert!(
                matches!(err, Error::InvalidArgument { .. }),
                "{config:?}: {err}"
            );
        }
    }

    #[test]
    fn edge_connects_only_where_allowed_and_parks_on_ready() {
        let host = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = host.local_addr().unwrap().port();
        let mut net =
            NetworkStore::new(&NetworkConfig::edge().allow(format!("127.0.0.1:{port}"))).unwrap();

        let refused = write(
            &mut net,
            &path!("tcp/connect"),
            map(&[("to", Value::from("127.0.0.1:1"))]),
        )
        .unwrap_err();
        assert!(
            matches!(refused, Error::PermissionDenied { .. }),
            "{refused}"
        );

        let conn = write(
            &mut net,
            &path!("tcp/connect"),
            map(&[("to", Value::from(format!("127.0.0.1:{port}")))]),
        )
        .unwrap();
        // Parks the calling thread until the host connect completes.
        read(&mut net, &conn.join(&path!("ready/write"))).unwrap();
        write(&mut net, &conn.join(&path!("tx")), Value::from("ping")).unwrap();
        let (mut accepted, _) = host.accept().unwrap();
        let mut buf = [0u8; 4];
        std::io::Read::read_exact(&mut accepted, &mut buf).unwrap();
        assert_eq!(&buf, b"ping");
        std::io::Write::write_all(&mut accepted, b"pong").unwrap();
        read(&mut net, &conn.join(&path!("ready/read"))).unwrap();
        assert_eq!(
            read(&mut net, &conn.join(&path!("rx/4"))),
            Some(Value::Bytes(b"pong".to_vec()))
        );
        write(&mut net, &conn, Value::Null).unwrap();
    }

    fn free_port() -> u16 {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        probe.local_addr().unwrap().port()
    }

    #[test]
    fn an_edge_dropped_inside_an_async_context_does_not_panic() {
        let net = NetworkStore::new(&NetworkConfig::edge()).unwrap();
        let outer = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        outer.block_on(async move { drop(net) });
    }

    #[test]
    fn a_wait_ms_is_edge_only_and_positive() {
        for config in [
            NetworkConfig::memory().wait_ms(10),
            NetworkConfig::edge().wait_ms(0),
        ] {
            let err = NetworkStore::new(&config).err().expect("refused");
            assert!(
                matches!(err, Error::InvalidArgument { .. }),
                "{config:?}: {err}"
            );
        }
    }

    #[test]
    fn an_edge_ready_read_gives_up_after_wait_ms() {
        let host = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = host.local_addr().unwrap().port();
        let config = NetworkConfig::edge()
            .allow(format!("127.0.0.1:{port}"))
            .wait_ms(100);
        let mut net = NetworkStore::new(&config).unwrap();
        let conn = write(
            &mut net,
            &path!("tcp/connect"),
            map(&[("to", Value::from(format!("127.0.0.1:{port}")))]),
        )
        .unwrap();
        read(&mut net, &conn.join(&path!("ready/write"))).unwrap();
        // The host never writes: the read fails instead of hanging.
        let started = std::time::Instant::now();
        let err = net.read(&conn.join(&path!("ready/read"))).unwrap_err();
        assert!(matches!(err, Error::DeadlineExceeded { .. }), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
        // Non-parking paths still answer.
        assert_eq!(read(&mut net, &conn.join(&path!("rx/4"))), None);
    }

    #[test]
    fn an_explicit_rule_admits_a_name_resolving_to_loopback() {
        let host = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = host.local_addr().unwrap().port();
        let to = format!("localhost:{port}");
        let mut net = NetworkStore::new(&NetworkConfig::edge().allow(to.clone())).unwrap();
        let conn = write(
            &mut net,
            &path!("tcp/connect"),
            map(&[("to", Value::from(to))]),
        )
        .unwrap();
        read(&mut net, &conn.join(&path!("ready/write"))).unwrap();
        write(&mut net, &conn.join(&path!("tx")), Value::from("x")).unwrap();
        let (mut accepted, _) = host.accept().unwrap();
        let mut buf = [0u8; 1];
        std::io::Read::read_exact(&mut accepted, &mut buf).unwrap();
        assert_eq!(&buf, b"x");
        // A wildcard does not match the loopback name itself.
        let mut wild = NetworkStore::new(&NetworkConfig::edge().allow("*:*")).unwrap();
        let refused = write(
            &mut wild,
            &path!("tcp/connect"),
            map(&[("to", Value::from(format!("localhost:{port}")))]),
        )
        .unwrap_err();
        assert!(
            matches!(refused, Error::PermissionDenied { .. }),
            "{refused}"
        );
    }

    #[test]
    fn unmounting_frees_a_published_port_for_an_immediate_remount() {
        let port = free_port();
        let config = NetworkConfig::edge()
            .allow(format!("127.0.0.1:{port}"))
            .publish(80, format!("127.0.0.1:{port}"));
        let listen = map(&[("port", Value::Integer(80))]);
        let mut net = NetworkStore::new(&config).unwrap();
        let listener = write(&mut net, &path!("tcp/listen"), listen.clone()).unwrap();
        // A live connection through it, to be released with the view.
        let _client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        read(&mut net, &listener.join(&path!("ready"))).unwrap();
        assert!(read(&mut net, &listener.join(&path!("accept"))).is_some());
        // Keep the runtime's one worker busy, so the listener task cannot
        // close its socket until it is free: only a Drop that waits for the
        // tasks frees the port before it returns.
        let Driver::Edge {
            runtime: Some(runtime),
            ..
        } = &net.driver
        else {
            panic!("an edge mount owns its runtime");
        };
        runtime.spawn(async { std::thread::sleep(Duration::from_millis(300)) });
        std::thread::sleep(Duration::from_millis(50));
        let started = std::time::Instant::now();
        drop(net);
        let elapsed = started.elapsed();
        // The whole unmount stays within the drain bound (plus scheduling).
        assert!(
            elapsed <= UNMOUNT_DRAIN + Duration::from_millis(250),
            "{elapsed:?}"
        );

        let mut again = NetworkStore::new(&config).unwrap();
        write(&mut again, &path!("tcp/listen"), listen).unwrap();
    }
}
