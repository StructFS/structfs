// The page's network: one `Switch` for every block the page runs, each
// block's view of it granted as `$net` is natively (spec 15, *Featherweight's
// grant*), and the page itself as the host — reaching a block's listener
// through a published port, as a host client reaches one through `fw -p`.
//
// A block's view behaves as `fw`'s `Union(switch endpoint, Policy(Edge))`
// with no outbound rules: everything the switch names (the block's own
// loopback, its peers by name, its links) is the switch's; any other
// destination is the policy's, which admits none — a connect or datagram
// to it is `forbidden` ("policy refuses a connection to …") and a lookup
// of it `forbidden` ("policy refuses resolving '…'"), the native refusals.
// The block reads its policy as the native union merges it: its links, an
// empty allowlist, its guest ports (`published` or exposed), and
// `allow_unpublished: true` (an unpublished listen opens on the switch).
// A listener on a published port reads `published: true`.
//
// The page edge (`BrowserNetwork.connect`) is the publication direction:
// the page connects to a published host address and the block accepts the
// connection on its listener — its `remote` the page client's address
// (`127.0.0.1:{port}`, ports from 49152), its `local` `{block}:{port}`. It
// answers a duplex of WHATWG streams. No real sockets, no fetch; a block
// cannot connect out to the page (there is no outbound edge).
//
// Everything here runs on the main thread. A block's worker reaches its
// view by `NetServer` (below): operations arrive as messages and are
// answered through a `ByteRing` the parked worker reads; a `ready` read
// is answered when it would answer; watch firings go into the block's
// mailbox channel.

import { ByteRing } from "./byte-ring.ts";
import { errorKinds } from "./errors.ts";
import {
  BufferBudget,
  checkEndpointName,
  endpointText,
  linksPolicy,
  mergePolicy,
  parseEndpoint,
  parseIp,
  Switch,
  type Duplex,
  type Limits,
  type NetView,
  type Now,
  type SwitchEndpoint,
} from "./net-store.ts";
import { getPath, idOf, keyOf } from "./net-store.ts";
import { status, StoreError, type StoreValue } from "./structfs-host.ts";
import { kindOf } from "./transcript.ts";
import { decodeValueJson, encodeValueJsonBytes } from "./value-json.ts";

/// A published TCP port (`structfs_net::Publication`): a listen on guest
/// port `guest` is reachable from the page at `host` (`addr:port`).
export interface Publication {
  guest: number;
  host: string;
}

/// What a block is granted: the `structfs_net::PolicyConfig` fields this
/// host enforces, in the same JSON shape. `allow` must be empty (this host
/// has no outbound edge); unknown fields are refused, as natively.
export interface NetworkGrant {
  publish?: Publication[];
  expose?: number[];
  links?: Record<string, string>;
  reserved?: string[];
  allow?: string[];
  allow_unpublished?: boolean;
  limits?: Partial<Limits>;
}

const GRANT_FIELDS = ["publish", "expose", "links", "reserved", "allow", "allow_unpublished", "limits"];

const invalid = (message: string): StoreError => new StoreError(status.INVALID_ARGUMENT, message);
const policyRefuses = (what: string): StoreError =>
  new StoreError(status.PERMISSION_DENIED, `policy refuses ${what}`);

/// A host address as the page names one: `127.0.0.1` for `localhost`.
function hostAddress(text: string): string {
  const endpoint = parseEndpoint(text);
  if (endpoint.port === 0) throw invalid(`publication host '${text}' needs a nonzero port`);
  const host = endpoint.host.toLowerCase() === "localhost" ? "127.0.0.1" : endpoint.host;
  if (parseIp(host) === undefined) throw invalid(`publication host '${text}' is not an address`);
  return endpointText({ host, port: endpoint.port });
}

/// One block's view: its switch endpoint, behind the grant's policy.
export class GrantedView implements NetView {
  readonly endpoint: SwitchEndpoint;
  readonly block: string;
  /// Guest port → the host address it is published at.
  readonly published: Map<number, string>;
  private readonly exposed: readonly number[];

  constructor(endpoint: SwitchEndpoint, published: Map<number, string>, exposed: readonly number[]) {
    this.endpoint = endpoint;
    this.block = endpoint.name;
    this.published = published;
    this.exposed = exposed;
  }

