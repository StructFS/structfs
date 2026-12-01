//! The profile's vocabulary: addresses, requests, connection options, the
//! path templates with their meta descriptors, the docs, and the skeleton
//! nodes (root, `tcp`, `udp`) every provider serves identically.

use std::collections::BTreeMap;
use std::fmt;

use structfs_core_store::{Error, Path, PathComponent, Reference, Value};

// ── Addresses ───────────────────────────────────────────────────────

/// A `host:port` pair as the profile spells it.
///
/// The host is a name (`web`, `localhost`) or an address literal; an IPv6
/// literal is bracketed when written with its port (`[::1]:80`). The crate
/// never interprets the host beyond that: providers decide what it names.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Endpoint {
    /// The host part, without brackets.
    pub host: String,
    /// The port.
    pub port: u16,
}

impl Endpoint {
    /// An endpoint from its parts.
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
        }
    }

    /// Parse `host:port` or `[v6]:port`. Malformed text (no port, an empty
    /// or unbracketed-IPv6 host, a port that is not a canonical decimal in
    /// `0..=65535`) is `InvalidArgument`.
    pub fn parse(text: &str) -> Result<Self, Error> {
        let invalid = || Error::invalid_argument(format!("malformed address '{text}'"));
        let (host, port) = if let Some(rest) = text.strip_prefix('[') {
            let (host, port) = rest.split_once("]:").ok_or_else(invalid)?;
            if !host.contains(':') {
                return Err(invalid());
            }
            (host, port)
        } else {
            let (host, port) = text.rsplit_once(':').ok_or_else(invalid)?;
            if host.contains(':') {
                return Err(invalid());
            }
            (host, port)
        };
        check_host(host).map_err(|_| invalid())?;
        let port = PathComponent::id_of(port)
            .and_then(|port| u16::try_from(port).ok())
            .ok_or_else(invalid)?;
        Ok(Self::new(host, port))
    }

    /// An endpoint from a request value: the text form, or `{host, port}`.
    pub fn from_value(value: &Value) -> Result<Self, Error> {
        match value {
            Value::String(text) => Self::parse(text),
            Value::Map(_) => {
                let fields = fields(value, &["host", "port"], "address")?;
                let host = match fields.get("host") {
                    Some(Value::String(host)) => host.clone(),
                    _ => return Err(Error::invalid_argument("address host must be a string")),
                };
                check_host(&host)?;
                let port = port_of(fields.get("port"), "address port")?
                    .ok_or_else(|| Error::invalid_argument("address port is required"))?;
                Ok(Self::new(host, port))
            }
            _ => Err(Error::invalid_argument(
                "an address is \"host:port\" or {host, port}",
            )),
        }
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.host.contains(':') {
            write!(f, "[{}]:{}", self.host, self.port)
        } else {
            write!(f, "{}:{}", self.host, self.port)
        }
    }
}

/// A host is non-empty and holds no whitespace, `/`, brackets or `@`.
pub(crate) fn check_host(host: &str) -> Result<(), Error> {
    let bad = |c: char| c.is_whitespace() || matches!(c, '/' | '[' | ']' | '@');
    if host.is_empty() || host.chars().any(bad) {
        return Err(Error::invalid_argument(format!("malformed host '{host}'")));
    }
    Ok(())
}

/// The wildcard spellings every provider understands.
pub(crate) const WILDCARD: [&str; 2] = ["0.0.0.0", "::"];

/// Whether `host` names the local machine itself, whichever machine that
/// is: `localhost` (and `*.localhost`), any loopback address (all of
/// `127.0.0.0/8`, `::1`, and their IPv4-mapped forms) or an unspecified one
/// (`0.0.0.0`, `::`, mapped too), brackets allowed.
///
/// These are a guest's own loopback: a [`Union`](crate::Union) keeps them on
/// its first side (the switch), and a [`Policy`](crate::Policy)'s wildcard
/// rules never match them, so they never reach a host edge by accident.
///
/// Every spelling a host resolver accepts counts: a trailing dot
/// (`localhost.`, `127.0.0.1.`), the legacy IPv4 forms (`127.1`,
/// `2130706433`, `0x7f.0.0.1`, `0177.0.0.1`: see [`parse_ip`]), and
/// IPv4-mapped and -compatible IPv6.
pub fn is_local_host(host: &str) -> bool {
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let host = host.trim_end_matches('.');
    let lower = host.to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") {
        return true;
    }
    parse_ip(host).is_some_and(is_local_ip)
}

/// Whether an address is loopback or unspecified, IPv4-mapped,
/// -compatible and NAT64-embedded IPv6 included.
pub(crate) fn is_local_ip(ip: std::net::IpAddr) -> bool {
    AddressClass::of(ip) == AddressClass::Local
}

/// What an address is, for admission: a [`Policy`](crate::Policy)'s
/// wildcard rules (`*`, `*.example.com`) admit only [`Global`](Self::Global)
/// addresses; an explicit name or CIDR rule admits
/// [`Private`](Self::Private) and [`Documentation`](Self::Documentation)
/// ones too; the special classes (link-local, metadata, multicast,
/// broadcast, reserved) only a rule naming that very address; and
/// [`Local`](Self::Local) is the guest's own loopback ([`is_local_host`]).
///
/// An IPv6 address embedding an IPv4 one (IPv4-mapped `::ffff:0:0/96`,
/// -compatible `::/96`, NAT64 `64:ff9b::/96` and `64:ff9b:1::/48`, 6to4
/// `2002::/16` when what it embeds is not global) is the class of what it
/// embeds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum AddressClass {
    /// Globally routable unicast.
    Global,
    /// RFC 1918 (`10/8`, `172.16/12`, `192.168/16`), CGNAT (`100.64/10`)
    /// and unique local IPv6 (`fc00::/7`).
    Private,
    /// Documentation and benchmarking ranges (`192.0.2/24`,
    /// `198.51.100/24`, `203.0.113/24`, `198.18/15`, `2001:db8::/32`,
    /// `3fff::/20`, `2001:2::/48`).
    Documentation,
    /// Link-local (`169.254/16`, `fe80::/10`).
    LinkLocal,
    /// A cloud metadata service (`169.254.169.254`, `fd00:ec2::254`,
    /// `100.100.100.200`, `168.63.129.16`).
    Metadata,
    /// Multicast (`224/4`, `ff00::/8`).
    Multicast,
    /// The limited broadcast address `255.255.255.255`.
    Broadcast,
    /// Other special-purpose space: `0/8`, `240/4`, `192.0.0/24`,
    /// `192.88.99/24`, `100::/64`, `2001::/32`, and IPv6 outside `2000::/3`.
    Reserved,
    /// Loopback or unspecified: the guest's own.
    Local,
}

impl AddressClass {
    /// The class of `ip`.
    pub fn of(ip: std::net::IpAddr) -> Self {
        match ip {
            std::net::IpAddr::V4(v4) => v4_class(v4),
            std::net::IpAddr::V6(v6) => v6_class(v6),
        }
    }

    /// The class's name: `global`, `private`, `documentation`,
    /// `link_local`, `metadata`, `multicast`, `broadcast`, `reserved`,
    /// `local`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Private => "private",
            Self::Documentation => "documentation",
            Self::LinkLocal => "link_local",
            Self::Metadata => "metadata",
            Self::Multicast => "multicast",
            Self::Broadcast => "broadcast",
            Self::Reserved => "reserved",
            Self::Local => "local",
        }
    }

    /// Whether a wildcard rule admits it: globally routable only.
    pub fn wildcard_admits(self) -> bool {
        self == Self::Global
    }

    /// Whether an explicit name or CIDR rule admits it: global, private or
    /// documentation.
    pub fn explicit_admits(self) -> bool {
        matches!(self, Self::Global | Self::Private | Self::Documentation)
    }
}

/// The IPv4 address an IPv6 one embeds, in the forms that route to it:
/// IPv4-mapped and -compatible, NAT64 (`64:ff9b::/96`, `64:ff9b:1::/48`)
/// and 6to4 (`2002::/16`).
#[cfg_attr(not(feature = "edge"), allow(dead_code))]
pub(crate) fn embedded_v4(ip: std::net::Ipv6Addr) -> Option<std::net::Ipv4Addr> {
    let s = ip.segments();
    let pair = |hi: u16, lo: u16| {
        std::net::Ipv4Addr::new((hi >> 8) as u8, hi as u8, (lo >> 8) as u8, lo as u8)
    };
    if let Some(v4) = ip.to_ipv4() {
        return Some(v4);
    }
    if (s[0], s[1]) == (0x64, 0xff9b) && (s[2..6] == [0; 4] || s[2] == 1) {
        return Some(pair(s[6], s[7]));
    }
    (s[0] == 0x2002).then(|| pair(s[1], s[2]))
}

fn v4_class(ip: std::net::Ipv4Addr) -> AddressClass {
    let [a, b, c, d] = ip.octets();
    let in_net = |net: [u8; 4], prefix: u32| {
        let mask = u32::MAX.checked_shl(32 - prefix).unwrap_or(0);
        u32::from(ip) & mask == u32::from_be_bytes(net) & mask
    };
    if ip.is_loopback() || ip.is_unspecified() {
        return AddressClass::Local;
    }
    if [
        [169, 254, 169, 254],
        [100, 100, 100, 200],
        [168, 63, 129, 16],
    ]
    .contains(&[a, b, c, d])
    {
        return AddressClass::Metadata;
    }
    if ip.is_broadcast() {
        return AddressClass::Broadcast;
    }
    if a == 0 || a >= 240 || in_net([192, 0, 0, 0], 24) || in_net([192, 88, 99, 0], 24) {
        return AddressClass::Reserved;
    }
    if in_net([169, 254, 0, 0], 16) {
        return AddressClass::LinkLocal;
    }
    if (224..240).contains(&a) {
        return AddressClass::Multicast;
    }
    if in_net([192, 0, 2, 0], 24)
        || in_net([198, 51, 100, 0], 24)
        || in_net([203, 0, 113, 0], 24)
        || in_net([198, 18, 0, 0], 15)
    {
        return AddressClass::Documentation;
    }
    if in_net([10, 0, 0, 0], 8)
        || in_net([172, 16, 0, 0], 12)
        || in_net([192, 168, 0, 0], 16)
        || in_net([100, 64, 0, 0], 10)
    {
        return AddressClass::Private;
    }
    AddressClass::Global
}

