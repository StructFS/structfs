// Holds, clocks, the guest view, checkpointability and the archive's
// edges (spec 16, *Holds*, *Checkpointable modules*, *The page and blob
// stores*) in the browser host: the behaviours a held instance must keep
// that test/checkpoints.test.ts does not reach — time standing still for
// timers while held, a trapping step failing the Block, the mailbox's
// order of unread events, the guest's own management writes, and the
// module decoder held to the native runtime's reasons
// (`checkpointable-cases.json`, from featherweight-runtime's
// `tests/checkpoints_cross_host.rs`).

import assert from "node:assert/strict";
import { after, test } from "node:test";

import { Archive, idOf, isZero, nameOf, PAGE_SIZE } from "../archive.ts";
import { BrowserConsole, GuestConsole } from "../console.ts";
import { IsoStore } from "../iso-store.ts";
import { nextTask, yieldKind, yieldVia } from "../instance.ts";
import { BROWSER_QUOTA, ManagementStore } from "../manage.ts";
import { MetaLens } from "../meta-lens.ts";
import { encodeComponent } from "../namecode.ts";
import { canonicalText, RawJson, status, StoreError, type StoreValue } from "../structfs-host.ts";
import { fromJsonl, operations, type TranscriptEntry } from "../transcript.ts";
import { Turns } from "../turns.ts";
import { decodeValueJson } from "../value-json.ts";
import { moduleShape } from "../wasm-module.ts";
import {
  blob,
  blockAt,
  checkpointOf,
  closeAll,
  opened,
  definition,
  fixture,
  instanceOf,
  memoryNetworks,
  netDefinition,
  QuietConsole,
  statusIs,
  turnWhen,
  type Views,
} from "./checkpoint-export.ts";
import { withManualClock } from "./manual-clock.ts";

const sleep = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

const liveStore = (options: ConstructorParameters<typeof ManagementStore>[0] = {}): ManagementStore =>
  opened(new ManagementStore({ console: () => new QuietConsole(), ...options }));

after(closeAll);

async function spawn(
  mgmt: ManagementStore,
  name: string,
  args: string[] = [],
  extra: Record<string, unknown> = {},
): Promise<number> {
  return instanceOf(await mgmt.write("instances", definition(await blob(mgmt, await fixture(name)), args, extra)));
}

async function refusal(promise: Promise<unknown>): Promise<unknown> {
  try {
    await promise;
  } catch (error) {
    return error;
  }
  assert.fail("expected a refusal");
}

const turns = async (mgmt: ManagementStore, inst: number, key = "held/c"): Promise<number> =>
  ((await mgmt.read(blockAt(inst, key, "turn"))) as Record<string, number>)["turns"] as number;

/// Each read of `path` in `key`'s recorded transcript, by its answer.
function reads(mgmt: ManagementStore, key: string, path: string): unknown[] {
  return [...operations(fromJsonl(mgmt.transcript(key) ?? ""))]
    .map(({ entry }) => entry as TranscriptEntry)
    .filter((entry) => entry.op === "read" && entry.path === path)
    .map((entry) => {
      const answer = entry.answer as Record<string, unknown> | string;
      if (typeof answer === "string") return answer;
      return "found" in answer ? (answer["found"] as { parsed: unknown }).parsed : answer;
    });
}

const PENDING = "iso/server/requests/pending";

// === S1, M3: time stands still for timers while held ===

