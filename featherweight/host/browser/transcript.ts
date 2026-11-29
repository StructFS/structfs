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
// so the same answers make the same bytes on either host.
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
}

/// A line of a transcript: an operation, or a class record (a descriptor
/// pinned for a mount, meta-lens.ts) — not an operation, but a line.
export type TranscriptLine = TranscriptEntry | ClassRecord;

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
  /// Every line: operations, and the class records before them (which,
  /// as `fromJsonl` reads them, are lines with `op: "class"`).
  readonly entries: TranscriptEntry[] = [];
  private readonly inner: HostStore;
  private readonly lens: MetaLens | undefined;
  private readonly recordEffects: boolean;
  private readonly format: LineFormat;

  constructor(inner: HostStore, options: RecordingOptions = {}) {
    this.inner = inner;
    this.lens = options.lens;
    this.recordEffects = options.recordEffects ?? false;
    this.format = options.format ?? "spec12";
  }

  /// The index the next operation will occupy — what a session-log
  /// entry links to.
  position(): number {
    return this.entries.length;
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
    this.entries.push(...(pins as TranscriptEntry[]));
  }

  read(path: string): StoreValue | undefined {
    if (this.classify(path) === "observation") {
      // Outside the recording: served live, recorded or replayed.
      this.flushPins();
      return this.inner.read(path);
    }
    try {
      const value = this.inner.read(path);
      this.flushPins();
      this.entries.push({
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
      this.entries.push({
        op: "read",
        path,
        answer: { failed: toTranscriptError(error) },
      });
      throw error;
    }
  }

  write(path: string, value: StoreValue): string {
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
      this.entries.push(keep({ op: "write", path, answer: { wrote: resultPath } }));
      return resultPath;
    } catch (error) {
      this.flushPins();
      this.entries.push(keep({ op: "write", path, answer: { failed: toTranscriptError(error) } }));
      throw error;
    }
  }

  /// Record a refusal that happened before the store saw the operation
  /// (a payload the boundary decoder rejected): the refusal is the
  /// answer, and there is no payload to digest.
  recordRefusal(op: "read" | "write", path: string, error: unknown): void {
    this.entries.push({ op, path, answer: { failed: toTranscriptError(error) } });
  }
}

