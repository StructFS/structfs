// The management store's archive (isotope/spec/16-turns-and-checkpoints.md,
// *The page and blob stores*, *Checkpoints are values*, *Retention*), a
// port of featherweight-runtime's `archive.rs`:
//
//   checkpoints/<c>        checkpoint values (or {"pending": true}, {"failed": …})
//   pages/sha256_<hex>     memory pages: 65536 Bytes each, write-once
//   blobs/sha256_<hex>     definitions and artifacts: Bytes, write-once
//
// Pages and blobs are content-addressed by SHA-256 (SubtleCrypto, so the
// names are the native runtime's). An item's count is the number of
// checkpoints that name it, plus one for each capture, import or restore
// in progress that selected it (a `Provisional`), so a concurrent release
// never deletes an item out from under one. An unreferenced item stays
// until it is deleted (`null`) or the store ends — but one an in-place
// observation's rollback base put there, and nothing else touched since,
// goes with the last base that names it.
//
// The archive itself is synchronous; only hashing is not (SubtleCrypto
// answers a promise), so a write of an item is hashed first, then stored.

import { keyOf } from "./namecode.ts";
import { canonicalText, RawJson, status, StoreError, type StoreValue } from "./structfs-host.ts";
import { encodeValueJsonBytes } from "./value-json.ts";
import { parseBreakpoints } from "./breakpoint.ts";
import { budgetFrom, TIME_UNIT } from "./turns.ts";

/// A memory page: the wasm page size.
export const PAGE_SIZE = 65536;
/// The default bound on checkpoints per store (pending and failed entries
/// do not count).
export const MAX_CHECKPOINTS = 1024;
/// The default bound on one blob.
export const MAX_BLOB_BYTES = 256 * 1024 * 1024;
/// The default bound on the bytes the pages, blobs and checkpoint values
/// hold together.
export const DEFAULT_QUOTA = 16 * 1024 * 1024 * 1024;
/// The most bytes one checkpoint value may encode to (Value JSON).
export const MAX_VALUE_BYTES = 16 * 1024 * 1024;
/// The most pending and failed checkpoint entries one instance's captures
/// may leave in a store.
export const MAX_UNSETTLED_PER_INSTANCE = 64;
/// The most pending and failed checkpoint entries one store keeps.
export const MAX_UNSETTLED = 1024;

/// The two content-addressed collections.
export type Kind = "pages" | "blobs";

const ITEM_NAME = /^sha256_[0-9a-f]{64}$/;

/// Whether `name` spells an item name: `sha256_` and 64 lowercase hex digits.
export const isItemName = (name: string): boolean => ITEM_NAME.test(name);

/// `sha256_` and the 64 lowercase hex digits of `bytes`' SHA-256.
export async function nameOf(bytes: Uint8Array): Promise<string> {
  const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", bytes as Uint8Array<ArrayBuffer>));
  let hex = "sha256_";
  for (const byte of digest) hex += byte.toString(16).padStart(2, "0");
  return hex;
}

/// The `Reference` to item `name`, relative to the store's root.
export const itemLink = (kind: Kind, name: string): Record<string, unknown> => ({ path: `${kind}/${name}` });

/// The item a Reference's path names, if it names one.
export function itemOf(path: string): { kind: Kind; name: string } | undefined {
  const slash = path.indexOf("/");
  if (slash < 0) return undefined;
  const collection = path.slice(0, slash);
  const name = path.slice(slash + 1);
  if ((collection !== "pages" && collection !== "blobs") || !isItemName(name)) return undefined;
  return { kind: collection, name };
}

const isMap = (value: unknown): value is Record<string, unknown> =>
  value !== null &&
  typeof value === "object" &&
  !Array.isArray(value) &&
  !(value instanceof Uint8Array) &&
  !(value instanceof RawJson);

/// A `Reference`'s shape: a map of only `path` (a string) and an optional
/// `type`.
export function referenceOf(value: unknown): { path: string; type?: unknown } | undefined {
  if (!isMap(value) || typeof value["path"] !== "string") return undefined;
  const keys = Object.keys(value);
  if (keys.some((key) => key !== "path" && key !== "type")) return undefined;
  return value as { path: string; type?: unknown };
}

/// Whether `value` holds a Reference-shaped map anywhere.
export function holdsReference(value: unknown): boolean {
  if (referenceOf(value) !== undefined) return true;
  if (Array.isArray(value)) return value.some(holdsReference);
  if (isMap(value)) return Object.values(value).some(holdsReference);
  return false;
}

