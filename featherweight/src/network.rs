//! The network `fw` grants: the `$net` import.
//!
//! An assembly asks for the network the way it asks for anything — it
//! declares an import and wires it into the blocks that may use it:
//!
//! ```yaml
//! imports:
//!   net: "structfs.network"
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
//!
//! A later instance of the assembly — a fork a management store restores
//! in the same run, or the definition spawned again — is served too
//! (Isotope spec 16, *Restoring*, *Networked forks and published ports*):
//! its keys carry a `#n` count (`app/web#2`), so the block is looked up by
//! its path without it. The instance is the runtime's identity for the
//! whole tree ([`featherweight_runtime::ImportInstance`]), numbered by the
//! grant in the order it first sees each (the first `None`, then 2, 3, …,
//! never reused, forgotten with the instance's last view): its endpoints
//! are scoped to that ordinal (`app#2`: its blocks reach each other by
//! name, never another instance's, whatever their keys' counts). The
//! ordinal is internal: each view is named for the
//! [`observer`](NetworkGrant::observer) by its block's key from the top
//! assembly (`web#2`, `svc/web#3`), the name its `blocks/<b>`, its
//! transcript and `--at` use. Published ports are the first
//! instance's: a later one publishes nothing, so a fork's listener stays
//! on its switch scope and never contends for the original's host port —
//! even once the original has ended, and for a definition spawned again
//! on purpose. Outbound rules still apply to it. To reach a fork from the
//! host, restore it in its own process (`fw restore DIR ID -p …`), where
//! it is the first instance.
//!
//! A block may declare what it needs ([`BlockNeeds`]: `expose`, `connect`,
//! `links` under `blocks.<name>.network`); the declaration narrows the
//! command line's grant, never widens it, and the block reads the result
//! at `services/network/policy`. The host reads what every block does
//! with the network through [`NetworkGrant::observer`].

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::Arc;

use featherweight_runtime::{
    instanced_host_store, instanced_host_store_in, resumable_host_store, AssemblyDef, HostStore,
    ImportInstance, Replayed, SeekResume,
};
use structfs_core_store::{
    DetachedFuture, DetachedReader, DetachedWriter, Error, Path, Record, Value,
};
use structfs_net::{
    is_local_host, BufferBudget, Edge, EdgeConfig, Endpoint, Limits, LookupPool, MemoryNetwork,
    Observer, Policy, PolicyConfig, Release, Resume, Switch, Union,
};

/// The import name `fw` provides the network as.
pub const IMPORT: &str = "net";

/// Host name lookups a run makes at once, across every block.
pub const LOOKUPS: usize = 32;

/// What one block may hold of a run's [`LOOKUPS`] when `blocks` blocks are
/// networked: an equal share (at least 1). Besides, every live block has
/// one slot reserved, so the others' lookups never starve it.
pub fn lookup_share(blocks: usize) -> usize {
    (LOOKUPS / blocks.max(1)).max(1)
}

/// The bounds on each block's network view, on its switch endpoint, its
/// edge and its policy: 64 listeners of backlog at most 32, 512 outbound
/// and 512 accepted connections (32 connecting at once), 64 sockets,
/// 64 KiB per connection direction, 256 datagrams and 1 MiB queued per
/// socket, 32 pending lookups, 16 closes draining and 4 lingering at once,
/// and 64 MiB of buffers in all, one budget across the view's layers (a
/// connection's worst case is 128 KiB of stream buffers plus the kernel
/// buffers it asks for, 128 KiB by default; a listener's backlog 4 MiB; a
/// socket's queue 1 MiB).
pub fn block_limits() -> Limits {
    Limits::default()
        .with_backlog(32)
        .with_conns(512)
        .with_accepted(512)
        .with_connecting(32)
        .with_lookups(32)
        .with_draining(16)
        .with_lingering(4)
        .with_buffer_bytes(64 << 20)
}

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
            // ADDR is an address literal (`localhost` is 127.0.0.1), held
            // canonically so overlaps compare addresses.
            let addr = if endpoint.host.eq_ignore_ascii_case("localhost") {
                IpAddr::from([127, 0, 0, 1])
            } else {
                endpoint.host.parse::<IpAddr>().map_err(|_| {
                    format!(
                        "'{text}': ADDR '{}' is not an IP address literal (or localhost)",
                        endpoint.host
                    )
                })?
            };
            Endpoint::new(addr.to_string(), endpoint.port).to_string()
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
        // A guest's loopback is its own: the host's is never granted (nor
        // a network of it, which would admit nothing).
        let host = pattern.rsplit_once(':').map(|(host, _)| host).unwrap_or("");
        let host = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(host);
        let local = match host.split_once('/') {
            // A network lying wholly in loopback or unspecified space.
            Some((net, prefix)) => match (net.parse::<IpAddr>(), prefix.parse::<u8>()) {
                (Ok(ip), Ok(prefix)) => wholly_local(ip, prefix),
                _ => false,
            },
            None => host != "*" && is_local_host(host),
        };
        if local {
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

/// Whether every address of the network `ip/prefix` is the host's
/// loopback or unspecified address, as `AddressClass` classes them: an
/// IPv6 network inside a range embedding IPv4 (mapped `::ffff:0:0/96`,
/// compatible `::/96`, NAT64 `64:ff9b::/96` and `64:ff9b:1::/48`, 6to4
/// `2002::/16`) is judged by the IPv4 network it embeds.
fn wholly_local(ip: IpAddr, prefix: u8) -> bool {
    let v4_local = |v4: std::net::Ipv4Addr, prefix: u8| {
        (v4.octets()[0] == 127 && prefix >= 8) || (v4.is_unspecified() && prefix >= 32)
    };
    let v6 = match ip {
        IpAddr::V4(v4) => return v4_local(v4, prefix),
        IpAddr::V6(v6) => v6,
    };
    if (v6.is_loopback() || v6.is_unspecified()) && prefix >= 128 {
        return true;
    }
    let bits = u128::from(v6);
    // (range, its prefix, where the embedded IPv4 address starts).
    const EMBEDDING: [(u128, u8, u8); 5] = [
        (0xffff_0000_0000, 96, 96),
        (0, 96, 96),
        (0x0064_ff9b_u128 << 96, 96, 96),
        ((0x0064_ff9b_0001_u128) << 80, 48, 96),
        (0x2002_u128 << 112, 16, 16),
    ];
    EMBEDDING.iter().any(|&(range, range_prefix, at)| {
        let mask = u128::MAX << (128 - u32::from(range_prefix));
        if prefix < range_prefix || bits & mask != range {
            return false;
        }
        let v4 = std::net::Ipv4Addr::from((bits >> (96 - u32::from(at))) as u32);
        v4_local(v4, prefix.saturating_sub(at).min(32))
    })
}

/// What a block declares it needs of the network, in its assembly
/// definition (`blocks.<name>.network`) — least privilege, in the guest's
/// own terms:
///
/// ```yaml
/// blocks:
///   web:
///     artifact: web.wasm
///     network:
///       expose: [80]                 # guest TCP ports it serves
///       connect: ["api.example:443"] # destinations beyond the assembly
///       links: {database: db}        # names for peers of its assembly
/// ```
///
/// A declaration never grants: the host keeps its authority. A `-p` may
/// publish only an exposed port (when the block declares `expose`); a
/// connect leaves the host only when both `--allow-connect` and the
/// block's `connect` (when declared) admit it; a link names a peer block of
/// the same assembly, wired to the same network, and needs no grant — it
/// never leaves the switch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockNeeds {
    /// `expose`: the guest TCP ports the block serves.
    pub expose: Option<Vec<u16>>,
    /// `connect`: `host:port` patterns (either part `*`) the block reaches.
    pub connect: Option<Vec<String>>,
    /// `links`: name → a peer block of the same assembly.
    pub links: BTreeMap<String, String>,
}

