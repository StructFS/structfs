// An independent consumer of the `featherweight-browser-host` npm package:
// it imports only the package's public entry points, as installed from the
// packed tarball, and drives a small instance through the management
// store — spawn, turns, a step, an observation, a checkpoint, a restore,
// and the checkpoint exported and imported into a fresh store — then runs
// the same guest resident in the package's worker.
//
// Run by scripts/check-browser-package.sh:
//
//   node consumer.ts <turn-counter.wasm>

import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { Worker } from "node:worker_threads";

import {
  blockName,
  checkpointItemPaths,
  encodeComponent,
  ManagementStore,
  NullConsole,
  StoreError,
  WorkerHost,
  type StoreValue,
} from "featherweight-browser-host";

const wasmPath = process.argv[2];
if (wasmPath === undefined) throw new Error("usage: node consumer.ts <turn-counter.wasm>");
const wasm = new Uint8Array(readFileSync(wasmPath));

/// A console nobody types into: never ready, never at EOF.
class QuietConsole extends NullConsole {
  override readiness(): { readable: number; eof: boolean } {
    return { readable: 0, eof: false };
  }
}

const mgmt = new ManagementStore({ console: () => new QuietConsole() });

const map = (value: StoreValue | undefined): Record<string, unknown> => {
  assert.ok(value !== null && typeof value === "object", `not a map: ${String(value)}`);
  return value as Record<string, unknown>;
};

/// Poll `path` until `check` holds.
async function until(path: string, check: (value: Record<string, unknown>) => boolean): Promise<Record<string, unknown>> {
  const deadline = Date.now() + 20_000;
  for (;;) {
    const value = map(await mgmt.read(path));
    if (check(value)) return value;
    if (Date.now() > deadline) throw new Error(`${path} never got there: ${JSON.stringify(value)}`);
    await new Promise((resolve) => setTimeout(resolve, 2));
  }
}

try {
  // The guest's artifact is a blob; a definition names it.
  const artifact = await mgmt.write("blobs", wasm);
  assert.match(artifact, /^blobs\/sha256_[0-9a-f]{64}$/);
  // The counter: a breakpoint at tick 3000 (its third argument) stops it.
  const inst = await mgmt.write("instances", {
    assembly: "held",
    blocks: { c: { artifact, args: ["100000", "10", "3000"] } },
    public: "c",
  });
  assert.match(inst, /^instances\/outstanding\/\d+$/);
  const block = `${inst}/blocks/${blockName("held/c")}`;
  assert.equal(blockName("held/c"), encodeComponent("held/c"));

  // Turns: it runs until its breakpoint, where its stop hold holds it.
  const stopped = await until(`${block}/turn`, (turn) => turn["status"] === "stopped");
  assert.equal(stopped["stamp"], 3000);

  // A step: one ordinary turn of 7 ticks, answered once it has run.
  await mgmt.write(`${block}/step`, { budget: 7 });
  assert.equal(map(await mgmt.read(`${block}/turn`))["stamp"], 3007);

  // Observation: read the held Block's state in place, rolled back.
  assert.equal(await mgmt.read(`${block}/observe/count`), 3007);

  // A checkpoint: a plain value naming its pages and blobs.
  const taken = await mgmt.write(`${inst}/checkpoints`, {});
  assert.match(taken, /^checkpoints\/\d+$/);
  const checkpoint = map(await mgmt.read(taken));
  const entry = map(map(checkpoint["blocks"])["held/c"]);
  assert.equal(entry["stamp"], 3007);

  // A restore: always a fresh instance, here held at the captured instant.
  const fork = await mgmt.write("instances", { from: { path: taken }, start: "held" });
  const forkBlock = `${fork}/blocks/${blockName("held/c#2")}`;
  assert.equal(await mgmt.read(`${forkBlock}/observe/count`), 3007);

  // Export and import: the checkpoint's items (its pages and blobs) read
  // out, written into a fresh store, then the value itself. The import
  // mints a fresh id (ids are not kept: no write names one), and a fork
  // of it observes what the original captured.
  const exported = new Map<string, StoreValue | undefined>();
  for (const item of checkpointItemPaths(checkpoint)) exported.set(item, await mgmt.read(item));
  assert.ok([...exported.keys()].some((item) => item.startsWith("pages/")));
  const other = new ManagementStore({ console: () => new QuietConsole() });
  try {
    await assert.rejects(other.write("checkpoints", checkpoint), StoreError); // its items first
    for (const [item, bytes] of exported) assert.equal(await other.write(item, bytes ?? null), item);
    await assert.rejects(other.write("checkpoints/7", checkpoint), StoreError);
    const imported = await other.write("checkpoints", checkpoint);
    assert.equal(imported, "checkpoints/0");
    const restored = await other.write("instances", { from: { path: imported }, start: "held" });
    assert.equal(await other.read(`${restored}/blocks/${blockName("held/c")}/observe/count`), 3007);
    await other.write(restored, null);
  } finally {
    other.close();
  }

  // A refusal is a typed StoreError.
  await assert.rejects(mgmt.write(`${block}/step`, { budget: -1 }), StoreError);

  await mgmt.write(fork, null);
  await mgmt.write(inst, null);
} finally {
  mgmt.close();
}

// The resident worker entry resolves from the installed package.
const workerUrl = new URL(import.meta.resolve("featherweight-browser-host/worker"));
assert.ok(existsSync(fileURLToPath(workerUrl)), `${workerUrl.href} is missing`);
assert.ok(existsSync(fileURLToPath(import.meta.resolve("featherweight-browser-host/net-worker"))));
const worker = new Worker(workerUrl);
try {
  const host = await WorkerHost.start({ createWorker: () => worker, wasm, args: ["4000"] });
  assert.equal(await host.finished(), 0);
} finally {
  await worker.terminate();
}

console.log("featherweight-browser-host consumer: ok");
