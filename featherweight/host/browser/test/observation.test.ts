// Observation in the browser host (spec 16, *Observation*): the
// counterparts of featherweight-runtime's observation tests
// (`tests/checkpoints.rs`, `tests/turns.rs`), named after the spec's
// numbered tests where they port one — 11, 12, 27, 28, and the observe
// halves of 24 and 25 — and after the native review findings otherwise.

import assert from "node:assert/strict";
import { after, test } from "node:test";

import { cloneValue } from "../archive.ts";
import { ManagementStore } from "../manage.ts";
import { WOULD_WAIT } from "../net-store.ts";
import { PIN_GLOBAL, pinnable } from "../wasm-module.ts";
import { SessionLog, type SessionEntry } from "../session.ts";
import { canonicalText, status, StoreError, type StoreValue } from "../structfs-host.ts";
import { encodeComponent } from "../namecode.ts";
import {
  blob,
  blockAt,
  checkpointOf,
  closeAll,
  definition,
  fixture,
  instanceOf,
  memoryNetworks,
  opened,
  QuietConsole,
  statusIs,
  turnWhen,
  type Views,
} from "./checkpoint-export.ts";

after(closeAll);

const sleep = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

const store = (options: ConstructorParameters<typeof ManagementStore>[0] = {}): ManagementStore =>
  opened(new ManagementStore({ console: () => new QuietConsole(), ...options }));

/// The counter stopping at its breakpoint, 3000 (its idle phases wait
/// 10 ms).
const HELD = ["100000", "10", "3000"];

async function spawn(
  mgmt: ManagementStore,
  name: string,
  args: string[],
  extra: Record<string, unknown> = {},
): Promise<number> {
  return instanceOf(await mgmt.write("instances", definition(await blob(mgmt, await fixture(name)), args, extra)));
}

/// Read `observe/<path>` of instance `inst`'s Block `key`.
async function observe(mgmt: ManagementStore, inst: number, key: string, path: string): Promise<StoreValue | undefined> {
  return Promise.race([
    mgmt.read(blockAt(inst, key, `observe/${path}`)),
    sleep(20_000).then(() => {
      throw new Error(`observe ${path} wedged`);
    }),
  ]);
}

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

const checkpoint = async (mgmt: ManagementStore, inst: number): Promise<number> =>
  checkpointOf(await mgmt.write(`instances/outstanding/${inst}/checkpoints`, {}));

/// Block `key`'s memory and globals as checkpoint `id` holds them.
async function image(mgmt: ManagementStore, id: number, key: string): Promise<string> {
  const entry = (await mgmt.read(`checkpoints/${id}/blocks/${encodeComponent(key)}`)) as Record<string, unknown>;
  return canonicalText({ memory: entry["memory"] as StoreValue, globals: entry["globals"] as StoreValue });
}

const pageNames = async (mgmt: ManagementStore): Promise<string[]> =>
  Object.keys((await mgmt.read("pages")) as Record<string, unknown>);

/// The counter's four counter pages as `observe/pages` reads them, at
/// stamp `n`.
const countersAt = (n: number): number[] => [n, n - (n % 16), n - (n % 256), n - (n % 4096)];

const release = (mgmt: ManagementStore, inst: number): Promise<string> =>
  mgmt.write(`instances/outstanding/${inst}`, null);

const step = (mgmt: ManagementStore, inst: number, budget: number, key = "held/c"): Promise<string> =>
  mgmt.write(blockAt(inst, key, "step"), { budget });

const turnOf = async (mgmt: ManagementStore, inst: number, key = "held/c"): Promise<Record<string, unknown>> =>
  (await mgmt.read(blockAt(inst, key, "turn"))) as Record<string, unknown>;

// === 11. In place ===

