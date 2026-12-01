// Spec 11's declared memory and null block_alloc, in the browser host:
// `manifest()` admits a guest's `memory.max` against the host's ceiling
// and the guest's initial memory, and a block_alloc answering 0 traps.
//
// The guests are assembled here, byte by byte: a memory of `pages`
// pages, a constant block_alloc, a static manifest, and a run() that
// returns 0.

import assert from "node:assert/strict";
import { test } from "node:test";

import {
  admitDeclaredMemory,
  GuestContractError,
  instantiate,
  status,
  StoreError,
  unsigned,
  type HostStore,
} from "../structfs-host.ts";

const PAGE = 65536;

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

const name = (text: string): number[] => {
  const bytes = [...new TextEncoder().encode(text)];
  return [...uleb(bytes.length), ...bytes];
};

const section = (id: number, content: number[]): number[] => [id, ...uleb(content.length), ...content];

const body = (code: number[]): number[] => {
  const full = [0x00, ...code, 0x0b];
  return [...uleb(full.length), ...full];
};

/// A spec 11 guest: `pages` of memory, block_alloc answering `allocAt`,
/// and `manifest` at address 1024.
function guest(manifest: string, pages: number, allocAt = 4096): Uint8Array {
  const text = [...new TextEncoder().encode(manifest)];
  const bytes = [
    0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00,
    // Types: (i32) -> i32, () -> i32.
    ...section(1, [0x02, 0x60, 0x01, 0x7f, 0x01, 0x7f, 0x60, 0x00, 0x01, 0x7f]),
    // Functions: block_alloc, manifest, run.
    ...section(3, [0x03, 0x00, 0x00, 0x01]),
    ...section(5, [0x01, 0x00, ...uleb(pages)]),
    ...section(7, [
      0x04,
      ...name("memory"), 0x02, 0x00,
      ...name("block_alloc"), 0x00, 0x00,
      ...name("manifest"), 0x00, 0x01,
      ...name("run"), 0x00, 0x02,
    ]),
    ...section(10, [
      0x03,
      ...body([0x41, ...sleb(allocAt)]),
      ...body([
        0x20, 0x00, 0x41, ...sleb(1024), 0x36, 0x02, 0x00,
        0x20, 0x00, 0x41, ...sleb(text.length), 0x36, 0x02, 0x04,
        0x41, 0x00,
      ]),
      ...body([0x41, 0x00]),
    ]),
    ...section(11, [0x01, 0x00, 0x41, ...sleb(1024), 0x0b, ...uleb(text.length), ...text]),
  ];
  return new Uint8Array(bytes);
}

const store: HostStore = {
  read: () => undefined,
  write: (path) => path,
};

const resourceLimit = (error: unknown, ...numbers: number[]): boolean =>
  error instanceof StoreError &&
  error.code === status.RESOURCE_LIMIT &&
  numbers.every((n) => error.message.includes(String(n)));

test("a declared need within the ceiling is admitted", async () => {
  const declared = await instantiate(
    guest('{"serialization":"application/json","memory":{"max":2097152}}', 1),
    store,
  );
  assert.equal((declared.manifest().memory as { max: number }).max, 2097152);
  assert.equal(declared.run(), 0);
  // Undeclared: nothing to admit (a browser cannot cap growth).
  const undeclared = await instantiate(guest('{"serialization":"application/json"}', 1), store);
  assert.equal(undeclared.manifest().memory, undefined);
});

test("a declared need above the host's ceiling is a typed resource_limit", async () => {
  const declared = await instantiate(
    guest('{"memory":{"max":2097152}}', 1),
    store,
    { memoryCeiling: PAGE * 16 },
  );
  assert.throws(() => declared.manifest(), (error) => resourceLimit(error, 2097152, PAGE * 16));
});

test("an initial memory above the declared need is a typed resource_limit", async () => {
  const declared = await instantiate(guest('{"memory":{"max":65536}}', 4), store);
  assert.throws(() => declared.manifest(), (error) => resourceLimit(error, 4 * PAGE, PAGE));
});

test("a malformed declaration is a manifest error", () => {
  for (const memory of [5, { max: 0 }, { max: -1 }, { max: "1G" }]) {
    assert.throws(
      () => admitDeclaredMemory({ memory }, Number.MAX_SAFE_INTEGER, 0),
      /manifest error/,
      JSON.stringify(memory),
    );
  }
});

/// A guest of 2 GiB + 64 KiB whose run() reads the path `answer`, which
/// it keeps at address 2^31 (an i32 that JS receives as negative), and
/// returns the status.
function highPathGuest(): Uint8Array {
  const high = -2147483648; // 0x80000000 as an i32
  const manifest = [...new TextEncoder().encode("{}")];
  const answer = [...new TextEncoder().encode("answer")];
  const bytes = [
    0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00,
    // Types: (i32) -> i32, () -> i32, (i32 i32 i32) -> i32.
    ...section(1, [
      0x03, 0x60, 0x01, 0x7f, 0x01, 0x7f, 0x60, 0x00, 0x01, 0x7f,
      0x60, 0x03, 0x7f, 0x7f, 0x7f, 0x01, 0x7f,
    ]),
    ...section(2, [0x01, ...name("structfs"), ...name("read"), 0x00, 0x02]),
    ...section(3, [0x03, 0x00, 0x00, 0x01]),
    ...section(5, [0x01, 0x00, ...uleb(32769)]),
    ...section(7, [
      0x04,
      ...name("memory"), 0x02, 0x00,
      ...name("block_alloc"), 0x00, 0x01,
      ...name("manifest"), 0x00, 0x02,
      ...name("run"), 0x00, 0x03,
    ]),
    ...section(10, [
      0x03,
      ...body([0x41, ...sleb(4096)]),
      ...body([
        0x20, 0x00, 0x41, ...sleb(1024), 0x36, 0x02, 0x00,
        0x20, 0x00, 0x41, ...sleb(manifest.length), 0x36, 0x02, 0x04,
        0x41, 0x00,
      ]),
      ...body([0x41, ...sleb(high), 0x41, ...sleb(answer.length), 0x41, ...sleb(2048), 0x10, 0x00]),
    ]),
    ...section(11, [
      0x02,
      0x00, 0x41, ...sleb(1024), 0x0b, ...uleb(manifest.length), ...manifest,
      0x00, 0x41, ...sleb(high), 0x0b, ...uleb(answer.length), ...answer,
    ]),
  ];
  return new Uint8Array(bytes);
}

test("addresses are unsigned: i32 values at or above 2 GiB", () => {
  assert.equal(unsigned(-2147483648), 2147483648);
  assert.equal(unsigned(-1), 4294967295);
  assert.equal(unsigned(4096), 4096);
});

test("an import's path above 2 GiB is read where it is", async () => {
  const seen: string[] = [];
  const answering: HostStore = {
    read: (path) => {
      seen.push(path);
      return path === "answer" ? 42 : undefined;
    },
    write: (path) => path,
  };
  const reader = await instantiate(highPathGuest(), answering);
  assert.equal(reader.run(), status.OK);
  assert.deepEqual(seen, ["answer"]);
});

test("a block_alloc answering 0 traps instead of being written through", async () => {
  const nulled = await instantiate(guest("{}", 1, 0), store);
  assert.throws(() => nulled.manifest(), GuestContractError);
});
