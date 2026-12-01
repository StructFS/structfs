//! In-process networks: [`MemoryNetwork`], the reference provider, and
//! [`Switch`], which links an assembly's blocks. Both are one `Fabric` — a
//! set of hosts with ports — seen from one host; no sockets anywhere.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use structfs_core_store::{DetachedFuture, Error, Value};
use structfs_service::handles::DuplexStream;

use crate::cells::{Conn, Datagram, Incoming, Listener, Reason, Sender, Socket};
use crate::engine::{engine_store, Backend, Engine, Limits};
use crate::schema::{
    interface, is_local_host, BindRequest, ConnectRequest, Endpoint, ListenRequest, WILDCARD,
};

/// The first port handed out for port 0 and for connecting sides.
pub const EPHEMERAL_PORTS: std::ops::RangeInclusive<u16> = 49_152..=65_535;

/// A source of guest-side ephemeral ports: what a [`Policy`](crate::Policy)
/// shows as the `local` port of an outbound connection, in place of the
/// host's. [`counter`](Self::counter) counts through [`EPHEMERAL_PORTS`]
/// on its own; [`SwitchEndpoint::ephemeral_ports`] draws from the
/// endpoint's own counter, so the guest sees one port space whichever side
/// a connection leaves by, and reserves the port there while it is held.
#[derive(Clone)]
pub struct EphemeralPorts(Arc<dyn Fn() -> Option<PortLease> + Send + Sync>);

/// A port taken from [`EphemeralPorts`], held for as long as the lease
/// lives: a switch endpoint's port is reserved in its port table (no
/// listener or connection of the endpoint takes it) until the lease drops.
pub struct PortLease {
    port: u16,
    release: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl PortLease {
    /// The port.
    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for PortLease {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            release();
        }
    }
}

impl std::fmt::Debug for PortLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PortLease({})", self.port)
    }
}

impl EphemeralPorts {
    /// Ports counted up from the start of [`EPHEMERAL_PORTS`], wrapping;
    /// nothing is reserved.
    pub fn counter() -> Self {
        let next = Mutex::new(*EPHEMERAL_PORTS.start());
        Self(Arc::new(move || {
            let mut next = next.lock().unwrap_or_else(|e| e.into_inner());
            let port = *next;
            *next = if port == *EPHEMERAL_PORTS.end() {
                *EPHEMERAL_PORTS.start()
            } else {
                port + 1
            };
            Some(PortLease {
                port,
                release: None,
            })
        }))
    }

    /// The next port, `None` when the source has none to give (its switch
    /// endpoint is gone, or every port is taken).
    pub fn next(&self) -> Option<PortLease> {
        (self.0)()
    }
}

impl Default for EphemeralPorts {
    fn default() -> Self {
        Self::counter()
    }
}

impl std::fmt::Debug for EphemeralPorts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EphemeralPorts")
    }
}

/// The loopback interface every in-process host has.
fn loopback() -> (String, Vec<String>) {
    ("lo".into(), vec!["127.0.0.1".into(), "::1".into()])
}

struct Host {
    interfaces: BTreeMap<String, Vec<String>>,
    tcp: BTreeMap<u16, Weak<Listener>>,
    udp: BTreeMap<u16, Weak<Socket>>,
    /// TCP ports leased to connections that leave by another side
    /// ([`SwitchEndpoint::ephemeral_ports`]).
    reserved: std::collections::BTreeSet<u16>,
    /// Which host this is among those its key has named: a lease frees
    /// its port only on the host that granted it.
    incarnation: u64,
    next_ephemeral: u16,
    /// A switch endpoint's scope (its assembly instance): hosts reach by
    /// name, and by address, only hosts of the same scope.
    scope: Option<String>,
    /// A switch endpoint's links: name → the local name of a peer in its
    /// scope ([`SwitchEndpoint::link`]).
    links: BTreeMap<String, String>,
    /// Names the switch owns for this endpoint, live or not
    /// ([`SwitchEndpoint::reserve`]; its links too), as [`name_key`]s.
    owned_names: std::collections::BTreeSet<String>,
}

