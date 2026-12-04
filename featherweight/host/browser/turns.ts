// Turn-driven Blocks in the browser host
// (isotope/spec/16-turns-and-checkpoints.md, *Turns*), ported from the
// native runtime (featherweight/runtime/src/turn.rs and
// core_wasm/turns.rs).
//
// A core-wasm module that exports `turn(budget: i64) -> i32` is driven in
// bounded steps instead of one `run()` call: before each turn the host
// chooses the budget (the manifest's `turn.quantum`, or the recorded one
// under replay) and the turn's `woke`, writes the turn line, calls
// `turn`, reads the `turn_stamp` global and writes the turned line; then
// it acts on the result:
//
// | result | next |
// |---|---|
// | `0` running | another turn (a continuation, `woke` `budget`) |
// | `1` idle | the wake set is evaluated; the next turn begins when a wake fires |
// | `2` finished | the run ends, as `run` returning would |
// | `3` stopped | the Block's stop hold: no ordinary turn until it is released |
//
// `driveTurns` waits out a stop hold (and a pausing seek's landing) until
// the Block's shutdown, through its `release` hook, and then ends the
// Block where it stands, at its gate, with no further turn — as natively
// a held instance shut down runs nothing (spec 16, *Driving*, *Shutdown*);
// an instance (instance.ts) drives the same `TurnDriver` a turn at a time
// and takes holds between turns.

import { compareBytes, counterOf, describeStamp, u64Of, u64Value, type Stamp } from "./stamp.ts";
import { canonicalText, parsePath, status, StoreError, type Guest, type StoreValue } from "./structfs-host.ts";
import { describePoint, type PreambleProfile, type RecordingStore, type ReplayingStore, type UnitPoint } from "./transcript.ts";
import type { ExportShape } from "./wasm-module.ts";

/// The budget of an ordinary turn when the manifest declares no quantum.
export const DEFAULT_QUANTUM = 1_000_000n;
/// The most watches one wake set may name.
export const MAX_WAKE_WATCHES = 64;
/// The longest `replay_key` a manifest may declare, in bytes.
export const MAX_REPLAY_KEY = 256;

/// What a turn returns.
export const RUNNING = 0;
export const IDLE = 1;
export const FINISHED = 2;
export const STOPPED = 3;

/// The most units one Block may declare (spec 16, *The manifest*).
export const MAX_UNITS = 8;
/// The runtime's own unit (spec 16, *The `time` unit*): the Block's
/// virtual `iso/time/monotonic`, in nanoseconds. No declared unit may take
/// its name.
export const TIME_UNIT = "time";
/// The primary unit's counter global (spec 16, *The stamp*).
export const TURN_STAMP = "turn_stamp";

/// One declared unit: its name and the exported global that counts it.
export interface UnitDecl {
  name: string;
  counter: string;
}

/// A manifest's `turn` declaration: its units, in index order (the
/// primary first, the others by their names' UTF-8 bytes), and the
/// quantum the Block suggests for an ordinary turn.
export interface TurnSpec {
  /// The primary unit's name: the unit of `turn(budget)`.
  unit: string;
  quantum: bigint;
  /// Every unit, in index order (`units[0]` is the primary).
  units: UnitDecl[];
  /// Declared as a legacy `turn.unit`: its counter, `turn_stamp`, need not
  /// be exported.
  legacy: boolean;
}

/// Whether the Block declares several units: its lines carry stamp maps
/// and limits, its compat record and checkpoints its `units`.
export const multiUnit = (spec: TurnSpec): boolean => spec.units.length > 1;

/// The index of the unit named `name` (`turn_limit`'s number), if any.
export const unitIndex = (spec: TurnSpec, name: string): number | undefined => {
  const at = spec.units.findIndex((unit) => unit.name === name);
  return at < 0 ? undefined : at;
};

/// The unit names, in index order.
export const unitNames = (spec: TurnSpec): string[] => spec.units.map((unit) => unit.name);

/// The declaration a transcript or checkpoint records (`units`): the
/// names in index order when the Block declares several, undefined for one.
export const unitDeclaration = (spec: TurnSpec): string[] | undefined =>
  multiUnit(spec) ? unitNames(spec) : undefined;

const I64_MAX = 2n ** 63n - 1n;

const invalidManifest = (message: string): StoreError =>
  new StoreError(status.INVALID_ARGUMENT, `manifest: ${message}`, { kind: "invalid_argument" });

/// Whether `name` may name a unit in `turn.units`: 1 to 64 bytes, no `@`,
/// `=`, `/` or control character, and not `time`.
function unitNameOk(name: string): boolean {
  const bytes = new TextEncoder().encode(name).length;
  // Rust's `char::is_control`: the C0 and C1 controls and DEL.
  // eslint-disable-next-line no-control-regex
  return bytes >= 1 && bytes <= 64 && !/[@=\/\u0000-\u001f\u007f-\u009f]/.test(name) && name !== TIME_UNIT;
}

/// The keys of the object at `turn.units` as the manifest's text spells
/// them, repeats kept: `JSON.parse` keeps a repeated key's last value, so a
/// repeated unit name is found here (spec 16: the manifest is parsed
/// refusing duplicate keys). Undefined when the text holds no such object.
export function unitsKeys(text: string): string[] | undefined {
  let at = 0;
  const space = (): void => {
    while (at < text.length && /\s/.test(text[at] as string)) at += 1;
  };
  const string = (): string => {
    const start = at;
    at += 1;
    while (at < text.length && text[at] !== '"') at += text[at] === "\\" ? 2 : 1;
    at += 1;
    return JSON.parse(text.slice(start, at)) as string;
  };
  // Skip one value; collect an object's keys where `path` ends.
  const value = (path: readonly string[] | undefined): string[] | undefined => {
    space();
    const c = text[at];
    if (c === "{") {
      at += 1;
      const keys: string[] = [];
      let found: string[] | undefined;
      space();
      if (text[at] === "}") {
        at += 1;
        return path?.length === 0 ? keys : undefined;
      }
      for (;;) {
        space();
        const key = string();
        keys.push(key);
        space();
        at += 1; // ':'
        const deeper = path !== undefined && path.length > 0 && path[0] === key ? path.slice(1) : undefined;
        const inner = value(deeper);
        if (deeper !== undefined && inner !== undefined) found = inner;
        space();
        if (text[at] === ",") {
          at += 1;
          continue;
        }
        at += 1; // '}'
        return path?.length === 0 ? keys : found;
      }
    }
    if (c === "[") {
      at += 1;
      space();
      if (text[at] === "]") {
        at += 1;
        return undefined;
      }
      for (;;) {
        value(undefined);
        space();
        const next = text[at];
        at += 1;
        if (next !== ",") return undefined;
      }
    }
    if (c === '"') {
      string();
      return undefined;
    }
    while (at < text.length && !/[\s,}\]]/.test(text[at] as string)) at += 1;
    return undefined;
  };
  try {
    return value(["turn", "units"]);
  } catch {
    return undefined;
  }
}

