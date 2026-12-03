// Per-block transcripts for the browser host
// (isotope/spec/12-determinism.md).
//
// The same wire format the native runtime writes: one JSON entry per
// line, `{op, path, answer, wrote?}`, answers as the four kinds —
// `{"found": {"parsed": value}}`, `"absent"`, `{"wrote": path}`,
// `{"failed": {kind, message, path?}}`. A run recorded by `fw` replays
// here, and a run recorded here replays under the native runtime;
// the cross-host fixtures in test/fixtures pin that byte-for-byte.
//
// The transcript rules are spec 12's: a refusal is an answer, write
// acknowledgements are inputs, the path (and here the payload digest)
// rides beside the answer as the divergence check, and replay fails
// loudly — with the entry index — at the first divergence.
//
// Every line is canonical JSON — keys sorted recursively in UTF-8 byte
// order, as the native runtime's BTreeMap-backed serde renders them —
// so the same answers make the same bytes on either host. A stretch of
// identical operations is one repeat line (spec 12, *Repeated
// Operations*), decided by the native rule (`RunEncoder`) and expanded as
// natively: line indexes stay physical, operation counts (`until`,
// `remaining`) count every operation a repeat line stands for.
//
// Numeric fidelity: found values that are integers beyond 2^53 (the
// nanosecond clock) are preserved through JSON.parse source access and
// served to the guest as RawJson, byte-for-byte; floats stay floats
// (JsonFloat) and render as serde_json renders them (spec 12). Every
// write carries a payload digest both hosts compute identically; replay
// still compares digests only when both sides have one.

import {
  knownLabel,
  labelOfStatus,
  statusOfLabel as statusOf,
} from "./errors.ts";
import { fnv1a64Hex } from "./hash.ts";
import { isoClass, type Class, type ClassRecord, type MetaLens } from "./meta-lens.ts";
import { decodeValueJson, encodeValueJson, isTaggedLine } from "./value-json.ts";
import { MAX_AFTER_MS } from "./determinism.ts";
import {
  anyBelow,
  describeStamp,
  nthStamp,
  progressionOf,
  stampFrom,
  stampsEqual,
  Stamps,
  stampValue,
  u64Of,
  u64Value,
  type Progression,
  type Stamp,
} from "./stamp.ts";
export { u64Value } from "./stamp.ts";
import {
  canonicalText,
  JsonFloat,
  RawJson,
  status,
  StoreError,
  type ErrorDetail,
  type HostStore,
  type StoreValue,
} from "./structfs-host.ts";

/// An error as the transcript holds it (the native runtime's shape):
/// the kind label (errors.ts), the message, and the structured detail
/// typed reconstruction needs.
export interface TranscriptError {
  kind: string;
  message: string;
  path?: string;
  component?: string;
  position?: number;
  codec?: { kind: string; [field: string]: unknown };
}

/// The native runtime's Record envelope: parsed values or raw bytes.
export type RecordRepr =
  | { parsed: unknown }
  | { raw: { bytes: number[]; format: unknown } };

/// What the world said, externally tagged as serde renders it.
export type TranscriptAnswer =
  | { found: RecordRepr }
  | "absent"
  | { wrote: string }
  | { failed: TranscriptError };

/// One boundary operation and its complete answer.
export interface TranscriptEntry {
  op: "read" | "write";
  path: string;
  answer: TranscriptAnswer;
  wrote?: string;
  /// For an `effect` write recorded with effect payloads kept: the
  /// payload, for inspection (replay never reads it).
  payload?: { parsed: unknown };
  /// The Block's stamp when it called the import (spec 16, *Stamps on
  /// entries*), when the module exports one: its `turn_stamp`, or a map of
  /// every declared unit's counter.
  stamp?: unknown;
  /// Virtual time (ns) the block's clock advanced since the previous line
  /// that no operation accounts for (spec 16, *Clock advances*): written by
  /// the native host's deterministic scheduler, and by either host's Seeded
  /// idle waits (here `RecordingStore`'s `advance` source). Part of the
  /// line's identity; replay ignores it, and a seek's preamble profile adds
  /// it.
  advance_ns?: number | RawJson | bigint;
}

/// A repeat line (spec 12, *Repeated Operations*): the `count` operations
/// that follow, each identical to the operation `period` before it — a run
/// of a repeating cycle of `period` operations, in one line. Every
/// operation it stands for has the repeat line's index.
export interface RepeatLine {
  op: "repeat";
  period: number;
  count: number;
  /// The stamp progression of the stamped operations it stands for
  /// (spec 16): the `i`th carries `first + i × step` — one `{first, step}`,
  /// or one per unit for a Block with several.
  stamp?: unknown;
}

/**
 * A line of a transcript: an operation, a class record (a descriptor
 * pinned for a mount) or a repeat line — the last two not operations, but
 * lines — or one of spec 16's turn lines.
 */
export type TranscriptLine = TranscriptEntry | ClassRecord | RepeatLine | Spec16Line;

/// The longest cycle a repeat line may name (and the recorders detect).
export const MAX_REPEAT_PERIOD = 64;
/// The most operations one repeat line may stand for, as readers accept it.
export const MAX_REPEAT_COUNT = Number.MAX_SAFE_INTEGER;
/// The most operations a recorder puts in one repeat line (the native
/// `RECORDED_REPEAT_LIMIT`): a full line ends, and the next operation
/// opens another.
export const RECORDED_REPEAT_LIMIT = 4096;

const isRepeatLine = (line: { op: string }): boolean => line.op === "repeat";

/// An integer field as both line formats parse it (a number, or RawJson
/// past 2^53), or undefined.
const integerOf = (value: unknown): number | undefined => {
  if (typeof value === "number") return Number.isSafeInteger(value) ? value : undefined;
  if (value instanceof RawJson && /^\d+$/.test(value.text)) {
    const n = Number(value.text);
    return Number.isSafeInteger(n) ? n : undefined;
  }
  return undefined;
};

/// A repeat line's period and count, when both are in range.
const repeatOf = (line: unknown): { period: number; count: number } | undefined => {
  const { period, count } = line as Record<string, unknown>;
  const p = integerOf(period);
  const c = integerOf(count);
  if (p === undefined || c === undefined) return undefined;
  if (p < 1 || p > MAX_REPEAT_PERIOD || c < 1 || c > MAX_REPEAT_COUNT) return undefined;
  return { period: p, count: c };
};

const malformedRepeat = (line: number): Error =>
  new StoreError(status.OTHER, `malformed repeat line at line ${line}`);

/// One stretch of a transcript's operations: a single entry, or a repeat
/// line's `count` operations, the `j`th answered by `cycle[j % period]`
/// (restamped from the line's progression, spec 16: `operationAt`).
interface Segment {
  line: number;
  /// Turn and turned lines (spec 16) ride here too: `operationAt` answers
  /// them as `Operation`s.
  cycle: readonly TranscriptEntry[];
  count: number;
  /// A repeat line (whose stamped operations take their stamps from
  /// `stamps`), not a single operation line.
  repeat?: boolean;
  stamps?: Progression;
}

/// A non-negative integer field as either line format parses it, exactly
/// (a number, RawJson past 2^53, or a bigint), or undefined.
const naturalOf = (value: unknown): bigint | undefined => {
  if (typeof value === "number") return Number.isSafeInteger(value) && value >= 0 ? BigInt(value) : undefined;
  if (typeof value === "bigint") return value >= 0n ? value : undefined;
  if (value instanceof RawJson && /^\d+$/.test(value.text)) return BigInt(value.text);
  return undefined;
};

/// Virtual-clock ticks (1 ms each, rounded up) covering a clock advance
/// of `ns` nanoseconds, as the native clock advances by them (a line's
/// advance was checked when its transcript was read, `advanceOf`).
const advanceTicks = (ns: unknown): bigint => {
  const n = naturalOf(ns);
  return n === undefined ? 0n : (n + 999_999n) / 1_000_000n;
};

/// Check line `index`'s `advance_ns` (spec 16, *Clock advances*): absent,
/// or a u64. Anything else refuses the transcript, as natively.
const checkAdvance = (value: unknown, index: number): void => {
  if (value === undefined) return;
  const n = naturalOf(value);
  if (n === undefined || n > 2n ** 64n - 1n) {
    throw new StoreError(status.OTHER, `malformed clock advance at line ${index}`);
  }
};

/// A transcript's lines as operation segments, class records set aside
/// (each with the number of operations before it) — what replay, seek
/// horizons and preamble profiles count. An older native recording's clock
/// records are set aside the same way, and spec 16's compat record (a
/// transcript's first line) is a line but not an operation. A repeat line
/// out of range, or naming more operations than precede it, is refused.
function segmentsOf(lines: readonly TranscriptLine[]): {
  segments: Segment[];
  pins: { before: number; pin: ClassRecord }[];
  clocks: { before: number; ticks: bigint }[];
  compat: { key?: string; units?: string[] };
} {
  const segments: Segment[] = [];
  const pins: { before: number; pin: ClassRecord }[] = [];
  const clocks: { before: number; ticks: bigint }[] = [];
  let compat: { key?: string; units?: string[] } = {};
  // The latest operations (expanded), as repeat lines name them.
  const recent: Operation[] = [];
  let operations = 0;
  const remember = (entry: Operation): void => {
    recent.push(entry);
    if (recent.length > MAX_REPEAT_PERIOD) recent.shift();
  };
  lines.forEach((line, index) => {
    if ((line.op as string) === "class") {
      pins.push({ before: operations, pin: line as ClassRecord });
    } else if ((line.op as string) === "clock") {
      // A clock record (spec 16): an older native recording's form of a
      // clock advance. Not an operation; a seek's profile adds it once the
      // operation after it is inside the horizon.
      const advance = (line as unknown as Record<string, unknown>)["advance_ns"];
      // A clock record must hold an advance.
      checkAdvance(advance ?? null, index);
      clocks.push({ before: operations, ticks: advanceTicks(advance) });
    } else if ((line.op as string) === "compat") {
      compat = compatOf(line, index);
    } else if (isRepeatLine(line)) {
      const repeat = repeatOf(line);
      if (repeat === undefined || repeat.period > recent.length) throw malformedRepeat(index);
      const cycle = recent.slice(recent.length - repeat.period);
      const segment: Segment = { line: index, cycle: cycle as TranscriptEntry[], count: repeat.count, repeat: true };
      const stamps = progressionOf(line);
      if (stamps !== undefined) segment.stamps = stamps;
      for (let j = Math.max(0, repeat.count - MAX_REPEAT_PERIOD); j < repeat.count; j += 1) {
        remember(operationAt(segment, j));
      }
      segments.push(segment);
      operations += repeat.count;
    } else {
      const entry = line as Operation;
      checkTurnLine(entry);
      checkAdvance((entry as TranscriptEntry).advance_ns, index);
      remember(entry);
      segments.push({ line: index, cycle: [entry as TranscriptEntry], count: 1 });
      operations += 1;
    }
  });
  return { segments, pins, clocks, compat };
}