impl BlockNeeds {
    /// Parse a block's `network` declaration (`at` names it in errors:
    /// `blocks.web.network`).
    pub fn from_value(value: &Value, at: &str) -> Result<Self, String> {
        let Value::Map(fields) = value else {
            return Err(format!("{at} must be a map"));
        };
        let mut needs = Self::default();
        for (field, value) in fields {
            let list = |what: &str| match value {
                Value::Array(items) => Ok(items),
                _ => Err(format!("{at}.{field} must be an array of {what}")),
            };
            match field.as_str() {
                "expose" => {
                    let mut ports = Vec::new();
                    for item in list("ports")? {
                        let port = match item {
                            Value::Integer(n) => u16::try_from(*n).ok(),
                            Value::Unsigned(n) => u16::try_from(*n).ok(),
                            _ => None,
                        }
                        .filter(|port| *port != 0)
                        .ok_or_else(|| {
                            format!("{at}.expose: {item:?} is not a port in 1..=65535")
                        })?;
                        ports.push(port);
                    }
                    needs.expose = Some(ports);
                }
                "connect" => {
                    let mut patterns = Vec::new();
                    for item in list("host:port patterns")? {
                        let Value::String(pattern) = item else {
                            return Err(format!("{at}.connect: {item:?} is not a string"));
                        };
                        // The policy is the one parser of patterns.
                        Policy::new(MemoryNetwork::new())
                            .allow(pattern)
                            .map_err(|_| {
                                format!(
                                    "{at}.connect: '{pattern}' is not HOST:PORT (either part may be *)"
                                )
                            })?;
                        patterns.push(pattern.clone());
                    }
                    needs.connect = Some(patterns);
                }
                "links" => {
                    let Value::Map(links) = value else {
                        return Err(format!("{at}.links must be a map of name -> block"));
                    };
                    for (name, peer) in links {
                        let Value::String(peer) = peer else {
                            return Err(format!("{at}.links.{name} must name a block"));
                        };
                        needs.links.insert(name.clone(), peer.clone());
                    }
                }
                other if other.starts_with("x-") => {}
                other => {
                    return Err(format!(
                        "{at}.{other}: unknown field (expose, connect, links; extensions start with x-)"
                    ))
                }
            }
        }
        Ok(needs)
    }
}

/// What `fw` grants an assembly's blocks: publications and an outbound
/// allowlist over one switch and the host edge — and the host's
/// [`Observer`] of what they do with it.
#[derive(Clone, Debug, Default)]
pub struct NetworkGrant {
    /// `--publish` rules.
    pub publish: Vec<Publication>,
    /// `--allow-connect` rules.
    pub allow: Vec<ConnectRule>,
    observer: Observer,
}

impl NetworkGrant {
    /// The grant of these `--publish` and `--allow-connect` rules.
    pub fn new(publish: Vec<Publication>, allow: Vec<ConnectRule>) -> Self {
        Self {
            publish,
            allow,
            observer: Observer::new(),
        }
    }

