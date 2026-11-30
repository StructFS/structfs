//! The REPL's mount configurations and the factory that builds them.
//!
//! `structfs-core-store`'s [`MountStore`](structfs_core_store::mount_store::MountStore)
//! owns only the mount mechanism; the set of store types a mount can name
//! lives here. A config is written as a map to `ctx/mounts/<name>`:
//!
//! ```text
//! write /ctx/mounts/data  {"type": "memory"}
//! write /ctx/mounts/state {"type": "local", "path": "/tmp/state.json"}
//! write /ctx/mounts/api   {"type": "http", "url": "https://api.example.com"}
//! ```

use serde::{Deserialize, Serialize};

use structfs_core_store::{
    mount_store::StoreFactory, overlay_store::StoreBox, Error, MemoryStore, Value,
};
use structfs_http::{BackgroundHttpBrokerStore, HttpBrokerStore, HttpClientStore};
use structfs_json_store::{BackedStore, JsonFileBacking, JsonlFileBacking, LogStore};
use structfs_sys::SysStore;

use crate::network_store::{NetworkConfig, NetworkStore};
use crate::recording_store::RecordingStore;
use crate::repl_docs_store::ReplDocsStore;
use crate::store_context::RegisterStore;

/// A mount configuration understood by [`CoreReplStoreFactory`].
///
/// The wire form is a map tagged by `type` (lowercase variant name), with
/// the variant's fields alongside: `{"type": "log", "path": "..."}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "lowercase")]
#[non_exhaustive]
pub enum MountConfig {
    /// In-memory store (`MemoryStore`); contents are lost on exit.
    Memory,
    /// A JSON document on disk (`BackedStore` over `JsonFileBacking`):
    /// `path` is the file, created on first write and rewritten atomically
    /// after every write.
    Local { path: String },
    /// Direct HTTP client against a base URL (`HttpClientStore`): read is
    /// `GET <url>/<path>`, write is `POST`.
    Http { url: String },
    /// Synchronous HTTP broker (`HttpBrokerStore`): write a request, read
    /// its handle to execute it.
    HttpBroker,
    /// Background HTTP broker (`BackgroundHttpBrokerStore`): requests run
    /// on background threads. `"asynchttpbroker"` is accepted as the
    /// pre-0.5 name.
    #[serde(alias = "asynchttpbroker")]
    BackgroundHttpBroker,
    /// System primitives (env, time, proc, fs, random): unconfined
    /// filesystem access from [`CoreReplStoreFactory`]
    /// (`structfs_sys::SysStore::new`), rooted by
    /// [`ConfinedReplStoreFactory`].
    Sys,
    /// REPL documentation store.
    Repl,
    /// Register storage (session-local named values).
    Registers,
    /// A JSONL append log served as a store (ledgers, transcripts, session
    /// logs): read `/` for every entry, `len` for the count, `entries/{n}`
    /// for one, and page with the `entries/from/{n}` cursor tail. Writing
    /// `append` adds an entry.
    Log { path: String },
    /// A recording directory (as `fw run --record DIR` writes it) as one
    /// read-only tree: the session log at `session`, each block's
    /// transcript at its assembly-scoped key. A session entry's `entry` is
    /// its operation's line in that transcript (`<key>/entries/<entry>`).
    Recording { path: String },
    /// The `structfs.network` profile (TCP/UDP as paths; see
    /// [`NetworkStore`]): `{"type": "network"}` is an in-memory network
    /// (optional `interfaces` and `names`); with `"edge": true` it is host
    /// TCP/UDP behind a policy of `allow` and `publish` rules.
    Network(NetworkConfig),
}