/// Cut segments after `until` operations (inside a repeat line, if the
/// horizon falls there).
function cutSegments(segments: readonly Segment[], until: number): Segment[] {
  const cut: Segment[] = [];
  let operations = 0;
  for (const segment of segments) {
    if (operations >= until) break;
    const count = Math.min(segment.count, until - operations);
    cut.push(count === segment.count ? segment : { ...segment, count });
    operations += count;
  }
  return cut;
}

/**
 * A transcript's operations, its repeat lines expanded, each with the
 * line index it occupies (class records skipped) — the native
 * `transcript::operations`. Malformed repeat lines are refused at the
 * call; the expansion is lazy, so a hostile count costs only as many
 * operations as the caller takes (bound what you take from an untrusted
 * transcript).
 */
export function operations(
  lines: readonly TranscriptLine[],
): IterableIterator<{ line: number; entry: TranscriptEntry }> {
  const { segments } = segmentsOf(lines);
  return (function* () {
    for (const segment of segments) {
      for (let j = 0; j < segment.count; j += 1) {
        // Turn and turned lines (spec 16) are operations too.
        yield { line: segment.line, entry: operationAt(segment, j) as TranscriptEntry };
      }
    }
  })();
}

/// How many operations a transcript holds (every one a repeat line stands
/// for).
export function operationCount(lines: readonly TranscriptLine[]): number {
  return segmentsOf(lines).segments.reduce((sum, segment) => sum + segment.count, 0);
}

/// Where operation horizon `n` falls (the native `turn_around`): undefined
/// at a boundary of the Block's turns; inside a recorded turn (after its
/// turn line, before its turned line), the nearest boundaries — the
/// operation count before that turn line, and after its turned line
/// (undefined when the transcript ends inside the turn).
export function turnAround(lines: readonly TranscriptLine[], n: number): { before: number; after?: number } | undefined {
  let ops = 0;
  let open: number | undefined;
  for (const { entry } of operations(lines)) {
    const op = (entry as unknown as { op: string }).op;
    if (ops >= n && open === undefined) return undefined;
    if (op === "turn") open = ops;
    ops += 1;
    if (op === "turned") {
      if (open !== undefined && n > open && n < ops) return { before: open, after: ops };
      open = undefined;
    }
  }
  if (open !== undefined && n > open) return { before: open };
  return undefined;
}

/// Whether a seek or `until` to `at` in `unit` (undefined: the primary;
/// `time`: the clock from 0) is reached by the transcript (the native
/// `unit_horizon_in`'s refusals): a `conflict` naming where it got, when
/// it is not; `invalid_argument` for a unit its compat record does not
/// declare.
export function checkReachable(lines: readonly TranscriptLine[], unit: string | undefined, at: bigint): void {
  const conflict = (message: string): StoreError => new StoreError(status.CONFLICT, message, { kind: "conflict" });
  const named = unit === undefined ? `stamp ${at}` : `${unit} ${at}`;
  const units = transcriptUnits(lines);
  if (unit === "time") {
    // The clock at every operation, as a seek's fast-forward computes it;
    // reached at a boundary, or inside an idle stretch.
    let ticks = 0n;
    let open = false;
    let idle = false;
    for (const { entry } of operations(lines)) {
      const now = ticks * 1_000_000n;
      if (!open && (now >= at || (idle && at <= now + (naturalOf(entry.advance_ns) ?? 0n)))) return;
      ticks += preambleProfile([entry]).clockTicks;
      const op = (entry as unknown as { op: string }).op;
      if (op === "turn") [open, idle] = [true, false];
      else if (op === "turned") [open, idle] = [false, integerOf((entry as unknown as { result: unknown }).result) === 1];
    }
    const now = ticks * 1_000_000n;
    if (!open && now >= at) return;
    throw conflict(`cannot seek to time ${at}: the transcript's clock reaches ${now} and no point at ${at}`);
  }
  if (unit !== undefined && units !== undefined && !units.includes(unit)) {
    throw new StoreError(
      status.INVALID_ARGUMENT,
      `cannot seek to ${named}: the block declares no unit '${unit}' (its units: ${units.join(", ")})`,
      { kind: "invalid_argument" },
    );
  }
  if (at === 0n) return;
  const primary = units?.[0];
  let now = 0n;
  for (const { entry } of operations(lines)) {
    const stamp = stampOf(entry);
    if (stamp === undefined) continue;
    const counter = typeof stamp === "bigint" ? stamp : stamp[unit ?? primary ?? ""];
    if (counter === undefined) continue;
    if (counter >= at) return;
    if ((entry as unknown as { op: string }).op === "turned") now = counter;
  }
  throw conflict(`cannot seek to ${named}: the transcript reaches ${now} and no boundary at ${at}`);
}

/// The recorders' run detection (spec 12, *Repeated Operations*; the
/// native `RunEncoder`, decision for decision): for each operation as it is
/// recorded, whether it is its own line, starts a repeat line, or joins the
/// one in progress — from the operations recorded so far alone. Operations
/// compare by their tagged Value JSON (StructFS Value v1 equality: a float
/// is never an integer, -0.0 is not 0.0, bytes are not an array). A run of
/// period `k` starts at the first operation with `streak[k-1] > k` (two
/// whole cycles written, the third begun), the smallest such `k`; it goes
/// on while operations equal the one `k` before, and ends at the first
/// that does not, at a class record, or at `RECORDED_REPEAT_LIMIT`
/// operations.
class RunEncoder {
  private readonly recent: (string | undefined)[] = [];
  private readonly streak: number[] = new Array<number>(MAX_REPEAT_PERIOD).fill(0);
  run: RepeatLine | undefined;
  /// The run's stamp progression so far (spec 16), and the stamp of the
  /// operation last decided, which a run begins its progression with.
  private stamps = new Stamps();
  private lastStamp: Stamp | undefined;

  /// Begin the repeat line a "start" called for: it stands for the
  /// operation just decided, and its progression starts at that stamp.
  begin(run: RepeatLine): void {
    this.run = run;
    this.stamps = new Stamps();
    this.stamps.take(this.lastStamp);
    this.writeStamps(run);
  }

  /// The run's `stamp`, once its progression has a first (one per unit
  /// for a Block with several).
  private writeStamps(run: RepeatLine): void {
    const value = this.stamps.value();
    if (value !== undefined) run.stamp = value;
  }

  /// Count `entry`: "join" (the run in progress grew), "start" (a new run
  /// of `period`), or "plain"; any run it ended has been dropped from
  /// `run` (the caller's line was already in place). Stamps are not
  /// identity (spec 16): a run holds them as a progression, and an
  /// operation off it is its own line.
  step(entry: Operation): { kind: "join" } | { kind: "plain" } | { kind: "start"; period: number } {
    const stamp = stampOf(entry);
    let key: string | undefined;
    try {
      key = encodeValueJson(identity(entry));
    } catch {
      key = undefined;
    }
    this.lastStamp = stamp;
    const len = this.recent.length;
    for (let k = 1; k <= MAX_REPEAT_PERIOD; k += 1) {
      const same = key !== undefined && k <= len && this.recent[len - k] === key;
      this.streak[k - 1] = same ? Math.min((this.streak[k - 1] as number) + 1, MAX_REPEAT_PERIOD + 1) : 0;
    }
    this.recent.push(key);
    if (this.recent.length > MAX_REPEAT_PERIOD) this.recent.shift();
    const run = this.run;
    if (run !== undefined && (this.streak[run.period - 1] as number) > 0 && !this.stamps.fits(stamp)) {
      // Off the progression: the operation is its own line.
      this.run = undefined;
      return { kind: "plain" };
    }
    if (run !== undefined && (this.streak[run.period - 1] as number) > 0) {
      this.stamps.take(stamp);
      this.writeStamps(run);
      run.count += 1;
      // A full repeat line is done (natively, written at once): the next
      // operation opens another.
      if (run.count >= RECORDED_REPEAT_LIMIT) this.run = undefined;
      return { kind: "join" };
    }
    this.run = undefined;
    for (let k = 1; k <= MAX_REPEAT_PERIOD; k += 1) {
      if ((this.streak[k - 1] as number) > k) return { kind: "start", period: k };
    }
    return { kind: "plain" };
  }
}

/**
 * How recorded lines are written: spec 12 interchange lines (the
 * committed fixtures' form: plain JSON, except that a line holding a byte
 * string is tagged, so the bytes replay as bytes) or tagged Value JSON
 * lines throughout (`fw --record`'s own form).
 */
export type LineFormat = "spec12" | "value-json";