  /// The guest's `policy`, merged as the native union merges its sides.
  private policy(): StoreValue {
    const tcp: [string, StoreValue][] = this.exposed.map((port) => [String(port), { published: false }]);
    for (const port of this.published.keys()) {
      const at = tcp.findIndex(([p]) => p === String(port));
      const entry: [string, StoreValue] = [String(port), { published: true }];
      if (at >= 0) tcp[at] = entry;
      else tcp.push(entry);
    }
    const guestView = {
      allow: [],
      allow_unpublished: false,
      links: {},
      tcp: Object.fromEntries(tcp),
      udp: {},
    };
    const links = this.endpoint.engine.backend.links();
    return mergePolicy(linksPolicy(links), guestView);
  }

  now(path: string): Now {
    const parts = path === "" ? [] : path.split("/");
    if (parts[0] === "policy") return { value: getPath(this.policy(), parts.slice(1)) };
    if (parts[0] === "resolve" && parts.length >= 2) {
      const name = keyOf(parts[1] ?? "");
      if (name !== undefined && !this.endpoint.resolves(name)) {
        throw policyRefuses(`resolving '${name}'`);
      }
    }
    return this.endpoint.now(path);
  }

  read(path: string): StoreValue | undefined {
    const now = this.now(path);
    if ("parked" in now) throw new StoreError(status.OVERLOADED, `${path} is not ready (wait on it)`);
    return now.value;
  }

  wait(path: string, signal?: AbortSignal): Promise<StoreValue | undefined> {
    try {
      this.now(path);
    } catch (error) {
      return Promise.reject(error);
    }
    if (path.split("/")[0] === "policy") return Promise.resolve(this.read(path));
    return this.endpoint.wait(path, signal);
  }

  write(path: string, value: StoreValue): string {
    const parts = path === "" ? [] : path.split("/");
    if (parts.length === 2 && parts[0] === "tcp" && parts[1] === "connect") {
      // Parse as the store would (its refusals come first), then route.
      const to = destination(value, "connect");
      if (to !== undefined && !this.endpoint.resolves(to.host)) {
        throw policyRefuses(`a connection to ${endpointText(to)}`);
      }
    }
    if (parts.length === 4 && parts[0] === "udp" && parts[1] === "sockets" && parts[3] === "send") {
      const id = idOf(parts[2] ?? "");
      const live = typeof id === "number" && this.endpoint.read(`udp/sockets/${id}`) !== undefined;
      const to = live ? destination(value, "send") : undefined;
      if (to !== undefined && !this.endpoint.resolves(to.host)) {
        throw policyRefuses(`a connection to ${endpointText(to)}`);
      }
    }
    return this.endpoint.write(path, value);
  }

  release(): void {
    this.endpoint.release();
  }
}

/// The `to` of a well-formed connect or send request, or `undefined` when
/// the request is malformed (the store refuses it, with its own words).
function destination(value: StoreValue, what: "connect" | "send"): { host: string; port: number } | undefined {
  if (value === null || typeof value !== "object" || Array.isArray(value)) return undefined;
  const map = value as Record<string, unknown>;
  const allowed = what === "connect" ? ["to", "options"] : ["to", "bytes"];
  if (Object.keys(map).some((key) => !allowed.includes(key))) return undefined;
  try {
    const to = map["to"];
    let endpoint: { host: string; port: number } | undefined;
    if (typeof to === "string") endpoint = parseEndpoint(to);
    else if (to !== null && typeof to === "object" && !Array.isArray(to)) {
      const { host, port } = to as Record<string, unknown>;
      if (typeof host === "string" && typeof port === "number" && Number.isSafeInteger(port) && port <= 65535) {
        endpoint = { host, port };
      }
    }
    if (endpoint === undefined || endpoint.port === 0) return undefined;
    if (what === "send" && map["bytes"] === undefined) return undefined;
    return endpoint;
  } catch {
    return undefined;
  }
}

/// A page-side connection to a block: the bytes the block sends arrive on
/// `readable`, what is written to `writable` reaches the block. Closing
/// `writable` half-closes (the block reads EOF); `close()` ends both.
export interface PageConnection {
  readonly readable: ReadableStream<Uint8Array>;
  readonly writable: WritableStream<Uint8Array>;
  /// The block's side, `{block}:{port}`; the page's, `127.0.0.1:{port}`.
  readonly local: string;
  readonly remote: string;
  close(): void;
}

/// The page's network: the switch every block shares, the blocks'
/// granted views, and the page edge.
export class BrowserNetwork {
  readonly switch: Switch;
  private readonly views = new Map<string, GrantedView>();
  private nextPagePort = 49_152;

  constructor(limits: Partial<Limits> = {}) {
    this.switch = new Switch(limits);
  }

