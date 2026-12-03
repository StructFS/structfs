// The checkpoint half of spec 16's cross-host fixtures: the run both hosts
// checkpoint and export (featherweight-runtime's
// `tests/checkpoints_cross_host.rs` is the native side), shared by
// test/checkpoints.test.ts and test/record-fixture.ts (which writes
// `checkpoint-js.json`).
//
// The run: seed 7, block `held/c`, the turn counter counting toward 100000
// with a 600 s deadline, captured idle at tick 5000 — its console watch
// never fires (nobody types into the console). The export is one Value
// JSON document: `{checkpoint, items, answers}` — the checkpoint value,
// every page and blob it names, and what a fork of it answers for `count`
// and `hash`.

import { readFile } from "node:fs/promises";

import { referenceOf } from "../archive.ts";
import { NullConsole } from "../console.ts";
import type { InstanceNetwork } from "../instance.ts";
import { ManagementStore } from "../manage.ts";
import { ResumeView } from "../net-resume.ts";
import { MemoryNetwork } from "../net-store.ts";
import { encodeComponent } from "../namecode.ts";
import { type StoreValue } from "../structfs-host.ts";
import { encodeValueJson } from "../value-json.ts";

/// A console nobody types into: never ready.
export class QuietConsole extends NullConsole {
  override readiness(): { readable: number; eof: boolean } {
    return { readable: 0, eof: false };
  }
}

export const SEED = 7;

export const fixture = (name: string): Promise<Buffer> => readFile(new URL(`./fixtures/${name}`, import.meta.url));

/// Every store a test opened (`opened`), closed at the end of its file
/// (`closeAll`), so an instance a failed test left running never keeps
/// the test process alive.
const stores: ManagementStore[] = [];

export const opened = (store: ManagementStore): ManagementStore => {
  stores.push(store);
  return store;
};

export const closeAll = (): void => {
  for (const store of stores.splice(0)) store.close();
};

/// A management store as the cross-host run's: seeded, quiet consoles.
export const seededStore = (seed = SEED, options: ConstructorParameters<typeof ManagementStore>[0] = {}): ManagementStore =>
  opened(new ManagementStore({ determinism: { mode: "seeded", seed }, console: () => new QuietConsole(), ...options }));

/// Put `wasm` in `mgmt`'s blobs: its path.
export const blob = (mgmt: ManagementStore, wasm: Uint8Array): Promise<string> =>
  mgmt.write("blobs", new Uint8Array(wasm));

/// A one-Block definition `held` of `artifact` (a blob path).
export const definition = (artifact: string, args: string[], extra: Record<string, unknown> = {}): Record<string, unknown> => ({
  assembly: "held",
  blocks: { c: { artifact, args } },
  public: "c",
  ...extra,
});

/// The handle id an `instances/outstanding/<i>` answer names.
export const instanceOf = (path: string): number => {
  const match = /^instances\/outstanding\/(\d+)$/.exec(path);
  if (match === null) throw new Error(`not an instance: ${path}`);
  return Number(match[1]);
};

/// The id a `checkpoints/<c>` answer names.
export const checkpointOf = (path: string): number => {
  const match = /^checkpoints\/(\d+)$/.exec(path);
  if (match === null) throw new Error(`not a checkpoint: ${path}`);
  return Number(match[1]);
};

export const blockAt = (inst: number, key: string, leaf: string): string =>
  `instances/outstanding/${inst}/blocks/${encodeComponent(key)}/${leaf}`;

const sleep = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

/// Wait until instance `inst`'s Block `key`'s `turn` satisfies `check`.
export async function turnWhen(
  mgmt: ManagementStore,
  inst: number,
  key: string,
  check: (turn: Record<string, unknown>) => boolean,
): Promise<Record<string, unknown>> {
  const until = performance.now() + 20_000;
  for (;;) {
    const turn = (await mgmt.read(blockAt(inst, key, "turn"))) as Record<string, unknown>;
    if (check(turn)) return turn;
    if (performance.now() > until) throw new Error(`${key}'s turn never got there: ${JSON.stringify(turn)}`);
    await sleep(2);
  }
}

export const statusIs =
  (status: string) =>
  (turn: Record<string, unknown>): boolean =>
    turn["status"] === status;

/// Every Reference path a value names.
export function links(value: unknown, out: string[] = []): string[] {
  const link = referenceOf(value);
  if (link !== undefined) {
    if (!out.includes(link.path)) out.push(link.path);
    return out;
  }
  if (Array.isArray(value)) for (const item of value) links(item, out);
  else if (value !== null && typeof value === "object" && !(value instanceof Uint8Array)) {
    for (const item of Object.values(value)) links(item, out);
  }
  return out;
}

