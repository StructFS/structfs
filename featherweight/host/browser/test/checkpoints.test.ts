// Holds, the management store and checkpoints (spec 16, *Holds*, *The
// Management Store*, *Checkpoints*) in the browser host: the counterparts
// of featherweight-runtime's `tests/checkpoints.rs` and `tests/turns.rs`
// that apply to one host, named after the spec's numbered tests, and the
// checkpoint half of the cross-host fixture (test 23): a checkpoint taken
// natively (`checkpoint-recorded.json`) restores here, and this host's
// (`checkpoint-js.json`, by test/record-fixture.ts) restores natively
// (featherweight-runtime's `tests/checkpoints_cross_host.rs`).

import assert from "node:assert/strict";
import { after, test } from "node:test";

import { Archive, cloneValue, holdsReference, nameOf, PAGE_SIZE, Provisional } from "../archive.ts";
import { guestIn, guestOut } from "../checkpoint.ts";
import { ManagementStore } from "../manage.ts";
import { canonicalText, StoreError, status, type HostStore, type StoreValue } from "../structfs-host.ts";
import { fromJsonl, operations } from "../transcript.ts";
import { decodeValueJson } from "../value-json.ts";
import { moduleShape } from "../wasm-module.ts";
import {
  answers,
  blob,
  blockAt,
  checkpointOf,
  closeAll,
  definition,
  opened,
  exportCounter,
  exportNetwork,
  fixture,
  instanceOf,
  links,
  memoryNetworks,
  netAnswers,
  netDefinition,
  netRead,
  QuietConsole,
  seededStore,
  statusIs,
  turnWhen,
  type Views,
} from "./checkpoint-export.ts";
import { BrowserNetwork, instanceNetwork } from "../net-grant.ts";

const counter = (): Promise<Buffer> => fixture("turn-counter.wasm");
const sleep = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

/// A live store with a quiet console per instance.
const liveStore = (options: ConstructorParameters<typeof ManagementStore>[0] = {}): ManagementStore =>
  opened(new ManagementStore({ console: () => new QuietConsole(), ...options }));

after(closeAll);

/// Spawn `wasm` with `args` as `held/c`: its instance id.
async function spawn(
  mgmt: ManagementStore,
  wasm: Uint8Array,
  args: string[],
  extra: Record<string, unknown> = {},
): Promise<number> {
  return instanceOf(await mgmt.write("instances", definition(await blob(mgmt, wasm), args, extra)));
}

const checkpoint = async (mgmt: ManagementStore, inst: number): Promise<number> =>
  checkpointOf(await mgmt.write(`instances/outstanding/${inst}/checkpoints`, {}));

const restore = async (mgmt: ManagementStore, id: number, rest: Record<string, unknown> = {}): Promise<number> =>
  instanceOf(await mgmt.write("instances", { from: { path: `checkpoints/${id}` }, ...rest }));

/// Block `key`'s entry in checkpoint `id`.
async function entry(mgmt: ManagementStore, id: number, key: string): Promise<Record<string, unknown>> {
  const value = (await mgmt.read(`checkpoints/${id}`)) as Record<string, Record<string, unknown>>;
  return value["blocks"]?.[key] as Record<string, unknown>;
}

const names = async (mgmt: ManagementStore, collection: string): Promise<string[]> =>
  Object.keys((await mgmt.read(collection)) as Record<string, unknown>);

const release = (mgmt: ManagementStore, inst: number): Promise<string> =>
  mgmt.write(`instances/outstanding/${inst}`, null);

const field = (value: unknown, at: string): unknown => {
  let node: unknown = value;
  for (const key of at.split("/")) node = (node as Record<string, unknown> | undefined)?.[key];
  return node;
};

/// The error a promise rejects with.
async function refusal(promise: Promise<unknown>): Promise<StoreError> {
  try {
    await promise;
  } catch (error) {
    assert.ok(error instanceof StoreError, String(error));
    return error;
  }
  assert.fail("expected a refusal");
}

// === The archive ===

const page = (byte: number): Uint8Array => {
  const bytes = new Uint8Array(PAGE_SIZE);
  bytes[17] = byte;
  return bytes;
};

/// The smallest checkpoint value naming page `p` and blob `b`.
const value = (p: string, b: string): Record<string, unknown> => ({
  definition: { path: `blobs/${b}` },
  determinism: { mode: "live" },
  blocks: {
    "a/c": {
      status: "idle",
      artifact: { path: `blobs/${b}` },
      globals: { g: { i32: -3 } },
      iso: { timers: { tag: "t" } },
      stamp: 9,
      cursor: { operations: 3 },
      effects: ["services/out"],
      memory: { page_size: PAGE_SIZE, size: 2, pages: { "0": { path: `pages/${p}` } } },
    },
  },
});

