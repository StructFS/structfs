// Breakpoints and steps in any unit on instances (spec 16, *Breakpoints*,
// *Controlling turns*, *The `time` unit*), against `turn-counter-units` and
// `turn-counter` — the browser counterparts of featherweight-runtime's
// tests 35–38, 42 and 44–49, named after their spec numbers — and test 39's
// cross-host half: this host records the units counter's run byte for byte
// as the native runtime recorded `turns-units-recorded.jsonl`.

import assert from "node:assert/strict";
import { after, test } from "node:test";

import { ManagementStore } from "../manage.ts";
import { encodeComponent as encodeKey } from "../namecode.ts";
import { decodeValueJson, encodeValueJson } from "../value-json.ts";
import { status, StoreError, type StoreValue } from "../structfs-host.ts";
import { fromJsonl, operations } from "../transcript.ts";
import {
  blob,
  blockAt,
  checkpointOf,
  closeAll,
  definition,
  exportUnits,
  fixture,
  instanceOf,
  opened,
  QuietConsole,
  recordUnits,
  SEED,
  seededStore,
  statusIs,
  turnWhen,
  unitsAnswers,
} from "./checkpoint-export.ts";

after(closeAll);

const KEY = "held/c";
const sleep = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

const isError = (code: number, message?: RegExp) => (error: unknown) =>
  error instanceof StoreError && error.code === code && (message === undefined || message.test(error.message));

/// Spawn the units counter (`turn-counter-units`) in `mgmt`, counting to
/// `args[0]`: its handle id.
async function spawnUnits(mgmt: ManagementStore, args: string[] = ["100000", "10"], wasm = "turn-counter-units.wasm") {
  return instanceOf(await mgmt.write("instances", definition(await blob(mgmt, await fixture(wasm)), args)));
}

/// `spawnUnits`, started held: no turn runs until `paused` is released,
/// so what is set first is in force from its first turn.
async function spawnHeld(mgmt: ManagementStore, args: string[], wasm: string) {
  const artifact = await blob(mgmt, await fixture(wasm));
  return instanceOf(await mgmt.write("instances", { definition: definition(artifact, args), start: "held" }));
}

const turnOf = async (mgmt: ManagementStore, inst: number, key = KEY): Promise<Record<string, unknown>> =>
  (await mgmt.read(blockAt(inst, key, "turn"))) as Record<string, unknown>;

const counter = (turn: Record<string, unknown>, unit: string): bigint => {
  const stamp = turn["stamp"] as Record<string, unknown> | number | undefined;
  const value = typeof stamp === "object" ? stamp[unit] : stamp;
  return BigInt(value as number);
};

const heldOrDone = (turn: Record<string, unknown>): boolean => turn["held"] === true || turn["status"] === "finished";

/// The operations of a recording (repeat lines expanded), turn and
/// turned lines left out: what a breakpoint must not change.
const entriesOf = (jsonl: string): string[] =>
  Array.from(operations(fromJsonl(jsonl)), ({ entry }) => entry as unknown as Record<string, unknown>)
    .filter((line) => line["op"] === "read" || line["op"] === "write")
    .map((line) => JSON.stringify({ ...line, advance_ns: undefined }, (_, v: unknown) => (typeof v === "bigint" ? String(v) : v)));

/// The turn lines of a recording, in order.
const turnLines = (jsonl: string): Record<string, unknown>[] =>
  fromJsonl(jsonl)
    .map((line) => line as unknown as Record<string, unknown>)
    .filter((line) => line["op"] === "turn");

/// A straight recorded run of the units counter to 12000 ticks.
async function straightUnits(): Promise<string> {
  const mgmt = seededStore(SEED, { record: true });
  const inst = await spawnUnits(mgmt, ["12000", "10"]);
  await mgmt.read(`instances/outstanding/${inst}/wait`);
  const jsonl = mgmt.transcript(KEY) ?? "";
  mgmt.close();
  return jsonl;
}

// === 35. A breakpoint set while held stops the Block there ===

