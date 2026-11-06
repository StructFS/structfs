// Regenerates the committed fixtures this host owns:
//
// - js-recorded.jsonl: a live run of the transcript probe under this
//   host, recorded. The native runtime's tests replay it — the other
//   half of the cross-host contract.
// - iso-parity-ops.json and iso-parity.jsonl: the shared /iso parity
//   fixture (test/parity.ts), a seeded run of a fixed operation list.
//   Both hosts run the committed op list against their own surface and
//   boundary decoder and must reproduce the transcript byte for byte.
//
// Run by hand when the probe, the op list, or the wire format changes:
//
//   node test/record-fixture.ts

import { readFile, writeFile } from "node:fs/promises";

import { IsoStore } from "../iso-store.ts";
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

// Written beside this host's tests and, byte-identically, beside the
// native runtime's (the release gate compares the two directories).
for (const [name, text] of [
  ["js-recorded.jsonl", recording.jsonl()],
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