/// Options for [`RecordingStore`].
export interface RecordingOptions {
  /// The namespace's meta lens: operations beneath a mount are classified
  /// by its descriptors, and each pin it learns becomes a class record
  /// ahead of the operation it served — as natively.
  lens?: MetaLens;
  /// Keep `effect` writes' payloads (`fw --record-effects`).
  recordEffects?: boolean;
  /// The line format (`spec12` by default).
  format?: LineFormat;
  /// The Block's stamp at the operation being recorded (spec 16, *Stamps
  /// on entries*): each entry carries it when it is defined.
  stamp?: () => Stamp | undefined;
  /// The virtual time the Block's clock advanced that no line records
  /// yet, in nanoseconds, taken (spec 16, *Clock advances*: a Seeded idle
  /// wait's advance): the next operation line carries it as `advance_ns`.
  advance?: () => bigint;
  /// Persist the recording as it grows (`RecordingStore.endSink`): each
  /// line once it is final, in `fw --record`'s own format (a tagged Value
  /// JSON document, no newline), in order — every line but a repeat line
  /// still growing, which goes once it ends or the recording does.
  sink?: (line: string) => void;
  /// The sink threw (its first error): it is given nothing more. The
  /// operation recording it is unaffected; the owner decides the run's fate.
  onSinkError?: (error: unknown) => void;
}

/// The kind label of any thrown error: a StoreError's own kind when it
/// carries one, else what its status denotes alone.
export const kindOf = (error: unknown): string =>
  error instanceof StoreError
    ? (error.detail.kind ?? labelOfStatus(error.code))
    : "other";

const toTranscriptError = (error: unknown): TranscriptError => {
  const message = error instanceof Error ? error.message : String(error);
  const failed: TranscriptError = { kind: kindOf(error), message };
  if (error instanceof StoreError) {
    const { path, component, position, codec } = error.detail;
    if (path !== undefined) failed.path = path;
    if (component !== undefined) failed.component = component;
    if (position !== undefined) failed.position = position;
    if (codec !== undefined) failed.codec = codec;
  }
  return failed;
};

const toStoreError = (failed: TranscriptError): StoreError => {
  const code = statusOf(failed.kind, failed.codec?.kind);
  // Typed errors carry their path where the message would be empty
  // (the native runtime renders NotFound that way).
  const message =
    failed.message !== "" ? failed.message : (failed.path ?? failed.kind);
  // Keep the kind (and its detail) so a re-recording writes the same
  // entry; a kind this host does not know replays as `other`.
  const detail: ErrorDetail = {
    kind: knownLabel(failed.kind) ? failed.kind : "other",
  };
  if (failed.path !== undefined) detail.path = failed.path;
  if (failed.component !== undefined) detail.component = failed.component;
  if (failed.position !== undefined) detail.position = failed.position;
  if (failed.codec !== undefined) detail.codec = failed.codec;
  return new StoreError(code, message, detail);
};

/// The write-payload digest, over the Record envelope the native runtime
/// hashes (`{"parsed":<value>}` in canonical form). Every payload now has
/// one rendering on both hosts — floats keep their float-ness
/// (`JsonFloat`) and render as serde_json renders them, integers past 2^53
/// stay exact (`RawJson`), maps sort their keys — so every write carries a
/// digest the other host computes identically. (Still typed `| undefined`:
/// a reader must accept entries without one.)
export function digestOf(value: StoreValue): string | undefined {
  return fnv1a64Hex(`{"parsed":${canonicalText(value)}}`);
}

/**
 * Serialize entries to the JSONL the native runtime reads and writes,
 * in canonical form (`canonicalText`): every object's keys sorted as the
 * native BTreeMap sorts them — the entry's own (`answer`, `op`, `path`,
 * `wrote`), the failed error's, and those of any map inside a found
 * value — with RawJson spliced verbatim. A recording made here is
 * byte-identical to one the native host makes of the same answers.
 *
 * In `spec12` form a line holding a byte string anywhere is written as a
 * tagged Value JSON line all the same: plain JSON would render the bytes
 * as an array of numbers, which a replay would read back as an array
 * (spec 12, *The Interop Format*). Every other line stays plain.
 */
export function toJsonl(entries: readonly TranscriptLine[], format: LineFormat = "spec12"): string {
  return entries
    .map((entry) =>
      format === "value-json" || holdsBytes(entry) ? encodeValueJson(entry) : canonicalText(entry),
    )
    .join("\n");
}

/** Whether a byte string appears anywhere in `value`. */
export function holdsBytes(value: unknown): boolean {
  if (value instanceof Uint8Array) return true;
  if (value === null || typeof value !== "object") return false;
  if (value instanceof RawJson || value instanceof JsonFloat) return false;
  return Object.values(value as Record<string, unknown>).some(holdsBytes);
}

/**
 * Parse JSONL entries, preserving what JSON.parse would lose: a float
 * stays a float (`1.0` → `JsonFloat`, which renders back as `1.0`), and an
 * integer JSON.parse would round (beyond 2^53) stays exact as RawJson —
 * anywhere in a line.
 */
export function fromJsonl(text: string): TranscriptEntry[] {
  const entries: TranscriptEntry[] = [];
  for (const [index, line] of text.split("\n").entries()) {
    if (line.trim() === "") continue;
    let entry: TranscriptEntry;
    if (isTaggedLine(line)) {
      // `fw --record`'s own form: a tagged Value document per line, byte
      // strings and number kinds exact.
      try {
        entry = decodeValueJson(line) as TranscriptEntry;
      } catch (error) {
        throw new Error(
          `transcript line ${index + 1} is not a tagged entry: ${error instanceof Error ? error.message : String(error)}`,
        );
      }
      entries.push(entry);
      continue;
    }
    try {
      entry = JSON.parse(line, function (_key, value: unknown, context?: { source?: string }) {
        if (typeof value !== "number" || context?.source === undefined) {
          return value;
        }
        if (/[.eE]/.test(context.source)) return new JsonFloat(value);
        if (!Number.isSafeInteger(value) || context.source !== String(value)) {
          return new RawJson(context.source);
        }
        return value;
      }) as TranscriptEntry;
    } catch (error) {
      throw new Error(
        `transcript line ${index + 1} is not a JSON entry: ${String(error)}`,
      );
    }
    entries.push(entry);
  }
  return entries;
}

/**
 * Execute live, keeping every boundary answer — refusals included.
 * A store wrapper: same interface in, transcript out.
 */
export class RecordingStore implements HostStore {
  /// Every line: operations, the class records before them (which, as
  /// `fromJsonl` reads them, are lines with `op: "class"`), and repeat
  /// lines (`op: "repeat"`; the one in progress grows in place).
  readonly entries: TranscriptEntry[] = [];
  private readonly inner: HostStore;
  private readonly lens: MetaLens | undefined;
  private readonly recordEffects: boolean;
  private readonly format: LineFormat;
  private readonly encoder = new RunEncoder();
  private last: number | undefined;
  private readonly stamp: (() => Stamp | undefined) | undefined;
  /// The operations recorded (every one a repeat line stands for): a
  /// checkpoint's `cursor` (spec 16).
  operations = 0;

  constructor(inner: HostStore, options: RecordingOptions = {}) {
    this.inner = inner;
    this.lens = options.lens;
    this.recordEffects = options.recordEffects ?? false;
    this.format = options.format ?? "spec12";
    this.stamp = options.stamp;
    this.advance = options.advance;
    this.sink = options.sink;
    this.onSinkError = options.onSinkError;
  }

  private readonly advance: (() => bigint) | undefined;
  private sink: ((line: string) => void) | undefined;
  private readonly onSinkError: ((error: unknown) => void) | undefined;
  /// How many lines the sink has been given.
  private sunk = 0;
  /// What the sink threw, the first time it did: it is given nothing
  /// more, and the recording has stopped.
  sinkError: unknown = undefined;

  /// Give the sink the lines before `end`. A sink that throws stops the
  /// recording, as natively a failed append poisons its recorder (spec
  /// 12, *Recording*: "the operation that needed the line fails, and so
  /// does every later one"): its first error is kept, the in-memory
  /// recording is cut back to the lines the sink took (the transcript
  /// natively written), nothing more is recorded, and `onSinkError` is
  /// told. Never throws: the operation recording the line fails in
  /// `check`.
  private give(end: number): void {
    const sink = this.sink;
    if (sink === undefined) return;
    try {
      while (this.sunk < end) {
        sink(encodeValueJson(this.entries[this.sunk] as TranscriptEntry));
        this.sunk += 1;
      }
    } catch (error) {
      this.sink = undefined;
      this.sinkError = error;
      this.entries.length = this.sunk;
      this.encoder.run = undefined;
      this.last = undefined;
      try {
        this.onSinkError?.(error);
      } catch {
        // Told once; its own failure changes nothing.
      }
    }
  }

  /// The recording stopped (its sink failed): every recorded operation
  /// fails from then on, with the sink's error.
  private check(): void {
    if (this.sinkError === undefined) return;
    const why = this.sinkError instanceof Error ? this.sinkError.message : String(this.sinkError);
    throw new StoreError(status.OTHER, `the transcript sink failed; recording stopped: ${why}`, { kind: "other" });
  }

  /// Give the sink every line that is final: all but a repeat line still
  /// growing (the encoder's open run, always the last line).
  private drain(): void {
    if (this.sink === undefined) return;
    const open = this.encoder.run !== undefined && this.entries[this.entries.length - 1] === (this.encoder.run as unknown);
    this.give(open ? this.entries.length - 1 : this.entries.length);
  }

  /// The recording ends (its Block's run did): the sink is given every
  /// line not yet given — a repeat line still growing included — and no
  /// more. Never throws.
  endSink(): void {
    this.give(this.entries.length);
    this.sink = undefined;
  }

  /// Write the compat record (spec 16, *The replay key*): the first line
  /// of a recording whose artifact declares a replay key `key`, or several
  /// `units` (in index order). Not an operation.
  recordCompat(key: string | undefined, units?: readonly string[]): void {
    if (key === undefined && units === undefined) return;
    if (this.entries.length > 0) {
      throw new StoreError(status.OTHER, "the compat record must be a transcript's first line");
    }
    this.entries.push(compatRecord(key, units) as unknown as TranscriptEntry);
    this.drain();
  }

