# The Network Profile: `structfs.network`

TCP and UDP as an ordinary granted store. Nothing in this chapter is a
socket API or a runtime branch: the network is a store a Block is granted
(suggested mount `services/network`, never `iso/net`), handles are paths,
listings are maps of References, and authority is exactly what was bound
into the Block's namespace. The reference implementation is the
`structfs-net` crate; Featherweight grants it as the `$net` import.

## Paths

Paths are relative to the mount. `{id}` is a canonical decimal (`3`,
never `03`); a non-canonical id names nothing.

| Path | Read | Write |
|---|---|---|
| `interfaces` | `{name: {addrs: [..], mtu, up}}` | — |
| `resolve` | `{name: {addrs}}` of the statically known names | — |
| `resolve/{name}` | `{addrs: [..]}`; absent when unknown, or while a lookup is pending (reading starts one) | — |
| `resolve/{name}/ready` | parks until a lookup of `name` is done: the node, or `{addrs: []}` when unknown | — |
| `tcp/listen` | its schema | `{port, addr?, backlog?}` → `tcp/listeners/{id}` |
| `tcp/connect` | its schema | `{to: "host:port" \| {host, port}, options?}` → `tcp/conns/{id}` |
| `tcp/ready` | `{conns: {id: {state, readable, room}}, listeners: {id: {state, pending}}}`: the handles with something to do (below); never parks | — |
| `tcp/ready/wait` | parks until `tcp/ready` lists something; answers it | — |
| `tcp/listeners` | `{id: Reference}` | — |
| `tcp/listeners/{id}` | `{state, local, published, pending}` | Null: close |
| `tcp/listeners/{id}/accept` | a Reference to `tcp/conns/{c}`, or absent | — |
| `tcp/listeners/{id}/ready` | parks until `accept` would succeed | — |
| `tcp/conns` | `{id: Reference}` | — |
| `tcp/conns/{id}` | `{state, local?, remote, readable, room, options, reason?}` | Null: close and release |
| `tcp/conns/{id}/rx/{max}` | Bytes ≤ max; empty is EOF; absent is nothing yet | — |
| `tcp/conns/{id}/tx` | its schema | Bytes (or a string's UTF-8) |
| `tcp/conns/{id}/shutdown` | its schema | Null: half-close transmit |
| `tcp/conns/{id}/ready/{read,write,both}` | parks for readiness | — |
| `tcp/conns/{id}/options/{key}` | the option | its new value |
| `tcp/conns/{id}/interest` | `read`, `write`, `both` or `none` | what `tcp/ready` lists it for |
| `udp/bind` | its schema | `{port, addr?}` → `udp/sockets/{id}` |
| `udp/ready` | `{sockets: {id: {pending}}}`: the sockets with a datagram; never parks | — |
| `udp/ready/wait` | parks until `udp/ready` lists something; answers it | — |
| `udp/sockets` | `{id: Reference}` | — |
| `udp/sockets/{id}` | `{local, pending}` | Null: close |
| `udp/sockets/{id}/recv` | `{from, bytes}`, or absent | — |
| `udp/sockets/{id}/send` | its schema | `{to, bytes}` |
| `udp/sockets/{id}/ready/{read,write}` | parks for readiness | — |
| `policy` | the Block's effective policy, in its own terms (below) | — (`forbidden`, at and beneath it) |
| `docs` | the profile's documentation (docs protocol) | — |
| `meta`, `meta/{path}` | descriptors (below) | — |

The root, `tcp` and `udp` list their children as References; every
listing reads back (read consistency). Action paths read as their
descriptor: `read tcp/listen` equals `read meta/tcp/listen`.

## Rules

- **Nothing parks except `ready`.** `accept`, `rx`, `recv`, `tx`, `send`,
  `resolve/{name}` and every node read answer at once, so a
  single-threaded Block multiplexes freely: park on a `ready` path — or
  arm a watch on it (`/iso/watches`, spec 09) and park on the mailbox —
  then read and write without parking. A name lookup is no exception:
  `resolve/{name}` is absent while one runs, and `resolve/{name}/ready`
  is its readiness. Answers may be cached, bounded.
- **One wait for all.** `tcp/ready` (and `udp/ready`) is the aggregate
  readiness lens, the profile's `epoll_wait`: one read, never parking,
  lists every handle with something to do, its entry inline — a
  connection whose `interest` is met (`read`: bytes, EOF, a reset or a
  failure; `write`: room or a closed transmit, or a failure or reset;
  `both`; `none`: never — as its `ready/{read,write,both}` would answer
  now), a listener with an accept pending, a socket with a datagram, and
  every handle a seek left `reset` or `lost`. `*/ready/wait` parks until
  the lens lists something, so one watch serves a whole server. The lens
  is level-triggered: a handle stays listed until it has nothing to do,
  so a Block that cannot act on one (an echo with no room to send what it
  read) writes its `interest` — `epoll_ctl` as a write. An accepted
  connection starts at `read`; a connecting one at `write` until it is
  first used, then `read` (unless the Block set one), so a connect's
  completion is listed, once, either way. A lens costs what changed, not
  what is held: handles mark themselves on every change, and the lens
  examines only those.
- **Datagrams go to addresses.** `send` takes an address literal, or a
  name the provider knows without a lookup (its static names, a policy's
  links); a host edge refuses a name that would need DNS as
  `invalid_argument` — the Block resolves first, as `sendto(2)` takes an
  address. A policy resolves the names it admits (links included)
  through the inner provider's cache: until a lookup is done a datagram
  to the name is dropped, as to any unresolvable destination, and after
  it goes to the address found; `resolve/{link}/ready` parks until it is.
- **Loopback is the Block's own.** `localhost`, every address of
  `127.0.0.0/8`, `::1`, the unspecified addresses (`0.0.0.0`, `::`),
  their IPv4-mapped and -compatible forms, and every spelling a resolver
  accepts for them (a trailing dot, `127.1`, `2130706433`, hex and octal
  parts) name the Block's own network, never a host's: a union keeps them
  on the switch, and a policy's wildcard rule never admits them — nor a
  name that resolves to one: a policy checks the address a name resolves
  to, and hands the provider that address, so what it checked is what is
  reached.
- **Connect is non-blocking.** The handle returns at once in state
  `connecting`, which moves to `open` or to `failed` with `reason` one of
  `refused`, `unreachable`, `timeout`, `denied` (the host refused, as
  `EACCES`). `ready/write` fires when the connect completes either way.
- **Counts are exact for one caller.** `readable` is the bytes `rx` would
  return now; `room` the bytes `tx` accepts now. Readiness never reserves.
  `tx` moves the whole chunk or nothing.
- **Close is graceful.** The peer drains what was sent, then reads EOF;
  the closing side's unread receive is discarded.
- **Options** are `nodelay`, `keepalive`, `rcvbuf`, `sndbuf`, `linger`;
  an unknown key is refused. Every provider validates and records them;
  a host edge applies what its sockets can (the reference applies all
  five to the host socket — `TCP_NODELAY`, `SO_KEEPALIVE`, `SO_RCVBUF`,
  `SO_SNDBUF`, `SO_LINGER` — and the host may round buffer sizes).
- **Datagrams** are bounded (65,507 bytes); a socket queues a bounded
  number and drops arrivals beyond it, and datagrams to unreachable
  destinations are dropped, as UDP does.
- **A Block can read its authority, never write it.** `policy` is
  discovery without authority: `{links: {name: true}, allow: ["host:port",
  ..], tcp: {port: {published}}, udp: {port: {published, replies}},
  allow_unpublished}` — the names it may use, the destinations beyond its
  network it may reach (the effective allowlist), the guest ports a
  policy knows (published, or declared and not) and whether a listen on
  another port is admitted. It never shows a host address or port. A
  field a provider does not serve is a restriction it does not impose: a
  provider with no authority of its own serves its links and
  `allow_unpublished: true`; a union serves both sides' (links of both,
  booleans true when either is — a listen a policy refuses opens on the
  switch — the rest from whichever side imposes it); a policy's own
  fields are authoritative, and it adds only its inner provider's links.
  Every write at or beneath it is `forbidden`.

