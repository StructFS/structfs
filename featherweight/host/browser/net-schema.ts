// Generated from the structfs-net crate (packages/net/src/schema.rs and
// engine.rs) by featherweight/tests/browser_network.rs:
//
//   cargo test -p featherweight --test browser_network -- --ignored regenerate
//
// Do not edit: `the_browser_network_schema_is_current` holds it to the
// crate. net-store.ts serves these templates, descriptors and docs.

export interface NetTemplate {
  path: string;
  readable: boolean;
  writable: boolean;
  blocking: boolean;
  consuming: boolean;
  class: string;
  description: string;
  accepts: readonly (readonly [string, string])[];
  returns: string | null;
}

/// Every path of the profile (`structfs_net::TEMPLATES`).
export const TEMPLATES: readonly NetTemplate[] = [
  {
    "accepts": [],
    "blocking": false,
    "class": "input",
    "consuming": false,
    "description": "Interfaces: {name -> {addrs, mtu, up}}",
    "path": "interfaces",
    "readable": true,
    "returns": null,
    "writable": false
  },
  {
    "accepts": [],
    "blocking": false,
    "class": "input",
    "consuming": false,
    "description": "Statically known names: {name -> {addrs}}",
    "path": "resolve",
    "readable": true,
    "returns": null,
    "writable": false
  },
  {
    "accepts": [],
    "blocking": false,
    "class": "input",
    "consuming": false,
    "description": "Resolve a name: {addrs}; absent when unknown or while a lookup is pending (reading starts one); never parks",
    "path": "resolve/{name}",
    "readable": true,
    "returns": null,
    "writable": false
  },
  {
    "accepts": [],
    "blocking": true,
    "class": "input",
    "consuming": false,
    "description": "Park until a lookup of name is done (then resolve/{name} answers)",
    "path": "resolve/{name}/ready",
    "readable": true,
    "returns": null,
    "writable": false
  },
  {
    "accepts": [],
    "blocking": false,
    "class": "input",
    "consuming": false,
    "description": "TCP: listen, connect, listeners, conns, ready",
    "path": "tcp",
    "readable": true,
    "returns": null,
    "writable": false
  },
  {
    "accepts": [
      [
        "port",
        "integer 0..=65535, required; 0 picks a free port"
      ],
      [
        "addr",
        "string, optional: local address (default: every address)"
      ],
      [
        "backlog",
        "positive integer, optional: pending connections held"
      ]
    ],
    "blocking": false,
    "class": "effect",
    "consuming": false,
    "description": "Listen: write {port, addr?, backlog?}, returns tcp/listeners/{id}",
    "path": "tcp/listen",
    "readable": true,
    "returns": "tcp/listeners/{id}",
    "writable": true
  },
  {
    "accepts": [
      [
        "to",
        "\"host:port\" or {host, port}, required"
      ],
      [
        "options",
        "map, optional: initial connection options"
      ]
    ],
    "blocking": false,
    "class": "effect",
    "consuming": false,
    "description": "Connect (non-blocking): write {to, options?}, returns tcp/conns/{id}",
    "path": "tcp/connect",
    "readable": true,
    "returns": "tcp/conns/{id}",
    "writable": true
  },
  {
    "accepts": [],
    "blocking": false,
    "class": "input",
    "consuming": false,
    "description": "Ready handles, never parking: {conns: {id -> {state, readable, room}}, listeners: {id -> {state, pending}}} — each connection whose interest is met, each listener with an accept pending",
    "path": "tcp/ready",
    "readable": true,
    "returns": null,
    "writable": false
  },
  {
    "accepts": [],
    "blocking": true,
    "class": "input",
    "consuming": false,
    "description": "Park until tcp/ready lists something; answers it",
    "path": "tcp/ready/wait",
    "readable": true,
    "returns": null,
    "writable": false
  },
  {
    "accepts": [],
    "blocking": false,
    "class": "input",
    "consuming": false,
    "description": "Listeners: {id -> Reference}",
    "path": "tcp/listeners",
    "readable": true,
    "returns": null,
    "writable": false
  },
  {
    "accepts": [],
    "blocking": false,
    "class": "input",
    "consuming": false,
    "description": "Listener: {state, local, published, pending}; write null to close",
    "path": "tcp/listeners/{id}",
    "readable": true,
    "returns": null,
    "writable": true
  },
  {
    "accepts": [],
    "blocking": false,
    "class": "input",
    "consuming": true,
    "description": "Accept: a Reference to tcp/conns/{c}, or absent; never parks",
    "path": "tcp/listeners/{id}/accept",
    "readable": true,
    "returns": null,
    "writable": false
  },
  {
    "accepts": [],
    "blocking": true,
    "class": "input",
    "consuming": false,
    "description": "Park until accept would succeed",
    "path": "tcp/listeners/{id}/ready",
    "readable": true,
    "returns": null,
    "writable": false
  },
  {
    "accepts": [],
    "blocking": false,
    "class": "input",
    "consuming": false,
    "description": "Connections: {id -> Reference}",
    "path": "tcp/conns",
    "readable": true,
    "returns": null,
    "writable": false
  },
  {
    "accepts": [],
    "blocking": false,
    "class": "input",
    "consuming": false,
    "description": "Connection: {state, local?, remote, readable, room, options, interest, reason?}; write null to close",
    "path": "tcp/conns/{id}",
    "readable": true,
    "returns": null,
    "writable": true
  },
  {
    "accepts": [],
    "blocking": false,
    "class": "input",
    "consuming": true,
    "description": "Receive at most max bytes; empty is EOF, absent is nothing yet; never parks",
    "path": "tcp/conns/{id}/rx/{max}",
    "readable": true,
    "returns": null,
    "writable": false
  },
  {
    "accepts": [
      [
        "",
        "bytes (or a string's UTF-8)"
      ]
    ],
    "blocking": false,
    "class": "effect",
    "consuming": false,
    "description": "Transmit: the whole chunk or nothing (Overloaded beyond room)",
    "path": "tcp/conns/{id}/tx",
    "readable": true,
    "returns": null,
    "writable": true
  },
  {
    "accepts": [
      [
        "",
        "null"
      ]
    ],
    "blocking": false,
    "class": "effect",
    "consuming": false,
    "description": "Half-close transmit: write null",
    "path": "tcp/conns/{id}/shutdown",
    "readable": true,
    "returns": null,
    "writable": true
  },
  {
    "accepts": [],
    "blocking": true,
    "class": "input",
    "consuming": false,
    "description": "Park until rx has bytes or EOF",
    "path": "tcp/conns/{id}/ready/read",
    "readable": true,
    "returns": null,
    "writable": false
  },
  {
    "accepts": [],
    "blocking": true,
    "class": "input",
    "consuming": false,
    "description": "Park until tx has room (fires when a connect completes)",
    "path": "tcp/conns/{id}/ready/write",
    "readable": true,
    "returns": null,
    "writable": false
  },
  {
    "accepts": [],
    "blocking": true,
    "class": "input",
    "consuming": false,
    "description": "Park until read or write is ready",
    "path": "tcp/conns/{id}/ready/both",
    "readable": true,
    "returns": null,
    "writable": false
  },
  {
    "accepts": [],
    "blocking": false,
    "class": "input",
    "consuming": false,
    "description": "Connection options",
    "path": "tcp/conns/{id}/options",
    "readable": true,
    "returns": null,
    "writable": false
  },
  {
    "accepts": [],
    "blocking": false,
    "class": "input",
    "consuming": false,
    "description": "One option: nodelay, keepalive, rcvbuf, sndbuf, linger",
    "path": "tcp/conns/{id}/options/{key}",
    "readable": true,
    "returns": null,
    "writable": true
  },
  {
    "accepts": [],
    "blocking": false,
    "class": "input",
    "consuming": false,
    "description": "What tcp/ready lists the connection for: read, write, both or none (accepted: read; connecting: write until first used once open, then read)",
    "path": "tcp/conns/{id}/interest",
    "readable": true,
    "returns": null,
    "writable": true
  },
  {
    "accepts": [],
    "blocking": false,
    "class": "input",
    "consuming": false,
    "description": "UDP: bind, sockets, ready",
    "path": "udp",
    "readable": true,
    "returns": null,
    "writable": false
  },
  {
    "accepts": [
      [
        "port",
        "integer 0..=65535, required; 0 picks a free port"
      ],
      [
        "addr",
        "string, optional: local address (default: every address)"
      ]
    ],
    "blocking": false,
    "class": "effect",
    "consuming": false,
    "description": "Bind: write {port, addr?}, returns udp/sockets/{id}",
    "path": "udp/bind",
    "readable": true,
    "returns": "udp/sockets/{id}",
    "writable": true
  },
  {
    "accepts": [],
    "blocking": false,
    "class": "input",
    "consuming": false,
    "description": "Ready sockets, never parking: {sockets: {id -> {pending}}} — each socket with a datagram to receive",
    "path": "udp/ready",
    "readable": true,
    "returns": null,
    "writable": false
  },
  {
    "accepts": [],
    "blocking": true,
    "class": "input",
    "consuming": false,
    "description": "Park until udp/ready lists something; answers it",
    "path": "udp/ready/wait",
    "readable": true,
    "returns": null,
    "writable": false
  },
  {
    "accepts": [],
    "blocking": false,
    "class": "input",
    "consuming": false,
    "description": "Sockets: {id -> Reference}",
    "path": "udp/sockets",
    "readable": true,
    "returns": null,
    "writable": false
  },
  {
    "accepts": [],
    "blocking": false,
    "class": "input",
    "consuming": false,
    "description": "Socket: {local, pending}; write null to close",
    "path": "udp/sockets/{id}",
    "readable": true,
    "returns": null,
    "writable": true
  },
  {
    "accepts": [],
    "blocking": false,
    "class": "input",
    "consuming": true,
    "description": "Receive one datagram: {from, bytes}, or absent; never parks",
    "path": "udp/sockets/{id}/recv",
    "readable": true,
    "returns": null,
    "writable": false
  },
  {
    "accepts": [
      [
        "to",
        "\"host:port\" or {host, port}, required"
      ],
      [
        "bytes",
        "bytes (or a string's UTF-8), required"
      ]
    ],
    "blocking": false,
    "class": "effect",
    "consuming": false,
    "description": "Send one datagram: write {to, bytes}",
    "path": "udp/sockets/{id}/send",
    "readable": true,
    "returns": null,
    "writable": true
  },
  {
    "accepts": [],
    "blocking": true,
    "class": "input",
    "consuming": false,
    "description": "Park until recv has a datagram",
    "path": "udp/sockets/{id}/ready/read",
    "readable": true,
    "returns": null,
    "writable": false
  },
  {
    "accepts": [],
    "blocking": true,
    "class": "input",
    "consuming": false,
    "description": "Park until send has room",
    "path": "udp/sockets/{id}/ready/write",
    "readable": true,
    "returns": null,
    "writable": false
  },
  {
    "accepts": [],
    "blocking": false,
    "class": "input",
    "consuming": false,
    "description": "The effective policy, read-only, in the guest's own terms: {links: {name -> true}, allow: [host:port patterns], tcp: {port -> {published}}, udp: {port -> {published, replies}}, allow_unpublished}; a field a provider does not serve is a restriction it does not impose",
    "path": "policy",
    "readable": true,
    "returns": null,
    "writable": false
  },
  {
    "accepts": [],
    "blocking": false,
    "class": "input",
    "consuming": false,
    "description": "This documentation",
    "path": "docs",
    "readable": true,
    "returns": null,
    "writable": false
  },
  {
    "accepts": [],
    "blocking": false,
    "class": "input",
    "consuming": false,
    "description": "Path descriptors: {readable, writable, blocking, consuming, class, template, description}; actions add accepts (and returns)",
    "path": "meta",
    "readable": true,
    "returns": null,
    "writable": false
  }
];

