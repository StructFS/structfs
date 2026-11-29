// Worker entry: runs a core-binding guest as a resident server.
//
// The guest's synchronous run() lives here, off the main thread. Its
// mailbox read parks in Atomics.wait (ChannelReceiver) until the main
// thread sends a request; responses, stdio, and logs stream back via
// postMessage, which works even while run() holds the worker's event
// loop. A null request is the shutdown signal (spec 07): the guest
// drains, writes iso/shutdown/complete, and run() returns.
//
// Transcripts (spec 12) wrap the store at the boundary (composed by
// block-store.ts): `record`
// keeps every answer and ships the JSONL back with the exit message;
// `replay` answers every operation from supplied JSONL — the channel,
// the clock, and the entropy are then never consulted at all.
//
// Works both as a browser module worker and a Node worker_thread; the
// few lines below bridge the two message APIs.

import { createBlockStore, type BlockStoreConfig } from "./block-store.ts";
import { ChannelReceiver } from "./channel.ts";
import { type SessionEvent } from "./session.ts";
import { instantiate } from "./structfs-host.ts";

export interface WorkerInit {
  wasm: BufferSource;
  sab: SharedArrayBuffer;
  /// The block's stable key: iso/self/id answers `block:{key}`.
  block?: string;
  args: string[];
  env: Record<string, string>;
  /// Keep a transcript of the run; it arrives on the exit message.
  record?: boolean;
  /// Replay from this JSONL instead of running live.
  replay?: string;
  /// With `replay`: a seek — replay `seek` entries (or, when `true`,
  /// the whole transcript) and then hand off to live execution.
  seek?: number | true;
  /// Witness every boundary operation to the session log under this
  /// block name; events stream to the main thread, which assigns
  /// arrival order.
  session?: string;
  /// Deterministic time and entropy (spec 12): seeded sources derived
  /// from `seed` and `block` — the same stream the native runtime
  /// derives for that pair.
  determinism?: { seed: number; block: string };
}

export type WorkerMessage =
  | { type: "ready"; manifest: unknown }
  | { type: "taken" }
  | { type: "response"; id: number; value: unknown }
  | { type: "stdio"; stream: string; text: string }
  | { type: "session"; event: SessionEvent }
  | { type: "log"; level: string; value: unknown }
  | {
      type: "exit";
      code: number;
      shutdownComplete: unknown;
      transcript?: string;
      transcriptRemaining?: number;
    }
  | { type: "error"; message: string };

const workerScope = typeof self !== "undefined" ? self : undefined;
const nodePort = workerScope
  ? null
  : (await import("node:worker_threads")).parentPort;

const post = (message: WorkerMessage): void => {
  if (workerScope) workerScope.postMessage(message);
  else nodePort?.postMessage(message);
};

const onMessage = (handler: (init: WorkerInit) => void): void => {
  if (workerScope) {
    workerScope.onmessage = (event) => handler(event.data as WorkerInit);
  } else nodePort?.on("message", handler);
};

onMessage(async (init) => {
  const { wasm, sab } = init;
  try {
    const channel = new ChannelReceiver(sab);
    // Under replay nothing parks: every answer — the mailbox included —
    // comes from the transcript, so the channel is never waited on. A
    // seek's live sources are fast-forwarded past the replayed prefix.
    const config: BlockStoreConfig = {
      args: init.args,
      env: init.env,
      // Parks until a request arrives, or — with a watch armed — until
      // its deadline (undefined: nothing arrived).
      mailbox: (timeoutMs) => {
        const value = channel.receive(timeoutMs);
        if (value !== undefined) post({ type: "taken" });
        return value;
      },
      onResponse: (id, value) => post({ type: "response", id, value }),
      onStdio: (stream, text) => post({ type: "stdio", stream, text }),
      onLog: (level, value) => post({ type: "log", level, value }),
      witness: (event) => post({ type: "session", event }),
    };
    if (init.block !== undefined) config.block = init.block;
    if (init.record !== undefined) config.record = init.record;
    if (init.replay !== undefined) config.replay = init.replay;
    if (init.seek !== undefined) config.seek = init.seek;
    if (init.session !== undefined) config.session = init.session;
    if (init.determinism !== undefined) config.determinism = init.determinism;
    const { iso, store, recording, replaying } = createBlockStore(config);

    const guest = await instantiate(wasm, store);
    const manifest = guest.manifest();
    const serialization = manifest.serialization ?? "application/json";
    if (serialization !== "application/json") {
      throw new Error(
        `this host speaks application/json; the guest declares ${serialization}`,
      );
    }
    post({ type: "ready", manifest });
    const code = guest.run();
    const exit: WorkerMessage = {
      type: "exit",
      code,
      shutdownComplete: iso.shutdownComplete,
    };
    if (recording !== undefined) exit.transcript = recording.jsonl();
    if (replaying !== undefined) {
      exit.transcriptRemaining = replaying.remaining();
    }
    post(exit);
  } catch (error) {
    post({
      type: "error",
      message: error instanceof Error ? error.message : String(error),
    });
  }
});
