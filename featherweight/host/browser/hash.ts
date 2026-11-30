// The two tiny hashes spec 12 pins, bit-identical to the native runtime's
// (featherweight/runtime/src/hash.rs): splitmix64 for seeded streams and
// fnv1a-64 for stream derivation and write digests. Their outputs are part
// of committed cross-host fixtures, so there is exactly one copy of each
// here too; test/hash.test.ts pins the same vectors the Rust tests do.

const MASK64 = 0xffffffffffffffffn;

/// splitmix64's state increment per word.
const SPLITMIX64_GAMMA = 0x9e3779b97f4a7c15n;

/// splitmix64: advances `state` and returns the next word.
export const splitmix64 = (state: { value: bigint }): bigint => {
  state.value = (state.value + SPLITMIX64_GAMMA) & MASK64;
  let z = state.value;
  z = ((z ^ (z >> 30n)) * 0xbf58476d1ce4e5b9n) & MASK64;
  z = ((z ^ (z >> 27n)) * 0x94d049bb133111ebn) & MASK64;
  return (z ^ (z >> 31n)) & MASK64;
};

/// Advance `state` past `words` draws at once: each draw only adds the
/// increment, so skipping is one multiply, not `words` steps (the native
/// `splitmix64_skip`).
export const splitmix64Skip = (state: { value: bigint }, words: bigint | number): void => {
  state.value = (state.value + BigInt(words) * SPLITMIX64_GAMMA) & MASK64;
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
