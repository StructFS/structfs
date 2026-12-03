// The network profile end to end in this host: a block's granted view
// (policy, refusals, publication), the page edge, the worker channel and
// watches on network paths, and the cross-host transcripts of the
// networked probe (fixtures/net-probe.wat) — recorded natively under
// `fw`'s own grant and replayed here, recorded here byte-identically to
// the native recording, and replayed with no network at all.

import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";
import { setFlagsFromString } from "node:v8";
import { runInNewContext } from "node:vm";
import { Worker } from "node:worker_threads";

import { createBlockStore } from "../block-store.ts";
import { ByteRing, createRing } from "../byte-ring.ts";
import { CLAIM, claimOf, claimToRun, claimWord, createClaim, NetClient, SEQ_LIMIT } from "../net-client.ts";
import { BrowserNetwork, endpointName, instanceNetwork, NetServer, watchError, type NetRequest } from "../net-grant.ts";
import { RemoteNetwork } from "../net-remote.ts";
import { status, StoreError } from "../structfs-host.ts";
import { decodeValueJsonBytes, encodeValueJsonBytes } from "../value-json.ts";
import { WorkerHost, type WorkerHostOptions } from "../worker-host.ts";

const fixture = (name: string): Promise<Buffer> => readFile(new URL(`./fixtures/${name}`, import.meta.url));

const map = (o: Record<string, unknown>): unknown => o;

// The backstop tests collect garbage on demand.
setFlagsFromString("--expose-gc");
const gc = runInNewContext("gc") as () => void;

test("a block reads its policy as the native union merges it", () => {
  const network = new BrowserNetwork();
  const web = network.view("web", { publish: [{ guest: 80, host: "127.0.0.1:8080" }], expose: [80, 81] });
  // What `fw` serves a block with no links, rules or publications (the
  // native recording's answer): the same shape, with the ports.
  assert.deepEqual(web.read("policy"), {
    allow: [],
    allow_unpublished: true,
    links: {},
    tcp: { "80": { published: true }, "81": { published: false } },
    udp: {},
  });
  assert.equal(web.read("policy/tcp/80/published"), true);
  assert.throws(() => web.write("policy", {}), /read-only/);
  const bare = network.view("bare");
  assert.deepEqual(bare.read("policy"), {
    allow: [],
    allow_unpublished: true,
    links: {},
    tcp: {},
    udp: {},
  });
});

test("what the switch does not name is the policy's, which admits nothing", () => {
  const network = new BrowserNetwork();
  const web = network.view("web", { links: { database: "db" } });
  network.view("db");
  const refused = (f: () => unknown, message: string): void => {
    assert.throws(f, (error: unknown) => {
      assert.ok(error instanceof StoreError);
      assert.equal(error.code, status.PERMISSION_DENIED);
      assert.equal(error.message, message);
      return true;
    });
  };
  refused(() => web.write("tcp/connect", map({ to: "example.com:443" })), "policy refuses a connection to example.com:443");
  refused(() => web.write("tcp/connect", map({ to: { host: "10.0.0.1", port: 5 } })), "policy refuses a connection to 10.0.0.1:5");
  refused(() => web.read("resolve/elsewhere"), "policy refuses resolving 'elsewhere'");
  refused(() => web.read("resolve/elsewhere/ready"), "policy refuses resolving 'elsewhere'");
  // The store's own refusals come first.
  assert.throws(() => web.write("tcp/connect", map({ to: "example.com:0" })), /cannot connect to port 0/);
  // Peers, links, loopback and reserved names stay on the switch.
  assert.equal(web.write("tcp/connect", map({ to: "db:5" })), "tcp/conns/0");
  assert.equal(web.write("tcp/connect", map({ to: "database:5" })), "tcp/conns/1");
  assert.equal(web.write("tcp/connect", map({ to: "localhost:5" })), "tcp/conns/2");
  assert.deepEqual(web.read("resolve/database"), { addrs: ["db"] });
  assert.deepEqual(web.read("policy/links"), { database: true });
  web.write("udp/bind", map({ port: 0 }));
  refused(
    () => web.write("udp/sockets/0/send", map({ to: "example.com:53", bytes: "x" })),
    "policy refuses a connection to example.com:53",
  );
  assert.equal(web.write("udp/sockets/0/send", map({ to: "db:53", bytes: "x" })), "udp/sockets/0/send");
});

test("grants are checked as fw checks them", () => {
  const network = new BrowserNetwork();
  assert.throws(() => network.view("a", { allow: ["*:443"] } as never), /no outbound edge/);
  assert.throws(() => network.view("a", { nope: 1 } as never), /no field 'nope'/);
  assert.throws(() => network.view("a", { publish: [{ guest: 80, host: "127.0.0.1:0" }] }), /nonzero port/);
  assert.throws(
    () => network.view("a", { publish: [{ guest: 80, host: "127.0.0.1:1" }], expose: [81] }),
    /does not expose guest port 80/,
  );
  assert.throws(() => network.view("a", { publish: [{ guest: 80, host: "x:1" }] }), /not an IP address literal/);
  network.view("a", { publish: [{ guest: 80, host: "localhost:8080" }] });
  // Addresses compare as parsed: localhost is 127.0.0.1, a mapped IPv6
  // address is its IPv4, and a wildcard claims the port on every address.
  for (const host of ["127.0.0.1:8080", "[::ffff:127.0.0.1]:8080", "0.0.0.0:8080", "[::]:8080"]) {
    assert.throws(
      () => network.view("b", { publish: [{ guest: 80, host }] }),
      /are the same host port/,
      host,
    );
  }
  network.view("b", { publish: [{ guest: 80, host: "[::1]:8080" }, { guest: 81, host: "127.0.0.1:8081" }] });
  assert.throws(() => network.view("c", { limits: { nope: 1 } as never }), /network limits have no field 'nope'/);
  assert.throws(() => network.view("c", { limits: { listeners: -1 } }), /non-negative integer/);
  assert.throws(() => network.view("a"), /already has an endpoint/);
  network.drop("a");
  network.view("a");
  assert.throws(() => network.view("10.0.0.1"), /it is an address/);
});

