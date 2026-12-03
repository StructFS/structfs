// StructFS core-binding SDK for AssemblyScript
// (isotope/spec/11-core-wasm-binding.md).
//
// This file is the ENTIRE ABI surface — everything above it is ordinary
// library code. Compile with plain `asc` targeting wasm; export
// `manifest` and `run` from your block module alongside this SDK's
// `block_alloc`.
//
// Reference implementation: exercised against the spec's contract, not
// yet wired into this repo's CI (no AssemblyScript toolchain here).

@external("structfs", "read")
declare function structfs_read(p: usize, pl: i32, ret: usize): i32;
@external("structfs", "write")
declare function structfs_write(p: usize, pl: i32, d: usize, dl: i32, ret: usize): i32;
// The byte-payload forms (spec 11, *Byte payloads*): a byte string with no
// codec. A module that never calls them does not import them.
@external("structfs", "read_bytes")
declare function structfs_read_bytes(p: usize, pl: i32, ret: usize): i32;
@external("structfs", "write_bytes")
declare function structfs_write_bytes(p: usize, pl: i32, d: usize, dl: i32, ret: usize): i32;

/** The guest's one obligation: hand the host writable memory. */
export function block_alloc(len: i32): usize {
  return heap.alloc(len);
}

function takeRet(ret: usize): Uint8Array {
  const ptr = load<u32>(ret);
  const len = load<u32>(ret + 4);
  const out = new Uint8Array(len as i32);
  if (len > 0) {
    memory.copy(out.dataStart, ptr, len);
    heap.free(ptr);
  }
  return out;
}

function message(ret: usize): string {
  const bytes = takeRet(ret);
  return String.UTF8.decodeUnsafe(bytes.dataStart, bytes.length);
}

/**
 * StructFS read: the bytes, or null when absent. Throws on error — and on
 * status 3, a value the declared serialization cannot carry, whose message
 * is then that value in Value JSON v1 (spec 11).
 */
export function read(path: string): Uint8Array | null {
  const p = String.UTF8.encode(path);
  const ret = heap.alloc(8);
  const status = structfs_read(changetype<usize>(p), p.byteLength, ret);
  if (status == 0) {
    const out = takeRet(ret);
    heap.free(ret);
    return out;
  }
  if (status == 1) {
    heap.free(ret);
    return null;
  }
  const msg = message(ret);
  heap.free(ret);
  throw new Error(msg); // status carries the typed taxonomy (spec 11)
}

/** StructFS write: the result path. Throws on error. */
export function write(path: string, data: Uint8Array): string {
  const p = String.UTF8.encode(path);
  const ret = heap.alloc(8);
  const status = structfs_write(
    changetype<usize>(p), p.byteLength,
    data.dataStart, data.length,
    ret,
  );
  const result = status == 0 ? message(ret) : "";
  if (status != 0) {
    const msg = message(ret);
    heap.free(ret);
    throw new Error(msg);
  }
  heap.free(ret);
  return result;
}

/** A byte string's bytes, as they are. */
export const RAW_BYTES: i32 = 0;
/** Another value, in the block's declared serialization. */
export const RAW_ENCODED: i32 = 2;
/** Another value the declared serialization cannot carry, in Value JSON v1. */
export const RAW_TAGGED: i32 = 3;

/** What readBytes found: its `status` (RAW_BYTES, RAW_ENCODED or RAW_TAGGED) and payload. */
export class RawRead {
  constructor(public status: i32, public data: Uint8Array) {}
}

/**
 * StructFS read of a byte string, with no codec: a RawRead (the read
 * happened once — what it consumed is here), or null when absent. Throws on
 * error.
 */
export function readBytes(path: string): RawRead | null {
  const p = String.UTF8.encode(path);
  const ret = heap.alloc(8);
  store<u64>(ret, 0);
  const status = structfs_read_bytes(changetype<usize>(p), p.byteLength, ret);
  if (status == 1) {
    heap.free(ret);
    return null;
  }
  if (status == RAW_BYTES || status == RAW_ENCODED || status == RAW_TAGGED) {
    const out = takeRet(ret);
    heap.free(ret);
    return new RawRead(status, out);
  }
  const msg = message(ret);
  heap.free(ret);
  throw new Error(msg);
}

/** StructFS write of a byte string, with no codec: the result path. Throws on error. */
export function writeBytes(path: string, data: Uint8Array): string {
  const p = String.UTF8.encode(path);
  const ret = heap.alloc(8);
  store<u64>(ret, 0);
  const status = structfs_write_bytes(
    changetype<usize>(p), p.byteLength,
    data.dataStart, data.length,
    ret,
  );
  const msg = message(ret);
  heap.free(ret);
  if (status != 0) throw new Error(msg);
  return msg;
}