impl MountConfig {
    /// Every mount type with a one-line description, for docs and help.
    pub const TYPES: &'static [(&'static str, &'static str)] = &[
        ("memory", "In-memory store (lost on exit)"),
        (
            "local",
            "A JSON document on disk; {\"path\": FILE}, saved after every write",
        ),
        ("http", "HTTP client for a base URL; {\"url\": URL}"),
        ("httpbroker", "Sync HTTP request broker"),
        (
            "backgroundhttpbroker",
            "Background HTTP request broker (alias: asynchttpbroker)",
        ),
        ("sys", "OS primitives (env, time, proc, fs, random)"),
        ("repl", "The REPL's own documentation"),
        ("registers", "Session-local named values"),
        (
            "log",
            "A JSONL append log (ledger, transcript, session log); page with entries/from/{n}",
        ),
        (
            "recording",
            "A recorded run's directory, read-only: session timeline plus per-block transcripts",
        ),
        (
            "network",
            "TCP/UDP as paths: in-memory, or {\"edge\": true, \"allow\": [HOST:PORT], \"publish\": [{\"guest\": PORT, \"host\": ADDR:PORT}]} for host sockets",
        ),
    ];

    /// Decode a config from the value written to `ctx/mounts/<name>`.
    /// Malformed configs are `Error::InvalidArgument`.
    pub fn from_value(value: Value) -> Result<Self, Error> {
        if !matches!(value, Value::Map(_)) {
            return Err(Error::invalid_argument("mount config must be a map"));
        }
        structfs_serde_store::from_value(value)
            .map_err(|e| Error::invalid_argument(format!("invalid mount config: {e}")))
    }

    /// Encode a config in its wire form.
    pub fn to_value(&self) -> Result<Value, Error> {
        structfs_serde_store::to_value(self)
    }
}

/// A default mount: where the REPL mounts it at startup and what it is.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct DefaultMount {
    /// Mount name (path without the leading `/`).
    pub name: &'static str,
    /// The store mounted there.
    pub kind: DefaultMountKind,
    /// One-line description for help and the README.
    pub summary: &'static str,
}

/// How a [`DefaultMount`] is created.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum DefaultMountKind {
    /// Created by the factory from this config.
    Config(fn() -> MountConfig),
    /// The help store, which shares state with the context and is mounted
    /// last so it indexes every other mount's docs.
    Help,
}

/// The mounts every REPL session starts with, in mount order. This is the
/// single source for the startup code, `help`, and the README table.
pub const DEFAULT_MOUNTS: &[DefaultMount] = &[
    DefaultMount {
        name: "ctx/repl",
        kind: DefaultMountKind::Config(|| MountConfig::Repl),
        summary: "REPL documentation",
    },
    DefaultMount {
        name: "ctx/http",
        kind: DefaultMountKind::Config(|| MountConfig::BackgroundHttpBroker),
        summary: "HTTP broker (background threads)",
    },
    DefaultMount {
        name: "ctx/http_sync",
        kind: DefaultMountKind::Config(|| MountConfig::HttpBroker),
        summary: "HTTP broker (sync, blocks on read)",
    },
    DefaultMount {
        name: "ctx/sys",
        kind: DefaultMountKind::Config(|| MountConfig::Sys),
        summary: "System primitives (env, time, random, proc, fs); unconfined filesystem access",
    },
    DefaultMount {
        name: "ctx/registers",
        kind: DefaultMountKind::Config(|| MountConfig::Registers),
        summary: "Registers (session-local named values)",
    },
    DefaultMount {
        name: "ctx/help",
        kind: DefaultMountKind::Help,
        summary: "Documentation system",
    },
];

/// Factory for creating stores from [`MountConfig`]s.
///
/// This is the default factory used by `StoreContext`. Every failure is
/// the store's own typed error (an unparseable `http` URL or a missing
/// `recording` directory is `InvalidArgument`, ...), passed through
/// unchanged.
pub struct CoreReplStoreFactory;

impl StoreFactory for CoreReplStoreFactory {
    type Config = MountConfig;

