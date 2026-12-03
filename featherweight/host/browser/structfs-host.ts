// The core-wasm binding, hosted in strict TypeScript
// (isotope/spec/11-core-wasm-binding.md).
//
// This is the whole host side of the Block ABI (with the serializations a
// manifest may declare: plain JSON, CBOR in cbor.ts, Value JSON in
// value-json.ts): two imports in the
// `structfs` module (and their byte-payload forms, `read_bytes` and
// `write_bytes`), result delivery through the guest's `block_alloc`,
// and the typed error taxonomy as negative status codes. No runtime
// dependencies, no tooling — the compiled module runs in a browser or
// in Node as-is, against the same guest binaries wasmtime runs.

import { CBOR, decodeCbor, encodeCbor } from "./cbor.ts";
import { decodeValueJsonBytes, encodeValueJsonBytes, VALUE_JSON } from "./value-json.ts";

/** The spec 11 status codes: `OK`, `ABSENT`, and the typed errors. */
export const status = {
  OK: 0,
  ABSENT: 1,
  /// A `read_bytes` found a value that is not a byte string: the payload is
  /// that value in the declared serialization (spec 11, *Byte payloads*).
  NOT_BYTES: 2,
  /// A `read_bytes` found a value the declared serialization cannot carry: the
  /// payload is that value in Value JSON v1 (spec 11, *Values the
  /// serialization cannot carry*).
  TAGGED: 3,
  NOT_FOUND: -1,
  PERMISSION_DENIED: -2,
  CONFLICT: -3,
  OVERLOADED: -4,
  DEADLINE_EXCEEDED: -5,
  CANCELLED: -6,
  INVALID_PATH: -7,
  RESOURCE_LIMIT: -8,
  OTHER: -9,
  INVALID_ARGUMENT: -10,
} as const;

/** One of the spec 11 status codes in `status`. */
export type Status = (typeof status)[keyof typeof status];

/**
 * The typed detail an error carries across transcripts: its kind label
 * when the status alone is ambiguous, and the structured fields the native
 * runtime records beside it.
 */
export interface ErrorDetail {
  kind?: string;
  path?: string;
  component?: string;
  position?: number;
  codec?: { kind: string; [field: string]: unknown };
}

/**
 * A store error carrying a spec 11 status code (`code`, one of `status`)
 * and its typed `detail`; every refusal the host answers is one.
 */
export class StoreError extends Error {
  readonly code: Status;
  readonly detail: ErrorDetail;

  constructor(code: Status, message: string, detail: ErrorDetail = {}) {
    super(message);
    this.code = code;
    this.detail = detail;
  }
}

// The StructFS component grammar (the `structfs-path-validation` crate):
// a numeric string, or a UAX#31 identifier — XID_Start then XID_Continue,
// or an underscore followed by at least one XID_Continue.
const component = /^(?:[0-9]+|\p{XID_Start}\p{XID_Continue}*|_\p{XID_Continue}+)$/u;

/// Validate and normalize a guest path as the native binding does: empty
/// components are dropped, and an invalid component is status -7 before
/// any store sees the operation.
export function parsePath(text: string): string {
  const components = text.split("/").filter((part) => part !== "");
  components.forEach((part, position) => {
    if (!component.test(part)) {
      throw new StoreError(
        status.INVALID_PATH,
        `invalid path component '${part}' at position ${position}`,
        { kind: "invalid_path", component: part, position },
      );
    }
  });
  return components.join("/");
}

/**
 * A pre-serialized JSON payload: lets a store deliver values (like
 * nanosecond timestamps) that JSON.stringify would mangle.
 */
export class RawJson {
  readonly text: string;

  constructor(text: string) {
    this.text = text;
  }
}

/**
 * A float that must stay a float: JSON text like `1.0` or `1e21` decodes
 * to one, so it renders back as a float (`1.0`), never as the integer a
 * bare JS number with the same value would render as (`1`). The native
 * runtime's Value keeps the same distinction (Float vs Integer).
 */
export class JsonFloat {
  readonly value: number;

  constructor(value: number) {
    this.value = value;
  }

  toJSON(): number {
    return this.value;
  }
}

/**
 * A JSON-shaped value as stores speak it. `RawJson` may stand in for
 * a value whose exact rendering matters, `JsonFloat` for a float whose
 * float-ness matters, and a `Uint8Array` for a byte string; `undefined`
 * from a read means the path is absent.
 */
