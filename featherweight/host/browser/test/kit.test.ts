// The Isotope host conformance kit (spec 16, *Conformance*, *The host
// conformance kit*) run in this host. The kit is `test/fixtures/`,
// indexed by `kit.json` and mirrored byte for byte from
// featherweight-runtime's `tests/fixtures/`, whose `tests/kit.rs` runs the
// same kit natively. Every case runs from its fields alone, with no
// per-case code:
//
// - `transcript`: the guest runs with its `block` key, `args`,
//   `determinism` and `console`; a `record` run's recording is the
//   committed file byte for byte, and each `replay` file replays to the
//   end with no divergence and nothing left; every run exits `exit_code`.
// - `checkpoint`: each export imports into a fresh management store under
//   the checkpoint's own determinism, and a fork restored running answers
//   each of its `answers`.
// - `table` and `guest`: files the named suites check; here each exists
//   and, when JSON or JSONL, parses.

import assert from "node:assert/strict";
import { readdir } from "node:fs/promises";
import { after, test } from "node:test";

import { ManagementStore } from "../manage.ts";
import { prepareBlock } from "../run-block.ts";
import type { BlockStoreConfig } from "../block-store.ts";
import { canonicalText, type StoreValue } from "../structfs-host.ts";
import { decodeValueJson } from "../value-json.ts";
import { checkpointOf, closeAll, fixture, opened, QuietConsole } from "./checkpoint-export.ts";

after(closeAll);

interface Case {
  name: string;
  kind: "transcript" | "checkpoint" | "table" | "guest";
  pins: string;
  guest?: string;
  source?: string;
  block?: string;
  args?: string[];
  determinism?: "live" | { seed: number };
  console?: "none" | "quiet";
  record?: { file: string; format: "spec12" | "value-json" };
  replay?: { file: string; format: "spec12" | "value-json" }[];
  exit_code?: number;
  exports?: string[];
  files?: string[];
  format?: string;
  checked_by?: { native: string; browser: string };
}

const kit = JSON.parse((await fixture("kit.json")).toString()) as {
  kit: string;
  version: number;
  cases: Case[];
};

/// Every file a case names.
const filesOf = (c: Case): string[] => [
  ...(c.guest !== undefined ? [c.guest] : []),
  ...(c.source !== undefined ? [c.source] : []),
  ...(c.record !== undefined ? [c.record.file] : []),
  ...(c.replay ?? []).map((entry) => entry.file),
  ...(c.exports ?? []),
  ...(c.files ?? []),
];

const ofKind = (kind: Case["kind"]): Case[] => kit.cases.filter((c) => c.kind === kind);

test("the kit names every fixture, and every file it names exists", async () => {
  assert.equal(kit.kit, "isotope-host-conformance");
  assert.equal(kit.version, 1);
  const present = new Set((await readdir(new URL("./fixtures/", import.meta.url))).filter((name) => name !== "kit.json"));
  const named = new Set<string>();
  const names = new Set<string>();
  for (const c of kit.cases) {
    assert.ok(!names.has(c.name), `${c.name}: named twice`);
    names.add(c.name);
    assert.ok(["transcript", "checkpoint", "table", "guest"].includes(c.kind), `${c.name}: unknown kind ${c.kind}`);
    assert.equal(typeof c.pins, "string", `${c.name}: says nothing it pins`);
    for (const file of filesOf(c)) {
      assert.ok(present.has(file), `${c.name}: ${file} is missing`);
      named.add(file);
    }
  }
  for (const file of present) assert.ok(named.has(file), `kit.json names no case for ${file}`);
});

