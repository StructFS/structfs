// The page's network: one `Switch` for every block the page runs, each
// block's view of it granted as `$net` is natively (spec 15, *Featherweight's
// grant*), and the page itself as the host — reaching a block's listener
// through a published port, as a host client reaches one through `fw -p`.
//
// A block's view behaves as `fw`'s `Resume(Union(switch endpoint,
// Policy(Edge)))` with no outbound rules (featherweight/src/network.rs
// `NetworkGrant::import`): everything the switch names (the block's own
// loopback, its peers by name, its links, and every name of the roster,
// live or not) is the switch's; any other destination is the policy's,
// which admits none — a connect or datagram to it is `forbidden` ("policy
// refuses a connection to …") and a lookup of it `forbidden` ("policy
// refuses resolving '…'"), the native refusals. The block reads its policy
// as the native union merges it: its links, an empty allowlist, its guest
// ports (`published` or exposed), and `allow_unpublished: true` (an
// unpublished listen opens on the switch). A listener on a published port
// reads `published: true`. Each view is bounded by `fw`'s
// `block_limits()` (net-schema.ts `BLOCK_LIMITS`), overridden per grant.
//
// One `BrowserNetwork` is one switch scope: its blocks reach each other by
// name, and every name it has handed a view (and every name of the roster
// it was given) is reserved on every endpoint, as `fw` reserves every
// block name of an assembly — so a peer not started yet, or stopped,
// refuses a connect (`failed`, reason `refused`) rather than reaching
// anything else, whatever the start order.
//
// The page edge (`BrowserNetwork.connect`) is the publication direction:
// the page connects to a published host address and the block accepts the
// connection on its listener — its `remote` the page client's address
// (`127.0.0.1:{port}`, ports from 49152), its `local` `{block}:{port}`. It
// answers a duplex of WHATWG streams. No real sockets, no fetch; a block
// cannot connect out to the page (there is no outbound edge).
//
// A block's worker reaches its view through `NetServer` (below), on
// whatever thread the network lives — the page's main thread, or a
// dedicated network worker (net-worker.ts): operations arrive as messages
// and are answered through a `ByteRing` the parked worker reads; a
// `ready` read is answered when it would answer; watch firings go into
// the block's mailbox.

import { ByteRing } from "./byte-ring.ts";
import { errorKinds } from "./errors.ts";
import type { InstanceNetwork } from "./instance.ts";
import { claimToRun } from "./net-client.ts";
import { ResumeView } from "./net-resume.ts";
import { BLOCK_LIMITS, LIMITS } from "./net-schema.ts";
import {
  BufferBudget,
  Changes,
  checkEndpointName,
  endpointText,
  getPath,
  idOf,
  keyOf,
  linksPolicy,
  mergePolicy,
  parseEndpoint,
  parseIp,
  Switch,
  triedRead,
  unserved,
  type Duplex,
  type Limits,
  type NetView,
  type Now,
  type SwitchEndpoint,
  type TriedRead,
} from "./net-store.ts";
import { status, StoreError, type StoreValue } from "./structfs-host.ts";
import { kindOf } from "./transcript.ts";
import { decodeValueJson, encodeValueJsonBytes } from "./value-json.ts";

/// A published TCP port (`structfs_net::Publication`): a listen on guest
/// port `guest` is reachable from the page at `host` (`addr:port`).
export interface Publication {
  guest: number;
  host: string;
}

/**
 * What a block is granted: the `structfs_net::PolicyConfig` fields this
 * host enforces, in the same JSON shape. `allow` must be empty (this host
 * has no outbound edge); unknown fields are refused, as natively.
 */
export interface NetworkGrant {
  publish?: Publication[];
  expose?: number[];
  links?: Record<string, string>;
  reserved?: string[];
  allow?: string[];
  /// Listens on unpublished ports pass through to the host (the page)
  /// too: the page reaches them at any address, on the guest's port — as
  /// natively, where the edge binds them on every host address. A declared
  /// `expose` still bounds them (port 0 excepted, which the page cannot
  /// name).
  allow_unpublished?: boolean;
  /// Overrides of the view's bounds (`structfs_net::Limits` fields).
  limits?: Partial<Limits>;
}

const GRANT_FIELDS = ["publish", "expose", "links", "reserved", "allow", "allow_unpublished", "limits"];

const invalid = (message: string): StoreError => new StoreError(status.INVALID_ARGUMENT, message);
const policyRefuses = (what: string): StoreError =>
  new StoreError(status.PERMISSION_DENIED, `policy refuses ${what}`);