  /// Append a turn line (spec 16, *Turn lines*): the budget, the limits
  /// (by unit; none for most turns) and `woke` of the turn about to run.
  /// Its line index.
  recordTurn(budget: bigint, woke: unknown, limits: Readonly<Record<string, bigint>> = {}): number {
    this.last = undefined;
    this.push(turnLine(budget, limits, woke));
    return this.last as unknown as number;
  }

  /// Append a turned line: the turn's result, and its stamp. Its line
  /// index.
  recordTurned(result: number, stamp: Stamp | undefined): number {
    this.last = undefined;
    this.push(turnedLine(result, stamp));
    return this.last as unknown as number;
  }

  /// `entry` carrying the Block's current stamp, when it has one.
  private stamped(entry: TranscriptEntry): TranscriptEntry {
    const stamp = this.stamp?.();
    if (stamp !== undefined) entry.stamp = stampValue(stamp);
    return entry;
  }

  /// The index the next line will occupy.
  position(): number {
    return this.entries.length;
  }

  /// The line the most recent operation occupies — what its session-log
  /// entry links to (a repeat line, for every operation it stands for);
  /// undefined for an operation outside the recording (an observation).
  linked(): number | undefined {
    return this.last;
  }

  /// Record one operation's line, or count it into a repeat line.
  private push(entry: Operation): void {
    // A stopped recording records nothing more.
    if (this.sinkError !== undefined) return;
    this.operations += 1;
    // The clock advance since the last line, if any, rides on this one
    // (part of its identity), as natively.
    const advance = this.advance?.() ?? 0n;
    if (advance > 0n) (entry as TranscriptEntry).advance_ns = u64Value(advance);
    const step = this.encoder.step(entry);
    if (step.kind === "join") {
      this.last = this.entries.length - 1;
      return;
    }
    if (step.kind === "start") {
      const run: RepeatLine = { op: "repeat", period: step.period, count: 1 };
      this.encoder.begin(run);
      this.entries.push(run as unknown as TranscriptEntry);
    } else {
      this.entries.push(entry as TranscriptEntry);
    }
    this.last = this.entries.length - 1;
    this.drain();
  }

  jsonl(): string {
    return this.entries.length === 0 ? "" : `${toJsonl(this.entries, this.format)}\n`;
  }

  /// The class governing an operation on `path` (spec 12): the `/iso`
  /// defaults, or a mount's pinned descriptor — learned now, before the
  /// operation, as natively.
  private classify(path: string): Class | undefined {
    if (this.lens !== undefined) return this.lens.classOf(path);
    return path === "iso" || path.startsWith("iso/") ? isoClass(path.split("/").slice(1)) : undefined;
  }

  /// Write the pins learned since the last operation (its own, and an
  /// arm's watchability check's) ahead of its entry.
  private flushPins(): void {
    if (this.lens === undefined) return;
    const pins: TranscriptLine[] = this.lens.takePending();
    if (pins.length === 0 || this.sinkError !== undefined) return;
    // A class record ends the repeat line in progress.
    this.encoder.run = undefined;
    this.entries.push(...(pins as TranscriptEntry[]));
    this.drain();
  }

  read(path: string): StoreValue | undefined {
    this.last = undefined;
    if (this.classify(path) === "observation") {
      // Outside the recording: served live, recorded or replayed.
      this.flushPins();
      return this.inner.read(path);
    }
    let value: StoreValue | undefined;
    try {
      value = this.inner.read(path);
    } catch (error) {
      this.flushPins();
      this.push(this.stamped({
        op: "read",
        path,
        answer: { failed: toTranscriptError(error) },
      }));
      this.check();
      throw error;
    }
    this.flushPins();
    this.push(this.stamped({
      op: "read",
      path,
      answer:
        value === undefined
          ? "absent"
          : { found: { parsed: value } },
    }));
    // Recorded, or the operation fails (spec 12: a failed append).
    this.check();
    return value;
  }

  write(path: string, value: StoreValue): string {
    this.last = undefined;
    const cls = this.classify(path);
    if (cls === "observation") {
      this.flushPins();
      return this.inner.write(path, value);
    }
    const wrote = digestOf(value);
    const keep = (entry: TranscriptEntry): TranscriptEntry => {
      if (wrote !== undefined) entry.wrote = wrote;
      if (cls === "effect" && this.recordEffects) entry.payload = { parsed: value };
      return this.stamped(entry);
    };
    let resultPath: string;
    try {
      resultPath = this.inner.write(path, value);
    } catch (error) {
      this.flushPins();
      this.push(keep({ op: "write", path, answer: { failed: toTranscriptError(error) } }));
      this.check();
      throw error;
    }
    this.flushPins();
    this.push(keep({ op: "write", path, answer: { wrote: resultPath } }));
    // Recorded, or the operation fails (spec 12: a failed append).
    this.check();
    return resultPath;
  }

  /// Record a refusal that happened before the store saw the operation
  /// (a payload the boundary decoder rejected): the refusal is the
  /// answer, and there is no payload to digest. A stopped recording's
  /// error replaces it.
  recordRefusal(op: "read" | "write", path: string, error: unknown): void {
    this.push(this.stamped({ op, path, answer: { failed: toTranscriptError(error) } }));
    this.check();
  }
}

/// What a seek's replayed prefix consumed from the seeded sources —
/// what the live sources must be fast-forwarded past before handoff so
/// the continuation draws exactly what a straight run would have.
export interface PreambleProfile {
  /// splitmix64 words the prefix drew from `iso/random` — exact past 2^53,
  /// saturating like the native u64 count.
  entropyWords: bigint;
  /// Virtual-clock ticks (1ms each) the prefix consumed from `iso/time` —
  /// exact past 2^53 (a long virtual wait), saturating like the native
  /// u64 count.
  clockTicks: bigint;
}

const U64_MAX = 2n ** 64n - 1n;
const MAX_ENTROPY_BYTES = 1 << 20;

/**
 * The native runtime's preamble rules, over the (truncated) prefix:
 * each read answered `found` of `iso/random/uuid` draws 2 words,
 * `iso/random/int` 1, `iso/random/bytes/{n}` ceil(n/8);
 * `iso/time/now`, `now_unix_ns` and `monotonic` consume 1 tick, and
 * `iso/time/after/{ms}` consumes `ms` ticks. Refusals and absences
 * consumed nothing. A line's `advance_ns` (and an older recording's clock
 * record) adds its ticks, rounded up, as natively.
 */
export function preambleProfile(
  entries: readonly TranscriptLine[],
  until = Infinity,
): PreambleProfile {
  const profile: PreambleProfile = { entropyWords: 0n, clockTicks: 0n };
  // Each answer counts at most what a found answer can have consumed
  // (1 MiB of entropy, a MAX_AFTER_MS wait) — the native bounds — so a
  // hostile transcript cannot overflow the count (and the fast-forward is
  // a jump, so no count makes it spin). A number that does not parse
  // counts nothing. The prefix is `until` operations (a repeat line's
  // cycle entry answering every `period`th of its operations).
  const tick = (by: bigint): void => {
    const sum = profile.clockTicks + by;
    profile.clockTicks = sum > U64_MAX ? U64_MAX : sum;
  };
  // Exact, and saturating like the native u64 count.
  const draw = (by: bigint): void => {
    const sum = profile.entropyWords + by;
    profile.entropyWords = sum > U64_MAX ? U64_MAX : sum;
  };
  const answered: { entry: TranscriptEntry; times: number }[] = [];
  const { segments, clocks } = segmentsOf(entries);
  for (const { cycle, count } of cutSegments(segments, until)) {
    cycle.forEach((entry, r) => {
      const times = Math.floor(count / cycle.length) + (r < count % cycle.length ? 1 : 0);
      if (times > 0) answered.push({ entry, times });
    });
  }
  // The clock advances no operation accounts for (spec 16, *Clock
  // advances*): an older recording's clock records before the horizon...
  for (const { before, ticks } of clocks) if (before < until) tick(ticks);
  for (const { entry, times } of answered) {
    // ...and the advance each operation line carries, once per answer.
    tick(advanceTicks(entry.advance_ns) * BigInt(times));
    if (entry.op !== "read") continue;
    if (typeof entry.answer !== "object" || !("found" in entry.answer)) {
      continue;
    }
    const [root, section, leaf, argument, ...rest] = entry.path.split("/");
    if (root !== "iso" || rest.length > 0) continue;
    const count =
      argument !== undefined && /^\d+$/.test(argument) && BigInt(argument) <= U64_MAX
        ? BigInt(argument)
        : argument === undefined
          ? undefined
          : 0n;
    if (section === "random") {
      if (argument === undefined && leaf === "uuid") draw(2n * BigInt(times));
      else if (argument === undefined && leaf === "int") draw(BigInt(times));
      else if (leaf === "bytes" && count !== undefined) {
        const n = count > BigInt(MAX_ENTROPY_BYTES) ? MAX_ENTROPY_BYTES : Number(count);
        draw(BigInt(Math.ceil(n / 8)) * BigInt(times));
      }
    } else if (section === "time") {
      if (
        argument === undefined &&
        (leaf === "now" || leaf === "now_unix_ns" || leaf === "monotonic")
      ) {
        tick(BigInt(times));
      } else if (leaf === "after" && count !== undefined) {
        tick((count > MAX_AFTER_MS ? MAX_AFTER_MS : count) * BigInt(times));
      }
    }
  }
  return profile;
}

/// A point in one of a Block's units (spec 16, *Seek to a unit*, *In any
/// unit*): `unit` names it (undefined: the primary; `"time"`: the
/// runtime's clock), `at` the counter there.
export interface UnitPoint {
  unit?: string;
  at: bigint;
}

/// The point as a message names it.
export const describePoint = (point: UnitPoint): string =>
  point.unit === undefined ? `stamp ${point.at}` : `${point.unit} ${point.at}`;