test("35. a breakpoint set while held stops the Block there", async () => {
  const mgmt = seededStore(SEED, { record: true });
  const inst = await spawnUnits(mgmt, ["12000", "10"]);
  const at = `instances/outstanding/${inst}`;
  await mgmt.write(`${at}/paused`, true);
  const before = await turnOf(mgmt, inst);
  // A working Request waits in the mailbox while held; the breakpoint
  // write answers at once.
  let served = false;
  const request = mgmt.read(`${at}/store/count`).then((count) => {
    served = true;
    return count;
  });
  const beats = counter(before, "beats") + 777n;
  const ticks = counter(before, "ticks") + 1500n;
  assert.equal(await mgmt.write(blockAt(inst, KEY, "breakpoints"), { unit: "beats", at: Number(beats) }), `${blockAt(inst, KEY, "breakpoints")}/0`);
  assert.equal(await mgmt.write(blockAt(inst, KEY, "breakpoints"), { at: Number(ticks) }), `${blockAt(inst, KEY, "breakpoints")}/1`);
  assert.deepEqual(await mgmt.read(blockAt(inst, KEY, "breakpoints/1")), { at: Number(ticks), unit: "ticks" });
  await sleep(20);
  assert.equal(served, false);
  // Refusals: passed, undeclared, `time`'s step, shapes, ids.
  await assert.rejects(
    mgmt.write(blockAt(inst, KEY, "breakpoints"), { at: Number(counter(before, "ticks")) }),
    isError(status.CONFLICT, /already passed: the block's counter in ticks is/),
  );
  await assert.rejects(mgmt.write(blockAt(inst, KEY, "breakpoints"), { unit: "bars", at: 1 }), isError(status.INVALID_ARGUMENT, /declares no unit 'bars'/));
  await assert.rejects(mgmt.write(blockAt(inst, KEY, "breakpoints"), { at: -1 }), isError(status.INVALID_ARGUMENT));
  await assert.rejects(mgmt.write(blockAt(inst, KEY, "breakpoints"), { at: 1, when: 2 }), isError(status.INVALID_ARGUMENT));
  await assert.rejects(mgmt.write(blockAt(inst, KEY, "breakpoints/0"), { at: 5 }), isError(status.CONFLICT, /immutable/));
  await assert.rejects(mgmt.write(blockAt(inst, KEY, "breakpoints/9"), { at: 5 }), isError(status.NOT_FOUND));
  await assert.rejects(mgmt.write(blockAt(inst, KEY, "breakpoints/9"), null), isError(status.NOT_FOUND));
  // Released: the first reached stops it exactly; the other stays listed.
  await mgmt.write(`${at}/paused`, false);
  const stopped = await turnWhen(mgmt, inst, KEY, (turn) => turn["held"] === true);
  assert.equal(stopped["status"], "stopped");
  const reached = counter(stopped, "beats");
  assert.ok(reached >= beats && reached < beats + 5n, `beats ${reached}, at ${beats}`);
  assert.deepEqual(stopped["hit"], [{ at: Number(beats), id: "0", unit: "beats" }]);
  assert.deepEqual(Object.keys((await mgmt.read(blockAt(inst, KEY, "breakpoints"))) as object), ["1"]);
  // A further pause and release leave it stopped: only resume releases it.
  await mgmt.write(`${at}/paused`, true);
  await mgmt.write(`${at}/paused`, false);
  await sleep(20);
  assert.equal((await turnOf(mgmt, inst))["status"], "stopped");
  const lines = turnLines(mgmt.transcript(KEY) ?? "");
  const trimmed = lines[lines.length - 1] as Record<string, unknown>;
  assert.ok((trimmed["limits"] as Record<string, unknown>)["beats"] !== undefined, JSON.stringify(trimmed));
  await mgmt.write(blockAt(inst, KEY, "turn"), { resume: true });
  // The second stops it at its tick, exactly; the rest of the first's
  // trimmed turn ran first, as a continuation.
  const second = await turnWhen(mgmt, inst, KEY, (turn) => turn["held"] === true || turn["status"] === "finished");
  assert.equal(counter(second, "ticks"), ticks);
  assert.deepEqual(second["hit"], [{ at: Number(ticks), id: "1", unit: "ticks" }]);
  const rest = turnLines(mgmt.transcript(KEY) ?? "")[lines.length] as Record<string, unknown>;
  assert.deepEqual(rest["woke"], { reason: "budget" });
  assert.ok(BigInt(rest["budget"] as number) < 1000n, JSON.stringify(rest));
  // Null deletes one, and the collection.
  await mgmt.write(blockAt(inst, KEY, "breakpoints"), { at: Number(ticks) + 50 });
  await mgmt.write(blockAt(inst, KEY, "breakpoints"), { at: Number(ticks) + 60 });
  await mgmt.write(blockAt(inst, KEY, "breakpoints/2"), null);
  assert.deepEqual(Object.keys((await mgmt.read(blockAt(inst, KEY, "breakpoints"))) as object), ["3"]);
  await mgmt.write(blockAt(inst, KEY, "breakpoints"), null);
  assert.deepEqual(await mgmt.read(blockAt(inst, KEY, "breakpoints")), {});
  // At most 64.
  for (let i = 0; i < 64; i += 1) await mgmt.write(blockAt(inst, KEY, "breakpoints"), { at: 10 ** 9 + i });
  await assert.rejects(mgmt.write(blockAt(inst, KEY, "breakpoints"), { at: 2 * 10 ** 9 }), isError(status.RESOURCE_LIMIT));
  await mgmt.write(blockAt(inst, KEY, "breakpoints"), null);
  await mgmt.write(blockAt(inst, KEY, "turn"), { resume: true });
  await request;
  await mgmt.read(`${at}/wait`);
  assert.ok(served);
  // The run with breakpoints recorded the same operations, at the same
  // stamps, as the run without them, in more turns (the Request it served
  // aside).
  const working = (line: string): boolean => !line.includes("iso/server/re");
  assert.deepEqual(entriesOf(mgmt.transcript(KEY) ?? "").filter(working), entriesOf(await straightUnits()).filter(working));
  mgmt.close();
});

test("35. a step in another unit cut short by a breakpoint owes no rest; an empty rest runs nothing", async () => {
  const mgmt = seededStore(SEED, { record: true });
  const inst = await spawnUnits(mgmt, ["12000", "10"]);
  const at = `instances/outstanding/${inst}`;
  await mgmt.write(`${at}/paused`, true);
  const now = await turnOf(mgmt, inst);
  const beats = counter(now, "beats") + 100n;
  await mgmt.write(blockAt(inst, KEY, "breakpoints"), { unit: "beats", at: Number(beats) });
  await mgmt.write(blockAt(inst, KEY, "step"), { budget: 400, unit: "beats" });
  const stepped = await turnOf(mgmt, inst);
  assert.equal(stepped["status"], "stopped");
  assert.ok(counter(stepped, "beats") >= beats && counter(stepped, "beats") < beats + 5n);
  // A step in `time`, or an undeclared unit, is `invalid_argument`.
  await assert.rejects(mgmt.write(blockAt(inst, KEY, "step"), { budget: 5, unit: "time" }), isError(status.INVALID_ARGUMENT, /never a budget/));
  await assert.rejects(mgmt.write(blockAt(inst, KEY, "step"), { budget: 5, unit: "bars" }), isError(status.INVALID_ARGUMENT, /declares no unit/));
  const count = turnLines(mgmt.transcript(KEY) ?? "").length;
  await mgmt.write(`${at}/paused`, false);
  await mgmt.write(blockAt(inst, KEY, "turn"), { resume: true });
  await turnWhen(mgmt, inst, KEY, (turn) => (turn["turns"] as number) > count + 1);
  await mgmt.write(`${at}/paused`, true);
  // No rest of the step ran: the next turn after it is a whole quantum.
  const next = turnLines(mgmt.transcript(KEY) ?? "")[count] as Record<string, unknown>;
  assert.equal(next["budget"], 1000);
  assert.equal(next["limits"], undefined);
  mgmt.close();
});

test("35. a breakpoint where the untrimmed turn would have ended owes an empty rest", async () => {
  // Placed by a step (not by how many turns a release lets run): at 2000
  // ticks, its next quantum turn ends at 3000, below the idle at 5000.
  const mgmt = seededStore(SEED, { record: true });
  const inst = await spawnUnits(mgmt, ["12000", "10"]);
  const at = `instances/outstanding/${inst}`;
  await mgmt.write(`${at}/paused`, true);
  const now = await turnOf(mgmt, inst);
  assert.ok(counter(now, "ticks") < 2000n);
  await mgmt.write(blockAt(inst, KEY, "step"), { budget: Number(2000n - counter(now, "ticks")) });
  await mgmt.write(blockAt(inst, KEY, "breakpoints"), { at: 3000 });
  const lines = turnLines(mgmt.transcript(KEY) ?? "").length;
  await mgmt.write(`${at}/paused`, false);
  const hit = await turnWhen(mgmt, inst, KEY, (turn) => turn["held"] === true);
  assert.equal(counter(hit, "ticks"), 3000n, JSON.stringify(hit));
  const capture = await mgmt.read(await mgmt.write(`${at}/checkpoints`, {}));
  const entry = ((capture as Record<string, unknown>)["blocks"] as Record<string, Record<string, unknown>>)[KEY];
  assert.equal(entry?.["remainder"], undefined);
  await mgmt.write(blockAt(inst, KEY, "turn"), { resume: true });
  await turnWhen(mgmt, inst, KEY, (turn) => (turn["turns"] as number) > (hit["turns"] as number));
  const after = turnLines(mgmt.transcript(KEY) ?? "")[lines + 1] as Record<string, unknown>;
  assert.deepEqual([after["budget"], after["woke"]], [1000, { reason: "budget" }]);
  mgmt.close();
});

// === 36. The first of two breakpoints in different units stops the Block ===

test("36. the first of two breakpoints in different units stops the Block, or both together", async () => {
  for (const [ticksAhead, beatsAhead, first] of [
    [300n, 1000n, "ticks"],
    [3000n, 50n, "beats"],
  ] as [bigint, bigint, string][]) {
    const mgmt = seededStore(SEED, { record: true });
    const inst = await spawnUnits(mgmt, ["12000", "10"]);
    await mgmt.write(`instances/outstanding/${inst}/paused`, true);
    const now = await turnOf(mgmt, inst);
    const ticks = counter(now, "ticks") + ticksAhead;
    const beats = counter(now, "beats") + beatsAhead;
    await mgmt.write(blockAt(inst, KEY, "breakpoints"), { at: Number(ticks) });
    await mgmt.write(blockAt(inst, KEY, "breakpoints"), { unit: "beats", at: Number(beats) });
    await mgmt.write(`instances/outstanding/${inst}/paused`, false);
    const stopped = await turnWhen(mgmt, inst, KEY, (turn) => turn["held"] === true);
    assert.equal(((stopped["hit"] as Record<string, unknown>[])[0] as Record<string, unknown>)["unit"], first);
    assert.equal(Object.keys((await mgmt.read(blockAt(inst, KEY, "breakpoints"))) as object).length, 1);
    // The trimmed turn line records the budget and the `beats` limit.
    const line = turnLines(mgmt.transcript(KEY) ?? "").pop() as Record<string, unknown>;
    assert.ok(line["limits"] !== undefined && (line["budget"] as number) <= 1000, JSON.stringify(line));
    mgmt.close();
  }
  // Both on one stopping point: hit together.
  const mgmt = seededStore();
  const inst = await spawnUnits(mgmt, ["12000", "10"]);
  await mgmt.write(`instances/outstanding/${inst}/paused`, true);
  await mgmt.write(blockAt(inst, KEY, "step"), { budget: 1 });
  const now = await turnOf(mgmt, inst);
  // At a multiple of 3 ticks the Block gains 5 beats.
  const ticks = ((counter(now, "ticks") / 3n) + 3n) * 3n;
  const beats = counter(now, "beats") + 5n * ((ticks - counter(now, "ticks") + (counter(now, "ticks") % 3n)) / 3n);
  await mgmt.write(blockAt(inst, KEY, "breakpoints"), { at: Number(ticks) });
  await mgmt.write(blockAt(inst, KEY, "breakpoints"), { unit: "beats", at: Number(beats) });
  await mgmt.write(`instances/outstanding/${inst}/paused`, false);
  const stopped = await turnWhen(mgmt, inst, KEY, (turn) => turn["held"] === true);
  assert.deepEqual(
    (stopped["hit"] as Record<string, unknown>[]).map((hit) => hit["unit"]),
    ["ticks", "beats"],
    JSON.stringify(stopped),
  );
  mgmt.close();
});

// === 38. A checkpoint carries breakpoints ===

/// A deep copy of a Value, its number kinds and byte strings kept.
const structuredClone = (value: StoreValue): StoreValue => decodeValueJson(encodeValueJson(value)) as StoreValue;

const entryOf = (value: StoreValue, key = KEY): Record<string, unknown> =>
  ((value as Record<string, unknown>)["blocks"] as Record<string, Record<string, unknown>>)[key] as Record<string, unknown>;

test("38. a checkpoint carries breakpoints, a hit and the rest it owes", async () => {
  const mgmt = seededStore(SEED, { record: true });
  const inst = await spawnUnits(mgmt, ["12000", "10"]);
  const at = `instances/outstanding/${inst}`;
  await mgmt.write(`${at}/paused`, true);
  const now = await turnOf(mgmt, inst);
  const beats = counter(now, "beats") + 777n;
  await mgmt.write(blockAt(inst, KEY, "breakpoints"), { at: 11000 });
  await mgmt.write(blockAt(inst, KEY, "breakpoints"), { unit: "beats", at: Number(beats) });
  // With breakpoints set: the same ids, in force; the fork mints past
  // `next`, and deleting one there leaves the original's alone.
  const set = await mgmt.read(await mgmt.write(`${at}/checkpoints`, {}));
  assert.deepEqual(entryOf(set)["breakpoints"], {
    next: 2,
    set: { "0": { at: 11000, unit: "ticks" }, "1": { at: Number(beats), unit: "beats" } },
  });
  assert.deepEqual(entryOf(set)["units"], ["ticks", "beats"]);
  const fork = instanceOf(await mgmt.write("instances", { from: { path: "checkpoints/0" }, start: "held" }));
  assert.deepEqual(Object.keys((await mgmt.read(blockAt(fork, `${KEY}#2`, "breakpoints"))) as object), ["0", "1"]);
  assert.equal(await mgmt.write(blockAt(fork, `${KEY}#2`, "breakpoints"), { at: 11500 }), `${blockAt(fork, `${KEY}#2`, "breakpoints")}/2`);
  await mgmt.write(blockAt(fork, `${KEY}#2`, "breakpoints/0"), null);
  assert.deepEqual(Object.keys((await mgmt.read(blockAt(inst, KEY, "breakpoints"))) as object), ["0", "1"]);
  await mgmt.write(`instances/outstanding/${fork}`, null);
  // Stopped at a hit that trimmed its turn: `hit`, and the rest it owes
  // as `remainder`; the fork holds its stop hold from instantiation, and
  // its first turn after its release is that rest.
  await mgmt.write(`${at}/paused`, false);
  await turnWhen(mgmt, inst, KEY, (turn) => turn["held"] === true);
  const stopped = await mgmt.read(await mgmt.write(`${at}/checkpoints`, {}));
  const entry = entryOf(stopped);
  assert.equal(entry["status"], "stopped");
  assert.deepEqual((entry["breakpoints"] as Record<string, unknown>)["hit"], [{ at: Number(beats), id: "1", unit: "beats" }]);
  // The quantum turn the `beats` breakpoint trimmed had no limits of its
  // own: its rest is a budget alone.
  const remainder = entry["remainder"] as number;
  assert.ok(remainder > 0 && remainder < 1000, JSON.stringify(entry["remainder"]));
  const held = instanceOf(await mgmt.write("instances", { from: { path: "checkpoints/1" }, start: "held" }));
  const forked = await turnOf(mgmt, held, `${KEY}#3`);
  assert.equal(forked["status"], "stopped");
  assert.deepEqual(forked["hit"], [{ at: Number(beats), id: "1", unit: "beats" }]);
  await mgmt.write(`instances/outstanding/${held}/paused`, false);
  await sleep(20);
  assert.equal((await turnOf(mgmt, held, `${KEY}#3`))["turns"], forked["turns"], "held by its stop hold");
  await mgmt.write(blockAt(held, `${KEY}#3`, "turn"), { resume: true });
  await turnWhen(mgmt, held, `${KEY}#3`, (turn) => (turn["turns"] as number) > (forked["turns"] as number));
  const first = turnLines(mgmt.transcript(`${KEY}#3`) ?? "")[0] as Record<string, unknown>;
  assert.deepEqual([first["budget"], first["limits"], first["woke"]], [remainder, undefined, { reason: "budget" }]);
  // Imports are checked: an undeclared unit, `time` in a live checkpoint,
  // one in force at or below the stamp, a remainder's limit on the
  // primary or of 0, and `unit` not `units[0]` are `invalid_argument`; a
  // remainder map imports.
  const edits: [string, (entry: Record<string, unknown>) => void][] = [
    ["undeclared", (e) => ((e["breakpoints"] as Record<string, Record<string, unknown>>)["set"] = { "0": { at: 10 ** 9, unit: "bars" } })],
    ["passed", (e) => ((e["breakpoints"] as Record<string, Record<string, unknown>>)["set"] = { "0": { at: 1, unit: "ticks" } })],
    ["primary limit", (e) => (e["remainder"] = { budget: 5, limits: { ticks: 3 } })],
    ["zero limit", (e) => (e["remainder"] = { budget: 5, limits: { beats: 0 } })],
    ["unit", (e) => (e["unit"] = "beats")],
    ["stamp", (e) => (e["stamp"] = 5)],
  ];
  for (const [what, edit] of edits) {
    const copy = structuredClone(stopped) as Record<string, unknown>;
    edit(entryOf(copy as StoreValue));
    await assert.rejects(mgmt.write("checkpoints", copy as StoreValue), isError(status.INVALID_ARGUMENT), what);
  }
  const live = structuredClone(stopped) as Record<string, unknown>;
  live["determinism"] = { mode: "live" };
  (entryOf(live as StoreValue)["breakpoints"] as Record<string, unknown>)["set"] = { "5": { at: 10 ** 12, unit: "time" } };
  (entryOf(live as StoreValue)["breakpoints"] as Record<string, unknown>)["next"] = 6;
  await assert.rejects(mgmt.write("checkpoints", live as StoreValue), isError(status.INVALID_ARGUMENT));
  const mapped = structuredClone(stopped) as Record<string, unknown>;
  entryOf(mapped as StoreValue)["remainder"] = { budget: 77, limits: { beats: 55 } };
  const imported = await mgmt.write("checkpoints", mapped as StoreValue);
  const restored = instanceOf(await mgmt.write("instances", { from: { path: imported }, start: "held" }));
  await mgmt.write(`instances/outstanding/${restored}/paused`, false);
  await mgmt.write(blockAt(restored, `${KEY}#4`, "turn"), { resume: true });
  await turnWhen(mgmt, restored, `${KEY}#4`, (turn) => (turn["turns"] as number) > (forked["turns"] as number));
  const rest = turnLines(mgmt.transcript(`${KEY}#4`) ?? "")[0] as Record<string, unknown>;
  assert.deepEqual([rest["budget"], rest["limits"]], [77, { beats: 55 }]);
  mgmt.close();
});

test("an idle return ends a rest owed", async () => {
  const mgmt = seededStore(SEED, { record: true });
  const inst = await spawnUnits(mgmt, ["12000", "10"]);
  const at = `instances/outstanding/${inst}`;
  await mgmt.write(`${at}/paused`, true);
  // At 4600 ticks, a quantum turn trimmed by a breakpoint at 7830 beats
  // (reached at 4698) owes a rest of 902; a step of 400 returns idle at
  // 5000, having spent 302 of it.
  const now = await turnOf(mgmt, inst);
  assert.ok(counter(now, "ticks") < 4600n);
  await mgmt.write(blockAt(inst, KEY, "step"), { budget: Number(4600n - counter(now, "ticks")) });
  await mgmt.write(blockAt(inst, KEY, "breakpoints"), { unit: "beats", at: 7830 });
  await mgmt.write(`${at}/paused`, false);
  await turnWhen(mgmt, inst, KEY, (turn) => turn["held"] === true);
  const owed = entryOf(await mgmt.read(await mgmt.write(`${at}/checkpoints`, {})));
  assert.equal(owed["remainder"], 902);
  await mgmt.write(blockAt(inst, KEY, "step"), { budget: 400 });
  const idle = await turnOf(mgmt, inst);
  assert.equal(idle["status"], "idle");
  assert.equal(entryOf(await mgmt.read(await mgmt.write(`${at}/checkpoints`, {})))["remainder"], undefined);
  const count = turnLines(mgmt.transcript(KEY) ?? "").length;
  await mgmt.write(blockAt(inst, KEY, "turn"), { resume: true });
  await turnWhen(mgmt, inst, KEY, (turn) => (turn["turns"] as number) > (idle["turns"] as number));
  const wake = turnLines(mgmt.transcript(KEY) ?? "")[count] as Record<string, unknown>;
  assert.deepEqual([wake["budget"], (wake["woke"] as Record<string, unknown>)["reason"]], [1000, "wake"]);
  mgmt.close();
});

// === 44. A breakpoint written mid-turn takes effect at the boundary ===

test("44. a breakpoint the Block writes on itself mid-turn takes effect when its turn returns", async () => {
  const mgmt = seededStore(SEED, { record: true });
  const inst = await spawnUnits(mgmt, ["12000", "10"]);
  const at = `instances/outstanding/${inst}`;
  await mgmt.write(`${at}/paused`, true);
  const instance = mgmt.instance(inst) as unknown as { built: { store: { read: (path: string) => unknown } } };
  const view = mgmt.guestView(inst);
  const store = instance.built.store;
  const read = store.read.bind(store);
  // The Block's own write, made from inside a turn (at its clock read):
  // one ahead of where it stands, and one it passes before the turn ends.
  const written: (string | undefined)[] = [];
  let armed = true;
  store.read = (path: string) => {
    if (armed && path === "iso/time/monotonic") {
      armed = false;
      const now = (instance as unknown as { stamp: Record<string, bigint> }).stamp;
      written.push(view.write(`instances/self/blocks/${encodeKey(KEY)}/breakpoints`, { at: Number(now["ticks"]) + 2000 }) as string);
      written.push(view.write(`instances/self/blocks/${encodeKey(KEY)}/breakpoints`, { at: Number(now["ticks"]) + 1 }) as string);
      // Pending until the boundary, listed from the write on, and read
      // consistent (spec 16 test 49): each listed id reads back.
      const listing = view.read(`instances/self/blocks/${encodeKey(KEY)}/breakpoints`) as Record<string, { path: string }>;
      pending.push(Object.keys(listing));
      for (const [id, link] of Object.entries(listing)) {
        const back = view.read(`instances/self/blocks/${encodeKey(KEY)}/breakpoints/${id}`) as Record<string, unknown>;
        pending.push([link.path, back["unit"], view.read(`instances/self/blocks/${encodeKey(KEY)}/breakpoints/${id}/at`) === back["at"]]);
      }
    }
    return read(path);
  };
  const pending: unknown[] = [];
  await mgmt.write(`${at}/paused`, false);
  const stopped = await turnWhen(mgmt, inst, KEY, (turn) => turn["held"] === true);
  assert.equal(written.length, 2);
  const listed = `instances/outstanding/${inst}/blocks/${encodeKey(KEY)}/breakpoints`;
  assert.deepEqual(pending, [["0", "1"], [`${listed}/0`, "ticks", true], [`${listed}/1`, "ticks", true]]);
  // The second was passed by the turn in flight: missed, with the counter
  // it was missed at; the first stops the next turn exactly.
  const missed = stopped["missed"] as Record<string, unknown>[];
  assert.equal(missed.length, 1);
  assert.equal(missed[0]?.["id"], "1");
  assert.ok((missed[0]?.["stamp"] as number) > (missed[0]?.["at"] as number) - 1);
  assert.deepEqual((stopped["hit"] as Record<string, unknown>[]).map((hit) => hit["id"]), ["0"]);
  assert.equal(counter(stopped, "ticks"), BigInt((stopped["hit"] as Record<string, number>[])[0]?.["at"] as number));
  // Released, `missed` goes.
  await mgmt.write(blockAt(inst, KEY, "turn"), { resume: true });
  await turnWhen(mgmt, inst, KEY, (turn) => turn["missed"] === undefined);
  mgmt.close();
});

// === 45. A breakpoint reached on an idle return holds the Block idle ===

test("45. a breakpoint reached on an idle return holds the Block idle; on a 3 one stop hold; on a 2 dropped", async () => {
  // Idle: the counter idles at 5000 ticks.
  const mgmt = seededStore(SEED, { record: true });
  const inst = await spawnUnits(mgmt, ["12000", "10"]);
  const at = `instances/outstanding/${inst}`;
  await mgmt.write(`${at}/paused`, true);
  await mgmt.write(blockAt(inst, KEY, "breakpoints"), { at: 5000 });
  await mgmt.write(`${at}/paused`, false);
  const idle = await turnWhen(mgmt, inst, KEY, (turn) => turn["held"] === true);
  assert.equal(idle["status"], "idle");
  assert.ok(idle["wake"] !== undefined);
  assert.deepEqual(idle["hit"], [{ at: 5000, id: "0", unit: "ticks" }]);
  const count = turnLines(mgmt.transcript(KEY) ?? "").length;
  await sleep(30);
  assert.equal(turnLines(mgmt.transcript(KEY) ?? "").length, count, "its wake set is unarmed while held");
  await mgmt.write(blockAt(inst, KEY, "turn"), { resume: true });
  await turnWhen(mgmt, inst, KEY, (turn) => (turn["turns"] as number) > (idle["turns"] as number));
  const wake = turnLines(mgmt.transcript(KEY) ?? "")[count] as Record<string, unknown>;
  assert.equal((wake["woke"] as Record<string, unknown>)["reason"], "wake");
  mgmt.close();
  // Where the Block returns 3 of its own: one stop hold, `hit` listed.
  const stops = seededStore();
  const own = await spawnUnits(stops, ["12000", "10"]);
  await stops.write(`instances/outstanding/${own}/paused`, true);
  const working = stops.write(`instances/outstanding/${own}/store/break`, { at: 3000 });
  await stops.write(blockAt(own, KEY, "breakpoints"), { at: 3000 });
  await stops.write(`instances/outstanding/${own}/paused`, false);
  await working;
  const stopped = await turnWhen(stops, own, KEY, (turn) => turn["held"] === true);
  assert.equal(stopped["status"], "stopped");
  assert.equal(counter(stopped, "ticks"), 3000n);
  assert.deepEqual(stopped["hit"], [{ at: 3000, id: "0", unit: "ticks" }]);
  await stops.write(blockAt(own, KEY, "turn"), { resume: true });
  await turnWhen(stops, own, KEY, (turn) => turn["held"] === false && turn["hit"] === undefined);
  stops.close();
  // Where it finishes: dropped.
  const ends = seededStore();
  const done = await spawnUnits(ends, ["3000", "10"]);
  await ends.write(`instances/outstanding/${done}/paused`, true);
  await ends.write(blockAt(done, KEY, "breakpoints"), { at: 3000 });
  await ends.write(`instances/outstanding/${done}/paused`, false);
  await ends.read(`instances/outstanding/${done}/wait`);
  const finished = await turnOf(ends, done);
  assert.equal(finished["status"], "finished");
  assert.equal(finished["hit"], undefined);
  ends.close();
});

// === 37 and 46. The `time` unit ===

test("37. a time breakpoint inside an idle stretch holds the Block idle there, and its release wakes it as the straight run", async () => {
  const straight = seededStore(SEED, { record: true });
  const plain = await spawnUnits(straight, ["12000", "10"], "turn-counter.wasm");
  await straight.read(`instances/outstanding/${plain}/wait`);
  const expected = straight.transcript(KEY) ?? "";
  straight.close();
  const mgmt = seededStore(SEED, { record: true });
  // Held from the start: the 9 ms idle stretch (which a Seeded clock
  // moves through by the wall time waited) begins only once the
  // breakpoint is in force, however long this thread takes to set it.
  const inst = await spawnHeld(mgmt, ["12000", "10"], "turn-counter.wasm");
  const at = `instances/outstanding/${inst}`;
  // Inside the first idle stretch: the clock is 1 ms at the idle return
  // at 5000 ticks, its deadline 10 ms.
  await mgmt.write(blockAt(inst, KEY, "breakpoints"), { unit: "time", at: 5_000_000 });
  await mgmt.write(`${at}/paused`, false);
  const held = await turnWhen(mgmt, inst, KEY, (turn) => turn["held"] === true);
  assert.equal(held["status"], "idle");
  assert.equal(held["time"], 5_000_000, JSON.stringify(held));
  assert.deepEqual(held["hit"], [{ at: 5_000_000, id: "0", unit: "time" }]);
  // A checkpoint there holds the pending advance.
  const value = await mgmt.read(await mgmt.write(`${at}/checkpoints`, {}));
  const sources = (entryOf(value)["iso"] as Record<string, Record<string, unknown>>)["sources"];
  assert.equal(sources?.["advance_ns"], 4_000_000);
  await mgmt.write(blockAt(inst, KEY, "turn"), { resume: true });
  await mgmt.read(`${at}/wait`);
  // The same transcript as the run without it: a time breakpoint trims
  // nothing, and the wake turn carries the whole stretch's advance.
  assert.equal(mgmt.transcript(KEY), expected);
  // Under Live, a time breakpoint is `conflict`.
  const live = opened(new ManagementStore({ console: () => new QuietConsole() }));
  const plainLive = await spawnUnits(live, ["12000", "10"], "turn-counter.wasm");
  await assert.rejects(
    live.write(blockAt(plainLive, KEY, "breakpoints"), { unit: "time", at: 5 }),
    isError(status.CONFLICT, /the time unit needs a virtual clock/),
  );
  live.close();
  mgmt.close();
});

test("46. a time breakpoint passed by a turn's own clock reads is hit at the boundary ending it", async () => {
  // The counter reads its clock only as it goes idle (at 5000 ticks); the
  // units counter also after each multiple of 500 ticks.
  for (const [stepTo, expect, wasm] of [
    [4999n, "idle", "turn-counter.wasm"],
    [1499n, "stopped", "turn-counter-units.wasm"],
  ] as [bigint, string, string][]) {
    const mgmt = seededStore();
    const inst = await spawnUnits(mgmt, ["12000", "10"], wasm);
    const at = `instances/outstanding/${inst}`;
    await mgmt.write(`${at}/paused`, true);
    const now = await turnOf(mgmt, inst);
    await mgmt.write(blockAt(inst, KEY, "step"), { budget: Number(stepTo - counter(now, "ticks")) });
    const before = await turnOf(mgmt, inst);
    // The next turn reads the clock (at 5000 ticks, or at 1500): it
    // passes one tick past where the Block stands.
    await mgmt.write(blockAt(inst, KEY, "breakpoints"), { unit: "time", at: (before["time"] as number) + 1_000_000 });
    await mgmt.write(`${at}/paused`, false);
    const held = await turnWhen(mgmt, inst, KEY, (turn) => turn["held"] === true);
    assert.equal(held["status"], expect, JSON.stringify(held));
    assert.ok((held["time"] as number) >= (before["time"] as number) + 1_000_000);
    mgmt.close();
  }
});

test("a step of an idle Block reaches its time wake under seeded sources, and moves no live clock", async () => {
  // Idle at 5000 ticks on a 60 s deadline (spec 16, *Stepping an idle
  // Block*), as natively (`a_step_of_an_idle_block_reaches_its_time_wake`).
  const mgmt = seededStore(SEED, { record: true });
  const inst = await spawnUnits(mgmt, ["12000", "60000"], "turn-counter.wasm");
  const idle = await turnWhen(mgmt, inst, KEY, statusIs("idle"));
  await mgmt.write(`instances/outstanding/${inst}/paused`, true);
  const began = performance.now();
  await mgmt.write(blockAt(inst, KEY, "step"), { budget: 1 });
  assert.ok(performance.now() - began < 10_000);
  const stepped = await turnOf(mgmt, inst);
  assert.equal(stepped["turns"], (idle["turns"] as number) + 1, JSON.stringify(stepped));
  // At the deadline (60 s on its clock), where its idle wait would have
  // moved it.
  const deadline = ((idle["wake"] as Record<string, Record<string, number>>)["deadline"] ?? {})["monotonic_ns"];
  assert.equal(deadline, 60_000_000_000, JSON.stringify(idle));
  assert.equal(stepped["time"], deadline, JSON.stringify(stepped));
  const woke = turnLines(mgmt.transcript(KEY) ?? "").at(-1)?.["woke"] as Record<string, unknown>;
  assert.equal(woke["reason"], "step");
  assert.equal(woke["deadline"], true);
  mgmt.close();

  // A `time` breakpoint before the wake: the step stops there, no turn.
  const bounded = seededStore();
  const held = await spawnUnits(bounded, ["12000", "60000"], "turn-counter.wasm");
  const before = await turnWhen(bounded, held, KEY, statusIs("idle"));
  await bounded.write(`instances/outstanding/${held}/paused`, true);
  const at = (before["time"] as number) + 10_000_000_000;
  await bounded.write(blockAt(held, KEY, "breakpoints"), { unit: "time", at });
  await bounded.write(blockAt(held, KEY, "step"), { budget: 1 });
  const stopped = await turnOf(bounded, held);
  assert.deepEqual([stopped["turns"], stopped["time"], stopped["status"]], [before["turns"], at, "idle"]);
  assert.equal(((stopped["hit"] as Record<string, unknown>[])[0] ?? {})["unit"], "time");
  bounded.close();

  // Live: nothing moves, and the deadline is not due.
  const live = opened(new ManagementStore({ console: () => new QuietConsole(), record: true }));
  const liveInst = await spawnUnits(live, ["12000", "60000"], "turn-counter.wasm");
  await turnWhen(live, liveInst, KEY, statusIs("idle"));
  await live.write(`instances/outstanding/${liveInst}/paused`, true);
  await live.write(blockAt(liveInst, KEY, "step"), { budget: 1 });
  const liveWoke = turnLines(live.transcript(KEY) ?? "").at(-1)?.["woke"];
  assert.deepEqual(liveWoke, { reason: "step" });
  live.close();
});

/// The idle-step cases, as the native runtime records them
/// (`tests/turns_cross_host.rs` `record_idle_steps`): seed 7, the Block
/// held idle at a breakpoint, then stepped. `watch`: the clocker on its 50 s
/// watch wake; a step, a `time` breakpoint 10 s on, a step stopped there,
/// and two more steps. `deadline`: the counter to 5002, held idle at 5000 on
/// its 60 s deadline; two steps.
async function recordIdleSteps(kind: "watch" | "deadline"): Promise<string> {
  const mgmt = seededStore(SEED, { record: true });
  const wasm = kind === "watch" ? "turn-clocker.wasm" : "turn-counter.wasm";
  const args = kind === "watch" ? [] : ["5002", "60000"];
  const artifact = await blob(mgmt, await fixture(wasm));
  const inst = instanceOf(
    await mgmt.write("instances", {
      definition: { assembly: "cross-host", blocks: { block: { artifact, args } }, public: "block" },
      start: "held",
    }),
  );
  const key = "cross-host/block";
  await mgmt.write(blockAt(inst, key, "breakpoints"), { at: kind === "watch" ? 1 : 5000 });
  await mgmt.write(`instances/outstanding/${inst}/paused`, false);
  await turnWhen(mgmt, inst, key, (turn) => turn["status"] === "idle" && turn["held"] === true);
  const step = (): Promise<string> => mgmt.write(blockAt(inst, key, "step"), { budget: 1 });
  await step();
  if (kind === "watch") {
    const time = (await turnOf(mgmt, inst, key))["time"] as number;
    await mgmt.write(blockAt(inst, key, "breakpoints"), { unit: "time", at: time + 10_000_000_000 });
    await step();
    await step();
  }
  await step();
  await mgmt.write(blockAt(inst, key, "turn"), { resume: true });
  await mgmt.read(`instances/outstanding/${inst}/wait`);
  const recorded = mgmt.transcript(key) ?? "";
  mgmt.close();
  return recorded;
}

test("idle steps record here exactly what the native runtime recorded", async () => {
  for (const kind of ["watch", "deadline"] as const) {
    const native = (await fixture(`turns-step-${kind}-recorded.jsonl`)).toString();
    assert.equal(await recordIdleSteps(kind), native, kind);
  }
});

test("a deleted time breakpoint wakes no idle Block, and a pending one leaves an input wake unchanged", async () => {
  // Idle on a 60 s deadline at 5000 ticks, its wait begun with a `time`
  // breakpoint 50 ms ahead among its time wakes, deleted meanwhile.
  const mgmt = seededStore();
  const inst = await spawnUnits(mgmt, ["12000", "60000"], "turn-counter.wasm");
  await mgmt.write(`instances/outstanding/${inst}/paused`, true);
  await mgmt.write(blockAt(inst, KEY, "breakpoints"), { unit: "time", at: 50_000_000 });
  await mgmt.write(`instances/outstanding/${inst}/paused`, false);
  const idle = await turnWhen(mgmt, inst, KEY, statusIs("idle"));
  await mgmt.write(blockAt(inst, KEY, "breakpoints/0"), null);
  await sleep(200);
  const after = await turnOf(mgmt, inst);
  assert.deepEqual([after["turns"], after["time"], after["held"]], [idle["turns"], idle["time"], false]);
  // An input wake with a far `time` breakpoint pending: the clock moves
  // as it would without it (by the Block's own time wakes alone: here,
  // the wall time the input took, below the deadline).
  await mgmt.write(blockAt(inst, KEY, "breakpoints"), { unit: "time", at: (idle["time"] as number) + 50_000_000_000 });
  await mgmt.read(`instances/outstanding/${inst}/store/count`);
  const woken = await turnOf(mgmt, inst);
  assert.ok((woken["time"] as number) < (idle["time"] as number) + 50_000_000_000);
  assert.equal(woken["held"], false);
  mgmt.close();
});

test("a time breakpoint in an idle stretch is held at its instant however late the wait is looked at", async () => {
  // Idle at 5000 ticks (clock 1 ms) on a deadline 1 s ahead, a breakpoint
  // at 501 ms; the thread then stays busy past both instants.
  const mgmt = seededStore();
  const inst = await spawnUnits(mgmt, ["12000", "1000"], "turn-counter.wasm");
  await mgmt.write(`instances/outstanding/${inst}/paused`, true);
  await mgmt.write(blockAt(inst, KEY, "breakpoints"), { unit: "time", at: 501_000_000 });
  await mgmt.write(`instances/outstanding/${inst}/paused`, false);
  await turnWhen(mgmt, inst, KEY, statusIs("idle"));
  const until = performance.now() + 1500;
  while (performance.now() < until) {
    // Busy, as a long page task (or other instances' turns) would be.
  }
  const held = await turnWhen(mgmt, inst, KEY, (turn) => turn["held"] === true);
  assert.deepEqual([held["status"], held["time"]], ["idle", 501_000_000]);
  mgmt.close();
});

/// A console made ready by the test, nudging the instance waiting on it.
class Nudged extends QuietConsole {
  input = false;
  wake: (() => void) | undefined;
  override readiness(): { readable: number; eof: boolean } {
    return this.input ? { readable: 1, eof: false } : { readable: 0, eof: false };
  }
}

test("a pending time breakpoint leaves an input wake unchanged (native B7)", async () => {
  // `turn-sleeper-twice` idles on its console alone (no time wake): an
  // input wake moves no clock, with a far `time` breakpoint or without.
  const run = async (breakpoint: boolean): Promise<string> => {
    const console = new Nudged();
    const mgmt = opened(
      new ManagementStore({
        determinism: { mode: "seeded", seed: SEED },
        record: true,
        console: (_, wake) => {
          console.wake = wake;
          return console;
        },
      }),
    );
    const inst = await spawnUnits(mgmt, [], "turn-sleeper-twice.wasm");
    await turnWhen(mgmt, inst, KEY, statusIs("idle"));
    if (breakpoint) await mgmt.write(blockAt(inst, KEY, "breakpoints"), { unit: "time", at: 50_000_000_000 });
    await sleep(30);
    console.input = true;
    console.wake?.();
    await mgmt.read(`instances/outstanding/${inst}/wait`);
    const recorded = mgmt.transcript(KEY) ?? "";
    mgmt.close();
    return recorded;
  };
  assert.equal(await run(true), await run(false));
});

// === 49. Breakpoints are read consistent ===

test("49. breakpoints are read consistent, and meta describes them", async () => {
  const mgmt = seededStore();
  const inst = await spawnUnits(mgmt, ["12000", "10"]);
  const at = `instances/outstanding/${inst}`;
  await mgmt.write(`${at}/paused`, true);
  const now = await turnOf(mgmt, inst);
  await mgmt.write(blockAt(inst, KEY, "breakpoints"), { at: Number(counter(now, "ticks")) + 10 });
  await mgmt.write(blockAt(inst, KEY, "breakpoints"), { unit: "beats", at: Number(counter(now, "beats")) + 10 ** 6 });
  await mgmt.write(`${at}/paused`, false);
  await turnWhen(mgmt, inst, KEY, (turn) => turn["held"] === true);
  const turns = (await turnOf(mgmt, inst))["turns"];
  // In force (1) and just hit (0, in `turn.hit`); every key reads back.
  const block = blockAt(inst, KEY, "").replace(/\/$/, "");
  const walk = async (path: string, depth: number): Promise<void> => {
    const value = (await mgmt.read(path)) as StoreValue;
    if (depth === 0 || value === null || typeof value !== "object" || Array.isArray(value) || value instanceof Uint8Array) return;
    for (const [key, child] of Object.entries(value as Record<string, unknown>)) {
      if (key === "endpoints") continue;
      const link = child as Record<string, unknown>;
      const keys = link !== null && typeof link === "object" ? Object.keys(link) : [];
      if (keys.length === 1 && typeof link["path"] === "string") {
        assert.notEqual(await mgmt.read(link["path"]), undefined, link["path"]);
        await walk(link["path"], depth - 1);
      } else {
        assert.deepEqual(await mgmt.read(`${path}/${key}`), child, `${path}/${key}`);
      }
    }
  };
  await walk(block, 3);
  assert.deepEqual(await mgmt.read(blockAt(inst, KEY, "breakpoints")), {
    "1": { path: `${blockAt(inst, KEY, "breakpoints")}/1` },
  });
  // Reading them ran no turn.
  assert.equal((await turnOf(mgmt, inst))["turns"], turns);
  // `meta` describes both templates, neither blocking, `{bp}` an id.
  const meta = (await mgmt.read("meta")) as Record<string, Record<string, unknown>>;
  for (const template of [
    "instances/outstanding/{id}/blocks/{name}/breakpoints",
    "instances/outstanding/{id}/blocks/{name}/breakpoints/{bp}",
  ]) {
    assert.deepEqual([meta[template]?.["readable"], meta[template]?.["writable"], meta[template]?.["blocking"]], [true, true, false]);
  }
  const described = (await mgmt.read(`meta/${blockAt(inst, KEY, "breakpoints")}/1`)) as Record<string, unknown>;
  assert.equal(described["template"], "instances/outstanding/{id}/blocks/{name}/breakpoints/{bp}");
  mgmt.close();
});

// === 38, cross-host: a checkpoint with breakpoints crosses hosts ===

test("38. a checkpoint with breakpoints, a hit, a stamp map and an owed rest crosses hosts both ways", async () => {
  const native = (await fixture("checkpoint-units-recorded.json")).toString();
  // This host checkpoints the same run byte for byte as the native
  // runtime does (so the native runtime restores this host's export as
  // its own), the forks' reads included.
  assert.equal(await exportUnits(), native);
  // And the native export restores here: imported into a store of its
  // own with nothing but its items, its forks read what the native forks
  // read.
  const exported = decodeValueJson(native.trim()) as Record<string, StoreValue>;
  const entry = entryOf(exported["checkpoint"] as StoreValue);
  assert.deepEqual(entry["units"], ["ticks", "beats"]);
  assert.ok((entry["breakpoints"] as Record<string, unknown>)["hit"] !== undefined);
  assert.equal(typeof entry["remainder"], "number");
  const mgmt = seededStore();
  for (const [item, bytes] of Object.entries(exported["items"] as Record<string, StoreValue>)) {
    await mgmt.write(item.split("/")[0] as string, bytes);
  }
  const imported = await mgmt.write("checkpoints", exported["checkpoint"] as StoreValue);
  // (The breakpoints listing names the fork's handle, which differs in a
  // store of its own: its ids are compared.)
  const ids = (answers: Record<string, StoreValue>): Record<string, StoreValue> => ({
    ...answers,
    breakpoints: Object.keys(answers["breakpoints"] as object),
  });
  assert.deepEqual(ids(await unitsAnswers(mgmt, imported, "held/c")), ids(exported["answers"] as Record<string, StoreValue>));
  mgmt.close();
});

// === 39. Cross-host: this host records the native units recording ===

test("39. the units counter records here exactly what the native runtime recorded", async () => {
  const native = (await fixture("turns-units-recorded.jsonl")).toString();
  assert.equal(await recordUnits(), native);
});
