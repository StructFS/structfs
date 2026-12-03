// A turn-driven Block's stamp (isotope/spec/16-turns-and-checkpoints.md,
// *The stamp*, *Stamps on entries*), as the native `transcript::Stamp`:
// its counters' values at an import or a turn's return. A Block with one
// unit stamps with its `turn_stamp` alone (an integer on every line); one
// that declares several stamps with a map from every unit's name to its
// counter. Repeat lines hold stamps as arithmetic progressions — one
// `{first, step}`, or one per unit (`Progression`).

import { RawJson } from "./structfs-host.ts";

/** A stamp: one unit's counter, or every declared unit's by name. */
export type Stamp = bigint | { readonly [unit: string]: bigint };

const U64_LIMIT = 2n ** 64n;

/// An unsigned 64-bit integer as a line holds it: a number, or RawJson
/// past 2^53 (both formats parse it so).
export const u64Of = (value: unknown): bigint | undefined => {
  if (typeof value === "number") return Number.isSafeInteger(value) && value >= 0 ? BigInt(value) : undefined;
  if (typeof value === "bigint") return value >= 0n && value < U64_LIMIT ? value : undefined;
  if (value instanceof RawJson && /^\d+$/.test(value.text)) {
    const n = BigInt(value.text);
    return n < U64_LIMIT ? n : undefined;
  }
  return undefined;
};

/// A u64 as a line carries it: exact either way.
export const u64Value = (n: bigint): number | RawJson =>
  n <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(n) : new RawJson(n.toString());

const isMap = (stamp: Stamp): stamp is { readonly [unit: string]: bigint } => typeof stamp !== "bigint";

/// The stamp as a line holds it (keys sorted by the canonical writer).
export function stampValue(stamp: Stamp): unknown {
  if (!isMap(stamp)) return u64Value(stamp);
  return Object.fromEntries(Object.entries(stamp).map(([unit, n]) => [unit, u64Value(n)]));
}

/// A stamp as a line holds it: a non-negative integer, or a map of them
/// (none other is a stamp).
export function stampFrom(value: unknown): Stamp | undefined {
  if (value !== null && typeof value === "object" && !(value instanceof RawJson)) {
    if (Array.isArray(value) || value instanceof Uint8Array) return undefined;
    const map: Record<string, bigint> = {};
    for (const [unit, n] of Object.entries(value as Record<string, unknown>)) {
      const counter = u64Of(n);
      if (counter === undefined) return undefined;
      map[unit] = counter;
    }
    return map;
  }
  return u64Of(value);
}

/// The counter in `unit` (`undefined`: the primary, which `primary` names
/// for a map). A one-unit stamp is its only unit's, whatever is asked (a
/// single unit's name is never recorded): check `unit` against the Block's
/// declaration first.
export function counterOf(stamp: Stamp, unit: string | undefined, primary: string | undefined): bigint | undefined {
  if (!isMap(stamp)) return stamp;
  const name = unit ?? primary;
  return name === undefined ? undefined : stamp[name];
}

/// Whether two stamps are equal, unit by unit.
export function stampsEqual(a: Stamp | undefined, b: Stamp | undefined): boolean {
  if (a === undefined || b === undefined) return a === b;
  if (!isMap(a) || !isMap(b)) return a === b;
  const keys = Object.keys(a);
  return keys.length === Object.keys(b).length && keys.every((unit) => b[unit] === a[unit]);
}

/// Whether some counter of `a` is below `b`'s in the same unit (an
/// operation stamped so precedes a point at `b`: counters never decrease).
export function anyBelow(a: Stamp, b: Stamp): boolean {
  if (!isMap(a) && !isMap(b)) return a < b;
  if (isMap(a) && isMap(b)) return Object.entries(a).some(([unit, n]) => b[unit] !== undefined && n < (b[unit] as bigint));
  return false;
}

/// The stamp shown in a message: `n`, or `{unit=n, …}` in key order.
export function describeStamp(stamp: Stamp): string {
  if (!isMap(stamp)) return stamp.toString();
  const units = Object.keys(stamp)
    .sort(compareBytes)
    .map((unit) => `${unit}=${stamp[unit]}`);
  return `{${units.join(", ")}}`;
}

/// Order two strings by their UTF-8 bytes (a BTreeMap's order).
export function compareBytes(a: string, b: string): number {
  const x = new TextEncoder().encode(a);
  const y = new TextEncoder().encode(b);
  for (let i = 0; i < Math.min(x.length, y.length); i += 1) {
    if (x[i] !== y[i]) return (x[i] as number) - (y[i] as number);
  }
  return x.length - y.length;
}

// === Progressions (spec 16, *Stamps on entries*) ===