test("11. observation in place rolls back", async () => {
  for (const [name, hinted] of [
    ["turn-counter.wasm", true],
    ["turn-counter-nohint.wasm", false],
  ] as const) {
    const mgmt = store({ verify: true, record: true });
    const inst = await spawn(mgmt, name, HELD);
    const held = await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
    const recorded = mgmt.transcript("held/c");
    // Never captured: the first observation's base is a full capture.
    assert.deepEqual(await pageNames(mgmt), []);
    assert.equal(await observe(mgmt, inst, "held/c", "count"), 3000, `hinted ${hinted}`);
    assert.ok((await pageNames(mgmt)).length >= 4);
    // Two checkpoints, so the hint's own report in page 0 is settled.
    await checkpoint(mgmt, inst);
    const before = await checkpoint(mgmt, inst);
    assert.deepEqual(await observe(mgmt, inst, "held/c", "pages"), countersAt(3000));
    assert.notEqual(await observe(mgmt, inst, "held/c", "hash"), undefined);
    assert.equal(await observe(mgmt, inst, "held/c", "nothing"), undefined);
    const afterward = await checkpoint(mgmt, inst);
    assert.equal(
      await image(mgmt, before, "held/c"),
      await image(mgmt, afterward, "held/c"),
      `hinted ${hinted}: the observations left a trace`,
    );
    // Nothing recorded, nothing changed in the Block's turns.
    assert.equal(mgmt.transcript("held/c"), recorded);
    assert.deepEqual(await turnOf(mgmt, inst), held);
    // It goes on from where it was: the next step's count follows, and the
    // step's own writes survive the observation (its base is the step's
    // boundary, not the one before).
    await step(mgmt, inst, 7);
    assert.equal(await observe(mgmt, inst, "held/c", "count"), 3007);
    assert.deepEqual(await observe(mgmt, inst, "held/c", "pages"), countersAt(3007));
    await release(mgmt, inst);
  }

  // A hint that never reports the arena: verification fails the
  // observation `conflict`, and the Block is rolled back all the same.
  const mgmt = store({ verify: true });
  const inst = await spawn(mgmt, "turn-counter-badhint.wasm", HELD);
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  await checkpoint(mgmt, inst);
  const before = await checkpoint(mgmt, inst);
  const refused = await refusal(observe(mgmt, inst, "held/c", "count"));
  assert.equal(refused.code, status.CONFLICT);
  assert.match(refused.message, /under-reported page 6/);
  const afterward = await checkpoint(mgmt, inst);
  assert.equal(await image(mgmt, before, "held/c"), await image(mgmt, afterward, "held/c"));
  await release(mgmt, inst);
});

test("a held fork observes the past", async () => {
  const mgmt = store({ verify: true });
  const inst = await spawn(mgmt, "turn-counter.wasm", HELD);
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  const hash = await observe(mgmt, inst, "held/c", "hash");
  const id = await checkpoint(mgmt, inst);
  // The original moves on.
  await step(mgmt, inst, 2000);
  assert.equal(await observe(mgmt, inst, "held/c", "count"), 5000);
  const fork = instanceOf(await mgmt.write("instances", { from: { path: `checkpoints/${id}` }, start: "held" }));
  for (let i = 0; i < 2; i += 1) {
    assert.equal(await observe(mgmt, fork, "held/c#2", "count"), 3000);
    assert.deepEqual(await observe(mgmt, fork, "held/c#2", "pages"), countersAt(3000));
    assert.equal(canonicalText(await observe(mgmt, fork, "held/c#2", "hash")), canonicalText(hash));
  }
  await release(mgmt, fork);
  assert.equal(await observe(mgmt, inst, "held/c", "count"), 5000);
  await release(mgmt, inst);
});

// === 12. Confined ===

test("12. observation turns are confined", async () => {
  const mgmt = store();
  // A write to the console, a read of `iso/random/int`, a read of an
  // unwired peer path: refused `permission_denied` (-2); `memory.grow`: -1.
  const refused = [-2, -2, -2, -1];
  const inst = await spawn(mgmt, "turn-counter.wasm", HELD);
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  assert.deepEqual(await observe(mgmt, inst, "held/c", "probe"), refused);
  // A running Block's live view is confined alike.
  const live = await spawn(mgmt, "turn-counter.wasm", ["1000000000"]);
  await turnWhen(mgmt, live, "held/c#2", statusIs("running"));
  assert.deepEqual(await observe(mgmt, live, "held/c#2", "probe"), refused);
  const ran = await observe(mgmt, live, "held/c#2", "count");
  assert.ok(typeof ran === "number" && ran > 0, String(ran));
  await release(mgmt, live);
  // Observation is read-only.
  const written = await refusal(mgmt.write(blockAt(inst, "held/c", "observe/count"), 1));
  assert.equal(written.code, status.PERMISSION_DENIED);
  await release(mgmt, inst);
});

test("a module that is not checkpointable is never observed", async () => {
  // `turn-stopper` keeps its turn count in a global it does not export.
  const mgmt = store();
  const inst = await spawn(mgmt, "turn-stopper.wasm", []);
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  const refused = await refusal(observe(mgmt, inst, "held/c", "count"));
  assert.equal(refused.code, status.CONFLICT);
  assert.match(refused.message, /not checkpointable/);
  await release(mgmt, inst);
});

// === 24, observe half: interleaved turns keep the scheduling state ===