/// An integer value (a number, a bigint, or RawJson's digits).
export function integerOf(value: unknown): bigint | undefined {
  if (typeof value === "number") return Number.isSafeInteger(value) ? BigInt(value) : undefined;
  if (typeof value === "bigint") return value;
  if (value instanceof RawJson && /^-?(0|[1-9]\d*)$/.test(value.text)) return BigInt(value.text);
  return undefined;
}

/// A deep copy of a store value that keeps its kinds (`structuredClone`
/// would turn RawJson and JsonFloat into plain maps).
export function cloneValue<T>(value: T): T {
  if (value instanceof Uint8Array) return value.slice() as T;
  if (Array.isArray(value)) return value.map((item: unknown) => cloneValue(item)) as T;
  if (value !== null && typeof value === "object" && Object.getPrototypeOf(value) === Object.prototype) {
    return Object.fromEntries(Object.entries(value).map(([key, member]) => [key, cloneValue(member)])) as T;
  }
  // Scalars, and RawJson and JsonFloat, which are immutable.
  return value;
}

/// A non-negative integer value.
export function unsignedOf(value: unknown): bigint | undefined {
  const n = integerOf(value);
  return n !== undefined && n >= 0n ? n : undefined;
}

/// A checkpoint value's encoded size (Value JSON), as the quota counts it.
export function valueSize(value: StoreValue): number {
  try {
    return encodeValueJsonBytes(value).length;
  } catch {
    return Number.MAX_SAFE_INTEGER;
  }
}

const invalid = (message: string): StoreError =>
  new StoreError(status.INVALID_ARGUMENT, message, { kind: "invalid_argument" });
const conflict = (message: string): StoreError => new StoreError(status.CONFLICT, message, { kind: "conflict" });
const resourceLimit = (message: string): StoreError =>
  new StoreError(status.RESOURCE_LIMIT, message, { kind: "resource_limit" });
const overloaded = (message: string): StoreError =>
  new StoreError(status.OVERLOADED, message, { kind: "overloaded" });
export const notFound = (path: string): StoreError =>
  new StoreError(status.NOT_FOUND, `not found: ${path}`, { kind: "not_found", path });

/// The canonical decimal id `text` names (`PathComponent::id_of`).
export const idOf = (text: string): number | undefined =>
  /^(0|[1-9]\d{0,15})$/.test(text) && Number(text) <= MAX_ID ? Number(text) : undefined;

/// The largest id the store mints, and the largest `idOf` reads: every
/// safe integer, so each id minted is one a path can name.
export const MAX_ID = Number.MAX_SAFE_INTEGER;

/// Whether `bytes` are all zero: a page at a time, four bytes a step (as
/// 32-bit words: reading 64-bit ones would allocate a BigInt each).
export function isZero(bytes: Uint8Array): boolean {
  const words = bytes.byteOffset % 4 === 0 ? Math.floor(bytes.length / 4) : 0;
  if (words > 0) {
    const view = new Uint32Array(bytes.buffer, bytes.byteOffset, words);
    for (let i = 0; i < words; i += 1) if (view[i] !== 0) return false;
  }
  for (let i = words * 4; i < bytes.length; i += 1) if (bytes[i] !== 0) return false;
  return true;
}

/// The item a field the spec defines as an item Reference names.
function itemField(value: unknown, kind: Kind, what: string): string {
  const link = referenceOf(value);
  const item = link !== undefined && link.type === undefined ? itemOf(link.path) : undefined;
  if (item === undefined || item.kind !== kind) {
    throw invalid(`a checkpoint's ${what} is a Reference to ${kind}/sha256_<hex>`);
  }
  return item.name;
}