/// Options for [`ReplayingStore`]: a seek replays only `until` entries
/// (default: all of them) and then hands off to the `live` store
/// instead of failing — the block wakes at an arbitrary recorded state
/// and keeps running (spec 12 seek).
export interface ReplayOptions {
  until?: number;
  live?: HostStore;
  /// A seek: the paths of resumable mounts, whose writes the prefix may
  /// hold (they are shown the prefix and reconcile at the handoff).
  resumable?: (path: string) => boolean;
  /// Told of every operation the replay answers (what a resumable mount
  /// and the prefix's watches are shown).
  witness?: (replayed: Replayed) => void;
  /// Run once, before a seek's first live operation.
  onHandoff?: () => void;
  /// The namespace's meta lens: the transcript's class records are
  /// adopted into it (up to the horizon).
  lens?: MetaLens;
  /// Whether the block's shutdown has been requested: then a transcript
  /// that runs out is the recorded run's end — the operation is cancelled,
  /// nothing diverged (spec 12).
  shuttingDown?: () => boolean;
  /// Told each acknowledged write the replay answers whose payload the
  /// recording kept (`recordEffects`): the effect, for a viewer to show.
  onEffect?: (path: string, payload: unknown) => void;
  /// The Block's live stamp at each operation (spec 16): compared with a
  /// recorded entry's stamp when both are there, unit by unit.
  stamp?: () => Stamp | undefined;
  /// A seek to a unit (spec 16, *Seek to a unit*, *In any unit*), with
  /// `live`: the transcript is kept whole until the turn driver lands at
  /// the first stopping point at which the Block's counter in `unit`
  /// (undefined: the primary, `turn_stamp`, landing where it equals `at`;
  /// `time`: its virtual clock) is at least `at` (`land`), then hands off.
  /// Not with `until`.
  unit?: UnitPoint & { pause?: boolean };
  /// A restore that continues in replay (spec 16, *Restoring*): the first
  /// `from` operations are the checkpoint's state, passed over (their
  /// class records kept); the replay answers from the next one.
  from?: number;
  /// With `from`: the virtual-clock ticks the checkpoint held pending
  /// (`sources.advance_ns`), already in the restored clock, which the
  /// first replayed line carries too (counted once).
  credit?: bigint;
}

/// `segments` past their first `n` operations (a repeat line cut inside
/// keeps its cycle, its count what is left).
function dropOperations(segments: readonly Segment[], n: number): Segment[] {
  const kept: Segment[] = [];
  let left = n;
  for (const segment of segments) {
    if (left >= segment.count) {
      left -= segment.count;
      continue;
    }
    kept.push(left === 0 ? segment : { ...segment, count: segment.count - left });
    left = 0;
  }
  return kept;
}

/**
 * Answer every operation from the transcript. The inner store does
 * not exist: the transcript is the world, and a question the recorded
 * run never asked — or a write with different data — is divergence,
 * reported loudly with the entry index. A divergence fails the run, not
 * just the operation (spec 12): from the first one every later operation
 * fails with the same error, and `divergence()` holds it for the run's
 * verdict. With `live` set, exhausting the (possibly truncated)
 * transcript hands off to live execution instead.
 */
export class ReplayingStore implements HostStore {
  /// Operations consumed, and where: the segment, and how many of its
  /// operations.
  private consumed = 0;
  private segment = 0;
  private within = 0;
  /// The line the most recent operation consumed, if it consumed one.
  private last: number | undefined;
  /// The line of the last operation the replay had — what running out
  /// reports.
  private lastConsumed: number | undefined;
  private diverged: string | undefined;
  private readonly shuttingDown: (() => boolean) | undefined;
  private readonly onEffect: ReplayOptions["onEffect"];
  /// The operations, as single entries and repeat lines, each at its line
  /// index in the transcript, as natively: class records and repeat lines
  /// occupy lines too, so indexes reported and linked are lines.
  private segments: readonly Segment[];
  private total: number;
  private readonly live: HostStore | undefined;
  private readonly witness: ReplayOptions["witness"];
  private readonly onHandoff: ReplayOptions["onHandoff"];
  private handed = false;
  /// Spec 16: the live stamp source, the transcript's replay key (its
  /// compat record), the whole transcript (what a unit seek's landing
  /// profiles), a unit seek not yet landed, and how its prefix is judged.
  private readonly stamp: (() => Stamp | undefined) | undefined;
  private readonly compat: { key?: string; units?: string[] };
  private readonly lines: readonly TranscriptLine[];
  private unit: (UnitPoint & { pause: boolean }) | undefined;
  private readonly resumable: (path: string) => boolean;
  /// A restore's cursor: the operations passed over, the checkpoint's
  /// state; and the clock ticks its checkpoint held pending.
  private readonly from: number;
  private readonly credit: bigint;

  constructor(entries: readonly TranscriptLine[], options: ReplayOptions = {}) {
    // Class records (`op: "class"`, spec 12) pin descriptors for wired
    // mounts: they are adopted into the lens (so a seek's handoff judges
    // re-armed watches by what was recorded) and skipped as operations (a
    // seek's `until` counts operations — every one a repeat line stands
    // for), but they are lines of the log.
    const until = options.until ?? Infinity;
    const { segments, pins, compat } = segmentsOf(entries);
    this.lines = entries;
    this.compat = compat;
    this.stamp = options.stamp;
    this.resumable = options.resumable ?? (() => false);
    if (options.unit !== undefined) {
      if (options.live === undefined || options.until !== undefined) {
        throw new StoreError(status.INVALID_ARGUMENT, "a seek to a unit hands off live, and has no operation horizon");
      }
      const { unit, at, pause } = options.unit;
      this.unit = unit === undefined ? { at, pause: pause ?? false } : { unit, at, pause: pause ?? false };
    }
    this.segments = cutSegments(segments, until);
    this.total = this.segments.reduce((sum, segment) => sum + segment.count, 0);
    // A horizon past the transcript's end names a state the recording does
    // not hold: refused, never handed off early (as natively).
    if (options.until !== undefined && this.total < options.until) {
      throw new StoreError(
        status.CONFLICT,
        `cannot seek to operation ${options.until}: the transcript holds only ` +
          `${this.total} operations`,
        { kind: "conflict" },
      );
    }
    for (const { before, pin } of pins) if (before < until) options.lens?.adopt(pin);
    this.from = options.from ?? 0;
    this.credit = options.credit ?? 0n;
    if (options.from !== undefined) this.passOver(options.from);
    this.live = options.live;
    this.witness = options.witness;
    this.onHandoff = options.onHandoff;
    this.shuttingDown = options.shuttingDown;
    this.onEffect = options.onEffect;
    if (this.live !== undefined && this.unit === undefined) {
      // A seek's prefix must be reconstructible: an effect into a
      // non-iso target was suppressed during replay, and a live world
      // missing the block's own effects is refused up front — unless the
      // target is a resumable mount, shown the prefix and reconciled at
      // the handoff (spec 12, *Seek*; the network: net-resume.ts). A seek
      // to a unit finds its prefix online, so judges it at its landing.
      const write = this.peerWrite(dropOperations(this.segments, this.from));
      if (write !== undefined && options.from !== undefined) {
        // A restore's `until`: the restore write succeeded, and the Block
        // fails when its transcript is first read (spec 16, *Restoring*).
        this.refusal = new StoreError(
          status.CONFLICT,
          `cannot replay to the restore's until past entry ${write.line}: the prefix writes to ` +
            `'${write.path}', an effect the live world will not hold`,
          { kind: "conflict" },
        );
      } else if (write !== undefined) {
        throw new StoreError(
          status.CONFLICT,
          `cannot seek past entry ${write.line}: the prefix writes to ` +
            `'${write.path}', an effect the live world ` +
            `will not hold — seek before it, or replay the whole run`,
        );
      }
    }
  }

  /// A restore's `until` whose prefix holds a peer write: the Block's
  /// first replayed operation fails with it.
  private refusal: StoreError | undefined;

  /// Pass over the first `count` operations, unanswered: a restored
  /// Block's checkpoint holds the state they made. A transcript holding
  /// fewer is `conflict`.
  private passOver(count: number): void {
    if (count > this.total) {
      throw new StoreError(
        status.CONFLICT,
        `cannot continue the transcript from operation ${count}: it holds only ${this.total} operations`,
        { kind: "conflict" },
      );
    }
    let left = count;
    while (left > 0) {
      const segment = this.segments[this.segment] as Segment;
      const take = Math.min(left, segment.count - this.within);
      left -= take;
      this.consumed += take;
      this.within += take;
      this.lastConsumed = segment.line;
      if (this.within >= segment.count) {
        this.segment += 1;
        this.within = 0;
      }
    }
  }

  /// The first write in `segments` into a non-iso target that is not a
  /// resumable mount: an effect a seek's live world will not hold.
  private peerWrite(segments: readonly Segment[]): { line: number; path: string } | undefined {
    for (const { line, cycle } of segments) {
      for (const entry of cycle) {
        if (entry.op === "write" && !entry.path.startsWith("iso/") && !this.resumable(entry.path)) {
          return { line, path: entry.path };
        }
      }
    }
    return undefined;
  }

  /// Whether the seek reached its horizon and operations now run live. A
  /// seek to a unit reaches it only by landing.
  handedOff(): boolean {
    return this.live !== undefined && this.unit === undefined && this.consumed >= this.total;
  }

  /// Operations the replay has not consumed — a replayed run that exits
  /// with operations remaining stopped short of the recorded one.
  remaining(): number {
    return this.total - this.consumed;
  }

  /// The line the next operation will consume (past the end, the line
  /// after the last operation).
  position(): number {
    const segments = this.segments;
    return segments[this.segment]?.line ?? (segments[segments.length - 1]?.line ?? -1) + 1;
  }

  /// The line the most recent operation consumed — what its session-log
  /// entry links to (a repeat line, for every operation it stands for);
  /// undefined when it consumed none (the transcript had run out).
  linked(): number | undefined {
    return this.last;
  }

