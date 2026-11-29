//! Host-side observation: what a guest's network view holds, for the host.
//!
//! [`Observe`] is implemented by every provider and combinator: it reports
//! the view's live handles under the ids its guest sees — each node as the
//! guest reads it (its `local` and `remote` the guest's view), with the
//! host's addresses under `host`, the connection's `interest`, and byte
//! and datagram counters — plus what its closed handles moved. It reads
//! state; it never moves data, mints an id or marks a handle ready, so
//! serving it is invisible to the guest (an `observation`, Isotope
//! spec 12).
//!
//! [`Observer`] is the store a host reads it through: a registry of named
//! views (`fw` names each by its block's path), served read-only.
//!
//! ```text
//! endpoints                        read {name -> Reference}
//! endpoints/{name}                 read {tcp: {listeners, conns}, udp: {sockets}, totals}
//! endpoints/{name}/tcp/conns/{id}  read {state, local, remote, readable, room, interest,
//!                                        host: {local, remote}, rx_bytes, tx_bytes, ...}
//! endpoints/{name}/totals          read {listeners, conns, sockets, rx_bytes, tx_bytes,
//!                                        rx_datagrams, tx_datagrams, closed}
//! docs, meta                       documentation; descriptors (class observation)
//! ```
//!
//! An observer holds its views weakly: a view dropped (its guest gone)
//! leaves the listing. It is never part of a guest's namespace.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use structfs_core_store::{Error, Path, PathComponent, Reader, Record, Value, Writer};

use crate::schema::{link, map, Class, Kind, Template, DESCRIPTOR_FIELDS};

/// Bytes and datagrams moved, and handles closed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Counts {
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_datagrams: u64,
    pub tx_datagrams: u64,
    pub closed: u64,
}

impl Counts {
    /// The sum of two counts, saturating.
    pub fn plus(self, other: Counts) -> Counts {
        Counts {
            rx_bytes: self.rx_bytes.saturating_add(other.rx_bytes),
            tx_bytes: self.tx_bytes.saturating_add(other.tx_bytes),
            rx_datagrams: self.rx_datagrams.saturating_add(other.rx_datagrams),
            tx_datagrams: self.tx_datagrams.saturating_add(other.tx_datagrams),
            closed: self.closed.saturating_add(other.closed),
        }
    }

    /// The counters an observed node carries.
    fn of_node(node: &Value) -> Counts {
        let get = |key: &str| match node {
            Value::Map(fields) => match fields.get(key) {
                Some(Value::Unsigned(n)) => *n,
                Some(Value::Integer(n)) => u64::try_from(*n).unwrap_or(0),
                _ => 0,
            },
            _ => 0,
        };
        Counts {
            rx_bytes: get("rx_bytes"),
            tx_bytes: get("tx_bytes"),
            rx_datagrams: get("rx_datagrams"),
            tx_datagrams: get("tx_datagrams"),
            closed: 0,
        }
    }
}

/// The handles one view holds, as the host observes them, under the ids
/// its guest sees; and what its closed handles moved.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Observation {
    pub(crate) listeners: BTreeMap<u64, Value>,
    pub(crate) conns: BTreeMap<u64, Value>,
    pub(crate) sockets: BTreeMap<u64, Value>,
    pub(crate) retired: Counts,
}

impl Observation {
    pub(crate) fn of(&mut self, kind: Kind) -> &mut BTreeMap<u64, Value> {
        match kind {
            Kind::Listener => &mut self.listeners,
            Kind::Conn => &mut self.conns,
            Kind::Socket => &mut self.sockets,
        }
    }

    /// Everything moved: the live handles' counters plus the closed ones'.
    fn totals(&self) -> Counts {
        self.conns
            .values()
            .chain(self.sockets.values())
            .map(Counts::of_node)
            .fold(self.retired, Counts::plus)
    }

    /// As a value: `{tcp: {listeners, conns}, udp: {sockets}, totals}`,
    /// each collection a map of guest id → node.
    pub fn to_value(&self) -> Value {
        let section = |items: &BTreeMap<u64, Value>| {
            Value::Map(
                items
                    .iter()
                    .map(|(id, node)| (id.to_string(), node.clone()))
                    .collect(),
            )
        };
        let totals = self.totals();
        let n = |n: usize| Value::Unsigned(n as u64);
        map([
            (
                "tcp",
                map([
                    ("listeners", section(&self.listeners)),
                    ("conns", section(&self.conns)),
                ]),
            ),
            ("udp", map([("sockets", section(&self.sockets))])),
            (
                "totals",
                map([
                    ("listeners", n(self.listeners.len())),
                    ("conns", n(self.conns.len())),
                    ("sockets", n(self.sockets.len())),
                    ("rx_bytes", Value::Unsigned(totals.rx_bytes)),
                    ("tx_bytes", Value::Unsigned(totals.tx_bytes)),
                    ("rx_datagrams", Value::Unsigned(totals.rx_datagrams)),
                    ("tx_datagrams", Value::Unsigned(totals.tx_datagrams)),
                    ("closed", Value::Unsigned(totals.closed)),
                ]),
            ),
        ])
    }
}