/// The items a checkpoint value names (`"pages/sha256_…"`, `"blobs/…"`),
/// its shape checked (spec 16, *What a checkpoint holds*), as natively
/// (`archive::checkpoint_items`): only its `definition`, each block's
/// `artifact` and each block's `memory.pages` are item References, no
/// other Reference appears anywhere, and every other field is shape-checked.
/// Anything else is `invalid_argument`; a pending or failed entry's shape
/// is `conflict`.
export function checkpointItems(value: StoreValue): Set<string> {
  const bad = (what: string): StoreError => invalid(`a checkpoint's ${what}`);
  if (!isMap(value)) throw invalid("a checkpoint is a map");
  if (value["pending"] === true) throw conflict("checkpoint is pending");
  if (Object.hasOwn(value, "failed")) throw conflict("checkpoint failed");
  if (valueSize(value) > MAX_VALUE_BYTES) {
    throw resourceLimit(`a checkpoint value is at most ${MAX_VALUE_BYTES} bytes`);
  }
  for (const key of Object.keys(value).sort()) {
    if (!["definition", "label", "instance", "parent", "determinism", "scheduler", "blocks"].includes(key)) {
      throw bad(`field '${key}' is not one a checkpoint holds`);
    }
  }
  const items = new Set<string>();
  items.add(`blobs/${itemField(value["definition"], "blobs", "definition")}`);
  const label = value["label"];
  if (label !== undefined && (typeof label !== "string" || new TextEncoder().encode(label).length > 256)) {
    throw bad("label is a string of at most 256 bytes");
  }
  for (const key of ["instance", "parent"]) {
    if (value[key] !== undefined && unsignedOf(value[key]) === undefined) {
      throw bad(`${key} is a non-negative integer`);
    }
  }
  const mode = value["determinism"];
  if (!isMap(mode)) throw bad("determinism is a map");
  let seeded: boolean;
  if (mode["mode"] === "live") seeded = false;
  else if (mode["mode"] === "seeded" || mode["mode"] === "simulation") seeded = true;
  else throw bad("determinism.mode is live, seeded or simulation");
  if (
    Object.keys(mode).some((k) => k !== "mode" && k !== "seed") ||
    seeded !== (mode["seed"] !== undefined && unsignedOf(mode["seed"]) !== undefined)
  ) {
    throw bad("determinism is {mode, seed?}");
  }
  const scheduler = value["scheduler"];
  if (
    scheduler !== undefined &&
    scheduler !== null &&
    !(isMap(scheduler) && Object.keys(scheduler).length === 1 && unsignedOf(scheduler["rng"]) !== undefined)
  ) {
    throw bad("scheduler is null or {rng}");
  }
  const blocks = value["blocks"];
  if (!isMap(blocks)) throw bad("blocks is a map");
  // The `time` unit needs a virtual clock (spec 16, *The `time` unit*).
  const live = !seeded;
  for (const key of Object.keys(blocks).sort()) {
    const entry = blocks[key];
    if (!isMap(entry)) throw bad(`block '${key}' is not a map`);
    items.add(`blobs/${itemField(entry["artifact"], "blobs", `block '${key}' artifact`)}`);
    const state = entry["status"];
    if (typeof state !== "string" || !["created", "running", "idle", "stopped"].includes(state)) {
      throw bad(`block '${key}' status`);
    }
    for (const field of Object.keys(entry).sort()) {
      const member = entry[field];
      switch (field) {
        case "artifact":
        case "status":
          break;
        case "memory": {
          if (
            !isMap(member) ||
            unsignedOf(member["page_size"]) !== BigInt(PAGE_SIZE) ||
            Object.keys(member).some((k) => !["page_size", "size", "pages"].includes(k))
          ) {
            throw bad(`block '${key}' memory is {page_size: 65536, size, pages}`);
          }
          const size = unsignedOf(member["size"]);
          if (size === undefined || size > 0xffffffffn) throw bad(`block '${key}' memory.size`);
          const pages = member["pages"];
          if (pages === undefined) break;
          if (!isMap(pages)) throw bad(`block '${key}' memory.pages is a map`);
          for (const page of Object.keys(pages).sort()) {
            const index = idOf(page);
            if (index === undefined || BigInt(index) >= size) throw bad(`block '${key}' page index '${page}'`);
            items.add(`pages/${itemField(pages[page], "pages", `block '${key}' page ${page}`)}`);
          }
          break;
        }
        case "globals": {
          if (!isMap(member)) throw bad(`block '${key}' globals is a map`);
          for (const name of Object.keys(member).sort()) {
            const global = member[name];
            let typed = false;
            if (isMap(global) && Object.keys(global).length === 1) {
              const [tag, inner] = Object.entries(global)[0] as [string, unknown];
              if (tag === "i32" || tag === "i64") typed = integerOf(inner) !== undefined;
              else if (tag === "f32" || tag === "f64") typed = unsignedOf(inner) !== undefined;
              else if (tag === "v128") typed = inner instanceof Uint8Array && inner.length === 16;
            }
            if (!typed) throw bad(`block '${key}' global '${name}' is not typed`);
          }
          break;
        }
        case "replay_key":
          if (typeof member !== "string") throw unknownField(key, field);
          break;
        case "unit": {
          // With several units, `unit` is the primary, `units[0]`.
          const listed = unitsOf(entry["units"]);
          if (typeof member !== "string" || (listed !== undefined && listed[0] !== member)) {
            throw bad(`block '${key}' unit is a name, the first of its units`);
          }
          break;
        }
        case "turns":
          if (unsignedOf(member) === undefined) throw unknownField(key, field);
          break;
        case "units": {
          // Several units (spec 16, *What a checkpoint holds*): their
          // distinct names.
          const names = unitsOf(member);
          if (names === undefined || names.length === 0 || new Set(names).size !== names.length) {
            throw bad(`block '${key}' units is a list of distinct names`);
          }
          break;
        }
        case "stamp": {
          // A map with exactly the units' names, or an integer for one.
          const listed = unitsOf(entry["units"]);
          const fits =
            listed === undefined
              ? unsignedOf(member) !== undefined
              : isMap(member) &&
                Object.keys(member).length === listed.length &&
                listed.every((unit) => Object.hasOwn(member, unit) && unsignedOf(member[unit]) !== undefined);
          if (!fits) throw bad(`block '${key}' stamp is a non-negative integer, or a map of its units' counters`);
          break;
        }
        case "breakpoints": {
          // `{set, next, hit?}`, every id a canonical decimal below
          // `next`, every unit one the entry declares, or `time` under a
          // virtual clock; none in force that the stamp already reached.
          const declared = unitsOf(entry["units"]) ?? (typeof entry["unit"] === "string" ? [entry["unit"]] : []);
          const stamp = entry["stamp"];
          const counter = (unit: string): bigint | undefined =>
            isMap(stamp) ? unsignedOf(stamp[unit]) : declared.length === 1 ? unsignedOf(stamp) : undefined;
          const parsed = parseBreakpoints(member);
          const fits =
            parsed !== undefined &&
            [...parsed.set.values(), ...parsed.hit.map(([, breakpoint]) => breakpoint)].every(
              ({ unit }) => declared.includes(unit) || (unit === TIME_UNIT && !live),
            ) &&
            [...parsed.set.values()].every(({ unit, at }) => {
              const now = counter(unit);
              return now === undefined || at > now;
            });
          if (!fits) {
            throw bad(
              `block '${key}' breakpoints is {set, next, hit?} in its units (or time, under a virtual clock), none in force at or below its stamp`,
            );
          }
          break;
        }
        case "remainder": {
          // Limits, as `turn_limit` takes them: positive, in a unit other
          // than the primary (`units[0]`).
          const others = (unitsOf(entry["units"]) ?? []).slice(1);
          const rest = budgetFrom(member);
          if (rest === undefined || !Object.entries(rest.limits).every(([unit, n]) => n > 0n && others.includes(unit))) {
            throw bad(
              `block '${key}' remainder is a non-negative integer or {budget, limits}, its limits positive and in units other than the primary`,
            );
          }
          break;
        }
        case "wake_after":
          if (!Array.isArray(member) || !member.every((at) => at === null || integerOf(at) !== undefined)) {
            throw bad(`block '${key}' wake_after is a list of instants`);
          }
          break;
        case "cursor":
          if (!isMap(member) || Object.keys(member).length !== 1 || unsignedOf(member["operations"]) === undefined) {
            throw bad(`block '${key}' cursor is {operations}`);
          }
          break;
        case "effects":
          if (!Array.isArray(member) || !member.every((mount) => typeof mount === "string")) {
            throw bad(`block '${key}' effects is a list of mounts`);
          }
          break;
        case "iso":
        case "providers":
        case "wake":
          if (!isMap(member) || holdsReference(member)) {
            throw bad(
              `block '${key}' ${field} is a map holding no Reference (only pages and blobs are named by Reference)`,
            );
          }
          break;
        default:
          throw unknownField(key, field);
      }
    }
    if (state === "created" && Object.hasOwn(entry, "memory")) {
      throw bad(`block '${key}' was created only, yet holds memory`);
    }
  }
  return items;
}

