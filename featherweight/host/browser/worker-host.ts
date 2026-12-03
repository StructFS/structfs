// Main-thread side of the resident-server host: spawn the worker,
// stream requests in over the SAB channel, correlate responses by
// their respond_to ids.
//
// A request is answered by the block's response, or — once the guest
// has exited, crashed, or its worker failed — refused as the native
// runtime refuses a call to a block that is gone: `overloaded` (status
// -4, wire `unavailable`), "store temporarily unavailable". No request
// promise is ever left pending.

import { ByteRing, createRing } from "./byte-ring.ts";
import { ChannelSender, createChannel } from "./channel.ts";
import type { BrowserConsole, ConsoleInit } from "./console.ts";
import { createClaim } from "./net-client.ts";
import { BrowserNetwork, NetServer, type NetRequest, type NetworkGrant } from "./net-grant.ts";
import type { RemoteNetwork } from "./net-remote.ts";
import type { LineFormat } from "./transcript.ts";
import type { SeekStamp } from "./block-store.ts";
import type { SessionLog } from "./session.ts";
import { status, StoreError } from "./structfs-host.ts";
import type { WorkerInit, WorkerMessage } from "./worker.ts";

/**
 * The subset of Worker both a browser Worker and a Node worker_thread
 * satisfy, as this host uses it: messages, plus the worker-level
 * failure events (Node `error`/`exit`, browser `error`).
 */
export interface WorkerLike {
  postMessage(message: unknown, transfer?: readonly unknown[]): void;
  terminate?(): unknown;
  on?(event: string, handler: (value: unknown) => void): unknown;
  addEventListener?(
    event: string,
    handler: (event: { data?: unknown; message?: unknown }) => void,
  ): void;
}

/** How `WorkerHost.start` runs one resident Block in a worker. */
export interface WorkerHostOptions {
  /**
   * () => a Worker running the package's `worker` entry (the caller owns
   * construction: browser and Node differ).
   */
  createWorker: () => WorkerLike;
  /** The guest module bytes. */
  wasm: BufferSource | ArrayBufferLike;
  /** The block's arguments (`iso/self/args`). */
  args?: string[];
  /** The block's environment (`iso/env`). */
  env?: Record<string, string>;
  /** Called for each stdout/stderr write. */
  onStdio?: (stream: string, text: string) => void;
  /** Called for each `iso/log/{level}` write. */
  onLog?: (level: string, value: unknown) => void;
  /**
   * Keep the run's boundary answers as a transcript (spec 12): read it
   * from `transcript()` after shutdown.
   */
  record?: boolean;
  /** Run the guest from recorded JSONL, the live world never consulted. */
  replay?: string;
  /**
   * With `replay`: seek — replay this many entries (`true` = all),
   * then hand off to live execution; the guest keeps its replayed
   * state and serves live requests from the channel.
   */
  seek?: number | true;
  /**
   * With `replay`, instead of `seek`: a seek to a unit (spec 16) — a
   * turn-driven guest replays turn by turn to the first boundary at
   * `stamp`, then hands off; with `pause`, held there until `shutdown`.
   */
  seekStamp?: SeekStamp;
  /**
   * Session forensics (spec 12): every boundary operation the guest
   * makes is witnessed into this log under `block`. Share one log
   * across several hosts and the main thread's arrival order is the
   * cross-worker timeline.
   */
  session?: SessionLog;
  /**
   * The block's stable key: the name session entries are witnessed
   * under, and the identity iso/self/id answers (`block:{key}`).
   * Defaults to `determinism.block`.
   */
  block?: string;
  /**
   * Deterministic time and entropy (spec 12), derived from the seed
   * and the block name — mix freely with everything else.
   */
  determinism?: { seed: number; block: string };
  /**
   * Grant the network profile at `services/network` (spec 15): the
   * page's network (one switch shared by every block the page runs) —
   * on this thread (`BrowserNetwork`) or, recommended, in a network
   * worker (`RemoteNetwork`) — and what this block is granted. The
   * block's view is named for `block` and released when the block stops;
   * a whole-run `replay` creates none.
   */
  network?: { network: BrowserNetwork | RemoteNetwork; grant?: NetworkGrant; answerMs?: number };
  /** With `record`: keep effect payloads (`fw --record-effects`). */
  recordEffects?: boolean;
  /** With `record`: the line format (`spec12` by default, or `value-json`). */
  transcriptFormat?: LineFormat;
  /**
   * Attach the page's console (spec 09): the block's `iso/console` — and
   * `iso/stdio` — read its input and write its output, its terminal's
   * mode and size. One block at a time; released when the block stops (a
   * mode it held raw is cooked again). A whole-run `replay` never touches
   * it.
   */
  console?: BrowserConsole;
  /**
   * The block's configuration, served read-only at `config` (an
   * assembly's `config` entry for the block, natively).
   */
  config?: Record<string, unknown>;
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
  /// A replay that left its transcript: the run failed with this.
  divergence?: string;
}

