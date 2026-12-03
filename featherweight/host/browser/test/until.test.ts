// A restore's `until` (spec 16, *Restoring*) in the browser host: a fork
// replays on from its checkpoint's cursor to an operation horizon or a
// point in any unit (`time` included), and lands there held or goes live —
// the browser counterparts of featherweight-runtime's `until` tests in
// `tests/checkpoints.rs` (tests 30–32's units halves, 34, 37 and 42), and
// the cross-host landing (`until-units-recorded.json`).

import assert from "node:assert/strict";
import { after, test } from "node:test";

import { ManagementStore } from "../manage.ts";
import { keyOf } from "../namecode.ts";
import { status, StoreError, type StoreValue } from "../structfs-host.ts";
import { fromJsonl, operations, stampOf } from "../transcript.ts";
import { decodeValueJson } from "../value-json.ts";
import {
  blob,
  blockAt,
  closeAll,
  definition,
  fixture,
  instanceOf,
  opened,
  QuietConsole,
  SEED,
  seededStore,
  statusIs,
  turnWhen,
} from "./checkpoint-export.ts";

after(closeAll);

const isError = (code: number, message?: RegExp) => (error: unknown) =>
  error instanceof StoreError && error.code === code && (message === undefined || message.test(error.message));

type Map_ = Record<string, unknown>;

const entryOf = (value: StoreValue): Map_ => {
  const blocks = (value as Map_)["blocks"] as Record<string, Map_>;
  return Object.values(blocks)[0] as Map_;
};

/// What a checkpoint entry says of the Block's state: its counters, image,
/// globals, seeded sources and clock, and its scheduling state.
const image = (value: StoreValue): Map_ => {
  const entry = entryOf(value);
  const iso = entry["iso"] as Map_;
  return {
    status: entry["status"],
    stamp: entry["stamp"],
    memory: entry["memory"],
    globals: entry["globals"],
    sources: iso["sources"],
    clock: iso["clock"],
    wake: entry["wake"],
  };
};

/// `image`, with what the landing owes and where it stands in the
/// transcript.
const landing = (value: StoreValue): Map_ => {
  const entry = entryOf(value);
  return { ...image(value), remainder: entry["remainder"], cursor: entry["cursor"], turns: entry["turns"] };
};

const counter = (turn: Map_, unit: string): bigint => {
  const stamp = turn["stamp"] as Map_ | number;
  return BigInt((typeof stamp === "object" ? stamp[unit] : stamp) as number);
};

/// A recorded run: the store (reading its transcripts back by name), the
/// checkpoint taken early (`before`, with a cursor), the transcript (`t`),
/// and the run's end as its Block's `turn` read it.
async function recorded(wasm = "turn-counter-units.wasm", args = ["12000", "10"]) {
  const transcripts = new Map<string, string>();
  const mgmt = seededStore(SEED, { record: true, transcripts: (name) => transcripts.get(name) });
  const inst = instanceOf(await mgmt.write("instances", definition(await blob(mgmt, await fixture(wasm)), args)));
  await mgmt.write(`instances/outstanding/${inst}/paused`, true);
  const before = await mgmt.write(`instances/outstanding/${inst}/checkpoints`, {});
  // The recorded turn after it is a step of 1001 beats: a split of it
  // arms the same limit a straight step from `before` does (the guest
  // keeps its last limit in its memory).
  if (wasm === "turn-counter-units.wasm") {
    await mgmt.write(blockAt(inst, "held/c", "step"), { budget: 1001, unit: "beats" });
  }
  await mgmt.write(`instances/outstanding/${inst}/paused`, false);
  const end = await turnWhen(mgmt, inst, "held/c", statusIs("finished"));
  await mgmt.read(`instances/outstanding/${inst}/wait`);
  transcripts.set("t", mgmt.transcript("held/c") ?? "");
  return { mgmt, before, transcript: transcripts.get("t") as string, end };
}

/// Restore `from` with `replay` to `until` (and `start`): the fork's
/// handle id and Block key.
async function forkUntil(mgmt: ManagementStore, from: string, until: StoreValue | undefined, start = "held") {
  const replay = until === undefined ? "t" : { transcript: "t", until };
  const path = await mgmt.write("instances", { from: { path: from }, start, replay: { "held/c": replay } });
  return { fork: instanceOf(path), key: await blockKey(mgmt, path) };
}

/// The transcript key of the one Block of the instance at `path`.
async function blockKey(mgmt: ManagementStore, path: string): Promise<string> {
  const blocks = (await mgmt.read(`${path}/blocks`)) as Map_;
  return keyOf(Object.keys(blocks)[0] as string) as string;
}