/// A view observed without being kept alive.
#[derive(Clone)]
pub struct WeakObservation {
    observe: Arc<dyn Fn() -> Option<Observation> + Send + Sync>,
    alive: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl WeakObservation {
    /// From `observe` (`None` once the view is gone) and `alive` (whether
    /// it still is, without observing it).
    pub fn new(
        observe: impl Fn() -> Option<Observation> + Send + Sync + 'static,
        alive: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            observe: Arc::new(observe),
            alive: Arc::new(alive),
        }
    }

    /// The view's observation now; `None` once it is gone.
    pub fn observe(&self) -> Option<Observation> {
        (self.observe)()
    }

    /// Whether the view is still alive (cheap: observes nothing).
    pub fn is_alive(&self) -> bool {
        (self.alive)()
    }
}

/// A network view the host can observe (see the module docs). Every
/// provider and combinator of this crate implements it.
pub trait Observe: Send + Sync + 'static {
    /// The view's handles now, under its guest's ids.
    fn observe(&self) -> Observation;

    /// Observe the view later without keeping it alive.
    fn observe_weakly(&self) -> WeakObservation;
}

/// Sum two observed nodes' counters (and `pending`, `accepted`) into
/// `into`: the two halves of a union's listener or socket.
pub(crate) fn sum_into(into: &mut BTreeMap<String, Value>, other: &Value) {
    let Value::Map(other) = other else {
        return;
    };
    for key in [
        "pending",
        "accepted",
        "rx_bytes",
        "tx_bytes",
        "rx_datagrams",
        "tx_datagrams",
    ] {
        let as_u64 = |value: Option<&Value>| match value {
            Some(Value::Unsigned(n)) => Some(*n),
            Some(Value::Integer(n)) => u64::try_from(*n).ok(),
            _ => None,
        };
        if let Some(theirs) = as_u64(other.get(key)) {
            let mine = as_u64(into.get(key)).unwrap_or(0);
            // `pending` keeps the profile's integer spelling.
            let total = mine.saturating_add(theirs);
            let value = match into.get(key).or(other.get(key)) {
                Some(Value::Integer(_)) => Value::Integer(i64::try_from(total).unwrap_or(i64::MAX)),
                _ => Value::Unsigned(total),
            };
            into.insert(key.into(), value);
        }
    }
}

// ── The store ───────────────────────────────────────────────────────

const fn observed(path: &'static str, description: &'static str) -> Template {
    Template {
        path,
        readable: true,
        writable: false,
        blocking: false,
        consuming: false,
        class: Class::Observation,
        description,
        accepts: &[],
        returns: None,
    }
}

/// Every path an [`Observer`] serves.
const OBSERVER_TEMPLATES: &[Template] = &[
    observed("endpoints", "Observed views: {name -> Reference}"),
    observed(
        "endpoints/{name}",
        "One view: {tcp: {listeners, conns}, udp: {sockets}, totals}; each handle under \
         its guest id, as the guest reads it, with host: {local, remote}, interest and \
         rx/tx byte (and datagram) counters",
    ),
    observed(
        "endpoints/{name}/...",
        "Anything beneath one view: a collection, a handle, one of its fields, totals",
    ),
    observed("docs", "This documentation"),
    observed("meta", "Path descriptors (class observation)"),
];

/// The template `parts` matches. A template ending `/...` matches any
/// deeper path beneath its prefix — whose last component is not a
/// descriptor field, so `meta/endpoints/web/class` still reads the
/// endpoint descriptor's `class`.
fn observer_template(parts: &[&str]) -> Option<&'static Template> {
    OBSERVER_TEMPLATES
        .iter()
        .find(|t| match t.path.strip_suffix("/...") {
            Some(prefix) => {
                let n = prefix.split('/').count();
                parts.len() > n
                    && !DESCRIPTOR_FIELDS.contains(parts.last().expect("non-empty"))
                    && Template {
                        path: prefix,
                        ..**t
                    }
                    .matches(&parts[..n])
            }
            None => t.matches(parts),
        })
}

