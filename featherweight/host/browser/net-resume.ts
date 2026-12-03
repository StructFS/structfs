// A guest's handle ids, kept meaningful across a seek handoff — the
// browser host's port of structfs-net's `Resume` (packages/net/src/resume.rs;
// spec 15, *Seek*).
//
// `Resume` sits between a block and its view and translates every handle
// id the block sees. While a seek's prefix replays, the host shows it each
// operation the block made beneath the mount (`observeRead`,
// `observeWrite`) — enough to know which handles the block believes are
// open and what it asked for. At the handoff (`resume`) it reconciles:
// every listener and socket is re-bound on the live view with its original
// request (at the port the block saw when it asked for any) and keeps its
// id, or reads `state: lost` when refused; every connection reads `state:
// reset`. New ids count up past every id the block holds. Without a seek
// it only renumbers, sequentially per collection in the order the block
// first sees each handle — as natively, where `fw` wraps every view in
// one.

import {
  Changes,
  getPath,
  idOf,
  PARKED,
  readMeta,
  triedRead,
  unserved,
  type NetView,
  type Now,
  type TriedRead,
} from "./net-store.ts";
import { status, StoreError, type StoreValue } from "./structfs-host.ts";

type Kind = "listener" | "conn" | "socket";

const COLLECTION: Record<Kind, string> = {
  listener: "tcp/listeners",
  conn: "tcp/conns",
  socket: "udp/sockets",
};
const TYPE: Record<Kind, string> = { listener: "listener", conn: "connection", socket: "socket" };
const SECTION: Record<Kind, string> = { listener: "listeners", conn: "conns", socket: "sockets" };

type Slot =
  | { kind: "live"; inner: number }
  | { kind: "prior"; request?: StoreValue; node?: Record<string, StoreValue> }
  | { kind: "gone"; node: Record<string, StoreValue> };

class Ids {
  readonly slots = new Map<number, Slot>();
  readonly guestOf = new Map<number, number>();
  /// The request that opened each handle the guest holds live, by guest
  /// id: what a checkpoint re-binds with (`ResumeView.export`).
  readonly requests = new Map<number, StoreValue>();
  next = 0;

  /// Refuse when no id is left to mint (`resource_limit`): every id minted
  /// is a safe integer, so a path can name it — never a wrap onto, or a
  /// collision with, an id held (as natively `Ids::can_mint`).
  canMint(): void {
    if (this.next > Number.MAX_SAFE_INTEGER) {
      throw new StoreError(status.RESOURCE_LIMIT, "the view's handle ids are exhausted", { kind: "resource_limit" });
    }
  }

  /// The guest id for inner handle `inner`, minting one on first sight
  /// (`resource_limit` once the ids are exhausted).
  guest(inner: number): number {
    const known = this.guestOf.get(inner);
    if (known !== undefined) return known;
    this.canMint();
    const guest = this.next++;
    this.guestOf.set(inner, guest);
    this.slots.set(guest, { kind: "live", inner });
    return guest;
  }

  release(guest: number): void {
    const slot = this.slots.get(guest);
    this.slots.delete(guest);
    this.requests.delete(guest);
    if (slot?.kind === "live") this.guestOf.delete(slot.inner);
  }

  prior(guest: number, request?: StoreValue): void {
    this.slots.set(guest, request === undefined ? { kind: "prior" } : { kind: "prior", request });
    this.next = Math.max(this.next, guest + 1);
  }
}

const isMap = (v: unknown): v is Record<string, StoreValue> =>
  v !== null && typeof v === "object" && !Array.isArray(v) && !(v instanceof Uint8Array);

const handleLink = (kind: Kind, id: number): Record<string, StoreValue> => ({
  path: `${COLLECTION[kind]}/${id}`,
  type: { name: TYPE[kind] },
});

/// `{collection}/{id}/{rest…}` (a non-canonical id names no handle: -1).
function handleOf(parts: readonly string[]): { kind: Kind; id?: number; rest: string[] } | undefined {
  const [a, b, c] = parts;
  let kind: Kind;
  if (a === "tcp" && b === "listeners") kind = "listener";
  else if (a === "tcp" && b === "conns") kind = "conn";
  else if (a === "udp" && b === "sockets") kind = "socket";
  else return undefined;
  if (parts.length === 2) return { kind, rest: [] };
  const id = idOf(c ?? "");
  return { kind, id: typeof id === "number" ? id : -1, rest: parts.slice(3) };
}