    /// The host's read-only view of every block's network: one endpoint
    /// per block view the grant's imports made, named by the block's path
    /// from the top assembly (`web`, `svc/web`), with its listeners,
    /// connections and sockets under the block's ids, both the block's
    /// addresses and the host's, interest, and byte counters
    /// ([`structfs_net::Observer`]). Never part of a block's namespace.
    /// Clones of the grant share it.
    pub fn observer(&self) -> Observer {
        self.observer.clone()
    }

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
            networked(def, base_dir)?
        } else {
            BTreeMap::new()
        };
        let blocks = self
            .publish
            .iter()
            .map(|p| p.block.as_deref().unwrap_or(def.public.as_str()))
            .chain(self.allow.iter().filter_map(|a| a.block.as_deref()));
        for block in blocks {
            if !networked.contains_key(block) {
                let known: Vec<&str> = networked.keys().map(String::as_str).collect();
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
            // The block says what it serves; the host maps only that.
            if let Some(exposed) = networked.get(block).and_then(|n| n.needs.expose.as_ref()) {
                if !exposed.contains(&publication.guest) {
                    let ports: Vec<String> = exposed.iter().map(u16::to_string).collect();
                    return Err(format!(
                        "block '{block}' does not expose guest port {} (its network.expose \
                         is [{}]), so it cannot be published",
                        publication.guest,
                        ports.join(", ")
                    ));
                }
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

    /// The block `path`'s policy: the grant's rules for it, narrowed by
    /// what it declares, seeing itself as `block`, and refusing the names
    /// the switch owns for it (so they never reach the host's resolver).
    pub fn policy_config(
        &self,
        def: &AssemblyDef,
        path: &str,
        block: &str,
        networked: &NetworkedBlock,
    ) -> PolicyConfig {
        let needs = &networked.needs;
        let mut config = PolicyConfig::new().guest_addr(block);
        for publication in &self.publish {
            if publication.block.as_deref().unwrap_or(def.public.as_str()) == path {
                config = config.publish(publication.guest, publication.host.clone());
            }
        }
        for rule in &self.allow {
            if rule.block.as_deref().is_none_or(|only| only == path) {
                config = config.allow(rule.pattern.clone());
            }
        }
        config.connect = needs.connect.clone();
        config.expose = needs.expose.clone();
        // The block's own name is the switch's too, however spelled.
        let mut reserved = networked.owned_names();
        reserved.insert(block.to_string());
        config.reserved = reserved.into_iter().collect();
        config
    }

    /// The literal addresses the block's `--allow-connect` rules name: the
    /// host's own interface addresses among them stay reachable at the
    /// edge (a rule naming the very address grants it).
    fn literal_rules(&self, path: &str) -> Vec<IpAddr> {
        self.allow
            .iter()
            .filter(|rule| rule.block.as_deref().is_none_or(|only| only == path))
            .filter_map(|rule| {
                let host = rule.pattern.rsplit_once(':')?.0;
                let host = host
                    .strip_prefix('[')
                    .and_then(|h| h.strip_suffix(']'))
                    .unwrap_or(host);
                structfs_net::parse_ip(host)
            })
            .collect()
    }

    /// The `$net` import for the top assembly `def` (whose public block
    /// unqualified `--publish` rules apply to; nested definitions are read
    /// from `base_dir`): one switch for the run, and for each block a
    /// [`Policy`]-wrapped [`Edge`] running its sockets on `runtime` — the
    /// grant's rules narrowed by the block's declared [`BlockNeeds`], its
    /// declared links set on its switch endpoint. Every view is registered
    /// with the grant's [`observer`](Self::observer). Later instances of
    /// `def` (forks restored through a management store) get views of
    /// their own, scoped to their instance and publishing nothing — even
    /// once the first instance has ended and freed its ports, and for a
    /// definition spawned again on purpose, which publishes nothing rather
    /// than being refused; `--allow-connect` rules still apply to them, so
    /// a running fork's outbound connections are effects of its own (the
    /// module docs).
    ///
    /// # Errors
    ///
    /// What [`check`](Self::check) refuses.
    pub fn import(
        &self,
        runtime: tokio::runtime::Handle,
        def: &AssemblyDef,
        base_dir: &std::path::Path,
    ) -> Result<HostStore, String> {
        self.check(def, base_dir)?;
        let needs = if def.imports.contains_key(IMPORT) {
            networked(def, base_dir)?
        } else {
            BTreeMap::new()
        };
        let switch = Switch::with_limits(block_limits());
        // One lookup pool for every block of the run, fair between them:
        // each block's share sized to how many there are.
        let edge_config = EdgeConfig::default()
            .without_host_loopback()
            .with_limits(block_limits())
            .with_lookup_pool(LookupPool::new(LOOKUPS, lookup_share(needs.len())));
        let grant = self.clone();
        let def = def.clone();
        let top = format!("{}/", def.name);
        let ordinals = Ordinals::default();
        Ok(instanced_host_store_in(move |made: &ImportInstance<'_>| {
            let block = made.block;
            // A later instance of the assembly (a fork restored through a
            // management store, or the definition spawned again) has keys
            // ending in a `#n` count: the block is the same block.
            let (base, _) = instance_count(made.key);
            // Its instance is the runtime's identity for the whole tree,
            // one ordinal for every block of it (a key's own count is
            // per block, and two instantiations at once can interleave):
            // held by the view, so the instance's entry goes with its last.
            let held = ordinals.hold(made.instance);
            let instance = held.ordinal;
            // The block's path from the top assembly names it in rules;
            // its scope (its assembly instance, by ordinal) bounds whom it
            // reaches by name. Its view is named by its key from the top
            // assembly, `#n` included: the name its `blocks/<b>`, its
            // transcript and `--at` use.
            let path = base.strip_prefix(&top).unwrap_or(base);
            let view = made.key.strip_prefix(&top).unwrap_or(made.key).to_string();
            let parent = base.rsplit_once('/').map(|(scope, _)| scope).unwrap_or("");
            let scope = match instance {
                None => parent.to_string(),
                Some(n) => format!("{parent}#{n}"),
            };
            // Fail closed: a block the grant was not checked for gets no
            // network, never the grant undeclared.
            let declared = needs.get(path).cloned().ok_or_else(|| {
                Error::permission_denied(format!(
                    "block '{path}' was not among the blocks the network grant was \
                     checked for"
                ))
            })?;
            // One buffer budget across the block's layers: its switch
            // endpoint, its edge and its policy's own queues.
            let budget = BufferBudget::new(block_limits().buffer_bytes);
            let endpoint = switch.budgeted_endpoint(&scope, block, budget.clone())?;
            // Links never leave the switch: the assembly's own business;
            // nor do the assembly's names, while their blocks are down.
            for (name, peer) in &declared.needs.links {
                endpoint.link(name, peer)?;
            }
            endpoint.reserve(declared.peers.iter().map(String::as_str))?;
            // The host's loopback (and its own addresses, but those a
            // rule names) is never the guest's; every `local` reads with
            // the guest's own (switch) address.
            // Its lookups are accounted by its view's name, so a restarted
            // block shares the account its last view left running.
            let config = grant
                .literal_rules(path)
                .into_iter()
                .fold(edge_config.clone(), EdgeConfig::admit_host_addr)
                .with_lookup_key(&view)
                .with_buffer_budget(budget.clone());
            let host = Edge::with_config(runtime.clone(), config);
            // Outbound host connections show local ports from the
            // endpoint's own counter: one port space for the block.
            let mut config = grant.policy_config(&def, path, block, &declared);
            // Published ports are the first instance's: a later one (a
            // fork beside the original) listens on its switch scope alone,
            // never contending for the host ports the original holds.
            if instance.is_some() {
                config.publish.clear();
                config.publish_udp.clear();
            }
            let edge = Policy::from_config(host, &config)?
                .limits(block_limits())
                .buffer_budget(budget)
                .ephemeral_ports(endpoint.ephemeral_ports());
            let resume = Resume::new(Union::new(endpoint, edge));
            grant.observer.register(&view, &resume);
            let view = resume;
            // Every provider serves the profile's meta lens: its
            // descriptors decide watches and transcript classes.
            let mut resume = NetResume::live(view.clone());
            resume.held = Some(held);
            Ok(resumable_host_store(view, Arc::new(resume)).with_meta_lens())
        }))
    }
}

/// The assembly instances a grant serves, by runtime identity: the first
/// is the run's own (ordinal `None`), later ones numbered from 2 in the
/// order they are first seen, never reused. An instance's entry lives as
/// long as a view of it does ([`OrdinalHold`]).
#[derive(Clone, Default)]
struct Ordinals(Arc<std::sync::Mutex<OrdinalTable>>);

#[derive(Default)]
struct OrdinalTable {
    /// Instances numbered so far (the first had none).
    minted: u64,
    /// Live instances: their ordinal and how many views hold it.
    live: BTreeMap<u64, (Option<u64>, usize)>,
}

impl Ordinals {
    /// `instance`'s ordinal, held for one view.
    fn hold(&self, instance: u64) -> OrdinalHold {
        let mut table = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let next = match table.minted {
            0 => None,
            n => Some(n + 1),
        };
        let entry = table.live.entry(instance).or_insert((next, 0));
        entry.1 += 1;
        let (ordinal, first) = (entry.0, entry.1 == 1);
        if first {
            table.minted += 1;
        }
        OrdinalHold {
            ordinals: self.clone(),
            instance,
            ordinal,
        }
    }
}

/// One view's hold on its instance's ordinal: the last released forgets
/// the instance.
struct OrdinalHold {
    ordinals: Ordinals,
    instance: u64,
    ordinal: Option<u64>,
}

impl Drop for OrdinalHold {
    fn drop(&mut self) {
        let mut table = self.ordinals.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = table.live.get_mut(&self.instance) {
            entry.1 = entry.1.saturating_sub(1);
            if entry.1 == 0 {
                table.live.remove(&self.instance);
            }
        }
    }
}

/// A transcript key without its `#n` instance count, and the count: `a/b#2`
/// is `("a/b", Some(2))`, `a/b` is `("a/b", None)`. The runtime counts
/// instantiations of a block per key (`…/kv`, then `…/kv#2`); a key whose
/// `#` is not followed by digits alone has no count.
fn instance_count(key: &str) -> (&str, Option<u64>) {
    match key.rsplit_once('#') {
        Some((base, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => {
            match n.parse() {
                Ok(n) => (base, Some(n)),
                Err(_) => (key, None),
            }
        }
        _ => (key, None),
    }
}

/// Whether two published host addresses claim the same socket: the same
/// port on the same address, or on a wildcard address and any other.
fn overlaps(a: &str, b: &str) -> bool {
    let (Ok(a), Ok(b)) = (Endpoint::parse(a), Endpoint::parse(b)) else {
        return a == b;
    };
    // Addresses as parsed (mapped IPv4 as IPv4): `localhost` was made
    // `127.0.0.1` when the rule was read.
    let addr = |host: &str| {
        if host.eq_ignore_ascii_case("localhost") {
            return Some(IpAddr::from([127, 0, 0, 1]));
        }
        host.parse::<IpAddr>().ok().map(|ip| ip.to_canonical())
    };
    let (Some(x), Some(y)) = (addr(&a.host), addr(&b.host)) else {
        return a == b;
    };
    a.port == b.port && (x == y || x.is_unspecified() || y.is_unspecified())
}

/// The blocks of `def` that receive a `$net` instance, by path from it
/// (`web`, `svc/web`): wired to `$net`, or — for a nested assembly wired
/// to it — whatever of the nested assembly is wired to the import that
/// binding feeds. Nested definitions are read from `base_dir`.
pub fn networked_blocks(
    def: &AssemblyDef,
    base_dir: &std::path::Path,
) -> Result<BTreeSet<String>, String> {
    networked(def, base_dir).map(|found| found.into_keys().collect())
}

/// [`networked_blocks`], each with what it declares ([`BlockNeeds`]),
/// checked: a link names a peer of the block's own assembly that receives
/// the same network, under a name no block of that assembly has.
pub fn networked(
    def: &AssemblyDef,
    base_dir: &std::path::Path,
) -> Result<BTreeMap<String, NetworkedBlock>, String> {
    fn walk(
        def: &AssemblyDef,
        import: &str,
        prefix: &str,
        base_dir: &std::path::Path,
        depth: usize,
        found: &mut BTreeMap<String, NetworkedBlock>,
    ) -> Result<(), String> {
        if depth > 32 {
            return Err(format!("assemblies nest too deeply at '{prefix}'"));
        }
        // Every block name of a networked assembly is a name on its switch
        // (and reserved at the edge): it must be one the switch can hold.
        for name in def.blocks.keys() {
            structfs_net::check_endpoint_name(name).map_err(|e| {
                format!(
                    "assembly '{}': block '{name}' cannot be named so on a network: {e}",
                    def.name
                )
            })?;
        }
        // The hosts of this assembly on this network: blocks (not nested
        // assemblies) wired to the import.
        let hosts: BTreeSet<&str> = def
            .wiring
            .iter()
            .filter(|wire| matches!(&wire.target, featherweight_runtime::WireTarget::Import(name) if name == import))
            .filter(|wire| def.blocks.get(&wire.block).is_some_and(|b| !is_assembly(&b.artifact)))
            .map(|wire| wire.block.as_str())
            .collect();
        for wire in &def.wiring {
            let featherweight_runtime::WireTarget::Import(name) = &wire.target else {
                continue;
            };
            let Some(block) = def.blocks.get(&wire.block).filter(|_| name == import) else {
                continue;
            };
            let path = format!("{prefix}{}", wire.block);
            let artifact = block.artifact.as_str();
            if is_assembly(artifact) {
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
                let at = format!("blocks.{}.network", wire.block);
                let needs = match &block.network {
                    Some(value) => BlockNeeds::from_value(value, &at)
                        .map_err(|e| format!("assembly '{}': {e}", def.name))?,
                    None => BlockNeeds::default(),
                };
                for (name, peer) in &needs.links {
                    // The switch's own rules for a name, checked up front.
                    structfs_net::check_endpoint_name(name)
                        .map_err(|e| format!("assembly '{}': {at}.links.{name}: {e}", def.name))?;
                    if def.blocks.contains_key(name) {
                        return Err(format!(
                            "assembly '{}': {at}.links.{name}: '{name}' is a block of the \
                             assembly already (a link is another name for a peer)",
                            def.name
                        ));
                    }
                    if peer == &wire.block || !hosts.contains(peer.as_str()) {
                        let known: Vec<&str> = hosts
                            .iter()
                            .copied()
                            .filter(|host| *host != wire.block)
                            .collect();
                        return Err(format!(
                            "assembly '{}': {at}.links.{name}: '{peer}' is not a peer on the \
                             block's network (peers: {})",
                            def.name,
                            if known.is_empty() {
                                "none".to_string()
                            } else {
                                known.join(", ")
                            }
                        ));
                    }
                }
                // Every name of the block's assembly is the switch's, live
                // or not: never one for the host's resolver.
                let peers = def
                    .blocks
                    .keys()
                    .filter(|name| *name != &wire.block)
                    .filter(|name| structfs_net::check_endpoint_name(name).is_ok())
                    .cloned()
                    .collect();
                found.insert(path, NetworkedBlock { needs, peers });
            }
        }
        Ok(())
    }
    let mut found = BTreeMap::new();
    walk(def, IMPORT, "", base_dir, 0, &mut found)?;
    Ok(found)
}

/// A block that receives the network: what it declares, and the names of
/// its assembly's other blocks (which stay the switch's, live or not).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NetworkedBlock {
    /// The block's declaration.
    pub needs: BlockNeeds,
    /// The other blocks of its assembly, by local name.
    pub peers: BTreeSet<String>,
}

impl NetworkedBlock {
    /// The names the switch owns for the block: its peers and its links.
    pub fn owned_names(&self) -> BTreeSet<String> {
        let mut names = self.peers.clone();
        names.extend(self.needs.links.keys().cloned());
        names
    }
}

/// Whether an artifact is a nested assembly definition.
fn is_assembly(artifact: &str) -> bool {
    [".json", ".yaml", ".yml"]
        .iter()
        .any(|suffix| artifact.ends_with(suffix))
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
///
/// It is also `$net` for a host that only inspects checkpoints (Isotope
/// spec 16, *Restoring*): a checkpoint holding a block's network state
/// restores beside it held. The state is taken into a [`Resume`] handle
/// table that no live network backs: a restore's `replay` to an `until`
/// shows it the handles the replayed stretch opens, accepts and closes, as
/// a live view's is shown them, so a checkpoint of the fork holds the
/// handles its guest believes in. The fork can be observed, stepped and
/// checkpointed, but it never goes live, since no live network could take
/// the state back: `paused false` is `Conflict` naming the mount, other
/// releases leave it held, and restoring it `running` is that `Conflict`.
/// A step's network operations are `PermissionDenied`, as every operation
/// on this mount is.
pub fn unmounted() -> HostStore {
    instanced_host_store(|_: &str, _: &str| {
        let resume = NetResume::inspecting(Resume::new(Unmounted));
        Ok(resumable_host_store(Unmounted, Arc::new(resume)).with_meta_lens())
    })
}

#[derive(Clone)]
struct Unmounted;

fn not_mounted() -> Error {
    Error::permission_denied(
        "the network is not mounted (a replay, or a host that only inspects checkpoints)",
    )
}

/// Nothing to close: it holds nothing.
impl Release for Unmounted {
    fn release(&self) {}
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
struct NetResume<N> {
    view: Resume<N>,
    /// `false` for [`unmounted`]'s table: it holds the handles a
    /// checkpoint and a replay give it, and never goes live.
    live: bool,
    /// Whether [`unmounted`]'s table was given anything, which only then
    /// is a checkpoint's to hold (a whole-run replay gives it nothing).
    given: std::sync::atomic::AtomicBool,
    /// A grant's view holds its instance's ordinal while it lives.
    held: Option<OrdinalHold>,
}

impl<N> NetResume<N> {
    fn live(view: Resume<N>) -> Self {
        Self {
            view,
            live: true,
            given: std::sync::atomic::AtomicBool::new(true),
            held: None,
        }
    }

    fn inspecting(view: Resume<N>) -> Self {
        Self {
            view,
            live: false,
            given: std::sync::atomic::AtomicBool::new(false),
            held: None,
        }
    }

    fn give(&self) {
        self.given.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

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
        self.view.release();
    }

    fn replayed(&self, operation: Replayed<'_>) {
        self.give();
        match operation {
            Replayed::Read { path, answer } => {
                let found = answer.as_ref().ok().and_then(|found| found.as_ref());
                self.view
                    .observe_read(path, found.and_then(value_of).as_ref());
            }
            Replayed::Write { path, data, answer } => {
                if let Some(request) = value_of(data) {
                    self.view
                        .observe_write(path, &request, answer.as_ref().ok());
                }
            }
            _ => {}
        }
    }

    fn resume(&self) -> DetachedFuture<()> {
        if !self.live {
            return Box::pin(async { Err(not_mounted()) });
        }
        let resume = self.view.resume();
        Box::pin(async move {
            resume.await;
            Ok(())
        })
    }

    /// Whether the view is a live network's ([`unmounted`]'s is not).
    fn goes_live(&self) -> bool {
        self.live
    }

    /// A checkpoint holds the handles the block's view holds (Isotope spec
    /// 16, `providers`); [`unmounted`]'s, only once it was given any.
    fn export(&self) -> DetachedFuture<Option<Value>> {
        if !self.given.load(std::sync::atomic::Ordering::SeqCst) {
            return Box::pin(async { Ok(None) });
        }
        let export = self.view.export();
        Box::pin(async move {
            let state = export.await?;
            Ok(Some(Value::Map(std::collections::BTreeMap::from([
                ("profile".to_string(), Value::from("structfs.network")),
                ("state".to_string(), state),
            ]))))
        })
    }

    /// A restored block's view takes its handles back; they reconcile when
    /// it goes live.
    fn import(&self, state: &Value) -> Result<(), structfs_core_store::Error> {
        let shape = || {
            structfs_core_store::Error::invalid_argument(
                "a network provider's checkpoint state is {profile: \"structfs.network\", state}",
            )
        };
        let Value::Map(map) = state else {
            return Err(shape());
        };
        if map.len() != 2 || map.get("profile") != Some(&Value::from("structfs.network")) {
            return Err(shape());
        }
        self.view.import(map.get("state").ok_or_else(shape)?)?;
        self.give();
        Ok(())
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

    /// Archive S9: a network view's checkpoint state is taken back only as
    /// the profile it is, `{profile: "structfs.network", state}`.
    #[tokio::test]
    async fn a_network_state_is_imported_only_as_its_profile() {
        let view = NetResume::live(Resume::new(structfs_net::MemoryNetwork::new()));
        let exported = view.export().await.unwrap().unwrap();
        let other = |profile: &str| {
            let mut state = exported.clone();
            if let Value::Map(map) = &mut state {
                map.insert("profile".into(), Value::from(profile));
            }
            state
        };
        for refused in [other("something.else"), Value::Null, {
            let mut state = exported.clone();
            if let Value::Map(map) = &mut state {
                map.insert("more".into(), Value::Null);
            }
            state
        }] {
            let fresh = NetResume::live(Resume::new(structfs_net::MemoryNetwork::new()));
            assert!(fresh.import(&refused).is_err(), "{refused:?}");
        }
        let fresh = NetResume::live(Resume::new(structfs_net::MemoryNetwork::new()));
        fresh.import(&other("structfs.network")).unwrap();
    }

    /// An instance keeps one ordinal while any view of it lives, and is
    /// forgotten with its last; ordinals are never reused.
    #[test]
    fn ordinals_live_with_their_views() {
        let ordinals = Ordinals::default();
        let first = ordinals.hold(10);
        assert_eq!(first.ordinal, None);
        let (a, b) = (ordinals.hold(20), ordinals.hold(20));
        assert_eq!((a.ordinal, b.ordinal), (Some(2), Some(2)));
        drop(a);
        assert_eq!(ordinals.hold(20).ordinal, Some(2));
        drop(b);
        assert!(!ordinals.0.lock().unwrap().live.contains_key(&20));
        assert_eq!(ordinals.hold(30).ordinal, Some(3));
        assert_eq!(ordinals.hold(10).ordinal, None);
    }

    /// A later instance's key ends in its `#n` count; nothing else does.
    #[test]
    fn instance_counts_split_from_keys() {
        assert_eq!(instance_count("a/b"), ("a/b", None));
        assert_eq!(instance_count("a/b#2"), ("a/b", Some(2)));
        assert_eq!(instance_count("a/svc/web#12"), ("a/svc/web", Some(12)));
        for plain in ["a/b#", "a/b#x", "a/b#2x", "a/b#99999999999999999999999"] {
            assert_eq!(instance_count(plain), (plain, None), "{plain}");
        }
    }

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
            // ADDR is an address literal, never a name.
            "web.example:8080:80",
            "db:8080:80",
            "127.1:8080:80",
        ] {
            assert!(bad.parse::<Publication>().is_err(), "{bad}");
        }
        // `localhost` is the loopback literal.
        assert_eq!(
            "LocalHost:8080:80".parse::<Publication>().unwrap().host,
            "127.0.0.1:8080"
        );
        assert_eq!(
            "[0:0::1]:8080:80".parse::<Publication>().unwrap().host,
            "[::1]:8080"
        );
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
            "127.0.0.0/8:*",
            "127.1.0.0/16:80",
            "[::1/128]:80",
            // IPv6 networks embedding IPv4 loopback: mapped, compatible,
            // NAT64 (well-known and local-use) and 6to4.
            "[::ffff:127.0.0.0/104]:*",
            "[::ffff:127.0.0.1/128]:80",
            "[::127.0.0.0/104]:*",
            "[64:ff9b::7f00:0/104]:*",
            "[64:ff9b:1::7f00:0/104]:*",
            "[2002:7f00::/24]:*",
        ] {
            let message = local.parse::<ConnectRule>().unwrap_err();
            assert!(message.contains("never reachable"), "{local}: {message}");
        }
        // Networks, label wildcards and addresses of every class are rules.
        for rule in [
            "10.0.0.0/8:5432",
            "[fd00::/8]:*",
            "0.0.0.0/0:443",
            "*.example.com:443",
            "169.254.169.254:80",
            // Embedding ranges wider than the loopback they contain.
            "[::ffff:0:0/96]:443",
            "[::ffff:126.0.0.0/103]:443",
            "[64:ff9b:1::/48]:443",
            "[2002::/16]:443",
            "[::/96]:443",
        ] {
            assert!(rule.parse::<ConnectRule>().is_ok(), "{rule}");
        }
        for bad in ["*.1.2.3.4:443", "10.0.0.1/8:1", "a*.example.com:1"] {
            assert!(bad.parse::<ConnectRule>().is_err(), "{bad}");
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
        // Each block's lookup share is sized to how many are networked.
        assert_eq!(
            [0, 1, 4, 5, 100].map(lookup_share),
            [LOOKUPS, LOOKUPS, 8, 6, 1]
        );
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
        let grant = |publish: &[&str], allow: &[&str]| {
            NetworkGrant::new(
                publish.iter().map(|p| p.parse().unwrap()).collect(),
                allow.iter().map(|a| a.parse().unwrap()).collect(),
            )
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
        // Addresses compare parsed, however spelled.
        assert!(overlaps("localhost:8080", "127.0.0.1:8080"));
        assert!(overlaps("[::ffff:127.0.0.1]:8080", "127.0.0.1:8080"));
        assert!(overlaps("[0:0::1]:1", "[::1]:1"));
        let message = grant(&["localhost:8080:80", "db=127.0.0.1:8080:81"], &[])
            .check(&def, here)
            .unwrap_err();
        assert!(message.contains("the same host port"), "{message}");
    }

    /// Declarations parse strictly; links name peers of the block's own
    /// assembly on its network; a publication must be exposed; and a
    /// block's policy is the grant narrowed by its declaration.
    #[test]
    fn declared_needs_are_checked_and_narrow_the_policy() {
        // A declaration as an assembly carries it.
        let parse = |json: &str| {
            let value = AssemblyDef::from_str(&format!(
                r#"{{"assembly": "p", "blocks": {{"a": {{"artifact": "builtin:echo",
                    "network": {json}}}}}, "public": "a"}}"#
            ))
            .map(|def| def.blocks["a"].network.clone().unwrap())
            .unwrap_or(Value::Array(Vec::new()));
            BlockNeeds::from_value(&value, "blocks.a.network")
        };
        assert_eq!(
            parse(
                r#"{"expose": [80, 443], "connect": ["*:53"], "links": {"db": "pg"}, "x-note": 1}"#
            )
            .unwrap(),
            BlockNeeds {
                expose: Some(vec![80, 443]),
                connect: Some(vec!["*:53".into()]),
                links: BTreeMap::from([("db".into(), "pg".into())]),
            }
        );
        for (bad, error) in [
            (r#"[]"#, "must be a map"),
            (
                r#"{"exposes": []}"#,
                "blocks.a.network.exposes: unknown field",
            ),
            (r#"{"expose": 80}"#, "must be an array"),
            (r#"{"expose": [70000]}"#, "not a port"),
            (r#"{"connect": [1]}"#, "not a string"),
            (r#"{"connect": ["nope"]}"#, "'nope' is not HOST:PORT"),
            (r#"{"links": []}"#, "must be a map"),
            (r#"{"links": {"db": 1}}"#, "must name a block"),
        ] {
            let message = parse(bad).unwrap_err();
            assert!(message.contains(error), "{bad}: {message}");
        }

        let assembly = |network: &str| {
            AssemblyDef::from_str(&format!(
                r#"{{"assembly": "a", "blocks": {{"web": {{"artifact": "builtin:echo",
                    "network": {network}}}, "db": "builtin:kv", "off": "builtin:echo"}},
                    "public": "web", "imports": {{"net": "n"}},
                    "wiring": ["web:/services/network -> $net", "db:/services/network -> $net"]}}"#
            ))
            .unwrap()
        };
        let here = std::path::Path::new(".");
        let needs = networked(&assembly(r#"{"links": {"database": "db"}}"#), here).unwrap();
        assert_eq!(needs["web"].needs.links["database"], "db");
        assert_eq!(needs["db"].needs, BlockNeeds::default());
        for (network, error) in [
            (r#"{"links": {"database": "off"}}"#, "'off' is not a peer"),
            (r#"{"links": {"database": "web"}}"#, "'web' is not a peer"),
            // The switch's own name rules, at check time.
            (r#"{"links": {"localhost": "db"}}"#, "links.localhost"),
            (r#"{"links": {"a:b": "db"}}"#, "links.a:b"),
            (r#"{"links": {"a b": "db"}}"#, "links.a b"),
            (r#"{"links": {"0.0.0.0": "db"}}"#, "links.0.0.0.0"),
            (
                r#"{"links": {"db": "db"}}"#,
                "is a block of the assembly already",
            ),
        ] {
            let message = networked(&assembly(network), here).unwrap_err();
            assert!(message.contains(error), "{network}: {message}");
        }

        let def = assembly(r#"{"expose": [80], "connect": ["api.example:443"]}"#);
        let grant = NetworkGrant::new(
            vec!["8080:80".parse().unwrap(), "db=8081:81".parse().unwrap()],
            vec!["*:443".parse().unwrap()],
        );
        grant.check(&def, here).unwrap();
        let unexposed = NetworkGrant::new(vec!["8080:81".parse().unwrap()], Vec::new());
        assert!(unexposed
            .check(&def, here)
            .unwrap_err()
            .contains("does not expose guest port 81"));
        let needs = networked(&def, here).unwrap();
        let config = grant.policy_config(&def, "web", "web", &needs["web"]);
        assert_eq!(
            config,
            PolicyConfig::new()
                .guest_addr("web")
                .publish(80, "127.0.0.1:8080")
                .allow("*:443")
                .connect("api.example:443")
                .expose(80)
                .reserve("db")
                .reserve("off")
                .reserve("web")
        );
        // `db` declares nothing: the grant alone, its assembly's names —
        // its own too — refused at the edge.
        let config = grant.policy_config(&def, "db", "db", &needs["db"]);
        assert_eq!(config.connect, None);
        assert_eq!(config.publish.len(), 1);
        assert_eq!(config.reserved, ["db", "off", "web"]);
        // Literal rules' addresses stay reachable at the edge.
        let literal = NetworkGrant::new(
            Vec::new(),
            vec![
                "192.168.1.5:22".parse().unwrap(),
                "db=[fe80::1]:80".parse().unwrap(),
                "*:443".parse().unwrap(),
                "10.0.0.0/8:*".parse().unwrap(),
            ],
        );
        assert_eq!(
            literal.literal_rules("web"),
            ["192.168.1.5".parse::<IpAddr>().unwrap()]
        );
        assert_eq!(literal.literal_rules("db").len(), 2);
        // A link's name is reserved too.
        let linked = networked(&assembly(r#"{"links": {"database": "db"}}"#), here).unwrap();
        assert_eq!(
            linked["web"].owned_names().into_iter().collect::<Vec<_>>(),
            ["database", "db", "off"]
        );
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
        let grant = |publish: &str| NetworkGrant::new(vec![publish.parse().unwrap()], Vec::new());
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

    /// The network checkpoints both hosts export (featherweight-runtime's
    /// `tests/checkpoints_cross_host.rs` and the browser host's
    /// `test/record-fixture.ts`): each one's `providers` entry imports into
    /// fw's own `$net` view and exports again unchanged, so a checkpoint fw
    /// writes and one the browser writes hold one shape.
    #[tokio::test]
    async fn the_cross_host_network_checkpoints_are_fws_shape() {
        use structfs_core_store::{Codec, Format};
        let fixtures =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("runtime/tests/fixtures");
        // The fixtures live in the workspace, beside the runtime crate; a
        // packaged `featherweight` crate has none, and has nothing to check.
        if !fixtures.join("checkpoint-net-recorded.json").exists() {
            return;
        }
        for name in ["checkpoint-net-recorded.json", "checkpoint-net-js.json"] {
            let bytes = std::fs::read(fixtures.join(name)).unwrap();
            let export = structfs_serde_store::MultiCodec::standard()
                .decode(&bytes.into(), &Format::VALUE_JSON)
                .unwrap();
            // Keys that are not components (`held/c`), walked map by map.
            let state = [
                "checkpoint",
                "blocks",
                "held/c",
                "providers",
                "services/net",
            ]
            .iter()
            .try_fold(&export, |at, key| match at {
                Value::Map(map) => map.get(*key),
                _ => None,
            })
            .cloned()
            .unwrap_or_else(|| panic!("{name}: no network state"));
            let view = NetResume::live(Resume::new(structfs_net::MemoryNetwork::new()));
            view.import(&state)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(view.export().await.unwrap(), Some(state), "{name}");
        }
    }
}
