// The structfs.network profile (isotope/spec/15-network.md), in
// TypeScript: a port of the reference providers of the `structfs-net`
// crate — its engine (packages/net/src/engine.rs), handle cells
// (cells.rs) and in-process fabric (fabric.rs: `MemoryNetwork`, `Switch`
// and `SwitchEndpoint`) — answering the same paths with the same values,
// the same error kinds and messages, and the same meta descriptors.
//
// What is the crate's here is pinned to it, not copied by hand:
// `net-schema.ts` (templates, descriptors, docs, default limits) is
// generated from the crate, and `test/fixtures/net-parity.jsonl` is a
// script run against the crate's `Switch` that this port must answer byte
// for byte (`test/net-store.test.ts`; the native half regenerates and
// checks it: featherweight/tests/browser_network.rs).
//
// Everything runs on one thread: a provider operation answers at once
// (nothing parks but `ready` paths, as the profile requires), and a
// `ready` path is waited on with `wait`, which re-checks on every change
// to the network — the Gate of the Rust crate, single-threaded, so a
// check and its registration can never be split by a change.

import { keyOf as namecodeKeyOf } from "./namecode.ts";
import {
  DESCRIPTOR_FIELDS,
  DOCS,
  FIXED_NODES,
  LIMITS,
  OPTIONS,
  TEMPLATES,
  type NetTemplate,
} from "./net-schema.ts";
import {
  compareUtf8,
  JsonFloat,
  RawJson,
  status,
  StoreError,
  type StoreValue,
} from "./structfs-host.ts";

// ── Errors, as the crate raises them ──────────────────────────────────

const invalid = (message: string): StoreError =>
  new StoreError(status.INVALID_ARGUMENT, message);
const conflict = (message: string): StoreError =>
  new StoreError(status.CONFLICT, message);
const denied = (message: string): StoreError =>
  new StoreError(status.PERMISSION_DENIED, message);
const limit = (message: string): StoreError =>
  new StoreError(status.RESOURCE_LIMIT, message);
const overloaded = (message: string): StoreError =>
  new StoreError(status.OVERLOADED, message);
export const cancelled = (message: string): StoreError =>
  new StoreError(status.CANCELLED, message);
/// `Error::not_found(path)`: no message, the path (as the transcript and
/// the native renderer hold it).
const notFound = (path: string): StoreError =>
  new StoreError(status.NOT_FOUND, "", { kind: "not_found", path });
const readOnly = (path: string): StoreError => denied(`${path} is not writable`);

// ── Values ────────────────────────────────────────────────────────────

type Map_ = Record<string, StoreValue>;

const isMap = (value: StoreValue): value is Map_ =>
  value !== null &&
  typeof value === "object" &&
  !Array.isArray(value) &&
  !(value instanceof Uint8Array) &&
  !(value instanceof RawJson) &&
  !(value instanceof JsonFloat);

/// A map built from entries (own properties, so any key is a key).
const map = (entries: [string, StoreValue][]): Map_ => Object.fromEntries(entries);

/// The canonical decimal id `text` spells (`PathComponent::id_of`): `5`,
/// never `05` or `+5`. A u64 past 2^53 is still an id (it names nothing
/// here): it is returned as a bigint.
export function idOf(text: string): number | bigint | undefined {
  if (!/^(0|[1-9]\d*)$/.test(text)) return undefined;
  const n = BigInt(text);
  if (n > 2n ** 64n - 1n) return undefined;
  return n <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(n) : n;
}

/// The key a component addresses (`PathComponent::key_of`, namecode.ts):
/// itself when plain, its Namecode decoding when that is its one address.
export const keyOf = namecodeKeyOf;

/// `Value::get` along `rest`: map keys by `keyOf`, array indexes by their
/// canonical decimal; `undefined` when absent.
export function getPath(value: StoreValue, rest: readonly string[]): StoreValue | undefined {
  let at: StoreValue = value;
  for (const part of rest) {
    if (Array.isArray(at)) {
      const index = idOf(part);
      if (typeof index !== "number" || index >= at.length) return undefined;
      at = at[index] as StoreValue;
    } else if (isMap(at)) {
      const key = keyOf(part);
      if (key === undefined || !Object.hasOwn(at, key)) return undefined;
      at = at[key];
    } else {
      return undefined;
    }
  }
  return at;
}

const split = (path: string): string[] => (path === "" ? [] : path.split("/"));

/// The Rust `{:?}` rendering of a Value, for the messages that embed one
/// (`bad value for option 'nodelay': Integer(1)`).
export function debugValue(value: StoreValue): string {
  const text = (s: string): string =>
    `"${s.replace(/\\/g, "\\\\").replace(/"/g, '\\"').replace(/\n/g, "\\n").replace(/\r/g, "\\r").replace(/\t/g, "\\t")}"`;
  if (value === null || value === undefined) return "Null";
  if (typeof value === "boolean") return `Bool(${value})`;
  if (typeof value === "string") return `String(${text(value)})`;
  if (typeof value === "number") {
    return Number.isSafeInteger(value) ? `Integer(${value})` : `Float(${value})`;
  }
  if (value instanceof JsonFloat) {
    return `Float(${Number.isInteger(value.value) ? value.value.toFixed(1) : value.value})`;
  }
  if (value instanceof RawJson) {
    const n = BigInt(value.text);
    return n > 2n ** 63n - 1n ? `Unsigned(${n})` : `Integer(${n})`;
  }
  if (value instanceof Uint8Array) return `Bytes([${Array.from(value).join(", ")}])`;
  if (Array.isArray(value)) return `Array([${value.map(debugValue).join(", ")}])`;
  if (isMap(value)) {
    const entries = Object.entries(value)
      .sort(([a], [b]) => compareUtf8(a, b))
      .map(([k, v]) => `${text(k)}: ${debugValue(v)}`);
    return `Map({${entries.join(", ")}})`;
  }
  return String(value);
}

/// A non-negative integer field (`unsigned_of`): `undefined` when absent.
function unsignedOf(value: StoreValue | undefined, what: string): bigint | undefined {
  if (value === undefined) return undefined;
  if (typeof value === "number" && Number.isSafeInteger(value) && value >= 0) {
    return BigInt(value);
  }
  if (value instanceof RawJson && /^(0|[1-9]\d*)$/.test(value.text)) return BigInt(value.text);
  throw invalid(`${what} must be a non-negative integer`);
}

function portOf(value: StoreValue | undefined, what: string): number | undefined {
  const port = unsignedOf(value, what);
  if (port === undefined) return undefined;
  if (port > 65535n) throw invalid(`${what} ${port} is out of range`);
  return Number(port);
}

/// The map fields of a request, refusing any field not in `allowed`.
function fields(value: StoreValue, allowed: readonly string[], what: string): Map_ {
  if (!isMap(value)) throw invalid(`${what} expects a map`);
  // BTreeMap order: the first unknown key in byte order is the one named.
  const unknown = Object.keys(value)
    .sort(compareUtf8)
    .find((key) => !allowed.includes(key));
  if (unknown !== undefined) {
    throw invalid(`${what} has no field '${unknown}' (fields: ${allowed.join(", ")})`);
  }
  return value;
}

/// A host is non-empty and holds no whitespace, `/`, brackets or `@`.
function checkHost(host: string): void {
  if (host === "" || /[\s/[\]@]/u.test(host)) throw invalid(`malformed host '${host}'`);
}

const hostField = (value: StoreValue | undefined, what: string): string | undefined => {
  if (value === undefined) return undefined;
  if (typeof value !== "string") throw invalid(`${what} must be a string`);
  checkHost(value);
  return value;
};

/// Bytes from a payload: Bytes, or a string's UTF-8.
function bytesOf(value: StoreValue, what: string): Uint8Array {
  if (value instanceof Uint8Array) return value;
  if (typeof value === "string") return new TextEncoder().encode(value);
  throw invalid(`${what} expects Bytes (or a string)`);
}

// ── Addresses ─────────────────────────────────────────────────────────

/// A `host:port` pair (`Endpoint`).
export interface Endpoint {
  host: string;
  port: number;
}

export const endpointText = (e: Endpoint): string =>
  e.host.includes(":") ? `[${e.host}]:${e.port}` : `${e.host}:${e.port}`;

/// Parse `host:port` or `[v6]:port` (`Endpoint::parse`).
export function parseEndpoint(text: string): Endpoint {
  const bad = (): StoreError => invalid(`malformed address '${text}'`);
  let host: string;
  let port: string;
  if (text.startsWith("[")) {
    const at = text.indexOf("]:", 1);
    if (at < 0) throw bad();
    host = text.slice(1, at);
    port = text.slice(at + 2);
    if (!host.includes(":")) throw bad();
  } else {
    const at = text.lastIndexOf(":");
    if (at < 0) throw bad();
    host = text.slice(0, at);
    port = text.slice(at + 1);
    if (host.includes(":")) throw bad();
  }
  try {
    checkHost(host);
  } catch {
    throw bad();
  }
  const n = idOf(port);
  if (typeof n !== "number" || n > 65535) throw bad();
  return { host, port: n };
}

function endpointFrom(value: StoreValue): Endpoint {
  if (typeof value === "string") return parseEndpoint(value);
  if (isMap(value)) {
    const given = fields(value, ["host", "port"], "address");
    const host = given["host"];
    if (typeof host !== "string") throw invalid("address host must be a string");
    checkHost(host);
    const port = portOf(given["port"], "address port");
    if (port === undefined) throw invalid("address port is required");
    return { host, port };
  }
  throw invalid('an address is "host:port" or {host, port}');
}

/// Parse an address literal as a resolver does (`parse_ip`): standard IPv4
/// and IPv6, brackets and a trailing dot allowed, and the legacy IPv4
/// forms (`127.1`, `2130706433`, hex and octal parts). Answers the
/// canonical text and the family, or `undefined` for a name.
export function parseIp(text: string): { v4: number } | { v6: bigint } | undefined {
  let host = text.startsWith("[") && text.endsWith("]") ? text.slice(1, -1) : text;
  host = host.replace(/\.+$/, "");
  const v6 = parseV6(host);
  if (v6 !== undefined) return { v6 };
  const parts = host.split(".");
  if (parts.length === 0 || parts.length > 4) return undefined;
  const values: bigint[] = [];
  for (const part of parts) {
    let value: bigint | undefined;
    if (/^0[xX]/.test(part)) {
      value = /^0[xX][0-9a-fA-F]+$/.test(part) ? BigInt(`0x${part.slice(2)}`) : undefined;
    } else if (part.length > 1 && part.startsWith("0")) {
      value = /^[0-7]+$/.test(part.slice(1)) ? BigInt(`0o${part.slice(1)}`) : undefined;
    } else {
      value = /^\d+$/.test(part) ? BigInt(part) : undefined;
    }
    if (value === undefined || value > 2n ** 64n - 1n) return undefined;
    values.push(value);
  }
  const last = values.pop() as bigint;
  if (values.some((v) => v > 255n) || last >= 1n << BigInt(8 * (4 - values.length))) {
    return undefined;
  }
  let address = last;
  values.forEach((v, i) => {
    address |= v << BigInt(8 * (3 - i));
  });
  return { v4: Number(address) };
}