/// The id a link (`{path: "tcp/conns/3"}`) names, if one of `kind`.
function idOfLink(kind: Kind, value: StoreValue): number | undefined {
  if (!isMap(value) || typeof value["path"] !== "string") return undefined;
  const prefix = `${COLLECTION[kind]}/`;
  if (!value["path"].startsWith(prefix)) return undefined;
  const id = idOf(value["path"].slice(prefix.length));
  return typeof id === "number" ? id : undefined;
}

const idOfPath = (kind: Kind, path: string): number | undefined => {
  const prefix = `${COLLECTION[kind]}/`;
  if (!path.startsWith(prefix)) return undefined;
  const id = idOf(path.slice(prefix.length));
  return typeof id === "number" ? id : undefined;
};

const defaultOptions = (): Record<string, StoreValue> => ({
  keepalive: false,
  linger: null,
  nodelay: false,
  rcvbuf: 65_536,
  sndbuf: 65_536,
});

/// The port and address a listen or bind request asked for.
function requestPort(request: StoreValue | undefined): { port: number; addr?: string } {
  if (!isMap(request)) return { port: 0 };
  const port = typeof request["port"] === "number" ? request["port"] : 0;
  return typeof request["addr"] === "string" ? { port, addr: request["addr"] } : { port };
}

/// The node a handle the live world does not hold reads as.
function goneNode(kind: Kind, request: StoreValue | undefined, seen: Record<string, StoreValue> | undefined): Record<string, StoreValue> {
  const field = (key: string): StoreValue | undefined => seen?.[key];
  if (kind === "conn") {
    let remote = field("remote");
    if (remote === undefined && isMap(request)) {
      const to = request["to"];
      if (typeof to === "string") remote = to;
      else if (isMap(to) && typeof to["host"] === "string" && typeof to["port"] === "number") {
        remote = to["host"].includes(":") ? `[${to["host"]}]:${to["port"]}` : `${to["host"]}:${to["port"]}`;
      }
    }
    const node: Record<string, StoreValue> = {
      interest: field("interest") ?? "read",
      options: field("options") ?? defaultOptions(),
      readable: 0,
      room: 0,
      state: "reset",
    };
    if (remote !== undefined) node["remote"] = remote;
    const local = field("local");
    if (local !== undefined) node["local"] = local;
    return node;
  }
  const asked = requestPort(request);
  const host = asked.addr ?? "0.0.0.0";
  const local = field("local") ?? (host.includes(":") ? `[${host}]:${asked.port}` : `${host}:${asked.port}`);
  const node: Record<string, StoreValue> = { local, pending: 0, state: "lost" };
  if (kind === "listener") node["published"] = false;
  return node;
}

/// The request to re-bind with: the original, at the port the guest saw
/// when it asked for any.
function rebindRequest(request: StoreValue, seen: Record<string, StoreValue> | undefined): StoreValue | undefined {
  if (!isMap(request)) return undefined;
  const local = seen?.["local"];
  const seenPort = typeof local === "string" ? Number(local.slice(local.lastIndexOf(":") + 1)) : undefined;
  const out = { ...request };
  if (out["port"] === 0 && seenPort !== undefined && Number.isInteger(seenPort)) out["port"] = seenPort;
  return out;
}

/// A gone handle's lens entry, shaped as live ones are; a connection
/// whose interest is `none` is not listed.
function goneEntry(kind: Kind, node: Record<string, StoreValue>): StoreValue | undefined {
  const state = node["state"] ?? "lost";
  if (kind === "conn") {
    if (node["interest"] === "none") return undefined;
    return { readable: 0, room: 0, state };
  }
  if (kind === "listener") return { pending: 0, state };
  return { pending: 0 };
}

const conflict = (message: string): StoreError => new StoreError(status.CONFLICT, message);
const notFound = (path: string): StoreError =>
  new StoreError(status.NOT_FOUND, "", { kind: "not_found", path });

/// An action path beneath a gone handle reads as its descriptor
/// (`action_read`): `path` is a concrete path the action's template
/// matches.
const actionRead = (path: string, rest: readonly string[]): StoreValue | undefined =>
  readMeta([...path.split("/"), ...rest]);

/**
 * Stable handle ids across a seek handoff or a restore, over any network
 * view (the native `Resume`); `export` is a checkpoint's `providers` state.
 */
export class ResumeView implements NetView {
  readonly inner: NetView;
  private readonly tables: Record<Kind, Ids> = { listener: new Ids(), conn: new Ids(), socket: new Ids() };
  /// Notified on every change to the handles the live world does not hold.
  private readonly gate = new Changes();
  private generation = 0;

