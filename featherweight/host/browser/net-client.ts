// The guest worker's side of the network channel: a store whose every
// operation is posted to the thread the page's network lives on (the main
// thread, or a network worker: net-grant.ts `NetServer`) and answered
// through a `ByteRing` the worker parks on — the guest's synchronous
// import call blocks in Atomics.wait until the answer is framed in, so a
// `ready` read parks exactly as long as the profile says it does, and
// nothing else ever parks.
//
// The park is bounded unless the server says otherwise: an answer, or a
// `{parked: true}` frame (a `ready` read the server is waiting on), must
// come within `answerMs`; after a `parked` frame the wait is the
// profile's own. A server that never answers, or whose channel closed
// (the block's view released, the page gone), reads as `overloaded`
// "store temporarily unavailable" — never a guest parked forever.
//
// Values cross as tagged Value JSON both ways, so byte strings, exact
// integers and float-ness survive the trip.

import { ByteRing } from "./byte-ring.ts";
import type { NetRequest } from "./net-grant.ts";
import { status, StoreError, type ErrorDetail, type HostStore, type StoreValue } from "./structfs-host.ts";
import { decodeValueJsonBytes, encodeValueJson } from "./value-json.ts";

/// How long an answer (or its `parked` notice) may take by default.
export const ANSWER_MS = 30_000;

const unavailable = (): StoreError => new StoreError(status.OVERLOADED, "store temporarily unavailable");

export class NetClient implements HostStore {
  private readonly ring: ByteRing;
  private readonly post: (request: NetRequest) => void;
  private readonly answerMs: number;
  /// Set once the channel failed: every later operation is unavailable.
  private broken = false;

  constructor(ring: ByteRing, post: (request: NetRequest) => void, answerMs = ANSWER_MS) {
    this.ring = ring;
    this.post = post;
    this.answerMs = answerMs;
  }

  /// One frame, within `timeoutMs` (unbounded when undefined).
  private frame(timeoutMs?: number): Record<string, unknown> {
    const head = this.ring.readExactly(4, timeoutMs);
    if (head.length < 4) throw this.fail();
    const length = new DataView(head.buffer, head.byteOffset, 4).getUint32(0, true);
    const body = this.ring.readExactly(length, timeoutMs);
    if (body.length < length) throw this.fail();
    return decodeValueJsonBytes(body) as Record<string, unknown>;
  }

  private fail(): StoreError {
    this.broken = true;
    return unavailable();
  }

  /// The next answer: bounded, unless the server parked the read.
  private answer(): StoreValue | undefined {
    let answer = this.frame(this.answerMs);
    if (answer["parked"] === true) answer = this.frame();
    if ("ok" in answer) return answer["ok"] as StoreValue;
    if ("absent" in answer) return undefined;
    const error = answer["error"] as { code: number; message: string; detail: ErrorDetail };
    throw new StoreError(error.code as StoreError["code"], error.message, error.detail);
  }

  private ask(request: NetRequest): StoreValue | undefined {
    if (this.broken) throw unavailable();
    this.post(request);
    return this.answer();
  }

  read(path: string): StoreValue | undefined {
    return this.ask({ type: "net", op: "read", path });
  }

  write(path: string, value: StoreValue): string {
    return this.ask({ type: "net", op: "write", path, data: encodeValueJson(value) }) as string;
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
    this.ask({ type: "net", op: "resume" });
  }
}
