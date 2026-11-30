// The zaqaru-shaped kernel (featherweight/guest/examples/kernel.rs, built
// by scripts/browser_host_test.sh into ../kernel.wasm) runs unchanged in
// this host: one wasm thread multiplexing a published TCP line server, the
// page's console (raw, its own line discipline) and a timer through
// watches on `services/network/tcp/ready/wait`, `iso/console/ready` and
// `iso/time/after/{ms}`, parked on its mailbox between them — as
// featherweight/tests/kernel.rs runs it natively. Skipped when the kernel
// has not been built.

import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";
import { Worker } from "node:worker_threads";

import { BrowserConsole, type TtyMode } from "../console.ts";
import { BrowserNetwork } from "../net-grant.ts";
import { WorkerHost } from "../worker-host.ts";

const kernel = await readFile(new URL("../kernel.wasm", import.meta.url)).catch(() => undefined);

const decoder = new TextDecoder();
const encoder = new TextEncoder();

/// Wait (at most 10 s) until `done` holds.
const until = async (what: string, done: () => boolean): Promise<void> => {
  const deadline = Date.now() + 10_000;
  while (!done()) {
    if (Date.now() > deadline) throw new Error(`never saw ${what}`);
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
};

type Context = { after: (f: () => Promise<void>) => void };

const start = (t: Context, options: Partial<Parameters<typeof WorkerHost.start>[0]>): Promise<WorkerHost> =>
  WorkerHost.start({
    createWorker: () => {
      const worker = new Worker(new URL("../worker.ts", import.meta.url));
      t.after(async () => {
        await worker.terminate();
      });
      return worker;
    },
    wasm: kernel ?? new Uint8Array(0),
    block: "kernel",
    config: { port: 7000, tick_ms: 20 },
    ...options,
  });

const published = { publish: [{ guest: 7000, host: "127.0.0.1:7000" }] };

/// One line-protocol exchange with the kernel through the published port.
const exchange = async (network: BrowserNetwork, send: string, expect: string): Promise<void> => {
  await network.whenListening(7000);
  const conn = await network.connect(7000);
  const writer = conn.writable.getWriter();
  const reader = conn.readable.getReader();
  await writer.write(encoder.encode(send));
  let answered = "";
  while (answered.length < expect.length) {
    const { value, done } = await reader.read();
    if (done) break;
    answered += decoder.decode(value);
  }
  assert.equal(answered, expect);
  reader.releaseLock();
  writer.releaseLock();
  await conn.close();
};

test("the kernel serves the network and the page's console on one parked thread", { skip: kernel === undefined }, async (t) => {
  const network = new BrowserNetwork();
  const modes: TtyMode[] = [];
  const console = new BrowserConsole({ tty: { rows: 24, cols: 80 }, onMode: (mode) => modes.push(mode) });
  let shown = "";
  const reading = (async () => {
    for await (const chunk of console.output) shown += decoder.decode(chunk.bytes);
  })();
  // Recorded in tagged lines: the kernel reads bytes, which plain spec 12
  // lines would turn into arrays of numbers.
  const host = await start(t, {
    console,
    network: { network, grant: published },
    record: true,
    transcriptFormat: "value-json",
  });
  await until("the kernel listening", () => shown.includes("kernel: listening on 7000"));
  // A terminal: the kernel holds it raw and runs its own line discipline.
  assert.deepEqual(modes, ["raw"]);

  // A page client, through the published port.
  await exchange(network, "PING\nhello\n", "PONG\nhello\n");

  // The console, typed as a raw terminal types: Enter is `\r`, echoed.
  await console.write("stats\r");
  await until("stats", () => /stats\r\nstats conns=\d+/.test(shown));
  await console.write("quit\r");
  assert.equal(await host.finished(), 0);
  // Its run's end let the terminal go.
  assert.deepEqual(modes, ["raw", "cooked"]);
  // The output's last chunks may still be on their way to the reader:
  // closed, the stream ends once they drained.
  console.close();
  await reading;
  assert.match(shown, /kernel: halted/);

  // The recorded run replays with no network, no console and no clock:
  // operation for operation, to the same exit.
  const replayed = await start(t, { replay: host.transcript() ?? "" });
  assert.equal(await replayed.finished(), 0);
  assert.equal(replayed.transcriptRemaining(), 0);
});

test("a page that closes its terminal mid-run: the kernel's output is discarded, it serves on and stops gracefully", { skip: kernel === undefined }, async (t) => {
  const network = new BrowserNetwork();
  const console = new BrowserConsole({ tty: { rows: 24, cols: 80 } });
  const host = await start(t, { console, network: { network, grant: published } });
  const reader = console.output.getReader();
  let shown = "";
  while (!shown.includes("kernel: listening on 7000")) {
    const { value } = await reader.read();
    shown += decoder.decode(value?.bytes);
  }
  // The page goes away: everything after is discarded, so the kernel's
  // output never backs up.
  await reader.cancel();
  await console.write("stats\r".repeat(2000));
  await exchange(network, "PING\n", "PONG\n");
  // A graceful shutdown: the kernel closes up and completes it.
  assert.equal(await host.shutdown(), 0);
  assert.equal(console.mode, "cooked");
});

test("a page that stops reading the console never parks the kernel",{ skip: kernel === undefined }, async (t) => {
  const network = new BrowserNetwork();
  // Nobody reads `output`: the kernel's console output backs up into its
  // own queue (tx answers overloaded, it waits on tx/ready) — and it
  // serves the network on.
  const console = new BrowserConsole({ tty: { rows: 24, cols: 80 } });
  const host = await start(t, { console, network: { network, grant: published } });
  // Well past the 64 KiB output queue (each answer is ~110 bytes).
  const commands = 700;
  await console.write("stats\r".repeat(commands));
  // Served while the output is stuck.
  await exchange(network, "PING\n", "PONG\n");
  await console.write("quit\r");
  // Reading frees room: the kernel's tx/ready watch fires (the page nudges
  // its mailbox), and what it kept comes out in order.
  const reading = (async () => {
    let shown = "";
    for await (const chunk of console.output) shown += decoder.decode(chunk.bytes);
    return shown;
  })();
  assert.equal(await host.finished(), 0);
  console.close();
  const shown = await reading;
  assert.equal(shown.match(/stats\r\nstats conns=/g)?.length, commands);
  assert.match(shown, /kernel: halted/);
});
