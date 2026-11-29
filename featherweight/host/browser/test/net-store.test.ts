// The network port against the crate: the parity script
// (fixtures/net-parity-ops.json), run against this host's Switch
// endpoints and MemoryNetwork, must answer fixtures/net-parity.jsonl —
// what structfs-net's own providers answered — byte for byte. Plus the
// behaviors a one-poll script cannot show: parked waits and their wakeups.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { MemoryNetwork, Switch, type Limits, type NetView } from "../net-store.ts";
import { canonicalText, decodePayload, StoreError } from "../structfs-host.ts";
import { kindOf } from "../transcript.ts";
import { encodeValueJson } from "../value-json.ts";

const fixture = (name: string): string =>
  readFileSync(new URL(`./fixtures/${name}`, import.meta.url), "utf8");

interface Header {
  limits: Partial<Limits>;
  switch: { name: string; links?: Record<string, string>; reserve?: string[] }[];
  memory: { interfaces: Record<string, string[]>; names: Record<string, string[]> };
}

interface Op {
  view: string;
  op: "read" | "write";
  path: string;
  data?: string;
}

/// The script's views, as its header declares them.
export function parityViews(header: Header): Map<string, NetView> {
  const views = new Map<string, NetView>();
  const network = new Switch(header.limits);
  for (const spec of header.switch) {
    const endpoint = network.endpoint(spec.name);
    for (const [name, peer] of Object.entries(spec.links ?? {})) endpoint.link(name, peer);
    if (spec.reserve !== undefined) endpoint.reserve(spec.reserve);
    views.set(spec.name, endpoint);
  }
  const memory = new MemoryNetwork(header.limits);
  for (const [name, addrs] of Object.entries(header.memory.interfaces)) memory.withInterface(name, addrs);
  for (const [name, addrs] of Object.entries(header.memory.names)) memory.withName(name, addrs);
  views.set("mem", memory);
  return views;
}

const failed = (error: unknown): unknown => {
  const out: Record<string, unknown> = {
    kind: kindOf(error),
    message: error instanceof Error ? error.message : String(error),
  };
  if (error instanceof StoreError && error.detail.path !== undefined) out["path"] = error.detail.path;
  return { failed: out };
};

test("the port answers the crate's parity script byte for byte", () => {
  const { header, ops } = JSON.parse(fixture("net-parity-ops.json")) as { header: Header; ops: Op[] };
  const expected = fixture("net-parity.jsonl").split("\n").filter((line) => line !== "");
  assert.equal(ops.length, expected.length);
  const views = parityViews(header);
  ops.forEach((op, index) => {
    const view = views.get(op.view);
    assert.ok(view, op.view);
    let answer: unknown;
    try {
      if (op.op === "read") {
        const now = view.now(op.path);
        answer =
          "parked" in now
            ? "pending"
            : now.value === undefined
              ? "absent"
              : { found: encodeValueJson(now.value) };
      } else {
        answer = { wrote: view.write(op.path, decodePayload(new TextEncoder().encode(op.data ?? "null"))) };
      }
    } catch (error) {
      answer = failed(error);
    }
    const line = canonicalText({ answer, op: op.op, path: op.path, view: op.view });
    assert.equal(line, expected[index], `op ${index}: ${op.view} ${op.op} ${op.path}`);
  });
});

const map = (o: Record<string, unknown>): unknown => o;

test("a parked ready read wakes on the change it waits for, and fails on close", async () => {
  const network = new Switch();
  const server = network.endpoint("server");
  const client = network.endpoint("client");
  server.write("tcp/listen", map({ port: 80 }));
  const accept = server.wait("tcp/listeners/0/ready");
  const aggregate = server.wait("tcp/ready/wait");
  client.write("tcp/connect", map({ to: "server:80" }));
  assert.equal((await accept as Record<string, unknown>)["pending"], 1);
  assert.ok((await aggregate as Record<string, Record<string, unknown>>)["listeners"]?.["0"]);
  server.read("tcp/listeners/0/accept");
  const read = server.wait("tcp/conns/0/ready/read");
  client.write("tcp/conns/0/tx", "hi");
  assert.equal((await read as Record<string, unknown>)["readable"], 2);
  // A wait on a handle that closes fails cancelled; a release fails the
  // aggregate wait.
  const parked = server.wait("tcp/listeners/0/ready");
  server.write("tcp/listeners/0", null);
  await assert.rejects(parked, /listener closed/);
  const lens = client.wait("udp/ready/wait");
  client.release();
  await assert.rejects(lens, /released/);
  assert.equal(network.changes.parked, 0);
});

test("an abort signal ends a parked wait", async () => {
  const network = new MemoryNetwork();
  const abort = new AbortController();
  const parked = network.wait("tcp/ready/wait", abort.signal);
  abort.abort();
  await assert.rejects(parked, /cancelled/);
});