test("an instance's endpoint name is its key's, one to one", () => {
  const keys = ["held/c", "held/c#2", "held/c-2", "held-c-2", "A/b", "a/b", "é/x", "ü/x", "a_2fb", "a/b_"];
  const names = keys.map(endpointName);
  assert.equal(new Set(names).size, keys.length, names.join(" "));
  // Each a name the switch takes, distinct even compared case-blind.
  const network = new BrowserNetwork();
  for (const name of names) network.view(name);
  // README's table, *Endpoint names*.
  for (const [key, name] of [
    ["held/c", "held_2fc"],
    ["held/c#2", "held_2fc_232"],
    ["held/c-2", "held_2fc_2d2"],
    ["Web/api", "_57eb_2fapi"],
  ]) {
    assert.equal(endpointName(key as string), name);
  }
});

test("a refused link or reserved name leaves the block's name free", () => {
  const network = new BrowserNetwork();
  assert.throws(() => network.view("web", { links: { web: "db" } }), /the endpoint's own name/);
  assert.throws(() => network.view("web", { links: { db: "10.0.0.1" } }), /it is an address/);
  assert.throws(() => network.view("web", { reserved: ["10.0.0.1"] }), /it is an address/);
  // Each refusal left nothing behind: the corrected grant is accepted.
  network.view("web", { links: { db: "store" } });
});

test("the page reaches a published listener; the block accepts, both stream", async () => {
  const network = new BrowserNetwork({ limits: { stream_capacity: 8 } });
  const web = network.view("web", { publish: [{ guest: 80, host: "127.0.0.1:8080" }] });
  assert.throws(() => network.connect(8080), /connection refused/);
  assert.equal(web.write("tcp/listen", map({ port: 80 })), "tcp/listeners/0");
  assert.equal(web.read("tcp/listeners/0/published"), true);
  assert.throws(() => network.connect(9090), /connection refused/);
  const accepted = web.wait("tcp/listeners/0/ready");
  const page = network.connect("localhost:8080");
  await accepted;
  assert.deepEqual(web.read("tcp/listeners/0/accept"), { path: "tcp/conns/0", type: { name: "connection" } });
  assert.equal(web.read("tcp/conns/0/local"), "web:80");
  assert.equal(web.read("tcp/conns/0/remote"), page.remote);
  assert.equal(page.local, "web:80");

  // Page → block: more than the stream holds crosses with backpressure.
  const writer = page.writable.getWriter();
  const sent = writer.write(new TextEncoder().encode("hello, block!"));
  let got = "";
  while (got.length < 13) {
    await web.wait("tcp/conns/0/ready/read");
    got += new TextDecoder().decode(web.read("tcp/conns/0/rx/100") as Uint8Array);
  }
  await sent;
  assert.equal(got, "hello, block!");
  await writer.close();
  await web.wait("tcp/conns/0/ready/read");
  assert.deepEqual(web.read("tcp/conns/0/rx/100"), new Uint8Array(0));

  // Block → page, then the block's close is the page's EOF.
  web.write("tcp/conns/0/tx", "bye");
  const reader = page.readable.getReader();
  assert.equal(new TextDecoder().decode((await reader.read()).value), "bye");
  web.write("tcp/conns/0", null);
  assert.equal((await reader.read()).done, true);

  // A stopped block's published port refuses again.
  network.drop("web");
  assert.throws(() => network.connect(8080), /connection refused/);
});

test("the channel frames answers; watches fire once, unless cancelled", async () => {
  const network = new BrowserNetwork();
  const view = network.view("web");
  const ring = new ByteRing(createRing(4096));
  const events: unknown[] = [];
  const server = new NetServer(view, ring, (event) => events.push(event));
  const answer = async (): Promise<unknown> => {
    while (ring.available() < 4) await new Promise((r) => setTimeout(r, 1));
    const head = ring.tryRead(4) as Uint8Array;
    const length = new DataView(head.buffer).getUint32(0, true);
    return decodeValueJsonBytes(ring.tryRead(length) as Uint8Array);
  };
  server.handle({ type: "net", seq: 1, op: "write", path: "tcp/listen", data: '["structfs-value",1,["map",[["port",["int","7"]]]]]' });
  assert.deepEqual(await answer(), { ok: "tcp/listeners/0", seq: 1 });
  server.handle({ type: "net", seq: 2, op: "read", path: "tcp/listeners/9" });
  assert.deepEqual(await answer(), { absent: true, seq: 2 });
  // A write beneath an unknown handle is a typed not-found.
  server.handle({ type: "net", seq: 3, op: "write", path: "tcp/conns/9/tx", data: '["structfs-value",1,["string","x"]]' });
  assert.deepEqual(await answer(), {
    error: { code: status.NOT_FOUND, detail: { kind: "not_found", path: "tcp/conns/9/tx" }, message: "" },
    seq: 3,
  });

  server.handle({ type: "watch", id: 0, path: "tcp/listeners/0/ready", at: "services/network/tcp/listeners/0/ready" });
  server.handle({ type: "watch", id: 1, path: "tcp/ready/wait", at: "services/network/tcp/ready/wait" });
  server.handle({ type: "unwatch", id: 1 });
  server.handle({ type: "watch", id: 2, path: "tcp/listeners/0/ready", at: "services/network/tcp/listeners/0/ready" });
  // A parked read answers when it would.
  server.handle({ type: "net", seq: 4, op: "read", path: "tcp/listeners/0/ready" });
  network.view("peer").write("tcp/connect", map({ to: "web:7" }));
  assert.equal((await answer() as { ok: Record<string, unknown> }).ok["pending"], 1);
  await new Promise((r) => setTimeout(r, 5));
  assert.deepEqual(events, [{ $watch: 0 }, { $watch: 2 }]);
  // A watch whose handle closes reports why, as the spec 07 error map.
  view.read("tcp/listeners/0/accept");
  server.handle({ type: "watch", id: 3, path: "tcp/listeners/0/ready", at: "services/network/tcp/listeners/0/ready" });
  view.write("tcp/listeners/0", null);
  await new Promise((r) => setTimeout(r, 5));
  assert.deepEqual(events[2], {
    $watch: 3,
    error: { message: "operation cancelled", retryable: false, type: "cancelled" },
  });
  assert.deepEqual(watchError(new StoreError(status.NOT_FOUND, ""), "services/network/x"), {
    message: "not found: services/network/x",
    retryable: false,
    type: "not_found",
  });
  server.close();
});

test("a watch on a network path is judged by its descriptor, and pinned", () => {
  const view = new BrowserNetwork().view("web");
  const armed: [number, string, string][] = [];
  const cancelled: number[] = [];
  const block = createBlockStore({
    record: true,
    network: {
      store: view,
      watch: (id, rest, at) => armed.push([id, rest, at]),
      unwatch: (id) => cancelled.push(id),
    },
  });
  const arm = (path: string): string =>
    block.store.write("iso/watches", { path: `services/network/${path}`, tag: path });
  assert.equal(arm("tcp/ready/wait"), "iso/watches/0");
  // Consuming, and (checked first, as natively) not blocking.
  assert.throws(() => arm("tcp/listeners/0/accept"), /not watchable: its meta does not declare it blocking/);
  assert.throws(() => arm("tcp/ready"), /not watchable: its meta does not declare it blocking/);
  assert.throws(() => arm("nope"), /not watchable: the target declares no meta/);
  assert.throws(
    () => block.store.write("iso/watches", { path: "services/other/x", tag: 1 }),
    /path is not wired into this namespace: services\/other\/x/,
  );
  assert.deepEqual(armed, [[0, "tcp/ready/wait", "services/network/tcp/ready/wait"]]);
  assert.deepEqual(block.store.read("iso/watches"), { "0": { path: "services/network/tcp/ready/wait", tag: "tcp/ready/wait" } });
  assert.deepEqual(block.store.read("iso/capabilities"), ["services/network"]);
  block.store.write("iso/watches/0", null);
  assert.deepEqual(cancelled, [0]);
  // The arm's pins went on the transcript just before it, as natively.
  const lines = (block.recording?.jsonl() ?? "").trim().split("\n").map((l) => JSON.parse(l) as Record<string, unknown>);
  assert.deepEqual(lines[0], {
    class: "input",
    op: "class",
    path: "services/network",
    template: "tcp/ready/wait",
    watch: true,
  });
  assert.equal(lines[1]?.["path"], "iso/watches");
  assert.deepEqual(lines[2], {
    class: "input",
    op: "class",
    path: "services/network",
    template: "tcp/listeners/{id}/accept",
  });
});

test("a view is bounded by fw's block_limits, overridden per grant", () => {
  const network = new BrowserNetwork();
  const web = network.view("web");
  // block_limits: backlog at most 32 (a listener's backlog is clamped).
  web.write("tcp/listen", map({ port: 80, backlog: 1000 }));
  for (let i = 0; i < 33; i += 1) {
    const peer = network.view(`peer${i}`);
    peer.write("tcp/connect", map({ to: "web:80" }));
  }
  assert.equal(web.read("tcp/listeners/0/pending"), 32);
  const tight = network.view("tight", { limits: { listeners: 1 } });
  tight.write("tcp/listen", map({ port: 1 }));
  assert.throws(() => tight.write("tcp/listen", map({ port: 2 })), /listener budget of 1 exhausted/);
});

test("every block name is the switch's: a peer not running is refused, whatever the order", () => {
  const network = new BrowserNetwork({ roster: ["db"] });
  const web = network.view("web");
  const state = (conn: string): unknown => [web.read(`${conn}/state`), web.read(`${conn}/reason`)];
  // db is on the roster, not started: refused (not forbidden).
  assert.deepEqual(state(web.write("tcp/connect", map({ to: "db:5432" }))), ["failed", "refused"]);
  assert.deepEqual(web.read("resolve/db"), { addrs: [] });
  // A block started later reserves its name on those before it, too.
  const cache = network.view("cache");
  cache.write("tcp/listen", map({ port: 6379 }));
  assert.equal(web.read(`${web.write("tcp/connect", map({ to: "cache:6379" }))}/state`), "open");
  network.drop("cache");
  assert.deepEqual(state(web.write("tcp/connect", map({ to: "cache:6379" }))), ["failed", "refused"]);
  // A name no block ever had is the policy's.
  assert.throws(() => web.write("tcp/connect", map({ to: "elsewhere:1" })), /policy refuses/);
});

test("a handle's wait parks on its handle alone", async () => {
  const network = new BrowserNetwork();
  const web = network.view("web");
  web.write("tcp/listen", map({ port: 80 }));
  const endpoint = (web.inner as unknown as { endpoint: { engine: { changes: { parked: number } } } }).endpoint;
  const parked = web.wait("tcp/listeners/0/ready");
  assert.equal(endpoint.engine.changes.parked, 0, "not on the view's ready set");
  const aggregate = web.wait("tcp/ready/wait");
  assert.equal(endpoint.engine.changes.parked, 1);
  network.view("peer").write("tcp/connect", map({ to: "web:80" }));
  await parked;
  await aggregate;
  assert.equal(endpoint.engine.changes.parked, 0);
});

test("unpublished listens pass through to the page with allow_unpublished, bounded by expose", async () => {
  const network = new BrowserNetwork();
  const web = network.view("web", { allow_unpublished: true, expose: [3000, 3001] });
  web.write("tcp/listen", map({ port: 3000 }));
  web.write("tcp/listen", map({ port: 4000 }));
  assert.equal(web.read("tcp/listeners/0/published"), true);
  assert.equal(web.read("tcp/listeners/1/published"), false, "not exposed");
  assert.equal(web.read("policy/allow_unpublished"), true);
  const page = network.connect("127.0.0.1:3000");
  assert.equal(page.local, "web:3000");
  page.close();
  assert.throws(() => network.connect(4000), /connection refused/);
  await network.whenListening(3000);
  // Not listening yet; listening once it listens.
  const later = network.whenListening(3001);
  web.write("tcp/listen", map({ port: 3001 }));
  await later;
});

test("the page waits for a published listener, even before its block exists; an abort refuses", async () => {
  const network = new BrowserNetwork();
  // Before any view publishes it: waits.
  const early = network.whenListening(8080);
  const abort = new AbortController();
  const aborted = network.whenListening(9999, abort.signal);
  abort.abort();
  await assert.rejects(aborted, /cancelled/);
  const web = network.view("web", { publish: [{ guest: 80, host: "127.0.0.1:8080" }] });
  const listening = network.whenListening(8080);
  web.write("tcp/listen", map({ port: 80 }));
  await listening;
  await early;
  assert.equal(network.switch.changes.parked, 0);
});

test("a grant's reserved names are its block's alone", () => {
  const network = new BrowserNetwork();
  const web = network.view("web", { reserved: ["secret"] });
  const other = network.view("other");
  assert.deepEqual(web.read("resolve/secret"), { addrs: [] });
  assert.throws(() => other.read("resolve/secret"), /policy refuses resolving 'secret'/);
  // Block names are every endpoint's.
  assert.deepEqual(other.read("resolve/web"), { addrs: ["web"] });
});

test("pass-through listens bind as an edge would: conflicts refused, addresses honoured", () => {
  const network = new BrowserNetwork();
  const a = network.view("a", { allow_unpublished: true });
  const b = network.view("b", { allow_unpublished: true, publish: [{ guest: 80, host: "127.0.0.1:9000" }] });
  // a binds every address on 3000; b's pass-through of 3000 overlaps.
  a.write("tcp/listen", map({ port: 3000 }));
  assert.throws(() => b.write("tcp/listen", map({ port: 3000 })), /Address already in use/);
  assert.deepEqual(b.read("tcp/listeners"), {}, "the switch listener was closed again");
  // A loopback-only bind is not reached at another address of the host.
  b.write("tcp/listen", map({ port: 3001, addr: "127.0.0.1" }));
  network.connect("127.0.0.1:3001").close();
  assert.throws(() => network.connect("[::1]:3001"), /connection refused/);
  assert.throws(() => b.write("tcp/listen", map({ port: 3002, addr: "b" })), /'b' is not a local address literal/);
  // A port-0 listen passes through at the port the switch chose (the
  // validated, bound port — never the raw request's).
  const chosen = a.write("tcp/listen", map({ port: 0 }));
  const local = String(a.read(`${chosen}/local`));
  assert.equal(a.read(`${chosen}/published`), true);
  network.connect(`127.0.0.1:${local.slice(local.lastIndexOf(":") + 1)}`).reset();
  // A publication's host address against another block's pass-through.
  a.write("tcp/listen", map({ port: 9000 }));
  assert.throws(() => b.write("tcp/listen", map({ port: 80 })), /Address already in use/);
});

test("a later instance (#n) publishes nothing: its listens are its own, the host ports the first instance's", () => {
  const network = new BrowserNetwork();
  const asked: string[] = [];
  const granted = instanceNetwork(network, (key) => {
    asked.push(key);
    return { publish: [{ guest: 80, host: "127.0.0.1:8080" }], allow_unpublished: true };
  });
  const original = granted.view("held/c");
  const fork = granted.view("held/c#2");
  // The fork is granted its block's grant, asked by the key without the count.
  assert.deepEqual(asked, ["held/c", "held/c"]);
  original.write("tcp/listen", map({ port: 80 }));
  assert.equal(original.read("tcp/listeners/0/published"), true);
  // The fork listens, unpublished: the page still reaches the original.
  fork.write("tcp/listen", map({ port: 80 }));
  assert.equal(fork.read("tcp/listeners/0/state"), "listening");
  assert.equal(fork.read("tcp/listeners/0/published"), false);
  // Nor does it pass through (allow_unpublished is the first instance's).
  fork.write("tcp/listen", map({ port: 3000 }));
  assert.equal(fork.read("tcp/listeners/1/published"), false);
  assert.throws(() => network.connect(3000));
  const page = network.connect(8080);
  assert.equal(page.local, "held_2fc:80");
  page.reset();
  // It serves inside the network: a peer reaches it by name.
  const peer = granted.view("peer");
  peer.write("tcp/connect", map({ to: "held_2fc_232:80" }));
  assert.notEqual(fork.read("tcp/listeners/0/accept"), undefined);
  // The original gone, the fork still publishes nothing, whenever it listens.
  granted.drop?.("held/c");
  assert.throws(() => network.connect(8080));
  fork.write("tcp/listeners/0", null);
  fork.write("tcp/listen", map({ port: 80 }));
  assert.equal(fork.read("tcp/listeners/2/published"), false);
  assert.throws(() => network.connect(8080));
});

test("a later instance's links reach its own instance's Blocks, never the first instance's", () => {
  const network = new BrowserNetwork();
  const asked: string[] = [];
  const granted = instanceNetwork(network, (key, { count }) => {
    asked.push(`${key} ${count}`);
    // web links `db` to its assembly's db, and `ext` to a Block of another.
    return key.endsWith("/web") ? { links: { db: endpointName("held/db"), ext: endpointName("other/svc") } } : {};
  });
  const db = granted.view("held/db");
  granted.view("held/web");
  const svc = granted.view("other/svc");
  const db2 = granted.view("held/db#2");
  const web2 = granted.view("held/web#2");
  // The callback is told the key without its count, and the count.
  assert.deepEqual(asked, ["held/db 1", "held/web 1", "other/svc 1", "held/db 2", "held/web 2"]);
  db.write("tcp/listen", map({ port: 5432 }));
  db2.write("tcp/listen", map({ port: 5432 }));
  svc.write("tcp/listen", map({ port: 7000 }));
  web2.write("tcp/connect", map({ to: "db:5432" }));
  assert.equal(db.read("tcp/listeners/0/accept"), undefined, "the fork reached the original's db");
  assert.notEqual(db2.read("tcp/listeners/0/accept"), undefined, "the fork did not reach its own db");
  // A link outside its assembly is kept as granted.
  web2.write("tcp/connect", map({ to: "ext:7000" }));
  assert.notEqual(svc.read("tcp/listeners/0/accept"), undefined);
});

test("a later instance's links are rewritten whatever the peer's case, and pair by count", () => {
  /// Which of `dbKeys` a `fork` of web reaches through its `db` link, spelled `peer`.
  const reached = (peer: string, fork: string, dbKeys: string[], links?: Record<string, string>): string[] => {
    const network = new BrowserNetwork();
    const granted = instanceNetwork(network, (key) => (key.endsWith("/web") ? { links: links ?? { db: peer } } : {}));
    const dbs = dbKeys.map((key) => [key, granted.view(key)] as const);
    for (const [, view] of dbs) view.write("tcp/listen", map({ port: 5432 }));
    const web = granted.view(fork);
    try {
      web.write("tcp/connect", map({ to: "db:5432" }));
    } catch {
      // Nothing listening there: refused.
    }
    return dbs.filter(([, view]) => view.read("tcp/listeners/0/accept") !== undefined).map(([key]) => key);
  };
  // The switch compares names case-blind: every spelling is the fork's own.
  for (const peer of ["held_2fdb", "HELD_2FDB", "held_2Fdb", "Held_2fDB"]) {
    assert.deepEqual(reached(peer, "held/web#2", ["held/db", "held/db#2"]), ["held/db#2"], peer);
  }
  // Paired by count: web#3 reaches db#3, here none (failing closed).
  assert.deepEqual(reached("held_2fdb", "held/web#3", ["held/db", "held/db#2"]), []);
  // A peer named with a count of its own is kept as named.
  assert.deepEqual(reached("", "held/web#3", ["held/db", "held/db#2"], { db: endpointName("held/db#2") }), ["held/db#2"]);
});

test("page streams: cancel shuts receive only; close ends a pending read cleanly", async () => {
  const network = new BrowserNetwork();
  const web = network.view("web", { publish: [{ guest: 80, host: "127.0.0.1:8080" }] });
  web.write("tcp/listen", map({ port: 80 }));
  const page = network.connect(8080);
  web.read("tcp/listeners/0/accept");
  const reader = page.readable.getReader();
  await reader.cancel();
  // The block can no longer send; the page can still send.
  assert.throws(() => web.write("tcp/conns/0/tx", "x"), /the peer closed the connection/);
  const writer = page.writable.getWriter();
  await writer.write(new TextEncoder().encode("hi"));
  assert.deepEqual(web.read("tcp/conns/0/rx/10"), new TextEncoder().encode("hi"));
  // A second connection: a read pending when the page closes ends done.
  const second = network.connect(8080);
  const pending = second.readable.getReader().read();
  second.close();
  assert.deepEqual(await pending, { done: true, value: undefined });
});

test("the channel never leaves a guest waiting on a broken server", async () => {
  // A server that fails while framing an answer still answers.
  const network = new BrowserNetwork();
  const view = network.view("web");
  const ring = new ByteRing(createRing(4096));
  const server = new NetServer(
    { ...view, now: () => ({ value: Symbol("unencodable") }), read: () => undefined, wait: async () => undefined, write: () => "", release: () => {} },
    ring,
    () => {},
  );
  server.handle({ type: "net", seq: 1, op: "read", path: "x" });
  while (ring.available() < 4) await new Promise((r) => setTimeout(r, 1));
  const head = ring.tryRead(4) as Uint8Array;
  const answer = decodeValueJsonBytes(ring.tryRead(new DataView(head.buffer).getUint32(0, true)) as Uint8Array);
  assert.equal((answer as { error: { detail: { kind: string } } }).error.detail.kind, "codec");
  // A closed channel, or one that never answers, reads unavailable.
  server.close();
  const closed = new NetClient(ring, () => {}, createClaim());
  assert.throws(() => closed.read("x"), /store temporarily unavailable/);
  assert.throws(() => closed.read("x"), /store temporarily unavailable/, "and stays so");
  // Stale frames (of an operation answered late) are never read as an
  // answer.
  const staleRing = new ByteRing(createRing(1024));
  const stale = new NetClient(staleRing, () => {}, createClaim(), 1000);
  staleRing.writeAll(framed({ ok: "late", seq: 0 }));
  staleRing.writeAll(framed({ ok: "fresh", seq: 1 }));
  assert.equal(stale.read("y"), "fresh");
});

const framed = (answer: Record<string, unknown>): Uint8Array => {
  const body = encodeValueJsonBytes(answer);
  const out = new Uint8Array(4 + body.length);
  new DataView(out.buffer).setUint32(0, body.length, true);
  out.set(body, 4);
  return out;
};

test("a timed-out operation the server had not started never runs", async () => {
  const network = new BrowserNetwork();
  const view = network.view("web");
  const ring = createRing(4096);
  const claim = createClaim();
  const requests: NetRequest[] = [];
  const client = new NetClient(new ByteRing(ring), (r) => requests.push(r), claim, 20);
  // The server is busy: the client gives up first and answers overloaded.
  assert.throws(() => client.write("tcp/listen", { port: 7 }), /store temporarily unavailable/);
  assert.deepEqual(claimOf(new Int32Array(claim)[0] ?? 0), { seq: 1, state: CLAIM.ABANDONED });
  // When the request reaches the server, it is skipped: no listener, no answer.
  const server = new NetServer(view, new ByteRing(ring), () => {}, claim);
  server.handle(requests[0] as NetRequest);
  await new Promise((r) => setTimeout(r, 10));
  assert.deepEqual(view.read("tcp/listeners"), {});
  assert.equal(new ByteRing(ring).available(), 0);
});

test("a timed-out operation the server had started is waited for, and answered once", async (t) => {
  const ring = createRing(4096);
  const claim = createClaim();
  // The server claims operation 1 as it is posted, and answers from
  // another thread (as a real server would while the client parks) no
  // sooner than 100 ms after it: past the client's 20 ms bound however
  // the threads are scheduled.
  const module = new URL("../byte-ring.ts", import.meta.url).href;
  const body = encodeValueJsonBytes({ ok: "done", seq: 1 });
  const worker = new Worker(
    `import { ByteRing } from ${JSON.stringify(module)};
     import { parentPort, workerData } from "node:worker_threads";
     const { ring, body } = workerData;
     parentPort.once("message", () => setTimeout(() => {
       const out = new Uint8Array(4 + body.length);
       new DataView(out.buffer).setUint32(0, body.length, true);
       out.set(body, 4);
       new ByteRing(ring).writeAll(out);
     }, 100));
     parentPort.postMessage("ready");`,
    { eval: true, workerData: { ring, body } },
  );
  t.after(async () => {
    await worker.terminate();
  });
  await new Promise((resolve) => worker.once("message", resolve));
  const word = new Int32Array(claim);
  const client = new NetClient(
    new ByteRing(ring),
    (request) => {
      if (request.type !== "net") return;
      assert.equal(Atomics.compareExchange(word, 0, claimWord(1, CLAIM.PENDING), claimWord(1, CLAIM.RUNNING)), claimWord(1, CLAIM.PENDING));
      worker.postMessage("answer");
    },
    claim,
    20,
  );
  assert.equal(client.write("tcp/listen", { port: 7 }), "done");
  assert.deepEqual(
    claimOf(word[0] ?? 0),
    { seq: 1, state: CLAIM.RUNNING },
    "the client did not abandon a running operation",
  );
});

test("sequence numbers wrap at 2^30, every operation still claimed and answered", async (t) => {
  // A real server on another thread (the client parks while it answers).
  const ring = createRing(4096);
  const claim = createClaim();
  const module = (name: string): string => JSON.stringify(new URL(`../${name}`, import.meta.url).href);
  const worker = new Worker(
    `import { ByteRing } from ${module("byte-ring.ts")};
     import { BrowserNetwork, NetServer } from ${module("net-grant.ts")};
     import { parentPort, workerData } from "node:worker_threads";
     const { ring, claim } = workerData;
     const server = new NetServer(new BrowserNetwork().view("web"), new ByteRing(ring), () => {}, claim);
     parentPort.on("message", (request) => server.handle(request));
     parentPort.postMessage("ready");`,
    { eval: true, workerData: { ring, claim } },
  );
  t.after(async () => {
    await worker.terminate();
  });
  await new Promise((resolve) => worker.once("message", resolve));
  const seqs: number[] = [];
  const client = new NetClient(
    new ByteRing(ring),
    (request) => {
      if (request.type === "net") seqs.push(request.seq);
      worker.postMessage(request);
    },
    claim,
    5000,
    SEQ_LIMIT - 2,
  );
  for (let i = 0; i < 4; i += 1) assert.deepEqual(client.read("tcp/listeners"), {});
  assert.deepEqual(seqs, [SEQ_LIMIT - 1, 0, 1, 2]);
  assert.deepEqual(claimOf(new Int32Array(claim)[0] ?? 0), { seq: 2, state: CLAIM.RUNNING });
  // The top sequence number packs into the word's sign bit, and back.
  assert.deepEqual(claimOf(claimWord(SEQ_LIMIT - 1, CLAIM.ABANDONED)), { seq: SEQ_LIMIT - 1, state: CLAIM.ABANDONED });
});

test("a stale server's claim never lands on the next operation", () => {
  const claim = createClaim();
  const word = new Int32Array(claim);
  const stale: boolean[] = [];
  const client = new NetClient(
    new ByteRing(createRing(1024)),
    (request) => {
      // A server only now reaching operation 1, after operation 2 was
      // posted: its claim fails, and leaves operation 2 pending.
      if (request.type === "net" && request.seq === 2) {
        stale.push(claimToRun(claim, 1));
        assert.equal(word[0], claimWord(2, CLAIM.PENDING));
      }
    },
    claim,
    10,
  );
  // Operation 1 times out unstarted: abandoned.
  assert.throws(() => client.read("x"), /store temporarily unavailable/);
  assert.equal(word[0], claimWord(1, CLAIM.ABANDONED));
  assert.throws(() => client.read("x"), /store temporarily unavailable/);
  assert.deepEqual(stale, [false]);
  assert.equal(word[0], claimWord(2, CLAIM.ABANDONED), "operation 2 was never claimed");
  assert.equal(claimToRun(claim, 2), false, "nor can it be, once abandoned");
});

test("a server failing after its claim reports the outcome unknown: cancelled", async () => {
  const ring = new ByteRing(createRing(4096));
  const claim = createClaim();
  Atomics.store(new Int32Array(claim), 0, claimWord(1, CLAIM.PENDING));
  // Sending the answer fails: the operation ran, its answer is lost.
  ring.waitRoom = () => Promise.reject(new Error("lost"));
  const server = new NetServer(new BrowserNetwork().view("web"), ring, () => {}, claim);
  server.handle({ type: "net", seq: 1, op: "write", path: "tcp/listen", data: '["structfs-value",1,["map",[["port",["int","7"]]]]]' });
  while (ring.available() < 4) await new Promise((r) => setTimeout(r, 1));
  const head = ring.tryRead(4) as Uint8Array;
  const answer = decodeValueJsonBytes(ring.tryRead(new DataView(head.buffer).getUint32(0, true)) as Uint8Array) as {
    error: { code: number; message: string };
    seq: number;
  };
  assert.equal(answer.seq, 1);
  assert.equal(answer.error.code, status.CANCELLED);
  assert.equal(answer.error.message, "operation cancelled");
});

const probe = await fixture("net-probe.wasm");

const start = (t: { after: (f: () => Promise<void>) => void }, options: Partial<WorkerHostOptions>): Promise<WorkerHost> =>
  WorkerHost.start({
    createWorker: () => {
      const worker = new Worker(new URL("../worker.ts", import.meta.url));
      t.after(async () => {
        await worker.terminate();
      });
      return worker;
    },
    wasm: probe,
    block: "probe",
    ...options,
  });

/// The probe exits on its own once done (no shutdown is sent: the
/// mailbox must deliver the watch); its exit code names the first
/// operation that answered otherwise.
const finish = async (host: WorkerHost): Promise<number> => host.finished();

test("the networked probe runs in a worker, parked on a network watch", async (t) => {
  const network = new BrowserNetwork();
  const host = await start(t, { network: { network } });
  assert.equal(await finish(host), 0);
  // Its view was released with it: the name is free again.
  network.view("probe");
});

test("recorded here, the probe's transcript is the native recording, byte for byte", async (t) => {
  const host = await start(t, {
    network: { network: new BrowserNetwork() },
    record: true,
    transcriptFormat: "value-json",
  });
  assert.equal(await finish(host), 0);
  assert.equal(host.transcript(), (await fixture("net-rust-recorded.jsonl")).toString("utf8"));
});

test("recorded here in the spec 12 form, it is the committed browser recording", async (t) => {
  const host = await start(t, { network: { network: new BrowserNetwork() }, record: true });
  assert.equal(await finish(host), 0);
  assert.equal(host.transcript(), (await fixture("net-js-recorded.jsonl")).toString("utf8"));
});

for (const name of ["net-rust-recorded.jsonl", "net-js-recorded.jsonl"]) {
  test(`${name} replays with no network mounted`, async (t) => {
    // Granted a network, a whole-run replay still creates no view.
    const network = new BrowserNetwork();
    const host = await start(t, { replay: (await fixture(name)).toString("utf8"), network: { network } });
    assert.deepEqual(network.switch.endpoints(), []);
    assert.equal(await finish(host), 0);
    assert.equal(host.transcriptRemaining(), 0);
  });

  // A seek past `tcp/listen` hands off to a resumable view: the listener
  // is re-bound at its port under its id, and the probe runs on live.
  test(`${name}: a seek past tcp/listen re-binds the listener and runs on`, async (t) => {
    const network = new BrowserNetwork();
    const host = await start(t, { replay: (await fixture(name)).toString("utf8"), seek: 1, network: { network } });
    assert.equal(await finish(host), 0);
  });

  // Past the connect and the watch: the connection reads reset, the
  // prefix's watch is re-armed and fires (the reset is ready at once),
  // and the probe's accept finds nothing — its 6th operation, absent.
  test(`${name}: a seek past a connect resets it and re-arms the watch`, async (t) => {
    const network = new BrowserNetwork();
    const host = await start(t, { replay: (await fixture(name)).toString("utf8"), seek: 3, network: { network } });
    assert.equal(await finish(host), 6);
  });
}

test("the network can live in a worker of its own", async (t) => {
  const worker = new Worker(new URL("../net-worker.ts", import.meta.url), { workerData: "structfs-network" });
  t.after(async () => {
    await worker.terminate();
  });
  const remote = new RemoteNetwork(worker, { roster: ["probe", "srv"] });
  const host = await start(t, { network: { network: remote } });
  assert.equal(await finish(host), 0);

  // A block driven by hand through the remote: listen on a published
  // port, and the page's connection — its streams transferred from the
  // network worker — is accepted.
  const { ask, detach } = await driven(remote, "srv", 80);
  // Waits for the block (before it listens), then connects.
  const listening = remote.whenListening(8080);
  assert.deepEqual(
    await ask({ op: "write", path: "tcp/listen", data: '["structfs-value",1,["map",[["port",["int","80"]]]]]' }),
    { ok: "tcp/listeners/0" },
  );
  await listening;
  const page = await remote.connect(8080);
  assert.equal(page.local, "srv:80");
  // Locked streams, as every real consumer holds them. Writes resolve once
  // the block's receive buffer took them; close() right after them, with
  // the streams still locked, delivers every one, then EOF.
  const writer = page.writable.getWriter();
  page.readable.getReader();
  await writer.write(new TextEncoder().encode("over the "));
  await writer.write(new TextEncoder().encode("worker"));
  await page.close();
  assert.deepEqual(await ask({ op: "read", path: "tcp/listeners/0/accept" }), {
    ok: { path: "tcp/conns/0", type: { name: "connection" } },
  });
  assert.deepEqual(await ask({ op: "read", path: "tcp/conns/0/rx/100" }), {
    ok: new TextEncoder().encode("over the worker"),
  });
  assert.deepEqual(await ask({ op: "read", path: "tcp/conns/0/rx/100" }), { ok: new Uint8Array(0) });
  await assert.rejects(writer.write(new Uint8Array([1])), /closed/);
  await assert.rejects(remote.connect(9090), /connection refused/);
  detach();
});

/// Drive a block of `remote` by hand: attach it (publishing `guest` at
/// 127.0.0.1:{8000 + guest}) and ask its view directly over the port.
async function driven(
  remote: RemoteNetwork,
  block: string,
  guest: number,
): Promise<{ ask: (request: Record<string, unknown>) => Promise<unknown>; detach: () => void; ring: SharedArrayBuffer }> {
  const ring = createRing(1 << 16);
  const claim = createClaim();
  const { port, detach } = await remote.attach(
    block,
    { publish: [{ guest, host: `127.0.0.1:${8000 + guest}` }] },
    ring,
    () => {},
    claim,
  );
  const reader = new ByteRing(ring);
  const word = new Int32Array(claim);
  let seq = 0;
  const ask = async (request: Record<string, unknown>): Promise<unknown> => {
    seq += 1;
    Atomics.store(word, 0, claimWord(seq, CLAIM.PENDING));
    port.postMessage({ type: "net", seq, ...request });
    for (;;) {
      if (reader.available() >= 4) {
        const head = reader.tryRead(4) as Uint8Array;
        const length = new DataView(head.buffer).getUint32(0, true);
        while (reader.available() < length) await new Promise((r) => setTimeout(r, 1));
        const answer = decodeValueJsonBytes(reader.tryRead(length) as Uint8Array) as Record<string, unknown>;
        delete answer["seq"];
        if (answer["parked"] !== true) return answer;
      }
      await new Promise((r) => setTimeout(r, 1));
    }
  };
  return { ask, detach, ring };
}

test("a remote connection carries bytes both ways; reset is immediate", async (t) => {
  const worker = new Worker(new URL("../net-worker.ts", import.meta.url), { workerData: "structfs-network" });
  t.after(async () => {
    await worker.terminate();
  });
  const remote = new RemoteNetwork(worker);
  const { ask, detach } = await driven(remote, "srv", 81);
  await ask({ op: "write", path: "tcp/listen", data: '["structfs-value",1,["map",[["port",["int","81"]]]]]' });
  const page = await remote.connect(8081);
  await page.writable.getWriter().write(new TextEncoder().encode("ported"));
  await ask({ op: "read", path: "tcp/listeners/0/accept" });
  await ask({ op: "read", path: "tcp/conns/0/ready/read" });
  assert.deepEqual(await ask({ op: "read", path: "tcp/conns/0/rx/100" }), { ok: new TextEncoder().encode("ported") });
  await ask({ op: "write", path: "tcp/conns/0/tx", data: '["structfs-value",1,["string","back"]]' });
  const read = await page.readable.getReader().read();
  assert.equal(new TextDecoder().decode(read.value), "back");
  page.reset();
  await ask({ op: "read", path: "tcp/conns/0/ready/read" });
  assert.equal((await ask({ op: "read", path: "tcp/conns/0/state" }) as { ok: string }).ok, "reset");
  detach();
});

/// Collect garbage until `done()` holds (finalizers run after a turn).
async function collectUntil(done: () => Promise<boolean> | boolean): Promise<boolean> {
  for (let i = 0; i < 100; i += 1) {
    if (await done()) return true;
    gc();
    await new Promise((r) => setTimeout(r, 10));
  }
  return false;
}

/// A few collections, each followed by a turn (finalizers run after one).
async function churn(): Promise<void> {
  for (let i = 0; i < 5; i += 1) {
    gc();
    await new Promise((r) => setTimeout(r, 10));
  }
}

/// A fire-and-forget consumer: nothing roots it but its pending read.
function consume(readable: ReadableStream<Uint8Array>, into: { text: string; done: boolean }): void {
  void (async () => {
    for await (const chunk of readable) into.text += new TextDecoder().decode(chunk);
    into.done = true;
  })();
}

test("pending I/O keeps a connection alive: a fire-and-forget reader gets every byte and EOF", async (t) => {
  // Here.
  const network = new BrowserNetwork();
  const web = network.view("web", { publish: [{ guest: 80, host: "127.0.0.1:8080" }] });
  web.write("tcp/listen", map({ port: 80 }));
  const accepted = web.wait("tcp/listeners/0/ready");
  const here = { text: "", done: false };
  consume(network.connect(8080).readable, here);
  await accepted;
  web.read("tcp/listeners/0/accept");
  await churn();
  assert.notEqual(web.read("tcp/conns/0/state"), "reset", "a reading connection is not collected");
  web.write("tcp/conns/0/tx", "one,");
  await churn();
  web.write("tcp/conns/0/tx", "two");
  await churn();
  web.write("tcp/conns/0", null);
  await churn();
  assert.deepEqual(here, { text: "one,two", done: true });

  // Across a worker.
  const worker = new Worker(new URL("../net-worker.ts", import.meta.url), { workerData: "structfs-network" });
  t.after(async () => {
    await worker.terminate();
  });
  const remote = new RemoteNetwork(worker);
  const { ask, detach } = await driven(remote, "srv", 85);
  await ask({ op: "write", path: "tcp/listen", data: '["structfs-value",1,["map",[["port",["int","85"]]]]]' });
  const there = { text: "", done: false };
  consume((await remote.connect(8085)).readable, there);
  await ask({ op: "read", path: "tcp/listeners/0/accept" });
  await churn();
  assert.notEqual(((await ask({ op: "read", path: "tcp/conns/0/state" })) as { ok: string }).ok, "reset");
  await ask({ op: "write", path: "tcp/conns/0/tx", data: '["structfs-value",1,["string","one,"]]' });
  await churn();
  await ask({ op: "write", path: "tcp/conns/0/tx", data: '["structfs-value",1,["string","two"]]' });
  await churn();
  await ask({ op: "write", path: "tcp/conns/0", data: '["structfs-value",1,["null"]]' });
  await churn();
  assert.deepEqual(there, { text: "one,two", done: true });
  detach();
});

test("an idle connection abandoned unended is reset once collected, here and across a worker", async (t) => {
  // Here: never read or written, so nothing is pending on it.
  const network = new BrowserNetwork();
  const web = network.view("web", { publish: [{ guest: 80, host: "127.0.0.1:8080" }] });
  web.write("tcp/listen", map({ port: 80 }));
  const accepted = web.wait("tcp/listeners/0/ready");
  (() => {
    network.connect(8080);
  })();
  await accepted;
  web.read("tcp/listeners/0/accept");
  assert.ok(await collectUntil(() => web.read("tcp/conns/0/state") === "reset"), "the local backstop fired");

  // Across a worker: the open port keeps only the link, never the token.
  const worker = new Worker(new URL("../net-worker.ts", import.meta.url), { workerData: "structfs-network" });
  t.after(async () => {
    await worker.terminate();
  });
  const remote = new RemoteNetwork(worker);
  const { ask, detach } = await driven(remote, "srv", 83);
  await ask({ op: "write", path: "tcp/listen", data: '["structfs-value",1,["map",[["port",["int","83"]]]]]' });
  await (async () => {
    await remote.connect(8083);
  })();
  await ask({ op: "read", path: "tcp/listeners/0/accept" });
  const state = async (): Promise<boolean> =>
    ((await ask({ op: "read", path: "tcp/conns/0/state" })) as { ok: string }).ok === "reset";
  assert.ok(await collectUntil(state), "the remote backstop fired");
  detach();
});

test("a remote close waits for the block to take its bytes, bounded by a deadline or a signal", async (t) => {
  const worker = new Worker(new URL("../net-worker.ts", import.meta.url), { workerData: "structfs-network" });
  t.after(async () => {
    await worker.terminate();
  });
  const remote = new RemoteNetwork(worker, { limits: { stream_capacity: 8 } });
  const { ask, detach } = await driven(remote, "srv", 84);
  await ask({ op: "write", path: "tcp/listen", data: '["structfs-value",1,["map",[["port",["int","84"]]]]]' });
  // Nothing queued: a close completes.
  const quiet = await remote.connect(8084);
  assert.equal(await quiet.close({ deadlineMs: 5000 }), "closed");
  // More than the block's buffer, and the block never reads: the close
  // cannot finish, and the deadline resets instead.
  const stuck = await remote.connect(8084);
  const writing = stuck.writable.getWriter().write(new Uint8Array(64)).catch(() => "failed");
  assert.equal(await stuck.close({ deadlineMs: 50 }), "reset");
  assert.equal(await writing, "failed");
  assert.equal(await stuck.close(), "reset", "and stays so");
  // An aborted signal resets at once.
  const aborted = await remote.connect(8084);
  assert.equal(await aborted.close({ signal: AbortSignal.abort() }), "reset");
  await ask({ op: "read", path: "tcp/listeners/0/accept" });
  await ask({ op: "read", path: "tcp/listeners/0/accept" });
  await ask({ op: "read", path: "tcp/listeners/0/accept" });
  assert.equal(((await ask({ op: "read", path: "tcp/conns/1/state" })) as { ok: string }).ok, "reset");
  detach();
});

test("a dead network worker refuses what waits on it and closes the rings", async () => {
  const worker = new Worker(new URL("../net-worker.ts", import.meta.url), { workerData: "structfs-network" });
  const remote = new RemoteNetwork(worker);
  const { ask, ring } = await driven(remote, "srv", 82);
  await ask({ op: "write", path: "tcp/listen", data: '["structfs-value",1,["map",[["port",["int","82"]]]]]' });
  const page = await remote.connect(8082);
  const reading = page.readable.getReader().read();
  const waiting = remote.whenListening(9082);
  await worker.terminate();
  await assert.rejects(waiting, /the network worker is gone/);
  await assert.rejects(reading, /the network worker is gone/, "a live connection's streams error");
  await assert.rejects(page.writable.getWriter().write(new Uint8Array([1])), /the network worker is gone/);
  assert.equal(new ByteRing(ring).closed(), true, "a parked guest reads unavailable");
  await assert.rejects(remote.connect(8082), /the network worker is gone/);
});

test("effect payloads are kept on request, for inspection only", async (t) => {
  const host = await start(t, {
    network: { network: new BrowserNetwork() },
    record: true,
    recordEffects: true,
  });
  assert.equal(await finish(host), 0);
  const lines = (host.transcript() ?? "").trim().split("\n").map((line) => JSON.parse(line) as Record<string, unknown>);
  const payload = (path: string): unknown => lines.find((l) => l["path"] === path)?.["payload"];
  assert.deepEqual(payload("services/network/tcp/conns/0/tx"), { parsed: "ping" });
  assert.deepEqual(payload("services/network/tcp/listen"), { parsed: { port: 7 } });
  // An input write (a close) and a read keep none.
  assert.equal(payload("services/network/tcp/conns/1"), undefined);
  assert.equal(payload("services/network/tcp/ready"), undefined);
  const replay = await start(t, { replay: host.transcript() ?? "" });
  assert.equal(await finish(replay), 0);
});