export type StoreValue = unknown;

/// The canonical rendering of a finite float — exactly what serde_json
/// (ryu) writes for an f64, as spec 12 pins it: the shortest digits that
/// round-trip; positional with a `.0` when the decimal point falls within
/// the first 16 digits (`1.0`, `1000000000000000.0`, `0.1`), `0.0…` down
/// to 1e-5 (`0.00001`), otherwise scientific with a bare exponent (`1e21`,
/// `1.2345678901234568e20`, `1e-7`, `5e-324`); `-0.0` keeps its sign.
/// Non-finite floats have no JSON form and render as `null`, as serde_json
/// renders them.
export function floatText(x: number): string {
  if (!Number.isFinite(x)) return "null";
  if (x === 0) return Object.is(x, -0) ? "-0.0" : "0.0";
  const sign = x < 0 ? "-" : "";
  // String(x) gives the shortest round-tripping digits (closest on ties),
  // the same digits ryu chooses; only the layout differs.
  const [mantissa = "", exponent] = String(Math.abs(x)).split("e");
  const dot = mantissa.indexOf(".");
  const fraction = dot < 0 ? "" : mantissa.slice(dot + 1);
  let digits = (dot < 0 ? mantissa : mantissa.slice(0, dot)) + fraction;
  let k = Number(exponent ?? 0) - fraction.length;
  digits = digits.replace(/^0+/, "");
  const trailing = digits.length - digits.replace(/0+$/, "").length;
  digits = digits.slice(0, digits.length - trailing);
  k += trailing;
  const length = digits.length;
  const kk = length + k;
  if (k >= 0 && kk <= 16) return `${sign}${digits}${"0".repeat(k)}.0`;
  if (kk > 0 && kk <= 16) {
    return `${sign}${digits.slice(0, kk)}.${digits.slice(kk)}`;
  }
  if (kk > -5 && kk <= 0) return `${sign}0.${"0".repeat(-kk)}${digits}`;
  if (length === 1) return `${sign}${digits}e${kk - 1}`;
  return `${sign}${digits[0]}.${digits.slice(1)}e${kk - 1}`;
}

/// A JS number as the native Value it stands for: a safe integer is an
/// integer (`-0` is `0`); anything else finite is a float.
function numberText(x: number): string {
  if (Number.isSafeInteger(x)) return String(x === 0 ? 0 : x);
  return floatText(x);
}

/**
 * The store the binding host drives: paths as strings, JSON-shaped
 * values. Either operation may throw `StoreError` to cross a typed
 * error to the guest.
 */
export interface HostStore {
  read(path: string): StoreValue | undefined;
  write(path: string, value: StoreValue): string;
}

/// Order two strings by their UTF-8 bytes — the order Rust's
/// `BTreeMap<String, _>` keeps. UTF-8 byte order is code point order,
/// which UTF-16 `<` is not once astral characters meet U+E000..U+FFFF.
export function compareUtf8(a: string, b: string): number {
  const left = a[Symbol.iterator]();
  const right = b[Symbol.iterator]();
  for (;;) {
    const x = left.next();
    const y = right.next();
    if (x.done === true) return y.done === true ? 0 : -1;
    if (y.done === true) return 1;
    const cx = x.value.codePointAt(0) ?? 0;
    const cy = y.value.codePointAt(0) ?? 0;
    if (cx !== cy) return cx < cy ? -1 : 1;
  }
}

/**
 * Canonical JSON text for a store value — the rendering the native
 * runtime's serde_json gives the same value: object keys sorted
 * recursively in UTF-8 byte order (BTreeMap order), arrays in order,
 * no whitespace, `RawJson` spliced verbatim wherever it appears.
 * Object members whose value is `undefined` (or a function) are
 * skipped, as JSON.stringify skips them.
 */
export function canonicalText(value: StoreValue): string {
  if (value instanceof RawJson) return value.text;
  if (value instanceof JsonFloat) return floatText(value.value);
  if (typeof value === "number") return numberText(value);
  // Bytes render as serde renders a byte string: an array of numbers.
  if (value instanceof Uint8Array) return `[${Array.from(value).join(",")}]`;
  if (value === null || typeof value !== "object") {
    // Scalars render as JSON.stringify renders them (non-finite numbers
    // as null); undefined at the top level renders as null.
    return JSON.stringify(value) ?? "null";
  }
  const withJson = value as { toJSON?: () => unknown };
  if (typeof withJson.toJSON === "function") {
    return canonicalText(withJson.toJSON());
  }
  if (Array.isArray(value)) {
    return `[${value
      .map((item: unknown) =>
        item === undefined || typeof item === "function"
          ? "null"
          : canonicalText(item),
      )
      .join(",")}]`;
  }
  const members = Object.entries(value as Record<string, unknown>)
    .filter(([, member]) => member !== undefined && typeof member !== "function")
    .sort(([a], [b]) => compareUtf8(a, b))
    .map(([key, member]) => `${JSON.stringify(key)}:${canonicalText(member)}`);
  return `{${members.join(",")}}`;
}

