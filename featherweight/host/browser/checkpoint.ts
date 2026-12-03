// Checkpoints of a held Block, and restores from them
// (isotope/spec/16-turns-and-checkpoints.md, *Checkpoints*), a port of
// featherweight-runtime's `checkpoint.rs`.
//
// A capture writes the Block's memory as content-addressed pages
// (archive.ts), incrementally: with the Block's `written_pages` hint, only
// the pages it reports, the pages this host wrote replies into and pages
// past the last capture's size are hashed; the rest are the last committed
// capture's. Verification mode hashes every page and checks the hint. A
// restore grows a fresh instance's memory to the captured size, zeroes it,
// copies the captured pages in and sets its mutable globals.

import {
  Archive,
  itemLink,
  itemOf,
  integerOf,
  isZero,
  nameOf,
  notFound,
  PAGE_SIZE,
  Provisional,
  referenceOf,
  holdsReference,
  unsignedOf,
  idOf,
} from "./archive.ts";
import { RawJson, status, StoreError, type StoreValue } from "./structfs-host.ts";
import { decodeValueJson, encodeValueJson } from "./value-json.ts";
import type { ExportedGlobal } from "./wasm-module.ts";
import { stampFrom, type Stamp } from "./stamp.ts";
import { budgetFrom, type TurnBudget } from "./turns.ts";

// === Guest-chosen values ===

/// The one key of an envelope: a guest-chosen value held as its Value
/// JSON text.
const ENCODED = "encoded";

const isEnvelope = (value: unknown): boolean =>
  value !== null &&
  typeof value === "object" &&
  !Array.isArray(value) &&
  Object.keys(value).length === 1 &&
  typeof (value as Record<string, unknown>)[ENCODED] === "string";

/// A guest-chosen value (a timer or watch tag, the declared interface, a
/// wake set) as a checkpoint holds it: as is, unless it would put a
/// Reference-shaped map into the checkpoint (a checkpoint's only
/// References are its pages and blobs), when it is held as its Value JSON
/// text, `{"encoded": "…"}`; an envelope-shaped value is encoded too, so
/// `guestIn` is exact.
export function guestOut(value: StoreValue): StoreValue {
  if (!holdsReference(value) && !isEnvelope(value)) return value;
  try {
    return { [ENCODED]: encodeValueJson(value) };
  } catch (error) {
    throw new StoreError(
      status.INVALID_ARGUMENT,
      `a guest value cannot be held: ${error instanceof Error ? error.message : String(error)}`,
    );
  }
}

/// The `/iso` fields a Block chooses the contents of, held through
/// `guestOut`.
export const GUEST_ISO_FIELDS = ["timers", "watches", "unread", "interface"];

/// The guest's value `guestOut` held.
export function guestIn(value: StoreValue): StoreValue {
  if (!isEnvelope(value)) return value;
  return decodeValueJson((value as Record<string, string>)[ENCODED] ?? "");
}

// === Capturing ===

/// One capture in progress: the archive it writes to, the provisional
/// references on everything it selected, and — once it ends — whether it
/// committed (a Block's dirty pages are cleared only then).
export class CaptureJob {
  readonly archive: Archive;
  readonly guard: Provisional;
  committed: boolean | undefined;

  /// `base`: a rollback base's capture, whose new pages are base-owned.
  constructor(archive: Archive, base = false) {
    this.archive = archive;
    this.guard = new Provisional(archive, base);
  }

  /// Commit the checkpoint `value` as `id`; its provisional references go
  /// with it.
  commit(id: number, value: StoreValue): void {
    try {
      this.archive.commit(id, value, this.guard);
      this.committed = true;
    } catch (error) {
      this.committed = false;
      throw error;
    }
  }

  /// It failed: its provisional references go.
  fail(): void {
    this.committed = false;
    this.guard.release();
  }
}

/// A memory image: its size in pages and its non-zero pages by name.
export interface Image {
  size: number;
  pages: Map<number, string>;
}

/// A Block's capture state, kept across captures: the image of the last
/// committed capture, the pages that may have changed since (every
/// `written_pages` report and every page a reply was written into, kept
/// until a capture commits), and the capture whose commit is not yet known.
export class Tracker {
  last: Image | undefined;
  readonly dirty = new Set<number>();
  private staged: { job: CaptureJob; image: Image } | undefined;
  /// The rollback base of in-place observations at this boundary (spec
  /// 16): reused by every observation until the Block runs again (any
  /// call into it: a turn, a capture's `written_pages`).
  base: RollbackBase | undefined;
  /// The pages in-place observations have rolled back, in all.
  rolledBack = 0;