fn v6_class(ip: std::net::Ipv6Addr) -> AddressClass {
    let s = ip.segments();
    if ip.is_loopback() || ip.is_unspecified() {
        return AddressClass::Local;
    }
    let last =
        std::net::Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8);
    // Mapped (`::ffff:a.b.c.d`) and compatible (`::a.b.c.d`).
    if let Some(v4) = ip.to_ipv4() {
        return v4_class(v4);
    }
    // NAT64: `64:ff9b::/96` and the local-use `64:ff9b:1::/48`.
    if (s[0], s[1]) == (0x64, 0xff9b) && (s[2..6] == [0; 4] || s[2] == 1) {
        return v4_class(last);
    }
    if s[0] == 0x2002 {
        let embedded =
            std::net::Ipv4Addr::new((s[1] >> 8) as u8, s[1] as u8, (s[2] >> 8) as u8, s[2] as u8);
        return v4_class(embedded);
    }
    if ip == std::net::Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254) {
        return AddressClass::Metadata;
    }
    if s[0] >> 8 == 0xff {
        return AddressClass::Multicast;
    }
    if s[0] & 0xffc0 == 0xfe80 {
        return AddressClass::LinkLocal;
    }
    if s[0] & 0xfe00 == 0xfc00 {
        return AddressClass::Private;
    }
    if (s[0], s[1]) == (0x2001, 0xdb8)
        || (s[0] == 0x3fff && s[1] & 0xf000 == 0)
        || (s[0], s[1], s[2]) == (0x2001, 2, 0)
    {
        return AddressClass::Documentation;
    }
    if (s[0], s[1]) == (0x2001, 0) || (s[0] == 0x100 && s[1..4] == [0; 3]) {
        return AddressClass::Reserved;
    }
    if s[0] & 0xe000 != 0x2000 {
        return AddressClass::Reserved;
    }
    AddressClass::Global
}

/// Parse an address literal as a host resolver does: the standard forms
/// (brackets and one trailing dot allowed), and the legacy IPv4 forms of
/// `inet_aton` — one to four parts, each decimal, octal (`0` prefix) or
/// hex (`0x`), the last filling the remaining bytes (`127.1` is
/// `127.0.0.1`, `2130706433` is too). `None` for anything else (a name).
pub fn parse_ip(host: &str) -> Option<std::net::IpAddr> {
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let host = host.trim_end_matches('.');
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Some(ip);
    }
    let parts: Vec<&str> = host.split('.').collect();
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let number = |part: &str| -> Option<u64> {
        if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
            return (!hex.is_empty())
                .then(|| u64::from_str_radix(hex, 16).ok())
                .flatten();
        }
        if part.len() > 1 && part.starts_with('0') {
            return u64::from_str_radix(&part[1..], 8).ok();
        }
        (!part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            .then(|| part.parse().ok())
            .flatten()
    };
    let values: Vec<u64> = parts.iter().map(|p| number(p)).collect::<Option<_>>()?;
    let (last, head) = values.split_last()?;
    if head.iter().any(|v| *v > 255) || *last >= 1u64 << (8 * (4 - head.len())) {
        return None;
    }
    let address = head
        .iter()
        .enumerate()
        .fold(*last, |acc, (i, v)| acc | (v << (8 * (3 - i))));
    Some(std::net::IpAddr::V4(std::net::Ipv4Addr::from(
        address as u32,
    )))
}

// ── Request parsing ─────────────────────────────────────────────────

/// The map fields of a request, refusing any field not in `allowed`.
pub(crate) fn fields<'a>(
    value: &'a Value,
    allowed: &[&str],
    what: &str,
) -> Result<&'a BTreeMap<String, Value>, Error> {
    let Value::Map(map) = value else {
        return Err(Error::invalid_argument(format!("{what} expects a map")));
    };
    if let Some(unknown) = map.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(Error::invalid_argument(format!(
            "{what} has no field '{unknown}' (fields: {})",
            allowed.join(", ")
        )));
    }
    Ok(map)
}

/// A non-negative integer field, `None` when absent.
pub(crate) fn unsigned_of(value: Option<&Value>, what: &str) -> Result<Option<u64>, Error> {
    match value {
        None => Ok(None),
        Some(Value::Integer(n)) if *n >= 0 => Ok(Some(*n as u64)),
        Some(Value::Unsigned(n)) => Ok(Some(*n)),
        Some(_) => Err(Error::invalid_argument(format!(
            "{what} must be a non-negative integer"
        ))),
    }
}

/// A port field in `0..=65535`, `None` when absent.
pub(crate) fn port_of(value: Option<&Value>, what: &str) -> Result<Option<u16>, Error> {
    unsigned_of(value, what)?
        .map(|port| {
            u16::try_from(port)
                .map_err(|_| Error::invalid_argument(format!("{what} {port} is out of range")))
        })
        .transpose()
}

/// An optional host field.
fn host_field(value: Option<&Value>, what: &str) -> Result<Option<String>, Error> {
    match value {
        None => Ok(None),
        Some(Value::String(host)) => {
            check_host(host)?;
            Ok(Some(host.clone()))
        }
        Some(_) => Err(Error::invalid_argument(format!("{what} must be a string"))),
    }
}

/// Bytes from a payload: `Bytes`, or a string's UTF-8.
pub(crate) fn bytes_of(value: Value, what: &str) -> Result<Vec<u8>, Error> {
    match value {
        Value::Bytes(bytes) => Ok(bytes),
        Value::String(text) => Ok(text.into_bytes()),
        _ => Err(Error::invalid_argument(format!(
            "{what} expects Bytes (or a string)"
        ))),
    }
}

/// `write tcp/listen {port, addr?, backlog?}`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ListenRequest {
    /// The port; 0 asks the provider for a free one.
    pub port: u16,
    /// The local address to listen on; absent is every address.
    pub addr: Option<String>,
    /// Pending connections held for `accept`; absent is the provider limit.
    pub backlog: Option<usize>,
}

impl ListenRequest {
    /// Parse a listen request. Unknown fields, a port outside `0..=65535`,
    /// a malformed address and a zero backlog are `InvalidArgument`.
    pub fn from_value(value: &Value) -> Result<Self, Error> {
        let map = fields(value, &["port", "addr", "backlog"], "listen")?;
        let port = port_of(map.get("port"), "listen port")?
            .ok_or_else(|| Error::invalid_argument("listen needs a port"))?;
        let addr = host_field(map.get("addr"), "listen addr")?;
        let backlog = match unsigned_of(map.get("backlog"), "listen backlog")? {
            Some(0) => return Err(Error::invalid_argument("listen backlog must be positive")),
            Some(n) => Some(usize::try_from(n).unwrap_or(usize::MAX)),
            None => None,
        };
        Ok(Self {
            port,
            addr,
            backlog,
        })
    }

    /// The request as a value (what a combinator forwards).
    pub fn to_value(&self) -> Value {
        let mut map = BTreeMap::from([("port".to_string(), Value::from(self.port as i64))]);
        if let Some(addr) = &self.addr {
            map.insert("addr".into(), Value::from(addr.as_str()));
        }
        if let Some(backlog) = self.backlog {
            map.insert("backlog".into(), count(backlog));
        }
        Value::Map(map)
    }
}

/// `write udp/bind {port, addr?}`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct BindRequest {
    /// The port; 0 asks the provider for a free one.
    pub port: u16,
    /// The local address to bind; absent is every address.
    pub addr: Option<String>,
}

impl BindRequest {
    /// Parse a bind request (the rules of [`ListenRequest::from_value`]).
    pub fn from_value(value: &Value) -> Result<Self, Error> {
        let map = fields(value, &["port", "addr"], "bind")?;
        let port = port_of(map.get("port"), "bind port")?
            .ok_or_else(|| Error::invalid_argument("bind needs a port"))?;
        let addr = host_field(map.get("addr"), "bind addr")?;
        Ok(Self { port, addr })
    }

    /// The request as a value.
    pub fn to_value(&self) -> Value {
        let mut map = BTreeMap::from([("port".to_string(), Value::from(self.port as i64))]);
        if let Some(addr) = &self.addr {
            map.insert("addr".into(), Value::from(addr.as_str()));
        }
        Value::Map(map)
    }
}

/// `write tcp/connect {to, options?}`.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct ConnectRequest {
    /// Where to connect; port 0 is `InvalidArgument`.
    pub to: Endpoint,
    /// Connection options, validated (see [`OPTIONS`]).
    pub options: BTreeMap<String, Value>,
}