/// Renders a store value as the JSON text the guest receives — the
/// canonical rendering, so maps cross in the native host's key order.
export function valueText(value: StoreValue): string {
  return canonicalText(value);
}

/// A codec failure typed as the native binding types it: kind `codec`,
/// status -9 (-8 for a resource limit), the native display text, and the
/// portable codec diagnostic beside it.
export function codecError(
  operation: "decode" | "encode",
  kind: string,
  reason: string,
  format = "application/json",
): StoreError {
  return new StoreError(
    kind === "resource_limit" ? status.RESOURCE_LIMIT : status.OTHER,
    `${operation} failed for format ${format}: ${reason}`,
    {
      kind: "codec",
      codec: { kind, operation, format, message: reason },
    },
  );
}

/// The JSON text a guest receives for a value (its manifest-declared
/// `application/json`): the canonical rendering — except that plain JSON
/// has no byte strings and no non-finite floats, so those fail to encode
/// as they do natively (codec `unsupported_value`).
export function wireText(value: StoreValue): string {
  const check = (item: unknown): void => {
    if (item instanceof Uint8Array) {
      throw codecError("encode", "unsupported_value", "a byte string has no plain JSON form");
    }
    const n = item instanceof JsonFloat ? item.value : item;
    if (typeof n === "number" && !Number.isFinite(n)) {
      throw codecError("encode", "unsupported_value", "a non-finite float has no JSON form");
    }
    if (Array.isArray(item)) item.forEach(check);
    else if (item !== null && typeof item === "object" && !(item instanceof RawJson)) {
      Object.values(item).forEach(check);
    }
  };
  check(value);
  return canonicalText(value);
}

/// Decode a guest write payload (UTF-8 JSON) as the native JSON codec
/// does: a number with `.`, `e` or `E` is a float (kept as [`JsonFloat`],
/// so `1.0` stays a float) and must be finite; any other number is an
/// integer in the i64/u64 range (kept exact as [`RawJson`] past 2^53).
/// Anything else is a codec failure with the native message: `syntax` for
/// malformed text, `out_of_range` for a number no Value can hold.
export function decodePayload(data: Uint8Array): StoreValue {
  const text = decoder.decode(data);
  let outOfRange = false;
  let parsed: unknown;
  try {
    parsed = JSON.parse(
      text,
      (_key, value: unknown, context?: { source?: string }) => {
        if (typeof value !== "number") return value;
        const source = context?.source ?? String(value);
        if (/[.eE]/.test(source)) {
          if (!Number.isFinite(value)) outOfRange = true;
          return new JsonFloat(value);
        }
        const exact = BigInt(source);
        if (exact < -(2n ** 63n) || exact >= 2n ** 64n) outOfRange = true;
        return Number.isSafeInteger(value) && String(value) === source
          ? value
          : new RawJson(exact.toString());
      },
    ) as unknown;
  } catch {
    // The native codec's diagnostic names the failure class, not the
    // parser's position text: one message per class, on both hosts.
    throw codecError("decode", "syntax", "Syntax");
  }
  // Rules JSON.parse does not enforce but the native codec does: no
  // object repeats a key, and no string (or key) holds a lone surrogate.
  const problem = strictnessProblem(text);
  if (problem !== undefined) throw codecError("decode", problem.kind, problem.message);
  if (outOfRange) throw codecError("decode", "out_of_range", OUT_OF_RANGE);
  return parsed;
}

/// The plain JSON serialization (`structfs-json/1`), a manifest's default.
const PLAIN_JSON = "application/json";

/// The FlexBuffers serialization, which the native runtime speaks and
/// this host does not.
const FLEXBUFFERS = "application/x-flexbuffers";

/**
 * The serializations a guest's manifest may declare in this host: plain
 * JSON, StructFS CBOR v1 and StructFS Value JSON v1. The native runtime
 * also speaks `application/x-flexbuffers`; this host refuses it at load.
 */