test("24. an observe turn keeps an idle Block's scheduling state and wake set", async () => {
  const mgmt = store({ record: true });
  const inst = await spawn(mgmt, "turn-counter.wasm", HELD);
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  // Stepped into its idle phase (at 5000), still held by its stop hold.
  await step(mgmt, inst, 2000);
  const before = await turnOf(mgmt, inst);
  assert.equal(before["status"], "idle");
  assert.notEqual(before["wake"], undefined);
  // An observe turn — which the counter answers with `2` — leaves it idle,
  // its wake set in force, its turns uncounted, its run not ended.
  assert.equal(await observe(mgmt, inst, "held/c", "count"), 5000);
  assert.deepEqual(await turnOf(mgmt, inst), before);
  await mgmt.write(blockAt(inst, "held/c", "turn"), { resume: true });
  await turnWhen(mgmt, inst, "held/c", (turn) => (turn["turns"] as number) > (before["turns"] as number));
  await release(mgmt, inst);
  const reasons = (mgmt.transcript("held/c") ?? "")
    .split("\n")
    .filter((line) => line !== "")
    .map((line) => JSON.parse(line) as { op: string; woke?: { reason: string } })
    .filter((line) => line.op === "turn")
    .map((line) => line.woke?.reason);
  // The ordinary turn after the step's idle return is a wake; observe
  // turns are on no transcript.
  assert.equal(reasons[reasons.indexOf("step") + 1], "wake");
  assert.ok(!reasons.includes("observe"));
});

// === 25, observe half: never from inside a turn ===

test("25. a Block's read of its own observation path is refused at once", async () => {
  // The path is class `observation` (the store's `meta` says so), so the
  // read is witnessed on the session log, not recorded.
  const session = new SessionLog();
  const mgmt = store({ manageImport: "manage", session: (event) => session.witness(event) });
  const started = performance.now();
  const inst = await spawn(mgmt, "turn-selfobserve.wasm", [], {
    imports: { manage: "this management store" },
    wiring: ["c:/services/manage -> $manage"],
  });
  const ended = await mgmt.read(`instances/outstanding/${inst}/wait`);
  assert.deepEqual(ended, { name: "c", state: "stopped", code: 0 });
  assert.ok(performance.now() - started < 10_000);
  const read = session.entries.find((entry) => entry.op === "read" && entry.path.endsWith("/observe/count"));
  assert.equal(read?.outcome, "failed:permission_denied");
  await release(mgmt, inst);
});

// === 27. Viewers ===

/// A seeded counter run to 12000 (verifying, recorded, its session and
/// observation logs kept), with a viewer pulling `observe/count`, `pages`
/// and `probe` at random times while it runs, when `viewed`; checkpointed
/// mid-run from outside, when `capture`. Its transcript, session log,
/// observation log, the checkpoint, and its store.
async function viewedRun(
  viewed: boolean,
  seed: number,
  restore?: { transcript: string; checkpoint: NonNullable<ViewedRun["checkpoint"]> },
): Promise<ViewedRun> {
  const session = new SessionLog();
  const observations = new SessionLog();
  const transcripts = restore === undefined ? undefined : (): string => restore.transcript;
  const mgmt = store({
    determinism: { mode: "seeded", seed: 7 },
    verify: true,
    record: restore === undefined,
    session: (event) => session.witness(event),
    observationLog: (event) => observations.witness(event),
    ...(transcripts === undefined ? {} : { transcripts }),
  });
  let inst: number;
  const key = "v/c";
  let taken: ViewedRun["checkpoint"];
  if (restore === undefined) {
    const artifact = await blob(mgmt, await fixture("turn-counter.wasm"));
    inst = instanceOf(
      await mgmt.write("instances", { assembly: "v", blocks: { c: { artifact, args: ["12000"] } }, public: "c" }),
    );
  } else {
    // The checkpoint's items, then the checkpoint, then a restore that
    // replays the transcript from its cursor.
    const from = restore.checkpoint;
    for (const [item, bytes] of Object.entries(from.items)) {
      await mgmt.write(item.split("/")[0] as string, bytes);
    }
    const id = checkpointOf(await mgmt.write("checkpoints", from.value));
    inst = instanceOf(
      await mgmt.write("instances", { from: { path: `checkpoints/${id}` }, replay: { "v/c": "recorded" } }),
    );
  }
  let done = false;
  let answered = 0;
  let rng = BigInt(seed);
  const viewer = (async () => {
    while (viewed && !done) {
      rng = BigInt.asUintN(64, rng * 6364136223846793005n + 1442695040888963407n);
      const path = ["count", "pages", "probe"][Number((rng >> 33n) % 3n)] as string;
      try {
        if ((await mgmt.read(blockAt(inst, key, `observe/${path}`))) !== undefined) answered += 1;
      } catch {
        // A pull at the run's end is refused; the run is what counts.
      }
      await sleep(Number((rng >> 40n) % 3n));
    }
  })();
  if (restore === undefined) {
    // Checkpointed from outside mid-run (a capture adds no transcript
    // line): what the replay restores.
    await turnWhen(mgmt, inst, key, (turn) => (turn["turns"] as number) >= 3);
    const id = await checkpoint(mgmt, inst);
    const value = await mgmt.read(`checkpoints/${id}`);
    const items: Record<string, StoreValue> = {};
    const names = (v: unknown, out: string[] = []): string[] => {
      if (v !== null && typeof v === "object" && !(v instanceof Uint8Array)) {
        const map = v as Record<string, unknown>;
        if (typeof map["path"] === "string" && Object.keys(map).length === 1) out.push(map["path"]);
        else for (const member of Object.values(map)) names(member, out);
      }
      return out;
    };
    for (const item of names(value)) items[item] = (await mgmt.read(item)) as StoreValue;
    taken = { value: value as StoreValue, items };
  }
  const status_ = (await Promise.race([
    mgmt.read(`instances/outstanding/${inst}/wait`),
    sleep(60_000).then(() => "timed out"),
  ])) as Record<string, unknown>;
  done = true;
  await viewer;
  assert.deepEqual(status_, { name: "c", state: "stopped", code: 0 });
  if (viewed) assert.ok(answered > 0, "the viewer saw nothing");
  const transcript = mgmt.transcript(key) ?? "";
  await release(mgmt, inst);
  const run: ViewedRun = {
    transcript,
    session: session.entries.map(({ seq: _, ...entry }) => entry),
    observations: observations.entries,
  };
  if (taken !== undefined) run.checkpoint = taken;
  return run;
}

