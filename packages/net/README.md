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
read  meta/tcp/conns/0/ready/read         -> {readable, writable, blocking, consuming, class, ...}
```

Nothing parks except `ready` paths, so a single-threaded caller multiplexes
freely. Every provider is a `DetachedStore`, and `ready` reads hold no lock
while parked.

## Providers

| Provider | What it is |
| --- | --- |
| `MemoryNetwork` | The deterministic in-process reference network (loopback, configurable interfaces, scripted names) |
| `Switch` / `SwitchEndpoint` | One network for an assembly's blocks: each endpoint listens on its own ports, others reach it as `{name}:{port}` |
| `Edge` (feature `edge`) | Host TCP/UDP through Tokio, terminated at the host |
| `Policy<N>` | Links (name table), outbound allowlist, publication map, listen rules, guest address view |
| `Union<A, B>` | Links first, then the edge: connect and send by resolution, listen and bind on both, listings unioned |
| `Resume<N>` | Owns the guest's handle ids so they survive a seek handoff: fed the replayed prefix, it re-binds listeners and sockets (`state: lost` where refused) and answers connections as `state: reset` |

All serve the same interface, so they compose:
`Union::new(switch.endpoint("web")?, Policy::new(edge).publish(80, "127.0.0.1:8080")?)`.
Featherweight's `fw` grants each block
`Resume::new(Union::new(switch.endpoint(block)?, Policy::new(Edge::new(rt))))`
as its `$net` import (Isotope spec 15).

## Conformance

`structfs_net::conformance::check_network(server, client, &Target)` certifies
any provider: the skeleton, `docs` and `meta`; listings as maps of id →
Reference and read consistency; nothing parking outside `ready`; the connect
state machine, data, half-close, EOF and graceful close; the error taxonomy;
budgets; UDP. The crate runs it against every provider above (the edge on
`127.0.0.1`, port 0).

Without the `edge` feature the crate is portable: no executor, timers or
sockets, and it builds for `wasm32-unknown-unknown`. The crate docs record
the decisions the profile leaves open.