/// `meta/{rest}` of an observer: as the profile's (`read_meta`), over the
/// observer's templates.
fn observer_meta(rest: &Path) -> Option<Value> {
    if rest.is_empty() {
        return Some(Value::Map(
            OBSERVER_TEMPLATES
                .iter()
                .map(|t| (t.path.to_string(), t.descriptor()))
                .collect(),
        ));
    }
    let parts: Vec<&str> = rest.iter().collect();
    for k in (1..=parts.len()).rev() {
        if let Some(template) = observer_template(&parts[..k]) {
            return template
                .descriptor()
                .get(&rest.slice(k, rest.len()))
                .cloned();
        }
    }
    let key = PathComponent::key_of(&rest[0])?;
    OBSERVER_TEMPLATES
        .iter()
        .find(|t| t.path == key)?
        .descriptor()
        .get(&rest.slice(1, rest.len()))
        .cloned()
}

fn observer_docs() -> Value {
    map([
        ("title", Value::from("structfs.network observer")),
        (
            "description",
            Value::from(
                "The host's read-only view of live network state: per endpoint, every \
                 listener, connection and socket under the ids its guest sees, with the \
                 host-side addresses and byte counters. Serving it touches nothing the \
                 guest can see; it is never mounted in a guest's namespace.",
            ),
        ),
        (
            "paths",
            Value::Map(
                OBSERVER_TEMPLATES
                    .iter()
                    .map(|t| (t.path.to_string(), Value::from(t.description)))
                    .collect(),
            ),
        ),
    ])
}

/// The host's read-only store over named network views (see the module
/// docs). Clones share the registry.
#[derive(Clone, Default)]
pub struct Observer {
    views: Arc<Mutex<BTreeMap<String, WeakObservation>>>,
    /// Prefixed to the References it mints ([`with_base`](Self::with_base)).
    base: String,
}

impl std::fmt::Debug for Observer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Observer")
            .field("endpoints", &self.names())
            .finish()
    }
}