### States

| State | Meaning |
|---|---|
| `connecting` | connect issued, not complete |
| `open` | established |
| `half_closed` | this end shut down transmit |
| `peer_closed` | EOF seen: the peer finished |
| `closed` | both directions finished |
| `failed` | the connect failed; see `reason` |
| `reset` | the receive side was torn down and data lost: a peer reset, or a seek handoff |
| `listening` | a listener accepting |
| `lost` | a listener or socket that could not be re-bound after a seek handoff |

### Errors

| Error | When |
|---|---|
| `invalid_argument` | malformed address, request, option key or value; a non-canonical read size |
| `conflict` | port taken; write after close or shutdown; I/O on a failed or reset connection, or a lost handle; overwriting a live handle |
| `forbidden` (`PermissionDenied`) | refused by policy; writing a read-only path |
| `resource_limit` | a handle budget is exhausted |
| `unavailable` (`Overloaded`) | a full buffer: `tx` beyond `room`, a `send` that would block |
| `not_found` | a write beneath an unknown handle |

A Block without the grant has no `services/network`: every operation
there is `forbidden` at namespace routing, like any unwired path, and so
is arming a watch on it.

## Descriptors

`meta` is a map of path template (`tcp/conns/{id}/rx/{max}`) →
`{readable, writable, blocking, consuming, class, template,
description}`; `meta/{concrete path}` reads the descriptor of its
template, and `template` names it — every path the template matches has
that descriptor, so a runtime caches one per template rather than one
per id. Only the per-handle `ready` paths and `tcp/ready/wait`,
`udp/ready/wait` are `blocking` (the lenses `tcp/ready`, `udp/ready`
themselves are not); `accept`, `rx/{max}` and `recv` are `consuming`; so
every blocking path is watchable — because its descriptor says so
(spec 09 reads the descriptor, never the name).
`class` is the path's determinism class (spec 12), and a recording
runtime records by it: `input` for reads of the world (`accept`, `rx`,
`recv`, `resolve`, `interfaces`, `policy`, every node and its state), `effect` for
actions (`listen`, `connect`, `bind`, `tx`, `send`, `shutdown`). Close —
a Null write to a node — is a write to an `input` node, recorded whole
(it carries no payload). See `docs/patterns/meta.md`.

