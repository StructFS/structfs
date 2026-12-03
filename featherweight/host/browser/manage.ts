// The management store (isotope/spec/16-turns-and-checkpoints.md, *The
// Management Store*; spec 08: the management API is StructFS paths), a
// port of featherweight-runtime's `manage.rs` over this host's instances
// (instance.ts) and archive (archive.ts):
//
//   <management store>/
//   ├── instances/                   spawn and restore; {"items": [Reference, …]}
//   │   ├── self/…                   a Block's own instance (its guest view only)
//   │   └── outstanding/<i>/         one instance
//   │       ├── store/…              the public Block's store (not listed)
//   │       ├── wait                 park until terminal (not listed)
//   │       ├── paused               bool, or "pending": the management hold
//   │       ├── accept               mounts whose effects a fork accepts
//   │       ├── inert                mounts holding a fork for good: [] (no inspecting mount here)
//   │       ├── checkpoints          write {} → take one; read: id → Reference
//   │       ├── endpoints            {store: <path>}: unlisted paths, as strings
//   │       └── blocks/<b>/
//   │           ├── turn             {status, held, unit, stamp?, turns, wake?,
//   │           │                     checkpointable, reason?, step?}
//   │           ├── step             write {"budget": n}: one turn
//   │           ├── endpoints        {observe: <path>}: unlisted paths, as strings
//   │           └── observe/…        observation Requests (not listed)
//   ├── checkpoints/<c>              checkpoint values
//   ├── pages/sha256_<hex>           memory pages
//   ├── blobs/sha256_<hex>           definitions and artifacts
//   └── meta                         path descriptors
//
// Every operation is asynchronous (hashing is SubtleCrypto's; a spawn
// instantiates a module; a capture and a step wait for their turn at the
// instance's boundary). References are relative to the store's root.
//
// This host's instances hold one turn-driven Block each (instance.ts):
// a definition names exactly one Block, its artifact a blob already in
// `blobs` (a page has no files), its imports the store's (`imports`, the
// network, `manageImport`).

import {
  Archive,
  checkpointItems,
  idOf,
  unsignedOf,
  itemLink,
  itemOf,
  navigate,
  notFound,
  Provisional,
  referenceOf,
  type Kind,
} from "./archive.ts";
import { baseKey, blockPlan, type CaptureJob } from "./checkpoint.ts";
import { breakpointValue } from "./breakpoint.ts";
import { counterOf } from "./stamp.ts";
import { checkReachable, fromJsonl, operationCount, turnAround, type UnitPoint } from "./transcript.ts";
import { TIME_UNIT } from "./turns.ts";
import { NullConsole, type ConsoleSide } from "./console.ts";
import {
  Instance,
  type CaptureRequest,
  type Determinism,
  type InstanceNetwork,
  type InstanceOptions,
} from "./instance.ts";
import type { Mount } from "./meta-lens.ts";
import { encodeComponent, keyOf } from "./namecode.ts";
import type { SessionEvent } from "./session.ts";
import { canonicalText, parsePath, status, StoreError, type HostStore, type StoreValue } from "./structfs-host.ts";
import { moduleShape, pinnable, type ModuleShape } from "./wasm-module.ts";

/// Where the spawn collection is mounted.
const utf8 = new TextEncoder();

const INSTANCES = "instances";
/// A Block's name for its own instance beneath `instances`.
const SELF = "self";
/// The archive's three collections.
const ARCHIVED = ["checkpoints", "pages", "blobs"];

/** How a `ManagementStore` runs its instances, and its bounds. */
export interface ManagementOptions {
  /**
   * The determinism every instance runs under (live by default): a
   * checkpoint restores only under its own.
   */
  determinism?: Determinism;
  /**
   * Host stores a definition's imports may name (`"imports": {name: …}`,
   * wired `"<block>:/<prefix> -> $<name>"`).
   */
  imports?: Record<string, HostStore>;
  /**
   * The network (spec 15), an instanced import (`network.import`, `net`
   * by default): each Block wired it gets a view of its own, resumable —
   * a checkpoint holds its handles (`providers`), and a restore
   * reconciles them when the fork goes live. `instanceNetwork` makes one
   * of the page's `BrowserNetwork`.
   */
  network?: InstanceNetwork;
  /**
   * Keep a transcript of every instance's Block: a checkpoint then holds
   * its `cursor` (`transcript` reads it).
   */
  record?: boolean;
  /**
   * Persist each recorded transcript outside memory (with `record`; the
   * native `fw --record DIR`): `transcriptSink(key)` is asked once per
   * instance, by its Block's transcript key, for a sink — or `undefined`
   * to keep that one in memory only. The sink receives each line once it
   * is final, in order, in `fw --record`'s own format (one tagged Value
   * JSON document; join them with `\n`, each line ending in one, for the
   * native file): every line as recorded, a repeat line still growing once
   * it ends or the run does (its finish, failure or release). The lines a
   * sink received are always the recording's prefix in whole lines;
   * `transcripts` reads them back, here or natively (`fw --replay`).
   * A sink that throws stops the recording, as spec 12 (*Recording*)
   * says of a failed append and as natively: the operation that needed
   * the line fails, and so does every later recorded one, with the sink's
   * error; the in-memory recording keeps only the lines the sink took;
   * and the instance fails at its next boundary with an error naming the
   * sink. A sink that throws on the lines given as the run ends fails a
   * run that would have finished, as natively a recording that cannot be
   * finished fails its run.
   */
  transcriptSink?: (key: string) => ((line: string) => void) | undefined;
  /**
   * The transcripts a restore's `replay` may name: name → JSONL (`fw
   * --record`'s tagged lines or spec 12 lines), or a promise of it, so a
   * transcript can be loaded from storage. Without it, a restore with
   * `replay` is refused (`permission_denied`).
   */
  transcripts?: (name: string) => string | undefined | Promise<string | undefined>;
  /**
   * The import name a definition wires to reach this store itself (its
   * guest view, `instances/self` its own instance).
   */
  manageImport?: string;
  /**
   * The console each instance's Block gets (by transcript key). `wake`
   * is how it wakes an idle instance waiting on it: hand it to the page's
   * console as its nudge (`new GuestConsole(browserConsole.attach(wake),
   * …)`). An idle instance is never polled, so a console that changes
   * without calling `wake` is seen only when something else wakes it.
   */
  console?: (key: string, wake: () => void) => ConsoleSide | undefined;
  /**
   * Verification mode (spec 16): every capture hashes every page and
   * checks the Block's `written_pages` hint, and so does every in-place
   * observation's rollback; a live view fails its Block when it wrote
   * outside its arena.
   */
  verify?: boolean;
  /**
   * The session log's witness (spec 12): every boundary operation and
   * turn line of every instance's Block (`SessionLog.witness`).
   */
  session?: (event: SessionEvent) => void;
  /**
   * The observation log's witness (spec 16, *A separate witness*): every
   * operation of every observation turn, apart from the session log.
   */
  observationLog?: (event: SessionEvent) => void;
  /** The archive's quota in bytes (`BROWSER_QUOTA`, 1 GiB, by default). */
  quota?: number;
  /**
   * Opt in to the quota growing with the memory instances declare: to 4 ×
   * the largest `memory.max` a spawned or restored instance's manifest
   * declares, never past `ceiling` bytes (the host's, say the page's heap
   * limit). Without it, a guest's manifest never changes the quota.
   */
  quotaFromMemory?: { ceiling: number };
  /** The most checkpoints the archive holds at once. */
  maxCheckpoints?: number;
  /**
   * Every instance's standard output and error, as the bytes its Block
   * writes (the native `RuntimeConfig::with_stdio_provider`): its
   * `iso/stdio/stdout`/`stderr` writes (a write's text, no newline
   * added) and its `iso/console/tx`/`err` bytes, each write as it comes
   * (one may end inside a UTF-8 sequence). `block` is the Block's
   * transcript key. A Block given a `console` writes both to that console
   * instead. Given, it receives the output whatever the definition's
   * `stdio` says; without it (and a console) the output is discarded.
   */
  output?: (block: string, stream: "stdout" | "stderr", bytes: Uint8Array) => void;
  /**
   * Every instance's log lines (`iso/log/{level}`, and the host's own
   * about the Block), as written (the native `with_log_sink`).
   */
  log?: (block: string, level: string, value: StoreValue) => void;
}

