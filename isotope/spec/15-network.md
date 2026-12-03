# The Network Profile: `structfs.network`

TCP and UDP as an ordinary granted store. Nothing in this chapter is a
socket API or a runtime branch: the network is a store a Block is granted
(suggested mount `services/network`, never `iso/net`), handles are paths,
listings are maps of References, and authority is exactly what was bound
into the Block's namespace. The reference implementation is the
`structfs-net` crate (its `TEMPLATES` table is the authoritative path
list); Featherweight grants it as the `$net` import.

## Paths

Paths are relative to the mount. `{id}` and `{max}` are canonical
decimals (`3`, never `03`); a non-canonical id names nothing. `{name}` is
a host name addressed as `PathComponent::encode(name)`; `{key}` is an
option name.

| Path | Read | Write |
|---|---|---|
| (root), `tcp`, `udp` | their children, as References | — |
| `interfaces` | `{name: {addrs: [..], mtu, up}}` | — |
| `resolve` | `{name: {addrs}}` of the names known without a lookup | — |
| `resolve/{name}` | `{addrs: [..]}`; absent when unknown, or while a lookup is pending (reading starts one) | — |
| `resolve/{name}/ready` | parks until a lookup of `name` is done: the node, or `{addrs: []}` when unknown | — |
| `tcp/listen` | its descriptor | `{port, addr?, backlog?}` → `tcp/listeners/{id}` |
| `tcp/connect` | its descriptor | `{to: "host:port" \| {host, port}, options?}` → `tcp/conns/{id}` |
| `tcp/ready` | `{conns: {id: {state, readable, room}}, listeners: {id: {state, pending}}}`: the handles with something to do; never parks | — |
| `tcp/ready/wait` | parks until `tcp/ready` lists something; answers it | — |
| `tcp/listeners` | `{id: Reference}` | — |
| `tcp/listeners/{id}` | `{state, local, published, pending}` | Null: close |
| `tcp/listeners/{id}/accept` | a Reference to `tcp/conns/{c}`, or absent | — |
| `tcp/listeners/{id}/ready` | parks until `accept` would succeed | — |
| `tcp/conns` | `{id: Reference}` | — |
| `tcp/conns/{id}` | `{state, local?, remote, readable, room, options, interest, reason?}` | Null: close and release |
| `tcp/conns/{id}/rx/{max}` | Bytes, at most `max`; empty is EOF; absent is nothing yet | — |
| `tcp/conns/{id}/tx` | its descriptor | Bytes (or a string's UTF-8) |
| `tcp/conns/{id}/shutdown` | its descriptor | Null: half-close transmit |
| `tcp/conns/{id}/ready/{read,write,both}` | parks for readiness | — |
| `tcp/conns/{id}/options` | the options | — |
| `tcp/conns/{id}/options/{key}` | one option | its new value |
| `tcp/conns/{id}/interest` | `read`, `write`, `both` or `none` | what `tcp/ready` lists it for |
| `udp/bind` | its descriptor | `{port, addr?}` → `udp/sockets/{id}` |
| `udp/ready` | `{sockets: {id: {pending}}}`: the sockets with a datagram; never parks | — |
| `udp/ready/wait` | parks until `udp/ready` lists something; answers it | — |
| `udp/sockets` | `{id: Reference}` | — |
| `udp/sockets/{id}` | `{local, pending}` | Null: close |
| `udp/sockets/{id}/recv` | `{from, bytes}`, or absent | — |
| `udp/sockets/{id}/send` | its descriptor | `{to, bytes}` (`bytes` Bytes, or a string's UTF-8) |
| `udp/sockets/{id}/ready/{read,write}` | parks for readiness | — |
| `policy` | the Block's effective policy (below) | — (`forbidden` at and beneath it) |
| `docs` | the profile's documentation (docs protocol) | — |
| `meta`, `meta/{path}` | descriptors (below) | — |

Every listing reads back (read consistency), and each lens entry reads
beneath its lens (`tcp/ready/conns/3`). Port 0 in `listen` or `bind` asks
for a free port (in-process networks count ephemeral ports up from
49152); `connect` and `send` to port 0 are `invalid_argument`. A `local` is absent until a connect
completes, and `reason` appears only on a `failed` connection.

**Absent only where served.** Absent ("nothing yet") is an answer only on
a path the profile serves. A read or a write of any other path is
`invalid_argument` on every provider:

- a child of a node of a fixed shape that is neither a template nor one
  of the node's fields — the root, `tcp`, `udp` and the handle
  collections (templates only), a connection's `options` (the option
  names), `tcp/ready` (`conns`, `listeners`), `udp/ready` (`sockets`), a
  connection, a listener and a socket (their node's fields), and
  `resolve/{name}` (`addrs`): `tcp/wait`, `tcp/ready/waits`,
  `tcp/listeners/3/accpet`, `tcp/conns/3/options/ttl`;
- anything beneath a parking or consuming path (`tcp/ready/wait/100`,
  `tcp/listeners/3/accept/x`);
- a path that starts a template without completing it (`tcp/conns/3/rx`,
  `tcp/conns/3/ready`).

Beneath a field, and beneath every other node (`interfaces`, `policy`,
`docs`, `meta`, an action's descriptor), a read navigates the node's
value (`tcp/conns/3/state`, `tcp/ready/conns/3`), absent where the value
has nothing; an id fills `{id}` whatever its spelling (a non-canonical
one names nothing); and a write there is `forbidden` (read-only). So a
Block that waits on a misspelled readiness path learns so at once,
instead of reading "nothing ready" forever. `meta` lists every
template, and says which park before a Block waits on one
(*Descriptors*, below); a path beneath a node that no template covers
reads inside the node's value.

A connection is a **consuming byte stream** (`docs/patterns/duplex-stream.md`),
not a seekable one (`docs/patterns/bytestream.md`): `rx/{max}` takes
bytes away, and there is no offset. It differs from the parking
`structfs.binary_stream` profile (spec 14) in the ways this chapter
requires: `rx/{max}` answers absent rather than parking, `tx` refuses
rather than parks, readiness is the `ready` paths and the lenses, the
handle's node is the connection's state, and Null closes gracefully.

## Rules

- **Nothing parks except readiness.** `accept`, `rx`, `recv`, `tx`,
  `send`, `resolve/{name}` and every node read answer at once, so a
  single-threaded Block multiplexes freely: park on a `ready` path — or
  arm a watch on it (`/iso/watches`, spec 09) and park on the mailbox —
  then read and write without parking. A name lookup is no exception:
  `resolve/{name}` is absent while it runs, and `resolve/{name}/ready` is
  its readiness. Answers may be cached, bounded.
- **One wait for all.** `tcp/ready` and `udp/ready` are the aggregate
  readiness lenses, the profile's `epoll_wait`: one read, never parking,
  lists every handle with something to do, its entry inline — a
  connection whose `interest` is met (`read`: bytes, an EOF not yet
  read, a reset or a failure; `write`: room or a closed transmit, a
  reset or a failure; `both`: either; `none`: never — as its
  `ready/{read,write,both}` would answer now, but for an EOF the Block
  has read), a listener with an accept pending, a socket with a
  datagram, and every handle a seek left `reset` or `lost`. UDP write
  readiness stays per socket. `*/ready/wait` parks until the lens lists
  something, so one watch serves a whole server. The lenses are
  level-triggered: a handle stays listed until it has nothing to do, so
  a Block that cannot act on one (an echo with no room to send what it
  read) writes its `interest` — `epoll_ctl` as a write. An EOF is
  something to do once: after an `rx` answered it (empty), the
  connection is no longer listed for reading — its write side still
  counts, per its `interest` — so a Block that read EOF and waits on
  `tcp/ready/wait` parks rather than returning at once. Its own
  `ready/read` still answers at EOF. An accepted
  connection's interest starts `read`; a connecting one's is `write`
  until it is first used once open (`rx`, `tx`, `shutdown` — a use while
  it still connects leaves it `write`), then `read`, unless the Block set
  one — so a connect's completion is listed, once, either way. A lens
  costs what changed, not what is held.
- **Connect is non-blocking.** The handle returns at once in state
  `connecting`, which moves to `open` or to `failed` with `reason` one of
  `refused`, `unreachable`, `timeout` or `denied` (the host refused, as
  `EACCES`, or a policy refused the address a name resolved to). A refusal
  known when the connect is written fails the write instead (`forbidden`),
  and no handle is opened. `ready/write` fires when the connect completes
  either way.
  `tx` while connecting is `unavailable` (no room yet); `shutdown` while
  connecting is `conflict`.
- **Counts are exact for one caller.** `readable` is the bytes `rx` would
  return now; `room` the bytes `tx` accepts now. Readiness never
  reserves. `tx` moves the whole chunk or nothing; an empty `tx` moves
  nothing and succeeds. `shutdown` twice is a no-op.
- **Close is graceful.** The peer drains what was sent, then reads EOF;
  the closing side's unread receive is discarded. A Null write to an
  unknown handle is a no-op.
- **Options** are `nodelay` (boolean, default `false`), `keepalive`
  (boolean, `false`), `rcvbuf` and `sndbuf` (byte counts in
  `1..=4194304`, 65536; kernel buffers are charged to the Block's buffer
  budget) and `linger` (Null for off, the default, or seconds in `0..=5`:
  a lingering close holds a host thread, so a host edge closes such a
  socket on a blocking thread, never a runtime worker); any other key, or
  a value of the wrong shape or beyond its range, is `invalid_argument`.
  Every provider validates and records them; a host edge applies them to
  its socket (the host may round buffer sizes) — every one written, and
  of a connect's, those that differ from the defaults: a default buffer
  size leaves the host's own sizing (its autotuning) in place, and is
  charged as 65536. An option write to a failed connection is
  `conflict`.
- **Closing a connecting connection abandons the connect**: the host
  attempt and its socket go at once, so a Block that connects and closes
  in a loop holds nothing beyond its budgets. A closed open connection
  with bytes the Block sent still unsent holds a drain place while it
  flushes, and a lingering close a lingering place, in bounded budgets
  (per Block, and per host with a few places reserved for every live
  Block); a close with unsent bytes that finds no drain place is
  abortive — those bytes are dropped and the peer is reset — as is a
  drain the host cuts off (a peer that stopped reading) with bytes still
  unsent; a lingering close that finds no place closes without linger.
  A close with nothing unsent is always graceful: the peer reads every
  byte the host queued, then EOF.
- **Datagrams** are at most 65,507 bytes (`invalid_argument` beyond). A
  socket queues a bounded number and bytes of them and drops arrivals
  beyond, and a datagram to an unreachable or unresolved destination is
  dropped, as UDP does. `send` takes an address literal or a name the
  provider knows without a lookup (its static names, a policy's links);
  a host edge refuses a name that needs DNS as `invalid_argument` — the
  Block resolves first, as `sendto(2)` takes an address.
- **Loopback is the Block's own.** `localhost` (and `*.localhost`), every
  address of `127.0.0.0/8`, `::1`, the unspecified addresses (`0.0.0.0`,
  `::`), their IPv4-mapped and -compatible forms, and every spelling a
  resolver accepts for them (a trailing dot, `127.1`, `2130706433`, hex
  and octal parts) name the Block's own network, never a host's: a union
  keeps them on its first side, a policy's wildcard rule never admits
  them, and a name that resolves to one is checked as the address it
  resolved to. A guest-facing host edge refuses the host's own interface
  addresses as it refuses its loopback, unless a rule names the address.
- **Addresses have classes**, and rules admit by them — on a literal and
  on whatever a name resolves to, in every spelling a resolver accepts
  (`2852039166` and `[::ffff:169.254.169.254]` are `169.254.169.254`; an
  IPv6 address embedding IPv4 — mapped, compatible, NAT64, 6to4 — is the
  class of what it embeds):

  | Class | Ranges | Admitted by |
  |---|---|---|
  | global | unicast not below | any matching rule, wildcards included |
  | private | `10/8`, `172.16/12`, `192.168/16`, `100.64/10`, `fc00::/7` | a rule naming the address, or a network containing it |
  | documentation | `192.0.2/24`, `198.51.100/24`, `203.0.113/24`, `198.18/15`, `2001:db8::/32`, `3fff::/20` | as private |
  | link-local | `169.254/16`, `fe80::/10` | only a rule naming the address |
  | metadata | `169.254.169.254`, `fd00:ec2::254`, `100.100.100.200`, `168.63.129.16` | only a rule naming the address |
  | multicast, broadcast, reserved | `224/4`, `ff00::/8`; `255.255.255.255`; `0/8`, `240/4`, `192.0.0/24`, IPv6 outside `2000::/3` | only a rule naming the address |
  | local | loopback, unspecified (above) | only a rule naming a local host |

  A wildcard host (`*`) and a label wildcard (`*.example.com`: any name
  beneath `example.com`, never `example.com` itself, never an address)
  admit only global addresses. A name rule (`api.example:443`), and a
  link to a name, admits only the global addresses its name resolves to
  — a name's DNS is not the host's to vouch for, so no rebinding reaches
  the host's LAN: a private or documentation address it resolves to is
  admitted only when an address or CIDR rule for that port covers it too
  (`db.internal:5432` with `10.0.0.0/8:5432`), and the refusal names the
  rule to add. A CIDR rule (`10.0.0.0/8:5432`, `[fd00::/8]:*`; no host
  bits set) admits the addresses in it up to private; an address rule
  admits exactly its address, whatever its class.
- **A Block reads its authority, never writes it.** `policy` is
  `{links: {name: true}, allow: [{rule: "host:port", admits: [class,
  ..]}, ..], tcp: {port: {published}}, udp: {port: {published,
  replies}}, allow_unpublished}` — the names it may use, the destinations
  beyond its network it may reach (the effective allowlist, each rule
  with the address classes it can admit, so a narrowed rule never reads
  more permissive than enforced; a rule that can admit nothing is not
  listed), the guest ports a policy knows (published,
  or exposed and not) and whether a listen on another port is admitted.
  It never shows a host address or port. A field a provider does not
  serve is a restriction it does not impose: a provider with no authority
  serves its links and `allow_unpublished: true`; a union merges its
  sides (maps by key, arrays without repeats, booleans true when either
  is); a policy's own fields are authoritative, and it adds only its
  inner provider's links.

### States

| State | Meaning |
|---|---|
| `connecting` | connect issued, not complete |
| `open` | established (bytes queued before an EOF still read as `open`) |
| `half_closed` | this end shut down transmit |
| `peer_closed` | EOF seen: the peer finished |
| `closed` | both directions finished |
| `failed` | the connect failed; see `reason` |
| `reset` | the receive side was torn down and queued bytes lost: a peer reset, a listener closed with the connection still pending, or a seek handoff |
| `listening` | a listener accepting |
| `lost` | a listener or socket that could not be re-bound after a seek handoff |

### Errors

| Error | When |
|---|---|
| `invalid_argument` | a malformed address, request, option key or value; a zero or non-canonical read size; port 0 for `connect` or `send`; an oversized datagram; a read or write of a path outside the profile |
| `conflict` | port taken; write after close or shutdown; I/O on a failed or reset connection, or on a lost handle; overwriting a live handle |
| `forbidden` (`PermissionDenied`) | refused by policy (no handle is opened); writing a read-only path |
| `resource_limit` | a handle, connecting, accepted, lookup or buffer budget is exhausted |
| `unavailable` (`Overloaded`) | a full buffer: `tx` beyond `room` (or while connecting), a `send` that would block |
| `not_found` | a write beneath an unknown handle |

A Block without the grant has no `services/network`: every operation
there is `forbidden` at namespace routing, like any unwired path, and so
is arming a watch on it.

## Descriptors

`meta` is a map of path template (`tcp/conns/{id}/rx/{max}`) →
`{readable, writable, blocking, consuming, class, template,
description}`, and an action's descriptor adds `accepts` (its payload)
and, for an action that opens a handle, `returns` (the handle template)
and `type: {name: "action"}`. `meta/{concrete path}` reads the
descriptor of its template, and `template` names it: every path the
template matches has that descriptor, so a runtime caches one per
template rather than one per id. A path beneath a described node that no
template covers reads inside the node's descriptor
(`meta/tcp/conns/3/readable`).

Every provider and combinator describes every template of the profile,
each as the profile does: `meta` is the same on all of them. It is how a
client checks a path before it waits on it — whether it parks
(`blocking`), takes something away (`consuming`), and what it records as
(`class`). `meta` describes templates, not every path: a path beneath
a node that no template covers (`tcp/conns/3/state`) reads inside the
node's value, and `meta/` of it reads inside the node's descriptor
(above), not a descriptor of its own.

- `blocking`: exactly the per-handle `ready` paths,
  `resolve/{name}/ready`, `tcp/ready/wait` and `udp/ready/wait` (the
  lenses `tcp/ready` and `udp/ready` themselves never park).
- `consuming`: `accept`, `rx/{max}` and `recv`.
- So every blocking path is watchable — because its descriptor says so
  (spec 09 reads the descriptor, never the name).
- `class`, the path's determinism class (spec 12): `input` for reads of
  the world (`accept`, `rx`, `recv`, `resolve`, `interfaces`, `policy`,
  every node and its state), `effect` for the action paths (`listen`,
  `connect`, `bind`, `tx`, `send`, `shutdown`). Close — a Null write to a
  node — is a write to an `input` node, recorded as every `input` write
  is: its acknowledgement and payload digest (spec 12; the payload is
  Null). The profile declares no `observation` path.

See `docs/patterns/meta.md`.

## Providers and Composition

Every provider serves the same interface, so they compose:

- **Memory network** (`MemoryNetwork`): in-process and deterministic —
  loopback between its own listeners and connectors, configurable
  interfaces, a scripted name table. The reference for tests. In-process
  networks bind per host: a port bound on one address is taken on all.
- **Switch** (`Switch`): one network for an Assembly's Blocks, with no
  sockets. Each Block's endpoint, named for it, listens on its own ports
  and reaches the others as `{name}:{port}` — and by its *links*, other
  names for its peers (`database` → `db`), which never leave the switch
  and so need no grant. The names a switch owns for an endpoint — its
  own name, its links and the names reserved for it, live or not,
  compared as a resolver compares them (without case or trailing dots:
  `DB.` is `db`) — stay the switch's:
  while no endpoint answers to one, `resolve/{name}` reads `{addrs: []}`
  and a connect fails `refused`, so a union never hands the name to its
  other side (a host resolver, whose search domains could turn `db` into
  someone else's host). A name a switch can hold is a host name with no
  `:`, `/`, `@`, brackets, whitespace or `*`, and neither a loopback or
  unspecified spelling nor an address literal in any spelling a resolver
  accepts (`10.0.0.5`, `10.0.5`, `167772165`).
- **Edge** (`Edge`): host TCP and UDP, terminated at the host: each host
  connection is pumped into a bounded duplex stream, so backpressure
  reaches the remote peer. No packets, no netstack. An edge grants
  whatever the host can reach; a guest-facing one is always behind a
  policy, and may refuse the host itself outright (loopback, unspecified
  and its own interface addresses, in every form embedding them — asked
  of the host by binding, or, for a family whose addresses it binds
  without holding them, by enumerating its interfaces (an address the
  host answers only through a local route, with no interface address, is
  then not seen: a known residual) — refused with the words of a policy
  refusal. Not indistinguishably, though: a policy refuses an address
  literal when the connect is written, while a host address fails the
  handle `denied` once its connect runs, so a Block can tell the two
  apart by when the refusal comes and learn which addresses are the
  host's. That leak is accepted; it is of low value to a guest). Its name lookups
  run in a bounded pool shared by the edges of a host and fair between
  them, each edge accounted under a key (a Block's path, so a restarted
  Block shares the account its last view left running): each holds at
  most its share of concurrent lookups, every live edge has one slot
  reserved (the others share what is left), and freed slots go
  round-robin, so no Block's lookup flood starves another's. A lookup
  that times out or fails is never remembered; a definitive "no such
  name" stands only seconds.
- **Policy** (`Policy<N>`): authority over a provider, the profile's `cs`.
  The whole policy is a value (`PolicyConfig`): what a host builds it
  from and what it reports.
  - *Links*: a name table (`db` → a host); a linked name is always
    admitted and reads back, in `remote`, as the name.
  - *Allowlist*: `host:port` patterns, either part `*`, the host a name,
    a label wildcard, an address or a CIDR network, admitting by address
    class (above); a wildcard host never matches a local host. Anything
    else is `forbidden`. A declaration meets the grant under the classes
    too: `*` met with an address or network admits only its global
    addresses.
  - *Names*: the policy resolves a name it admits (or a link's target)
    through the inner provider's `resolve`, checks the rules again on the
    address found by its class — a loopback or unspecified result is
    admitted only by a rule naming a local host, or a link to one — and
    hands the inner
    provider that address, so what it checked is what is reached. While
    the lookup runs the Block holds a `connecting` handle the policy
    keeps; a datagram to a name not yet resolved is dropped. A lookup is
    itself traffic: `resolve/{name}` reaches the inner provider only for
    names an allow rule admits, others are `forbidden`.
  - *Publication*: guest port 80 → host `127.0.0.1:8080` (the guest sees
    local port 80, the inner provider binds 8080; one host address per
    guest port). A TCP listen on an unpublished port is `forbidden`
    unless unpublished listens are allowed. A UDP bind on an unpublished
    port opens an ephemeral inner socket, shown at the port the Block
    asked for, that accepts datagrams only from the last 64 destinations
    it sent to (as a NAT keeps a client socket); its `pending`,
    `ready/read` and `udp/ready` entry count only those. A published UDP
    socket is a server: it may reply to a recent source beyond the
    allowlist. That is a reflection path — whoever can reach the port can
    name (spoof) a source the Block then sends to — so a publication may
    limit replies to the allowlist (`replies: allowlisted`).
  - *Declared needs*, least privilege in the guest's own words: `connect`
    patterns (a destination must be admitted by both the allowlist and
    the declaration: the effective allowlist is their intersection) and
    `expose`d ports (only those may be published or, where unpublished
    listens pass through, listened on).
  - *Reserved names*: names another provider owns (a switch's), refused
    outright — connects, datagrams and lookups.
  - *Address view*: every `local` reads with the guest's own address —
    and, given a guest-side ephemeral port source, an outbound
    connection's port too, reserved there for the connection's life. A
    `remote` is rewritten only to the name the guest connected to, so an
    inbound connection on a published port shows the real client.
  - *Budgets*: the connections a policy answers for and the lookups it
    waits on at once are bounded (`resource_limit` beyond), and so are
    its own queues for ephemeral sockets, under the buffer budget. A
    policy relies on its inner provider's connect answering on its first
    poll.
- **Union** (`Union<A, B>`): links first, then the other side. Connect,
  send and a lookup's readiness go to `A` when the host is local
  (loopback, above) or `A` resolves it, otherwise to `B`; listen and bind
  open on both at one port, a side that refuses by policy left out;
  listings union both.
- **Resume** (`Resume<N>`): owns the guest's handle ids so they survive a
  seek handoff (below).

Every provider can be **released**: its handles closed, host ports freed
and parked `ready` reads failed, whoever still holds the view. A host
releases a Block's view when the Block stops.

**Limits.** Every handle table, buffer and queue is bounded; the
reference defaults (`structfs_net::Limits`) are 64 listeners, 1024
outbound connections (64 of them connecting at once), 1024 accepted
connections — a budget of their own, so peers outside cannot spend a
Block's outbound one — and 64 sockets per view, a backlog of at most
128, 64 KiB per connection direction, 256 datagrams and 1 MiB queued per
socket, 64 pending lookups, 64 closes draining and 16 lingering at once
(beyond them, a close with unsent bytes is abortive and a lingering one
drops its linger; a host bounds both across its views too, reserving a
few places for every live view), and
256 MiB of buffers. The buffer budget counts each handle's worst case
when it is created — a connection's two directions and the kernel
buffers it asks for, a socket's queue, a listener's backlog of pending
connections, a policy's queue per ephemeral socket — and refuses one
that would pass it (`resource_limit`; an option growing it, when set).
It is one budget per Block: every layer of a Block's view (switch
endpoint, edge, policy) charges the same one. The lookup budget counts every
lookup however it starts: a `resolve/{name}` read, its `ready` (and so a
watch armed on it), a connect or a datagram to a name.

A conformance suite (`structfs_net::conformance::check_network`)
certifies any provider: store conventions and read consistency,
self-description (`meta` describes every template as the profile does,
and a read or write outside the profile is `invalid_argument`), `policy`
(read-only, a non-blocking `input`), nothing parking outside readiness
and a connect answering at once, the aggregate lenses and interest, the
connect state machine, EOF and half-close, the error taxonomy, budgets,
and UDP.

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

`fw` provides `$net` as an *instanced* import: each Block wired to it —
directly, or through nested Assemblies' import bindings — gets its own
view, `Resume(Union(switch endpoint, Policy(Edge)))`, one view however
many prefixes the Block wires it at; the views of one run share one
switch. So `connect {to: "db:5432"}` from `web` reaches `db`'s listener
on 5432, and anything the switch does not name goes to the host edge,
where the Block's policy decides. A switch endpoint is keyed by the
Block's path from the top Assembly and is unique; Blocks reach each other
by local name only within their own Assembly instance, so a nested
Assembly's `web` and the top one's are two hosts. The edge never reaches
the host's loopback, and every `local` reads with the Block's own name —
an outbound host connection's with a port from its switch endpoint's
ephemeral counter, so the Block sees one port space. A Block wired to an
instanced import starts with its Assembly rather than lazily (spec 05):
peers reach it through the network, which lazy startup cannot see. A
spawn-time grant of `services/network` hands the child a slice of the
spawner's own view. A later instance of the Assembly — a fork a
management store restores in the same run (spec 16, *Through `fw`*) —
gets views of its own, scoped to its instance, and publishes nothing:
published ports are the first instance's.

Authority comes from the command line — what the host exposes is the
host's decision:

- `-p/--publish [BLOCK=][ADDR:]HOST_PORT:GUEST_PORT` publishes a guest
  TCP port on the host (`ADDR`, an IP address literal — `localhost` is
  `127.0.0.1` — defaults to `127.0.0.1`, `BLOCK` to the top Assembly's
  public Block; both ports nonzero). A listen on an unpublished port
  opens on the switch alone.
- `--allow-connect [BLOCK=]HOST:PORT` (either part `*`; `HOST` a name, a
  `*.example.com` label wildcard, an address or a CIDR network) admits
  outbound host connections, datagrams and name lookups, for every
  networked Block or one, under the address classes (above). An address
  rule also lets the edge reach that address when it is one of the
  host's own. With none, Blocks reach only each other. A rule naming the
  host's loopback (or a network wholly inside it) is a usage error.
- `BLOCK` is a path from the top Assembly (`web`, `svc/web`) and must
  name a Block that receives `$net`. A guest port published twice for
  one Block, and publications whose host addresses overlap (the same
  port on the same address, compared as parsed — `localhost:8080` and
  `127.0.0.1:8080` overlap — or on a wildcard address and any other),
  are usage errors.

Each Block's view is bounded by `fw`'s own limits
(`featherweight::network::block_limits`): 64 listeners of backlog at
most 32, 512 outbound connections (32 connecting at once) and 512
accepted ones, 64 sockets, 64 KiB per connection direction, 32 pending
lookups, 16 closes draining and 4 lingering at once, and 64 MiB of
buffers, one budget across the Block's switch endpoint, edge and policy;
a run makes at most 32 host lookups at once, each Block's share 32
divided by the number of networked Blocks (at least 1), with one slot
reserved for every live Block.

An Assembly may say what each Block *needs*, so the host grants no more
than that. A declaration narrows; it never grants:

```yaml
blocks:
  web:
    artifact: web.wasm
    network:
      expose: [80]                  # guest TCP ports it serves
      connect: ["api.example:443"]  # destinations beyond the Assembly
      links: {database: db}         # other names for its peers
```

- `expose`: when declared, a `-p` for any other guest port is a usage
  error; the Block's `policy` lists every exposed port, `published` or
  not.
- `connect`: when declared, a connect, datagram or lookup leaves the host
  only when both `--allow-connect` and the declaration admit it: with
  `connect: ["api.example:443"]`, `--allow-connect '*:443'` still refuses
  `other.example:443`.
- `links`: a name for a peer Block of the same Assembly that receives
  the same network, under a name no Block of the Assembly has. A link
  never leaves the switch, so it needs no grant; its connections read
  `remote` with the peer's own name.

Unknown fields are usage errors (`x-` extensions excepted). The Block
reads the result at `policy`.

**Every Block name and link name of a networked Assembly is the
switch's** — a Block's own name included, in any case and with any
trailing dots — for that Assembly's Blocks: reserved on the switch and at the
edge policy, it names a peer, live or not, and never a host. So a Block
named `github.com` makes `github.com` unreachable over the edge for its
Assembly, whatever `--allow-connect` says — it fails closed (`refused`
while the Block is down, `forbidden` at the edge policy). Every such name
must be one a switch can hold (above); a networked Assembly with another
is a usage error. A Block the grant was not checked for gets no network
at all, never the grant undeclared.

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
byte once. Its descriptors declare class `observation`: reading it
touches nothing the Block can see (no data moves, no id is minted, no
handle is marked ready). It is the host's alone, never mounted in a
Block's namespace, and not a path of the profile.

## Determinism

The profile's paths carry the classes above, and the reference runtime
records by them (spec 12, *Classes Declared by Stores*; `fw` opts its
`$net` providers in as serving a meta lens, `HostStore::with_meta_lens`):
`accept`, `rx`, `recv`, `resolve` and node reads are recorded as answers;
`listen`, `connect`, `bind`, `tx`, `send` and `shutdown` as
acknowledgements with a payload digest, their payloads too under `fw
--record-effects`; a `ready` event delivered by a watch is a mailbox
input. So a recording keeps every byte a Block reads from the network,
and grows without bound while traffic flows; no budget of this chapter
bounds it. A host bounds it operationally: record into a size-limited
filesystem or quota, keep recorded runs short, and record only what it
means to replay. Since the profile declares no `observation` path, a replay is
answered entirely from the transcript and runs **with no network
mounted**: `fw --replay` provides `$net` unmounted — no switch, no host
sockets, no published ports — serving only the profile's descriptors at
`meta` (the replay itself classifies from the transcript's class
records, never from a store), and nothing leaves. The same unmounted
`$net` holds a restored checkpoint's network state for inspection only:
the fork restores held and never goes live (spec 16, *Restoring*).

The network is a live input: no seed governs what a peer sends or when.
A seeded or simulated run reproduces a networked Block through its
transcript, not through its sources; under deterministic simulation
watches are refused (spec 09).

### Seek

A seek's prefix that wrote into the network is not refused: the network
mount is **resumable** (spec 12, *Seek*). While the prefix replays, the
runtime shows the mount's provider every operation the Block made
beneath it, payloads included; at the handoff, before the Block's first
live operation, the provider reconciles:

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
`SeekResume` hook (`resumable_host_store`). Watches the prefix left armed
are re-armed after the provider reconciles, under the ids the Block
holds (spec 12), so a Block parked on its mailbox for a network `ready`
event receives it without re-arming — at once for a `reset` connection
or `lost` listener.

### The browser host

The profile is a grant, so a host that wires nothing grants no network,
and its Blocks see `services/network` refused as unwired. The browser
host (`featherweight/host/browser`) grants it on request: a page's
Blocks (one per worker) share one switch — a port of the reference
`Switch`, its templates and descriptors generated from `structfs-net`,
its answers held to the crate's by a committed parity script — and each
Block's view behaves as `fw`'s grant with no `--allow-connect` —
`Resume(Union(switch endpoint, Policy))`, bounded by `fw`'s block limits:
what the switch names stays on it, anything else is refused by policy
(`forbidden`), and `policy` reads as the union merges it. One page
network is one Assembly instance's scope: every Block name it has
granted (and every name of the roster it is given) is reserved on every
endpoint, so a peer not running is `refused` whatever the start order.
There is no host edge (a browser has no sockets); the page itself is the
host of the publication direction: it connects to an address a Block's
grant publishes and the Block accepts on its listener, the page reading
and writing streams. A Block's worker, parked in `Atomics.wait`, reaches
its view (on the main thread, or in a dedicated network worker) through
a SharedArrayBuffer ring the network's thread answers into, so `ready`
paths park exactly as here and nothing else does; watches on the
profile's watchable paths fire into the mailbox. Transcripts classify
and pin descriptors as this chapter's *Determinism* says, in either line
format, so a networked Block recorded by `fw` replays in the browser and
vice versa, and a seek hands off through the host's `Resume` as above.
A networked core-wasm Block that declares plain JSON moves TCP payloads
(`rx/{max}`, `tx`) with `read_bytes` and `write_bytes` (spec 11, *Byte
payloads*). UDP's are maps holding a byte string: `read_bytes` of `recv`
reaches it whole in Value JSON v1 (spec 11 status `3`, *Values the
serialization cannot carry*) — a plain `read` fails `-9`, and the consumed
datagram is lost — and `send` takes a string `bytes` (its UTF-8); a datagram that is
not UTF-8 needs a declared serialization that carries byte strings (the
tagged Value JSON profile, or CBOR natively), which moves every payload
through `read` and `write`.

## Deliberately Out

No `iso/net`; no `select` primitive (watches and the mailbox are the
poll); no raw or packet sockets, no routing tables, no full BSD socket
option surface; no reconnect on seek. Loopback and `AF_UNIX` inside a
guest's own personality (an x86 interpreter, say) stay inside it; only
`AF_INET`-style traffic crosses into the provider.

## Lineage

Plan 9's `/net`: a directory per protocol, `clone` as a write that
returns a handle path, `cs` as the naming and policy translator, and
authority as whatever is bound into the namespace. Fuchsia's one-shot
waits delivered to one port, the slot reserved at registration (as
watches reserve a mailbox event), and Starnix keeping `AF_UNIX` inside
its Linux personality.