  /// The run's first divergence, once it left its transcript: the run
  /// fails with it, whatever the block did with the error.
  divergence(): string | undefined {
    return this.diverged;
  }

  /// The run left its transcript: the first divergence stands, and every
  /// operation from here on fails with it.
  private diverge(message: string): StoreError {
    this.diverged ??= message;
    return new StoreError(status.CONFLICT, this.diverged, { kind: "conflict" });
  }

  /// Take the next recorded operation for a run that asked `asked`: its
  /// line, and the operation (a repeat line's restamped from its
  /// progression). A sticky divergence, or running out, throws.
  private take(asked: string): { index: number; entry: Operation } {
    this.last = undefined;
    if (this.refusal !== undefined) throw this.refusal;
    if (this.diverged !== undefined) {
      throw new StoreError(status.CONFLICT, this.diverged, { kind: "conflict" });
    }
    const segment = this.segments[this.segment];
    if (segment === undefined) {
      // The recorded run was shut down here: a block asking on after a
      // shutdown was requested is answered as the live run would be —
      // cancelled, and nothing diverged.
      if (this.shuttingDown?.() === true) {
        throw new StoreError(
          status.CANCELLED,
          `${asked}: the replay's transcript ends at the shutdown`,
          { kind: "cancelled" },
        );
      }
      const last = this.lastConsumed;
      const after = last === undefined ? "before any entry" : `after entry ${last}`;
      throw this.diverge(
        `replay diverged: the transcript ran out ${after}, at ${asked} — the ` +
          `replayed run asked more of the world than the recorded one did`,
      );
    }
    // A repeat line answers its operations in turn, every one at its
    // line; it is consumed with the last of them.
    const entry = operationAt(segment, this.within);
    const index = segment.line;
    this.consumed += 1;
    this.within += 1;
    if (this.within >= segment.count) {
      this.segment += 1;
      this.within = 0;
    }
    this.last = index;
    this.lastConsumed = index;
    return { index, entry };
  }

  private next(op: "read" | "write", path: string): TranscriptEntry {
    const { index, entry } = this.take(`${op} ${path}`);
    if (entry.op !== op || entry.path !== path) {
      throw this.diverge(
        `replay diverged at entry ${index}: the transcript recorded ` +
          `${describe(entry)}, the run asked ${op} ${path} — the ` +
          `block was not a function of its inputs`,
      );
    }
    // Stamps are compared when both sides have one (spec 16), unit by
    // unit.
    const recorded = stampOf(entry);
    const live = this.stamp?.();
    if (recorded !== undefined && live !== undefined && !stampsEqual(recorded, live)) {
      throw this.diverge(
        `replay diverged at entry ${index}: ${op} ${path} came at stamp ${describeStamp(live)}, ` +
          `the recorded run's at stamp ${describeStamp(recorded)}`,
      );
    }
    return entry;
  }

  // === Spec 16: turns, the replay key, seeks to a unit ===

  /// The replay key the transcript's compat record declares.
  replayKey(): string | undefined {
    return this.compat.key;
  }

  /// The units the transcript's compat record declares, in index order
  /// (undefined: one unit).
  units(): string[] | undefined {
    return this.compat.units;
  }

  /// Whether no operation is left to answer.
  exhausted(): boolean {
    return this.segment >= this.segments.length;
  }

  /// The next turn line's budget and `woke`, and its line (spec 16,
  /// *Budgets are inputs*): `undefined` when the replay has no operation
  /// left — the recorded run (or a seek's prefix) ended at this boundary.
  replayTurn(): { budget: bigint; limits: Record<string, bigint>; woke: unknown; line: number } | undefined {
    // Exhausted, the run ends here — diverged or not (its verdict is its
    // divergence), as natively.
    if (this.exhausted()) return undefined;
    const { index, entry } = this.take("a turn");
    if (entry.op !== "turn") {
      throw this.diverge(
        `replay diverged at entry ${index}: the transcript recorded ${describe(entry)}, ` +
          `the run began a turn`,
      );
    }
    const budget = u64Of(entry.budget);
    const limits = limitsOf(entry);
    if (budget === undefined || limits === undefined) throw new StoreError(status.OTHER, "malformed turn line");
    return { budget, limits, woke: entry.woke, line: index };
  }

  /// Check a replayed turn's end against its turned line: a different
  /// result, or stamp (in any unit), is a divergence at that line. Its
  /// line.
  replayTurned(result: number, stamp: Stamp | undefined): number {
    const { index, entry } = this.take(`a turn's end (result ${result})`);
    if (entry.op !== "turned") {
      throw this.diverge(
        `replay diverged at entry ${index}: the transcript recorded ${describe(entry)}, ` +
          `the run's turn ended (result ${result})`,
      );
    }
    const recorded = stampOf(entry);
    if (recorded !== undefined && stamp !== undefined && !stampsEqual(recorded, stamp)) {
      throw this.diverge(
        `replay diverged at entry ${index}: the turn ended at stamp ${describeStamp(stamp)}, the recorded ` +
          `one at stamp ${describeStamp(recorded)}`,
      );
    }
    if (integerOf(entry.result) !== result) {
      throw this.diverge(
        `replay diverged at entry ${index}: the recorded turn returned ${canonicalText(entry.result)}, ` +
          `the replayed turn returned ${result}`,
      );
    }
    return index;
  }

  /// Whether this is a seek's prefix, which hands off to live execution.
  handsOff(): boolean {
    return this.live !== undefined;
  }

  /// Hand a seek off to live execution now (idempotent): the hand-off
  /// hook runs once.
  handOff(): void {
    this.liveStore();
  }

  /// The point a seek to a unit lands at, until it has landed.
  stampHorizon(): UnitPoint | undefined {
    if (this.unit === undefined) return undefined;
    const { unit, at } = this.unit;
    return unit === undefined ? { at } : { unit, at };
  }

  /// Whether a seek to a unit holds the Block at its landing point.
  pauses(): boolean {
    return this.unit?.pause === true;
  }

  /// A split turn returned `0` at its landing, the Block's counters
  /// `landing` there (spec 16, *Seek to a unit*): by split invariance it
  /// made every recorded operation of the turn stamped below the landing
  /// in any unit (counters never decrease and are current at every
  /// import), so the next recorded line must be stamped at or past it in
  /// every unit. One stamped below it is an operation the short turn
  /// skipped: the Block broke split invariance, and the seek diverges at
  /// that entry. Which side of the landing an operation stamped exactly
  /// there falls on is not checked: the stamps cannot say.
  checkSplit(landing: Stamp): void {
    const segment = this.segments[this.segment];
    if (segment === undefined) return;
    const next = operationAt(segment, this.within);
    const at = stampOf(next);
    if (next.op !== "turned" && at !== undefined && anyBelow(at, landing)) {
      throw this.diverge(
        `replay diverged at entry ${segment.line}: the turn split at stamp ${describeStamp(landing)} returned ` +
          `without ${describe(next)}, recorded at stamp ${describeStamp(at)} — the block broke split invariance`,
      );
    }
  }

  /// The stamp the recorded turn now being replayed ended at, from its
  /// turned line (undefined: the recording ends, or traps, before it
  /// returned): what a seek in another unit reads to know whether the turn
  /// reaches its point (spec 16, *In any unit*, rule 3).
  recordedTurnEnd(): Stamp | undefined {
    for (let i = this.segment; i < this.segments.length; i += 1) {
      const segment = this.segments[i] as Segment;
      const start = i === this.segment ? this.within : 0;
      // A repeat line's cycle holds any turned line within a period.
      const end = Math.min(segment.count, start + segment.cycle.length);
      for (let j = start; j < end; j += 1) {
        const op = operationAt(segment, j);
        if (op.op === "turned") return stampOf(op);
        if (op.op === "turn") return undefined;
      }
    }
    return undefined;
  }

  /// The virtual-clock ticks the operations replayed so far stand for
  /// (their advances, clock reads and virtual waits, and an older
  /// recording's clock records): where a seek's fast-forward would put the
  /// clock now (spec 16, *The `time` unit*).
  replayedTicks(): bigint {
    return this.forwardSince().clockTicks;
  }

  /// What the operations replayed past `from` (a restore's cursor) drew
  /// from the seeded sources: the fast-forward a landing makes. A
  /// restore's clock already holds the advance its checkpoint held
  /// pending (`credit` ticks), which the first replayed line carries too:
  /// it counts once (spec 16, *Restoring*).
  forwardSince(): PreambleProfile {
    const to = this.profileTo(this.consumed);
    const at = this.fromProfile();
    const less = (a: bigint, b: bigint): bigint => (a > b ? a - b : 0n);
    return {
      entropyWords: less(to.entropyWords, at.entropyWords),
      clockTicks: this.consumed > this.from ? less(less(to.clockTicks, at.clockTicks), this.credit) : 0n,
    };
  }

  /// The profile of the first `from` operations (a restore's cursor),
  /// once.
  private fromAt: PreambleProfile | undefined;
  private fromProfile(): PreambleProfile {
    this.fromAt ??= this.from === 0 ? { entropyWords: 0n, clockTicks: 0n } : preambleProfile(this.lines, this.from);
    return this.fromAt;
  }