const invalid = (message: string): StoreError =>
  new StoreError(status.INVALID_ARGUMENT, message, { kind: "invalid_argument" });
const conflict = (message: string): StoreError => new StoreError(status.CONFLICT, message, { kind: "conflict" });
const denied = (message: string): StoreError =>
  new StoreError(status.PERMISSION_DENIED, message, { kind: "permission_denied" });

const isMap = (value: unknown): value is Record<string, unknown> =>
  value !== null && typeof value === "object" && !Array.isArray(value) && !(value instanceof Uint8Array);

/** A Block's name beneath `blocks`: its transcript key as one component. */
export const blockName = (key: string): string => encodeComponent(key);

/// What `step` reads as (a write-only path reads as its schema), and what
/// it takes.
const STEP_ACCEPTS =
  '{"budget": n, "unit"?: u}: one ordinary turn of n units (a positive integer) of the primary unit, or of the declared unit u';

/// One parsed definition: its one Block, its wiring, and the resolved form
/// a checkpoint holds.
interface Definition {
  assembly: string;
  block: string;
  artifact: string;
  args: string[];
  env: Record<string, string>;
  /// `[prefix, import]` for each wire.
  wires: [string, string][];
  resolved: Record<string, unknown>;
}

/// A string-to-string map field.
function strings(value: unknown, what: string): Record<string, string> {
  if (value === undefined) return {};
  if (!isMap(value) || Object.values(value).some((v) => typeof v !== "string")) {
    throw invalid(`${what} is a map of strings`);
  }
  return value as Record<string, string>;
}

/// Parse a definition as natively (spec 02), for this host's one-Block
/// instances: its Block's artifact must name a blob, and its wires reach
/// imports only.
function parseDefinition(value: unknown): Definition {
  if (!isMap(value)) throw invalid("a definition is a map");
  const assembly = value["assembly"];
  if (typeof assembly !== "string" || assembly === "") throw invalid("a definition names its assembly");
  const blocks = value["blocks"];
  if (!isMap(blocks)) throw invalid("a definition's blocks is a map");
  const names = Object.keys(blocks);
  if (names.length !== 1) {
    throw invalid(`this host's instances hold exactly one Block; the definition names ${names.length}`);
  }
  const block = names[0] as string;
  const publicBlock = value["public"];
  if (publicBlock !== block) throw invalid(`the public block '${String(publicBlock)}' is not one of the blocks`);
  const raw = blocks[block];
  const def: Record<string, unknown> = typeof raw === "string" ? { artifact: raw } : isMap(raw) ? raw : {};
  const artifact = def["artifact"];
  if (typeof artifact !== "string") throw invalid(`block '${block}' names no artifact`);
  const blob = itemOf(artifact);
  if (blob === undefined || blob.kind !== "blobs") {
    throw invalid(`block '${block}''s artifact '${artifact}' is not a blob (blobs/sha256_<hex>): this host reads no files`);
  }
  const args = def["args"] ?? [];
  if (!Array.isArray(args) || args.some((a) => typeof a !== "string")) throw invalid(`block '${block}' args is a list of strings`);
  const env = strings(def["env"], `block '${block}' env`);
  const serialization = def["serialization"] ?? "application/json";
  const stdio = def["stdio"] ?? "null";
  const spawn = def["spawn"] ?? false;
  if (typeof serialization !== "string") throw invalid(`block '${block}' serialization is a string`);
  if (stdio !== "null" && stdio !== "host") throw invalid(`block '${block}' stdio must be 'null' or 'host'`);
  if (spawn !== false) throw invalid(`block '${block}' asks for iso/proc, which this host never grants`);
  const imports = strings(value["imports"], "imports");
  const wiring = value["wiring"] ?? [];
  if (!Array.isArray(wiring)) throw invalid("wiring is a list");
  const wires: [string, string][] = [];
  for (const wire of wiring as unknown[]) {
    const match = typeof wire === "string" ? /^\s*([^:\s]+):\/(\S+)\s*->\s*\$(\S+)\s*$/.exec(wire) : null;
    if (match === null || match[1] !== block) {
      throw invalid(`a wire is '${block}:/<prefix> -> $<import>' here, not ${canonicalText(wire)}`);
    }
    const prefix = parsePath(match[2] ?? "");
    const name = match[3] ?? "";
    if (!Object.hasOwn(imports, name)) throw invalid(`the wire to $${name} names no declared import`);
    wires.push([prefix, name]);
  }
  // The resolved form a checkpoint holds: the native rendering
  // (`AssemblyDef::to_value_with`), so equal definitions share one blob.
  const resolvedBlock: Record<string, unknown> = { artifact, serialization, stdio, spawn: false };
  for (const key of ["hash", "network"]) if (def[key] !== undefined) resolvedBlock[key] = def[key];
  if (Object.keys(env).length > 0) resolvedBlock["env"] = env;
  if ((args as string[]).length > 0) resolvedBlock["args"] = args;
  const resolved: Record<string, unknown> = { assembly, public: block, blocks: { [block]: resolvedBlock } };
  if (typeof value["version"] === "string") resolved["version"] = value["version"];
  if (wires.length > 0) resolved["wiring"] = wires.map(([prefix, name]) => `${block}:/${prefix} -> $${name}`);
  if (Object.keys(imports).length > 0) resolved["imports"] = imports;
  for (const key of ["config", "failure"]) {
    if (isMap(value[key]) && Object.keys(value[key]).length > 0) resolved[key] = value[key];
  }
  return { assembly, block, artifact: blob.name, args: args as string[], env, wires, resolved };
}

const I64_MAX = 2n ** 63n - 1n;

/**
 * The archive's quota when the embedder sets none: the pages, blobs and
 * checkpoint values live in the page's heap, which a tab exhausts long
 * before the native 16 GiB. A guest's manifest never raises it: only an
 * embedder's `quotaFromMemory` lets declared memory raise it, and never
 * past the ceiling the embedder gives.
 */
export const BROWSER_QUOTA = 1024 * 1024 * 1024;

/// An artifact as it runs (`ManagementStore.compile`).
interface Compiled {
  module: WebAssembly.Module;
  shape: ModuleShape;
  /// Rewritten to pin its memory (wasm-module.ts `pinnable`).
  pinned: boolean;
}

/// What a restore adds to an instance's making.
interface Extra {
  restore?: InstanceOptions["restore"];
  replay?: string;
  until?: InstanceOptions["until"];
  /// The instance its checkpoint was taken from (`instance`): the
  /// recording instance whose own writes, by handle, a replayed prefix
  /// may hold as sinks (spec 16, *Sinks*).
  recordedInstance?: number;
  held?: boolean;
  unaccepted?: Set<string>;
  accepted?: Set<string>;
}

/// The checkpoint label a request carries: `{}` or `{"label": <string>}`.
function checkpointLabel(value: StoreValue): string | undefined {
  if (!isMap(value)) throw invalid('a checkpoint is taken with a map: {} or {"label": …}');
  const other = Object.keys(value).find((key) => key !== "label");
  if (other !== undefined) throw invalid(`a checkpoint request takes only a label, not '${other}'`);
  const label = value["label"];
  if (label === undefined) return undefined;
  if (typeof label !== "string" || new TextEncoder().encode(label).length > 256) {
    throw invalid("a checkpoint's label is a string of at most 256 bytes");
  }
  return label;
}

/// A list of mounts (`accept`).
function mounts(value: StoreValue): string[] {
  if (!Array.isArray(value)) throw invalid("accept takes a list of mounts");
  return value.map((item) => {
    if (typeof item !== "string") throw invalid("accept takes a list of mount paths");
    try {
      parsePath(item);
    } catch {
      throw invalid("accept takes a list of mount paths");
    }
    return item;
  });
}