test("pages and blobs are content-addressed by SHA-256 and checked", async () => {
  const archive = new Archive();
  // The SHA-256 of "abc", as every host names it.
  assert.equal(
    await nameOf(new TextEncoder().encode("abc")),
    "sha256_ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
  );
  const name = await archive.put("pages", page(1));
  assert.equal(await archive.put("pages", page(1), name), name);
  for (const [bytes, named] of [
    [new Uint8Array(10).fill(1), undefined],
    [new Uint8Array(PAGE_SIZE), undefined],
    [page(2), name],
  ] as const) {
    const error = await refusal(archive.put("pages", bytes, named));
    assert.equal(error.code, status.INVALID_ARGUMENT);
  }
  archive.limits.maxBlobBytes = 4;
  await archive.put("blobs", new TextEncoder().encode("abcd"));
  assert.equal((await refusal(archive.put("blobs", new TextEncoder().encode("abcde")))).code, status.RESOURCE_LIMIT);
  // Beneath an item is no path of the store.
  assert.equal((await refusal(archive.write("pages", [name, "more"], null))).code, status.INVALID_ARGUMENT);
});

test("an import is strict and counts only its items", async () => {
  const archive = new Archive();
  const p = await archive.put("pages", page(1));
  const q = await archive.put("pages", page(2));
  const b = await archive.put("blobs", new TextEncoder().encode("def"));
  const good = value(p, b);
  const with_ = (at: string, to: unknown): Record<string, unknown> => {
    const copy = structuredClone(good);
    const parts = at.split("/");
    let node = copy as Record<string, unknown>;
    for (const part of parts.slice(0, -1)) node = node[part] as Record<string, unknown>;
    if (to === undefined) delete node[parts[parts.length - 1] as string];
    else node[parts[parts.length - 1] as string] = to;
    return copy;
  };
  for (const bad of [
    with_("label", { path: `pages/${q}` }),
    with_("x", { path: "nowhere/at/all" }),
    with_("label", "l".repeat(257)),
    with_("determinism", undefined),
    with_("determinism/mode", "fast"),
    with_("scheduler", 1),
    with_("instance", -1),
  ]) {
    assert.throws(() => archive.import(bad), (e: unknown) => e instanceof StoreError && e.code === status.INVALID_ARGUMENT);
  }
  for (const [at, to] of [
    ["status", "dancing"],
    ["iso/timers/tag", { path: `pages/${q}` }],
    ["memory/page_size", 4096],
    ["memory/pages/2", { path: `pages/${q}` }],
    ["memory/pages/0", { path: `blobs/${b}` }],
    ["globals/g", { i32: "x" }],
    ["extra", 1],
    ["stamp", "s"],
    ["cursor/operations", "x"],
    ["effects", [1]],
    ["wake_after", ["x"]],
  ] as const) {
    const bad = structuredClone(good);
    let node = (bad["blocks"] as Record<string, unknown>)["a/c"] as Record<string, unknown>;
    const parts = at.split("/");
    for (const part of parts.slice(0, -1)) node = node[part] as Record<string, unknown>;
    node[parts[parts.length - 1] as string] = to;
    assert.throws(() => archive.import(bad), (e: unknown) => e instanceof StoreError && e.code === status.INVALID_ARGUMENT, at);
  }
  assert.deepEqual(archive.referenced(), []);
  archive.import(good);
  assert.deepEqual(archive.counts("pages", q), { refs: 0, provisional: 0 });
  assert.deepEqual(archive.counts("pages", p), { refs: 1, provisional: 0 });
  // A pending entry's shape is conflict.
  assert.throws(() => archive.import({ pending: true }), (e: unknown) => e instanceof StoreError && e.code === status.CONFLICT);
});

test("a provisional reference survives a concurrent release", async () => {
  const archive = new Archive();
  const p = await archive.put("pages", page(1));
  const b = await archive.put("blobs", new TextEncoder().encode("def"));
  const first = archive.import(value(p, b));
  const guard = new Provisional(archive);
  assert.ok(archive.select("pages", p, guard));
  assert.ok(archive.select("blobs", b, guard));
  const id = archive.reserve(undefined);
  archive.release(first);
  assert.throws(() => archive.delete("pages", p), (e: unknown) => e instanceof StoreError && e.code === status.CONFLICT);
  archive.commit(id, value(p, b), guard);
  assert.deepEqual(archive.counts("pages", p), { refs: 1, provisional: 0 });
});

test("guest-chosen values hold no Reference and come back exactly", () => {
  for (const chosen of ["plain", { path: 3 }, { path: "pages/x" }, [null, { path: "pages/x" }], { encoded: "7" }]) {
    const held = guestOut(chosen);
    assert.ok(!holdsReference(held), canonicalText(held));
    assert.equal(canonicalText(guestIn(held)), canonicalText(chosen));
  }
  assert.equal(guestOut("plain"), "plain");
});