/// What a fork of checkpoint `id` answers for `count` and `hash`, each
/// from a fork of its own.
export async function answers(mgmt: ManagementStore, id: number): Promise<Record<string, StoreValue>> {
  const out: Record<string, StoreValue> = {};
  for (const leaf of ["count", "hash"]) {
    const fork = await mgmt.write("instances", { from: { path: `checkpoints/${id}` } });
    out[leaf] = await mgmt.read(`${fork}/store/${leaf}`);
    await mgmt.write(fork, null);
  }
  return out;
}

// === A checkpoint with network state ===

/// Each Block's own view of its own in-memory network, by transcript key,
/// as featherweight-runtime's `tests/checkpoints_cross_host.rs` wires
/// `$net`.
export type Views = Map<string, ResumeView>;

export const memoryNetworks = (views: Views): InstanceNetwork => ({
  view: (key) => {
    const view = new ResumeView(new MemoryNetwork());
    views.set(key, view);
    return view;
  },
});

/// `turn-net`'s definition: the network wired at `services/net`.
export const netDefinition = (artifact: string): Record<string, unknown> => ({
  assembly: "held",
  blocks: { c: { artifact } },
  public: "c",
  imports: { net: "the network" },
  wiring: ["c:/services/net -> $net"],
});

/// What `key`'s view reads at `at`, once it is there.
export const netRead = (views: Views, key: string, at: string): StoreValue | undefined => views.get(key)?.read(at);

/// A running fork of checkpoint `id` (its Block `key`), once reconciled:
/// what its listener and connection read, and where its next connect
/// lands.
export async function netAnswers(
  mgmt: ManagementStore,
  views: Views,
  id: number,
  key: string,
): Promise<Record<string, StoreValue>> {
  const fork = await mgmt.write("instances", { from: { path: `checkpoints/${id}` } });
  const until = performance.now() + 20_000;
  while (netRead(views, key, "tcp/listeners/0/state") !== "listening") {
    if (performance.now() > until) throw new Error("never reconciled");
    await sleep(2);
  }
  const out: Record<string, StoreValue> = {};
  for (const [name, at] of [
    ["listener", "tcp/listeners/0/state"],
    ["local", "tcp/listeners/0/local"],
    ["conn", "tcp/conns/0/state"],
  ] as const) {
    out[name] = netRead(views, key, at) as StoreValue;
  }
  out["next"] = (views.get(key) as ResumeView).write("tcp/connect", { to: "127.0.0.1:80" });
  await mgmt.write(fork, null);
  return out;
}

/// `turn-net` checkpointed stopped, holding a listener and a connection,
/// and exported: the checkpoint value (its `providers` the view's state),
/// every page and blob it names, and what a running fork's network reads.
export async function exportNetwork(): Promise<string> {
  const views: Views = new Map();
  const mgmt = seededStore(SEED, { network: memoryNetworks(views) });
  const artifact = await blob(mgmt, await fixture("turn-net.wasm"));
  const inst = instanceOf(await mgmt.write("instances", netDefinition(artifact)));
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  const taken = await mgmt.write(`instances/outstanding/${inst}/checkpoints`, {});
  const value = await mgmt.read(taken);
  const items: Record<string, StoreValue> = {};
  for (const item of links(value)) items[item] = await mgmt.read(item);
  // The original is released first: the fork's view is its own anyway.
  await mgmt.write(`instances/outstanding/${inst}`, null);
  const network = await netAnswers(mgmt, views, checkpointOf(taken), "held/c#2");
  return `${encodeValueJson({ checkpoint: value, items, network })}\n`;
}

/// The units counter's cross-host run (spec 16 test 39; the native
/// `tests/turns_cross_host.rs` `record_units`), recorded here: seed 7,
/// block `cross-host/counter`, to 12000 ticks, its own breakpoint stopping
/// it at tick 1; there it is given breakpoints at tick 2500 and at beat
/// 9123, and at each stop a step of 333 beats before its release. Its
/// transcript.
export async function recordUnits(): Promise<string> {
  const mgmt = seededStore(SEED, { record: true });
  const artifact = await blob(mgmt, await fixture("turn-counter-units.wasm"));
  const inst = instanceOf(
    await mgmt.write("instances", {
      assembly: "cross-host",
      blocks: { counter: { artifact, args: ["12000", "10", "1"] } },
      public: "counter",
    }),
  );
  const key = "cross-host/counter";
  await turnWhen(mgmt, inst, key, statusIs("stopped"));
  for (const breakpoint of [{ at: 2500 }, { unit: "beats", at: 9123 }]) {
    await mgmt.write(blockAt(inst, key, "breakpoints"), breakpoint);
  }
  await mgmt.write(blockAt(inst, key, "turn"), { resume: true });
  for (;;) {
    const turn = await turnWhen(mgmt, inst, key, (turn) => turn["status"] === "finished" || turn["held"] === true);
    if (turn["status"] === "finished") break;
    await mgmt.write(blockAt(inst, key, "step"), { budget: 333, unit: "beats" });
    await mgmt.write(blockAt(inst, key, "turn"), { resume: true });
  }
  await mgmt.read(`instances/outstanding/${inst}/wait`);
  const recorded = mgmt.transcript(key) ?? "";
  mgmt.close();
  return recorded;
}

