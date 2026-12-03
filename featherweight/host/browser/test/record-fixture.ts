// Regenerates the committed fixtures this host owns:
//
// - js-recorded.jsonl: a live run of the transcript probe under this
//   host, recorded. The native runtime's tests replay it — the other
//   half of the cross-host contract.
// - net-js-recorded.jsonl: a live run of the networked probe
//   (net-probe.wat) in a worker over this host's network, recorded.
// - console-js-recorded.jsonl: a live run of the console probe
//   (console-probe.wat) in a worker against a scripted page console,
//   recorded in tagged lines.
// - bytes-js-recorded.jsonl: a live run of the bytes probe
//   (bytes-probe.wat: plain JSON, console bytes through `read_bytes` and
//   `write_bytes`, spec 11) against the same scripted console, recorded in
//   tagged lines.
// - udp-js-recorded.jsonl: a live run of the UDP probe (udp-probe.wat:
//   plain JSON on this host's in-memory network), recorded in tagged lines.
// - turns-js-recorded.jsonl: a seeded run of the turn-driven counter
//   (turn-counter.wat, spec 16), recorded; byte-identical to the native
//   turns-recorded.jsonl, and replayed natively.
// - iso-parity-ops.json and iso-parity.jsonl: the shared /iso parity
//   fixture (test/parity.ts), a seeded run of a fixed operation list.
// - checkpoint-js.json: the seeded counter checkpointed idle and exported
//   with its pages and blobs (test/checkpoint-export.ts, spec 16); the
//   native runtime restores it.
// - checkpoint-net-js.json: `turn-net` checkpointed holding a listener and
//   a connection (its `providers`), exported with what a running fork's
//   network reads once reconciled; byte-identical to the native
//   checkpoint-net-recorded.json, and restored natively.
//   Both hosts run the committed op list against their own surface and
//   boundary decoder and must reproduce the transcript byte for byte.
//
// Run by hand when the probe, the op list, or the wire format changes:
//
//   node test/record-fixture.ts

import { readFile, writeFile } from "node:fs/promises";
import { Worker } from "node:worker_threads";

import { BrowserConsole, NullConsole } from "../console.ts";
import { IsoStore } from "../iso-store.ts";
import { BrowserNetwork } from "../net-grant.ts";
import { WorkerHost } from "../worker-host.ts";
import { instantiate } from "../structfs-host.ts";
import { RecordingStore } from "../transcript.ts";
import { prepareBlock } from "../run-block.ts";
import { exportCounter, exportNetwork } from "./checkpoint-export.ts";
import { opsJson, PARITY_OPS, parityJsonl, recordParity } from "./parity.ts";

/// A console nobody types into: never ready, never at EOF.
class QuietConsole extends NullConsole {
  override readiness(): { readable: number; eof: boolean } {
    return { readable: 0, eof: false };
  }
}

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

// The console probe, recorded live in a worker against a page console
// scripted as featherweight-runtime's tests/console.rs scripts its
// terminal (`fw --record`'s tagged lines, lossless for bytes); the native
// tests replay and seek it.
const terminal = new BrowserConsole({ tty: { rows: 24, cols: 80 } });
void terminal.write("hello");
terminal.eof();
void terminal.write("x\n");
terminal.resize(30, 100);
const consoleProbe = await WorkerHost.start({
  createWorker: () => new Worker(new URL("../worker.ts", import.meta.url)),
  wasm: await readFile(new URL("./fixtures/console-probe.wasm", import.meta.url)),
  block: "probe",
  console: terminal,
  record: true,
  transcriptFormat: "value-json",
});
const consoleCode = await consoleProbe.finished();
if (consoleCode !== 0) {
  throw new Error(`the console probe failed its operation #${consoleCode} on a live run`);
}

