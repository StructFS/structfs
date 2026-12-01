//! [`Policy`]: authority over a network provider, in the spirit of Plan 9's
//! `cs` and of core-store's `Rooted`/`Masked` combinators.

use std::collections::{BTreeMap, VecDeque};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::task::Poll;

use structfs_core_store::{
    DetachedFuture, DetachedReader, DetachedStore, DetachedWriter, Error, NoCodec, Path,
    PathComponent, Record, Value,
};
use structfs_service::handles::Gate;

use crate::cells::Interest;
use crate::config::{PolicyConfig, Replies};
use crate::engine::{BufferBudget, Limits};
use crate::fabric::{EphemeralPorts, PortLease};
use crate::observe::{Observation, Observe, WeakObservation};
use crate::schema::{
    action_read, bytes_of, check_option, count, handle_of, is_local_host, map, merge_policy,
    parse_ip, policy_write, ready_is_empty, ready_value, resolved, template_of, unserved,
    AddressClass, BindRequest, ConnectRequest, Endpoint, Kind, Lens, ListenRequest, Ready,
    SendRequest, WILDCARD,
};
use crate::util::{any, first, poll_once, yield_now, Held, Pinned};

/// The host part of an allowlist entry.
#[derive(Clone, Debug, PartialEq, Eq)]
enum HostPattern {
    /// `*`: any name but a local one, and any globally routable address.
    Any,
    /// `*.example.com`: any name strictly beneath `example.com` (held as a
    /// [`host_key`]), never an address; what it resolves to must be
    /// globally routable.
    Beneath(String),
    /// A name, as written.
    Name(String),
    /// An address literal (any spelling a resolver accepts).
    Addr(IpAddr),
    /// A CIDR network: `10.0.0.0/8`, `[fd00::/8]`.
    Net(IpAddr, u8),
}

/// An allowlist entry: `host:port`, either part `*`; the host a name, an
/// address literal, a CIDR network, or a `*.` label wildcard.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Pattern {
    host: HostPattern,
    port: Option<u16>,
    /// Admits only globally routable addresses: the meet of a wildcard
    /// with a name, an address or a network.
    global_only: bool,
}

/// A host as compared: lowercase, without brackets or trailing dots.
fn host_key(host: &str) -> String {
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    host.trim_end_matches('.').to_ascii_lowercase()
}

/// Whether two hosts are the same: the same name, or the same address
/// however spelled (an IPv4-mapped address is its IPv4 one).
fn same_host(a: &str, b: &str) -> bool {
    host_key(a) == host_key(b)
        || matches!((parse_ip(a), parse_ip(b)), (Some(x), Some(y)) if x.to_canonical() == y.to_canonical())
}

/// Whether `ip` lies in the network `net/prefix` (mapped forms as IPv4).
fn in_net(ip: IpAddr, net: IpAddr, prefix: u8) -> bool {
    match (ip.to_canonical(), net) {
        (IpAddr::V4(ip), IpAddr::V4(net)) => {
            let mask = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
            u32::from(ip) & mask == u32::from(net) & mask
        }
        (IpAddr::V6(ip), IpAddr::V6(net)) => {
            let mask = u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0);
            u128::from(ip) & mask == u128::from(net) & mask
        }
        _ => false,
    }
}

/// Parse `addr/prefix` strictly: a standard literal, a canonical prefix in
/// range, no host bits set.
fn parse_net(text: &str) -> Option<(IpAddr, u8)> {
    let (addr, prefix) = text.split_once('/')?;
    let addr: IpAddr = addr.parse().ok()?;
    let max = if addr.is_ipv4() { 32 } else { 128 };
    let prefix = PathComponent::id_of(prefix).filter(|p| *p <= max)? as u8;
    let host_bits = match addr {
        IpAddr::V4(a) => {
            u32::from(a) & !u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0) != 0
        }
        IpAddr::V6(a) => {
            u128::from(a) & !u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0) != 0
        }
    };
    (!host_bits).then_some((addr, prefix))
}

/// The ranges of the classes a network rule may admit, and of the ones
/// beside global it never does (`(network, prefix)` as text).
const PRIVATE: [(&str, u8); 5] = [
    ("10.0.0.0", 8),
    ("172.16.0.0", 12),
    ("192.168.0.0", 16),
    ("100.64.0.0", 10),
    ("fc00::", 7),
];
const DOCUMENTATION: [(&str, u8); 7] = [
    ("192.0.2.0", 24),
    ("198.51.100.0", 24),
    ("203.0.113.0", 24),
    ("198.18.0.0", 15),
    ("2001:db8::", 32),
    ("3fff::", 20),
    ("2001:2::", 48),
];
const SPECIAL: [(&str, u8); 16] = [
    ("0.0.0.0", 8),
    ("127.0.0.0", 8),
    ("169.254.0.0", 16),
    ("224.0.0.0", 4),
    ("240.0.0.0", 4),
    ("192.0.0.0", 24),
    ("192.88.99.0", 24),
    ("::", 128),
    ("::1", 128),
    ("fe80::", 10),
    ("ff00::", 8),
    ("100::", 64),
    ("2001::", 32),
    ("::", 3),
    ("4000::", 2),
    ("8000::", 1),
];

/// Whether the network `net/prefix` holds an address of `class`
/// (global, private or documentation): it overlaps one of the class's
/// ranges; for global, it is not wholly inside a range of another class.
fn net_meets_class(net: IpAddr, prefix: u8, class: AddressClass) -> bool {
    let overlaps = |(range, len): &(&str, u8)| {
        let range: IpAddr = range.parse().expect("valid range");
        in_net(net, range, *len.min(&prefix)) || in_net(range, net, prefix)
    };
    let inside = |(range, len): &(&str, u8)| {
        let range: IpAddr = range.parse().expect("valid range");
        prefix >= *len && in_net(net, range, *len)
    };
    match class {
        AddressClass::Private => PRIVATE.iter().any(overlaps),
        AddressClass::Documentation => DOCUMENTATION.iter().any(overlaps),
        AddressClass::Global => !PRIVATE
            .iter()
            .chain(DOCUMENTATION.iter())
            .chain(SPECIAL.iter())
            .any(inside),
        _ => false,
    }
}

impl Pattern {
    fn parse(text: &str) -> Result<Self, Error> {
        let invalid = || Error::invalid_argument(format!("malformed allow pattern '{text}'"));
        let (host, port) = if let Some(bracketed) = text.strip_prefix('[') {
            bracketed.split_once("]:").ok_or_else(invalid)?
        } else {
            text.rsplit_once(':').ok_or_else(invalid)?
        };
        let host = match host {
            "*" => HostPattern::Any,
            host if host.contains('/') => {
                let (addr, prefix) = parse_net(host).ok_or_else(invalid)?;
                HostPattern::Net(addr, prefix)
            }
            host => {
                if let Some(suffix) = host.strip_prefix("*.") {
                    crate::schema::check_host(suffix).map_err(|_| invalid())?;
                    if suffix.contains('*')
                        || suffix.contains(':')
                        || parse_ip(suffix).is_some()
                        || host_key(suffix).is_empty()
                    {
                        return Err(invalid());
                    }
                    HostPattern::Beneath(host_key(suffix))
                } else {
                    crate::schema::check_host(host).map_err(|_| invalid())?;
                    if host.contains('*') {
                        return Err(invalid());
                    }
                    match parse_ip(host) {
                        Some(ip) => HostPattern::Addr(ip),
                        None if host.contains(':') => return Err(invalid()),
                        None => HostPattern::Name(host.to_string()),
                    }
                }
            }
        };
        let port = match port {
            "*" => None,
            port => Some(
                PathComponent::id_of(port)
                    .and_then(|p| u16::try_from(p).ok())
                    .ok_or_else(invalid)?,
            ),
        };
        Ok(Self {
            host,
            port,
            global_only: false,
        })
    }

    fn matches_port(&self, port: u16) -> bool {
        self.port.is_none_or(|p| p == port)
    }

    /// Whether the pattern admits `to` before any name is resolved: a
    /// name by [`matches_name`](Self::matches_name), an address literal by
    /// [`admits_ip`](Self::admits_ip).
    fn matches(&self, to: &Endpoint) -> bool {
        self.matches_port(to.port)
            && match parse_ip(&to.host) {
                Some(ip) => self.admits_ip(ip, &to.host),
                None => self.matches_name(&to.host),
            }
    }

    /// Whether the pattern admits the name `host` (not an address
    /// literal). A wildcard never matches a local host ([`is_local_host`],
    /// every spelling): only a rule naming one does.
    fn matches_name(&self, host: &str) -> bool {
        match &self.host {
            HostPattern::Any => !is_local_host(host),
            HostPattern::Beneath(suffix) => {
                let key = host_key(host);
                !is_local_host(host)
                    && parse_ip(host).is_none()
                    && key.len() > suffix.len() + 1
                    && key.ends_with(suffix.as_str())
                    && key.as_bytes()[key.len() - suffix.len() - 1] == b'.'
            }
            HostPattern::Name(name) => same_host(name, host),
            HostPattern::Addr(_) | HostPattern::Net(..) => false,
        }
    }

    /// Whether the pattern admits the address `ip`, reached through
    /// `target` (the name or literal the destination was routed to), by
    /// its [`AddressClass`]: a wildcard, and a name rule (for its own
    /// name), admit global addresses only; a network global, private and
    /// documentation ones; an address rule exactly its address, whatever
    /// its class. A local address is admitted only by a rule naming a
    /// local host — that address, or the local name it was reached by.
    fn admits_ip(&self, ip: IpAddr, target: &str) -> bool {
        let class = AddressClass::of(ip);
        if self.global_only && class != AddressClass::Global {
            return false;
        }
        match &self.host {
            HostPattern::Any => class.wildcard_admits(),
            HostPattern::Beneath(_) => class.wildcard_admits() && self.matches_name(target),
            // A name's DNS is not the host's to vouch for: it admits
            // global addresses only (a private one needs an address or
            // network rule too — no rebinding into the host's LAN).
            HostPattern::Name(name) => {
                same_host(name, target)
                    && (class.wildcard_admits()
                        || (class == AddressClass::Local && is_local_host(name)))
            }
            HostPattern::Addr(addr) => addr.to_canonical() == ip.to_canonical(),
            HostPattern::Net(net, prefix) => in_net(ip, *net, *prefix) && class.explicit_admits(),
        }
    }