interface ViewedRun {
  transcript: string;
  session: Omit<SessionEntry, "seq">[];
  observations: SessionEntry[];
  checkpoint?: { value: StoreValue; items: Record<string, StoreValue> };
}

test("27. viewers leave recordings and replays alone", async () => {
  const plain = await viewedRun(false, 1);
  assert.deepEqual(plain.observations, []);
  const viewed = await viewedRun(true, 2);
  assert.equal(viewed.transcript, plain.transcript, "a viewer changed the transcript");
  assert.deepEqual(viewed.session, plain.session, "a viewer changed the session log");
  // The refusals are witnessed apart, never recorded.
  assert.ok(viewed.observations.some((entry) => entry.outcome === "failed:permission_denied"));
  assert.ok(!viewed.transcript.includes("iso/console/tx"));
  assert.ok(!viewed.transcript.includes("iso/server/observe"));
  // Replayed from the mid-run checkpoint, viewed at other times: no
  // divergence (a diverging replay fails the Block), nothing recorded.
  const checkpointed = viewed.checkpoint as NonNullable<ViewedRun["checkpoint"]>;
  await viewedRun(true, 3, { transcript: viewed.transcript, checkpoint: checkpointed });
});

test("27. a leaky live view fails its Block under verification; a heap-allocating one is refused every delivery", async () => {
  const mgmt = store({ verify: true });
  const inst = await spawn(mgmt, "turn-counter-leaky.wasm", ["1000000000"]);
  await turnWhen(mgmt, inst, "held/c", statusIs("running"));
  const failed = await refusal(observe(mgmt, inst, "held/c", "count"));
  assert.equal(failed.code, status.CONFLICT);
  assert.match(failed.message, /outside its arena/);
  const ended = (await mgmt.read(`instances/outstanding/${inst}/wait`)) as Record<string, unknown>;
  assert.equal(ended["state"], "failed");
  await release(mgmt, inst);

  // Unverified (its allocator's own state is outside the arena): its
  // Requests go unanswered, and it runs on.
  const heap = store();
  const running = await spawn(heap, "turn-counter-heapalloc.wasm", ["1000000000"]);
  await turnWhen(heap, running, "held/c", statusIs("running"));
  const unanswered = await refusal(observe(heap, running, "held/c", "count"));
  assert.equal(unanswered.code, status.DEADLINE_EXCEEDED);
  assert.equal(((await heap.read(`instances/outstanding/${running}`)) as Record<string, unknown>)["state"], "running");
  await release(heap, running);
});

// === 28. References never have effects ===

