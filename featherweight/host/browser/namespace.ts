// A block's namespace: `/iso` and the stores granted into it, each at
// its mount prefix (spec 03). A path beneath a mount reaches its store at
// the path beneath the prefix, and a write's result path comes back
// re-prefixed, as the native namespace answers; anything else outside
// `/iso` is unwired (`permission_denied`, the native message).

import { status, StoreError, type HostStore, type StoreValue } from "./structfs-host.ts";
import type { Mount } from "./meta-lens.ts";

export const unwired = (path: string): StoreError =>
  new StoreError(status.PERMISSION_DENIED, `path is not wired into this namespace: ${path}`);

export class Namespace implements HostStore {
  private readonly iso: HostStore;
  readonly mounts: readonly Mount[];

  constructor(iso: HostStore, mounts: readonly Mount[] = []) {
    this.iso = iso;
    this.mounts = mounts;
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
    const { store, rest } = this.route(path);
    return store.read(rest);
  }

  write(path: string, value: StoreValue): string {
    const { store, prefix, rest } = this.route(path);
    const wrote = store.write(rest, value);
    if (prefix === undefined) return wrote;
    return wrote === "" ? prefix : `${prefix}/${wrote}`;
  }
}