// The bytes probe (bytes-probe.wat: plain JSON, console bytes through
// read_bytes/write_bytes), recorded live against the same page console in
// tagged lines; the native tests replay it.
const bytesTerminal = new BrowserConsole({ tty: { rows: 24, cols: 80 } });
void bytesTerminal.write("hello");
bytesTerminal.eof();
void bytesTerminal.write("x\n");
bytesTerminal.resize(30, 100);
const bytesProbe = await WorkerHost.start({
  createWorker: () => new Worker(new URL("../worker.ts", import.meta.url)),
  wasm: await readFile(new URL("./fixtures/bytes-probe.wasm", import.meta.url)),
  block: "probe",
  console: bytesTerminal,
  record: true,
  transcriptFormat: "value-json",
});
const bytesCode = await bytesProbe.finished();
if (bytesCode !== 0) {
  throw new Error(`the bytes probe failed its operation #${bytesCode} on a live run`);
}

// The UDP probe (udp-probe.wat: plain JSON on this host's in-memory
// network; a datagram fails `read`, and answers `read_bytes` tagged,
// status 3), recorded in tagged lines.
const udpProbe = await WorkerHost.start({
  createWorker: () => new Worker(new URL("../worker.ts", import.meta.url)),
  wasm: await readFile(new URL("./fixtures/udp-probe.wasm", import.meta.url)),
  block: "probe",
  network: { network: new BrowserNetwork() },
  record: true,
  transcriptFormat: "value-json",
});
const udpCode = await udpProbe.finished();
if (udpCode !== 0) {
  throw new Error(`the UDP probe failed its operation #${udpCode} on a live run`);
}

// The turn-driven counter (spec 16), recorded seeded in a batch run as
// featherweight-runtime's tests/turns_cross_host.rs records it (spec 12
// lines); the native tests replay it.
const counter = await prepareBlock(await readFile(new URL("./fixtures/turn-counter.wasm", import.meta.url)), {
  record: true,
  args: ["12000"],
  determinism: { seed: 7, block: "cross-host/counter" },
});
const counterCode = counter.run();
if (counterCode !== 0) throw new Error(`the turn counter exited ${counterCode} on a live run`);
// Again with a console nobody types into: each idle phase waits out its
// deadline (the Seeded idle rule's time wake, recorded as `advance_ns`).
const waited = await prepareBlock(await readFile(new URL("./fixtures/turn-counter.wasm", import.meta.url)), {
  record: true,
  args: ["12000"],
  determinism: { seed: 7, block: "cross-host/counter" },
  console: new QuietConsole(),
});
if (waited.run() !== 0) throw new Error("the waiting turn counter failed on a live run");

// The counter checkpointed idle and exported with its pages and blobs (spec
// 16, *Checkpoints are values*), as featherweight-runtime's
// tests/checkpoints_cross_host.rs exports it; the native tests restore it.
const checkpoint = await exportCounter();
// And `turn-net` checkpointed holding a listener and a connection (its
// `providers`), with what a running fork's network reads once reconciled.
const networkCheckpoint = await exportNetwork();

// Written beside this host's tests and, byte-identically, beside the
// native runtime's (the release gate compares the two directories).
for (const [name, text] of [
  ["js-recorded.jsonl", recording.jsonl()],
  ["net-js-recorded.jsonl", network.transcript() ?? ""],
  ["console-js-recorded.jsonl", consoleProbe.transcript() ?? ""],
  ["bytes-js-recorded.jsonl", bytesProbe.transcript() ?? ""],
  ["udp-js-recorded.jsonl", udpProbe.transcript() ?? ""],
  ["turns-js-recorded.jsonl", counter.built.recording?.jsonl() ?? ""],
  ["turns-waited-js-recorded.jsonl", waited.built.recording?.jsonl() ?? ""],
  ["iso-parity.jsonl", parityJsonl(parity)],
  ["iso-parity-ops.json", opsJson(PARITY_OPS)],
  ["checkpoint-js.json", checkpoint],
  ["checkpoint-net-js.json", networkCheckpoint],
] as const) {
  for (const out of [
    new URL(`./fixtures/${name}`, import.meta.url),
    new URL(`../../../runtime/tests/fixtures/${name}`, import.meta.url),
  ]) {
    await writeFile(out, text);
    console.log(`wrote ${out.pathname}`);
  }
}