/// A checkpoint entry's `units`: a list of strings.
const unitsOf = (value: unknown): string[] | undefined =>
  Array.isArray(value) && value.every((name) => typeof name === "string") ? (value as string[]) : undefined;

const unknownField = (key: string, field: string): StoreError =>
  invalid(`a checkpoint's block '${key}' field '${field}' is not one a checkpoint holds, or not its shape`);

interface Item {
  bytes: Uint8Array;
  /// Checkpoints that name it.
  refs: number;
  /// Captures, imports and restores in progress that selected it.
  provisional: number;
  /// Put here by an in-place observation's rollback base, and touched by
  /// nothing else since (no upload, capture, import or checkpoint): the
  /// bases delete it once none names it (spec 16, *Inspecting a held
  /// instance in place*).
  baseOwned: boolean;
}

/// One entry of `checkpoints`.
type Entry =
  /// A capture requested from inside its instance, not yet run.
  | { kind: "pending"; from: number | undefined }
  /// It failed; released with `null`.
  | { kind: "failed"; from: number | undefined; error: string }
  /// A checkpoint value, the items it names, and its encoded size.
  | { kind: "held"; from: number | undefined; value: StoreValue; items: Set<string>; size: number };

const entryValue = (entry: Entry): StoreValue => {
  switch (entry.kind) {
    case "pending":
      return { pending: true };
    case "failed":
      return { failed: entry.error };
    case "held":
      return cloneValue(entry.value);
  }
};