test("a held instance's timers stand still: a step sees none, and one armed then keeps its span", async () => {
  await withManualClock(async (advance) => {
    const mgmt = liveStore({ record: true });
    const inst = await spawn(mgmt, "turn-timers.wasm");
    const at = `instances/outstanding/${inst}`;
    const timers = async (): Promise<string> => {
      const taken = checkpointOf(await mgmt.write(`${at}/checkpoints`, {}));
      const value = await mgmt.read(`checkpoints/${taken}/blocks/${encodeComponent("held/c")}/iso/timers`);
      return canonicalText(value as StoreValue);
    };
    await turnWhen(mgmt, inst, "held/c", (turn) => turn["turns"] === 1);
    // 100 ms after the first turn armed its 300 ms timer, held; the
    // capture establishes the hold (the clock stops at the first action).
    advance(100);
    await mgmt.write(`${at}/paused`, true);
    assert.equal(await timers(), '{"0":{"remaining_ms":200,"tag":"t"}}');
    // Its whole span passes while held, and more.
    advance(450);
    // The step's turn sees the clock as it stopped: the timer is not due.
    await mgmt.write(blockAt(inst, "held/c", "step"), { budget: 1 });
    assert.deepEqual(reads(mgmt, "held/c", PENDING), [[]]);
    // The first timer keeps what remained of its span, and the 5 s one the
    // step armed is due its whole span past the release.
    assert.equal(
      await timers(),
      '{"0":{"remaining_ms":200,"tag":"t"},"1":{"remaining_ms":5000,"tag":"late"}}',
    );
    // Released: the first timer still has its 200 ms to run, so it is not
    // due 199 ms on. The real wait only gives a timer firing early its
    // chance: the test's clock does not move during it, so no delay can
    // make the timer due. (The release resumes the clock in the drive
    // loop's microtasks, before any timer of the test's runs, so 400 ms
    // on it is due.)
    await mgmt.write(`${at}/paused`, false);
    advance(199);
    await sleep(100);
    assert.equal(await turns(mgmt, inst), 2, "a timer fired early after the release");
    advance(201);
    await turnWhen(mgmt, inst, "held/c", (turn) => (turn["turns"] as number) >= 3);
    assert.deepEqual(
      reads(mgmt, "held/c", PENDING).map((answer) => canonicalText(answer)),
      ["[]", '[{"op":"timer","tag":"t"}]'],
    );
    await mgmt.write(at, null);
  });
});

// === S2: a step whose turn traps fails the Block ===

test("a step whose turn traps fails the Block, which is then not held or captured", async () => {
  const mgmt = liveStore();
  const inst = await spawn(mgmt, "turn-trapper.wasm");
  await turnWhen(mgmt, inst, "held/c", statusIs("idle"));
  const error = await refusal(mgmt.write(blockAt(inst, "held/c", "step"), { budget: 7 }));
  assert.ok(!(error instanceof StoreError), String(error));
  // Failed, and why, on the instance and on its Block's `turn`, as
  // natively (spec 16, *Controlling turns*).
  const instance = (await mgmt.read(`instances/outstanding/${inst}`)) as Record<string, unknown>;
  assert.equal(instance["state"], "failed");
  const failure = instance["error"] as Record<string, unknown>;
  assert.equal(failure["kind"], "other");
  assert.equal(typeof failure["message"], "string");
  const turn = (await mgmt.read(blockAt(inst, "held/c", "turn"))) as Record<string, unknown>;
  assert.equal(turn["status"], "failed");
  assert.deepEqual(turn["error"], failure);
  assert.equal(await mgmt.read(`instances/outstanding/${inst}/error/kind`), "other");
  const refused = await refusal(mgmt.write(`instances/outstanding/${inst}/checkpoints`, {}));
  assert.ok(refused instanceof StoreError && refused.code === status.CONFLICT, String(refused));
  const paused = await refusal(mgmt.write(`instances/outstanding/${inst}/paused`, true));
  assert.ok(paused instanceof StoreError && paused.code === status.CONFLICT, String(paused));
});

// === S3, N1: checkpointability, as natively ===

test("every checkpointability case reads the native reason", async () => {
  const cases = decodeValueJson((await fixture("checkpointable-cases.json")).toString().trim()) as Record<
    string,
    { wasm: Uint8Array; reason: string | null }
  >;
  assert.ok(Object.keys(cases).length >= 15);
  for (const [name, { wasm, reason }] of Object.entries(cases)) {
    assert.equal(moduleShape(wasm).reason, reason ?? undefined, name);
  }
});

// === S4, M1: unread events in the mailbox's order ===

const descriptor = { blocking: true, consuming: false };

/// An `/iso` surface whose granted mount `svc` serves a watchable `x`,
/// and whose mailbox the test feeds.
function surface(feed: unknown[]): IsoStore {
  const store = {
    read: (path: string): StoreValue | undefined =>
      path === "meta" ? { x: descriptor } : path === "meta/x" ? descriptor : undefined,
    write: (path: string): string => path,
  };
  return new IsoStore({
    turns: new Turns("ticks"),
    mailbox: () => feed.shift(),
    watchRoute: { lens: new MetaLens([{ prefix: "svc", store }]), arm: () => {}, cancel: () => {} },
  });
}

/// What a surface restored from `iso`'s capture delivers, in order.
function restoredDelivery(iso: IsoStore): string[] {
  const fork = new IsoStore({ turns: new Turns("ticks") });
  fork.goLive(fork.restore(iso.capture()));
  return (fork.read(PENDING) as unknown[]).map((event) => canonicalText(event));
}

