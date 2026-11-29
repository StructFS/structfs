// The page's network in a dedicated worker — the recommended way to run
// it: the switch, every block's view and their `NetServer`s live off the
// main thread, so a busy page (layout, an iframe's scripts) never delays
// a guest's network answers, and a guest's traffic never janks the page.
//
// Each block's worker talks to the network worker directly, over a
// MessagePort the host hands it, and reads its answers from its ring as
// ever; only watch firings come back through the main thread (they go
// into the block's mailbox channel, which the main thread owns). The
// page edge is proxied: `RemoteNetwork.connect` answers the connection's
// streams — transferred from the network worker where the platform can
// transfer WHATWG streams (Chromium, Firefox and Node can; Safari, as of
// this writing, cannot), else carried over a MessagePort, one chunk per
// pull and one acknowledgement per write, so backpressure holds either
// way. `close()` and `reset()` reach the network worker's end of the
// connection whether or not the streams are locked.
//
// If the network worker dies (an error, or it exits), every call pending
// on it is refused and every block's ring is closed — a parked guest reads
// `unavailable` rather than waiting forever.
//
// This module is both halves: `serveNetwork()` runs inside the network
// worker (`new Worker(new URL("./net-worker.ts", import.meta.url),
// {type: "module"})` starts it), and `RemoteNetwork` is the page's
// handle on it, which `WorkerHost.start({network: {network: remote}})`
// accepts in place of a `BrowserNetwork`.

import { ByteRing } from "./byte-ring.ts";
import {
  BrowserNetwork,
  NetServer,
  type BrowserNetworkOptions,
  type NetRequest,
  type NetworkGrant,
  type PageConnection,
} from "./net-grant.ts";
import { status, StoreError } from "./structfs-host.ts";
import type { WorkerLike } from "./worker-host.ts";

/// A MessagePort as both platforms present one.
interface PortLike {
  postMessage(message: unknown, transfer?: readonly unknown[]): void;
  on?(event: "message", handler: (data: unknown) => void): unknown;
  addEventListener?(event: "message", handler: (event: { data: unknown }) => void): void;
  start?(): void;
  close?(): void;
}

const listen = (port: PortLike, handler: (data: unknown) => void): void => {
  if (typeof port.on === "function") port.on("message", handler);
  else {
    port.addEventListener?.("message", (event) => handler(event.data));
    port.start?.();
  }
};

/// How a page connection's bytes cross: transferred streams, or a port.
export type Transport = "streams" | "port";

/// What the page asks of the network worker.
type Command =
  | { type: "init"; options: BrowserNetworkOptions }
  | { type: "attach"; id: number; block: string; grant: NetworkGrant; ring: SharedArrayBuffer; port: PortLike }
  | { type: "detach"; id: number }
  | { type: "connect"; call: number; to: number | string; transport: Transport }
  | { type: "end"; call: number; how: "close" | "reset" }
  | { type: "whenListening"; call: number; to: number | string }
  | { type: "abort"; call: number };

type Failure = { code: number; message: string };

/// What the network worker answers.
type Reply =
  | { type: "attached"; call: number; error?: Failure }
  | { type: "deliver"; id: number; event: unknown }
  | {
      type: "connected";
      call: number;
      error?: Failure;
      readable?: ReadableStream<Uint8Array>;
      writable?: WritableStream<Uint8Array>;
      port?: PortLike;
      local?: string;
      remote?: string;
    }
  | { type: "listening"; call: number; error?: Failure };

const failure = (error: unknown): Failure => ({
  code: error instanceof StoreError ? error.code : status.OTHER,
  message: error instanceof Error ? error.message : String(error),
});

/// Serve a page connection's streams over `port`: a `pull` answers one
/// chunk (or the end), a `write` is acknowledged once taken.
function servePort(port: PortLike, connection: PageConnection): void {
  const reader = connection.readable.getReader();
  const writer = connection.writable.getWriter();
  listen(port, (data) => {
    const message = data as { op: string; data?: Uint8Array };
    switch (message.op) {
      case "pull":
        reader.read().then(
          (chunk) => port.postMessage(chunk.done ? { op: "end" } : { op: "data", data: chunk.value }),
          (error: unknown) => port.postMessage({ op: "error", message: String(error) }),
        );
        return;
      case "write":
        writer.write(message.data ?? new Uint8Array(0)).then(
          () => port.postMessage({ op: "written" }),
          (error: unknown) => port.postMessage({ op: "write-error", message: String(error) }),
        );
        return;
      case "close":
        void writer.close().catch(() => {});
        return;
      case "cancel":
        void reader.cancel().catch(() => {});
        return;
      case "abort":
        void writer.abort().catch(() => {});
        return;
    }
  });
}