/// A fork's `turn` once it stands landed (held, no longer replaying).
const landed = (mgmt: ManagementStore, fork: number, key: string, check: (turn: Map_) => boolean): Promise<Map_> =>
  turnWhen(mgmt, fork, key, (turn) => turn["held"] === true && check(turn));

/// The straight run from `from`, stepped to `beats` at by one step in
/// `beats`: its checkpoint.
async function stepped(mgmt: ManagementStore, from: string, beats: bigint, start: bigint): Promise<StoreValue> {
  const path = await mgmt.write("instances", { from: { path: from }, start: "held" });
  const reference = instanceOf(path);
  const key = await blockKey(mgmt, path);
  await mgmt.write(blockAt(reference, key, "step"), { budget: Number(beats - start), unit: "beats" });
  const value = await mgmt.read(await mgmt.write(`instances/outstanding/${reference}/checkpoints`, {}));
  await mgmt.write(`instances/outstanding/${reference}`, null);
  return value as StoreValue;
}

// === 34 (restore half). A restore until a second unit lands there ===

test("34. a held restore until a second unit lands at the first stopping point there, the straight run's state", async () => {
  const { mgmt, before } = await recorded();
  const start = counter(entryOf((await mgmt.read(before)) as StoreValue) as Map_, "beats");
  // Inside the recorded step (inside a coarse step too), and at its end
  // (the recorded turn itself).
  for (const ahead of [600n, 302n, 1001n]) {
    const at = start + ahead;
    const straight = await stepped(mgmt, before, at, start);
    const { fork, key } = await forkUntil(mgmt, before, { unit: "beats", at: Number(at) });
    const turn = await landed(mgmt, fork, key, (t) => counter(t, "beats") >= at);
    // Readable landed, it is no longer replaying: a capture is taken at
    // once (spec 16, *Holds*).
    const taken = await mgmt.read(await mgmt.write(`instances/outstanding/${fork}/checkpoints`, {}));
    assert.deepEqual(image(taken as StoreValue), image(straight), `beats ${at}`);
    assert.ok(counter(turn, "beats") < at + 5n);
    // Released, it goes live and runs on to the end.
    await mgmt.write(`instances/outstanding/${fork}/paused`, false);
    await turnWhen(mgmt, fork, key, statusIs("finished"));
  }
  // A unit the Block does not declare is `invalid_argument`.
  await assert.rejects(forkUntil(mgmt, before, { unit: "bars", at: 10 }), isError(status.INVALID_ARGUMENT, /declares no unit 'bars'/));
  mgmt.close();
});

// === 30–32. Operation horizons, stamps, cursors and refusals ===