test("unread events are captured, and posted again, in the order the mailbox delivers them", async () => {
  // A timer fallen due before a routed watch's firing was sent, the firing
  // already taken from the mailbox.
  const feed: unknown[] = [];
  const iso = surface(feed);
  iso.write("iso/timers", { ms: 5, tag: "t" });
  iso.write("iso/watches", { path: "svc/x", tag: "r" });
  await sleep(20);
  feed.push({ $watch: 0 });
  const wait = iso.beginIdle();
  assert.notEqual(wait.poll(), undefined, "the firing is taken from the mailbox");
  const captured = iso.capture()["unread"] as Record<string, unknown>[];
  assert.deepEqual(
    captured.map((event) => ("timer" in event ? `timer ${String(event["timer"])}` : `watch ${String(event["watch"])}`)),
    ["timer 0", "watch 0"],
  );
  const restored = restoredDelivery(iso);
  assert.deepEqual(restored, ['{"op":"timer","tag":"t"}', '{"op":"ready","path":"svc/x","tag":"r"}']);
  // The original delivers them so too.
  assert.deepEqual((iso.read(PENDING) as unknown[]).map((event) => canonicalText(event)), restored);

  // A tie: a timer and a timed watch due at the same instant (armed while
  // the clock stood still) are delivered watch first.
  const tie = surface([]);
  tie.freeze();
  tie.write("iso/timers", { ms: 5, tag: "t" });
  tie.write("iso/watches", { path: "iso/time/after/5", tag: "w" });
  tie.thaw();
  await sleep(20);
  const order = restoredDelivery(tie);
  assert.deepEqual(order, ['{"op":"ready","path":"iso/time/after/5","tag":"w"}', '{"op":"timer","tag":"t"}']);
  assert.deepEqual((tie.read(PENDING) as unknown[]).map((event) => canonicalText(event)), order);
});

// === S5: a provider's state no mount takes is refused ===

test("a checkpoint holding the state of a mount the restored namespace does not wire is refused, naming it", async () => {
  const exported = decodeValueJson((await fixture("checkpoint-recorded.json")).toString().trim()) as Record<string, unknown>;
  const mgmt = opened(new ManagementStore({ determinism: { mode: "seeded", seed: 7 }, console: () => new QuietConsole() }));
  for (const [item, bytes] of Object.entries(exported["items"] as Record<string, StoreValue>)) {
    await mgmt.write(item.split("/")[0] as string, bytes);
  }
  const value = exported["checkpoint"] as Record<string, Record<string, Record<string, unknown>>>;
  (value["blocks"]?.["held/c"] as Record<string, unknown>)["providers"] = { "services/network": {} };
  const id = checkpointOf(await mgmt.write("checkpoints", value));
  for (const start of ["running", "held"]) {
    const refused = await refusal(mgmt.write("instances", { from: { path: `checkpoints/${id}` }, start }));
    assert.ok(refused instanceof StoreError && refused.code === status.CONFLICT, String(refused));
    assert.match(refused.message, /services\/network/);
  }
});

// === S6: the browser's quota ===

test("the archive's quota is 1 GiB or the embedder's; a guest's declared memory raises it only by opt-in, to a ceiling", async () => {
  // `turn-declared` declares 2 GiB of linear memory.
  const mgmt = liveStore();
  assert.equal(mgmt.archive.limits.quota, BROWSER_QUOTA);
  assert.equal(BROWSER_QUOTA, 1024 ** 3);
  const inst = await spawn(mgmt, "turn-declared.wasm");
  assert.equal(mgmt.archive.limits.quota, BROWSER_QUOTA, "a guest's manifest raised the quota");
  await mgmt.write(`instances/outstanding/${inst}`, null);
  // An embedder's quota stands.
  const set = liveStore({ quota: 100_000 });
  const fixed = await spawn(set, "turn-declared.wasm");
  assert.equal(set.archive.limits.quota, 100_000);
  await set.write(`instances/outstanding/${fixed}`, null);
  // Opted in: 4 × the declaration, never past the ceiling.
  const capped = liveStore({ quotaFromMemory: { ceiling: 2 * 1024 ** 3 } });
  const grown = await spawn(capped, "turn-declared.wasm");
  assert.equal(capped.archive.limits.quota, 2 * 1024 ** 3);
  await capped.write(`instances/outstanding/${grown}`, null);
  const roomy = liveStore({ quotaFromMemory: { ceiling: 64 * 1024 ** 3 } });
  const big = await spawn(roomy, "turn-declared.wasm");
  assert.equal(roomy.archive.limits.quota, 8 * 1024 ** 3);
  await roomy.write(`instances/outstanding/${big}`, null);
});