    fn create(&self, config: &MountConfig) -> Result<StoreBox, Error> {
        Ok(match config {
            MountConfig::Memory => Box::new(MemoryStore::new()),
            MountConfig::Local { path } => Box::new(BackedStore::open(JsonFileBacking::new(path))?),
            MountConfig::Http { url } => Box::new(HttpClientStore::new(url)?),
            MountConfig::HttpBroker => Box::new(HttpBrokerStore::with_default_timeout()?),
            MountConfig::BackgroundHttpBroker => {
                Box::new(BackgroundHttpBrokerStore::with_default_timeout()?)
            }
            MountConfig::Sys => Box::new(SysStore::new()),
            MountConfig::Repl => Box::new(ReplDocsStore::new()),
            MountConfig::Registers => Box::new(RegisterStore::new()),
            MountConfig::Log { path } => Box::new(LogStore::open(JsonlFileBacking::new(path))?),
            MountConfig::Recording { path } => Box::new(RecordingStore::open(path)?),
            MountConfig::Network(config) => Box::new(NetworkStore::new(config)?),
        })
    }

    fn config_from_value(&self, value: Value) -> Result<MountConfig, Error> {
        MountConfig::from_value(value)
    }

    fn config_to_value(&self, config: &MountConfig) -> Result<Value, Error> {
        config.to_value()
    }
}

/// A factory for a REPL that must not reach past one directory or onto
/// the network: every mount type the REPL offers is confined to `root`.
///
/// | Mount type | Confined factory |
/// |---|---|
/// | `sys` (including the default `/ctx/sys`) | `SysStore::rooted(root)`: fs inside `root`, empty `env` and `proc/self/env`, read-only `proc/self/cwd`, empty `proc/self/args`, no `proc/self/exe` (see `structfs_sys::SysStore::rooted` for what it does not confine: pid, clocks, randomness) |
/// | `local`, `log`, `recording` | `path` is resolved by the rooted fs's own rule ([`structfs_sys::confine_path`]) — relative to `root`, or absolute only inside it — and must stay inside `root` after symlink resolution; anything else, including a path through a dangling symlink (creating through it would write wherever it points), is `PermissionDenied`. A path with a `..` component, or naming the root itself, is refused outright. Recordings never follow symlinks inside the directory. |
/// | `http`, `httpbroker`, `backgroundhttpbroker`, `network` with `"edge": true` | `PermissionDenied`, unless [`with_network`](Self::with_network) allows them (then unconfined, as in [`CoreReplStoreFactory`]) |
/// | `memory`, `repl`, `registers`, `network` (in-memory) | unchanged: they hold no host resources |
///
/// Checks happen when a mount is created; another process that swaps a
/// directory for a symlink afterwards is outside this guarantee, as for
/// `SysStore::rooted`. Build the REPL with
/// [`StoreContext::confined`](crate::StoreContext::confined), which also
/// skips the default broker mounts while the network is refused:
///
/// ```
/// use structfs_repl::{ConfinedReplStoreFactory, ReplCore, StoreContext};
///
/// let root = tempfile::tempdir().unwrap();
/// let factory = ConfinedReplStoreFactory::new(root.path()).unwrap();
/// let core = ReplCore::with_context(StoreContext::confined(factory));
/// # drop(core);
/// ```
pub struct ConfinedReplStoreFactory {
    root: std::path::PathBuf,
    network: bool,
}

impl ConfinedReplStoreFactory {
    /// Confine every mount to the existing directory `root` (canonicalized),
    /// with the network refused.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` when `root` is not an existing directory.
    pub fn new(root: impl AsRef<std::path::Path>) -> Result<Self, Error> {
        let root = root.as_ref();
        let canonical = std::fs::canonicalize(root)
            .ok()
            .filter(|path| path.is_dir())
            .ok_or_else(|| {
                Error::invalid_argument(format!("'{}' is not a directory", root.display()))
            })?;
        Ok(Self {
            root: canonical,
            network: false,
        })
    }

    /// Allow (`true`) or refuse (`false`, the default) the `http`, broker
    /// and edge `network` mount types. Allowed, they are as unconfined as in
    /// [`CoreReplStoreFactory`].
    pub fn with_network(mut self, network: bool) -> Self {
        self.network = network;
        self
    }

