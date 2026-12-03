// StructFS CBOR v1 (`structfs-cbor/1`), the profile a guest declares as
// `application/cbor` — a port of `structfs-serde-store`'s cbor_profile.rs,
// byte for byte (test/fixtures/cbor-parity.json, generated natively,
// holds the two to it).
//
// The profile: definite lengths only; map keys are text strings; no tags
// and no simple values but false, true and null. The encoder writes each
// head in its shortest form, map keys in UTF-8 byte order (Rust's
// BTreeMap order, not RFC 8949's length-first order), every float as
// binary64 (NaN as 0x7ff8000000000000), integers as major type 0 or 1.
// The decoder also reads non-shortest heads, half and single floats and
// any key order, and refuses — with the native codec failure kinds —
// indefinite lengths and other simple values (`unsupported_value`),
// reserved heads, truncation and trailing bytes (`syntax`), invalid UTF-8
// (`invalid_unicode`), repeated keys (`duplicate_key`), negatives below
// i64 (`out_of_range`), and anything past the default `Limits`
// (`resource_limit`).

import {
  codecError,
  compareUtf8,
  decodePayload,
  JsonFloat,
  RawJson,
  type StoreError,
  type StoreValue,
} from "./structfs-host.ts";

/** The media type a guest declares for StructFS CBOR v1 (the native `Format::CBOR`). */
export const CBOR = "application/cbor";

/// The native `Limits::default()`: the bounds every encode and decode
/// keeps, and their accounting (limits.rs `Budget`).
const LIMITS = {
  maxInputBytes: 16 << 20,
  maxOutputBytes: 16 << 20,
  maxDepth: 64,
  maxNodes: 262144,
  maxCollectionEntries: 65536,
  maxStringBytes: 4 << 20,
  maxBlobBytes: 8 << 20,
  maxPayloadBytes: 16 << 20,
  maxAllocationBytes: 64 << 20,
  maxWork: 128 << 20,
} as const;

/// The decoders' hard nesting ceiling (limits.rs `DEPTH_CEILING`).
const DEPTH_CEILING = 256;

const I64_MAX = 2n ** 63n - 1n;
const U64_MAX = 2n ** 64n - 1n;
const I64_MIN = -(2n ** 63n);

type Operation = "decode" | "encode";

const KIND_NAMES: Record<string, string> = {
  syntax: "Syntax",
  invalid_unicode: "InvalidUnicode",
  duplicate_key: "DuplicateKey",
  out_of_range: "OutOfRange",
  unsupported_value: "UnsupportedValue",
  resource_limit: "ResourceLimit",
};

/// A codec failure of `kind`, as the native codec renders it (its message
/// is the kind's name: the CBOR profile adds no location).
function failure(operation: Operation, kind: string): StoreError {
  return codecError(operation, kind, KIND_NAMES[kind] ?? kind, CBOR);
}

/// limits.rs `Budget`: the counters one operation spends.
class Budget {
  private nodes = 0;
  private payloadBytes = 0;
  private allocation = 0;
  private spent = 0;
  private readonly operation: Operation;

  constructor(operation: Operation) {
    this.operation = operation;
  }

  fail(kind: string): StoreError {
    return failure(this.operation, kind);
  }

  private limit(): StoreError {
    return this.fail("resource_limit");
  }

  work(n: number): void {
    this.spent += n;
    if (this.spent > LIMITS.maxWork) throw this.limit();
  }

  allocate(n: number): void {
    this.allocation += n;
    if (this.allocation > LIMITS.maxAllocationBytes) throw this.limit();
  }

  node(depth: number): void {
    if (depth > Math.min(LIMITS.maxDepth, DEPTH_CEILING)) throw this.limit();
    this.nodes += 1;
    if (this.nodes > LIMITS.maxNodes) throw this.limit();
    this.allocate(128);
    this.work(1);
  }

  entries(n: number): void {
    if (n > LIMITS.maxCollectionEntries) throw this.limit();
    this.work(1);
  }

  payload(n: number, blob: boolean): void {
    if (n > (blob ? LIMITS.maxBlobBytes : LIMITS.maxStringBytes)) throw this.limit();
    this.payloadBytes += n;
    if (this.payloadBytes > LIMITS.maxPayloadBytes) throw this.limit();
    this.allocate(n * 2);
    this.work(n);
  }