/// The manifest's `turn` field, if it declares one (the native
/// `manifest_turn`): `{"unit": <string>, "quantum"?}` (one unit, a legacy
/// declaration) or `{"units": {name: counter}, "primary"?, "quantum"?}`
/// (spec 16, *The manifest*). Every refusal names its field. `text` is the
/// manifest's JSON text, for the repeated-key check. Whether each counter
/// is a mutable `i64` global the module exports is `checkCounters`'.
export function manifestTurn(manifest: Record<string, unknown>, text?: string): TurnSpec | undefined {
  if (!Object.hasOwn(manifest, "turn")) return undefined;
  const turn = manifest["turn"];
  if (turn === null || typeof turn !== "object" || Array.isArray(turn)) {
    throw invalidManifest("`turn` must be an object");
  }
  const fields = turn as Record<string, unknown>;
  const quantum = fields["quantum"];
  let declared = DEFAULT_QUANTUM;
  if (quantum !== undefined) {
    // Up to i64::MAX, as natively; the manifest is parsed as plain JSON, so
    // a quantum past 2^53 is the nearest double.
    if (typeof quantum !== "number" || !Number.isInteger(quantum) || quantum <= 0 || BigInt(quantum) > I64_MAX) {
      throw invalidManifest(`\`turn.quantum\` must be a positive integer, not ${canonicalText(quantum)}`);
    }
    declared = BigInt(quantum);
  }
  const hasUnit = Object.hasOwn(fields, "unit");
  const hasUnits = Object.hasOwn(fields, "units");
  if (hasUnit && hasUnits) throw invalidManifest("`turn` declares `unit` or `units`, never both");
  if (hasUnits) {
    const units = declaredUnits(fields, fields["units"], text);
    return { unit: (units[0] as UnitDecl).name, quantum: declared, units, legacy: false };
  }
  const unit = fields["unit"];
  if (typeof unit !== "string" || unit === "") {
    throw invalidManifest("`turn.unit` must be a non-empty string");
  }
  if (unit === TIME_UNIT) {
    throw invalidManifest(`\`turn.unit\` may not be \`${TIME_UNIT}\`: it names the runtime's built-in unit`);
  }
  if (Object.hasOwn(fields, "primary")) throw invalidManifest("`turn.primary` is given beside `turn.unit`");
  return { unit, quantum: declared, units: [{ name: unit, counter: TURN_STAMP }], legacy: true };
}

/// `turn.units` and `turn.primary`, checked and put in index order.
function declaredUnits(turn: Record<string, unknown>, units: unknown, text: string | undefined): UnitDecl[] {
  const shape = (): StoreError =>
    invalidManifest(`\`turn.units\` must map 1 to ${MAX_UNITS} unit names to their counters' global names`);
  if (units === null || typeof units !== "object" || Array.isArray(units)) throw shape();
  const map = units as Record<string, unknown>;
  const names = Object.keys(map);
  if (names.length === 0 || names.length > MAX_UNITS) throw shape();
  // A repeated name is never silently dropped.
  const seen = new Set<string>();
  for (const key of (text === undefined ? undefined : unitsKeys(text)) ?? []) {
    if (seen.has(key)) throw invalidManifest(`\`turn.units\` repeats the unit \`${key}\``);
    seen.add(key);
  }
  // A parsed map's order, as natively (a BTreeMap): by the names' bytes.
  names.sort(compareBytes);
  const declared: UnitDecl[] = [];
  const globals = new Set<string>();
  for (const name of names) {
    if (!unitNameOk(name)) {
      throw invalidManifest(
        `\`turn.units\`: \`${name}\` is not a unit name (1 to 64 bytes, no \`@\`, \`=\`, \`/\` or control character, and not \`${TIME_UNIT}\`)`,
      );
    }
    const counter = map[name];
    if (typeof counter !== "string") {
      throw invalidManifest(`\`turn.units.${name}\` must name its counter's global, a string`);
    }
    if (globals.has(counter)) throw invalidManifest(`\`turn.units\`: two units name the same global \`${counter}\``);
    globals.add(counter);
    declared.push({ name, counter });
  }
  let primary: string;
  const named = turn["primary"];
  if (typeof named === "string") primary = named;
  else if (named !== undefined) throw invalidManifest("`turn.primary` must name a unit of `turn.units`");
  else if (declared.length === 1) primary = (declared[0] as UnitDecl).name;
  else throw invalidManifest("`turn.primary` must name the primary unit of several");
  const at = declared.findIndex((unit) => unit.name === primary);
  if (at < 0) throw invalidManifest(`\`turn.primary\` \`${primary}\` names no unit of \`turn.units\``);
  const [first] = declared.splice(at, 1) as [UnitDecl];
  if (first.counter !== TURN_STAMP) {
    throw invalidManifest(
      `\`turn.units.${first.name}\`: the primary unit's counter must be \`${TURN_STAMP}\`, not \`${first.counter}\``,
    );
  }
  return [first, ...declared];
}

/// A turn-driven module's units against its exports (the native
/// `check_counters`; spec 16, *The manifest*, *Validation*): each counter
/// `turn.units` names is an exported mutable `i64` global; a module that
/// declares several units exports `turn_limit` as `(i32, i64) -> ()`, and
/// one that exports it anyway exports it with that signature. Each refusal
/// is `invalid_argument`, naming the field.
export function checkCounters(exports: ReadonlyMap<string, ExportShape>, spec: TurnSpec): void {
  if (!spec.legacy) {
    for (const unit of spec.units) {
      const field = `\`turn.units.${unit.name}\``;
      const shape = exports.get(unit.counter);
      if (shape === undefined) {
        throw invalidManifest(`${field} names \`${unit.counter}\`, which the module does not export`);
      }
      if (shape.kind !== "global") {
        throw invalidManifest(`${field} names \`${unit.counter}\`, an export that is not a global`);
      }
      if (!shape.mutable || shape.type !== "i64") {
        throw invalidManifest(`${field} names \`${unit.counter}\`, which is not a mutable i64 global`);
      }
    }
  }
  const limit = exports.get("turn_limit");
  const typed =
    limit === undefined
      ? undefined
      : limit.kind === "func" &&
        limit.params.length === 2 &&
        limit.params[0] === "i32" &&
        limit.params[1] === "i64" &&
        limit.results.length === 0;
  if (typed === false) throw invalidManifest("`turn_limit` must be exported as (i32, i64) -> ()");
  if (typed === undefined && multiUnit(spec)) {
    throw invalidManifest(
      "`turn.units` declares several units, but the module does not export `turn_limit` (i32, i64) -> ()",
    );
  }
}