/// What a fork of checkpoint `id` (restored held, its Block `key`) reads:
/// its `turn` and breakpoints as restored, and its `turn` where it stops
/// next, once released.
export async function unitsAnswers(mgmt: ManagementStore, id: string, key: string): Promise<Record<string, StoreValue>> {
  const fork = instanceOf(await mgmt.write("instances", { from: { path: id }, start: "held" }));
  const out: Record<string, StoreValue> = {};
  // Its `time` is left out, as the native export leaves it out (there a
  // read made at once can precede the fork's taking the checkpoint's
  // clock; here the restore is done before the spawn answers).
  const { time: _, ...restored } = (await mgmt.read(blockAt(fork, key, "turn"))) as Record<string, StoreValue>;
  out["restored"] = restored;
  out["breakpoints"] = (await mgmt.read(blockAt(fork, key, "breakpoints"))) as StoreValue;
  await mgmt.write(`instances/outstanding/${fork}/paused`, false);
  await mgmt.write(blockAt(fork, key, "turn"), { resume: true });
  out["next"] = (await turnWhen(mgmt, fork, key, (turn) => turn["held"] === true)) as StoreValue;
  await mgmt.write(`instances/outstanding/${fork}`, null);
  return out;
}

/// The units counter checkpointed stopped at a breakpoint, as the native
/// `tests/checkpoints_cross_host.rs` `export_units` exports it: seed 7,
/// block `held/c`, to 12000 ticks, stopped by its own breakpoint at tick
/// 1, given breakpoints at beat 4321, tick 9000 and 50 ms of `time`,
/// released, and checkpointed at the first (its trimmed turn's rest owed).
/// The export: `{checkpoint, items, answers}`.
export async function exportUnits(): Promise<string> {
  const mgmt = seededStore();
  const artifact = await blob(mgmt, await fixture("turn-counter-units.wasm"));
  const inst = instanceOf(await mgmt.write("instances", definition(artifact, ["12000", "10", "1"])));
  await turnWhen(mgmt, inst, "held/c", statusIs("stopped"));
  for (const breakpoint of [{ unit: "beats", at: 4321 }, { at: 9000 }, { unit: "time", at: 50_000_000 }]) {
    await mgmt.write(blockAt(inst, "held/c", "breakpoints"), breakpoint);
  }
  await mgmt.write(blockAt(inst, "held/c", "turn"), { resume: true });
  await turnWhen(mgmt, inst, "held/c", (turn) => turn["held"] === true);
  const taken = await mgmt.write(`instances/outstanding/${inst}/checkpoints`, {});
  const value = await mgmt.read(taken);
  const items: Record<string, StoreValue> = {};
  for (const item of links(value)) items[item] = await mgmt.read(item);
  await mgmt.write(`instances/outstanding/${inst}`, null);
  const answers = await unitsAnswers(mgmt, taken, "held/c#2");
  mgmt.close();
  return `${encodeValueJson({ checkpoint: value, items, answers })}\n`;
}

/// The cross-host run, checkpointed and exported: the export's text.
export async function exportCounter(): Promise<string> {
  const mgmt = seededStore();
  const artifact = await blob(mgmt, await fixture("turn-counter.wasm"));
  const inst = instanceOf(await mgmt.write("instances", definition(artifact, ["100000", "600000"])));
  await turnWhen(mgmt, inst, "held/c", statusIs("idle"));
  const taken = await mgmt.write(`instances/outstanding/${inst}/checkpoints`, {});
  const value = await mgmt.read(taken);
  const items: Record<string, StoreValue> = {};
  for (const item of links(value)) items[item] = await mgmt.read(item);
  const answered = await answers(mgmt, checkpointOf(taken));
  await mgmt.write(`instances/outstanding/${inst}`, null);
  return `${encodeValueJson({ checkpoint: value, items, answers: answered })}\n`;
}