## Providers and Composition

Every provider serves the same interface, so they compose:

- **Memory network** (`MemoryNetwork`): in-process and deterministic —
  loopback between its own listeners and connectors, configurable
  interfaces, a scripted name table. The reference for tests.
- **Switch** (`Switch`): one network for an Assembly's Blocks, with no
  sockets. Each Block's endpoint, named for it, listens on its own ports
  and reaches the others as `{name}:{port}` — and by its *links*, other
  names for its peers (`database` → `db`), which never leave the switch
  and so need no grant. The names a switch owns for an endpoint — its
  links and its peers' names, reserved whether or not their Blocks run —
  stay the switch's: while no endpoint answers to one, `resolve/{name}`
  reads `{addrs: []}` and a connect fails `refused`, so a union never
  hands the name to its other side (a host's resolver, whose search
  domains could turn `db` into someone else's host).
- **Edge** (`Edge`): host TCP and UDP, terminated at the host: each host
  connection is pumped into a bounded duplex stream, so backpressure
  reaches the remote peer. No packets, no netstack.
- **Policy** (`Policy<N>`): authority over a provider, the profile's `cs`
  — a name table of links (`db` → a host), an outbound allowlist of
  `host:port` patterns (a wildcard host never matching loopback), a
  publication map (guest port 80 → host `127.0.0.1:8080`: the guest sees
  local port 80, the inner provider binds 8080; one host address per
  guest port), and listen rules (an unpublished TCP port is refused
  unless allowed). Lookups reach the inner provider only for names an
  allow rule's host pattern admits — a lookup is itself traffic — and
  others are `forbidden`. A UDP bind on an unpublished port opens an
  ephemeral inner socket, shown to the guest at the port it asked for,
  that accepts datagrams only from destinations it has sent to (as a NAT
  keeps a client socket); its `pending`, `ready/read` and `udp/ready`
  entry count only those, never a datagram the filter drops, and a
  datagram any read queues wakes what waits. A published UDP socket is a
  server: it may reply to a recent source of what it received, beyond
  the allowlist, as a published container port does. That is a
  reflection path — whoever can reach the published port can name (spoof)
  a source the Block then sends to — and a publication may opt out,
  limiting replies to the allowlist. A connect or send to a name is
  resolved by the policy and checked by the address found (above); while
  the lookup runs the guest holds a `connecting` handle the policy keeps.
  The connections a policy answers for, and the lookups it waits on at
  once, are budgeted (`resource_limit` beyond). Refusals are `forbidden`.
  A policy may also carry the guest's *declared needs* — least privilege
  in the guest's own words: `connect` patterns, so a destination is
  admitted only when both the host's allowlist and the declaration admit
  it (the effective allowlist is their intersection), and `expose`d
  ports, so only those may be published (or, where unpublished listens
  pass through, listened on). A policy may also be given names another
  provider owns, which it refuses outright. The whole policy is a value
  (`PolicyConfig`): what a host builds it from and what it reports.
  Every `local` address is the guest's own view — given a guest-side
  ephemeral range, an outbound connection's port too, reserved there for
  the connection's life; a `remote` is rewritten only to the name the
  guest connected to, so an inbound connection on a published port shows
  the real client's address, as a published container port does.
- **Union** (`Union<A, B>`): links first, then the other side. Connect,
  send and a lookup's readiness go to `A` when the host is local
  (loopback, above) or `A` resolves it, otherwise to `B`; listen and bind
  open on both at one port (through a policy, an unpublished UDP port is
  an ephemeral socket there), a side that refuses by policy left out;
  listings union both. Listener and socket ids count per collection.
- **Resume** (`Resume<N>`): owns the guest's handle ids so they survive a
  seek handoff (below).

Every provider can be **released**: its handles closed, host ports freed
and parked `ready` reads failed, whoever still holds the view. A host
releases a Block's view when the Block stops.

A conformance suite (`structfs_net::conformance::check_network`)
certifies any provider: store conventions and read consistency, `policy`
(read-only, a non-blocking `input`), nothing parking outside `ready` and
a connect answering at once (a policy relies on its inner provider's
connect never parking), the aggregate lenses and interest, the connect
state machine, EOF and half-close, the error taxonomy, budgets, and UDP.

### Featherweight's grant

An Assembly asks for the network the way it asks for anything: it
declares the import and wires it where it is wanted.

```yaml
imports:
  net: "structfs.network"
wiring:
  - "web:/services/network -> $net"
  - "db:/services/network -> $net"
```

`fw` provides `$net` as an *instanced* import: each Block wired to it
gets its own view, `Resume(Union(switch.endpoint(<block>),
Policy(Edge)))` — one view however many prefixes the Block wires it at —
and the views of one run share one switch. So `connect {to: "db:5432"}`
from `web` reaches `db`'s listener on 5432; anything the switch does not
name goes to the host edge, where the Block's policy decides. A switch
endpoint is keyed by the Block's full path, unique (a duplicate is an
error, never a shared host); Blocks reach each other by local name only
within their own Assembly instance, so a nested Assembly's `web` and the
top one's are two hosts. The edge never reaches the host's loopback, and
each Block's `local` addresses read with its own name — and, for an
outbound host connection, a port from its switch endpoint's own
ephemeral counter, so the Block sees one port space. Authority comes
from the command line — what the host exposes is the host's decision:

