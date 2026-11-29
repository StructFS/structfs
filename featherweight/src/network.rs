//! The network `fw` grants: the `$net` import.
//!
//! An assembly asks for the network the way it asks for anything — it
//! declares an import and wires it into the blocks that may use it:
//!
//! ```yaml
//! imports:
//!   net: "structfs.network (isotope/spec/15)"
//! wiring:
//!   - "web:/services/network -> $net"
//!   - "db:/services/network -> $net"
//! ```
//!
//! [`NetworkGrant::import`] provides `$net` as an instanced import: every
//! block wired to it gets its own view, and the views of one run share one
//! [`Switch`]. A block's view is
//!
//! ```text
//! Resume(Union(switch.endpoint(<block name>), Policy(Edge)))
//! ```
//!
//! so `connect {to: "db:5432"}` from `web` reaches the listener block `db`
//! opened on its port 5432 (links first), and anything the switch does not
//! resolve goes to the host edge, where the block's [`Policy`] decides:
//! outbound connections only to `--allow-connect` patterns, host listeners
//! only on `--publish`ed ports (a listen on an unpublished port opens on the
//! switch alone). [`Resume`] keeps the block's handle ids meaningful across
//! a seek handoff (spec 15, *Seek*).
//!
//! A block with no `$net` wire has no `services/network`: its reads and
//! writes there are `PermissionDenied`, like any unwired path. Blocks wired
//! to `$net` start eagerly with the assembly, so a server block is
//! listening without anything poking it first.
//!
//! Each block's switch endpoint is keyed by its full path and scoped to its
//! assembly instance: blocks reach each other by local name only within one
//! assembly, so a nested `svc/web` and the top `web` are two hosts. The
//! edge never reaches the host's loopback (every `127.0.0.0/8`, `::1` and
//! unspecified spelling is the block's own, on the switch), and every
//! `local` reads with the block's own name as its address — an outbound
//! host connection's with a port from the block's switch endpoint's own
//! ephemeral counter, never the host's. When a block
//! stops, its view is released: its listeners close and its published
//! host ports are freed while the assembly runs on.

use std::collections::BTreeSet;
use std::str::FromStr;
use std::sync::Arc;

use featherweight_runtime::{
    async_host_store, instanced_host_store, resumable_host_store, AssemblyDef, HostStore, Replayed,
    SeekResume,
};
use structfs_core_store::{
    DetachedFuture, DetachedReader, DetachedWriter, Error, Path, Record, Value,
};
use structfs_net::{
    is_local_host, Edge, EdgeConfig, Endpoint, MemoryNetwork, Policy, Release, Resume, Switch,
    Union,
};

/// The import name `fw` provides the network as.
pub const IMPORT: &str = "net";

/// A `--publish` rule: `[BLOCK=][ADDR:]HOST_PORT:GUEST_PORT`. The guest's
/// TCP port `guest` is reachable at host `host` (`ADDR` defaults to
/// `127.0.0.1`: publishing beyond loopback is an explicit choice). Without
/// `BLOCK`, the rule applies to the assembly's public block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Publication {
    /// The block whose listener is published (`None`: the public block).
    pub block: Option<String>,
    /// The guest port.
    pub guest: u16,
    /// The host address, `addr:port`.
    pub host: String,
}

fn nonzero_port(text: &str, what: &str) -> Result<u16, String> {
    match text.parse::<u16>() {
        Ok(0) | Err(_) => Err(format!("{what} '{text}' is not a port in 1..=65535")),
        Ok(port) => Ok(port),
    }
}

/// Split an optional `BLOCK=` qualifier.
fn qualified(text: &str) -> (Option<String>, &str) {
    match text.split_once('=') {
        Some((block, rest)) => (Some(block.to_string()), rest),
        None => (None, text),
    }
}

impl FromStr for Publication {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let (block, rest) = qualified(text);
        let shape = || format!("'{text}' is not [BLOCK=][ADDR:]HOST_PORT:GUEST_PORT");
        let (host, guest) = rest.rsplit_once(':').ok_or_else(shape)?;
        let guest = nonzero_port(guest, "guest port")?;
        let host = if host.contains(':') {
            let endpoint = Endpoint::parse(host).map_err(|_| shape())?;
            nonzero_port(&endpoint.port.to_string(), "host port")?;
            endpoint.to_string()
        } else {
            Endpoint::new("127.0.0.1", nonzero_port(host, "host port")?).to_string()
        };
        Ok(Self { block, guest, host })
    }
}