test("a module's shape: its mutable globals, and what makes it not checkpointable", async () => {
  const shape = moduleShape(new Uint8Array(await counter()));
  assert.equal(shape.reason, undefined);
  assert.deepEqual(
    shape.globals.map((g) => `${g.name}:${g.type}`).sort(),
    // `arena`: the bump pointer of its observation arena (spec 16).
    ["__stack_pointer:i32", "arena:i32", "turn_stamp:i64"],
  );
  // `turn-stopper` keeps its turn count in a global it does not export.
  const stopper = moduleShape(new Uint8Array(await fixture("turn-stopper.wasm")));
  assert.match(stopper.reason ?? "", /mutable global 0 is not exported/);
});

// === 18. Stops and steps ===

test("18. stopped holds and step resumes", async () => {
  const mgmt = liveStore();
  const inst = await spawn(mgmt, await counter(), ["100000", "600000", "3000"]);
  const stopped = await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  assert.equal(stopped["stamp"], 3000);
  assert.equal(stopped["held"], true);
  await sleep(20);
  assert.equal(field(await mgmt.read(blockAt(inst, "held/c", "turn")), "stamp"), 3000, "a stopped block runs no turn");
  assert.equal(await mgmt.write(blockAt(inst, "held/c", "step"), { budget: 1 }), blockAt(inst, "held/c", "turn"));
  const stepped = (await mgmt.read(blockAt(inst, "held/c", "turn"))) as Record<string, unknown>;
  assert.equal(stepped["stamp"], 3001);
  assert.equal(stepped["held"], true, "a step keeps the stop hold");
  // A zero budget is the runtime's alone.
  assert.equal((await refusal(mgmt.write(blockAt(inst, "held/c", "step"), { budget: 0 }))).code, status.INVALID_ARGUMENT);
  // The step path reads as its schema.
  assert.equal(field(await mgmt.read(blockAt(inst, "held/c", "step")), "writable"), true);
  await mgmt.write(blockAt(inst, "held/c", "turn"), { resume: true });
  const idle = await turnWhen(mgmt, inst, "held/c", statusIs("idle"));
  assert.equal(idle["stamp"], 5000);
  assert.equal(idle["held"], false);
  // The management hold: a step on a paused, idle block is an ordinary turn.
  await mgmt.write(`instances/outstanding/${inst}/paused`, true);
  assert.equal(await mgmt.read(`instances/outstanding/${inst}/paused`), true);
  await mgmt.write(blockAt(inst, "held/c", "step"), { budget: 7 });
  assert.equal(field(await mgmt.read(blockAt(inst, "held/c", "turn")), "stamp"), 5007);
  await mgmt.write(`instances/outstanding/${inst}/paused`, false);
  await release(mgmt, inst);
  // A released instance's shutdown releases its holds for good.
  assert.equal(await mgmt.read(`instances/outstanding/${inst}`), undefined);
});

// === 7. Restore is fresh ===

test("7. restore is fresh and zeroes absent pages", async () => {
  const mgmt = liveStore();
  const inst = await spawn(mgmt, await fixture("turn-zeroer.wasm"), []);
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  const id = await checkpoint(mgmt, inst);
  const captured = await entry(mgmt, id, "held/c");
  assert.equal(field(captured, "memory/size"), 4);
  assert.equal(field(captured, "memory/pages/1"), undefined, "the zeroed data-segment page is no page");
  assert.notEqual(field(captured, "memory/pages/3"), undefined);
  assert.deepEqual(field(captured, "globals/n"), { i32: 1 });

  const fork = await restore(mgmt, id, { start: "held" });
  assert.notEqual(fork, inst, "a restore is a fresh instance");
  assert.equal(await mgmt.read(`instances/outstanding/${fork}/paused`), true);
  const turn = await turnWhen(mgmt, fork, "held/c#2", () => true);
  assert.equal(turn["status"], "stopped");
  assert.equal(turn["turns"], 1);
  const again = await checkpoint(mgmt, fork);
  const recaptured = await entry(mgmt, again, "held/c#2");
  assert.equal(canonicalText(recaptured["memory"]), canonicalText(captured["memory"]));
  assert.equal(canonicalText(recaptured["globals"]), canonicalText(captured["globals"]));
  const original = (await mgmt.read(blockAt(inst, "held/c", "turn"))) as Record<string, unknown>;
  assert.equal(original["turns"], 1);
  assert.equal(original["status"], "stopped");
  await release(mgmt, fork);
  await release(mgmt, inst);
});

// === 8. Incremental capture ===