    /// The confinement directory (canonical).
    pub fn root(&self) -> &std::path::Path {
        &self.root
    }

    /// Whether this factory builds `config` at all (it refuses the network
    /// types unless allowed). Paths are checked only by `create`.
    ///
    /// Exhaustive on purpose: a new [`MountConfig`] variant does not
    /// compile here until its network reach is decided.
    pub fn permits(&self, config: &MountConfig) -> bool {
        match config {
            MountConfig::Http { .. }
            | MountConfig::HttpBroker
            | MountConfig::BackgroundHttpBroker
            | MountConfig::Network(NetworkConfig { edge: true, .. }) => self.network,
            MountConfig::Memory
            | MountConfig::Local { .. }
            | MountConfig::Sys
            | MountConfig::Repl
            | MountConfig::Registers
            | MountConfig::Log { .. }
            | MountConfig::Recording { .. }
            | MountConfig::Network(NetworkConfig { edge: false, .. }) => true,
        }
    }

    /// `raw` resolved inside the root: relative to it, or absolute inside
    /// it, with every existing prefix's symlinks resolved.
    fn confine(&self, raw: &str) -> Result<std::path::PathBuf, Error> {
        use std::path::Component;
        let requested = std::path::Path::new(raw);
        let outside =
            || Error::permission_denied(format!("'{raw}' is outside the confinement directory"));
        if requested
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        {
            return Err(outside());
        }
        // The rooted fs's own rule: symlinks resolved on every existing
        // component, a dangling one refused (creating through it would
        // write wherever it points), other failures propagated.
        let resolved = structfs_sys::confine_path(&self.root, raw)?;
        if resolved == self.root {
            return Err(outside());
        }
        Ok(resolved)
    }
}

impl StoreFactory for ConfinedReplStoreFactory {
    type Config = MountConfig;

    fn create(&self, config: &MountConfig) -> Result<StoreBox, Error> {
        if !self.permits(config) {
            return Err(Error::permission_denied(
                "network mounts are not allowed in this REPL",
            ));
        }
        // Exhaustive on purpose: a new variant does not compile here until
        // its confinement is decided (see the table on this type).
        Ok(match config {
            MountConfig::Sys => Box::new(SysStore::rooted(&self.root)?),
            MountConfig::Local { path } => Box::new(BackedStore::open(JsonFileBacking::new(
                self.confine(path)?,
            ))?),
            MountConfig::Log { path } => {
                Box::new(LogStore::open(JsonlFileBacking::new(self.confine(path)?))?)
            }
            MountConfig::Recording { path } => Box::new(RecordingStore::open(self.confine(path)?)?),
            // Hold no host resources, or (network types) refused above
            // unless allowed, then unconfined.
            unconfined @ (MountConfig::Memory
            | MountConfig::Repl
            | MountConfig::Registers
            | MountConfig::Http { .. }
            | MountConfig::HttpBroker
            | MountConfig::BackgroundHttpBroker
            | MountConfig::Network(_)) => CoreReplStoreFactory.create(unconfined)?,
        })
    }

    fn config_from_value(&self, value: Value) -> Result<MountConfig, Error> {
        MountConfig::from_value(value)
    }