/// An `--allow-connect` rule: `[BLOCK=]HOST:PORT`, either part `*`
/// (`*:443`, `example.com:*`, `[::1]:80`). Without `BLOCK`, it applies to
/// every block granted the network.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectRule {
    /// The block it applies to (`None`: every block).
    pub block: Option<String>,
    /// The `host:port` pattern.
    pub pattern: String,
}

impl FromStr for ConnectRule {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let (block, pattern) = qualified(text);
        // The policy is the one parser of patterns.
        Policy::new(MemoryNetwork::new())
            .allow(pattern)
            .map_err(|_| format!("'{text}' is not [BLOCK=]HOST:PORT (either part may be *)"))?;
        // A guest's loopback is its own: the host's is never granted.
        let host = pattern.rsplit_once(':').map(|(host, _)| host).unwrap_or("");
        if host != "*" && is_local_host(host) {
            return Err(format!(
                "'{text}': the host's loopback and unspecified addresses are never \
                 reachable from a guest (its own loopback stays on the switch)"
            ));
        }
        Ok(Self {
            block,
            pattern: pattern.to_string(),
        })
    }
}

/// What `fw` grants an assembly's blocks: publications and an outbound
/// allowlist over one switch and the host edge.
#[derive(Clone, Debug, Default)]
pub struct NetworkGrant {
    /// `--publish` rules.
    pub publish: Vec<Publication>,
    /// `--allow-connect` rules.
    pub allow: Vec<ConnectRule>,
}

impl NetworkGrant {
    /// Whether any rule was given.
    pub fn is_empty(&self) -> bool {
        self.publish.is_empty() && self.allow.is_empty()
    }

    /// Check the rules against the assembly they will grant (nested
    /// assembly files read from `base_dir`): it imports `$net`, every named
    /// block — a path from the top assembly, `web` or `svc/web` — is one
    /// that will receive `$net` (wired to it directly, or through nested
    /// assemblies' import bindings), unqualified `--publish` has a
    /// networked public block, no block publishes a guest port twice, and
    /// no two publications claim overlapping host addresses (the same
    /// port on the same address, or on a wildcard and anything).
    pub fn check(&self, def: &AssemblyDef, base_dir: &std::path::Path) -> Result<(), String> {
        let imports = def.imports.contains_key(IMPORT);
        if !self.is_empty() && !imports {
            return Err(format!(
                "--publish and --allow-connect need an assembly that imports ${IMPORT} \
                 (assembly '{}' does not)",
                def.name
            ));
        }
        let networked = if imports {
            networked_blocks(def, base_dir)?
        } else {
            BTreeSet::new()
        };
        let blocks = self
            .publish
            .iter()
            .map(|p| p.block.as_deref().unwrap_or(def.public.as_str()))
            .chain(self.allow.iter().filter_map(|a| a.block.as_deref()));
        for block in blocks {
            if !networked.contains(block) {
                let known: Vec<&str> = networked.iter().map(String::as_str).collect();
                return Err(format!(
                    "block '{block}' does not receive ${IMPORT} in assembly '{}', so it has \
                     no network to publish or connect from (blocks that do: {})",
                    def.name,
                    if known.is_empty() {
                        "none".to_string()
                    } else {
                        known.join(", ")
                    }
                ));
            }
        }
        let mut guests = BTreeSet::new();
        for publication in &self.publish {
            let block = publication.block.as_deref().unwrap_or(def.public.as_str());
            if !guests.insert((block, publication.guest)) {
                return Err(format!(
                    "guest port {} of block '{block}' is published twice",
                    publication.guest
                ));
            }
        }
        for (i, a) in self.publish.iter().enumerate() {
            for b in &self.publish[i + 1..] {
                if overlaps(&a.host, &b.host) {
                    return Err(format!("{} and {} are the same host port", a.host, b.host));
                }
            }
        }
        Ok(())
    }