/// The host's bounds on one archive.
export interface Limits {
  quota: number;
  maxBlobBytes: number;
  maxCheckpoints: number;
}

/// Provisional references a capture, import or restore holds on the items
/// it selected, until `release` (after its commit made them the
/// checkpoint's, or after it failed).
export class Provisional {
  readonly items: string[] = [];
  private released = false;
  private readonly archive: Archive;
  /// A rollback base's: what it puts in the store is base-owned.
  readonly base: boolean;

  constructor(archive: Archive, base = false) {
    this.archive = archive;
    this.base = base;
  }

  /// Give the references back (once).
  release(): void {
    if (this.released) return;
    this.released = true;
    for (const at of this.items.splice(0)) {
      const item = this.archive.itemAt(at);
      if (item !== undefined) item.provisional = Math.max(0, item.provisional - 1);
    }
  }
}

/// The checkpoints, pages and blobs of one management store.
export class Archive {
  private readonly pages = new Map<string, Item>();
  private readonly blobs = new Map<string, Item>();
  private readonly checkpoints = new Map<number, Entry>();
  /// The next checkpoint id: minted in order, never reused.
  private next = 0;
  /// The bytes the pages, blobs and checkpoint values hold together.
  private stored = 0;
  limits: Limits = { quota: DEFAULT_QUOTA, maxBlobBytes: MAX_BLOB_BYTES, maxCheckpoints: MAX_CHECKPOINTS };
  /// Verification mode (spec 16, *Incremental capture and the trusted
  /// hint*): every capture also hashes every page and checks the hint.
  verify = false;

  private items(kind: Kind): Map<string, Item> {
    return kind === "pages" ? this.pages : this.blobs;
  }

  /// The item at `"pages/<h>"` or `"blobs/<h>"`.
  itemAt(at: string): Item | undefined {
    const item = itemOf(at);
    return item === undefined ? undefined : this.items(item.kind).get(item.name);
  }

  // === Items ===

  /// Check `bytes` may be stored as a `kind` item: its name (by hash), and
  /// the name the writer gave, if any, must be it.
  async admit(kind: Kind, bytes: Uint8Array, named?: string): Promise<string> {
    if (kind === "pages" && bytes.length !== PAGE_SIZE) {
      throw invalid(`a page is exactly ${PAGE_SIZE} bytes, not ${bytes.length}`);
    }
    if (kind === "pages" && isZero(bytes)) {
      throw invalid("an all-zero page is never stored: a page absent from a memory map is zero");
    }
    if (kind === "blobs" && bytes.length > this.limits.maxBlobBytes) {
      throw resourceLimit(`a blob is at most ${this.limits.maxBlobBytes} bytes`);
    }
    const hashed = await nameOf(bytes);
    if (named !== undefined && named !== hashed) {
      throw invalid(`${kind}/${named} does not match its bytes, whose name is ${hashed}`);
    }
    return hashed;
  }

  /// Store `bytes`, already admitted as `name` (the caller's own copy, or
  /// one it does not change); a provisional reference for `guard` when
  /// given. Whether it was new.
  insert(kind: Kind, name: string, bytes: Uint8Array, guard?: Provisional): boolean {
    const items = this.items(kind);
    const fresh = !items.has(name);
    if (fresh) {
      if (this.stored + bytes.length > this.limits.quota) {
        throw resourceLimit(`the archive's quota of ${this.limits.quota} bytes is full`);
      }
      this.stored += bytes.length;
      items.set(name, { bytes, refs: 0, provisional: 0, baseOwned: guard?.base === true });
    } else if (guard?.base !== true) {
      // An upload or a capture of the same bytes: no base's any more.
      const item = items.get(name);
      if (item !== undefined) item.baseOwned = false;
    }
    if (guard !== undefined) {
      const item = items.get(name);
      if (item !== undefined) item.provisional += 1;
      guard.items.push(`${kind}/${name}`);
    }
    return fresh;
  }

