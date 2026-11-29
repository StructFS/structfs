// The byte ring: bounded, honest about room, wrapping, EOF, and a parked
// consumer woken by the producer without a lost wakeup.

import assert from "node:assert/strict";
import { test } from "node:test";
import { Worker } from "node:worker_threads";

import { ByteRing, createRing } from "../byte-ring.ts";
import { decodeValueJson, encodeValueJson, fromBase64 } from "../value-json.ts";
import { JsonFloat, RawJson, StoreError } from "../structfs-host.ts";

const bytes = (...values: number[]): Uint8Array => Uint8Array.from(values);

test("a ring takes what fits, never more, and wraps", () => {
  const ring = new ByteRing(createRing(5));
  assert.equal(ring.room(), 5);
  assert.equal(ring.tryWrite(bytes(1, 2, 3)), 3);
  assert.equal(ring.writeAll(bytes(4, 5, 6)), false, "all or nothing");
  assert.equal(ring.tryWrite(bytes(4, 5, 6)), 2, "what fits");
  assert.equal(ring.room(), 0);
  assert.deepEqual(ring.tryRead(4), bytes(1, 2, 3, 4));
  assert.equal(ring.writeAll(bytes(7, 8, 9)), true);
  assert.deepEqual(ring.tryRead(10), bytes(5, 7, 8, 9), "across the wrap");
  assert.equal(ring.tryRead(1), undefined, "nothing yet");
  ring.tryWrite(bytes(1));
  ring.close();
  assert.throws(() => ring.tryWrite(bytes(2)), /closed/);
  assert.deepEqual(ring.tryRead(4), bytes(1), "drains before EOF");
  assert.deepEqual(ring.tryRead(4), new Uint8Array(0), "EOF");
  assert.equal(ring.read(4, 0)?.length, 0);
  assert.throws(() => createRing(0), RangeError);
});

test("a parked reader wakes on a write; a full writer on a read", async () => {
  const sab = createRing(4);
  const ring = new ByteRing(sab);
  const module = new URL("../byte-ring.ts", import.meta.url).href;
  const worker = new Worker(
    `import { ByteRing } from ${JSON.stringify(module)};
     import { parentPort, workerData } from "node:worker_threads";
     const ring = new ByteRing(workerData);
     parentPort.postMessage("parked");
     const got = ring.readExactly(10);
     const timedOut = ring.read(1, 20);
     parentPort.postMessage({ got: Array.from(got), timedOut: timedOut === undefined });`,
    { eval: true, workerData: sab },
  );
  const messages: unknown[] = [];
  const done = new Promise<void>((resolve) => worker.on("message", (m) => {
    messages.push(m);
    if (messages.length === 2) resolve();
  }));
  await new Promise((resolve) => worker.once("message", resolve));
  // Ten bytes through a four-byte ring: the producer waits for room.
  const payload = bytes(0, 1, 2, 3, 4, 5, 6, 7, 8, 9);
  let at = 0;
  while (at < payload.length) {
    at += ring.tryWrite(payload.subarray(at));
    if (at < payload.length) await ring.waitRoom();
  }
  await done;
  assert.deepEqual(messages[1], { got: Array.from(payload), timedOut: true });
  await worker.terminate();
});

test("tagged Value JSON round-trips every kind, canonically", () => {
  const value = {
    z: [null, true, 1, -9007199254740993n, new JsonFloat(1), "a\u0001\"\\é"],
    a: bytes(0, 255),
    big: new RawJson("18446744073709551615"),
    f: 0.1,
  };
  const text = encodeValueJson(value);
  assert.equal(
    text,
    '["structfs-value",1,["map",[["a",["bytes","AP8="]],["big",["int","18446744073709551615"]],' +
      '["f",["float","3fb999999999999a"]],["z",["array",[["null"],["bool",true],["int","1"],' +
      '["int","-9007199254740993"],["float","3ff0000000000000"],["string","a\\u0001\\"\\\\é"]]]]]]]',
  );
  assert.equal(encodeValueJson(decodeValueJson(text)), text);
  const kind = (text: string): string | undefined => {
    try {
      decodeValueJson(text);
      return undefined;
    } catch (error) {
      return error instanceof StoreError ? error.detail.codec?.kind : "?";
    }
  };
  assert.equal(kind("["), "syntax");
  assert.equal(kind('["structfs-value",2,["null"]]'), "unsupported_version");
  assert.equal(kind('["structfs-value",1.0,["null"]]'), "invalid_node");
  assert.equal(kind('["structfs-value",1,["int","01"]]'), "invalid_node");
  assert.equal(kind('["structfs-value",1,["int","18446744073709551616"]]'), "out_of_range");
  assert.equal(kind('["structfs-value",1,["bytes","AB=="]]'), "invalid_base64");
  assert.equal(kind('["structfs-value",1,["map",[["a",["null"]],["a",["null"]]]]]'), "duplicate_key");
  assert.equal(kind('["structfs-value",1,["string","\\ud800"]]'), "invalid_unicode");
  assert.equal(kind('["structfs-value",1,{"null":1}]'), "invalid_node");
  assert.deepEqual(fromBase64("AA=="), bytes(0));
  assert.equal(fromBase64("AA"), undefined);
});