  constructor(inner: NetView) {
    this.inner = inner;
  }

  private touch(): void {
    this.generation += 1;
    this.gate.notify();
  }

  // ── The prefix ────────────────────────────────────────────────────

  /// A replayed read and the answer the guest was given (`undefined` for
  /// absent or an error).
  observeRead(path: string, found: StoreValue | undefined): void {
    const handle = handleOf(path === "" ? [] : path.split("/"));
    if (handle?.id === undefined || found === undefined) return;
    const { kind, id, rest } = handle;
    const ids = this.tables[kind];
    const [first] = rest;
    if (kind === "listener" && rest.length === 1 && first === "accept") {
      const conn = idOfLink("conn", found);
      if (conn !== undefined) this.tables.conn.prior(conn);
      return;
    }
    const slot = ids.slots.get(id);
    if (slot?.kind !== "prior") return;
    if (rest.length === 0 || first === "ready") {
      if (isMap(found)) slot.node = { ...found };
    } else if (rest.length === 1 && !["accept", "recv", "tx", "shutdown"].includes(first ?? "")) {
      slot.node = { ...(slot.node ?? {}), [first ?? ""]: found };
    }
  }

  /// A replayed write: its payload and, when it succeeded, the path it
  /// was answered.
  observeWrite(path: string, request: StoreValue, written: string | undefined): void {
    if (written === undefined) return;
    const opened: Kind | undefined =
      path === "tcp/listen" ? "listener" : path === "tcp/connect" ? "conn" : path === "udp/bind" ? "socket" : undefined;
    if (opened !== undefined) {
      const id = idOfPath(opened, written);
      if (id !== undefined) this.tables[opened].prior(id, request);
      return;
    }
    const handle = handleOf(path.split("/"));
    if (handle?.id !== undefined && handle.rest.length === 0 && request === null) {
      this.tables[handle.kind].slots.delete(handle.id);
    }
  }

  /// Reconcile the prefix's handles with the live view (once, at the
  /// handoff; a second run finds nothing to do).
  resume(): void {
    for (const kind of ["listener", "socket", "conn"] as const) {
      const ids = this.tables[kind];
      for (const [guest, slot] of [...ids.slots]) {
        if (slot.kind !== "prior") continue;
        const action = kind === "listener" ? "tcp/listen" : kind === "socket" ? "udp/bind" : undefined;
        let rebound: number | undefined;
        if (action !== undefined && slot.request !== undefined) {
          const request = rebindRequest(slot.request, slot.node);
          if (request !== undefined) {
            try {
              rebound = idOfPath(kind, this.inner.write(action, request));
            } catch {
              rebound = undefined;
            }
          }
        }
        if (rebound !== undefined) {
          ids.slots.set(guest, { kind: "live", inner: rebound });
          ids.guestOf.set(rebound, guest);
        } else {
          ids.slots.set(guest, { kind: "gone", node: goneNode(kind, slot.request, slot.node) });
        }
        // A lost handle keeps the request that opened it too: an export
        // holds it, and the next restore tries the re-bind again.
        if (slot.request !== undefined) ids.requests.set(guest, slot.request);
      }
    }
    this.touch();
  }

  // ── Serving ───────────────────────────────────────────────────────

  /// A lens answer of the inner view under the guest's ids, with every
  /// gone handle listed.
  private guestLens(lens: "tcp" | "udp", inner: StoreValue | undefined): Record<string, StoreValue> {
    const kinds: Kind[] = lens === "tcp" ? ["conn", "listener"] : ["socket"];
    const out: Record<string, StoreValue> = {};
    for (const kind of kinds) {
      const section: [string, StoreValue][] = [];
      const ids = this.tables[kind];
      const found = isMap(inner) ? inner[SECTION[kind]] : undefined;
      if (isMap(found)) {
        for (const [id, entry] of Object.entries(found)) {
          const n = idOf(id);
          if (typeof n === "number") section.push([String(ids.guest(n)), entry]);
        }
      }
      for (const [guest, slot] of ids.slots) {
        if (slot.kind !== "gone") continue;
        const entry = goneEntry(kind, slot.node);
        if (entry !== undefined) section.push([String(guest), entry]);
      }
      out[SECTION[kind]] = Object.fromEntries(section);
    }
    return out;
  }

