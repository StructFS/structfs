// A block's namespace: `/iso` and the stores granted into it, each at
// its mount prefix (spec 03). A path beneath a mount reaches its store at
// the path beneath the prefix, and a write's result path comes back
// re-prefixed, as the native namespace answers; anything else outside
// `/iso` is unwired (`permission_denied`, the native message).

import { status, StoreError, type HostStore, type StoreValue } from "./structfs-host.ts";
import type { MetaLens, Mount } from "./meta-lens.ts";
import { WOULD_WAIT, type TriedRead } from "./net-store.ts";

const NOT_BLOCKING = Symbol("not a blocking read in a turn");

export const unwired = (path: string): StoreError =>
  new StoreError(status.PERMISSION_DENIED, `path is not wired into this namespace: ${path}`);

/// A turn-driven Block's view (spec 16): whether a turn is in flight, and
/// the lens that says which mounted paths are declared blocking.
export interface TurnView {
  inTurn(): boolean;
  lens: MetaLens;
}

export class Namespace implements HostStore {
  private readonly iso: HostStore;
  readonly mounts: readonly Mount[];
  /// Set for a turn-driven Block.
  turnView: TurnView | undefined;

  constructor(iso: HostStore, mounts: readonly Mount[] = []) {
    this.iso = iso;
    this.mounts = mounts;
  }

  /// A read of a mounted path inside a turn (spec 16, *A turn never waits
  /// on a declared wait*), when its descriptor declares it `blocking`:
  /// tried once where the store can (`tryRead`, which answers the read now
  /// — absent included — or that it would wait), and otherwise, or when it
  /// would wait, its expired answer: absent, or `deadline_exceeded` where
  /// the descriptor says so. `NOT_BLOCKING` for an ordinary read.
  ///
  /// Two gaps against the native namespace, which polls any store's read
  /// once: a store with no `tryRead` (today only the network mount
  /// declares blocking paths, and it has one) gets its expired answer
  /// without being asked; and a path whose descriptor cannot be read
  /// (`undescribed`, as natively) is an ordinary read, which may wait.
  private readInTurn(path: string, store: HostStore, rest: string): StoreValue | undefined | typeof NOT_BLOCKING {
    const view = this.turnView;
    if (view === undefined || !view.inTurn()) return NOT_BLOCKING;
    const described = view.lens.describe(path);
    if (described.kind !== "found" || described.descriptor.blocking !== true) return NOT_BLOCKING;
    const tried = (store as { tryRead?: (path: string) => TriedRead }).tryRead;
    const now = tried === undefined ? WOULD_WAIT : tried.call(store, rest);
    if (now !== WOULD_WAIT) return now.value;
    if (described.descriptor.expired === "deadline_exceeded") {
      throw new StoreError(status.DEADLINE_EXCEEDED, `${path}: a turn never waits on a declared wait`, {
        kind: "deadline_exceeded",
      });
    }
    return undefined;
  }

  private route(path: string): { store: HostStore; prefix?: string; rest: string } {
    if (path === "iso" || path.startsWith("iso/")) return { store: this.iso, rest: path };
    let best: Mount | undefined;
    for (const mount of this.mounts) {
      if (
        (path === mount.prefix || path.startsWith(`${mount.prefix}/`)) &&
        (best === undefined || mount.prefix.length > best.prefix.length)
      ) {
        best = mount;
      }
    }
    if (best === undefined) throw unwired(path);
    return { store: best.store, prefix: best.prefix, rest: path.slice(best.prefix.length + 1) };
  }

  read(path: string): StoreValue | undefined {
    const { store, prefix, rest } = this.route(path);
    if (prefix !== undefined) {
      const answer = this.readInTurn(path, store, rest);
      if (answer !== NOT_BLOCKING) return answer;
    }
    return store.read(rest);
  }

  write(path: string, value: StoreValue): string {
    const { store, prefix, rest } = this.route(path);
    const wrote = store.write(rest, value);
    if (prefix === undefined) return wrote;
    return wrote === "" ? prefix : `${prefix}/${wrote}`;
  }
}