  /// A comparison estimate for one key among `entries`: its bytes times
  /// the bit length of the entry count, times 16.
  keyWork(bytes: number, entries: number): void {
    const comparisons = 32 - Math.clz32(Math.max(entries, 1));
    this.work(bytes * comparisons * 16);
  }
}

const utf8 = new TextEncoder();
// `ignoreBOM`: a leading U+FEFF is a character of the string, as natively
// (by default a TextDecoder strips it from every string it decodes).
const strictUtf8 = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });

const LONE_SURROGATE = /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/;

// ── Decoding ─────────────────────────────────────────────────────────

class Decoder {
  private pos = 0;
  private readonly bytes: Uint8Array;
  readonly budget = new Budget("decode");

  constructor(bytes: Uint8Array) {
    this.bytes = bytes;
  }

  done(): boolean {
    return this.pos === this.bytes.length;
  }

  private read(n: number): Uint8Array {
    const end = this.pos + n;
    if (end > this.bytes.length) throw this.budget.fail("syntax");
    const out = this.bytes.subarray(this.pos, end);
    this.pos = end;
    return out;
  }

  /// One head: its major type, additional information and argument (a
  /// number when it is a safe integer, a bigint past that).
  private head(): [number, number, number | bigint] {
    const b = this.read(1)[0] ?? 0;
    const ai = b & 31;
    if (ai === 31) throw this.budget.fail("unsupported_value");
    let n: number | bigint;
    if (ai < 24) n = ai;
    else if (ai <= 27) {
      let wide = 0n;
      for (const byte of this.read(1 << (ai - 24))) wide = (wide << 8n) | BigInt(byte);
      n = wide <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(wide) : wide;
    } else throw this.budget.fail("syntax");
    return [b >> 5, ai, n];
  }

  /// A length: past every limit when it is not a safe integer.
  private static length(n: number | bigint): number {
    return typeof n === "bigint" ? Number.MAX_SAFE_INTEGER : n;
  }

  private text(n: number | bigint): string {
    const len = Decoder.length(n);
    this.budget.payload(len, false);
    const bytes = this.read(len);
    try {
      return strictUtf8.decode(bytes);
    } catch {
      throw this.budget.fail("invalid_unicode");
    }
  }

  value(depth: number): StoreValue {
    this.budget.node(depth);
    const [major, ai, n] = this.head();
    switch (major) {
      case 0:
        return typeof n === "bigint" ? new RawJson(n.toString()) : n;
      case 1: {
        const magnitude = BigInt(n);
        if (magnitude > I64_MAX) throw this.budget.fail("out_of_range");
        const value = -1n - magnitude;
        return value >= -BigInt(Number.MAX_SAFE_INTEGER) ? Number(value) : new RawJson(value.toString());
      }
      case 2: {
        const len = Decoder.length(n);
        this.budget.payload(len, true);
        return this.read(len).slice();
      }
      case 3:
        return this.text(n);
      case 4:
      case 5: {
        const len = Decoder.length(n);
        this.budget.entries(len);
        if (major === 4) {
          const items: StoreValue[] = [];
          for (let i = 0; i < len; i += 1) items.push(this.value(depth + 1));
          return items;
        }
        const entries: [string, StoreValue][] = [];
        const seen = new Set<string>();
        for (let i = 0; i < len; i += 1) {
          const [t, , size] = this.head();
          if (t !== 3) throw this.budget.fail("unsupported_value");
          const key = this.text(size);
          this.budget.keyWork(Decoder.length(size), entries.length + 1);
          if (seen.has(key)) throw this.budget.fail("duplicate_key");
          seen.add(key);
          entries.push([key, this.value(depth + 1)]);
        }
        // fromEntries defines own properties: a `__proto__` key stays a key.
        return Object.fromEntries(entries);
      }
      case 7:
        switch (ai) {
          case 20:
            return false;
          case 21:
            return true;
          case 22:
            return null;
          case 25:
            return new JsonFloat(half(Number(n)));
          case 26: {
            const view = new DataView(new ArrayBuffer(4));
            view.setUint32(0, Number(n));
            return new JsonFloat(view.getFloat32(0));
          }
          case 27: {
            const view = new DataView(new ArrayBuffer(8));
            view.setBigUint64(0, BigInt(n));
            return new JsonFloat(view.getFloat64(0));
          }
          case 24:
            if (Number(n) < 32) throw this.budget.fail("syntax");
            throw this.budget.fail("unsupported_value");
          default:
            throw this.budget.fail("unsupported_value");
        }
      default:
        throw this.budget.fail("unsupported_value");
    }
  }
}