    /// What both patterns admit, as one pattern (`None`: nothing). A
    /// wildcard meets a name, address or network as that, limited to
    /// globally routable addresses (a wildcard never admits more); a
    /// label wildcard meets a name beneath it as the name, and another
    /// label wildcard as the narrower; two names meet when they are the
    /// same host however spelled; an address meets a network containing
    /// it as the address; nested networks meet as the narrower.
    fn intersect(&self, other: &Pattern) -> Option<Pattern> {
        use HostPattern::{Addr, Any, Beneath, Name, Net};
        let mut global_only = self.global_only || other.global_only;
        let host = match (&self.host, &other.host) {
            (Any, Any) => Any,
            (Any, host) | (host, Any) => {
                if let Name(name) = host {
                    if is_local_host(name) {
                        return None;
                    }
                }
                global_only |= !matches!(host, Beneath(_));
                host.clone()
            }
            (Beneath(a), Beneath(b)) => {
                let beneath = |x: &str, y: &str| x.ends_with(&format!(".{y}"));
                if a == b || beneath(a, b) {
                    Beneath(a.clone())
                } else if beneath(b, a) {
                    Beneath(b.clone())
                } else {
                    return None;
                }
            }
            (wild @ Beneath(_), Name(name)) | (Name(name), wild @ Beneath(_)) => {
                let wild = Pattern {
                    host: wild.clone(),
                    port: None,
                    global_only: false,
                };
                if !wild.matches_name(name) {
                    return None;
                }
                global_only = true;
                Name(name.clone())
            }
            (Name(a), Name(b)) if same_host(a, b) => Name(a.clone()),
            (Addr(a), Addr(b)) if a.to_canonical() == b.to_canonical() => Addr(*a),
            (Addr(a), Net(net, prefix)) | (Net(net, prefix), Addr(a)) => {
                if !in_net(*a, *net, *prefix) || !AddressClass::of(*a).explicit_admits() {
                    return None;
                }
                Addr(*a)
            }
            (Net(a, p), Net(b, q)) => {
                if p >= q && in_net(*a, *b, *q) {
                    Net(*a, *p)
                } else if q >= p && in_net(*b, *a, *p) {
                    Net(*b, *q)
                } else {
                    return None;
                }
            }
            _ => return None,
        };
        if let (true, Addr(a)) = (global_only, &host) {
            if AddressClass::of(*a) != AddressClass::Global {
                return None;
            }
        }
        let port = match (self.port, other.port) {
            (None, port) | (port, None) => port,
            (Some(a), Some(b)) if a == b => Some(a),
            _ => return None,
        };
        Some(Pattern {
            host,
            port,
            global_only,
        })
    }

    /// The address classes the pattern can admit — what the guest's
    /// `policy` lists beside it, so a narrowed rule never reads more
    /// permissive than it is. Empty: it admits nothing.
    fn admits_classes(&self) -> Vec<AddressClass> {
        use AddressClass::{Documentation, Global, Local, Private};
        let mut classes = match &self.host {
            HostPattern::Any | HostPattern::Beneath(_) => vec![Global],
            HostPattern::Name(name) if is_local_host(name) => vec![Local],
            HostPattern::Name(_) => vec![Global],
            HostPattern::Addr(ip) => vec![AddressClass::of(*ip)],
            HostPattern::Net(net, prefix) => [Global, Private, Documentation]
                .into_iter()
                .filter(|class| net_meets_class(*net, *prefix, *class))
                .collect(),
        };
        if self.global_only {
            classes.retain(|class| *class == Global);
        }
        classes
    }

    /// The guest's view of the rule: `{rule, admits: [classes]}`.
    fn guest_value(&self) -> Value {
        map([
            ("rule", Value::from(self.text())),
            (
                "admits",
                Value::Array(
                    self.admits_classes()
                        .into_iter()
                        .map(|class| Value::from(class.as_str()))
                        .collect(),
                ),
            ),
        ])
    }

    /// The pattern as written: `host:port`, either part `*`, an IPv6 host
    /// bracketed.
    fn text(&self) -> String {
        let host = match &self.host {
            HostPattern::Any => "*".to_string(),
            HostPattern::Beneath(suffix) => format!("*.{suffix}"),
            HostPattern::Name(name) => name.clone(),
            HostPattern::Addr(IpAddr::V6(ip)) => format!("[{ip}]"),
            HostPattern::Addr(ip) => ip.to_string(),
            HostPattern::Net(IpAddr::V6(ip), p) => format!("[{ip}/{p}]"),
            HostPattern::Net(ip, p) => format!("{ip}/{p}"),
        };
        let port = self.port.map_or("*".to_string(), |p| p.to_string());
        format!("{host}:{port}")
    }
}

/// Recent destinations an ephemeral socket remembers sending to (and
/// names a socket remembers its destinations by).
const SENT: usize = 64;

/// A UDP socket the policy opened on an ephemeral inner port because the
/// guest's port is not published: the port the guest asked for (when it
/// asked for one), where it has sent — the only sources whose datagrams it
/// accepts — and the datagrams taken from the inner socket that passed
/// that filter, not yet received. Counts and readiness are of `queue`
/// alone, so they never count a datagram the filter drops.
#[derive(Default)]
struct Ephemeral {
    guest_port: Option<u16>,
    sent: VecDeque<Endpoint>,
    queue: VecDeque<Value>,
    queue_bytes: usize,
    /// The queue's worst case, held of the buffer budget (refunded when
    /// the socket is forgotten).
    _charge: Option<crate::engine::Charge>,
}

/// Whether two endpoints are the same destination: equal, or the same
/// address spelled differently.
fn same_endpoint(a: &Endpoint, b: &Endpoint) -> bool {
    a.port == b.port && same_host(&a.host, &b.host)
}

/// An outbound connection the policy opened: the guest-side local port
/// it shows (when a source is configured) and the host the guest named,
/// which its `remote` reads with when it is not the address reached.
struct Outbound {
    lease: Option<PortLease>,
    shown: Option<String>,
}

/// A connect whose host is a name still being looked up: the policy holds
/// the guest's handle (`connecting`) until the lookup is done, then checks
/// the address and connects to it — so what is checked is what is reached.
#[derive(Clone)]
struct Resolving {
    /// The request, `to` the routed target (a link's, or the name).
    request: ConnectRequest,
    /// What the guest asked for.
    shown: Endpoint,
    route: Route,
    interest: Option<Value>,
    /// An advance is connecting it now.
    starting: bool,
}

/// A connection handle the policy holds itself (its odd ids).
#[derive(Clone)]
enum Slot {
    Resolving(Resolving),
    Live(u64),
    Failed(Value),
}

#[derive(Default)]
struct PolicyState {
    /// Inner socket id → its ephemeral binding.
    sockets: BTreeMap<u64, Ephemeral>,
    /// Inner socket id → the addresses it sent to by a name (address,
    /// name), newest last: their datagrams read back as the name.
    socket_names: BTreeMap<u64, VecDeque<(String, String)>>,
    /// Inner socket id → the sources of the datagrams it received lately,
    /// newest last: replies to them are admitted.
    peers: BTreeMap<u64, VecDeque<Endpoint>>,
    /// Inner connection id → what the policy opened it as.
    outbound: BTreeMap<u64, Outbound>,
    /// Slot → a connection the policy holds; guest id `2k + 1`.
    slots: BTreeMap<u64, Slot>,
    next_slot: u64,
    /// Inner connection id → the slot it went live in.
    live_of: BTreeMap<u64, u64>,
    /// Counts changes to the slots: a parked `tcp/ready/wait` re-reads on
    /// one (a slot held after it parked has a lookup it must wait on).
    slot_generation: u64,
    /// Inner sockets bound at a publication whose replies are limited to
    /// the allowlist ([`Policy::publish_udp_allowlisted`]).
    strict: std::collections::BTreeSet<u64>,
    /// Connections the policy held itself (resolving or failed) that were
    /// closed, for the host's observer.
    closed_slots: u64,
}

/// What a guest connection id names: an inner connection (`2i`, or a live
/// slot's), or a slot the policy holds (`2k + 1`).
enum ConnRef {
    Inner(u64),
    Slot(u64),
}

impl PolicyState {
    /// The guest id of inner connection `inner`.
    fn guest_conn(&self, inner: u64) -> Option<u64> {
        match self.live_of.get(&inner) {
            Some(k) => k.checked_mul(2)?.checked_add(1),
            None => inner.checked_mul(2),
        }
    }

    fn conn_ref(&self, guest: u64) -> Option<ConnRef> {
        if guest.is_multiple_of(2) {
            let inner = guest / 2;
            return (!self.live_of.contains_key(&inner)).then_some(ConnRef::Inner(inner));
        }
        match self.slots.get(&(guest / 2))? {
            Slot::Live(inner) => Some(ConnRef::Inner(*inner)),
            _ => Some(ConnRef::Slot(guest / 2)),
        }
    }

    /// Forget inner connection `inner` (closed).
    fn forget_conn(&mut self, inner: u64) {
        self.outbound.remove(&inner);
        if let Some(k) = self.live_of.remove(&inner) {
            self.slots.remove(&k);
            self.slot_generation += 1;
        }
    }

    /// Connections the policy answers for: those it opened, and those it
    /// holds (resolving or failed).
    fn conns_held(&self) -> usize {
        self.outbound.len()
            + self
                .slots
                .values()
                .filter(|slot| !matches!(slot, Slot::Live(_)))
                .count()
    }

    fn lookups(&self) -> usize {
        self.slots
            .values()
            .filter(|slot| matches!(slot, Slot::Resolving(_)))
            .count()
    }

    /// A datagram socket `socket` received: its source may be replied to.
    fn remember_peer(&mut self, socket: u64, datagram: &Value) {
        let Some(from) = source(datagram) else {
            return;
        };
        let peers = self.peers.entry(socket).or_default();
        peers.retain(|peer| !same_endpoint(peer, &from));
        if peers.len() >= SENT {
            peers.pop_front();
        }
        peers.push_back(from);
    }

    fn remember_name(&mut self, socket: u64, addr: &str, name: &str) {
        let names = self.socket_names.entry(socket).or_default();
        names.retain(|(a, _)| a != addr);
        if names.len() >= SENT {
            names.pop_front();
        }
        names.push_back((addr.to_string(), name.to_string()));
    }
}

/// Where a guest's destination is routed: the target (a link's, or the
/// destination itself), and whether it came through a link naming a local
/// host explicitly.
#[derive(Clone, Debug)]
struct Route {
    target: Endpoint,
    /// Whether it came through a link.
    link: bool,
    local_link: bool,
}

#[derive(Clone, Debug, Default)]
struct Rules {
    links: BTreeMap<String, String>,
    /// The host's grant.
    granted: Vec<Pattern>,
    /// The guest's declared destinations, when it declared any.
    declared: Option<Vec<Pattern>>,
    /// The effective allowlist: what both the grant and the declaration
    /// admit ([`refresh`](Self::refresh)).
    allow: Vec<Pattern>,
    /// The guest's declared TCP ports, when it declared any.
    expose: Option<std::collections::BTreeSet<u16>>,
    /// Names another provider owns, as [`host_key`]s: refused outright.
    reserved: std::collections::BTreeSet<String>,
    publish_tcp: BTreeMap<u16, Endpoint>,
    publish_udp: BTreeMap<u16, Endpoint>,
    /// Guest UDP ports whose publication limits replies to the allowlist.
    publish_udp_strict: std::collections::BTreeSet<u16>,
    listen_unpublished: bool,
    guest_addr: Option<String>,
}

fn denied(what: impl std::fmt::Display) -> Error {
    Error::permission_denied(format!("policy refuses {what}"))
}

impl Rules {
    /// Recompute the effective allowlist: the grant, narrowed to the
    /// declaration when there is one (each granted pattern met with each
    /// declared one), without repeats.
    fn refresh(&mut self) {
        let effective: Vec<Pattern> = match &self.declared {
            None => self.granted.clone(),
            Some(declared) => self
                .granted
                .iter()
                .flat_map(|granted| declared.iter().filter_map(|d| granted.intersect(d)))
                .collect(),
        };
        let mut allow: Vec<Pattern> = Vec::new();
        for pattern in effective {
            // A rule that can admit nothing is no rule.
            if !pattern.admits_classes().is_empty() && !allow.contains(&pattern) {
                allow.push(pattern);
            }
        }
        self.allow = allow;
    }

