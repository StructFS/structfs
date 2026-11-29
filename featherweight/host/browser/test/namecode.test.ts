// Key addressing (namecode.ts) against the crate: the corpus's addresses,
// what components address, and reads through encoded keys — every `meta`
// and `docs/paths` key at its address, names needing Namecode resolved —
// all as fixtures/namecode-parity.json (generated natively) holds them.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { decode, encodeComponent, keyOf } from "../namecode.ts";
import { getPath, MemoryNetwork } from "../net-store.ts";
import { encodeValueJson } from "../value-json.ts";

const parity = JSON.parse(readFileSync(new URL("./fixtures/namecode-parity.json", import.meta.url), "utf8")) as {
  corpus: [string, string][];
  components: [string, string | null][];
  reads: [string, unknown][];
};

test("every key has the address the crate gives it", () => {
  for (const [key, address] of parity.corpus) {
    assert.equal(encodeComponent(key), address, JSON.stringify(key));
    assert.equal(keyOf(address), key, address);
  }
});

test("components address what the crate says they address", () => {
  for (const [component, key] of parity.components) {
    assert.equal(keyOf(component) ?? null, key, component);
  }
  assert.equal(decode("_N___"), undefined, "non-canonical");
});

test("reads through encoded keys answer as the crate's", () => {
  const net = new MemoryNetwork().withName("db.internal", ["10.0.0.9"]).withName("Ünïcode ✓", ["10.0.0.10"]);
  for (const [path, expected] of parity.reads) {
    const value = net.read(path);
    assert.deepEqual(value === undefined ? "absent" : { found: encodeValueJson(value) }, expected, path);
  }
  // Read consistency over meta: every listed key reads back at its address.
  const meta = net.read("meta") as Record<string, unknown>;
  for (const key of Object.keys(meta)) {
    assert.deepEqual(getPath(meta, [encodeComponent(key)]), meta[key], key);
  }
});