// (Spelled out, not `CBOR`/`VALUE_JSON`: those modules import this one,
// so their bindings may not be initialized while this module evaluates.)
export const SERIALIZATIONS: readonly string[] = [
  PLAIN_JSON,
  "application/cbor",
  "application/vnd.structfs.value+json;version=1",
];

/// One serialization's codec, as the binding speaks it.
interface WireCodec {
  serialization: string;
  encode(value: StoreValue): Uint8Array;
  decode(bytes: Uint8Array): StoreValue;
}

/**
 * The codec for a declared serialization, or a typed `invalid_argument`
 * naming the ones this host speaks — never plain JSON in its place, which
 * would answer the guest in a form it cannot read.
 */
export function codecFor(serialization: string): WireCodec {
  switch (serialization) {
    case PLAIN_JSON:
      return { serialization, encode: (value) => encoder.encode(wireText(value)), decode: decodePayload };
    case CBOR:
      return { serialization, encode: encodeCbor, decode: decodeCbor };
    case VALUE_JSON:
      return { serialization, encode: (value) => encodeValueJsonBytes(value), decode: (bytes) => decodeValueJsonBytes(bytes) };
    default: {
      const native = serialization === FLEXBUFFERS ? " (the native runtime speaks it; this host does not)" : "";
      throw new StoreError(
        status.INVALID_ARGUMENT,
        `unsupported serialization '${serialization}'${native}; this host speaks ${SERIALIZATIONS.join(", ")}`,
        { kind: "invalid_argument" },
      );
    }
  }
}

/// A high surrogate not followed by a low one, or a low one not preceded
/// by a high one.
const LONE_SURROGATE = /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/;

/// Scan already-valid JSON text for what the native codec refuses beyond
/// JSON syntax, in document order: a repeated key in one object
/// (`duplicate_key`) or a lone surrogate in a string (`invalid_unicode`).
function strictnessProblem(text: string): { kind: string; message: string } | undefined {
  // One frame per open container: an object's keys so far and whether
  // its next string is a key; an array has no keys.
  const frames: { keys?: Set<string>; expectingKey: boolean }[] = [];
  for (let i = 0; i < text.length; i += 1) {
    const c = text[i];
    const top = frames[frames.length - 1];
    if (c === "{") frames.push({ keys: new Set(), expectingKey: true });
    else if (c === "[") frames.push({ expectingKey: false });
    else if (c === "}" || c === "]") frames.pop();
    else if (c === "," && top?.keys !== undefined) top.expectingKey = true;
    else if (c === '"') {
      let end = i + 1;
      while (text[end] !== '"') end += text[end] === "\\" ? 2 : 1;
      const value = JSON.parse(text.slice(i, end + 1)) as string;
      if (LONE_SURROGATE.test(value)) {
        return { kind: "invalid_unicode", message: "InvalidUnicode" };
      }
      if (top?.keys !== undefined && top.expectingKey) {
        if (top.keys.has(value)) return { kind: "duplicate_key", message: "DuplicateKey" };
        top.keys.add(value);
        top.expectingKey = false;
      }
      i = end;
    }
  }
  return undefined;
}

/// The native JSON codec's out-of-range diagnostic text, verbatim (the
/// parity fixture holds the two hosts to it).
const OUT_OF_RANGE = "OutOfRange";

/// The payload a failed operation delivers to the guest: the error's
/// message as plain UTF-8 text, or — for codec failures — the native
/// diagnostic envelope `{"codec":…,"message":…,"structfs_error":1}`
/// (canonical key order, as the native host renders it).
export function failurePayload(error: unknown): Uint8Array {
  let message = error instanceof Error ? error.message : String(error);
  // A typed not-found or no-route carries its path, not a message (as
  // natively): the guest reads the native rendering.
  if (error instanceof StoreError && message === "" && error.detail.kind === "not_found") {
    message = `not found: ${error.detail.path ?? ""}`;
  }
  if (error instanceof StoreError && message === "" && error.detail.kind === "no_route") {
    message = `no route to ${error.detail.path ?? ""}`;
  }
  if (error instanceof StoreError && error.detail.codec !== undefined) {
    return encoder.encode(
      canonicalText({ structfs_error: 1, message, codec: error.detail.codec }),
    );
  }
  return encoder.encode(message);
}