/// An IEEE 754 binary16 value.
function half(bits: number): number {
  const sign = (bits & 0x8000) === 0 ? 1 : -1;
  const e = (bits >> 10) & 31;
  const f = bits & 1023;
  if (e === 0) return sign * f * 2 ** -24;
  if (e === 31) return f === 0 ? sign * Infinity : NaN;
  return sign * (1 + f / 1024) * 2 ** (e - 15);
}

/**
 * Decode one StructFS CBOR v1 document. Integers are numbers while safe
 * (`RawJson` past that), floats `JsonFloat`, byte strings `Uint8Array`,
 * maps plain objects. Refusals are codec failures of the native kinds.
 */
export function decodeCbor(bytes: Uint8Array): StoreValue {
  const decoder = new Decoder(bytes);
  if (bytes.length > LIMITS.maxInputBytes) throw decoder.budget.fail("resource_limit");
  decoder.budget.work(bytes.length);
  const value = decoder.value(0);
  if (!decoder.done()) throw decoder.budget.fail("syntax");
  return value;
}

// ── Encoding ─────────────────────────────────────────────────────────

/// A value lowered to what the native Value holds, its budget spent as
/// the native encoder's `Budget::tree` spends it.
type Lowered =
  | { t: "null" }
  | { t: "bool"; v: boolean }
  | { t: "int"; v: bigint }
  | { t: "float"; v: number }
  | { t: "bytes"; v: Uint8Array }
  | { t: "string"; v: Uint8Array }
  | { t: "array"; v: Lowered[] }
  | { t: "map"; v: [Uint8Array, Lowered][] };

const textBytes = (text: string, budget: Budget): Uint8Array => {
  if (LONE_SURROGATE.test(text)) throw budget.fail("invalid_unicode");
  return utf8.encode(text);
};

function lower(value: StoreValue, depth: number, budget: Budget, spent = false): Lowered {
  if (!spent) budget.node(depth);
  if (value === null || value === undefined) return { t: "null" };
  if (typeof value === "boolean") return { t: "bool", v: value };
  if (typeof value === "string") {
    const v = textBytes(value, budget);
    budget.payload(v.length, false);
    return { t: "string", v };
  }
  if (typeof value === "number") {
    // As every host reads a number: a safe integer is an Integer (`-0`
    // is 0), anything else a Float.
    return Number.isSafeInteger(value) ? { t: "int", v: BigInt(value) } : { t: "float", v: value };
  }
  if (typeof value === "bigint") {
    if (value < I64_MIN || value > U64_MAX) throw budget.fail("out_of_range");
    return { t: "int", v: value };
  }
  if (value instanceof JsonFloat) return { t: "float", v: value.value };
  if (value instanceof RawJson) {
    // Spent once, as the value it stands for.
    const n = /^-?(0|[1-9]\d*)$/.test(value.text) ? BigInt(value.text) : undefined;
    if (n !== undefined) {
      if (n < I64_MIN || n > U64_MAX) throw budget.fail("out_of_range");
      return { t: "int", v: n };
    }
    // Any other JSON text is read as the native JSON codec reads it
    // (`1.0` a float, every integer exact), never by `JSON.parse`, which
    // makes `1.0` an integer and rounds past 2^53.
    return relower(decodePayload(utf8.encode(value.text)), depth, budget);
  }
  if (value instanceof Uint8Array) {
    budget.payload(value.length, true);
    return { t: "bytes", v: value };
  }
  if (Array.isArray(value)) {
    budget.entries(value.length);
    return { t: "array", v: value.map((item: unknown) => lower(item, depth + 1, budget)) };
  }
  if (typeof value === "object") {
    const withJson = value as { toJSON?: () => unknown };
    if (typeof withJson.toJSON === "function") return relower(withJson.toJSON(), depth, budget);
    const members = Object.entries(value as Record<string, unknown>)
      .filter(([, member]) => member !== undefined && typeof member !== "function")
      .sort(([a], [b]) => compareUtf8(a, b));
    budget.entries(members.length);
    const entries: [Uint8Array, Lowered][] = members.map(([key, member]) => {
      const k = textBytes(key, budget);
      budget.payload(k.length, false);
      budget.keyWork(k.length, members.length);
      return [k, lower(member, depth + 1, budget)];
    });
    return { t: "map", v: entries };
  }
  throw budget.fail("unsupported_value");
}