/// A repeat line's stamp progression: the `i`th stamped operation it
/// stands for (from 0) carries `first + i × step` — in its one unit, or in
/// each unit of a map.
export type Progression =
  | { kind: "one"; first: bigint; step: bigint }
  | { kind: "units"; units: Record<string, { first: bigint; step: bigint }> };

/// A repeat line's progression, when it holds one: `{first, step}`, or a
/// map of them by unit (told apart by its values, which are maps, so a
/// unit may be named `first` or `step`).
export function progressionOf(line: unknown): Progression | undefined {
  const stamp = (line as Record<string, unknown>)["stamp"];
  if (stamp === null || typeof stamp !== "object" || Array.isArray(stamp)) return undefined;
  const one = (value: unknown): { first: bigint; step: bigint } | undefined => {
    if (value === null || typeof value !== "object") return undefined;
    const first = u64Of((value as Record<string, unknown>)["first"]);
    const step = u64Of((value as Record<string, unknown>)["step"]);
    return first === undefined || step === undefined ? undefined : { first, step };
  };
  const values = Object.values(stamp as Record<string, unknown>);
  const isPlainMap = (value: unknown): boolean =>
    value !== null && typeof value === "object" && !Array.isArray(value) && !(value instanceof RawJson);
  if (values.length > 0 && values.every(isPlainMap)) {
    const units: Record<string, { first: bigint; step: bigint }> = {};
    for (const [unit, value] of Object.entries(stamp as Record<string, unknown>)) {
      const progression = one(value);
      if (progression === undefined) return undefined;
      units[unit] = progression;
    }
    return { kind: "units", units };
  }
  const single = one(stamp);
  return single === undefined ? undefined : { kind: "one", ...single };
}

/// The stamp of the `n`th stamped operation of a progression.
export function nthStamp(progression: Progression, n: bigint): Stamp {
  if (progression.kind === "one") return progression.first + n * progression.step;
  return Object.fromEntries(
    Object.entries(progression.units).map(([unit, { first, step }]) => [unit, first + n * step]),
  );
}

/// `b − a` unit by unit, when `b` is at or past `a` in every unit of the
/// same shape (a progression's step).
function stepBetween(a: Stamp, b: Stamp): Stamp | undefined {
  if (!isMap(a) && !isMap(b)) return b >= a ? b - a : undefined;
  if (isMap(a) && isMap(b) && Object.keys(a).length === Object.keys(b).length) {
    const step: Record<string, bigint> = {};
    for (const [unit, n] of Object.entries(a)) {
      const m = b[unit];
      if (m === undefined || m < n) return undefined;
      step[unit] = m - n;
    }
    return step;
  }
  return undefined;
}

/// `first + count × step`, unit by unit.
function stepped(first: Stamp, step: Stamp, count: bigint): Stamp | undefined {
  if (!isMap(first) && !isMap(step)) return first + count * step;
  if (isMap(first) && isMap(step)) {
    const at: Record<string, bigint> = {};
    for (const [unit, f] of Object.entries(first)) {
      const s = step[unit];
      if (s === undefined) return undefined;
      at[unit] = f + count * s;
    }
    return at;
  }
  return undefined;
}

/// A repeat line's stamp progression as a recorder builds it: the first
/// stamp, the step (known from the second), and how many stamped
/// operations it holds — the native `Stamps`, in every unit.
export class Stamps {
  private first: Stamp | undefined;
  private step: Stamp | undefined;
  private count = 0n;

  /// Whether an operation stamped `stamp` (or not stamped) continues it.
  fits(stamp: Stamp | undefined): boolean {
    if (stamp === undefined || this.first === undefined) return true;
    if (this.step === undefined) return stepBetween(this.first, stamp) !== undefined;
    return stampsEqual(stepped(this.first, this.step, this.count), stamp);
  }

  /// Count an operation that fits.
  take(stamp: Stamp | undefined): void {
    if (stamp === undefined) return;
    if (this.first === undefined) this.first = stamp;
    else if (this.step === undefined) this.step = stepBetween(this.first, stamp);
    this.count += 1n;
  }

  /// The repeat line's `stamp`, once it has a first.
  value(): unknown {
    const first = this.first;
    if (first === undefined) return undefined;
    const one = (f: bigint, s: bigint): unknown => ({ first: u64Value(f), step: u64Value(s) });
    if (!isMap(first)) return one(first, this.step !== undefined && !isMap(this.step) ? this.step : 0n);
    const steps = this.step !== undefined && isMap(this.step) ? this.step : undefined;
    return Object.fromEntries(Object.entries(first).map(([unit, f]) => [unit, one(f, steps?.[unit] ?? 0n)]));
  }
}
