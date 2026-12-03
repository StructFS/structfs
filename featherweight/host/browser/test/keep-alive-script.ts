// A script whose only work is one live instance (test/keep-alive.test.ts
// runs it in a child process): `held` spawns it held, `idle` running into
// an idle wait with a deadline 600 s ahead, `stopped` running to a
// breakpoint. Half a second later an
// unref'd timer — which alone keeps nothing alive — prints `alive` and
// closes the store; the script then prints how its instance's wait ended.
// Exiting before `alive` means the instance did not keep Node alive.

import { readFile } from "node:fs/promises";

import { ManagementStore } from "../manage.ts";
import { QuietConsole } from "./checkpoint-export.ts";

const mode = process.argv[2] ?? "held";
const wasm = await readFile(new URL("./fixtures/turn-counter.wasm", import.meta.url));
const mgmt = new ManagementStore({ console: () => new QuietConsole() });
const artifact = await mgmt.write("blobs", new Uint8Array(wasm));
// `stopped`: stopped at a breakpoint at tick 100, in its stop hold.
const args = mode === "stopped" ? ["100000", "600000", "100"] : ["100000", "600000"];
const inst = await mgmt.write("instances", {
  definition: { assembly: "kept", blocks: { c: { artifact, args } }, public: "c" },
  start: mode === "held" ? "held" : "running",
});
setTimeout(() => {
  console.log("alive");
  mgmt.close();
}, 500).unref();
await mgmt.read(`${String(inst)}/wait`).then(
  () => console.log("ended"),
  (error: unknown) => console.log(`ended: ${error instanceof Error ? error.message : String(error)}`),
);
