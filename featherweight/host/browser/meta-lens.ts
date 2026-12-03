// Path descriptors, read from the stores that serve them — the browser
// host's port of the native runtime's meta lens
// (featherweight/runtime/src/meta.rs; docs/patterns/meta.md, specs 09
// and 12).
//
// Two conventions are a store's to declare and the host's to obey:
//
// - **Watchability** (spec 09): a watch may wait on a path whose
//   descriptor says `blocking: true` and `consuming: false`.
// - **Determinism class** (spec 12): `observation` stays off the
//   transcript, an `effect` write's payload is kept only on request, and
//   `input` (or no class) is recorded whole.
//
// A mount's lens is read at `meta/<path there>` (after one probe of its
// `meta`), and each descriptor learned is *pinned* under the template it
// names; while recording, each new pin is written into the transcript as
// a class record just before the operation it served —
// `{"op":"class","path":<mount>,"template"?,"class"?,"watch"?,"host"?}`,
// the native record, byte for byte. Replaying, classes come from those
// records alone.

import { status, StoreError, type HostStore, type StoreValue } from "./structfs-host.ts";

export type Class = "input" | "effect" | "observation";

/// What a descriptor declares; fields it leaves out are undeclared.
export interface Descriptor {
  blocking?: boolean;
  consuming?: boolean;
  class?: Class;
  /// Whether the path reads back. A write-only (`readable: false`)
  /// `observation` path is a checkpoint-safe sink (spec 16, *Sinks*).
  readable?: boolean;
  /// What a read of a `blocking` path answers inside a turn when it would
  /// wait (spec 16): absent by default. Not pinned (a replay reads none).
  expired?: "absent" | "deadline_exceeded";
}

/// A pinned descriptor as the transcript holds it.
export interface ClassRecord {
  op: "class";
  path: string;
  template?: string;
  class?: Class;
  watch?: true | "consuming" | "non-consuming";
  host?: false;
  /// A sink says so (spec 16, *Sinks*), so a run that learned it from the
  /// record knows it is one.
  readable?: false;
}

/// Whether a descriptor describes a checkpoint-safe sink (spec 16,
/// *Sinks*): a write-only `observation` path.
export const isSink = (descriptor: Descriptor): boolean =>
  descriptor.class === "observation" && descriptor.readable === false;

export type Described =
  | { kind: "unrouted" }
  | { kind: "no-lens" }
  | { kind: "undescribed" }
  | { kind: "found"; descriptor: Descriptor; pinned: boolean };

/// A namespace mount: its prefix, and the store paths beneath it reach
/// (relative to the prefix).
export interface Mount {
  prefix: string;
  store: HostStore;
  /// A resumable mount (the network): a checkpoint holds its state, and
  /// writes through it are no effects (spec 16, *What a checkpoint holds*).
  resumable?: boolean;
  /// Writes the mount itself says are sink writes (a management store's,
  /// on the writer's own instance; spec 16, *Sinks*), `rest` beneath it.
  sinkWrites?: (rest: string) => boolean;
  /// Under a restore's `until`: whether a replayed write beneath the
  /// mount was a sink write of the recording instance (spec 16, *Sinks*:
  /// judged against the checkpoint's `instance`, never what holds a
  /// handle id now). Such a write is no peer write.
  replaySink?: (rest: string) => boolean;
  /// Shown each operation a restore's replayed prefix made beneath the
  /// mount (a resumable mount learns what it must reconcile).
  replayed?: (rest: string, replayed: { op: "read"; found?: unknown } | { op: "write"; data: unknown; written?: string }) => void;
  /// Watches on the mount's paths (spec 09, and a wake set's, spec 16):
  /// wait on `rest` (beneath the prefix; `at` the namespace path) for
  /// watch `id`, its firing reaching the Block's mailbox as `{"$watch":
  /// id, error?}`; and stop waiting. A mount without them is not
  /// watchable (a watch on it is refused as unwired).
  watch?: (id: number, rest: string, at: string) => void;
  unwatch?: (id: number) => void;
}

/// The most templates one mount pins (the native `MAX_TEMPLATES`).
export const MAX_TEMPLATES = 256;

const placeholder = (c: string): boolean => c.length > 2 && c.startsWith("{") && c.endsWith("}");

/// Whether `template` matches `rest`, each placeholder any one component;
/// the empty template is the mount's root alone.
export function templateMatches(template: string, rest: readonly string[]): boolean {
  if (template === "") return rest.length === 0;
  const parts = template.split("/");
  return parts.length === rest.length && parts.every((t, i) => placeholder(t) || t === rest[i]);
}