/// A unit a management write or a target names (`step`, `breakpoints`, a
/// seek), resolved against the Block's declaration: undefined for the
/// primary (named, or left out), the unit's name for another declared one.
/// `time` is the runtime's own unit, answered as such when `time` is
/// allowed; an undeclared unit is `invalid_argument` (malformed for that
/// Block, whatever its state).
export function resolveUnit(spec: TurnSpec, unit: string | undefined, time: boolean): string | undefined {
  if (unit === undefined) return undefined;
  if (unit === TIME_UNIT) {
    if (time) return unit;
    throw new StoreError(status.INVALID_ARGUMENT, "the time unit is never a budget: the block does not count it", {
      kind: "invalid_argument",
    });
  }
  const at = unitIndex(spec, unit);
  if (at === 0) return undefined;
  if (at !== undefined) return unit;
  throw new StoreError(
    status.INVALID_ARGUMENT,
    `the block declares no unit '${unit}' (it declares ${unitNames(spec).join(", ")})`,
    { kind: "invalid_argument" },
  );
}

/// The Block's stamp now, read from its counters (spec 16, *The stamp*):
/// `turn_stamp` alone for one unit, every declared unit's counter for
/// several; undefined when it exports none (or a counter reads negative,
/// which the stamp's contract rules out).
export function stampReader(spec: TurnSpec | undefined, guest: Guest): () => Stamp | undefined {
  if (spec === undefined || !multiUnit(spec)) return () => guest.stamp();
  const globals = guest.globals();
  const counters = spec.units.map((unit) => [unit.name, globals.get(unit.counter)] as const);
  return () => {
    const stamp: Record<string, bigint> = {};
    for (const [name, global] of counters) {
      const value = global?.value as unknown;
      if (typeof value !== "bigint" || value < 0n) return undefined;
      stamp[name] = value;
    }
    return stamp;
  };
}

// === Turn targets (spec 16, *The export*, *In any unit*) ===

/// A turn's targets: its budget, in the primary unit, and its limits in
/// other units, by name — the native `TurnBudget`. A step's (in another
/// unit, `turn_limit(u, n)` with `turn(i64::MAX)`), or the rest of a split
/// or trimmed turn's.
export interface TurnBudget {
  budget: bigint;
  /// By unit name; empty without limits.
  limits: Record<string, bigint>;
}

/// `n` units of `unit` (undefined: the primary).
export function budgetOf(unit: string | undefined, n: bigint): TurnBudget {
  return unit === undefined ? { budget: n, limits: {} } : { budget: I64_MAX, limits: { [unit]: n } };
}

/// Whether two targets are the same.
export function budgetsEqual(a: TurnBudget, b: TurnBudget): boolean {
  const keys = Object.keys(a.limits);
  return (
    a.budget === b.budget &&
    keys.length === Object.keys(b.limits).length &&
    keys.every((unit) => a.limits[unit] === b.limits[unit])
  );
}

/// What is left of `targets` once the Block has advanced from `from` to
/// `to` (spec 16, *In any unit*: the remainder is computed from the
/// counters), or undefined when a target is met already (the remainder is
/// empty).
export function restOf(targets: TurnBudget, from: Stamp, to: Stamp, primary: string): TurnBudget | undefined {
  const spent = (unit: string | undefined): bigint => {
    const a = counterOf(from, unit, primary) ?? 0n;
    const b = counterOf(to, unit, primary) ?? 0n;
    return b > a ? b - a : 0n;
  };
  const less = (n: bigint, by: bigint): bigint => (n > by ? n - by : 0n);
  const budget = less(targets.budget, spent(undefined));
  const limits: Record<string, bigint> = {};
  for (const [unit, n] of Object.entries(targets.limits)) limits[unit] = less(n, spent(unit));
  return budget > 0n && Object.values(limits).every((n) => n > 0n) ? { budget, limits } : undefined;
}

/// A rest as a checkpoint holds it (`remainder`): an integer, or
/// `{budget, limits}` when it has limits.
export function budgetValue(targets: TurnBudget): unknown {
  if (Object.keys(targets.limits).length === 0) return u64Value(targets.budget);
  return {
    budget: u64Value(targets.budget),
    limits: Object.fromEntries(Object.entries(targets.limits).map(([unit, n]) => [unit, u64Value(n)])),
  };
}

/// A checkpoint's `remainder`, in either shape.
export function budgetFrom(value: unknown): TurnBudget | undefined {
  const plain = u64Of(value);
  if (plain !== undefined) return { budget: plain, limits: {} };
  if (value === null || typeof value !== "object" || Array.isArray(value)) return undefined;
  const map = value as Record<string, unknown>;
  if (Object.keys(map).some((key) => key !== "budget" && key !== "limits")) return undefined;
  const budget = u64Of(map["budget"]);
  if (budget === undefined) return undefined;
  const limits: Record<string, bigint> = {};
  const listed = map["limits"];
  if (listed !== undefined) {
    if (listed === null || typeof listed !== "object" || Array.isArray(listed)) return undefined;
    for (const [unit, n] of Object.entries(listed as Record<string, unknown>)) {
      const limit = u64Of(n);
      if (limit === undefined) return undefined;
      limits[unit] = limit;
    }
  }
  return { budget, limits };
}

/// The manifest's `replay_key`, if it declares one: a string of at most
/// 256 bytes.
export function manifestReplayKey(manifest: Record<string, unknown>): string | undefined {
  if (!Object.hasOwn(manifest, "replay_key")) return undefined;
  const key = manifest["replay_key"];
  if (typeof key !== "string" || new TextEncoder().encode(key).length > MAX_REPLAY_KEY) {
    throw invalidManifest(`\`replay_key\` must be a string of at most ${MAX_REPLAY_KEY} bytes`);
  }
  return key;
}

/// The manifest's `observation_arena` (spec 16, *The observation path*),
/// if it declares one: `{"first": p, "pages": n}`, `n` positive pages from
/// page `p`, inside a 32-bit memory; as a byte range `[start, end)`.
export function manifestArena(manifest: Record<string, unknown>): [number, number] | undefined {
  if (!Object.hasOwn(manifest, "observation_arena")) return undefined;
  const arena = manifest["observation_arena"];
  const field = (name: string): number | undefined => {
    const n = (arena as Record<string, unknown>)[name];
    return typeof n === "number" && Number.isSafeInteger(n) && n >= 0 ? n : undefined;
  };
  if (arena !== null && typeof arena === "object" && !Array.isArray(arena) && Object.keys(arena).length === 2) {
    const first = field("first");
    const pages = field("pages");
    if (first !== undefined && pages !== undefined && pages > 0 && first + pages <= 65536) {
      return [first * 65536, (first + pages) * 65536];
    }
  }
  throw invalidManifest(
    `\`observation_arena\` must be {"first": p, "pages": n}, n positive pages within a 32-bit memory, not ${canonicalText(arena as StoreValue)}`,
  );
}