  /// `write pages <Bytes>` / `write blobs <Bytes>` (`named`: written to the
  /// item's own path): its name. Something already present changes nothing.
  async put(kind: Kind, bytes: Uint8Array, named?: string): Promise<string> {
    // Copied before it is hashed: a caller reusing its buffer while the
    // hash is awaited never stores bytes under another's name.
    const own = bytes.slice();
    const name = await this.admit(kind, own, named);
    this.insert(kind, name, own);
    return name;
  }

  /// Store an item a capture selected, with a provisional reference.
  async putSelected(kind: Kind, bytes: Uint8Array, guard: Provisional): Promise<string> {
    const own = bytes.slice();
    const name = await this.admit(kind, own);
    this.insert(kind, name, own, guard);
    return name;
  }

  /// Take a provisional reference on an item already present: `false`
  /// when it is not there.
  select(kind: Kind, name: string, guard: Provisional): boolean {
    const item = this.items(kind).get(name);
    if (item === undefined) return false;
    item.provisional += 1;
    if (!guard.base) item.baseOwned = false;
    guard.items.push(`${kind}/${name}`);
    return true;
  }

  /// Delete `name` if it is base-owned and nothing names it now: what a
  /// dropped rollback base leaves behind. An item anything else put,
  /// selected or named stays.
  releaseBaseOwned(kind: Kind, name: string): void {
    const item = this.items(kind).get(name);
    if (item === undefined || !item.baseOwned || item.refs > 0 || item.provisional > 0) return;
    this.items(kind).delete(name);
    this.stored = Math.max(0, this.stored - item.bytes.length);
  }

  /// Whether the store holds item `name` (`insert` then keeps the bytes it
  /// has, never the ones given).
  has(kind: Kind, name: string): boolean {
    return this.items(kind).has(name);
  }

  /// An item's bytes.
  get(kind: Kind, name: string): Uint8Array | undefined {
    return this.items(kind).get(name)?.bytes;
  }

  /// `write <collection>/<h> null`: delete an unreferenced item (`conflict`
  /// on a referenced one; nothing for an absent one).
  delete(kind: Kind, name: string): void {
    const item = this.items(kind).get(name);
    if (item === undefined) return;
    if (item.refs > 0 || item.provisional > 0) {
      throw conflict(
        `${kind}/${name} is referenced (${item.refs} checkpoint(s), ${item.provisional} capture(s), ` +
          "import(s) or restore(s) in progress)",
      );
    }
    this.items(kind).delete(name);
    this.stored = Math.max(0, this.stored - item.bytes.length);
  }

  /// An item's checkpoint count and provisional count.
  counts(kind: Kind, name: string): { refs: number; provisional: number } | undefined {
    const item = this.items(kind).get(name);
    return item === undefined ? undefined : { refs: item.refs, provisional: item.provisional };
  }

  /// Every item name of `kind`, in order.
  names(kind: Kind): string[] {
    return [...this.items(kind).keys()].sort();
  }

  /// Every item referenced by a checkpoint or a provisional reference.
  referenced(): string[] {
    const out: string[] = [];
    for (const kind of ["pages", "blobs"] as const) {
      for (const [name, item] of this.items(kind)) {
        if (item.refs > 0 || item.provisional > 0) out.push(`${kind}/${name}`);
      }
    }
    return out.sort();
  }

  // === Checkpoints ===

  private held(): number {
    let n = 0;
    for (const entry of this.checkpoints.values()) if (entry.kind === "held") n += 1;
    return n;
  }

  /// Refuse a new checkpoint past the bound (`resource_limit`).
  private bounded(): void {
    const max = this.limits.maxCheckpoints;
    if (this.held() >= max) {
      throw resourceLimit(`the store holds ${max} checkpoints, its bound; release one first`);
    }
  }

  /// Charge a checkpoint value of `size` bytes to the quota.
  private charge(size: number): void {
    if (this.stored + size > this.limits.quota) {
      throw resourceLimit(`the archive's quota of ${this.limits.quota} bytes is full`);
    }
    this.stored += size;
  }