test("28. references never have effects", async () => {
  const observations = new SessionLog();
  const mgmt = store({ record: true, observationLog: (event) => observations.witness(event) });
  const inst = await spawn(mgmt, "turn-counter.wasm", HELD);
  const held = await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  await checkpoint(mgmt, inst);
  const recorded = mgmt.transcript("held/c");
  // Every Reference the store lists, followed (to a depth of 12): a walk
  // as `check_read_consistency` makes it.
  const seen = new Set<string>();
  const walk = async (path: string, depth: number): Promise<void> => {
    if (depth > 12 || seen.has(path)) return;
    seen.add(path);
    const value = await mgmt.read(path);
    const links: string[] = [];
    const collect = (v: unknown): void => {
      if (v === null || typeof v !== "object" || v instanceof Uint8Array) return;
      if (Array.isArray(v)) {
        v.forEach(collect);
        return;
      }
      const map = v as Record<string, unknown>;
      const keys = Object.keys(map);
      if (typeof map["path"] === "string" && keys.every((k) => k === "path" || k === "type")) {
        links.push(map["path"]);
        return;
      }
      Object.values(map).forEach(collect);
    };
    collect(value);
    for (const link of links) await walk(link, depth + 1);
  };
  await walk("", 0);
  assert.ok(seen.size > 10, String(seen.size));
  assert.equal(mgmt.transcript("held/c"), recorded);
  assert.deepEqual(await turnOf(mgmt, inst), held);
  assert.equal(observations.entries.length, 0);
  // Named, never linked.
  const node = (await mgmt.read(blockAt(inst, "held/c", ""))) as Record<string, Record<string, unknown>>;
  const observeAt = blockAt(inst, "held/c", "observe");
  assert.equal(node["endpoints"]?.["observe"], observeAt);
  for (const beneath of ["", "/count", "/a/b"]) {
    const meta = (await mgmt.read(`meta/${observeAt}${beneath}`)) as Record<string, unknown>;
    assert.equal(meta["class"], "observation", beneath);
    assert.equal(meta["writable"], false, beneath);
  }
  // Following the string runs one observation turn, witnessed apart.
  assert.equal(await mgmt.read(`${observeAt}/count`), 3000);
  const witnessed: SessionEntry[] = observations.entries;
  for (const path of ["iso/turn/woke", "iso/server/observe/pending"]) {
    assert.ok(
      witnessed.some((entry) => entry.path === path),
      `${path}: ${canonicalText(witnessed as unknown as StoreValue)}`,
    );
  }
  assert.equal(mgmt.transcript("held/c"), recorded);
  await release(mgmt, inst);
});

// === The native review's findings ===

test("an arena page is put back, held and live", async () => {
  for (const [args, state] of [
    [HELD, "stopped"],
    [["1000000000"], "running"],
  ] as const) {
    const mgmt = store();
    const inst = await spawn(mgmt, "turn-counter-arena-writer.wasm", [...args]);
    await turnWhen(mgmt, inst, "held/c", statusIs(state));
    for (let i = 0; i < 2; i += 1) {
      assert.equal(await observe(mgmt, inst, "held/c", "leak"), 0, `${state}: the arena kept an observation turn's write`);
    }
    await release(mgmt, inst);
  }
});

test("an observation leaves the stamp alone", async () => {
  const mgmt = store();
  const inst = await spawn(mgmt, "turn-counter-stamper.wasm", HELD);
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  const before = await checkpoint(mgmt, inst);
  await observe(mgmt, inst, "held/c", "count");
  const afterward = await checkpoint(mgmt, inst);
  for (const id of [before, afterward]) {
    assert.equal(await mgmt.read(`checkpoints/${id}/blocks/${encodeComponent("held/c")}/stamp`), 3000);
    assert.deepEqual(await mgmt.read(`checkpoints/${id}/blocks/${encodeComponent("held/c")}/globals/turn_stamp`), {
      i64: 3000,
    });
  }
  assert.equal((await turnOf(mgmt, inst))["stamp"], 3000);
  await release(mgmt, inst);
});

test("rollback bases leave no pages behind", async () => {
  const mgmt = store();
  const inst = await spawn(mgmt, "turn-counter.wasm", HELD);
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  const counts: number[] = [];
  for (let n = 1; n <= 6; n += 1) {
    await step(mgmt, inst, 7);
    await observe(mgmt, inst, "held/c", "count");
    assert.deepEqual(await observe(mgmt, inst, "held/c", "pages"), countersAt(3000 + 7 * n), `after step ${n}`);
    counts.push((await pageNames(mgmt)).length);
  }
  // The last base goes when the Block next runs.
  await step(mgmt, inst, 7);
  assert.ok(counts.every((n) => n <= 6), String(counts));
  assert.deepEqual(await pageNames(mgmt), []);
  await release(mgmt, inst);
});