- `-p/--publish [BLOCK=][ADDR:]HOST_PORT:GUEST_PORT` publishes a guest
  TCP port on the host (`ADDR` defaults to `127.0.0.1`, `BLOCK` to the
  top Assembly's public Block). A listen on an unpublished port opens on
  the switch alone.
- `--allow-connect [BLOCK=]HOST:PORT` (either part `*`) admits outbound
  host connections, datagrams and name lookups, for every granted Block
  or one. With none, Blocks reach only each other. A rule naming the
  host's loopback is refused.
- `BLOCK` is a path from the top Assembly (`web`, `svc/web`) and must name
  a Block that receives `$net` — directly or through nested Assemblies'
  import bindings. A guest port published twice for one Block, and
  publications whose host addresses overlap (the same port on the same
  address, or on a wildcard address and any other), are usage errors.

An Assembly may say what each Block *needs*, so the host grants no more
than that (least privilege). A declaration narrows; it never grants:

```yaml
blocks:
  web:
    artifact: web.wasm
    network:
      expose: [80]                  # guest TCP ports it serves
      connect: ["api.example:443"]  # destinations beyond the Assembly
      links: {database: db}         # other names for its peers
```

- `expose`: a `-p` for a guest port the Block does not expose is a usage
  error (when it declares `expose`); the Block's `policy` lists every
  exposed port, `published` or not.
- `connect`: a connect, datagram or lookup leaves the host only when both
  `--allow-connect` and the declaration admit it (when it declares
  `connect`): with `connect: ["api.example:443"]`, `--allow-connect
  '*:443'` still refuses `other.example:443`.
- `links`: a name for a peer Block of the same Assembly that receives the
  same network, under a name no Block of the Assembly has (and one the
  switch can name). A link never leaves the switch, so it needs no grant;
  its connections read `remote` with the peer's own name. With the
  Assembly's Block names, it stays the switch's while the peer is down
  (`refused`), and the Block's edge policy refuses it too.

A Block the grant was not checked for — one not among the Blocks the
Assembly wires to `$net` — gets no network at all, never the grant
undeclared.

**Every Block name and link name of a networked Assembly is reserved at
the edge**, for that Assembly's Blocks: it names a peer on the switch,
live or not, and never a host. So a Block named `github.com` makes
`github.com` unreachable over the edge for its Assembly, whatever
`--allow-connect` says — it fails closed (`refused` while the Block is
down, `forbidden` at the edge policy). Names must be ones a switch can
hold: no loopback or unspecified spelling, no `*`, and no address
literal in any spelling a resolver accepts (`10.0.0.5`, `10.0.5`,
`167772165`); a networked Assembly with such a Block or link name is a
usage error.

Unknown fields are usage errors (`x-` extensions excepted). The Block
reads the result at `policy`.

When a networked Block stops, its view is released — its listeners close
and its published host ports are freed while the Assembly runs on.

#### Observation

The host sees what its Blocks do with the network through an
*observation* store (`structfs_net::Observer`; `fw`'s
`NetworkGrant::observer()`, the REPL network mount's `observe`):
`endpoints/{block}` holds each live listener, connection and socket under
the Block's own ids — its `local` and `remote` as the Block reads them,
the host's under `host`, its `interest`, `readable`/`room`, and byte
counters (`rx_bytes`, `tx_bytes`; datagrams for sockets; `accepted` for
listeners) — and `totals`, which keep what closed handles moved, every
byte once, even one moved by an operation in flight as its handle
closed. Its
descriptors declare class `observation`: reading it touches nothing the
Block can see (no data moves, no id is minted, no handle is marked
ready), so it is outside any recording. It is the host's alone: never
mounted in a Block's namespace.

A Block wired to an instanced import starts with its Assembly rather
than lazily (spec 05): peers reach it through the network, which lazy
startup cannot see. Nested Assemblies bind `$net` through their parent's
wiring like any import, joining the same switch; a spawn-time grant of
`services/network` hands the child a slice of the spawner's own view.

## Determinism

The profile's paths carry the classes above, and the reference runtime
records by them (spec 12, *Classes Declared by Stores*): `accept`, `rx`,
`recv`, `resolve` and state reads are recorded as answers, `listen`,
`connect`, `tx`, `send` and `shutdown` as acknowledgements with a
payload digest — their payloads too under `fw --record-effects`, for
inspection — and a `ready` event delivered by a watch is a mailbox input.
The profile declares no `observation` path (the host's observer is not a
path of the profile), so a replay is answered
entirely from the transcript and runs **with no network mounted**:
`fw --replay` provides `$net` unmounted — no switch, no host sockets, no
published ports — serving only the profile's descriptors (`meta`; the
replay itself classifies from the transcript's class records, never from
a store), and nothing leaves. `fw` opts its `$net` providers in as
serving a meta lens (`HostStore::with_meta_lens`), which is what lets
the runtime read their descriptors at all.

The network is a live input: no seed governs what a peer sends or when.
A seeded or simulated run reproduces a networked Block through its
transcript, not through its sources; under deterministic simulation
watches are refused (spec 09).

### Seek

A seek's prefix that wrote into the network is not refused: the network
mount is **resumable**. While the prefix replays, the runtime shows the
mount's provider every operation the Block made beneath it, payloads
included (the replaying Block writes them again); at the handoff, before
the Block's first live operation, the provider reconciles:

- every connection the Block holds reads `state: reset` — a byte stream
  cannot be reconstructed, and there is no reconnect: `rx`, `tx`,
  `shutdown` and option writes are `conflict`, `ready` paths answer at
  once, Null releases it;
- every listener and socket is re-bound with its original request, at
  the port the Block saw when it asked for any, and keeps its id — if
  the live policy and host allow; otherwise it reads `state: lost`
  (`accept`, `recv`, `send` are `conflict`; `ready` answers at once);
- new handles are numbered past every id the Block holds.

The reference provider is `Resume`, fed the prefix by the runtime's
`SeekResume` hook (`resumable_host_store`). Watches armed in the prefix
that had neither fired nor been cancelled are re-armed at the handoff,
after the provider reconciles, under the ids the Block holds (spec 12),
so a Block parked on the mailbox for a network `ready` event receives it
without re-arming — at once for a `reset` connection or `lost` listener.

### Hosts without a network

The profile is a grant, so a host that wires nothing grants no network,
and its Blocks see `services/network` refused as unwired. The browser
host (`featherweight/host/browser`) is one: it runs a single Block with
an empty namespace beyond `/iso` — no Assemblies, no imports, no wiring.
A host edge is impossible there (a browser has no sockets), and a
switch needs what the browser host does not run: several Blocks wired
to one import. It does serve watches on `iso/time/after/{ms}`, so a
Block written against this chapter's `ready`-and-mailbox pattern runs
its timers unchanged.

## Deliberately Out

No `iso/net`; no `select` primitive (watches and the mailbox are the
poll); no raw or packet sockets, no routing tables, no full BSD socket
option surface; no reconnect on seek. Loopback and `AF_UNIX` inside a
guest's own personality (an x86 interpreter, say) stay inside it; only
`AF_INET`-style traffic crosses into the provider.

## Lineage

Plan 9's `/net`: a directory per protocol, `clone` as a write that
returns a handle path, `cs` as the naming and policy translator, and
authority as whatever is bound into the namespace — composed by bind and
union. Fuchsia: one-shot asynchronous waits delivered to one port, with
the packet slot reserved when the wait is registered so delivery cannot
fail (Isotope's watches reserve a mailbox slot when armed); and Starnix,
which keeps loopback and `AF_UNIX` inside its Linux personality and maps
`AF_INET` onto the platform's provider.