test("8. incremental capture writes only changed pages", async () => {
  for (const [wasm, hinted] of [
    [await counter(), true],
    [await fixture("turn-counter-nohint.wasm"), false],
  ] as const) {
    const mgmt = liveStore({ verify: true, maxCheckpoints: 2 });
    const inst = await spawn(mgmt, wasm, ["100000", "600000", "3000"]);
    await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
    const first = await checkpoint(mgmt, inst);
    const before = (await names(mgmt, "pages")).length;
    const step = blockAt(inst, "held/c", "step");
    await mgmt.write(step, { budget: 150 });
    const second = await checkpoint(mgmt, inst);
    const added = (await names(mgmt, "pages")).length - before;
    // Pages 0 (state), 1 (replies), 2, 3 and 4 (counters) at most.
    assert.ok(added >= 1 && added <= 5, `${added} pages added`);
    const one = await entry(mgmt, first, "held/c");
    const two = await entry(mgmt, second, "held/c");
    assert.equal(field(two, "memory/size"), 8);
    assert.equal(two["stamp"], 3150);
    assert.equal(
      Object.keys(field(one, "memory/pages") as object).length,
      Object.keys(field(two, "memory/pages") as object).length,
      `hinted ${hinted}`,
    );
    // The bound refuses a third, after the Block was asked (and its hint
    // called); its reported pages stay dirty.
    await mgmt.write(step, { budget: 40 });
    assert.equal((await refusal(checkpoint(mgmt, inst))).code, status.RESOURCE_LIMIT);
    await mgmt.write(`checkpoints/${first}`, null);
    // Complete under verification: the lost bits were kept.
    const third = await checkpoint(mgmt, inst);
    assert.equal((await entry(mgmt, third, "held/c"))["stamp"], 3190);
    await release(mgmt, inst);
  }
  // A hint that under-reports a page fails the capture under verification,
  // naming the page; the Block keeps running.
  const mgmt = liveStore({ verify: true });
  const inst = await spawn(mgmt, await fixture("turn-counter-underreporting.wasm"), ["100000", "600000", "3000"]);
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  await checkpoint(mgmt, inst);
  await mgmt.write(blockAt(inst, "held/c", "step"), { budget: 3 });
  const refused = await refusal(checkpoint(mgmt, inst));
  assert.equal(refused.code, status.CONFLICT);
  assert.match(refused.message, /under-reported page 2/);
  assert.equal(field(await mgmt.read(blockAt(inst, "held/c", "turn")), "status"), "running");
  await release(mgmt, inst);
});

// === 10. Retention ===

test("10. released checkpoints release their pages", async () => {
  const mgmt = liveStore();
  const inst = await spawn(mgmt, await counter(), ["100000", "600000", "3000"]);
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  const a = await checkpoint(mgmt, inst);
  await mgmt.write(blockAt(inst, "held/c", "step"), { budget: 10 });
  const b = await checkpoint(mgmt, inst);
  const taken = await mgmt.read(`instances/outstanding/${inst}/checkpoints`);
  assert.equal(field(taken, `${b}/path`), `checkpoints/${b}`);
  assert.equal(field(await mgmt.read(`checkpoints/${b}`), "parent"), a);
  const pageName = (await names(mgmt, "pages"))[0] as string;
  assert.equal((await refusal(mgmt.write(`pages/${pageName}`, null))).code, status.CONFLICT);
  // Releasing the instance releases none of its checkpoints.
  await release(mgmt, inst);
  assert.notEqual(await mgmt.read(`checkpoints/${a}`), undefined);
  for (const id of [a, b]) await mgmt.write(`checkpoints/${id}`, null);
  for (const collection of ["pages", "blobs"]) {
    for (const name of await names(mgmt, collection)) await mgmt.write(`${collection}/${name}`, null);
    assert.deepEqual(await names(mgmt, collection), []);
  }
});

// === 9. Checkpoints are values ===

test("9. checkpoints round-trip between stores", async () => {
  const source = seededStore(11);
  const inst = await spawn(source, await counter(), ["100000", "600000"]);
  await turnWhen(source, inst, "held/c", statusIs("idle"));
  const id = await checkpoint(source, inst);
  const captured = await source.read(`checkpoints/${id}`);
  const answered = await answers(source, id);
  assert.equal(answered["count"], 5000);

  // Another store: nothing but the values.
  const target = seededStore(11);
  const items = links(captured);
  assert.ok(items.length > 2, String(items));
  // A checkpoint naming a missing item is refused, naming it.
  const missing = await refusal(target.write("checkpoints", captured));
  assert.equal(missing.code, status.NOT_FOUND);
  for (const item of items) {
    const [collection] = item.split("/");
    assert.equal(await target.write(collection as string, await source.read(item)), item);
  }
  assert.equal(await target.write("checkpoints", captured), "checkpoints/0");
  assert.equal(canonicalText(await answers(target, 0)), canonicalText(answered));
  await release(source, inst);

  // Under another determinism the checkpoint does not restore.
  const live = liveStore();
  for (const item of items) await live.write(item.split("/")[0] as string, await source.read(item));
  await live.write("checkpoints", captured);
  assert.equal((await refusal(restore(live, 0))).code, status.CONFLICT);
});