// === S7: the guest view, and a stopped fork's effects ===

test("a Block takes its own instance's hold, checkpoint and step from inside, each pending until its turn returns", async () => {
  const mgmt = liveStore({ record: true, manageImport: "manage" });
  const inst = await spawn(mgmt, "turn-selfmanage.wasm", [], {
    wiring: ["c:/services/manage -> $manage"],
    imports: { manage: "this store" },
  });
  // The second turn's writes took effect when it returned: the hold, the
  // checkpoint (taken then), and the step (one more turn).
  await turnWhen(mgmt, inst, "held/c", (turn) => turn["turns"] === 3);
  assert.equal(await mgmt.read(`instances/outstanding/${inst}/paused`), true);
  const value = (await mgmt.read("checkpoints/0")) as Record<string, unknown>;
  assert.ok("blocks" in value, canonicalText(value));
  const entry = (value["blocks"] as Record<string, Record<string, unknown>>)["held/c"] as Record<string, unknown>;
  assert.deepEqual(entry["effects"], [], "a Block's writes on its own instance are no effects");
  const block = encodeComponent("held/c");
  // Inside the turn, each read back pending.
  assert.deepEqual(reads(mgmt, "held/c", "services/manage/instances/self/paused"), ["pending"]);
  assert.deepEqual(reads(mgmt, "held/c", "services/manage/checkpoints/0"), [{ pending: true }]);
  assert.deepEqual(reads(mgmt, "held/c", `services/manage/instances/self/blocks/${block}/turn/step`), ["pending"]);
  // Another instance's hold is not the Block's to take.
  const other = [...operations(fromJsonl(mgmt.transcript("held/c") ?? ""))]
    .map(({ entry: line }) => line as TranscriptEntry)
    .find((line) => line.op === "write" && line.path === "services/manage/instances/outstanding/99/paused");
  assert.equal(((other?.answer as Record<string, Record<string, unknown>>)["failed"] ?? {})["kind"], "permission_denied");
  await mgmt.write(`instances/outstanding/${inst}`, null);
});

test("a stopped fork whose effects are not accepted runs nothing when its stop hold is released", async () => {
  const mgmt = liveStore({ imports: { out: { read: () => undefined, write: (path: string) => path } } });
  const inst = await spawn(mgmt, "turn-effects-stop.wasm", [], {
    wiring: ["c:/services/out -> $out"],
    imports: { out: "an import" },
  });
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  const id = checkpointOf(await mgmt.write(`instances/outstanding/${inst}/checkpoints`, {}));
  const fork = instanceOf(await mgmt.write("instances", { from: { path: `checkpoints/${id}` }, start: "held" }));
  // Spec 16, *Restoring*: no mount here holds a fork for good.
  assert.deepEqual(await mgmt.read(`instances/outstanding/${fork}/inert`), []);
  assert.deepEqual(((await mgmt.read(`instances/outstanding/${fork}`)) as Record<string, unknown>)["inert"], []);
  await mgmt.write(blockAt(fork, "held/c#2", "turn"), { resume: true });
  await sleep(50);
  assert.equal(await turns(mgmt, fork, "held/c#2"), 1);
  await mgmt.write(`instances/outstanding/${fork}/accept`, ["services/out"]);
  await mgmt.write(`instances/outstanding/${fork}/paused`, false);
  await turnWhen(mgmt, fork, "held/c#2", (turn) => (turn["turns"] as number) > 1);
  for (const handle of [fork, inst]) await mgmt.write(`instances/outstanding/${handle}`, null);
});

// === S8: yielding between turns ===

test("an instance yields between turns through no timer", async () => {
  const global = globalThis as unknown as {
    setTimeout: typeof setTimeout;
    scheduler?: { postTask?: (callback: () => void) => Promise<unknown> };
  };
  const realTimeout = global.setTimeout;
  const realScheduler = global.scheduler;
  let timed = 0;
  try {
    // Every yield, by each mechanism, with `setTimeout` replaced by one
    // that only counts (and still runs what it is given).
    global.setTimeout = ((callback: () => void, ms?: number) => {
      timed += 1;
      return realTimeout(callback, ms);
    }) as typeof setTimeout;
    await nextTask();
    await yieldVia("setImmediate");
    await yieldVia("message");
    let posted = 0;
    global.scheduler = {
      postTask: (callback: () => void) => {
        posted += 1;
        callback();
        return Promise.resolve();
      },
    };
    assert.equal(yieldKind(), "postTask");
    await nextTask();
    await yieldVia("postTask");
    assert.equal(posted, 2);
    assert.equal(timed, 0, "a yield went through setTimeout");
  } finally {
    global.setTimeout = realTimeout;
    if (realScheduler === undefined) delete global.scheduler;
    else global.scheduler = realScheduler;
  }
  // Without a scheduler, Node yields through setImmediate.
  if (global.scheduler?.postTask === undefined) assert.equal(yieldKind(), "setImmediate");
});

