// The two tiny hashes spec 12 pins, bit-identical to the native runtime's
// (featherweight/runtime/src/hash.rs): splitmix64 for seeded streams and
// fnv1a-64 for stream derivation and write digests. Their outputs are part
// of committed cross-host fixtures, so there is exactly one copy of each
// here too; test/hash.test.ts pins the same vectors the Rust tests do.

const MASK64 = 0xffffffffffffffffn;

/// splitmix64: advances `state` and returns the next word.
export const splitmix64 = (state: { value: bigint }): bigint => {
  state.value = (state.value + 0x9e3779b97f4a7c15n) & MASK64;
  let z = state.value;
  z = ((z ^ (z >> 30n)) * 0xbf58476d1ce4e5b9n) & MASK64;
  z = ((z ^ (z >> 27n)) * 0x94d049bb133111ebn) & MASK64;
  return (z ^ (z >> 31n)) & MASK64;
};

/// fnv1a-64 over the UTF-8 encoding of `text`.
export const fnv1a64 = (text: string): bigint => {
  let hash = 0xcbf29ce484222325n;
  for (const byte of new TextEncoder().encode(text)) {
    hash = ((hash ^ BigInt(byte)) * 0x100000001b3n) & MASK64;
  }
  return hash;
};

/// fnv1a-64 as sixteen lowercase hex digits — the digest's wire form.
export const fnv1a64Hex = (text: string): string =>
  fnv1a64(text).toString(16).padStart(16, "0");