  private goneListed(lens: "tcp" | "udp"): boolean {
    const kinds: Kind[] = lens === "tcp" ? ["conn", "listener"] : ["socket"];
    return kinds.some((kind) =>
      [...this.tables[kind].slots.values()].some((s) => s.kind === "gone" && goneEntry(kind, s.node) !== undefined),
    );
  }

  private listing(kind: Kind): StoreValue {
    const inner = this.inner.now(COLLECTION[kind]);
    const ids = this.tables[kind];
    if (!("parked" in inner) && isMap(inner.value)) {
      for (const id of Object.keys(inner.value)) {
        const n = idOf(id);
        if (typeof n === "number") ids.guest(n);
      }
    }
    const held = [...ids.slots]
      .filter(([, slot]) => slot.kind !== "prior")
      .map(([id]) => id)
      .sort((a, b) => a - b);
    return Object.fromEntries(held.map((id) => [String(id), handleLink(kind, id)]));
  }

  /// Map an inner answer beneath a live handle into the guest's terms.
  private mapAnswer(kind: Kind, rest: readonly string[], answer: StoreValue | undefined): StoreValue | undefined {
    if (kind === "listener" && rest.length === 1 && rest[0] === "accept" && answer !== undefined) {
      const conn = idOfLink("conn", answer);
      return conn === undefined ? undefined : handleLink("conn", this.tables.conn.guest(conn));
    }
    return answer;
  }

  now(path: string): Now {
    const parts = path === "" ? [] : path.split("/");
    const refused = unserved(parts);
    if (refused !== undefined) throw refused;
    const [first, second] = parts;
    if ((first === "tcp" || first === "udp") && second === "ready") {
      const lens = first;
      const below = parts.slice(2);
      if (below.length === 1 && below[0] === "wait") {
        if (this.goneListed(lens)) return { value: this.guestLens(lens, this.lensNow(lens)) };
        const inner = this.inner.now(`${lens}/ready/wait`);
        return "parked" in inner ? PARKED : { value: this.guestLens(lens, inner.value) };
      }
      return { value: getPath(this.guestLens(lens, this.lensNow(lens)), below) };
    }
    const handle = handleOf(parts);
    if (handle === undefined) return this.inner.now(path);
    const { kind, id, rest } = handle;
    if (id === undefined) return { value: this.listing(kind) };
    const slot = this.tables[kind].slots.get(id);
    if (slot?.kind === "live") {
      const inner = this.inner.now([COLLECTION[kind], String(slot.inner), ...rest].join("/"));
      return "parked" in inner ? PARKED : { value: this.mapAnswer(kind, rest, inner.value) };
    }
    if (slot?.kind === "gone") return { value: this.goneRead(kind, slot.node, rest) };
    return { value: undefined };
  }

  private lensNow(lens: "tcp" | "udp"): StoreValue | undefined {
    const inner = this.inner.now(`${lens}/ready`);
    return "parked" in inner ? undefined : inner.value;
  }

  private goneRead(kind: Kind, node: Record<string, StoreValue>, rest: readonly string[]): StoreValue | undefined {
    const what = kind === "conn" ? "the connection was reset" : "the handle was lost";
    const [first] = rest;
    if (first === "ready") return node;
    if ((kind === "conn" && first === "rx") || (kind === "listener" && rest.length === 1 && first === "accept")) {
      throw conflict(what);
    }
    if (kind === "socket" && rest.length === 1 && first === "recv") throw conflict(what);
    if (kind === "conn" && first === "tx") return actionRead("tcp/conns/0/tx", rest.slice(1));
    if (kind === "conn" && first === "shutdown") return actionRead("tcp/conns/0/shutdown", rest.slice(1));
    if (kind === "socket" && first === "send") return actionRead("udp/sockets/0/send", rest.slice(1));
    return getPath(node, rest);
  }

  read(path: string): StoreValue | undefined {
    const now = this.now(path);
    if ("parked" in now) throw new StoreError(status.OVERLOADED, `${path} is not ready (wait on it)`);
    return now.value;
  }

  /// A read tried once (spec 16): its answer now, or `WOULD_WAIT`.
  tryRead(path: string): TriedRead {
    return triedRead(this.now(path));
  }