/// `{"budget": n}`, n a positive integer.
function stepBudget(value: StoreValue): { budget: bigint; unit?: string } {
  const malformed = (): StoreError => invalid(`step takes ${STEP_ACCEPTS}; got ${canonicalText(value)}`);
  if (!isMap(value) || Object.keys(value).some((key) => key !== "budget" && key !== "unit")) throw malformed();
  const n = unsignedOf(value["budget"]);
  // Up to i64::MAX, as natively: a turn's budget is an i64.
  if (n === undefined || n <= 0n || n > I64_MAX) throw malformed();
  const unit = value["unit"];
  if (unit === undefined) return { budget: n };
  if (typeof unit !== "string") throw malformed();
  return { budget: n, unit };
}

/// A restore's `replay` entry (spec 16, *Restoring*): a transcript's name,
/// or `{"transcript": name, "until"?: …}`, `until` `{"operations": n}`,
/// `{"stamp": n}` or `{"unit": u, "at": n}`. Any other shape is
/// `invalid_argument`.
function replayEntry(key: string, value: StoreValue): { name: string; until?: { operations: number } | UnitPoint } {
  const malformed = (): StoreError =>
    invalid(`replay.${key} names a transcript by a string, or is {"transcript": name, "until": …}`);
  if (typeof value === "string") return { name: value };
  if (!isMap(value) || Object.keys(value).some((k) => k !== "transcript" && k !== "until")) throw malformed();
  const name = value["transcript"];
  if (typeof name !== "string") throw malformed();
  const until = value["until"];
  if (until === undefined) return { name };
  const shape = (): StoreError =>
    invalid(`replay.${key}.until is {"operations": n}, {"stamp": n} or {"unit": u, "at": n}, n a non-negative integer`);
  if (!isMap(until)) throw shape();
  const keys = Object.keys(until);
  if (keys.length === 2) {
    const unit = until["unit"];
    const at = unsignedOf(until["at"]);
    if (typeof unit !== "string" || at === undefined) throw shape();
    return { name, until: { unit, at } };
  }
  const n = keys.length === 1 ? unsignedOf(until[keys[0] as string]) : undefined;
  if (n === undefined) throw shape();
  if (keys[0] === "operations") {
    // Past any transcript this host holds: `conflict` (past its end) at the
    // check, as natively.
    return { name, until: { operations: n > BigInt(Number.MAX_SAFE_INTEGER) ? Number.MAX_SAFE_INTEGER + 1 : Number(n) } };
  }
  if (keys[0] === "stamp") return { name, until: { at: n } };
  throw shape();
}

/// Check a restore's replay of `key` against its checkpoint state and the
/// transcript, before anything runs (the native `Replay::check`): a Block
/// whose checkpoint holds no cursor cannot continue in replay; an `until`
/// before the checkpoint's cursor or stamp, past the transcript's end, in
/// `time` under live time, for a Block holding no stamp or no state, or
/// an operation horizon inside a recorded turn, is `conflict`; a unit the
/// Block does not declare is `invalid_argument`. A primary unit named is
/// the stamp (`until` is normalized in place).
function checkUntil(
  key: string,
  plan: ReturnType<typeof blockPlan>,
  entry: Record<string, unknown>,
  text: string,
  until: { operations: number } | UnitPoint | undefined,
  live: boolean,
): void {
  if (plan !== undefined && plan.cursor === undefined) {
    throw conflict(
      `replay.${key}: the checkpoint holds no transcript cursor for that block (its state is not a point of any transcript), so it cannot continue in replay`,
    );
  }
  if (until === undefined) return;
  const refused = (why: string): StoreError => conflict(`replay.${key}.until: ${why}`);
  if (plan === undefined) {
    throw refused("the checkpoint holds no state of that block, so it starts fresh and replays nothing");
  }
  const lines = fromJsonl(text);
  if ("operations" in until) {
    const n = until.operations;
    const cursor = plan.cursor ?? 0;
    if (n < cursor) throw refused(`operation ${n} is before the checkpoint's cursor, operation ${cursor}`);
    const total = operationCount(lines);
    if (n > total) throw refused(`operation ${n} is past the transcript's end: it holds only ${total} operations`);
    // An operation horizon is a boundary: inside a recorded turn, the rest
    // of the turn would run live, held or not.
    const around = turnAround(lines, n);
    if (around !== undefined) {
      const after = around.after === undefined ? "none (the transcript ends inside the turn)" : `operation ${around.after}`;
      throw refused(
        `operation ${n} falls inside a recorded turn: the nearest turn boundaries are operation ${around.before} before it and ${after} after it (an \`until\` stamp lands inside a turn)`,
      );
    }
    return;
  }
  const units = plan.units ?? (typeof entry["unit"] === "string" ? [entry["unit"]] : []);
  let unit = until.unit;
  if (unit === TIME_UNIT && live) throw refused("the time unit needs a virtual clock, and the checkpoint is live");
  if (unit !== undefined && unit !== TIME_UNIT) {
    if (unit === units[0]) unit = undefined;
    else if (!units.includes(unit)) {
      throw invalid(`replay.${key}.until: the block declares no unit '${unit}' (it declares ${units.join(", ")})`);
    }
  }
  if (unit === undefined) delete until.unit;
  else until.unit = unit;
  const n = until.at;
  const named = unit === undefined ? `stamp ${n}` : `${unit} ${n}`;
  const clock = plan.iso["clock"];
  const counter =
    unit === TIME_UNIT
      ? unsignedOf(isMap(clock) ? clock["monotonic_ns"] : undefined)
      : plan.stamp === undefined
        ? undefined
        : counterOf(plan.stamp, unit, units[0]);
  if (counter === undefined) throw refused("the checkpoint holds no stamp of that block (it exports no turn_stamp)");
  if (n < counter) throw refused(`${named} is before the checkpoint's stamp, ${counter}`);
  try {
    checkReachable(lines, unit, n);
  } catch (error) {
    if (error instanceof StoreError && error.code === status.CONFLICT) throw refused(error.message);
    throw error;
  }
}

/// `{"resume": true}` (or Null: deleting the stop hold).
function resumeRequest(value: StoreValue): void {
  if (value === null) return;
  if (isMap(value) && Object.keys(value).length === 1 && value["resume"] === true) return;
  throw invalid(`turn takes {"resume": true}, not ${canonicalText(value)}`);
}

const determinismValue = (mode: Determinism): Record<string, unknown> =>
  mode.mode === "live" ? { mode: "live" } : { mode: "seeded", seed: mode.seed };

/**
 * The management store (spec 16): instances, their checkpoints, the pages
 * and blobs those name, and `meta`, all as paths. Spawn and restore by
 * writing `instances`; hold, step, set breakpoints, capture and observe
 * beneath the handle a spawn answers (`instances/outstanding/<i>`).
 */
export class ManagementStore {
  /** @internal The archive behind `checkpoints`, `pages` and `blobs` (tests). */
  readonly archive = new Archive();
  private readonly options: ManagementOptions;
  private readonly determinism: Determinism;
  private readonly handles = new Map<number, Instance>();
  private nextHandle = 0;
  /// Transcript keys claimed: the nth instance of a key is `key#n`.
  private readonly claims = new Map<string, number>();

  constructor(options: ManagementOptions = {}) {
    this.options = options;
    this.determinism = options.determinism ?? { mode: "live" };
    if (options.verify === true) this.archive.verify = true;
    this.archive.limits.quota = options.quota ?? BROWSER_QUOTA;
    if (options.maxCheckpoints !== undefined) this.archive.limits.maxCheckpoints = options.maxCheckpoints;
  }

  /** @internal The instance a handle id names, while its handle is held (tests). */
  instance(id: number): Instance | undefined {
    return this.handles.get(id);
  }

  /**
   * The recorded transcript (JSONL) of the instance whose Block is `key`,
   * with `record`.
   */
  transcript(key: string): string | undefined {
    for (const instance of this.handles.values()) {
      if (instance.key === key) return instance.built.recording?.jsonl();
    }
    return this.retired.get(key);
  }

  /// Transcripts of released instances, by key.
  private readonly retired = new Map<string, string>();