test("base pages go with the last base, and uploads stay", async () => {
  const mgmt = store();
  const one = await spawn(mgmt, "turn-counter.wasm", HELD);
  await turnWhen(mgmt, one, "held/c", statusIs("stopped"));
  const two = await spawn(mgmt, "turn-counter.wasm", HELD);
  await turnWhen(mgmt, two, "held/c#2", statusIs("stopped"));
  // Two bases; the second stores only the pages the first did not.
  await observe(mgmt, one, "held/c", "count");
  const first = await pageNames(mgmt);
  await observe(mgmt, two, "held/c#2", "count");
  const all = await pageNames(mgmt);
  assert.ok(first.every((page) => all.includes(page)));
  // The first base goes; the pages the second names stay, shared ones too.
  await step(mgmt, one, 7);
  const left = await pageNames(mgmt);
  assert.ok(all.filter((page) => !first.includes(page)).every((page) => left.includes(page)));
  const shared = left.filter((page) => first.includes(page));
  assert.ok(shared.length >= 2, `${first} ${left}`);
  // A user uploads one of the shared pages while the second base holds it.
  const bytes = (await mgmt.read(`pages/${shared[0] as string}`)) as Uint8Array;
  await mgmt.write("pages", bytes);
  // The second base goes too: only the upload stays.
  await step(mgmt, two, 7, "held/c#2");
  assert.deepEqual(await pageNames(mgmt), [shared[0]]);
  // A base that stores the uploaded bytes again leaves them too.
  await observe(mgmt, two, "held/c#2", "count");
  await step(mgmt, two, 7, "held/c#2");
  assert.deepEqual(await pageNames(mgmt), [shared[0]]);
  await release(mgmt, one);
  await release(mgmt, two);
});

test("a capture drops the rollback base", async () => {
  const mgmt = store();
  const inst = await spawn(mgmt, "turn-counter-reporting.wasm", HELD);
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  await step(mgmt, inst, 7);
  // The base's own call reported the step's pages besides 0 and 6.
  assert.notEqual(await observe(mgmt, inst, "held/c", "report"), 65);
  await checkpoint(mgmt, inst);
  for (let i = 0; i < 2; i += 1) assert.equal(await observe(mgmt, inst, "held/c", "report"), 65);
  await release(mgmt, inst);
});

test("tight viewers leave a running Block its turns", async () => {
  for (const viewers of [1, 4, 16]) {
    const mgmt = store();
    const inst = await spawn(mgmt, "turn-counter.wasm", ["1000000000", "0"]);
    await turnWhen(mgmt, inst, "held/c", (turn) => (turn["turns"] as number) > 0);
    let done = false;
    let answered = 0;
    const tasks = Array.from({ length: viewers }, async () => {
      while (!done) {
        try {
          if ((await mgmt.read(blockAt(inst, "held/c", "observe/count"))) !== undefined) answered += 1;
        } catch {
          // A pull refused at the end counts nothing.
        }
      }
    });
    await sleep(100);
    const turns0 = (await turnOf(mgmt, inst))["turns"] as number;
    const answered0 = answered;
    await sleep(400);
    const answered1 = answered;
    const turns1 = (await turnOf(mgmt, inst))["turns"] as number;
    done = true;
    await Promise.all(tasks);
    const turns = turns1 - turns0;
    const seen = answered1 - answered0;
    assert.ok(seen > 0, `viewers ${viewers}: nothing answered`);
    assert.ok(seen <= viewers * (turns + 2), `viewers ${viewers}: ${seen} answered over ${turns} ordinary turns`);
    await release(mgmt, inst);
  }
});

// === The second review's findings ===

test("a checkpoint naming a global the module does not export is refused: the host's pin is never restored", async () => {
  const mgmt = store();
  const inst = await spawn(mgmt, "turn-counter.wasm", HELD);
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  const id = await checkpoint(mgmt, inst);
  const value = cloneValue(await mgmt.read(`checkpoints/${id}`)) as Record<string, Record<string, Record<string, Record<string, unknown>>>>;
  (value["blocks"]?.["held/c"]?.["globals"] as Record<string, unknown>)[PIN_GLOBAL] = { i32: 1 };
  const forged = checkpointOf(await mgmt.write("checkpoints", value as unknown as StoreValue));
  for (const start of ["held", "running"]) {
    const refused = await refusal(mgmt.write("instances", { from: { path: `checkpoints/${forged}` }, start }));
    assert.equal(refused.code, status.CONFLICT);
    assert.match(refused.message, /exports no global/);
  }
  await release(mgmt, inst);
});