function descriptorOf(value: StoreValue): { descriptor: Descriptor; template?: string } | undefined {
  if (value === null || typeof value !== "object" || Array.isArray(value) || value instanceof Uint8Array) {
    return undefined;
  }
  const map = value as Record<string, unknown>;
  const descriptor: Descriptor = {};
  if (typeof map["blocking"] === "boolean") descriptor.blocking = map["blocking"];
  if (typeof map["consuming"] === "boolean") descriptor.consuming = map["consuming"];
  const cls = map["class"];
  if (cls === "input" || cls === "effect" || cls === "observation") descriptor.class = cls;
  const expired = map["expired"];
  if (expired === "absent" || expired === "deadline_exceeded") descriptor.expired = expired;
  if (typeof map["readable"] === "boolean") descriptor.readable = map["readable"];
  const out: { descriptor: Descriptor; template?: string } = { descriptor };
  if (typeof map["template"] === "string") out.template = map["template"];
  return out;
}

/// Why a watch may not wait on what `descriptor` describes, if it may not.
export function unwatchable(descriptor: Descriptor): string | undefined {
  if (descriptor.blocking !== true) return "its meta does not declare it blocking";
  if (descriptor.consuming === false) return undefined;
  if (descriptor.consuming === true) return "its meta declares it consuming";
  return "its meta does not declare it non-consuming";
}

/// The class record of a pin.
function record(prefix: string, template: string, descriptor: Descriptor): ClassRecord {
  const out: ClassRecord = { op: "class", path: prefix, template };
  if (descriptor.class !== undefined) out.class = descriptor.class;
  if (descriptor.blocking === true) {
    out.watch =
      descriptor.consuming === false ? true : descriptor.consuming === true ? "consuming" : "non-consuming";
  }
  if (isSink(descriptor)) out.readable = false;
  return out;
}

/// The pin a class record holds.
function adopted(line: ClassRecord): { template?: string; descriptor: Descriptor } {
  const descriptor: Descriptor = {};
  if (line.watch === true) {
    descriptor.blocking = true;
    descriptor.consuming = false;
  } else if (line.watch === "consuming") {
    descriptor.blocking = true;
    descriptor.consuming = true;
  } else if (line.watch === "non-consuming") {
    descriptor.blocking = true;
  }
  if (line.class !== undefined) descriptor.class = line.class;
  if (line.readable === false) descriptor.readable = false;
  return line.template === undefined ? { descriptor } : { template: line.template, descriptor };
}

/// Whether a refusal will stand (a transient one may answer later).
const permanent = (error: unknown): boolean =>
  !(
    error instanceof StoreError &&
    [status.OVERLOADED, status.DEADLINE_EXCEEDED, status.CANCELLED, status.RESOURCE_LIMIT, status.OTHER].includes(
      error.code as never,
    )
  ) && error instanceof StoreError;

class MountMeta {
  serves: boolean | undefined;
  readonly pins: [string, Descriptor][] = [];

  lookup(rest: readonly string[]): Descriptor | undefined {
    const literals = (t: string): number => t.split("/").filter((c) => !placeholder(c)).length;
    let best: [number, Descriptor] | undefined;
    for (const [template, descriptor] of this.pins) {
      if (!templateMatches(template, rest)) continue;
      const score = literals(template);
      // The most literal components; the earliest pinned among equals.
      if (best === undefined || score > best[0]) best = [score, descriptor];
    }
    return best?.[1];
  }

  /// `true` newly pinned, `false` already pinned, `undefined` when full.
  insert(template: string, descriptor: Descriptor): boolean | undefined {
    if (this.pins.some(([t]) => t === template)) return false;
    if (this.pins.length >= MAX_TEMPLATES) return undefined;
    this.pins.push([template, descriptor]);
    return true;
  }
}

export type Mode = "live" | "recording" | "replaying";

/// A block namespace's view of its mounts' meta lenses.
export class MetaLens {
  readonly mounts: readonly Mount[];
  mode: Mode;
  private readonly meta = new Map<string, MountMeta>();
  private pending: ClassRecord[] = [];

  constructor(mounts: readonly Mount[], mode: Mode = "live") {
    this.mounts = mounts;
    this.mode = mode;
  }