// === 6. Checkpoint and restore continue a recorded run ===

test("6. checkpoint and restore continue the recorded run", async () => {
  let mgmt: ManagementStore | undefined;
  mgmt = liveStore({ record: true, transcripts: (name) => mgmt?.transcript(name) });
  const inst = await spawn(mgmt, await counter(), ["12000", "5", "3000"]);
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  const id = await checkpoint(mgmt, inst);
  const cursor = field(await entry(mgmt, id, "held/c"), "cursor/operations") as number;
  assert.ok(cursor > 0);
  await mgmt.write(blockAt(inst, "held/c", "turn"), { resume: true });
  await turnWhen(mgmt, inst, "held/c", statusIs("finished"));
  await release(mgmt, inst);
  const recorded = [...operations(fromJsonl(mgmt.transcript("held/c") ?? ""))];
  assert.ok(recorded.length > cursor);

  // Paused while it replays: refused.
  const fork = await restore(mgmt, id, { replay: { "held/c": "held/c" } });
  const status_ = (await mgmt.read(`instances/outstanding/${fork}/wait`)) as Record<string, unknown>;
  assert.equal(status_["state"], "stopped", JSON.stringify(status_));
  await release(mgmt, fork);
  // A store that names no transcripts refuses `replay`.
  const plain = liveStore();
  const other = await spawn(plain, await counter(), ["12000", "5", "3000"]);
  await turnWhen(plain, other, "held/c", statusIs("stopped"));
  const taken = await checkpoint(plain, other);
  assert.equal((await refusal(restore(plain, taken, { replay: { "held/c": "x" } }))).code, status.PERMISSION_DENIED);
  await release(plain, other);
});

// === 21. Time and entropy ===

test("21. time and entropy continue across restore", async () => {
  // Live: idle with a 2 s deadline, captured 1.5 s in.
  const mgmt = liveStore();
  const inst = await spawn(mgmt, await counter(), ["100000", "2000"]);
  const idle = await turnWhen(mgmt, inst, "held/c", statusIs("idle"));
  await sleep(1500);
  const id = await checkpoint(mgmt, inst);
  const captured = await entry(mgmt, id, "held/c");
  const monotonic = Number(field(captured, "iso/clock/monotonic_ns"));
  const deadline = Number(field(captured, "wake/deadline/monotonic_ns"));
  assert.ok(deadline > monotonic, JSON.stringify(captured["wake"]));
  const started = performance.now();
  const fork = await restore(mgmt, id);
  await turnWhen(mgmt, fork, "held/c#2", (turn) => (turn["turns"] as number) > (idle["turns"] as number));
  const woke = performance.now() - started;
  assert.ok(woke < 1500, `the restored deadline waited ${woke} ms, the whole span`);
  await release(mgmt, fork);
  await release(mgmt, inst);

  // Seeded: the tail of the original's transcript after the cursor is the
  // fork's.
  const seeded = seededStore(3, { record: true });
  const original = await spawn(seeded, await counter(), ["12000", "5", "3000"]);
  await turnWhen(seeded, original, "held/c", statusIs("stopped"));
  const taken = await checkpoint(seeded, original);
  const cursor = field(await entry(seeded, taken, "held/c"), "cursor/operations") as number;
  await seeded.write(blockAt(original, "held/c", "turn"), { resume: true });
  await turnWhen(seeded, original, "held/c", statusIs("finished"));
  const forked = await restore(seeded, taken);
  await seeded.write(blockAt(forked, "held/c#2", "turn"), { resume: true });
  await turnWhen(seeded, forked, "held/c#2", statusIs("finished"));
  const ops = (key: string): string[] =>
    [...operations(fromJsonl(seeded.transcript(key) ?? ""))].map(({ entry }) => canonicalText(entry));
  const tail = ops("held/c#2");
  assert.equal(JSON.parse(tail[0] ?? "{}").woke.reason, "budget", tail[0]);
  assert.deepEqual(ops("held/c").slice(cursor), tail);
  await release(seeded, forked);
  await release(seeded, original);
});

// === 22, 29. Effects ===