function parseV6(text: string): bigint | undefined {
  if (!text.includes(":") || !/^[0-9a-fA-F:.]+$/.test(text)) return undefined;
  let groups: string[];
  let tail: number[] = [];
  let body = text;
  const lastColon = body.lastIndexOf(":");
  const maybeV4 = body.slice(lastColon + 1);
  if (maybeV4.includes(".")) {
    const m = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(maybeV4);
    if (m === null) return undefined;
    const octets = m.slice(1).map(Number);
    if (octets.some((o) => o > 255) || m.slice(1).some((o) => o.length > 1 && o.startsWith("0"))) {
      return undefined;
    }
    tail = [((octets[0] ?? 0) << 8) | (octets[1] ?? 0), ((octets[2] ?? 0) << 8) | (octets[3] ?? 0)];
    body = body.slice(0, lastColon + 1);
    if (body.endsWith("::")) body = body;
    else body = body.slice(0, -1);
  }
  const halves = body.split("::");
  if (halves.length > 2) return undefined;
  const parse = (part: string): number[] | undefined => {
    if (part === "") return [];
    const out: number[] = [];
    for (const group of part.split(":")) {
      if (!/^[0-9a-fA-F]{1,4}$/.test(group)) return undefined;
      out.push(parseInt(group, 16));
    }
    return out;
  };
  const head = parse(halves[0] ?? "");
  const rest = halves.length === 2 ? parse(halves[1] ?? "") : [];
  if (head === undefined || rest === undefined) return undefined;
  if (halves.length === 1) {
    groups = [...head, ...tail].map(String);
    if (groups.length !== 8) return undefined;
  } else {
    const fill = 8 - head.length - rest.length - tail.length;
    if (fill < 1) return undefined;
    groups = [...head, ...Array<number>(fill).fill(0), ...rest, ...tail].map(String);
  }
  return groups.reduce((acc, g) => (acc << 16n) | BigInt(g), 0n);
}

/// Whether `host` names the local machine itself (`is_local_host`):
/// `localhost` and `*.localhost`, loopback and unspecified addresses in
/// every spelling a resolver accepts (IPv4-mapped and -compatible too).
export function isLocalHost(text: string): boolean {
  let host = text.startsWith("[") && text.endsWith("]") ? text.slice(1, -1) : text;
  host = host.replace(/\.+$/, "");
  const lower = host.toLowerCase();
  if (lower === "localhost" || lower.endsWith(".localhost")) return true;
  const ip = parseIp(host);
  if (ip === undefined) return false;
  if ("v4" in ip) return ip.v4 >>> 24 === 127 || ip.v4 === 0;
  const v6 = ip.v6;
  if (v6 === 0n || v6 === 1n) return true;
  // IPv4-mapped (::ffff:a.b.c.d) and -compatible (::a.b.c.d): their v4.
  const high = v6 >> 32n;
  if (high === 0xffffn || high === 0n) {
    const v4 = Number(v6 & 0xffffffffn);
    return v4 >>> 24 === 127 || v4 === 0;
  }
  // NAT64 (64:ff9b::/96, 64:ff9b:1::/48) embeds the last 32 bits; 6to4
  // (2002::/16) the next 32 after the prefix.
  const top32 = Number(v6 >> 96n);
  if (top32 === 0x0064ff9b) {
    const nat = Number(v6 & 0xffffffffn);
    if ((v6 >> 32n) & 0xffffffffffffffffn ? ((v6 >> 80n) & 0xffffn) === 1n : true) {
      return nat >>> 24 === 127 || nat === 0;
    }
  }
  if (Number(v6 >> 112n) === 0x2002) {
    const embedded = Number((v6 >> 80n) & 0xffffffffn);
    return embedded >>> 24 === 127 || embedded === 0;
  }
  return false;
}

const WILDCARD = ["0.0.0.0", "::"];

// ── Requests ──────────────────────────────────────────────────────────

export interface ListenRequest {
  port: number;
  addr?: string;
  backlog?: number;
}

function listenRequest(value: StoreValue): ListenRequest {
  const given = fields(value, ["port", "addr", "backlog"], "listen");
  const port = portOf(given["port"], "listen port");
  if (port === undefined) throw invalid("listen needs a port");
  const request: ListenRequest = { port };
  const addr = hostField(given["addr"], "listen addr");
  if (addr !== undefined) request.addr = addr;
  const backlog = unsignedOf(given["backlog"], "listen backlog");
  if (backlog === 0n) throw invalid("listen backlog must be positive");
  if (backlog !== undefined) {
    request.backlog = backlog > BigInt(Number.MAX_SAFE_INTEGER) ? Number.MAX_SAFE_INTEGER : Number(backlog);
  }
  return request;
}

export interface BindRequest {
  port: number;
  addr?: string;
}

function bindRequest(value: StoreValue): BindRequest {
  const given = fields(value, ["port", "addr"], "bind");
  const port = portOf(given["port"], "bind port");
  if (port === undefined) throw invalid("bind needs a port");
  const request: BindRequest = { port };
  const addr = hostField(given["addr"], "bind addr");
  if (addr !== undefined) request.addr = addr;
  return request;
}

export interface ConnectRequest {
  to: Endpoint;
  options: Map_;
}

function connectRequest(value: StoreValue): ConnectRequest {
  const given = fields(value, ["to", "options"], "connect");
  const to = given["to"];
  if (to === undefined) throw invalid("connect needs a 'to' address");
  const endpoint = endpointFrom(to);
  if (endpoint.port === 0) throw invalid("cannot connect to port 0");
  const options = defaultOptions();
  const asked = given["options"];
  if (asked !== undefined) {
    if (!isMap(asked)) throw invalid("connect options must be a map");
    for (const key of Object.keys(asked).sort(compareUtf8)) {
      options[key] = checkOption(key, asked[key]);
    }
  }
  return { to: endpoint, options };
}

/// The largest datagram `send` accepts.
export const MAX_DATAGRAM = 65_507;

interface SendRequest {
  to: Endpoint;
  bytes: Uint8Array;
}

function sendRequest(value: StoreValue): SendRequest {
  const given = fields(value, ["to", "bytes"], "send");
  const to = given["to"];
  if (to === undefined) throw invalid("send needs a 'to' address");
  const endpoint = endpointFrom(to);
  if (endpoint.port === 0) throw invalid("cannot send to port 0");
  const bytes = given["bytes"];
  if (bytes === undefined) throw invalid("send needs bytes");
  const data = bytesOf(bytes, "send bytes");
  if (data.length > MAX_DATAGRAM) {
    throw invalid(`a datagram is at most ${MAX_DATAGRAM} bytes`);
  }
  return { to: endpoint, bytes: data };
}

// ── Options ───────────────────────────────────────────────────────────

const MAX_LINGER = 5n;
const MAX_SOCKET_BUFFER = 4n << 20n;

const defaultOptions = (): Map_ =>
  map([
    ["keepalive", false],
    ["linger", null],
    ["nodelay", false],
    ["rcvbuf", 65_536],
    ["sndbuf", 65_536],
  ]);

function checkOption(key: string, value: StoreValue): StoreValue {
  const bad = (): StoreError =>
    invalid(`bad value for option '${key}': ${debugValue(value)}`);
  const unsigned = (): bigint | undefined => {
    try {
      return unsignedOf(value, key);
    } catch {
      return undefined;
    }
  };
  switch (key) {
    case "nodelay":
    case "keepalive":
      if (typeof value === "boolean") return value;
      throw bad();
    case "rcvbuf":
    case "sndbuf": {
      const n = unsigned();
      if (n !== undefined && n > 0n && n <= MAX_SOCKET_BUFFER) return Number(n);
      if (n !== undefined && n > 0n) {
        throw invalid(`${key} of ${n} bytes is beyond the cap of ${MAX_SOCKET_BUFFER}`);
      }
      throw bad();
    }
    case "linger": {
      if (value === null) return null;
      const n = unsigned();
      if (n !== undefined && n <= MAX_LINGER) return Number(n);
      if (n !== undefined) {
        throw invalid(`linger of ${n} seconds is beyond the cap of ${MAX_LINGER}`);
      }
      throw bad();
    }
    default:
      throw invalid(
        `unknown option '${key}' (options: nodelay, keepalive, rcvbuf, sndbuf, linger)`,
      );
  }
}

// ── The schema: templates, descriptors, docs, skeleton ────────────────

// `{name}` refuses a descriptor field name only when it ends the template
// (`meta/resolve/blocking` reads the descriptor's field), so
// `resolve/type/ready` is still `resolve/{name}/ready`.
const isPlaceholderAt = (template: string, part: string, last: boolean): boolean => {
  switch (template) {
    case "{id}":
    case "{max}":
      return idOf(part) !== undefined;
    case "{key}":
      return OPTIONS.some(([key]) => key === part);
    case "{name}":
      return !last || !(DESCRIPTOR_FIELDS as readonly string[]).includes(part);
    default:
      return template === part;
  }
};

const matches = (template: NetTemplate, parts: readonly string[]): boolean => {
  const t = template.path.split("/");
  return (
    t.length === parts.length &&
    t.every((c, i) => isPlaceholderAt(c, parts[i] ?? "", i === t.length - 1))
  );
};

/// The template a concrete path matches (`template_of`).
export const templateOf = (parts: readonly string[]): NetTemplate | undefined =>
  TEMPLATES.find((t) => matches(t, parts));

/// Whether a component has a template component's shape (`shapes`).
const shapes = (template: string, part: string): boolean => {
  switch (template) {
    case "{id}":
    case "{max}":
    case "{name}":
      return true;
    case "{key}":
      return OPTIONS.some(([key]) => key === part);
    default:
      return template === part;
  }
};

/// Whether `parts` are a whole template's shape, or a prefix of one.
const shaped = (template: NetTemplate, parts: readonly string[], whole: boolean): boolean => {
  const t = template.path.split("/");
  const fits = whole ? t.length === parts.length : t.length > parts.length;
  return fits && parts.every((p, i) => shapes(t[i] ?? "", p));
};