    /// The guest's `policy` node: link names, the effective allowlist, the
    /// guest ports the policy knows (published, or declared and not), and
    /// the listen rule — never a host address or port.
    fn guest_view(&self) -> Value {
        let mut tcp: BTreeMap<String, Value> = self
            .expose
            .iter()
            .flatten()
            .map(|port| (port.to_string(), map([("published", Value::Bool(false))])))
            .collect();
        for port in self.publish_tcp.keys() {
            tcp.insert(port.to_string(), map([("published", Value::Bool(true))]));
        }
        let udp = self
            .publish_udp
            .keys()
            .map(|port| {
                let replies = if self.publish_udp_strict.contains(port) {
                    Replies::Allowlisted
                } else {
                    Replies::Any
                };
                (
                    port.to_string(),
                    map([
                        ("published", Value::Bool(true)),
                        ("replies", Value::from(replies.as_str())),
                    ]),
                )
            })
            .collect();
        map([
            (
                "links",
                Value::Map(
                    self.links
                        .keys()
                        .map(|name| (name.clone(), Value::Bool(true)))
                        .collect(),
                ),
            ),
            (
                "allow",
                Value::Array(self.allow.iter().map(Pattern::guest_value).collect()),
            ),
            ("tcp", Value::Map(tcp)),
            ("udp", Value::Map(udp)),
            ("allow_unpublished", Value::Bool(self.listen_unpublished)),
        ])
    }

    /// The destination a guest's `to` reaches: a link's target, or `to`
    /// itself when the allowlist admits it.
    #[cfg(test)]
    fn outbound(&self, to: &Endpoint) -> Result<Endpoint, Error> {
        self.route(to).map(|route| route.target)
    }

    /// Route `to`: a link's target, or `to` itself when the allowlist
    /// admits it (by name; addresses are checked once known, in
    /// [`choose`](Self::choose)).
    fn route(&self, to: &Endpoint) -> Result<Route, Error> {
        if self.is_reserved(&to.host) {
            return Err(denied(format!(
                "a connection to {to}: '{}' is another network's name",
                to.host
            )));
        }
        if let Some(target) = self.link(&to.host) {
            return Ok(Route {
                target: Endpoint::new(target.clone(), to.port),
                link: true,
                local_link: is_local_host(target),
            });
        }
        if self.allow.iter().any(|pattern| pattern.matches(to)) {
            return Ok(Route {
                target: to.clone(),
                link: false,
                local_link: false,
            });
        }
        Err(denied(format!("a connection to {to}")))
    }

    /// Whether a destination routed by `route` may reach the address `ip`
    /// it resolved to (or is): some allow rule admits it under its
    /// [`AddressClass`] ([`Pattern::admits_ip`]); or the route is a link —
    /// to that literal, to a local host (its local addresses), or to a
    /// name (global addresses only, as a name rule admits; a link vouches
    /// for the name, not its DNS, so private ones need a rule naming them).
    fn admits(&self, route: &Route, ip: IpAddr) -> bool {
        let port = route.target.port;
        if route.link {
            let class = AddressClass::of(ip);
            let admitted = match parse_ip(&route.target.host) {
                Some(target) => target.to_canonical() == ip.to_canonical(),
                // A link to a name vouches for the name, not its DNS.
                None => {
                    class.wildcard_admits() || (class == AddressClass::Local && route.local_link)
                }
            };
            if admitted {
                return true;
            }
        }
        self.allow
            .iter()
            .any(|pattern| pattern.matches_port(port) && pattern.admits_ip(ip, &route.target.host))
    }

    /// The address to hand the inner provider among what `route`'s target
    /// resolved to: the first admitted IPv4 one, else the first admitted,
    /// a literal in its canonical spelling. `None` when it resolved to
    /// nothing; refused when everything it resolved to is an address the
    /// rules do not admit (a local one, or one of a class no rule
    /// covers).
    fn choose(&self, route: &Route, addrs: &[String]) -> Result<Option<String>, Error> {
        let mut refused = None;
        let mut admitted = Vec::new();
        for addr in addrs {
            let (canonical, ok, v4) = match parse_ip(addr) {
                Some(ip) => {
                    let ok = self.admits(route, ip);
                    let ip = ip.to_canonical();
                    if !ok {
                        refused = Some((AddressClass::of(ip), Some(ip)));
                    }
                    (ip.to_string(), ok, ip.is_ipv4())
                }
                // A provider's own name for an address (an in-process
                // network's): only its locality is known.
                None => {
                    let ok = !is_local_host(addr) || route.local_link;
                    if !ok {
                        refused = Some((AddressClass::Local, None));
                    }
                    (addr.clone(), ok, false)
                }
            };
            if ok {
                admitted.push((canonical, v4));
            }
        }
        let chosen = admitted.iter().find(|(_, v4)| *v4).or(admitted.first());
        match (chosen, refused) {
            (Some((addr, _)), _) => Ok(Some(addr.clone())),
            (None, Some((class, ip))) => {
                // Say which rule would admit it, where one could.
                let hint = match (class, ip) {
                    (AddressClass::Private | AddressClass::Documentation, Some(ip)) => {
                        format!(
                            "; a name admits only global addresses: also allow the address \
                             or a network containing it (e.g. '{}')",
                            Pattern {
                                host: HostPattern::Addr(ip),
                                port: Some(route.target.port),
                                global_only: false,
                            }
                            .text()
                        )
                    }
                    (AddressClass::Local, _) => String::new(),
                    (_, Some(ip)) => format!(
                        "; only a rule naming the address admits it (e.g. '{}')",
                        Pattern {
                            host: HostPattern::Addr(ip),
                            port: Some(route.target.port),
                            global_only: false,
                        }
                        .text()
                    ),
                    _ => String::new(),
                };
                Err(denied(format!(
                    "{}: it resolves to a {} address no rule admits{hint}",
                    route.target,
                    class.as_str()
                )))
            }
            (None, None) => Ok(None),
        }
    }

    /// Whether the guest may look `name` up through the inner provider: a
    /// name some allow rule's host pattern admits (links resolve anyway).
    fn may_resolve(&self, name: &str) -> bool {
        !self.is_reserved(name)
            && self.allow.iter().any(|pattern| match parse_ip(name) {
                Some(ip) => pattern.admits_ip(ip, name),
                None => pattern.matches_name(name),
            })
    }

    /// The target of the link `host` names, compared as a resolver
    /// compares names ([`host_key`]: `DB.` is the link `db`).
    fn link(&self, host: &str) -> Option<&String> {
        let key = host_key(host);
        self.links
            .iter()
            .find(|(name, _)| host_key(name) == key)
            .map(|(_, target)| target)
    }

    /// Whether `name` is one another provider owns ([`Policy::reserve`]).
    fn is_reserved(&self, name: &str) -> bool {
        self.reserved.contains(&host_key(name))
    }

    /// The guest's view of a local address.
    fn local(&self, published: &BTreeMap<u16, Endpoint>, addr: &str) -> String {
        let Ok(local) = Endpoint::parse(addr) else {
            return addr.to_string();
        };
        let guest = self.guest_addr.as_deref();
        let publication = published.iter().find(|(_, host)| {
            host.port == local.port
                && (same_host(&host.host, &local.host) || WILDCARD.contains(&host.host.as_str()))
        });
        match (publication, guest) {
            (Some((port, _)), guest) => {
                Endpoint::new(guest.unwrap_or("0.0.0.0"), *port).to_string()
            }
            (None, Some(guest)) => Endpoint::new(guest, local.port).to_string(),
            (None, None) => addr.to_string(),
        }
    }

    /// Rewrite the address fields of a handle node (or a datagram). A
    /// `guest_port` replaces the local port (an ephemeral socket's guest
    /// port, an outbound connection's guest-side port); `shown` replaces a
    /// connection's remote host (the name the guest connected to); `names`
    /// replaces a datagram source the socket sent to by name.
    fn rewrite(
        &self,
        kind: Kind,
        guest_port: Option<u16>,
        shown: Option<&str>,
        names: Option<&VecDeque<(String, String)>>,
        mut node: Value,
    ) -> Value {
        let published = match kind {
            Kind::Socket => &self.publish_udp,
            _ => &self.publish_tcp,
        };
        if let Value::Map(map) = &mut node {
            if let Some(Value::String(local)) = map.get_mut("local") {
                *local = match guest_port {
                    Some(port) => {
                        let host = match (&self.guest_addr, kind) {
                            (Some(guest), _) => guest.clone(),
                            (None, Kind::Conn) => Endpoint::parse(local)
                                .map(|local| local.host)
                                .unwrap_or_else(|_| "0.0.0.0".into()),
                            (None, _) => "0.0.0.0".into(),
                        };
                        Endpoint::new(host, port).to_string()
                    }
                    None => self.local(published, local),
                };
            }
            if let (Some(shown), Some(Value::String(remote))) = (shown, map.get_mut("remote")) {
                if let Ok(endpoint) = Endpoint::parse(remote) {
                    *remote = Endpoint::new(shown, endpoint.port).to_string();
                }
            }
            if let (Some(names), Some(Value::String(from))) = (names, map.get_mut("from")) {
                if let Ok(endpoint) = Endpoint::parse(from) {
                    if let Some((_, name)) = names
                        .iter()
                        .rev()
                        .find(|(addr, _)| same_host(addr, &endpoint.host))
                    {
                        *from = Endpoint::new(name.clone(), endpoint.port).to_string();
                    }
                }
            }
        }
        node
    }
}