  /// Drop the rollback base: the Block ran, so it no longer describes it.
  dropBase(): void {
    const base = this.base;
    this.base = undefined;
    base?.drop();
  }

  /// The capture staged and not yet known to have committed (a base takes
  /// it aside, and puts it back: it commits nothing).
  takeStaged(): { job: CaptureJob; image: Image } | undefined {
    const staged = this.staged;
    this.staged = undefined;
    return staged;
  }

  putStaged(staged: { job: CaptureJob; image: Image } | undefined): void {
    this.staged = staged;
  }

  /// A restored Block's: the checkpoint's image is the last capture, and
  /// nothing has changed since.
  static restored(size: number, pages: Map<number, string>): Tracker {
    const tracker = new Tracker();
    tracker.last = { size, pages: new Map(pages) };
    return tracker;
  }

  /// What `written_pages` reported was lost: the next capture hashes
  /// every page.
  forget(): void {
    this.last = undefined;
    this.staged = undefined;
  }

  /// Settle the previous capture: committed, its image is the last and its
  /// dirty pages are clean; failed, they stay dirty.
  settle(): void {
    const staged = this.staged;
    this.staged = undefined;
    if (staged !== undefined && staged.job.committed === true) {
      this.last = staged.image;
      this.dirty.clear();
    }
  }

  stage(job: CaptureJob, image: Image): void {
    this.staged = { job, image };
  }
}

/// How a capture of one memory went: pages hashed, and pages new to the
/// store.
export interface PageCounts {
  hashed: number;
  stored: number;
}

/// How many pages a capture hashes at once.
const HASH_BATCH = 64;

/// Capture `data` as pages (spec 16, *Incremental capture and the trusted
/// hint*). `hint` is what `written_pages` reported now (`undefined`
/// without the export), `hostWritten` the pages replies were written into
/// since the last capture. Answers `memory`'s value.
export async function capturePages(
  data: Uint8Array,
  tracker: Tracker,
  hint: Set<number> | undefined,
  hostWritten: Set<number>,
  job: CaptureJob,
): Promise<{ value: Record<string, unknown>; counts: PageCounts }> {
  tracker.settle();
  const size = Math.floor(data.length / PAGE_SIZE);
  const hinted = hint !== undefined;
  // Lost bits are kept: everything reported since the last commit.
  for (const page of hint ?? []) tracker.dirty.add(page);
  for (const page of hostWritten) tracker.dirty.add(page);
  const last = tracker.last;
  const verify = job.archive.verify;
  const hashedAll = last === undefined || !hinted || verify;
  const hashes = (page: number): boolean =>
    hashedAll || tracker.dirty.has(page) || page >= (last as Image).size;
  const changed = (page: number): boolean =>
    last === undefined || !(hinted && !tracker.dirty.has(page) && page < last.size);
  const counts: PageCounts = { hashed: 0, stored: 0 };
  const pages = new Map<number, string>();
  // A page's stored bytes are always the very bytes its name was hashed
  // from, so a capture never relies on the memory holding still. A page
  // that may be new to the store (no earlier image names a stored page
  // for it) is copied first and hashed from its copy, which is what is
  // stored; any other is hashed in place (a digest takes its input's bytes
  // as it is called), and copied only if it turns out new — then hashed
  // again from that copy, which must give the same name. Copying every
  // page hashed and holding the copies to the end cost a whole memory per
  // capture: a second checkpoint of an unchanged 688 MiB Block peaked
  // 700 MiB higher to store nothing. Hashes are taken in batches.
  const view = (page: number): Uint8Array => data.subarray(page * PAGE_SIZE, (page + 1) * PAGE_SIZE);
  // A digest refuses a shared memory's view: a shared memory's page is
  // always hashed from a copy.
  const shared = typeof SharedArrayBuffer !== "undefined" && data.buffer instanceof SharedArrayBuffer;
  const likelyNew = (page: number): boolean => {
    const previous = last?.pages.get(page);
    return previous === undefined || !job.archive.has("pages", previous);
  };
  const copies = new Map<number, Uint8Array>();
  const hashedNames = new Map<number, string | undefined>();
  const wanted: number[] = [];
  for (let page = 0; page < size; page += 1) if (hashes(page)) wanted.push(page);
  for (let at = 0; at < wanted.length; at += HASH_BATCH) {
    await Promise.all(
      wanted.slice(at, at + HASH_BATCH).map(async (page) => {
        if (isZero(view(page))) {
          hashedNames.set(page, undefined);
          return;
        }
        if (shared || likelyNew(page)) {
          const copy = view(page).slice();
          const name = await nameOf(copy);
          // Kept only while the store lacks it: it is what gets stored.
          if (!job.archive.has("pages", name)) copies.set(page, copy);
          hashedNames.set(page, name);
          return;
        }
        hashedNames.set(page, await nameOf(view(page)));
      }),
    );
  }
  /// The bytes to store page `page` as `name`: the copy it was hashed
  /// from, or a copy taken now whose hash must be `name`.
  const stored = async (page: number, name: string): Promise<Uint8Array> => {
    const kept = copies.get(page);
    if (kept !== undefined) return kept;
    const copy = view(page).slice();
    if ((await nameOf(copy)) !== name) {
      throw new StoreError(status.CONFLICT, `page ${page} changed while it was captured`, { kind: "conflict" });
    }
    return copy;
  };
  for (let page = 0; page < size; page += 1) {
    const previous = last?.pages.get(page);
    let name: string | undefined;
    if (hashes(page)) {
      counts.hashed += 1;
      name = hashedNames.get(page);
      // Verification: a page the hint said was unchanged must be.
      if (!changed(page) && name !== previous) {
        throw new StoreError(status.CONFLICT, `written_pages under-reported page ${page}`, { kind: "conflict" });
      }
    } else {
      name = previous;
    }
    if (name === undefined) continue;
    const reused = !hashes(page) && job.archive.select("pages", name, job.guard);
    if (!reused) {
      // New, or a reused page someone deleted since: hashed and stored
      // again, under the name its bytes have now.
      if (!hashes(page)) {
        counts.hashed += 1;
        const copy = view(page).slice();
        if (isZero(copy)) continue;
        name = await nameOf(copy);
        copies.set(page, copy);
      }
      // Copied only when the store does not hold its bytes already.
      const content = job.archive.has("pages", name) ? view(page) : await stored(page, name);
      if (job.archive.insert("pages", name, content, job.guard)) counts.stored += 1;
    }
    copies.delete(page);
    pages.set(page, name);
  }
  const value = {
    page_size: PAGE_SIZE,
    size,
    pages: Object.fromEntries([...pages].map(([page, name]) => [String(page), itemLink("pages", name)])),
  };
  tracker.stage(job, { size, pages });
  return { value, counts };
}