/// Serve the page's network from inside this worker. `scope` is the
/// worker's own port (`self` in a browser, `parentPort` under Node).
export function serveNetwork(scope: PortLike): void {
  let network = new BrowserNetwork();
  const servers = new Map<number, { server: NetServer; block: string }>();
  const pending = new Map<number, AbortController>();
  const connections = new Map<number, PageConnection>();
  const reply = (message: Reply, transfer?: unknown[]): void => scope.postMessage(message, transfer);
  listen(scope, (data) => {
    const command = data as Command;
    switch (command.type) {
      case "init":
        network = new BrowserNetwork(command.options);
        return;
      case "attach": {
        try {
          const view = network.view(command.block, command.grant);
          const server = new NetServer(view, new ByteRing(command.ring), (event) =>
            reply({ type: "deliver", id: command.id, event }),
          );
          servers.set(command.id, { server, block: command.block });
          listen(command.port, (request) => server.handle(request as NetRequest));
          reply({ type: "attached", call: command.id });
        } catch (error) {
          reply({ type: "attached", call: command.id, error: failure(error) });
        }
        return;
      }
      case "detach": {
        const attached = servers.get(command.id);
        servers.delete(command.id);
        attached?.server.close();
        if (attached !== undefined) network.drop(attached.block);
        return;
      }
      case "connect": {
        let connection: PageConnection;
        try {
          connection = network.connect(command.to);
        } catch (error) {
          reply({ type: "connected", call: command.call, error: failure(error) });
          return;
        }
        connections.set(command.call, connection);
        const { local, remote } = connection;
        const viaPort = (): void => {
          const channel = new MessageChannel();
          servePort(channel.port1 as unknown as PortLike, connection);
          reply({ type: "connected", call: command.call, port: channel.port2 as unknown as PortLike, local, remote }, [
            channel.port2,
          ]);
        };
        if (command.transport === "port") {
          viaPort();
          return;
        }
        try {
          reply(
            { type: "connected", call: command.call, readable: connection.readable, writable: connection.writable, local, remote },
            [connection.readable, connection.writable],
          );
        } catch {
          // The platform cannot transfer streams: carry them over a port
          // (the streams are untouched by the failed transfer).
          try {
            viaPort();
          } catch (error) {
            connection.reset();
            connections.delete(command.call);
            reply({ type: "connected", call: command.call, error: failure(error) });
          }
        }
        return;
      }
      case "end": {
        const connection = connections.get(command.call);
        connections.delete(command.call);
        if (command.how === "close") connection?.close();
        else connection?.reset();
        return;
      }
      case "whenListening": {
        const abort = new AbortController();
        pending.set(command.call, abort);
        network.whenListening(command.to, abort.signal).then(
          () => {
            pending.delete(command.call);
            reply({ type: "listening", call: command.call });
          },
          (error: unknown) => {
            pending.delete(command.call);
            reply({ type: "listening", call: command.call, error: failure(error) });
          },
        );
        return;
      }
      case "abort":
        pending.get(command.call)?.abort();
        pending.delete(command.call);
        return;
    }
  });
}