/// A host store whose `log` is a checkpoint-safe sink: write-only, class
/// `observation`, always acknowledged.
const sink: HostStore = {
  read(path: string): StoreValue | undefined {
    const descriptor = {
      readable: false,
      writable: true,
      blocking: false,
      consuming: false,
      class: "observation",
      template: "log",
    };
    if (path === "meta") return { log: descriptor };
    if (path === "meta/log") return descriptor;
    return undefined;
  },
  write: (path: string): string => path,
};

/// A plain host store.
class Memory implements HostStore {
  readonly values = new Map<string, StoreValue>();
  read(path: string): StoreValue | undefined {
    return this.values.get(path);
  }
  write(path: string, value: StoreValue): string {
    this.values.set(path, value);
    return path;
  }
}

async function effectful(): Promise<{ mgmt: ManagementStore; inst: number }> {
  const mgmt = liveStore({ imports: { out: new Memory(), sink } });
  const inst = await spawn(mgmt, await fixture("turn-effects.wasm"), [], {
    wiring: ["c:/services/out -> $out", "c:/services/sink -> $sink"],
    imports: { out: "an import", sink: "an import" },
  });
  await turnWhen(mgmt, inst, "held/c", statusIs("idle"));
  return { mgmt, inst };
}

test("22. restore accepts or refuses effects", async () => {
  const { mgmt, inst } = await effectful();
  const id = await checkpoint(mgmt, inst);
  assert.deepEqual((await entry(mgmt, id, "held/c"))["effects"], ["services/out"]);
  const refused = await refusal(restore(mgmt, id));
  assert.equal(refused.code, status.CONFLICT);
  assert.match(refused.message, /services\/out/);
  const held = await restore(mgmt, id, { start: "held" });
  const running = await restore(mgmt, id, { accept: ["services/out"] });
  for (const fork of [held, running, inst]) await release(mgmt, fork);
});

test("29. a held fork accepts effects later", async () => {
  const { mgmt, inst } = await effectful();
  const id = await checkpoint(mgmt, inst);
  const fork = await restore(mgmt, id, { start: "held" });
  const paused = `instances/outstanding/${fork}/paused`;
  const refused = await refusal(mgmt.write(paused, false));
  assert.equal(refused.code, status.CONFLICT);
  assert.match(refused.message, /services\/out/);
  const accept = `instances/outstanding/${fork}/accept`;
  await mgmt.write(accept, ["services/out"]);
  assert.deepEqual(await mgmt.read(accept), ["services/out"]);
  await mgmt.write(paused, false);
  assert.equal(await mgmt.read(paused), false);
  assert.equal((await refusal(mgmt.write(accept, "services/out"))).code, status.INVALID_ARGUMENT);
  await release(mgmt, fork);
  await release(mgmt, inst);
});

// === The management store ===

test("the management store lists, describes and refuses as natively", async () => {
  const mgmt = liveStore();
  const inst = await spawn(mgmt, await counter(), ["100000", "600000", "3000"]);
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  const root = (await mgmt.read("")) as Record<string, unknown>;
  assert.deepEqual(Object.keys(root).sort(), ["blobs", "checkpoints", "instances", "meta", "pages"]);
  assert.deepEqual(await mgmt.read("instances"), { items: [{ path: `instances/outstanding/${inst}` }] });
  const handle = (await mgmt.read(`instances/outstanding/${inst}`)) as Record<string, unknown>;
  assert.equal(handle["paused"], false);
  assert.deepEqual(handle["endpoints"], { store: `instances/outstanding/${inst}/store` });
  assert.deepEqual(handle["blocks"], { path: `instances/outstanding/${inst}/blocks` });
  assert.equal(field(await mgmt.read(`meta/instances/outstanding/3/wait`), "blocking"), true);
  assert.equal(field(await mgmt.read(`meta/instances/self/paused`), "writable"), true);
  // `instances/self` names no instance from outside one.
  assert.equal(await mgmt.read("instances/self"), undefined);
  assert.equal((await refusal(mgmt.write("instances/self/paused", true))).code, status.NOT_FOUND);
  assert.equal((await refusal(mgmt.write("checkpoints", null))).code, status.INVALID_ARGUMENT);
  assert.equal(
    (await refusal(mgmt.write(`instances/outstanding/${inst}/checkpoints`, { other: 1 }))).code,
    status.INVALID_ARGUMENT,
  );
  assert.equal((await refusal(mgmt.write(`instances/outstanding/${inst}/paused`, "yes"))).code, status.INVALID_ARGUMENT);
  const id = await checkpoint(mgmt, inst);
  assert.equal((await refusal(mgmt.write(`checkpoints/${id}`, {}))).code, status.CONFLICT);
  assert.equal((await refusal(mgmt.write("instances", { from: { path: "checkpoints/99" } }))).code, status.NOT_FOUND);
  assert.equal((await refusal(mgmt.write("instances", { from: "checkpoints/0" }))).code, status.INVALID_ARGUMENT);
  await release(mgmt, inst);
});