/// Authority over a network provider `N`: what a guest may reach, what it
/// may publish, and what it sees.
///
/// - **Links** ([`link`](Self::link)): a name table, `db` → `10.0.0.5`.
///   Connecting or sending to a linked name reaches its target (same port)
///   and is always allowed; `resolve/db` reads the target's resolution;
///   the connection's `remote` (and replies to datagrams sent to it) read
///   back as the name.
/// - **Outbound allowlist** ([`allow`](Self::allow)): `host:port` patterns,
///   either part `*`, the host a name, an address, a CIDR network or a
///   `*.` label wildcard. Anything else is `PermissionDenied`, so a fresh
///   policy allows only its links. Admission is by [`AddressClass`]: a
///   wildcard admits only global addresses (never a local host, however
///   spelled), a name or network private and documentation ones too, and
///   the special classes only a rule naming that address.
/// - **Names are resolved by the policy.** A connect or send to a name
///   (a link's target, or an admitted name) is looked up through the inner
///   provider's `resolve`, and the rules are checked again on the address
///   it resolved to: a loopback or unspecified result is admitted only by
///   a rule naming a local host (or a link to one), never by a wildcard.
///   The inner provider is handed that address, so what was checked is
///   what is reached. A connect stays non-blocking: while the lookup runs
///   the guest holds a `connecting` handle (an odd id), connected — or
///   `failed`, `denied` or `unreachable` — once it is done. A datagram to
///   a name not yet resolved is dropped, as UDP drops.
/// - **Resolution**: `resolve/{name}` (and its `ready`) reaches the inner
///   provider only for a name some allow rule's host pattern admits — a
///   lookup is itself traffic; other names are `PermissionDenied`, and the
///   `resolve` listing shows only admitted names. Links always resolve.
/// - **Publication** ([`publish`](Self::publish), [`publish_udp`](Self::publish_udp)):
///   guest port 80 → host `127.0.0.1:8080`, one host address per guest
///   port (publishing a port twice is `InvalidArgument`). A listen on 80
///   opens the inner listener at the host address, while the guest sees
///   local port 80. A socket bound at a publication (or passed through by
///   `allow_unpublished`) may reply to the recent sources of what it
///   received, beyond the allowlist — server semantics, and a reflection
///   path for whoever can spoof a source; [`publish_udp_allowlisted`](Self::publish_udp_allowlisted)
///   opts out.
/// - **Budgets**: the connections the policy answers for (opened, or
///   held while a lookup runs or after one failed) count against
///   [`Limits::conns`], and the lookups it waits on concurrently against
///   [`Limits::lookups`]: beyond either, a connect is `ResourceLimit`.
/// - **Listen rules**: a listen on an unpublished port is `PermissionDenied`
///   unless [`allow_unpublished`](Self::allow_unpublished) (the switch side
///   of a [`Union`](crate::Union) allows it; an edge does not). A UDP bind
///   to an unpublished port (port 0 included) opens an *ephemeral* inner
///   socket instead: any free inner port, shown to the guest as the port it
///   asked for, accepting datagrams only from destinations it has sent to
///   (the last 64) — a client socket, as a NAT would keep it — and holding
///   at most [`Limits::datagram_queue`] of them ([`Limits::datagram_bytes`]
///   bytes).
/// - **Address view** ([`guest_addr`](Self::guest_addr)): every `local`
///   address reads with the guest's own address (published ports as the
///   guest port), so the guest never sees the host's; with
///   [`ephemeral_ports`](Self::ephemeral_ports), an outbound connection's
///   port too. A `remote` is rewritten only for what the guest reached by
///   name: an inbound connection on a published port shows the real
///   client's address, as a published container port does.
///
/// - **Declared needs** ([`declare_connect`](Self::declare_connect),
///   [`expose`](Self::expose)): least privilege, in the guest's own
///   words. With a declaration, a destination must be admitted by both
///   the allowlist (the host's grant) and the declared `connect` patterns
///   — the effective allowlist is their intersection — and only declared
///   ports may be published.
///
/// The whole of it is a value: [`from_config`](Self::from_config) builds
/// a policy from a [`PolicyConfig`], [`config`](Self::config) reports it.
/// The guest reads its effective policy, read-only, at `policy` (writes
/// are `PermissionDenied`): link names, the effective allowlist, the
/// guest ports it knows (`published` or not) and the listen rule — never a
/// host address or port.
///
/// **The inner provider's connect.** A `tcp/connect` the policy hands its
/// inner provider must answer on its first poll — the connect is issued,
/// never awaited — as every provider of this crate's does (the
/// conformance suite checks it). Over a provider whose connect parks, a
/// guest operation dropped while it parks would leave the inner
/// connection open with no guest id (the policy learns the id only from
/// the answer); such a provider should be wrapped so its connect answers
/// at once.
///
/// Everything else passes through unchanged.
pub struct Policy<N> {
    inner: Arc<N>,
    rules: Arc<Rules>,
    state: Arc<Mutex<PolicyState>>,
    gate: Arc<Gate>,
    ports: Option<EphemeralPorts>,
    limits: Limits,
    budget: BufferBudget,
    shared_budget: bool,
    config: Arc<PolicyConfig>,
}

impl<N> Clone for Policy<N> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            rules: self.rules.clone(),
            state: self.state.clone(),
            gate: self.gate.clone(),
            ports: self.ports.clone(),
            limits: self.limits.clone(),
            budget: self.budget.clone(),
            shared_budget: self.shared_budget,
            config: self.config.clone(),
        }
    }
}

impl<N> Policy<N> {
    /// A policy over `inner` that refuses everything but what it is told.
    pub fn new(inner: N) -> Self {
        Self {
            inner: Arc::new(inner),
            rules: Arc::default(),
            state: Arc::default(),
            gate: Arc::default(),
            ports: None,
            limits: Limits::default(),
            budget: BufferBudget::new(Limits::default().buffer_bytes),
            shared_budget: false,
            config: Arc::default(),
        }
    }

    /// The policy `config` describes, over `inner`.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for a malformed link, pattern, publication or
    /// address, a guest port published twice, or a publication of a port
    /// the declared `expose` leaves out.
    pub fn from_config(inner: N, config: &PolicyConfig) -> Result<Self, Error> {
        let mut policy = Self::new(inner);
        for (name, target) in &config.links {
            policy = policy.link(name, target)?;
        }
        for pattern in &config.allow {
            policy = policy.allow(pattern)?;
        }
        if let Some(declared) = &config.connect {
            policy = policy.declare_connect(declared.iter().map(String::as_str))?;
        }
        if let Some(ports) = &config.expose {
            policy = policy.expose(ports.iter().copied())?;
        }
        for publication in &config.publish {
            policy = policy.publish(publication.guest, &publication.host)?;
        }
        for publication in &config.publish_udp {
            policy = policy.publish_udp_with(
                publication.guest,
                &publication.host,
                publication.replies,
            )?;
        }
        policy = policy.allow_unpublished(config.allow_unpublished);
        if let Some(addr) = &config.guest_addr {
            policy = policy.guest_addr(addr)?;
        }
        if let Some(limits) = &config.limits {
            policy = policy.limits(limits.clone());
        }
        policy = policy.reserve(config.reserved.iter().map(String::as_str))?;
        Ok(policy)
    }

    /// What the policy decides, as the value [`from_config`](Self::from_config)
    /// builds the same policy from.
    pub fn config(&self) -> PolicyConfig {
        (*self.config).clone()
    }

    fn config_mut(&mut self) -> &mut PolicyConfig {
        Arc::make_mut(&mut self.config)
    }

    /// Show outbound connections' `local` port from `ports` in place of
    /// the host's, so the guest never sees a host port (without it, ports
    /// are not rewritten). Give a union's policy the switch endpoint's
    /// ([`SwitchEndpoint::ephemeral_ports`](crate::SwitchEndpoint::ephemeral_ports)):
    /// the port is reserved there for the connection's life.
    #[must_use]
    pub fn ephemeral_ports(mut self, ports: EphemeralPorts) -> Self {
        self.ports = Some(ports);
        self
    }

    /// Bound what the policy holds itself: an ephemeral socket's filtered
    /// datagrams ([`Limits::datagram_queue`], [`Limits::datagram_bytes`];
    /// also how many it takes from the inner socket per read).
    #[must_use]
    pub fn limits(mut self, limits: Limits) -> Self {
        self.config_mut().limits = Some(limits.clone());
        if !self.shared_budget {
            self.budget = BufferBudget::new(limits.buffer_bytes);
        }
        self.limits = limits;
        self
    }

    /// Charge the policy's own queues to `budget`, shared with the other
    /// layers of the guest's view (in place of one of its own of
    /// [`Limits::buffer_bytes`]).
    #[must_use]
    pub fn buffer_budget(mut self, budget: BufferBudget) -> Self {
        self.budget = budget;
        self.shared_budget = true;
        self
    }

    fn rules(&mut self) -> &mut Rules {
        Arc::make_mut(&mut self.rules)
    }

    /// Link `name` to `target`, a host (name or address literal).
    pub fn link(mut self, name: &str, target: &str) -> Result<Self, Error> {
        crate::schema::check_host(name)?;
        crate::schema::check_host(target)?;
        // One link per name as compared: `DB.` replaces `db`.
        let key = host_key(name);
        self.rules().links.retain(|n, _| host_key(n) != key);
        self.config_mut().links.retain(|n, _| host_key(n) != key);
        self.rules().links.insert(name.into(), target.into());
        self.config_mut().links.insert(name.into(), target.into());
        Ok(self)
    }

    /// Allow outbound connections and datagrams matching `pattern`
    /// (`*:*`, `*:443`, `example.com:*`, `*.example.com:443`,
    /// `10.0.0.0/8:5432`, `[fd00::/8]:*`, `169.254.169.254:80`), under the
    /// address classes ([`AddressClass`]).
    pub fn allow(mut self, pattern: &str) -> Result<Self, Error> {
        let parsed = Pattern::parse(pattern)?;
        let rules = self.rules();
        rules.granted.push(parsed);
        rules.refresh();
        self.config_mut().allow.push(pattern.into());
        Ok(self)
    }

    /// Declare the destinations the guest needs (`host:port` patterns, as
    /// [`allow`](Self::allow) takes), replacing any declared before: from
    /// now on a destination must be admitted by both the allowlist and
    /// one of these. An empty declaration admits nothing beyond links.
    pub fn declare_connect<'a>(
        mut self,
        patterns: impl IntoIterator<Item = &'a str>,
    ) -> Result<Self, Error> {
        let texts: Vec<String> = patterns.into_iter().map(str::to_string).collect();
        let parsed = texts
            .iter()
            .map(|text| Pattern::parse(text))
            .collect::<Result<Vec<_>, _>>()?;
        let rules = self.rules();
        rules.declared = Some(parsed);
        rules.refresh();
        self.config_mut().connect = Some(texts);
        Ok(self)
    }

    /// Declare the guest TCP ports the guest serves, replacing any
    /// declared before: only these may be [`publish`](Self::publish)ed,
    /// and the guest's `policy` lists them, published or not.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` when a port already published is not among them.
    pub fn expose(mut self, ports: impl IntoIterator<Item = u16>) -> Result<Self, Error> {
        // Reported as given, so a config round-trips exactly.
        let given: Vec<u16> = ports.into_iter().collect();
        let ports: std::collections::BTreeSet<u16> = given.iter().copied().collect();
        if let Some(port) = self.rules.publish_tcp.keys().find(|p| !ports.contains(p)) {
            return Err(not_exposed(*port, &ports));
        }
        self.config_mut().expose = Some(given);
        self.rules().expose = Some(ports);
        Ok(self)
    }

    /// Refuse `names` outright — connects, datagrams, lookups — whatever
    /// the allowlist says: names another provider owns (a switch's peers
    /// and links), so they never reach this one's resolver. Compared
    /// without case or a trailing dot.
    pub fn reserve<'a>(mut self, names: impl IntoIterator<Item = &'a str>) -> Result<Self, Error> {
        for name in names {
            crate::schema::check_host(name)?;
            self.rules().reserved.insert(host_key(name));
            self.config_mut().reserved.push(name.into());
        }
        Ok(self)
    }

    /// Publish guest TCP port `guest` at host address `host` (`addr:port`,
    /// port nonzero).
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for a malformed address or a zero port, a port
    /// already published, or one the declared [`expose`](Self::expose)
    /// leaves out.
    pub fn publish(mut self, guest: u16, host: &str) -> Result<Self, Error> {
        let endpoint = publication(guest, host)?;
        if let Some(exposed) = self.rules.expose.as_ref().filter(|e| !e.contains(&guest)) {
            return Err(not_exposed(guest, exposed));
        }
        if self.rules().publish_tcp.insert(guest, endpoint).is_some() {
            return Err(Error::invalid_argument(format!(
                "guest TCP port {guest} is already published"
            )));
        }
        self.config_mut()
            .publish
            .push(crate::config::Publication::new(guest, host));
        Ok(self)
    }

    /// Publish guest UDP port `guest` at host address `host`.
    ///
    /// A published socket is a server: it may reply to any recent source
    /// of a datagram it received, allowlisted or not, as a published
    /// container port does. That is a reflection path — whoever can send
    /// to the published port can name (spoof) a source the block will
    /// then send to. Use [`publish_udp_allowlisted`](Self::publish_udp_allowlisted)
    /// to limit replies to the allowlist.
    pub fn publish_udp(self, guest: u16, host: &str) -> Result<Self, Error> {
        self.publish_udp_with(guest, host, Replies::Any)
    }

    /// [`publish_udp`](Self::publish_udp), with replies limited to the
    /// allowlist: a datagram's source earns no reply the rules would not
    /// admit as a send.
    pub fn publish_udp_allowlisted(self, guest: u16, host: &str) -> Result<Self, Error> {
        self.publish_udp_with(guest, host, Replies::Allowlisted)
    }

    fn publish_udp_with(mut self, guest: u16, host: &str, replies: Replies) -> Result<Self, Error> {
        let endpoint = publication(guest, host)?;
        let rules = self.rules();
        if rules.publish_udp.insert(guest, endpoint).is_some() {
            return Err(Error::invalid_argument(format!(
                "guest UDP port {guest} is already published"
            )));
        }
        if replies == Replies::Allowlisted {
            rules.publish_udp_strict.insert(guest);
        }
        self.config_mut()
            .publish_udp
            .push(crate::config::UdpPublication {
                guest,
                host: host.into(),
                replies,
            });
        Ok(self)
    }

    /// Whether listens and binds on unpublished ports pass through.
    #[must_use]
    pub fn allow_unpublished(mut self, allow: bool) -> Self {
        self.rules().listen_unpublished = allow;
        self.config_mut().allow_unpublished = allow;
        self
    }

    /// The address the guest sees as its own in every `local` field.
    pub fn guest_addr(mut self, addr: &str) -> Result<Self, Error> {
        crate::schema::check_host(addr)?;
        self.rules().guest_addr = Some(addr.into());
        self.config_mut().guest_addr = Some(addr.into());
        Ok(self)
    }

    /// The wrapped provider.
    pub fn inner(&self) -> &N {
        &self.inner
    }
}