/// The manifest's `caches` (spec 16, *Declared caches*): page ranges
/// whose contents may differ without changing the Block's behaviour, each
/// `{"first": p, "pages": n}`, `n` positive pages within a 32-bit memory;
/// `[]` when it declares none. As natively (`turn::manifest_caches`): with
/// the manifest's `text`, a number written with a fraction or an exponent
/// (`7.0`) is no integer, as serde_json reads it.
export function manifestCaches(
  manifest: Record<string, unknown>,
  text?: string,
): { first: number; pages: number }[] {
  if (!Object.hasOwn(manifest, "caches")) return [];
  let caches = manifest["caches"];
  if (text !== undefined) {
    // The source text of each number (ES2025 `JSON.parse` source access):
    // one that is not a plain integer reads as no number at all.
    const reviver = (_key: string, value: unknown, context?: { source?: string }): unknown =>
      typeof value === "number" && context?.source !== undefined && /[.eE]/.test(context.source)
        ? `${context.source}`
        : value;
    const exact = JSON.parse(text, reviver as (key: string, value: unknown) => unknown) as Record<string, unknown>;
    caches = exact["caches"];
  }
  const malformed = (): StoreError =>
    invalidManifest(
      `\`caches\` must be a list of {"first": p, "pages": n}, n positive pages within a 32-bit memory, not ${canonicalText(caches as StoreValue)}`,
    );
  if (!Array.isArray(caches)) throw malformed();
  return caches.map((range: unknown) => {
    if (range === null || typeof range !== "object" || Array.isArray(range) || Object.keys(range).length !== 2) {
      throw malformed();
    }
    const field = (name: string): number | undefined => {
      const n = (range as Record<string, unknown>)[name];
      return typeof n === "number" && Number.isSafeInteger(n) && n >= 0 ? n : undefined;
    };
    const first = field("first");
    const pages = field("pages");
    if (first === undefined || pages === undefined || pages <= 0 || first + pages > 65536) throw malformed();
    return { first, pages };
  });
}

/// Declared caches against the Block's memory, in pages, as natively
/// (`turn::check_caches`): `limit`, what it may grow to (its declared
/// `memory.max`, or its memory once instantiated), and `present`, its
/// memory once instantiated. No two ranges overlap, none lies past
/// `limit`, and together they leave at least one page of the memory
/// present compared.
export function checkCaches(caches: { first: number; pages: number }[], limit: number, present = limit): void {
  const sorted = [...caches].sort((a, b) => a.first - b.first);
  let covered = 0;
  let end = 0;
  for (const { first, pages } of sorted) {
    if (first < end) {
      throw invalidManifest(`\`caches\` overlap at page ${first}`);
    }
    if (first + pages > limit) {
      throw invalidManifest(`\`caches\` reach page ${first + pages}, past the block's memory of ${limit} pages`);
    }
    end = first + pages;
    covered += Math.max(0, Math.min(first + pages, present) - first);
  }
  if (covered > 0 && covered >= present) {
    throw invalidManifest(
      `\`caches\` cover all ${present} pages of the block's memory: split invariance would compare none`,
    );
  }
}

/// The pages a Block's caches are checked against: `[limit, present]`, its
/// declared `memory.max` (or its memory once instantiated) and its memory
/// once instantiated (`Guest.initialBytes`, read after the module's
/// `start` function ran).
export function memoryPagesOf(manifest: Record<string, unknown>, instantiatedBytes: number): [number, number] {
  const max = (manifest["memory"] as { max?: unknown } | undefined)?.max;
  const present = Math.floor(instantiatedBytes / 65536);
  return [typeof max === "number" ? Math.floor(max / 65536) : present, present];
}

/// A module's turn declaration, checked against its exports (spec 16,
/// *The manifest*): a module that exports `turn` must declare
/// `turn.unit`, and a manifest that declares `turn` must belong to a module
/// that exports it. A malformed `replay_key` or `observation_arena` is
/// refused too. With the manifest's `text` and the module's `exports`
/// (wasm-module.ts `moduleExports`), its units are checked as natively: a
/// repeated unit name, and each counter and `turn_limit` against the
/// exports (`checkCounters`).
export function turnDeclaration(
  manifest: Record<string, unknown>,
  exportsTurn: boolean,
  module?: { text?: string; exports?: ReadonlyMap<string, ExportShape>; initialBytes?: number },
): TurnSpec | undefined {
  manifestReplayKey(manifest);
  manifestArena(manifest);
  const caches = manifestCaches(manifest, module?.text);
  if (module?.initialBytes !== undefined) checkCaches(caches, ...memoryPagesOf(manifest, module.initialBytes));
  const turn = manifestTurn(manifest, module?.text);
  if (turn !== undefined && !exportsTurn) {
    throw invalidManifest("the manifest declares `turn` but the module does not export it");
  }
  if (turn === undefined && exportsTurn) {
    throw invalidManifest("the module exports `turn` but the manifest declares no `turn.unit`");
  }
  if (turn !== undefined && module?.exports !== undefined) checkCounters(module.exports, turn);
  return turn;
}

/**
 * A replay (or seek, or restore) refused before the Block starts: the
 * transcript's (or checkpoint's) unit declaration and the artifact's
 * disagree (spec 16, *The replay key*). A one-unit declaration matches
 * any artifact that declares one unit. A `conflict`.
 */
export class UnitsMismatch extends StoreError {
  constructor(recorded: readonly string[] | undefined, declared: readonly string[] | undefined) {
    const shown = (units: readonly string[] | undefined): string =>
      units === undefined ? "one unit" : units.join(", ");
    super(
      status.CONFLICT,
      `unit declaration mismatch: recorded \`${shown(recorded)}\`, artifact declares \`${shown(declared)}\``,
      { kind: "conflict" },
    );
  }
}

/// Whether a recorded unit declaration (undefined: one unit) is the
/// artifact's.
export function sameUnits(recorded: readonly string[] | undefined, declared: readonly string[] | undefined): boolean {
  if (recorded === undefined || declared === undefined) return recorded === declared;
  return recorded.length === declared.length && recorded.every((unit, i) => unit === declared[i]);
}

/**
 * A replay (or seek) refused before the Block starts: the transcript's
 * replay key and the artifact's disagree, a key on one side only
 * included (spec 16, *The replay key*). A `conflict`.
 */
export class ReplayKeyMismatch extends StoreError {
  readonly recorded: string | undefined;
  readonly declared: string | undefined;

  constructor(recorded: string | undefined, declared: string | undefined) {
    super(
      status.CONFLICT,
      `replay key mismatch: recorded \`${recorded ?? "none"}\`, artifact declares \`${declared ?? "none"}\``,
      { kind: "conflict" },
    );
    this.recorded = recorded;
    this.declared = declared;
  }
}

/// The replay key and the unit declaration, before the Block starts: a
/// recording opens with the compat record of the key the artifact
/// declares and of its units when it declares several; a replay whose
/// transcript's key, or units, differ from the artifact's is refused
/// (before any operation is answered).
export function checkReplayKey(
  manifest: Record<string, unknown>,
  transcript: { recording?: RecordingStore | undefined; replaying?: ReplayingStore | undefined },
  spec?: TurnSpec,
): void {
  const declared = manifestReplayKey(manifest);
  const units = spec === undefined ? undefined : unitDeclaration(spec);
  if (transcript.replaying !== undefined) {
    const recorded = transcript.replaying.replayKey();
    if (recorded !== declared) throw new ReplayKeyMismatch(recorded, declared);
    const recordedUnits = transcript.replaying.units();
    if (!sameUnits(recordedUnits, units)) throw new UnitsMismatch(recordedUnits, units);
  } else if (declared !== undefined || units !== undefined) {
    transcript.recording?.recordCompat(declared, units);
  }
}