impl ConnectRequest {
    /// Parse a connect request.
    pub fn from_value(value: &Value) -> Result<Self, Error> {
        let map = fields(value, &["to", "options"], "connect")?;
        let to = Endpoint::from_value(
            map.get("to")
                .ok_or_else(|| Error::invalid_argument("connect needs a 'to' address"))?,
        )?;
        if to.port == 0 {
            return Err(Error::invalid_argument("cannot connect to port 0"));
        }
        let mut options = default_options();
        match map.get("options") {
            None => {}
            Some(Value::Map(given)) => {
                for (key, value) in given {
                    options.insert(key.clone(), check_option(key, value)?);
                }
            }
            Some(_) => return Err(Error::invalid_argument("connect options must be a map")),
        }
        Ok(Self { to, options })
    }

    /// The request as a value, with `to` in its text form.
    pub fn to_value(&self) -> Value {
        Value::Map(BTreeMap::from([
            ("to".to_string(), Value::from(self.to.to_string())),
            ("options".to_string(), Value::Map(self.options.clone())),
        ]))
    }
}

/// `write udp/sockets/{id}/send {to, bytes}`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SendRequest {
    /// The destination; port 0 is `InvalidArgument`.
    pub to: Endpoint,
    /// The datagram, at most [`MAX_DATAGRAM`] bytes.
    pub bytes: Vec<u8>,
}

/// The largest datagram `send` accepts (the IPv4 UDP payload limit).
pub const MAX_DATAGRAM: usize = 65_507;

impl SendRequest {
    /// Parse a send request; a datagram over [`MAX_DATAGRAM`] is
    /// `InvalidArgument`.
    pub fn from_value(value: Value) -> Result<Self, Error> {
        fields(&value, &["to", "bytes"], "send")?;
        let Value::Map(mut map) = value else {
            unreachable!("fields checked the map")
        };
        let to = Endpoint::from_value(
            &map.remove("to")
                .ok_or_else(|| Error::invalid_argument("send needs a 'to' address"))?,
        )?;
        if to.port == 0 {
            return Err(Error::invalid_argument("cannot send to port 0"));
        }
        let bytes = bytes_of(
            map.remove("bytes")
                .ok_or_else(|| Error::invalid_argument("send needs bytes"))?,
            "send bytes",
        )?;
        if bytes.len() > MAX_DATAGRAM {
            return Err(Error::invalid_argument(format!(
                "a datagram is at most {MAX_DATAGRAM} bytes"
            )));
        }
        Ok(Self { to, bytes })
    }

    /// The request as a value.
    pub fn to_value(&self) -> Value {
        Value::Map(BTreeMap::from([
            ("to".to_string(), Value::from(self.to.to_string())),
            ("bytes".to_string(), Value::Bytes(self.bytes.clone())),
        ]))
    }
}

// ── Connection options ──────────────────────────────────────────────

/// The connection options: `(key, accepted values, default)`.
///
/// `nodelay` and `keepalive` are booleans, `rcvbuf` and `sndbuf` byte
/// counts in `1..=`[`MAX_SOCKET_BUFFER`], `linger` Null (off) or seconds in `0..=`[`MAX_LINGER`]. Any
/// other key is `InvalidArgument`, as is a value of the wrong shape.
pub const OPTIONS: [(&str, &str); 5] = [
    ("nodelay", "boolean: disable Nagle's algorithm"),
    ("keepalive", "boolean: send keepalive probes"),
    ("rcvbuf", "integer in 1..=4194304: receive buffer bytes"),
    ("sndbuf", "integer in 1..=4194304: send buffer bytes"),
    (
        "linger",
        "null or an integer in 0..=5: seconds close may linger",
    ),
];

/// The longest `linger` an option may ask for, in seconds: a lingering
/// close holds a host thread for up to this long.
pub const MAX_LINGER: u64 = 5;

/// The largest `rcvbuf` or `sndbuf` an option may ask for, in bytes (4
/// MiB): kernel buffers are the host's memory, charged to the view's
/// buffer budget.
pub const MAX_SOCKET_BUFFER: u64 = 4 << 20;

/// The options a connection starts with.
pub(crate) fn default_options() -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("nodelay".to_string(), Value::Bool(false)),
        ("keepalive".to_string(), Value::Bool(false)),
        ("rcvbuf".to_string(), Value::Integer(65_536)),
        ("sndbuf".to_string(), Value::Integer(65_536)),
        ("linger".to_string(), Value::Null),
    ])
}

/// Validate one option, returning its normalized value.
pub(crate) fn check_option(key: &str, value: &Value) -> Result<Value, Error> {
    let bad = || Error::invalid_argument(format!("bad value for option '{key}': {value:?}"));
    match key {
        "nodelay" | "keepalive" => match value {
            Value::Bool(_) => Ok(value.clone()),
            _ => Err(bad()),
        },
        "rcvbuf" | "sndbuf" => match unsigned_of(Some(value), key) {
            Ok(Some(n)) if n > 0 && n <= MAX_SOCKET_BUFFER => Ok(Value::Integer(n as i64)),
            Ok(Some(n)) if n > 0 => Err(Error::invalid_argument(format!(
                "{key} of {n} bytes is beyond the cap of {MAX_SOCKET_BUFFER}"
            ))),
            _ => Err(bad()),
        },
        "linger" => match value {
            Value::Null => Ok(Value::Null),
            _ => match unsigned_of(Some(value), key) {
                Ok(Some(n)) if n <= MAX_LINGER => Ok(Value::Integer(n as i64)),
                Ok(Some(n)) => Err(Error::invalid_argument(format!(
                    "linger of {n} seconds is beyond the cap of {MAX_LINGER}"
                ))),
                _ => Err(bad()),
            },
        },
        _ => Err(Error::invalid_argument(format!(
            "unknown option '{key}' (options: nodelay, keepalive, rcvbuf, sndbuf, linger)"
        ))),
    }
}

// ── Value helpers ───────────────────────────────────────────────────

/// A count as the profile serves it.
pub(crate) fn count(n: usize) -> Value {
    Value::Integer(i64::try_from(n).unwrap_or(i64::MAX))
}

/// A map from `(key, value)` pairs.
pub(crate) fn map<const N: usize>(entries: [(&str, Value); N]) -> Value {
    Value::Map(
        entries
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect(),
    )
}

fn type_name(name: &str) -> Value {
    map([("name", Value::from(name))])
}

/// A link to `path` typed `type_name`.
pub(crate) fn link(path: impl Into<String>, type_name: &str) -> Value {
    Reference::with_type(path, type_name).to_value()
}

/// The three handle collections and the type each lists its handles as.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Kind {
    Listener,
    Conn,
    Socket,
}

impl Kind {
    /// The collection path: `tcp/listeners`, `tcp/conns`, `udp/sockets`.
    pub(crate) fn collection(self) -> &'static str {
        match self {
            Kind::Listener => "tcp/listeners",
            Kind::Conn => "tcp/conns",
            Kind::Socket => "udp/sockets",
        }
    }

    fn type_name(self) -> &'static str {
        match self {
            Kind::Listener => "listener",
            Kind::Conn => "connection",
            Kind::Socket => "socket",
        }
    }

    /// The handle path for `id`.
    pub(crate) fn path(self, id: u64) -> Path {
        Path::parse(&format!("{}/{id}", self.collection())).expect("handle paths are valid")
    }

    /// A link to handle `id`.
    pub(crate) fn link(self, id: u64) -> Value {
        link(format!("{}/{id}", self.collection()), self.type_name())
    }

    /// A collection listing: id → Reference.
    pub(crate) fn listing(self, ids: impl IntoIterator<Item = u64>) -> Value {
        Value::Map(
            ids.into_iter()
                .map(|id| (id.to_string(), self.link(id)))
                .collect(),
        )
    }

    /// The id a handle link (`tcp/conns/3`) names, if it is one of this kind.
    pub(crate) fn id_of_link(self, value: &Value) -> Option<u64> {
        let reference = Reference::from_value(value)?;
        let id = reference
            .path
            .strip_prefix(self.collection())?
            .strip_prefix('/')?;
        PathComponent::id_of(id)
    }

    /// The section of the aggregate lens that lists this kind:
    /// `tcp/ready/{conns,listeners}`, `udp/ready/sockets`.
    pub(crate) fn section(self) -> &'static str {
        match self {
            Kind::Listener => "listeners",
            Kind::Conn => "conns",
            Kind::Socket => "sockets",
        }
    }

    /// The id a write's result path (`tcp/conns/3`) names.
    pub(crate) fn id_of_path(self, path: &Path) -> Option<u64> {
        let collection = Path::parse(self.collection()).expect("collections are valid");
        let rest = path.strip_prefix(&collection)?;
        (rest.len() == 1)
            .then(|| PathComponent::id_of(&rest[0]))
            .flatten()
    }
}

// ── The aggregate readiness lenses ──────────────────────────────────

/// One aggregate readiness lens: `tcp/ready` (connections and listeners)
/// or `udp/ready` (sockets).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lens {
    Tcp,
    Udp,
}

/// An aggregate lens: section (`conns`, ...) → id → entry.
pub(crate) type Ready = BTreeMap<&'static str, BTreeMap<String, Value>>;

impl Lens {
    /// Split a lens path: the lens and the path beneath `ready`.
    pub(crate) fn of(path: &Path) -> Option<(Self, Path)> {
        let mut parts = path.iter();
        let lens = match (parts.next(), parts.next()) {
            (Some("tcp"), Some("ready")) => Self::Tcp,
            (Some("udp"), Some("ready")) => Self::Udp,
            _ => return None,
        };
        Some((lens, path.slice(2, path.len())))
    }

    /// Whether `rest` (beneath `ready`) is the lens's parking `wait`.
    pub(crate) fn is_wait(rest: &Path) -> bool {
        rest.len() == 1 && rest.iter().next() == Some("wait")
    }