/// The refusal of a read or write of a path the profile does not serve
/// (`unserved`): `InvalidArgument`, never absent — absent reads as
/// "nothing yet", so a guest waiting on a misspelled `ready` path would
/// spin. A child of a fixed-shape node (`FIXED_NODES`) that is neither a
/// template nor one of its fields, anything beneath a parking or consuming
/// path, or part of a template; beneath any other node, or a field, a read
/// navigates the node's value.
export function unserved(parts: readonly string[]): StoreError | undefined {
  if (parts.length === 0 || TEMPLATES.some((t) => shaped(t, parts, true))) return undefined;
  const refuse = invalid(`'${parts.join("/")}' is not a path of structfs.network (meta lists every template)`);
  for (let k = parts.length - 1; k >= 0; k -= 1) {
    const above = parts.slice(0, k);
    const template = TEMPLATES.find((t) => shaped(t, above, true));
    if (k > 0 && template === undefined) continue;
    if (template === undefined) return refuse;
    const leaf = template.blocking || template.consuming;
    const fields = FIXED_NODES.find(([node]) => node === template.path)?.[1];
    const unknownField = fields !== undefined && !fields.includes(parts[k] ?? "");
    const startsOne = TEMPLATES.some((t) => shaped(t, parts.slice(0, k + 1), false));
    return leaf || unknownField || startsOne ? refuse : undefined;
  }
  return refuse;
}

/// A template's descriptor (`Template::descriptor`).
export function descriptor(template: NetTemplate): Map_ {
  const node: [string, StoreValue][] = [
    ["readable", template.readable],
    ["writable", template.writable],
    ["blocking", template.blocking],
    ["consuming", template.consuming],
    ["class", template.class],
    ["template", template.path],
    ["description", template.description],
  ];
  const accepts = template.accepts;
  const [first] = accepts;
  if (accepts.length === 1 && first !== undefined && first[0] === "") {
    node.push(["accepts", first[1]]);
  } else if (accepts.length > 0) {
    node.push(["accepts", map(accepts.map(([field, doc]) => [field, doc]))]);
  }
  if (template.returns !== null) {
    node.push(["returns", template.returns]);
    node.push(["type", map([["name", "action"]])]);
  }
  return map(node);
}

const templateNamed = (name: string): NetTemplate | undefined =>
  TEMPLATES.find((t) => t.path === name);

/// `meta/{rest}` (`read_meta`): the whole map, a concrete path's template's
/// descriptor, or a field inside the descriptor of the node above.
export function readMeta(rest: readonly string[]): StoreValue | undefined {
  if (rest.length === 0) return map(TEMPLATES.map((t) => [t.path, descriptor(t)]));
  for (let k = rest.length; k >= 1; k -= 1) {
    const template = templateOf(rest.slice(0, k));
    if (template !== undefined) return getPath(descriptor(template), rest.slice(k));
  }
  const key = keyOf(rest[0] ?? "");
  if (key !== undefined && (key.includes("/") || key.includes("{"))) {
    const template = templateNamed(key);
    return template === undefined ? undefined : getPath(descriptor(template), rest.slice(1));
  }
  return undefined;
}

const actionRead = (name: string, rest: readonly string[]): StoreValue | undefined => {
  const template = templateNamed(name);
  return template === undefined ? undefined : getPath(descriptor(template), rest);
};

const link = (path: string, type: string): Map_ =>
  map([
    ["path", path],
    ["type", map([["name", type]])],
  ]);

const ROOT = (): Map_ =>
  map([
    ["docs", link("docs", "docs")],
    ["interfaces", link("interfaces", "interfaces")],
    ["meta", link("meta", "meta")],
    ["policy", link("policy", "policy")],
    ["resolve", link("resolve", "names")],
    ["tcp", link("tcp", "directory")],
    ["udp", link("udp", "directory")],
  ]);

const TCP = (): Map_ =>
  map([
    ["conns", link("tcp/conns", "collection")],
    ["connect", link("tcp/connect", "action")],
    ["listen", link("tcp/listen", "action")],
    ["listeners", link("tcp/listeners", "collection")],
    ["ready", link("tcp/ready", "readiness")],
  ]);

const UDP = (): Map_ =>
  map([
    ["bind", link("udp/bind", "action")],
    ["ready", link("udp/ready", "readiness")],
    ["sockets", link("udp/sockets", "collection")],
  ]);

/// The paths every provider serves alike (`read_static`): `{value}` when
/// served here (value `undefined` for absent), `undefined` when the
/// provider's own.
function readStatic(parts: readonly string[]): { value: StoreValue | undefined } | undefined {
  const [first, second] = parts;
  const rest = (n: number): readonly string[] => parts.slice(n);
  if (parts.length === 0) return { value: ROOT() };
  switch (first) {
    case "docs":
      return { value: getPath(structuredClone(DOCS), rest(1)) };
    case "meta":
      return { value: readMeta(rest(1)) };
    case "interfaces":
    case "resolve":
    case "policy":
      return undefined;
    case "tcp":
      if (parts.length === 1) return { value: TCP() };
      if (second === "listen") return { value: actionRead("tcp/listen", rest(2)) };
      if (second === "connect") return { value: actionRead("tcp/connect", rest(2)) };
      if (second === "listeners" || second === "conns" || second === "ready") return undefined;
      return { value: undefined };
    case "udp":
      if (parts.length === 1) return { value: UDP() };
      if (second === "bind") return { value: actionRead("udp/bind", rest(2)) };
      if (second === "sockets" || second === "ready") return undefined;
      return { value: undefined };
    default:
      return { value: undefined };
  }
}

/// A write at or beneath `policy` is refused (`policy_write`).
function policyWrite(parts: readonly string[]): StoreError | undefined {
  return parts[0] === "policy"
    ? denied(`${parts.join("/")} is read-only: the policy is the host's to change`)
    : undefined;
}

/// The `policy` node of a provider imposing nothing but its links.
export const linksPolicy = (links: readonly string[]): Map_ =>
  map([
    ["allow_unpublished", true],
    ["links", map(links.map((name) => [name, true]))],
  ]);

/// Two `policy` nodes as one (`merge_policy`, a union's sides): maps by
/// key, arrays without repeats, booleans or-ed, `a` wins other scalars.
export function mergePolicy(a: StoreValue | undefined, b: StoreValue | undefined): StoreValue | undefined {
  const merge = (x: StoreValue, y: StoreValue): StoreValue => {
    if (isMap(x) && isMap(y)) {
      const out: [string, StoreValue][] = Object.entries(x);
      for (const [key, value] of Object.entries(y)) {
        const at = out.findIndex(([k]) => k === key);
        if (at >= 0) out[at] = [key, merge((out[at] as [string, StoreValue])[1], value)];
        else out.push([key, value]);
      }
      return map(out);
    }
    if (Array.isArray(x) && Array.isArray(y)) {
      const out = [...x];
      const text = (v: StoreValue): string => JSON.stringify(v);
      for (const item of y) if (!out.some((o) => text(o) === text(item))) out.push(item);
      return out;
    }
    if (typeof x === "boolean" && typeof y === "boolean") return x || y;
    return x;
  };
  if (a !== undefined && b !== undefined) return merge(a, b);
  return a ?? b;
}

// ── Limits and the buffer budget ──────────────────────────────────────

/// Bounds on one view (`structfs_net::Limits`); the defaults are the
/// crate's (`net-schema.ts`, generated from `Limits::default()`).
export interface Limits {
  listeners: number;
  conns: number;
  accepted: number;
  connecting: number;
  buffer_bytes: number;
  draining: number;
  lingering: number;
  sockets: number;
  backlog: number;
  stream_capacity: number;
  datagram_queue: number;
  datagram_bytes: number;
  lookups: number;
}

/// The default limits, with `overrides` (the crate's serde form: fields
/// by name; unknown ones refused). The size floors are the crate's
/// builders' (`with_backlog` and the rest clamp to at least 1).
export function limits(overrides: Partial<Limits> = {}): Limits {
  for (const key of Object.keys(overrides)) {
    if (!Object.hasOwn(LIMITS, key)) throw invalid(`unknown limit '${key}'`);
  }
  const merged = { ...LIMITS, ...overrides } as Limits;
  return merged;
}

/// A budget of buffer bytes several layers of one guest's view share.
export class BufferBudget {
  readonly capacity: number;
  used = 0;

  constructor(capacity: number) {
    this.capacity = capacity;
  }

  private exhausted(): StoreError {
    return limit(`buffer budget of ${this.capacity} bytes exhausted`);
  }

  /// Charge `bytes`; refunded by the charge's `refund`.
  charge(bytes: number): Charge {
    if (this.used + bytes > this.capacity) throw this.exhausted();
    this.used += bytes;
    return new Charge(this, bytes);
  }

  /// Resize `charge` to `bytes` (refused, and unchanged, beyond the budget).
  resize(charge: Charge, bytes: number): void {
    const others = Math.max(0, this.used - charge.bytes);
    if (bytes > charge.bytes && others + bytes > this.capacity) throw this.exhausted();
    this.used = others + bytes;
    charge.bytes = bytes;
  }
}

export class Charge {
  readonly budget: BufferBudget;
  bytes: number;
  private refunded = false;

  constructor(budget: BufferBudget, bytes: number) {
    this.budget = budget;
    this.bytes = bytes;
  }

  refund(): void {
    if (this.refunded) return;
    this.refunded = true;
    this.budget.used = Math.max(0, this.budget.used - this.bytes);
  }
}

// ── Change notification: the Gate, single-threaded ────────────────────

/// A gate: what changes notifies it, and each wait parked on it re-checks
/// its condition. As in the crate, every handle has its own (a `ready`
/// read parks on its handle's), and a view's ready set has one (the
/// aggregate waits park on it, notified by every handle's mark): a change
/// re-runs only the waits that can care. Single-threaded, so a check and
/// its registration are never split by a change (no lost wakeup).
export class Changes {
  private readonly waiters = new Set<() => void>();
  private pending = false;

  /// A change happened: re-check every waiter, once the current
  /// operation is done (a microtask), so a waiter never re-enters a store
  /// mid-operation.
  notify(): void {
    if (this.pending || this.waiters.size === 0) return;
    this.pending = true;
    queueMicrotask(() => {
      this.pending = false;
      for (const waiter of [...this.waiters]) {
        if (this.waiters.has(waiter)) waiter();
      }
    });
  }

  subscribe(waiter: () => void): () => void {
    this.waiters.add(waiter);
    return () => this.waiters.delete(waiter);
  }

  /// How many waiters are parked (tests).
  get parked(): number {
    return this.waiters.size;
  }
}

// ── Duplex streams (structfs_service::handles::DuplexStream) ──────────

