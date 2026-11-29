//! The `structfs.network` profile (`structfs-net`, Isotope spec 15) as a
//! REPL mount.
//!
//! ```text
//! write /ctx/mounts/net {"type": "network"}
//! write /net/tcp/listen {"port": 7}                  -> /net/tcp/listeners/0
//! write /net/tcp/connect {"to": "127.0.0.1:7"}       -> /net/tcp/conns/0
//! read  /net/tcp/listeners/0/accept                  -> {path: "tcp/conns/1"}
//! write /net/tcp/conns/0/tx "hello"
//! read  /net/tcp/conns/1/rx/64                       -> bytes
//! write /net/tcp/conns/0 null                        # close
//! ```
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
//!   patterns) and `publish` (guest TCP port → host `addr:port`) rules — the
//!   policy surface `fw`'s `--allow-connect` and `--publish` use. Its socket
//!   tasks run on a small Tokio runtime the mount owns. A `ready` read parks
//!   the REPL command until the host socket is ready (there is no timeout;
//!   that is the point of `ready`). Policy wildcards never match the host's
//!   loopback: reach a local service with an explicit rule such as
//!   `127.0.0.1:8080`.
//!
//! The providers are [`DetachedStore`]s; this store drives each operation
//! to completion on the calling thread (`structfs_net::block_on`, which
//! parks the thread, never an executor's worker). Like the background HTTP
//! broker, an edge mount must not be created or dropped inside a Tokio
//! runtime. Unmounting releases the view: its listeners, connections and
//! sockets close and host ports are freed.

use std::collections::BTreeMap;
use std::task::Poll;

use serde::{Deserialize, Serialize};
use structfs_core_store::{DetachedStore, Error, Path, Reader, Record, Writer};
use structfs_net::{block_on, poll_once, Edge, MemoryNetwork, Policy, Release};

/// The fields of a `{"type": "network"}` mount. Unknown fields are
/// refused, so a misspelt policy rule is an error rather than ignored.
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
}

/// A published port: a listen on guest TCP port `guest` opens on the host
/// at `host` (`addr:port`, port nonzero).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Publication {
    /// The port the REPL user listens on.
    pub guest: u16,
    /// The host address it opens at, `addr:port`.
    pub host: String,
}

impl Publication {
    /// Publish guest TCP port `guest` at host address `host`.
    pub fn new(guest: u16, host: impl Into<String>) -> Self {
        Self {
            guest,
            host: host.into(),
        }
    }
}

impl NetworkConfig {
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
}

/// A provider view the store drives: the profile plus [`Release`].
trait View: DetachedStore + Release + Sync {}
impl<T: DetachedStore + Release + Sync> View for T {}

/// How operations are driven to completion.
enum Driver {
    /// Everything completes on its first poll; a pending `ready` could
    /// only be woken by a later command, so it is refused.
    Inline,
    /// Socket tasks run on this runtime; operations park the calling
    /// thread until they complete. `Some` until drop.
    Edge(Option<tokio::runtime::Runtime>),
}

/// A network provider mounted in the REPL; see the module docs.
pub struct NetworkStore {
    view: Box<dyn View>,
    driver: Driver,
}

impl NetworkStore {
    /// Build the provider `config` describes.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for a malformed rule or address, or fields that do
    /// not belong to the chosen provider (policy rules on the in-memory
    /// network, interfaces or names on the edge); `Store` when the edge's
    /// runtime cannot start.
    ///
    /// # Panics
    ///
    /// Building an edge panics inside a Tokio runtime; see the module docs.
    pub fn new(config: &NetworkConfig) -> Result<Self, Error> {
        if config.edge {
            Self::edge(config)
        } else {
            Self::memory(config)
        }
    }

    fn memory(config: &NetworkConfig) -> Result<Self, Error> {
        if !config.allow.is_empty() || !config.publish.is_empty() {
            return Err(Error::invalid_argument(
                "allow and publish are policy rules for the host edge; \
                 add \"edge\": true (the in-memory network reaches only itself)",
            ));
        }
        let mut network = MemoryNetwork::new();
        for (name, addrs) in &config.interfaces {
            network = network.with_interface(name.clone(), addrs.clone());
        }
        for (name, addrs) in &config.names {
            network = network.with_name(name.clone(), addrs.clone());
        }
        Ok(Self {
            view: Box::new(network),
            driver: Driver::Inline,
        })
    }

    fn edge(config: &NetworkConfig) -> Result<Self, Error> {
        if !config.interfaces.is_empty() || !config.names.is_empty() {
            return Err(Error::invalid_argument(
                "interfaces and names configure the in-memory network; \
                 the edge serves the host's",
            ));
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("structfs-repl-network")
            .enable_all()
            .build()
            .map_err(|e| Error::store("network", "mount", e.to_string()))?;
        let mut policy = Policy::new(Edge::new(runtime.handle().clone()));
        for pattern in &config.allow {
            policy = policy.allow(pattern)?;
        }
        for publication in &config.publish {
            policy = policy.publish(publication.guest, &publication.host)?;
        }
        Ok(Self {
            view: Box::new(policy),
            driver: Driver::Edge(Some(runtime)),
        })
    }

    /// Drive one operation's future to completion.
    fn drive<T>(
        &self,
        future: structfs_core_store::DetachedFuture<T>,
        path: &Path,
    ) -> Result<T, Error> {
        match self.driver {
            Driver::Edge(_) => block_on(future),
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
        let future = self.view.read_detached(from);
        self.drive(future, from)
    }
}

impl Writer for NetworkStore {
    fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
        let future = self.view.write_detached(to, data);
        self.drive(future, to)
    }
}

impl Drop for NetworkStore {
    fn drop(&mut self) {
        // Close every handle (freeing host ports), then stop the socket
        // tasks without waiting for them.
        self.view.release();
        if let Driver::Edge(runtime) = &mut self.driver {
            if let Some(runtime) = runtime.take() {
                runtime.shutdown_background();
            }
        }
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
}