fn not_exposed(port: u16, exposed: &std::collections::BTreeSet<u16>) -> Error {
    let ports: Vec<String> = exposed.iter().map(u16::to_string).collect();
    Error::invalid_argument(format!(
        "guest TCP port {port} cannot be published: the guest exposes only [{}]",
        ports.join(", ")
    ))
}

/// A publication's host address: an address literal (`localhost` is
/// `127.0.0.1`), held in its canonical spelling, so the guest's view of
/// the inner listener's `local` always finds it.
fn publication(guest: u16, host: &str) -> Result<Endpoint, Error> {
    let mut host = Endpoint::parse(host)?;
    if guest == 0 || host.port == 0 {
        return Err(Error::invalid_argument("published ports must be nonzero"));
    }
    host.host = if host_key(&host.host) == "localhost" {
        "127.0.0.1".into()
    } else {
        host.host
            .parse::<IpAddr>()
            .map_err(|_| {
                Error::invalid_argument(format!(
                    "a publication's host '{}' is not an address literal",
                    host.host
                ))
            })?
            .to_string()
    };
    Ok(host)
}

/// `resolve/{name}` for a host name.
fn resolve_path(name: &str, ready: bool) -> Path {
    let mut parts = vec![
        "resolve".to_string(),
        PathComponent::encode(name).into_string(),
    ];
    if ready {
        parts.push("ready".into());
    }
    Path::from_components(parts)
}

