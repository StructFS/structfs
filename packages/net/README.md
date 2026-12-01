# structfs-net

The `structfs.network` profile: TCP and UDP as ordinary StructFS stores,
handles and References. Nothing here is a socket API. A provider is granted
into a namespace (suggested mount: `services/network`); what it can reach is
what was bound.

```text
write tcp/listen {port: 0}                -> tcp/listeners/0
write tcp/connect {to: "web:80"}          -> tcp/conns/0
read  tcp/listeners/0/ready               # parks until accept would succeed
read  tcp/listeners/0/accept              -> {path: "tcp/conns/1"}, or absent
write tcp/conns/0/tx <bytes>              # Overloaded beyond room
read  tcp/conns/1/rx/4096                 -> bytes; empty = EOF; absent = nothing yet
write tcp/conns/0/shutdown null           # half-close
write tcp/conns/0 null                    # close (the peer drains, then EOF)
write udp/bind {port: 53}                 -> udp/sockets/0
read  udp/sockets/0/recv                  -> {from, bytes}, or absent
write udp/sockets/0/send {to, bytes}
read  meta/tcp/conns/0/ready/read         -> {readable, writable, blocking, consuming, class, template, ...}
read  tcp/ready                           -> {conns: {id -> {state, readable, room}},
                                              listeners: {id -> {state, pending}}}
read  tcp/ready/wait                      # parks until tcp/ready lists something
write tcp/conns/0/interest "write"        # what tcp/ready lists it for: read|write|both|none
read  udp/ready                           -> {sockets: {id -> {pending}}}
```

Nothing parks except `ready` paths, so a single-threaded caller multiplexes
freely. Every provider is a `DetachedStore`, and `ready` reads hold no lock
while parked. The aggregate lenses `tcp/ready` and `udp/ready` are the
`epoll_wait` of the profile: one read lists every handle with something to
do, and one park on (or runtime watch of) `tcp/ready/wait` serves them all.
An EOF is listed until the caller reads it; after that the connection is
listed only if its `interest` asks for writing, so with the default `read`
interest it leaves the lens.

A read or write of a path outside the profile (a misspelled `ready` path,
say) is `InvalidArgument`, not absent. `meta` lists every template, with
whether it parks, so a caller can check a path before it waits on it; a
path beneath a node that no template covers (`tcp/conns/3/state`) reads
inside the node's value.

A connection is a consuming byte stream (`docs/patterns/duplex-stream.md`)
in its non-parking form: no offsets, and `rx` answers absent rather than
parking.

## Providers

| Provider | What it is |
| --- | --- |
| `MemoryNetwork` | The deterministic in-process reference network (loopback, configurable interfaces, scripted names) |
| `Switch` / `SwitchEndpoint` | One network for an assembly's blocks: each endpoint listens on its own ports, others reach it as `{name}:{port}` |
| `Edge` (feature `edge`) | Host TCP/UDP through Tokio, terminated at the host |
| `Policy<N>` | Links (name table), outbound allowlist, publication map, listen rules, guest address view |
| `Union<A, B>` | Links first, then the other side: connect and send to `A` for local hosts and names `A` resolves, listen and bind on both, listings unioned |
| `Resume<N>` | Owns the guest's handle ids so they survive a seek handoff: fed the replayed prefix, it re-binds listeners and sockets (`state: lost` where refused) and answers connections as `state: reset` |

All serve the same interface, so they compose:
`Union::new(switch.endpoint("web")?, Policy::new(edge).publish(80, "127.0.0.1:8080")?)`.
Featherweight's `fw` grants each block
`Resume::new(Union::new(endpoint, Policy::from_config(edge, &config)?))` as
its `$net` import — its switch endpoint, and an edge that refuses the host's
loopback (`EdgeConfig::without_host_loopback`) behind the block's policy
(Isotope spec 15).

## Authority and state as stores

A policy is a value: `PolicyConfig` (serde) holds the host's grant —
`links`, `allow`, `publish`, `publish_udp`, `allow_unpublished`,
`guest_addr`, `limits`, `reserved` (names another provider owns, refused
outright) — and the guest's declared needs, `connect` and `expose`;
`Policy::from_config` builds from it and `Policy::config` reports it. With
a declaration, a destination must be admitted by both the grant and the
declaration, and only exposed ports publish. A policy resolves the names it
admits itself and checks the address found, so a wildcard rule never
reaches loopback, however a name resolves.