/**
 * A diverged replay's verdict (spec 12): the run failed, whatever the
 * guest returned.
 */
export class DivergedRun extends Error {}

interface Waiter {
  resolve: (value: unknown) => void;
  reject: (error: Error) => void;
}

/**
 * One guest resident in a worker (`WorkerHost.start`): its synchronous
 * `run()` parked on its mailbox between requests, its responses, stdio and
 * logs streamed back.
 */
export class WorkerHost {
  /** The guest's manifest, once started. */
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
  /// The block's network view, served to its worker (when granted).
  private net: { handle: (request: NetRequest) => void; release: () => void } | undefined;
  /// The page's console, while attached.
  private console: BrowserConsole | undefined;
  /// The console a replay's recorded output is shown on.
  private viewer: BrowserConsole | undefined;
  /// Set once shutdown is requested (a replay that runs out after it
  /// answers `cancelled`).
  private shutdownWord = new Int32Array(new SharedArrayBuffer(4));

  /**
   * Start a guest as a resident server. Resolves once the guest's
   * manifest crossed: the block is parked on its mailbox, serving.
   */
  static start(options: WorkerHostOptions): Promise<WorkerHost> {
    const host = new WorkerHost();
    const sab = createChannel();
    host.sender = new ChannelSender(sab);
    host.waiters = new Map();
    host.nextId = 0;
    // The console is the live world's, as the network is: a whole-run
    // replay never touches it (a seek's continuation does). Attached first,
    // so a console already in use refuses the start before anything else
    // is created.
    let consoleInit: ConsoleInit | undefined;
    const wholeReplay = options.replay !== undefined && options.seek === undefined && options.seekStamp === undefined;
    if (options.console !== undefined && !wholeReplay) {
      try {
        consoleInit = options.console.attach(() => host.sender.send({ $console: true }));
      } catch (error) {
        return Promise.reject(error instanceof Error ? error : new Error(String(error)));
      }
      host.console = options.console;
      // A seek: what the prefix wrote (if recorded) comes first.
      if (options.replay !== undefined) options.console.expectReplay();
    }
    // A replay's recorded output is shown on the console, attached or not.
    host.viewer = options.console;
    const block = options.block ?? options.determinism?.block;
    let netRing: SharedArrayBuffer | undefined;
    let netClaim: SharedArrayBuffer | undefined;
    // A remote network (a network worker) is attached asynchronously,
    // before the guest's worker is told to start.
    let attaching: Promise<{ postMessage(message: unknown): void } | undefined> = Promise.resolve(undefined);
    // A whole-run replay is answered entirely from the transcript: no view
    // is created (nothing on the switch, no port published), as `fw
    // --replay` mounts the network unmounted. A seek needs one, to hand
    // off to.
    const networked = options.network !== undefined && !wholeReplay;
    if (networked && options.network !== undefined) {
      const name = block ?? "block";
      const grant = options.network.grant ?? {};
      const network = options.network.network;
      netRing = createRing();
      netClaim = createClaim();
      const ring = netRing;
      const claim = netClaim;
      if (network instanceof BrowserNetwork) {
        const view = network.view(name, grant);
        const server = new NetServer(view, new ByteRing(ring), (event) => host.sender.send(event), claim);
        host.net = { handle: (request) => server.handle(request), release: () => {
          server.close();
          network.drop(name);
        } };
      } else {
        let detach: (() => void) | undefined;
        let released = false;
        host.net = { handle: () => {}, release: () => {
          released = true;
          detach?.();
          // The ring's end, for a guest parked on it (the remote server
          // is gone): it reads unavailable.
          new ByteRing(ring).close();
        } };
        attaching = network.attach(name, grant, ring, (event) => host.sender.send(event), claim).then((attached) => {
          detach = attached.detach;
          if (released) attached.detach();
          return attached.port;
        });
      }
    }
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
          case "net":
            host.net?.handle(message.request);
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
          case "console-mode":
            host.console?.applyMode(message.mode);
            break;
          case "console-err":
            host.console?.receiveErr(message.bytes);
            break;
          case "console-replayed":
            host.viewer?.receiveReplayed(message.stream, message.bytes);
            break;
          case "console-live":
            host.console?.replayEnded();
            break;
          case "exit": {
            const exit: Exit = { code: message.code };
            if (message.transcript !== undefined) {
              exit.transcript = message.transcript;
            }
            if (message.transcriptRemaining !== undefined) {
              exit.transcriptRemaining = message.transcriptRemaining;
            }
            if (message.divergence !== undefined) exit.divergence = message.divergence;
            host.exit = exit;
            host.close();
            started.reject(new Error(`guest exited with code ${exit.code}`));
            host.resolveExit(exit);
            break;
          }
          case "error": {
            const exit: Exit = { code: -1 };
            if (message.divergence !== undefined) exit.divergence = message.divergence;
            host.exit = exit;
            host.close();
            started.reject(new Error(message.message));
            host.resolveExit(exit);
            break;
          }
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
    if (block !== undefined) init.block = block;
    if (netRing !== undefined) init.net = netRing;
    if (netClaim !== undefined) init.netClaim = netClaim;
    if (netRing !== undefined && options.network?.answerMs !== undefined) {
      init.netAnswerMs = options.network.answerMs;
    }
    if (options.recordEffects !== undefined) init.recordEffects = options.recordEffects;
    if (options.transcriptFormat !== undefined) init.format = options.transcriptFormat;
    if (options.record !== undefined) init.record = options.record;
    if (options.replay !== undefined) init.replay = options.replay;
    if (options.seek !== undefined) init.seek = options.seek;
    if (options.seekStamp !== undefined) init.seekStamp = options.seekStamp;
    if (options.session !== undefined) init.session = options.block ?? "block";
    if (options.determinism !== undefined) init.determinism = options.determinism;
    if (consoleInit !== undefined) init.console = consoleInit;
    if (options.config !== undefined) init.config = options.config;
    init.shutdown = host.shutdownWord.buffer as SharedArrayBuffer;
    attaching.then(
      (port) => {
        if (port === undefined) host.worker.postMessage(init);
        else {
          init.netPort = port;
          host.worker.postMessage(init, [port]);
        }
      },
      (error: unknown) => {
        host.close();
        started.reject(error instanceof Error ? error : new Error(String(error)));
        host.resolveExit({ code: -1 });
      },
    );
    return ready;
  }