// === In-place observation (spec 16, *Inspecting a held instance in place*) ===

/// Whether two pages hold the same bytes: eight at a time where both are
/// aligned.
function samePage(a: Uint8Array, b: Uint8Array): boolean {
  if (a.length !== b.length) return false;
  if (a.byteOffset % 8 === 0 && b.byteOffset % 8 === 0 && a.length % 8 === 0) {
    const x = new BigUint64Array(a.buffer, a.byteOffset, a.length / 8);
    const y = new BigUint64Array(b.buffer, b.byteOffset, b.length / 8);
    for (let i = 0; i < x.length; i += 1) if (x[i] !== y[i]) return false;
    return true;
  }
  for (let i = 0; i < a.length; i += 1) if (a[i] !== b[i]) return false;
  return true;
}

/// The image an in-place observation rolls back to: an incremental capture
/// at the boundary, internal and unminted — the last committed capture's
/// image plus every page of the dirty union, written to the page store
/// with provisional references, held until the Block runs again. A Block
/// never captured gets a full capture; a fork's first is its checkpoint's
/// image plus what changed since. Dropped, it goes with the pages it put
/// in the store that nothing else names.
export class RollbackBase {
  private readonly job: CaptureJob;
  private readonly image: Image;

  private constructor(job: CaptureJob, image: Image) {
    this.job = job;
    this.image = image;
  }

  /// Take the base of `data` (`hint`: what `written_pages` reported now;
  /// `host`: the pages replies were written into since the last capture).
  /// The dirty union is kept, and a capture staged and not yet known to
  /// have committed stays staged: the base commits nothing.
  static async take(
    data: Uint8Array,
    tracker: Tracker,
    hint: Set<number> | undefined,
    host: Set<number>,
    archive: Archive,
  ): Promise<RollbackBase> {
    const job = new CaptureJob(archive, true);
    const staged = tracker.takeStaged();
    try {
      await capturePages(data, tracker, hint, host, job);
      const image = tracker.takeStaged()?.image ?? { size: 0, pages: new Map() };
      return new RollbackBase(job, image);
    } catch (error) {
      job.fail();
      throw error;
    } finally {
      tracker.putStaged(staged);
    }
  }

