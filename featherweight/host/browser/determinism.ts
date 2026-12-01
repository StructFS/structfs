// Deterministic sources: the browser half of spec 12's determinism
// feature, bit-identical to the native runtime's.
//
// Same seed, same block, same run — on either host. The derivations are
// pinned, not merely similar: per-block state is `seed ^ fnv1a64(block
// key)`, the entropy stream is splitmix64 in little-endian words, uuids
// are sixteen seeded bytes with the RFC 4122 version/variant bits set,
// and the virtual clock starts at 2000-01-01T00:00:00Z advancing one
// millisecond per read (`time/after/{ms}` advances it `ms` ticks). The
// committed seeded fixture pins all of it cross-host: a recording of
// the seeded probe made here — canonical JSON (transcript.ts), the
// native refusal messages (iso-store.ts) — is byte-identical to the one
// the native runtime recorded, and test/determinism.test.ts compares
// the raw text. The shared iso-parity fixture extends the same check
// to the rest of the /iso surface.
//
// A seek (spec 12) fast-forwards fresh sources past the replayed prefix
// (`fastForward`, sized by transcript.ts `preambleProfile`), so the
// live continuation draws exactly what a straight run would have.
//
// Values that exceed 2^53 (the nanosecond clock, signed 64-bit ints)
// travel as RawJson so no JavaScript number ever rounds them.

import { fnv1a64, splitmix64, splitmix64Skip } from "./hash.ts";
import { RawJson } from "./structfs-host.ts";

const EPOCH_NS = 946_684_800_000_000_000n; // 2000-01-01T00:00:00Z
const TICK_NS = 1_000_000n; // 1ms per read

/// Seeded time and entropy for one block: what `/iso/time` and
/// `/iso/random` answer under determinism.
export class SeededSources {
  private readonly entropy: { value: bigint };
  private ticks = 0n;
  /// Ticks advanced that no transcript line records yet.
  private unrecorded = 0n;

  /// The sources for `block` (its assembly-scoped transcript key) under
  /// `seed` — the same stream the native runtime derives.
  constructor(seed: bigint | number, block: string) {
    this.entropy = { value: BigInt.asUintN(64, BigInt(seed) ^ fnv1a64(block)) };
  }

  /// The next `n` deterministic bytes.
  entropyBytes(n: number): number[] {
    const bytes: number[] = [];
    while (bytes.length < n) {
      let word = splitmix64(this.entropy);
      for (let i = 0; i < 8; i += 1) {
        bytes.push(Number(word & 0xffn));
        word >>= 8n;
      }
    }
    bytes.length = n;
    return bytes;
  }

  /// A seeded v4-shaped uuid: sixteen entropy bytes with the RFC 4122
  /// version and variant bits set, as the native runtime builds it.
  uuid(): string {
    const bytes = this.entropyBytes(16);
    bytes[6] = ((bytes[6] ?? 0) & 0x0f) | 0x40;
    bytes[8] = ((bytes[8] ?? 0) & 0x3f) | 0x80;
    const hex = bytes.map((b) => b.toString(16).padStart(2, "0")).join("");
    return (
      `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-` +
      `${hex.slice(16, 20)}-${hex.slice(20)}`
    );
  }

  /// A seeded signed 64-bit integer (eight entropy bytes, little-endian),
  /// exact regardless of magnitude.
  int(): RawJson {
    const bytes = this.entropyBytes(8);
    let word = 0n;
    for (let i = 7; i >= 0; i -= 1) {
      word = (word << 8n) | BigInt(bytes[i] ?? 0);
    }
    return new RawJson(BigInt.asIntN(64, word).toString());
  }

  /// The virtual now in unix nanoseconds; every read advances the clock
  /// one tick, so time observably moves. Saturates at i64::MAX
  /// nanoseconds, as the native clock does, instead of growing past what
  /// a native integer holds.
  nowUnixNs(): RawJson {
    const ns = saturate(EPOCH_NS + TICK_NS * this.ticks);
    this.advance(1n);
    return new RawJson(ns.toString());
  }

  /// Advance the tick count, saturating at i64::MAX.
  private advance(by: bigint): void {
    this.ticks = saturate(this.ticks + by);
  }

  /// The virtual now as ISO 8601 with millisecond precision — the
  /// format both hosts pin for seeded `time/now`.
  nowIso(): string {
    const ns = this.nowUnixNs();
    return new Date(Number(BigInt(ns.text) / 1_000_000n)).toISOString();
  }

  /// Virtual nanoseconds since block start; consumes one tick.
  monotonicNs(): RawJson {
    const ns = BigInt(this.nowUnixNs().text) - EPOCH_NS;
    return new RawJson(ns.toString());
  }