class Pipe {
  readonly capacity: number;
  private chunks: Uint8Array[] = [];
  private head = 0;
  length = 0;
  closed = false;
  released = false;
  /// The observers of the endpoints reading and writing this pipe.
  readonly observers: [(() => void) | undefined, (() => void) | undefined] = [undefined, undefined];

  constructor(capacity: number) {
    this.capacity = capacity;
  }

  notify(): void {
    for (const observer of this.observers) observer?.();
  }

  push(bytes: Uint8Array): void {
    if (bytes.length === 0) return;
    this.chunks.push(bytes.slice());
    this.length += bytes.length;
  }

  take(count: number): Uint8Array {
    const out = new Uint8Array(count);
    let at = 0;
    while (at < count) {
      const chunk = this.chunks[0] as Uint8Array;
      const n = Math.min(count - at, chunk.length - this.head);
      out.set(chunk.subarray(this.head, this.head + n), at);
      at += n;
      this.head += n;
      if (this.head === chunk.length) {
        this.chunks.shift();
        this.head = 0;
      }
    }
    this.length -= count;
    return out;
  }

  close(release: boolean): void {
    this.closed = true;
    if (release) {
      this.released = true;
      this.chunks = [];
      this.head = 0;
      this.length = 0;
    }
    this.notify();
  }
}

/// An advisory snapshot of one endpoint (`StreamReadiness`).
export interface StreamReadiness {
  readable: number;
  writable: number;
  eof: boolean;
  writeClosed: boolean;
  closed: boolean;
  reset: boolean;
}

/// One end of a bounded, consuming byte stream: each direction an
/// independent capacity and EOF. `finish` is the graceful close (the peer
/// drains, then reads EOF); `close` tears both directions down.
export class Duplex {
  private readonly rx: Pipe;
  private readonly tx: Pipe;
  private finished = false;

  private constructor(rx: Pipe, tx: Pipe) {
    this.rx = rx;
    this.tx = tx;
  }

  /// Two connected endpoints, `capacity` bytes per direction.
  static pair(capacity: number): [Duplex, Duplex] {
    if (capacity <= 0) throw invalid("stream capacity must be positive");
    const a = new Pipe(capacity);
    const b = new Pipe(capacity);
    return [new Duplex(a, b), new Duplex(b, a)];
  }

  /// Tell `observer` of every change to this endpoint's readiness (once).
  observe(observer: () => void): void {
    this.rx.observers[0] ??= observer;
    this.tx.observers[1] ??= observer;
  }

  /// Bytes now (at most `max`), empty at EOF, `undefined` for nothing yet;
  /// a torn-down receive is `Cancelled`.
  tryRead(max: number): Uint8Array | undefined {
    if (max <= 0) throw invalid("read size must be positive");
    if (this.rx.released) throw cancelled("stream released");
    if (this.rx.length === 0 && !this.rx.closed) return undefined;
    const bytes = this.rx.take(Math.min(max, this.rx.length));
    this.rx.notify();
    return bytes;
  }

  /// The whole chunk or nothing: `Overloaded` beyond the room now,
  /// `Cancelled` on a closed transmit.
  tryWrite(bytes: Uint8Array): void {
    if (this.tx.closed) throw cancelled("stream write side closed");
    const room = this.tx.capacity - this.tx.length;
    if (bytes.length > room) {
      throw overloaded(`write of ${bytes.length} bytes exceeds the ${room} bytes of room`);
    }
    this.tx.push(bytes);
    this.tx.notify();
  }

  shutdownWrite(): void {
    this.tx.close(false);
  }

  /// Tear down receive only (its queue discarded, the peer's further
  /// writes failing); transmit stays open.
  shutdownRead(): void {
    this.rx.close(true);
  }

  finish(): void {
    this.finished = true;
    this.tx.close(false);
    this.rx.close(true);
  }

  close(): void {
    this.rx.close(true);
    this.tx.close(true);
  }

  /// What dropping the endpoint does: close, unless it finished.
  drop(): void {
    if (!this.finished) this.close();
  }

  readiness(): StreamReadiness {
    const reset = this.rx.released;
    return {
      readable: this.rx.length,
      eof: this.rx.closed && this.rx.length === 0,
      reset,
      closed: reset || this.tx.released,
      writeClosed: this.tx.closed,
      writable: this.tx.closed ? 0 : this.tx.capacity - this.tx.length,
    };
  }
}

// ── Handle cells (cells.rs) ───────────────────────────────────────────

type Kind = "listener" | "conn" | "socket";

const COLLECTION: Record<Kind, string> = {
  listener: "tcp/listeners",
  conn: "tcp/conns",
  socket: "udp/sockets",
};
const TYPE_NAME: Record<Kind, string> = {
  listener: "listener",
  conn: "connection",
  socket: "socket",
};
const SECTION: Record<Kind, string> = {
  listener: "listeners",
  conn: "conns",
  socket: "sockets",
};

const handleLink = (kind: Kind, id: number): Map_ => link(`${COLLECTION[kind]}/${id}`, TYPE_NAME[kind]);

/// A handle's mark in its view's ready set: told of every change until
/// the handle closes.
class Mark {
  retired = false;
  private readonly view: Engine;
  private readonly key: string;

  constructor(view: Engine, key: string) {
    this.view = view;
    this.key = key;
  }

  changed(): void {
    if (this.retired) return;
    this.view.candidates.add(this.key);
    this.view.changes.notify();
  }

  retire(): void {
    this.retired = true;
    this.view.candidates.delete(this.key);
  }
}

/// A connection a listener holds for `accept`.
export interface Incoming {
  stream: Duplex;
  local: string;
  remote: string;
}

export class Listener {
  readonly local: string;
  readonly published: boolean;
  private readonly backlog: number;
  private pendingQueue: Incoming[] = [];
  closed = false;
  private mark: Mark | undefined;
  private closer: (() => void) | undefined;
  /// The listener's own gate: its `ready` parks here.
  readonly gate = new Changes();

  constructor(local: string, published: boolean, backlog: number) {
    this.local = local;
    this.published = published;
    this.backlog = Math.max(1, backlog);
  }

  onClose(closer: () => void): void {
    this.closer = closer;
  }

  observe(mark: Mark): void {
    this.mark ??= mark;
    this.mark.changed();
  }

  private changed(): void {
    this.gate.notify();
    this.mark?.changed();
  }

  entry(): Map_ | undefined {
    const pending = this.pending();
    return pending > 0 ? map([["pending", pending], ["state", "listening"]]) : undefined;
  }

  /// Queue a connection for `accept`; `false` (the connector refused) when
  /// the backlog is full or the listener closed.
  offer(incoming: Incoming): boolean {
    if (this.closed || this.pendingQueue.length >= this.backlog) return false;
    this.pendingQueue.push(incoming);
    this.changed();
    return true;
  }

  take(): Incoming | undefined {
    const taken = this.pendingQueue.shift();
    if (taken !== undefined) this.changed();
    return taken;
  }

  pending(): number {
    return this.pendingQueue.length;
  }

  /// Close: refuse new connections, reset the pending ones, fail parked
  /// readiness, run the closer. Idempotent.
  close(): void {
    this.mark?.retire();
    const pending = this.pendingQueue;
    this.pendingQueue = [];
    const first = !this.closed;
    this.closed = true;
    for (const incoming of pending) incoming.stream.drop();
    this.changed();
    if (first) {
      const closer = this.closer;
      this.closer = undefined;
      closer?.();
    }
  }

  node(): Map_ {
    return map([
      ["local", this.local],
      ["pending", this.pending()],
      ["published", this.published],
      ["state", "listening"],
    ]);
  }
}

type Interest = "none" | "read" | "write" | "both";

function interestOf(value: StoreValue): Interest {
  if (value === "read" || value === "write" || value === "both" || value === "none") {
    return value;
  }
  throw invalid(`interest is read, write, both or none, not ${debugValue(value)}`);
}

type Reason = "refused" | "unreachable" | "timeout" | "denied";

type Phase =
  | { name: "connecting" }
  | { name: "open"; stream: Duplex }
  | { name: "failed"; reason: Reason };

function openState(r: StreamReadiness, shut: boolean): string {
  if (r.reset) return "reset";
  if (r.eof && shut) return "closed";
  if (r.eof) return "peer_closed";
  if (shut) return "half_closed";
  return "open";
}

export class Conn {
  private phase: Phase = { name: "connecting" };
  private local: string | undefined;
  private remote: string;
  private shut = false;
  closed = false;
  private options: Map_;
  private interest: Interest = "write";
  /// Whether the guest wrote the interest.
  private explicit = false;
  /// Whether an `rx` answered EOF: the lens lists the read side no more.
  private eofRead = false;
  inbound = false;
  private mark: Mark | undefined;
  /// The connection's own gate: its `ready/*` park here; its stream's
  /// changes notify it.
  readonly gate = new Changes();

  constructor(remote: string, options: Map_) {
    this.remote = remote;
    this.options = options;
  }

  static accepted(incoming: Incoming): Conn {
    const conn = new Conn(incoming.remote, defaultOptions());
    conn.interest = "read";
    conn.inbound = true;
    conn.open(incoming.stream, incoming.local, undefined);
    return conn;
  }

  isConnecting(): boolean {
    return !this.closed && this.phase.name === "connecting";
  }

  observe(mark: Mark): void {
    this.mark ??= mark;
    this.mark.changed();
  }

  private changed(): void {
    this.gate.notify();
    this.mark?.changed();
  }

  setInterest(interest: Interest): void {
    this.interest = interest;
    this.explicit = true;
    this.changed();
  }

  /// Note a use: an implicit connecting interest has served once open.
  private useIt(): void {
    const before = this.interest;
    if (!this.explicit && this.phase.name !== "connecting") this.interest = "read";
    if (before !== this.interest) this.changed();
  }

  /// `(state, readable, room)` when the interest is met (`Conn::met`): an
  /// EOF the guest has read lists the read side no more.
  private met(): [string, number, number] | undefined {
    const wantRead = this.interest === "read" || this.interest === "both";
    const write = this.interest === "write" || this.interest === "both";
    if (!wantRead && !write) return undefined;
    switch (this.phase.name) {
      case "connecting":
        return undefined;
      case "failed":
        return ["failed", 0, 0];
      case "open": {
        const r = this.phase.stream.readiness();
        const read = wantRead && !this.eofRead;
        const ok =
          r.reset ||
          (read && (r.readable > 0 || r.eof || r.closed)) ||
          (write && (r.writable > 0 || r.writeClosed || r.closed));
        return ok ? [openState(r, this.shut), r.readable, r.writable] : undefined;
      }
    }
  }

  entry(): Map_ | undefined {
    const met = this.met();
    return met === undefined
      ? undefined
      : map([
          ["readable", met[1]],
          ["room", met[2]],
          ["state", met[0]],
        ]);
  }