/// `{"reason": <reason>}`: the `woke` of a turn no wake began.
export const woke = (reason: string): Record<string, unknown> => ({ reason });

/// What a wake found: the `woke` of the turn it begins.
export interface Wakes {
  mailbox: boolean;
  shutdown: boolean;
  deadline: boolean;
  /// The tags whose targets were ready, in wake-set order.
  watches: unknown[];
}

export const wakesValue = (wakes: Wakes): Record<string, unknown> => ({
  deadline: wakes.deadline,
  mailbox: wakes.mailbox,
  reason: "wake",
  shutdown: wakes.shutdown,
  watches: wakes.watches,
});

/// A wake set as `iso/turn/wake` holds it: the value written and its
/// parts.
export interface WakeSet {
  value: StoreValue;
  /// `{path, tag}`, in wake-set order.
  watches: { path: string; tag: unknown }[];
  /// An instant on the Block's own `iso/time/monotonic` scale.
  deadline?: bigint;
}

const malformed = (what: string): StoreError =>
  new StoreError(status.INVALID_ARGUMENT, `turn/wake: ${what}`, { kind: "invalid_argument" });

/// An integer field: a number, RawJson's digits (`{text}`), or a bigint.
const integer = (value: unknown): bigint | undefined => {
  if (typeof value === "number") return Number.isSafeInteger(value) ? BigInt(value) : undefined;
  if (typeof value === "bigint") return value;
  if (value !== null && typeof value === "object" && "text" in value && typeof value.text === "string") {
    return /^-?\d+$/.test(value.text) ? BigInt(value.text) : undefined;
  }
  return undefined;
};

/// Check a wake set's shape (`{"watches"?: [{path, tag}], "deadline"?:
/// {"monotonic_ns": n}}`), as natively: anything else, or more than 64
/// watches, is `invalid_argument`. Whether each watch is watchable is the
/// surface's to check.
export function parseWakeSet(value: StoreValue): WakeSet {
  if (value === null || typeof value !== "object" || Array.isArray(value) || value instanceof Uint8Array) {
    throw malformed("expected {watches?, deadline?}");
  }
  const map = value as Record<string, unknown>;
  const unknown = Object.keys(map)
    .filter((key) => key !== "watches" && key !== "deadline")
    .sort()[0];
  if (unknown !== undefined) throw malformed(`unknown field '${unknown}'`);
  const watches: { path: string; tag: unknown }[] = [];
  const listed = map["watches"];
  if (listed !== undefined && listed !== null) {
    if (!Array.isArray(listed)) throw malformed("watches is an array");
    if (listed.length > MAX_WAKE_WATCHES) {
      throw malformed(`at most ${MAX_WAKE_WATCHES} watches (${listed.length} given)`);
    }
    for (const watch of listed as unknown[]) {
      if (watch === null || typeof watch !== "object" || Array.isArray(watch)) {
        throw malformed("a watch is {path, tag}");
      }
      const at = (watch as Record<string, unknown>)["path"];
      if (typeof at !== "string") throw malformed("a watch has no path");
      let path: string;
      try {
        path = parsePath(at);
      } catch (error) {
        throw malformed(`bad watch path: ${error instanceof Error ? error.message : String(error)}`);
      }
      watches.push({ path, tag: (watch as Record<string, unknown>)["tag"] ?? null });
    }
  }
  const wake: WakeSet = { value, watches };
  const deadline = map["deadline"];
  if (deadline !== undefined && deadline !== null) {
    if (typeof deadline !== "object" || Array.isArray(deadline)) throw malformed("deadline is {monotonic_ns}");
    const ns = integer((deadline as Record<string, unknown>)["monotonic_ns"]);
    if (ns === undefined) throw malformed("deadline is {monotonic_ns}");
    wake.deadline = ns > I64_MAX ? I64_MAX : ns;
  }
  return wake;
}

/// What the driver, the `/iso` surface and the namespace share about one
/// turn-driven Block: its unit, whether a turn is in flight, why the
/// current (or last) turn began, and its wake set.
export class Turns {
  readonly unit: string;
  inTurn = false;
  woke: unknown = woke("start");
  private wakeSet: WakeSet | undefined;
  /// The instants of the wake set's `iso/time/after/{ms}` watches on the
  /// virtual clock, fixed at the idle return that armed it (`undefined`
  /// for any other watch): a checkpoint's `wake_after` (spec 16). Fixed
  /// only under seeded sources, as natively; cleared whenever the wake set
  /// is armed afresh.
  afters: (bigint | undefined)[] | undefined;

  constructor(unit: string) {
    this.unit = unit;
  }

  /// The wake set in force.
  get wake(): WakeSet | undefined {
    return this.wakeSet;
  }

  /// Replace (or clear) the wake set: its time wakes are fixed afresh.
  set wake(wake: WakeSet | undefined) {
    this.wakeSet = wake;
    this.afters = undefined;
  }

  /// A turn begins, for the reason `why` says.
  begin(why: unknown): void {
    this.inTurn = true;
    this.woke = why;
  }

  /// The turn returned (or trapped).
  end(): void {
    this.inTurn = false;
  }

  /// `iso/turn`: `{unit, wake?, woke}`.
  node(): Record<string, unknown> {
    const node: Record<string, unknown> = { unit: this.unit, woke: this.woke };
    if (this.wake !== undefined) node["wake"] = this.wake.value;
    return node;
  }
}

/// A turn-driven guest, as the driver calls it.
export interface TurnGuest {
  turn(budget: bigint): number;
  /// `turn_limit(unit, budget)` (spec 16, *The export*), when the module
  /// exports it.
  turnLimit?(unit: number, budget: bigint): void;
  /// The Block's stamp (`turn_stamp`, or every declared unit's counter),
  /// when it exports one.
  stamp(): Stamp | undefined;
}

/// What the last turn `TurnDriver.turn` ran was: live (not replayed) or
/// not, a step or not, where the Block stood before it, and its targets
/// as chosen (`untrimmed`) and as run (`targets`, after `trim`).
export interface TurnRun {
  live: boolean;
  step: boolean;
  before: Stamp | undefined;
  untrimmed: TurnBudget;
  targets: TurnBudget;
}

/// A turn or turned line's session witness (spec 16, *Turn lines*).
export interface TurnWitness {
  op: "turn" | "turned";
  path: "iso/turn";
  outcome: string;
  entry?: number;
}