test("30. a restore until an operation horizon or a stamp lands there; its checkpoint chains another until", async () => {
  const { mgmt, before, transcript } = await recorded();
  const ops = Array.from(operations(fromJsonl(transcript)), ({ entry }) => entry as unknown as Map_);
  const cursor = Number(((entryOf((await mgmt.read(before)) as StoreValue)["cursor"]) as Map_)["operations"]);
  // The boundary after the fourth turned line past the cursor.
  let seen = 0;
  const boundary = ops.findIndex((line, i) => i >= cursor && line["op"] === "turned" && (seen += 1) === 4) + 1;
  const { fork, key } = await forkUntil(mgmt, before, { operations: boundary });
  const reached = stampOf(ops[boundary - 1]) as Record<string, bigint>;
  await landed(mgmt, fork, key, (t) => counter(t, "ticks") === reached["ticks"] && counter(t, "beats") === reached["beats"]);
  const taken = (await mgmt.read(await mgmt.write(`instances/outstanding/${fork}/checkpoints`, {}))) as StoreValue;
  // Its cursor is where it landed: a restore of it replays on.
  assert.deepEqual(entryOf(taken)["cursor"], { operations: boundary });
  const stamp = counter(entryOf(taken), "ticks") + 2345n;
  const chained = await mgmt.write("checkpoints", taken);
  const next = await forkUntil(mgmt, chained, { stamp: Number(stamp) });
  const there = await landed(mgmt, next.fork, next.key, (t) => counter(t, "ticks") === stamp);
  assert.equal(counter(there, "ticks"), stamp);
  // Landed inside a split turn: no cursor (a replay cannot go on from
  // inside a turn); and a landed fork that steps holds none either.
  const inside = (await mgmt.read(await mgmt.write(`instances/outstanding/${next.fork}/checkpoints`, {}))) as StoreValue;
  assert.equal(entryOf(inside)["cursor"], undefined);
  await mgmt.write(blockAt(fork, key, "step"), { budget: 5 });
  const after = (await mgmt.read(await mgmt.write(`instances/outstanding/${fork}/checkpoints`, {}))) as StoreValue;
  assert.equal(entryOf(after)["cursor"], undefined);
  // Refusals at the restore write, before anything runs.
  const inTurn = ops.findIndex((line, i) => i > cursor && line["op"] === "turn") + 2;
  await assert.rejects(
    forkUntil(mgmt, before, { operations: inTurn }),
    isError(status.CONFLICT, /falls inside a recorded turn: the nearest turn boundaries are operation \d+ before it and operation \d+ after it/),
  );
  await assert.rejects(forkUntil(mgmt, before, { operations: cursor - 1 }), isError(status.CONFLICT, /before the checkpoint's cursor/));
  await assert.rejects(forkUntil(mgmt, before, { operations: ops.length + 1 }), isError(status.CONFLICT, /past the transcript's end/));
  await assert.rejects(forkUntil(mgmt, before, { stamp: 0 }), isError(status.CONFLICT, /before the checkpoint's stamp/));
  await assert.rejects(forkUntil(mgmt, before, { stamp: 10 ** 9 }), isError(status.CONFLICT, /the transcript reaches/));
  await assert.rejects(forkUntil(mgmt, before, { stamp: -1 }), isError(status.INVALID_ARGUMENT));
  await assert.rejects(forkUntil(mgmt, before, { operations: 5, stamp: 5 }), isError(status.INVALID_ARGUMENT));
  // A checkpoint with no cursor (taken unrecorded) cannot continue in
  // replay.
  const plain = seededStore(SEED, { transcripts: () => transcript });
  const inst = instanceOf(await plain.write("instances", definition(await blob(plain, await fixture("turn-counter-units.wasm")), ["12000", "10"])));
  await plain.write(`instances/outstanding/${inst}/paused`, true);
  const uncursored = await plain.write(`instances/outstanding/${inst}/checkpoints`, {});
  await assert.rejects(forkUntil(plain, uncursored, { stamp: 5000 }), isError(status.CONFLICT, /holds no transcript cursor/));
  mgmt.close();
  plain.close();
});

test("a running restore until a stamp goes live at its landing and runs on as the straight run", async () => {
  const { mgmt, before, end } = await recorded();
  const { fork, key } = await forkUntil(mgmt, before, { stamp: 4321 }, "running");
  const finished = await turnWhen(mgmt, fork, key, statusIs("finished"));
  assert.deepEqual(finished["stamp"], end["stamp"]);
  assert.equal(finished["time"], end["time"]);
  mgmt.close();
});

// === 37 (restore half). A time until lands inside an idle stretch ===

test("37. a held restore until a time inside an idle stretch lands idle there, and goes on as the straight run", async () => {
  const { mgmt, before, end } = await recorded("turn-counter.wasm");
  // The first idle return is at 5000 ticks, clock 1 ms; its deadline 10 ms.
  const { fork, key } = await forkUntil(mgmt, before, { unit: "time", at: 5_000_000 });
  const turn = await landed(mgmt, fork, key, (t) => t["time"] === 5_000_000);
  assert.equal(turn["status"], "idle");
  assert.equal(turn["time"], 5_000_000);
  const taken = (await mgmt.read(await mgmt.write(`instances/outstanding/${fork}/checkpoints`, {}))) as StoreValue;
  assert.equal(((entryOf(taken)["iso"] as Map_)["sources"] as Map_)["advance_ns"], 4_000_000);
  await mgmt.write(`instances/outstanding/${fork}/paused`, false);
  const finished = await turnWhen(mgmt, fork, key, statusIs("finished"));
  assert.equal(finished["time"], end["time"]);
  // Under live time, an until in `time` is `conflict`.
  const transcripts = new Map<string, string>();
  const live = opened(new ManagementStore({ record: true, console: () => new QuietConsole(), transcripts: (n) => transcripts.get(n) }));
  const inst = instanceOf(await live.write("instances", definition(await blob(live, await fixture("turn-counter.wasm")), ["6000", "10"])));
  await live.write(`instances/outstanding/${inst}/paused`, true);
  const taken2 = await live.write(`instances/outstanding/${inst}/checkpoints`, {});
  transcripts.set("t", "");
  await assert.rejects(forkUntil(live, taken2, { unit: "time", at: 5 }), isError(status.CONFLICT, /the time unit needs a virtual clock/));
  live.close();
  mgmt.close();
});

test("an until counts a pending clock advance once", async () => {
  // Checkpointed held at a `time` breakpoint inside the first idle
  // stretch: 4 ms of clock advance pending, which the next line carries.
  const transcripts = new Map<string, string>();
  const mgmt = seededStore(SEED, { record: true, transcripts: (name) => transcripts.get(name) });
  const inst = instanceOf(await mgmt.write("instances", definition(await blob(mgmt, await fixture("turn-counter.wasm")), ["12000", "10"])));
  await mgmt.write(`instances/outstanding/${inst}/paused`, true);
  const before = await mgmt.write(`instances/outstanding/${inst}/checkpoints`, {});
  await mgmt.write(blockAt(inst, "held/c", "breakpoints"), { unit: "time", at: 5_000_000 });
  await mgmt.write(`instances/outstanding/${inst}/paused`, false);
  await turnWhen(mgmt, inst, "held/c", (turn) => turn["held"] === true);
  const pending = await mgmt.write(`instances/outstanding/${inst}/checkpoints`, {});
  assert.equal(((entryOf((await mgmt.read(pending)) as StoreValue)["iso"] as Map_)["sources"] as Map_)["advance_ns"], 4_000_000);
  await mgmt.write(blockAt(inst, "held/c", "turn"), { resume: true });
  await turnWhen(mgmt, inst, "held/c", statusIs("finished"));
  transcripts.set("t", mgmt.transcript("held/c") ?? "");
  // Both land at 7000 ticks with the clock and sources of one run.
  const images: Map_[] = [];
  for (const from of [before, pending]) {
    const { fork, key } = await forkUntil(mgmt, from, { stamp: 7000 });
    await landed(mgmt, fork, key, (t) => counter(t, "ticks") === 7000n);
    // (Their memory differs in the guest's own page tracking, which the
    // checkpoint in between reset.)
    const { stamp, sources, clock } = image((await mgmt.read(await mgmt.write(`instances/outstanding/${fork}/checkpoints`, {}))) as StoreValue);
    images.push({ stamp, sources, clock });
  }
  assert.deepEqual(images[1], images[0]);
  mgmt.close();
});

// === 42. Breakpoints wait for the handoff under replay ===

test("42. breakpoints set on a replaying Block wait for its handoff, where those passed are missed", async () => {
  const { mgmt, before } = await recorded();
  const start = counter(entryOf((await mgmt.read(before)) as StoreValue), "beats");
  const at = start + 3000n;
  const { fork, key } = await forkUntil(mgmt, before, { unit: "beats", at: Number(at) }, "running");
  const now = counter(await turnWhen(mgmt, fork, key, () => true), "beats");
  // One the replay passes, and one past the landing.
  await mgmt.write(blockAt(fork, key, "breakpoints"), { unit: "beats", at: Number(now + 1000n) });
  await mgmt.write(blockAt(fork, key, "breakpoints"), { unit: "beats", at: Number(at + 777n) });
  const stopped = await turnWhen(mgmt, fork, key, (turn) => turn["held"] === true);
  assert.deepEqual((stopped["missed"] as Map_[]).map((m) => m["id"]), ["0"]);
  assert.deepEqual((stopped["hit"] as Map_[]).map((m) => m["id"]), ["1"]);
  const reached = counter(stopped, "beats");
  assert.ok(reached >= at + 777n && reached < at + 782n, `${reached}`);
  mgmt.close();
});

// === Cross-host: a restore until a second unit lands at the same point ===

test("a restore until a second unit lands where the native runtime's does", async () => {
  const exported = decodeValueJson((await fixture("until-units-recorded.json")).toString().trim()) as Record<string, StoreValue>;
  const transcripts = new Map<string, string>([["t", exported["transcript"] as string]]);
  const mgmt = seededStore(SEED, { transcripts: (name) => transcripts.get(name) });
  for (const [item, bytes] of Object.entries(exported["items"] as Record<string, StoreValue>)) {
    await mgmt.write(item.split("/")[0] as string, bytes);
  }
  const before = await mgmt.write("checkpoints", exported["checkpoint"] as StoreValue);
  const point = exported["until"] as StoreValue;
  const { fork, key } = await forkUntil(mgmt, before, point);
  const stamp = entryOf(exported["landed"] as StoreValue)["stamp"] as Map_;
  await landed(mgmt, fork, key, (t) => ["ticks", "beats"].every((unit) => counter(t, unit) === BigInt(stamp[unit] as number)));
  const taken = (await mgmt.read(await mgmt.write(`instances/outstanding/${fork}/checkpoints`, {}))) as StoreValue;
  assert.deepEqual(landing(taken), landing(exported["landed"] as StoreValue));
  mgmt.close();
});