/// `structfs_net::Limits` overrides, refused when they name no limit or
/// are not non-negative integers.
function checkLimits(overrides: Partial<Limits> | undefined): Partial<Limits> {
  for (const [key, value] of Object.entries(overrides ?? {})) {
    if (!Object.hasOwn(LIMITS, key)) throw invalid(`the network limits have no field '${key}'`);
    if (!Number.isSafeInteger(value) || (value as number) < 0) {
      throw invalid(`network limit '${key}' must be a non-negative integer`);
    }
  }
  return overrides ?? {};
}

/// An IP address in its canonical spelling (IPv4-mapped IPv6 as IPv4),
/// with whether it is the unspecified (wildcard) address.
function canonicalIp(text: string): { text: string; wildcard: boolean } | undefined {
  const ip = parseIp(text);
  if (ip === undefined) return undefined;
  let v4: number | undefined;
  if ("v4" in ip) v4 = ip.v4;
  else if (ip.v6 >> 32n === 0xffffn) v4 = Number(ip.v6 & 0xffffffffn);
  if (v4 !== undefined) {
    return { text: [24, 16, 8, 0].map((s) => (v4 >>> s) & 255).join("."), wildcard: v4 === 0 };
  }
  const v6 = (ip as { v6: bigint }).v6;
  const groups = Array.from({ length: 8 }, (_, i) => Number((v6 >> BigInt(112 - 16 * i)) & 0xffffn));
  // The longest run of zero groups (two or more) as `::`, as Rust prints.
  let best = [-1, 0];
  for (let i = 0; i < 8; ) {
    if (groups[i] !== 0) {
      i += 1;
      continue;
    }
    let j = i;
    while (j < 8 && groups[j] === 0) j += 1;
    if (j - i > (best[1] ?? 0) && j - i >= 2) best = [i, j - i];
    i = j;
  }
  const hex = groups.map((g) => g.toString(16));
  const [start = -1, length = 0] = best;
  const text6 =
    start < 0 ? hex.join(":") : `${hex.slice(0, start).join(":")}::${hex.slice(start + length).join(":")}`;
  return { text: text6, wildcard: v6 === 0n };
}

/// A host address as a publication or the page names one: an address
/// literal (`localhost` is `127.0.0.1`) and a nonzero port, canonical.
function hostAddress(text: string): { host: string; port: number; wildcard: boolean } {
  const endpoint = parseEndpoint(text);
  if (endpoint.port === 0) throw invalid(`host address '${text}' needs a nonzero port`);
  const ip = canonicalIp(endpoint.host.toLowerCase() === "localhost" ? "127.0.0.1" : endpoint.host);
  if (ip === undefined) throw invalid(`host address '${text}' is not an IP address literal (or localhost)`);
  return { host: ip.text, port: endpoint.port, wildcard: ip.wildcard };
}

/// Whether two host addresses claim the same socket: the same port on the
/// same address, or on a wildcard and any other (`network::overlaps`).
const overlaps = (a: ReturnType<typeof hostAddress>, b: ReturnType<typeof hostAddress>): boolean =>
  a.port === b.port && (a.host === b.host || a.wildcard || b.wildcard);

/// One block's view: its switch endpoint, behind the grant's policy.
export class GrantedView implements NetView {
  readonly endpoint: SwitchEndpoint;
  readonly block: string;
  /// Guest port → the host address it is published at.
  readonly published: Map<number, ReturnType<typeof hostAddress>>;
  private readonly exposed: readonly number[] | undefined;
  readonly allowUnpublished: boolean;

  constructor(
    endpoint: SwitchEndpoint,
    published: Map<number, ReturnType<typeof hostAddress>>,
    exposed: readonly number[] | undefined,
    allowUnpublished: boolean,
  ) {
    this.endpoint = endpoint;
    this.block = endpoint.name;
    this.published = published;
    this.exposed = exposed;
    this.allowUnpublished = allowUnpublished;
  }

  /// Whether a listen on guest `port` is reachable from the page: it is
  /// published, or unpublished listens pass through (and `expose`, when
  /// declared, names it).
  reachable(port: number): boolean {
    if (this.published.has(port)) return true;
    return this.allowUnpublished && port !== 0 && (this.exposed === undefined || this.exposed.includes(port));
  }