export interface DriveOptions {
  guest: TurnGuest;
  spec: TurnSpec;
  turns: Turns;
  recording?: RecordingStore | undefined;
  replaying?: ReplayingStore | undefined;
  /// An idle Block's wait for its wake set (live): the `woke` of the turn
  /// it begins. `IsoStore.idleWait`.
  idleWait: () => unknown;
  /// Wait until the Block's shutdown, while a stop hold (or a seek paused
  /// at its landing) holds it: outside an instance nothing else releases
  /// one. The Block then ends at its gate, with no further turn (spec 16,
  /// *Driving*, *Shutdown*). Without it, a pausing seek's landing does not
  /// wait (an instance waits between turns instead).
  release?: () => void;
  /// A seek to a unit landed: fast-forward seeded sources past what the
  /// prefix consumed.
  landed?: (profile: PreambleProfile) => void;
  /// Told of every turn and turned line.
  witness?: (event: TurnWitness) => void;
  /// Immediate shutdown at a boundary: the run ends without calling into
  /// the guest.
  cancelled?: () => boolean;
  /// After every turn: the turns counted, and the driver counters (spec
  /// 16, *Declared metering*): the primary unit's as `stamp`, every other
  /// unit's as `stamp:<unit>` (which no unit name, nor `turns`, can
  /// collide with), each in its unit.
  meter?: (turns: number, counters: { name: string; unit: string; value: bigint }[]) => void;
  /// A turn returned `1`: its wake set's time wakes are measured from
  /// this idle return (`IsoStore.fixWake`). Called again at a seek's
  /// landing after an idle return, from the fast-forwarded clock.
  idleReturned?: () => void;
  /// The Block's virtual `iso/time/monotonic` now, peeked (undefined when
  /// time is live): the `time` unit (spec 16, *The `time` unit*).
  clock?: () => bigint | undefined;
  /// A seek in `time` landed inside an idle stretch: the clock moves on to
  /// `at`, an advance no line carries yet.
  advanceClockTo?: (at: bigint) => void;
  /// Before a live ordinary turn with no split remainder to run: the rest
  /// a breakpoint's trim left owed, by the counters `now` (spec 16, *The
  /// rest of the trimmed turn*), taken; undefined for none.
  rest?: (now: Stamp | undefined) => TurnBudget | undefined;
  /// Before every live ordinary turn (a step included): its targets,
  /// trimmed toward the nearest breakpoints (spec 16, *Breakpoints*).
  trim?: (targets: TurnBudget, now: Stamp | undefined) => TurnBudget;
}

/// The scheduling state (spec 16, *Ordinary and interleaved turns*): the
/// last ordinary result, and for an idle Block the wakes found once its
/// wake set was evaluated. A running Block's `remainder` is the rest of a
/// recorded turn a seek split (its targets less what the short turn
/// spent, by the counters): its next turn's.
export type Status =
  | { kind: "start" }
  | { kind: "running"; remainder?: TurnBudget; restored?: true }
  | { kind: "idle"; woke?: unknown }
  | { kind: "stopped"; held: boolean };

/// The `woke` of the next ordinary turn, derived from the scheduling
/// state.
function nextWoke(state: Status): unknown {
  switch (state.kind) {
    case "start":
      return woke("start");
    case "running":
      // A Block restored running continues with a `restore` turn (spec 16).
      return woke(state.restored === true ? "restore" : "budget");
    case "stopped":
      return woke("budget");
    case "idle":
      return state.woke ?? woke("wake");
  }
}

const conflict = (message: string): StoreError => new StoreError(status.CONFLICT, message, { kind: "conflict" });

/// The virtual clock's tick, in nanoseconds (determinism.ts).
const TICK_NS = 1_000_000n;

/// A seek to `target` that the run cannot land: it reached `now` in the
/// target's unit.
const unitRefused = (target: UnitPoint, now: bigint): StoreError =>
  conflict(
    `cannot seek to ${describePoint(target)}: the replayed run reached ${target.unit ?? "stamp"} ${now} ` +
      `and no boundary at ${target.at}`,
  );

/// A seek to a unit of a Block with no stamp: it exports no `turn_stamp`,
/// or a counter reads negative (which the stamp's contract rules out).
const unexported = (target: UnitPoint, declares: boolean): StoreError =>
  conflict(
    `cannot seek to ${describePoint(target)}: ${
      declares ? "a counter reads negative" : "the block exports no turn_stamp, or it reads negative"
    }`,
  );

/// A seek's point, against the Block's declaration: undefined for its
/// primary unit (named or left out), the unit's name otherwise (`time`
/// included). An undeclared unit is `invalid_argument` (spec 16, *In any
/// unit*).
function targetUnit(spec: TurnSpec, point: UnitPoint): string | undefined {
  const unit = point.unit;
  if (unit === undefined || unit === spec.unit) return undefined;
  if (unitIndex(spec, unit) !== undefined || unit === TIME_UNIT) return unit;
  throw new StoreError(
    status.INVALID_ARGUMENT,
    `cannot seek to ${unit} ${point.at}: the block declares no unit '${unit}' (it declares ${unitNames(spec).join(", ")})`,
    { kind: "invalid_argument" },
  );
}

/// Drive a turn-driven Block until its run ends (spec 16, *Driving*): the
/// exit code (`0`: the code the Block declared at `iso/shutdown/complete`
/// stands).
export function driveTurns(options: DriveOptions): number {
  const driver = new TurnDriver(options);
  const release = options.release ?? (() => {});
  for (;;) {
    switch (driver.gate()) {
      case "end":
        return 0;
      case "wait":
        // A live idle Block waits for its wake set.
        driver.woken(options.idleWait());
        continue;
      case "release":
        // Its stop hold holds it until its shutdown, which releases
        // nothing into a turn: the Block ends here, at its gate.
        release();
        return 0;
      case "turn":
        if (driver.turn() === FINISHED) return 0;
    }
  }
}

/// What must happen before a turn-driven Block's next ordinary turn
/// (`TurnDriver.gate`): nothing (`turn`), its run ended (`end`), a live idle
/// Block's wait for its wake set (`wait`, then `woken`), or a live stop hold
/// to see released (`release`, then `released`).
export type Gate = "turn" | "end" | "wait" | "release";

/// A turn-driven Block's driver, one turn at a time (spec 16, *Driving*):
/// the turn line recorded (or replayed) before each turn and the turned
/// line after it, a seek to a unit split and landed, the scheduling state
/// kept. Where the Block waits — an idle wait, a stop hold — is the
/// caller's: `driveTurns` waits synchronously; an instance (instance.ts)
/// waits between turns, taking holds meanwhile.
export class TurnDriver {
  private readonly options: DriveOptions;
  /// The scheduling state.
  state: Status = { kind: "start" };
  /// Turns run (the driver counter).
  count = 0;
  /// A pausing seek's landing was held until the Block's shutdown: it
  /// ends at its gate, never handed off.
  private ended = false;

  constructor(options: DriveOptions) {
    this.options = options;
  }

  private replays(): boolean {
    const replaying = this.options.replaying;
    return replaying !== undefined && !replaying.handedOff();
  }

  /// Whether the Block is replaying its transcript (its budgets come from
  /// there).
  replayingNow(): boolean {
    return this.replays();
  }

  /// What the last turn ran (`TurnRun`), for the caller's breakpoints.
  last: TurnRun | undefined;