  isReady(): boolean {
    return this.met() !== undefined;
  }

  /// Complete a connect at `local`, to `remote` when known.
  open(stream: Duplex, local: string, remote: string | undefined): void {
    if (this.closed || this.phase.name !== "connecting") {
      stream.drop();
      return;
    }
    if (remote !== undefined) this.remote = remote;
    // The stream's changes are the connection's (its gate, and its mark
    // once the view observes it).
    stream.observe(() => this.changed());
    this.phase = { name: "open", stream };
    this.local = local;
    this.changed();
  }

  fail(reason: Reason): void {
    if (this.phase.name === "connecting") this.phase = { name: "failed", reason };
    this.changed();
  }

  private stream(): Duplex | undefined {
    switch (this.phase.name) {
      case "connecting":
        return undefined;
      case "open":
        return this.phase.stream;
      case "failed":
        throw conflict(`connection failed: ${this.phase.reason}`);
    }
  }

  node(): Map_ {
    const entries: [string, StoreValue][] = [
      ["interest", this.interest],
      ["options", { ...this.options }],
      ["remote", this.remote],
    ];
    if (this.local !== undefined) entries.push(["local", this.local]);
    let state: string;
    let readable = 0;
    let room = 0;
    switch (this.phase.name) {
      case "connecting":
        state = "connecting";
        break;
      case "failed":
        entries.push(["reason", this.phase.reason]);
        state = "failed";
        break;
      case "open": {
        const r = this.phase.stream.readiness();
        state = openState(r, this.shut);
        readable = r.readable;
        room = r.writable;
        break;
      }
    }
    entries.push(["state", state], ["readable", readable], ["room", room]);
    return map(entries);
  }

  rx(max: number): Uint8Array | undefined {
    if (max === 0) throw invalid("read size must be positive");
    this.useIt();
    const stream = this.stream();
    if (stream === undefined) return undefined;
    let bytes: Uint8Array | undefined;
    try {
      bytes = stream.tryRead(max);
    } catch {
      throw conflict("connection reset");
    }
    // EOF seen: no mark needed, as `Conn::rx` (still a candidate).
    if (bytes !== undefined && bytes.length === 0) this.eofRead = true;
    return bytes;
  }

  tx(bytes: Uint8Array): void {
    this.useIt();
    if (this.shut) throw conflict("transmit after shutdown");
    const stream = this.stream();
    if (stream === undefined) throw overloaded("connecting: no room yet");
    try {
      stream.tryWrite(bytes);
    } catch (error) {
      if (error instanceof StoreError && error.code === status.OVERLOADED) throw error;
      throw conflict("the peer closed the connection");
    }
  }

  shutdown(): void {
    this.useIt();
    const stream = this.stream();
    if (stream === undefined) throw conflict("cannot shut down a connection still connecting");
    this.shut = true;
    stream.shutdownWrite();
  }

  currentOptions(): Map_ {
    return { ...this.options };
  }

  setOption(key: string, value: StoreValue): void {
    if (this.phase.name === "failed") throw conflict("connection failed");
    this.options = { ...this.options, [key]: value };
  }

  close(): void {
    this.mark?.retire();
    this.closed = true;
    if (this.phase.name === "open") this.phase.stream.finish();
    this.changed();
  }

  /// What a parked `ready/{read,write,both}` waits for: the node once the
  /// connect is done and, open, the stream is ready; `Cancelled` once the
  /// connection closes.
  readyNow(read: boolean, write: boolean): Map_ | undefined {
    if (this.closed) throw cancelled("connection closed");
    switch (this.phase.name) {
      case "connecting":
        return undefined;
      case "failed":
        return this.node();
      case "open": {
        const r = this.phase.stream.readiness();
        const ok =
          r.closed || (read && (r.readable > 0 || r.eof)) || (write && (r.writable > 0 || r.writeClosed));
        return ok ? this.node() : undefined;
      }
    }
  }
}

interface Datagram {
  from: string;
  bytes: Uint8Array;
}

/// How a socket's datagrams leave.
type Sender = (to: Endpoint, bytes: Uint8Array) => void;

export class Socket {
  readonly local: string;
  private readonly capacity: number;
  private readonly byteCapacity: number;
  private inbox: Datagram[] = [];
  private bytes = 0;
  closed = false;
  private mark: Mark | undefined;
  private closer: (() => void) | undefined;
  readonly send: Sender;
  /// The socket's own gate: its `ready/*` park here.
  readonly gate = new Changes();

  constructor(local: string, capacity: number, byteCapacity: number, send: Sender) {
    this.local = local;
    this.capacity = Math.max(1, capacity);
    this.byteCapacity = Math.max(1, byteCapacity);
    this.send = send;
  }

  onClose(closer: () => void): void {
    this.closer = closer;
  }

  observe(mark: Mark): void {
    this.mark ??= mark;
    this.mark.changed();
  }

  private changed(): void {
    this.gate.notify();
    this.mark?.changed();
  }

  deliver(datagram: Datagram): boolean {
    if (
      this.closed ||
      this.inbox.length >= this.capacity ||
      this.bytes + datagram.bytes.length > this.byteCapacity
    ) {
      return false;
    }
    this.bytes += datagram.bytes.length;
    this.inbox.push(datagram);
    this.changed();
    return true;
  }

  recv(): Datagram | undefined {
    const datagram = this.inbox.shift();
    if (datagram !== undefined) {
      this.bytes -= datagram.bytes.length;
      this.mark?.changed();
    }
    return datagram;
  }

  pending(): number {
    return this.inbox.length;
  }

  entry(): Map_ | undefined {
    const pending = this.pending();
    return pending > 0 ? map([["pending", pending]]) : undefined;
  }

  close(): void {
    this.mark?.retire();
    const first = !this.closed;
    this.closed = true;
    this.inbox = [];
    this.bytes = 0;
    this.changed();
    if (first) {
      const closer = this.closer;
      this.closer = undefined;
      closer?.();
    }
  }

  node(): Map_ {
    return map([
      ["local", this.local],
      ["pending", this.pending()],
    ]);
  }
}

// ── The engine (engine.rs): one provider view ─────────────────────────

/// A provider's transport (`Backend`).
export interface Backend {
  interfaces(): Map_;
  names(): Map<string, string[]>;
  resolve(name: string): string[] | undefined;
  links(): string[];
  listen(request: ListenRequest, backlog: number, limits: Limits): Listener;
  connect(request: ConnectRequest, conn: Conn, limits: Limits): void;
  bind(request: BindRequest, limits: Limits): Socket;
}

class Table<T> {
  readonly items = new Map<number, T>();
  next = 0;

  room(limit: number, what: string): void {
    if (this.items.size >= limit) throw limitError(`${what} budget of ${limit} exhausted`);
  }

  insert(item: T): number {
    const id = this.next++;
    this.items.set(id, item);
    return id;
  }

  ids(): number[] {
    return [...this.items.keys()].sort((a, b) => a - b);
  }
}

const limitError = limit;

/// What a read of a path answers now: a value (or absence), or — for a
/// `ready` path that is not ready — that it would park.
export type Now = { value: StoreValue | undefined } | { parked: true };

/// A read tried once (spec 16, *A turn never waits on a declared wait*):
/// its answer now — `{value}`, the value undefined when absent — or
/// `WOULD_WAIT` where it would have to wait.
export const WOULD_WAIT = "would-wait";
export type TriedRead = { value: StoreValue | undefined } | typeof WOULD_WAIT;

/// A view's `now` answer as a tried read.
export const triedRead = (now: Now): TriedRead => ("parked" in now ? WOULD_WAIT : { value: now.value });

export const PARKED: Now = { parked: true };

/// The listing of a collection: id → Reference.
const listing = (kind: Kind, ids: number[]): Map_ =>
  map(ids.map((id) => [String(id), handleLink(kind, id)]));

/// Split `{collection}/{id}/{rest…}`; a non-canonical id names no handle
/// (`-1`).
function handleOf(parts: readonly string[]): { kind: Kind; id: number | undefined; rest: string[] } | undefined {
  const [a, b, c] = parts;
  let kind: Kind;
  if (a === "tcp" && b === "listeners") kind = "listener";
  else if (a === "tcp" && b === "conns") kind = "conn";
  else if (a === "udp" && b === "sockets") kind = "socket";
  else return undefined;
  if (parts.length === 2) return { kind, id: undefined, rest: [] };
  const id = idOf(c ?? "");
  return { kind, id: typeof id === "number" ? id : -1, rest: parts.slice(3) };
}

/// One provider view: a backend plus its handle tables, budgets and ready
/// set. `read`/`write` answer at once; `now` answers a read or says it
/// would park; `wait` parks a `ready` read until it answers.
export class Engine {
  readonly backend: Backend;
  readonly limits: Limits;
  readonly budget: BufferBudget;
  /// The ready set's gate: every handle's mark notifies it, and the
  /// aggregate waits (`tcp/ready/wait`, `udp/ready/wait`) park on it.
  readonly changes = new Changes();
  private readonly listeners = new Table<Listener>();
  private readonly conns = new Table<Conn>();
  private readonly sockets = new Table<Socket>();
  private readonly charges = new Map<string, Charge>();
  /// Handles that changed since last found with nothing to do.
  readonly candidates = new Set<string>();
  private releases = 0;

  constructor(backend: Backend, limits: Limits, budget?: BufferBudget) {
    this.backend = backend;
    this.limits = limits;
    this.budget = budget ?? new BufferBudget(limits.buffer_bytes);
  }

  /// Close every handle (`Release`); ids keep counting.
  release(): void {
    const listeners = [...this.listeners.items.values()];
    const conns = [...this.conns.items.values()];
    const sockets = [...this.sockets.items.values()];
    this.listeners.items.clear();
    this.conns.items.clear();
    this.sockets.items.clear();
    for (const charge of this.charges.values()) charge.refund();
    this.charges.clear();
    listeners.forEach((l) => l.close());
    conns.forEach((c) => c.close());
    sockets.forEach((s) => s.close());
    this.candidates.clear();
    this.releases += 1;
    this.changes.notify();
  }

  private mark(kind: Kind, id: number): Mark {
    return new Mark(this, `${kind}/${id}`);
  }

