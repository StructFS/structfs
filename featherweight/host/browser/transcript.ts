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
  /// Virtual time (ns) the block's clock advanced since the previous line
  /// that no operation accounts for (spec 16, *Clock advances*): written by
  /// the native host's deterministic scheduler and virtual wake-set
  /// deadlines, never by this host. Part of the line's identity; replay
  /// ignores it, and a seek's preamble profile adds it.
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
}

/// A line of a transcript: an operation, a class record (a descriptor
/// pinned for a mount, meta-lens.ts) or a repeat line — the last two not
/// operations, but lines.
export type TranscriptLine = TranscriptEntry | ClassRecord | RepeatLine;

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
/// line's `count` operations, the `j`th answered by `cycle[j % period]`.
interface Segment {
  line: number;
  cycle: readonly TranscriptEntry[];
  count: number;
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
/// records are set aside the same way. A repeat line out of range, or
/// naming more operations than precede it, is refused.
function segmentsOf(lines: readonly TranscriptLine[]): {
  segments: Segment[];
  pins: { before: number; pin: ClassRecord }[];
  clocks: { before: number; ticks: bigint }[];
} {
  const segments: Segment[] = [];
  const pins: { before: number; pin: ClassRecord }[] = [];
  const clocks: { before: number; ticks: bigint }[] = [];
  // The latest operations (expanded), as repeat lines name them.
  const recent: TranscriptEntry[] = [];
  let operations = 0;
  const remember = (entry: TranscriptEntry): void => {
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
    } else if (isRepeatLine(line)) {
      const repeat = repeatOf(line);
      if (repeat === undefined || repeat.period > recent.length) throw malformedRepeat(index);
      const cycle = recent.slice(recent.length - repeat.period);
      for (let j = Math.max(0, repeat.count - MAX_REPEAT_PERIOD); j < repeat.count; j += 1) {
        remember(cycle[j % repeat.period] as TranscriptEntry);
      }
      segments.push({ line: index, cycle, count: repeat.count });
      operations += repeat.count;
    } else {
      const entry = line as TranscriptEntry;
      checkAdvance(entry.advance_ns, index);
      remember(entry);
      segments.push({ line: index, cycle: [entry], count: 1 });
      operations += 1;
    }
  });
  return { segments, pins, clocks };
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

