// A bounded single-producer, single-consumer byte ring over a
// SharedArrayBuffer: how bytes reach a guest whose worker is parked in
// Atomics.wait and so can process no postMessage.
//
// The consumer (the guest's worker) may park until bytes arrive
// (`read`, Atomics.wait); the producer (the main thread, which must never
// block) writes what fits now (`tryWrite`, `writeAll`) and, when the ring
// is full, is told of room asynchronously (`room` → Atomics.waitAsync,
// or a timer where the platform lacks it). Every store of an index is
// followed by Atomics.notify on it, and every wait waits on the value it
// last loaded, so a write between the consumer's check and its park
// makes the park return at once: no lost wakeup. `close` is the
// producer's EOF: a read of a drained, closed ring answers empty bytes.
//
// Room is honest: `room()` is exactly what `tryWrite` would take now, and
// nothing is ever overwritten or grown — the ring holds at most its
// capacity. Used by the network channel (net-grant.ts / net-client.ts),
// which frames its answers in it; reusable for any page → guest byte
// stream (console input, say).
//
// Layout: Int32Array [write count, read count, closed], then the bytes.
// The counts run modulo 2^32; the capacity is below 2^31.

const HEADER = 3;
const WRITE = 0;
const READ = 1;
const CLOSED = 2;

/// A ring of `capacity` bytes, to share between the producer and the
/// consumer (each wraps it in a `ByteRing`).
export function createRing(capacity = 1 << 20): SharedArrayBuffer {
  if (!Number.isInteger(capacity) || capacity <= 0 || capacity >= 2 ** 31) {
    throw new RangeError(`ring capacity must be in 1..2^31, not ${capacity}`);
  }
  return new SharedArrayBuffer(HEADER * 4 + capacity);
}

type WaitAsync = (
  array: Int32Array,
  index: number,
  value: number,
  timeout?: number,
) => { async: boolean; value: Promise<string> | string };

export class ByteRing {
  private readonly header: Int32Array;
  private readonly bytes: Uint8Array;

  constructor(sab: SharedArrayBuffer) {
    this.header = new Int32Array(sab, 0, HEADER);
    this.bytes = new Uint8Array(sab, HEADER * 4);
  }

  get capacity(): number {
    return this.bytes.length;
  }

  /// Bytes a read would take now.
  available(): number {
    return (Atomics.load(this.header, WRITE) - Atomics.load(this.header, READ)) >>> 0;
  }

  /// Bytes a write would take now.
  room(): number {
    return this.capacity - this.available();
  }

  closed(): boolean {
    return Atomics.load(this.header, CLOSED) !== 0;
  }

  /// Copy `bytes` in at the producer's position (they fit).
  private put(bytes: Uint8Array): void {
    const at = Atomics.load(this.header, WRITE) >>> 0;
    const start = at % this.capacity;
    const first = Math.min(bytes.length, this.capacity - start);
    this.bytes.set(bytes.subarray(0, first), start);
    this.bytes.set(bytes.subarray(first), 0);
    Atomics.store(this.header, WRITE, (at + bytes.length) | 0);
    Atomics.notify(this.header, WRITE);
  }

  /// Write what fits now (the producer never blocks); answers how many
  /// bytes were taken. Writing after `close` is refused.
  tryWrite(bytes: Uint8Array): number {
    if (this.closed()) throw new Error("the ring is closed");
    const n = Math.min(bytes.length, this.room());
    if (n > 0) this.put(bytes.subarray(0, n));
    return n;
  }

  /// Write all of `bytes`, or nothing (`false`) when they do not fit now.
  writeAll(bytes: Uint8Array): boolean {
    if (this.closed()) throw new Error("the ring is closed");
    if (bytes.length > this.room()) return false;
    if (bytes.length > 0) this.put(bytes);
    return true;
  }

  /// The producer's EOF: the consumer drains what is left, then reads
  /// empty bytes.
  close(): void {
    Atomics.store(this.header, CLOSED, 1);
    Atomics.notify(this.header, WRITE);
  }

  /// Take at most `max` bytes now: `undefined` when there are none yet,
  /// empty bytes at EOF.
  tryRead(max: number): Uint8Array | undefined {
    const n = Math.min(max, this.available());
    if (n === 0) return this.closed() && this.available() === 0 ? new Uint8Array(0) : undefined;
    const at = Atomics.load(this.header, READ) >>> 0;
    const start = at % this.capacity;
    const out = new Uint8Array(n);
    const first = Math.min(n, this.capacity - start);
    out.set(this.bytes.subarray(start, start + first), 0);
    out.set(this.bytes.subarray(0, n - first), first);
    Atomics.store(this.header, READ, (at + n) | 0);
    Atomics.notify(this.header, READ);
    return out;
  }

  /// Take at most `max` bytes, parking (Atomics.wait: a worker only) until
  /// some arrive or the ring closes; `undefined` when `timeoutMs` passed
  /// first.
  read(max: number, timeoutMs?: number): Uint8Array | undefined {
    const deadline = timeoutMs === undefined ? undefined : performance.now() + timeoutMs;
    for (;;) {
      const seen = Atomics.load(this.header, WRITE);
      const got = this.tryRead(max);
      if (got !== undefined) return got;
      const left = deadline === undefined ? undefined : deadline - performance.now();
      if (left !== undefined && left <= 0) return undefined;
      // Returns at once if the producer wrote (or closed) since `seen`.
      Atomics.wait(this.header, WRITE, seen, left);
    }
  }

  /// Exactly `n` bytes, parking as needed; fewer only at EOF.
  readExactly(n: number): Uint8Array {
    const out = new Uint8Array(n);
    let at = 0;
    while (at < n) {
      const got = this.read(n - at) as Uint8Array;
      if (got.length === 0) return out.subarray(0, at);
      out.set(got, at);
      at += got.length;
    }
    return out;
  }

  /// Resolves once the ring has room for `bytes` more (at most its
  /// capacity), without blocking: the producer's wait.
  async waitRoom(bytes = 1): Promise<void> {
    const want = Math.min(bytes, this.capacity);
    const waitAsync = (Atomics as unknown as { waitAsync?: WaitAsync }).waitAsync;
    while (this.room() < want) {
      const seen = Atomics.load(this.header, READ);
      if (this.room() >= want) return;
      if (waitAsync !== undefined) {
        const result = waitAsync(this.header, READ, seen);
        if (result.async) await result.value;
      } else {
        await new Promise((resolve) => setTimeout(resolve, 1));
      }
    }
  }
}
