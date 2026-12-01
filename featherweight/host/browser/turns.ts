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
// Holds, checkpoints and observation are later stages: here a stop hold
// (and a pausing seek's landing) is released only by the Block's
// shutdown, as natively in stage 1. The driver takes a `release` hook for
// that wait, the seam those stages plug into.

import { canonicalText, parsePath, status, StoreError, type StoreValue } from "./structfs-host.ts";
import type { PreambleProfile, RecordingStore, ReplayingStore } from "./transcript.ts";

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

/// A manifest's `turn` declaration.
export interface TurnSpec {
  unit: string;
  quantum: bigint;
}

const I64_MAX = 2n ** 63n - 1n;

const invalidManifest = (message: string): StoreError =>
  new StoreError(status.INVALID_ARGUMENT, `manifest: ${message}`, { kind: "invalid_argument" });

/// The manifest's `turn` field, if it declares one (the native
/// `manifest_turn`): `{"unit": <non-empty string>, "quantum"?: <positive
/// integer>}`.
export function manifestTurn(manifest: Record<string, unknown>): TurnSpec | undefined {
  if (!Object.hasOwn(manifest, "turn")) return undefined;
  const turn = manifest["turn"];
  if (turn === null || typeof turn !== "object" || Array.isArray(turn)) {
    throw invalidManifest("`turn` must be an object");
  }
  const unit = (turn as Record<string, unknown>)["unit"];
  if (typeof unit !== "string" || unit === "") {
    throw invalidManifest("`turn.unit` must be a non-empty string");
  }
  const quantum = (turn as Record<string, unknown>)["quantum"];
  if (quantum === undefined) return { unit, quantum: DEFAULT_QUANTUM };
  // Up to i64::MAX, as natively; the manifest is parsed as plain JSON, so
  // a quantum past 2^53 is the nearest double.
  if (typeof quantum !== "number" || !Number.isInteger(quantum) || quantum <= 0 || BigInt(quantum) > I64_MAX) {
    throw invalidManifest(`\`turn.quantum\` must be a positive integer, not ${canonicalText(quantum)}`);
  }
  return { unit, quantum: BigInt(quantum) };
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

/// A module's turn declaration, checked against its exports (spec 16,
/// *The manifest*): a module that exports `turn` must declare
/// `turn.unit`, and a manifest that declares `turn` must belong to a module
/// that exports it. A malformed `replay_key` is refused too.
export function turnDeclaration(manifest: Record<string, unknown>, exportsTurn: boolean): TurnSpec | undefined {
  manifestReplayKey(manifest);
  const turn = manifestTurn(manifest);
  if (turn !== undefined && !exportsTurn) {
    throw invalidManifest("the manifest declares `turn` but the module does not export it");
  }
  if (turn === undefined && exportsTurn) {
    throw invalidManifest("the module exports `turn` but the manifest declares no `turn.unit`");
  }
  return turn;
}

/// A replay (or seek) refused before the Block starts: the transcript's
/// replay key and the artifact's disagree, a key on one side only
/// included (spec 16, *The replay key*). A `conflict`.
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

/// The replay key, before the Block starts: a recording opens with the
/// compat record of the key the artifact declares; a replay whose
/// transcript's key differs from the artifact's is refused (before any
/// operation is answered).
export function checkReplayKey(
  manifest: Record<string, unknown>,
  transcript: { recording?: RecordingStore | undefined; replaying?: ReplayingStore | undefined },
): void {
  const declared = manifestReplayKey(manifest);
  if (transcript.replaying !== undefined) {
    const recorded = transcript.replaying.replayKey();
    if (recorded !== declared) throw new ReplayKeyMismatch(recorded, declared);
  } else if (declared !== undefined) {
    transcript.recording?.recordCompat(declared);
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
  wake: WakeSet | undefined;

  constructor(unit: string) {
    this.unit = unit;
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
  /// `turn_stamp`, when the module exports it.
  stamp(): bigint | undefined;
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
  /// Wait until a hold is released: a stop hold, or a seek paused at its
  /// landing. In this stage only the Block's shutdown releases one; by
  /// default the wait ends at once.
  release?: () => void;
  /// A seek to a unit landed: fast-forward seeded sources past what the
  /// prefix consumed.
  landed?: (profile: PreambleProfile) => void;
  /// Told of every turn and turned line.
  witness?: (event: TurnWitness) => void;
  /// Immediate shutdown at a boundary: the run ends without calling into
  /// the guest.
  cancelled?: () => boolean;
  /// After every turn: the turns counted, and the stamp (the driver
  /// counters, spec 16 *Declared metering*).
  meter?: (turns: number, stamp: bigint | undefined) => void;
}

type Status =
  | { kind: "start" }
  | { kind: "running"; remainder?: bigint }
  | { kind: "idle"; woke?: unknown }
  | { kind: "stopped"; held: boolean };

/// The `woke` of the next ordinary turn, derived from the scheduling
/// state.
function nextWoke(state: Status): unknown {
  switch (state.kind) {
    case "start":
      return woke("start");
    case "running":
    case "stopped":
      return woke("budget");
    case "idle":
      return state.woke ?? woke("wake");
  }
}

/// A seek to stamp `target` that the run cannot land: it reached `now`.
const unitRefused = (target: bigint, now: bigint): StoreError =>
  new StoreError(
    status.CONFLICT,
    `cannot seek to stamp ${target}: the replayed run reached stamp ${now} and no boundary at ${target}`,
    { kind: "conflict" },
  );

const unexported = (target: bigint): StoreError =>
  new StoreError(status.CONFLICT, `cannot seek to stamp ${target}: the block exports no turn_stamp`, {
    kind: "conflict",
  });

/// Drive a turn-driven Block until its run ends (spec 16, *Driving*): the
/// exit code (`0`: the code the Block declared at `iso/shutdown/complete`
/// stands).
export function driveTurns(options: DriveOptions): number {
  const { guest, spec, turns, recording, replaying } = options;
  const release = options.release ?? (() => {});
  const witness = options.witness ?? (() => {});
  let state: Status = { kind: "start" };
  let count = 0;
  const replays = (): boolean => replaying !== undefined && !replaying.handedOff();
  const land = (): void => {
    if (replaying === undefined) return;
    const pause = replaying.pauses();
    // Landed whether or not anyone is told (an optional call would skip
    // evaluating its argument).
    const profile = replaying.land();
    options.landed?.(profile);
    // Held at the landing point until released.
    if (pause) release();
    replaying.handOff();
  };
  for (;;) {
    if (options.cancelled?.() === true) {
      throw new StoreError(status.CANCELLED, "block shutdown (immediate)", { kind: "cancelled" });
    }
    const horizon = replaying?.stampHorizon();
    if (horizon !== undefined) {
      const now = guest.stamp();
      if (now === undefined) throw unexported(horizon);
      if (now > horizon) throw unitRefused(horizon, now);
      if (now === horizon) land();
    }
    let short: bigint | undefined;
    let budget: bigint;
    let why: unknown;
    let line: number | undefined;
    const recorded = replays() ? (replaying as ReplayingStore).replayTurn() : undefined;
    if (recorded !== undefined) {
      ({ budget, woke: why, line } = recorded);
      const target = replaying?.stampHorizon();
      if (target !== undefined) {
        const now = guest.stamp() ?? 0n;
        if (now + budget > target) short = target - now;
      }
    } else if (replays() && !(replaying as ReplayingStore).handsOff()) {
      // A whole-run replay whose transcript ends at a boundary: the
      // recorded run ended there.
      return 0;
    } else if (replays() && replaying?.stampHorizon() !== undefined) {
      // A seek to a unit that ran out has not landed.
      throw unitRefused(replaying.stampHorizon() as bigint, guest.stamp() ?? 0n);
    } else {
      // Live (a seek's prefix ending at this boundary goes live here).
      if (replaying !== undefined && replaying.handsOff()) replaying.handOff();
      if (state.kind === "idle" && state.woke === undefined) {
        // A seek that handed off at an idle boundary waits for its wake
        // set now: its prefix evaluated none.
        state = { kind: "idle", woke: options.idleWait() };
      } else if (state.kind === "stopped" && state.held) {
        // One that handed off at a replayed stop keeps the stop hold.
        release();
        state = { kind: "stopped", held: false };
      }
      const remainder = state.kind === "running" ? state.remainder : undefined;
      if (state.kind === "running") state = { kind: "running" };
      budget = remainder ?? spec.quantum;
      why = nextWoke(state);
      line = recording?.recordTurn(budget, why);
    }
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
      result = guest.turn(short ?? budget);
    } finally {
      turns.end();
    }
    const stamped = guest.stamp();
    count += 1;
    options.meter?.(count, stamped);
    if (short !== undefined && result === RUNNING) {
      // The split turn spent its short budget: it lands at the stamp. The
      // recorded turned line belongs to the whole turn; the rest of it is
      // a continuation, run live with the remaining budget.
      const target = replaying?.stampHorizon() ?? 0n;
      if (stamped !== target) throw unitRefused(target, stamped ?? 0n);
      replaying?.checkSplit(target);
      land();
      state = { kind: "running", remainder: budget - short };
      continue;
    }
    let turned: number | undefined;
    // Whether the turned line was replayed: then no wake is evaluated and
    // no hold waited on here, even when it was the prefix's last line — a
    // seek hands off at the top of the next iteration first, so its
    // re-armed wake set, watches and resumed mounts are in place before
    // the Block idles or holds (as natively, where the transcript is still
    // replaying until `next_turn` hands off).
    const replayedEnd = replays();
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
    const target = replaying?.stampHorizon();
    if (target !== undefined && (result === FINISHED || result === STOPPED)) {
      const now = stamped ?? 0n;
      if (now < target) throw unitRefused(target, now);
      if (result === FINISHED) land();
    }
    switch (result) {
      case RUNNING:
        state = { kind: "running" };
        break;
      case IDLE:
        // Under replay no wake is evaluated: the next recorded turn is
        // called at once.
        state = replayedEnd ? { kind: "idle" } : { kind: "idle", woke: options.idleWait() };
        break;
      case FINISHED:
        return 0;
      case STOPPED: {
        // The stop hold. Replayed, it holds until the seek (if any) goes
        // live.
        if (!replayedEnd) release();
        state = { kind: "stopped", held: replayedEnd };
        break;
      }
      default:
        throw new Error(`turn returned ${result}, not 0, 1, 2 or 3`);
    }
  }
}
