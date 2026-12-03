// The CBOR codec (cbor.ts) against the native profile: every case of
// fixtures/cbor-parity.json (generated natively; see
// featherweight/tests/browser_cbor.rs) encodes, decodes and re-encodes
// to the same bytes, and refuses with the same codec failure kinds.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { decodeCbor, encodeCbor } from "../cbor.ts";
import { ManagementStore } from "../manage.ts";
import {
  instantiate,
  JsonFloat,
  RawJson,
  SERIALIZATIONS,
  StoreError,
  status,
  type Guest,
  type HostStore,
} from "../structfs-host.ts";
import { decodeValueJson, encodeValueJson } from "../value-json.ts";

const parity = JSON.parse(readFileSync(new URL("./fixtures/cbor-parity.json", import.meta.url), "utf8")) as {
  encode: [string, string][];
  decode: [string, { value: string; cbor: string } | { error: string }][];
  json: [string, string][];
  probe: [string, number, string][];
};

test("a RawJson encodes as the native JSON codec reads its text (floats stay floats, integers exact)", () => {
  assert.ok(parity.json.length > 0);
  for (const [text, cbor] of parity.json) {
    assert.equal(hex(encodeCbor(new RawJson(text))), cbor, text);
    // The same in Value JSON: re-read from the native bytes, the tagged
    // documents agree.
    assert.equal(encodeValueJson(new RawJson(text)), encodeValueJson(decodeCbor(unhex(cbor))), text);
  }
  assert.equal(encodeValueJson(new RawJson("1.0")), '["structfs-value",1,["float","3ff0000000000000"]]');
  assert.equal(encodeValueJson(new RawJson('{"b":18446744073709551615}')), '["structfs-value",1,["map",[["b",["int","18446744073709551615"]]]]]');
});

const hex = (bytes: Uint8Array): string => Buffer.from(bytes).toString("hex");
const unhex = (text: string): Uint8Array => new Uint8Array(Buffer.from(text, "hex"));

const kindOf = (run: () => unknown): string => {
  try {
    run();
  } catch (error) {
    assert.ok(error instanceof StoreError, String(error));
    assert.equal(error.detail.kind, "codec");
    assert.equal(error.detail.codec?.["format"], "application/cbor");
    return error.detail.codec?.kind ?? "?";
  }
  return "ok";
};

test("values encode to the native bytes, and read back as the same values", () => {
  assert.ok(parity.encode.length > 50);
  for (const [tagged, cbor] of parity.encode) {
    const value = decodeValueJson(tagged);
    assert.equal(hex(encodeCbor(value)), cbor, tagged);
    const back = decodeCbor(unhex(cbor));
    assert.equal(encodeValueJson(back), tagged, cbor);
    assert.equal(hex(encodeCbor(back)), cbor, `re-encoding ${cbor}`);
  }
});

test("documents decode as the native decoder reads them, or are refused with its kinds", () => {
  for (const [cbor, answer] of parity.decode) {
    if ("error" in answer) {
      assert.equal(kindOf(() => decodeCbor(unhex(cbor))), answer.error, cbor);
      continue;
    }
    const value = decodeCbor(unhex(cbor));
    assert.equal(encodeValueJson(value), answer.value, cbor);
    assert.equal(hex(encodeCbor(value)), answer.cbor, cbor);
  }
});

test("JS-only values encode as the Values they stand for", () => {
  // A safe-integer number is an Integer, any other a Float; -0 is 0.
  assert.equal(hex(encodeCbor(-0)), "00");
  assert.equal(hex(encodeCbor(0.5)), "fb3fe0000000000000");
  assert.equal(hex(encodeCbor(new JsonFloat(1))), "fb3ff0000000000000");
  assert.equal(hex(encodeCbor(2n ** 64n - 1n)), "1bffffffffffffffff");
  assert.equal(hex(encodeCbor(new RawJson("-9223372036854775808"))), "3b7fffffffffffffff");
  // undefined members are skipped; undefined items are null.
  assert.equal(hex(encodeCbor({ a: undefined, b: [undefined] })), "a1616281f6");
  // Decoded integers past 2^53 are exact.
  const big = decodeCbor(unhex("1b0020000000000001"));
  assert.ok(big instanceof RawJson);
  assert.equal(big.text, "9007199254740993");
});