    fn config_to_value(&self, config: &MountConfig) -> Result<Value, Error> {
        config.to_value()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use collection_literals::btree;
    use structfs_core_store::{path, Reader, Record, Writer};

    fn tagged(fields: &[(&str, &str)]) -> Value {
        Value::Map(
            fields
                .iter()
                .map(|(k, v)| (k.to_string(), Value::from(*v)))
                .collect(),
        )
    }

    /// The pre-0.5 wire form of every config that still exists, as core-store's
    /// hand-rolled converter wrote it. These must be byte-for-byte stable.
    fn legacy_wire_forms() -> Vec<(Value, MountConfig)> {
        vec![
            (tagged(&[("type", "memory")]), MountConfig::Memory),
            (
                tagged(&[("type", "local"), ("path", "/tmp/test")]),
                MountConfig::Local {
                    path: "/tmp/test".into(),
                },
            ),
            (
                tagged(&[("type", "http"), ("url", "https://api.example.com")]),
                MountConfig::Http {
                    url: "https://api.example.com".into(),
                },
            ),
            (tagged(&[("type", "httpbroker")]), MountConfig::HttpBroker),
            (tagged(&[("type", "sys")]), MountConfig::Sys),
            (tagged(&[("type", "repl")]), MountConfig::Repl),
            (tagged(&[("type", "registers")]), MountConfig::Registers),
            (
                tagged(&[("type", "log"), ("path", "/tmp/log.jsonl")]),
                MountConfig::Log {
                    path: "/tmp/log.jsonl".into(),
                },
            ),
            (
                tagged(&[("type", "recording"), ("path", "/tmp/rec")]),
                MountConfig::Recording {
                    path: "/tmp/rec".into(),
                },
            ),
        ]
    }

    #[test]
    fn wire_form_is_unchanged_for_existing_configs() {
        for (wire, config) in legacy_wire_forms() {
            assert_eq!(MountConfig::from_value(wire.clone()).unwrap(), config);
            assert_eq!(config.to_value().unwrap(), wire, "{config:?}");
        }
    }

    #[test]
    fn background_broker_accepts_the_old_tag_and_lists_the_new_one() {
        let old = MountConfig::from_value(tagged(&[("type", "asynchttpbroker")])).unwrap();
        let new = MountConfig::from_value(tagged(&[("type", "backgroundhttpbroker")])).unwrap();
        assert_eq!(old, MountConfig::BackgroundHttpBroker);
        assert_eq!(new, MountConfig::BackgroundHttpBroker);
        assert_eq!(
            old.to_value().unwrap(),
            tagged(&[("type", "backgroundhttpbroker")])
        );
    }

    #[test]
    fn types_table_names_every_variant() {
        let names: Vec<&str> = MountConfig::TYPES.iter().map(|(n, _)| *n).collect();
        for (wire, _) in legacy_wire_forms() {
            let Value::Map(map) = wire else { panic!() };
            let Some(Value::String(t)) = map.get("type") else {
                panic!()
            };
            assert!(names.contains(&t.as_str()), "{t} missing from TYPES");
        }
        assert!(names.contains(&"backgroundhttpbroker"));
    }

    #[test]
    fn network_configs_round_trip_and_refuse_unknown_fields() {
        let json = |text: &str| {
            structfs_serde_store::json_to_value(serde_json::from_str(text).unwrap()).unwrap()
        };
        let memory = MountConfig::from_value(tagged(&[("type", "network")])).unwrap();
        assert_eq!(memory, MountConfig::Network(NetworkConfig::memory()));
        assert_eq!(memory.to_value().unwrap(), tagged(&[("type", "network")]));
        assert!(names_in_types().contains(&"network"));

        let edge = json(
            r#"{"type": "network", "edge": true, "allow": ["*:443"],
                "publish": [{"guest": 80, "host": "127.0.0.1:8080"}]}"#,
        );
        let config = MountConfig::from_value(edge.clone()).unwrap();
        assert_eq!(
            config,
            MountConfig::Network(
                NetworkConfig::edge()
                    .allow("*:443")
                    .publish(80, "127.0.0.1:8080")
            )
        );
        assert_eq!(config.to_value().unwrap(), edge);

        let scripted = json(
            r#"{"type": "network", "interfaces": {"eth0": ["10.0.0.2"]},
                "names": {"web": ["10.0.0.2"]}}"#,
        );
        let config = MountConfig::from_value(scripted.clone()).unwrap();
        assert_eq!(config.to_value().unwrap(), scripted);