  /// The aggregate lens: examine the candidates, drop those with nothing
  /// to do; the entries of the rest (all, when `build`; else stop at one).
  private scan(lens: "tcp" | "udp", build: boolean): { any: boolean; ready: Map_ } {
    const kinds: Kind[] = lens === "tcp" ? ["conn", "listener"] : ["socket"];
    const sections: Record<string, [string, StoreValue][]> = {};
    for (const kind of kinds) sections[SECTION[kind]] = [];
    let any = false;
    const ordered = [...this.candidates].sort(compareCandidates);
    for (const key of ordered) {
      const [kindText, idText] = key.split("/") as [Kind, string];
      if (!kinds.includes(kindText)) continue;
      const id = Number(idText);
      const handle =
        kindText === "conn"
          ? this.conns.items.get(id)
          : kindText === "listener"
            ? this.listeners.items.get(id)
            : this.sockets.items.get(id);
      const entry = handle?.entry();
      if (entry === undefined) {
        this.candidates.delete(key);
        continue;
      }
      any = true;
      if (!build) break;
      (sections[SECTION[kindText]] as [string, StoreValue][]).push([idText, entry]);
    }
    return {
      any,
      ready: map(Object.entries(sections).map(([section, entries]) => [section, map(entries)])),
    };
  }

  private lensValue(lens: "tcp" | "udp"): Map_ {
    return this.scan(lens, true).ready;
  }

  private conn(id: number): Conn | undefined {
    return this.conns.items.get(id);
  }

  private connCost(options: Map_): number {
    const kernel = (key: string): number => {
      const value = options[key];
      return typeof value === "number" ? value : 0;
    };
    return this.limits.stream_capacity * 2 + kernel("rcvbuf") + kernel("sndbuf");
  }

  private backlogCost(backlog: number): number {
    return Math.max(1, backlog) * this.limits.stream_capacity * 2;
  }

  private accept(listener: Listener): StoreValue | undefined {
    if (listener.pending() === 0) return undefined;
    const inbound = [...this.conns.items.values()].filter((c) => c.inbound).length;
    if (inbound >= this.limits.accepted) {
      throw limitError(`accepted connection budget of ${this.limits.accepted} exhausted`);
    }
    const charge = this.budget.charge(this.connCost(defaultOptions()));
    const incoming = listener.take();
    if (incoming === undefined) {
      charge.refund();
      return undefined;
    }
    const conn = Conn.accepted(incoming);
    const id = this.conns.insert(conn);
    this.charges.set(`conn/${id}`, charge);
    conn.observe(this.mark("conn", id));
    return handleLink("conn", id);
  }

  /// A read answered now: `{value}`, or `PARKED` for a `ready` path that
  /// would park.
  now(path: string): Now {
    const parts = split(path);
    const refused = unserved(parts);
    if (refused !== undefined) throw refused;
    const served = readStatic(parts);
    if (served !== undefined) return { value: served.value };
    const rest = (n: number): string[] => parts.slice(n);
    const [first, second, third] = parts;
    if (first === "interfaces") return { value: getPath(this.backend.interfaces(), rest(1)) };
    if (first === "policy") return { value: getPath(linksPolicy(this.backend.links()), rest(1)) };
    if (first === "resolve") {
      if (parts.length === 1) {
        const names = [...this.backend.names()].map(([name, addrs]): [string, StoreValue] => [
          name,
          map([["addrs", [...addrs]]]),
        ]);
        return { value: map(names) };
      }
      const name = keyOf(second ?? "");
      if (name === undefined) return { value: undefined };
      if (parts.length === 3 && third === "ready") {
        // Every name is known at once here: the lookup is done.
        return { value: map([["addrs", this.backend.resolve(name) ?? []]]) };
      }
      const addrs = this.backend.resolve(name);
      return { value: addrs === undefined ? undefined : getPath(map([["addrs", addrs]]), rest(2)) };
    }
    if ((first === "tcp" || first === "udp") && second === "ready") {
      const lens = first;
      const below = rest(2);
      if (below.length === 1 && below[0] === "wait") {
        return this.scan(lens, false).any ? { value: this.lensValue(lens) } : PARKED;
      }
      return { value: getPath(this.lensValue(lens), below) };
    }
    const handle = handleOf(parts);
    if (handle === undefined) return { value: undefined };
    const { kind, id } = handle;
    if (id === undefined) {
      const table = kind === "listener" ? this.listeners : kind === "conn" ? this.conns : this.sockets;
      return { value: listing(kind, table.ids()) };
    }
    const sub = handle.rest;
    switch (kind) {
      case "listener": {
        const listener = this.listeners.items.get(id);
        if (listener === undefined) return { value: undefined };
        if (sub.length === 1 && sub[0] === "accept") return { value: this.accept(listener) };
        if (sub.length === 1 && sub[0] === "ready") {
          if (listener.closed) throw cancelled("listener closed");
          return listener.pending() > 0 ? { value: listener.node() } : PARKED;
        }
        return { value: getPath(listener.node(), sub) };
      }
      case "conn": {
        const conn = this.conn(id);
        if (conn === undefined) return { value: undefined };
        const [a, b] = sub;
        if (sub.length === 2 && a === "rx") {
          const max = idOf(b ?? "");
          if (max === undefined) throw invalid(`invalid read size '${b}'`);
          const n = typeof max === "bigint" ? Number.MAX_SAFE_INTEGER : max;
          return { value: conn.rx(n) };
        }
        if (a === "tx") return { value: actionRead("tcp/conns/{id}/tx", sub.slice(1)) };
        if (a === "shutdown") return { value: actionRead("tcp/conns/{id}/shutdown", sub.slice(1)) };
        if (sub.length === 2 && a === "ready" && (b === "read" || b === "write" || b === "both")) {
          const node = conn.readyNow(b !== "write", b !== "read");
          return node === undefined ? PARKED : { value: node };
        }
        return { value: getPath(conn.node(), sub) };
      }
      case "socket": {
        const socket = this.sockets.items.get(id);
        if (socket === undefined) return { value: undefined };
        const [a, b] = sub;
        if (sub.length === 1 && a === "recv") {
          const datagram = socket.recv();
          return {
            value:
              datagram === undefined
                ? undefined
                : map([
                    ["bytes", datagram.bytes],
                    ["from", datagram.from],
                  ]),
          };
        }
        if (a === "send") return { value: actionRead("udp/sockets/{id}/send", sub.slice(1)) };
        if (sub.length === 2 && a === "ready" && b === "read") {
          if (socket.closed) throw cancelled("socket closed");
          return socket.pending() > 0 ? { value: socket.node() } : PARKED;
        }
        if (sub.length === 2 && a === "ready" && b === "write") {
          // Delivery is immediate in-process: there is always room.
          if (socket.closed) throw cancelled("socket closed");
          return { value: socket.node() };
        }
        return { value: getPath(socket.node(), sub) };
      }
    }
  }

  /// A read that never parks: a `ready` path that would park is refused
  /// (use `wait`).
  read(path: string): StoreValue | undefined {
    const now = this.now(path);
    if ("parked" in now) {
      throw new StoreError(status.OVERLOADED, `${path} is not ready (wait on it)`);
    }
    return now.value;
  }

  /// Park a read until it answers: at once when it does now, otherwise on
  /// every change — failing `Cancelled` when what it waits on closes, or
  /// the view is released.
  wait(path: string, signal?: AbortSignal): Promise<StoreValue | undefined> {
    const releases = this.releases;
    const handle = handleOf(split(path));
    // What the wait is parked on, so its closing fails the wait rather
    // than reading as an unknown (absent) handle.
    const held =
      handle?.id === undefined
        ? undefined
        : handle.kind === "listener"
          ? this.listeners.items.get(handle.id)
          : handle.kind === "conn"
            ? this.conns.items.get(handle.id)
            : this.sockets.items.get(handle.id);
    const check = (): Now => {
      // A handle's wait fails as its handle closes (a release closes every
      // one); the aggregate waits fail on the release itself.
      if (held !== undefined) {
        if (held.closed) {
          const what =
            held instanceof Listener ? "listener" : held instanceof Conn ? "connection" : "socket";
          throw cancelled(`${what} closed`);
        }
      } else if (this.releases !== releases) {
        throw cancelled("the network view was released");
      }
      return this.now(path);
    };
    return new Promise((resolve, reject) => {
      let first: Now;
      try {
        first = this.now(path);
      } catch (error) {
        reject(error);
        return;
      }
      if (!("parked" in first)) {
        resolve(first.value);
        return;
      }
      // A handle's wait parks on its handle's gate; an aggregate wait on
      // the view's ready set — so a change re-checks only the waits it can
      // concern, as the crate's per-handle gates do.
      const gate = held?.gate ?? this.changes;
      const aborted = (): void => {
        stop();
        reject(cancelled("the wait was cancelled"));
      };
      const unsubscribe = gate.subscribe(() => {
        try {
          const now = check();
          if ("parked" in now) return;
          stop();
          resolve(now.value);
        } catch (error) {
          stop();
          reject(error);
        }
      });
      const stop = (): void => {
        unsubscribe();
        signal?.removeEventListener("abort", aborted);
      };
      if (signal?.aborted === true) aborted();
      else signal?.addEventListener("abort", aborted, { once: true });
    });
  }