    /// The lens path, `tcp/ready` or `udp/ready`.
    pub(crate) fn path(self) -> &'static str {
        match self {
            Lens::Tcp => "tcp/ready",
            Lens::Udp => "udp/ready",
        }
    }

    /// The kinds the lens lists.
    pub(crate) fn kinds(self) -> &'static [Kind] {
        match self {
            Lens::Tcp => &[Kind::Conn, Kind::Listener],
            Lens::Udp => &[Kind::Socket],
        }
    }

    /// The lens with every section empty.
    pub(crate) fn empty(self) -> Ready {
        self.kinds()
            .iter()
            .map(|kind| (kind.section(), BTreeMap::new()))
            .collect()
    }

    /// The lens from a value a provider answered (sections it lacks are
    /// empty; anything malformed reads as nothing ready).
    pub(crate) fn parse(self, value: Option<Value>) -> Ready {
        let mut ready = self.empty();
        if let Some(Value::Map(mut sections)) = value {
            for (section, entries) in ready.iter_mut() {
                if let Some(Value::Map(found)) = sections.remove(*section) {
                    *entries = found;
                }
            }
        }
        ready
    }
}

/// Whether nothing is ready.
pub(crate) fn ready_is_empty(ready: &Ready) -> bool {
    ready.values().all(BTreeMap::is_empty)
}

/// The lens as it is served.
pub(crate) fn ready_value(ready: Ready) -> Value {
    Value::Map(
        ready
            .into_iter()
            .map(|(section, entries)| (section.to_string(), Value::Map(entries)))
            .collect(),
    )
}

/// The `pending` count of a lens or node entry (0 when absent).
pub(crate) fn pending_of(entry: Option<&Value>) -> u64 {
    match entry {
        Some(Value::Map(map)) => match map.get("pending") {
            Some(Value::Integer(n)) => (*n).max(0) as u64,
            Some(Value::Unsigned(n)) => *n,
            _ => 0,
        },
        _ => 0,
    }
}

// ── Templates, meta descriptors and docs ────────────────────────────

/// What a path's characteristic operation is, for recording: an `input` is
/// read from the outside world (its value is what a replay must supply), an
/// `effect` acts on it (its acknowledgement is recorded; the payload is
/// optional).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// Data the world supplies: accept, rx, recv, resolve, interfaces,
    /// policy, every node (closing one is a Null write to it, recorded as
    /// an `input` write: its acknowledgement and payload digest).
    Input,
    /// An action on the world: listen, connect, bind, tx, send, shutdown.
    Effect,
    /// Looking without touching, outside any recording: the host's
    /// [`Observer`](crate::Observer). No path of the profile is one.
    Observation,
}

impl Class {
    /// The name the descriptor serves.
    pub fn as_str(self) -> &'static str {
        match self {
            Class::Input => "input",
            Class::Effect => "effect",
            Class::Observation => "observation",
        }
    }
}

/// One path template of the profile and its descriptor.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct Template {
    /// The path, with `{id}`, `{max}`, `{name}` and `{key}` placeholders.
    pub path: &'static str,
    /// A read is served (an action path reads as its descriptor).
    pub readable: bool,
    /// A write is accepted.
    pub writable: bool,
    /// A read may park (only `ready` paths).
    pub blocking: bool,
    /// A read takes something away (accept, rx, recv).
    pub consuming: bool,
    /// Input or effect.
    pub class: Class,
    /// One line on what the path does.
    pub description: &'static str,
    /// For action paths: what a write accepts (field → description), or a
    /// single `("", shape)` entry for a non-map payload.
    pub accepts: &'static [(&'static str, &'static str)],
    /// For actions that open a handle: the handle path returned.
    pub returns: Option<&'static str>,
}

const fn node(path: &'static str, writable: bool, description: &'static str) -> Template {
    Template {
        path,
        readable: true,
        writable,
        blocking: false,
        consuming: false,
        class: Class::Input,
        description,
        accepts: &[],
        returns: None,
    }
}

const fn consuming(path: &'static str, description: &'static str) -> Template {
    Template {
        consuming: true,
        ..node(path, false, description)
    }
}

const fn ready(path: &'static str, description: &'static str) -> Template {
    Template {
        blocking: true,
        ..node(path, false, description)
    }
}

const fn action(
    path: &'static str,
    description: &'static str,
    accepts: &'static [(&'static str, &'static str)],
    returns: Option<&'static str>,
) -> Template {
    Template {
        path,
        readable: true,
        writable: true,
        blocking: false,
        consuming: false,
        class: Class::Effect,
        description,
        accepts,
        returns,
    }
}

/// Every path of the profile.
pub const TEMPLATES: &[Template] = &[
    node(
        "interfaces",
        false,
        "Interfaces: {name -> {addrs, mtu, up}}",
    ),
    node(
        "resolve",
        false,
        "Statically known names: {name -> {addrs}}",
    ),
    node(
        "resolve/{name}",
        false,
        "Resolve a name: {addrs}; absent when unknown or while a lookup is pending \
         (reading starts one); never parks",
    ),
    ready(
        "resolve/{name}/ready",
        "Park until a lookup of name is done (then resolve/{name} answers)",
    ),
    node(
        "tcp",
        false,
        "TCP: listen, connect, listeners, conns, ready",
    ),
    action(
        "tcp/listen",
        "Listen: write {port, addr?, backlog?}, returns tcp/listeners/{id}",
        &[
            ("port", "integer 0..=65535, required; 0 picks a free port"),
            (
                "addr",
                "string, optional: local address (default: every address)",
            ),
            (
                "backlog",
                "positive integer, optional: pending connections held",
            ),
        ],
        Some("tcp/listeners/{id}"),
    ),
    action(
        "tcp/connect",
        "Connect (non-blocking): write {to, options?}, returns tcp/conns/{id}",
        &[
            ("to", "\"host:port\" or {host, port}, required"),
            ("options", "map, optional: initial connection options"),
        ],
        Some("tcp/conns/{id}"),
    ),
    node(
        "tcp/ready",
        false,
        "Ready handles, never parking: {conns: {id -> {state, readable, room}}, \
         listeners: {id -> {state, pending}}} — each connection whose interest is met, \
         each listener with an accept pending",
    ),
    ready(
        "tcp/ready/wait",
        "Park until tcp/ready lists something; answers it",
    ),
    node("tcp/listeners", false, "Listeners: {id -> Reference}"),
    node(
        "tcp/listeners/{id}",
        true,
        "Listener: {state, local, published, pending}; write null to close",
    ),
    consuming(
        "tcp/listeners/{id}/accept",
        "Accept: a Reference to tcp/conns/{c}, or absent; never parks",
    ),
    ready(
        "tcp/listeners/{id}/ready",
        "Park until accept would succeed",
    ),
    node("tcp/conns", false, "Connections: {id -> Reference}"),
    node(
        "tcp/conns/{id}",
        true,
        "Connection: {state, local?, remote, readable, room, options, interest, reason?}; \
         write null to close",
    ),
    consuming(
        "tcp/conns/{id}/rx/{max}",
        "Receive at most max bytes; empty is EOF, absent is nothing yet; never parks",
    ),
    action(
        "tcp/conns/{id}/tx",
        "Transmit: the whole chunk or nothing (Overloaded beyond room)",
        &[("", "bytes (or a string's UTF-8)")],
        None,
    ),
    action(
        "tcp/conns/{id}/shutdown",
        "Half-close transmit: write null",
        &[("", "null")],
        None,
    ),
    ready(
        "tcp/conns/{id}/ready/read",
        "Park until rx has bytes or EOF",
    ),
    ready(
        "tcp/conns/{id}/ready/write",
        "Park until tx has room (fires when a connect completes)",
    ),
    ready(
        "tcp/conns/{id}/ready/both",
        "Park until read or write is ready",
    ),
    node("tcp/conns/{id}/options", false, "Connection options"),
    node(
        "tcp/conns/{id}/options/{key}",
        true,
        "One option: nodelay, keepalive, rcvbuf, sndbuf, linger",
    ),
    node(
        "tcp/conns/{id}/interest",
        true,
        "What tcp/ready lists the connection for: read, write, both or none \
         (accepted: read; connecting: write until first used once open, then read)",
    ),
    node("udp", false, "UDP: bind, sockets, ready"),
    action(
        "udp/bind",
        "Bind: write {port, addr?}, returns udp/sockets/{id}",
        &[
            ("port", "integer 0..=65535, required; 0 picks a free port"),
            (
                "addr",
                "string, optional: local address (default: every address)",
            ),
        ],
        Some("udp/sockets/{id}"),
    ),
    node(
        "udp/ready",
        false,
        "Ready sockets, never parking: {sockets: {id -> {pending}}} — each socket \
         with a datagram to receive",
    ),
    ready(
        "udp/ready/wait",
        "Park until udp/ready lists something; answers it",
    ),
    node("udp/sockets", false, "Sockets: {id -> Reference}"),
    node(
        "udp/sockets/{id}",
        true,
        "Socket: {local, pending}; write null to close",
    ),
    consuming(
        "udp/sockets/{id}/recv",
        "Receive one datagram: {from, bytes}, or absent; never parks",
    ),
    action(
        "udp/sockets/{id}/send",
        "Send one datagram: write {to, bytes}",
        &[
            ("to", "\"host:port\" or {host, port}, required"),
            ("bytes", "bytes (or a string's UTF-8), required"),
        ],
        None,
    ),
    ready(
        "udp/sockets/{id}/ready/read",
        "Park until recv has a datagram",
    ),
    ready("udp/sockets/{id}/ready/write", "Park until send has room"),
    node(
        "policy",
        false,
        "The effective policy, read-only, in the guest's own terms: {links: {name -> true}, \
         allow: [host:port patterns], tcp: {port -> {published}}, udp: {port -> {published, \
         replies}}, allow_unpublished}; a field a provider does not serve is a restriction \
         it does not impose",
    ),
    node("docs", false, "This documentation"),
    node(
        "meta",
        false,
        "Path descriptors: {readable, writable, blocking, consuming, class, template, \
         description}; actions add accepts (and returns)",
    ),
];

