// StructFS Value JSON v1 — the tagged JSON profile
// (docs/specs/structfs-value-v1.md §4; `structfs-value-json/1`).
//
// The lossless JSON form of a Value: every node tagged, so byte strings,
// exact 64-bit integers and float bit patterns survive. It is what a guest
// that declares `application/vnd.structfs.value+json;version=1` speaks
// (the native runtime's `Format::VALUE_JSON`), what `fw --record` writes
// on every transcript line, and what the browser host's network channel
// carries between the main thread and a guest's worker.
//
// The encoder emits exactly `C1(value)` (§4.4) — the bytes the native
// encoder (`structfs-serde-store`'s json_profile) emits for the same
// Value: map keys in UTF-8 byte order, integers as decimal strings,
// floats as their 16 lowercase hex bit digits (NaN normalized), bytes as
// canonical base64, strings escaping only `"`, `\` and U+0000..U+001F.
// The decoder refuses what the native decoder refuses, with the same
// codec failure kinds.

import {
  codecError,
  compareUtf8,
  decodePayload,
  JsonFloat,
  RawJson,
  StoreError,
  type StoreValue,
} from "./structfs-host.ts";

/**
 * The media type a guest declares for StructFS Value JSON v1 (the native
 * `Format::VALUE_JSON`).
 */
export const VALUE_JSON = "application/vnd.structfs.value+json;version=1";

const encoder = new TextEncoder();
const decoder = new TextDecoder("utf-8", { fatal: true });

const I64_MIN = -(2n ** 63n);
const U64_MAX = 2n ** 64n - 1n;

