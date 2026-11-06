// Smoke tests for the TS host, against the real reference guest
// (featherweight-guest's wasm-kv). Build the guest first:
//
//   ./scripts/browser_host_test.sh
//
// which compiles kv.wasm into this directory's parent and runs these
// tests under `node --test`.

import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";
import { Worker } from "node:worker_threads";

import { IsoStore } from "../iso-store.ts";
import {
  instantiate,
  RawJson,
  status,
  StoreError,
  type GuestManifest,
} from "../structfs-host.ts";
import { WorkerHost } from "../worker-host.ts";

const wasm = await readFile(new URL("../kv.wasm", import.meta.url)).catch(
  () => {
    throw new Error(
      "kv.wasm not found — run ./scripts/browser_host_test.sh to build it",
    );
  },
);

test("batch mode: manifest and a kv round trip", async () => {
  const iso = new IsoStore();
  const written = iso.enqueue("write", "answer", { n: 42 });
  const read = iso.enqueue("read", "answer");
  const deleted = iso.enqueue("write", "answer"); // no data = delete
  const gone = iso.enqueue("read", "answer");

  const guest = await instantiate(wasm, iso);
  const manifest = guest.manifest();
  assert.equal(manifest.name, "wasm-kv");
  assert.equal(manifest.serialization, "application/json");

  // run() drains the queue; the empty queue reads null — the shutdown
  // signal — so the guest exits after serving.
  assert.equal(guest.run(), 0);

  assert.deepEqual(iso.responses.get(written), {
    result: "ok",
    path: "answer",
  });
  assert.deepEqual(iso.responses.get(read), {
    result: "ok",
    present: true,
    value: { n: 42 },
  });
  assert.deepEqual(iso.responses.get(gone), { result: "ok", present: false });
  assert.deepEqual(iso.responses.get(deleted), {
    result: "ok",
    path: "answer",
  });
  assert.deepEqual(iso.shutdownComplete, {});
  assert.equal((iso.interface as GuestManifest).name, "wasm-kv");
});

test("unwired paths are denied, namespace-style", () => {
  const iso = new IsoStore();
  assert.throws(
    () => iso.read("secrets"),
    (error: unknown) =>
      error instanceof StoreError && error.code === status.PERMISSION_DENIED,
  );
});

test("the iso surface serves time and randomness", () => {
  const iso = new IsoStore();
  const uuid = iso.read("iso/random/uuid");
  assert.match(String(uuid), /^[0-9a-f-]{36}$/);
  const bytes = iso.read("iso/random/bytes/8");
  // A byte string, as natively.
  assert.ok(bytes instanceof Uint8Array && bytes.length === 8);
  // A full-range i64, exact: RawJson of its decimal rendering.
  const int = iso.read("iso/random/int");
  assert.ok(int instanceof RawJson && /^-?\d+$/.test(int.text));
  const now = iso.read("iso/time/now");
  assert.ok(!Number.isNaN(Date.parse(String(now))));
});

test("worker mode: a resident, stateful server", async (t) => {
  const host = await WorkerHost.start({
    createWorker: () => {
      const worker = new Worker(new URL("../worker.ts", import.meta.url));
      t.after(async () => { await worker.terminate(); });
      return worker;
    },
    wasm,
  });
  assert.equal((host.manifest as GuestManifest).name, "wasm-kv");

  const write = await host.request("write", "greeting", "hello");
  assert.deepEqual(write, { result: "ok", path: "greeting" });

  // The block stays parked on its mailbox between requests, so its
  // state survives — the property batch mode cannot offer.
  const first = await host.request("read", "greeting");
  assert.deepEqual(first, { result: "ok", present: true, value: "hello" });
  const second = await host.request("read", "greeting");
  assert.deepEqual(second, { result: "ok", present: true, value: "hello" });

  assert.equal(await host.shutdown(), 0);
});

/// The native `unavailable` refusal a request to a gone block gets.
const isUnavailable = (error: unknown): boolean =>
  error instanceof StoreError &&
  error.code === status.OVERLOADED &&
  error.message === "store temporarily unavailable";

const spawnKv = (t: { after(fn: () => Promise<void>): void }) =>
  WorkerHost.start({
    createWorker: () => {
      const worker = new Worker(new URL("../worker.ts", import.meta.url));
      t.after(async () => { await worker.terminate(); });
      return worker;
    },
    wasm,
  });

test("a request after the guest exited is refused, not left pending", async (t) => {
  const host = await spawnKv(t);
  assert.equal(await host.shutdown(), 0);
  await assert.rejects(host.request("read", "greeting"), isUnavailable);
});

test("a request pending when the guest exits is refused", async (t) => {
  const host = await spawnKv(t);
  // The shutdown signal is queued first: the guest exits without ever
  // taking the request behind it.
  const down = host.shutdown();
  const pending = host.request("read", "greeting");
  await assert.rejects(pending, isUnavailable);
  assert.equal(await down, 0);
});

test("a worker that dies refuses pending and later requests", async (t) => {
  let worker: Worker | undefined;
  const host = await WorkerHost.start({
    createWorker: () => {
      worker = new Worker(new URL("../worker.ts", import.meta.url));
      const spawned = worker;
      t.after(async () => { await spawned.terminate(); });
      return spawned;
    },
    wasm,
  });
  const exited = new Promise((resolve) => worker?.once("exit", resolve));
  await worker?.terminate();
  await exited;
  await assert.rejects(host.request("read", "greeting"), isUnavailable);
  assert.equal(await host.shutdown(), -1);
});
