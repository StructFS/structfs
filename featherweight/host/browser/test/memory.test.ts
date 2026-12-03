// What a capture and a restore copy (zaqaru prototype, problem 6: 2–2.8 GB
// for one instance, a checkpoint and a fork). A capture copies a page only
// to store it new, never every page it hashes; a restore writes only the
// pages it must. test/memory-bench.ts measures the whole (RSS) by hand.

import assert from "node:assert/strict";
import { test } from "node:test";

import { Archive, PAGE_SIZE } from "../archive.ts";
import { capturePages, CaptureJob, restoreInto, Tracker, type BlockPlan } from "../checkpoint.ts";

/// A memory view counting the copies taken of it (subarrays count into
/// the same tally).
class Counting extends Uint8Array<ArrayBuffer> {
  static copies = 0;
  override slice(start?: number, end?: number): Uint8Array<ArrayBuffer> {
    Counting.copies += 1;
    return new Uint8Array(this.subarray(start, end));
  }
}

const filled = (pages: number): Uint8Array<ArrayBuffer> => {
  const data = new Uint8Array(pages * PAGE_SIZE);
  const words = new Uint32Array(data.buffer);
  for (let i = 0; i < words.length; i += 1) words[i] = i + 1;
  return data;
};

test("a capture copies only the pages it stores new", async () => {
  const pages = 64;
  const memory = new Counting(filled(pages).buffer);
  // Two zero pages are neither copied nor stored.
  memory.fill(0, 3 * PAGE_SIZE, 5 * PAGE_SIZE);
  const archive = new Archive();
  const tracker = new Tracker();
  const capture = async (): Promise<number> => {
    Counting.copies = 0;
    const job = new CaptureJob(archive);
    await capturePages(memory, tracker, undefined, new Set(), job);
    // As committed (its pages stay, held by its references): the next
    // capture is incremental against it.
    job.committed = true;
    return Counting.copies;
  };
  assert.equal(await capture(), pages - 2, "the first capture copies each page it stores");
  // No hint: every page is hashed again, and none is copied (the store
  // holds them all). Before, each page hashed was copied, and the copies
  // held to the capture's end: a whole memory per capture.
  assert.equal(await capture(), 0);
  // One page changed: one copy.
  memory[10 * PAGE_SIZE] = 0xff;
  assert.equal(await capture(), 1);
});

test("a restore zeroes what is not zero below the initial memory; grown pages are zero as grown", async () => {
  const archive = new Archive();
  const source = filled(1);
  const name = "sha256_" + "0".repeat(64);
  archive.insert("pages", name, source);
  // A fresh memory of 4 pages, its page 1 holding a data segment (16
  // bytes of 7 at 65536).
  const module = new Uint8Array([
    0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00,
    0x05, 0x03, 0x01, 0x00, 0x04,
    0x07, 0x0a, 0x01, 0x06, ...new TextEncoder().encode("memory"), 0x02, 0x00,
    0x0b, 0x18, 0x01, 0x00, 0x41, 0x80, 0x80, 0x04, 0x0b, 0x10, ...new Array<number>(16).fill(7),
  ]);
  const { instance } = await WebAssembly.instantiate(module, {});
  const memory = instance.exports["memory"] as WebAssembly.Memory;
  assert.equal(new Uint8Array(memory.buffer)[PAGE_SIZE], 7);
  const plan = { size: 16, pages: new Map([[0, name], [12, name]]), globals: {} } as unknown as BlockPlan;
  restoreInto(memory, new Map(), plan, archive);
  const data = new Uint8Array(memory.buffer);
  assert.equal(data.length, 16 * PAGE_SIZE);
  assert.deepEqual(data.subarray(0, PAGE_SIZE), source);
  assert.deepEqual(data.subarray(12 * PAGE_SIZE, 13 * PAGE_SIZE), source);
  // The data segment's page, not in the image, is zero; so is every other.
  for (const page of [1, 2, 3, 4, 11, 13, 15]) {
    assert.ok(data.subarray(page * PAGE_SIZE, (page + 1) * PAGE_SIZE).every((b) => b === 0), `page ${page}`);
  }
});