/// The keys a descriptor may hold.
pub(crate) const DESCRIPTOR_FIELDS: [&str; 10] = [
    "readable",
    "writable",
    "blocking",
    "consuming",
    "class",
    "template",
    "description",
    "accepts",
    "returns",
    "type",
];

impl Template {
    /// The descriptor a `meta` read serves for this template. It names its
    /// `template`: every concrete path the template matches has this
    /// descriptor, so a runtime may cache it for them (`docs/patterns/meta.md`).
    pub fn descriptor(&self) -> Value {
        let mut map = BTreeMap::from([
            ("readable".to_string(), Value::Bool(self.readable)),
            ("writable".to_string(), Value::Bool(self.writable)),
            ("blocking".to_string(), Value::Bool(self.blocking)),
            ("consuming".to_string(), Value::Bool(self.consuming)),
            ("class".to_string(), Value::from(self.class.as_str())),
            ("template".to_string(), Value::from(self.path)),
            ("description".to_string(), Value::from(self.description)),
        ]);
        if let [("", shape)] = self.accepts {
            map.insert("accepts".into(), Value::from(*shape));
        } else if !self.accepts.is_empty() {
            map.insert(
                "accepts".into(),
                Value::Map(
                    self.accepts
                        .iter()
                        .map(|(field, doc)| (field.to_string(), Value::from(*doc)))
                        .collect(),
                ),
            );
        }
        if let Some(returns) = self.returns {
            map.insert("returns".into(), Value::from(returns));
            map.insert("type".into(), type_name("action"));
        }
        Value::Map(map)
    }

    /// Whether concrete components match this template. `{id}` and `{max}`
    /// take canonical decimals, `{key}` the option names, and `{name}` any
    /// component — but a descriptor field name when `{name}` ends the
    /// template, so beneath `meta/resolve` the descriptor's own fields read
    /// back (`meta/resolve/blocking`) while `resolve/type/ready` is still
    /// `resolve/{name}/ready`.
    pub(crate) fn matches(&self, parts: &[&str]) -> bool {
        let template: Vec<&str> = self.path.split('/').collect();
        let last = template.len().saturating_sub(1);
        template.len() == parts.len()
            && template
                .iter()
                .zip(parts)
                .enumerate()
                .all(|(i, (t, p))| match *t {
                    "{id}" | "{max}" => PathComponent::id_of(p).is_some(),
                    "{key}" => OPTIONS.iter().any(|(key, _)| key == p),
                    "{name}" => i != last || !DESCRIPTOR_FIELDS.contains(p),
                    literal => literal == *p,
                })
    }
}

/// The template a concrete path matches, if any.
pub fn template_of(path: &Path) -> Option<&'static Template> {
    let parts: Vec<&str> = path.iter().collect();
    TEMPLATES.iter().find(|t| t.matches(&parts))
}

/// The nodes of a fixed shape, and the value fields each holds besides the
/// templates beneath it (none: its children are exactly those templates;
/// the root is one such too). A child of one that is neither a template
/// nor one of its fields is not a path of the profile, so a misspelling
/// (`tcp/ready/waits`, `tcp/listeners/3/accpet`) is refused. Beneath a
/// field, and below every node not listed here (`interfaces`, `policy`,
/// `docs`, `meta`, an action's descriptor), a path reads inside the
/// node's value (`tcp/conns/3/state`, `tcp/ready/conns/3/room`).
pub const FIXED_NODES: &[(&str, &[&str])] = &[
    ("tcp", &[]),
    ("udp", &[]),
    ("tcp/listeners", &[]),
    ("tcp/conns", &[]),
    ("udp/sockets", &[]),
    ("tcp/conns/{id}/options", &[]),
    ("tcp/ready", &["conns", "listeners"]),
    ("udp/ready", &["sockets"]),
    (
        "tcp/conns/{id}",
        &["state", "local", "remote", "readable", "room", "reason"],
    ),
    (
        "tcp/listeners/{id}",
        &["state", "local", "published", "pending"],
    ),
    // `state` only on a socket a seek handoff lost (`Resume`).
    ("udp/sockets/{id}", &["state", "local", "pending"]),
    ("resolve/{name}", &["addrs"]),
];

/// Whether a component has the shape of a template component: any
/// component fills `{id}`, `{max}` and `{name}` (a non-canonical id names
/// nothing, and a bad read size is refused by the read itself), an option
/// name fills `{key}`.
fn shapes(template: &str, part: &str) -> bool {
    match template {
        "{id}" | "{max}" | "{name}" => true,
        "{key}" => OPTIONS.iter().any(|(key, _)| *key == part),
        literal => literal == part,
    }
}

/// Whether `parts` are a whole template's shape (`whole`), or a prefix of
/// one.
fn shaped(template: &Template, parts: &[&str], whole: bool) -> bool {
    let components: Vec<&str> = template.path.split('/').collect();
    let fits = if whole {
        components.len() == parts.len()
    } else {
        components.len() > parts.len()
    };
    fits && components.iter().zip(parts).all(|(t, p)| shapes(t, p))
}

/// Refuse an operation on a path the profile does not serve: `None` when
/// it is one, the `InvalidArgument` to answer when it is not. Reads and
/// writes alike are refused by it (a write's `NotFound` is kept for an
/// unknown handle).
///
/// A path is served when a template has its shape, or when it lies inside
/// a described node's value: beneath the deepest template above it, which
/// must not be a parking or consuming path (those are leaves), and must
/// not start into a template it does not complete (`tcp/conns/3/rx`,
/// `tcp/conns/3/ready`); beneath a node of a fixed shape
/// ([`FIXED_NODES`]: the root, `tcp`, `udp`, the collections, the lenses,
/// the handles, `resolve/{name}`) its first component must also be a
/// field of that node. So `tcp/ready/wait/100`, `tcp/wait` and
/// `tcp/ready/waits` are refused rather than read as absent — an absent
/// answer there would read as "nothing yet" forever — while absent stays
/// the answer on a served path. `meta` describes every template; a path
/// beneath a node that no template covers reads inside the node's value.
pub fn unserved(path: &Path) -> Option<Error> {
    let parts: Vec<&str> = path.iter().collect();
    if parts.is_empty() || TEMPLATES.iter().any(|t| shaped(t, &parts, true)) {
        return None;
    }
    let refuse = || {
        Some(Error::invalid_argument(format!(
            "'{path}' is not a path of structfs.network (meta lists every template)"
        )))
    };
    for k in (0..parts.len()).rev() {
        let above = &parts[..k];
        let template = TEMPLATES.iter().find(|t| shaped(t, above, true));
        if k > 0 && template.is_none() {
            continue;
        }
        let Some(template) = template else {
            // Beneath the root, every child is a template.
            return refuse();
        };
        let leaf = template.blocking || template.consuming;
        let unknown_field = FIXED_NODES
            .iter()
            .find(|(node, _)| *node == template.path)
            .is_some_and(|(_, fields)| !fields.contains(&parts[k]));
        let starts_one = TEMPLATES.iter().any(|t| shaped(t, &parts[..=k], false));
        return (leaf || unknown_field || starts_one).then(refuse).flatten();
    }
    refuse()
}

/// The template for an exact template path (`tcp/conns/{id}`).
fn template_named(name: &str) -> Option<&'static Template> {
    TEMPLATES.iter().find(|t| t.path == name)
}

/// The descriptor of an action template, which is also what the action
/// path reads as (beneath it, its fields).
pub(crate) fn action_read(name: &str, rest: &Path) -> Option<Value> {
    template_named(name)?.descriptor().get(rest).cloned()
}

/// Read `meta/{rest}`.
///
/// `meta` is a map of template → descriptor. Beneath it a concrete path
/// reads its template's descriptor (`meta/tcp/conns/3/ready/read`), and so
/// does a template key in its encoded spelling (how the map's keys are
/// addressed). A path below a described node that no template covers reads
/// inside the node's descriptor, the lens rule: so the map's keys read back.
///
/// Every provider serves exactly this at `meta/{rest}`; a stand-in that
/// serves nothing else (a replay's unmounted network) can still declare the
/// profile's descriptors with it.
pub fn read_meta(rest: &Path) -> Option<Value> {
    if rest.is_empty() {
        return Some(Value::Map(
            TEMPLATES
                .iter()
                .map(|t| (t.path.to_string(), t.descriptor()))
                .collect(),
        ));
    }
    for k in (1..=rest.len()).rev() {
        if let Some(template) = template_of(&rest.slice(0, k)) {
            return template
                .descriptor()
                .get(&rest.slice(k, rest.len()))
                .cloned();
        }
    }
    let key = PathComponent::key_of(&rest[0])?;
    if key.contains('/') || key.contains('{') {
        return template_named(&key)?
            .descriptor()
            .get(&rest.slice(1, rest.len()))
            .cloned();
    }
    None
}