  /// Refuse every pending request and all later ones: the guest is
  /// gone. Responses already posted arrived before the exit message
  /// (one ordered port), so nothing answerable is refused.
  private close(): void {
    if (this.closed) return;
    this.closed = true;
    // A stopped block's view is released: its listeners close, its
    // published ports are free again, its watches end unfired.
    this.net?.release();
    // Its console is free again, and cooked if it held it raw.
    this.console?.detach();
    for (const waiter of this.waiters.values()) waiter.reject(unavailable());
    this.waiters.clear();
  }

  /**
   * Send one server-protocol request; resolves with the block's
   * response envelope, or rejects with an `overloaded` StoreError
   * ("store temporarily unavailable") once the guest has exited or
   * failed.
   */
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

  /**
   * Request shutdown (the null mailbox event); resolves with the guest's
   * exit code. Graceful by default, as natively: the block finishes what
   * it is doing. `immediate` also ends a console wait it is parked in
   * (`cancelled`, "console wait interrupted by shutdown") — never a stdout
   * line parked for room, which natively is not cancelled either. A replay
   * that diverged rejects with the divergence (`DivergedRun`): the run
   * failed, whatever the guest returned.
   */
  async shutdown(options: { immediate?: boolean } = {}): Promise<number> {
    if (!this.closed) {
      Atomics.store(this.shutdownWord, 0, 1);
      // A turn-driven block held (a stop, a paused seek) waits on the word.
      Atomics.notify(this.shutdownWord, 0);
      this.sender.send(null);
      if (options.immediate === true) this.console?.cancelWaits();
    }
    return this.verdict(await this.exited);
  }

  /**
   * Wait for the guest to exit on its own (no shutdown is requested);
   * resolves with its exit code, or rejects as `shutdown` does for a
   * diverged replay.
   */
  async finished(): Promise<number> {
    return this.verdict(await this.exited);
  }

  private verdict(exit: Exit): number {
    this.worker.terminate?.();
    if (exit.divergence !== undefined) throw new DivergedRun(exit.divergence);
    return exit.code;
  }

  /** A replayed run's divergence (spec 12), once it has ended. */
  divergence(): string | undefined {
    return this.exit?.divergence;
  }

  /**
   * The recorded run's transcript as JSONL — present after shutdown
   * of a run started with `record: true`.
   */
  transcript(): string | undefined {
    return this.exit?.transcript;
  }

  /**
   * Entries a replayed run left unconsumed — present after shutdown
   * of a run started with `replay`.
   */
  transcriptRemaining(): number | undefined {
    return this.exit?.transcriptRemaining;
  }
}