// === 23. The cross-host checkpoints ===

test("23. a checkpoint taken natively restores here", async () => {
  const exported = decodeValueJson((await fixture("checkpoint-recorded.json")).toString().trim()) as Record<string, unknown>;
  const mgmt = seededStore();
  for (const [item, bytes] of Object.entries(exported["items"] as Record<string, StoreValue>)) {
    assert.equal(await mgmt.write(item.split("/")[0] as string, bytes), item);
  }
  const id = checkpointOf(await mgmt.write("checkpoints", exported["checkpoint"]));
  assert.equal(canonicalText(await answers(mgmt, id)), canonicalText(exported["answers"]));
});

test("23. this host's checkpoint is the committed one, and the native one", async () => {
  const text = await exportCounter();
  assert.equal(text, (await fixture("checkpoint-js.json")).toString());
  assert.equal(text, (await fixture("checkpoint-recorded.json")).toString());
});

// === 16. The network ===

/// Spec 16 test 16, as featherweight-runtime's `restore_reconciles_the_network`:
/// `turn-net` holds a listener and a connection on its own `MemoryNetwork`.
/// After a `running` restore the connection reads `reset`, the listener is
/// re-bound at its port, and new ids follow the held ones; a `held` restore
/// reconciles nothing until released.
test("16. restore reconciles the network", async () => {
  const views: Views = new Map();
  const mgmt = liveStore({ network: memoryNetworks(views) });
  const artifact = await blob(mgmt, await fixture("turn-net.wasm"));
  const inst = instanceOf(await mgmt.write("instances", netDefinition(artifact)));
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  assert.notEqual(netRead(views, "held/c", "tcp/conns/0"), undefined);
  const id = await checkpoint(mgmt, inst);
  const captured = await entry(mgmt, id, "held/c");
  const providers = captured["providers"] as Record<string, Record<string, unknown>>;
  assert.deepEqual(Object.keys(providers), ["services/net"]);
  // In fw's `$net` envelope: the profile it holds, and the view's state.
  assert.equal(providers["services/net"]?.["profile"], "structfs.network");
  assert.notEqual(providers["services/net"]?.["state"], undefined);
  // A resumable mount is no effect.
  assert.deepEqual(captured["effects"], []);

  const fork = await restore(mgmt, id);
  // The fork is stopped (its stop hold), but live: reconciled.
  const until = performance.now() + 10_000;
  while (netRead(views, "held/c#2", "tcp/listeners/0/state") !== "listening") {
    assert.ok(performance.now() < until, "never reconciled");
    await sleep(2);
  }
  assert.equal(((await mgmt.read(blockAt(fork, "held/c#2", "turn"))) as Record<string, unknown>)["status"], "stopped");
  assert.equal(netRead(views, "held/c#2", "tcp/listeners/0/local"), "0.0.0.0:80");
  assert.equal(netRead(views, "held/c#2", "tcp/conns/0/state"), "reset");
  assert.equal(views.get("held/c#2")?.write("tcp/connect", { to: "127.0.0.1:80" }), "tcp/conns/1");

  // Held: nothing reconciles until the release.
  const held = await restore(mgmt, id, { start: "held" });
  await turnWhen(mgmt, held, "held/c#3", () => true);
  await sleep(50);
  assert.equal(netRead(views, "held/c#3", "tcp/listeners/0"), undefined);
  // Released, its stop hold keeps it held; resumed, it goes live.
  await mgmt.write(`instances/outstanding/${held}/paused`, false);
  await sleep(20);
  assert.equal(netRead(views, "held/c#3", "tcp/listeners/0"), undefined);
  await mgmt.write(blockAt(held, "held/c#3", "turn"), { resume: true });
  const resumed = performance.now() + 10_000;
  while (netRead(views, "held/c#3", "tcp/listeners/0/state") !== "listening") {
    assert.ok(performance.now() < resumed, "never reconciled");
    await sleep(2);
  }
  // A bare state (or another profile) is refused at the restore.
  for (const forged of [providers["services/net"]?.["state"], { profile: "other", state: {} }]) {
    const value = cloneValue(await mgmt.read(`checkpoints/${id}`)) as Record<string, Record<string, Record<string, unknown>>>;
    (value["blocks"]?.["held/c"] as Record<string, unknown>)["providers"] = { "services/net": forged };
    const imported = checkpointOf(await mgmt.write("checkpoints", value as StoreValue));
    const refused = await refusal(mgmt.write("instances", { from: { path: `checkpoints/${imported}` } }));
    assert.equal(refused.code, status.INVALID_ARGUMENT, refused.message);
    await mgmt.write(`checkpoints/${imported}`, null);
  }
  for (const at of [held, fork, inst]) await release(mgmt, at);
});

