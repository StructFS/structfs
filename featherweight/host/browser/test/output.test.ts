// ManagementOptions.output and .log (zaqaru prototype, problem 6): an
// embedder sees every instance's standard output and error, its console
// bytes, and its log lines.
//
// The guest is assembled here, byte by byte: a turn-driven Block whose
// first turn writes stdout, stderr and a log line through `write`, two
// console `tx` writes that split one UTF-8 character through
// `write_bytes`, and finishes.

import assert from "node:assert/strict";
import { test } from "node:test";

import { ManagementStore } from "../manage.ts";
import type { StoreValue } from "../structfs-host.ts";

const utf8 = (text: string): number[] => [...new TextEncoder().encode(text)];

function uleb(n: number): number[] {
  const out: number[] = [];
  do {
    let byte = n & 0x7f;
    n = Math.floor(n / 128);
    if (n !== 0) byte |= 0x80;
    out.push(byte);
  } while (n !== 0);
  return out;
}

function sleb(n: number): number[] {
  const out: number[] = [];
  for (;;) {
    const byte = n & 0x7f;
    n >>= 7;
    const done = (n === 0 && (byte & 0x40) === 0) || (n === -1 && (byte & 0x40) !== 0);
    out.push(done ? byte : byte | 0x80);
    if (done) return out;
  }
}

const name = (text: string): number[] => [...uleb(utf8(text).length), ...utf8(text)];
const section = (id: number, content: number[]): number[] => [id, ...uleb(content.length), ...content];
const body = (code: number[]): number[] => {
  const full = [0x00, ...code, 0x0b];
  return [...uleb(full.length), ...full];
};
const i32 = (n: number): number[] => [0x41, ...sleb(n)];

/// The writes the guest's one turn makes: [import, path, data].
const WRITES: [number, string, number[]][] = [
  [0, "iso/stdio/stdout", utf8('"hi"')],
  [0, "iso/stdio/stderr", utf8('"oops"')],
  [0, "iso/log/info", utf8('"note"')],
  // "✓" is e2 9c 93: two writes split it.
  [1, "iso/console/tx", [0xe2, 0x9c]],
  [1, "iso/console/tx", [0x93]],
];

function outputGuest(): Uint8Array {
  const manifest = utf8('{"serialization":"application/json","turn":{"unit":"ticks"}}');
  const data: number[][] = [];
  const calls: number[] = [];
  let at = 2048;
  const place = (bytes: number[]): number => {
    const where = at;
    data.push([0x00, ...i32(where), 0x0b, ...uleb(bytes.length), ...bytes]);
    at += bytes.length + 8;
    return where;
  };
  for (const [fn, path, payload] of WRITES) {
    const p = place(utf8(path));
    const d = place(payload);
    calls.push(...i32(p), ...i32(path.length), ...i32(d), ...i32(payload.length), ...i32(1024), 0x10, fn, 0x1a);
  }
  const manifestAt = place(manifest);
  return new Uint8Array([
    0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00,
    // Types: (i32) -> i32; (i32 i32 i32 i32 i32) -> i32; (i64) -> i32.
    ...section(1, [
      0x03,
      0x60, 0x01, 0x7f, 0x01, 0x7f,
      0x60, 0x05, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x01, 0x7f,
      0x60, 0x01, 0x7e, 0x01, 0x7f,
    ]),
    ...section(2, [
      0x02,
      ...name("structfs"), ...name("write"), 0x00, 0x01,
      ...name("structfs"), ...name("write_bytes"), 0x00, 0x01,
    ]),
    // Functions 2, 3, 4: block_alloc, manifest, turn.
    ...section(3, [0x03, 0x00, 0x00, 0x02]),
    ...section(5, [0x01, 0x00, 0x01]),
    ...section(7, [
      0x04,
      ...name("memory"), 0x02, 0x00,
      ...name("block_alloc"), 0x00, 0x02,
      ...name("manifest"), 0x00, 0x03,
      ...name("turn"), 0x00, 0x04,
    ]),
    ...section(10, [
      0x03,
      // Every answer lands at 8192: none is read.
      ...body(i32(8192)),
      ...body([
        0x20, 0x00, ...i32(manifestAt), 0x36, 0x02, 0x00,
        0x20, 0x00, ...i32(manifest.length), 0x36, 0x02, 0x04,
        ...i32(0),
      ]),
      // Finished (2) after its writes.
      ...body([...calls, ...i32(2)]),
    ]),
    ...section(11, [data.length, ...data.flat()]),
  ]);
}

const definition = (artifact: string): Record<string, unknown> => ({
  assembly: "out",
  blocks: { b: { artifact } },
  public: "b",
});

test("the output and log hooks see every instance's output, as written", async () => {
  const output: [string, string, number[]][] = [];
  const logs: [string, string, StoreValue][] = [];
  const mgmt = new ManagementStore({
    output: (block, stream, bytes) => output.push([block, stream, [...bytes]]),
    log: (block, level, value) => logs.push([block, level, value]),
  });
  const artifact = await mgmt.write("blobs", outputGuest());
  const inst = await mgmt.write("instances", definition(String(artifact)));
  await mgmt.read(`${String(inst)}/wait`);
  assert.deepEqual(output, [
    ["out/b", "stdout", utf8("hi")],
    ["out/b", "stderr", utf8("oops")],
    ["out/b", "stdout", [0xe2, 0x9c]],
    ["out/b", "stdout", [0x93]],
  ]);
  assert.deepEqual(logs, [["out/b", "info", "note"]]);
  mgmt.close();
});

test("without the hooks the output is discarded", async () => {
  const mgmt = new ManagementStore();
  const artifact = await mgmt.write("blobs", outputGuest());
  const inst = await mgmt.write("instances", definition(String(artifact)));
  await mgmt.read(`${String(inst)}/wait`);
  const ended = (await mgmt.read(String(inst))) as Record<string, unknown>;
  assert.equal(ended["state"], "stopped", JSON.stringify(ended));
  assert.equal(ended["code"], 0);
  mgmt.close();
});
