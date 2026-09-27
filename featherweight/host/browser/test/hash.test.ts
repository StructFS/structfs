// Hash tests: the vectors featherweight/runtime/src/hash.rs pins, so the
// browser host and the native runtime cannot drift apart. Change one
// side's vectors only together with the other's.

import assert from "node:assert/strict";
import { test } from "node:test";

import { fnv1a64, fnv1a64Hex, splitmix64 } from "../hash.ts";

test("fnv1a-64 matches the native runtime's pinned vectors", () => {
  // hash.rs `pinned_vectors`.
  assert.equal(fnv1a64(""), 0xcbf29ce484222325n);
  assert.equal(fnv1a64("a"), 0xaf63dc4c8601ec8cn);
  // The published FNV-1a 64 reference vector.
  assert.equal(fnv1a64("foobar"), 0x85944171f73967e8n);
  // Hashes UTF-8 bytes, not UTF-16 code units.
  assert.notEqual(fnv1a64("é"), fnv1a64("é".normalize("NFD")));
});

test("fnv1a-64 hex is sixteen zero-padded lowercase digits", () => {
  assert.equal(fnv1a64Hex(""), "cbf29ce484222325");
  // The write digest of {"parsed":"hi"} the committed fixture carries.
  assert.equal(fnv1a64Hex('{"parsed":"hi"}'), "a528605174a7fbcb");
});

test("splitmix64 matches the native runtime's pinned vectors", () => {
  const state = { value: 0n };
  // hash.rs `pinned_vectors`: the first word from state 0.
  assert.equal(splitmix64(state), 0xe220a8397b1dcdafn);
  assert.equal(state.value, 0x9e3779b97f4a7c15n);
  // The reference splitmix64 stream continues deterministically.
  assert.equal(splitmix64(state), 0x6e789e6aa1b965f4n);
  assert.equal(splitmix64(state), 0x06c45d188009454fn);
});