/// The page's ends of a connection carried over a port.
function portStreams(port: PortLike): { readable: ReadableStream<Uint8Array>; writable: WritableStream<Uint8Array> } {
  type Answer = { op: string; data?: Uint8Array; message?: string };
  const reads: ((answer: Answer) => void)[] = [];
  const writes: ((answer: Answer) => void)[] = [];
  listen(port, (data) => {
    const answer = data as Answer;
    if (answer.op === "written" || answer.op === "write-error") writes.shift()?.(answer);
    else reads.shift()?.(answer);
  });
  const ask = (queue: ((answer: Answer) => void)[], message: unknown): Promise<Answer> =>
    new Promise((resolve) => {
      queue.push(resolve);
      port.postMessage(message);
    });
  return {
    readable: new ReadableStream<Uint8Array>({
      async pull(controller) {
        const answer = await ask(reads, { op: "pull" });
        if (answer.op === "data") controller.enqueue(answer.data ?? new Uint8Array(0));
        else if (answer.op === "end") controller.close();
        else controller.error(new Error(answer.message ?? "connection reset"));
      },
      cancel() {
        port.postMessage({ op: "cancel" });
      },
    }),
    writable: new WritableStream<Uint8Array>({
      async write(chunk) {
        const answer = await ask(writes, { op: "write", data: chunk });
        if (answer.op !== "written") throw new Error(answer.message ?? "the block closed the connection");
      },
      close() {
        port.postMessage({ op: "close" });
      },
      abort() {
        port.postMessage({ op: "abort" });
      },
    }),
  };
}

interface Pending {
  resolve: (reply: Reply) => void;
  reject: (error: Error) => void;
}

/// The page's handle on a network worker.
export class RemoteNetwork {
  private readonly worker: WorkerLike;
  private nextId = 0;
  private readonly delivers = new Map<number, (event: unknown) => void>();
  private readonly calls = new Map<number, Pending>();
  /// Every attached block's ring, closed if the network worker dies.
  private readonly rings = new Map<number, SharedArrayBuffer>();
  private dead: Error | undefined;
  /// Resets connections the page dropped without ending them.
  private readonly abandoned: FinalizationRegistry<number> | undefined;
  private readonly transport: Transport;

  /// Drive the network worker `worker` (running `serveNetwork`), with the
  /// options a `BrowserNetwork` takes; `transport` forces how page
  /// connections cross (default: transferred streams, else a port).
  constructor(worker: WorkerLike, options: BrowserNetworkOptions = {}, transport: Transport = "streams") {
    this.worker = worker;
    this.transport = transport;
    this.abandoned =
      typeof FinalizationRegistry === "function"
        ? new FinalizationRegistry((call) => this.end(call, "reset"))
        : undefined;
    const onReply = (reply: Reply): void => {
      if (reply.type === "deliver") this.delivers.get(reply.id)?.(reply.event);
      else {
        const call = this.calls.get(reply.call);
        this.calls.delete(reply.call);
        call?.resolve(reply);
      }
    };
    const died = (reason: unknown): void => this.die(reason);
    if (typeof worker.on === "function") {
      worker.on("message", (m) => onReply(m as Reply));
      worker.on("error", died);
      worker.on("exit", (code) => died(`exited with code ${String(code)}`));
    } else {
      worker.addEventListener?.("message", (event) => onReply(event.data as Reply));
      worker.addEventListener?.("error", (event) => died(event.message ?? "worker error"));
    }
    worker.postMessage({ type: "init", options } satisfies Command);
  }

  /// The network worker is gone: refuse what waits on it, and close every
  /// block's ring so no guest waits on it either.
  private die(reason: unknown): void {
    if (this.dead !== undefined) return;
    this.dead = new StoreError(
      status.OVERLOADED,
      `the network worker is gone: ${reason instanceof Error ? reason.message : String(reason)}`,
    );
    for (const call of this.calls.values()) call.reject(this.dead);
    this.calls.clear();
    for (const ring of this.rings.values()) new ByteRing(ring).close();
    this.rings.clear();
  }

  private call<T extends Reply>(key: number, send: () => void): Promise<T> {
    if (this.dead !== undefined) return Promise.reject(this.dead);
    return new Promise((resolve, reject) => {
      this.calls.set(key, { resolve: (reply) => resolve(reply as T), reject });
      send();
    });
  }

  private static error(failed: Failure): StoreError {
    return new StoreError(failed.code as StoreError["code"], failed.message);
  }

  private end(call: number, how: "close" | "reset"): void {
    if (this.dead === undefined) this.worker.postMessage({ type: "end", call, how } satisfies Command);
  }

