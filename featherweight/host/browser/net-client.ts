// The guest worker's side of the network channel: a store whose every
// operation is posted to the thread the page's network lives on (the main
// thread, or a network worker: net-grant.ts `NetServer`) and answered
// through a `ByteRing` the worker parks on — the guest's synchronous
// import call blocks in Atomics.wait until the answer is framed in, so a
// `ready` read parks exactly as long as the profile says it does, and
// nothing else ever parks.
//
// Exactly once, honestly bounded. Each operation is *claimed* through a
// shared word (`createClaim`) holding `(seq << 2) | state`, seq wrapping
// at 2^30, so every compare-and-swap names its operation and a stale
// server's claim fails against the next one: the client marks it pending; the server
// marks it running before it executes anything (and skips it if it is not
// pending); a client whose answer has not come within `answerMs` marks it
// abandoned — if the server has not started it, it never will, and the
// operation answers `overloaded` "store temporarily unavailable" having
// done nothing; if the server won (it is running: a parked `ready` read,
// say), the client waits for its answer, however long. So a timed-out
// `tx` was never sent and a timed-out `accept` consumed nothing. Answers
// carry their operation's sequence number, so nothing stale is ever read
// as an answer. A closed channel (the view released, the network gone)
// makes this and every later operation unavailable.
//
// Values cross as tagged Value JSON both ways, so byte strings, exact
// integers and float-ness survive the trip.

import { ByteRing } from "./byte-ring.ts";
import type { NetRequest } from "./net-grant.ts";
import { WOULD_WAIT, type TriedRead } from "./net-store.ts";
import { status, StoreError, type ErrorDetail, type HostStore, type StoreValue } from "./structfs-host.ts";
import { decodeValueJsonBytes, encodeValueJson } from "./value-json.ts";

/// The server's answer to a `once` read that would wait.
const PARKED_ANSWER = Symbol("parked");

/// How long the server may take to start an operation, by default.
export const ANSWER_MS = 30_000;

/// The claim's states. One Int32 word holds `(seq << 2) | state`, so every
/// transition names the operation it is for: a server's claim on a stale
/// operation can never land on the next one's state.
export const CLAIM = { IDLE: 0, PENDING: 1, RUNNING: 2, ABANDONED: 3 } as const;

/// Sequence numbers wrap here (30 bits; with the 2 state bits, one word).
export const SEQ_LIMIT = 2 ** 30;

/// The claim word for operation `seq` in `state`.
export const claimWord = (seq: number, state: number): number => ((seq << 2) | state) | 0;

/// The operation and state a claim word holds.
export const claimOf = (word: number): { seq: number; state: number } => ({
  seq: (word >>> 2) & (SEQ_LIMIT - 1),
  state: word & 3,
});

/// A channel's claim word, shared by its client and its server.
export function createClaim(): SharedArrayBuffer {
  return new SharedArrayBuffer(4);
}

/// The server's half: may operation `seq` run? (Marks it running when so,
/// in one step: only if the word still says this very operation is
/// pending.)
export function claimToRun(claim: SharedArrayBuffer, seq: number): boolean {
  const word = new Int32Array(claim);
  const pending = claimWord(seq, CLAIM.PENDING);
  return Atomics.compareExchange(word, 0, pending, claimWord(seq, CLAIM.RUNNING)) === pending;
}

const unavailable = (): StoreError => new StoreError(status.OVERLOADED, "store temporarily unavailable");

export class NetClient implements HostStore {
  private readonly ring: ByteRing;
  private readonly post: (request: NetRequest) => void;
  private readonly answerMs: number;
  private readonly claim: Int32Array;
  /// Set once the channel closed: every later operation is unavailable.
  private broken = false;
  /// The sequence number of the operation in flight.
  private seq = 0;

  /// `firstSeq` is where the operations' numbers start (tests: near the
  /// wrap).
  constructor(
    ring: ByteRing,
    post: (request: NetRequest) => void,
    claim: SharedArrayBuffer,
    answerMs = ANSWER_MS,
    firstSeq = 0,
  ) {
    this.ring = ring;
    this.post = post;
    this.claim = new Int32Array(claim);
    this.answerMs = answerMs;
    this.seq = firstSeq % SEQ_LIMIT;
  }