  private claim(key: string): string {
    const n = (this.claims.get(key) ?? 0) + 1;
    this.claims.set(key, n);
    return n === 1 ? key : `${key}#${n}`;
  }

  // === Reads ===

  /**
   * Read `path` (`undefined`: absent). Everything answers at once but
   * `wait` (parks until the instance is terminal), `store/…` (a Request
   * to its Block) and `blocks/<b>/observe/…` (an observation turn).
   */
  async read(path: string): Promise<StoreValue | undefined> {
    const parts = path === "" ? [] : parsePath(path).split("/").filter((p) => p !== "");
    if (parts[0] === INSTANCES && parts[1] === "outstanding" && parts.length >= 4) {
      const instance = this.handleOf(parts[2] ?? "");
      if (instance !== undefined && parts[3] === "wait" && parts.length === 4) {
        await instance.wait();
        return instance.statusValue();
      }
      if (instance !== undefined && parts[3] === "store") {
        return instance.request("read", parts.slice(4).join("/"));
      }
      // `blocks/<b>/observe/<path>`: an observation Request (spec 16).
      if (instance !== undefined && parts[3] === "blocks" && parts[5] === "observe") {
        if (keyOf(parts[4] ?? "") !== instance.key) return undefined;
        return instance.observe(parts.slice(6).join("/"));
      }
    }
    return this.peek(parts, undefined);
  }

  /// A read that answers at once (`self`: the caller's own instance).
  private peek(parts: readonly string[], self: Instance | undefined): StoreValue | undefined {
    const [first, ...rest] = parts;
    if (first === undefined) {
      return Object.fromEntries([INSTANCES, "meta", ...ARCHIVED].map((child) => [child, { path: child }]));
    }
    if (ARCHIVED.includes(first)) return this.archive.read(first, rest);
    if (first === "meta") return readMeta(rest);
    if (first !== INSTANCES) return undefined;
    if (rest.length === 0 || (rest.length === 1 && rest[0] === "outstanding")) {
      return { items: [...this.handles.keys()].sort((a, b) => a - b).map((id) => ({ path: `${INSTANCES}/outstanding/${id}` })) };
    }
    let id: number | undefined;
    let sub: string[];
    if (rest[0] === SELF) {
      if (self === undefined) return undefined;
      id = self.id;
      sub = rest.slice(1);
    } else if (rest[0] === "outstanding") {
      id = idOf(rest[1] ?? "");
      sub = rest.slice(2);
    } else {
      return undefined;
    }
    const instance = id === undefined ? undefined : this.handles.get(id);
    if (instance === undefined || id === undefined) return undefined;
    return this.readHandle(instance, id, sub);
  }

  private readHandle(instance: Instance, id: number, sub: readonly string[]): StoreValue | undefined {
    const at = `${INSTANCES}/outstanding/${id}`;
    const [leaf, ...rest] = sub;
    switch (leaf) {
      case undefined:
        return {
          ...instance.statusValue(),
          paused: instance.pausedValue(),
          accept: instance.acceptValue(),
          inert: [],
          blocks: { path: `${at}/blocks` },
          checkpoints: { path: `${at}/checkpoints` },
          // Reads with effects are never listed as References.
          endpoints: { store: `${at}/store` },
        };
      case "paused":
        return navigate(instance.pausedValue(), rest);
      case "accept":
        return navigate(instance.acceptValue(), rest);
      // Spec 16, *Restoring*: this host mounts nothing that cannot go
      // live, so no fork is held for good.
      case "inert":
        return navigate([], rest);
      case "endpoints":
        return navigate({ store: `${at}/store` }, rest);
      case "checkpoints":
        return navigate(
          Object.fromEntries(this.archive.takenFrom(id).map((c) => [String(c), { path: `checkpoints/${c}` }])),
          rest,
        );
      case "blocks": {
        const name = blockName(instance.key);
        if (rest.length === 0) return { [name]: { path: `${at}/blocks/${name}` } };
        if (keyOf(rest[0] ?? "") !== instance.key) return undefined;
        const [verb, ...beneath] = rest.slice(1);
        // `observe` reads run observation turns: named as a string, never
        // listed as a Reference (spec 16, *No side-effecting References*).
        const endpoints = { observe: `${at}/blocks/${name}/observe` };
        const breakpoints = `${at}/blocks/${name}/breakpoints`;
        if (verb === undefined) {
          return {
            turn: { path: `${at}/blocks/${name}/turn` },
            step: { path: `${at}/blocks/${name}/step` },
            breakpoints: { path: breakpoints },
            endpoints,
          };
        }
        if (verb === "turn") return navigate(instance.turnValue(), beneath);
        if (verb === "step") return navigate(stepSchema(), beneath);
        if (verb === "endpoints") return navigate(endpoints, beneath);
        // Breakpoints (spec 16, *Breakpoints*): id → Reference, each
        // `{unit, at}`; reading them has no effect.
        if (verb === "breakpoints") {
          const [bid, ...within] = beneath;
          if (bid === undefined) {
            return Object.fromEntries(
              instance.breakpointIds().map((id) => [id.toString(), { path: `${breakpoints}/${id}` }]),
            );
          }
          const id = idOf(bid);
          const breakpoint = id === undefined ? undefined : instance.breakpoint(BigInt(id));
          return breakpoint === undefined ? undefined : navigate(breakpointValue(breakpoint) as StoreValue, within);
        }
        return undefined;
      }
      default:
        // The handle's status, navigated.
        return navigate(instance.statusValue(), sub);
    }
  }

  private handleOf(text: string): Instance | undefined {
    const id = idOf(text);
    return id === undefined ? undefined : this.handles.get(id);
  }

  // === Writes ===

  /**
   * Write `value` to `path`: the path it answers (relative to the root),
   * such as the new instance's handle or checkpoint. A step and a capture
   * resolve once they ran at the instance's boundary.
   */
  async write(path: string, value: StoreValue): Promise<string> {
    const parts = path === "" ? [] : parsePath(path).split("/");
    const [first, ...rest] = parts;
    if (first === undefined) {
      throw denied("the management store's root is not writable; spawn through 'instances'");
    }
    if (ARCHIVED.includes(first)) return this.archive.write(first, rest, value);
    if (first === "meta") throw denied("meta is read-only");
    if (first !== INSTANCES) throw notFound(path);
    if (rest.length === 0) {
      if (isMap(value) && Object.hasOwn(value, "from")) return this.restore(value);
      return this.spawn(value);
    }
    if (rest[0] === SELF) throw notFound(path);
    if (rest[0] !== "outstanding" || rest.length < 2) throw notFound(path);
    const id = idOf(rest[1] ?? "");
    const instance = id === undefined ? undefined : this.handles.get(id);
    if (instance === undefined || id === undefined) throw notFound(path);
    const sub = rest.slice(2);
    if (sub.length === 0) {
      if (value !== null) throw invalid("a handle takes null: shut the instance down and release it");
      this.release(id, instance);
      return `${INSTANCES}/outstanding/${id}`;
    }
    if (sub[0] === "store") {
      const written = await instance.request("write", sub.slice(1).join("/"), value);
      return `${INSTANCES}/outstanding/${id}/store/${String(written)}`;
    }
    return this.writeHandle(instance, id, sub, value, false);
  }