  write(path: string, value: StoreValue): string {
    const parts = split(path);
    const refused = unserved(parts) ?? policyWrite(parts);
    if (refused !== undefined) throw refused;
    const joined = parts.join("/");
    if (joined === "tcp/listen") {
      const request = listenRequest(value);
      const backlog = Math.min(request.backlog ?? this.limits.backlog, this.limits.backlog);
      this.listeners.room(this.limits.listeners, "listener");
      const charge = this.budget.charge(this.backlogCost(backlog));
      let listener: Listener;
      try {
        listener = this.backend.listen(request, backlog, this.limits);
      } catch (error) {
        charge.refund();
        throw error;
      }
      const id = this.listeners.insert(listener);
      this.charges.set(`listener/${id}`, charge);
      listener.observe(this.mark("listener", id));
      return `tcp/listeners/${id}`;
    }
    if (joined === "tcp/connect") {
      const request = connectRequest(value);
      const conn = new Conn(endpointText(request.to), { ...request.options });
      let outbound = 0;
      let connecting = 0;
      for (const held of this.conns.items.values()) {
        if (held.inbound) continue;
        outbound += 1;
        if (held.isConnecting()) connecting += 1;
      }
      if (outbound >= this.limits.conns) {
        throw limitError(`connection budget of ${this.limits.conns} exhausted`);
      }
      if (connecting >= this.limits.connecting) {
        throw limitError(`${this.limits.connecting} connections are connecting already`);
      }
      const charge = this.budget.charge(this.connCost(request.options));
      const id = this.conns.insert(conn);
      this.charges.set(`conn/${id}`, charge);
      conn.observe(this.mark("conn", id));
      try {
        this.backend.connect(request, conn, this.limits);
      } catch (error) {
        this.conns.items.delete(id);
        this.charges.get(`conn/${id}`)?.refund();
        this.charges.delete(`conn/${id}`);
        conn.close();
        throw error;
      }
      return `tcp/conns/${id}`;
    }
    if (joined === "udp/bind") {
      const request = bindRequest(value);
      this.sockets.room(this.limits.sockets, "socket");
      const charge = this.budget.charge(this.limits.datagram_bytes);
      let socket: Socket;
      try {
        socket = this.backend.bind(request, this.limits);
      } catch (error) {
        charge.refund();
        throw error;
      }
      const id = this.sockets.insert(socket);
      this.charges.set(`socket/${id}`, charge);
      socket.observe(this.mark("socket", id));
      return `udp/sockets/${id}`;
    }
    const handle = handleOf(parts);
    // Served (`unserved` passed) and not an action: read-only.
    if (handle === undefined || handle.id === undefined) throw readOnly(joined);
    const { kind, id, rest } = handle;
    if (rest.length === 0) return this.writeHandle(kind, id, joined, value);
    const refuse = (): StoreError => readOnly(joined);
    switch (kind) {
      case "conn": {
        const conn = this.conn(id);
        if (conn === undefined) throw notFound(joined);
        const [a, b] = rest;
        if (rest.length === 1 && a === "tx") {
          conn.tx(bytesOf(value, "tx"));
        } else if (rest.length === 1 && a === "shutdown") {
          if (value !== null) throw invalid("shutdown expects null");
          conn.shutdown();
        } else if (rest.length === 2 && a === "options") {
          const key = keyOf(b ?? "") ?? "";
          const checked = checkOption(key, value);
          if (key === "rcvbuf" || key === "sndbuf") {
            const before = conn.currentOptions();
            const after = { ...before, [key]: checked };
            const charge = this.charges.get(`conn/${id}`);
            if (charge !== undefined) this.budget.resize(charge, this.connCost(after));
          }
          conn.setOption(key, checked);
        } else if (rest.length === 1 && a === "interest") {
          conn.setInterest(interestOf(value));
        } else {
          throw refuse();
        }
        return joined;
      }
      case "socket": {
        const socket = this.sockets.items.get(id);
        if (socket === undefined) throw notFound(joined);
        if (!(rest.length === 1 && rest[0] === "send")) throw refuse();
        const request = sendRequest(value);
        socket.send(request.to, request.bytes);
        return joined;
      }
      case "listener": {
        if (!this.listeners.items.has(id)) throw notFound(joined);
        throw refuse();
      }
    }
  }

  /// A write to a handle itself: Null closes (unknown: a no-op); anything
  /// else is `Conflict` (live) or `NotFound`.
  private writeHandle(kind: Kind, id: number, path: string, value: StoreValue): string {
    const table = kind === "listener" ? this.listeners : kind === "conn" ? this.conns : this.sockets;
    if (value === null) {
      this.charges.get(`${kind}/${id}`)?.refund();
      this.charges.delete(`${kind}/${id}`);
      const handle = table.items.get(id);
      if (handle !== undefined) {
        table.items.delete(id);
        handle.close();
      }
      return path;
    }
    if (table.items.has(id)) {
      throw conflict(`${path} is a live handle; write null to close it`);
    }
    throw notFound(path);
  }
}

const compareCandidates = (a: string, b: string): number => {
  // The crate's ready set is a BTreeSet of (Kind, id): listeners, conns,
  // sockets in that order, ids numerically.
  const order: Record<string, number> = { listener: 0, conn: 1, socket: 2 };
  const [ka, ia] = a.split("/");
  const [kb, ib] = b.split("/");
  return (order[ka ?? ""] ?? 0) - (order[kb ?? ""] ?? 0) || Number(ia) - Number(ib);
};

// ── The fabric (fabric.rs): MemoryNetwork and Switch ──────────────────

/// The first port handed out for port 0 and for connecting sides.
export const EPHEMERAL_START = 49_152;
const EPHEMERAL_END = 65_535;

/// A name as the switch compares names: lowercase, no trailing dots.
const nameKey = (name: string): string => name.replace(/\.+$/, "").toLowerCase();

class Host {
  readonly interfaces: Map<string, string[]>;
  readonly tcp = new Map<number, Listener>();
  readonly udp = new Map<number, Socket>();
  readonly reserved = new Set<number>();
  nextEphemeral = EPHEMERAL_START;
  scope: string | undefined;
  readonly links = new Map<string, string>();
  readonly ownedNames = new Set<string>();
  /// Which of its ports the host's grant publishes (a listener there reads
  /// `published: true`, as a union's does when its edge side opened).
  published: (port: number) => boolean = () => false;

  constructor(interfaces: Map<string, string[]>) {
    this.interfaces = interfaces;
  }

  reserves(name: string): boolean {
    return this.ownedNames.has(nameKey(name));
  }

  link(name: string): string | undefined {
    const key = nameKey(name);
    for (const [link, peer] of [...this.links].sort(([a], [b]) => compareUtf8(a, b))) {
      if (nameKey(link) === key) return peer;
    }
    return undefined;
  }

  addrs(): string[] {
    const out: string[] = [];
    for (const [name, addrs] of [...this.interfaces].sort(([a], [b]) => compareUtf8(a, b))) {
      if (name !== "lo") out.push(...addrs);
    }
    out.push(...(this.interfaces.get("lo") ?? []));
    return out;
  }

  owns(addr: string): boolean {
    const key = nameKey(addr);
    return isLocalHost(addr) || this.addrs().some((a) => a === addr || nameKey(a) === key);
  }

  ephemeral(taken: (host: Host, port: number) => boolean): number {
    const span = EPHEMERAL_END - EPHEMERAL_START + 1;
    for (let i = 0; i < span; i += 1) {
      const port = this.nextEphemeral;
      this.nextEphemeral = port === EPHEMERAL_END ? EPHEMERAL_START : port + 1;
      if (!taken(this, port)) return port;
    }
    throw limitError("no free ephemeral port");
  }
}

const tcpTaken = (host: Host, port: number): boolean => host.reserved.has(port) || host.tcp.has(port);
const udpTaken = (host: Host, port: number): boolean => host.udp.has(port);

const loopback = (): [string, string[]] => ["lo", ["127.0.0.1", "::1"]];

/// Hosts with ports, linked in-process.
export class Fabric {
  readonly hosts = new Map<string, Host>();
  readonly names = new Map<string, string[]>();
  /// Switch endpoints by `scope\u0000name` → key.
  readonly scoped = new Map<string, string>();
  /// The fabric's topology gate: notified when a listener opens or
  /// closes, or a host joins or leaves (what a page waits on to find a
  /// listener).
  readonly changes = new Changes();

  endpoint(scope: string, name: string): [string, string] | undefined {
    const key = nameKey(name);
    const entries = [...this.scoped].sort(([a], [b]) => compareUtf8(a, b));
    for (const [scoped, hostKey] of entries) {
      const [s, n] = scoped.split("\u0000") as [string, string];
      if (s === scope && nameKey(n) === key) return [hostKey, n];
    }
    return undefined;
  }

  scripted(name: string): string[] | undefined {
    const key = nameKey(name);
    for (const [n, addrs] of [...this.names].sort(([a], [b]) => compareUtf8(a, b))) {
      if (n === name || nameKey(n) === key) return addrs;
    }
    return undefined;
  }

  /// Which host `target` names from `from`, and the address it is reached by.
  locate(from: string, target: string): [string, string] | undefined {
    const here = this.hosts.get(from);
    if (here === undefined) return undefined;
    const lower = target.toLowerCase();
    if (lower === "localhost" || lower.endsWith(".localhost")) return [from, "127.0.0.1"];
    if (here.owns(target)) return [from, target];
    if (here.scope !== undefined) {
      const name = here.link(target) ?? target;
      const found = this.endpoint(here.scope, name);
      if (found !== undefined) return found;
    }
    const addrs = this.scripted(target) ?? [target];
    for (const addr of addrs) {
      if (here.owns(addr)) return [from, addr];
      for (const [key, host] of [...this.hosts].sort(([a], [b]) => compareUtf8(a, b))) {
        if (host.scope === here.scope && host.addrs().includes(addr)) return [key, addr];
      }
    }
    return undefined;
  }

  bindable(host: string, addr: string | undefined): string {
    if (addr === undefined) return "0.0.0.0";
    if (WILDCARD.includes(addr) || (this.hosts.get(host) as Host).owns(addr)) {
      return addr === "localhost" ? "127.0.0.1" : addr;
    }
    throw invalid(`'${addr}' is not a local address`);
  }

  /// The address `host` speaks from when it reached a peer by `reachedBy`.
  hostAddr(host: string, reachedBy: string): string {
    if (isLocalHost(reachedBy)) return reachedBy;
    return (this.hosts.get(host) as Host).addrs()[0] ?? "127.0.0.1";
  }
}

/// One host's view of a fabric.
class FabricBackend implements Backend {
  readonly fabric: Fabric;
  readonly host: string;

  constructor(fabric: Fabric, host: string) {
    this.fabric = fabric;
    this.host = host;
  }

  private here(): Host {
    return this.fabric.hosts.get(this.host) as Host;
  }

  interfaces(): Map_ {
    const host = this.fabric.hosts.get(this.host);
    if (host === undefined) return map([]);
    return map(
      [...host.interfaces].map(([name, addrs]): [string, StoreValue] => [
        name,
        map([
          ["addrs", [...addrs]],
          ["mtu", name === "lo" ? 65_536 : 1_500],
          ["up", true],
        ]),
      ]),
    );
  }

  names(): Map<string, string[]> {
    const names = new Map(this.fabric.names);
    const host = this.fabric.hosts.get(this.host);
    if (host?.scope !== undefined) {
      for (const scoped of this.fabric.scoped.keys()) {
        const [scope, name] = scoped.split("\u0000") as [string, string];
        if (scope === host.scope) names.set(name, [name]);
      }
      for (const [linkName, peer] of host.links) {
        const found = this.fabric.endpoint(host.scope, peer);
        if (found !== undefined) names.set(linkName, [found[1]]);
      }
    }
    names.set("localhost", ["127.0.0.1", "::1"]);
    return new Map([...names].sort(([a], [b]) => compareUtf8(a, b)));
  }

  resolve(name: string): string[] | undefined {
    const names = this.names();
    const key = nameKey(name);
    const exact = names.get(name);
    if (exact !== undefined) return exact;
    for (const [n, addrs] of names) if (nameKey(n) === key) return addrs;
    const here = this.fabric.hosts.get(this.host);
    const scope = here?.scope;
    if (
      isLocalHost(name) ||
      [...this.fabric.hosts.values()].some((host) => host.scope === scope && host.owns(name))
    ) {
      return [name];
    }
    return here?.reserves(name) === true ? [] : undefined;
  }

