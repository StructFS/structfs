// A bounded single-producer, single-consumer byte ring over a
// SharedArrayBuffer: how bytes reach a guest whose worker is parked in
// Atomics.wait and so can process no postMessage.
//
// The consumer (the guest's worker) may park until bytes arrive
// (`read`, Atomics.wait); the producer (the main thread, which must never
// block) writes what fits now (`tryWrite`, `writeAll`) and, when the ring
// is full, is told of room asynchronously (`waitRoom` → Atomics.waitAsync,
// or a timer where the platform lacks it).
//
// No lost wakeup: every producer event — bytes put, or the ring closed —
// bumps one *epoch* word and notifies it, and the consumer loads the
// epoch before it checks for bytes and waits only on the value it
// loaded. Whatever happens between its check and its park changes the
// epoch, so the park returns at once. (Waiting on the write count alone
// would miss a `close`, which writes no bytes.) The producer's room wait
// is the mirror image, on the read count.
//
// Room is honest: `room()` is exactly what `tryWrite` would take now, and
// nothing is ever overwritten or grown — the ring holds at most its
// capacity. `close` is the producer's EOF: a read of a drained, closed
// ring answers empty bytes. Used by the network channel (net-grant.ts /
// net-client.ts) and the console (console.ts: input page → guest, output
// guest → page).
//
// Layout: Int32Array [write count, read count, closed, epoch], then the
// bytes. The counts run modulo 2^32, so the capacity is a power of two
// (2^32 is a multiple of it): a position modulo the capacity stays right
// across the counts' wrap.

const HEADER = 4;
const WRITE = 0;
const READ = 1;
const CLOSED = 2;
const EPOCH = 3;

const isPowerOfTwo = (n: number): boolean => Number.isInteger(n) && n > 0 && (n & (n - 1)) === 0;

/// A ring of `capacity` bytes (a power of two, at most 2^30), to share
/// between the producer and the consumer (each wraps it in a `ByteRing`).
export function createRing(capacity = 1 << 20): SharedArrayBuffer {
  if (!isPowerOfTwo(capacity) || capacity > 2 ** 30) {
    throw new RangeError(`ring capacity must be a power of two in 1..2^30, not ${capacity}`);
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
    if (!isPowerOfTwo(this.bytes.length)) {
      throw new RangeError(`a ring's capacity is a power of two, not ${this.bytes.length}`);
    }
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

  /// A producer event: bump the epoch, wake the consumer.
  private wake(): void {
    Atomics.add(this.header, EPOCH, 1);
    Atomics.notify(this.header, EPOCH);
  }

  /// Copy `bytes` in at the producer's position (they fit).
  private put(bytes: Uint8Array): void {
    const at = Atomics.load(this.header, WRITE) >>> 0;
    const start = at & (this.capacity - 1);
    const first = Math.min(bytes.length, this.capacity - start);
    this.bytes.set(bytes.subarray(0, first), start);
    this.bytes.set(bytes.subarray(first), 0);
    Atomics.store(this.header, WRITE, (at + bytes.length) | 0);
    this.wake();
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
  /// empty bytes. Idempotent.
  close(): void {
    Atomics.store(this.header, CLOSED, 1);
    this.wake();
  }

  /// Every byte the producer has put, modulo 2^32: an absolute position in
  /// the stream (a console marks its one-shot EOFs at one).
  written(): number {
    return Atomics.load(this.header, WRITE) >>> 0;
  }

  /// Every byte the consumer has taken, modulo 2^32.
  taken(): number {
    return Atomics.load(this.header, READ) >>> 0;
  }

  /// Copy the first `n` bytes there are (n <= available) without taking
  /// them.
  private copyOut(n: number): Uint8Array {
    const start = this.taken() & (this.capacity - 1);
    const out = new Uint8Array(n);
    const first = Math.min(n, this.capacity - start);
    out.set(this.bytes.subarray(start, start + first), 0);
    out.set(this.bytes.subarray(0, n - first), first);
    return out;
  }

  /// At most `max` of the bytes a read would take, left in place (the
  /// consumer's look ahead: a line read looks for its newline first).
  peek(max: number): Uint8Array {
    return this.copyOut(Math.min(max, this.available()));
  }

  /// Take at most `max` bytes now: `undefined` when there are none yet,
  /// empty bytes at EOF.
  tryRead(max: number): Uint8Array | undefined {
    const n = Math.min(max, this.available());
    if (n === 0) return this.closed() && this.available() === 0 ? new Uint8Array(0) : undefined;
    const at = this.taken();
    const out = this.copyOut(n);
    Atomics.store(this.header, READ, (at + n) | 0);
    Atomics.notify(this.header, READ);
    return out;
  }

  /// Resolves once the producer has put bytes past `written()` = `seen` (or
  /// closed the ring), without blocking: the consumer's wait on a thread
  /// that may not park (Atomics.waitAsync, or a short timer where the
  /// platform lacks it).
  async waitData(seen: number): Promise<void> {
    const waitAsync = (Atomics as unknown as { waitAsync?: WaitAsync }).waitAsync;
    while (this.written() === seen && !this.closed()) {
      const epoch = Atomics.load(this.header, EPOCH);
      if (this.written() !== seen || this.closed()) return;
      if (waitAsync !== undefined) {
        const result = waitAsync(this.header, EPOCH, epoch);
        if (result.async) await result.value;
      } else {
        await new Promise((resolve) => setTimeout(resolve, 4));
      }
    }
  }

  /// Take at most `max` bytes, parking (Atomics.wait: a worker only) until
  /// some arrive or the ring closes; `undefined` when `timeoutMs` passed
  /// first.
  read(max: number, timeoutMs?: number): Uint8Array | undefined {
    const deadline = timeoutMs === undefined ? undefined : performance.now() + timeoutMs;
    for (;;) {
      const epoch = Atomics.load(this.header, EPOCH);
      const got = this.tryRead(max);
      if (got !== undefined) return got;
      const left = deadline === undefined ? undefined : deadline - performance.now();
      if (left !== undefined && left <= 0) return undefined;
      // Returns at once if the producer wrote or closed since `epoch`.
      Atomics.wait(this.header, EPOCH, epoch, left);
    }
  }

  /// Exactly `n` bytes, parking as needed; fewer at EOF, or when
  /// `timeoutMs` passed before all of them came.
  readExactly(n: number, timeoutMs?: number): Uint8Array {
    const deadline = timeoutMs === undefined ? undefined : performance.now() + timeoutMs;
    const out = new Uint8Array(n);
    let at = 0;
    while (at < n) {
      const left = deadline === undefined ? undefined : Math.max(0, deadline - performance.now());
      const got = this.read(n - at, left);
      if (got === undefined || got.length === 0) return out.subarray(0, at);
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