  /// The profile of the first `n` operations (`preambleProfile`), kept
  /// as the replay goes: each call extends the last by the operations
  /// consumed since, so a replay profiles its transcript once in all.
  private running:
    | { n: number; profile: PreambleProfile; segment: number; within: number; clock: number }
    | undefined;
  private profileTo(n: number): PreambleProfile {
    const { segments, clocks } = (this.all ??= segmentsOf(this.lines));
    let at = this.running;
    if (at === undefined || at.n > n) {
      at = { n: 0, profile: { entropyWords: 0n, clockTicks: 0n }, segment: 0, within: 0, clock: 0 };
    }
    const profile = { ...at.profile };
    while (at.n < n) {
      const segment = segments[at.segment];
      if (segment === undefined) break;
      const one = preambleProfile([operationAt(segment, at.within) as TranscriptLine]);
      profile.entropyWords += one.entropyWords;
      profile.clockTicks += one.clockTicks;
      at.n += 1;
      at.within += 1;
      if (at.within >= segment.count) {
        at.segment += 1;
        at.within = 0;
      }
    }
    // An older recording's clock records before the horizon.
    while (at.clock < clocks.length && (clocks[at.clock] as { before: number }).before < n) {
      profile.clockTicks += (clocks[at.clock] as { ticks: bigint }).ticks;
      at.clock += 1;
    }
    at.profile = profile;
    this.running = at;
    return profile;
  }
  private all: ReturnType<typeof segmentsOf> | undefined;

  /// The operations consumed (from the transcript's start, a restore's
  /// passed-over prefix included).
  consumedOperations(): number {
    return this.consumed;
  }

  /// The clock advance the next recorded operation line carries, in
  /// nanoseconds (0 without one, or with no line left).
  nextAdvanceNs(): bigint {
    const segment = this.segments[this.segment];
    if (segment === undefined) return 0n;
    const advance = naturalOf((operationAt(segment, this.within) as TranscriptEntry).advance_ns) ?? 0n;
    // A restore's clock holds the advance its checkpoint held pending,
    // which the replayed lines carry again: the part of that credit the
    // replay has not absorbed yet is no part of what is ahead (as natively,
    // `Namespace::next_advance_ns`).
    let replayed = 0n;
    if (this.credit > 0n && this.consumed > this.from) {
      const to = this.profileTo(this.consumed).clockTicks;
      const at = this.fromProfile().clockTicks;
      replayed = to > at ? to - at : 0n;
    }
    const unabsorbed = this.credit > replayed ? (this.credit - replayed) * 1_000_000n : 0n;
    return advance > unabsorbed ? advance - unabsorbed : 0n;
  }

  /// A seek to a unit reached its landing point: the rest of the
  /// transcript is dropped, so the next operation hands off, and what the
  /// prefix consumed is answered (to fast-forward seeded sources). A prefix
  /// that wrote to a wired target other than a resumable mount is refused.
  land(): PreambleProfile {
    const consumed = this.consumed;
    const prefix = cutSegments(segmentsOf(this.lines).segments, consumed);
    const write = this.peerWrite(dropOperations(prefix, this.from));
    if (write !== undefined) {
      throw new StoreError(
        status.CONFLICT,
        `cannot land the seek past entry ${write.line}: the prefix writes to '${write.path}', ` +
          `an effect the live world will not hold`,
        { kind: "conflict" },
      );
    }
    this.unit = undefined;
    this.segments = prefix;
    this.segment = prefix.length;
    this.within = 0;
    this.total = consumed;
    return preambleProfile(this.lines, consumed);
  }

  /// Before the first live operation of a seek: the hand-off hook runs
  /// once (resumable mounts reconcile, the prefix's watches re-arm).
  private liveStore(): HostStore {
    if (!this.handed) {
      this.handed = true;
      this.onHandoff?.();
    }
    return this.live as HostStore;
  }

  read(path: string): StoreValue | undefined {
    if (this.handedOff()) return this.liveStore().read(path);
    let found: StoreValue | undefined;
    try {
      found = this.replayRead(path);
    } catch (error) {
      this.witness?.({ op: "read", path });
      throw error;
    }
    this.witness?.(found === undefined ? { op: "read", path } : { op: "read", path, found });
    return found;
  }

  private replayRead(path: string): StoreValue | undefined {
    const { answer } = this.next("read", path);
    if (answer === "absent") return undefined;
    if ("found" in answer) {
      const repr = answer.found;
      if ("parsed" in repr) return repr.parsed;
      const { bytes, format } = repr.raw;
      if (format === "json" || format === "JSON") {
        return new RawJson(new TextDecoder().decode(new Uint8Array(bytes)));
      }
      throw new StoreError(
        status.OTHER,
        `the transcript holds raw ${String(format)} bytes this host cannot serve`,
      );
    }
    if ("failed" in answer) throw toStoreError(answer.failed);
    throw this.diverge(
      `replay diverged: the transcript holds a write acknowledgement where the run read ${path}`,
    );
  }

  write(path: string, value: StoreValue): string {
    if (this.handedOff()) return this.liveStore().write(path, value);
    let written: string;
    try {
      written = this.replayWrite(path, value);
    } catch (error) {
      this.witness?.({ op: "write", path, data: value });
      throw error;
    }
    this.witness?.({ op: "write", path, data: value, written });
    return written;
  }

  private replayWrite(path: string, value: StoreValue): string {
    const entry = this.next("write", path);
    const actual = digestOf(value);
    if (entry.wrote !== undefined && actual !== undefined && entry.wrote !== actual) {
      throw this.diverge(
        `replay diverged at write ${path}: the run wrote different data ` +
          `than the recorded run did (digest ${actual}, recorded ${entry.wrote})`,
      );
    }
    const { answer } = entry;
    if (typeof answer === "object" && "wrote" in answer) {
      // An effect the recording kept: shown to whoever watches the replay.
      if (entry.payload !== undefined) this.onEffect?.(path, entry.payload.parsed);
      return answer.wrote;
    }
    if (typeof answer === "object" && "failed" in answer) {
      throw toStoreError(answer.failed);
    }
    throw this.diverge(
      `replay diverged: the transcript holds a read answer where the run wrote ${path}`,
    );
  }
}

/// One operation a replay answered, as a seek's witness sees it: a read's
/// answer (`found` absent for absent or a refusal), a write's payload and
/// acknowledgement (`written` absent for a refusal).
export type Replayed =
  | { op: "read"; path: string; found?: StoreValue }
  | { op: "write"; path: string; data: StoreValue; written?: string };

/// The timers and watches a seek's prefix left armed (the native
/// `PrefixArms`): arms acknowledged, minus cancels, minus fired events the
/// block read (from `iso/server/requests` or its `pending` drain) — and
/// the terminal mode its last acknowledged
/// `iso/console/tty/mode` write set, which the handoff applies live.
export class PrefixArms {
  readonly watches = new Map<number, { path: string; tag: unknown }>();
  readonly timers = new Map<number, { ms: bigint; tag: unknown }>();
  /// Past every id the prefix minted, so new ones never reuse one.
  nextWatch = 0;
  nextTimer = 0;
  consoleMode: "raw" | "cooked" | undefined;
  /// The last acknowledged `iso/turn/wake` write (spec 16): `null` for a
  /// clear, undefined when the prefix wrote none — the wake set in force
  /// at the handoff.
  wake: unknown;
  /// A restore's unread events (spec 16, *What a checkpoint holds*): first
  /// in its mailbox, so the first events its replayed prefix reads.
  unread: { event: Record<string, unknown>; entry: Record<string, unknown> }[] = [];

  /// Begin from a restored Block's arms: its timers (by their remaining
  /// spans), watches, unread events, next ids and terminal mode — what a
  /// restore's replayed prefix then arms, cancels and reads changes.
  seed(arms: {
    watches: ReadonlyMap<number, { path: string; tag: unknown }>;
    timers?: ReadonlyMap<number, { ms: bigint; tag: unknown }>;
    nextWatch?: number;
    nextTimer?: number;
    unread: { event: Record<string, unknown>; entry: Record<string, unknown> }[];
    ttyMode?: "raw" | "cooked";
  }): void {
    for (const [id, watch] of arms.watches) this.watches.set(id, watch);
    for (const [id, timer] of arms.timers ?? []) this.timers.set(id, timer);
    this.nextWatch = Math.max(this.nextWatch, arms.nextWatch ?? 0);
    this.nextTimer = Math.max(this.nextTimer, arms.nextTimer ?? 0);
    this.unread = [...arms.unread];
    if (arms.ttyMode !== undefined) this.consoleMode = arms.ttyMode;
  }

  observe(replayed: Replayed): void {
    if (replayed.op === "write") {
      if (replayed.written === undefined) return;
      if (replayed.path === "iso/turn/wake") {
        this.wake = replayed.data ?? null;
        return;
      }
      if (replayed.path === "iso/console/tty/mode") {
        if (replayed.data === "raw" || replayed.data === "cooked") this.consoleMode = replayed.data;
        return;
      }
      if (replayed.path === "iso/watches") {
        const id = /^iso\/watches\/(0|[1-9]\d*)$/.exec(replayed.written)?.[1];
        const data = replayed.data as Record<string, unknown> | null;
        if (id !== undefined && data !== null && typeof data === "object" && typeof data["path"] === "string") {
          this.nextWatch = Math.max(this.nextWatch, Number(id) + 1);
          this.watches.set(Number(id), {
            path: data["path"].split("/").filter((p) => p !== "").join("/"),
            tag: data["tag"] ?? null,
          });
        }
      } else if (replayed.path === "iso/timers") {
        const id = /^iso\/timers\/(0|[1-9]\d*)$/.exec(replayed.written)?.[1];
        const data = replayed.data as Record<string, unknown> | null;
        const ms = data !== null && typeof data === "object" ? data["ms"] : undefined;
        const span =
          typeof ms === "number" && Number.isSafeInteger(ms) && ms >= 0
            ? BigInt(ms)
            : ms instanceof RawJson && /^\d+$/.test(ms.text)
              ? BigInt(ms.text)
              : typeof ms === "bigint" && ms >= 0n
                ? ms
                : undefined;
        // A u64, as `iso/timers` takes it (larger arms nothing).
        if (id !== undefined && span !== undefined && span < 2n ** 64n) {
          this.nextTimer = Math.max(this.nextTimer, Number(id) + 1);
          this.timers.set(Number(id), { ms: span, tag: data?.["tag"] ?? null });
        }
      } else if (replayed.data === null) {
        const watch = /^iso\/watches\/(0|[1-9]\d*)$/.exec(replayed.path)?.[1];
        if (watch !== undefined) this.watches.delete(Number(watch));
        const timer = /^iso\/timers\/(0|[1-9]\d*)$/.exec(replayed.path)?.[1];
        if (timer !== undefined) this.timers.delete(Number(timer));
      }
      return;
    }
    if (replayed.found === undefined) return;
    if (replayed.path === "iso/server/requests") this.observeEvent(replayed.found);
    else if (replayed.path === "iso/server/requests/pending" && Array.isArray(replayed.found)) {
      for (const event of replayed.found) this.observeEvent(event);
    }
  }