/// What a seek's replayed prefix consumed from the seeded sources —
/// what the live sources must be fast-forwarded past before handoff so
/// the continuation draws exactly what a straight run would have.
export interface PreambleProfile {
  /// splitmix64 words the prefix drew from `iso/random`.
  entropyWords: number;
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
/// consumed nothing.
export function preambleProfile(
  entries: readonly TranscriptEntry[],
): PreambleProfile {
  const profile: PreambleProfile = { entropyWords: 0, clockTicks: 0n };
  // Each answer counts at most what a found answer can have consumed
  // (1 MiB of entropy, a MAX_AFTER_MS wait) — the native bounds — so a
  // hostile transcript can neither overflow the count nor make the
  // fast-forward spin. A number that does not parse counts nothing.
  const tick = (by: bigint): void => {
    const sum = profile.clockTicks + by;
    profile.clockTicks = sum > U64_MAX ? U64_MAX : sum;
  };
  for (const entry of entries) {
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
      if (argument === undefined && leaf === "uuid") profile.entropyWords += 2;
      else if (argument === undefined && leaf === "int") profile.entropyWords += 1;
      else if (leaf === "bytes" && count !== undefined) {
        const n = count > BigInt(MAX_ENTROPY_BYTES) ? MAX_ENTROPY_BYTES : Number(count);
        profile.entropyWords += Math.ceil(n / 8);
      }
    } else if (section === "time") {
      if (
        argument === undefined &&
        (leaf === "now" || leaf === "now_unix_ns" || leaf === "monotonic")
      ) {
        tick(1n);
      } else if (leaf === "after" && count !== undefined) {
        tick(count > MAX_AFTER_MS ? MAX_AFTER_MS : count);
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
  private cursor = 0;
  private diverged: string | undefined;
  private readonly shuttingDown: (() => boolean) | undefined;
  private readonly onEffect: ReplayOptions["onEffect"];
  private readonly entries: readonly TranscriptEntry[];
  /// Each operation's line index in the transcript, as natively: class
  /// records occupy lines too, so indexes reported and linked are lines.
  private readonly lines: readonly number[];
  private readonly live: HostStore | undefined;
  private readonly witness: ReplayOptions["witness"];
  private readonly onHandoff: ReplayOptions["onHandoff"];
  private handed = false;

  constructor(entries: readonly TranscriptEntry[], options: ReplayOptions = {}) {
    // Class records (`op: "class"`, spec 12) pin descriptors for wired
    // mounts: they are adopted into the lens (so a seek's handoff judges
    // re-armed watches by what was recorded) and skipped as operations (a
    // seek's `until` counts operations), but they are lines of the log.
    const operations: TranscriptEntry[] = [];
    const lines: number[] = [];
    const pins: ClassRecord[] = [];
    entries.forEach((entry, line) => {
      if ((entry.op as string) !== "class") {
        operations.push(entry);
        lines.push(line);
      } else if (operations.length < (options.until ?? Infinity)) {
        pins.push(entry as unknown as ClassRecord);
      }
    });
    for (const pin of pins) options.lens?.adopt(pin);
    const until = options.until ?? operations.length;
    this.entries = operations.slice(0, until);
    this.lines = lines.slice(0, until);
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
      const peerWrite = this.entries.findIndex(
        (entry) => entry.op === "write" && !entry.path.startsWith("iso/") && !resumable(entry.path),
      );
      if (peerWrite >= 0) {
        throw new StoreError(
          status.CONFLICT,
          `cannot seek past entry ${this.lines[peerWrite]}: the prefix writes to ` +
            `'${this.entries[peerWrite]?.path}', an effect the live world ` +
            `will not hold — seek before it, or replay the whole run`,
        );
      }
    }
  }

  /// Whether the seek reached its horizon and operations now run live.
  handedOff(): boolean {
    return this.live !== undefined && this.cursor >= this.entries.length;
  }

  /// Entries the replay has not consumed — a replayed run that exits
  /// with entries remaining stopped short of the recorded one.
  remaining(): number {
    return this.entries.length - this.cursor;
  }

  /// The line the next operation will consume — what a session-log entry
  /// links to (past the end, the line after the last operation).
  position(): number {
    return this.lines[this.cursor] ?? (this.lines[this.lines.length - 1] ?? -1) + 1;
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
    if (this.diverged !== undefined) {
      throw new StoreError(status.CONFLICT, this.diverged, { kind: "conflict" });
    }
    const entry = this.entries[this.cursor];
    if (entry === undefined) {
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
      const last = this.lines[this.cursor - 1];
      const after = last === undefined ? "before any entry" : `after entry ${last}`;
      throw this.diverge(
        `replay diverged: the transcript ran out ${after}, at ${op} ${path} — the ` +
          `replayed run asked more of the world than the recorded one did`,
      );
    }
    const index = this.lines[this.cursor];
    this.cursor += 1;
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

/// The watches a seek's prefix left armed (the native `PrefixArms`):
/// arms acknowledged, minus cancels, minus fired ready events (matched by
/// path and tag) — and the terminal mode its last acknowledged
/// `iso/console/tty/mode` write set, which the handoff applies live.
export class PrefixArms {
  readonly watches = new Map<number, { path: string; tag: unknown }>();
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
          this.watches.set(Number(id), {
            path: data["path"].split("/").filter((p) => p !== "").join("/"),
            tag: data["tag"] ?? null,
          });
        }
      } else if (replayed.data === null) {
        const id = /^iso\/watches\/(0|[1-9]\d*)$/.exec(replayed.path)?.[1];
        if (id !== undefined) this.watches.delete(Number(id));
      }
      return;
    }
    if (replayed.path !== "iso/server/requests" || replayed.found === undefined) return;
    const event = replayed.found as Record<string, unknown> | null;
    if (event === null || typeof event !== "object" || event["op"] !== "ready") return;
    const tag = canonicalText(event["tag"] ?? null);
    for (const [id, armed] of this.watches) {
      if (armed.path === event["path"] && canonicalText(armed.tag) === tag) {
        this.watches.delete(id);
        return;
      }
    }
  }
}
