// Main-thread side of the resident-server host: spawn the worker,
// stream requests in over the SAB channel, correlate responses by
// their respond_to ids.
//
// A request is answered by the block's response, or — once the guest
// has exited, crashed, or its worker failed — refused as the native
// runtime refuses a call to a block that is gone: `overloaded` (status
// -4, wire `unavailable`), "store temporarily unavailable". No request
// promise is ever left pending.

import { ChannelSender, createChannel } from "./channel.ts";
import type { SessionLog } from "./session.ts";
import { status, StoreError } from "./structfs-host.ts";
import type { WorkerInit, WorkerMessage } from "./worker.ts";

/// The subset of Worker both a browser Worker and a Node worker_thread
/// satisfy, as this host uses it: messages, plus the worker-level
/// failure events (Node `error`/`exit`, browser `error`).
export interface WorkerLike {
  postMessage(message: unknown): void;
  terminate?(): unknown;
  on?(event: string, handler: (value: unknown) => void): unknown;
  addEventListener?(
    event: string,
    handler: (event: { data?: unknown; message?: unknown }) => void,
  ): void;
}

export interface WorkerHostOptions {
  /// () => a Worker running worker.ts (the caller owns construction:
  /// browser and Node differ).
  createWorker: () => WorkerLike;
  /// The guest module bytes.
  wasm: BufferSource | ArrayBufferLike;
  /// The block's identity surface.
  args?: string[];
  env?: Record<string, string>;
  onStdio?: (stream: string, text: string) => void;
  onLog?: (level: string, value: unknown) => void;
  /// Transcripts (spec 12), mixable with everything else: `record`
  /// keeps the run's boundary answers (read them from `transcript()`
  /// after shutdown); `replay` runs the guest from recorded JSONL with
  /// the live world never consulted.
  record?: boolean;
  replay?: string;
  /// With `replay`: seek — replay this many entries (`true` = all),
  /// then hand off to live execution; the guest keeps its replayed
  /// state and serves live requests from the channel.
  seek?: number | true;
  /// Session forensics (spec 12): every boundary operation the guest
  /// makes is witnessed into this log under `block`. Share one log
  /// across several hosts and the main thread's arrival order is the
  /// cross-worker timeline.
  session?: SessionLog;
  /// The block's stable key: the name session entries are witnessed
  /// under, and the identity iso/self/id answers (`block:{key}`).
  /// Defaults to `determinism.block`.
  block?: string;
  /// Deterministic time and entropy (spec 12), derived from the seed
  /// and the block name — mix freely with everything else.
  determinism?: { seed: number; block: string };
}

export type ResponseEnvelope =
  | { result: "ok"; value?: unknown; path?: string; present?: boolean }
  | { result: "error"; error: unknown };

/// The refusal for a request to a block that is gone — the native
/// runtime's `unavailable` answer.
const unavailable = (): StoreError =>
  new StoreError(status.OVERLOADED, "store temporarily unavailable");

interface Listeners {
  message: (message: WorkerMessage) => void;
  failed: (reason: string) => void;
  exited: (code: number) => void;
}

const reasonOf = (value: unknown): string =>
  value instanceof Error ? value.message : String(value);

const listen = (worker: WorkerLike, listeners: Listeners): void => {
  if (typeof worker.on === "function") {
    worker.on("message", (message) =>
      listeners.message(message as WorkerMessage),
    );
    worker.on("error", (error) => listeners.failed(reasonOf(error)));
    worker.on("exit", (code) =>
      listeners.exited(typeof code === "number" ? code : -1),
    );
  } else {
    worker.addEventListener?.("message", (event) =>
      listeners.message(event.data as WorkerMessage),
    );
    worker.addEventListener?.("error", (event) =>
      listeners.failed(
        event.message === undefined ? "worker error" : reasonOf(event.message),
      ),
    );
  }
};

interface Exit {
  code: number;
  transcript?: string;
  transcriptRemaining?: number;
}

interface Waiter {
  resolve: (value: unknown) => void;
  reject: (error: Error) => void;
}

export class WorkerHost {
  manifest: unknown;

  private sender!: ChannelSender;
  private waiters!: Map<number, Waiter>;
  private nextId!: number;
  private worker!: WorkerLike;
  private exited!: Promise<Exit>;
  private resolveExit!: (exit: Exit) => void;
  private exit: Exit | undefined;
  /// Set once the guest can answer nothing more: exited, crashed, or
  /// its worker failed.
  private closed = false;