    /// The `$net` import for the top assembly `assembly` (whose public
    /// block, `public`, unqualified `--publish` rules apply to): one switch
    /// for the run, and for each block a [`Policy`]-wrapped [`Edge`] running
    /// its sockets on `runtime`.
    pub fn import(
        &self,
        runtime: tokio::runtime::Handle,
        assembly: &str,
        public: &str,
    ) -> HostStore {
        let switch = Switch::new();
        let grant = self.clone();
        let (top, public) = (format!("{assembly}/"), public.to_string());
        instanced_host_store(move |block: &str, key: &str| {
            // The block's path from the top assembly names it in rules;
            // its scope (its assembly instance) bounds whom it reaches by
            // name.
            let path = key.strip_prefix(&top).unwrap_or(key);
            let scope = key.rsplit_once('/').map(|(scope, _)| scope).unwrap_or("");
            let endpoint = switch.scoped_endpoint(scope, block)?;
            // The host's loopback is never the guest's; every `local` reads
            // with the guest's own (switch) address.
            let host = Edge::with_config(
                runtime.clone(),
                EdgeConfig::default().without_host_loopback(),
            );
            // Outbound host connections show local ports from the
            // endpoint's own counter: one port space for the block.
            let mut edge = Policy::new(host)
                .guest_addr(block)?
                .ephemeral_ports(endpoint.ephemeral_ports());
            for publication in &grant.publish {
                if publication.block.as_deref().unwrap_or(public.as_str()) == path {
                    edge = edge.publish(publication.guest, &publication.host)?;
                }
            }
            for rule in &grant.allow {
                if rule.block.as_deref().is_none_or(|only| only == path) {
                    edge = edge.allow(&rule.pattern)?;
                }
            }
            let view = Resume::new(Union::new(endpoint, edge));
            // Every provider serves the profile's meta lens: its
            // descriptors decide watches and transcript classes.
            Ok(resumable_host_store(view.clone(), Arc::new(NetResume(view))).with_meta_lens())
        })
    }
}

/// Whether two published host addresses claim the same socket: the same
/// port on the same address, or on a wildcard address and any other.
fn overlaps(a: &str, b: &str) -> bool {
    let (Ok(a), Ok(b)) = (Endpoint::parse(a), Endpoint::parse(b)) else {
        return a == b;
    };
    let wildcard = |host: &str| matches!(host, "0.0.0.0" | "::");
    a.port == b.port && (a.host == b.host || wildcard(&a.host) || wildcard(&b.host))
}

/// The blocks of `def` that receive a `$net` instance, by path from it
/// (`web`, `svc/web`): wired to `$net`, or — for a nested assembly wired
/// to it — whatever of the nested assembly is wired to the import that
/// binding feeds. Nested definitions are read from `base_dir`.
pub fn networked_blocks(
    def: &AssemblyDef,
    base_dir: &std::path::Path,
) -> Result<BTreeSet<String>, String> {
    fn walk(
        def: &AssemblyDef,
        import: &str,
        prefix: &str,
        base_dir: &std::path::Path,
        depth: usize,
        found: &mut BTreeSet<String>,
    ) -> Result<(), String> {
        if depth > 32 {
            return Err(format!("assemblies nest too deeply at '{prefix}'"));
        }
        for wire in &def.wiring {
            let featherweight_runtime::WireTarget::Import(name) = &wire.target else {
                continue;
            };
            let Some(block) = def.blocks.get(&wire.block).filter(|_| name == import) else {
                continue;
            };
            let path = format!("{prefix}{}", wire.block);
            let artifact = block.artifact.as_str();
            if [".json", ".yaml", ".yml"]
                .iter()
                .any(|suffix| artifact.ends_with(suffix))
            {
                let source = std::fs::read_to_string(base_dir.join(artifact))
                    .map_err(|e| format!("cannot read nested assembly '{artifact}': {e}"))?;
                let child = AssemblyDef::from_str(&source)
                    .map_err(|e| format!("nested assembly '{artifact}': {e}"))?;
                // A wire on a nesting block binds the import its prefix
                // names.
                walk(
                    &child,
                    &wire.prefix[0],
                    &format!("{path}/"),
                    base_dir,
                    depth + 1,
                    found,
                )?;
            } else {
                found.insert(path);
            }
        }
        Ok(())
    }
    let mut found = BTreeSet::new();
    walk(def, IMPORT, "", base_dir, 0, &mut found)?;
    Ok(found)
}

/// `$net` for a whole-run replay: the transcript answers every operation,
/// so nothing is mounted — no switch, no host sockets, no published ports.
/// Instanced like the live import, so the same blocks start eagerly. A
/// replay takes classes from the transcript's pins, never from a store, so
/// nothing needs this to describe itself; it still serves the profile's
/// descriptors at `meta` (opted in, as the live import is) for whoever
/// asks, and every other operation that reached it would be
/// `PermissionDenied` — so an `observation` path, served live under
/// replay, fails as unmounted.
pub fn unmounted() -> HostStore {
    instanced_host_store(|_: &str, _: &str| Ok(async_host_store(Unmounted).with_meta_lens()))
}

struct Unmounted;

fn not_mounted() -> Error {
    Error::permission_denied("the network is not mounted while a run replays")
}