        // A misspelt policy rule is an error, not an empty policy.
        for bad in [
            r#"{"type": "network", "edge": true, "alow": ["*:*"]}"#,
            r#"{"type": "network", "edge": true, "publish": [{"guest": 80, "hots": "x"}]}"#,
            r#"{"type": "network", "edge": true, "publish": [{"guest": 70000, "host": "a:1"}]}"#,
        ] {
            let err = MountConfig::from_value(json(bad)).unwrap_err();
            assert!(matches!(err, Error::InvalidArgument { .. }), "{bad}: {err}");
        }
    }

    fn names_in_types() -> Vec<&'static str> {
        MountConfig::TYPES.iter().map(|(n, _)| *n).collect()
    }

    #[test]
    fn malformed_configs_are_invalid_argument() {
        for bad in [
            Value::from("not a map"),
            Value::Map(Default::default()),
            tagged(&[("type", "unknown")]),
            // The help store is built in: a second, unindexed one would
            // list no topics, so it is not a mount type.
            tagged(&[("type", "help")]),
            tagged(&[("type", "structfs"), ("url", "https://x")]),
            tagged(&[("type", "local")]),
            tagged(&[("type", "http")]),
            tagged(&[("type", "log")]),
            tagged(&[("type", "recording")]),
            Value::Map(btree! {"type".to_string() => Value::Integer(1)}),
        ] {
            let err = MountConfig::from_value(bad.clone()).unwrap_err();
            assert!(
                matches!(err, Error::InvalidArgument { .. }),
                "{bad:?}: {err}"
            );
        }
    }

    #[test]
    fn local_mount_persists_a_json_document() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("state.json");
        let config = MountConfig::Local {
            path: file.to_string_lossy().into_owned(),
        };

        let mut store = CoreReplStoreFactory.create(&config).unwrap();
        store
            .write(&path!("users/alice"), Record::parsed(Value::from("Alice")))
            .unwrap();
        drop(store);
        assert!(file.exists());

        let mut reopened = CoreReplStoreFactory.create(&config).unwrap();
        assert_eq!(
            reopened
                .read(&path!("users/alice"))
                .unwrap()
                .unwrap()
                .as_value(),
            Some(&Value::from("Alice"))
        );
    }

    #[test]
    fn http_mount_builds_a_client_store() {
        assert!(CoreReplStoreFactory
            .create(&MountConfig::Http {
                url: "https://api.example.com".into(),
            })
            .is_ok());
        let err = CoreReplStoreFactory
            .create(&MountConfig::Http {
                url: "not a url".into(),
            })
            .err()
            .expect("an unparseable base URL is refused");
        assert!(matches!(err, Error::InvalidArgument { .. }), "{err}");
    }

    #[test]
    fn factory_failures_keep_their_typed_errors() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("absent");
        let err = CoreReplStoreFactory
            .create(&MountConfig::Recording {
                path: missing.to_string_lossy().into_owned(),
            })
            .err()
            .expect("a missing recording directory is refused");
        assert!(matches!(err, Error::InvalidArgument { .. }), "{err}");
    }

    #[test]
    fn factory_creates_every_config_free_store() {
        for config in [
            MountConfig::Memory,
            MountConfig::HttpBroker,
            MountConfig::BackgroundHttpBroker,
            MountConfig::Sys,
            MountConfig::Repl,
            MountConfig::Registers,
            MountConfig::Network(NetworkConfig::memory()),
            MountConfig::Network(NetworkConfig::edge()),
        ] {
            assert!(CoreReplStoreFactory.create(&config).is_ok(), "{config:?}");
        }
    }

    #[test]
    fn default_mount_names_are_unique_and_help_is_last() {
        let mut names: Vec<&str> = DEFAULT_MOUNTS.iter().map(|m| m.name).collect();
        assert!(matches!(
            DEFAULT_MOUNTS.last().unwrap().kind,
            DefaultMountKind::Help
        ));
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), DEFAULT_MOUNTS.len());
    }

    /// The README's "Default Mounts" table is generated from
    /// [`DEFAULT_MOUNTS`]; this fails when the two drift.
    #[test]
    fn readme_default_mount_table_matches_the_code() {
        let readme = include_str!("../README.md");
        let expected: String = DEFAULT_MOUNTS
            .iter()
            .map(|m| format!("| `/{}` | {} |\n", m.name, m.summary))
            .collect();
        assert!(
            readme.contains(&expected),
            "README default-mount table is stale; it should contain:\n{expected}"
        );
    }
}

