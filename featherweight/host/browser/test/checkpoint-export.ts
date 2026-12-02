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
import { ManagementStore } from "../manage.ts";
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