Admission is by address class (`AddressClass`), on literals and on what
names resolve to, in every spelling a resolver accepts (`2852039166` is
`169.254.169.254`):

| Rule | Admits |
| --- | --- |
| `*:443`, `*.example.com:443` | globally routable unicast only (a label wildcard matches names beneath it, never itself or an address) |
| `api.example:443` | the global addresses the name resolves to; a private one only when an address or network rule for the port covers it too (no DNS rebinding into the host's LAN; the refusal names the rule to add) |
| `10.0.0.0/8:5432`, `[fd00::/8]:*` | global, private (RFC 1918, CGNAT `100.64/10`, ULA) and documentation addresses in the network |
| `169.254.169.254:80`, `[fe80::1]:80` | exactly that address, whatever its class (link-local, metadata, multicast, broadcast, reserved) |
| `localhost:80`, `127.0.0.1:80` | the local host (a guest's own loopback: never via a wildcard) |

A guest-facing edge (`EdgeConfig::without_host_loopback`) also refuses the
host's own interface addresses (and the NAT64, 6to4 and mapped forms
embedding them; enumerated with `getifaddrs` where the host binds
addresses it does not hold), except those admitted by address
(`EdgeConfig::admit_host_addr`), worded as a policy refusal.

**Budgets.** `Limits` bounds each view: listeners, outbound connections
(`conns`, `connecting` of them in flight), accepted connections apart
(`accepted`), sockets, pending lookups (`lookups`, every entry point on an
edge), closes still flushing unsent bytes (`draining`; beyond it such a
close is abortive, while a close with nothing unsent is always graceful)
and lingering (`lingering`; beyond it the linger is dropped), with a few
places of the process-wide caps reserved for every live view — and the
worst-case bytes of buffers
(`buffer_bytes`: two stream directions and the requested kernel buffers
per connection, each socket's queue, each listener's backlog, a policy's
own queues), each refused `ResourceLimit` when a handle is created. Give
one `BufferBudget` to every layer of a guest's view
(`Switch::budgeted_endpoint`, `EdgeConfig::with_buffer_budget`,
`Policy::buffer_budget`) to bound it once. Edges run lookups in a
`LookupPool` (by default one per process: 32 at once, 8 per edge), fair
between edges keyed by `EdgeConfig::with_lookup_key` (one slot reserved
per live key), and never remember a lookup that timed out. A connection
closed while connecting abandons its host socket. `linger` is at most 5
seconds, and a lingering close runs on a blocking thread; `rcvbuf` and
`sndbuf` are at most 4 MiB.

The guest reads its effective policy, read-only, at `policy`: link names,
the effective allowlist (`{rule, admits: [class]}` per rule, rules that
admit nothing left out), its guest ports (`published` or not), UDP
`replies` and `allow_unpublished` — never a host address or port. Every
provider serves it (an engine its links only; a `Union` merges its sides).

The host reads live state through an `Observer`: register views by name
(`observer.register("web", &view)`, held weakly), then read
`endpoints/{name}` — every listener, connection and socket under the
guest's ids with both address views, `interest`, `readable`/`room` and
byte counters, and `totals` that keep what closed handles moved. Its
descriptors are class `observation`; it is read-only and never part of a
guest's namespace.

## Conformance

`structfs_net::conformance::check_network(server, client, &Target)` certifies
any provider: the skeleton, `docs` and `meta`; listings as maps of id →
Reference and read consistency; nothing parking outside `ready`; the
aggregate lenses and interest; the connect state machine, data, half-close,
EOF and graceful close; the error taxonomy; budgets; UDP. The crate runs it
against every provider above (the edge on `127.0.0.1`, port 0, refusal
checked against a port held in use: `Target::with_refused_port`).

`featherweight/tests/net_bench.rs` measures echo through the whole stack
(a block serving `$net` from watches, a host client through a published
port) against plain Tokio.

Without the `edge` feature the crate is portable: no executor, timers or
sockets, and it builds for `wasm32-unknown-unknown`. The crate docs record
the decisions the profile leaves open.