test("the kit's tables and guests parse", async () => {
  for (const c of [...ofKind("table"), ...ofKind("guest")]) {
    assert.equal(typeof c.checked_by?.native, "string", c.name);
    assert.equal(typeof c.checked_by?.browser, "string", c.name);
    for (const file of filesOf(c)) {
      const bytes = await fixture(file);
      if (file.endsWith(".json")) JSON.parse(bytes.toString());
      else if (file.endsWith(".jsonl")) for (const line of bytes.toString().split("\n")) if (line.trim() !== "") JSON.parse(line);
      else if (file.endsWith(".wasm")) assert.deepEqual([...bytes.subarray(0, 4)], [0, 0x61, 0x73, 0x6d], `${c.name}: ${file}`);
    }
  }
});

/// A transcript case's run configuration, before its record or replay.
function config(c: Case): BlockStoreConfig {
  const block = c.block as string;
  const out: BlockStoreConfig = { block, args: c.args ?? [] };
  if (c.determinism !== undefined && c.determinism !== "live") {
    out.determinism = { seed: c.determinism.seed, block };
  } else {
    assert.equal(c.determinism, "live", `${c.name}: unknown determinism`);
  }
  if (c.console === "quiet") out.console = new QuietConsole();
  else assert.equal(c.console, "none", `${c.name}: unknown console`);
  return out;
}

for (const c of ofKind("transcript")) {
  if (c.record !== undefined) {
    const { file, format } = c.record;
    test(`${c.name}: a recording here is ${file}, byte for byte`, async () => {
      const block = await prepareBlock(await fixture(c.guest as string), { ...config(c), record: true, format });
      assert.equal(block.run(), c.exit_code, c.name);
      assert.equal(block.built.recording?.jsonl(), (await fixture(file)).toString(), c.name);
    });
  }
  for (const { file, format } of c.replay ?? []) {
    test(`${c.name}: ${file} replays here`, async () => {
      const text = (await fixture(file)).toString();
      // Each line in the entry's own format: spec 12's plain objects, or
      // `fw --record`'s tagged Value lines.
      for (const line of text.split("\n").filter((l) => l.trim() !== "")) {
        const tagged = line.startsWith('["structfs-value",');
        assert.equal(tagged, format === "value-json", `${c.name}: ${file} is not ${format}`);
      }
      const block = await prepareBlock(await fixture(c.guest as string), {
        ...config(c),
        replay: text,
      });
      assert.equal(block.run(), c.exit_code, `${c.name}: ${file}`);
      assert.equal(block.built.replaying?.divergence(), undefined, `${c.name}: ${file}`);
      assert.equal(block.built.replaying?.remaining(), 0, `${c.name}: ${file}`);
    });
  }
}

for (const c of ofKind("checkpoint")) {
  for (const file of c.exports ?? []) {
    test(`${c.name}: ${file} restores here and answers`, async () => {
      const exported = decodeValueJson((await fixture(file)).toString().trim()) as Record<string, StoreValue>;
      const checkpoint = exported["checkpoint"] as Record<string, StoreValue>;
      const determinism = checkpoint["determinism"] as { mode: string; seed?: number | bigint };
      const mgmt = opened(
        new ManagementStore({
          determinism:
            determinism.mode === "live" ? { mode: "live" } : { mode: "seeded", seed: Number(determinism.seed) },
          ...(c.console === "quiet" ? { console: () => new QuietConsole() } : {}),
        }),
      );
      for (const [item, bytes] of Object.entries(exported["items"] as Record<string, StoreValue>)) {
        assert.equal(await mgmt.write(item.split("/")[0] as string, bytes), item, `${c.name}: ${file}`);
      }
      const id = checkpointOf(await mgmt.write("checkpoints", checkpoint));
      const got: Record<string, StoreValue> = {};
      for (const leaf of Object.keys(exported["answers"] as Record<string, StoreValue>)) {
        const fork = await mgmt.write("instances", { from: { path: `checkpoints/${id}` } });
        got[leaf] = (await mgmt.read(`${fork}/store/${leaf}`)) ?? null;
        await mgmt.write(fork, null);
      }
      assert.equal(canonicalText(got), canonicalText(exported["answers"]), `${c.name}: ${file}`);
    });
  }
}
