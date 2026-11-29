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
// streams, transferred from the network worker.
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

/// What the page asks of the network worker.
type Command =
  | { type: "init"; options: BrowserNetworkOptions }
  | { type: "attach"; id: number; block: string; grant: NetworkGrant; ring: SharedArrayBuffer; port: PortLike }
  | { type: "detach"; id: number }
  | { type: "connect"; call: number; to: number | string }
  | { type: "whenListening"; call: number; to: number | string }
  | { type: "abort"; call: number };

/// What the network worker answers.
type Reply =
  | { type: "attached"; id: number; error?: { code: number; message: string } }
  | { type: "deliver"; id: number; event: unknown }
  | {
      type: "connected";
      call: number;
      error?: { code: number; message: string };
      readable?: ReadableStream<Uint8Array>;
      writable?: WritableStream<Uint8Array>;
      local?: string;
      remote?: string;
    }
  | { type: "listening"; call: number; error?: { code: number; message: string } };

const failure = (error: unknown): { code: number; message: string } => ({
  code: error instanceof StoreError ? error.code : status.OTHER,
  message: error instanceof Error ? error.message : String(error),
});

/// Serve the page's network from inside this worker. `scope` is the
/// worker's own port (`self` in a browser, `parentPort` under Node).
export function serveNetwork(scope: PortLike): void {
  let network = new BrowserNetwork();
  const servers = new Map<number, { server: NetServer; block: string }>();
  const pending = new Map<number, AbortController>();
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
          reply({ type: "attached", id: command.id });
        } catch (error) {
          reply({ type: "attached", id: command.id, error: failure(error) });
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
      case "connect":
        try {
          const connection = network.connect(command.to);
          reply(
            {
              type: "connected",
              call: command.call,
              readable: connection.readable,
              writable: connection.writable,
              local: connection.local,
              remote: connection.remote,
            },
            [connection.readable, connection.writable],
          );
        } catch (error) {
          reply({ type: "connected", call: command.call, error: failure(error) });
        }
        return;
      case "whenListening": {
        const abort = new AbortController();
        pending.set(command.call, abort);
        network.whenListening(command.to, abort.signal).then(
          () => reply({ type: "listening", call: command.call }),
          (error: unknown) => reply({ type: "listening", call: command.call, error: failure(error) }),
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

/// The page's handle on a network worker.
export class RemoteNetwork {
  private readonly worker: WorkerLike;
  private nextId = 0;
  private readonly delivers = new Map<number, (event: unknown) => void>();
  private readonly calls = new Map<number, (reply: Reply) => void>();

  /// Drive the network worker `worker` (running `serveNetwork`), with the
  /// options a `BrowserNetwork` takes.
  constructor(worker: WorkerLike, options: BrowserNetworkOptions = {}) {
    this.worker = worker;
    const onReply = (reply: Reply): void => {
      if (reply.type === "deliver") this.delivers.get(reply.id)?.(reply.event);
      else {
        const key = reply.type === "attached" ? reply.id : reply.call;
        const call = this.calls.get(key);
        this.calls.delete(key);
        call?.(reply);
      }
    };
    if (typeof worker.on === "function") worker.on("message", (m) => onReply(m as Reply));
    else worker.addEventListener?.("message", (event) => onReply(event.data as Reply));
    worker.postMessage({ type: "init", options } satisfies Command);
  }

  private call<T extends Reply>(key: number, send: () => void): Promise<T> {
    return new Promise((resolve) => {
      this.calls.set(key, (reply) => resolve(reply as T));
      send();
    });
  }

  private static error(failed: { code: number; message: string }): StoreError {
    return new StoreError(failed.code as StoreError["code"], failed.message);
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
      this.worker.postMessage(
        { type: "attach", id, block, grant, ring, port: channel.port2 },
        [channel.port2],
      ),
    );
    if (reply.error !== undefined) {
      this.delivers.delete(id);
      throw RemoteNetwork.error(reply.error);
    }
    return {
      port: channel.port1 as unknown as PortLike,
      detach: () => {
        this.delivers.delete(id);
        this.worker.postMessage({ type: "detach", id } satisfies Command);
        channel.port1.close();
      },
    };
  }

  /// `BrowserNetwork.connect`, across the worker: the connection's
  /// streams are transferred to the page.
  async connect(to: number | string): Promise<PageConnection> {
    const call = this.nextId++;
    const reply = await this.call<Extract<Reply, { type: "connected" }>>(call, () =>
      this.worker.postMessage({ type: "connect", call, to } satisfies Command),
    );
    if (reply.error !== undefined || reply.readable === undefined || reply.writable === undefined) {
      throw RemoteNetwork.error(reply.error ?? { code: status.OTHER, message: "no connection" });
    }
    const { readable, writable } = reply;
    return {
      readable,
      writable,
      local: reply.local ?? "",
      remote: reply.remote ?? "",
      // Both directions end: the block drains, then reads EOF.
      close: () => {
        void writable.close().catch(() => {});
        void readable.cancel().catch(() => {});
      },
    };
  }

  /// `BrowserNetwork.whenListening`, across the worker.
  async whenListening(to: number | string, signal?: AbortSignal): Promise<void> {
    const call = this.nextId++;
    const abort = (): void => this.worker.postMessage({ type: "abort", call } satisfies Command);
    signal?.addEventListener("abort", abort, { once: true });
    const reply = await this.call<Extract<Reply, { type: "listening" }>>(call, () =>
      this.worker.postMessage({ type: "whenListening", call, to } satisfies Command),
    );
    signal?.removeEventListener("abort", abort);
    if (reply.error !== undefined) throw RemoteNetwork.error(reply.error);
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