  /// An event the block read from its mailbox: it removes an armed timer
  /// or watch it could be, as natively — for a watch the oldest with the
  /// same tag and path, for a timer the shortest with the same tag (so
  /// what stays armed never fires early).
  private observeEvent(found: unknown): void {
    const event = found as Record<string, unknown> | null;
    if (event === null || typeof event !== "object") return;
    // A restore's unread events come first: the first timer or watch
    // events read are they.
    if ((event["op"] === "timer" || event["op"] === "ready") && this.unread.length > 0) {
      this.unread.shift();
      return;
    }
    const tag = canonicalText(event["tag"] ?? null);
    if (event["op"] === "timer") {
      let shortest: [number, bigint] | undefined;
      for (const [id, armed] of this.timers) {
        if (canonicalText(armed.tag) !== tag) continue;
        if (shortest === undefined || armed.ms < shortest[1] || (armed.ms === shortest[1] && id < shortest[0])) {
          shortest = [id, armed.ms];
        }
      }
      if (shortest !== undefined) this.timers.delete(shortest[0]);
      return;
    }
    if (event["op"] !== "ready") return;
    let oldest: number | undefined;
    for (const [id, armed] of this.watches) {
      if (armed.path === event["path"] && canonicalText(armed.tag) === tag && (oldest === undefined || id < oldest)) {
        oldest = id;
      }
    }
    if (oldest !== undefined) this.watches.delete(oldest);
  }
}

// === Spec 16: turn lines, stamps, compat and clock records ===
//
// isotope/spec/16-turns-and-checkpoints.md, *Transcript Additions*, as the
// native `transcript.rs` writes and reads them: a turn-driven Block's
// transcript gains a turn line before each turn and a turned line after it
// (both operations), every operation entry carries the Block's
// `turn_stamp` when the module exports one, a repeat line holds its
// stamped operations' stamps as a progression `{first, step}`, a recording
// whose artifact declares a replay key opens with a compat record, and the
// native simulated scheduler's clock records are lines that are not
// operations.

/// A turn line: the budget, the limits armed with `turn_limit` (when there
/// were any) and `woke` of the turn about to run.
export interface TurnLine {
  op: "turn";
  budget: number | RawJson;
  limits?: Record<string, number | RawJson>;
  woke: unknown;
}

/// A turned line: the turn's result, and its stamp after it (an integer,
/// or a map of every declared unit's counter).
export interface TurnedLine {
  op: "turned";
  result: number;
  stamp?: unknown;
}

/// The compat record (spec 16, *The replay key*): a transcript's first
/// line when the recorded artifact declares a replay key, or several
/// units (`units`, in index order).
export interface CompatRecord {
  op: "compat";
  replay_key?: string;
  units?: string[];
}

/// A clock record (spec 16, *Clock records*): virtual time the native
/// simulated scheduler passed on the Block's clock since its last line.
export interface ClockRecord {
  op: "clock";
  advance_ns: number | RawJson;
}

/// Spec 16's lines.
export type Spec16Line = TurnLine | TurnedLine | CompatRecord | ClockRecord;

/// An operation a replay answers from: a boundary operation's entry, or a
/// turn or turned line.
export type Operation = TranscriptEntry | TurnLine | TurnedLine;

/// An operation line's stamp, if it carries one: an integer (one unit's),
/// or a map of every declared unit's counter.
export const stampOf = (line: unknown): Stamp | undefined =>
  line !== null && typeof line === "object" ? stampFrom((line as Record<string, unknown>)["stamp"]) : undefined;

/// `line` carrying `stamp` (or, with none, no stamp) instead of its own.
function restamped<T extends Operation>(line: T, stamp: Stamp | undefined): T {
  const copy = { ...line } as Record<string, unknown>;
  if (stamp === undefined) delete copy["stamp"];
  else copy["stamp"] = stampValue(stamp);
  return copy as T;
}

/// An operation's identity for repeat lines: its stamp's value left out
/// (whether it carries one is kept), so operations that differ only in
/// their stamps repeat.
function identity(line: Operation): unknown {
  return Object.hasOwn(line, "stamp") ? { ...line, stamp: null } : line;
}

/// How many of a cycle's operations before position `j` carry a stamp
/// (`stamped` marks the cycle's stamped positions).
function stampedBefore(stamped: readonly boolean[], j: number): bigint {
  const period = stamped.length;
  const perCycle = stamped.filter((s) => s).length;
  const partial = stamped.slice(0, j % period).filter((s) => s).length;
  return BigInt(Math.floor(j / period)) * BigInt(perCycle) + BigInt(partial);
}

/// The `j`th operation (from 0) of a segment: a single line's own, or a
/// repeat line's cycle entry, restamped from the line's progression (none
/// without one) when the entry is stamped.
function operationAt(segment: Segment, j: number): Operation {
  const template = segment.cycle[j % segment.cycle.length] as Operation;
  if (segment.repeat !== true || stampOf(template) === undefined) return template;
  const n = stampedBefore(
    segment.cycle.map((op) => stampOf(op) !== undefined),
    j,
  );
  const p = segment.stamps;
  return restamped(template, p === undefined ? undefined : nthStamp(p, n));
}

/// What a divergence report calls a recorded operation.
function describe(op: Operation): string {
  if (op.op === "turn") return `a turn of budget ${canonicalText(op.budget)}`;
  if (op.op === "turned") return `a turn's end (result ${canonicalText(op.result)})`;
  return `${op.op} ${op.path}`;
}

/// Refuse a malformed turn or turned line when the transcript loads, as
/// natively: a turn line needs a u64 `budget` and a `woke` (and `limits`,
/// when present, a map of u64s), a turned line an integer `result` (and
/// `stamp`, when present, a stamp).
function checkTurnLine(line: Operation): void {
  if (line.op === "turn" && (u64Of(line.budget) === undefined || !Object.hasOwn(line, "woke") || limitsOf(line) === undefined)) {
    throw new StoreError(status.OTHER, "malformed turn line");
  }
  if (line.op === "turned") {
    const map = line as unknown as Record<string, unknown>;
    const result = map["result"];
    const integral =
      (typeof result === "number" && Number.isSafeInteger(result)) ||
      (result instanceof RawJson && /^-?\d+$/.test(result.text));
    if (!integral || (map["stamp"] !== undefined && stampFrom(map["stamp"]) === undefined)) {
      throw new StoreError(status.OTHER, "malformed turned line");
    }
  }
}

/// A turn line's `limits` (empty without them), or undefined when they
/// are not a map of u64s.
function limitsOf(line: TurnLine): Record<string, bigint> | undefined {
  const listed = (line as unknown as Record<string, unknown>)["limits"];
  if (listed === undefined) return {};
  if (listed === null || typeof listed !== "object" || Array.isArray(listed) || listed instanceof RawJson) return undefined;
  const limits: Record<string, bigint> = {};
  for (const [unit, n] of Object.entries(listed as Record<string, unknown>)) {
    const limit = u64Of(n);
    if (limit === undefined) return undefined;
    limits[unit] = limit;
  }
  return limits;
}

/// A turn line's value: `limits` only when the turn had some.
function turnLine(budget: bigint, limits: Readonly<Record<string, bigint>>, woke: unknown): TurnLine {
  const line: TurnLine = { budget: u64Value(budget), op: "turn", woke };
  if (Object.keys(limits).length > 0) {
    line.limits = Object.fromEntries(Object.entries(limits).map(([unit, n]) => [unit, u64Value(n)]));
  }
  return line;
}

/// A turned line's value.
function turnedLine(result: number, stamp: Stamp | undefined): TurnedLine {
  const line: TurnedLine = { op: "turned", result };
  if (stamp !== undefined) line.stamp = stampValue(stamp);
  return line;
}

/// A compat record's value.
function compatRecord(key: string | undefined, units: readonly string[] | undefined): CompatRecord {
  const record: CompatRecord = { op: "compat" };
  if (key !== undefined) record.replay_key = key;
  if (units !== undefined) record.units = [...units];
  return record;
}

/// What a compat record declares: its replay key and its units (in index
/// order). Only a transcript's first line declares them, and a record
/// declaring neither is malformed.
function compatOf(line: unknown, index: number): { key?: string; units?: string[] } {
  const malformed = (): StoreError => new StoreError(status.OTHER, `malformed compat record at line ${index}`);
  const map = line as Record<string, unknown>;
  if (index !== 0) throw malformed();
  const declared: { key?: string; units?: string[] } = {};
  const key = map["replay_key"];
  if (key !== undefined) {
    if (typeof key !== "string") throw malformed();
    declared.key = key;
  }
  const units = map["units"];
  if (units !== undefined) {
    if (!Array.isArray(units) || units.length === 0 || !units.every((unit) => typeof unit === "string")) {
      throw malformed();
    }
    declared.units = units as string[];
  }
  if (declared.key === undefined && declared.units === undefined) throw malformed();
  return declared;
}

/// Read a transcript's replay key (its compat record), or undefined.
export function transcriptReplayKey(lines: readonly TranscriptLine[]): string | undefined {
  return segmentsOf(lines).compat.key;
}

/// The units a transcript's compat record declares, in index order
/// (undefined: one unit; spec 16, *The replay key*).
export function transcriptUnits(lines: readonly TranscriptLine[]): string[] | undefined {
  return segmentsOf(lines).compat.units;
}
