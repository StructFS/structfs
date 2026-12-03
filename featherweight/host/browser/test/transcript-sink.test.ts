// ManagementOptions.transcriptSink and an asynchronous `transcripts`
// loader (zaqaru prototype, problem 6): a recording persists outside
// memory as it grows, line by line in `fw --record`'s format, and a
// restore's `replay` loads it back from storage.

import assert from "node:assert/strict";
import { after, test } from "node:test";

import { fromJsonl, RecordingStore, toJsonl } from "../transcript.ts";
import { isTaggedLine } from "../value-json.ts";
import {
  blob,
  closeAll,
  definition,
  fixture,
  instanceOf,
  SEED,
  seededStore,
  statusIs,
  turnWhen,
} from "./checkpoint-export.ts";

after(closeAll);

test("a recording persists line by line in fw --record's format, and replays from storage", async () => {
  // The "storage": files by name, appended to, read back asynchronously.
  const files = new Map<string, string>();
  const asked: string[] = [];
  const mgmt = seededStore(SEED, {
    record: true,
    transcriptSink: (key) => {
      asked.push(key);
      files.set(key, "");
      return (line) => files.set(key, `${files.get(key) ?? ""}${line}\n`);
    },
    transcripts: async (name) => {
      await new Promise((resolve) => setTimeout(resolve, 1));
      return files.get(name);
    },
  });
  const inst = instanceOf(await mgmt.write("instances", definition(await blob(mgmt, await fixture("turn-counter.wasm")), ["12000", "10"])));
  await mgmt.write(`instances/outstanding/${inst}/paused`, true);
  const before = await mgmt.write(`instances/outstanding/${inst}/checkpoints`, {});
  // Persisted while it runs: what it recorded so far, but a repeat line
  // still growing.
  const sofar = files.get("held/c") ?? "";
  assert.ok(sofar.length > 0, "nothing persisted before the run ended");
  const memory = fromJsonl(mgmt.transcript("held/c") ?? "");
  const persisted = fromJsonl(sofar);
  assert.ok(persisted.length >= memory.length - 1 && persisted.length <= memory.length);
  assert.deepEqual(persisted, memory.slice(0, persisted.length));

  await mgmt.write(`instances/outstanding/${inst}/paused`, false);
  await turnWhen(mgmt, inst, "held/c", statusIs("finished"));
  await mgmt.read(`instances/outstanding/${inst}/wait`);
  assert.deepEqual(asked, ["held/c"]);
  // The whole recording, in fw --record's format: one tagged line each,
  // the in-memory transcript's lines exactly.
  const file = files.get("held/c") ?? "";
  const lines = file.split("\n").slice(0, -1);
  assert.ok(lines.every(isTaggedLine));
  const recorded = mgmt.transcript("held/c") ?? "";
  assert.equal(file, `${toJsonl(fromJsonl(recorded), "value-json")}\n`);
  assert.ok(lines.some((line) => line.includes('"repeat"')), "the run records repeat lines");

  // Replayed from storage: a fork of the early checkpoint replays the
  // persisted file to its end, then finishes live as the original did.
  const fork = instanceOf(await mgmt.write("instances", { from: { path: before }, replay: { "held/c": "held/c" } }));
  const end = await turnWhen(mgmt, fork, "held/c#2", (turn) => turn["status"] === "finished" || turn["status"] === "failed");
  assert.equal(end["status"], "finished", JSON.stringify(end));
  await mgmt.read(`instances/outstanding/${fork}/wait`);
  const ended = (await mgmt.read(`instances/outstanding/${fork}`)) as Record<string, unknown>;
  assert.deepEqual([ended["state"], ended["code"]], ["stopped", 0]);
});