/// A name as the switch compares names (endpoints, links, reserved names,
/// scripted names): lowercase, without trailing dots, as a resolver does.
fn name_key(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

impl Host {
    fn new(interfaces: BTreeMap<String, Vec<String>>) -> Self {
        Self {
            interfaces,
            tcp: BTreeMap::new(),
            udp: BTreeMap::new(),
            reserved: Default::default(),
            incarnation: 0,
            next_ephemeral: *EPHEMERAL_PORTS.start(),
            scope: None,
            links: BTreeMap::new(),
            owned_names: Default::default(),
        }
    }

    /// Whether the switch owns `name` for this host.
    fn reserves(&self, name: &str) -> bool {
        self.owned_names.contains(&name_key(name))
    }

    /// The peer a link named `name` (however spelled) names.
    fn link(&self, name: &str) -> Option<&String> {
        let key = name_key(name);
        self.links
            .iter()
            .find(|(link, _)| name_key(link) == key)
            .map(|(_, peer)| peer)
    }

    /// Every address of every interface; the first non-loopback one first.
    fn addrs(&self) -> Vec<String> {
        let mut addrs: Vec<String> = self
            .interfaces
            .iter()
            .filter(|(name, _)| name.as_str() != "lo")
            .flat_map(|(_, addrs)| addrs.iter().cloned())
            .collect();
        addrs.extend(self.interfaces.get("lo").into_iter().flatten().cloned());
        addrs
    }

    /// Whether `addr` reaches this host: its own addresses, and every
    /// loopback or unspecified spelling (a host's loopback is its own).
    fn owns(&self, addr: &str) -> bool {
        let key = name_key(addr);
        is_local_host(addr) || self.addrs().iter().any(|a| a == addr || name_key(a) == key)
    }

    /// The next ephemeral port, skipping ports in use.
    fn ephemeral(&mut self, taken: impl Fn(&Self, u16) -> bool) -> Result<u16, Error> {
        let span = EPHEMERAL_PORTS.len();
        for _ in 0..span {
            let port = self.next_ephemeral;
            self.next_ephemeral = if port == *EPHEMERAL_PORTS.end() {
                *EPHEMERAL_PORTS.start()
            } else {
                port + 1
            };
            if !taken(self, port) {
                return Ok(port);
            }
        }
        Err(Error::resource_limit("no free ephemeral port"))
    }
}

fn tcp_taken(host: &Host, port: u16) -> bool {
    host.reserved.contains(&port) || host.tcp.get(&port).is_some_and(|l| l.strong_count() > 0)
}

fn udp_taken(host: &Host, port: u16) -> bool {
    host.udp.get(&port).is_some_and(|s| s.strong_count() > 0)
}

#[derive(Default)]
struct FabricState {
    /// By unique key (a switch endpoint's full path).
    hosts: BTreeMap<String, Host>,
    /// Scripted names, global.
    names: BTreeMap<String, Vec<String>>,
    /// Switch endpoints by (scope, local name) → key.
    scoped: BTreeMap<(String, String), String>,
    /// The last host incarnation handed out.
    incarnations: u64,
}

/// Hosts with ports, linked in-process.
#[derive(Default)]
pub(crate) struct Fabric {
    state: Mutex<FabricState>,
}

impl Fabric {
    fn lock(&self) -> MutexGuard<'_, FabricState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl FabricState {
    /// The endpoint of `scope` named `name` (however spelled): its key and
    /// its own name.
    fn endpoint(&self, scope: &str, name: &str) -> Option<(String, String)> {
        let key = name_key(name);
        self.scoped
            .iter()
            .find(|((s, n), _)| s == scope && name_key(n) == key)
            .map(|((_, n), k)| (k.clone(), n.clone()))
    }

    /// A scripted name's addresses (however spelled).
    fn scripted(&self, name: &str) -> Option<Vec<String>> {
        let key = name_key(name);
        self.names
            .iter()
            .find(|(n, _)| n.as_str() == name || name_key(n) == key)
            .map(|(_, addrs)| addrs.clone())
    }

    /// Which host `target` names from `from`, and the address it is reached
    /// by: loopback and the host's own addresses reach itself, then the name
    /// table, then any host owning the address.
    fn locate(&self, from: &str, target: &str) -> Option<(String, String)> {
        let here = self.hosts.get(from)?;
        let lower = target.to_ascii_lowercase();
        if lower == "localhost" || lower.ends_with(".localhost") {
            return Some((from.into(), "127.0.0.1".into()));
        }
        if here.owns(target) {
            return Some((from.into(), target.into()));
        }
        if let Some(scope) = &here.scope {
            // A link names a peer by another name; it is reached by its own.
            let name = here.link(target).map_or(target, String::as_str);
            if let Some((key, name)) = self.endpoint(scope, name) {
                return Some((key, name));
            }
        }
        let addrs = self.scripted(target).unwrap_or_else(|| vec![target.into()]);
        addrs.iter().find_map(|addr| {
            if here.owns(addr) {
                return Some((from.to_string(), addr.clone()));
            }
            self.hosts
                .iter()
                .find(|(_, host)| host.scope == here.scope && host.addrs().contains(addr))
                .map(|(name, _)| (name.clone(), addr.clone()))
        })
    }

    /// Check that `addr` is one `host` may bind.
    fn bindable(&self, host: &str, addr: &Option<String>) -> Result<String, Error> {
        let Some(addr) = addr else {
            return Ok("0.0.0.0".into());
        };
        if WILDCARD.contains(&addr.as_str()) || self.hosts[host].owns(addr) {
            return Ok(if addr == "localhost" {
                "127.0.0.1".into()
            } else {
                addr.clone()
            });
        }
        Err(Error::invalid_argument(format!(
            "'{addr}' is not a local address"
        )))
    }
}

/// One host's view of a fabric.
struct FabricBackend {
    fabric: Arc<Fabric>,
    host: String,
}

/// The address `host` speaks from when it reached a peer by `reached_by`:
/// loopback answers loopback; otherwise the host's first address.
fn host_addr(state: &FabricState, host: &str, reached_by: &str) -> String {
    if is_local_host(reached_by) {
        return reached_by.to_string();
    }
    state.hosts[host]
        .addrs()
        .into_iter()
        .next()
        .unwrap_or_else(|| "127.0.0.1".into())
}

impl Drop for FabricBackend {
    /// The view is gone (its engine closed its handles): its host leaves
    /// the fabric, freeing a switch endpoint's key and name.
    fn drop(&mut self) {
        let mut state = self.fabric.lock();
        if let Some(host) = state.hosts.remove(&self.host) {
            if let Some(scope) = host.scope {
                state
                    .scoped
                    .retain(|(s, _), key| !(*s == scope && *key == self.host));
            }
        }
    }
}

impl Backend for FabricBackend {
    fn interfaces(&self) -> Value {
        let state = self.fabric.lock();
        Value::Map(
            state.hosts[&self.host]
                .interfaces
                .iter()
                .map(|(name, addrs)| {
                    let mtu = if name == "lo" { 65_536 } else { 1_500 };
                    (name.clone(), interface(addrs, mtu, true))
                })
                .collect(),
        )
    }

    fn names(&self) -> BTreeMap<String, Vec<String>> {
        let state = self.fabric.lock();
        let mut names = state.names.clone();
        // The endpoints of this host's own scope, by local name.
        if let Some(host) = state.hosts.get(&self.host) {
            if let Some(scope) = &host.scope {
                for (scope_of, name) in state.scoped.keys() {
                    if scope_of == scope {
                        names.insert(name.clone(), vec![name.clone()]);
                    }
                }
                // A link resolves to its peer while the peer is there.
                for (link, peer) in &host.links {
                    if let Some((_, peer)) = state.endpoint(scope, peer) {
                        names.insert(link.clone(), vec![peer]);
                    }
                }
            }
        }
        names.insert("localhost".into(), vec!["127.0.0.1".into(), "::1".into()]);
        names
    }

    /// Names compare as a resolver compares them ([`name_key`]): `DB.`
    /// is `db`.
    fn resolve(&self, name: &str) -> Result<Option<Vec<String>>, Error> {
        let mut names = self.names();
        let key = name_key(name);
        let known = names.remove(name).or_else(|| {
            names
                .into_iter()
                .find(|(n, _)| name_key(n) == key)
                .map(|(_, addrs)| addrs)
        });
        Ok(known.or_else(|| {
            let state = self.fabric.lock();
            let here = state.hosts.get(&self.host);
            let scope = here.map(|h| h.scope.clone());
            if is_local_host(name)
                || state
                    .hosts
                    .values()
                    .any(|host| Some(&host.scope) == scope.as_ref() && host.owns(name))
            {
                return Some(vec![name.to_string()]);
            }
            // A name the switch owns is the switch's even while nothing
            // answers to it: known, with no address (never another side's).
            here.filter(|host| host.reserves(name)).map(|_| Vec::new())
        }))
    }

    fn links(&self) -> Vec<String> {
        let state = self.fabric.lock();
        state
            .hosts
            .get(&self.host)
            .map(|host| host.links.keys().cloned().collect())
            .unwrap_or_default()
    }

    fn listen(
        &self,
        request: &ListenRequest,
        backlog: usize,
        _: &Limits,
    ) -> Result<Arc<Listener>, Error> {
        let mut state = self.fabric.lock();
        let addr = state.bindable(&self.host, &request.addr)?;
        let host = state.hosts.get_mut(&self.host).expect("the view's host");
        let port = match request.port {
            0 => host.ephemeral(tcp_taken)?,
            port if tcp_taken(host, port) => {
                return Err(Error::conflict(format!("port {port} is taken")))
            }
            port => port,
        };
        let listener = Arc::new(Listener::new(
            Endpoint::new(addr, port).to_string(),
            false,
            backlog,
        ));
        host.tcp.insert(port, Arc::downgrade(&listener));
        let (fabric, name, weak) = (
            Arc::downgrade(&self.fabric),
            self.host.clone(),
            Arc::downgrade(&listener),
        );
        listener.on_close(Box::new(move || {
            let Some(fabric) = fabric.upgrade() else {
                return;
            };
            let mut state = fabric.lock();
            if let Some(host) = state.hosts.get_mut(&name) {
                if host.tcp.get(&port).is_some_and(|l| l.ptr_eq(&weak)) {
                    host.tcp.remove(&port);
                }
            }
        }));
        Ok(listener)
    }

    fn connect(
        &self,
        request: &ConnectRequest,
        conn: Arc<Conn>,
        limits: &Limits,
    ) -> Result<(), Error> {
        self.connect_now(request, &conn, limits);
        Ok(())
    }

    fn bind(&self, request: &BindRequest, limits: &Limits) -> Result<Arc<Socket>, Error> {
        self.bind_now(request, limits)
    }
}

impl FabricBackend {
    /// Connect at once: the fabric pairs streams in-process.
    fn connect_now(&self, request: &ConnectRequest, conn: &Conn, limits: &Limits) {
        let mut state = self.fabric.lock();
        let Some((target, addr)) = state.locate(&self.host, &request.to.host) else {
            // A name the switch owns, with no one behind it now (a peer not
            // started yet, or stopped): refused, as a host with no listener.
            let reserved = state.hosts[&self.host].reserves(&request.to.host);
            return conn.fail(if reserved {
                Reason::Refused
            } else {
                Reason::Unreachable
            });
        };
        let Some(listener) = state.hosts[&target]
            .tcp
            .get(&request.to.port)
            .and_then(Weak::upgrade)
        else {
            return conn.fail(Reason::Refused);
        };
        let local_addr = if target == self.host {
            addr.clone()
        } else {
            host_addr(&state, &self.host, &addr)
        };
        let Ok(port) = state
            .hosts
            .get_mut(&self.host)
            .expect("the view's host")
            .ephemeral(tcp_taken)
        else {
            return conn.fail(Reason::Unreachable);
        };
        drop(state);
        let local = Endpoint::new(local_addr, port).to_string();
        let remote = Endpoint::new(addr, request.to.port).to_string();
        let (ours, theirs) = DuplexStream::pair(limits.stream_capacity).expect("positive capacity");
        let offered = listener.offer(Incoming {
            stream: theirs,
            local: remote.clone(),
            remote: local.clone(),
            control: None,
        });
        match offered {
            Ok(()) => conn.open(ours, local, Some(remote), None),
            Err(_) => conn.fail(Reason::Refused),
        }
    }

    fn bind_now(&self, request: &BindRequest, limits: &Limits) -> Result<Arc<Socket>, Error> {
        let mut state = self.fabric.lock();
        let addr = state.bindable(&self.host, &request.addr)?;
        let host = state.hosts.get_mut(&self.host).expect("the view's host");
        let port = match request.port {
            0 => host.ephemeral(udp_taken)?,
            port if udp_taken(host, port) => {
                return Err(Error::conflict(format!("udp port {port} is taken")))
            }
            port => port,
        };
        let local = Endpoint::new(addr, port).to_string();
        let sender = Arc::new(FabricSender {
            fabric: Arc::downgrade(&self.fabric),
            host: self.host.clone(),
            port,
        });
        let socket = Arc::new(Socket::new(
            local,
            limits.datagram_queue,
            limits.datagram_bytes,
            sender,
        ));
        host.udp.insert(port, Arc::downgrade(&socket));
        let (fabric, name, weak) = (
            Arc::downgrade(&self.fabric),
            self.host.clone(),
            Arc::downgrade(&socket),
        );
        socket.on_close(Box::new(move || {
            let Some(fabric) = fabric.upgrade() else {
                return;
            };
            let mut state = fabric.lock();
            if let Some(host) = state.hosts.get_mut(&name) {
                if host.udp.get(&port).is_some_and(|s| s.ptr_eq(&weak)) {
                    host.udp.remove(&port);
                }
            }
        }));
        Ok(socket)
    }
}

struct FabricSender {
    fabric: Weak<Fabric>,
    host: String,
    port: u16,
}

impl Sender for FabricSender {
    fn send(&self, to: Endpoint, bytes: Vec<u8>) -> DetachedFuture<()> {
        if let Some(fabric) = self.fabric.upgrade() {
            let state = fabric.lock();
            if let Some((target, addr)) = state.locate(&self.host, &to.host) {
                let from_addr = if target == self.host {
                    addr
                } else {
                    host_addr(&state, &self.host, &addr)
                };
                let socket = state.hosts[&target]
                    .udp
                    .get(&to.port)
                    .and_then(Weak::upgrade);
                drop(state);
                if let Some(socket) = socket {
                    socket.deliver(Datagram {
                        from: Endpoint::new(from_addr, self.port).to_string(),
                        bytes,
                    });
                }
            }
        }
        Box::pin(async { Ok(()) })
    }

    fn writable(&self) -> DetachedFuture<()> {
        // Delivery is immediate: there is always room to send.
        Box::pin(async { Ok(()) })
    }
}

// ── MemoryNetwork ───────────────────────────────────────────────────

/// The in-process reference network: the `MemoryStore` of networks.
///
/// One host with a loopback interface (`lo`: `127.0.0.1`, `::1`) and any
/// interfaces configured with [`with_interface`](Self::with_interface). Its
/// listeners and connectors reach each other over every one of its
/// addresses; a scripted name table ([`with_name`](Self::with_name)) maps
/// names onto addresses (a name whose addresses are not this host's is
/// unreachable). Deterministic: ports, ids and data movement depend only on
/// the operations issued.
///
/// Clones share the network and its handle tables (one view).
#[derive(Clone)]
pub struct MemoryNetwork {
    engine: Arc<Engine>,
    fabric: Arc<Fabric>,
}

impl Default for MemoryNetwork {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryNetwork {
    /// A network with only loopback, and the default [`Limits`].
    pub fn new() -> Self {
        Self::with_limits(Limits::default())
    }

    /// A network with only loopback, bounded by `limits`.
    pub fn with_limits(limits: Limits) -> Self {
        let fabric = Arc::new(Fabric::default());
        fabric
            .lock()
            .hosts
            .insert("memory".into(), Host::new(BTreeMap::from([loopback()])));
        let engine = Engine::new(
            FabricBackend {
                fabric: fabric.clone(),
                host: "memory".into(),
            },
            limits,
        );
        Self { engine, fabric }
    }

    /// Add (or replace) an interface with these addresses.
    #[must_use]
    pub fn with_interface<S: Into<String>>(
        self,
        name: impl Into<String>,
        addrs: impl IntoIterator<Item = S>,
    ) -> Self {
        let addrs = addrs.into_iter().map(Into::into).collect();
        self.fabric
            .lock()
            .hosts
            .get_mut("memory")
            .expect("the memory host")
            .interfaces
            .insert(name.into(), addrs);
        self
    }

    /// Script a name: `resolve/{name}` reads these addresses, and connects
    /// and sends to the name reach them.
    #[must_use]
    pub fn with_name<S: Into<String>>(
        self,
        name: impl Into<String>,
        addrs: impl IntoIterator<Item = S>,
    ) -> Self {
        let addrs = addrs.into_iter().map(Into::into).collect();
        self.fabric.lock().names.insert(name.into(), addrs);
        self
    }
}

engine_store!(MemoryNetwork);

// ── Switch ──────────────────────────────────────────────────────────

/// A network shared by an assembly's blocks, with no sockets.
///
/// Each block gets an [`endpoint`](Self::endpoint) named for it: a full
/// provider view whose listeners bind the endpoint's own ports. A connect
/// from any endpoint to `{name}:{port}` pairs a [`DuplexStream`] with that
/// endpoint's listener; datagrams to `{name}:{port}` reach its socket. An
/// endpoint reaches itself over loopback too. `resolve/{name}` knows every
/// endpoint.
#[derive(Clone, Default)]
pub struct Switch {
    fabric: Arc<Fabric>,
    limits: Limits,
}

impl Switch {
    /// An empty switch; endpoints get the default [`Limits`].
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty switch whose endpoints are each bounded by `limits`.
    pub fn with_limits(limits: Limits) -> Self {
        Self {
            fabric: Arc::default(),
            limits,
        }
    }

    /// The view for the block `name` (a host name: `web`, `db`) in the
    /// switch's top scope: [`scoped_endpoint("", name)`](Self::scoped_endpoint).
    pub fn endpoint(&self, name: &str) -> Result<SwitchEndpoint, Error> {
        self.scoped_endpoint("", name)
    }

    /// The view for the block `name` of the assembly instance `scope` (a
    /// path, `""` for the top). Its key — `{scope}/{name}`, or `name` at the
    /// top — is unique: asking for a live key again is `Conflict`, never a
    /// shared host. Blocks reach each other by local name only within one
    /// scope, so two assemblies may each have a `web`. A name
    /// [`check_endpoint_name`] refuses is `InvalidArgument`. The key is free
    /// again once the view (every clone) is dropped.
    pub fn scoped_endpoint(&self, scope: &str, name: &str) -> Result<SwitchEndpoint, Error> {
        let budget = crate::BufferBudget::new(self.limits.buffer_bytes);
        self.budgeted_endpoint(scope, name, budget)
    }

    /// [`scoped_endpoint`](Self::scoped_endpoint), charging its buffers to
    /// `budget` — shared with the other layers of the block's view, so the
    /// block's buffers are bounded once.
    pub fn budgeted_endpoint(
        &self,
        scope: &str,
        name: &str,
        budget: crate::BufferBudget,
    ) -> Result<SwitchEndpoint, Error> {
        check_endpoint_name(name)?;
        let key = if scope.is_empty() {
            name.to_string()
        } else {
            format!("{scope}/{name}")
        };
        {
            let mut state = self.fabric.lock();
            if state.hosts.contains_key(&key) || state.endpoint(scope, name).is_some() {
                return Err(Error::conflict(format!(
                    "the switch already has an endpoint '{key}'"
                )));
            }
            let mut host = Host::new(BTreeMap::from([
                loopback(),
                ("switch".to_string(), vec![name.to_string()]),
            ]));
            host.scope = Some(scope.to_string());
            // Its own name, however spelled, is the switch's too.
            host.owned_names.insert(name_key(name));
            state.incarnations += 1;
            host.incarnation = state.incarnations;
            state.hosts.insert(key.clone(), host);
            state
                .scoped
                .insert((scope.to_string(), name.to_string()), key.clone());
        }
        let engine = Engine::with_budget(
            FabricBackend {
                fabric: self.fabric.clone(),
                host: key.clone(),
            },
            self.limits.clone(),
            budget,
        );
        Ok(SwitchEndpoint {
            engine,
            name: name.to_string(),
            fabric: Arc::downgrade(&self.fabric),
            key,
        })
    }

    /// The endpoint keys, sorted.
    pub fn endpoints(&self) -> Vec<String> {
        self.fabric.lock().hosts.keys().cloned().collect()
    }
}

/// Whether `name` can name a switch endpoint (or a link): a host name with
/// no `:`, `/`, `@`, brackets, whitespace or `*`, and neither a loopback or
/// unspecified spelling nor an address literal in any spelling a resolver
/// accepts ([`parse_ip`](crate::parse_ip)) ([`Switch::scoped_endpoint`],
/// [`SwitchEndpoint::link`], [`SwitchEndpoint::reserve`]).
///
/// # Errors
///
/// `InvalidArgument` saying why not.
pub fn check_endpoint_name(name: &str) -> Result<(), Error> {
    crate::schema::check_host(name)?;
    if name.contains(':') || is_local_host(name) || WILDCARD.contains(&name) {
        return Err(Error::invalid_argument(format!(
            "'{name}' cannot name a switch endpoint"
        )));
    }
    // A pattern character would read as a rule beside `allow`; an address
    // literal (in any spelling a resolver accepts) would split one address
    // between the switch and the other side of a union.
    if name.contains('*') {
        return Err(Error::invalid_argument(format!(
            "'{name}' cannot name a switch endpoint: '*' is a pattern, not a name"
        )));
    }
    if crate::schema::parse_ip(name).is_some() {
        return Err(Error::invalid_argument(format!(
            "'{name}' cannot name a switch endpoint: it is an address"
        )));
    }
    Ok(())
}

/// One block's view of a [`Switch`]. Clones share the view.
#[derive(Clone)]
pub struct SwitchEndpoint {
    engine: Arc<Engine>,
    name: String,
    fabric: Weak<Fabric>,
    key: String,
}

impl SwitchEndpoint {
    /// The endpoint's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Link `name` to the peer `peer` of this endpoint's scope: connects
    /// and datagrams to `name` reach `peer` (and read back with the peer's
    /// own name), `resolve/{name}` answers the peer's while it is there,
    /// and the view's `policy` lists the link. A link never leaves the
    /// switch, so it needs no grant. It shadows a peer called `name`.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` when either name cannot name a switch endpoint,
    /// or `name` is the endpoint's own; `Conflict` once the endpoint is
    /// gone.
    pub fn link(&self, name: &str, peer: &str) -> Result<(), Error> {
        check_endpoint_name(name)?;
        check_endpoint_name(peer)?;
        if name_key(name) == name_key(&self.name) {
            return Err(Error::invalid_argument(format!(
                "'{name}' is the endpoint's own name"
            )));
        }
        let fabric = self
            .fabric
            .upgrade()
            .ok_or_else(|| Error::conflict("the switch is gone"))?;
        let mut state = fabric.lock();
        let host = state
            .hosts
            .get_mut(&self.key)
            .ok_or_else(|| Error::conflict("the endpoint is gone"))?;
        let key = name_key(name);
        host.links.retain(|link, _| name_key(link) != key);
        host.links.insert(name.to_string(), peer.to_string());
        host.owned_names.insert(key);
        Ok(())
    }

    /// Mark `names` (an assembly's peer blocks) as the switch's own for
    /// this endpoint, live or not: while no endpoint answers to one,
    /// `resolve/{name}` reads `{addrs: []}` and a connect to it fails
    /// `refused` — so a [`Union`](crate::Union) keeps it on the switch and
    /// never hands it to its other side (a host's DNS). Links are reserved
    /// as they are made. Names compare without case or a trailing dot.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for a name that cannot name a switch endpoint;
    /// `Conflict` once the endpoint is gone.
    pub fn reserve<'a>(&self, names: impl IntoIterator<Item = &'a str>) -> Result<(), Error> {
        let names: Vec<&str> = names.into_iter().collect();
        for name in &names {
            check_endpoint_name(name)?;
        }
        let fabric = self
            .fabric
            .upgrade()
            .ok_or_else(|| Error::conflict("the switch is gone"))?;
        let mut state = fabric.lock();
        let host = state
            .hosts
            .get_mut(&self.key)
            .ok_or_else(|| Error::conflict("the endpoint is gone"))?;
        host.owned_names.extend(names.into_iter().map(name_key));
        Ok(())
    }

    /// Ports from this endpoint's own ephemeral counter (the one its
    /// connections take theirs from, skipping its listeners' ports): give
    /// them to the [`Policy`](crate::Policy) on the other side of a
    /// [`Union`](crate::Union), and the block's outbound connections show
    /// local ports of one space, whichever side they leave by. None once
    /// the endpoint is gone.
    pub fn ephemeral_ports(&self) -> EphemeralPorts {
        let (fabric, key) = (self.fabric.clone(), self.key.clone());
        EphemeralPorts(Arc::new(move || {
            let shared = fabric.upgrade()?;
            let mut state = shared.lock();
            let host = state.hosts.get_mut(&key)?;
            let port = host.ephemeral(tcp_taken).ok()?;
            host.reserved.insert(port);
            let incarnation = host.incarnation;
            let (fabric, key) = (fabric.clone(), key.clone());
            Some(PortLease {
                port,
                release: Some(Box::new(move || {
                    if let Some(fabric) = fabric.upgrade() {
                        // Only the host that granted it: a later endpoint
                        // under the same key holds its own reservations.
                        if let Some(host) = fabric
                            .lock()
                            .hosts
                            .get_mut(&key)
                            .filter(|host| host.incarnation == incarnation)
                        {
                            host.reserved.remove(&port);
                        }
                    }
                })),
            })
        }))
    }
}

engine_store!(SwitchEndpoint);

#[cfg(test)]
mod tests {
    use super::*;
    use structfs_core_store::{path, DetachedReader, DetachedWriter, Path, Record};

    async fn write<S: DetachedWriter>(s: &mut S, p: &str, v: Value) -> Result<Path, Error> {
        s.write_detached(&Path::parse(p).unwrap(), Record::parsed(v))
            .await
    }

    async fn read<S: DetachedReader>(s: &mut S, p: &str) -> Option<Value> {
        s.read_detached(&Path::parse(p).unwrap())
            .await
            .unwrap()
            .map(|r| r.as_value().unwrap().clone())
    }

    fn listen(port: i64) -> Value {
        crate::schema::map([("port", Value::from(port))])
    }

    fn connect(to: &str) -> Value {
        crate::schema::map([("to", Value::from(to))])
    }

    async fn state<S: DetachedReader>(s: &mut S, conn: &Path) -> Value {
        read(s, &format!("{conn}/state")).await.unwrap()
    }

    #[tokio::test]
    async fn interfaces_and_names_are_configurable() {
        let mut net = MemoryNetwork::new()
            .with_interface("eth0", ["10.0.0.2"])
            .with_name("db", ["10.0.0.2"])
            .with_name("far", ["10.9.9.9"]);
        assert_eq!(
            read(&mut net, "interfaces/eth0/addrs/0").await,
            Some(Value::from("10.0.0.2"))
        );
        assert_eq!(
            read(&mut net, "interfaces/lo/mtu").await,
            Some(Value::Integer(65_536))
        );
        assert_eq!(
            read(&mut net, "resolve/db/addrs/0").await,
            Some(Value::from("10.0.0.2"))
        );
        // An address is not a path component, so it is spelled encoded.
        let spelled = structfs_core_store::PathComponent::encode("10.0.0.2");
        assert!(read(&mut net, &format!("resolve/{spelled}"))
            .await
            .is_some());
        assert_eq!(read(&mut net, "resolve/nowhere").await, None);
        assert_eq!(
            read(&mut net, "resolve/_N_plain").await,
            None,
            "a non-canonical spelling names nothing"
        );

        // `db` is this host: a listener on eth0 is reachable through it.
        write(
            &mut net,
            "tcp/listen",
            crate::schema::map([
                ("port", Value::from(5432i64)),
                ("addr", Value::from("10.0.0.2")),
            ]),
        )
        .await
        .unwrap();
        let conn = write(&mut net, "tcp/connect", connect("db:5432"))
            .await
            .unwrap();
        assert_eq!(state(&mut net, &conn).await, Value::from("open"));
        assert_eq!(
            read(&mut net, &format!("{conn}/remote")).await,
            Some(Value::from("10.0.0.2:5432"))
        );
        let far = write(&mut net, "tcp/connect", connect("far:1"))
            .await
            .unwrap();
        assert_eq!(state(&mut net, &far).await, Value::from("failed"));
        assert_eq!(
            read(&mut net, &format!("{far}/reason")).await,
            Some(Value::from("unreachable"))
        );
        // Only local addresses bind.
        let bad = write(
            &mut net,
            "tcp/listen",
            crate::schema::map([
                ("port", Value::from(1i64)),
                ("addr", Value::from("10.9.9.9")),
            ]),
        )
        .await;
        assert!(matches!(bad, Err(Error::InvalidArgument { .. })));
        let local = write(
            &mut net,
            "tcp/listen",
            crate::schema::map([
                ("port", Value::from(2i64)),
                ("addr", Value::from("localhost")),
            ]),
        )
        .await
        .unwrap();
        assert_eq!(
            read(&mut net, &format!("{local}/local")).await,
            Some(Value::from("127.0.0.1:2"))
        );
    }

    #[tokio::test]
    async fn ephemeral_ports_skip_taken_ones_and_closed_ports_free() {
        let mut net = MemoryNetwork::new();
        let fixed = write(&mut net, "tcp/listen", listen(49_152)).await.unwrap();
        let auto = write(&mut net, "tcp/listen", listen(0)).await.unwrap();
        assert_eq!(
            read(&mut net, &format!("{auto}/local")).await,
            Some(Value::from("0.0.0.0:49153"))
        );
        assert!(matches!(
            write(&mut net, "tcp/listen", listen(49_152)).await,
            Err(Error::Conflict { .. })
        ));
        write(&mut net, &fixed.to_string(), Value::Null)
            .await
            .unwrap();
        write(&mut net, "tcp/listen", listen(49_152)).await.unwrap();

        let mut host = Host::new(BTreeMap::from([loopback()]));
        host.next_ephemeral = *EPHEMERAL_PORTS.end();
        assert_eq!(host.ephemeral(|_, _| false).unwrap(), 65_535);
        assert_eq!(host.next_ephemeral, 49_152, "wraps");
        assert!(matches!(
            host.ephemeral(|_, _| true),
            Err(Error::ResourceLimit { .. })
        ));
    }

    #[tokio::test]
    async fn a_full_backlog_refuses_and_dropping_a_view_frees_its_ports() {
        let switch = Switch::new();
        let mut web = switch.endpoint("web").unwrap();
        let mut client = switch.endpoint("client").unwrap();
        write(
            &mut web,
            "tcp/listen",
            crate::schema::map([("port", Value::from(80i64)), ("backlog", Value::from(1i64))]),
        )
        .await
        .unwrap();
        let first = write(&mut client, "tcp/connect", connect("web:80"))
            .await
            .unwrap();
        assert_eq!(state(&mut client, &first).await, Value::from("open"));
        assert_eq!(
            read(&mut client, &format!("{first}/local")).await,
            Some(Value::from("client:49152"))
        );
        let second = write(&mut client, "tcp/connect", connect("web:80"))
            .await
            .unwrap();
        assert_eq!(
            read(&mut client, &format!("{second}/reason")).await,
            Some(Value::from("refused"))
        );
        // Datagrams carry the sender's switch address.
        let sock = write(&mut web, "udp/bind", listen(53)).await.unwrap();
        let out = write(&mut client, "udp/bind", listen(0)).await.unwrap();
        write(
            &mut client,
            &format!("{out}/send"),
            crate::schema::map([("to", Value::from("web:53")), ("bytes", Value::from("q"))]),
        )
        .await
        .unwrap();
        assert!(
            matches!(
                web.read_detached(&Path::parse(&format!("{sock}/recv/from")).unwrap())
                    .await,
                Err(Error::InvalidArgument { .. })
            ),
            "recv is consumed whole, not navigated"
        );
        // Unknown destinations drop.
        write(
            &mut client,
            &format!("{out}/send"),
            crate::schema::map([
                ("to", Value::from("nowhere:53")),
                ("bytes", Value::from("q")),
            ]),
        )
        .await
        .unwrap();

        drop(web);
        let mut web = switch.endpoint("web").unwrap();
        write(&mut web, "tcp/listen", listen(80)).await.unwrap();
        write(&mut web, "udp/bind", listen(53)).await.unwrap();
        assert_eq!(switch.endpoints(), vec!["client".to_string(), "web".into()]);
        assert_eq!(web.name(), "web");
        for bad in ["", "a:b", "localhost", "0.0.0.0", "a b"] {
            assert!(switch.endpoint(bad).is_err(), "{bad}");
        }
        assert!(matches!(
            write(&mut web, "udp/bind", listen(53)).await,
            Err(Error::Conflict { .. })
        ));
        let _ = path!("");
    }

    /// Endpoint keys are unique; names resolve within one scope only, so
    /// two assemblies' `web`s are two hosts; loopback aliases stay home.
    #[tokio::test]
    async fn scoped_endpoints_are_unique_and_names_stay_in_their_scope() {
        let switch = Switch::new();
        let mut a_web = switch.scoped_endpoint("a", "web").unwrap();
        let mut a_db = switch.scoped_endpoint("a", "db").unwrap();
        let mut b_web = switch.scoped_endpoint("a/b", "web").unwrap();
        assert!(matches!(
            switch.scoped_endpoint("a", "web"),
            Err(Error::Conflict { .. })
        ));
        assert_eq!(switch.endpoints(), ["a/b/web", "a/db", "a/web"]);
        write(&mut a_web, "tcp/listen", listen(80)).await.unwrap();
        write(&mut b_web, "tcp/listen", listen(81)).await.unwrap();
        // `db` reaches its own scope's `web` (on 80), not the nested one's.
        let to_a = write(&mut a_db, "tcp/connect", connect("web:80"))
            .await
            .unwrap();
        assert_eq!(state(&mut a_db, &to_a).await, Value::from("open"));
        let to_b = write(&mut a_db, "tcp/connect", connect("web:81"))
            .await
            .unwrap();
        assert_eq!(
            read(&mut a_db, &format!("{to_b}/reason")).await,
            Some(Value::from("refused"))
        );
        assert!(read(&mut a_db, "resolve/web").await.is_some());
        assert!(read(&mut b_web, "resolve/db").await.is_none());
        let Some(Value::Map(names)) = read(&mut b_web, "resolve").await else {
            panic!("resolve is a map")
        };
        assert!(names.contains_key("web") && !names.contains_key("db"));
        // Every loopback spelling is the endpoint itself.
        for alias in ["127.0.0.2:80", "0.0.0.0:80", "a.localhost:80"] {
            let conn = write(&mut a_web, "tcp/connect", connect(alias))
                .await
                .unwrap();
            assert_eq!(
                state(&mut a_web, &conn).await,
                Value::from("open"),
                "{alias}"
            );
        }
        // A dropped view frees its key.
        drop(b_web);
        switch.scoped_endpoint("a/b", "web").unwrap();
    }

    /// A guest that never reads the aggregate lens (one that watches each
    /// connection's own `ready`) does not grow the ready set: closed
    /// handles leave it, and a release empties it.
    #[tokio::test]
    async fn closed_handles_leave_the_ready_set() {
        let mut net = MemoryNetwork::new();
        write(&mut net, "tcp/listen", listen(7)).await.unwrap();
        for _ in 0..500 {
            let conn = write(&mut net, "tcp/connect", connect("127.0.0.1:7"))
                .await
                .unwrap();
            write(&mut net, &format!("{conn}/tx"), Value::from("x"))
                .await
                .unwrap();
            let link = read(&mut net, "tcp/listeners/0/accept").await.unwrap();
            let accepted = crate::schema::Kind::Conn
                .id_of_link(&link)
                .map(|id| crate::schema::Kind::Conn.path(id))
                .unwrap();
            write(&mut net, &conn.to_string(), Value::Null)
                .await
                .unwrap();
            write(&mut net, &accepted.to_string(), Value::Null)
                .await
                .unwrap();
        }
        assert!(net.engine.candidates() <= 1, "{}", net.engine.candidates());
        let socket = write(&mut net, "udp/bind", listen(9)).await.unwrap();
        write(
            &mut net,
            &format!("{socket}/send"),
            crate::schema::map([
                ("to", Value::from("127.0.0.1:9")),
                ("bytes", Value::from("q")),
            ]),
        )
        .await
        .unwrap();
        assert!(net.engine.candidates() >= 1);
        crate::Release::release(&net);
        assert_eq!(net.engine.candidates(), 0);
    }

    /// A lease frees its port on the endpoint that granted it, not on a
    /// later endpoint under the same key holding the same port.
    #[tokio::test]
    async fn a_lease_frees_only_its_own_endpoints_port() {
        let switch = Switch::new();
        let first = switch.endpoint("web").unwrap();
        let stale = first.ephemeral_ports().next().unwrap();
        drop(first);
        let mut second = switch.endpoint("web").unwrap();
        let held = second.ephemeral_ports().next().unwrap();
        assert_eq!(stale.port(), held.port(), "the same port, two hosts");
        drop(stale);
        assert!(matches!(
            write(&mut second, "tcp/listen", listen(held.port() as i64)).await,
            Err(Error::Conflict { .. })
        ));
        drop(held);
        write(&mut second, "tcp/listen", listen(49_152))
            .await
            .unwrap();
    }

    #[test]
    fn a_dropped_fabric_leaves_closers_and_senders_inert() {
        let fabric = Arc::new(Fabric::default());
        fabric
            .lock()
            .hosts
            .insert("h".into(), Host::new(BTreeMap::from([loopback()])));
        let backend = FabricBackend {
            fabric: fabric.clone(),
            host: "h".into(),
        };
        let listener = backend
            .listen(
                &ListenRequest::from_value(&listen(1)).unwrap(),
                1,
                &Limits::default(),
            )
            .unwrap();
        let socket = backend
            .bind(
                &BindRequest::from_value(&listen(1)).unwrap(),
                &Limits::default(),
            )
            .unwrap();
        drop(backend);
        drop(fabric);
        listener.close();
        socket.close();
        let sent = crate::util::block_on(socket.sender.send(Endpoint::new("h", 1), vec![1]));
        assert!(sent.is_ok());
    }

    /// A link names a peer of the endpoint's scope by another name: it
    /// connects, resolves while the peer is there, is listed in the view's
    /// `policy`, and reads back with the peer's own name; a union keeps it
    /// on the switch.
    #[tokio::test]
    async fn links_name_peers() {
        let switch = Switch::new();
        let mut db = switch.scoped_endpoint("app", "postgres").unwrap();
        let mut web = switch.scoped_endpoint("app", "web").unwrap();
        let other = switch.scoped_endpoint("other", "web").unwrap();
        web.link("database", "postgres").unwrap();
        other.link("database", "postgres").unwrap();
        write(&mut db, "tcp/listen", listen(5432)).await.unwrap();
        let conn = write(&mut web, "tcp/connect", connect("database:5432"))
            .await
            .unwrap();
        assert_eq!(state(&mut web, &conn).await, Value::from("open"));
        assert_eq!(
            read(&mut web, &format!("{conn}/remote")).await,
            Some(Value::from("postgres:5432"))
        );
        assert!(read(&mut web, "resolve/database").await.is_some());
        assert_eq!(
            read(&mut web, "policy/links/database").await,
            Some(Value::Bool(true))
        );
        // No authority of its own: links, and any port listens.
        assert_eq!(
            read(&mut db, "policy").await,
            Some(crate::schema::map([
                ("links", Value::Map(BTreeMap::new())),
                ("allow_unpublished", Value::Bool(true)),
            ]))
        );
        // Another scope's link names that scope's peer: none there, so
        // known but with no address (the switch's name all the same).
        let mut other_view = other.clone();
        assert_eq!(
            read(&mut other_view, "resolve/database").await,
            Some(crate::schema::resolved(&[]))
        );
        let mut union = crate::Union::new(web.clone(), crate::Policy::new(MemoryNetwork::new()));
        let through = write(&mut union, "tcp/connect", connect("database:5432"))
            .await
            .unwrap();
        assert_eq!(state(&mut union, &through).await, Value::from("open"));
        assert_eq!(
            read(&mut union, "policy/links").await,
            Some(crate::schema::map([("database", Value::Bool(true))]))
        );
        for (name, peer) in [
            ("web", "postgres"),
            ("a:b", "postgres"),
            ("x", "localhost"),
            ("x", ""),
            // Patterns and address literals, every spelling.
            ("*", "postgres"),
            ("*.example", "postgres"),
            ("10.0.0.5", "postgres"),
            ("10.0.5", "postgres"),
            ("167772165", "postgres"),
            ("0x0a.0.0.5", "postgres"),
            ("x", "10.0.0.5"),
        ] {
            assert!(web.link(name, peer).is_err(), "{name} -> {peer}");
        }
        assert!(check_endpoint_name("db.example").is_ok());
        assert!(web.reserve(["ok", "a:b"]).is_err());
        // Writes beneath `policy` are refused.
        assert!(matches!(
            write(&mut web, "policy/links", Value::Null).await,
            Err(Error::PermissionDenied { .. })
        ));
    }

    /// The names a switch owns — links and peer block names — stay on the
    /// switch whether or not anyone answers to them: before the peer
    /// starts and after it stops, a union's connect fails `refused` and
    /// its lookup reads `{addrs: []}`, never reaching the other side
    /// (here a network that would answer those names, with a listener).
    #[tokio::test]
    async fn owned_names_never_leave_the_switch() {
        let switch = Switch::new();
        let web = switch.scoped_endpoint("app", "web").unwrap();
        web.link("database", "db").unwrap();
        web.reserve(["db", "web"]).unwrap();
        let mut other = MemoryNetwork::new()
            .with_interface("eth0", ["10.0.0.2"])
            .with_name("db", ["10.0.0.2"])
            .with_name("database", ["10.0.0.2"]);
        write(&mut other, "tcp/listen", listen(5432)).await.unwrap();
        let edge = crate::Policy::new(other.clone()).allow("*:5432").unwrap();
        let mut union = crate::Union::new(web.clone(), edge);
        async fn attempt<S: DetachedReader + DetachedWriter>(
            s: &mut S,
            to: &str,
        ) -> (Value, Value) {
            let conn = write(s, "tcp/connect", connect(to)).await.unwrap();
            read(s, &format!("{conn}/ready/write")).await;
            let state = read(s, &format!("{conn}/state")).await.unwrap();
            let reason = read(s, &format!("{conn}/reason"))
                .await
                .unwrap_or(Value::Null);
            write(s, &conn.to_string(), Value::Null).await.unwrap();
            (state, reason)
        }
        let failed = (Value::from("failed"), Value::from("refused"));
        // Not started yet.
        for to in ["database:5432", "db:5432", "DB.:5432"] {
            assert_eq!(attempt(&mut union, to).await, failed, "{to}");
        }
        for name in ["database", "db"] {
            assert_eq!(
                read(&mut union, &format!("resolve/{name}")).await,
                Some(crate::schema::resolved(&[])),
                "{name}"
            );
        }
        // Running: reached over the switch.
        let mut db = switch.scoped_endpoint("app", "db").unwrap();
        write(&mut db, "tcp/listen", listen(5432)).await.unwrap();
        for to in ["database:5432", "db:5432"] {
            assert_eq!(attempt(&mut union, to).await.0, Value::from("open"), "{to}");
        }
        // Stopped: refused again, still never the other side.
        drop(db);
        for to in ["database:5432", "db:5432"] {
            assert_eq!(attempt(&mut union, to).await, failed, "{to}");
        }
        // The other side never saw a connection.
        assert_eq!(
            read(&mut other, "tcp/listeners/0/pending").await,
            Some(crate::schema::count(0))
        );
    }

    /// The switch compares names as a resolver does — without case or
    /// trailing dots — and owns an endpoint's own name: `DB:443` reaches
    /// `db` while it is up and is refused while it is down; `WEB.` is the
    /// endpoint itself; none of them reaches a union's other side.
    #[tokio::test]
    async fn names_compare_as_a_resolver_compares_them() {
        let switch = Switch::new();
        let web = switch.endpoint("web").unwrap();
        web.reserve(["db"]).unwrap();
        let other = crate::Policy::new(MemoryNetwork::new())
            .allow("*:443")
            .unwrap();
        let mut view = crate::Union::new(web.clone(), other);
        // The second side's ids are odd: nothing may land there.
        let side = |conn: &Path| conn[2].parse::<u64>().unwrap() % 2;
        let mut db_down = Vec::new();
        for name in ["DB:443", "db.:443", "db..:443", "Db.:443"] {
            let conn = write(&mut view, "tcp/connect", connect(name))
                .await
                .unwrap();
            assert_eq!(side(&conn), 0, "{name}");
            db_down.push((name, conn));
        }
        for (name, conn) in db_down {
            assert_eq!(
                state(&mut view, &conn).await,
                Value::from("failed"),
                "{name}"
            );
            assert_eq!(
                read(&mut view, &format!("{conn}/reason")).await,
                Some(Value::from("refused")),
                "{name}"
            );
        }
        let mut db = switch.endpoint("db").unwrap();
        write(&mut db, "tcp/listen", listen(443)).await.unwrap();
        let mut me = web.clone();
        write(&mut me, "tcp/listen", listen(443)).await.unwrap();
        for name in ["DB:443", "db.:443", "WEB:443", "web.:443", "Web..:443"] {
            let conn = write(&mut view, "tcp/connect", connect(name))
                .await
                .unwrap();
            assert_eq!(side(&conn), 0, "{name}");
            assert_eq!(state(&mut view, &conn).await, Value::from("open"), "{name}");
        }
        // A second endpoint differing only in case is the same name.
        assert!(matches!(switch.endpoint("DB"), Err(Error::Conflict { .. })));
        assert!(web.link("WEB", "db").is_err());
        assert_eq!(
            read(&mut view, "resolve/DB/addrs/0").await,
            Some(Value::from("db"))
        );
    }
}
