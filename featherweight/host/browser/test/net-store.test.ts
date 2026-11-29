// The network port against the crate: the parity script
// (fixtures/net-parity-ops.json), run against this host's Switch
// endpoints and MemoryNetwork, must answer fixtures/net-parity.jsonl —
// what structfs-net's own providers answered — byte for byte. Plus the
// behaviors a one-poll script cannot show: parked waits and their wakeups.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { BrowserNetwork, type NetworkGrant, type PageConnection } from "../net-grant.ts";
import { getPath, MemoryNetwork, Switch, type Limits, type NetView, type SwitchEndpoint } from "../net-store.ts";
import { canonicalText, decodePayload, StoreError, type StoreValue } from "../structfs-host.ts";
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

interface ScenarioHeader {
  limits: Partial<Limits>;
  switch: { name: string }[];
  fw: {
    limits: Partial<Limits>;
    roster: string[];
    blocks: {
      name: string;
      publish?: number[];
      expose?: number[];
      links?: Record<string, string>;
      allow_unpublished?: boolean;
    }[];
  };
  memories: { name: string; limits: Partial<Limits> }[];
}

interface Step {
  op: string;
  view?: string;
  path?: string;
  data?: string;
  id?: string;
  field?: string;
  /// A guest port, or a symbolic host port (`$P1`).
  guest?: string;
  repeat?: number;
  kind_only?: boolean;
}

/// The scenario's symbolic host ports (`$P1`, `$P2`): the native run
/// picks free ones; this host binds nothing real, so fixed ones serve.
const PORTS: [string, string][] = [
  ["$P1", "47913"],
  ["$P2", "47914"],
];
const substitute = (text: string): string =>
  PORTS.reduce((out, [symbol, port]) => out.replaceAll(symbol, port), text);
const symbolize = (line: string): string =>
  PORTS.reduce((out, [symbol, port]) => out.replaceAll(`:${port}\\"`, `:${symbol}\\"`), line);

/// The host address the page reaches a published guest port at, here.
const pageAddress = (guest: number): string => `127.0.0.1:${18_000 + guest}`;

test("the port answers the crate's scenarios: waits, teardown, exhaustion, fw's views", async () => {
  const { header, steps } = JSON.parse(fixture("net-scenarios-ops.json")) as { header: ScenarioHeader; steps: Step[] };
  const expected = fixture("net-scenarios.jsonl").split("\n").filter((line) => line !== "");
  assert.equal(steps.length, expected.length);
  const network = new Switch(header.limits);
  const views = new Map<string, NetView>();
  const endpoints = new Map<string, SwitchEndpoint>();
  for (const { name } of header.switch) {
    const endpoint = network.endpoint(name);
    views.set(name, endpoint);
    endpoints.set(name, endpoint);
  }
  const fw = new BrowserNetwork({ limits: header.fw.limits, roster: header.fw.roster });
  for (const block of header.fw.blocks) {
    const grant: NetworkGrant = {
      publish: (block.publish ?? []).map((guest) => ({ guest, host: pageAddress(guest) })),
    };
    if (block.expose !== undefined) grant.expose = block.expose;
    if (block.links !== undefined) grant.links = block.links;
    if (block.allow_unpublished !== undefined) grant.allow_unpublished = block.allow_unpublished;
    views.set(block.name, fw.view(block.name, grant));
  }
  for (const { name, limits } of header.memories) views.set(name, new MemoryNetwork(limits));
  const decode = (data: string): StoreValue => decodePayload(new TextEncoder().encode(data));
  const waits = new Map<string, { done: boolean; value?: StoreValue; error?: unknown }>();
  const pages = new Map<string, PageConnection>();
  const flush = (): Promise<void> => new Promise((resolve) => setTimeout(resolve, 5));
  for (const [index, step] of steps.entries()) {
    const view = step.view === undefined ? undefined : views.get(step.view);
    let answer: unknown;
    switch (step.op) {
      case "read":
      case "write": {
        assert.ok(view);
        for (let i = 0; i < (step.repeat ?? 1); i += 1) {
          try {
            if (step.op === "read") {
              const now = view.now(step.path ?? "");
              answer = "parked" in now ? "pending" : now.value === undefined ? "absent" : { found: encodeValueJson(now.value) };
            } else {
              answer = { wrote: view.write(step.path ?? "", decode(substitute(step.data ?? "null"))) };
            }
          } catch (error) {
            answer = failed(error);
          }
        }
        // Kind alone: the native message is the host OS's.
        const refusal = answer as { failed?: { kind: string } };
        if (step.kind_only === true && refusal.failed !== undefined) {
          answer = { failed: { kind: refusal.failed.kind } };
        }
        break;
      }
      case "wait": {
        assert.ok(view);
        const state: { done: boolean; value?: StoreValue; error?: unknown } = { done: false };
        view.wait(step.path ?? "").then(
          (value) => Object.assign(state, { done: true, value }),
          (error: unknown) => Object.assign(state, { done: true, error }),
        );
        waits.set(step.id ?? "", state);
        answer = "started";
        break;
      }
      case "await": {
        await flush();
        const state = waits.get(step.id ?? "");
        assert.ok(state);
        if (!state.done) answer = "pending";
        else if (state.error !== undefined) answer = failed(state.error);
        else {
          const value = step.field === undefined ? state.value : getPath(state.value, step.field.split("/"));
          answer = value === undefined ? "absent" : { found: encodeValueJson(value) };
        }
        break;
      }
      case "release":
        assert.ok(view);
        view.release();
        answer = "done";
        break;
      case "drop":
        endpoints.get(step.view ?? "")?.drop();
        views.delete(step.view ?? "");
        answer = "done";
        break;
      case "host-connect":
        try {
          const passThrough = header.fw.blocks.some((b) => b.name === step.view && b.allow_unpublished === true);
          const guest = substitute(step.guest ?? "0");
          const to =
            guest === "80" && step.view === "api"
              ? pageAddress(80)
              : passThrough
                ? `127.0.0.1:${guest}`
                : pageAddress(9999);
          pages.set(step.id ?? "", fw.connect(to));
          answer = "connected";
        } catch {
          answer = "refused";
        }
        break;
      case "host-send": {
        const page = pages.get(step.id ?? "");
        assert.ok(page);
        await page.writable.getWriter().write(new TextEncoder().encode(step.data ?? ""));
        answer = "sent";
        break;
      }
    }
    const line: Record<string, unknown> = { ...step, answer };
    delete line["data"];
    assert.equal(symbolize(canonicalText(line)), expected[index], `step ${index}: ${JSON.stringify(step)}`);
  }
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