test("an unknown opcode in a global's initializer makes the module not checkpointable", () => {
  // A memory exported as `memory`, and an immutable i32 global whose
  // initializer is the GC proposal's `struct.new 0` (0xFB 0x00 0x00).
  const module = Uint8Array.from([
    0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00,
    0x05, 0x03, 0x01, 0x00, 0x01,
    0x06, 0x07, 0x01, 0x7f, 0x00, 0xfb, 0x00, 0x00, 0x0b,
    0x07, 0x0a, 0x01, 0x06, 0x6d, 0x65, 0x6d, 0x6f, 0x72, 0x79, 0x02, 0x00,
  ]);
  assert.match(moduleShape(module).reason ?? "", /does not parse: an unknown constant opcode 0xfb/);
});

// === R2-3: shutting down a held instance never runs it ===

test("a step queued just before the store closes runs no turn, and the instance ends stopped", async () => {
  const mgmt = liveStore();
  const inst = await spawn(mgmt, "turn-counter.wasm", ["100000", "600000", "3000"]);
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  const before = await turns(mgmt, inst);
  const instance = mgmt.instance(inst);
  assert.ok(instance !== undefined);
  const captured = mgmt.write(`instances/outstanding/${inst}/checkpoints`, {});
  const stepped = mgmt.write(blockAt(inst, "held/c", "step"), { budget: 5 });
  mgmt.close();
  for (const written of [captured, stepped]) {
    const refused = await refusal(written);
    assert.ok(refused instanceof StoreError && refused.code === status.CONFLICT, String(refused));
  }
  await instance.wait();
  assert.deepEqual(instance.statusValue(), { name: "c", state: "stopped", code: 0 });
  assert.equal(instance.turnValue()["turns"], before, "a turn ran after the close");
});

test("a held fork with unaccepted effects and a step queued is released without a turn", async () => {
  const mgmt = liveStore({ imports: { out: { read: () => undefined, write: (path: string) => path } } });
  const inst = await spawn(mgmt, "turn-effects-stop.wasm", [], {
    wiring: ["c:/services/out -> $out"],
    imports: { out: "an import" },
  });
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  const id = checkpointOf(await mgmt.write(`instances/outstanding/${inst}/checkpoints`, {}));
  const fork = instanceOf(await mgmt.write("instances", { from: { path: `checkpoints/${id}` }, start: "held" }));
  const forked = mgmt.instance(fork);
  assert.ok(forked !== undefined);
  const stepped = mgmt.write(blockAt(fork, "held/c#2", "step"), { budget: 1 });
  await mgmt.write(`instances/outstanding/${fork}`, null);
  const refused = await refusal(stepped);
  assert.ok(refused instanceof StoreError && refused.code === status.CONFLICT, String(refused));
  await forked.wait();
  assert.deepEqual(forked.statusValue(), { name: "c", state: "stopped", code: 0 });
  assert.equal(forked.turnValue()["turns"], 1, "the fork ran a turn");
  await mgmt.write(`instances/outstanding/${inst}`, null);
});

// === Compiling once ===

test("one artifact is compiled once, however many instances restore it", async () => {
  const mgmt = liveStore();
  const inst = await spawn(mgmt, "turn-counter.wasm", ["100000", "600000", "3000"]);
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  const id = checkpointOf(await mgmt.write(`instances/outstanding/${inst}/checkpoints`, {}));
  const forks: string[] = [];
  for (let i = 0; i < 3; i += 1) forks.push(await mgmt.write("instances", { from: { path: `checkpoints/${id}` }, start: "held" }));
  assert.equal(mgmt.compilations, 1);
  for (const handle of [...forks, `instances/outstanding/${inst}`]) await mgmt.write(handle, null);
});

// === Nits ===

test("a NaN float global refuses the capture", async () => {
  const mgmt = liveStore();
  const inst = await spawn(mgmt, "turn-nan.wasm");
  await turnWhen(mgmt, inst, "held/c", statusIs("idle"));
  const refused = await refusal(mgmt.write(`instances/outstanding/${inst}/checkpoints`, {}));
  assert.ok(refused instanceof StoreError && refused.code === status.CONFLICT, String(refused));
  assert.match(refused.message, /NaN/);
  await mgmt.write(`instances/outstanding/${inst}`, null);
});