  /// The mount `at` reaches, and the path beneath it.
  route(at: string): { mount: Mount; rest: string[] } | undefined {
    let best: Mount | undefined;
    for (const mount of this.mounts) {
      if ((at === mount.prefix || at.startsWith(`${mount.prefix}/`)) && (best === undefined || mount.prefix.length > best.prefix.length)) {
        best = mount;
      }
    }
    if (best === undefined) return undefined;
    const rest = at.slice(best.prefix.length + 1);
    return { mount: best, rest: rest === "" ? [] : rest.split("/") };
  }

  private mountMeta(prefix: string): MountMeta {
    let found = this.meta.get(prefix);
    if (found === undefined) {
      found = new MountMeta();
      this.meta.set(prefix, found);
    }
    return found;
  }

  /// The pins learned while recording since the last call, in order.
  takePending(): ClassRecord[] {
    const out = this.pending;
    this.pending = [];
    return out;
  }

  /// Adopt a replayed class record.
  adopt(line: ClassRecord): void {
    const { template, descriptor } = adopted(line);
    if (template !== undefined) this.mountMeta(line.path).insert(template, descriptor);
  }

  /// The descriptor `at` declares: pinned first; otherwise (not
  /// replaying) the mount's lens, read and pinned.
  describe(at: string): Described {
    const routed = this.route(at);
    if (routed === undefined) return { kind: "unrouted" };
    const { mount, rest } = routed;
    const meta = this.mountMeta(mount.prefix);
    if (meta.serves === false) return { kind: "no-lens" };
    const pinned = meta.lookup(rest);
    if (pinned !== undefined) return { kind: "found", descriptor: pinned, pinned: true };
    if (this.mode === "replaying") return { kind: "undescribed" };
    if (meta.serves === undefined) {
      let serves: boolean;
      try {
        const lens = mount.store.read("meta");
        serves = lens !== null && typeof lens === "object" && !Array.isArray(lens);
      } catch (error) {
        if (!permanent(error)) return { kind: "undescribed" };
        serves = false;
      }
      meta.serves = serves;
      if (!serves) return { kind: "no-lens" };
    }
    let found: StoreValue | undefined;
    try {
      found = mount.store.read(rest.length === 0 ? "meta" : `meta/${rest.join("/")}`);
    } catch {
      return { kind: "undescribed" };
    }
    const parsed = found === undefined ? undefined : descriptorOf(found);
    if (parsed === undefined) return { kind: "undescribed" };
    const template =
      parsed.template !== undefined && templateMatches(parsed.template, rest) ? parsed.template : rest.join("/");
    const inserted = meta.insert(template, parsed.descriptor);
    if (inserted === true && this.mode === "recording") {
      this.pending.push(record(mount.prefix, template, parsed.descriptor));
    }
    return { kind: "found", descriptor: parsed.descriptor, pinned: inserted !== undefined };
  }

  /// The descriptor `at` declares, read without pinning it (spec 16: an
  /// observation turn's reads change nothing a recording pins), in every
  /// mode, replay included: pinned first, otherwise the mount's lens, read
  /// live. `undefined` when none can be read.
  peek(at: string): Descriptor | undefined {
    const routed = this.route(at);
    if (routed === undefined) return undefined;
    const { mount, rest } = routed;
    const pinned = this.meta.get(mount.prefix)?.lookup(rest);
    if (pinned !== undefined) return pinned;
    try {
      const found = mount.store.read(rest.length === 0 ? "meta" : `meta/${rest.join("/")}`);
      return found === undefined ? undefined : descriptorOf(found)?.descriptor;
    } catch {
      return undefined;
    }
  }

  /// The class the transcript obeys for `at`: the `/iso` defaults beneath
  /// `iso/`; a pinned descriptor's beneath a mount; none otherwise.
  classOf(at: string): Class | undefined {
    if (at === "iso" || at.startsWith("iso/")) return isoClass(at.split("/").slice(1));
    const described = this.describe(at);
    return described.kind === "found" && described.pinned ? described.descriptor.class : undefined;
  }
}

/// The spec 12 class of an `/iso` path where it is not `input`: the
/// writes that leave the block (`effect`) — the native `iso_class`.
export function isoClass(rel: readonly string[]): Class | undefined {
  const [a, b] = rel;
  if (rel.length === 2 && a === "stdio" && (b === "stdout" || b === "stderr")) return "effect";
  if (rel.length === 2 && a === "console" && (b === "tx" || b === "err")) return "effect";
  if (rel.length === 2 && a === "log") return "effect";
  if (rel.length === 2 && a === "shutdown" && b === "complete") return "effect";
  if (rel.length === 2 && a === "self" && b === "interface") return "effect";
  if (rel.length === 3 && a === "server" && b === "responses") return "effect";
  return undefined;
}
