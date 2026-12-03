// Breakpoints (isotope/spec/16-turns-and-checkpoints.md, *Breakpoints*),
// ported from the native runtime's `breakpoint.rs`.
//
// A breakpoint stops a Block exactly at a point named in one of its units
// (or the runtime's `time`). It is runtime state, kept per Block beside its
// holds (instance.ts) and served at `blocks/<b>/breakpoints` by the
// management store (manage.ts), so a held instance takes one as readily as
// a running one.
//
// Every breakpoint follows one lifecycle. A write takes effect at the
// Block's next boundary — at once when no turn of it is in flight and it
// does not replay, otherwise when the turn returns (or the replay hands
// off) — and one the counters have already reached then is **missed**:
// removed and reported in `turn.missed`. Before each ordinary live turn the
// driver **trims** it toward the nearest breakpoint in each unit (the
// primary's lowers the budget; another's is a limit), and after it every
// breakpoint whose counter reached its `at` is **hit**: removed, reported in
// `turn.hit`, and the Block takes its stop hold (by the turn's result).

import { counterOf, u64Of, u64Value, type Stamp } from "./stamp.ts";
import { status, StoreError } from "./structfs-host.ts";
import { TIME_UNIT } from "./turns.ts";

/// The most breakpoints one Block holds (`resource_limit` past them).
export const MAX_BREAKPOINTS = 64;
/// The most missed breakpoints `turn.missed` keeps (the most recent).
export const MAX_MISSED = 64;

/// One breakpoint: its unit, always named (the primary's included), and
/// the counter it stops at.
export interface Breakpoint {
  unit: string;
  at: bigint;
}

/// `{unit, at}`, as `breakpoints/<id>` reads.
export const breakpointValue = (breakpoint: Breakpoint): Record<string, unknown> => ({
  at: u64Value(breakpoint.at),
  unit: breakpoint.unit,
});

/// The listing entry of one hit or missed: `{id, unit, at}`, its id a
/// canonical-decimal string.
const reported = (id: bigint, breakpoint: Breakpoint): Record<string, unknown> => ({
  at: u64Value(breakpoint.at),
  id: id.toString(),
  unit: breakpoint.unit,
});

/// Where a Block stands, for its breakpoints: its counters (`stamp`), its
/// primary unit's name, and its virtual clock (`time`), when it has one.
export interface Counters {
  stamp: Stamp | undefined;
  primary: string;
  time: bigint | undefined;
}

/// The counter in `unit` now (undefined: the Block counts none there).
export function counterAt(now: Counters, unit: string): bigint | undefined {
  if (unit === TIME_UNIT) return now.time;
  if (now.stamp === undefined) return undefined;
  return counterOf(now.stamp, unit === now.primary ? undefined : unit, now.primary);
}

/// Ascending numeric id order.
const byId = (a: [bigint, unknown], b: [bigint, unknown]): number => (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0);

/// One Block's breakpoints.
export class Breakpoints {
  /// In force, by id.
  private set = new Map<bigint, Breakpoint>();
  /// Written, not yet in force: they take effect at the Block's next
  /// boundary (or its handoff, while it replays).
  private pending = new Map<bigint, Breakpoint>();
  /// The next id to mint.
  private next = 0n;
  /// What the Block is stopped at, in id order.
  private hit: [bigint, Breakpoint][] = [];
  /// Missed breakpoints, oldest first, with the counter each was missed
  /// at: until the Block's next release.
  private missed: [bigint, Breakpoint, bigint][] = [];

  /// Whether the Block has any breakpoint, or has minted one (a checkpoint
  /// then holds its breakpoints).
  any(): boolean {
    return this.next > 0n || this.set.size > 0 || this.pending.size > 0;
  }

  /// Mint a breakpoint: pending until the Block's next boundary. Past
  /// `MAX_BREAKPOINTS` it is `resource_limit`.
  add(breakpoint: Breakpoint): bigint {
    if (this.set.size + this.pending.size >= MAX_BREAKPOINTS) {
      throw new StoreError(status.RESOURCE_LIMIT, `a block holds at most ${MAX_BREAKPOINTS} breakpoints`, {
        kind: "resource_limit",
      });
    }
    const id = this.next;
    this.next += 1n;
    this.pending.set(id, breakpoint);
    return id;
  }

  /// Whether a breakpoint in force satisfies `test`.
  anyInForce(test: (breakpoint: Breakpoint) => boolean): boolean {
    return [...this.set.values()].some(test);
  }