#[cfg(all(test, unix))]
mod confined_tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use structfs_core_store::{path, Record, Writer};

    fn log(p: &str) -> MountConfig {
        MountConfig::Log { path: p.into() }
    }
    fn local(p: &str) -> MountConfig {
        MountConfig::Local { path: p.into() }
    }
    fn rec(p: &str) -> MountConfig {
        MountConfig::Recording { path: p.into() }
    }

    fn denied(result: Result<StoreBox, Error>) -> bool {
        matches!(result, Err(Error::PermissionDenied { .. }))
    }

    #[test]
    fn dangling_symlinks_out_of_the_root_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let factory = ConfinedReplStoreFactory::new(root.path()).unwrap();
        for (name, config) in [
            ("evil.jsonl", log("evil.jsonl")),
            ("evil.json", local("evil.json")),
            ("evil-dir", rec("evil-dir")),
            ("evil-parent", log("evil-parent/new.jsonl")),
        ] {
            let target = out.path().join(format!("created-{name}"));
            symlink(&target, root.path().join(name)).unwrap();
            assert!(denied(factory.create(&config)), "{name}");
            assert!(!target.exists(), "{name}");
        }
        // Mounting through the REPL is refused the same way, and nothing is
        // written outside.
        let mut ctx = crate::StoreContext::confined(factory);
        let mounted = ctx.write(
            &path!("ctx/mounts/x"),
            log("evil.jsonl").to_value().unwrap(),
        );
        assert!(mounted.is_err());
        assert_eq!(std::fs::read_dir(out.path()).unwrap().count(), 0);
    }

    #[test]
    fn existing_symlinks_out_of_the_root_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        std::fs::write(out.path().join("f.jsonl"), "").unwrap();
        std::fs::write(out.path().join("f.json"), "{}").unwrap();
        symlink(out.path().join("f.jsonl"), root.path().join("l.jsonl")).unwrap();
        symlink(out.path().join("f.json"), root.path().join("l.json")).unwrap();
        symlink(out.path(), root.path().join("d")).unwrap();
        let factory = ConfinedReplStoreFactory::new(root.path()).unwrap();
        for config in [
            log("l.jsonl"),
            local("l.json"),
            rec("d"),
            log("d/f.jsonl"),
            log("d/new.jsonl"),
            log("d/a/b/new.jsonl"),
            log(""),
            log("."),
            rec(&factory.root().display().to_string()),
        ] {
            assert!(denied(factory.create(&config)), "{config:?}");
        }
        // A sibling whose name extends the root's is outside it.
        let sibling = format!("{}x/z.jsonl", factory.root().display());
        assert!(denied(factory.create(&log(&sibling))));
    }

    #[test]
    fn symlinks_and_absolute_paths_inside_the_root_work() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("real")).unwrap();
        symlink(root.path().join("real"), root.path().join("alias")).unwrap();
        let factory = ConfinedReplStoreFactory::new(root.path()).unwrap();
        let mut store = factory.create(&log("alias/x.jsonl")).unwrap();
        store
            .write(&path!("append"), Record::parsed(Value::from("ok")))
            .unwrap();
        assert!(root.path().join("real/x.jsonl").exists());
        let absolute = format!("{}/y.jsonl", factory.root().display());
        assert!(factory.create(&log(&absolute)).is_ok());
    }

    #[test]
    fn a_symlink_loop_is_an_error_not_a_mount() {
        let root = tempfile::tempdir().unwrap();
        symlink(root.path().join("b"), root.path().join("a")).unwrap();
        symlink(root.path().join("a"), root.path().join("b")).unwrap();
        let factory = ConfinedReplStoreFactory::new(root.path()).unwrap();
        assert!(factory.create(&log("a/x.jsonl")).is_err());
    }
}
