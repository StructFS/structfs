// Regenerates the committed fixtures this host owns:
//
// - js-recorded.jsonl: a live run of the transcript probe under this
//   host, recorded. The native runtime's tests replay it — the other
//   half of the cross-host contract.
// - net-js-recorded.jsonl: a live run of the networked probe
//   (net-probe.wat) in a worker over this host's network, recorded.
// - iso-parity-ops.json and iso-parity.jsonl: the shared /iso parity
//   fixture (test/parity.ts), a seeded run of a fixed operation list.
//   Both hosts run the committed op list against their own surface and
//   boundary decoder and must reproduce the transcript byte for byte.
//
// Run by hand when the probe, the op list, or the wire format changes:
//
//   node test/record-fixture.ts

import { readFile, writeFile } from "node:fs/promises";
import { Worker } from "node:worker_threads";

import { IsoStore } from "../iso-store.ts";
import { BrowserNetwork } from "../net-grant.ts";
import { WorkerHost } from "../worker-host.ts";
import { instantiate } from "../structfs-host.ts";
import { RecordingStore } from "../transcript.ts";
import { opsJson, PARITY_OPS, recordParity } from "./parity.ts";

const wasm = await readFile(
  new URL("./fixtures/transcript-probe.wasm", import.meta.url),
);
const recording = new RecordingStore(new IsoStore());
const guest = await instantiate(wasm, recording);
const code = guest.run();
if (code !== 0) {
  throw new Error(`the probe failed its expectation #${code} on a live run`);
}
const parity = recordParity(PARITY_OPS);

// The networked probe, recorded live in a worker over this host's
// network (spec 12 lines); featherweight/tests/browser_network.rs replays
// it natively.
const network = await WorkerHost.start({
  createWorker: () => new Worker(new URL("../worker.ts", import.meta.url)),
  wasm: await readFile(new URL("./fixtures/net-probe.wasm", import.meta.url)),
  block: "probe",
  network: { network: new BrowserNetwork() },
  record: true,
});
const networkCode = await network.finished();
if (networkCode !== 0) {
  throw new Error(`the network probe failed its operation #${networkCode} on a live run`);
}

// Written beside this host's tests and, byte-identically, beside the
// native runtime's (the release gate compares the two directories).
for (const [name, text] of [
  ["js-recorded.jsonl", recording.jsonl()],
  ["net-js-recorded.jsonl", network.transcript() ?? ""],
  ["iso-parity.jsonl", parity.jsonl()],
  ["iso-parity-ops.json", opsJson(PARITY_OPS)],
] as const) {
  for (const out of [
    new URL(`./fixtures/${name}`, import.meta.url),
    new URL(`../../../runtime/tests/fixtures/${name}`, import.meta.url),
  ]) {
    await writeFile(out, text);
    console.log(`wrote ${out.pathname}`);
  }
}