impl DetachedReader for Unmounted {
    fn read_detached(&mut self, from: &Path) -> DetachedFuture<Option<Record>> {
        let answer = match from.iter().next() {
            Some("meta") => {
                Ok(structfs_net::read_meta(&from.slice(1, from.len())).map(Record::parsed))
            }
            _ => Err(not_mounted()),
        };
        Box::pin(async move { answer })
    }
}

impl DetachedWriter for Unmounted {
    fn write_detached(&mut self, _: &Path, _: Record) -> DetachedFuture<Path> {
        Box::pin(async { Err(not_mounted()) })
    }
}

/// Feeds a seek's replayed prefix to a block's [`Resume`].
struct NetResume<N>(Resume<N>);

fn value_of(record: &Record) -> Option<Value> {
    record
        .clone()
        .into_value(&structfs_serde_store::MultiCodec::standard())
        .ok()
}

impl<N> SeekResume for NetResume<N>
where
    N: structfs_core_store::DetachedStore + Release + Clone + Send + Sync + 'static,
{
    /// The block stopped: close everything its view holds, freeing its
    /// published host ports and failing reads still parked on it.
    fn stopped(&self) {
        self.0.release();
    }

    fn replayed(&self, operation: Replayed<'_>) {
        match operation {
            Replayed::Read { path, answer } => {
                let found = answer.as_ref().ok().and_then(|found| found.as_ref());
                self.0.observe_read(path, found.and_then(value_of).as_ref());
            }
            Replayed::Write { path, data, answer } => {
                if let Some(request) = value_of(data) {
                    self.0.observe_write(path, &request, answer.as_ref().ok());
                }
            }
            _ => {}
        }
    }

    fn resume(&self) -> DetachedFuture<()> {
        let resume = self.0.resume();
        Box::pin(async move {
            resume.await;
            Ok(())
        })
    }
}