test("a module that cannot be rewritten to pin its memory runs as given, not checkpointable", async () => {
  const counter = new Uint8Array(await fixture("turn-counter.wasm"));
  const mgmt = store();
  // The counter grows its memory: it runs rewritten, its pin the host's.
  const plain = await mgmt.compile("counter", counter);
  assert.equal(plain.pinned, true);
  assert.equal(plain.shape.reason, undefined);
  // One that already exports the pin's name is not rewritten.
  const clash = await mgmt.compile("clash", pinnable(counter) as Uint8Array);
  assert.equal(clash.pinned, false);
  assert.match(clash.shape.reason ?? "", /could not be rewritten to pin its memory: it already exports/);
  // A 64-bit memory that grows (obsprobe's m64): refused, not a failed compile.
  const m64 = Uint8Array.from([
    0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, 0x01, 0x05, 0x01, 0x60, 0x00, 0x01, 0x7e, 0x03, 0x02, 0x01,
    0x00, 0x05, 0x03, 0x01, 0x04, 0x01, 0x07, 0x0e, 0x02, 0x06, 0x6d, 0x65, 0x6d, 0x6f, 0x72, 0x79, 0x02, 0x00,
    0x01, 0x67, 0x00, 0x00, 0x0a, 0x08, 0x01, 0x06, 0x00, 0x42, 0x01, 0x40, 0x00, 0x0b,
  ]);
  const wide = await mgmt.compile("m64", m64);
  assert.equal(wide.pinned, false);
  assert.match(wide.shape.reason ?? "", /64-bit memory/);
  // A rewrite the engine refuses: the module runs as given, with the reason.
  const real = WebAssembly.compile;
  WebAssembly.compile = ((bytes: BufferSource) => {
    if ((bytes as Uint8Array).length !== counter.length) return Promise.reject(new Error("refused by the engine"));
    return real(bytes);
  }) as typeof WebAssembly.compile;
  try {
    const refused = await mgmt.compile("refused", counter);
    assert.equal(refused.pinned, false);
    assert.match(refused.shape.reason ?? "", /refused by the engine/);
  } finally {
    WebAssembly.compile = real;
  }
});

test("a held shutdown while a base is hashed serves the batch no live view", async () => {
  const mgmt = store();
  const inst = await spawn(mgmt, "turn-counter.wasm", HELD);
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  // The instance is shut down while its first base is hashed (never
  // captured, the base is a full capture).
  const subtle = crypto.subtle as unknown as { digest: (...args: unknown[]) => Promise<ArrayBuffer> };
  const real = subtle.digest;
  let first = true;
  subtle.digest = function (this: unknown, ...args: unknown[]) {
    if (first) {
      first = false;
      void release(mgmt, inst);
    }
    return real.apply(crypto.subtle, args);
  };
  try {
    const refused = await refusal(observe(mgmt, inst, "held/c", "count"));
    assert.equal(refused.code, status.CONFLICT);
    assert.match(refused.message, /shut down while held/);
  } finally {
    subtle.digest = real;
  }
  assert.equal(first, false);
  const ended = mgmt.instance(inst);
  assert.equal(ended, undefined);
});

test("a held shutdown between a batch's turns serves the rest of the batch no live view", async () => {
  // `turn-observe-one` takes one Request per observation turn, so a batch
  // of two spans two turns. The instance is shut down during the first
  // (from the observation log's witness of the turn's own take): the
  // second must not run, as a live view of a Block ended at its gate.
  let shut: (() => void) | undefined;
  const mgmt = store({
    observationLog: () => {
      const once = shut;
      shut = undefined;
      once?.();
    },
  });
  const inst = await spawn(mgmt, "turn-observe-one.wasm", []);
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  shut = () => void release(mgmt, inst);
  const instance = mgmt.instance(inst);
  assert.ok(instance !== undefined);
  // Both in one batch: the first through the store (an action of its own,
  // as a held observation is), the second posted beside it.
  const first = observe(mgmt, inst, "held/c", "a");
  const second = instance.observations.post("b", "held/c");
  // The first was taken in place and left unanswered.
  assert.equal((await refusal(first)).code, status.DEADLINE_EXCEEDED);
  const refused = await refusal(second);
  assert.equal(refused.code, status.CONFLICT, refused.message);
  assert.match(refused.message, /shut down while held/);
});

test("the pin is let go: an ordinary turn after an observation grows memory", async () => {
  const mgmt = store();
  const inst = await spawn(mgmt, "turn-counter-grower.wasm", HELD);
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  assert.deepEqual(await observe(mgmt, inst, "held/c", "probe"), [-2, -2, -2, -1]);
  // The grower traps in any ordinary turn whose `memory.grow` is refused.
  await step(mgmt, inst, 7);
  assert.equal(await observe(mgmt, inst, "held/c", "count"), 3007);
  await release(mgmt, inst);
});

test("a viewer never delays a time wake: an idle wait it breaks is resumed", async () => {
  // The sleeper idles three times, on `iso/time/after/100` alone. A viewer
  // pulls throughout; every observation turn it gets breaks an idle wait,
  // which must resume, not begin again — so exactly three waits begin,
  // however the pulls fall (a restarted wait also never ends while the
  // viewer pulls faster than 100 ms).
  const mgmt = store();
  const inst = await spawn(mgmt, "turn-after-sleeper.wasm", []);
  const instance = mgmt.instance(inst);
  assert.ok(instance !== undefined);
  let done = false;
  const viewer = (async () => {
    while (!done) {
      await mgmt.read(blockAt(inst, "held/c", "observe/count")).catch(() => undefined);
      await sleep(5);
    }
  })();
  const ended = await Promise.race([
    mgmt.read(`instances/outstanding/${inst}/wait`),
    sleep(20_000).then(() => "starved"),
  ]);
  done = true;
  await viewer;
  assert.deepEqual(ended, { name: "c", state: "stopped", code: 0 });
  assert.equal(instance.idleWaitsBegun, 3);
  assert.ok(instance.idleBatchesServed > 0, "no observation was served while it idled");
  await release(mgmt, inst);
});