  /// Grant block `block` its view (one per block, while it runs): its
  /// switch endpoint, its links, and the page's publications. Refused
  /// (`invalid_argument`, `conflict`) as `fw` refuses a bad grant.
  view(block: string, grant: NetworkGrant = {}): GrantedView {
    for (const key of Object.keys(grant)) {
      if (!GRANT_FIELDS.includes(key)) throw invalid(`the network grant has no field '${key}'`);
    }
    if ((grant.allow ?? []).length > 0) {
      throw invalid("this host has no outbound edge: a block can reach only the switch");
    }
    checkEndpointName(block);
    const published = new Map<number, string>();
    for (const publication of grant.publish ?? []) {
      if (!Number.isInteger(publication.guest) || publication.guest <= 0 || publication.guest > 65535) {
        throw invalid(`guest port ${publication.guest} cannot be published`);
      }
      if (grant.expose !== undefined && !grant.expose.includes(publication.guest)) {
        throw invalid(`guest port ${publication.guest} is not exposed`);
      }
      if (published.has(publication.guest)) {
        throw invalid(`guest port ${publication.guest} is published twice`);
      }
      const host = hostAddress(publication.host);
      for (const view of this.views.values()) {
        for (const other of view.published.values()) {
          if (other === host) throw invalid(`host address ${host} is published already`);
        }
      }
      published.set(publication.guest, host);
    }
    const limits = { ...this.switch.limits, ...(grant.limits ?? {}) };
    const endpoint = this.switch.endpoint(block, "", new BufferBudget(limits.buffer_bytes));
    endpoint.publishing((port) => published.has(port));
    for (const [name, peer] of Object.entries(grant.links ?? {})) endpoint.link(name, peer);
    endpoint.reserve(grant.reserved ?? []);
    const view = new GrantedView(endpoint, published, grant.expose ?? []);
    this.views.set(block, view);
    return view;
  }

  /// A block stopped: its view is released and it leaves the switch.
  drop(block: string): void {
    this.views.get(block)?.endpoint.drop();
    this.views.delete(block);
  }

  /// Connect to a published host address (`8080` is `127.0.0.1:8080`):
  /// the block listening on the guest port published there accepts it.
  /// Refused (as a host refuses a port nothing listens on) when nothing is
  /// published there, nothing listens, or the listener's backlog is full.
  connect(to: number | string): PageConnection {
    const host = hostAddress(typeof to === "number" ? `127.0.0.1:${to}` : to);
    for (const view of this.views.values()) {
      for (const [guest, published] of view.published) {
        if (published !== host) continue;
        const remote = `127.0.0.1:${this.nextPagePort}`;
        const duplex = view.endpoint.offer(guest, remote);
        if (duplex === undefined) break;
        this.nextPagePort = this.nextPagePort === 65_535 ? 49_152 : this.nextPagePort + 1;
        return pageConnection(duplex, this.switch, `${view.block}:${guest}`, remote);
      }
    }
    throw new StoreError(status.CONFLICT, `connection refused: ${host}`);
  }
}

/// Resolves on the next change anywhere on the network.
const changed = (network: Switch): Promise<void> =>
  new Promise((resolve) => {
    const stop = network.changes.subscribe(() => {
      stop();
      resolve();
    });
  });

function pageConnection(duplex: Duplex, network: Switch, local: string, remote: string): PageConnection {
  const readable = new ReadableStream<Uint8Array>({
    async pull(controller) {
      for (;;) {
        let bytes: Uint8Array | undefined;
        try {
          bytes = duplex.tryRead(64 * 1024);
        } catch {
          controller.error(new Error("connection reset"));
          return;
        }
        if (bytes === undefined) {
          await changed(network);
          continue;
        }
        if (bytes.length === 0) controller.close();
        else controller.enqueue(bytes);
        return;
      }
    },
    cancel() {
      duplex.finish();
    },
  });
  const writable = new WritableStream<Uint8Array>({
    async write(chunk) {
      let at = 0;
      while (at < chunk.length) {
        const ready = duplex.readiness();
        if (ready.writeClosed || ready.closed) throw new Error("the block closed the connection");
        if (ready.writable === 0) {
          await changed(network);
          continue;
        }
        const n = Math.min(ready.writable, chunk.length - at);
        duplex.tryWrite(chunk.subarray(at, at + n));
        at += n;
      }
    },
    close() {
      duplex.shutdownWrite();
    },
    abort() {
      duplex.close();
    },
  });
  return { readable, writable, local, remote, close: () => duplex.finish() };
}

// ── Serving a block's worker ──────────────────────────────────────────