/// Parse a byte count: digits, optionally with a `K`, `M` or `G` suffix
/// (powers of 1024; `KiB`, `MiB`, `GiB` and `B` are accepted too).
pub fn parse_bytes(text: &str) -> Result<usize, String> {
    let trimmed = text.trim();
    let digits = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(trimmed.len());
    let (number, suffix) = trimmed.split_at(digits);
    let shift = match suffix.to_ascii_lowercase().as_str() {
        "" | "b" => 0,
        "k" | "kib" => 10,
        "m" | "mib" => 20,
        "g" | "gib" => 30,
        _ => {
            return Err(format!(
                "'{text}' is not a byte count (e.g. 1073741824, 512M, 4G)"
            ))
        }
    };
    number
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_mul(1usize << shift))
        .filter(|n| *n > 0)
        .ok_or_else(|| format!("'{text}' is not a positive byte count"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publications_parse() {
        assert_eq!(
            "8080:80".parse::<Publication>().unwrap(),
            Publication {
                block: None,
                guest: 80,
                host: "127.0.0.1:8080".into()
            }
        );
        assert_eq!(
            "web=0.0.0.0:8080:80".parse::<Publication>().unwrap(),
            Publication {
                block: Some("web".into()),
                guest: 80,
                host: "0.0.0.0:8080".into()
            }
        );
        assert_eq!(
            "[::1]:8443:443".parse::<Publication>().unwrap().host,
            "[::1]:8443"
        );
        for bad in [
            "80",
            "0:80",
            "8080:0",
            "x:80",
            "8080:x",
            "a:b:80",
            "[::1]:0:80",
        ] {
            assert!(bad.parse::<Publication>().is_err(), "{bad}");
        }
    }

    #[test]
    fn connect_rules_parse() {
        assert_eq!(
            "db=*:5432".parse::<ConnectRule>().unwrap(),
            ConnectRule {
                block: Some("db".into()),
                pattern: "*:5432".into()
            }
        );
        assert!("example.com:*"
            .parse::<ConnectRule>()
            .unwrap()
            .block
            .is_none());
        assert!("nope".parse::<ConnectRule>().is_err());
        // The host's loopback is never granted, however spelled.
        for local in [
            "127.0.0.1:5432",
            "localhost:*",
            "127.0.0.2:1",
            "0.0.0.0:80",
            "[::1]:80",
            "[::]:80",
            "[::ffff:127.0.0.1]:80",
            "db=127.0.0.1:5432",
        ] {
            let message = local.parse::<ConnectRule>().unwrap_err();
            assert!(message.contains("never reachable"), "{local}: {message}");
        }
    }

    #[test]
    fn byte_counts_parse() {
        assert_eq!(parse_bytes("1024").unwrap(), 1024);
        assert_eq!(parse_bytes("64M").unwrap(), 64 << 20);
        assert_eq!(parse_bytes("2GiB").unwrap(), 2 << 30);
        assert_eq!(parse_bytes("3k").unwrap(), 3 << 10);
        for bad in ["", "0", "M", "12X", "-1", "99999999999999999999G"] {
            assert!(parse_bytes(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn grants_are_checked_against_the_assembly() {
        let def = AssemblyDef::from_str(
            r#"{"assembly": "a", "blocks": {"web": "builtin:echo", "db": "builtin:kv",
                "other": "builtin:echo"},
                "public": "web", "imports": {"net": "the network"},
                "wiring": ["web:/services/network -> $net", "db:/services/network -> $net"]}"#,
        )
        .unwrap();
        let grant = |publish: &[&str], allow: &[&str]| NetworkGrant {
            publish: publish.iter().map(|p| p.parse().unwrap()).collect(),
            allow: allow.iter().map(|a| a.parse().unwrap()).collect(),
        };
        let here = std::path::Path::new(".");
        grant(
            &[
                "8080:80",
                "db=5432:5432",
                "0.0.0.0:8081:81",
                "[::1]:8080:82",
            ],
            &["*:443", "db=*:*"],
        )
        .check(&def, here)
        .unwrap();
        for (publish, allow, error) in [
            (
                &["ghost=1:1"][..],
                &[][..],
                "block 'ghost' does not receive",
            ),
            (&["other=1:1"], &[], "block 'other' does not receive"),
            (&[], &["other=*:*"], "(blocks that do: db, web)"),
            // One guest port, one publication per block.
            (&["8080:80", "8081:80"], &[], "guest port 80 of block 'web'"),
            // Host addresses overlap: the same, or a wildcard and another.
            (&["1:1", "db=1:2"], &[], "the same host port"),
            (
                &["127.0.0.1:8080:80", "db=0.0.0.0:8080:81"],
                &[],
                "the same host port",
            ),
        ] {
            let message = grant(publish, allow).check(&def, here).unwrap_err();
            assert!(message.contains(error), "{message}");
        }
        let bare = AssemblyDef::from_str(
            r#"{"assembly": "b", "blocks": {"web": "builtin:echo"}, "public": "web"}"#,
        )
        .unwrap();
        NetworkGrant::default().check(&bare, here).unwrap();
        assert!(grant(&["1:1"], &[])
            .check(&bare, here)
            .unwrap_err()
            .contains("imports $net"));
        assert!(overlaps("[::]:1", "[::1]:1") && !overlaps("[::1]:1", "[::1]:2"));
        assert!(overlaps("x", "x") && !overlaps("x", "y"));
    }

    /// Rules name blocks by path, nested assemblies included; a nesting
    /// block is not itself networked, and an unreadable nested file is an
    /// error.
    #[test]
    fn nested_blocks_are_named_by_path() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("svc.json"),
            r#"{"assembly": "svc", "blocks": {"web": "builtin:echo", "cache": "builtin:kv",
                "deep": "deep.yaml"}, "public": "web", "imports": {"network": "n"},
                "wiring": ["web:/services/network -> $network",
                           "deep:/net -> $network"]}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("deep.yaml"),
            "assembly: deep\nblocks:\n  leaf: builtin:echo\npublic: leaf\n\
             imports:\n  net: n\nwiring:\n  - \"leaf:/services/network -> $net\"\n",
        )
        .unwrap();
        let def = AssemblyDef::from_str(
            r#"{"assembly": "top", "blocks": {"web": "builtin:echo", "svc": "svc.json"},
                "public": "web", "imports": {"net": "the network"},
                "wiring": ["web:/services/network -> $net", "svc:/network -> $net"]}"#,
        )
        .unwrap();
        assert_eq!(
            networked_blocks(&def, dir.path())
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>(),
            ["svc/deep/leaf", "svc/web", "web"]
        );
        let grant = |publish: &str| NetworkGrant {
            publish: vec![publish.parse().unwrap()],
            allow: Vec::new(),
        };
        grant("svc/web=8080:80").check(&def, dir.path()).unwrap();
        grant("svc/deep/leaf=8080:80")
            .check(&def, dir.path())
            .unwrap();
        for bad in ["svc=8080:80", "svc/cache=8080:80", "cache=8080:80"] {
            assert!(grant(bad).check(&def, dir.path()).is_err(), "{bad}");
        }
        assert!(networked_blocks(&def, &dir.path().join("missing"))
            .unwrap_err()
            .contains("cannot read nested assembly"));
    }
}
