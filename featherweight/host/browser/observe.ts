// The observation path's Requests (isotope/spec/16-turns-and-checkpoints.md,
// *Observation*), a port of featherweight-runtime's `block/observe.rs`.
//
// Observation Requests do not use the working mailbox. The management side
// posts one (`<inst>/blocks/<b>/observe/<path>`) and awaits its answer; the
// Block takes it only in an **observation turn**, at `iso/server/observe`
// (or `observe/pending`), and answers it by writing to its `respond_to`,
// `iso/server/observe/responses/{token}`. Outside an observation turn
// nothing is delivered: a read answers absent, and a response to a token the
// Block was not given is acknowledged and dropped.
//
// A Request taken and not answered by the turn that took it fails
// `deadline_exceeded` when that turn ends: nothing could answer it later
// (the turn's memory is rolled back, or its arena restored), so it is never
// redelivered. One a turn did not take is offered again, in another
// observation turn, as long as each turn takes or answers something; it
// fails `deadline_exceeded` after a turn that took nothing, so a Block that
// never takes one costs one turn.
//
// A turn is offered only the Requests pending when it began — at a running
// Block's boundary, those pending when the boundary began (its batch). One
// posted meanwhile waits for the next turn, or boundary.

import { errorKinds } from "./errors.ts";
import { canonicalText, status, StoreError, type StoreValue } from "./structfs-host.ts";

/// What an observation's requester is answered.
interface Reply {
  resolve(value: StoreValue | undefined): void;
  reject(error: unknown): void;
}

const isMap = (value: unknown): value is Record<string, unknown> =>
  value !== null && typeof value === "object" && !Array.isArray(value) && !(value instanceof Uint8Array);

const malformed = (what: string): StoreError =>
  new StoreError(status.OTHER, `malformed observation response: ${what}`);

/// A Server Protocol read response (spec 07), as natively
/// (`protocol::decode_read_response`): the value it is present with, or
/// absent; its error, as the error kind its `type` names.
export function decodeReadResponse(response: unknown): StoreValue | undefined {
  if (!isMap(response)) throw malformed("not a map");
  if (response["result"] === "ok") {
    const present = response["present"];
    if (present === true) {
      if (!Object.hasOwn(response, "value")) throw malformed("present without a value");
      return response["value"] as StoreValue;
    }
    if (present === false && !Object.hasOwn(response, "value")) return undefined;
    throw malformed(present === undefined ? "a read answer without presence" : "invalid presence");
  }
  const error = response["error"];
  const message = isMap(error) && typeof error["message"] === "string" ? error["message"] : canonicalText(error ?? null);
  const wire = isMap(error) && typeof error["type"] === "string" ? error["type"] : undefined;
  const row = errorKinds.find((r) => r.canonical && r.wire === wire);
  const code = row === undefined ? status.OTHER : row.status;
  throw new StoreError(code as never, message, row === undefined ? {} : { kind: row.label });
}

/// The same error again (kind and message), for each Request it fails.
const again = (error: unknown): StoreError =>
  error instanceof StoreError
    ? new StoreError(error.code as never, error.message, { ...error.detail })
    : new StoreError(status.OTHER, error instanceof Error ? error.message : String(error));

const deadline = (message: string): StoreError =>
  new StoreError(status.DEADLINE_EXCEEDED, message, { kind: "deadline_exceeded" });

/// An observation Request as the Block reads it: a Server Protocol read
/// (spec 07) whose `respond_to` is an observation token.
const requestValue = (token: number, path: string): Record<string, StoreValue> => ({
  data: null,
  op: "read",
  path,
  respond_to: `iso/server/observe/responses/${token}`,
});

/// One Block's observation Requests.
export class Observations {
  private nextToken = 0;
  /// Posted, not yet taken by an observation turn, in arrival order.
  private pending: { token: number; path: string }[] = [];
  /// Each Request's requester, until it is answered or failed.
  private readonly replies = new Map<number, Reply>();
  /// Taken in the current observation turn and not yet answered.
  private readonly taken = new Set<number>();
  /// Answered in the current observation turn: sent when the turn ends
  /// well (a turn rolled back after a trap, or failing verification,
  /// fails them instead).
  private readonly answered = new Map<number, unknown>();
  /// The Requests the current observation turn was offered.
  private offered = new Set<number>();
  /// An observation turn is in progress: Requests are delivered.
  observing = false;
  /// Why no more Requests are taken (the Block's run is over).
  private closed: string | undefined;

  /// Told whenever a Request is posted (the instance looks again).
  onPosted: (() => void) | undefined;