/// Lower what a wrapper (`RawJson`, `toJSON`) stands for at the wrapper's
/// own depth: the wrapper is not a node of its own, so its node, spent
/// already, is not spent again.
function relower(value: unknown, depth: number, budget: Budget): Lowered {
  return lower(value, depth, budget, true);
}

class Output {
  private buffer = new Uint8Array(256);
  length = 0;

  private reserve(n: number): void {
    if (this.length + n <= this.buffer.length) return;
    let size = this.buffer.length * 2;
    while (size < this.length + n) size *= 2;
    const grown = new Uint8Array(size);
    grown.set(this.buffer.subarray(0, this.length));
    this.buffer = grown;
  }

  byte(b: number): void {
    this.reserve(1);
    this.buffer[this.length++] = b;
  }

  bytes(b: Uint8Array): void {
    this.reserve(b.length);
    this.buffer.set(b, this.length);
    this.length += b.length;
  }

  head(major: number, n: bigint): void {
    const top = major << 5;
    if (n < 24n) return this.byte(top | Number(n));
    const width = n <= 0xffn ? 1 : n <= 0xffffn ? 2 : n <= 0xffffffffn ? 4 : 8;
    this.byte(top | (width === 1 ? 24 : width === 2 ? 25 : width === 4 ? 26 : 27));
    for (let i = width - 1; i >= 0; i -= 1) this.byte(Number((n >> BigInt(8 * i)) & 0xffn));
  }

  finish(): Uint8Array {
    return this.buffer.slice(0, this.length);
  }
}

function emit(node: Lowered, out: Output): void {
  switch (node.t) {
    case "null":
      return out.byte(0xf6);
    case "bool":
      return out.byte(node.v ? 0xf5 : 0xf4);
    case "int":
      return node.v < 0n ? out.head(1, -1n - node.v) : out.head(0, node.v);
    case "float": {
      out.byte(0xfb);
      const view = new DataView(new ArrayBuffer(8));
      if (Number.isNaN(node.v)) view.setBigUint64(0, 0x7ff8000000000000n);
      else view.setFloat64(0, node.v);
      return out.bytes(new Uint8Array(view.buffer));
    }
    case "bytes":
      out.head(2, BigInt(node.v.length));
      return out.bytes(node.v);
    case "string":
      out.head(3, BigInt(node.v.length));
      return out.bytes(node.v);
    case "array":
      out.head(4, BigInt(node.v.length));
      for (const item of node.v) emit(item, out);
      return;
    case "map":
      out.head(5, BigInt(node.v.length));
      for (const [key, member] of node.v) {
        out.head(3, BigInt(key.length));
        out.bytes(key);
        emit(member, out);
      }
      return;
  }
}

/**
 * Encode a store value as StructFS CBOR v1: the bytes the native encoder
 * writes for the Value it stands for. A value no Value holds (a lone
 * surrogate, an integer outside i64/u64) is a codec failure, as is one
 * past the default limits (`resource_limit`).
 */
export function encodeCbor(value: StoreValue): Uint8Array {
  const budget = new Budget("encode");
  const lowered = lower(value, 0, budget);
  const out = new Output();
  emit(lowered, out);
  // What the native `Output::put`s charge, summed: the document's length
  // against the output and allocation ceilings, its bytes as work, twice
  // its bytes as allocation.
  if (out.length > LIMITS.maxOutputBytes || out.length > LIMITS.maxAllocationBytes) {
    throw budget.fail("resource_limit");
  }
  budget.work(out.length);
  budget.allocate(out.length * 2);
  return out.finish();
}