test("observation turns read only observation-class host paths: a peer's, the network's", async () => {
  // A host store at the counter's peer path, its `count` described as each
  // case says; the probe's third status is its read's.
  const cases: [Record<string, unknown>, number][] = [
    [{ readable: true, class: "observation" }, 0],
    [{ readable: true, class: "input" }, -2],
    [{ readable: false, writable: true, class: "observation" }, -2],
    // Blocking: tried once, and absent (1) when it would wait.
    [{ readable: true, blocking: true, consuming: false, class: "observation" }, 1],
  ];
  for (const [descriptor, want] of cases) {
    const witnessed = new SessionLog();
    const peer = {
      read: (path: string): StoreValue | undefined =>
        path === "meta" ? { count: descriptor as StoreValue } : path === "meta/count" ? (descriptor as StoreValue) : path === "count" ? 7 : undefined,
      write: (path: string): string => path,
      tryRead: () => WOULD_WAIT,
    };
    const mgmt = store({ imports: { peer }, observationLog: (event) => witnessed.witness(event) });
    const inst = await spawn(mgmt, "turn-counter.wasm", HELD, {
      imports: { peer: "a peer" },
      wiring: ["c:/services/peer -> $peer"],
    });
    await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
    const probe = (await observe(mgmt, inst, "held/c", "probe")) as number[];
    assert.equal(probe[2], want, canonicalText(descriptor as StoreValue));
    assert.ok(witnessed.entries.some((entry) => entry.path === "services/peer/count"));
    await release(mgmt, inst);
  }
  // The network: wired, but its paths are no observation's.
  const views: Views = new Map();
  const mgmt = store({ network: memoryNetworks(views) });
  const inst = await spawn(mgmt, "turn-counter-netprobe.wasm", HELD, {
    imports: { net: "the network" },
    wiring: ["c:/services/net -> $net"],
  });
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  assert.deepEqual(await observe(mgmt, inst, "held/c", "probe"), [-2, -2, -2, -1]);
  assert.notEqual(views.get("held/c")?.read("policy"), undefined, "the path is served outside observation turns");
  await release(mgmt, inst);
});

test("a live view puts the running Block's globals back", async () => {
  const mgmt = store();
  const inst = await spawn(mgmt, "turn-counter-stamper.wasm", ["1000000000"]);
  await turnWhen(mgmt, inst, "held/c", statusIs("running"));
  // Its observation turn sets `turn_stamp` to 999999.
  await observe(mgmt, inst, "held/c", "count");
  await mgmt.write(`instances/outstanding/${inst}/paused`, true);
  const id = await checkpoint(mgmt, inst);
  const stamp = (await mgmt.read(`checkpoints/${id}/blocks/${encodeComponent("held/c")}/globals/turn_stamp/i64`)) as number;
  assert.ok(stamp < 999999, `the observation's stamp leaked: ${stamp}`);
  assert.equal((await turnOf(mgmt, inst))["stamp"], stamp);
  await release(mgmt, inst);
});

test("an observation turn's ret record outside the arena is refused before the read or write", async () => {
  // `turn-counter-strayret` puts its probe's read and write ret records
  // outside the arena. Verified, a running Block whose observation turn
  // wrote outside its arena fails: the refused imports wrote nothing.
  const mgmt = store({ verify: true });
  const inst = await spawn(mgmt, "turn-counter-strayret.wasm", ["1000000000"]);
  await turnWhen(mgmt, inst, "held/c", statusIs("running"));
  assert.deepEqual(await observe(mgmt, inst, "held/c", "probe"), [-2, -2, -2, -1]);
  assert.equal(((await mgmt.read(`instances/outstanding/${inst}`)) as Record<string, unknown>)["state"], "running");
  await release(mgmt, inst);
});

test("shutting a held instance down refuses the observations it never served", async () => {
  const mgmt = store();
  const inst = await spawn(mgmt, "turn-counter.wasm", HELD);
  const stopped = await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  const instance = mgmt.instance(inst);
  assert.ok(instance !== undefined);
  // Posted, then shut down before the instance looks: refused, never run
  // as a live view of a Block that ends at its gate.
  const pending = instance.observations.post("count", "held/c");
  await release(mgmt, inst);
  const refused = await refusal(pending);
  assert.equal(refused.code, status.CONFLICT);
  assert.match(refused.message, /shut down while held/);
  assert.equal(instance.turnValue()["turns"], stopped["turns"]);
});