  wait(path: string, signal?: AbortSignal): Promise<StoreValue | undefined> {
    const refused = unserved(path === "" ? [] : path.split("/"));
    if (refused !== undefined) return Promise.reject(refused);
    const parts = path.split("/");
    const [first, second, third] = parts;
    const lensWait = (first === "tcp" || first === "udp") && second === "ready" && third === "wait" && parts.length === 3;
    if (!lensWait) {
      // A handle's ready: the live inner handle's, mapped; a gone one
      // answers at once (now).
      const handle = handleOf(parts);
      const slot = handle?.id === undefined ? undefined : this.tables[handle.kind].slots.get(handle.id);
      if (handle !== undefined && slot?.kind === "live") {
        const inner = [COLLECTION[handle.kind], String(slot.inner), ...handle.rest].join("/");
        return this.inner.wait(inner, signal).then((answer) => this.mapAnswer(handle.kind, handle.rest, answer));
      }
      try {
        const now = this.now(path);
        if (!("parked" in now)) return Promise.resolve(now.value);
      } catch (error) {
        return Promise.reject(error);
      }
      return this.inner.wait(path, signal);
    }
    const lens = first as "tcp" | "udp";
    // Park on the inner wait and on the gone handles changing; answer the
    // guest's lens once it lists something.
    return new Promise((resolve, reject) => {
      const local = new AbortController();
      const stopAll = (): void => {
        local.abort();
        unsubscribe();
        signal?.removeEventListener("abort", aborted);
      };
      const settle = (): void => {
        try {
          const now = this.now(path);
          if ("parked" in now) return;
          stopAll();
          resolve(now.value);
        } catch (error) {
          stopAll();
          reject(error);
        }
      };
      const aborted = (): void => {
        stopAll();
        reject(new StoreError(status.CANCELLED, "the wait was cancelled"));
      };
      const unsubscribe = this.gate.subscribe(settle);
      if (signal?.aborted === true) {
        aborted();
        return;
      }
      signal?.addEventListener("abort", aborted, { once: true });
      this.inner.wait(`${lens}/ready/wait`, local.signal).then(settle, (error: unknown) => {
        if (local.signal.aborted) return;
        stopAll();
        reject(error);
      });
      settle();
    });
  }

  write(path: string, value: StoreValue): string {
    const refused = unserved(path === "" ? [] : path.split("/"));
    if (refused !== undefined) throw refused;
    const opened: Kind | undefined =
      path === "tcp/listen" ? "listener" : path === "tcp/connect" ? "conn" : path === "udp/bind" ? "socket" : undefined;
    if (opened !== undefined) {
      // Nothing is opened that no id is left for.
      this.tables[opened].canMint();
      const written = this.inner.write(path, value);
      const inner = idOfPath(opened, written);
      if (inner === undefined) return written;
      const ids = this.tables[opened];
      const guest = ids.guest(inner);
      ids.requests.set(guest, value);
      return `${COLLECTION[opened]}/${guest}`;
    }
    const handle = handleOf(path === "" ? [] : path.split("/"));
    if (handle?.id === undefined) return this.inner.write(path, value);
    const { kind, id, rest } = handle;
    const ids = this.tables[kind];
    const slot = ids.slots.get(id);
    if (slot?.kind === "live") {
      const close = rest.length === 0 && value === null;
      this.inner.write([COLLECTION[kind], String(slot.inner), ...rest].join("/"), value);
      if (close) ids.release(id);
      return path;
    }
    if (slot?.kind === "gone") {
      if (rest.length === 0 && value === null) {
        ids.release(id);
        this.touch();
        return path;
      }
      if (rest.length === 0) throw conflict(`${path} is a live handle; write null to close it`);
      if (kind === "conn" && rest.length === 1 && rest[0] === "interest") {
        if (!["read", "write", "both", "none"].includes(value as string)) {
          throw new StoreError(status.INVALID_ARGUMENT, `interest is read, write, both or none`);
        }
        slot.node["interest"] = value;
        this.touch();
        return path;
      }
      throw conflict(kind === "conn" ? "the connection was reset" : "the handle was lost");
    }
    if (rest.length === 0 && value === null) return path;
    throw notFound(path);
  }

  /// Release the inner view and forget every guest id; new ids still
  /// count up past them.
  release(): void {
    this.inner.release();
    for (const ids of Object.values(this.tables)) {
      ids.slots.clear();
      ids.guestOf.clear();
      ids.requests.clear();
    }
    this.touch();
  }

  // ── Checkpoints ───────────────────────────────────────────────────