/// Run the counter with a sink that throws from its `failAt`th line on:
/// the lines it was given, the instance, and its in-memory transcript.
async function throwingSink(failAt: number) {
  let calls = 0;
  const mgmt = seededStore(SEED, {
    record: true,
    transcriptSink: () => () => {
      calls += 1;
      if (calls >= failAt) throw new Error(`disk full at line ${calls}`);
    },
  });
  const inst = instanceOf(await mgmt.write("instances", definition(await blob(mgmt, await fixture("turn-counter.wasm")), ["6000", "10"])));
  // `wait` settles whatever the sink did.
  await mgmt.read(`instances/outstanding/${inst}/wait`);
  const handle = (await mgmt.read(`instances/outstanding/${inst}`)) as Record<string, unknown>;
  const error = mgmt.instance(inst)?.error;
  return { calls, handle, error, lines: fromJsonl(mgmt.transcript("held/c") ?? "") };
}

test("a sink that throws fails the instance, naming the sink; the guest and the recording never see it", async () => {
  const { calls, handle, error, lines } = await throwingSink(3);
  // Given nothing after its first throw.
  assert.equal(calls, 3);
  assert.deepEqual([handle["state"], handle["code"]], ["failed", 1]);
  assert.ok(error instanceof Error && /transcript sink/.test(error.message) && /disk full at line 3/.test(error.message), String(error));
  // No operation was answered with the sink's error, and none recorded twice.
  const text = JSON.stringify(lines, (_key, value: unknown) => (typeof value === "bigint" ? String(value) : value));
  assert.ok(!text.includes("disk full"), "the sink's error reached the recording");
  const ops = lines.filter((line) => line.op === "read" || line.op === "write").map((line) => `${line.op} ${String(line.path)}`);
  const reads = ops.filter((op) => op.startsWith("read iso/self/args"));
  assert.equal(new Set(reads).size, reads.length, `an operation recorded twice: ${reads.join(", ")}`);
});

test("a sink that fails on its first line (the compat record, before the instance exists) fails the run", async () => {
  const { calls, handle, error } = await throwingSink(1);
  assert.equal(calls, 1);
  assert.deepEqual([handle["state"], handle["code"]], ["failed", 1]);
  assert.ok(error instanceof Error && /transcript sink/.test(error.message), String(error));
});

test("a sink that fails only on the run's last line fails the run, as natively an unfinishable recording does", async () => {
  // The same seeded run with a sink that never fails: how many lines it is given.
  const clean = await throwingSink(Number.MAX_SAFE_INTEGER);
  assert.deepEqual([clean.handle["state"], clean.handle["code"]], ["stopped", 0]);
  const last = await throwingSink(clean.calls);
  assert.equal(last.calls, clean.calls);
  assert.deepEqual([last.handle["state"], last.handle["code"]], ["failed", 1]);
  assert.ok(last.error instanceof Error && /transcript sink/.test(last.error.message), String(last.error));
  // Its in-memory transcript is the clean run's: nothing it answered changed.
  assert.deepEqual(last.lines, clean.lines);
});

test("a recording's sink that throws never throws into the store, nor from endSink", () => {
  const told: unknown[] = [];
  let calls = 0;
  const recording = new RecordingStore(
    { read: () => 1, write: (path) => path },
    {
      sink: () => {
        calls += 1;
        throw new Error("full");
      },
      onSinkError: (error) => told.push(error),
    },
  );
  // Repeated reads: one plain line, then a repeat line held open.
  for (let i = 0; i < 5; i += 1) assert.equal(recording.read("x"), 1);
  assert.equal(recording.write("y", 2), "y");
  assert.doesNotThrow(() => recording.endSink());
  assert.equal(calls, 1);
  assert.equal(told.length, 1);
  assert.ok(recording.sinkError instanceof Error);
  // Every operation recorded once, as it was answered.
  assert.ok(recording.jsonl().split("\n").every((line) => !line.includes("full")));
});

test("without a sink for a key, its recording stays in memory only", async () => {
  const mgmt = seededStore(SEED, { record: true, transcriptSink: () => undefined });
  const inst = instanceOf(await mgmt.write("instances", definition(await blob(mgmt, await fixture("turn-counter.wasm")), ["6000", "10"])));
  await mgmt.read(`instances/outstanding/${inst}/wait`);
  assert.ok((mgmt.transcript("held/c") ?? "").length > 0);
});