/// The connection options (`structfs_net::OPTIONS`).
export const OPTIONS: readonly (readonly [string, string])[] = [
  [
    "nodelay",
    "boolean: disable Nagle's algorithm"
  ],
  [
    "keepalive",
    "boolean: send keepalive probes"
  ],
  [
    "rcvbuf",
    "integer in 1..=4194304: receive buffer bytes"
  ],
  [
    "sndbuf",
    "integer in 1..=4194304: send buffer bytes"
  ],
  [
    "linger",
    "null or an integer in 0..=5: seconds close may linger"
  ]
];

/// The keys a descriptor may hold.
export const DESCRIPTOR_FIELDS: readonly string[] = [
  "accepts",
  "blocking",
  "class",
  "consuming",
  "description",
  "readable",
  "returns",
  "template",
  "type",
  "writable"
];

/// The nodes of a fixed shape and their value fields
/// (`structfs_net::FIXED_NODES`).
export const FIXED_NODES: readonly (readonly [string, readonly string[]])[] = [
  [
    "tcp",
    []
  ],
  [
    "udp",
    []
  ],
  [
    "tcp/listeners",
    []
  ],
  [
    "tcp/conns",
    []
  ],
  [
    "udp/sockets",
    []
  ],
  [
    "tcp/conns/{id}/options",
    []
  ],
  [
    "tcp/ready",
    [
      "conns",
      "listeners"
    ]
  ],
  [
    "udp/ready",
    [
      "sockets"
    ]
  ],
  [
    "tcp/conns/{id}",
    [
      "state",
      "local",
      "remote",
      "readable",
      "room",
      "reason"
    ]
  ],
  [
    "tcp/listeners/{id}",
    [
      "state",
      "local",
      "published",
      "pending"
    ]
  ],
  [
    "udp/sockets/{id}",
    [
      "state",
      "local",
      "pending"
    ]
  ],
  [
    "resolve/{name}",
    [
      "addrs"
    ]
  ]
];

