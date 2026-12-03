// ManagementOptions.transcriptSink and an asynchronous `transcripts`
// loader (zaqaru prototype, problem 6): a recording persists outside
// memory as it grows, line by line in `fw --record`'s format, and a
// restore's `replay` loads it back from storage.

import assert from "node:assert/strict";
import { after, test } from "node:test";

import { fromJsonl, toJsonl } from "../transcript.ts";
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

test("without a sink for a key, its recording stays in memory only", async () => {
  const mgmt = seededStore(SEED, { record: true, transcriptSink: () => undefined });
  const inst = instanceOf(await mgmt.write("instances", definition(await blob(mgmt, await fixture("turn-counter.wasm")), ["6000", "10"])));
  await mgmt.read(`instances/outstanding/${inst}/wait`);
  assert.ok((mgmt.transcript("held/c") ?? "").length > 0);
});