  /// A write beneath a handle. `inside`: from the instance's own Block,
  /// mid-turn, through its guest view — then every write answers at once
  /// (a string), its action taken once the turn returns.
  private writeHandle(
    instance: Instance,
    id: number,
    sub: readonly string[],
    value: StoreValue,
    inside: boolean,
  ): string | Promise<string> {
    const at = `${INSTANCES}/outstanding/${id}`;
    const [leaf, ...rest] = sub;
    switch (leaf) {
      case "paused":
        if (rest.length > 0) break;
        if (value === null || typeof value === "boolean") {
          instance.setPaused(value === true);
          return `${at}/paused`;
        }
        throw invalid(`paused takes a boolean, not ${canonicalText(value)}`);
      case "accept":
        if (rest.length > 0) break;
        instance.accept(mounts(value));
        return `${at}/accept`;
      case "checkpoints": {
        if (rest.length > 0) throw conflict("a checkpoint value is immutable; release it at checkpoints/<c>");
        const label = checkpointLabel(value);
        instance.capturable();
        const request: CaptureRequest = { archive: this.archive };
        if (label !== undefined) request.label = label;
        if (inside) {
          // Answered at once with the pending entry; captured once the
          // caller's turn returns.
          const pending = this.archive.reserve(instance.id);
          request.id = pending;
          void instance.capture(request, (part, job) => this.assemble(instance, request, part, job));
          return `checkpoints/${pending}`;
        }
        return instance
          .capture(request, (part, job) => this.assemble(instance, request, part, job))
          .then((minted) => `checkpoints/${minted}`);
      }
      case "blocks": {
        const [name, verb] = rest;
        if (verb === "observe") {
          // Observation is read-only (spec 16): whatever a write did would
          // be rolled back on a held instance, and must change nothing on a
          // running one.
          if (keyOf(name ?? "") !== instance.key) throw notFound(`${at}/${sub.join("/")}`);
          throw denied("observation is read-only: a write to observe/... is refused");
        }
        // Breakpoints (spec 16, *Breakpoints*): no hold is taken, so a
        // write is answered at once from anywhere.
        if (verb === "breakpoints") {
          if (keyOf(name ?? "") !== instance.key) throw notFound(`${at}/${sub.join("/")}`);
          const collection = `${at}/blocks/${name ?? ""}/breakpoints`;
          const [bid, ...more] = rest.slice(2);
          if (bid === undefined) {
            if (value === null) {
              instance.deleteBreakpoint(undefined);
              return collection;
            }
            return `${collection}/${instance.setBreakpoint(value)}`;
          }
          const id = idOf(bid);
          const exists = id !== undefined && instance.breakpoint(BigInt(id)) !== undefined;
          if (id !== undefined && more.length === 0 && value === null && instance.deleteBreakpoint(BigInt(id))) {
            return `${collection}/${bid}`;
          }
          // A breakpoint is replaced by deleting it and setting another;
          // ids are minted only by the collection.
          if (exists) throw conflict("a breakpoint is immutable: delete it and set another");
          throw notFound(`${at}/${sub.join("/")}`);
        }
        if (rest.length !== 2 || (verb !== "turn" && verb !== "step")) break;
        const key = keyOf(name ?? "");
        if (key === undefined) throw invalid(`'${name ?? ""}' spells no block name`);
        if (key !== instance.key) throw notFound(`${at}/${sub.join("/")}`);
        const turn = `${at}/blocks/${name ?? ""}/turn`;
        if (verb === "turn") {
          resumeRequest(value);
          instance.resume();
          return turn;
        }
        const stepped = instance.step(stepBudget(value));
        return inside ? turn : stepped.then(() => turn);
      }
      default:
        break;
    }
    throw notFound(`${at}/${sub.join("/")}`);
  }

  /**
   * Shut every instance down (at its next boundary) and release its
   * handle: the store's end. Its checkpoints, pages and blobs stay.
   */
  close(): void {
    for (const [id, instance] of [...this.handles]) this.release(id, instance);
  }

  /// Shut an instance down (at its next boundary) and release its handle.
  /// Its checkpoints stay.
  private release(id: number, instance: Instance): void {
    instance.shutdown(true);
    const recorded = instance.built.recording?.jsonl();
    if (recorded !== undefined) this.retired.set(instance.key, recorded);
    this.handles.delete(id);
  }

  // === Spawning ===

  /// `write instances <definition>` (or `{definition, grants?, start?}`):
  /// a fresh instance, started — with `start: "held"`, its management hold
  /// taken before its first turn (spec 16, *The Management Store*); its
  /// handle path.
  private async spawn(value: StoreValue): Promise<string> {
    let definition = value;
    let held = false;
    if (isMap(value) && Object.hasOwn(value, "definition")) {
      const other = Object.keys(value).find((key) => !["definition", "grants", "start"].includes(key));
      if (other !== undefined) throw invalid(`a spawn takes definition, grants and start, not '${other}'`);
      if (value["grants"] !== undefined && !(isMap(value["grants"]) && Object.keys(value["grants"]).length === 0)) {
        throw invalid("this host's management store grants nothing beyond its imports");
      }
      const start = value["start"] ?? "running";
      if (start !== "running" && start !== "held") {
        throw invalid(`start is "running" or "held", not ${canonicalText(start)}`);
      }
      held = start === "held";
      definition = value["definition"];
    }
    const parsed = parseDefinition(definition);
    const instance = await this.instantiate(parsed, {});
    if (held) {
      try {
        instance.setPaused(true);
      } catch (error) {
        this.release(instance.id, instance);
        throw error;
      }
    }
    instance.start();
    return `${INSTANCES}/outstanding/${instance.id}`;
  }

  /// Instantiate `parsed` under a fresh handle id.
  /// Each artifact compiled once, with its shape, by blob name: a spawn or
  /// restore of an artifact compiled already reuses its module (a viewer
  /// restores many checkpoints of one large module).
  private readonly compiled = new Map<string, Compiled>();
  /** @internal How many artifacts this store has compiled (tests). */
  compilations = 0;

  /// The module an artifact runs as, its shape, and whether it runs
  /// rewritten to pin its memory. A module that cannot be rewritten (or
  /// whose rewrite does not compile) runs as given, judged not
  /// checkpointable with the reason: its spawn never fails for it.
  /** @internal Spawns and restores compile through it. */
  async compile(name: string, bytes: Uint8Array): Promise<Compiled> {
    let found = this.compiled.get(name);
    if (found === undefined) {
      // Validated first: only a valid module reaches the decoder (an
      // invalid one is refused with the engine's own error).
      if (!WebAssembly.validate(bytes as Uint8Array<ArrayBuffer>)) {
        await WebAssembly.compile(bytes as Uint8Array<ArrayBuffer>);
      }
      let shape = moduleShape(bytes);
      // A checkpointable module's observation turns pin its memory
      // (wasm-module.ts `pinnable`): it runs rewritten so they can; its
      // artifact blob stays the bytes it was given.
      const unpinnable = (error: unknown): void => {
        const why = error instanceof Error ? error.message : String(error);
        shape = { globals: shape.globals, reason: `its code could not be rewritten to pin its memory: ${why}` };
      };
      let module: WebAssembly.Module | undefined;
      if (shape.reason === undefined) {
        try {
          const pinned = pinnable(bytes);
          if (pinned !== undefined) module = await WebAssembly.compile(pinned as Uint8Array<ArrayBuffer>);
        } catch (error) {
          unpinnable(error);
        }
      }
      const pinned = module !== undefined;
      module ??= await WebAssembly.compile(bytes as Uint8Array<ArrayBuffer>);
      this.compilations += 1;
      found = { module, shape, pinned };
      this.compiled.set(name, found);
    }
    return found;
  }