/// The documentation served at `docs`.
pub(crate) fn docs() -> Value {
    let paths = Value::Map(
        TEMPLATES
            .iter()
            .map(|t| (t.path.to_string(), Value::from(t.description)))
            .collect(),
    );
    let errors = map([
        (
            "InvalidArgument",
            Value::from(
                "malformed address, request, option key or value; a zero or non-canonical \
                 read size; port 0 for connect or send; an oversized datagram; a read or \
                 write of a path outside the profile (meta lists every template)",
            ),
        ),
        (
            "Conflict",
            Value::from(
                "port taken; write after close or shutdown; I/O on a failed or reset \
                 connection, or a lost handle; overwriting a live handle",
            ),
        ),
        (
            "PermissionDenied",
            Value::from("refused by policy; writing a read-only path"),
        ),
        (
            "ResourceLimit",
            Value::from("a handle, connecting, accepted, lookup or buffer budget exhausted"),
        ),
        (
            "Overloaded",
            Value::from("full buffer: tx larger than room (or while connecting), send would block"),
        ),
        ("NotFound", Value::from("a write below an unknown handle")),
    ]);
    let states = map([
        (
            "connecting",
            Value::from("connect issued, not yet complete"),
        ),
        ("open", Value::from("established")),
        ("half_closed", Value::from("this end shut down transmit")),
        ("peer_closed", Value::from("EOF seen: the peer finished")),
        ("closed", Value::from("both directions finished")),
        (
            "failed",
            Value::from("connect failed; reason: refused, unreachable, timeout or denied"),
        ),
        (
            "reset",
            Value::from(
                "the receive side was torn down and data lost: a peer reset, a listener \
                 closed with the connection pending, or a seek handoff",
            ),
        ),
        ("listening", Value::from("a listener accepting")),
        (
            "lost",
            Value::from("a listener or socket that could not be re-bound after a seek handoff"),
        ),
    ]);
    map([
        ("title", Value::from("structfs.network")),
        (
            "description",
            Value::from(
                "TCP and UDP as paths. Writes to listen, connect and bind return handle paths; \
                 nothing parks except ready paths, so a single-threaded caller multiplexes \
                 by parking on (or watching) ready and then reading without parking. \
                 tcp/ready and udp/ready list every handle with something to do, so one \
                 park on (or watch of) tcp/ready/wait or udp/ready/wait serves them all.",
            ),
        ),
        ("paths", paths),
        ("errors", errors),
        ("states", states),
        (
            "options",
            Value::Map(
                OPTIONS
                    .iter()
                    .map(|(key, doc)| (key.to_string(), Value::from(*doc)))
                    .collect(),
            ),
        ),
    ])
}

/// The root node: a link per section.
pub(crate) fn root() -> Value {
    map([
        ("interfaces", link("interfaces", "interfaces")),
        ("resolve", link("resolve", "names")),
        ("tcp", link("tcp", "directory")),
        ("udp", link("udp", "directory")),
        ("policy", link("policy", "policy")),
        ("docs", link("docs", "docs")),
        ("meta", link("meta", "meta")),
    ])
}

/// The `tcp` node.
pub(crate) fn tcp() -> Value {
    map([
        ("listen", link("tcp/listen", "action")),
        ("connect", link("tcp/connect", "action")),
        ("listeners", link("tcp/listeners", "collection")),
        ("conns", link("tcp/conns", "collection")),
        ("ready", link("tcp/ready", "readiness")),
    ])
}

/// The `udp` node.
pub(crate) fn udp() -> Value {
    map([
        ("bind", link("udp/bind", "action")),
        ("sockets", link("udp/sockets", "collection")),
        ("ready", link("udp/ready", "readiness")),
    ])
}

/// Serve the paths every provider serves the same way: the root, `tcp`,
/// `udp`, the action schemas, `docs` and `meta`. `None` for the provider's
/// own paths: `interfaces`, `resolve` and the three handle collections.
/// A path outside the profile is refused before this ([`unserved`]).
pub(crate) fn read_static(path: &Path) -> Option<Option<Value>> {
    let parts: Vec<&str> = path.iter().collect();
    let rest = |n: usize| path.slice(n, path.len());
    Some(match parts.as_slice() {
        [] => Some(root()),
        ["docs", ..] => docs().get(&rest(1)).cloned(),
        ["meta", ..] => read_meta(&rest(1)),
        ["tcp"] => Some(tcp()),
        ["udp"] => Some(udp()),
        ["tcp", "listen", ..] => action_read("tcp/listen", &rest(2)),
        ["tcp", "connect", ..] => action_read("tcp/connect", &rest(2)),
        ["udp", "bind", ..] => action_read("udp/bind", &rest(2)),
        ["interfaces", ..] | ["resolve", ..] | ["policy", ..] => return None,
        ["tcp", "listeners" | "conns" | "ready", ..] | ["udp", "sockets" | "ready", ..] => {
            return None
        }
        _ => None,
    })
}

/// A write at or beneath `policy` is refused: a guest reads its policy, it
/// never writes it. `None` for every other path.
pub(crate) fn policy_write(path: &Path) -> Option<Error> {
    (path.iter().next() == Some("policy")).then(|| {
        Error::permission_denied(format!(
            "{path} is read-only: the policy is the host's to change"
        ))
    })
}

/// The `policy` node of a provider that imposes nothing but its links
/// (names → `true`): a listen on any port is admitted, so
/// `allow_unpublished` is `true` (and a union over it reads so, since a
/// listen its other side refuses opens here).
pub(crate) fn links_policy(links: impl IntoIterator<Item = String>) -> Value {
    map([
        (
            "links",
            Value::Map(
                links
                    .into_iter()
                    .map(|name| (name, Value::Bool(true)))
                    .collect(),
            ),
        ),
        ("allow_unpublished", Value::Bool(true)),
    ])
}

/// Two `policy` nodes as one (a union's sides): maps merge key by key,
/// arrays concatenate without repeats, booleans are true when either is
/// (`published`, `allow_unpublished`), and `a` wins any other scalar.
pub(crate) fn merge_policy(a: Option<Value>, b: Option<Value>) -> Option<Value> {
    fn merge(a: Value, b: Value) -> Value {
        match (a, b) {
            (Value::Map(mut a), Value::Map(b)) => {
                for (key, value) in b {
                    let merged = match a.remove(&key) {
                        Some(mine) => merge(mine, value),
                        None => value,
                    };
                    a.insert(key, merged);
                }
                Value::Map(a)
            }
            (Value::Array(mut a), Value::Array(b)) => {
                for item in b {
                    if !a.contains(&item) {
                        a.push(item);
                    }
                }
                Value::Array(a)
            }
            (Value::Bool(a), Value::Bool(b)) => Value::Bool(a || b),
            (a, _) => a,
        }
    }
    match (a, b) {
        (Some(a), Some(b)) => Some(merge(a, b)),
        (a, b) => a.or(b),
    }
}

/// The interface map entry for a set of addresses.
pub(crate) fn interface(addrs: &[String], mtu: u32, up: bool) -> Value {
    map([
        (
            "addrs",
            Value::Array(addrs.iter().map(|a| Value::from(a.as_str())).collect()),
        ),
        ("mtu", Value::Integer(mtu as i64)),
        ("up", Value::Bool(up)),
    ])
}

/// The `resolve/{name}` node.
pub(crate) fn resolved(addrs: &[String]) -> Value {
    map([(
        "addrs",
        Value::Array(addrs.iter().map(|a| Value::from(a.as_str())).collect()),
    )])
}