  /// Declared metering (spec 16): the Block's own count, in each of its
  /// units, beside the turns the runtime called.
  private meter(stamped: Stamp | undefined): void {
    const meter = this.options.meter;
    if (meter === undefined) return;
    const primary = this.options.spec.unit;
    const counters: { name: string; unit: string; value: bigint }[] = [];
    if (typeof stamped === "bigint") counters.push({ name: "stamp", unit: primary, value: stamped });
    else if (stamped !== undefined) {
      for (const unit of Object.keys(stamped).sort(compareBytes)) {
        counters.push({ name: unit === primary ? "stamp" : `stamp:${unit}`, unit, value: stamped[unit] as bigint });
      }
    }
    meter(this.count, counters);
  }

  /// The Block's counter in `unit` now (undefined: the primary): in
  /// `time`, its virtual clock as the replay's fast-forward puts it (spec
  /// 16, *The `time` unit*). Undefined when it counts nothing there (no
  /// stamp, or a live clock).
  private counterIn(unit: string | undefined): bigint | undefined {
    if (unit === TIME_UNIT) {
      const base = this.options.clock?.();
      if (base === undefined) return undefined;
      return base + (this.options.replaying?.replayedTicks() ?? 0n) * TICK_NS;
    }
    const stamp = this.options.guest.stamp();
    return stamp === undefined ? undefined : counterOf(stamp, unit, this.options.spec.unit);
  }

  /// A seek to a unit landed. `inside`: a `time` point inside the idle
  /// stretch that follows an idle return, where the clock moves on to.
  private land(inside?: bigint): void {
    const replaying = this.options.replaying;
    if (replaying === undefined) return;
    const pause = replaying.pauses();
    // Landed whether or not anyone is told (an optional call would skip
    // evaluating its argument).
    const profile = replaying.land();
    this.options.landed?.(profile);
    // Landed after an idle return: its wake set's time wakes are fixed
    // again from the fast-forwarded clock, before the clock moves into the
    // idle stretch (spec 16, *The `time` unit*).
    if (this.state.kind === "idle") this.options.idleReturned?.();
    if (inside !== undefined) this.options.advanceClockTo?.(inside);
    // Held at the landing point until the Block's shutdown, which hands
    // nothing off: it ends there.
    const release = this.options.release;
    if (pause && release !== undefined) {
      release();
      this.ended = true;
      return;
    }
    replaying.handOff();
  }

  /// Before the next ordinary turn: immediate shutdown, a seek to a unit
  /// landing at this boundary, the end of a whole-run replay, a seek's
  /// handoff, and the live waits the caller owes (`wait`, `release`).
  /// Consumes nothing of the transcript.
  gate(): Gate {
    const { spec, replaying, cancelled } = this.options;
    if (cancelled?.() === true) {
      throw new StoreError(status.CANCELLED, "block shutdown (immediate)", { kind: "cancelled" });
    }
    if (this.ended) return "end";
    this.landIfReached();
    if (this.ended) return "end";
    if (this.replays()) {
      const replay = replaying as ReplayingStore;
      if (!replay.exhausted()) return "turn";
      // A whole-run replay whose transcript ends at a boundary: the
      // recorded run ended there.
      if (!replay.handsOff()) return "end";
      // A seek to a unit that ran out has not landed.
      const target = replay.stampHorizon();
      if (target !== undefined) throw unitRefused(target, this.counterIn(targetUnit(spec, target)) ?? 0n);
    }
    return this.liveGate();
  }

  /// A seek (or a restore's `until`) to a unit lands at the first boundary
  /// at which its unit's counter reaches its point (the primary's: equals
  /// it). Checked at every gate, and at once after a replayed turn: a
  /// landing stops counting as a replay before the boundary it lands at
  /// is readable (spec 16, *Holds*).
  private landIfReached(): void {
    const { spec, replaying } = this.options;
    const target = replaying?.stampHorizon();
    if (target !== undefined) {
      const unit = targetUnit(spec, target);
      if (unit === TIME_UNIT && this.options.clock?.() === undefined) {
        throw conflict(`cannot seek to ${describePoint(target)}: the time unit needs a virtual clock`);
      }
      const now = this.counterIn(unit);
      if (now === undefined) throw unexported(target, multiUnit(spec));
      if (unit === undefined && now > target.at) throw unitRefused(target, now);
      // In `time`, also the instant inside the idle stretch that follows
      // an idle return, when the next line's advance covers it.
      const inside =
        unit === TIME_UNIT &&
        this.state.kind === "idle" &&
        now < target.at &&
        target.at <= now + (replaying as ReplayingStore).nextAdvanceNs();
      if (now >= target.at || inside) this.land(inside ? target.at : undefined);
    }
  }

  /// The gate of a live Block: what it owes before its next turn.
  private liveGate(): Gate {
    const { replaying } = this.options;
    // Live (a seek's prefix ending at this boundary goes live here).
    if (replaying !== undefined && replaying.handsOff()) replaying.handOff();
    const state = this.state;
    // A seek that handed off at an idle boundary waits for its wake set
    // now: its prefix evaluated none.
    if (state.kind === "idle" && state.woke === undefined) return "wait";
    // One that handed off at a replayed stop keeps the stop hold.
    if (state.kind === "stopped" && state.held) return "release";
    return "turn";
  }

  /// A live idle Block's wake set fired: `woke` begins its next turn.
  woken(woke: unknown): void {
    if (this.state.kind === "idle") this.state = { kind: "idle", woke };
  }

  /// A live stop hold was released.
  released(): void {
    if (this.state.kind === "stopped") this.state = { kind: "stopped", held: false };
  }

  /// One turn toward `targets` (spec 16, *The export*): `turn_limit` for
  /// each limit, in ascending unit index, then `turn` with the budget —
  /// one call into the Block. Only declared units other than the primary,
  /// with positive limits, are passed (what could name anything else was
  /// refused where it was read).
  private call(targets: TurnBudget): number {
    const { guest, spec } = this.options;
    const limits = Object.entries(targets.limits)
      .filter(([, n]) => n > 0n)
      .map(([unit, n]) => [unitIndex(spec, unit), n] as const)
      .filter((limit): limit is readonly [number, bigint] => limit[0] !== undefined && limit[0] > 0)
      .sort((a, b) => a[0] - b[0]);
    for (const [index, n] of limits) {
      if (guest.turnLimit === undefined) throw new Error("the module exports no turn_limit");
      guest.turnLimit(index, n > I64_MAX ? I64_MAX : n);
    }
    return guest.turn(targets.budget > I64_MAX ? I64_MAX : targets.budget);
  }