  /// The breakpoint `id`, in force or pending.
  get(id: bigint): Breakpoint | undefined {
    return this.set.get(id) ?? this.pending.get(id);
  }

  /// Delete `id`; `false` when it is gone.
  delete(id: bigint): boolean {
    return this.set.delete(id) || this.pending.delete(id);
  }

  /// Delete every breakpoint.
  clear(): void {
    this.set.clear();
    this.pending.clear();
  }

  /// The listing: every breakpoint, in force or pending, by id.
  ids(): bigint[] {
    return [...this.set.keys(), ...this.pending.keys()].sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
  }

  /// The pending breakpoints take effect at a boundary at which the Block
  /// stands at `now`: one whose `at` the counters have reached is missed
  /// (removed, reported); the rest are in force. One in force that the
  /// counters reached without a hit (a turn that is never trimmed passed
  /// it) is missed too: no breakpoint already passed is ever in force.
  takeEffect(now: Counters): void {
    const reached = (breakpoint: Breakpoint): bigint | undefined => {
      const counter = counterAt(now, breakpoint.unit);
      return counter !== undefined && counter >= breakpoint.at ? counter : undefined;
    };
    const missed: [bigint, Breakpoint][] = [];
    for (const [id, breakpoint] of [...this.set]) {
      if (reached(breakpoint) !== undefined) {
        this.set.delete(id);
        missed.push([id, breakpoint]);
      }
    }
    for (const [id, breakpoint] of this.pending) {
      if (reached(breakpoint) !== undefined) missed.push([id, breakpoint]);
      else this.set.set(id, breakpoint);
    }
    this.pending = new Map();
    missed.sort(byId);
    for (const [id, breakpoint] of missed) {
      this.missed.push([id, breakpoint, reached(breakpoint) ?? breakpoint.at]);
      while (this.missed.length > MAX_MISSED) this.missed.shift();
    }
  }

  /// The nearest breakpoint in force in each unit: the distance from `now`
  /// to it, by unit (what trims the next ordinary turn). Never 0: one
  /// already reached is not in force (`takeEffect`), and an ordinary turn
  /// always has a positive budget.
  nearest(now: Counters): Map<string, bigint> {
    const nearest = new Map<string, bigint>();
    for (const breakpoint of this.set.values()) {
      const counter = counterAt(now, breakpoint.unit);
      if (counter === undefined) continue;
      const distance = breakpoint.at > counter ? breakpoint.at - counter : 0n;
      if (distance === 0n) continue;
      const known = nearest.get(breakpoint.unit);
      nearest.set(breakpoint.unit, known === undefined || distance < known ? distance : known);
    }
    return nearest;
  }

  /// After an ordinary turn, at a boundary at which the Block stands at
  /// `now`: every breakpoint in force whose counter reached its `at` is hit
  /// — removed, and (unless `dropped`, the run being over) listed in `hit`,
  /// in id order. Then what was written during the turn takes effect.
  /// Answers whether any was hit.
  evaluate(now: Counters, dropped: boolean): boolean {
    const hit: [bigint, Breakpoint][] = [];
    for (const [id, breakpoint] of [...this.set]) {
      const counter = counterAt(now, breakpoint.unit);
      if (counter !== undefined && counter >= breakpoint.at) {
        this.set.delete(id);
        hit.push([id, breakpoint]);
      }
    }
    hit.sort(byId);
    const any = hit.length > 0;
    if (any && !dropped) this.hit = hit;
    this.takeEffect(now);
    return any && !dropped;
  }

  /// The Block is released (its stop hold resumed, or the last hold on its
  /// instance released): `hit` and `missed` are cleared.
  released(): void {
    this.hit = [];
    this.missed = [];
  }

  /// A step runs: `hit` is cleared.
  stepped(): void {
    this.hit = [];
  }

  /// Whether the Block is stopped at breakpoints.
  isHit(): boolean {
    return this.hit.length > 0;
  }

  /// `turn.hit`, when the Block is stopped at breakpoints.
  hitValue(): unknown[] | undefined {
    return this.hit.length === 0 ? undefined : this.hit.map(([id, breakpoint]) => reported(id, breakpoint));
  }

  /// `turn.missed`, when any was missed since the last release.
  missedValue(): unknown[] | undefined {
    if (this.missed.length === 0) return undefined;
    return this.missed.map(([id, breakpoint, stamp]) => ({ ...reported(id, breakpoint), stamp: u64Value(stamp) }));
  }