impl Observer {
    /// An observer of nothing yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// This observer (sharing its registry) served by a store that mounts
    /// it at `base` (`observe`): the References it mints are relative to
    /// that store's root, `observe/endpoints/web`.
    pub fn with_base(&self, base: &str) -> Self {
        let base = base.trim_matches('/');
        Self {
            views: self.views.clone(),
            base: if base.is_empty() {
                String::new()
            } else {
                format!("{base}/")
            },
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, WeakObservation>> {
        self.views.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Observe `view` as `name` (a later view under the same name replaces
    /// it), without keeping it alive.
    pub fn register(&self, name: &str, view: &impl Observe) {
        self.lock().insert(name.to_string(), view.observe_weakly());
    }

    /// Stop observing `name`.
    pub fn unregister(&self, name: &str) {
        self.lock().remove(name);
    }

    /// The names of the views still alive, sorted (observing none of
    /// them); views gone are forgotten.
    pub fn names(&self) -> Vec<String> {
        let mut views = self.lock();
        views.retain(|_, view| view.is_alive());
        views.keys().cloned().collect()
    }

    /// Every live view's observation, by name.
    pub fn observations(&self) -> BTreeMap<String, Observation> {
        let views: Vec<(String, WeakObservation)> = self
            .lock()
            .iter()
            .map(|(name, view)| (name.clone(), view.clone()))
            .collect();
        views
            .into_iter()
            .filter_map(|(name, view)| view.observe().map(|o| (name, o)))
            .collect()
    }

    /// The observation of the view `name`, if it is alive.
    pub fn observation(&self, name: &str) -> Option<Observation> {
        let view = self.lock().get(name).cloned()?;
        view.observe()
    }

    /// Serve a read (see the module docs).
    pub fn read_value(&self, path: &Path) -> Option<Value> {
        let parts: Vec<&str> = path.iter().collect();
        let rest = |n: usize| path.slice(n, path.len());
        let base = &self.base;
        match parts.as_slice() {
            [] => Some(map([
                ("endpoints", link(format!("{base}endpoints"), "endpoints")),
                ("docs", link(format!("{base}docs"), "docs")),
                ("meta", link(format!("{base}meta"), "meta")),
            ])),
            ["endpoints"] => Some(Value::Map(
                self.names()
                    .into_iter()
                    .map(|name| {
                        let component = PathComponent::encode(&name).into_string();
                        let reference = link(format!("{base}endpoints/{component}"), "endpoint");
                        (name, reference)
                    })
                    .collect(),
            )),
            ["endpoints", name, ..] => {
                let name = PathComponent::key_of(name)?;
                self.observation(&name)?.to_value().get(&rest(2)).cloned()
            }
            ["docs", ..] => observer_docs().get(&rest(1)).cloned(),
            ["meta", ..] => observer_meta(&rest(1)),
            _ => None,
        }
    }
}

impl Reader for Observer {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        Ok(self.read_value(from).map(Record::parsed))
    }
}

impl Writer for Observer {
    /// Everything is read-only: `PermissionDenied`.
    fn write(&mut self, to: &Path, _data: Record) -> Result<Path, Error> {
        Err(Error::permission_denied(format!(
            "{to}: the network observer is read-only"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MemoryNetwork, Policy, Resume, Switch, Union};
    use structfs_core_store::{DetachedReader, DetachedWriter};

    fn at(text: &str) -> Path {
        Path::parse(text).unwrap()
    }

    async fn write<S: DetachedWriter>(s: &mut S, p: &str, v: Value) -> Path {
        s.write_detached(&at(p), Record::parsed(v)).await.unwrap()
    }

    async fn read<S: DetachedReader>(s: &mut S, p: &str) -> Option<Value> {
        s.read_detached(&at(p))
            .await
            .unwrap()
            .map(|r| r.into_value(&structfs_core_store::NoCodec).unwrap())
    }

    fn port(n: i64) -> Value {
        map([("port", Value::Integer(n))])
    }

    fn get(value: &Value, path: &str) -> Value {
        value
            .get(&at(path))
            .cloned()
            .unwrap_or_else(|| panic!("{path} missing in {value:?}"))
    }

    /// An echo over a block's full view (`Resume(Union(switch, Policy))`):
    /// the observer shows the handles under the guest's ids, the guest's
    /// addresses and the host's, interest and byte counts; totals keep
    /// what closed handles moved; and reading it changes nothing the guest
    /// sees.
    #[tokio::test]
    async fn an_echo_is_observed_under_the_guests_ids() {
        let switch = Switch::new();
        let mut web = Resume::new(Union::new(
            switch.endpoint("web").unwrap(),
            Policy::new(MemoryNetwork::new())
                .allow_unpublished(true)
                .guest_addr("web")
                .unwrap(),
        ));
        let mut client = switch.endpoint("client").unwrap();
        let observer = Observer::new();
        observer.register("web", &web);
        observer.register("client", &client);

        let listener = write(&mut web, "tcp/listen", port(7)).await;
        let conn = write(
            &mut client,
            "tcp/connect",
            map([("to", Value::from("web:7"))]),
        )
        .await;
        read(&mut client, &format!("{conn}/ready/write")).await;
        read(&mut web, &format!("{listener}/ready")).await;
        let link = read(&mut web, &format!("{listener}/accept")).await.unwrap();
        let accepted = get(&link, "path");
        let Value::String(accepted) = accepted else {
            panic!()
        };
        write(&mut client, &format!("{conn}/tx"), Value::from("hello")).await;
        read(&mut web, &format!("{accepted}/ready/read")).await;
        let got = read(&mut web, &format!("{accepted}/rx/64")).await.unwrap();
        write(&mut web, &format!("{accepted}/tx"), got).await;

        let mut store = observer.clone();
        let names = store.read(&at("endpoints")).unwrap().unwrap();
        let names = names.into_value(&structfs_core_store::NoCodec).unwrap();
        assert!(names.get(&at("web")).is_some() && names.get(&at("client")).is_some());
        let seen_before = read(&mut web, "tcp/conns").await;
        let view = observer.read_value(&at("endpoints/web")).unwrap();
        let id = accepted.rsplit('/').next().unwrap();
        let node = get(&view, &format!("tcp/conns/{id}"));
        assert_eq!(get(&node, "state"), Value::from("open"));
        assert_eq!(get(&node, "rx_bytes"), Value::Unsigned(5));
        assert_eq!(get(&node, "tx_bytes"), Value::Unsigned(5));
        assert_eq!(get(&node, "interest"), Value::from("read"));
        assert_eq!(get(&node, "local"), get(&node, "host/local"));
        let listener_id = listener.to_string().rsplit('/').next().unwrap().to_string();
        assert_eq!(
            get(&view, &format!("tcp/listeners/{listener_id}/accepted")),
            Value::Unsigned(1)
        );
        assert_eq!(get(&view, "totals/rx_bytes"), Value::Unsigned(5));
        // Observing is invisible: the guest's listing is unchanged.
        assert_eq!(read(&mut web, "tcp/conns").await, seen_before);

        // Closed, the handles leave; the totals keep what they moved.
        write(&mut web, &accepted, Value::Null).await;
        write(&mut client, &conn.to_string(), Value::Null).await;
        let view = observer.read_value(&at("endpoints/web")).unwrap();
        assert_eq!(get(&view, "totals/conns"), Value::Unsigned(0));
        assert_eq!(get(&view, "totals/tx_bytes"), Value::Unsigned(5));
        assert_eq!(get(&view, "totals/closed"), Value::Unsigned(1));

        // Writes are refused; the store is read-consistent.
        assert!(matches!(
            store.write(&at("endpoints"), Record::parsed(Value::Null)),
            Err(Error::PermissionDenied { .. })
        ));
        structfs_core_store::conformance::check_read_consistency(&mut store, &at(""), 8);
        assert_eq!(
            observer.read_value(&at("meta/endpoints/web/class")),
            Some(Value::from("observation"))
        );

        // A view dropped leaves the listing.
        drop(web);
        assert_eq!(observer.names(), ["client"]);
    }

    /// The policy's guest view and the host's differ: a published
    /// listener reads with the guest port, `host/local` with the host's.
    #[tokio::test]
    async fn a_policy_observation_carries_both_views() {
        let mut policy = Policy::new(MemoryNetwork::new())
            .publish(80, "127.0.0.1:8080")
            .unwrap()
            .guest_addr("web")
            .unwrap();
        let listener = write(&mut policy, "tcp/listen", port(80)).await;
        let socket = write(&mut policy, "udp/bind", port(0)).await;
        let observation = policy.observe().to_value();
        let id = listener.to_string().rsplit('/').next().unwrap().to_string();
        let node = get(&observation, &format!("tcp/listeners/{id}"));
        assert_eq!(get(&node, "local"), Value::from("web:80"));
        assert_eq!(get(&node, "host/local"), Value::from("127.0.0.1:8080"));
        let sid = socket.to_string().rsplit('/').next().unwrap().to_string();
        assert_eq!(
            get(&observation, &format!("udp/sockets/{sid}/tx_datagrams")),
            Value::Unsigned(0)
        );
        // Observed weakly, the view is not kept alive.
        let weak = policy.observe_weakly();
        assert!(weak.observe().is_some() && weak.is_alive());
        drop(policy);
        assert!(weak.observe().is_none() && !weak.is_alive());
    }

    /// Listing names observes nothing: a view whose observation would
    /// panic is still listed by liveness alone.
    #[test]
    fn names_check_liveness_only() {
        let observer = Observer::new();
        let token = Arc::new(());
        let weak = Arc::downgrade(&token);
        observer.lock().insert(
            "lazy".into(),
            WeakObservation::new(
                || panic!("listing must not observe"),
                move || weak.strong_count() > 0,
            ),
        );
        assert_eq!(observer.names(), ["lazy"]);
        drop(token);
        assert!(observer.names().is_empty());
        assert!(observer.lock().is_empty(), "a dead view is forgotten");
    }

    /// The observer's meta covers every path beneath a view with the
    /// catch-all, its fields reading back as the profile's do.
    #[test]
    fn meta_covers_everything_beneath_a_view() {
        let observer = Observer::new();
        let class = |path: &str| observer.read_value(&at(&format!("meta/{path}")));
        for path in [
            "endpoints/web/tcp",
            "endpoints/web/tcp/conns/0",
            "endpoints/web/tcp/conns/0/rx_bytes",
            "endpoints/web/totals",
        ] {
            assert_eq!(
                class(path).and_then(|d| d.get(&at("template")).cloned()),
                Some(Value::from("endpoints/{name}/...")),
                "{path}"
            );
            assert_eq!(
                class(&format!("{path}/class")),
                Some(Value::from("observation")),
                "{path}"
            );
        }
        assert_eq!(
            class("endpoints/web/template"),
            Some(Value::from("endpoints/{name}"))
        );
        let mut store = observer.clone();
        structfs_core_store::conformance::check_read_consistency(&mut store, &at("meta"), 4);
    }

    /// Bytes moved through a handle after it was counted into the totals
    /// (an operation in flight as it closed) still reach the totals, once.
    #[test]
    fn totals_keep_bytes_moved_after_retire() {
        use crate::cells::{Sink, Traffic};
        let traffic = Traffic::default();
        let sink = Sink::default();
        traffic.received(5);
        traffic.retire(&sink);
        traffic.retire(&sink);
        traffic.sent(7);
        let totals = *sink.lock().unwrap();
        assert_eq!((totals.rx_bytes, totals.tx_bytes, totals.closed), (5, 7, 1));
        let big = Counts {
            rx_bytes: u64::MAX,
            ..Counts::default()
        };
        assert_eq!(big.plus(big).rx_bytes, u64::MAX);
    }
}