test("an item is named by the bytes it was written with, whatever its buffer becomes", async () => {
  const archive = new Archive();
  const buffer = new Uint8Array(PAGE_SIZE);
  buffer[17] = 1;
  const written = archive.put("pages", buffer);
  buffer[17] = 9;
  const name = await written;
  assert.equal(await nameOf(archive.get("pages", name) as Uint8Array), name);
  const blobBuffer = new TextEncoder().encode("blob");
  const blobWritten = archive.put("blobs", blobBuffer);
  blobBuffer[0] = 0;
  const blobName = await blobWritten;
  assert.equal(await nameOf(archive.get("blobs", blobName) as Uint8Array), blobName);
});

test("all-zero bytes are found zero at any offset", () => {
  const bytes = new Uint8Array(PAGE_SIZE + 3);
  assert.ok(isZero(bytes.subarray(1, PAGE_SIZE + 1)));
  bytes[PAGE_SIZE] = 1;
  assert.ok(!isZero(bytes.subarray(1, PAGE_SIZE + 1)));
  assert.ok(!isZero(bytes.subarray(0, PAGE_SIZE + 1)));
  bytes.fill(0);
  bytes[8] = 1;
  assert.ok(!isZero(bytes.subarray(0, PAGE_SIZE)));
});

test("a deleted artifact blob is stored again by the next capture", async () => {
  const mgmt = liveStore();
  const inst = await spawn(mgmt, "turn-counter.wasm", ["100000", "600000", "3000"]);
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  const first = checkpointOf(await mgmt.write(`instances/outstanding/${inst}/checkpoints`, {}));
  const artifact = (
    (await mgmt.read(`checkpoints/${first}/blocks/${encodeComponent("held/c")}/artifact`)) as { path: string }
  ).path;
  await mgmt.write(`checkpoints/${first}`, null);
  await mgmt.write(artifact, null);
  const second = checkpointOf(await mgmt.write(`instances/outstanding/${inst}/checkpoints`, {}));
  assert.ok((await mgmt.read(artifact)) instanceof Uint8Array);
  assert.equal(
    ((await mgmt.read(`checkpoints/${second}/blocks/${encodeComponent("held/c")}/artifact`)) as { path: string }).path,
    artifact,
  );
  await mgmt.write(`instances/outstanding/${inst}`, null);
});

test("ids are canonical decimals up to the largest safe integer", () => {
  assert.equal(idOf("1000000000000000"), 1e15);
  assert.equal(idOf(String(Number.MAX_SAFE_INTEGER)), Number.MAX_SAFE_INTEGER);
  assert.equal(idOf("9007199254740992"), undefined);
  assert.equal(idOf("01"), undefined);
});

test("a step's budget is any positive i64, as natively", async () => {
  const mgmt = liveStore();
  const inst = await spawn(mgmt, "turn-counter.wasm", ["10000", "600000", "3000"]);
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  await mgmt.write(blockAt(inst, "held/c", "step"), { budget: new RawJson("9007199254740993") });
  assert.notEqual((await mgmt.read(blockAt(inst, "held/c", "turn")) as Record<string, unknown>)["stamp"], 3000);
  for (const budget of [new RawJson("9223372036854775808"), 0, -1]) {
    const refused = await refusal(mgmt.write(blockAt(inst, "held/c", "step"), { budget }));
    assert.ok(refused instanceof StoreError && refused.code === status.INVALID_ARGUMENT, String(refused));
  }
  await mgmt.write(`instances/outstanding/${inst}`, null);
});

// === Push wakeups (review N7) ===

/// Every `setTimeout` an instance arms while `during` runs, by its delay —
/// delegated to the real one, so nothing else changes.
async function timeoutsDuring(during: () => Promise<void>): Promise<number[]> {
  const real = globalThis.setTimeout;
  const delays: number[] = [];
  globalThis.setTimeout = ((handler: () => void, ms?: number) => {
    delays.push(ms ?? 0);
    return real(handler, ms);
  }) as typeof setTimeout;
  try {
    await during();
  } finally {
    globalThis.setTimeout = real;
  }
  return delays;
}

/// Wait without arming a timer (a test's own sleep would be counted).
async function idleFor(ms: number): Promise<void> {
  const until = performance.now() + ms;
  while (performance.now() < until) await new Promise((resolve) => setImmediate(resolve));
}