interface GuestExports {
  memory: WebAssembly.Memory;
  block_alloc(len: number): number;
  manifest(retPtr: number): number;
  run(): number;
  /// Spec 16: a turn-driven module's `turn(budget: i64) -> i32` (driven
  /// by turns.ts instead of `run`), and its running count.
  turn?: (budget: bigint) => number;
  turn_stamp?: { value: unknown };
}

/** A guest's manifest (spec 11): its serialization, memory and turns. */
export interface GuestManifest {
  name?: string;
  serialization?: string;
  /// The declared linear memory (spec 11, *Declared memory*).
  memory?: unknown;
  [key: string]: unknown;
}

/** An instantiated core-binding guest (`instantiate`): its manifest and entry points. */
export interface Guest {
  manifest(): GuestManifest;
  /// The manifest's JSON text, as the last `manifest()` read it (spec 16:
  /// a repeated unit name is found in the text, not the parsed value).
  manifestText(): string | undefined;
  /// The guest's linear memory once instantiated, in bytes: read after
  /// `WebAssembly.instantiate` returned, so its `start` function's growth
  /// is included (as natively), before `manifest` or a turn runs.
  initialBytes: number;
  run(): number;
  exports: GuestExports;
  /// Whether the module exports `turn` (spec 16): it is then driven in
  /// turns (turns.ts `driveTurns`), never through `run`.
  exportsTurn: boolean;
  /// Call `turn(budget)`: its result.
  turn(budget: bigint): number;
  /// Call `turn_limit(unit, budget)` (spec 16, *The export*), when the
  /// module exports it.
  turnLimit?(unit: number, budget: bigint): void;
  /// The `turn_stamp` global now (spec 16, *The stamp*), when the module
  /// exports it: what stamps each transcript entry and turned line.
  stamp(): bigint | undefined;
  /// The module's exported globals, by export name (spec 16: a checkpoint
  /// holds the mutable ones).
  globals(): Map<string, WebAssembly.Global>;
  /// The memory pages this host wrote into since the last call — reply
  /// payloads and ret records (spec 16, *Incremental capture and the
  /// trusted hint*: pages the guest could not have tracked) — now
  /// forgotten.
  takeHostWritten(): Set<number>;
  /// An observation turn begins (spec 16, *The observation arena*): every
  /// import's ret record and every `block_alloc` result must lie in
  /// `arena` (`[start, end)` bytes; empty without one), an import outside
  /// it refused `permission_denied` (its answer not delivered); the
  /// host's writes are kept by byte range, apart from `takeHostWritten`.
  beginObserving(arena: [number, number]): void;
  /// The observation turn ended: the byte ranges the host wrote in it.
  endObserving(): [number, number][];
}

const encoder = new TextEncoder();
const decoder = new TextDecoder();

/// The most one transfer across the binding may carry, either way (the
/// native host's cap): more breaks the guest contract.
export const MAX_TRANSFER_BYTES = 64 * 1024 * 1024;

/// The default memory ceiling (spec 11, *Declared memory*): 4 GiB, the
/// whole wasm32 address space.
export const DEFAULT_MEMORY_CEILING = 4 * 1024 * 1024 * 1024;

/** How `instantiate` admits a guest (its declared memory's ceiling). */
export interface InstantiateOptions {
  /// The most linear memory a guest's manifest may declare
  /// (`memory.max`); a need above it is refused when the manifest is read.
  memoryCeiling?: number;
  /// The serialization the Block's definition declares (an assembly's
  /// `serialization`, `application/json` by default): what a manifest
  /// naming none speaks, as natively.
  serialization?: string;
}

/// A wasm `i32` address or length, as the unsigned `u32` spec 11 reads.
export function unsigned(value: number): number {
  return value >>> 0;
}

/**
 * A guest broke the binding's contract (spec 11): the host traps the
 * call — it propagates out of the import — rather than answer it.
 */
export class GuestContractError extends Error {}

