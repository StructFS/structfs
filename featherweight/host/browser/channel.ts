// A one-slot SharedArrayBuffer channel: main thread -> worker.
//
// This is what makes a *parked* mailbox read possible in a browser:
// the worker blocks in Atomics.wait inside the `structfs.read` import
// while the main thread stays responsive, exactly the
// parked-not-spinning distinction the runtime's Gate provides
// natively. One slot suffices — the producer keeps its own overflow
// queue and refills on the worker's "taken" notification.
//
// Layout: Int32Array [state (0 empty / 1 full), byte length], then a
// Float64 send time (`sentAt`), then the JSON payload bytes at offset 16.

const STAMP_OFFSET = 8;
const HEADER_BYTES = 16;

const encoder = new TextEncoder();
const decoder = new TextDecoder();

/// The wall clock both threads share, in milliseconds since the epoch
/// (each thread's `performance.now()` counts from its own origin).
export const sharedClock = (): number => performance.timeOrigin + performance.now();

export function createChannel(capacity = 64 * 1024): SharedArrayBuffer {
  return new SharedArrayBuffer(HEADER_BYTES + capacity);
}

/// Producer side (main thread). Never blocks: when the slot is full the
/// value waits in a local queue until the consumer signals "taken". Each
/// value is stamped with when it was sent, so the consumer can order it
/// against what fell due meanwhile (a timer, as natively, is queued when
/// it fires).
export class ChannelSender {
  private readonly header: Int32Array;
  private readonly stamp: Float64Array;
  private readonly body: Uint8Array;
  private readonly pending: { bytes: Uint8Array; at: number }[] = [];

  constructor(sab: SharedArrayBuffer) {
    this.header = new Int32Array(sab, 0, 2);
    this.stamp = new Float64Array(sab, STAMP_OFFSET, 1);
    this.body = new Uint8Array(sab, HEADER_BYTES);
  }

  send(value: unknown): void {
    const bytes = encoder.encode(JSON.stringify(value));
    if (bytes.length > this.body.length) {
      throw new Error(`message exceeds channel capacity: ${bytes.length}`);
    }
    this.pending.push({ bytes, at: sharedClock() });
    this.pump();
  }

  /// Move the next pending message into the slot if it is empty. Call
  /// on "taken" notifications from the consumer.
  pump(): void {
    if (this.pending.length === 0) return;
    if (Atomics.load(this.header, 0) !== 0) return;
    const next = this.pending.shift();
    if (next === undefined) return;
    this.body.set(next.bytes);
    this.header[1] = next.bytes.length;
    this.stamp[0] = next.at;
    Atomics.store(this.header, 0, 1);
    Atomics.notify(this.header, 0);
  }
}

/// Consumer side (worker thread). `receive` parks until a message
/// arrives — only legal off the main thread.
export class ChannelReceiver {
  private readonly header: Int32Array;
  private readonly stamp: Float64Array;
  private readonly body: Uint8Array;
  private lastSentAt: number | undefined;

  constructor(sab: SharedArrayBuffer) {
    this.header = new Int32Array(sab, 0, 2);
    this.stamp = new Float64Array(sab, STAMP_OFFSET, 1);
    this.body = new Uint8Array(sab, HEADER_BYTES);
  }

  /// With `timeoutMs`, gives up after that long and answers `undefined`.
  receive(timeoutMs?: number): unknown {
    // wait returns "not-equal" immediately if a message is already
    // there — no lost-wakeup window.
    if (Atomics.wait(this.header, 0, 0, timeoutMs) === "timed-out") {
      return undefined;
    }
    const bytes = this.body.slice(0, this.header[1] ?? 0);
    this.lastSentAt = this.stamp[0];
    Atomics.store(this.header, 0, 0);
    return JSON.parse(decoder.decode(bytes));
  }

  /// When the message `receive` last answered was sent (`sharedClock`).
  sentAt(): number | undefined {
    return this.lastSentAt;
  }
}