  /// Run one ordinary turn (after `gate` said `turn`), or a management
  /// step toward `step`'s targets (reason `step`, or `start` for a Block's
  /// first turn): its result. A step is never taken while the Block replays.
  /// What it ran is `last`.
  turn(step?: TurnBudget, stepWoke?: unknown): number {
    const { guest, spec, turns, recording, replaying } = this.options;
    const witness = this.options.witness ?? (() => {});
    // A recorded turn a seek to a unit splits: its targets as recorded,
    // called with the one that reaches the point instead.
    let split: TurnBudget | undefined;
    let targets: TurnBudget;
    let untrimmed: TurnBudget;
    let why: unknown;
    let line: number | undefined;
    const before = guest.stamp();
    const recorded = step === undefined && this.replays() ? (replaying as ReplayingStore).replayTurn() : undefined;
    if (recorded !== undefined) {
      line = recorded.line;
      why = recorded.woke;
      // A recorded limit names a declared unit other than the primary and
      // is positive (spec 16, *The export*): any other is a malformed
      // line, never passed on.
      for (const [unit, n] of Object.entries(recorded.limits)) {
        const index = unitIndex(spec, unit);
        if (n === 0n || index === undefined || index === 0) {
          throw conflict(
            `replay diverged: a turn line limits '${unit}' to ${n}, which is no positive limit in a declared ` +
              "unit other than the primary",
          );
        }
      }
      const recordedTargets: TurnBudget = { budget: recorded.budget, limits: recorded.limits };
      targets = { budget: recorded.budget, limits: { ...recorded.limits } };
      const target = replaying?.stampHorizon();
      if (target !== undefined) {
        const unit = targetUnit(spec, target);
        const now = this.counterIn(unit) ?? 0n;
        const left = target.at > now ? target.at - now : 0n;
        if (unit === TIME_UNIT) {
          // `time` is no budget: a turn is never split for it (its point
          // lands at a boundary, or inside an idle stretch).
        } else if (unit === undefined) {
          // Rule 3: the budget becomes the smaller of the recorded one
          // and N − s.
          if (now + recorded.budget > target.at) {
            targets.budget = left;
            split = recordedTargets;
          }
        } else {
          // In another unit: a turn whose turned line records a stamp
          // below the point cannot reach it; any other is limited to it.
          const end = (replaying as ReplayingStore).recordedTurnEnd();
          const reached = end === undefined ? undefined : counterOf(end, unit, spec.unit);
          if (reached === undefined || reached >= target.at) {
            const limit = targets.limits[unit];
            targets.limits[unit] = limit === undefined || left < limit ? left : limit;
            split = recordedTargets;
          }
        }
      }
      untrimmed = targets;
    } else {
      const state = this.state;
      if (step !== undefined) {
        targets = step;
        // On an idle Block, with the wakes found due (spec 16, *Stepping
        // an idle Block*). On one not started yet (a spawn held from its
        // start), the step is its first turn: `start`; on one restored
        // running, its first turn since: `restore`.
        const first = state.kind === "start" || (state.kind === "running" && state.restored === true);
        why = stepWoke ?? (first ? nextWoke(state) : woke("step"));
      } else {
        // The remainder of a split turn, or the rest of one a breakpoint
        // trimmed (by the counters now), then the quantum.
        const remainder = state.kind === "running" ? state.remainder : undefined;
        targets = remainder ?? this.options.rest?.(before) ?? { budget: spec.quantum, limits: {} };
        why = nextWoke(state);
      }
      if (state.kind === "running") this.state = { kind: "running" };
      // A live ordinary turn (a step included) is trimmed toward the
      // nearest breakpoint in each unit (spec 16, *Breakpoints*).
      untrimmed = targets;
      targets = this.options.trim?.(targets, before) ?? targets;
      // The turn line records the turn's own targets.
      line = recording?.recordTurn(targets.budget, why, targets.limits);
    }
    this.last = { live: recorded === undefined, step: step !== undefined, before, untrimmed, targets };
    // Linked to the line recorded or consumed; a live turn of a seek that
    // handed off links to none.
    witness(
      line === undefined
        ? { op: "turn", path: "iso/turn", outcome: "turn" }
        : { op: "turn", path: "iso/turn", outcome: "turn", entry: line },
    );
    turns.begin(why);
    let result: number;
    try {
      result = this.call(targets);
    } finally {
      turns.end();
    }
    const stamped = guest.stamp();
    this.count += 1;
    this.meter(stamped);
    if (split !== undefined && result === RUNNING) {
      // The split turn met the target that reaches the seek's point
      // (declared metering stops it at the first stopping point there).
      // Its remainder — the recorded targets less what it spent, by the
      // counters — is empty when a recorded target was met first: then it
      // was the recorded turn itself, and its turned line is checked below.
      const rest = before !== undefined && stamped !== undefined ? restOf(split, before, stamped, spec.unit) : undefined;
      if (rest !== undefined) {
        // It lands here: the recorded turned line belongs to the whole
        // turn, and the run goes live from here; the rest of the turn is a
        // continuation, its next turn's targets.
        const target = (replaying as ReplayingStore).stampHorizon() as UnitPoint;
        const unit = targetUnit(spec, target);
        const now = (stamped === undefined ? undefined : counterOf(stamped, unit, spec.unit)) ?? 0n;
        if (unit === undefined ? now !== target.at : now < target.at) throw unitRefused(target, now);
        if (stamped !== undefined) replaying?.checkSplit(stamped);
        this.state = { kind: "running", remainder: rest };
        this.land();
        return result;
      }
    }
    let turned: number | undefined;
    // Whether the turned line was replayed: then no wake is evaluated and
    // no hold waited on here, even when it was the prefix's last line — a
    // seek hands off at the next gate first, so its re-armed wake set,
    // watches and resumed mounts are in place before the Block idles or
    // holds (as natively, where the transcript is still replaying until
    // `next_turn` hands off).
    const replayedEnd = recorded !== undefined && this.replays();
    if (replayedEnd) turned = (replaying as ReplayingStore).replayTurned(result, stamped);
    else {
      if (replaying !== undefined && replaying.handsOff()) replaying.handOff();
      turned = recording?.recordTurned(result, stamped);
    }
    witness(
      turned === undefined
        ? { op: "turned", path: "iso/turn", outcome: `turned:${result}` }
        : { op: "turned", path: "iso/turn", outcome: `turned:${result}`, entry: turned },
    );
    // A run that finishes or stops short of a seek's point refuses it; one
    // that finishes at it lands there.
    const target = replaying?.stampHorizon();
    if (target !== undefined && (result === FINISHED || result === STOPPED)) {
      const now = this.counterIn(targetUnit(spec, target)) ?? 0n;
      if (now < target.at) throw unitRefused(target, now);
      if (result === FINISHED) this.land();
    }
    switch (result) {
      case RUNNING:
        this.state = { kind: "running" };
        break;
      case IDLE:
        // Its time wakes are measured from this idle return. The wake set
        // is evaluated at the next gate, live; under replay no wake is
        // evaluated: the next recorded turn is called at once.
        this.options.idleReturned?.();
        this.state = { kind: "idle" };
        break;
      case FINISHED:
        break;
      case STOPPED:
        // The stop hold: live, the next gate asks for its release;
        // replayed, it holds until the seek (if any) goes live.
        this.state = { kind: "stopped", held: true };
        break;
      default:
        throw new Error(`turn returned ${result}, not 0, 1, 2 or 3`);
    }
    // A replay that ends at this boundary lands here, before the boundary
    // is readable as the Block's: no reader sees the landed stamp while
    // the Block still counts as replaying (spec 16, *Holds*).
    if (replayedEnd && result !== FINISHED) this.landIfReached();
    return result;
  }
}