test("values no Value holds are refused, never mangled", () => {
  assert.equal(kindOf(() => encodeCbor("\ud800")), "invalid_unicode");
  assert.equal(kindOf(() => encodeCbor({ "\udc00": 1 })), "invalid_unicode");
  assert.equal(kindOf(() => encodeCbor(2n ** 64n)), "out_of_range");
  assert.equal(kindOf(() => encodeCbor(-(2n ** 63n) - 1n)), "out_of_range");
  assert.equal(kindOf(() => encodeCbor(Symbol("x"))), "unsupported_value");
});

test("the encoder keeps the native limits", () => {
  let deep: unknown = null;
  for (let i = 0; i < 64; i += 1) deep = [deep];
  assert.equal(kindOf(() => encodeCbor(deep)), "ok");
  assert.equal(kindOf(() => encodeCbor([deep])), "resource_limit");
  // A cycle is refused at the depth limit, not followed.
  const cycle: unknown[] = [];
  cycle.push(cycle);
  assert.equal(kindOf(() => encodeCbor(cycle)), "resource_limit");
  // Strings to 4 MiB, byte strings to 8 MiB.
  assert.equal(kindOf(() => encodeCbor("x".repeat(4 << 20))), "ok");
  assert.equal(kindOf(() => encodeCbor("x".repeat((4 << 20) + 1))), "resource_limit");
  assert.equal(kindOf(() => encodeCbor(new Uint8Array(8 << 20))), "ok");
  assert.equal(kindOf(() => encodeCbor(new Uint8Array((8 << 20) + 1))), "resource_limit");
  // Collections to 65536 entries.
  assert.equal(kindOf(() => encodeCbor(new Array(65536).fill(0))), "ok");
  assert.equal(kindOf(() => encodeCbor(new Array(65537).fill(0))), "resource_limit");
  const failure = (() => {
    try {
      encodeCbor(new Array(65537).fill(0));
    } catch (error) {
      return error as StoreError;
    }
    return undefined;
  })();
  assert.equal(failure?.code, status.RESOURCE_LIMIT);
  assert.equal(failure?.message, "encode failed for format application/cbor: ResourceLimit");
});

test("the decoder refuses input past 16 MiB", () => {
  assert.equal(kindOf(() => decodeCbor(new Uint8Array((16 << 20) + 1))), "resource_limit");
});

// ── A guest that declares application/cbor ──────────────────────────

const probe = readFileSync(new URL("./fixtures/cbor-probe.wasm", import.meta.url));

/// The answer the last import delivered (its ret record at 1024).
const delivered = (guest: Guest): Uint8Array => {
  const view = new DataView(guest.exports.memory.buffer);
  const ptr = view.getUint32(1024, true);
  const len = view.getUint32(1028, true);
  return new Uint8Array(guest.exports.memory.buffer, ptr, len).slice();
};

test("a CBOR guest writes and reads its values in CBOR", async () => {
  const values = new Map<string, unknown>();
  const store: HostStore = {
    read: (path) => values.get(path),
    write: (path, value) => {
      values.set(path, value);
      return path;
    },
  };
  const guest = await instantiate(probe, store);
  assert.equal(guest.manifest().serialization, "application/cbor");
  const call = (name: string): number => (guest.exports as unknown as Record<string, () => number>)[name]?.() ?? NaN;

  // Each export answers as the native binding answered it (the fixture's
  // `probe`, recorded natively): the same status, the same bytes.
  for (const [name, code, bytes] of parity.probe) {
    assert.equal(call(name), code, name);
    assert.equal(hex(delivered(guest)), bytes, name);
  }
  values.clear();

  assert.equal(call("write_map"), status.OK);
  assert.deepEqual(values.get("k"), { a: 1, b: new Uint8Array([1, 2]) });
  // Read back in the canonical form: keys in UTF-8 byte order.
  assert.equal(call("read_back"), status.OK);
  assert.equal(hex(delivered(guest)), "a2616101616242" + "0102");
  // read_bytes of a map: not bytes, the map in the declared serialization.
  assert.equal(call("read_bytes_back"), status.NOT_BYTES);
  assert.equal(hex(delivered(guest)), "a26161016162420102");
  // A malformed document is the native codec failure, its envelope JSON.
  assert.equal(call("write_bad"), status.OTHER);
  const envelope = JSON.parse(new TextDecoder().decode(delivered(guest))) as { codec: { kind: string; format: string } };
  assert.equal(envelope.codec.kind, "syntax");
  assert.equal(envelope.codec.format, "application/cbor");
  // Values JSON cannot carry cross: a non-finite float, bytes.
  values.set("k", [new JsonFloat(Infinity), new Uint8Array([9])]);
  assert.equal(call("read_back"), status.OK);
  assert.equal(hex(delivered(guest)), "82fb7ff0000000000000" + "4109");
});