/// The addresses of a `resolve/{name}` node.
fn addrs_of(node: Option<&Value>) -> Vec<String> {
    match node.and_then(|node| node.get(&Path::parse("addrs").expect("valid"))) {
        Some(Value::Array(addrs)) => addrs
            .iter()
            .filter_map(|a| match a {
                Value::String(a) => Some(a.clone()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn is_literal(host: &str) -> bool {
    parse_ip(host).is_some()
}

/// The source of a datagram value.
fn source(datagram: &Value) -> Option<Endpoint> {
    match datagram.get(&Path::parse("from").expect("valid")) {
        Some(Value::String(from)) => Endpoint::parse(from).ok(),
        _ => None,
    }
}

fn datagram_len(datagram: &Value) -> usize {
    match datagram.get(&Path::parse("bytes").expect("valid")) {
        Some(Value::Bytes(bytes)) => bytes.len(),
        _ => 0,
    }
}

fn lock(state: &Mutex<PolicyState>) -> std::sync::MutexGuard<'_, PolicyState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

fn conn_path(id: u64, rest: &Path) -> Path {
    Kind::Conn.path(id).join(rest)
}

/// Rewrite a node (or datagram) of inner handle `id` of `kind` into the
/// guest's view.
fn rewrite_in(rules: &Rules, state: &PolicyState, kind: Kind, id: u64, value: Value) -> Value {
    let (guest_port, shown, names) = match kind {
        Kind::Socket => (
            state.sockets.get(&id).and_then(|s| s.guest_port),
            None,
            state.socket_names.get(&id),
        ),
        Kind::Conn => match state.outbound.get(&id) {
            Some(out) => (
                out.lease.as_ref().map(PortLease::port),
                out.shown.as_deref(),
                None,
            ),
            None => (None, None, None),
        },
        Kind::Listener => (None, None, None),
    };
    rules.rewrite(kind, guest_port, shown, names, value)
}

/// The node of a connection the policy holds that failed.
fn failed_node(p: &Resolving, reason: &str) -> Value {
    map([
        ("state", Value::from("failed")),
        ("reason", Value::from(reason)),
        ("remote", Value::from(p.shown.to_string())),
        ("readable", count(0)),
        ("room", count(0)),
        ("options", Value::Map(p.request.options.clone())),
        (
            "interest",
            p.interest.clone().unwrap_or_else(|| Value::from("write")),
        ),
    ])
}

/// The node of a connection whose lookup runs.
fn resolving_node(p: &Resolving) -> Value {
    map([
        ("state", Value::from("connecting")),
        ("remote", Value::from(p.shown.to_string())),
        ("readable", count(0)),
        ("room", count(0)),
        ("options", Value::Map(p.request.options.clone())),
        (
            "interest",
            p.interest.clone().unwrap_or_else(|| Value::from("write")),
        ),
    ])
}

/// The inner observation in the guest's view: connections under the
/// guest's ids, every node's `local` and `remote` rewritten (its `host`
/// left as the inner provider has it), an ephemeral socket's `pending`
/// what it would deliver, and the connections the policy holds itself.
fn observe_policy(inner: Observation, rules: &Rules, state: &PolicyState) -> Observation {
    let mut out = Observation {
        retired: crate::observe::Counts {
            closed: inner.retired.closed.saturating_add(state.closed_slots),
            ..inner.retired
        },
        ..Observation::default()
    };
    for (id, node) in inner.listeners {
        out.listeners
            .insert(id, rewrite_in(rules, state, Kind::Listener, id, node));
    }
    for (id, node) in inner.sockets {
        let mut node = rewrite_in(rules, state, Kind::Socket, id, node);
        if let (Some(socket), Value::Map(fields)) = (state.sockets.get(&id), &mut node) {
            fields.insert("pending".into(), count(socket.queue.len()));
        }
        out.sockets.insert(id, node);
    }
    for (id, node) in inner.conns {
        if let Some(guest) = state.guest_conn(id) {
            out.conns
                .insert(guest, rewrite_in(rules, state, Kind::Conn, id, node));
        }
    }
    for (k, slot) in &state.slots {
        let node = match slot {
            Slot::Resolving(p) => resolving_node(p),
            Slot::Failed(node) => node.clone(),
            Slot::Live(_) => continue,
        };
        let Value::Map(mut node) = node else {
            continue;
        };
        node.insert("host".into(), Value::Map(BTreeMap::new()));
        if let Some(guest) = k.checked_mul(2).and_then(|k| k.checked_add(1)) {
            out.conns.insert(guest, Value::Map(node));
        }
    }
    out
}

impl<N: Observe> Observe for Policy<N> {
    fn observe(&self) -> Observation {
        let inner = self.inner.observe();
        observe_policy(inner, &self.rules, &lock(&self.state))
    }

    fn observe_weakly(&self) -> WeakObservation {
        let (inner, state, rules) = (
            Arc::downgrade(&self.inner),
            Arc::downgrade(&self.state),
            self.rules.clone(),
        );
        let alive = Arc::downgrade(&self.state);
        WeakObservation::new(
            move || {
                let (inner, state) = (inner.upgrade()?, state.upgrade()?);
                let observed = inner.observe();
                let state = lock(&state);
                Some(observe_policy(observed, &rules, &state))
            },
            move || alive.strong_count() > 0,
        )
    }
}

/// What a lookup has found now.
enum Lookup {
    Done(Vec<String>),
    Pending,
    /// The inner provider refused to start one: its lookup budget is
    /// spent (`ResourceLimit`).
    Refused(Error),
}

/// An advance's claim on slot `k` (marked `starting`): settled when the
/// connect is done; dropped unsettled (the advance cancelled), it puts the
/// slot back to resolving, or makes it live when the connection was
/// already opened — never leaves it claimed.
struct Claim<'a, N: DetachedStore + Clone + Sync + 'static> {
    view: &'a View<N>,
    /// `u64::MAX` once settled.
    k: u64,
    opened: Option<u64>,
}

impl<N: DetachedStore + Clone + Sync + 'static> Claim<'_, N> {
    /// Make the slot live on the opened connection: `false` (and the
    /// connection forgotten) when the slot was closed meanwhile.
    fn settle(&mut self) -> bool {
        let k = std::mem::replace(&mut self.k, u64::MAX);
        let Some(id) = self.opened else {
            return false;
        };
        self.view
            .change_slots(|state| match state.slots.get_mut(&k) {
                Some(slot @ Slot::Resolving(_)) => {
                    *slot = Slot::Live(id);
                    state.live_of.insert(id, k);
                    true
                }
                _ => {
                    state.outbound.remove(&id);
                    false
                }
            })
    }
}

impl<N: DetachedStore + Clone + Sync + 'static> Drop for Claim<'_, N> {
    fn drop(&mut self) {
        if self.k == u64::MAX {
            return;
        }
        if self.opened.is_some() {
            self.settle();
            return;
        }
        let k = self.k;
        self.view.change_slots(|state| {
            if let Some(Slot::Resolving(p)) = state.slots.get_mut(&k) {
                p.starting = false;
            }
        });
    }
}

/// A policy as one operation holds it.
struct View<N> {
    rules: Arc<Rules>,
    state: Arc<Mutex<PolicyState>>,
    inner: Held<N>,
    gate: Arc<Gate>,
    ports: Option<EphemeralPorts>,
    limits: Limits,
    budget: BufferBudget,
}

impl<N: DetachedStore + Clone + Sync + 'static> View<N> {
    fn lock(&self) -> std::sync::MutexGuard<'_, PolicyState> {
        lock(&self.state)
    }

    /// Look `host` up without parking: what the inner provider's
    /// `resolve/{host}/ready` answers on its first poll (a lookup that
    /// needs time is started, and pending).
    fn probe(&self, host: &str) -> Lookup {
        match poll_once(self.inner.read(&resolve_path(host, true))) {
            Poll::Ready(Ok(Some(record))) => {
                Lookup::Done(addrs_of(record.into_value(&NoCodec).ok().as_ref()))
            }
            Poll::Ready(Err(e @ Error::ResourceLimit { .. })) => Lookup::Refused(e),
            Poll::Ready(_) => Lookup::Done(Vec::new()),
            Poll::Pending => Lookup::Pending,
        }
    }

    /// Rewrite a node (or datagram) of handle `id` of `kind`.
    fn rewrite(&self, kind: Kind, id: u64, value: Value) -> Value {
        rewrite_in(&self.rules, &self.lock(), kind, id, value)
    }

    // ── Names ───────────────────────────────────────────────────────

    /// A link's resolution: a literal target at once; a name through the
    /// inner provider (absent while its lookup runs).
    async fn resolve_link(&self, target: &str, ready: bool) -> Result<Option<Value>, Error> {
        match parse_ip(target) {
            Some(ip) => Ok(Some(resolved(&[ip.to_string()]))),
            None => self.inner.value(&resolve_path(target, ready)).await,
        }
    }

    /// Start lookups of every link target that is a name, so datagrams to
    /// the links find them resolved.
    fn warm_links(&self) {
        for target in self.rules.links.values() {
            if !is_literal(target) {
                let _ = self.probe(target);
            }
        }
    }

    // ── Datagrams ───────────────────────────────────────────────────

    /// Admit a datagram an ephemeral socket's inner socket received: queue
    /// it if it comes from where the socket sent (and there is room), and
    /// wake what waits on the policy's queues.
    fn admit(&self, id: u64, datagram: Value) {
        let Some(from) = source(&datagram) else {
            return;
        };
        let len = datagram_len(&datagram);
        let queued = {
            let mut state = self.lock();
            match state.sockets.get_mut(&id) {
                Some(socket)
                    if socket.sent.iter().any(|to| same_endpoint(to, &from))
                        && socket.queue.len() < self.limits.datagram_queue
                        && socket.queue_bytes + len <= self.limits.datagram_bytes =>
                {
                    socket.queue_bytes += len;
                    socket.queue.push_back(datagram);
                    true
                }
                _ => false,
            }
        };
        if queued {
            self.gate.notify();
        }
    }

    /// Take what an ephemeral socket's inner socket holds through the
    /// filter — at most a queue's worth per call, so a flood cannot hold
    /// one read; the deliverable count.
    async fn drain(&self, id: u64) -> Result<usize, Error> {
        let recv = Kind::Socket
            .path(id)
            .join(&Path::parse("recv").expect("valid"));
        for _ in 0..self.limits.datagram_queue {
            match self.inner.value(&recv).await? {
                Some(datagram) => self.admit(id, datagram),
                None => break,
            }
        }
        Ok(self.queued(id))
    }

    fn queued(&self, id: u64) -> usize {
        self.lock().sockets.get(&id).map_or(0, |s| s.queue.len())
    }

    /// The next deliverable datagram of an ephemeral socket.
    async fn take(&self, id: u64) -> Result<Option<Value>, Error> {
        let recv = Kind::Socket
            .path(id)
            .join(&Path::parse("recv").expect("valid"));
        loop {
            let queued = self.lock().sockets.get_mut(&id).and_then(|socket| {
                let datagram = socket.queue.pop_front()?;
                socket.queue_bytes -= datagram_len(&datagram);
                Some(datagram)
            });
            if queued.is_some() {
                return Ok(queued);
            }
            match self.inner.value(&recv).await? {
                Some(datagram) => self.admit(id, datagram),
                None => return Ok(None),
            }
        }
    }

    /// An ephemeral socket's node, its `pending` the deliverable count.
    async fn filtered_node(&self, id: u64) -> Result<Option<Value>, Error> {
        let Some(Value::Map(mut node)) = self.inner.value(&Kind::Socket.path(id)).await? else {
            return Ok(None);
        };
        let pending = self.drain(id).await?;
        node.insert("pending".into(), count(pending));
        Ok(Some(Value::Map(node)))
    }

    /// Park until an ephemeral socket's queue (or any, for `None`) holds a
    /// datagram: what a non-parking read admitted while the inner socket's
    /// own readiness had nothing left to say.
    fn queue_ready(&self, id: Option<u64>) -> DetachedFuture<Option<Record>> {
        let (gate, state) = (self.gate.clone(), self.state.clone());
        Box::pin(async move {
            gate.wait_until(|| {
                let state = lock(&state);
                let held = match id {
                    Some(id) => state.sockets.get(&id).is_some_and(|s| !s.queue.is_empty()),
                    None => state.sockets.values().any(|s| !s.queue.is_empty()),
                };
                held.then_some(())
            })
            .await;
            Ok(Some(Record::parsed(Value::Null)))
        })
    }

    /// `udp/ready`, with ephemeral sockets listed by what they would
    /// deliver.
    async fn udp_lens(&self) -> Result<Ready, Error> {
        let mut ready = Lens::Udp.parse(
            self.inner
                .value(&Path::parse("udp/ready").expect("valid"))
                .await?,
        );
        let filtered: Vec<u64> = self.lock().sockets.keys().copied().collect();
        for id in filtered {
            let pending = self.drain(id).await?;
            if let Some(sockets) = ready.get_mut(Kind::Socket.section()) {
                sockets.remove(&id.to_string());
                if pending > 0 {
                    sockets.insert(id.to_string(), map([("pending", count(pending))]));
                }
            }
        }
        Ok(ready)
    }

    /// Park until `udp/ready` lists something: on the inner wait, and on
    /// the policy's own queues (filled by any read meanwhile).
    async fn udp_wait(&self) -> Result<Option<Value>, Error> {
        let wait = Path::parse("udp/ready/wait").expect("valid");
        loop {
            let ready = self.udp_lens().await?;
            if !ready_is_empty(&ready) {
                return Ok(Some(ready_value(ready)));
            }
            // Always raced with the policy's queues: an ephemeral socket
            // bound after this parked queues there too.
            let inner = self.inner.read(&wait);
            if first(inner, self.queue_ready(None)).await?.is_none() {
                // The inner provider serves no lens: only the queues.
                self.queue_ready(None).await?;
            }
        }
    }

    // ── Connections ─────────────────────────────────────────────────

    /// Connect the inner provider to `to` (an address the rules admitted);
    /// remember the connection. Its inner id.
    async fn open(
        &self,
        to: Endpoint,
        options: BTreeMap<String, Value>,
        shown: Option<String>,
    ) -> Result<u64, Error> {
        let request = Value::Map(BTreeMap::from([
            ("to".to_string(), Value::from(to.to_string())),
            ("options".to_string(), Value::Map(options)),
        ]));
        let opened = self
            .inner
            .write(&Path::parse("tcp/connect").expect("valid"), request)
            .await?;
        let id = Kind::Conn
            .id_of_path(&opened)
            .ok_or_else(|| Error::conflict("the inner provider answered no connection"))?;
        // The guest's own local port (reserved for the connection's life).
        let lease = self.ports.as_ref().and_then(EphemeralPorts::next);
        self.lock().outbound.insert(id, Outbound { lease, shown });
        Ok(id)
    }

    /// Move slot `k` on if its lookup is done (`done`: the addresses a
    /// parked lookup answered; otherwise probed): connect to the admitted
    /// address, or fail it.
    async fn advance(&self, k: u64, done: Option<Vec<String>>) {
        let p = match self.lock().slots.get(&k) {
            Some(Slot::Resolving(p)) if !p.starting => p.clone(),
            _ => return,
        };
        let addrs = match done {
            Some(addrs) => addrs,
            None => match self.probe(&p.request.to.host) {
                Lookup::Done(addrs) => addrs,
                // Tried again when the budget has room.
                Lookup::Pending | Lookup::Refused(_) => return,
            },
        };
        let chosen = self.rules.choose(&p.route, &addrs);
        let addr = match chosen {
            Ok(Some(addr)) => addr,
            Ok(None) | Err(_) => {
                let reason = if chosen.is_err() {
                    "denied"
                } else {
                    "unreachable"
                };
                self.change_slots(|state| {
                    if let Some(slot @ Slot::Resolving(_)) = state.slots.get_mut(&k) {
                        *slot = Slot::Failed(failed_node(&p, reason));
                    }
                });
                return;
            }
        };
        let claimed = self.change_slots(|state| match state.slots.get_mut(&k) {
            Some(Slot::Resolving(p)) if !p.starting => {
                p.starting = true;
                true
            }
            _ => false,
        });
        if !claimed {
            return;
        }
        // Dropped while it connects, the slot is not left claimed: it goes
        // back to resolving (to be advanced again), or live when the
        // connection was opened.
        let mut claim = Claim {
            view: self,
            k,
            opened: None,
        };
        let to = Endpoint::new(addr, p.request.to.port);
        let shown = Some(p.shown.host.clone()).filter(|host| !same_host(host, &to.host));
        let opened = self.open(to, p.request.options.clone(), shown).await;
        let id = match opened {
            Ok(id) => id,
            Err(_) => {
                claim.k = u64::MAX;
                self.change_slots(|state| {
                    if let Some(slot) = state.slots.get_mut(&k) {
                        *slot = Slot::Failed(failed_node(&p, "unreachable"));
                    }
                });
                return;
            }
        };
        claim.opened = Some(id);
        // Live at once, so nothing that interrupts what follows loses it.
        let live = claim.settle();
        if !live {
            // Closed while it connected.
            let _ = self.inner.write(&Kind::Conn.path(id), Value::Null).await;
            return;
        }
        if let Some(interest) = &p.interest {
            let _ = self
                .inner
                .write(
                    &conn_path(id, &Path::parse("interest").expect("valid")),
                    interest.clone(),
                )
                .await;
        }
    }

    /// Change the slots, and wake a parked `tcp/ready/wait` to re-read.
    fn change_slots<T>(&self, f: impl FnOnce(&mut PolicyState) -> T) -> T {
        let out = {
            let mut state = self.lock();
            let out = f(&mut state);
            state.slot_generation += 1;
            out
        };
        self.gate.notify();
        out
    }

    /// Resolves once the slots change after generation `seen`.
    fn slots_changed(&self, seen: u64) -> DetachedFuture<Option<Record>> {
        let (gate, state) = (self.gate.clone(), self.state.clone());
        Box::pin(async move {
            gate.wait_until(|| (lock(&state).slot_generation != seen).then_some(()))
                .await;
            Ok(Some(Record::parsed(Value::Null)))
        })
    }

    /// Advance every slot whose lookup is done.
    async fn advance_all(&self) {
        let resolving: Vec<u64> = self
            .lock()
            .slots
            .iter()
            .filter(|(_, slot)| matches!(slot, Slot::Resolving(p) if !p.starting))
            .map(|(k, _)| *k)
            .collect();
        for k in resolving {
            self.advance(k, None).await;
        }
    }

    /// `tcp/connect`: route and check the destination; a literal (or a
    /// name the inner provider knows now) connects at once, checked by
    /// address; a name being looked up is a slot, connecting.
    async fn connect(&self, value: Value) -> Result<Path, Error> {
        let request = ConnectRequest::from_value(&value)?;
        let route = self.rules.route(&request.to)?;
        if self.lock().conns_held() >= self.limits.conns {
            return Err(Error::resource_limit(format!(
                "connection budget of {} exhausted",
                self.limits.conns
            )));
        }
        let lookup = match parse_ip(&route.target.host) {
            Some(ip) => Lookup::Done(vec![ip.to_string()]),
            None => self.probe(&route.target.host),
        };
        match lookup {
            Lookup::Done(addrs) => match self.rules.choose(&route, &addrs)? {
                Some(addr) => {
                    let to = Endpoint::new(addr, request.to.port);
                    let shown = Some(request.to.host.clone()).filter(|h| !same_host(h, &to.host));
                    let id = self.open(to, request.options.clone(), shown).await?;
                    let guest = self
                        .lock()
                        .guest_conn(id)
                        .ok_or_else(|| Error::resource_limit("connection id space exhausted"))?;
                    Ok(Kind::Conn.path(guest))
                }
                None => {
                    let p = self.resolving(request, route);
                    Ok(self.hold(Slot::Failed(failed_node(&p, "unreachable"))))
                }
            },
            Lookup::Pending => {
                if self.lock().lookups() >= self.limits.lookups {
                    return Err(Error::resource_limit(format!(
                        "lookup budget of {} exhausted",
                        self.limits.lookups
                    )));
                }
                let p = self.resolving(request, route);
                Ok(self.hold(Slot::Resolving(p)))
            }
            Lookup::Refused(e) => Err(e),
        }
    }

    fn resolving(&self, request: ConnectRequest, route: Route) -> Resolving {
        let shown = request.to.clone();
        let mut request = request;
        request.to = route.target.clone();
        Resolving {
            request,
            shown,
            route,
            interest: None,
            starting: false,
        }
    }

    /// Hold a slot; the guest's handle path.
    fn hold(&self, slot: Slot) -> Path {
        let k = self.change_slots(|state| {
            let k = state.next_slot;
            state.next_slot += 1;
            state.slots.insert(k, slot);
            k
        });
        Kind::Conn.path(k * 2 + 1)
    }

    /// Read beneath a connection the guest holds.
    async fn conn_read(&self, guest: u64, rest: &Path) -> Result<Option<Value>, Error> {
        loop {
            let found = self.lock().conn_ref(guest);
            let k = match found {
                None => return Ok(None),
                Some(ConnRef::Inner(id)) => return self.inner_conn_read(id, rest).await,
                Some(ConnRef::Slot(k)) => k,
            };
            self.advance(k, None).await;
            let slot = self.lock().slots.get(&k).cloned();
            let sub: Vec<&str> = rest.iter().collect();
            match slot {
                None => return Ok(None),
                Some(Slot::Live(_)) => continue,
                Some(Slot::Failed(node)) => {
                    return match sub.as_slice() {
                        // Only the declared readiness paths, as the Engine.
                        ["ready", "read" | "write" | "both"] => Ok(Some(node)),
                        ["rx", ..] => Err(Error::conflict("connection failed")),
                        ["tx", ..] => {
                            Ok(action_read("tcp/conns/{id}/tx", &rest.slice(1, rest.len())))
                        }
                        ["shutdown", ..] => Ok(action_read(
                            "tcp/conns/{id}/shutdown",
                            &rest.slice(1, rest.len()),
                        )),
                        _ => Ok(node.get(rest).cloned()),
                    };
                }
                Some(Slot::Resolving(p)) => match sub.as_slice() {
                    ["ready", "read" | "write" | "both"] if p.starting => yield_now().await,
                    ["ready", "read" | "write" | "both"] => {
                        // Park on the lookup, then connect (or fail).
                        let done = self
                            .inner
                            .value(&resolve_path(&p.request.to.host, true))
                            .await?;
                        self.advance(k, Some(addrs_of(done.as_ref()))).await;
                    }
                    ["rx", max] => {
                        return match PathComponent::id_of(max) {
                            Some(n) if n > 0 => Ok(None),
                            _ => Err(Error::invalid_argument(format!(
                                "invalid read size '{max}'"
                            ))),
                        }
                    }
                    ["tx", ..] => {
                        return Ok(action_read("tcp/conns/{id}/tx", &rest.slice(1, rest.len())))
                    }
                    ["shutdown", ..] => {
                        return Ok(action_read(
                            "tcp/conns/{id}/shutdown",
                            &rest.slice(1, rest.len()),
                        ))
                    }
                    _ => return Ok(resolving_node(&p).get(rest).cloned()),
                },
            }
        }
    }

    /// Read beneath an inner connection: addresses rewritten.
    async fn inner_conn_read(&self, id: u64, rest: &Path) -> Result<Option<Value>, Error> {
        let sub: Vec<&str> = rest.iter().collect();
        match sub.as_slice() {
            [] | ["local"] | ["remote"] => {
                let node = self.inner.value(&Kind::Conn.path(id)).await?;
                Ok(node.and_then(|node| self.rewrite(Kind::Conn, id, node).get(rest).cloned()))
            }
            ["ready", ..] => Ok(self
                .inner
                .value(&conn_path(id, rest))
                .await?
                .map(|node| self.rewrite(Kind::Conn, id, node))),
            _ => self.inner.value(&conn_path(id, rest)).await,
        }
    }

    /// `tcp/conns`: the inner connections under the guest's ids, and the
    /// slots the policy holds.
    async fn conn_listing(&self) -> Result<Value, Error> {
        self.advance_all().await;
        let inner = self
            .inner
            .value(&Path::parse("tcp/conns").expect("valid"))
            .await?;
        let state = self.lock();
        let mut ids: Vec<u64> = match inner {
            Some(Value::Map(map)) => map
                .keys()
                .filter_map(|id| PathComponent::id_of(id))
                .filter_map(|id| state.guest_conn(id))
                .collect(),
            _ => Vec::new(),
        };
        ids.extend(
            state
                .slots
                .iter()
                .filter(|(_, slot)| !matches!(slot, Slot::Live(_)))
                .map(|(k, _)| k * 2 + 1),
        );
        ids.sort_unstable();
        Ok(Kind::Conn.listing(ids))
    }

    /// `tcp/ready` under the guest's ids: inner connections mapped, failed
    /// slots listed (unless their interest is `none`).
    async fn tcp_lens(&self) -> Result<Ready, Error> {
        self.advance_all().await;
        let inner = Lens::Tcp.parse(
            self.inner
                .value(&Path::parse("tcp/ready").expect("valid"))
                .await?,
        );
        let state = self.lock();
        let mut ready = Lens::Tcp.empty();
        for (section, entries) in inner {
            let out = ready.get_mut(section).expect("the lens's sections");
            for (id, entry) in entries {
                let id = match (section, PathComponent::id_of(&id)) {
                    (s, Some(id)) if s == Kind::Conn.section() => state.guest_conn(id),
                    (_, id) => id,
                };
                if let Some(id) = id {
                    out.insert(id.to_string(), entry);
                }
            }
        }
        let conns = ready.get_mut(Kind::Conn.section()).expect("conns");
        for (k, slot) in &state.slots {
            if let Slot::Failed(node) = slot {
                if node.get(&Path::parse("interest").expect("valid")) != Some(&Value::from("none"))
                {
                    conns.insert(
                        (k * 2 + 1).to_string(),
                        map([
                            ("state", Value::from("failed")),
                            ("readable", count(0)),
                            ("room", count(0)),
                        ]),
                    );
                }
            }
        }
        Ok(ready)
    }

    /// Park until `tcp/ready` lists something: on the inner wait, on the
    /// lookups of the connections the policy holds, and on its slots
    /// changing (a connect held after this parked brings a lookup to wait
    /// on, a slot moved by another read may be listed now).
    async fn tcp_wait(&self) -> Result<Option<Value>, Error> {
        let wait = Path::parse("tcp/ready/wait").expect("valid");
        // Whether the inner provider serves the lens: once it answers
        // absent, it is not asked again (it would answer at once).
        let mut inner_serves = true;
        loop {
            // Taken before the lens is read: a change after it wakes the
            // park below.
            let seen = self.lock().slot_generation;
            let ready = self.tcp_lens().await?;
            if !ready_is_empty(&ready) {
                return Ok(Some(ready_value(ready)));
            }
            let lookups: Vec<(u64, String)> = self
                .lock()
                .slots
                .iter()
                .filter_map(|(k, slot)| match slot {
                    Slot::Resolving(p) if !p.starting => Some((*k, p.request.to.host.clone())),
                    _ => None,
                })
                .collect();
            if !inner_serves && lookups.is_empty() && self.lock().slots.is_empty() {
                return Ok(None);
            }
            let mut futures = vec![self.slots_changed(seen)];
            futures.extend(
                lookups
                    .iter()
                    .map(|(_, host)| self.inner.read(&resolve_path(host, true))),
            );
            if inner_serves {
                futures.push(self.inner.read(&wait));
            }
            let inner_at = futures.len() - 1;
            match any(futures).await {
                (0, _) => {}
                (i, Ok(None)) if inner_serves && i == inner_at => inner_serves = false,
                (i, Err(e)) if inner_serves && i == inner_at => return Err(e),
                // The inner wait answered: re-read (a mapped lens never
                // drops what the inner one lists, but yield in case).
                (i, _) if inner_serves && i == inner_at => yield_now().await,
                (i, answer) => {
                    let node = answer
                        .ok()
                        .flatten()
                        .and_then(|record| record.into_value(&NoCodec).ok());
                    self.advance(lookups[i - 1].0, Some(addrs_of(node.as_ref())))
                        .await;
                }
            }
        }
    }

    /// Write beneath a connection the guest holds.
    async fn conn_write(
        &self,
        path: Path,
        guest: u64,
        rest: Path,
        value: Value,
    ) -> Result<Path, Error> {
        let found = self.lock().conn_ref(guest);
        let close = rest.is_empty() && value.is_null();
        let k = match found {
            None if close => return Ok(path),
            None => return Err(Error::not_found(path)),
            Some(ConnRef::Inner(id)) => {
                self.inner.write(&conn_path(id, &rest), value).await?;
                if close {
                    self.change_slots(|state| state.forget_conn(id));
                }
                return Ok(path);
            }
            Some(ConnRef::Slot(k)) => k,
        };
        let sub: Vec<&str> = rest.iter().collect();
        self.change_slots(|state| Self::slot_write(state, k, &path, &sub, value))
    }

    /// A write to slot `k` (see [`conn_write`](Self::conn_write)).
    fn slot_write(
        state: &mut PolicyState,
        k: u64,
        path: &Path,
        sub: &[&str],
        value: Value,
    ) -> Result<Path, Error> {
        let path = path.clone();
        let Some(slot) = state.slots.get_mut(&k) else {
            return Ok(path);
        };
        match (slot, sub) {
            (_, []) if value.is_null() => {
                state.slots.remove(&k);
                state.closed_slots = state.closed_slots.saturating_add(1);
                Ok(path)
            }
            (_, []) => Err(Error::conflict(format!(
                "{path} is a live handle; write null to close it"
            ))),
            (Slot::Resolving(p), ["interest"]) => {
                Interest::from_value(&value)?;
                p.interest = Some(value);
                Ok(path)
            }
            (Slot::Failed(Value::Map(node)), ["interest"]) => {
                Interest::from_value(&value)?;
                node.insert("interest".into(), value);
                Ok(path)
            }
            (Slot::Resolving(p), ["options", key]) => {
                let key = PathComponent::key_of(key).unwrap_or_default().into_owned();
                let checked = check_option(&key, &value)?;
                p.request.options.insert(key, checked);
                Ok(path)
            }
            (Slot::Resolving(_), ["tx"]) => {
                bytes_of(value, "tx")?;
                Err(Error::overloaded("connecting: no room yet"))
            }
            (Slot::Resolving(_), ["shutdown"]) => Err(Error::conflict(
                "cannot shut down a connection still connecting",
            )),
            (Slot::Failed(_), ["tx" | "shutdown" | "options", ..]) => {
                Err(Error::conflict("connection failed"))
            }
            _ => Err(match template_of(&path) {
                Some(_) => Error::permission_denied(format!("{path} is not writable")),
                None => Error::not_found(path),
            }),
        }
    }

    // ── Reads and writes ────────────────────────────────────────────

    async fn read(&self, path: Path) -> Result<Option<Value>, Error> {
        if let Some(refused) = unserved(&path) {
            return Err(refused);
        }
        let parts: Vec<&str> = path.iter().collect();
        match parts.as_slice() {
            // The guest's own view of its policy, with the inner
            // provider's links (a switch endpoint's) beside its own.
            // Only its links: the policy's own fields are authoritative
            // (what it enforces already narrows the inner provider's).
            ["policy", ..] => {
                let inner = self.inner.value(&path.slice(0, 1)).await?;
                let inner_links = inner
                    .as_ref()
                    .and_then(|node| node.get(&Path::parse("links").expect("valid")))
                    .cloned()
                    .map(|links| map([("links", links)]));
                let node = merge_policy(Some(self.rules.guest_view()), inner_links);
                return Ok(node.and_then(|node| node.get(&path.slice(1, path.len())).cloned()));
            }
            ["resolve"] => {
                // What the guest may look up, and the links.
                let mut names = match self.inner.value(&path).await? {
                    Some(Value::Map(names)) => names,
                    _ => BTreeMap::new(),
                };
                names.retain(|name, _| self.rules.may_resolve(name));
                for (name, target) in &self.rules.links {
                    if self.rules.is_reserved(name) {
                        continue;
                    }
                    // A link to a name lists once its lookup is done.
                    match self.resolve_link(target, false).await? {
                        Some(node) => names.insert(name.clone(), node),
                        None => names.remove(name),
                    };
                }
                return Ok(Some(Value::Map(names)));
            }
            ["resolve", name, ..] => {
                if let Some(name) = PathComponent::key_of(name) {
                    if self.rules.is_reserved(&name) {
                        return Err(denied(format!(
                            "resolving '{name}': another network's name"
                        )));
                    }
                    if let Some(target) = self.rules.link(&name) {
                        // A literal link is known at once; a named one is
                        // ready when its target's lookup is.
                        let ready = parts.len() == 3 && parts[2] == "ready";
                        let node = self.resolve_link(target, ready).await?;
                        if ready {
                            return Ok(node);
                        }
                        return Ok(
                            node.and_then(|node| node.get(&path.slice(2, path.len())).cloned())
                        );
                    }
                    // No name lookups the allowlist does not cover: a
                    // lookup is itself traffic the host makes.
                    if !self.rules.may_resolve(&name) {
                        return Err(denied(format!("resolving '{name}'")));
                    }
                }
            }
            _ => {}
        }
        if let Some((lens, rest)) = Lens::of(&path) {
            return match (lens, Lens::is_wait(&rest)) {
                (Lens::Udp, true) => self.udp_wait().await,
                (Lens::Tcp, true) => self.tcp_wait().await,
                (Lens::Udp, false) => Ok(ready_value(self.udp_lens().await?).get(&rest).cloned()),
                (Lens::Tcp, false) => Ok(ready_value(self.tcp_lens().await?).get(&rest).cloned()),
            };
        }
        let Some((kind, id, rest)) = handle_of(&path) else {
            return self.inner.value(&path).await;
        };
        let id = match (kind, id) {
            (Kind::Conn, None) => return self.conn_listing().await.map(Some),
            (Kind::Conn, Some(guest)) => return self.conn_read(guest, &rest).await,
            (_, None) => return self.inner.value(&path).await,
            (_, Some(id)) => id,
        };
        let filtered = kind == Kind::Socket && self.lock().sockets.contains_key(&id);
        let rewrite = |value: Value| self.rewrite(kind, id, value);
        let sub: Vec<&str> = rest.iter().collect();
        match sub.as_slice() {
            ["accept"] if kind == Kind::Listener => {
                let link = self.inner.value(&path).await?;
                let state = self.lock();
                Ok(link
                    .as_ref()
                    .and_then(|link| Kind::Conn.id_of_link(link))
                    .and_then(|conn| state.guest_conn(conn))
                    .map(|conn| Kind::Conn.link(conn)))
            }
            // An ephemeral socket's node counts only deliverable datagrams.
            [] | ["local"] | ["pending"] if filtered => Ok(self
                .filtered_node(id)
                .await?
                .and_then(|node| rewrite(node).get(&rest).cloned())),
            // The node and its address fields: read the node, rewrite, navigate.
            [] | ["local"] | ["remote"] => {
                let node = self.inner.value(&path.slice(0, 3)).await?;
                Ok(node.and_then(|node| rewrite(node).get(&rest).cloned()))
            }
            // An ephemeral socket takes datagrams only from where it sent.
            ["recv"] if filtered => Ok(self.take(id).await?.map(rewrite)),
            ["recv"] if kind == Kind::Socket => {
                let datagram = self.inner.value(&path).await?;
                if let Some(datagram) = &datagram {
                    self.lock().remember_peer(id, datagram);
                }
                Ok(datagram.map(rewrite))
            }
            // ...and is ready to receive only for one it would deliver:
            // one the inner socket brings, or one a read meanwhile queued.
            ["ready", "read"] if filtered => loop {
                if let Some(node) = self.filtered_node(id).await? {
                    if node.get(&Path::parse("pending").expect("valid")) != Some(&count(0)) {
                        return Ok(Some(rewrite(node)));
                    }
                }
                let inner = self.inner.read(&path);
                if first(inner, self.queue_ready(Some(id))).await?.is_none() {
                    return Ok(None);
                }
            },
            // Reads answering a whole node or datagram: rewrite the answer.
            ["ready", ..] | ["recv"] => Ok(self.inner.value(&path).await?.map(rewrite)),
            _ => self.inner.value(&path).await,
        }
    }

    async fn write(&self, path: Path, value: Value) -> Result<Path, Error> {
        if let Some(refused) = policy_write(&path) {
            return Err(refused);
        }
        let parts: Vec<&str> = path.iter().collect();
        let value = match parts.as_slice() {
            ["tcp", "connect"] => return self.connect(value).await,
            ["tcp", "listen"] => {
                let mut request = ListenRequest::from_value(&value)?;
                match self.rules.publish_tcp.get(&request.port) {
                    Some(host) => {
                        request.port = host.port;
                        request.addr = Some(host.host.clone());
                    }
                    // A declared `expose` bounds pass-through listens too
                    // (a port-0 listen asks for no port of its own).
                    None if self.rules.listen_unpublished
                        && (request.port == 0
                            || self
                                .rules
                                .expose
                                .as_ref()
                                .is_none_or(|e| e.contains(&request.port))) => {}
                    None => return Err(denied(format!("a listen on port {}", request.port))),
                }
                request.to_value()
            }
            ["udp", "bind"] => {
                let mut request = BindRequest::from_value(&value)?;
                self.warm_links();
                match self.rules.publish_udp.get(&request.port) {
                    Some(host) => {
                        let strict = self.rules.publish_udp_strict.contains(&request.port);
                        request.port = host.port;
                        request.addr = Some(host.host.clone());
                        let opened = self.inner.write(&path, request.to_value()).await?;
                        if let (true, Some(id)) = (strict, Kind::Socket.id_of_path(&opened)) {
                            self.lock().strict.insert(id);
                        }
                        return Ok(opened);
                    }
                    None if self.rules.listen_unpublished => {}
                    // Unpublished: an ephemeral inner port, shown to the
                    // guest as the port it asked for, answering only
                    // where it sends.
                    None => {
                        // The policy's own queue for it counts against
                        // the view's buffer budget.
                        let charge = self.budget.charge(self.limits.datagram_bytes)?;
                        let guest_port = (request.port != 0).then_some(request.port);
                        let ephemeral = BindRequest {
                            port: 0,
                            addr: None,
                        };
                        let opened = self.inner.write(&path, ephemeral.to_value()).await?;
                        if let Some(id) = Kind::Socket.id_of_path(&opened) {
                            self.lock().sockets.insert(
                                id,
                                Ephemeral {
                                    guest_port,
                                    _charge: Some(charge),
                                    ..Ephemeral::default()
                                },
                            );
                        }
                        return Ok(opened);
                    }
                }
                request.to_value()
            }
            ["udp", "sockets", id, "send"] => {
                let request = SendRequest::from_value(value)?;
                let socket = PathComponent::id_of(id);
                // A reply to a recent source of this socket is the flow it
                // received: admitted as it came, as a NAT keeps it.
                let reply = socket.is_some_and(|socket| {
                    let state = self.lock();
                    !state.strict.contains(&socket)
                        && state.peers.get(&socket).is_some_and(|peers| {
                            peers.iter().any(|peer| same_endpoint(peer, &request.to))
                        })
                });
                let addr = if reply {
                    request.to.host.clone()
                } else {
                    let route = self.rules.route(&request.to)?;
                    let addrs = match parse_ip(&route.target.host) {
                        Some(ip) => vec![ip.to_string()],
                        None => match self.probe(&route.target.host) {
                            Lookup::Done(addrs) => addrs,
                            // Still being looked up: dropped, as UDP drops.
                            Lookup::Pending => return Ok(path),
                            Lookup::Refused(e) => return Err(e),
                        },
                    };
                    match self.rules.choose(&route, &addrs)? {
                        Some(addr) => addr,
                        None => return Ok(path),
                    }
                };
                let to = Endpoint::new(addr, request.to.port);
                if let Some(socket) = socket {
                    if !same_host(&request.to.host, &to.host) {
                        self.lock()
                            .remember_name(socket, &to.host, &request.to.host);
                    }
                }
                let send = SendRequest {
                    to: to.clone(),
                    bytes: request.bytes,
                };
                let written = self.inner.write(&path, send.to_value()).await?;
                let mut state = self.lock();
                if let Some(ephemeral) = socket.and_then(|id| state.sockets.get_mut(&id)) {
                    if !ephemeral.sent.iter().any(|seen| same_endpoint(seen, &to)) {
                        if ephemeral.sent.len() >= SENT {
                            ephemeral.sent.pop_front();
                        }
                        ephemeral.sent.push_back(to);
                    }
                }
                return Ok(written);
            }
            ["udp", "sockets", id] if value.is_null() => {
                let written = self.inner.write(&path, value).await?;
                if let Some(id) = PathComponent::id_of(id) {
                    let mut state = self.lock();
                    state.sockets.remove(&id);
                    state.socket_names.remove(&id);
                    state.peers.remove(&id);
                    state.strict.remove(&id);
                }
                return Ok(written);
            }
            _ => value,
        };
        if let Some((Kind::Conn, Some(guest), rest)) = handle_of(&path) {
            return self.conn_write(path, guest, rest, value).await;
        }
        self.inner.write(&path, value).await
    }
}

impl<N: crate::Release> crate::Release for Policy<N> {
    fn release(&self) {
        self.inner.release();
        let mut state = lock(&self.state);
        state.sockets.clear();
        state.socket_names.clear();
        state.peers.clear();
        state.outbound.clear();
        let held = state
            .slots
            .values()
            .filter(|slot| !matches!(slot, Slot::Live(_)))
            .count() as u64;
        state.closed_slots = state.closed_slots.saturating_add(held);
        state.slots.clear();
        state.live_of.clear();
        state.strict.clear();
        state.slot_generation += 1;
        drop(state);
        self.gate.notify();
    }
}

impl<N: DetachedStore + Clone + Sync + 'static> Policy<N> {
    fn view(&self) -> View<N> {
        View {
            rules: self.rules.clone(),
            state: self.state.clone(),
            inner: Held::of(&self.inner, &Pinned::default()),
            gate: self.gate.clone(),
            ports: self.ports.clone(),
            limits: self.limits.clone(),
            budget: self.budget.clone(),
        }
    }
}

impl<N: DetachedStore + Clone + Sync + 'static> DetachedReader for Policy<N> {
    fn read_detached(&mut self, from: &Path) -> DetachedFuture<Option<Record>> {
        let (view, path) = (self.view(), from.clone());
        Box::pin(async move { Ok(view.read(path).await?.map(Record::parsed)) })
    }
}

impl<N: DetachedStore + Clone + Sync + 'static> DetachedWriter for Policy<N> {
    fn write_detached(&mut self, to: &Path, data: Record) -> DetachedFuture<Path> {
        let (view, path) = (self.view(), to.clone());
        Box::pin(async move {
            let value = data.into_value(&NoCodec)?;
            view.write(path, value).await
        })
    }
}

#[cfg(test)]
#[path = "policy_tests.rs"]
mod tests;
