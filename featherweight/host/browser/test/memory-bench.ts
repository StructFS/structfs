// Memory of one large instance, a checkpoint of it and a held fork, as
// zaqaru's prototype measured it (RSS), on a synthetic guest
// (test/big-guest.ts). Not a test: run by hand,
//
//   node --expose-gc test/memory-bench.ts [pages] [data MiB] [filled pages]
//
// (11008 pages, 688 MiB, 7534 of them filled, and a 64 MiB data segment
// by default: zaqaru's Hubris image). Prints RSS, the JS heap and
// ArrayBuffer bytes after each step, in MiB.

import { ManagementStore } from "../manage.ts";
import { bigGuest } from "./big-guest.ts";
import { blockAt, QuietConsole, turnWhen } from "./checkpoint-export.ts";

const pages = Number(process.argv[2] ?? 11008);
const dataMiB = Number(process.argv[3] ?? 64);
// How many pages the guest fills (the rest stay zero): zaqaru's Hubris
// image held 7534 nonzero pages of 11008.
const filled = Number(process.argv[4] ?? 7534);
const gc = (globalThis as { gc?: () => void }).gc;

const mib = (n: number): string => (n / 2 ** 20).toFixed(0).padStart(6);
const rows: string[] = [];
const report = (step: string): void => {
  gc?.();
  const usage = process.memoryUsage();
  rows.push(`${step.padEnd(28)} rss ${mib(usage.rss)}  heap ${mib(usage.heapUsed)}  external ${mib(usage.external)}  arrayBuffers ${mib(usage.arrayBuffers)}`);
};

report("start");
const wasm = bigGuest(pages, dataMiB * 2 ** 20, filled);
report(`module (${mib(wasm.length).trim()} MiB)`);
const mgmt = new ManagementStore({ console: () => new QuietConsole() });
const artifact = await mgmt.write("blobs", wasm);
report("blob stored");
const instance = await mgmt.write("instances", { assembly: "big", blocks: { b: { artifact } }, public: "b" });
const inst = Number(String(instance).split("/").pop());
await turnWhen(mgmt, inst, "big/b", (turn) => turn["status"] === "idle");
report("instance filled, idle");
await mgmt.write(`${String(instance)}/paused`, true);
report("paused");
const checkpoint = await mgmt.write(`${String(instance)}/checkpoints`, {});
report("checkpoint");
const fork = await mgmt.write("instances", { from: { path: checkpoint }, start: "held" });
const forked = Number(String(fork).split("/").pop());
await mgmt.read(blockAt(forked, "big/b#2", "turn"));
report("held fork");
await mgmt.write(`${String(instance)}/checkpoints`, {});
report("second checkpoint");
mgmt.close();
await mgmt.read(`${String(instance)}/wait`).catch(() => undefined);
console.log(`${pages} pages (${mib(pages * 65536).trim()} MiB, ${filled} filled), ${dataMiB} MiB data`);
for (const row of rows) console.log(row);