/// A guest whose manifest is `manifest`, and nothing else.
function manifestOnly(manifest: string): Uint8Array {
  const text = [...new TextEncoder().encode(manifest)];
  const name = (s: string): number[] => [s.length, ...new TextEncoder().encode(s)];
  const section = (id: number, content: number[]): number[] => [id, content.length, ...content];
  const body = (code: number[]): number[] => [code.length + 2, 0x00, ...code, 0x0b];
  return new Uint8Array([
    0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00,
    ...section(1, [0x02, 0x60, 0x01, 0x7f, 0x01, 0x7f, 0x60, 0x00, 0x01, 0x7f]),
    ...section(3, [0x03, 0x00, 0x00, 0x01]),
    ...section(5, [0x01, 0x00, 0x01]),
    ...section(7, [
      0x04,
      ...name("memory"), 0x02, 0x00,
      ...name("block_alloc"), 0x00, 0x00,
      ...name("manifest"), 0x00, 0x01,
      ...name("run"), 0x00, 0x02,
    ]),
    ...section(10, [
      0x03,
      ...body([0x41, 0x80, 0x20]),
      ...body([
        0x20, 0x00, 0x41, 0x80, 0x08, 0x36, 0x02, 0x00,
        0x20, 0x00, 0x41, text.length, 0x36, 0x02, 0x04,
        0x41, 0x00,
      ]),
      ...body([0x41, 0x00]),
    ]),
    ...section(11, [0x01, 0x00, 0x41, 0x80, 0x08, 0x0b, text.length, ...text]),
  ]);
}

test("a serialization this host does not speak is refused at load, never read as JSON", async () => {
  const store: HostStore = { read: () => undefined, write: (path) => path };
  for (const serialization of ["application/x-flexbuffers", "application/protobuf", "text/plain"]) {
    const guest = await instantiate(manifestOnly(JSON.stringify({ serialization })), store);
    assert.throws(
      () => guest.manifest(),
      (error) =>
        error instanceof StoreError &&
        error.code === status.INVALID_ARGUMENT &&
        error.detail.kind === "invalid_argument" &&
        error.message.includes(`'${serialization}'`) &&
        SERIALIZATIONS.every((spoken) => error.message.includes(spoken)),
      serialization,
    );
  }
  // As natively, no serialization (or a non-string one) is the
  // definition's: plain JSON by default.
  for (const manifest of ["{}", '{"serialization":7}']) {
    const guest = await instantiate(manifestOnly(manifest), store);
    assert.doesNotThrow(() => guest.manifest(), manifest);
    const declared = await instantiate(manifestOnly(manifest), store, { serialization: "application/x-flexbuffers" });
    assert.throws(() => declared.manifest(), (error) => error instanceof StoreError && error.code === status.INVALID_ARGUMENT, manifest);
  }
});

test("a management spawn's manifest naming no serialization speaks its definition's", async () => {
  const mgmt = new ManagementStore();
  const artifact = await mgmt.write("blobs", manifestOnly("{}"));
  await assert.rejects(
    mgmt.write("instances", {
      assembly: "a",
      blocks: { b: { artifact, serialization: "application/x-flexbuffers" } },
      public: "b",
    }),
    (error) => error instanceof StoreError && error.code === status.INVALID_ARGUMENT && /flexbuffers/.test(error.message),
  );
  mgmt.close();
});

test("a management store refuses to spawn a guest of a serialization it does not speak", async () => {
  const mgmt = new ManagementStore();
  const artifact = await mgmt.write("blobs", manifestOnly('{"serialization":"application/x-flexbuffers"}'));
  await assert.rejects(
    mgmt.write("instances", { assembly: "a", blocks: { b: { artifact } }, public: "b" }),
    (error) => error instanceof StoreError && error.code === status.INVALID_ARGUMENT && /flexbuffers/.test(error.message),
  );
  mgmt.close();
});