  /// What a checkpoint holds (spec 16, *What a checkpoint holds*): `{set,
  /// next, hit?}`, its `set` what is in force once every written
  /// breakpoint has taken effect at `now` (a capture runs at a boundary): a
  /// pending one the counters already reached would be missed there, so it
  /// is not held.
  capture(now: Counters): Record<string, unknown> {
    const set: Record<string, unknown> = {};
    for (const [id, breakpoint] of [...this.set, ...this.pending].sort(byId)) {
      const counter = counterAt(now, breakpoint.unit);
      if (counter === undefined || counter < breakpoint.at) set[id.toString()] = breakpointValue(breakpoint);
    }
    const value: Record<string, unknown> = { next: u64Value(this.next), set };
    const hit = this.hitValue();
    if (hit !== undefined) value["hit"] = hit;
    return value;
  }

  /// A restored Block's breakpoints, from its checkpoint's: the same ids,
  /// minting past `next`, and `hit` as captured. They are in force at
  /// once, or (`replaying`) pending until its handoff, where those the
  /// replay passed are missed.
  static restored(value: unknown, replaying: boolean): Breakpoints | undefined {
    const parsed = parseBreakpoints(value);
    if (parsed === undefined) return undefined;
    const restored = new Breakpoints();
    restored.next = parsed.next;
    restored.hit = parsed.hit;
    if (replaying) restored.pending = parsed.set;
    else restored.set = parsed.set;
    return restored;
  }
}

const isMap = (value: unknown): value is Record<string, unknown> =>
  value !== null && typeof value === "object" && !Array.isArray(value) && !(value instanceof Uint8Array);

/// A canonical decimal id (`1`, never `01`).
const idOf = (text: string): bigint | undefined => (/^(0|[1-9]\d*)$/.test(text) ? BigInt(text) : undefined);

/// `{unit, at}`, as a checkpoint holds one.
function breakpointOf(value: unknown): Breakpoint | undefined {
  if (!isMap(value) || Object.keys(value).some((key) => key !== "unit" && key !== "at")) return undefined;
  const unit = value["unit"];
  const at = u64Of(value["at"]);
  return typeof unit === "string" && at !== undefined ? { unit, at } : undefined;
}

/// A checkpoint's `breakpoints` (`{set, next, hit?}`), its ids canonical
/// decimals below `next`; undefined for any other shape.
export function parseBreakpoints(
  value: unknown,
): { set: Map<bigint, Breakpoint>; next: bigint; hit: [bigint, Breakpoint][] } | undefined {
  if (!isMap(value) || Object.keys(value).some((key) => !["set", "next", "hit"].includes(key))) return undefined;
  const next = u64Of(value["next"]);
  if (next === undefined) return undefined;
  const id = (text: string): bigint | undefined => {
    const n = idOf(text);
    return n !== undefined && n < next ? n : undefined;
  };
  const listed = value["set"];
  if (!isMap(listed)) return undefined;
  const set = new Map<bigint, Breakpoint>();
  for (const [key, entry] of Object.entries(listed)) {
    const n = id(key);
    const breakpoint = breakpointOf(entry);
    if (n === undefined || breakpoint === undefined) return undefined;
    set.set(n, breakpoint);
  }
  const hit: [bigint, Breakpoint][] = [];
  const hits = value["hit"];
  if (hits !== undefined) {
    if (!Array.isArray(hits)) return undefined;
    for (const entry of hits) {
      if (!isMap(entry) || Object.keys(entry).some((key) => !["id", "unit", "at"].includes(key))) return undefined;
      const text = entry["id"];
      const n = typeof text === "string" ? id(text) : undefined;
      const { id: _, ...rest } = entry;
      const breakpoint = breakpointOf(rest);
      if (n === undefined || breakpoint === undefined) return undefined;
      hit.push([n, breakpoint]);
    }
  }
  return { set, next, hit };
}

/// A breakpoint write's payload (`{"unit"?: u, "at": n}`): the unit as
/// written (undefined: the primary) and `at`. Any other shape is
/// `invalid_argument`.
export function breakpointRequest(value: unknown): { unit?: string; at: bigint } {
  const malformed = (): StoreError =>
    new StoreError(
      status.INVALID_ARGUMENT,
      'a breakpoint is {"at": n, "unit"?: u}: n a non-negative integer, u a unit\'s name',
      { kind: "invalid_argument" },
    );
  if (!isMap(value) || Object.keys(value).some((key) => key !== "unit" && key !== "at")) throw malformed();
  const at = u64Of(value["at"]);
  if (at === undefined) throw malformed();
  const unit = value["unit"];
  if (unit === undefined) return { at };
  if (typeof unit !== "string") throw malformed();
  return { unit, at };
}