  private async instantiate(parsed: Definition, extra: Extra): Promise<Instance> {
    const artifact = this.archive.get("blobs", parsed.artifact);
    if (artifact === undefined) throw notFound(`blobs/${parsed.artifact}`);
    const { module, shape, pinned } = await this.compile(parsed.artifact, artifact);
    const imports = this.options.imports ?? {};
    const id = this.nextHandle;
    const network = this.options.network;
    const networkImport = network === undefined ? undefined : (network.import ?? "net");
    const networked = parsed.wires.filter(([, name]) => name === networkImport);
    if (networked.length > 1) throw invalid(`the network import $${networkImport ?? ""} is wired more than once`);
    const mountList: Mount[] = parsed.wires
      .filter(([, name]) => name !== networkImport)
      .map(([prefix, name]) => {
        if (name === this.options.manageImport) {
          // This store itself, as the instance's own Block sees it.
          const view = this.guestView(id);
          const recorded = extra.recordedInstance;
          // A replayed write by handle is the Block's own only on the
          // recording instance's handle — never on whatever holds that id
          // now; `instances/self` carries over (spec 16, *Sinks*).
          const replaySink = (rest: string): boolean => {
            const parts = rest.split("/");
            if (parts[0] !== INSTANCES) return false;
            if (parts[1] === SELF) return true;
            return parts[1] === "outstanding" && recorded !== undefined && idOf(parts[2] ?? "") === recorded;
          };
          return { prefix, store: view, sinkWrites: (rest) => view.sinkWrites(rest), replaySink };
        }
        const store = imports[name];
        if (store === undefined) throw invalid(`the import '${name}' is not offered by this management store`);
        return { prefix, store };
      });
    const key = this.claim(`${parsed.assembly}/${parsed.block}`);
    const options: Parameters<typeof Instance.create>[0] = {
      id,
      assembly: parsed.assembly,
      block: parsed.block,
      key,
      definition: parsed.resolved,
      artifact,
      artifactName: parsed.artifact,
      module,
      shape,
      pinned,
      args: parsed.args,
      env: parsed.env,
      mounts: mountList,
      determinism: this.determinism,
      archive: this.archive,
    };
    if (this.options.session !== undefined) options.session = this.options.session;
    if (this.options.observationLog !== undefined) options.onObservation = this.options.observationLog;
    if (this.options.record === true) {
      options.record = true;
      const sink = this.options.transcriptSink?.(key);
      if (sink !== undefined) options.transcriptSink = sink;
    }
    // Its console wakes it when it changes (bound once the instance is).
    let woken: Instance | undefined;
    const console = this.options.console?.(key, () => woken?.consoleChanged());
    if (console !== undefined) options.console = console;
    const output = this.options.output;
    if (output !== undefined) {
      options.onStdio = (stream, text) => output(key, stream === "stderr" ? "stderr" : "stdout", utf8.encode(text));
      // A Block with no console writes `tx`/`err` to a null one: its bytes
      // go out as they are (a write may end inside a UTF-8 sequence).
      options.console ??= new NullConsole((stream, bytes) => output(key, stream, bytes));
    }
    const log = this.options.log;
    if (log !== undefined) options.onLog = (level, value) => log(key, level, value);
    if (extra.restore !== undefined) options.restore = extra.restore;
    if (extra.replay !== undefined) options.replay = extra.replay;
    if (extra.until !== undefined) options.until = extra.until;
    if (extra.held !== undefined) options.held = extra.held;
    if (extra.unaccepted !== undefined) options.unaccepted = extra.unaccepted;
    if (extra.accepted !== undefined) options.accepted = extra.accepted;
    const wire = networked[0];
    if (network !== undefined && wire !== undefined) {
      // Its own view, made when the Block is (as fw's instanced `$net`
      // starts each view eagerly), released when it stops.
      options.network = { prefix: wire[0], view: network.view(key) };
      const drop = network.drop;
      if (drop !== undefined) options.network.drop = () => drop.call(network, key);
    }
    this.nextHandle += 1;
    let instance: Instance;
    try {
      instance = await Instance.create(options);
    } catch (error) {
      // Nothing started: the view made for it goes.
      const made = options.network;
      if (made !== undefined) (made.drop ?? (() => made.view.release()))();
      throw error;
    }
    woken = instance;
    this.handles.set(id, instance);
    // The quota grows with the memories instances declare only where the
    // embedder opted in, and never past its ceiling.
    const grow = this.options.quotaFromMemory;
    if (grow !== undefined && instance.memoryMax !== undefined) {
      const wanted = Math.min(4 * instance.memoryMax, grow.ceiling);
      this.archive.limits.quota = Math.max(this.archive.limits.quota, wanted);
    }
    return instance;
  }

  // === Restoring ===

  /// `write instances {"from": …, "start"?, "accept"?, "replay"?}`: a fresh
  /// instance from a checkpoint (spec 16, *Restoring*).
  private async restore(request: Record<string, unknown>): Promise<string> {
    const other = Object.keys(request).find((key) => !["from", "start", "accept", "replay"].includes(key));
    if (other !== undefined) throw invalid(`a restore takes from, start, accept and replay, not '${other}'`);
    const link = referenceOf(request["from"]);
    const id = link?.path.startsWith("checkpoints/") === true ? idOf(link.path.slice("checkpoints/".length)) : undefined;
    if (id === undefined) throw invalid("from is a Reference to checkpoints/<c> in this store");
    const start = request["start"] ?? "running";
    if (start !== "running" && start !== "held") {
      throw invalid(`start is "running" or "held", not ${canonicalText(start)}`);
    }
    const held = start === "held";
    const accept = new Set(request["accept"] === undefined ? [] : mounts(request["accept"] as StoreValue));
    // The value and its items' provisional references at once.
    const guard = new Provisional(this.archive);
    try {
      const value = this.archive.checkpointSelected(id, guard) as Record<string, unknown>;
      const mode = determinismValue(this.determinism);
      if (canonicalText(value["determinism"]) !== canonicalText(mode)) {
        throw conflict(
          `the checkpoint was taken under determinism ${canonicalText(value["determinism"])}, and this store's is ${canonicalText(mode)}`,
        );
      }
      const blocks = (value["blocks"] ?? {}) as Record<string, Record<string, unknown>>;
      const effects = new Set<string>();
      for (const entry of Object.values(blocks)) {
        for (const effect of Array.isArray(entry["effects"]) ? entry["effects"] : []) {
          if (typeof effect === "string") effects.add(effect);
        }
      }
      // A resumable provider's state is taken back by the restored Block's
      // mount at its prefix (the network's), or the restore is refused
      // (instance.ts), rather than dropped: no fork wakes holding handles
      // that name nothing.
      if (!held) {
        const unaccepted = [...effects].sort().find((mount) => !accept.has(mount));
        if (unaccepted !== undefined) {
          throw conflict(
            `the checkpoint lists the effect '${unaccepted}', which the restore does not accept: a running fork ` +
              "would believe in an effect the live world does not hold (restore it held, or accept it)",
          );
        }
      }
      const definitionLink = referenceOf(value["definition"]);
      const definitionItem = definitionLink === undefined ? undefined : itemOf(definitionLink.path);
      const definitionBytes =
        definitionItem?.kind === "blobs" ? this.archive.get("blobs", definitionItem.name) : undefined;
      if (definitionBytes === undefined) throw invalid("the checkpoint's definition is no blob");
      let definition: unknown;
      try {
        definition = JSON.parse(new TextDecoder().decode(definitionBytes));
      } catch (error) {
        throw invalid(`the checkpoint's definition: ${error instanceof Error ? error.message : String(error)}`);
      }
      const parsed = parseDefinition(definition);
      const base = `${parsed.assembly}/${parsed.block}`;
      const entryKey = Object.keys(blocks).find((key) => baseKey(key) === base);
      if (entryKey === undefined) {
        throw conflict(`the checkpoint's definition names block '${base}' ('blobs/${parsed.artifact}'), which the checkpoint does not hold`);
      }
      const entry = blocks[entryKey] as Record<string, unknown>;
      const artifactLink = referenceOf(entry["artifact"]);
      const artifact = artifactLink === undefined ? undefined : itemOf(artifactLink.path);
      if (artifact?.kind !== "blobs" || artifact.name !== parsed.artifact) {
        throw conflict(
          `the checkpoint's definition names 'blobs/${parsed.artifact}' for block '${base}', whose artifact is ${artifactLink?.path ?? "none"}`,
        );
      }
      let replay: string | undefined;
      let until: Extra["until"];
      const plan = blockPlan(entryKey, entry);
      const named = request["replay"];
      if (named !== undefined) {
        if (!isMap(named)) throw invalid("replay maps block transcript keys to transcript names");
        // Each entry's shape first: malformed whatever the store reads.
        const entries = Object.entries(named).map(([key, value]) => {
          const parsedEntry = replayEntry(key, value as StoreValue);
          if (baseKey(key) !== base) throw invalid(`replay names '${key}', which the checkpoint does not hold`);
          return { key, ...parsedEntry };
        });
        const provider = this.options.transcripts;
        if (provider === undefined) {
          throw denied("this management store reads no transcripts (ManagementOptions.transcripts)");
        }
        for (const { key, name, until: point } of entries) {
          const text = await provider(name);
          if (text === undefined) throw notFound(`transcripts/${name}`);
          checkUntil(key, plan, entry, text, point, this.determinism.mode === "live");
          replay = text;
          until = point;
        }
      }
      const extra: Extra = {};
      if (until !== undefined) extra.until = until;
      const recorded = unsignedOf(value["instance"]);
      if (recorded !== undefined) extra.recordedInstance = Number(recorded);
      if (plan !== undefined) {
        extra.restore = {
          plan,
          replayKey: typeof entry["replay_key"] === "string" ? entry["replay_key"] : undefined,
          archive: this.archive,
        };
      }
      if (replay !== undefined) extra.replay = replay;
      if (held) {
        extra.held = true;
        extra.unaccepted = new Set([...effects].filter((mount) => !accept.has(mount)));
      }
      extra.accepted = accept;
      const instance = await this.instantiate(parsed, extra);
      instance.start();
      return `${INSTANCES}/outstanding/${instance.id}`;
    } finally {
      // Every page has been copied in (or the restore failed).
      guard.release();
    }
  }

