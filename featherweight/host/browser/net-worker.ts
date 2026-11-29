// The page's network in a dedicated worker — the recommended way to run
// it: the switch, every block's view and their `NetServer`s live off the
// main thread, so a busy page (layout, an iframe's scripts) never delays
// a guest's network answers, and a guest's traffic never janks the page.
//
// Each block's worker talks to the network worker directly, over a
// MessagePort the host hands it, and reads its answers from its ring as
// ever; only watch firings come back through the main thread (they go
// into the block's mailbox channel, which the main thread owns).
//
// The page edge is proxied over one MessagePort per connection, in order:
// a `pull` answers one chunk (or the end), a `write` is acknowledged once
// the block's receive buffer took the chunk — so a page `write()`
// resolves exactly when it would locally, and backpressure holds — and
// `close` comes in band, after every write before it: the network side
// finishes transmit (the block drains every acknowledged byte, then reads
// EOF), ends receive, and acknowledges. `reset` is immediate. Nothing
// depends on transferring WHATWG streams, so every platform behaves
// alike.
//
// If the network worker dies (an error, or it exits), every call pending
// on it is refused, every live page connection's streams error, and every
// block's ring is closed — a parked guest reads `unavailable` rather than
// waiting forever.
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
  weakly,
  type BrowserNetworkOptions,
  type CloseOptions,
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
  | {
      type: "attach";
      id: number;
      block: string;
      grant: NetworkGrant;
      ring: SharedArrayBuffer;
      claim: SharedArrayBuffer;
      port: PortLike;
    }
  | { type: "detach"; id: number }
  | { type: "connect"; call: number; to: number | string }
  | { type: "reset"; call: number }
  | { type: "whenListening"; call: number; to: number | string }
  | { type: "abort"; call: number };

type Failure = { code: number; message: string };

/// What the network worker answers.
type Reply =
  | { type: "attached"; call: number; error?: Failure }
  | { type: "deliver"; id: number; event: unknown }
  | { type: "connected"; call: number; error?: Failure; port?: PortLike; local?: string; remote?: string }
  | { type: "listening"; call: number; error?: Failure };

const failure = (error: unknown): Failure => ({
  code: error instanceof StoreError ? error.code : status.OTHER,
  message: error instanceof Error ? error.message : String(error),
});