  links(): string[] {
    const host = this.fabric.hosts.get(this.host);
    return host === undefined ? [] : [...host.links.keys()].sort(compareUtf8);
  }

  listen(request: ListenRequest, backlog: number): Listener {
    const addr = this.fabric.bindable(this.host, request.addr);
    const host = this.here();
    let port = request.port;
    if (port === 0) port = host.ephemeral(tcpTaken);
    else if (tcpTaken(host, port)) throw conflict(`port ${port} is taken`);
    const listener = new Listener(
      endpointText({ host: addr, port }),
      host.published(port),
      backlog,
    );
    host.tcp.set(port, listener);
    listener.onClose(() => {
      const current = this.fabric.hosts.get(this.host);
      if (current?.tcp.get(port) === listener) current.tcp.delete(port);
      this.fabric.changes.notify();
    });
    this.fabric.changes.notify();
    return listener;
  }

  connect(request: ConnectRequest, conn: Conn, limits: Limits): void {
    const located = this.fabric.locate(this.host, request.to.host);
    if (located === undefined) {
      conn.fail(this.here().reserves(request.to.host) ? "refused" : "unreachable");
      return;
    }
    const [target, addr] = located;
    const listener = this.fabric.hosts.get(target)?.tcp.get(request.to.port);
    if (listener === undefined) {
      conn.fail("refused");
      return;
    }
    const localAddr = target === this.host ? addr : this.fabric.hostAddr(this.host, addr);
    let port: number;
    try {
      port = this.here().ephemeral(tcpTaken);
    } catch {
      conn.fail("unreachable");
      return;
    }
    const local = endpointText({ host: localAddr, port });
    const remote = endpointText({ host: addr, port: request.to.port });
    const [ours, theirs] = Duplex.pair(limits.stream_capacity);
    if (listener.offer({ stream: theirs, local: remote, remote: local })) {
      conn.open(ours, local, remote);
    } else {
      theirs.drop();
      ours.drop();
      conn.fail("refused");
    }
  }

  bind(request: BindRequest, limits: Limits): Socket {
    const addr = this.fabric.bindable(this.host, request.addr);
    const host = this.here();
    let port = request.port;
    if (port === 0) port = host.ephemeral(udpTaken);
    else if (udpTaken(host, port)) throw conflict(`udp port ${port} is taken`);
    const fabric = this.fabric;
    const from = this.host;
    const send: Sender = (to, bytes) => {
      const located = fabric.locate(from, to.host);
      if (located === undefined) return;
      const [target, at] = located;
      const fromAddr = target === from ? at : fabric.hostAddr(from, at);
      fabric.hosts.get(target)?.udp.get(to.port)?.deliver({
        from: endpointText({ host: fromAddr, port }),
        bytes: bytes.slice(),
      });
    };
    const socket = new Socket(
      endpointText({ host: addr, port }),
      limits.datagram_queue,
      limits.datagram_bytes,
      send,
    );
    host.udp.set(port, socket);
    socket.onClose(() => {
      const current = this.fabric.hosts.get(this.host);
      if (current?.udp.get(port) === socket) current.udp.delete(port);
    });
    return socket;
  }
}

/// A provider view as a store: `read` never parks, `now` says whether a
/// read would, `wait` parks a `ready` read, `write` answers at once.
export interface NetView {
  now(path: string): Now;
  read(path: string): StoreValue | undefined;
  wait(path: string, signal?: AbortSignal): Promise<StoreValue | undefined>;
  write(path: string, value: StoreValue): string;
  release(): void;
}

/**
 * The in-process reference network (spec 15): one host with a loopback
 * interface, configurable interfaces and a scripted name table.
 */
export class MemoryNetwork implements NetView {
  readonly fabric: Fabric;
  readonly engine: Engine;

  constructor(overrides: Partial<Limits> = {}) {
    this.fabric = new Fabric();
    this.fabric.hosts.set("memory", new Host(new Map([loopback()])));
    this.engine = new Engine(new FabricBackend(this.fabric, "memory"), limits(overrides));
  }

  withInterface(name: string, addrs: string[]): this {
    (this.fabric.hosts.get("memory") as Host).interfaces.set(name, addrs);
    return this;
  }

  withName(name: string, addrs: string[]): this {
    this.fabric.names.set(name, addrs);
    return this;
  }

  now(path: string): Now {
    return this.engine.now(path);
  }
  read(path: string): StoreValue | undefined {
    return this.engine.read(path);
  }
  wait(path: string, signal?: AbortSignal): Promise<StoreValue | undefined> {
    return this.engine.wait(path, signal);
  }
  write(path: string, value: StoreValue): string {
    return this.engine.write(path, value);
  }
  release(): void {
    this.engine.release();
  }
}

/// Whether `name` can name a switch endpoint or a link
/// (`check_endpoint_name`).
export function checkEndpointName(name: string): void {
  checkHost(name);
  if (name.includes(":") || isLocalHost(name) || WILDCARD.includes(name)) {
    throw invalid(`'${name}' cannot name a switch endpoint`);
  }
  if (name.includes("*")) {
    throw invalid(`'${name}' cannot name a switch endpoint: '*' is a pattern, not a name`);
  }
  if (parseIp(name) !== undefined) {
    throw invalid(`'${name}' cannot name a switch endpoint: it is an address`);
  }
}

/// A network shared by a page's blocks, with no sockets: each block's
/// endpoint listens on its own ports and reaches the others by name.
export class Switch {
  readonly fabric: Fabric;
  readonly limits: Limits;

  constructor(overrides: Partial<Limits> = {}) {
    this.fabric = new Fabric();
    this.limits = limits(overrides);
  }

  /// The topology gate (listeners opening and closing, endpoints joining
  /// and leaving).
  get changes(): Changes {
    return this.fabric.changes;
  }

  /// The view for block `name` of scope `scope` (`""`: the top); its key —
  /// `{scope}/{name}`, or `name` at the top — is unique while it lives.
  /// Bounded by `bounds` (the switch's limits by default) and charging
  /// `budget`.
  endpoint(name: string, scope = "", budget?: BufferBudget, bounds?: Limits): SwitchEndpoint {
    const viewLimits = bounds ?? this.limits;
    checkEndpointName(name);
    const key = scope === "" ? name : `${scope}/${name}`;
    if (this.fabric.hosts.has(key) || this.fabric.endpoint(scope, name) !== undefined) {
      throw conflict(`the switch already has an endpoint '${key}'`);
    }
    const host = new Host(new Map([loopback(), ["switch", [name]]]));
    host.scope = scope;
    host.ownedNames.add(nameKey(name));
    this.fabric.hosts.set(key, host);
    this.fabric.scoped.set(`${scope}\u0000${name}`, key);
    const engine = new Engine(
      new FabricBackend(this.fabric, key),
      viewLimits,
      budget ?? new BufferBudget(viewLimits.buffer_bytes),
    );
    this.fabric.changes.notify();
    return new SwitchEndpoint(this, engine, name, key, scope);
  }

  /// The endpoint keys, sorted.
  endpoints(): string[] {
    return [...this.fabric.hosts.keys()].sort(compareUtf8);
  }
}

/// One block's view of a `Switch`.
export class SwitchEndpoint implements NetView {
  readonly engine: Engine;
  readonly name: string;
  readonly key: string;
  readonly scope: string;
  private readonly owner: Switch;
  private dropped = false;

  constructor(owner: Switch, engine: Engine, name: string, key: string, scope: string) {
    this.owner = owner;
    this.engine = engine;
    this.name = name;
    this.key = key;
    this.scope = scope;
  }

  private host(): Host {
    const host = this.owner.fabric.hosts.get(this.key);
    if (host === undefined || this.dropped) throw conflict("the endpoint is gone");
    return host;
  }

  /// Link `name` to the peer `peer` of this endpoint's scope.
  link(name: string, peer: string): void {
    checkEndpointName(name);
    checkEndpointName(peer);
    if (nameKey(name) === nameKey(this.name)) {
      throw invalid(`'${name}' is the endpoint's own name`);
    }
    const host = this.host();
    const key = nameKey(name);
    for (const existing of [...host.links.keys()]) {
      if (nameKey(existing) === key) host.links.delete(existing);
    }
    host.links.set(name, peer);
    host.ownedNames.add(key);
  }

  /// Say which ports are published (reachable from outside the switch).
  publishing(published: (port: number) => boolean): void {
    this.host().published = published;
  }

  /// Mark `names` as the switch's own for this endpoint, live or not.
  reserve(names: string[]): void {
    names.forEach(checkEndpointName);
    const host = this.host();
    for (const name of names) host.ownedNames.add(nameKey(name));
  }

  now(path: string): Now {
    return this.engine.now(path);
  }
  read(path: string): StoreValue | undefined {
    return this.engine.read(path);
  }
  wait(path: string, signal?: AbortSignal): Promise<StoreValue | undefined> {
    return this.engine.wait(path, signal);
  }
  write(path: string, value: StoreValue): string {
    return this.engine.write(path, value);
  }
  release(): void {
    this.engine.release();
  }

  /// Release the view and leave the switch: its key and name are free
  /// again (the crate's drop of the view's last handle).
  drop(): void {
    if (this.dropped) return;
    this.engine.release();
    this.dropped = true;
    const fabric = this.owner.fabric;
    const host = fabric.hosts.get(this.key);
    fabric.hosts.delete(this.key);
    if (host?.scope !== undefined) fabric.scoped.delete(`${host.scope}\u0000${this.name}`);
    fabric.changes.notify();
  }

  /// Offer a connection from outside the switch (the page) to this
  /// endpoint's listener on `port`, as a host client of a published port
  /// arrives: `remote` is the client's address. Answers the client's end,
  /// or `undefined` when nothing listens there or its backlog is full
  /// (the client is refused).
  offer(port: number, remote: string): Duplex | undefined {
    const host = this.owner.fabric.hosts.get(this.key);
    const listener = host?.tcp.get(port);
    if (listener === undefined || this.dropped) return undefined;
    const [ours, theirs] = Duplex.pair(this.engine.limits.stream_capacity);
    const local = endpointText({ host: this.name, port });
    if (!listener.offer({ stream: theirs, local, remote })) {
      ours.drop();
      theirs.drop();
      return undefined;
    }
    return ours;
  }

  /// Whether something listens on `port`.
  listening(port: number): boolean {
    return this.owner.fabric.hosts.get(this.key)?.tcp.has(port) === true;
  }

  /// Whether the switch resolves `name` for this endpoint (a union's
  /// routing test: local hosts and what the switch knows stay here).
  resolves(name: string): boolean {
    return isLocalHost(name) || this.engine.backend.resolve(name) !== undefined;
  }
}