test("an idle instance waiting on its console wakes on the page's nudge, never polled", async () => {
  const page = new BrowserConsole();
  const mgmt = liveStore({
    console: (_key, wake) =>
      new GuestConsole(page.attach(wake), (message) => {
        if (message.type === "console-err") page.receiveErr(message.bytes);
      }),
  });
  const inst = await spawn(mgmt, "turn-sleeper.wasm");
  await turnWhen(mgmt, inst, "held/c", statusIs("idle"));
  // Idle on the console alone, with nothing due: it sleeps, arming no
  // timer (a poll would arm one every 20 ms).
  const armed = await timeoutsDuring(() => idleFor(150));
  assert.deepEqual(armed, []);
  assert.equal(await turns(mgmt, inst), 1);
  // Input: the page nudges, and the Block wakes in the turn that finishes.
  const typed = performance.now();
  await page.write("x\n");
  const finished = await mgmt.read(`instances/outstanding/${inst}/wait`);
  assert.deepEqual(finished, { name: "c", state: "stopped", code: 0 });
  assert.ok(performance.now() - typed < 1000);
  assert.equal(await turns(mgmt, inst), 2);
});

test("an idle instance waiting on its console twice is woken twice: each nudge re-arms the next", async () => {
  const page = new BrowserConsole();
  const mgmt = liveStore({
    console: (_key, wake) =>
      new GuestConsole(page.attach(wake), (message) => {
        if (message.type === "console-err") page.receiveErr(message.bytes);
      }),
  });
  const inst = await spawn(mgmt, "turn-sleeper-twice.wasm");
  await turnWhen(mgmt, inst, "held/c", statusIs("idle"));
  // Waiting (not about to look): the input reaches it only by a nudge.
  await idleFor(50);
  await page.write("x\n");
  // Woken, it reads the line and idles on its console again.
  await turnWhen(mgmt, inst, "held/c", (turn) => turn["turns"] === 2 && turn["status"] === "idle");
  const armed = await timeoutsDuring(() => idleFor(100));
  assert.deepEqual(armed, []);
  assert.equal(await turns(mgmt, inst), 2);
  // The second input wakes it too: the first nudge was re-armed.
  await page.write("y\n");
  const finished = await mgmt.read(`instances/outstanding/${inst}/wait`);
  assert.deepEqual(finished, { name: "c", state: "stopped", code: 0 });
  assert.equal(await turns(mgmt, inst), 3);
});

test("an idle instance waiting on its network wakes when the watch fires, never polled", async () => {
  const views: Views = new Map();
  const mgmt = liveStore({ network: memoryNetworks(views) });
  const artifact = await blob(mgmt, await fixture("turn-net-waiter.wasm"));
  const inst = instanceOf(await mgmt.write("instances", netDefinition(artifact)));
  await turnWhen(mgmt, inst, "held/c", statusIs("idle"));
  const armed = await timeoutsDuring(() => idleFor(150));
  assert.deepEqual(armed, []);
  assert.equal(await turns(mgmt, inst), 1);
  // A connection: the listener is ready, the routed watch fires, and the
  // Block wakes in the turn that finishes.
  views.get("held/c")?.write("tcp/connect", { to: "127.0.0.1:80" });
  const finished = await mgmt.read(`instances/outstanding/${inst}/wait`);
  assert.deepEqual(finished, { name: "c", state: "stopped", code: 0 });
  assert.equal(await turns(mgmt, inst), 2);
});

