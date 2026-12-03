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

import { type BlockStore, type BlockStoreConfig, type SeekStamp } from "./block-store.ts";
import { prepareBlock } from "./run-block.ts";
import { ByteRing } from "./byte-ring.ts";
import { ChannelReceiver } from "./channel.ts";
import { GuestConsole, type ConsoleInit, type GuestConsoleMessage } from "./console.ts";
import { NetClient } from "./net-client.ts";
import type { NetRequest } from "./net-grant.ts";
import type { LineFormat } from "./transcript.ts";
import { type SessionEvent } from "./session.ts";
import { VALUE_JSON } from "./value-json.ts";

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
  /// With `replay`: a seek to a unit (spec 16), instead of `seek`.
  seekStamp?: SeekStamp;
  /// Witness every boundary operation to the session log under this
  /// block name; events stream to the main thread, which assigns
  /// arrival order.
  session?: string;
  /// Deterministic time and entropy (spec 12): seeded sources derived
  /// from `seed` and `block` — the same stream the native runtime
  /// derives for that pair.
  determinism?: { seed: number; block: string };
  /// The network profile is granted: the ring its answers arrive on
  /// (net-client.ts); operations go to the main thread as `net` messages.
  net?: SharedArrayBuffer;
  /// With `net`: a port straight to the network's own worker, when it
  /// lives in one (net-worker.ts); otherwise requests go via the main
  /// thread.
  netPort?: { postMessage(message: unknown): void };
  /// How long a network answer (or its `parked` notice) may take before
  /// that operation alone answers `overloaded` (net-client.ts; 30 s).
  netAnswerMs?: number;
  /// With `net`, required: the channel's claim word (net-client.ts).
  netClaim?: SharedArrayBuffer;
  /// With `record`: keep effect payloads; the recorded line format.
  recordEffects?: boolean;
  format?: LineFormat;
  /// The page's console (console.ts), when one is attached.
  console?: ConsoleInit;
  /// The block's configuration, served read-only at `config`.
  config?: Record<string, unknown>;
  /// One Int32 word the host sets once shutdown is requested (a replay
  /// that then runs out answers `cancelled`, not a divergence).
  shutdown?: SharedArrayBuffer;
}

export type WorkerMessage =
  | { type: "ready"; manifest: unknown }
  | { type: "net"; request: NetRequest }
  | { type: "taken" }
  | { type: "response"; id: number; value: unknown }
  | { type: "stdio"; stream: string; text: string }
  | { type: "session"; event: SessionEvent }
  | { type: "log"; level: string; value: unknown }
  | GuestConsoleMessage
  | {
      type: "exit";
      code: number;
      shutdownComplete: unknown;
      transcript?: string;
      transcriptRemaining?: number;
      /// A replay that left its transcript: the run failed with this,
      /// whatever the guest returned (spec 12).
      divergence?: string;
    }
  | { type: "error"; message: string; divergence?: string };

const workerScope = typeof self !== "undefined" ? self : undefined;
const nodePort = workerScope
  ? null
  : (await import(/* webpackIgnore: true */ /* @vite-ignore */ "node:worker_threads")).parentPort;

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
  let built: BlockStore | undefined;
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
      // When the page sent it: a timer that fell due before then is
      // delivered first, as natively.
      mailboxSentAt: () => channel.sentAt(),
      onResponse: (id, value) => post({ type: "response", id, value }),
      onStdio: (stream, text) => post({ type: "stdio", stream, text }),
      onLog: (level, value) => post({ type: "log", level, value }),
      witness: (event) => post({ type: "session", event }),
    };
    if (init.block !== undefined) config.block = init.block;
    if (init.record !== undefined) config.record = init.record;
    if (init.replay !== undefined) config.replay = init.replay;
    if (init.seek !== undefined) config.seek = init.seek;
    if (init.seekStamp !== undefined) config.seekStamp = init.seekStamp;
    if (init.session !== undefined) config.session = init.session;
    if (init.determinism !== undefined) config.determinism = init.determinism;
    if (init.recordEffects !== undefined) config.recordEffects = init.recordEffects;
    if (init.format !== undefined) config.format = init.format;
    if (init.console !== undefined) config.console = new GuestConsole(init.console, post);
    if (init.config !== undefined) config.config = init.config;
    // A replay's recorded output reaches the page's console (when the
    // recording kept it), and a seek says when live output follows.
    config.onReplayedOutput = (stream, bytes) => post({ type: "console-replayed", stream, bytes });
    config.onLive = () => post({ type: "console-live" });
    if (init.shutdown !== undefined) {
      const word = new Int32Array(init.shutdown);
      config.shuttingDown = () => Atomics.load(word, 0) !== 0;
    }
    if (init.net !== undefined) {
      // Requests go straight to the network's thread when it has a port
      // of its own (a network worker), else through the main thread.
      const port = init.netPort;
      const send = (request: NetRequest): void =>
        port === undefined ? post({ type: "net", request }) : port.postMessage(request);
      if (init.netClaim === undefined) {
        throw new Error("a network channel needs its claim word (WorkerInit.netClaim)");
      }
      const client = new NetClient(new ByteRing(init.net), send, init.netClaim, init.netAnswerMs);
      config.network = {
        store: client,
        watch: (id, path, at) => send({ type: "watch", id, path, at }),
        unwatch: (id) => send({ type: "unwatch", id }),
        replayedRead: (path, found) => client.replayedRead(path, found),
        replayedWrite: (path, data, written) => client.replayedWrite(path, data, written),
        resume: () => client.resume(),
      };
    }
    // A turn-driven block (spec 16): its stop hold — and a pausing seek's
    // landing — holds it until its shutdown, when it ends at its gate with
    // no further turn; its turn lines are witnessed with its other
    // operations.
    const shutdownWord = init.shutdown === undefined ? undefined : new Int32Array(init.shutdown);
    const session = init.session;
    const block = await prepareBlock(wasm, config, {
      drive: {
        // Held until the shutdown (the same word `iso/shutdown/requested`
        // consults); the Block then ends where it stands.
        release: () => {
          if (shutdownWord !== undefined) while (Atomics.load(shutdownWord, 0) === 0) Atomics.wait(shutdownWord, 0, 0);
        },
        witness: (event) => {
          if (session !== undefined) post({ type: "session", event: { block: session, ...event } });
        },
      },
    });
    built = block.built;
    const { iso, recording, replaying } = block.built;
    const manifest = block.manifest;
    const serialization = manifest.serialization ?? "application/json";
    if (serialization !== "application/json" && serialization !== VALUE_JSON) {
      throw new Error(
        `this host speaks application/json and ${VALUE_JSON}; the guest declares ${serialization}`,
      );
    }
    post({ type: "ready", manifest });
    const code = block.run();
    const exit: WorkerMessage = {
      type: "exit",
      code,
      shutdownComplete: iso.shutdownComplete,
    };
    if (recording !== undefined) exit.transcript = recording.jsonl();
    if (replaying !== undefined) {
      exit.transcriptRemaining = replaying.remaining();
      const divergence = replaying.divergence();
      if (divergence !== undefined) exit.divergence = divergence;
    }
    post(exit);
  } catch (error) {
    // A trap after a divergence is the divergence's doing: the run's
    // verdict is the divergence.
    const divergence = built?.replaying?.divergence();
    const failed: WorkerMessage = {
      type: "error",
      message: divergence ?? (error instanceof Error ? error.message : String(error)),
    };
    if (divergence !== undefined) failed.divergence = divergence;
    post(failed);
  }
});