  /// Grant block `block` its view in the network worker, serving `ring`;
  /// answers the port the block's worker sends its requests on, and a
  /// `detach` for when the block stops.
  async attach(
    block: string,
    grant: NetworkGrant,
    ring: SharedArrayBuffer,
    deliver: (event: unknown) => void,
  ): Promise<{ port: PortLike; detach: () => void }> {
    const id = this.nextId++;
    const channel = new MessageChannel();
    this.delivers.set(id, deliver);
    const reply = await this.call<Extract<Reply, { type: "attached" }>>(id, () =>
      this.worker.postMessage({ type: "attach", id, block, grant, ring, port: channel.port2 }, [channel.port2]),
    );
    if (reply.error !== undefined) {
      this.delivers.delete(id);
      throw RemoteNetwork.error(reply.error);
    }
    this.rings.set(id, ring);
    return {
      port: channel.port1 as unknown as PortLike,
      detach: () => {
        this.delivers.delete(id);
        this.rings.delete(id);
        if (this.dead === undefined) this.worker.postMessage({ type: "detach", id } satisfies Command);
        channel.port1.close();
      },
    };
  }

  /// `BrowserNetwork.connect`, across the worker. `close()` and `reset()`
  /// end the network worker's side directly, whatever holds the streams'
  /// locks; a connection dropped without either is reset when collected
  /// (a backstop only).
  async connect(to: number | string): Promise<PageConnection> {
    const call = this.nextId++;
    const reply = await this.call<Extract<Reply, { type: "connected" }>>(call, () =>
      this.worker.postMessage({ type: "connect", call, to, transport: this.transport } satisfies Command),
    );
    if (reply.error !== undefined) throw RemoteNetwork.error(reply.error);
    let source: { readable: ReadableStream<Uint8Array>; writable: WritableStream<Uint8Array> };
    if (reply.readable !== undefined && reply.writable !== undefined) {
      source = { readable: reply.readable, writable: reply.writable };
    } else if (reply.port !== undefined) {
      source = portStreams(reply.port);
    } else {
      throw new StoreError(status.OTHER, "no connection");
    }
    // The backstop's token, held by both streams' callbacks and by the
    // connection's own methods.
    const token = { call, ended: false };
    const finish = (how: "close" | "reset"): void => {
      if (token.ended) return;
      token.ended = true;
      this.abandoned?.unregister(token);
      this.end(token.call, how);
    };
    const readable = source.readable.pipeThrough(
      new TransformStream<Uint8Array, Uint8Array>({
        transform(chunk, controller) {
          if (!token.ended) controller.enqueue(chunk);
        },
      }),
    );
    const inward = new TransformStream<Uint8Array, Uint8Array>({
      transform(chunk, controller) {
        if (token.ended) throw new Error("the connection was closed");
        controller.enqueue(chunk);
      },
    });
    void inward.readable.pipeTo(source.writable).catch(() => {});
    this.abandoned?.register(token, call, token);
    return {
      readable,
      writable: inward.writable,
      local: reply.local ?? "",
      remote: reply.remote ?? "",
      close: () => finish("close"),
      reset: () => finish("reset"),
    };
  }

  /// `BrowserNetwork.whenListening`, across the worker.
  async whenListening(to: number | string, signal?: AbortSignal): Promise<void> {
    const call = this.nextId++;
    const abort = (): void => {
      if (this.dead === undefined) this.worker.postMessage({ type: "abort", call } satisfies Command);
    };
    signal?.addEventListener("abort", abort, { once: true });
    try {
      const reply = await this.call<Extract<Reply, { type: "listening" }>>(call, () =>
        this.worker.postMessage({ type: "whenListening", call, to } satisfies Command),
      );
      if (reply.error !== undefined) throw RemoteNetwork.error(reply.error);
    } finally {
      signal?.removeEventListener("abort", abort);
    }
  }
}

// Started as a worker, serve: a browser worker scope, or a Node worker
// started with `workerData: "structfs-network"`. Imported anywhere else
// (the page, for `RemoteNetwork`), nothing runs.
const scope = globalThis as { WorkerGlobalScope?: unknown; process?: unknown };
if (typeof scope.WorkerGlobalScope === "function" && self instanceof (scope.WorkerGlobalScope as typeof Object)) {
  serveNetwork(self as unknown as PortLike);
} else if (typeof scope.process === "object") {
  const node = await import("node:worker_threads");
  if (node.parentPort !== null && node.workerData === "structfs-network") {
    serveNetwork(node.parentPort as unknown as PortLike);
  }
}
