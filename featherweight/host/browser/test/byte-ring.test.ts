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
  const ring = new ByteRing(createRing(4));
  assert.equal(ring.room(), 4);
  assert.equal(ring.tryWrite(bytes(1, 2, 3)), 3);
  assert.equal(ring.writeAll(bytes(4, 5, 6)), false, "all or nothing");
  assert.equal(ring.tryWrite(bytes(4, 5, 6)), 1, "what fits");
  assert.equal(ring.room(), 0);
  assert.deepEqual(ring.tryRead(3), bytes(1, 2, 3));
  assert.equal(ring.writeAll(bytes(7, 8, 9)), true);
  assert.deepEqual(ring.tryRead(10), bytes(4, 7, 8, 9), "across the wrap");
  assert.equal(ring.tryRead(1), undefined, "nothing yet");
  ring.tryWrite(bytes(1));
  ring.close();
  assert.throws(() => ring.tryWrite(bytes(2)), /closed/);
  assert.deepEqual(ring.tryRead(4), bytes(1), "drains before EOF");
  assert.deepEqual(ring.tryRead(4), new Uint8Array(0), "EOF");
  assert.equal(ring.read(4, 0)?.length, 0);
  for (const bad of [0, 5, 12, 2 ** 31]) assert.throws(() => createRing(bad), RangeError);
});

test("positions stay right across the counts' 2^32 wrap", () => {
  const sab = createRing(8);
  // Start both counts three bytes short of 2^32.
  const header = new Int32Array(sab, 0, 4);
  header[0] = -3;
  header[1] = -3;
  const ring = new ByteRing(sab);
  for (let round = 0; round < 4; round += 1) {
    const chunk = bytes(round, round + 1, round + 2, round + 3, round + 4);
    assert.equal(ring.room(), 8);
    assert.equal(ring.writeAll(chunk), true);
    assert.equal(ring.available(), 5);
    assert.deepEqual(ring.tryRead(8), chunk, `round ${round}`);
  }
});

test("a close wakes a parked reader: no lost wakeup", async () => {
  for (let i = 0; i < 20; i += 1) {
    const sab = createRing(4);
    const ring = new ByteRing(sab);
    const module = new URL("../byte-ring.ts", import.meta.url).href;
    const worker = new Worker(
      `import { ByteRing } from ${JSON.stringify(module)};
       import { parentPort, workerData } from "node:worker_threads";
       const ring = new ByteRing(workerData);
       parentPort.postMessage("parking");
       const got = ring.read(4, 5000);
       parentPort.postMessage(got === undefined ? "timed out" : got.length);`,
      { eval: true, workerData: sab },
    );
    const answers: unknown[] = [];
    const done = new Promise<void>((resolve) =>
      worker.on("message", (m) => {
        answers.push(m);
        if (answers.length === 2) resolve();
      }),
    );
    try {
      // Close right as the reader parks (or just before): it must see EOF.
      await new Promise((resolve) => worker.once("message", resolve));
      ring.close();
      await done;
      assert.deepEqual(answers, ["parking", 0]);
    } finally {
      // Whatever failed, no parked worker outlives the test.
      await worker.terminate();
    }
  }
});

test("a parked reader wakes on a write; a full writer on a read", async (t) => {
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
  t.after(async () => {
    await worker.terminate();
  });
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

test("base64 decodes canonical text only, in linear time", () => {
  assert.deepEqual(fromBase64(""), bytes());
  assert.deepEqual(fromBase64("AAEC"), bytes(0, 1, 2));
  assert.deepEqual(fromBase64("AAE="), bytes(0, 1));
  assert.deepEqual(fromBase64("/w=="), bytes(255));
  // Nonzero pad bits: not what any bytes encode to.
  assert.equal(fromBase64("AB=="), undefined);
  assert.equal(fromBase64("AAF="), undefined);
  // `=` anywhere but the last one or two characters, or three of them.
  assert.equal(fromBase64("A=AA"), undefined);
  assert.equal(fromBase64("AA=A"), undefined);
  assert.equal(fromBase64("AA==AAAA"), undefined);
  assert.equal(fromBase64("A==="), undefined);
  assert.equal(fromBase64("===="), undefined);
  // Not the alphabet: URL-safe letters, whitespace, non-ASCII.
  assert.equal(fromBase64("-_8="), undefined);
  assert.equal(fromBase64("AA A"), undefined);
  assert.equal(fromBase64("AAé="), undefined);
  assert.equal(fromBase64("AAĀ="), undefined);
  // Round trips, every length mod 3, and a large payload quickly.
  for (let n = 0; n < 40; n += 1) {
    const data = Uint8Array.from({ length: n }, (_, i) => (i * 37 + n) & 0xff);
    const text = Buffer.from(data).toString("base64");
    assert.deepEqual(fromBase64(text), data, text);
  }
  const big = new Uint8Array(4 << 20).fill(0x2e);
  const started = performance.now();
  assert.equal(fromBase64(Buffer.from(big).toString("base64"))?.length, big.length);
  assert.ok(performance.now() - started < 2000, "linear time");
});