  /// Mint a pending checkpoint id for a capture of instance `from`:
  /// `overloaded` past the per-instance or per-store bound on pending and
  /// failed entries.
  reserve(from: number | undefined): number {
    this.bounded();
    let own = 0;
    let unsettled = 0;
    for (const entry of this.checkpoints.values()) {
      if (entry.kind === "held") continue;
      unsettled += 1;
      if (entry.from === from) own += 1;
    }
    if (own >= MAX_UNSETTLED_PER_INSTANCE) {
      throw overloaded(
        `instance ${from ?? "?"} has ${MAX_UNSETTLED_PER_INSTANCE} pending and failed checkpoints; ` +
          "release its failed ones first",
      );
    }
    if (unsettled >= MAX_UNSETTLED) {
      throw overloaded(
        `the store holds ${MAX_UNSETTLED} pending and failed checkpoints; release the failed ones first`,
      );
    }
    const id = this.next;
    this.next = nextAfter(id);
    this.checkpoints.set(id, { kind: "pending", from });
    return id;
  }

  private failWith(id: number, error: unknown): void {
    const from = this.checkpoints.get(id)?.from;
    this.checkpoints.set(id, { kind: "failed", from, error: errorText(error) });
  }

  /// A pending capture produced `value`: it becomes checkpoint `id`, and
  /// every item it names counts it. The capture's provisional references
  /// are released after, so nothing is unreferenced between.
  commit(id: number, value: StoreValue, guard: Provisional): void {
    try {
      const items = checkpointItems(value);
      const size = valueSize(value);
      this.bounded();
      const missing = [...items].sort().find((at) => this.itemAt(at) === undefined);
      if (missing !== undefined) throw notFound(missing);
      this.charge(size);
      for (const at of items) {
        const item = this.itemAt(at);
        if (item !== undefined) {
          item.refs += 1;
          item.baseOwned = false;
        }
      }
      const from = this.checkpoints.get(id)?.from;
      this.checkpoints.set(id, { kind: "held", from, value: cloneValue(value), items, size });
    } catch (error) {
      this.failWith(id, error);
      throw error;
    } finally {
      guard.release();
    }
  }

  /// A pending capture failed with `error`.
  fail(id: number, error: unknown): void {
    this.failWith(id, error);
  }

  /// `write checkpoints <value>`: import a checkpoint value, its shape
  /// checked strictly. Every item it names must be present (`not_found`,
  /// naming the first missing one).
  import(value: StoreValue): number {
    const items = checkpointItems(value);
    const size = valueSize(value);
    this.bounded();
    const missing = [...items].sort().find((item) => this.itemAt(item) === undefined);
    if (missing !== undefined) throw notFound(missing);
    const id = this.next;
    const after = nextAfter(id);
    this.charge(size);
    for (const item of items) {
      const found = this.itemAt(item);
      if (found !== undefined) {
        found.refs += 1;
        found.baseOwned = false;
      }
    }
    this.next = after;
    this.checkpoints.set(id, { kind: "held", from: undefined, value: cloneValue(value), items, size });
    return id;
  }

  /// `write checkpoints/<c> null`: release a checkpoint (or a failed
  /// entry), decrementing every item it names. A pending one is `conflict`;
  /// an absent one changes nothing.
  release(id: number): void {
    const entry = this.checkpoints.get(id);
    if (entry === undefined) return;
    if (entry.kind === "pending") {
      throw conflict(`checkpoint ${id} is pending: it becomes a checkpoint or a failure when its capture runs`);
    }
    this.checkpoints.delete(id);
    if (entry.kind === "held") {
      for (const at of entry.items) {
        const item = this.itemAt(at);
        if (item !== undefined) item.refs = Math.max(0, item.refs - 1);
      }
      this.stored = Math.max(0, this.stored - entry.size);
    }
  }

  /// Checkpoint `id`'s value, with provisional references on every item it
  /// names taken at once: `not_found` when absent, `conflict` when pending
  /// or failed.
  checkpointSelected(id: number, guard: Provisional): StoreValue {
    const entry = this.checkpoints.get(id);
    if (entry === undefined) throw notFound(`checkpoints/${id}`);
    if (entry.kind === "pending") throw conflict(`checkpoint ${id} is pending`);
    if (entry.kind === "failed") throw conflict(`checkpoint ${id} failed`);
    for (const at of entry.items) {
      const item = this.itemAt(at);
      if (item !== undefined) item.provisional += 1;
      guard.items.push(at);
    }
    return cloneValue(entry.value);
  }

  /// What `checkpoints/<id>` reads as.
  checkpoint(id: number): StoreValue | undefined {
    const entry = this.checkpoints.get(id);
    return entry === undefined ? undefined : entryValue(entry);
  }

  /// Every checkpoint id, in order.
  ids(): number[] {
    return [...this.checkpoints.keys()].sort((a, b) => a - b);
  }