  /// Start a guest as a resident server. Resolves once the guest's
  /// manifest crossed: the block is parked on its mailbox, serving.
  static start(options: WorkerHostOptions): Promise<WorkerHost> {
    const host = new WorkerHost();
    const sab = createChannel();
    host.sender = new ChannelSender(sab);
    host.waiters = new Map();
    host.nextId = 0;
    host.worker = options.createWorker();

    let started: {
      resolve: (host: WorkerHost) => void;
      reject: (error: Error) => void;
    };
    const ready = new Promise<WorkerHost>((resolve, reject) => {
      started = { resolve, reject };
    });
    host.exited = new Promise<Exit>((resolve) => {
      host.resolveExit = resolve;
    });

    listen(host.worker, {
      message: (message) => {
        switch (message.type) {
          case "ready":
            host.manifest = message.manifest;
            started.resolve(host);
            break;
          case "taken":
            host.sender.pump();
            break;
          case "response": {
            const waiter = host.waiters.get(message.id);
            host.waiters.delete(message.id);
            waiter?.resolve(message.value);
            break;
          }
          case "stdio":
            options.onStdio?.(message.stream, message.text);
            break;
          case "session":
            options.session?.witness(message.event);
            break;
          case "log":
            options.onLog?.(message.level, message.value);
            break;
          case "exit": {
            const exit: Exit = { code: message.code };
            if (message.transcript !== undefined) {
              exit.transcript = message.transcript;
            }
            if (message.transcriptRemaining !== undefined) {
              exit.transcriptRemaining = message.transcriptRemaining;
            }
            host.exit = exit;
            host.close();
            started.reject(new Error(`guest exited with code ${exit.code}`));
            host.resolveExit(exit);
            break;
          }
          case "error":
            host.close();
            started.reject(new Error(message.message));
            host.resolveExit({ code: -1 });
            break;
        }
      },
      failed: (reason) => {
        host.close();
        started.reject(new Error(`worker failed: ${reason}`));
        host.resolveExit({ code: -1 });
      },
      exited: (code) => {
        host.close();
        started.reject(new Error(`worker exited with code ${code}`));
        host.resolveExit({ code: -1 });
      },
    });

    const init: WorkerInit = {
      wasm: options.wasm as BufferSource,
      sab,
      args: options.args ?? [],
      env: options.env ?? {},
    };
    const block = options.block ?? options.determinism?.block;
    if (block !== undefined) init.block = block;
    if (options.record !== undefined) init.record = options.record;
    if (options.replay !== undefined) init.replay = options.replay;
    if (options.seek !== undefined) init.seek = options.seek;
    if (options.session !== undefined) init.session = options.block ?? "block";
    if (options.determinism !== undefined) init.determinism = options.determinism;
    host.worker.postMessage(init);
    return ready;
  }

  /// Refuse every pending request and all later ones: the guest is
  /// gone. Responses already posted arrived before the exit message
  /// (one ordered port), so nothing answerable is refused.
  private close(): void {
    if (this.closed) return;
    this.closed = true;
    for (const waiter of this.waiters.values()) waiter.reject(unavailable());
    this.waiters.clear();
  }

  /// Send one server-protocol request; resolves with the block's
  /// response envelope, or rejects with an `overloaded` StoreError
  /// ("store temporarily unavailable") once the guest has exited or
  /// failed.
  request(op: string, path: string, data: unknown = null): Promise<unknown> {
    if (this.closed) return Promise.reject(unavailable());
    const id = this.nextId++;
    const envelope: Record<string, unknown> = {
      op,
      path,
      respond_to: `iso/server/responses/${id}`,
    };
    if (data !== null) envelope["data"] = data;
    return new Promise((resolve, reject) => {
      this.waiters.set(id, { resolve, reject });
      this.sender.send(envelope);
    });
  }

  /// Request shutdown (the null mailbox event); resolves with the
  /// guest's exit code.
  async shutdown(): Promise<number> {
    if (!this.closed) this.sender.send(null);
    const exit = await this.exited;
    this.worker.terminate?.();
    return exit.code;
  }

  /// The recorded run's transcript as JSONL — present after shutdown
  /// of a run started with `record: true`.
  transcript(): string | undefined {
    return this.exit?.transcript;
  }

  /// Entries a replayed run left unconsumed — present after shutdown
  /// of a run started with `replay`.
  transcriptRemaining(): number | undefined {
    return this.exit?.transcriptRemaining;
  }
}