/// Split a host-side handle path `{collection}/{id}/{rest...}`.
pub(crate) fn handle_of(path: &Path) -> Option<(Kind, Option<u64>, Path)> {
    let parts: Vec<&str> = path.iter().collect();
    let kind = match parts.as_slice() {
        ["tcp", "listeners", ..] => Kind::Listener,
        ["tcp", "conns", ..] => Kind::Conn,
        ["udp", "sockets", ..] => Kind::Socket,
        _ => return None,
    };
    if parts.len() == 2 {
        return Some((kind, None, path.slice(2, 2)));
    }
    let id = PathComponent::id_of(parts[2]);
    // A non-canonical id names no handle: report it as an unknown id.
    Some((
        kind,
        Some(id.unwrap_or(u64::MAX)),
        path.slice(3, path.len()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use structfs_core_store::path;

    #[test]
    fn endpoints_parse_and_print_one_way() {
        for (text, host, port) in [
            ("web:80", "web", 80),
            ("127.0.0.1:0", "127.0.0.1", 0),
            ("[::1]:443", "::1", 443),
        ] {
            let endpoint = Endpoint::parse(text).unwrap();
            assert_eq!(endpoint, Endpoint::new(host, port));
            assert_eq!(endpoint.to_string(), text);
        }
        for bad in [
            "web",
            ":80",
            "web:",
            "web:080",
            "web:65536",
            "::1:80",
            "[web]:80",
            "[::1]80",
            "a b:1",
            "web:-1",
        ] {
            assert!(
                matches!(Endpoint::parse(bad), Err(Error::InvalidArgument { .. })),
                "{bad}"
            );
        }
        let value = map([("host", Value::from("web")), ("port", Value::from(80i64))]);
        assert_eq!(
            Endpoint::from_value(&value).unwrap(),
            Endpoint::new("web", 80)
        );
        for bad in [
            Value::from(5i64),
            map([("host", Value::from(1i64)), ("port", Value::from(80i64))]),
            map([("host", Value::from("web"))]),
            map([("host", Value::from("web")), ("port", Value::from(-1i64))]),
            map([
                ("host", Value::from("web")),
                ("port", Value::from(1i64)),
                ("x", Value::Null),
            ]),
        ] {
            assert!(Endpoint::from_value(&bad).is_err(), "{bad:?}");
        }
    }

    /// Addresses parse as resolvers parse them, legacy IPv4 forms
    /// included; local spellings are local however written.
    #[test]
    fn addresses_parse_in_every_spelling() {
        for (text, ip) in [
            ("127.0.0.1", "127.0.0.1"),
            ("127.0.0.1.", "127.0.0.1"),
            ("127.1", "127.0.0.1"),
            ("127.0.1", "127.0.0.1"),
            ("2130706433", "127.0.0.1"),
            ("0x7f000001", "127.0.0.1"),
            ("0x7F.0.0.1", "127.0.0.1"),
            ("0177.0.0.1", "127.0.0.1"),
            ("0", "0.0.0.0"),
            ("10.0.0.1", "10.0.0.1"),
            ("[::1]", "::1"),
        ] {
            assert_eq!(
                parse_ip(text).map(|ip| ip.to_string()),
                Some(ip.into()),
                "{text}"
            );
        }
        for name in [
            "web",
            "1.2.3.4.5",
            "256.1.1.1",
            "1.2.3.256",
            "0x",
            "09.1",
            "",
            "a.1",
        ] {
            assert_eq!(parse_ip(name), None, "{name}");
        }
        for local in [
            "LOCALHOST.",
            "127.1",
            "[::127.0.0.1]",
            "[::ffff:127.0.0.1]",
            "0",
        ] {
            assert!(is_local_host(local), "{local}");
        }
        for remote in ["10.0.0.1", "example.com", "0.0.0.1"] {
            assert!(!is_local_host(remote), "{remote}");
        }
    }

    #[test]
    fn requests_validate_and_roundtrip() {
        let listen = ListenRequest::from_value(&map([
            ("port", Value::Unsigned(80)),
            ("addr", Value::from("127.0.0.1")),
            ("backlog", Value::from(4i64)),
        ]))
        .unwrap();
        assert_eq!(
            ListenRequest::from_value(&listen.to_value()).unwrap(),
            listen
        );
        for bad in [
            map([]),
            map([("port", Value::from(70_000i64))]),
            map([("port", Value::from("80"))]),
            map([("port", Value::from(1i64)), ("backlog", Value::from(0i64))]),
            map([("port", Value::from(1i64)), ("addr", Value::from(1i64))]),
            map([("port", Value::from(1i64)), ("addr", Value::from("a b"))]),
            map([("port", Value::from(1i64)), ("nope", Value::Null)]),
            Value::from("80"),
        ] {
            assert!(
                matches!(
                    ListenRequest::from_value(&bad),
                    Err(Error::InvalidArgument { .. })
                ),
                "{bad:?}"
            );
        }
        let bind = BindRequest::from_value(&map([
            ("port", Value::from(0i64)),
            ("addr", Value::from("::")),
        ]))
        .unwrap();
        assert_eq!(BindRequest::from_value(&bind.to_value()).unwrap(), bind);
        assert!(BindRequest::from_value(&map([])).is_err());

        let connect = ConnectRequest::from_value(&map([
            ("to", Value::from("web:80")),
            (
                "options",
                map([
                    ("nodelay", Value::Bool(true)),
                    ("linger", Value::from(3i64)),
                ]),
            ),
        ]))
        .unwrap();
        assert_eq!(connect.options["nodelay"], Value::Bool(true));
        assert_eq!(
            ConnectRequest::from_value(&connect.to_value()).unwrap(),
            connect
        );
        for bad in [
            map([]),
            map([("to", Value::from("web:0"))]),
            map([("to", Value::from("web:1")), ("options", Value::from(1i64))]),
            map([
                ("to", Value::from("web:1")),
                ("options", map([("ttl", Value::from(1i64))])),
            ]),
        ] {
            assert!(ConnectRequest::from_value(&bad).is_err(), "{bad:?}");
        }

        let send = SendRequest::from_value(map([
            ("to", Value::from("web:53")),
            ("bytes", Value::from("hi")),
        ]))
        .unwrap();
        assert_eq!(send.bytes, b"hi");
        assert_eq!(SendRequest::from_value(send.to_value()).unwrap(), send);
        for bad in [
            map([("to", Value::from("web:53"))]),
            map([("bytes", Value::from("hi"))]),
            map([("to", Value::from("web:0")), ("bytes", Value::from("hi"))]),
            map([("to", Value::from("web:1")), ("bytes", Value::from(1i64))]),
            map([
                ("to", Value::from("web:1")),
                ("bytes", Value::Bytes(vec![0; MAX_DATAGRAM + 1])),
            ]),
        ] {
            assert!(SendRequest::from_value(bad.clone()).is_err(), "{bad:?}");
        }
    }

    /// Every address class, in the spellings a resolver accepts: embedded
    /// IPv4 (mapped, compatible, NAT64, 6to4) is the class of what it
    /// embeds.
    #[test]
    fn addresses_have_classes() {
        use AddressClass::*;
        for (spelled, class) in [
            ("1.1.1.1", Global),
            ("8.8.8.8", Global),
            ("2606:4700::1111", Global),
            ("10.0.0.1", Private),
            ("172.16.0.1", Private),
            ("172.31.255.255", Private),
            ("172.32.0.1", Global),
            ("192.168.1.1", Private),
            ("100.64.0.1", Private),
            ("100.63.255.255", Global),
            ("fd00::1", Private),
            ("fc00::1", Private),
            ("192.0.2.1", Documentation),
            ("198.51.100.1", Documentation),
            ("203.0.113.1", Documentation),
            ("198.18.0.1", Documentation),
            ("198.19.255.255", Documentation),
            ("2001:db8::1", Documentation),
            ("3fff::1", Documentation),
            ("3fff:fff::1", Documentation),
            ("3ffe::1", Global),
            ("3fff:1000::1", Global),
            ("169.254.1.1", LinkLocal),
            ("fe80::1", LinkLocal),
            ("febf::1", LinkLocal),
            ("169.254.169.254", Metadata),
            ("2852039166", Metadata),
            ("0xa9.0xfe.0xa9.0xfe", Metadata),
            ("169.254.43518", Metadata),
            ("::ffff:169.254.169.254", Metadata),
            ("::169.254.169.254", Metadata),
            ("64:ff9b::a9fe:a9fe", Metadata),
            ("2002:a9fe:a9fe::1", Metadata),
            ("fd00:ec2::254", Metadata),
            ("100.100.100.200", Metadata),
            ("168.63.129.16", Metadata),
            ("224.0.0.1", Multicast),
            ("239.255.255.250", Multicast),
            ("ff02::1", Multicast),
            ("::ffff:224.0.0.1", Multicast),
            ("255.255.255.255", Broadcast),
            ("0.1.2.3", Reserved),
            ("240.0.0.1", Reserved),
            ("192.0.0.8", Reserved),
            ("100::1", Reserved),
            ("2001::1", Reserved),
            ("4000::1", Reserved),
            ("::ffff:10.0.0.1", Private),
            ("64:ff9b::808:808", Global),
            ("127.0.0.1", Local),
            ("127.255.0.1", Local),
            ("0.0.0.0", Local),
            ("::1", Local),
            ("::", Local),
            ("::ffff:127.0.0.1", Local),
            ("64:ff9b::7f00:1", Local),
        ] {
            let ip = parse_ip(spelled).unwrap_or_else(|| panic!("{spelled} parses"));
            assert_eq!(AddressClass::of(ip), class, "{spelled}");
        }
        assert!(Global.wildcard_admits() && Global.explicit_admits());
        for class in [Private, Documentation] {
            assert!(
                !class.wildcard_admits() && class.explicit_admits(),
                "{class:?}"
            );
        }
        for class in [LinkLocal, Metadata, Multicast, Broadcast, Reserved, Local] {
            assert!(
                !class.wildcard_admits() && !class.explicit_admits(),
                "{class:?}"
            );
            assert!(!class.as_str().is_empty());
        }
        // Trailing dots, however many, are the address.
        assert!(is_local_host("localhost.."));
        assert!(is_local_host("127.0.0.1.."));
    }

    #[test]
    fn options_have_one_shape_each() {
        for (key, good, bad) in [
            ("nodelay", Value::Bool(true), Value::from(1i64)),
            ("keepalive", Value::Bool(false), Value::Null),
            ("rcvbuf", Value::Unsigned(1), Value::from(0i64)),
            // Kernel buffers are capped too.
            (
                "rcvbuf",
                Value::from(4i64 << 20),
                Value::from((4i64 << 20) + 1),
            ),
            ("sndbuf", Value::from(4i64 << 20), Value::Unsigned(u64::MAX)),
            ("sndbuf", Value::from(9i64), Value::from(-1i64)),
            ("linger", Value::Null, Value::from("x")),
            ("linger", Value::from(0i64), Value::Bool(true)),
            // Linger is capped: a lingering close holds a host thread.
            ("linger", Value::from(5i64), Value::from(6i64)),
            ("linger", Value::Unsigned(5), Value::Unsigned(u64::MAX)),
        ] {
            assert!(check_option(key, &good).is_ok(), "{key} {good:?}");
            assert!(
                matches!(check_option(key, &bad), Err(Error::InvalidArgument { .. })),
                "{key} {bad:?}"
            );
        }
        assert!(matches!(
            check_option("ttl", &Value::from(1i64)),
            Err(Error::InvalidArgument { .. })
        ));
        assert_eq!(default_options().len(), OPTIONS.len());
    }

    #[test]
    fn concrete_paths_find_their_templates() {
        for (concrete, template) in [
            ("tcp/conns/3/ready/read", "tcp/conns/{id}/ready/read"),
            ("tcp/conns/3/rx/16", "tcp/conns/{id}/rx/{max}"),
            ("resolve/web", "resolve/{name}"),
            // A descriptor field name is refused only where `{name}` ends
            // the template: a name called `type` still has its `ready`.
            ("resolve/type/ready", "resolve/{name}/ready"),
            ("resolve/class/ready", "resolve/{name}/ready"),
            (
                "tcp/conns/0/options/nodelay",
                "tcp/conns/{id}/options/{key}",
            ),
            ("udp/sockets/7", "udp/sockets/{id}"),
        ] {
            assert_eq!(
                template_of(&Path::parse(concrete).unwrap()).unwrap().path,
                template
            );
        }
        for none in [
            "tcp/conns/03",
            "tcp/conns/x/tx",
            "nope",
            "tcp/conns/1/rx/a",
            "tcp/conns/1/options/ttl",
            "resolve/blocking",
        ] {
            assert!(template_of(&Path::parse(none).unwrap()).is_none(), "{none}");
        }
    }

    /// `TEMPLATES` is spec 15's path table, row for row: every path the
    /// table names (`{read,write,both}` expanded) is a template, and every
    /// template is in the table. Skipped where the spec is not at hand (a
    /// packaged crate).
    #[test]
    fn templates_are_the_spec_path_table() {
        let spec = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../isotope/spec/15-network.md");
        let Ok(spec) = std::fs::read_to_string(spec) else {
            return;
        };
        let table = spec
            .split("| Path | Read | Write |")
            .nth(1)
            .expect("spec 15 has a path table");
        let mut named = std::collections::BTreeSet::new();
        for row in table.lines().skip(2).take_while(|l| l.starts_with('|')) {
            let cell = row.split('|').nth(1).unwrap();
            for path in cell.split('`').skip(1).step_by(2) {
                if path == "meta/{path}" {
                    continue; // `meta`'s own lens, not a template
                }
                match path.rsplit_once('{').filter(|(_, rest)| rest.contains(',')) {
                    Some((head, rest)) => {
                        let (alternatives, tail) = rest.split_once('}').unwrap();
                        for alternative in alternatives.split(',') {
                            named.insert(format!("{head}{alternative}{tail}"));
                        }
                    }
                    None => {
                        named.insert(path.to_string());
                    }
                }
            }
        }
        let templates: std::collections::BTreeSet<String> =
            TEMPLATES.iter().map(|t| t.path.to_string()).collect();
        assert_eq!(named, templates, "spec 15's path table and TEMPLATES");
    }

    #[test]
    fn reads_outside_the_profile_are_refused_and_served_paths_are_not() {
        for served in [
            "",
            "tcp",
            "tcp/ready/wait",
            "tcp/ready/conns/3/readable",
            "tcp/ready/conns/nope",
            "tcp/conns/3/state/nope",
            "tcp/listeners/3/pending",
            "udp/sockets/3/local",
            "tcp/conns/03",
            "tcp/conns/x",
            "tcp/conns/3/state",
            "tcp/conns/3/rx/x",
            "tcp/conns/3/options/nodelay",
            "tcp/listen/accepts/port",
            "resolve/blocking",
            "resolve/web/addrs/0",
            "interfaces/eth0/mtu",
            "meta/tcp/conns/3/ready/read",
            "meta/nope",
            "docs/nope",
            "policy/links/x",
        ] {
            assert!(
                unserved(&Path::parse(served).unwrap()).is_none(),
                "{served}"
            );
        }
        for outside in [
            "nope",
            "tcp/nope",
            "tcp/wait",
            "udp/nope",
            "tcp/ready/wait/100",
            "udp/ready/wait/x",
            "resolve/web/ready/x",
            "tcp/conns/3/rx",
            "tcp/conns/3/rx/1/x",
            "tcp/conns/3/ready",
            "tcp/conns/3/ready/sideways",
            "tcp/conns/3/options/ttl",
            "tcp/listeners/3/accept/x",
            "udp/sockets/3/recv/from",
            "udp/sockets/3/ready/both",
            // Misspellings beneath a node of a fixed shape.
            "tcp/ready/nope",
            "tcp/ready/waits",
            "udp/ready/conns",
            "tcp/conns/3/redy/read",
            "tcp/listeners/3/accpet",
            "udp/sockets/3/recieve",
            "resolve/x/raedy",
        ] {
            assert!(
                matches!(
                    unserved(&Path::parse(outside).unwrap()),
                    Some(Error::InvalidArgument { .. })
                ),
                "{outside}"
            );
        }
    }

    /// The served error table names every case of spec 15's Errors table.
    #[test]
    fn docs_errors_name_every_spec_case() {
        let docs = docs();
        let when = |error: &str| match docs.get(&Path::parse(&format!("errors/{error}")).unwrap()) {
            Some(Value::String(s)) => s.clone(),
            other => panic!("{error}: {other:?}"),
        };
        for (error, case) in [
            ("InvalidArgument", "port 0 for connect or send"),
            ("InvalidArgument", "an oversized datagram"),
            ("Conflict", "overwriting a live handle"),
            ("ResourceLimit", "connecting"),
            ("ResourceLimit", "accepted"),
            ("ResourceLimit", "buffer"),
        ] {
            assert!(when(error).contains(case), "{error} lacks '{case}'");
        }
    }

    #[test]
    fn meta_serves_descriptors_by_concrete_path_and_by_key() {
        let ready = read_meta(&path!("tcp/conns/3/ready/read")).unwrap();
        assert_eq!(ready.get(&path!("blocking")), Some(&Value::Bool(true)));
        assert_eq!(ready.get(&path!("consuming")), Some(&Value::Bool(false)));
        let key = PathComponent::encode("tcp/conns/{id}/ready/read");
        let by_key = read_meta(&Path::parse(key.as_str()).unwrap()).unwrap();
        assert_eq!(by_key, ready);
        assert_eq!(
            read_meta(&path!("tcp/conns/3/readable")),
            Some(Value::Bool(true)),
            "below a node, the node's descriptor"
        );
        assert_eq!(
            read_meta(&path!("resolve/type/ready/blocking")),
            Some(Value::Bool(true)),
            "a name spelled like a descriptor field is still watchable"
        );
        assert_eq!(read_meta(&path!("tcp/conns/3/rx")), None);
        assert_eq!(read_meta(&path!("nope")), None);
        assert_eq!(read_meta(&path!("_N_nope")), None);
        let enc = PathComponent::encode("tcp/{nope}");
        assert_eq!(read_meta(&Path::parse(enc.as_str()).unwrap()), None);
        let Some(Value::Map(all)) = read_meta(&path!("")) else {
            panic!("meta is a map")
        };
        assert_eq!(all.len(), TEMPLATES.len());
        for template in TEMPLATES {
            assert!(
                !(template.blocking && template.consuming),
                "{}",
                template.path
            );
            // Watchability is declared (blocking, not consuming), and it is
            // exactly the readiness paths that declare it: per-handle
            // `ready` paths and the aggregate lenses' `ready/wait`. The
            // lenses `tcp/ready` and `udp/ready` themselves never park.
            let watchable = template.blocking && !template.consuming;
            let lens = matches!(template.path, "tcp/ready" | "udp/ready");
            let ready =
                !lens && (template.path.ends_with("/ready") || template.path.contains("/ready/"));
            assert_eq!(watchable, ready, "{}", template.path);
            // Each descriptor names its template, so a runtime can cache it
            // for every id.
            assert_eq!(
                template.descriptor().get(&path!("template")),
                Some(&Value::from(template.path))
            );
        }
        assert_eq!(
            ready.get(&path!("template")),
            Some(&Value::from("tcp/conns/{id}/ready/read"))
        );
        // Action descriptors carry what they accept and return.
        let listen = action_read("tcp/listen", &path!("")).unwrap();
        assert_eq!(
            listen.get(&path!("returns")),
            Some(&Value::from("tcp/listeners/{id}"))
        );
        assert_eq!(
            action_read("tcp/conns/{id}/tx", &path!("accepts")),
            Some(Value::from("bytes (or a string's UTF-8)"))
        );
    }

    #[test]
    fn statics_cover_the_skeleton_and_leave_handles_to_providers() {
        for p in ["", "tcp", "udp", "docs", "meta", "tcp/listen", "udp/bind"] {
            assert!(
                read_static(&Path::parse(p).unwrap()).unwrap().is_some(),
                "{p}"
            );
        }
        assert_eq!(read_static(&path!("tcp/nope")), Some(None));
        assert_eq!(read_static(&path!("docs/nope")), Some(None));
        for p in ["tcp/conns", "udp/sockets/1", "interfaces", "resolve/x"] {
            assert!(read_static(&Path::parse(p).unwrap()).is_none(), "{p}");
        }
    }

    #[test]
    fn handle_paths_split_and_links_parse() {
        assert_eq!(
            handle_of(&path!("tcp/conns/3/rx/4")),
            Some((Kind::Conn, Some(3), path!("rx/4")))
        );
        assert_eq!(
            handle_of(&path!("udp/sockets")),
            Some((Kind::Socket, None, path!("")))
        );
        assert_eq!(
            handle_of(&path!("tcp/listeners/03")),
            Some((Kind::Listener, Some(u64::MAX), path!("")))
        );
        assert_eq!(handle_of(&path!("tcp/listen")), None);
        assert_eq!(Kind::Conn.id_of_link(&Kind::Conn.link(5)), Some(5));
        assert_eq!(Kind::Conn.id_of_link(&Kind::Socket.link(5)), None);
        assert_eq!(Kind::Conn.id_of_link(&Value::from("x")), None);
        assert_eq!(Kind::Socket.id_of_path(&Kind::Socket.path(2)), Some(2));
        assert_eq!(Kind::Socket.id_of_path(&path!("udp/sockets/2/x")), None);
        assert_eq!(Kind::Socket.id_of_path(&path!("tcp/conns/2")), None);
    }
}