/// The linear memory a manifest declares (`memory.max`, bytes), checked
/// against `ceiling` and the guest's current (initial) memory as the
/// native host checks it: a typed `resource_limit` naming both numbers
/// when it does not fit. A browser cannot cap a guest-defined memory's
/// growth, so this is admission only.
export function admitDeclaredMemory(
  manifest: GuestManifest,
  ceiling: number,
  initialBytes: number,
): number | undefined {
  const memory = manifest.memory;
  if (memory === undefined) {
    return undefined;
  }
  if (memory === null || typeof memory !== "object" || Array.isArray(memory)) {
    throw new Error("manifest error: `memory` must be an object");
  }
  const max = (memory as { max?: unknown }).max;
  if (max === undefined) {
    return undefined;
  }
  if (typeof max !== "number" || !Number.isSafeInteger(max) || max <= 0) {
    throw new Error(
      `manifest error: \`memory.max\` must be a positive integer of bytes, not ${JSON.stringify(max)}`,
    );
  }
  if (max > ceiling) {
    throw new StoreError(
      status.RESOURCE_LIMIT,
      `the block declares ${max} bytes of linear memory; the ceiling is ${ceiling} bytes`,
    );
  }
  if (initialBytes > max) {
    throw new StoreError(
      status.RESOURCE_LIMIT,
      `the block's initial linear memory is ${initialBytes} bytes; it is admitted ${max} bytes`,
    );
  }
  return max;
}

/**
 * Instantiate a core-binding guest over a store.
 *
 * Both calls are synchronous, as the ABI is; a store whose mailbox
 * read parks (Atomics.wait) makes run() a resident server — see
 * `WorkerHost`.
 */