test("23. a network checkpoint taken natively restores here, and this host's is the native one", async () => {
  const native = (await fixture("checkpoint-net-recorded.json")).toString();
  for (const text of [native, (await fixture("checkpoint-net-js.json")).toString()]) {
    const exported = decodeValueJson(text.trim()) as Record<string, unknown>;
    const views: Views = new Map();
    const mgmt = seededStore(7, { network: memoryNetworks(views) });
    for (const [item, bytes] of Object.entries(exported["items"] as Record<string, StoreValue>)) {
      assert.equal(await mgmt.write(item.split("/")[0] as string, bytes), item);
    }
    const id = checkpointOf(await mgmt.write("checkpoints", exported["checkpoint"]));
    // A fresh store: its first instance is the fork, keyed `held/c`.
    const got = await netAnswers(mgmt, views, id, "held/c");
    assert.equal(canonicalText(got), canonicalText(exported["network"]));
    assert.equal(got["conn"], "reset");
  }
  const text = await exportNetwork();
  assert.equal(text, (await fixture("checkpoint-net-js.json")).toString());
  assert.equal(text, native);
});

/// The page reaches a Block's published port through the network the
/// instances are granted (`instanceNetwork`), and a restored Block's
/// listener there once its fork goes live — zaqaru's Jupyter check's
/// path to its server.
test("the page reaches a restored Block's published port", async () => {
  const network = new BrowserNetwork();
  const publish = { publish: [{ guest: 80, host: "127.0.0.1:8080" }] };
  const granted = instanceNetwork(network, () => publish);
  const views: Views = new Map();
  const mgmt = liveStore({
    network: {
      ...granted,
      view: (key) => {
        const view = granted.view(key);
        views.set(key, view);
        return view;
      },
    },
  });
  const artifact = await blob(mgmt, await fixture("turn-net.wasm"));
  const inst = instanceOf(await mgmt.write("instances", netDefinition(artifact)));
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  await network.whenListening(8080);
  const id = await checkpoint(mgmt, inst);
  // A running fork beside its original publishes nothing (spec 16,
  // *Restoring*): its listener re-binds on its own endpoint, unpublished,
  // never `lost`.
  const rival = await restore(mgmt, id);
  const until = performance.now() + 10_000;
  const rivalTurn = blockAt(rival, "held/c#2", "turn");
  while (((await mgmt.read(rivalTurn)) as Record<string, unknown>)["status"] !== "stopped") {
    assert.ok(performance.now() < until);
    await sleep(2);
  }
  // Its go-live reconciled the listener: listening, unpublished, the port
  // still the original's.
  while (views.get("held/c#2")?.read("tcp/listeners/0/state") !== "listening") {
    assert.ok(performance.now() < until, "the rival's listener was never re-bound");
    await sleep(2);
  }
  assert.equal(views.get("held/c#2")?.read("tcp/listeners/0/published"), false);
  const original = network.connect(8080);
  assert.equal(original.local, "held_2fc:80");
  await original.close();
  await release(mgmt, rival);
  // The original goes, and its port with it.
  await release(mgmt, inst);
  await sleep(10);
  assert.throws(() => network.connect(8080), (error: unknown) => error instanceof StoreError && error.code === status.CONFLICT);
  // A held fork listens on nothing.
  const held = await restore(mgmt, id, { start: "held" });
  await turnWhen(mgmt, held, "held/c#3", () => true);
  await sleep(20);
  assert.throws(() => network.connect(8080));
  await release(mgmt, held);
  // A later instance publishes nothing even with the port free: running,
  // it listens unpublished, and the page reaches nothing there.
  const later = await restore(mgmt, id);
  while (views.get("held/c#4")?.read("tcp/listeners/0/state") !== "listening") {
    assert.ok(performance.now() < until + 10_000, "the later fork's listener was never re-bound");
    await sleep(2);
  }
  assert.equal(views.get("held/c#4")?.read("tcp/listeners/0/published"), false);
  assert.throws(() => network.connect(8080));
  await release(mgmt, later);
  // Restored in a store of its own, where it is the first instance, it
  // re-binds its published port, and the page reaches it.
  const value = await mgmt.read(`checkpoints/${id}`);
  const own = liveStore({ network: instanceNetwork(network, () => publish) });
  for (const item of links(value)) await own.write(item, await mgmt.read(item));
  const imported = checkpointOf(await own.write("checkpoints", value));
  const fork = await restore(own, imported);
  await network.whenListening(8080, AbortSignal.timeout(10_000));
  const connection = network.connect(8080);
  assert.equal(connection.local, "held_2fc:80");
  await connection.close();
  await release(own, fork);
});