  /// The next frame of the operation in flight, by `deadline` (unbounded
  /// when undefined): `undefined` when it passed. Frames of earlier
  /// operations are discarded; a frame once begun is read whole.
  private frame(deadline: number | undefined): Record<string, unknown> | undefined {
    for (;;) {
      const left = deadline === undefined ? undefined : Math.max(0, deadline - performance.now());
      const first = this.ring.readExactly(4, left);
      if (first.length === 0) {
        if (this.ring.closed() && this.ring.available() === 0) throw this.fail();
        return undefined;
      }
      const head = new Uint8Array(4);
      head.set(first);
      if (first.length < 4) {
        const rest = this.ring.readExactly(4 - first.length);
        if (rest.length < 4 - first.length) throw this.fail();
        head.set(rest, first.length);
      }
      const length = new DataView(head.buffer).getUint32(0, true);
      const body = this.ring.readExactly(length);
      if (body.length < length) throw this.fail();
      const frame = decodeValueJsonBytes(body) as Record<string, unknown>;
      if (frame["seq"] === this.seq) return frame;
    }
  }

  /// The channel closed: this and every later operation is unavailable.
  private fail(): StoreError {
    this.broken = true;
    return unavailable();
  }

  /// The answer: within `answerMs`, unless the server already claimed
  /// the operation, which then is waited for however long it takes.
  private answer(): StoreValue | undefined {
    let answer = this.frame(performance.now() + this.answerMs);
    if (answer === undefined) {
      const pending = claimWord(this.seq, CLAIM.PENDING);
      const was = Atomics.compareExchange(this.claim, 0, pending, claimWord(this.seq, CLAIM.ABANDONED));
      // Not started, and now never will be: nothing happened.
      if (was === pending) throw unavailable();
      answer = this.frame(undefined);
    }
    if (answer === undefined) throw unavailable();
    if ("parked" in answer) return PARKED_ANSWER;
    if ("ok" in answer) return answer["ok"] as StoreValue;
    if ("absent" in answer) return undefined;
    const error = answer["error"] as { code: number; message: string; detail: ErrorDetail };
    throw new StoreError(error.code as StoreError["code"], error.message, error.detail);
  }

  private ask(
    request:
      | { op: "read"; path: string; once?: true }
      | { op: "write"; path: string; data: string }
      | { op: "resume" },
  ): StoreValue | undefined {
    if (this.broken) throw unavailable();
    this.seq = (this.seq + 1) % SEQ_LIMIT;
    Atomics.store(this.claim, 0, claimWord(this.seq, CLAIM.PENDING));
    this.post({ type: "net", seq: this.seq, ...request });
    return this.answer();
  }

  read(path: string): StoreValue | undefined {
    return this.ask({ op: "read", path });
  }

  /// A read tried once (spec 16, *A turn never waits on a declared
  /// wait*): the server answers what the path holds now, or that the read
  /// would wait (`WOULD_WAIT`), without waiting.
  tryRead(path: string): TriedRead {
    const answer = this.ask({ op: "read", path, once: true });
    return answer === PARKED_ANSWER ? WOULD_WAIT : { value: answer };
  }

  write(path: string, value: StoreValue): string {
    return this.ask({ op: "write", path, data: encodeValueJson(value) }) as string;
  }

  /// A seek's replayed operation beneath the mount, shown to the view.
  replayedRead(path: string, found: StoreValue | undefined): void {
    const request: NetRequest = { type: "replayed", op: "read", path };
    if (found !== undefined) request.found = encodeValueJson(found);
    this.post(request);
  }

  replayedWrite(path: string, data: StoreValue, written: string | undefined): void {
    const request: NetRequest = { type: "replayed", op: "write", path, data: encodeValueJson(data) };
    if (written !== undefined) request.written = written;
    this.post(request);
  }

  /// The seek's horizon: the view reconciles before the first live
  /// operation.
  resume(): void {
    this.ask({ op: "resume" });
  }
}