export async function instantiate(
  wasmBytes: BufferSource | WebAssembly.Module,
  store: HostStore,
  options: InstantiateOptions = {},
): Promise<Guest> {
  const memoryCeiling = options.memoryCeiling ?? DEFAULT_MEMORY_CEILING;
  const declaredSerialization = options.serialization ?? PLAIN_JSON;
  let exports: GuestExports;

  // Views into guest memory are never cached: block_alloc may grow the
  // memory, detaching earlier ArrayBuffers.
  // Every pointer and length crossing the binding is a u32 (spec 11); JS
  // receives an i32 at or above 2 GiB as a negative number.
  // A range the guest names is checked as natively: a transfer over the
  // cap, or a range outside its memory, breaks the guest contract (a trap).
  const checkedRange = (ptr: number, len: number): [number, number] => {
    const at = unsigned(ptr);
    const n = unsigned(len);
    if (n > MAX_TRANSFER_BYTES) throw new GuestContractError("guest transfer exceeds 64 MiB limit");
    if (at + n > exports.memory.buffer.byteLength) {
      throw new GuestContractError("guest memory range out of bounds");
    }
    return [at, n];
  };
  const guestBytes = (ptr: number, len: number): Uint8Array => {
    const [at, n] = checkedRange(ptr, len);
    return new Uint8Array(exports.memory.buffer, at, n).slice();
  };

  // block_alloc, as an unsigned address (an i32 above 2 GiB is negative
  // in JS); 0 is a guest-contract violation (spec 11): trap, never write
  // through it.
  const alloc = (len: number): number => {
    const ptr = unsigned(exports.block_alloc(len));
    if (ptr === 0) {
      throw new GuestContractError(`guest block_alloc returned 0 for ${len} bytes`);
    }
    return ptr;
  };

  // Deliver a payload per the binding: allocate via block_alloc, copy,
  // fill the ret record ({ptr, len}, little-endian u32s).
  // The pages host writes land in (spec 16): a checkpoint's capture
  // hashes them whatever the guest's own tracking says.
  let hostWritten = new Set<number>();
  // An observation turn's arena and the host's writes in it (spec 16).
  let observing: { arena: [number, number]; wrote: [number, number][] } | undefined;
  const inArena = (at: number, len: number): boolean =>
    observing === undefined || (at >= observing.arena[0] && at + len <= observing.arena[1]);
  const wrote = (ptr: number, len: number): void => {
    if (len <= 0) return;
    if (observing !== undefined) {
      observing.wrote.push([ptr, ptr + len]);
      return;
    }
    const first = Math.floor(ptr / 65536);
    const last = Math.floor((ptr + len - 1) / 65536);
    for (let page = first; page <= last; page += 1) hostWritten.add(page);
  };
  /// Deliver `bytes`: whether it was (in an observation turn, an answer
  /// `block_alloc` placed outside the arena is not: the ret record, inside
  /// it, reads empty).
  const deliver = (retPtr: number, bytes: Uint8Array): boolean => {
    // In native order: the ret record's range, the payload's size, then
    // the buffer block_alloc hands back — each a trap when it is wrong.
    checkedRange(retPtr, 8);
    if (bytes.length > MAX_TRANSFER_BYTES) {
      throw new GuestContractError("guest transfer exceeds 64 MiB limit");
    }
    let ptr = 0;
    let delivered = true;
    if (bytes.length > 0) {
      ptr = alloc(bytes.length);
      if (inArena(ptr, bytes.length)) {
        checkedRange(ptr, bytes.length);
        new Uint8Array(exports.memory.buffer, ptr, bytes.length).set(bytes);
        wrote(ptr, bytes.length);
      } else {
        ptr = 0;
        delivered = false;
      }
    }
    const view = new DataView(exports.memory.buffer);
    view.setUint32(unsigned(retPtr), ptr, true);
    view.setUint32(unsigned(retPtr) + 4, delivered ? bytes.length : 0, true);
    wrote(unsigned(retPtr), 8);
    return delivered;
  };

  const fail = (retPtr: number, error: unknown): number => {
    if (error instanceof GuestContractError) {
      throw error;
    }
    if (!deliver(retPtr, failurePayload(error))) return status.PERMISSION_DENIED;
    return error instanceof StoreError ? error.code : status.OTHER;
  };

  // The guest's declared serialization (spec 11), selected when its
  // manifest is read — as the native loader selects the codec before the
  // store bridge exists: plain JSON, StructFS CBOR v1, or the tagged
  // Value JSON profile (the last two carry byte strings, so a networked
  // guest can read `rx`).
  let codec: WireCodec = codecFor(PLAIN_JSON);
  /// `value` in the declared serialization, status `ok`. For `read_bytes`
  /// (`fallback`), a value that serialization cannot carry (plain JSON and
  /// a byte string or a non-finite float: `unsupported_value`) crosses in
  /// Value JSON v1 with status TAGGED, so the one read's answer is never
  /// dropped for a codec error (spec 11, *Values the serialization cannot
  /// carry*); a plain `read` keeps v1's answer, the codec error.
  const answer = (value: StoreValue, ok: Status, fallback: boolean): [Uint8Array, Status] => {
    try {
      return [codec.encode(value), ok];
    } catch (error) {
      if (
        fallback &&
        codec.serialization !== VALUE_JSON &&
        error instanceof StoreError &&
        error.detail.codec?.kind === "unsupported_value"
      ) {
        return [encodeValueJsonBytes(value), status.TAGGED];
      }
      throw error;
    }
  };
  const payload = (data: Uint8Array): StoreValue => codec.decode(data);

  // `read` answers in the declared serialization; `read_bytes` (`bytes`)
  // answers a byte string as its bytes and anything else in the declared
  // serialization with status NOT_BYTES (spec 11, *Byte payloads*).
  const read = (pathPtr: number, pathLen: number, retPtr: number, bytes: boolean): number => {
    // In an observation turn a ret record outside the arena is refused
    // before the read is dispatched: nothing is written.
    if (!inArena(unsigned(retPtr), 8)) return status.PERMISSION_DENIED;
    const raw = decoder.decode(guestBytes(pathPtr, pathLen));
    try {
      const value = store.read(parsePath(raw));
      if (value === undefined) {
        deliver(retPtr, new Uint8Array(0));
        return status.ABSENT;
      }
      if (bytes && value instanceof Uint8Array) {
        return deliver(retPtr, value) ? status.OK : status.PERMISSION_DENIED;
      }
      const [encoded, code] = answer(value, bytes ? status.NOT_BYTES : status.OK, bytes);
      return deliver(retPtr, encoded) ? code : status.PERMISSION_DENIED;
    } catch (error) {
      return fail(retPtr, error);
    }
  };
  // `write` decodes the payload in the declared serialization;
  // `write_bytes` (`bytes`) takes it as the byte string it is.
  const write = (
    pathPtr: number,
    pathLen: number,
    dataPtr: number,
    dataLen: number,
    retPtr: number,
    bytes: boolean,
  ): number => {
    if (!inArena(unsigned(retPtr), 8)) return status.PERMISSION_DENIED;
    const raw = decoder.decode(guestBytes(pathPtr, pathLen));
    // The path first, as natively: an invalid one is answered (-7) and
    // the data never read.
    let path: string;
    try {
      path = parsePath(raw);
    } catch (error) {
      return fail(retPtr, error);
    }
    const data = guestBytes(dataPtr, dataLen);
    try {
      const value = bytes ? data : payload(data);
      const resultPath = store.write(path, value);
      return deliver(retPtr, encoder.encode(resultPath)) ? status.OK : status.PERMISSION_DENIED;
    } catch (error) {
      return fail(retPtr, error);
    }
  };

  const imports: WebAssembly.Imports = {
    structfs: {
      read: (pathPtr: number, pathLen: number, retPtr: number): number =>
        read(pathPtr, pathLen, retPtr, false),
      read_bytes: (pathPtr: number, pathLen: number, retPtr: number): number =>
        read(pathPtr, pathLen, retPtr, true),
      write: (pathPtr: number, pathLen: number, dataPtr: number, dataLen: number, retPtr: number): number =>
        write(pathPtr, pathLen, dataPtr, dataLen, retPtr, false),
      write_bytes: (pathPtr: number, pathLen: number, dataPtr: number, dataLen: number, retPtr: number): number =>
        write(pathPtr, pathLen, dataPtr, dataLen, retPtr, true),
    },
  };

  // A module compiled already (one artifact's many instances) is
  // instantiated as it is; bytes are compiled first.
  const instance =
    wasmBytes instanceof WebAssembly.Module
      ? await WebAssembly.instantiate(wasmBytes as WebAssembly.Module, imports)
      : (await WebAssembly.instantiate(wasmBytes as BufferSource, imports)).instance;
  exports = instance.exports as unknown as GuestExports;
  const globals = (): Map<string, WebAssembly.Global> => {
    const found = new Map<string, WebAssembly.Global>();
    for (const [name, value] of Object.entries(instance.exports)) {
      if (value instanceof WebAssembly.Global) found.set(name, value);
    }
    return found;
  };
  const takeHostWritten = (): Set<number> => {
    const taken = hostWritten;
    hostWritten = new Set();
    return taken;
  };
  const beginObserving = (arena: [number, number]): void => {
    observing = { arena, wrote: [] };
  };
  const endObserving = (): [number, number][] => {
    const ended = observing?.wrote ?? [];
    observing = undefined;
    return ended;
  };

  // The guest's memory before it runs: its size once instantiated (its
  // `start` function, if any, has run).
  const initialBytes = exports.memory.buffer.byteLength;

  /// Retrieve the guest's manifest (spec 01), parsed, and admit the
  /// memory it declares against this host's ceiling (spec 11).
  const manifest = (): GuestManifest => {
    const retPtr = alloc(8);
    const code = exports.manifest(retPtr);
    wrote(retPtr, 8);
    if (code !== status.OK) {
      throw new Error(`guest manifest returned status ${code}`);
    }
    const view = new DataView(exports.memory.buffer);
    const ptr = view.getUint32(retPtr, true);
    const len = view.getUint32(retPtr + 4, true);
    manifestSource = decoder.decode(guestBytes(ptr, len));
    const parsed = JSON.parse(manifestSource) as GuestManifest;
    admitDeclaredMemory(parsed, memoryCeiling, initialBytes);
    // As natively (`wasm_format`), a manifest that names no serialization
    // (or not as a string) speaks the one its definition declares (plain
    // JSON by default); one this host does not speak is refused.
    codec = codecFor(typeof parsed.serialization === "string" ? parsed.serialization : declaredSerialization);
    return parsed;
  };
  let manifestSource: string | undefined;

  /// The block's main; returns the guest's exit code.
  const run = (): number => exports.run();

  const exportsTurn = typeof exports.turn === "function";
  const turn = (budget: bigint): number => {
    if (exports.turn === undefined) throw new Error("the module does not export `turn`");
    return exports.turn(BigInt.asIntN(64, budget));
  };
  const limit = (exports as unknown as Record<string, unknown>)["turn_limit"];
  const turnLimit =
    typeof limit === "function"
      ? (unit: number, budget: bigint): void => {
          (limit as (unit: number, budget: bigint) => void)(unit, BigInt.asIntN(64, budget));
        }
      : undefined;
  // A stamp is the guest's i64 global; a negative one is no stamp, as
  // natively.
  const stampGlobal = exports.turn_stamp;
  const stamp = (): bigint | undefined => {
    const value = stampGlobal?.value;
    return typeof value === "bigint" && value >= 0n ? value : undefined;
  };

  const guest: Guest = {
    manifest,
    manifestText: () => manifestSource,
    initialBytes,
    run,
    exports,
    exportsTurn,
    turn,
    stamp,
    globals,
    takeHostWritten,
    beginObserving,
    endObserving,
  };
  if (turnLimit !== undefined) guest.turnLimit = turnLimit;
  return guest;
}
