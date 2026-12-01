//! # structfs-net: the `structfs.network` profile
//!
//! TCP and UDP as ordinary StructFS: stores, handles, References,
//! combinators, a reference implementation and a conformance suite. Nothing
//! here is a socket API. A provider is granted into a namespace (suggested
//! mount: `services/network`); what it can reach is what was bound.
//!
//! ```text
//! interfaces                       read {name -> {addrs, mtu, up}}
//! resolve                          read {name -> {addrs}} (statically known names)
//! resolve/{name}                   read {addrs}, absent when unknown or pending (never parks)
//! resolve/{name}/ready             parks until a lookup of name is done
//! tcp/listen                       write {port, addr?, backlog?} -> tcp/listeners/{id}
//! tcp/connect                      write {to, options?}          -> tcp/conns/{id}
//! tcp/ready                        read {conns: {id -> {state, readable, room}},
//!                                        listeners: {id -> {state, pending}}}: what has
//!                                  something to do (never parks)
//! tcp/ready/wait                   parks until tcp/ready lists something; answers it
//! tcp/listeners                    read {id -> Reference}
//! tcp/listeners/{id}               read {state, local, published, pending}; write null: close
//! tcp/listeners/{id}/accept        read Reference to tcp/conns/{c}, or absent (consuming)
//! tcp/listeners/{id}/ready         parks until accept would succeed
//! tcp/conns                        read {id -> Reference}
//! tcp/conns/{id}                   read {state, local?, remote, readable, room, options,
//!                                        interest, reason?}; write null: close and release
//! tcp/conns/{id}/rx/{max}          read Bytes <= max; empty = EOF; absent = nothing yet (consuming)
//! tcp/conns/{id}/tx                write Bytes; Overloaded beyond room (no partial transfer)
//! tcp/conns/{id}/shutdown          write null: half-close transmit
//! tcp/conns/{id}/ready/{read,write,both}  parks for readiness
//! tcp/conns/{id}/options/{key}     nodelay, keepalive, rcvbuf, sndbuf, linger
//! tcp/conns/{id}/interest          read, write, both or none: what tcp/ready lists it for
//! udp/bind                         write {port, addr?} -> udp/sockets/{id}
//! udp/ready                        read {sockets: {id -> {pending}}} (never parks)
//! udp/ready/wait                   parks until udp/ready lists something; answers it
//! udp/sockets                      read {id -> Reference}
//! udp/sockets/{id}                 read {local, pending}; write null: close
//! udp/sockets/{id}/recv            read {from, bytes}, or absent (consuming)
//! udp/sockets/{id}/send            write {to, bytes}
//! udp/sockets/{id}/ready/{read,write}  parks for readiness
//! policy                           read {links, allow, tcp, udp, allow_unpublished}: the
//!                                  guest's effective policy, read-only
//! docs, meta                       documentation; per-path descriptors
//! ```
//!
//! **Nothing parks except `ready` paths**, so a single-threaded block
//! multiplexes freely: park on (or arm a runtime watch on) a `ready` path,
//! then read and write without parking. `ready` reads are non-consuming, and
//! they hold no lock while parked: every provider is a
//! [`DetachedStore`](structfs_core_store::DetachedStore). The aggregate
//! lenses `tcp/ready` and `udp/ready` read, without parking, every handle
//! with something to do; their `wait` parks once for all of them — one
//! watch serves a whole server, as `epoll_wait` does.
//!
//! ## Providers
//!
//! Every provider serves the same interface, so they compose:
//!
//! - [`MemoryNetwork`]: the in-process, deterministic reference network
//!   (loopback between its own listeners and connectors, configurable
//!   interfaces, a scripted name table). Use it in tests everywhere.
//! - [`Switch`]: one network for an assembly's blocks; each block's
//!   [`Switch::endpoint`] listens on its own ports and reaches the others as
//!   `{name}:{port}`. No sockets.
//! - `Edge` (feature `edge`): host TCP/UDP through Tokio, terminated at the
//!   host.
//! - [`Policy`]: the `cs` of this profile — a name table of links, an
//!   outbound allowlist, a publication map and listen rules, rewriting
//!   addresses so the guest sees only its own view.
//! - [`Union`]: links first, then the other side: connect and send route by
//!   whether the first provider resolves the host; listen and bind open on
//!   both; listings union both.
//! - [`Resume`]: keeps a guest's handle ids meaningful across a seek
//!   handoff — fed the replayed prefix, it re-binds the prefix's listeners
//!   and sockets on the live provider (`state: lost` where refused) and
//!   answers its connections as `state: reset`.
//!
//! [`conformance`] certifies any provider. Every provider and combinator
//! implements [`Release`]: an embedder releases a guest's view when the
//! guest stops, closing its handles (and freeing host ports) whoever still
//! holds the view or a parked read on it.
//!
//! A [`Policy`] is a value, [`PolicyConfig`]; and every provider and
//! combinator implements [`Observe`], so a host reads the live state of
//! the views it registers with an [`Observer`] — a read-only store of
//! class `observation`, never part of a guest's namespace.
//!
//! ## Error taxonomy
//!
//! | Error | When |
//! | --- | --- |
//! | `InvalidArgument` | malformed address, request, option key or value; a zero or non-canonical read size; port 0 for `connect` or `send`; a datagram over [`MAX_DATAGRAM`]; a read or write of a path outside the profile ([`unserved`]) |
//! | `Conflict` | port taken; write after close or shutdown; I/O on a failed or reset connection, or a lost handle; overwriting a live handle |
//! | `PermissionDenied` | refused by policy; writing a read-only path |
//! | `ResourceLimit` | a handle, connecting, accepted, lookup or buffer budget ([`Limits`]) is exhausted |
//! | `Overloaded` | a full buffer: `tx` larger than `room` (or while connecting), a `send` that would block |
//! | `NotFound` | a write beneath an unknown handle |
//!
//! ## Decisions
//!
//! Where the design brief was silent, this crate decided:
//!
//! - **Ids.** Each view (and each combinator that owns ids: [`Union`] for
//!   listeners and sockets, [`Resume`]) mints canonical decimal ids per
//!   collection, sequentially from 0, in bounded tables. A [`Union`]'s
//!   connection ids interleave its sides' (`2i`, `2i + 1`). `HandleStore`'s
//!   `outstanding/{id}` layout and `{items: [...]}` listing do not fit three
//!   collections keyed by id, so the tables are the crate's own; confinement
//!   is by view (each block gets its own endpoint), not by principal.
//! - **Listings and directories are References.** The root, `tcp` and `udp`
//!   list their children as References, and collections are maps of id →
//!   Reference, so everything a node lists reads back
//!   (`check_read_consistency`).
//! - **Action paths read as their descriptor** (`read tcp/listen` ==
//!   `read meta/tcp/listen`); the descriptor carries `accepts` and, for
//!   actions that open handles, `returns`.
//! - **`meta`** reads a map of template (`tcp/conns/{id}/rx/{max}`) →
//!   descriptor `{readable, writable, blocking, consuming, class,
//!   template, description}` (actions add `accepts`, and `returns` when they
//!   open a handle). `meta/{concrete path}` reads that path's
//!   template's descriptor ([`read_meta`]); a path beneath a described node
//!   that no template covers (`meta/tcp/conns/3/state`) reads inside the
//!   node's descriptor. `class` names the path's characteristic operation:
//!   `input` for reads of the world and every node (so a close, a Null
//!   write to one, is recorded as an `input` write: its acknowledgement
//!   and payload digest), `effect` for action paths — and a
//!   runtime records by it. `template` lets a runtime cache one
//!   descriptor for every id. The `ready` paths are watchable because they
//!   say so (`blocking`, not `consuming`), not because of their name.
//!   Every provider describes every template, the same way.
//! - **Absent only where served.** Absent ("nothing yet") is an answer only
//!   on a path the profile serves. A read or write outside it — a child
//!   of a fixed-shape node ([`FIXED_NODES`]: the root, `tcp`, `udp`, the
//!   collections, a connection's `options`, the lenses, the handles,
//!   `resolve/{name}`) that is neither a template nor a field of the node
//!   (`tcp/ready/waits`, `tcp/listeners/3/accpet`), anything beneath a
//!   parking or consuming path (`tcp/ready/wait/100`), or part of a
//!   template (`tcp/conns/3/rx`) — is `InvalidArgument` ([`unserved`]),
//!   on every provider, so a guest that misspells a `ready` path learns so
//!   instead of reading "nothing ready" forever. Beneath a field, and any
//!   other node, a read navigates the node's value (`tcp/ready/conns/3`,
//!   `tcp/conns/3/state`) and a write is read-only (`PermissionDenied`).
//!   `meta` lists every template, so a client checks a template before it
//!   waits on it; it describes templates, not every path.
//! - **Listener nodes carry `state`** (`listening`, or `lost` — produced only
//!   by [`Resume`], for a listener or socket that could not be re-bound
//!   after a seek). `published` is a boolean: whether the listener is
//!   reachable from outside its network.
//! - **Seek handoff** is a combinator, not a provider obligation: no
//!   provider can know ids it never issued, so [`Resume`] owns the guest's
//!   ids and is fed the replayed prefix by the embedder. A reset
//!   connection's I/O is `Conflict`; its and a lost handle's `ready` paths
//!   answer at once, so a parked or watching guest learns of the loss.
//! - **A connection's `local`** is absent until the connect completes.
//!   `reason` appears only when `failed`.
//! - **States.** `peer_closed` means EOF was seen (bytes queued before it
//!   read as `open`); `closed` means both directions finished; `reset` means
//!   the receive side was torn down and queued bytes discarded (a peer reset,
//!   a listener closed with the connection still pending, or a seek
//!   handoff); `lost` is a listener or socket that could not be re-bound
//!   after a seek handoff.
//! - **Close is graceful** ([`DuplexStream::finish`](structfs_service::handles::DuplexStream::finish)):
//!   the peer drains what was sent, then reads EOF; the closing side's
//!   receive is discarded.
//! - **`tx`, `send` accept a string** as its UTF-8 bytes, besides Bytes.
//!   An empty `tx` succeeds and moves nothing. `tx` while connecting is
//!   `Overloaded` (no room yet); `shutdown` while connecting is `Conflict`;
//!   `shutdown` twice is a no-op.
//! - **Policy refusals fail the write** (`PermissionDenied`); no handle is
//!   opened. `failed` with reason `denied` is the host refusing (`EACCES`),
//!   or a [`Policy`] refusing the address a name resolved to (decided after
//!   the handle was returned).
//! - **UDP** queues at most [`Limits::datagram_queue`] datagrams per socket
//!   and drops arrivals beyond it, and drops datagrams to unreachable or
//!   unresolvable destinations, as UDP does. A datagram over
//!   [`MAX_DATAGRAM`] is `InvalidArgument`; a socket also holds at most
//!   [`Limits::datagram_bytes`] of them. A [`Policy`]'s ephemeral (client)
//!   socket filters arrivals by where it sent; its `pending`, its
//!   `ready/read` and its `udp/ready` entry count only datagrams that pass
//!   (the policy takes arrivals through the filter into its own queue,
//!   bounded by its [`Limits`], at most a queue's worth per read), so no
//!   count or readiness promises a `recv` that answers absent; a datagram
//!   any read queues wakes the parked waits. A send from a published (or
//!   passed-through) socket to a recent source of it (a reply) is admitted
//!   as the flow it received — server semantics, and a reflection path for
//!   whoever can spoof a source; `Policy::publish_udp_allowlisted` limits
//!   a publication's replies to the allowlist.
//! - **Budgets.** Every view bounds its outbound connections
//!   ([`Limits::conns`]; [`Limits::connecting`] of them connecting at
//!   once), its accepted ones apart ([`Limits::accepted`], so outside
//!   peers cannot spend the outbound budget), and the worst-case bytes
//!   its handles buffer ([`Limits::buffer_bytes`]: streams, datagram
//!   queues, listener backlogs, a policy's own queues, kernel buffers
//!   asked for), refusing a handle at creation with `ResourceLimit`; one
//!   [`BufferBudget`] shared by a guest's layers bounds it once. A host
//!   edge budgets every lookup, whatever starts it ([`Limits::lookups`]),
//!   and runs them in a `LookupPool` shared and fair between edges (a
//!   slot reserved for every live edge's key); a lookup that times out
//!   or fails is never remembered, a definitive "no such name" only for
//!   seconds. Closing a connection mid-connect abandons the host attempt.
//!   A [`Policy`] counts the connections it answers for
//!   (opened, or held while a lookup runs or after one failed) against
//!   [`Limits::conns`] and its concurrent lookups against
//!   [`Limits::lookups`]: beyond either, a connect is `ResourceLimit`. Its
//!   waits park on every change to what it holds, so a connect made after
//!   a `tcp/ready/wait` parked is waited on too; an advance cancelled
//!   mid-connect leaves nothing claimed. A view's ready set forgets a
//!   handle when it closes, and empties on a release.
//! - **Options** are validated and recorded on every provider; the edge
//!   applies all of them to the host socket (the host may round buffer
//!   sizes; a value it refuses fails the write).
//! - **Writing a read-only path** of the profile is `PermissionDenied`; a
//!   write outside the profile is `InvalidArgument`, as a read is; a write
//!   beneath an unknown handle is `NotFound`; a null write to an unknown
//!   handle is a no-op.
//! - **Addresses** print as `host:port`, IPv6 hosts bracketed. A host is not
//!   a path component in general, so `resolve/{name}` is addressed by
//!   `PathComponent::encode(name)` (plain names like `web` pass through).
//! - **Resolution never parks.** `resolve/{name}` answers what is known now;
//!   for a name that needs a lookup (the edge's host resolver) it is absent
//!   while the lookup runs (reading starts one), and the watchable
//!   `resolve/{name}/ready` parks until it is done — answering the node, or
//!   `{addrs: []}` for an unknown name. The edge caches answers, bounded.
//! - **Local hosts** ([`is_local_host`]: `localhost`, all of `127.0.0.0/8`,
//!   `::1`, unspecified addresses, IPv4-mapped and -compatible forms, a
//!   trailing dot, and the legacy IPv4 spellings a resolver accepts —
//!   `127.1`, `2130706433`, hex and octal parts: [`parse_ip`]) are a
//!   guest's own loopback: a [`Union`] keeps them on its first side, a
//!   [`Policy`]'s wildcard rules never match them, and an edge can refuse
//!   them — and the host's own interface addresses — outright
//!   (`EdgeConfig::without_host_loopback`).
//! - **Address classes** ([`AddressClass`]). A wildcard rule (`*`, or a
//!   `*.example.com` label wildcard, which matches names only) admits
//!   only globally routable unicast addresses, and names that resolve to
//!   them; so does an exact name rule (a name's DNS is not the host's to
//!   vouch for). Private (RFC 1918, CGNAT, ULA) and documentation ranges
//!   need an address or CIDR rule (`10.0.0.0/8:5432`, `[fd00::/8]:*`) —
//!   for a name resolving there, beside the name rule; link-local, cloud
//!   metadata, multicast, broadcast and reserved addresses only a rule
//!   naming that very address. The classes apply to what a name resolves
//!   to as to a literal, in every spelling (`2852039166` is
//!   `169.254.169.254`). The guest's `policy` lists each rule as `{rule,
//!   admits: [class]}`, so a narrowed rule never reads more permissive
//!   than enforced.
//! - **Linger** is capped at [`MAX_LINGER`] seconds, and an edge closes a
//!   lingering socket on a blocking thread; `rcvbuf`/`sndbuf` at
//!   [`MAX_SOCKET_BUFFER`].
//! - **Closes are bounded.** A closed connection still flushing to its
//!   peer, and a lingering close, take places among [`Limits::draining`]
//!   and [`Limits::lingering`] (and process-wide caps); a close finding
//!   none is abortive when it has unsent bytes (linger 0: they are
//!   dropped, the peer reset) and drops its linger otherwise; a close with
//!   nothing unsent holds no place and is graceful. The process-wide caps
//!   keep a few places for every live view, and hold however many views
//!   there are.
//! - **A [`Policy`] resolves names itself.** A connect or send to a name
//!   (an admitted one, or a link's target) is looked up through the inner
//!   provider's `resolve` (its cache), and the rules are checked again on
//!   the address found, by its class: loopback or unspecified is admitted
//!   only by a rule naming a local host, or a link to one — never a
//!   wildcard, whatever a name resolves to. The inner provider is handed that address (the
//!   first admitted IPv4 one, else the first), so what was checked is what
//!   is reached (no rebinding between the check and the connect), and the
//!   guest's `remote` (a datagram's `from`) reads with the name it used.
//!   The connect stays non-blocking: while the lookup runs the guest holds
//!   a handle the policy keeps (`connecting`, an odd id; an inner
//!   connection `i` is `2i`), which connects when it is done — or fails
//!   `denied` or `unreachable`. A datagram to a name not resolved yet is
//!   dropped, as to any unresolvable destination: a send never parks on
//!   DNS. (On a bare edge a send to a DNS name is `InvalidArgument`: the
//!   guest resolves first, as `sendto(2)` takes an address.) Lookups of
//!   link targets start at every bind; `resolve/{link}/ready` parks until
//!   one is done.
//! - **The aggregate lenses** (`tcp/ready`, `udp/ready`) list, without
//!   parking, the handles a single-threaded guest has something to do
//!   with: a connection when its `interest` is met — `read`: bytes, an EOF
//!   not yet read, a reset or a failure; `write`: room or a closed
//!   transmit (or a failure or reset); `both`; `none`: never — as its
//!   `ready/{read,write,both}` would answer now, but for an EOF the guest
//!   has read (once an `rx` answered EOF the read side is not listed
//!   again, so a guest that read it and waits parks; the write side still
//!   counts, per the interest); a listener with an accept pending; a socket with a
//!   datagram; and, through [`Resume`], every `reset` or `lost` handle.
//!   Entries are inline (`{state, readable, room}`, `{state, pending}`,
//!   `{pending}`), so the guest learns what to do in one read; each reads
//!   back beneath the lens (`tcp/ready/conns/3`), and the lens is absent
//!   of everything else. Level-triggered, like `poll(2)`: a handle stays
//!   listed until it has nothing to do, so a guest that cannot act on one
//!   (an echo with no room to send what it read) changes its interest —
//!   `epoll_ctl`'s role, as a write. An accepted connection's interest
//!   starts `read`. A connecting one's is `write` until the guest first
//!   uses it (`rx`, `tx`, `shutdown`), then `read` — unless the guest set
//!   one: so the connect's completion is listed, once, either way, and an
//!   idle open connection is not listed for its room forever.
//!   `*/ready/wait` parks until the lens lists something and answers it
//!   (blocking, not consuming: watchable); a release fails it. UDP write
//!   readiness stays per socket (`ready/write`). The cost of a lens read,
//!   and of a parked wait's re-check, follows what changed: every handle
//!   marks itself in its view's ready set on any change (its stream's
//!   included, from the moment it is observed — which also catches what
//!   arrived between its registration and then), and the lens examines
//!   only those, dropping the ones with nothing to do.
//! - **Guest-side local ports.** A [`Policy`] given [`EphemeralPorts`]
//!   shows an outbound connection's `local` with a port from them in place
//!   of the host's (and the guest address, when set); without, ports are
//!   not rewritten. `fw` gives it the block's switch endpoint's counter,
//!   where the port is reserved ([`PortLease`]) for the connection's life,
//!   so the block sees one ephemeral port space whichever side a
//!   connection leaves by.
//! - **Weak in flight.** A combinator's operation holds its inner
//!   providers strongly from its creation until its first inner operation
//!   starts (so one created while the view is alive never fails for being
//!   polled late), weakly after: a parked read never keeps a view (and its
//!   host sockets) alive; dropping the view's last handle closes its
//!   handles and fails the read (`Cancelled`). [`Release`] stays the
//!   explicit stop. Combinators require their providers be `Sync`.
//! - **No combinator wait spins.** A [`Union`]'s wait whose side answers
//!   only with handles it does not map parks on the other side and on its
//!   pairs changing; a pair is registered from its first half's opening to
//!   its last half's close, so every half's readiness maps.
//! - **In-process networks** bind per host, not per address: a port is
//!   taken on every address once bound on one. Ephemeral ports count up from
//!   49152.
//! - **Conformance refusal.** `check_refused` connects to a port that
//!   refuses: by default a listener's port, closed — deterministic only
//!   in-process. Against host sockets give it a port held in use and never
//!   listening ([`conformance::Target::with_refused_port`]; the crate holds
//!   an outbound connection's local port, since some hosts drop rather than
//!   refuse a SYN to a bound, unlistened socket).
//! - **Authority as a value.** [`PolicyConfig`] is everything a policy
//!   decides; `Policy::from_config(inner, &c).config() == c`. The guest's
//!   declared needs narrow, never widen: the effective allowlist is the
//!   intersection of the grant and the declared `connect` patterns,
//!   computed pattern by pattern (a wildcard host meets a name as the
//!   name, never a local host; two names meet when they are the same host
//!   however spelled), and a declared `expose` refuses other publications.
//! - **`policy` is discovery, not authority.** Every provider serves it,
//!   read-only (`PermissionDenied` at and beneath it), as an `input`:
//!   links as `name -> true` (listings keyed by name are maps), the
//!   effective allowlist as written patterns, guest ports with `published`,
//!   and nothing of the host's. A provider with no authority serves its
//!   links (a switch endpoint's [`SwitchEndpoint::link`]s) and
//!   `allow_unpublished: true` (any port listens there); a [`Union`]
//!   merges its sides (maps by key, arrays without repeats, booleans
//!   or-ed — so a union over a switch reads `allow_unpublished: true`, as
//!   an unpublished listen opens on the switch); a policy's own fields are
//!   authoritative and it reads only `links` from its inner provider (what
//!   it enforces already narrows the inner one's). A declared `expose`
//!   bounds pass-through listens too (port 0 excepted).
//! - **A switch's names stay on the switch.** An endpoint's own name, its
//!   links and the names [`SwitchEndpoint::reserve`]d for it (`fw`
//!   reserves every block name of the block's assembly), compared as a
//!   resolver compares them (without case or trailing dots), are the
//!   switch's live or not: while no
//!   endpoint answers to one, `resolve/{name}` reads `{addrs: []}` and a
//!   connect fails `refused`, so a [`Union`] never hands it to its other
//!   side's resolver; a [`Policy`] given the same names
//!   ([`Policy::reserve`]) refuses them outright, defensively.
//! - **Observation is invisible.** [`Observe`] reads state only: it moves
//!   no data, mints no id ([`Resume`] reports only handles the guest has
//!   an id for) and marks nothing ready. Counters are bumped where data
//!   moves (`rx`, `tx`, `recv`, `send`; `accept` an atomic), saturating;
//!   a closed handle is counted into its view's totals under the view's
//!   table lock (an observer sees the handle or its count, never neither),
//!   and what still moves through it — an operation in flight as it
//!   closed — lands in the totals under the handle's counter lock, so no
//!   byte is lost or counted twice. Connections a policy held itself count
//!   as closed too. An [`Observer`] holds its views weakly, so it never
//!   keeps a guest's sockets alive, and lists names by liveness without
//!   observing. A union's
//!   listener or socket pair observes as one node whose `host` is the
//!   second (edge) side's half when there is one.
//! - **Runtime-free core.** The portable crate uses no executor, timers or
//!   sockets; it parks only through `structfs_service::handles::Gate`, and
//!   builds for `wasm32-unknown-unknown`.

mod cells;
mod config;
mod engine;
mod fabric;
mod observe;
mod policy;
mod resume;
mod schema;
mod union;
mod util;

pub mod conformance;

#[cfg(feature = "edge")]
mod edge;

#[cfg(test)]
mod certify;

pub use config::{PolicyConfig, Publication, Replies, UdpPublication};
pub use engine::{BufferBudget, Limits, Release};
pub use fabric::{
    check_endpoint_name, EphemeralPorts, MemoryNetwork, PortLease, Switch, SwitchEndpoint,
    EPHEMERAL_PORTS,
};
pub use observe::{Observation, Observe, Observer, WeakObservation};
pub use policy::Policy;
pub use resume::Resume;
pub use schema::{
    is_local_host, parse_ip, read_meta, template_of, unserved, AddressClass, BindRequest, Class,
    ConnectRequest, Endpoint, ListenRequest, SendRequest, Template, FIXED_NODES, MAX_DATAGRAM,
    MAX_LINGER, MAX_SOCKET_BUFFER, OPTIONS, TEMPLATES,
};
pub use union::Union;
pub use util::{block_on, poll_once};

#[cfg(feature = "edge")]
pub use edge::{Edge, EdgeConfig, LookupPool};
