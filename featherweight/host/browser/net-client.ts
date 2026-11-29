// The guest worker's side of the network channel: a store whose every
// operation is posted to the main thread (where the page's network lives,
// net-grant.ts `NetServer`) and answered through a `ByteRing` the worker
// parks on — the guest's synchronous import call blocks in Atomics.wait
// until the answer is framed in, so a `ready` read parks exactly as long
// as the profile says it does, and nothing else ever parks.
//
// Values cross as tagged Value JSON both ways, so byte strings, exact
// integers and float-ness survive the trip.

import { ByteRing } from "./byte-ring.ts";
import type { NetRequest } from "./net-grant.ts";
import { status, StoreError, type ErrorDetail, type HostStore, type StoreValue } from "./structfs-host.ts";
import { decodeValueJsonBytes, encodeValueJson } from "./value-json.ts";

export class NetClient implements HostStore {
  private readonly ring: ByteRing;
  private readonly post: (request: NetRequest) => void;

  constructor(ring: ByteRing, post: (request: NetRequest) => void) {
    this.ring = ring;
    this.post = post;
  }

  /// The next framed answer (parks until it is in).
  private answer(): StoreValue | undefined {
    const head = this.ring.readExactly(4);
    if (head.length < 4) throw new StoreError(status.CANCELLED, "the network channel closed");
    const length = new DataView(head.buffer, head.byteOffset, 4).getUint32(0, true);
    const answer = decodeValueJsonBytes(this.ring.readExactly(length)) as Record<string, unknown>;
    if ("ok" in answer) return answer["ok"] as StoreValue;
    if ("absent" in answer) return undefined;
    const error = answer["error"] as { code: number; message: string; detail: ErrorDetail };
    throw new StoreError(error.code as StoreError["code"], error.message, error.detail);
  }

  read(path: string): StoreValue | undefined {
    this.post({ type: "net", op: "read", path });
    return this.answer();
  }

  write(path: string, value: StoreValue): string {
    this.post({ type: "net", op: "write", path, data: encodeValueJson(value) });
    return this.answer() as string;
  }
}