  // === Checkpoints ===

  /// The whole checkpoint value: the instance-wide fields, the definition
  /// and artifact blobs (written now), and the Block's entry.
  private async assemble(
    instance: Instance,
    request: { label?: string; id?: number },
    part: Record<string, unknown> | undefined,
    job: CaptureJob,
  ): Promise<{ id: number; value: StoreValue }> {
    const archive = this.archive;
    const definition = await archive.putSelected(
      "blobs",
      new TextEncoder().encode(canonicalText(instance.definition)),
      job.guard,
    );
    // The artifact's name is known: re-selected, never re-hashed (stored
    // again only when it was deleted since).
    const artifact = archive.select("blobs", instance.artifactName, job.guard)
      ? instance.artifactName
      : await archive.putSelected("blobs", instance.artifact, job.guard);
    const entry = { ...(part ?? { status: "created" }), ...instance.entryFields(artifact) };
    const id = request.id ?? archive.reserve(instance.id);
    const parent = archive.parentOf(instance.id, id);
    const value: Record<string, unknown> = {
      definition: itemLink("blobs", definition),
      instance: instance.id,
      determinism: determinismValue(instance.determinism),
      scheduler: null,
      blocks: { [instance.key]: entry },
    };
    if (request.label !== undefined) value["label"] = request.label;
    if (parent !== undefined) value["parent"] = parent;
    return { id, value };
  }

  // === A Block's own view ===

  /**
   * The management store as a Block of instance `id` sees it when wired
   * it (spec 16, *Requested from inside the instance*): a synchronous
   * store whose `instances/self` is that instance. Hold-taking writes on
   * its own instance answer at once and take effect once its turn
   * returns, and they are no effects (`sinkWrites`). What would need to
   * wait — `wait`, `store/…`, a spawn, a restore, writing an item
   * (hashing here is asynchronous) — is refused `permission_denied`.
   */
  guestView(id: number): HostStore & { sinkWrites(rest: string): boolean } {
    const self = (): Instance | undefined => this.handles.get(id);
    const refuse = (path: string): never => {
      throw denied(`${path}: this host's guest view of the management store answers only what needs no wait`);
    };
    const own = (parts: readonly string[]): readonly string[] | undefined => {
      if (parts[0] !== INSTANCES) return undefined;
      if (parts[1] === SELF) return parts.slice(2);
      if (parts[1] === "outstanding" && idOf(parts[2] ?? "") === id) return parts.slice(3);
      return undefined;
    };
    return {
      read: (path: string) => {
        const parts = path === "" ? [] : path.split("/");
        const sub = own(parts);
        // Observation is the management side's alone (spec 16): a Block's
        // read of any instance's `observe/…` is refused at once, so no turn
        // ever waits on an observation (of itself least of all).
        const handle = parts[1] === SELF ? parts.slice(2) : parts[1] === "outstanding" ? parts.slice(3) : [];
        if (parts[0] === INSTANCES && handle[0] === "blocks" && handle[2] === "observe") {
          throw denied("observation is reachable only from the management side, not from a block");
        }
        if (sub !== undefined && (sub[0] === "wait" || sub[0] === "store")) refuse(path);
        if (parts[0] === INSTANCES && parts[1] === "outstanding") {
          const other = parts.slice(3);
          if (other[0] === "wait" || other[0] === "store") refuse(path);
        }
        return this.peek(parts, self());
      },
      write: (path: string, value: StoreValue) => {
        const parts = path === "" ? [] : path.split("/");
        const sub = own(parts);
        const instance = self();
        if (sub === undefined || instance === undefined || sub.length === 0 || sub[0] === "store") return refuse(path);
        // From inside a turn every such write answers at once.
        const written = this.writeHandle(instance, id, sub, value, true);
        return typeof written === "string" ? written : refuse(path);
      },
      sinkWrites: (rest: string) => own(rest === "" ? [] : rest.split("/")) !== undefined,
    };
  }
}

// === Self-description ===

interface Template {
  path: string;
  readable: boolean;
  writable: boolean;
  blocking: boolean;
  class?: string;
  description: string;
  accepts?: string;
  returns?: string;
}

const node = (path: string, cls: string | undefined, description: string): Template => {
  const template: Template = { path, readable: true, writable: false, blocking: false, description };
  if (cls !== undefined) template.class = cls;
  return template;
};

const OBSERVATION = "observation";

/// What `blocks/{name}/observe/…` does (spec 16, *Observation*).
const OBSERVE =
  "Observation: a read of observe/<path> is an observation Request for <path> to the Block, answered in an " +
  "unrecorded observation turn at its next boundary (rolled back on a held instance; a live view on a running " +
  "one); writes are refused permission_denied";