/// What a block's worker asks of its view.
export type NetRequest =
  | { type: "net"; op: "read"; path: string }
  | { type: "net"; op: "write"; path: string; data: string }
  | { type: "watch"; id: number; path: string; at: string }
  | { type: "unwatch"; id: number };

/// The spec 07 error map a failed watch reports (`{type, message,
/// retryable}`, the message at most 256 bytes), as natively.
export function watchError(error: unknown, at: string): Record<string, unknown> {
  const label = kindOf(error);
  const row = errorKinds.find((r) => r.label === label && r.canonical) ?? errorKinds.find((r) => r.label === label);
  let message = error instanceof Error ? error.message : String(error);
  if (label === "overloaded") message = "store temporarily unavailable";
  else if (label === "cancelled") message = "operation cancelled";
  else if (label === "not_found") message = `not found: ${at}`;
  const bytes = new TextEncoder().encode(message);
  if (bytes.length > 256) {
    let end = 256;
    while (end > 0 && ((bytes[end] ?? 0) & 0xc0) === 0x80) end -= 1;
    message = new TextDecoder().decode(bytes.subarray(0, end));
  }
  return { message, retryable: row?.retryable ?? false, type: row?.wire ?? "store_error" };
}

/// An answer as the channel frames it (tagged Value JSON, length-prefixed).
function frame(answer: StoreValue): Uint8Array {
  const body = encodeValueJsonBytes(answer);
  const out = new Uint8Array(4 + body.length);
  new DataView(out.buffer).setUint32(0, body.length, true);
  out.set(body, 4);
  return out;
}

const errorAnswer = (error: unknown): StoreValue => {
  const message = error instanceof Error ? error.message : String(error);
  const code = error instanceof StoreError ? error.code : status.OTHER;
  const detail = error instanceof StoreError ? error.detail : {};
  return { error: { code, detail, message } };
};

/// Serves one block's worker from its view: each operation answered into
/// `ring` (in order: the worker asks one at a time), watches fired into
/// the block's mailbox by `deliver`.
export class NetServer {
  private readonly view: NetView;
  private readonly ring: ByteRing;
  private readonly deliver: (event: unknown) => void;
  private readonly watches = new Map<number, AbortController>();
  private queue: Promise<void> = Promise.resolve();

  constructor(view: NetView, ring: ByteRing, deliver: (event: unknown) => void) {
    this.view = view;
    this.ring = ring;
    this.deliver = deliver;
  }

  handle(request: NetRequest): void {
    switch (request.type) {
      case "net":
        this.queue = this.queue.then(() => this.answer(request));
        return;
      case "watch":
        this.watch(request.id, request.path, request.at);
        return;
      case "unwatch":
        this.watches.get(request.id)?.abort();
        this.watches.delete(request.id);
        return;
    }
  }

  private async answer(request: Extract<NetRequest, { type: "net" }>): Promise<void> {
    let answer: StoreValue;
    try {
      if (request.op === "read") {
        const now = this.view.now(request.path);
        const value = "parked" in now ? await this.view.wait(request.path) : now.value;
        answer = value === undefined ? { absent: true } : { ok: value };
      } else {
        answer = { ok: this.view.write(request.path, decodeValueJson(request.data)) };
      }
    } catch (error) {
      answer = errorAnswer(error);
    }
    let bytes = frame(answer);
    if (bytes.length > this.ring.capacity) {
      bytes = frame(errorAnswer(new StoreError(status.RESOURCE_LIMIT, "answer exceeds the network channel")));
    }
    await this.ring.waitRoom(bytes.length);
    this.ring.writeAll(bytes);
  }

  /// Wait on `path` for watch `id` (its namespace path `at`): one event,
  /// `{"$watch": id, error?}`, into the mailbox, unless cancelled first.
  private watch(id: number, path: string, at: string): void {
    const abort = new AbortController();
    this.watches.set(id, abort);
    this.view.wait(path, abort.signal).then(
      (value) => {
        if (abort.signal.aborted) return;
        this.watches.delete(id);
        this.deliver(
          value === undefined
            ? { $watch: id, error: watchError(new StoreError(status.NOT_FOUND, ""), at) }
            : { $watch: id },
        );
      },
      (error: unknown) => {
        if (abort.signal.aborted) return;
        this.watches.delete(id);
        this.deliver({ $watch: id, error: watchError(error, at) });
      },
    );
  }

  /// The block stopped: its watches end unfired.
  close(): void {
    for (const abort of this.watches.values()) abort.abort();
    this.watches.clear();
  }
}
