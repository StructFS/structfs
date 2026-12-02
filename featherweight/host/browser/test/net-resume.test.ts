// `ResumeView`'s checkpoint half (spec 16, `providers`): its export and
// import, as structfs-net's `Resume` tests hold the native one
// (packages/net/src/resume.rs).

import assert from "node:assert/strict";
import { test } from "node:test";

import { ResumeView } from "../net-resume.ts";
import { MemoryNetwork } from "../net-store.ts";
import { canonicalText, status, StoreError, type StoreValue } from "../structfs-host.ts";

const fresh = (): ResumeView => new ResumeView(new MemoryNetwork());

const at = (value: StoreValue, path: string): StoreValue | undefined => {
  let node: unknown = value;
  for (const key of path.split("/")) node = (node as Record<string, unknown> | undefined)?.[key];
  return node as StoreValue | undefined;
};

const refusedWith = (code: number) => (error: unknown) => error instanceof StoreError && error.code === code;

test("an export imports and reconciles elsewhere", () => {
  const live = fresh();
  live.write("tcp/listen", { port: 0 });
  const local = live.read("tcp/listeners/0/local") as string;
  live.write("tcp/connect", { to: local });
  live.write("udp/bind", { port: 53 });
  const state = live.export();
  assert.notEqual(at(state, "listeners/0/request"), undefined);
  assert.notEqual(at(state, "conns/0/node"), undefined);
  const fork = fresh();
  fork.import(state);
  // Held, not yet reconciled: nothing reads.
  assert.equal(fork.read("tcp/listeners/0"), undefined);
  fork.resume();
  assert.equal(fork.read("tcp/listeners/0/local"), local);
  assert.equal(fork.read("tcp/conns/0/state"), "reset");
  assert.equal(fork.read("udp/sockets/0/local"), "0.0.0.0:53");
  assert.equal(fork.write("tcp/connect", { to: "127.0.0.1:9" }), "tcp/conns/1");
  assert.notEqual(at(fork.export(), "listeners/0/request"), undefined);
  assert.throws(() => fork.import(null), refusedWith(status.INVALID_ARGUMENT));
});

test("a released id is not reused after an import", () => {
  const live = fresh();
  live.write("tcp/listen", { port: 0 });
  const local = live.read("tcp/listeners/0/local") as string;
  for (let i = 0; i < 3; i += 1) live.write("tcp/connect", { to: local });
  live.write("tcp/conns/2", null);
  const state = live.export();
  assert.equal(at(state, "conns/2"), undefined);
  const fork = fresh();
  fork.import(state);
  fork.resume();
  assert.equal(fork.write("tcp/connect", { to: "127.0.0.1:9" }), "tcp/conns/3");
});

test("handle ids never overflow", () => {
  const good = fresh().export();
  const withNext = (n: StoreValue): StoreValue => {
    const state = structuredClone(good) as Record<string, Record<string, StoreValue>>;
    (state["next"] as Record<string, StoreValue>)["conns"] = n;
    return state as StoreValue;
  };
  // Past what an id can be named by: refused.
  for (const refused of [Number.MAX_SAFE_INTEGER + 1, 2 ** 64]) {
    assert.throws(() => fresh().import(withNext(refused)), refusedWith(status.INVALID_ARGUMENT), String(refused));
  }
  // The largest: the next connection takes it, and the one after is refused
  // before anything is opened.
  const inner = new MemoryNetwork();
  const fork = new ResumeView(inner);
  fork.import(withNext(Number.MAX_SAFE_INTEGER));
  fork.resume();
  fork.write("tcp/listen", { port: 0 });
  const local = fork.read("tcp/listeners/0/local") as string;
  assert.equal(fork.write("tcp/connect", { to: local }), `tcp/conns/${Number.MAX_SAFE_INTEGER}`);
  const opened = Object.keys(inner.read("tcp/conns") as Record<string, unknown>).length;
  assert.throws(() => fork.write("tcp/connect", { to: local }), refusedWith(status.RESOURCE_LIMIT));
  assert.equal(Object.keys(inner.read("tcp/conns") as Record<string, unknown>).length, opened, "a connection was opened");
  assert.equal(fork.read(`tcp/conns/${Number.MAX_SAFE_INTEGER}/state`) !== undefined, true);
});

test("an import is strict, atomic, and only into a fresh view", () => {
  const live = fresh();
  live.write("tcp/listen", { port: 0 });
  live.write("udp/bind", { port: 53 });
  const good = live.export();
  const withAt = (path: string, to: StoreValue | undefined): StoreValue => {
    const state = structuredClone(good) as Record<string, unknown>;
    const parts = path.split("/");
    let node = state;
    for (const part of parts.slice(0, -1)) node = node[part] as Record<string, unknown>;
    const last = parts[parts.length - 1] as string;
    if (to === undefined) delete node[last];
    else node[last] = to;
    return state as StoreValue;
  };
  for (const refused of [
    withAt("extra", {}),
    withAt("conns", undefined),
    withAt("next", undefined),
    withAt("next/conns", "x"),
    withAt("next/listeners", 0),
    withAt("listeners/0/request", undefined),
    withAt("listeners/0/other", null),
    withAt("sockets/0/request", undefined),
    withAt("sockets/0", 7),
    // A bad id after a good collection: nothing is applied.
    withAt("sockets/01", { request: null }),
  ]) {
    const fork = fresh();
    assert.throws(() => fork.import(refused), refusedWith(status.INVALID_ARGUMENT), canonicalText(refused));
    // Atomic: the refused import left the view fresh.
    fork.import(good);
  }
  // A view that holds anything refuses an import.
  const fork = fresh();
  fork.import(good);
  assert.throws(() => fork.import(good), refusedWith(status.CONFLICT));
  assert.throws(() => live.import(good), refusedWith(status.CONFLICT));
});

test("a lost listener exports and imports again", () => {
  const live = fresh();
  live.write("tcp/listen", { port: 80 });
  const state = live.export();
  // Port 80 is taken where the fork lands: its re-bind fails.
  const taken = new MemoryNetwork();
  taken.write("tcp/listen", { port: 80 });
  const fork = new ResumeView(taken);
  fork.import(state);
  fork.resume();
  assert.equal(fork.read("tcp/listeners/0/state"), "lost");
  const again = fork.export();
  assert.equal(canonicalText(at(again, "listeners/0/request") ?? null), canonicalText(at(state, "listeners/0/request") ?? null));
  const next = fresh();
  next.import(again);
  next.resume();
  assert.equal(next.read("tcp/listeners/0/state"), "listening");
  // Closed, a lost handle's request goes with it.
  fork.write("tcp/listeners/0", null);
  assert.equal(at(fork.export(), "listeners/0"), undefined);
});