/// The `docs` node.
export const DOCS: Record<string, unknown> = {
  "description": "TCP and UDP as paths. Writes to listen, connect and bind return handle paths; nothing parks except ready paths, so a single-threaded caller multiplexes by parking on (or watching) ready and then reading without parking. tcp/ready and udp/ready list every handle with something to do, so one park on (or watch of) tcp/ready/wait or udp/ready/wait serves them all.",
  "errors": {
    "Conflict": "port taken; write after close or shutdown; I/O on a failed or reset connection, or a lost handle; overwriting a live handle",
    "InvalidArgument": "malformed address, request, option key or value; a zero or non-canonical read size; port 0 for connect or send; an oversized datagram; a read or write of a path outside the profile (meta lists every template)",
    "NotFound": "a write below an unknown handle",
    "Overloaded": "full buffer: tx larger than room (or while connecting), send would block",
    "PermissionDenied": "refused by policy; writing a read-only path",
    "ResourceLimit": "a handle, connecting, accepted, lookup or buffer budget exhausted"
  },
  "options": {
    "keepalive": "boolean: send keepalive probes",
    "linger": "null or an integer in 0..=5: seconds close may linger",
    "nodelay": "boolean: disable Nagle's algorithm",
    "rcvbuf": "integer in 1..=4194304: receive buffer bytes",
    "sndbuf": "integer in 1..=4194304: send buffer bytes"
  },
  "paths": {
    "docs": "This documentation",
    "interfaces": "Interfaces: {name -> {addrs, mtu, up}}",
    "meta": "Path descriptors: {readable, writable, blocking, consuming, class, template, description}; actions add accepts (and returns)",
    "policy": "The effective policy, read-only, in the guest's own terms: {links: {name -> true}, allow: [host:port patterns], tcp: {port -> {published}}, udp: {port -> {published, replies}}, allow_unpublished}; a field a provider does not serve is a restriction it does not impose",
    "resolve": "Statically known names: {name -> {addrs}}",
    "resolve/{name}": "Resolve a name: {addrs}; absent when unknown or while a lookup is pending (reading starts one); never parks",
    "resolve/{name}/ready": "Park until a lookup of name is done (then resolve/{name} answers)",
    "tcp": "TCP: listen, connect, listeners, conns, ready",
    "tcp/connect": "Connect (non-blocking): write {to, options?}, returns tcp/conns/{id}",
    "tcp/conns": "Connections: {id -> Reference}",
    "tcp/conns/{id}": "Connection: {state, local?, remote, readable, room, options, interest, reason?}; write null to close",
    "tcp/conns/{id}/interest": "What tcp/ready lists the connection for: read, write, both or none (accepted: read; connecting: write until first used once open, then read)",
    "tcp/conns/{id}/options": "Connection options",
    "tcp/conns/{id}/options/{key}": "One option: nodelay, keepalive, rcvbuf, sndbuf, linger",
    "tcp/conns/{id}/ready/both": "Park until read or write is ready",
    "tcp/conns/{id}/ready/read": "Park until rx has bytes or EOF",
    "tcp/conns/{id}/ready/write": "Park until tx has room (fires when a connect completes)",
    "tcp/conns/{id}/rx/{max}": "Receive at most max bytes; empty is EOF, absent is nothing yet; never parks",
    "tcp/conns/{id}/shutdown": "Half-close transmit: write null",
    "tcp/conns/{id}/tx": "Transmit: the whole chunk or nothing (Overloaded beyond room)",
    "tcp/listen": "Listen: write {port, addr?, backlog?}, returns tcp/listeners/{id}",
    "tcp/listeners": "Listeners: {id -> Reference}",
    "tcp/listeners/{id}": "Listener: {state, local, published, pending}; write null to close",
    "tcp/listeners/{id}/accept": "Accept: a Reference to tcp/conns/{c}, or absent; never parks",
    "tcp/listeners/{id}/ready": "Park until accept would succeed",
    "tcp/ready": "Ready handles, never parking: {conns: {id -> {state, readable, room}}, listeners: {id -> {state, pending}}} — each connection whose interest is met, each listener with an accept pending",
    "tcp/ready/wait": "Park until tcp/ready lists something; answers it",
    "udp": "UDP: bind, sockets, ready",
    "udp/bind": "Bind: write {port, addr?}, returns udp/sockets/{id}",
    "udp/ready": "Ready sockets, never parking: {sockets: {id -> {pending}}} — each socket with a datagram to receive",
    "udp/ready/wait": "Park until udp/ready lists something; answers it",
    "udp/sockets": "Sockets: {id -> Reference}",
    "udp/sockets/{id}": "Socket: {local, pending}; write null to close",
    "udp/sockets/{id}/ready/read": "Park until recv has a datagram",
    "udp/sockets/{id}/ready/write": "Park until send has room",
    "udp/sockets/{id}/recv": "Receive one datagram: {from, bytes}, or absent; never parks",
    "udp/sockets/{id}/send": "Send one datagram: write {to, bytes}"
  },
  "states": {
    "closed": "both directions finished",
    "connecting": "connect issued, not yet complete",
    "failed": "connect failed; reason: refused, unreachable, timeout or denied",
    "half_closed": "this end shut down transmit",
    "listening": "a listener accepting",
    "lost": "a listener or socket that could not be re-bound after a seek handoff",
    "open": "established",
    "peer_closed": "EOF seen: the peer finished",
    "reset": "the receive side was torn down and data lost: a peer reset, a listener closed with the connection pending, or a seek handoff"
  },
  "title": "structfs.network"
};

/// `structfs_net::Limits::default()`.
export const LIMITS = {
  "accepted": 1024,
  "backlog": 128,
  "buffer_bytes": 268435456,
  "connecting": 64,
  "conns": 1024,
  "datagram_bytes": 1048576,
  "datagram_queue": 256,
  "draining": 64,
  "lingering": 16,
  "listeners": 64,
  "lookups": 64,
  "sockets": 64,
  "stream_capacity": 65536
};

/// `featherweight::network::block_limits()`: what `fw` bounds each
/// block's view by — the browser host's default for a granted view.
export const BLOCK_LIMITS = {
  "accepted": 512,
  "backlog": 32,
  "buffer_bytes": 67108864,
  "connecting": 32,
  "conns": 512,
  "datagram_bytes": 1048576,
  "datagram_queue": 256,
  "draining": 16,
  "lingering": 4,
  "listeners": 64,
  "lookups": 32,
  "sockets": 64,
  "stream_capacity": 65536
};