  /// What a checkpoint holds of this view (spec 16, *What a checkpoint
  /// holds*, `providers`), as natively (`Resume::export`): every handle
  /// the guest holds, by collection and guest id — the request that opened
  /// it and its node as the guest would read it now — and the next id of
  /// each collection. `import` takes it back, and `resume` then reconciles
  /// it as a seek's handoff does.
  export(): Record<string, StoreValue> {
    const out: Record<string, StoreValue> = {};
    const next: Record<string, StoreValue> = {};
    for (const kind of ["listener", "conn", "socket"] as const) {
      const ids = this.tables[kind];
      const section: Record<string, StoreValue> = {};
      for (const guest of [...ids.slots.keys()].sort((a, b) => a - b)) {
        const slot = ids.slots.get(guest) as Slot;
        let request = ids.requests.get(guest);
        let node: StoreValue | undefined;
        if (slot.kind === "live") node = this.inner.read(`${COLLECTION[kind]}/${slot.inner}`);
        else if (slot.kind === "prior") {
          request = slot.request;
          node = slot.node;
        } else node = slot.node;
        const entry: Record<string, StoreValue> = {};
        if (request !== undefined) entry["request"] = request;
        if (node !== undefined) entry["node"] = node;
        section[String(guest)] = entry;
      }
      out[SECTION[kind]] = section;
      next[SECTION[kind]] = ids.next;
    }
    out["next"] = next;
    return out;
  }

  /// Take back what `export` captured, as a seek's replayed prefix would
  /// have shown it (`Resume::import`): every handle held by the guest and
  /// not yet by the live world, until `resume` reconciles. Strict and
  /// atomic — the three collections and `next`, nothing else; canonical
  /// ids; each entry `{request, node?}` (`request` required for listeners
  /// and sockets); each `next` an integer past every id held — or nothing
  /// is imported (`invalid_argument`). A view that holds a handle, or has
  /// minted an id, refuses it (`conflict`).
  import(state: StoreValue): void {
    const bad = (what: string): StoreError =>
      new StoreError(status.INVALID_ARGUMENT, `a network state's ${what}`, { kind: "invalid_argument" });
    if (!isMap(state)) throw bad("shape: it is a map");
    const kinds = ["listener", "conn", "socket"] as const;
    const unknown = Object.keys(state)
      .sort()
      .find((key) => key !== "next" && !kinds.some((kind) => SECTION[kind] === key));
    if (unknown !== undefined) throw bad(`'${unknown}': it holds {listeners, conns, sockets, next}`);
    const nexts = state["next"];
    if (!isMap(nexts)) throw bad("next: a map");
    const parsed: [Kind, [number, StoreValue | undefined, StoreValue | undefined][], number][] = [];
    for (const kind of kinds) {
      const name = SECTION[kind];
      const section = state[name];
      if (!isMap(section)) throw bad(`${name}: a map`);
      const held: [number, StoreValue | undefined, StoreValue | undefined][] = [];
      for (const [key, entry] of Object.entries(section).sort(([a], [b]) => a.localeCompare(b))) {
        const id = idOf(key);
        if (typeof id !== "number") throw bad(`${name} id '${key}'`);
        if (!isMap(entry)) throw bad(`${name}/${id}: a map`);
        const extra = Object.keys(entry).find((field) => field !== "request" && field !== "node");
        if (extra !== undefined) throw bad(`${name}/${id}/${extra}: it holds request and node`);
        const request = entry["request"];
        if (request === undefined && kind !== "conn") {
          throw bad(`${name}/${id}: a listener or socket holds the request that opened it`);
        }
        held.push([id, request, entry["node"]]);
      }
      const n = nexts[name];
      const next =
        typeof n === "number" && Number.isSafeInteger(n) && n >= 0
          ? n
          : typeof n === "bigint" && n >= 0n && n <= BigInt(Number.MAX_SAFE_INTEGER)
            ? Number(n)
            : undefined;
      if (next === undefined || held.some(([id]) => id >= next)) {
        throw bad(`next/${name}: an integer past every ${name} id held`);
      }
      parsed.push([kind, held, next]);
    }
    if (Object.keys(nexts).length !== kinds.length) throw bad("next: it holds listeners, conns and sockets");
    if (kinds.some((kind) => this.tables[kind].next > 0 || this.tables[kind].slots.size > 0)) {
      throw new StoreError(
        status.CONFLICT,
        "the view holds handles already: a network state is imported into a fresh one",
        { kind: "conflict" },
      );
    }
    for (const [kind, held, next] of parsed) {
      const ids = this.tables[kind];
      for (const [id, request, node] of held) {
        ids.prior(id, request);
        const slot = ids.slots.get(id);
        if (slot?.kind === "prior" && isMap(node)) slot.node = { ...node };
      }
      ids.next = Math.max(ids.next, next);
    }
  }
}
