// Namecode (namecode/src: an adaptation of Bootstring, RFC 3492) and the
// StructFS key addressing built on it (`PathComponent::encode` and
// `PathComponent::key_of`, packages/core-store/src/path.rs): map key `k`
// has exactly one address — `k` itself when it is a plain component, else
// its forced Namecode encoding (`_N_…`). A port of the crate, held to it by
// test/fixtures/namecode-parity.json (generated natively).

const PREFIX = "_N_";
const DELIMITER = "__";
const BASE = 32;
const T_MIN = 1;
const T_MAX = 26;
const SKEW = 38;
const DAMP = 700;
const INITIAL_BIAS = 72;
const ALPHABET = "abcdefghijklmnopqrstuvwxyz012345";

const xidContinue = (c: string): boolean => /^\p{XID_Continue}$/u.test(c);

/// The StructFS component grammar (structfs-host.ts `parsePath`'s).
const COMPONENT = /^(?:[0-9]+|\p{XID_Start}\p{XID_Continue}*|_\p{XID_Continue}+)$/u;

function adaptBias(delta: number, numPoints: number, firstTime: boolean): number {
  let d = firstTime ? Math.floor(delta / DAMP) : Math.floor(delta / 2);
  d += Math.floor(d / numPoints);
  let k = 0;
  const baseMinusTmin = BASE - T_MIN;
  const limit = Math.floor((baseMinusTmin * T_MAX) / 2);
  while (d > limit) {
    d = Math.floor(d / baseMinusTmin);
    k += BASE;
  }
  return k + Math.floor(((baseMinusTmin + 1) * d) / (d + SKEW));
}

const threshold = (k: number, bias: number): number =>
  k <= bias + T_MIN ? T_MIN : k >= bias + T_MAX ? T_MAX : k - bias;

function encodeVarint(value: number, bias: number): string {
  let out = "";
  let v = value;
  let k = BASE;
  for (;;) {
    const t = threshold(k, bias);
    if (v < t) {
      out += ALPHABET[v];
      return out;
    }
    out += ALPHABET[t + ((v - t) % (BASE - t))];
    v = Math.floor((v - t) / (BASE - t));
    k += BASE;
  }
}

/// `namecode::encode_forced`: always `_N_`-prefixed, always decodes back.
export function encodeForced(input: string): string {
  const chars = [...input];
  const basicFlags = chars.map(() => true);
  let underscores = 0;
  chars.forEach((c, i) => {
    if (!xidContinue(c)) {
      basicFlags[i] = false;
      underscores = 0;
    } else if (c === "_") {
      underscores += 1;
      if (underscores >= 2) basicFlags[i] = false;
    } else {
      underscores = 0;
    }
  });
  if (basicFlags.some((b) => !b)) {
    for (let i = chars.length - 1; i >= 0; i -= 1) {
      if (basicFlags[i] === true) {
        if (chars[i] === "_") basicFlags[i] = false;
        else break;
      }
    }
  }
  let basic = "";
  const insertions: [number, number][] = [];
  let lastUnderscore = false;
  chars.forEach((c, i) => {
    if (basicFlags[i] === true) {
      if (c === "_" && lastUnderscore) insertions.push([i, c.codePointAt(0) ?? 0]);
      else {
        basic += c;
        lastUnderscore = c === "_";
      }
    } else {
      insertions.push([i, c.codePointAt(0) ?? 0]);
    }
  });
  if (insertions.length === 0) return `${PREFIX}${basic}`;
  let out = "";
  let bias = INITIAL_BIAS;
  let prev = 0;
  insertions.forEach(([pos, cp], idx) => {
    const delta = idx === 0 ? pos : pos - prev - 1;
    out += encodeVarint(delta, bias);
    bias = adaptBias(delta, idx + 1, idx === 0);
    out += encodeVarint(cp, bias);
    bias = adaptBias(cp, idx + 2, false);
    prev = pos;
  });
  return `${PREFIX}${basic}${DELIMITER}${out}`;
}

const isIdentifier = (s: string): boolean => {
  const chars = [...s];
  const [first] = chars;
  if (first === undefined) return false;
  if (first === "_") return chars.slice(1).every(xidContinue);
  return /^\p{XID_Start}$/u.test(first) && chars.slice(1).every(xidContinue);
};

/// `namecode::encode`: identifiers (not `_N_`-prefixed) pass through.
export function encode(input: string): string {
  return input.startsWith(PREFIX) || !isIdentifier(input) ? encodeForced(input) : input;
}

function decodeRaw(input: string): string | undefined {
  if (!input.startsWith(PREFIX)) return undefined;
  const rest = input.slice(PREFIX.length);
  const at = rest.indexOf(DELIMITER);
  if (at < 0) return [...rest].every(xidContinue) ? rest : undefined;
  const basic = [...rest.slice(0, at)];
  const encoded = [...rest.slice(at + DELIMITER.length)];
  const insertions: [number, string][] = [];
  let i = 0;
  let bias = INITIAL_BIAS;
  let prev = 0;
  let idx = 0;
  const varint = (b: number): number | undefined => {
    let result = 0;
    let w = 1;
    let k = BASE;
    for (;;) {
      const c = encoded[i++];
      if (c === undefined) return undefined;
      const digit = ALPHABET.indexOf(c);
      if (digit < 0) return undefined;
      const t = threshold(k, b);
      result += digit * w;
      if (result > 0xffffffff) return undefined;
      if (digit < t) return result;
      w *= BASE - t;
      if (w > 0xffffffff) return undefined;
      k += BASE;
    }
  };
  while (i < encoded.length) {
    const delta = varint(bias);
    if (delta === undefined) return undefined;
    bias = adaptBias(delta, idx + 1, idx === 0);
    const pos = idx === 0 ? delta : prev + 1 + delta;
    const cp = varint(bias);
    if (cp === undefined || cp > 0x10ffff || (cp >= 0xd800 && cp <= 0xdfff)) return undefined;
    bias = adaptBias(cp, idx + 2, false);
    insertions.push([pos, String.fromCodePoint(cp)]);
    prev = pos;
    idx += 1;
  }
  const total = basic.length + insertions.length;
  let out = "";
  let b = 0;
  let n = 0;
  for (let pos = 0; pos < total; pos += 1) {
    const insertion = insertions[n];
    if (insertion !== undefined && insertion[0] === pos) {
      out += insertion[1];
      n += 1;
    } else if (b < basic.length) {
      out += basic[b++];
    } else {
      return undefined;
    }
  }
  return out;
}

/// `namecode::decode`: the value of a canonical encoding, else `undefined`.
export function decode(input: string): string | undefined {
  const value = decodeRaw(input);
  return value !== undefined && encodeForced(value) === input ? value : undefined;
}

/** `PathComponent::encode`: the one address of map key `key`. */
export function encodeComponent(key: string): string {
  return !key.startsWith(PREFIX) && COMPONENT.test(key) ? key : encodeForced(key);
}

/**
 * `PathComponent::key_of`: the key a component addresses — itself when
 * plain; a `_N_` spelling only when it is that key's one address.
 */
export function keyOf(component: string): string | undefined {
  if (!component.startsWith(PREFIX)) return component;
  const key = decode(component);
  return key !== undefined && encodeComponent(key) === component ? key : undefined;
}