/// Serve a page connection over `port` (the protocol above). `done` runs
/// once both directions have ended.
function servePort(port: PortLike, connection: PageConnection, done: () => void): void {
  const reader = connection.readable.getReader();
  const writer = connection.writable.getWriter();
  let reading = true;
  let writing = true;
  const check = (): void => {
    if (!reading && !writing) done();
  };
  // Writes run one after another, and a close after them.
  let writes: Promise<void> = Promise.resolve();
  listen(port, (data) => {
    const message = data as { op: string; data?: Uint8Array };
    switch (message.op) {
      case "pull":
        reader.read().then(
          (chunk) => {
            if (chunk.done) {
              reading = false;
              check();
            }
            port.postMessage(chunk.done ? { op: "end" } : { op: "data", data: chunk.value });
          },
          (error: unknown) => {
            reading = false;
            check();
            port.postMessage({ op: "error", message: error instanceof Error ? error.message : String(error) });
          },
        );
        return;
      case "write":
        writes = writes.then(() =>
          writer.write(message.data ?? new Uint8Array(0)).then(
            () => port.postMessage({ op: "written" }),
            (error: unknown) =>
              port.postMessage({ op: "write-error", message: error instanceof Error ? error.message : String(error) }),
          ),
        );
        return;
      case "shutdown":
        // The page closed its writable: after every write, half-close.
        writes = writes.then(() => writer.close().catch(() => {})).then(() => {
          writing = false;
          check();
        });
        return;
      case "cancel":
        void reader.cancel().catch(() => {});
        reading = false;
        check();
        return;
      case "close":
        // After every write: finish transmit, end receive, acknowledge.
        writes = writes.then(async () => {
          await writer.close().catch(() => {});
          await connection.close();
          reading = false;
          writing = false;
          port.postMessage({ op: "closed" });
          check();
        });
        return;
      case "reset":
        connection.reset();
        reading = false;
        writing = false;
        check();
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
  /// Live page connections by call id; an entry leaves once its
  /// connection has ended both ways, or was reset.
  const connections = new Map<number, { connection: PageConnection; port: { close(): void } }>();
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
          const server = new NetServer(
            view,
            new ByteRing(command.ring),
            (event) => reply({ type: "deliver", id: command.id, event }),
            command.claim,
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
        const channel = new MessageChannel();
        connections.set(command.call, { connection, port: channel.port1 });
        servePort(channel.port1 as unknown as PortLike, connection, () => {
          connections.delete(command.call);
          channel.port1.close();
        });
        const { local, remote } = connection;
        reply({ type: "connected", call: command.call, port: channel.port2 as unknown as PortLike, local, remote }, [
          channel.port2,
        ]);
        return;
      }
      case "reset": {
        // The page's backstop: a connection it dropped without ending.
        const live = connections.get(command.call);
        connections.delete(command.call);
        live?.connection.reset();
        live?.port.close();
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

interface Pending {
  resolve: (reply: Reply) => void;
  reject: (error: Error) => void;
}

/// What a connection's port answers.
type Answer = { op: string; data?: Uint8Array; message?: string };

/// A remote connection as its port and the worker's death see it. It never
/// refers to the page's handles (its queues hold their resolvers weakly),
/// so the page dropping them lets the backstop fire while the port is
/// still open.
interface Link {
  readonly port: PortLike;
  readonly reads: ((answer: Answer) => void)[];
  readonly writes: ((answer: Answer) => void)[];
  /// A close in progress: resolved by the `closed` acknowledgement.
  closing: ((how: "closed" | "reset") => void) | undefined;
  failed: Error | undefined;
}

/// The network worker is gone: every pending answer errors, a close in
/// progress resolves `reset`, and the port closes.
function fail(link: Link, error: Error): void {
  link.failed = error;
  for (const answer of [...link.reads.splice(0), ...link.writes.splice(0)]) {
    answer({ op: "error", message: error.message });
  }
  const closing = link.closing;
  link.closing = undefined;
  closing?.("reset");
  link.port.close?.();
}

/// The page's handle on a network worker.
export class RemoteNetwork {
  private readonly worker: WorkerLike;
  private nextId = 0;
  private readonly delivers = new Map<number, (event: unknown) => void>();
  private readonly calls = new Map<number, Pending>();
  /// Every attached block's ring, closed if the network worker dies.
  private readonly rings = new Map<number, SharedArrayBuffer>();
  /// Every live page connection's link, by call id: failed if it dies.
  private readonly live = new Map<number, Link>();
  private dead: Error | undefined;
  /// Resets connections the page dropped without ending them.
  private readonly abandoned: FinalizationRegistry<number> | undefined;

  /// Drive the network worker `worker` (running `serveNetwork`), with the
  /// options a `BrowserNetwork` takes.
  constructor(worker: WorkerLike, options: BrowserNetworkOptions = {}) {
    this.worker = worker;
    this.abandoned =
      typeof FinalizationRegistry === "function"
        ? new FinalizationRegistry((call) => {
            if (this.dead === undefined) this.worker.postMessage({ type: "reset", call } satisfies Command);
            this.unlink(call);
          })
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

  /// The network worker is gone: refuse what waits on it, error every
  /// live connection's streams, and close every block's ring so no guest
  /// waits on it either.
  private die(reason: unknown): void {
    if (this.dead !== undefined) return;
    this.dead = new StoreError(
      status.OVERLOADED,
      `the network worker is gone: ${reason instanceof Error ? reason.message : String(reason)}`,
    );
    for (const call of this.calls.values()) call.reject(this.dead);
    this.calls.clear();
    for (const link of this.live.values()) fail(link, this.dead);
    this.live.clear();
    for (const ring of this.rings.values()) new ByteRing(ring).close();
    this.rings.clear();
    for (const port of this.ports) port.close();
    this.ports.clear();
  }

  /// Every attached block's request port, closed if the worker dies.
  private readonly ports = new Set<{ close(): void }>();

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

  /// Grant block `block` its view in the network worker, serving `ring`
  /// (its operations claimed through `claim`, net-client.ts); answers the
  /// port the block's worker sends its requests on, and a `detach` for
  /// when the block stops.
  async attach(
    block: string,
    grant: NetworkGrant,
    ring: SharedArrayBuffer,
    deliver: (event: unknown) => void,
    claim: SharedArrayBuffer,
  ): Promise<{ port: PortLike; detach: () => void }> {
    const id = this.nextId++;
    const channel = new MessageChannel();
    this.delivers.set(id, deliver);
    const reply = await this.call<Extract<Reply, { type: "attached" }>>(id, () =>
      this.worker.postMessage({ type: "attach", id, block, grant, ring, claim, port: channel.port2 }, [channel.port2]),
    );
    if (reply.error !== undefined) {
      this.delivers.delete(id);
      throw RemoteNetwork.error(reply.error);
    }
    this.rings.set(id, ring);
    this.ports.add(channel.port1);
    return {
      port: channel.port1 as unknown as PortLike,
      detach: () => {
        this.delivers.delete(id);
        this.rings.delete(id);
        this.ports.delete(channel.port1);
        if (this.dead === undefined) this.worker.postMessage({ type: "detach", id } satisfies Command);
        channel.port1.close();
      },
    };
  }

  /// `BrowserNetwork.connect`, across the worker, with the local
  /// guarantees: a `write()` resolves once the block's receive buffer
  /// took the chunk; `close()` delivers every such byte, then ends both
  /// directions, and resolves when done; `reset()` is immediate. A
  /// connection dropped without either is reset when collected (a
  /// backstop only).
  async connect(to: number | string): Promise<PageConnection> {
    const call = this.nextId++;
    const reply = await this.call<Extract<Reply, { type: "connected" }>>(call, () =>
      this.worker.postMessage({ type: "connect", call, to } satisfies Command),
    );
    if (reply.error !== undefined) throw RemoteNetwork.error(reply.error);
    if (reply.port === undefined) throw new StoreError(status.OTHER, "no connection");
    const link = this.link(call, reply.port);
    const { port } = link;
    // The backstop's token: every stream callback and the connection's
    // methods hold it, and it holds every pending answer's resolver, which
    // the link (reachable from the open port) reaches only weakly.
    const token = {
      ended: false,
      waiting: new Set<(answer: Answer) => void>(),
      closed: undefined as Promise<"closed" | "reset"> | undefined,
    };
    const settle = (): void => {
      token.ended = true;
      this.abandoned?.unregister(token);
    };
    const over = (): void => this.unlink(call);
    const ask = (queue: ((answer: Answer) => void)[], message: unknown): Promise<Answer> => {
      if (link.failed !== undefined) return Promise.resolve({ op: "error", message: link.failed.message });
      return new Promise((resolve) => {
        const answered = (answer: Answer): void => {
          token.waiting.delete(answered);
          resolve(answer);
        };
        token.waiting.add(answered);
        queue.push(weakly(answered));
        port.postMessage(message);
      });
    };
    const readable = new ReadableStream<Uint8Array>({
      async pull(controller) {
        const answer = await ask(link.reads, { op: "pull" });
        if (answer.op === "data") controller.enqueue(answer.data ?? new Uint8Array(0));
        else if (answer.op === "end") controller.close();
        else controller.error(link.failed ?? new Error(answer.message ?? "connection reset"));
      },
      cancel() {
        if (!token.ended) port.postMessage({ op: "cancel" });
      },
    });
    const writable = new WritableStream<Uint8Array>({
      async write(chunk) {
        if (token.ended) throw new Error("the connection was closed");
        const answer = await ask(link.writes, { op: "write", data: chunk });
        if (answer.op !== "written") {
          throw link.failed ?? new Error(answer.message ?? "the block closed the connection");
        }
      },
      close() {
        if (!token.ended) port.postMessage({ op: "shutdown" });
      },
      abort() {
        reset();
      },
    });
    // Reset, unless the connection is already over; a close in progress
    // then resolves "reset".
    const reset = (): void => {
      if (!this.live.has(call)) return;
      port.postMessage({ op: "reset" });
      settle();
      const closing = link.closing;
      link.closing = undefined;
      closing?.("reset");
      over();
    };
    this.abandoned?.register(token, call, token);
    return {
      readable,
      writable,
      local: reply.local ?? "",
      remote: reply.remote ?? "",
      close: (options?: CloseOptions) => {
        if (token.ended) return token.closed ?? Promise.resolve("reset");
        // In band, after every write before it; resolves once the network
        // side has finished both directions — which waits for the block to
        // take every queued byte, so a bound falls back to a reset.
        const closed = new Promise<"closed" | "reset">((resolve) => {
          link.closing = resolve;
        });
        token.closed = closed;
        port.postMessage({ op: "close" });
        settle();
        const { signal, deadlineMs } = options ?? {};
        if (signal?.aborted === true) reset();
        else if (signal !== undefined || deadlineMs !== undefined) {
          const timer = deadlineMs === undefined ? undefined : setTimeout(reset, deadlineMs);
          signal?.addEventListener("abort", reset, { once: true });
          void closed.then(() => {
            if (timer !== undefined) clearTimeout(timer);
            signal?.removeEventListener("abort", reset);
          });
        }
        return closed;
      },
      reset,
    };
  }

  /// A connection's link: its port's answers routed to the queues, the
  /// worker's death failing it. Built in a scope of its own — the port's
  /// listener keeps its scope alive, and must never reach the token.
  private link(call: number, port: PortLike): Link {
    const link: Link = { port, reads: [], writes: [], closing: undefined, failed: undefined };
    this.live.set(call, link);
    listen(port, (data) => {
      const answer = data as Answer;
      if (answer.op === "written" || answer.op === "write-error") link.writes.shift()?.(answer);
      else if (answer.op === "closed") {
        const closing = link.closing;
        link.closing = undefined;
        closing?.("closed");
        this.unlink(call);
      } else link.reads.shift()?.(answer);
    });
    return link;
  }

  /// The connection is over (closed, reset, collected, or the network
  /// worker gone): its port closes, so nothing keeps it alive after.
  private unlink(call: number): void {
    const link = this.live.get(call);
    this.live.delete(call);
    if (link === undefined) return;
    link.port.close?.();
    // Nothing answers on a closed port: a pending read ends, as it does
    // locally once the page ended the connection; a pending write fails.
    for (const answer of link.reads.splice(0)) answer({ op: "end" });
    for (const answer of link.writes.splice(0)) answer({ op: "write-error", message: "the connection was closed" });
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
