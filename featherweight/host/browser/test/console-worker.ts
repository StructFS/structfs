// A guest's side of a console in a worker of its own, for the stress tests
// in console.test.ts: it parks in Atomics.wait as a block's worker does,
// while the test's main thread is the page.
//
// Modes (workerData.mode):
// - "flood": write `total` bytes of a counting pattern as `tx` — a chunk
//   at a time, waiting on `tx/ready` (outputReady) whenever it is
//   overloaded — then the same again as stdout lines (writeLine, parked
//   for room). No timer anywhere: only the page's reading wakes it.
// - "tty": sample the size `samples` times; report any torn read (the
//   page resizes to (k, k) at revision k).
// - "lines": read `count` lines (readLine) and report them; the page
//   types `abc` then a one-shot EOF, again and again.
// - "parked": fill the output, then park a stdout line for room (which a
//   cancel must not end).

import { parentPort, workerData } from "node:worker_threads";

import { GuestConsole, type ConsoleInit } from "../console.ts";

const { init, mode, total, samples, count } = workerData as {
  init: ConsoleInit;
  mode: "flood" | "tty" | "lines" | "parked";
  total?: number;
  samples?: number;
  count?: number;
};
const guest = new GuestConsole(init, () => {});

if (mode === "flood") {
  const size = total ?? 0;
  const pattern = (at: number, n: number): Uint8Array => Uint8Array.from({ length: n }, (_, i) => (at + i) % 251);
  for (let at = 0; at < size; ) {
    const n = Math.min(1000 + (at % 7919), size - at);
    try {
      guest.write(pattern(at, n));
      at += n;
    } catch {
      guest.outputReady();
    }
  }
  for (let at = 0; at < size; at += 70_000) guest.writeLine(pattern(size + at, Math.min(70_000, size - at)));
  parentPort?.postMessage({ done: true });
} else if (mode === "tty") {
  // Sample until the page says stop (its first word), as fast as we can.
  const stop = new Int32Array(workerData.stop as SharedArrayBuffer);
  let torn = 0;
  let sampled = 0;
  parentPort?.postMessage({ ready: true });
  while (Atomics.load(stop, 0) === 0 || sampled < (samples ?? 0)) {
    const state = guest.tty();
    sampled += 1;
    if (state === undefined) continue;
    if (state.rev === 0 ? state.rows !== 1000 || state.cols !== 1000 : state.rows !== state.rev || state.cols !== state.rev) {
      torn += 1;
    }
  }
  parentPort?.postMessage({ torn });
} else if (mode === "parked") {
  // Fill the output, then park a stdout line for room.
  guest.write(new Uint8Array(65536));
  parentPort?.postMessage({ ready: true });
  guest.writeLine(new TextEncoder().encode("after\n"));
  parentPort?.postMessage({ done: true });
} else {
  const lines: (string | null)[] = [];
  for (let i = 0; i < (count ?? 0); i += 1) lines.push(guest.readLine());
  parentPort?.postMessage({ lines });
}