  /// The checkpoints taken from instance `from` and still held (pending and
  /// failed entries included), in order.
  takenFrom(from: number): number[] {
    return this.ids().filter((id) => this.checkpoints.get(id)?.from === from);
  }

  /// The last checkpoint taken from instance `from` before `before`.
  parentOf(from: number, before: number): number | undefined {
    return this.ids()
      .filter((id) => id < before && this.checkpoints.get(id)?.from === from)
      .pop();
  }

  // === The store paths ===

  /// A read beneath `checkpoints`, `pages` or `blobs` (`first`), `rest` the
  /// components beneath it.
  read(first: string, rest: readonly string[]): StoreValue | undefined {
    if (first === "checkpoints") {
      if (rest.length === 0) {
        return Object.fromEntries(this.ids().map((id) => [String(id), { path: `checkpoints/${id}` }]));
      }
      const id = idOf(rest[0] ?? "");
      if (id === undefined) return undefined;
      const value = this.checkpoint(id);
      return value === undefined ? undefined : navigate(value, rest.slice(1));
    }
    if (first !== "pages" && first !== "blobs") return undefined;
    if (rest.length === 0) {
      return Object.fromEntries(this.names(first).map((name) => [name, itemLink(first, name)]));
    }
    if (rest.length !== 1) return undefined;
    return this.get(first, rest[0] ?? "")?.slice();
  }

  /// A write beneath `checkpoints`, `pages` or `blobs`: the path it answers
  /// (relative to the store's root).
  async write(first: string, rest: readonly string[], value: StoreValue): Promise<string> {
    if (first === "checkpoints") {
      if (rest.length === 0) {
        if (value === null) {
          throw invalid("checkpoints are released one at a time: write null to checkpoints/<c>");
        }
        return `checkpoints/${this.import(value)}`;
      }
      if (rest.length === 1) {
        const id = idOf(rest[0] ?? "");
        if (id === undefined) throw invalid(`'${rest[0] ?? ""}' spells no checkpoint id`);
        if (value !== null) {
          if (this.checkpoint(id) !== undefined) throw conflict(`checkpoint ${id} is immutable`);
          throw notFound(rest.join("/"));
        }
        this.release(id);
        return `checkpoints/${id}`;
      }
      throw conflict("a checkpoint value is immutable; release it whole");
    }
    if (first !== "pages" && first !== "blobs") throw invalid(`${[first, ...rest].join("/")} is no path of the store`);
    const kind: Kind = first;
    if (rest.length > 1) {
      throw invalid(`${[first, ...rest].join("/")} is no path of the store: an item is written whole`);
    }
    const named = rest[0];
    if (named !== undefined && !isItemName(named)) {
      throw invalid(`'${named}' spells no ${first} name (sha256_ and 64 lowercase hex digits)`);
    }
    if (value === null) {
      if (named === undefined) throw invalid(`${first} are deleted one at a time: write null to ${first}/<h>`);
      this.delete(kind, named);
      return `${first}/${named}`;
    }
    if (!(value instanceof Uint8Array)) throw invalid(`${first} take Bytes, not ${kindName(value)}`);
    return `${first}/${await this.put(kind, value, named)}`;
  }
}

/// The id minted after `id`: `resource_limit` when the ids are exhausted.
function nextAfter(id: number): number {
  if (id >= MAX_ID) throw resourceLimit("the store's checkpoint ids are exhausted");
  return id + 1;
}

const errorText = (error: unknown): string => (error instanceof Error ? error.message : String(error));

function kindName(value: StoreValue): string {
  if (value === null) return "null";
  if (typeof value === "boolean") return "a boolean";
  if (typeof value === "number" || typeof value === "bigint" || value instanceof RawJson) return "a number";
  if (typeof value === "string") return "a string";
  if (Array.isArray(value)) return "an array";
  if (typeof value === "object") return "a map";
  return canonicalText(value);
}

/// `Value::get` of `rest` in `value`: a map's child by its key's one
/// address, an array's by its canonical index.
export function navigate(value: StoreValue, rest: readonly string[]): StoreValue | undefined {
  let at: unknown = value;
  for (const component of rest) {
    if (Array.isArray(at)) {
      const index = idOf(component);
      if (index === undefined || index >= at.length) return undefined;
      at = at[index];
    } else if (isMap(at)) {
      const key = keyOf(component);
      if (key === undefined || !Object.hasOwn(at, key)) return undefined;
      at = at[key];
    } else {
      return undefined;
    }
  }
  return at;
}