  /// Post an observation Request for `path`, answered by an observation
  /// turn at the Block's next boundary: `conflict` once the Block's run is
  /// over (`refuse` names it).
  post(path: string, block: string): Promise<StoreValue | undefined> {
    if (this.closed !== undefined) {
      return Promise.reject(
        new StoreError(status.CONFLICT, `cannot observe block '${block}': ${this.closed}`, { kind: "conflict" }),
      );
    }
    const token = this.nextToken;
    this.nextToken += 1;
    const answer = new Promise<StoreValue | undefined>((resolve, reject) => {
      this.replies.set(token, { resolve, reject });
    });
    this.pending.push({ token, path });
    this.onPosted?.();
    return answer;
  }

  /// Whether observation Requests wait for an observation turn.
  hasPending(): boolean {
    return this.pending.length > 0;
  }

  /// The tokens pending now: a boundary's batch.
  pendingTokens(): Set<number> {
    return new Set(this.pending.map(({ token }) => token));
  }

  /// Whether any Request of `batch` is still pending.
  pendingAmong(batch: ReadonlySet<number>): boolean {
    return this.pending.some(({ token }) => batch.has(token));
  }

  /// An observation turn begins: it is offered the Requests pending now
  /// (of `batch`, when given).
  begin(batch?: ReadonlySet<number>): void {
    this.observing = true;
    this.offered = new Set(
      this.pending.map(({ token }) => token).filter((token) => batch === undefined || batch.has(token)),
    );
  }

  /// `iso/server/observe`: the next Request the turn was offered, taken;
  /// none outside an observation turn.
  take(): Record<string, StoreValue> | undefined {
    if (!this.observing) return undefined;
    const at = this.pending.findIndex(({ token }) => this.offered.has(token));
    if (at < 0) return undefined;
    const [request] = this.pending.splice(at, 1);
    if (request === undefined) return undefined;
    this.taken.add(request.token);
    return requestValue(request.token, request.path);
  }

  /// `iso/server/observe/pending`: every pending Request the turn was
  /// offered, taken; none outside an observation turn.
  takeAll(): Record<string, StoreValue>[] {
    if (!this.observing) return [];
    const taken = this.pending.filter(({ token }) => this.offered.has(token));
    this.pending = this.pending.filter(({ token }) => !this.offered.has(token));
    return taken.map(({ token, path }) => {
      this.taken.add(token);
      return requestValue(token, path);
    });
  }

  /// A response to token `token`: its requester is answered when the turn
  /// ends. A token the Block was not given in this turn is acknowledged
  /// and dropped.
  respond(token: number, response: unknown): void {
    if (!this.observing || !this.taken.delete(token)) return;
    this.answered.set(token, response);
  }

  private fail(token: number, error: unknown): void {
    this.pending = this.pending.filter((request) => request.token !== token);
    this.taken.delete(token);
    const reply = this.replies.get(token);
    this.replies.delete(token);
    reply?.reject(error);
  }

  /// The observation turn ended. `failed`: it trapped, or failed its
  /// checks, and every Request it was offered or took fails with that
  /// error, answered or not. Otherwise each answered one is answered, and
  /// each one it took and did not answer fails `deadline_exceeded`; one it
  /// did not take is offered again while turns make progress.
  end(failed?: unknown): void {
    this.observing = false;
    const offered = this.offered;
    this.offered = new Set();
    const taken = new Set(this.taken);
    this.taken.clear();
    const progress = taken.size > 0 || this.answered.size > 0;
    for (const [token, response] of this.answered) {
      if (failed !== undefined) {
        taken.add(token);
        continue;
      }
      const reply = this.replies.get(token);
      this.replies.delete(token);
      if (reply === undefined) continue;
      try {
        reply.resolve(decodeReadResponse(response));
      } catch (error) {
        reply.reject(error);
      }
    }
    this.answered.clear();
    for (const token of taken) {
      this.fail(token, failed !== undefined ? again(failed) : deadline("the block took the observation and did not answer it"));
    }
    if (progress && failed === undefined) return;
    for (const token of offered) {
      if (this.replies.has(token)) {
        this.fail(
          token,
          failed !== undefined
            ? again(failed)
            : deadline("the block did not take the observation in its observation turn"),
        );
      }
    }
  }

  /// Fail every pending Request with `error` (the Block cannot serve them
  /// now).
  failAll(error: unknown): void {
    for (const { token } of [...this.pending]) this.fail(token, again(error));
  }

  /// The Block's run is over: what is pending fails `conflict`, and no
  /// more Requests are taken.
  close(block: string, why: string): void {
    const error = new StoreError(status.CONFLICT, `cannot observe block '${block}': ${why}`, { kind: "conflict" });
    this.failAll(error);
    this.closed ??= why;
    for (const [token, reply] of [...this.replies]) {
      this.replies.delete(token);
      reply.reject(again(error));
    }
  }
}