/// Every template the store serves, as the native store describes it.
const TEMPLATES: Template[] = [
  {
    ...node(
      "instances",
      undefined,
      "Spawned instances: write a definition to spawn one, or a checkpoint to restore from; reads list them",
    ),
    writable: true,
    accepts:
      "an assembly definition, or {definition, grants?, start?: running|held}; or {from: <Reference to checkpoints/{id}>, start?: " +
      "running|held, accept?: [mount], replay?: {key: transcript | {transcript, until?}}} to restore a checkpoint as a fresh instance",
    returns: "instances/outstanding/{id}",
  },
  node("instances/outstanding", OBSERVATION, "The live instances"),
  {
    ...node(
      "instances/outstanding/{id}",
      undefined,
      "One instance: {name, state, code, error?, paused, accept, inert, blocks, checkpoints, endpoints}; error " +
        "({kind, message}) says why a failed public Block failed",
    ),
    writable: true,
    accepts: "null: shut the instance down and release the handle",
  },
  {
    ...node("instances/outstanding/{id}/wait", undefined, "Park until the instance's public Block is terminal; its status"),
    blocking: true,
  },
  {
    ...node("instances/outstanding/{id}/store", undefined, "The public Block's store: reads and writes are Requests to it"),
    writable: true,
  },
  {
    ...node(
      "instances/outstanding/{id}/paused",
      undefined,
      'The management hold: true, false, or "pending" (requested from inside the instance, taken when the caller\'s ' +
        "turn returns)",
    ),
    writable: true,
    accepts: "true takes the management hold, false (or null) releases it",
  },
  {
    ...node(
      "instances/outstanding/{id}/accept",
      undefined,
      "The mounts whose effects a fork accepts; releasing a fork's last hold with an effect not accepted is conflict",
    ),
    writable: true,
    accepts: "a list of mounts: effects accepted for the fork's release",
  },
  node(
    "instances/outstanding/{id}/inert",
    undefined,
    "The mounts holding a fork for good: each holds checkpoint state it cannot take live (a host that only " +
      "inspects), so the fork is observed, stepped and checkpointed held, and paused false is conflict naming the first",
  ),
  {
    ...node(
      "instances/outstanding/{id}/checkpoints",
      undefined,
      "The checkpoints taken from the instance and still held, id -> Reference; write {} to take one (it answers " +
        "once complete, or at once and pending from a turn of the instance)",
    ),
    writable: true,
    accepts: '{} or {"label": <string>}: take a checkpoint',
    returns: "checkpoints/{id}",
  },
  node(
    "instances/outstanding/{id}/checkpoints/{id}",
    OBSERVATION,
    "A checkpoint taken from the instance: a Reference to checkpoints/{id}",
  ),
  node("instances/outstanding/{id}/endpoints", OBSERVATION, "Paths whose reads have effects, as strings: {store}"),
  node("instances/outstanding/{id}/blocks", OBSERVATION, "The instance's Blocks, by transcript key as one component"),
  node("instances/outstanding/{id}/blocks/{name}", OBSERVATION, "One Block: {turn, step, breakpoints, endpoints}"),
  node(
    "instances/outstanding/{id}/blocks/{name}/endpoints",
    OBSERVATION,
    "Paths whose reads have effects, as strings: {observe}",
  ),
  node("instances/outstanding/{id}/blocks/{name}/observe", OBSERVATION, OBSERVE),
  node("instances/outstanding/{id}/blocks/{name}/observe/{path}", OBSERVATION, OBSERVE),
  {
    ...node(
      "instances/outstanding/{id}/blocks/{name}/turn",
      undefined,
      "The Block's turns: {status, held, unit, units?, stamp?, turns, wake?, error?, checkpointable, reason?, " +
        "caches?, step?, hit?, missed?}; status is created, running, idle, stopped, finished or failed (error, {kind, " +
        "message}, says why); held while the instance holds any hold; units (the unit names in index order) and a " +
        "stamp map for a Block that declares several units; caches lists the page ranges its manifest declares " +
        "caches ({first, pages}); hit " +
        "lists the breakpoints it is stopped at and missed those it passed before they took effect ({id, unit, at, " +
        "stamp}), until its release; step is \"pending\" or {failed} for a step requested from inside the instance; " +
        "a run-driven Block reads run_driven: true in place of unit",
    ),
    writable: true,
    accepts: '{"resume": true} (or null): release the Block\'s stop hold',
  },
  {
    ...node(
      "instances/outstanding/{id}/blocks/{name}/step",
      undefined,
      "Hold the instance, run one ordinary turn of the Block (reason step) once the hold is established, and " +
        "release; answers when the turn returns",
    ),
    writable: true,
    accepts: STEP_ACCEPTS,
    returns: "instances/outstanding/{id}/blocks/{name}/turn",
  },
  {
    ...node(
      "instances/outstanding/{id}/blocks/{name}/breakpoints",
      undefined,
      "The Block's breakpoints, id -> Reference: each stops it exactly where its unit's counter reaches at " +
        "(taking effect at its next boundary; one already reached then is missed), in its stop hold",
    ),
    writable: true,
    accepts:
      '{"at": n, "unit"?: u}: set a breakpoint at n in unit u (a declared unit, or time; the primary when left ' +
      "out); null deletes every one",
    returns: "instances/outstanding/{id}/blocks/{name}/breakpoints/{bp}",
  },
  {
    ...node(
      "instances/outstanding/{id}/blocks/{name}/breakpoints/{bp}",
      undefined,
      "One breakpoint: {unit, at}; immutable (delete it and set another)",
    ),
    writable: true,
    accepts: "null: delete the breakpoint",
  },
  {
    ...node(
      "checkpoints",
      undefined,
      "Checkpoint values by id (pending and failed entries included); write a value to import it",
    ),
    writable: true,
    accepts: "a checkpoint value: imports it (every page and blob it names present)",
    returns: "checkpoints/{id}",
  },
  {
    ...node(
      "checkpoints/{id}",
      undefined,
      'A checkpoint value, {"pending": true}, or {"failed": <error>}; immutable',
    ),
    writable: true,
    accepts: "null: release the checkpoint (or a failed entry)",
  },
  {
    ...node("pages", undefined, "Memory pages by SHA-256 (sha256_<hex>), content-addressed and write-once"),
    writable: true,
    accepts: "65536 Bytes, not all zero",
    returns: "pages/{hash}",
  },
  {
    ...node("pages/{hash}", undefined, "One memory page: 65536 Bytes"),
    writable: true,
    accepts: "its 65536 Bytes (whose hash is its name), or null to delete it unreferenced",
    returns: "pages/{hash}",
  },
  {
    ...node(
      "blobs",
      undefined,
      "Definitions and artifacts by SHA-256 (sha256_<hex>), content-addressed and write-once",
    ),
    writable: true,
    accepts: "Bytes, up to the host's blob limit",
    returns: "blobs/{hash}",
  },
  {
    ...node("blobs/{hash}", undefined, "One definition or artifact: Bytes"),
    writable: true,
    accepts: "its Bytes (whose hash is its name), or null to delete it unreferenced",
    returns: "blobs/{hash}",
  },
  node(
    "meta",
    OBSERVATION,
    "Path descriptors: {readable, writable, blocking, consuming, class?, template, description, accepts?, returns?}",
  ),
];

const HANDLE = "instances/outstanding/{id}";

/// Every template by path: each beneath a handle is served beneath
/// `instances/self` too, with the same descriptor.
function templates(): [string, Template][] {
  const all: [string, Template][] = [];
  for (const template of TEMPLATES) {
    all.push([template.path, template]);
    if (template.path.startsWith(HANDLE)) all.push([`${INSTANCES}/${SELF}${template.path.slice(HANDLE.length)}`, template]);
  }
  return all;
}

function descriptorAt(template: Template, path: string): Record<string, unknown> {
  const map: Record<string, unknown> = {
    readable: template.readable,
    writable: template.writable,
    blocking: template.blocking,
    consuming: false,
    template: path,
    description: template.description,
  };
  if (template.class !== undefined) map["class"] = template.class;
  if (template.accepts !== undefined) map["accepts"] = template.accepts;
  if (template.returns !== undefined) map["returns"] = template.returns;
  return map;
}

/// Whether `parts` match the template `path` (a final `{path}` matches one
/// component or more: an observed path).
function matches(path: string, parts: readonly string[]): boolean {
  const template = path.split("/");
  const observed = template[template.length - 1] === "{path}";
  return (
    (observed ? parts.length >= template.length : template.length === parts.length) &&
    template.every((t, i) => {
      if (t === "{path}") return true;
      const p = parts[i] ?? "";
      if (t === "{id}" || t === "{bp}") return idOf(p) !== undefined;
      if (t === "{name}") return keyOf(p) !== undefined;
      if (t === "{hash}") return /^sha256_[0-9a-f]{64}$/.test(p);
      return t === p;
    })
  );
}

/// What a step path reads as: its descriptor.
function stepSchema(): Record<string, unknown> {
  const step = TEMPLATES.find((t) => t.path.endsWith("/step")) as Template;
  return descriptorAt(step, step.path);
}

/// `meta`: every template's descriptor, by template; `meta/<path>`: the
/// descriptor of the template `path` matches, navigable.
function readMeta(rest: readonly string[]): StoreValue | undefined {
  const all = templates();
  if (rest.length === 0) return Object.fromEntries(all.map(([path, t]) => [path, descriptorAt(t, path)]));
  for (let k = rest.length; k >= 1; k -= 1) {
    const found = all.find(([path]) => matches(path, rest.slice(0, k)));
    if (found !== undefined) return navigate(descriptorAt(found[1], found[0]), rest.slice(k));
  }
  // A key of the `meta` listing itself: the template, one component.
  const key = keyOf(rest[0] ?? "");
  const found = all.find(([path]) => path === key);
  return found === undefined ? undefined : navigate(descriptorAt(found[1], found[0]), rest.slice(1));
}

/**
 * The item paths a checkpoint value names (`pages/…`, `blobs/…`), its
 * shape checked as an import checks it: what an export walks. Import a
 * checkpoint into another store by writing each item, then the value to
 * `checkpoints` (which mints a fresh id).
 */
export function checkpointItemPaths(value: StoreValue): string[] {
  return [...checkpointItems(value)].sort();
}

export type { Kind };