  /// Page `page`'s bytes in the base; `undefined` for a zero page.
  private page(page: number): Uint8Array | undefined {
    const name = this.image.pages.get(page);
    if (name === undefined) return undefined;
    const bytes = this.job.archive.get("pages", name);
    if (bytes === undefined) {
      throw new StoreError(status.CONFLICT, `the rollback base lost page ${page} (${name})`, { kind: "conflict" });
    }
    return bytes;
  }

  /// Whether `data`'s page `page` differs from the base.
  private differs(data: Uint8Array, page: number): boolean {
    const now = data.subarray(page * PAGE_SIZE, (page + 1) * PAGE_SIZE);
    const then = this.page(page);
    if (then === undefined) return !isZero(now);
    return !samePage(now, then);
  }

  /// Every page of `data` that differs from the base (O(memory)).
  differing(data: Uint8Array): Set<number> {
    const pages = new Set<number>();
    const size = Math.floor(data.length / PAGE_SIZE);
    for (let page = 0; page < size; page += 1) {
      if (page >= this.image.size || this.differs(data, page)) pages.add(page);
    }
    return pages;
  }

  /// Whether every byte of page `page` that differs from the base lies in
  /// one of `wrote` (the host's own writes, which no hint reports).
  onlyHostWrote(data: Uint8Array, page: number, wrote: readonly [number, number][]): boolean {
    const at = page * PAGE_SIZE;
    const then = this.page(page);
    for (let offset = 0; offset < PAGE_SIZE; offset += 1) {
      const byte = at + offset;
      if (data[byte] !== (then?.[offset] ?? 0) && !wrote.some(([start, end]) => byte >= start && byte < end)) {
        return false;
      }
    }
    return true;
  }

  /// Put `pages` of `data` back as the base holds them.
  restore(data: Uint8Array, pages: Iterable<number>): void {
    for (const page of pages) {
      if (page >= this.image.size || (page + 1) * PAGE_SIZE > data.length) continue;
      const then = this.page(page);
      if (then === undefined) data.fill(0, page * PAGE_SIZE, (page + 1) * PAGE_SIZE);
      else data.set(then, page * PAGE_SIZE);
    }
  }

  /// The base goes: its provisional references are released, and every
  /// page it put in the page store that nothing else names now (no
  /// checkpoint, no capture or import in progress) is deleted, so a
  /// debugger's loop of steps and observations never fills the store.
  drop(): void {
    this.job.fail();
    for (const name of this.image.pages.values()) this.job.archive.releaseBaseOwned("pages", name);
  }
}

// === Globals ===

const bits = new DataView(new ArrayBuffer(8));

/// A global's value, type-tagged so it is exact (`f32`/`f64` as IEEE bits).
/// A v128 global cannot be read from JavaScript, and a reference cannot be
/// captured at all: either refuses the capture. So does a float global that
/// reads NaN: JavaScript reads every NaN as the canonical one, so its
/// payload would be captured wrong.
function globalValue(name: string, type: ExportedGlobal["type"], value: unknown): Record<string, unknown> {
  if ((type === "f32" || type === "f64") && Number.isNaN(value)) {
    throw new StoreError(
      status.CONFLICT,
      `cannot checkpoint: the mutable global '${name}' is a NaN, whose payload this host cannot read`,
      { kind: "conflict" },
    );
  }
  switch (type) {
    case "i32":
      return { i32: Number(value) | 0 };
    case "i64": {
      const n = BigInt.asIntN(64, value as bigint);
      return { i64: n >= BigInt(Number.MIN_SAFE_INTEGER) && n <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(n) : new RawJson(n.toString()) };
    }
    case "f32":
      bits.setFloat32(0, value as number);
      return { f32: bits.getUint32(0) };
    case "f64": {
      bits.setFloat64(0, value as number);
      const n = bits.getBigUint64(0);
      return { f64: n <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(n) : new RawJson(n.toString()) };
    }
    case "v128":
      throw new StoreError(
        status.CONFLICT,
        `cannot checkpoint: the mutable global '${name}' is a v128, which this host cannot read`,
      );
    case "ref":
      throw new StoreError(status.CONFLICT, `cannot checkpoint: the mutable global '${name}' holds a reference`);
  }
}