  /// `time/after/{ms}` under the virtual clock: the wait completes at
  /// once, having advanced virtual time by the requested span.
  /// `ms` is exact (BigInt) whatever its size; callers refuse spans past
  /// [`MAX_AFTER_MS`] before calling.
  advanceAfter(ms: bigint | number): void {
    this.advance((BigInt(ms) * 1_000_000n) / TICK_NS);
  }

  /// The virtual `iso/time/monotonic` now, peeked: without the tick a
  /// read takes (spec 16).
  peekMonotonicNs(): bigint {
    return TICK_NS * this.ticks;
  }

  /// A turn-driven Block's Seeded idle wait (spec 16, *Turns Under
  /// Determinism*): the clock advanced (without a read's tick, in whole
  /// ticks rounded up, never back) to at least `monotonicNs`. No operation
  /// accounts for the advance, so it is counted for the transcript to
  /// record on the next operation line (`takeUnrecordedNs`) — the native
  /// `advance_monotonic_to`.
  advanceMonotonicTo(monotonicNs: bigint): void {
    const ns = monotonicNs - this.peekMonotonicNs();
    if (ns <= 0n) return;
    const ticks = (ns + TICK_NS - 1n) / TICK_NS;
    this.advance(ticks);
    this.unrecorded += ticks;
  }

  /// The virtual time advanced that no transcript line records yet, in
  /// nanoseconds, now taken (spec 16, *Clock advances*).
  takeUnrecordedNs(): bigint {
    const ns = this.unrecorded * TICK_NS;
    this.unrecorded = 0n;
    return ns;
  }

  /// What a checkpoint holds of these sources (spec 16, *What a checkpoint
  /// holds*): `{entropy, clock_ticks, advance_ns}` — the splitmix64 state,
  /// the virtual clock's tick count, and the advance no transcript line
  /// carries yet — as natively. Nothing is taken: the Block cannot tell.
  export(): Record<string, bigint> {
    return { entropy: this.entropy.value, clock_ticks: this.ticks, advance_ns: this.unrecorded * TICK_NS };
  }

  /// Continue from what [`export`] captured: the entropy stream, the tick
  /// count, and the advance the Block's next recorded operation line
  /// carries.
  import(state: { entropy: bigint; clockTicks: bigint; advanceNs: bigint }): void {
    this.entropy.value = BigInt.asUintN(64, state.entropy);
    this.ticks = saturate(state.clockTicks);
    this.unrecorded = state.advanceNs / TICK_NS;
  }

  /// Fast-forward past a replayed prefix (spec 12 seek): `words`
  /// entropy draws (a jump, modulo 2^64 as natively) and `ticks` clock
  /// reads (saturating).
  fastForward(words: bigint | number, ticks: bigint | number): void {
    const count = typeof words === "bigint" ? words : BigInt(Math.max(0, Math.floor(words)));
    splitmix64Skip(this.entropy, count < 0n ? 0n : count);
    this.advance(BigInt(ticks));
  }
}

const I64_MAX = 2n ** 63n - 1n;

/// Where a Seeded idle wait leaves a Block's virtual clock (spec 16,
/// *Turns Under Determinism*; the native `seeded_idle_until`): the
/// instant to advance it to. `now` is the virtual now at the idle return,
/// `earliest` the instant of its earliest time wake, `waited` the wall
/// nanoseconds the wait lasted, and `ready` whether an input was already
/// ready, so the Block did not wait.
///
/// - A time wake already due (`earliest <= now`) is reached as it stands.
/// - A ready input leaves the clock at `now`.
/// - A wait that lasted the whole span is the time wake firing, whatever
///   ended it: the clock reaches `earliest`.
/// - An input that woke the Block sooner advances it by the wall time
///   waited, in whole ticks, kept below `earliest`.
export function seededIdleUntil(now: bigint, earliest: bigint, waited: bigint, ready: boolean): bigint {
  const span = earliest - now;
  if (span <= 0n) return earliest;
  if (ready) return now;
  if (waited >= span) return earliest;
  const whole = waited < 0n ? 0n : (waited / TICK_NS) * TICK_NS;
  return now + whole;
}

const saturate = (n: bigint): bigint => (n > I64_MAX ? I64_MAX : n);

/// The longest `time/after/{ms}` wait either host accepts: the span whose
/// nanoseconds still fit an i64 (about 292 years) — the native runtime's
/// `determinism::MAX_AFTER_MS`. Longer waits are refused with
/// [`AFTER_TOO_LONG`] as an invalid argument, identically on both hosts.
export const MAX_AFTER_MS = I64_MAX / 1_000_000n;

/// The refusal message for a wait past [`MAX_AFTER_MS`].
export const AFTER_TOO_LONG = `time/after: duration exceeds ${MAX_AFTER_MS} ms`;