test("a spawn started held runs no turn until released, its breakpoints in force from the first", async () => {
  const mgmt = liveStore();
  const artifact = await blob(mgmt, await fixture("turn-counter.wasm"));
  const spawnHeld = (start: string): Promise<string> =>
    mgmt.write("instances", { definition: definition(artifact, ["3000"]), start });
  const inst = instanceOf(await spawnHeld("held"));
  await idleFor(50);
  assert.equal(await mgmt.read(`instances/outstanding/${inst}/paused`), true);
  const created = (await mgmt.read(blockAt(inst, "held/c", "turn"))) as Record<string, unknown>;
  assert.equal(created["status"], "created");
  assert.equal(created["turns"], 0);
  await mgmt.write(blockAt(inst, "held/c", "breakpoints"), { at: 1500 });
  await mgmt.write(`instances/outstanding/${inst}/paused`, false);
  const hit = await turnWhen(mgmt, inst, "held/c", (turn) => turn["hit"] !== undefined);
  assert.equal(hit["stamp"], 1500);
  await mgmt.write(blockAt(inst, "held/c", "turn"), { resume: true });
  assert.deepEqual(await mgmt.read(`instances/outstanding/${inst}/wait`), { name: "c", state: "stopped", code: 0 });
  // `start` is running or held.
  const bad = await refusal(spawnHeld("later"));
  assert.ok(bad instanceof StoreError && bad.code === status.INVALID_ARGUMENT, String(bad));
  assert.ok(String(bad).includes('not "later"'), String(bad));
  // A misspelt key is refused, never a running spawn.
  const misspelt = await refusal(
    mgmt.write("instances", { definition: definition(artifact, ["3000"]), strat: "held" }),
  );
  assert.ok(misspelt instanceof StoreError && misspelt.code === status.INVALID_ARGUMENT, String(misspelt));
  // A run-driven Block cannot be held: `conflict`, as natively.
  const probe = await blob(mgmt, await fixture("transcript-probe.wasm"));
  const runDriven = await refusal(
    mgmt.write("instances", { definition: definition(probe, []), start: "held" }),
  );
  assert.ok(runDriven instanceof StoreError && runDriven.code === status.CONFLICT, String(runDriven));
  assert.ok(String(runDriven).includes("run-driven"), String(runDriven));
});

test("a step after a running restore is its first turn, restore", async () => {
  const mgmt = liveStore({ record: true });
  const artifact = await blob(mgmt, await fixture("turn-counter.wasm"));
  const inst = instanceOf(await mgmt.write("instances", { definition: definition(artifact, ["3000"]), start: "held" }));
  await turnWhen(mgmt, inst, "held/c", statusIs("created"));
  await mgmt.write(blockAt(inst, "held/c", "step"), { budget: 1200 });
  const taken = await mgmt.write(`instances/outstanding/${inst}/checkpoints`, {});
  await mgmt.write(`instances/outstanding/${inst}`, null);
  const fork = instanceOf(await mgmt.write("instances", { from: { path: taken }, start: "held" }));
  for (const budget of [300, 200]) await mgmt.write(blockAt(fork, "held/c#2", "step"), { budget });
  const turn = (await mgmt.read(blockAt(fork, "held/c#2", "turn"))) as Record<string, unknown>;
  assert.equal(turn["stamp"], 1700);
  const reasons = (mgmt.transcript("held/c#2") ?? "")
    .split("\n")
    .filter((line) => line !== "")
    .map((line) => JSON.parse(line) as { op: string; woke?: { reason: string } })
    .filter((line) => line.op === "turn")
    .map((line) => line.woke?.reason);
  assert.deepEqual(reasons, ["restore", "step"]);
  await mgmt.write(`instances/outstanding/${fork}`, null);
});

test("a step of a spawn held from its start runs its first turn, start, under the step's budget", async () => {
  const mgmt = liveStore({ record: true });
  const artifact = await blob(mgmt, await fixture("turn-counter.wasm"));
  const inst = instanceOf(await mgmt.write("instances", { definition: definition(artifact, ["3000"]), start: "held" }));
  const created = await turnWhen(mgmt, inst, "held/c", statusIs("created"));
  assert.equal(created["turns"], 0);
  await mgmt.write(blockAt(inst, "held/c", "step"), { budget: 1200 });
  const first = (await mgmt.read(blockAt(inst, "held/c", "turn"))) as Record<string, unknown>;
  assert.equal(first["status"], "running");
  assert.equal(first["stamp"], 1200);
  assert.equal(first["turns"], 1);
  assert.equal(first["held"], true);
  // A continuation, by another step.
  await mgmt.write(blockAt(inst, "held/c", "step"), { budget: 300 });
  const second = (await mgmt.read(blockAt(inst, "held/c", "turn"))) as Record<string, unknown>;
  assert.equal(second["stamp"], 1500);
  // Released, it runs to its end: its first turn read its arguments.
  await mgmt.write(`instances/outstanding/${inst}/paused`, false);
  assert.deepEqual(await mgmt.read(`instances/outstanding/${inst}/wait`), { name: "c", state: "stopped", code: 0 });
  const turnLines = (mgmt.transcript("held/c") ?? "")
    .split("\n")
    .filter((line) => line !== "")
    .map((line) => JSON.parse(line) as { op: string; budget?: number; woke?: { reason: string } })
    .filter((line) => line.op === "turn")
    .slice(0, 2)
    .map((line) => [line.woke?.reason, line.budget]);
  assert.deepEqual(turnLines, [
    ["start", 1200],
    ["step", 300],
  ]);
});