/// Every mutable global the module exports, by name, type-tagged.
export function captureGlobals(
  declared: readonly ExportedGlobal[],
  exported: Map<string, WebAssembly.Global>,
): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const { name, type } of declared) {
    const global = exported.get(name);
    if (global === undefined) continue;
    out[name] = globalValue(name, type, global.value);
  }
  return out;
}

/// Set a restored global from its tagged value.
function setGlobal(name: string, global: WebAssembly.Global, tagged: unknown): void {
  const malformed = (): StoreError =>
    new StoreError(status.INVALID_ARGUMENT, `the checkpoint's global '${name}' is malformed`);
  if (tagged === null || typeof tagged !== "object") throw malformed();
  const [tag, inner] = Object.entries(tagged as Record<string, unknown>)[0] ?? [];
  const n = integerOf(inner);
  switch (tag) {
    case "i32":
      if (n === undefined) throw malformed();
      global.value = Number(BigInt.asIntN(32, n));
      return;
    case "i64":
      if (n === undefined) throw malformed();
      global.value = BigInt.asIntN(64, n);
      return;
    case "f32":
      if (n === undefined) throw malformed();
      bits.setUint32(0, Number(BigInt.asUintN(32, n)));
      global.value = bits.getFloat32(0);
      return;
    case "f64":
      if (n === undefined) throw malformed();
      bits.setBigUint64(0, BigInt.asUintN(64, n));
      global.value = bits.getFloat64(0);
      return;
    default:
      throw new StoreError(status.CONFLICT, `cannot restore the global '${name}': this host cannot set ${String(tag)}`);
  }
}

// === Restoring ===

/// One Block's state in a checkpoint, as a restore takes it.
export interface BlockPlan {
  /// `running`, `idle` or `stopped`.
  status: string;
  size: number;
  pages: Map<number, string>;
  globals: Record<string, unknown>;
  iso: Record<string, unknown>;
  wake?: StoreValue;
  /// The fixed instants of the wake set's time wakes.
  wakeAfter?: (bigint | undefined)[];
  /// The rest of a split turn (or of one a breakpoint trimmed): its budget
  /// and limits.
  remainder?: TurnBudget;
  /// An integer (one unit), or a map of every declared unit's counter.
  stamp?: Stamp;
  /// The unit names in index order, for a Block that declares several.
  units?: string[];
  /// Its breakpoints as captured (`{set, next, hit?}`), when it has any.
  breakpoints?: unknown;
  turns: number;
  cursor?: number;
  effects: string[];
  providers: Record<string, unknown>;
}

/// A transcript key without its `#n` instance count.
export function baseKey(key: string): string {
  const hash = key.lastIndexOf("#");
  if (hash < 0) return key;
  const n = key.slice(hash + 1);
  return n !== "" && /^\d+$/.test(n) ? key.slice(0, hash) : key;
}

const isMap = (value: unknown): value is Record<string, unknown> =>
  value !== null && typeof value === "object" && !Array.isArray(value) && !(value instanceof Uint8Array);