/// A string in the canonical spelling: `"` and `\` escaped, U+0000..U+001F
/// as `\u00xx` (lowercase), everything else as itself. A lone surrogate has
/// no UTF-8 form, so no Value holds one.
function quote(text: string, format: string): string {
  if (/[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/.test(text)) {
    throw codecError("encode", "invalid_unicode", "InvalidUnicode", format);
  }
  let out = '"';
  for (const c of text) {
    const code = c.codePointAt(0) ?? 0;
    if (c === '"') out += '\\"';
    else if (c === "\\") out += "\\\\";
    else if (code < 0x20) out += `\\u${code.toString(16).padStart(4, "0")}`;
    else out += c;
  }
  return `${out}"`;
}

/// The 16 hex digits of a float's binary64 bits, NaN normalized.
function floatBits(x: number): string {
  if (Number.isNaN(x)) return "7ff8000000000000";
  const view = new DataView(new ArrayBuffer(8));
  view.setFloat64(0, x);
  return view.getBigUint64(0).toString(16).padStart(16, "0");
}

function fromBits(bits: string): number {
  const view = new DataView(new ArrayBuffer(8));
  view.setBigUint64(0, BigInt(`0x${bits}`));
  return view.getFloat64(0);
}

/// Bytes as canonical base64 (RFC 4648 §4, padded).
export function base64(bytes: Uint8Array): string {
  let binary = "";
  for (let i = 0; i < bytes.length; i += 0x8000) {
    binary += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  }
  return btoa(binary);
}

/// Decode canonical base64, or `undefined` for anything else (URL-safe
/// letters, missing or extra padding, nonzero pad bits, whitespace).
export function fromBase64(text: string): Uint8Array | undefined {
  const n = text.length;
  if (n % 4 !== 0) return undefined;
  // One pass, in linear time (a guest's 64 KiB writes cross here): `=`
  // only as the last one or two characters, and the pad bits zero — so
  // the text is exactly what `base64` would write for the bytes.
  const pad = n > 0 && text.charCodeAt(n - 1) === 0x3d ? (text.charCodeAt(n - 2) === 0x3d ? 2 : 1) : 0;
  const out = new Uint8Array((n / 4) * 3 - pad);
  const digit = (i: number): number => {
    const code = text.charCodeAt(i);
    return code < 128 ? (BASE64_DIGITS[code] ?? -1) : -1;
  };
  let o = 0;
  for (let i = 0; i < n; i += 4) {
    const last = i + 4 === n;
    const a = digit(i);
    const b = digit(i + 1);
    const c = last && pad === 2 ? 0 : digit(i + 2);
    const d = last && pad >= 1 ? 0 : digit(i + 3);
    if ((a | b | c | d) < 0) return undefined;
    if (last && pad === 2 && (b & 0x0f) !== 0) return undefined;
    if (last && pad === 1 && (c & 0x03) !== 0) return undefined;
    const word = (a << 18) | (b << 12) | (c << 6) | d;
    out[o++] = word >>> 16;
    if (o < out.length) out[o++] = (word >>> 8) & 0xff;
    if (o < out.length) out[o++] = word & 0xff;
  }
  return out;
}

/// Each base64 letter's value (-1: not one).
const BASE64_DIGITS: Int8Array = (() => {
  const digits = new Int8Array(128).fill(-1);
  const letters = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  for (let i = 0; i < letters.length; i += 1) digits[letters.charCodeAt(i)] = i;
  return digits;
})();

/// The integer a RawJson stands for, when it is one.
const rawInteger = (raw: RawJson): bigint | undefined =>
  /^-?(0|[1-9]\d*)$/.test(raw.text) ? BigInt(raw.text) : undefined;

/// `C1(value)`'s node for `value` (§4.4).
function node(value: StoreValue, format: string): string {
  if (value === null || value === undefined) return '["null"]';
  if (typeof value === "boolean") return `["bool",${value}]`;
  if (typeof value === "string") return `["string",${quote(value, format)}]`;
  if (typeof value === "number") {
    // As canonicalText reads a number: a safe integer is an Integer
    // (`-0` is 0), anything else a Float.
    if (Number.isSafeInteger(value)) return `["int","${value === 0 ? 0 : value}"]`;
    return `["float","${floatBits(value)}"]`;
  }
  if (typeof value === "bigint") {
    if (value < I64_MIN || value > U64_MAX) {
      throw codecError("encode", "out_of_range", "OutOfRange", format);
    }
    return `["int","${value}"]`;
  }
  if (value instanceof JsonFloat) return `["float","${floatBits(value.value)}"]`;
  if (value instanceof RawJson) {
    const integer = rawInteger(value);
    if (integer !== undefined) return node(integer, format);
    // Read as the native JSON codec reads it (`1.0` a float, integers
    // exact), never by `JSON.parse`.
    return node(decodePayload(encoder.encode(value.text)), format);
  }
  if (value instanceof Uint8Array) return `["bytes","${base64(value)}"]`;
  if (Array.isArray(value)) {
    return `["array",[${value.map((item: unknown) => node(item, format)).join(",")}]]`;
  }
  if (typeof value === "object") {
    const withJson = value as { toJSON?: () => unknown };
    if (typeof withJson.toJSON === "function") return node(withJson.toJSON(), format);
    const entries = Object.entries(value as Record<string, unknown>)
      .filter(([, member]) => member !== undefined && typeof member !== "function")
      .sort(([a], [b]) => compareUtf8(a, b))
      .map(([key, member]) => `[${quote(key, format)},${node(member, format)}]`);
    return `["map",[${entries.join(",")}]]`;
  }
  throw codecError("encode", "unsupported_value", "UnsupportedValue", format);
}

/** StructFS Value JSON v1 (`C1(value)`) as text: the canonical tagged document. */
export function encodeValueJson(value: StoreValue, format = VALUE_JSON): string {
  return `["structfs-value",1,${node(value, format)}]`;
}

/// `C1(value)` as UTF-8 bytes.
export function encodeValueJsonBytes(value: StoreValue, format = VALUE_JSON): Uint8Array {
  return encoder.encode(encodeValueJson(value, format));
}

/// A parsed JSON number, with its source spelling (JSON.parse source
/// access), so the envelope's version token and integers stay exact.
class Source {
  readonly text: string;
  constructor(text: string) {
    this.text = text;
  }
}

const LONE_SURROGATE = /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/;

/**
 * Decode one StructFS Value JSON v1 document (text already UTF-8
 * decoded). Refusals are codec failures of the native kinds: `syntax`,
 * `invalid_unicode`, `invalid_node`, `invalid_base64`, `duplicate_key`,
 * `out_of_range`, `unsupported_version`.
 */
export function decodeValueJson(text: string, format = VALUE_JSON): StoreValue {
  const fail = (kind: string, reason: string): StoreError =>
    codecError("decode", kind, reason, format);
  let parsed: unknown;
  let surrogate = false;
  try {
    parsed = JSON.parse(text, (_key, value: unknown, context?: { source?: string }) => {
      if (typeof value === "string" && LONE_SURROGATE.test(value)) surrogate = true;
      if (typeof value === "number") return new Source(context?.source ?? String(value));
      return value;
    }) as unknown;
  } catch {
    throw fail("syntax", "Syntax");
  }
  if (surrogate) throw fail("invalid_unicode", "InvalidUnicode");
  const invalid = (): StoreError => fail("invalid_node", "InvalidNode");
  if (!Array.isArray(parsed) || parsed.length !== 3) throw invalid();
  const [name, version, body] = parsed as unknown[];
  if (name !== "structfs-value") throw invalid();
  if (!(version instanceof Source) || /[.eE]/.test(version.text)) throw invalid();
  if (version.text !== "1") throw fail("unsupported_version", "UnsupportedVersion");

  const decodeNode = (item: unknown): StoreValue => {
    if (!Array.isArray(item) || item.length < 1 || item.length > 2) throw invalid();
    const [tag, payload] = item as unknown[];
    if (typeof tag !== "string") throw invalid();
    if (tag === "null") {
      if (item.length !== 1) throw invalid();
      return null;
    }
    if (item.length !== 2) throw invalid();
    switch (tag) {
      case "bool":
        if (typeof payload !== "boolean") throw invalid();
        return payload;
      case "int": {
        if (typeof payload !== "string" || !/^(0|-?[1-9]\d*)$/.test(payload)) throw invalid();
        const n = BigInt(payload);
        if (n < I64_MIN || n > U64_MAX) throw fail("out_of_range", "OutOfRange");
        return Number.isSafeInteger(Number(n)) && BigInt(Number(n)) === n
          ? Number(n)
          : new RawJson(n.toString());
      }
      case "float":
        if (typeof payload !== "string" || !/^[0-9a-f]{16}$/.test(payload)) throw invalid();
        return new JsonFloat(fromBits(payload));
      case "string":
        if (typeof payload !== "string") throw invalid();
        return payload;
      case "bytes": {
        if (typeof payload !== "string") throw invalid();
        const bytes = fromBase64(payload);
        if (bytes === undefined) throw fail("invalid_base64", "InvalidBase64");
        return bytes;
      }
      case "array":
        if (!Array.isArray(payload)) throw invalid();
        return payload.map(decodeNode);
      case "map": {
        if (!Array.isArray(payload)) throw invalid();
        const entries: [string, StoreValue][] = [];
        const seen = new Set<string>();
        for (const entry of payload as unknown[]) {
          if (!Array.isArray(entry) || entry.length !== 2) throw invalid();
          const [key, member] = entry as unknown[];
          if (typeof key !== "string") throw invalid();
          if (seen.has(key)) throw fail("duplicate_key", "DuplicateKey");
          seen.add(key);
          entries.push([key, decodeNode(member)]);
        }
        // fromEntries defines own properties: a `__proto__` key stays a key.
        return Object.fromEntries(entries);
      }
      default:
        throw invalid();
    }
  };
  return decodeNode(body);
}

/// Decode a tagged document from UTF-8 bytes (invalid UTF-8 is
/// `invalid_unicode`).
export function decodeValueJsonBytes(bytes: Uint8Array, format = VALUE_JSON): StoreValue {
  let text: string;
  try {
    text = decoder.decode(bytes);
  } catch {
    throw codecError("decode", "invalid_unicode", "InvalidUnicode", format);
  }
  return decodeValueJson(text, format);
}

/// Whether a JSONL line is a tagged document (`["structfs-value", …`): the
/// form `fw --record` writes. A plain spec 12 entry line is an object.
export function isTaggedLine(line: string): boolean {
  return /^\s*\[\s*"structfs-value"/.test(line);
}
