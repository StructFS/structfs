//! [`PolicyConfig`]: a [`Policy`](crate::Policy)'s authority as a value.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::engine::Limits;

/// A published TCP port: a listen on guest port `guest` opens on the host
/// at `host` (`addr:port`, port nonzero).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Publication {
    /// The guest port.
    pub guest: u16,
    /// The host address it opens at, `addr:port`.
    pub host: String,
}

impl Publication {
    /// Publish guest port `guest` at host address `host`.
    pub fn new(guest: u16, host: impl Into<String>) -> Self {
        Self {
            guest,
            host: host.into(),
        }
    }
}

/// Whom a published UDP socket may reply to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Replies {
    /// Any recent source of a datagram it received, allowlisted or not —
    /// server semantics, and a reflection path for whoever can spoof a
    /// source ([`Policy::publish_udp`](crate::Policy::publish_udp)).
    #[default]
    Any,
    /// Only sources the allowlist admits as a send
    /// ([`Policy::publish_udp_allowlisted`](crate::Policy::publish_udp_allowlisted)).
    Allowlisted,
}

impl Replies {
    /// The name the guest's `policy` reads.
    pub fn as_str(self) -> &'static str {
        match self {
            Replies::Any => "any",
            Replies::Allowlisted => "allowlisted",
        }
    }

    fn is_any(&self) -> bool {
        *self == Replies::Any
    }
}

/// A published UDP port, and whom its socket may reply to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UdpPublication {
    /// The guest port.
    pub guest: u16,
    /// The host address it binds at, `addr:port`.
    pub host: String,
    /// Whom the socket may reply to (default: any recent source).
    #[serde(default, skip_serializing_if = "Replies::is_any")]
    pub replies: Replies,
}

/// Everything a [`Policy`](crate::Policy) decides, as a plain serde value:
/// what `Policy::from_config` builds from and `Policy::config` reports.
///
/// Two parties write it. The **host** grants: `links`, `allow`, the
/// publications, `allow_unpublished`, `guest_addr` and `limits`. The
/// **guest** declares what it needs, least privilege: `connect` and
/// `expose`. A destination is admitted only when both the host's `allow`
/// and — when the guest declared any — its `connect` admit it (a link is
/// always admitted); a publication of a guest port the guest did not
/// `expose` (when it declared any) is refused.
///
/// Unknown fields are refused, so a misspelt rule is an error.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct PolicyConfig {
    /// A name table: name → target host (name or address literal).
    /// Connecting or sending to a linked name reaches the target and is
    /// always allowed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub links: BTreeMap<String, String>,
    /// The host's outbound grant: `host:port` patterns, either part `*`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
    /// The guest's declared destinations, `host:port` patterns: when
    /// present, a destination must match one of these as well as `allow`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect: Option<Vec<String>>,
    /// Published TCP ports.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub publish: Vec<Publication>,
    /// Published UDP ports.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub publish_udp: Vec<UdpPublication>,
    /// The guest's declared TCP ports: when present, only these may be
    /// published; the guest's `policy` lists them, published or not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expose: Option<Vec<u16>>,
    /// Whether listens and binds on unpublished ports pass through.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_unpublished: bool,
    /// The address the guest sees as its own in every `local` field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guest_addr: Option<String>,
    /// Bounds on what the policy holds (default [`Limits::default`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<Limits>,
    /// Names another provider owns (a switch's peers and links): refused
    /// outright — connects, datagrams and lookups — whatever `allow` says,
    /// so they never reach this provider's resolver. Compared without
    /// case or a trailing dot.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reserved: Vec<String>,
}

impl PolicyConfig {
    /// A policy that refuses everything.
    pub fn new() -> Self {
        Self::default()
    }

    /// Link `name` to `target`.
    #[must_use]
    pub fn link(mut self, name: impl Into<String>, target: impl Into<String>) -> Self {
        self.links.insert(name.into(), target.into());
        self
    }

    /// Grant an outbound pattern.
    #[must_use]
    pub fn allow(mut self, pattern: impl Into<String>) -> Self {
        self.allow.push(pattern.into());
        self
    }

    /// Declare a destination the guest needs.
    #[must_use]
    pub fn connect(mut self, pattern: impl Into<String>) -> Self {
        self.connect
            .get_or_insert_with(Vec::new)
            .push(pattern.into());
        self
    }

    /// Publish a guest TCP port.
    #[must_use]
    pub fn publish(mut self, guest: u16, host: impl Into<String>) -> Self {
        self.publish.push(Publication::new(guest, host));
        self
    }

    /// Publish a guest UDP port.
    #[must_use]
    pub fn publish_udp(mut self, guest: u16, host: impl Into<String>, replies: Replies) -> Self {
        self.publish_udp.push(UdpPublication {
            guest,
            host: host.into(),
            replies,
        });
        self
    }

    /// Declare a TCP port the guest serves.
    #[must_use]
    pub fn expose(mut self, port: u16) -> Self {
        self.expose.get_or_insert_with(Vec::new).push(port);
        self
    }

    /// Let listens and binds on unpublished ports pass through.
    #[must_use]
    pub fn allow_unpublished(mut self, allow: bool) -> Self {
        self.allow_unpublished = allow;
        self
    }

    /// The guest's own address.
    #[must_use]
    pub fn guest_addr(mut self, addr: impl Into<String>) -> Self {
        self.guest_addr = Some(addr.into());
        self
    }

    /// Refuse a name another provider owns.
    #[must_use]
    pub fn reserve(mut self, name: impl Into<String>) -> Self {
        self.reserved.push(name.into());
        self
    }

    /// Bound what the policy holds.
    #[must_use]
    pub fn limits(mut self, limits: Limits) -> Self {
        self.limits = Some(limits);
        self
    }
}