/// A transcript's operations, its repeat lines expanded, each with the
/// line index it occupies (class records skipped) — the native
/// `transcript::operations`. Malformed repeat lines are refused at the
/// call; the expansion is lazy, so a hostile count costs only as many
/// operations as the caller takes (bound what you take from an untrusted
/// transcript).
export function operations(
  lines: readonly TranscriptLine[],
): IterableIterator<{ line: number; entry: TranscriptEntry }> {
  const { segments } = segmentsOf(lines);
  return (function* () {
    for (const { line, cycle, count } of segments) {
      for (let j = 0; j < count; j += 1) yield { line, entry: cycle[j % cycle.length] as TranscriptEntry };
    }
  })();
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

  /// Count `entry`: "join" (the run in progress grew), "start" (a new run
  /// of `period`), or "plain"; any run it ended has been dropped from
  /// `run` (the caller's line was already in place).
  step(entry: TranscriptEntry): { kind: "join" } | { kind: "plain" } | { kind: "start"; period: number } {
    let key: string | undefined;
    try {
      key = encodeValueJson(entry);
    } catch {
      key = undefined;
    }
    const len = this.recent.length;
    for (let k = 1; k <= MAX_REPEAT_PERIOD; k += 1) {
      const same = key !== undefined && k <= len && this.recent[len - k] === key;
      this.streak[k - 1] = same ? Math.min((this.streak[k - 1] as number) + 1, MAX_REPEAT_PERIOD + 1) : 0;
    }
    this.recent.push(key);
    if (this.recent.length > MAX_REPEAT_PERIOD) this.recent.shift();
    const run = this.run;
    if (run !== undefined && (this.streak[run.period - 1] as number) > 0) {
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

/// How recorded lines are written: plain spec 12 interchange lines (the
/// committed fixtures' form) or tagged Value JSON lines (`fw --record`'s
/// own form, lossless for byte strings).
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

/// Serialize entries to the JSONL the native runtime reads and writes,
/// in canonical form (structfs-host.ts `canonicalText`): every object's
/// keys sorted as the native BTreeMap sorts them — the entry's own
/// (`answer`, `op`, `path`, `wrote`), the failed error's, and those of
/// any map inside a found value — with RawJson spliced verbatim. A
/// recording made here is byte-identical to one the native host makes
/// of the same answers.
export function toJsonl(entries: readonly TranscriptLine[], format: LineFormat = "spec12"): string {
  return entries
    .map((entry) => (format === "value-json" ? encodeValueJson(entry) : canonicalText(entry)))
    .join("\n");
}

/// Parse JSONL entries, preserving what JSON.parse would lose: a float
/// stays a float (`1.0` → `JsonFloat`, which renders back as `1.0`), and an
/// integer JSON.parse would round (beyond 2^53) stays exact as RawJson —
/// anywhere in a line.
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

/// Execute live, keeping every boundary answer — refusals included.
/// A store wrapper: same interface in, transcript out.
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

  constructor(inner: HostStore, options: RecordingOptions = {}) {
    this.inner = inner;
    this.lens = options.lens;
    this.recordEffects = options.recordEffects ?? false;
    this.format = options.format ?? "spec12";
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
  private push(entry: TranscriptEntry): void {
    const step = this.encoder.step(entry);
    if (step.kind === "join") {
      this.last = this.entries.length - 1;
      return;
    }
    if (step.kind === "start") {
      const run: RepeatLine = { op: "repeat", period: step.period, count: 1 };
      this.encoder.run = run;
      this.entries.push(run as unknown as TranscriptEntry);
    } else {
      this.entries.push(entry);
    }
    this.last = this.entries.length - 1;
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
    if (pins.length === 0) return;
    // A class record ends the repeat line in progress.
    this.encoder.run = undefined;
    this.entries.push(...(pins as TranscriptEntry[]));
  }

  read(path: string): StoreValue | undefined {
    this.last = undefined;
    if (this.classify(path) === "observation") {
      // Outside the recording: served live, recorded or replayed.
      this.flushPins();
      return this.inner.read(path);
    }
    try {
      const value = this.inner.read(path);
      this.flushPins();
      this.push({
        op: "read",
        path,
        answer:
          value === undefined
            ? "absent"
            : { found: { parsed: value } },
      });
      return value;
    } catch (error) {
      this.flushPins();
      this.push({
        op: "read",
        path,
        answer: { failed: toTranscriptError(error) },
      });
      throw error;
    }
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
      return entry;
    };
    try {
      const resultPath = this.inner.write(path, value);
      this.flushPins();
      this.push(keep({ op: "write", path, answer: { wrote: resultPath } }));
      return resultPath;
    } catch (error) {
      this.flushPins();
      this.push(keep({ op: "write", path, answer: { failed: toTranscriptError(error) } }));
      throw error;
    }
  }

  /// Record a refusal that happened before the store saw the operation
  /// (a payload the boundary decoder rejected): the refusal is the
  /// answer, and there is no payload to digest.
  recordRefusal(op: "read" | "write", path: string, error: unknown): void {
    this.push({ op, path, answer: { failed: toTranscriptError(error) } });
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

/// The native runtime's preamble rules, over the (truncated) prefix:
/// each read answered `found` of `iso/random/uuid` draws 2 words,
/// `iso/random/int` 1, `iso/random/bytes/{n}` ceil(n/8);
/// `iso/time/now`, `now_unix_ns` and `monotonic` consume 1 tick, and
/// `iso/time/after/{ms}` consumes `ms` ticks. Refusals and absences
/// consumed nothing. A line's `advance_ns` (and an older recording's clock
/// record) adds its ticks, rounded up, as natively.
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
}

/// Answer every operation from the transcript. The inner store does
/// not exist: the transcript is the world, and a question the recorded
/// run never asked — or a write with different data — is divergence,
/// reported loudly with the entry index. A divergence fails the run, not
/// just the operation (spec 12): from the first one every later operation
/// fails with the same error, and `divergence()` holds it for the run's
/// verdict. With `live` set, exhausting the (possibly truncated)
/// transcript hands off to live execution instead.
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
  private readonly segments: readonly Segment[];
  private readonly total: number;
  private readonly live: HostStore | undefined;
  private readonly witness: ReplayOptions["witness"];
  private readonly onHandoff: ReplayOptions["onHandoff"];
  private handed = false;

  constructor(entries: readonly TranscriptLine[], options: ReplayOptions = {}) {
    // Class records (`op: "class"`, spec 12) pin descriptors for wired
    // mounts: they are adopted into the lens (so a seek's handoff judges
    // re-armed watches by what was recorded) and skipped as operations (a
    // seek's `until` counts operations — every one a repeat line stands
    // for), but they are lines of the log.
    const until = options.until ?? Infinity;
    const { segments, pins } = segmentsOf(entries);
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
    this.live = options.live;
    this.witness = options.witness;
    this.onHandoff = options.onHandoff;
    this.shuttingDown = options.shuttingDown;
    this.onEffect = options.onEffect;
    if (this.live !== undefined) {
      // A seek's prefix must be reconstructible: an effect into a
      // non-iso target was suppressed during replay, and a live world
      // missing the block's own effects is refused up front — unless the
      // target is a resumable mount, shown the prefix and reconciled at
      // the handoff (spec 12, *Seek*; the network: net-resume.ts).
      const resumable = options.resumable ?? (() => false);
      for (const { line, cycle } of this.segments) {
        const entry = cycle.find(
          (entry) => entry.op === "write" && !entry.path.startsWith("iso/") && !resumable(entry.path),
        );
        if (entry !== undefined) {
          throw new StoreError(
            status.CONFLICT,
            `cannot seek past entry ${line}: the prefix writes to ` +
              `'${entry.path}', an effect the live world ` +
              `will not hold — seek before it, or replay the whole run`,
          );
        }
      }
    }
  }

  /// Whether the seek reached its horizon and operations now run live.
  handedOff(): boolean {
    return this.live !== undefined && this.consumed >= this.total;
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

  private next(op: "read" | "write", path: string): TranscriptEntry {
    this.last = undefined;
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
          `${op} ${path}: the replay's transcript ends at the shutdown`,
          { kind: "cancelled" },
        );
      }
      const last = this.lastConsumed;
      const after = last === undefined ? "before any entry" : `after entry ${last}`;
      throw this.diverge(
        `replay diverged: the transcript ran out ${after}, at ${op} ${path} — the ` +
          `replayed run asked more of the world than the recorded one did`,
      );
    }
    // A repeat line answers its operations in turn, every one at its
    // line; it is consumed with the last of them.
    const entry = segment.cycle[this.within % segment.cycle.length] as TranscriptEntry;
    const index = segment.line;
    this.consumed += 1;
    this.within += 1;
    if (this.within >= segment.count) {
      this.segment += 1;
      this.within = 0;
    }
    this.last = index;
    this.lastConsumed = index;
    if (entry.op !== op || entry.path !== path) {
      throw this.diverge(
        `replay diverged at entry ${index}: the transcript recorded ` +
          `${entry.op} ${entry.path}, the run asked ${op} ${path} — the ` +
          `block was not a function of its inputs`,
      );
    }
    return entry;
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

  observe(replayed: Replayed): void {
    if (replayed.op === "write") {
      if (replayed.written === undefined) return;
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