/// The state a checkpoint's block entry holds; `undefined` for one
/// captured `created` (it starts fresh).
export function blockPlan(key: string, entry: unknown): BlockPlan | undefined {
  const bad = (what: string): StoreError =>
    new StoreError(status.INVALID_ARGUMENT, `the checkpoint's block '${key}': ${what}`);
  if (!isMap(entry)) throw bad("not a map");
  const state = entry["status"];
  if (typeof state !== "string") throw bad("no status");
  if (state === "created") return undefined;
  if (!["running", "idle", "stopped"].includes(state)) throw bad(`the status '${state}'`);
  const memory = entry["memory"];
  if (!isMap(memory)) throw bad("no memory");
  if (unsignedOf(memory["page_size"]) !== BigInt(PAGE_SIZE)) throw bad("memory.page_size is not 65536");
  const size = unsignedOf(memory["size"]);
  if (size === undefined || size > 65536n) throw bad("memory.size is not a page count");
  const pages = new Map<number, string>();
  const map = memory["pages"];
  if (isMap(map)) {
    for (const [page, link] of Object.entries(map)) {
      const index = idOf(page);
      if (index === undefined || BigInt(index) >= size) throw bad("a memory page index is out of range");
      const item = (() => {
        const reference = referenceOf(link);
        return reference === undefined ? undefined : itemOf(reference.path);
      })();
      if (item === undefined || item.kind !== "pages") throw bad("a memory page is not a page Reference");
      pages.set(index, item.name);
    }
  }
  const globals = entry["globals"];
  if (globals !== undefined && !isMap(globals)) throw bad("globals is not a map");
  const iso = isMap(entry["iso"]) ? { ...entry["iso"] } : {};
  for (const field of GUEST_ISO_FIELDS) if (Object.hasOwn(iso, field)) iso[field] = guestIn(iso[field]);
  const plan: BlockPlan = {
    status: state,
    size: Number(size),
    pages,
    globals: globals ?? {},
    iso,
    turns: Number(unsignedOf(entry["turns"]) ?? 0n),
    effects: Array.isArray(entry["effects"]) ? entry["effects"].filter((e): e is string => typeof e === "string") : [],
    providers: isMap(entry["providers"]) ? entry["providers"] : {},
  };
  const wake = entry["wake"];
  if (wake !== undefined && wake !== null) plan.wake = guestIn(wake);
  const after = entry["wake_after"];
  if (Array.isArray(after)) plan.wakeAfter = after.map((at) => integerOf(at));
  const remainder = entry["remainder"] === undefined ? undefined : budgetFrom(entry["remainder"]);
  if (remainder !== undefined) plan.remainder = remainder;
  const stamp = entry["stamp"] === undefined ? undefined : stampFrom(entry["stamp"]);
  if (stamp !== undefined) plan.stamp = stamp;
  const units = entry["units"];
  if (Array.isArray(units) && units.every((unit) => typeof unit === "string")) plan.units = units as string[];
  if (entry["breakpoints"] !== undefined) plan.breakpoints = entry["breakpoints"];
  const cursor = entry["cursor"];
  if (isMap(cursor)) {
    const operations = unsignedOf(cursor["operations"]);
    if (operations !== undefined) plan.cursor = Number(operations);
  }
  return plan;
}

/// A restored Block's memory and globals (spec 16, *Restoring*, 2): grow
/// to the captured size, zero every page not in the map — data-segment
/// pages included — copy each page in, and set every mutable global.
export function restoreInto(
  memory: WebAssembly.Memory,
  globals: Map<string, WebAssembly.Global>,
  plan: BlockPlan,
  archive: Archive,
): void {
  const have = memory.buffer.byteLength / PAGE_SIZE;
  if (plan.size < have) {
    throw new StoreError(
      status.CONFLICT,
      `the checkpoint's memory (${plan.size} pages) is smaller than the module's initial memory (${have} pages)`,
    );
  }
  if (plan.size > have) {
    try {
      memory.grow(plan.size - have);
    } catch (error) {
      throw new StoreError(
        status.RESOURCE_LIMIT,
        `cannot grow the restored memory to ${plan.size} pages: ${error instanceof Error ? error.message : String(error)}`,
      );
    }
  }
  const data = new Uint8Array(memory.buffer);
  // Only what is not zero already is zeroed (a data segment's pages, what
  // the start function or the manifest call wrote), and only below the
  // memory as instantiated (`have`: its initial pages plus whatever the
  // start function or `manifest` grew): the pages grown just above are
  // zero. Filling the whole memory committed
  // every page of it, the zero pages a sparse image never touches
  // included (and reading a page commits it on some hosts, macOS among
  // them, so the grown pages are not even read).
  for (let page = 0; page < Math.min(have, plan.size); page += 1) {
    if (plan.pages.has(page)) continue;
    const bytes = data.subarray(page * PAGE_SIZE, (page + 1) * PAGE_SIZE);
    if (!isZero(bytes)) bytes.fill(0);
  }
  for (const [page, name] of plan.pages) {
    const bytes = archive.get("pages", name);
    if (bytes === undefined) throw notFound(`pages/${name}`);
    data.set(bytes, page * PAGE_SIZE);
  }
  for (const [name, tagged] of Object.entries(plan.globals)) {
    const global = globals.get(name);
    if (global === undefined) {
      throw new StoreError(status.CONFLICT, `the restored module exports no global '${name}'`);
    }
    try {
      setGlobal(name, global, tagged);
    } catch (error) {
      if (error instanceof StoreError) throw error;
      throw new StoreError(status.CONFLICT, `cannot set the global '${name}': ${String(error)}`);
    }
  }
}