  /// The guest's `policy`, merged as the native union merges its sides.
  private policy(): StoreValue {
    const tcp: [string, StoreValue][] = (this.exposed ?? []).map((port) => [String(port), { published: false }]);
    for (const port of this.published.keys()) {
      const at = tcp.findIndex(([p]) => p === String(port));
      const entry: [string, StoreValue] = [String(port), { published: true }];
      if (at >= 0) tcp[at] = entry;
      else tcp.push(entry);
    }
    const guestView = {
      allow: [],
      allow_unpublished: this.allowUnpublished,
      links: {},
      tcp: Object.fromEntries(tcp),
      udp: {},
    };
    const links = this.endpoint.engine.backend.links();
    return mergePolicy(linksPolicy(links), guestView);
  }

  now(path: string): Now {
    const parts = path === "" ? [] : path.split("/");
    const refused = unserved(parts);
    if (refused !== undefined) throw refused;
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

  /// A read tried once (spec 16): its answer now, or `WOULD_WAIT`.
  tryRead(path: string): TriedRead {
    return triedRead(this.now(path));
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

  /// The host addresses this view's page-reachable listeners hold now
  /// (what an edge would have bound for them), by guest port.
  claims(): Map<number, ReturnType<typeof hostAddress>> {
    const out = new Map<number, ReturnType<typeof hostAddress>>();
    for (const [port, address] of this.bound) {
      if (this.endpoint.listening(port)) out.set(port, address);
    }
    return out;
  }

  /// What the page reaches a listen on guest `port` at, when it does:
  /// the publication's host address, or — passed through — the listen's
  /// own address (every address when it names none), as an edge binds it.
  private hostBinding(port: number, addr: StoreValue): ReturnType<typeof hostAddress> | undefined {
    const published = this.published.get(port);
    if (published !== undefined) return published;
    if (!this.reachable(port)) return undefined;
    if (addr === undefined) return { host: "0.0.0.0", port, wildcard: true };
    const text = typeof addr === "string" && addr.toLowerCase() === "localhost" ? "127.0.0.1" : addr;
    const ip = typeof text === "string" ? canonicalIp(text) : undefined;
    if (ip === undefined) throw invalid(`'${String(addr)}' is not a local address literal`);
    // The page is the host: it holds loopback and the unspecified
    // addresses, nothing else.
    if (!ip.wildcard && ip.text !== "127.0.0.1" && ip.text !== "::1") {
      throw invalid(`'${String(addr)}' is not an address of this host`);
    }
    return { host: ip.text, port, wildcard: ip.wildcard };
  }

  /// The listens page-reachable here and the host addresses they hold.
  private readonly bound = new Map<number, ReturnType<typeof hostAddress>>();
  /// Every other view's claims (set by the network).
  others: () => ReturnType<typeof hostAddress>[] = () => [];

  write(path: string, value: StoreValue): string {
    const parts = path === "" ? [] : path.split("/");
    const refused = unserved(parts);
    if (refused !== undefined) throw refused;
    if (parts.length === 2 && parts[0] === "tcp" && parts[1] === "listen") {
      // The switch opens first (its refusals come first); then, for a
      // port the page reaches, the host binding — refused, and the switch
      // listener closed again, when another block holds an overlapping
      // address (as an edge's bind fails `Address already in use`).
      const opened = this.endpoint.write(path, value);
      // The port the switch validated and bound — the one it chose, for a
      // port-0 listen, which (as natively, where the union passes the
      // chosen port on) the page reaches too when it may.
      const local = this.endpoint.read(`${opened}/local`);
      const port = typeof local === "string" ? parseEndpoint(local).port : 0;
      const request = value as Record<string, StoreValue>;
      try {
        const binding = port === 0 ? undefined : this.hostBinding(port, request["addr"]);
        if (binding !== undefined) {
          if (this.others().some((other) => overlaps(other, binding))) {
            throw new StoreError(status.CONFLICT, "Address already in use");
          }
          this.bound.set(port, binding);
        }
      } catch (error) {
        this.endpoint.write(opened, null);
        throw error;
      }
      return opened;
    }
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

/**
 * A page-side connection to a block: the bytes the block sends arrive on
 * `readable`, what is written to `writable` reaches the block.
 *
 * Closing `writable` half-closes (the block reads EOF); cancelling
 * `readable` shuts the receive side only (what the block sends next
 * fails); `close()` ends both gracefully (the block drains, then reads
 * EOF) and ends a pending read cleanly; aborting `writable` resets the
 * connection. Call `close()` (or abort) when done: a connection holds a
 * place in the block's backlog and buffers until it is ended. A
 * connection abandoned without either is reset when it is garbage
 * collected, as a backstop only (collection may come late or never).
 */
export interface PageConnection {
  readonly readable: ReadableStream<Uint8Array>;
  readonly writable: WritableStream<Uint8Array>;
  /// The block's side, `{block}:{port}`; the page's, `127.0.0.1:{port}`.
  readonly local: string;
  readonly remote: string;
  /// End both directions gracefully: writes stop, every write that
  /// resolved is delivered (the block drains it, then reads EOF), then
  /// receive ends. Resolves once the network side has done so: at once
  /// here, where accepted bytes already sit in the block's buffer; across a
  /// network worker (net-worker.ts), only once the block has taken every
  /// queued byte — which a block that stopped reading never does. Give a
  /// `signal` or `deadlineMs` to bound that: when it fires first, the
  /// connection is reset instead, and the promise resolves `"reset"`.
  close(options?: CloseOptions): Promise<"closed" | "reset">;
  /// End both directions at once: the block's side reads `reset`.
  reset(): void;
}

/// Bounds on a graceful `PageConnection.close`.
export interface CloseOptions {
  /// Reset instead, once aborted.
  signal?: AbortSignal;
  /// Reset instead, after this many milliseconds.
  deadlineMs?: number;
}

/// Resets connections the page dropped without closing.
const abandoned =
  typeof FinalizationRegistry === "function"
    ? new FinalizationRegistry<Duplex>((duplex) => duplex.close())
    : undefined;

/// A page connection's readable pulls only when read (`highWaterMark` 0):
/// an unread connection has nothing pending, so the backstop can reach it.
export const PAGE_READ_STRATEGY: QueuingStrategy<Uint8Array> = { highWaterMark: 0 };

/// A duplex's change gate for its page end, observed from a scope that
/// holds nothing else (the duplex keeps its observer for life).
function pageGate(duplex: Duplex): Changes {
  const gate = new Changes();
  duplex.observe(() => gate.notify());
  return gate;
}

/** Options for a `BrowserNetwork`. */
export interface BrowserNetworkOptions {
  /// Overrides of every view's bounds (default: `fw`'s `block_limits()`).
  limits?: Partial<Limits>;
  /// Every block name the page will run (an assembly's roster), reserved
  /// on every endpoint from the start, live or not: a connect to one not
  /// started yet is `refused`, as natively. Names handed views are added.
  roster?: string[];
}

/**
 * The page's network: the switch every block shares, the blocks'
 * granted views, and the page edge.
 */
export class BrowserNetwork {
  readonly switch: Switch;
  private readonly views = new Map<string, { granted: GrantedView; view: ResumeView }>();
  /// Every name reserved on every endpoint: the roster and the blocks.
  private readonly names = new Set<string>();
  private readonly base: Limits;
  private nextPagePort = 49_152;

  constructor(options: BrowserNetworkOptions = {}) {
    this.base = { ...BLOCK_LIMITS, ...checkLimits(options.limits) } as Limits;
    this.switch = new Switch(this.base);
    for (const name of options.roster ?? []) {
      checkEndpointName(name);
      this.names.add(name);
    }
  }

  /// Grant block `block` its view (one per block, while it runs): its
  /// switch endpoint, its links, and the page's publications, wrapped (as
  /// natively) so its handle ids survive a seek. Refused
  /// (`invalid_argument`, `conflict`) as `fw` refuses a bad grant: as
  /// `fw` refuses one run's publications that overlap, a publication
  /// another view's grant holds is refused — unless `claimAtBind`, as for
  /// a management store's instances (`instanceNetwork`), where a host port
  /// is claimed only while a listener is bound on it: another view's
  /// listen there answers `conflict` ("Address already in use"), and a
  /// restored Block's re-bind there fails, its listener reading `lost`.
  /// (`instanceNetwork` grants a later instance no publications, so its
  /// forks never meet this.)
  view(block: string, grant: NetworkGrant = {}, options: { claimAtBind?: boolean } = {}): ResumeView {
    for (const key of Object.keys(grant)) {
      if (!GRANT_FIELDS.includes(key)) throw invalid(`the network grant has no field '${key}'`);
    }
    if ((grant.allow ?? []).length > 0) {
      throw invalid("this host has no outbound edge: a block can reach only the switch");
    }
    checkEndpointName(block);
    const limits = { ...this.base, ...checkLimits(grant.limits) } as Limits;
    const published = new Map<number, ReturnType<typeof hostAddress>>();
    for (const publication of grant.publish ?? []) {
      if (!Number.isInteger(publication.guest) || publication.guest <= 0 || publication.guest > 65535) {
        throw invalid(`guest port ${publication.guest} is not a port in 1..=65535`);
      }
      if (grant.expose !== undefined && !grant.expose.includes(publication.guest)) {
        throw invalid(
          `block '${block}' does not expose guest port ${publication.guest} (its network.expose is [${grant.expose.join(", ")}]), so it cannot be published`,
        );
      }
      if (published.has(publication.guest)) {
        throw invalid(`guest port ${publication.guest} of block '${block}' is published twice`);
      }
      const host = hostAddress(publication.host);
      const others = options.claimAtBind === true ? [] : [...this.views.values()].flatMap((v) => [...v.granted.published.values()]);
      const taken = [...published.values(), ...others];
      const clash = taken.find((other) => overlaps(other, host));
      if (clash !== undefined) {
        throw invalid(
          `${endpointText(clash)} and ${endpointText(host)} are the same host port`,
        );
      }
      published.set(publication.guest, host);
    }
    for (const name of grant.reserved ?? []) checkEndpointName(name);
    const endpoint = this.switch.endpoint(block, "", new BufferBudget(limits.buffer_bytes), limits);
    const granted = new GrantedView(endpoint, published, grant.expose, grant.allow_unpublished ?? false);
    endpoint.publishing((port) => granted.reachable(port));
    granted.others = () =>
      [...this.views.values()].filter((v) => v.granted !== granted).flatMap((v) => [...v.granted.claims().values()]);
    try {
      for (const [name, peer] of Object.entries(grant.links ?? {})) endpoint.link(name, peer);
    } catch (error) {
      // A refused link refuses the grant: leave the switch, so the
      // block's name is free for a corrected grant.
      endpoint.drop();
      throw error;
    }
    // Every block name of the scope (and the roster's) is the switch's,
    // live or not, on every endpoint — this block's on every other's. A
    // grant's own `reserved` names (checked above, before the endpoint
    // exists) are this block's alone (as a `PolicyConfig`'s are its
    // policy's).
    this.names.add(block);
    endpoint.reserve([...this.names, ...(grant.reserved ?? [])]);
    for (const other of this.views.values()) other.granted.endpoint.reserve([block]);
    const view = new ResumeView(granted);
    this.views.set(block, { granted, view });
    return view;
  }

  /// A block stopped: its view is released and it leaves the switch. Its
  /// name stays reserved, so peers' connects to it are `refused`.
  drop(block: string): void {
    this.views.get(block)?.granted.endpoint.drop();
    this.views.delete(block);
  }

  /// The view (and its guest port) a host address reaches, if any: the
  /// listener bound there now — at its publication's host address, or,
  /// passed through, at the address it bound (every host address when it
  /// named none), on its port. Only one view's listener holds a host
  /// address at a time.
  private route(to: ReturnType<typeof hostAddress>): { granted: GrantedView; guest: number } | undefined {
    const reaches = (bound: ReturnType<typeof hostAddress>): boolean =>
      bound.port === to.port && (bound.host === to.host || bound.wildcard);
    for (const { granted } of this.views.values()) {
      for (const [guest, bound] of granted.claims()) {
        if (reaches(bound)) return { granted, guest };
      }
    }
    return undefined;
  }

  /// Connect to a published host address (`8080` is `127.0.0.1:8080`):
  /// the block listening on the guest port published there accepts it.
  /// Refused (as a host refuses a port nothing listens on) when nothing is
  /// published there, nothing listens, or the listener's backlog is full.
  connect(to: number | string): PageConnection {
    const host = hostAddress(typeof to === "number" ? `127.0.0.1:${to}` : to);
    const routed = this.route(host);
    if (routed !== undefined) {
      const remote = `127.0.0.1:${this.nextPagePort}`;
      const duplex = routed.granted.endpoint.offer(routed.guest, remote);
      if (duplex !== undefined) {
        this.nextPagePort = this.nextPagePort === 65_535 ? 49_152 : this.nextPagePort + 1;
        return pageConnection(duplex, `${routed.granted.block}:${routed.guest}`, remote);
      }
    }
    throw new StoreError(status.CONFLICT, `connection refused: ${endpointText(host)}`);
  }

  /// Resolves once a connect to `to` would reach a listener — waiting for
  /// the block (and its grant) to exist, too; rejects (`cancelled`) when
  /// `signal` aborts.
  whenListening(to: number | string, signal?: AbortSignal): Promise<void> {
    const host = hostAddress(typeof to === "number" ? `127.0.0.1:${to}` : to);
    return new Promise((resolve, reject) => {
      const check = (): boolean => {
        const routed = this.route(host);
        if (routed === undefined || !routed.granted.endpoint.listening(routed.guest)) return false;
        resolve();
        return true;
      };
      if (check()) return;
      const aborted = (): void => {
        stop();
        reject(new StoreError(status.CANCELLED, "the wait was cancelled"));
      };
      const unsubscribe = this.switch.changes.subscribe(() => {
        if (check()) stop();
      });
      const stop = (): void => {
        unsubscribe();
        signal?.removeEventListener("abort", aborted);
      };
      if (signal?.aborted === true) aborted();
      else signal?.addEventListener("abort", aborted, { once: true });
    });
  }
}

/**
 * The switch endpoint name an instance's Block gets: its transcript key
 * spelled one-to-one as a name the switch takes — lowercase letters and
 * digits as they are, every other byte of its UTF-8 as `_` and two hex
 * digits (`held/c` is `held_2fc`, `held/c#2` is `held_2fc_232`), so two
 * keys never share an endpoint (the switch compares names case-blind).
 */
export function endpointName(key: string): string {
  let name = "";
  for (const byte of new TextEncoder().encode(key)) {
    const c = String.fromCharCode(byte);
    name += /[a-z0-9]/.test(c) ? c : `_${byte.toString(16).padStart(2, "0")}`;
  }
  return name === "" ? "_" : name;
}

/// The transcript key an endpoint name spells (`endpointName`'s
/// inverse), or `undefined` for a name it does not produce.
function keyOfEndpoint(name: string): string | undefined {
  const bytes: number[] = [];
  for (let i = 0; i < name.length; i += 1) {
    const c = name[i] as string;
    if (/[a-z0-9]/.test(c)) bytes.push(c.charCodeAt(0));
    else if (c === "_" && /^[0-9a-f]{2}$/.test(name.slice(i + 1, i + 3))) {
      const byte = parseInt(name.slice(i + 1, i + 3), 16);
      // A byte `endpointName` writes as itself is never escaped.
      if (/[a-z0-9]/.test(String.fromCharCode(byte))) return undefined;
      bytes.push(byte);
      i += 2;
    } else return undefined;
  }
  try {
    return new TextDecoder("utf-8", { fatal: true }).decode(new Uint8Array(bytes));
  } catch {
    return undefined;
  }
}

/**
 * A management store's network (`ManagementOptions.network`) over the
 * page's `network`: each instance's Block is granted a view of its own
 * (`grant(key)`, nothing published by default), named for its transcript
 * key (`endpointName`), and dropped from the switch when it stops. A
 * later instance's links to Blocks of its own assembly reach its own
 * instance's (`#n`) Blocks, as natively each instance is a scope of its
 * own. An instance here holds one Block, so "its own instance's" peer is
 * the peer key's instance with the same count: a page that forks a group
 * restores its Blocks together, so their counts line up (or names, from
 * `grant`'s `count`, a peer with a count of its own, which is kept). The
 * page reaches a Block's published port with `network.connect(port)` (and
 * `whenListening`). Published host ports are the first instance's (spec
 * 16, *Restoring*): a later instance — a fork restored beside it, or
 * another spawn, its key carrying `#n` — is granted what `grant` gives its
 * key without the count (`grant(key, {count})`, the first instance's count
 * 1), less every publication and pass-through: its
 * listeners listen on its own endpoint (`published: false`) whether or
 * not the first instance holds the port, and never contend for host
 * ports nor read `lost` for them. A host port is claimed while a first
 * instance's listener is bound on it; another first instance's listen
 * there answers `conflict`. A fork the page must reach is restored in a
 * `ManagementStore` of its own, where it is the first instance.
 */
export function instanceNetwork(
  network: BrowserNetwork,
  grant: (key: string, instance: { count: number }) => NetworkGrant = () => ({}),
  importName = "net",
): InstanceNetwork {
  return {
    import: importName,
    view: (key) => {
      const count = /#\d+$/.exec(key);
      if (count === null) return network.view(endpointName(key), grant(key, { count: 1 }), { claimAtBind: true });
      const base = key.slice(0, count.index);
      const granted = { ...grant(base, { count: Number(count[0].slice(1)) }) };
      delete granted.publish;
      delete granted.allow_unpublished;
      // Its links reach its own instance's Blocks: a peer that is another
      // Block of the same assembly (`endpointName` of a key there with no
      // count, in any case: the switch compares names case-blind) is that
      // Block's instance with the same count (`#n`), never the first
      // instance's. A peer the grant names with a count of its own
      // (`endpointName("held/db#3")`) is kept as named.
      const slash = base.lastIndexOf("/");
      const assembly = slash < 0 ? undefined : base.slice(0, slash + 1);
      if (granted.links !== undefined && assembly !== undefined) {
        granted.links = Object.fromEntries(
          Object.entries(granted.links).map(([name, peer]) => {
            const peerKey = keyOfEndpoint(peer.toLowerCase());
            const ours = peerKey !== undefined && peerKey.startsWith(assembly) && !peerKey.includes("#");
            return [name, ours ? endpointName(`${peerKey}${count[0]}`) : peer];
          }),
        );
      }
      return network.view(endpointName(key), granted, { claimAtBind: true });
    },
    drop: (key) => network.drop(endpointName(key)),
  };
}

function pageConnection(duplex: Duplex, local: string, remote: string): PageConnection {
  // The page's end has its own gate: only its stream's changes wake it.
  // The duplex keeps the gate's observer for life, so it is made in a
  // scope of its own: an idle connection's token stays unreachable.
  const gate = pageGate(duplex);
  // The backstop's token: every stream callback and `close` hold it, so
  // it is collectable only once the connection object and both streams
  // are, and nothing is pending on them. A pending read or write holds
  // its waiter on the gate strongly — pending I/O keeps a connection
  // alive, as a fetch or a socket does — so only an idle, abandoned
  // connection is reset.
  const token = { ended: false };
  const changed = (): Promise<void> =>
    new Promise((resolve) => {
      const stop = gate.subscribe(() => {
        stop();
        resolve();
      });
    });
  let ended = false;
  const end = (): void => {
    ended = true;
    token.ended = true;
    abandoned?.unregister(token);
  };
  const readable = new ReadableStream<Uint8Array>({
    async pull(controller) {
      for (;;) {
        let bytes: Uint8Array | undefined;
        try {
          bytes = duplex.tryRead(64 * 1024);
        } catch {
          // The page's own close ends its reads; anything else tore the
          // receive side down from the block's end.
          if (ended || token.ended) controller.close();
          else controller.error(new Error("connection reset"));
          return;
        }
        if (bytes === undefined) {
          await changed();
          continue;
        }
        if (bytes.length === 0) controller.close();
        else controller.enqueue(bytes);
        return;
      }
    },
    cancel() {
      // Stop receiving; transmit stays open.
      if (!token.ended) duplex.shutdownRead();
    },
  }, PAGE_READ_STRATEGY);
  const writable = new WritableStream<Uint8Array>({
    async write(chunk) {
      if (token.ended) throw new Error("the connection was closed");
      let at = 0;
      while (at < chunk.length) {
        const ready = duplex.readiness();
        // Only the transmit side matters (a cancelled readable leaves it open).
        if (ready.writeClosed) throw new Error("the block closed the connection");
        if (ready.writable === 0) {
          await changed();
          continue;
        }
        const n = Math.min(ready.writable, chunk.length - at);
        duplex.tryWrite(chunk.subarray(at, at + n));
        at += n;
      }
    },
    close() {
      if (!token.ended) duplex.shutdownWrite();
    },
    abort() {
      end();
      duplex.close();
    },
  });
  const connection: PageConnection = {
    readable,
    writable,
    local,
    remote,
    close: () => {
      end();
      duplex.finish();
      return Promise.resolve("closed");
    },
    reset: () => {
      end();
      duplex.close();
    },
  };
  abandoned?.register(token, duplex, token);
  return connection;
}

// ── Serving a block's worker ──────────────────────────────────────────

/// What a block's worker asks of its view.
export type NetRequest =
  | { type: "net"; seq: number; op: "read"; path: string; once?: true }
  | { type: "net"; seq: number; op: "write"; path: string; data: string }
  | { type: "net"; seq: number; op: "resume" }
  | { type: "replayed"; op: "read"; path: string; found?: string }
  | { type: "replayed"; op: "write"; path: string; data: string; written?: string }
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

/// An answer as the channel frames it (tagged Value JSON, length-prefixed),
/// tagged with its operation's sequence number.
function frame(answer: Record<string, StoreValue>, seq: number): Uint8Array {
  const body = encodeValueJsonBytes({ ...answer, seq });
  const out = new Uint8Array(4 + body.length);
  new DataView(out.buffer).setUint32(0, body.length, true);
  out.set(body, 4);
  return out;
}

const errorAnswer = (error: unknown): Record<string, StoreValue> => {
  const message = error instanceof Error ? error.message : String(error);
  const code = error instanceof StoreError ? error.code : status.OTHER;
  const detail = error instanceof StoreError ? { ...error.detail } : {};
  return { error: { code, detail, message } };
};


/// Serves one block's worker from its view: each operation answered into
/// `ring` (in order: the worker asks one at a time), watches fired into
/// the block's mailbox by `deliver`. Nothing it does can leave the worker
/// waiting forever: any failure is framed as an error answer, and `close`
/// closes the ring (the worker reads the channel's end as unavailable).
export class NetServer {
  private readonly view: NetView;
  private readonly ring: ByteRing;
  private readonly deliver: (event: unknown) => void;
  private readonly watches = new Map<number, AbortController>();
  private queue: Promise<void> = Promise.resolve();
  private closed = false;
  /// The channel's claim word (net-client.ts `createClaim`).
  private readonly claim: SharedArrayBuffer | undefined;

  constructor(view: NetView, ring: ByteRing, deliver: (event: unknown) => void, claim?: SharedArrayBuffer) {
    this.view = view;
    this.ring = ring;
    this.deliver = deliver;
    this.claim = claim;
  }

  handle(request: NetRequest): void {
    if (this.closed) return;
    switch (request.type) {
      case "net":
        this.queue = this.queue.then(() => this.answer(request)).catch(() => this.fail(request.seq));
        return;
      case "replayed":
        this.replayed(request);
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

  /// A seek's replayed operation, shown to a resumable view.
  private replayed(request: Extract<NetRequest, { type: "replayed" }>): void {
    if (!(this.view instanceof ResumeView)) return;
    try {
      if (request.op === "read") {
        this.view.observeRead(request.path, request.found === undefined ? undefined : decodeValueJson(request.found));
      } else {
        this.view.observeWrite(request.path, decodeValueJson(request.data), request.written);
      }
    } catch {
      // A malformed observation shows nothing.
    }
  }

  /// Send `bytes` (waiting for room); an answer too large for the ring is
  /// refused as a resource limit instead.
  private async send(bytes: Uint8Array, seq: number): Promise<void> {
    let out = bytes;
    if (out.length > this.ring.capacity) {
      out = frame(errorAnswer(new StoreError(status.RESOURCE_LIMIT, "answer exceeds the network channel")), seq);
    }
    await this.ring.waitRoom(out.length);
    if (!this.ring.closed()) this.ring.writeAll(out);
  }

  private async answer(request: Extract<NetRequest, { type: "net" }>): Promise<void> {
    let answer: Record<string, StoreValue>;
    const { seq } = request;
    // Claimed before anything runs: an operation its client gave up on
    // (abandoned), or one superseded, is never executed.
    if (this.claim !== undefined && !claimToRun(this.claim, seq)) return;
    try {
      if (request.op === "resume") {
        if (this.view instanceof ResumeView) this.view.resume();
        answer = { absent: true };
      } else if (request.op === "read") {
        const now = this.view.now(request.path);
        let value: StoreValue | undefined;
        if ("parked" in now && request.once === true) {
          // Tried once (a turn's read, spec 16): it would wait. Said so,
          // apart from an absent answer, and nothing waits.
          answer = { parked: true };
        } else {
          value = "parked" in now ? await this.view.wait(request.path) : now.value;
          answer = value === undefined ? { absent: true } : { ok: value };
        }
      } else {
        answer = { ok: this.view.write(request.path, decodeValueJson(request.data)) };
      }
    } catch (error) {
      answer = errorAnswer(error);
    }
    let bytes: Uint8Array;
    try {
      bytes = frame(answer, seq);
    } catch (error) {
      bytes = frame(errorAnswer(error), seq);
    }
    await this.send(bytes, seq);
  }

  /// Something failed outside any answer: the worker must not wait on.
  /// By then the operation was claimed, so it may have run: its outcome is
  /// unknown, which is `cancelled` (as natively, when a scope cancels
  /// in-flight work), never the retryable `overloaded` that promises
  /// nothing happened.
  private fail(seq: number): void {
    try {
      this.ring.writeAll(frame(errorAnswer(new StoreError(status.CANCELLED, "operation cancelled")), seq));
    } catch {
      this.ring.close();
    }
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

  /// The block stopped: its watches end unfired, and the channel closes.
  close(): void {
    this.closed = true;
    for (const abort of this.watches.values()) abort.abort();
    this.watches.clear();
    this.ring.close();
  }
}
