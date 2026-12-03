// Several units, targets in any unit, breakpoints and the `time` unit
// (spec 16, *The manifest*, *In any unit*, *The `time` unit*,
// *Breakpoints*) in the browser host, against `turn-counter-units` — the
// browser counterparts of featherweight-runtime's tests 33–49, each named
// after its spec number — and the cross-host fixture
// `turns-units-recorded.jsonl` (test 39), which the native runtime records.

import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";

import { NullConsole } from "../console.ts";
import { prepareBlock } from "../run-block.ts";
import { counterOf, stampFrom, stampsEqual, type Stamp } from "../stamp.ts";
import { instantiate, status, StoreError, type HostStore, type StoreValue } from "../structfs-host.ts";
import { fromJsonl, operations, stampOf, toJsonl, type TranscriptLine } from "../transcript.ts";
import {
  checkCounters,
  manifestTurn,
  stampReader,
  turnDeclaration,
  UnitsMismatch,
  unitsKeys,
  type TurnSpec,
} from "../turns.ts";
import { moduleExports, type ExportShape } from "../wasm-module.ts";

export const fixture = (name: string): Promise<Buffer> => readFile(new URL(`./fixtures/${name}`, import.meta.url));
export const units = (): Promise<Buffer> => fixture("turn-counter-units.wasm");

/// The cross-host run (featherweight-runtime's `tests/turns_cross_host.rs`
/// `record_units`): seed 7, block `cross-host/counter`, to 12000 ticks,
/// deadlines 10 ms ahead, its own first breakpoint at tick 1.
export const DETERMINISM = { seed: 7, block: "cross-host/counter" };
export const UNITS_ARGS = ["12000", "10", "1"];

/// A console that is never ready: an idle counter's console watch never
/// fires, so its idle phases wait out their deadlines.
export class QuietConsole extends NullConsole {
  override readiness(): { readable: number; eof: boolean } {
    return { readable: 0, eof: false };
  }
}

const isError = (code: number, message?: RegExp) => (error: unknown) =>
  error instanceof StoreError && error.code === code && (message === undefined || message.test(error.message));

// === 41. Unit declarations are validated at load ===

const global = (type: "i64" | "i32" = "i64", mutable = true): ExportShape => ({ kind: "global", type, mutable });
const LIMIT: ExportShape = { kind: "func", params: ["i32", "i64"], results: [] };

/// Declare `turn` (as JSON text) against `exports`, as a load does.
function declare(turn: string, exports: Record<string, ExportShape>): TurnSpec | undefined {
  const text = `{"serialization": "application/json", "turn": ${turn}}`;
  return turnDeclaration(JSON.parse(text) as Record<string, unknown>, true, {
    text,
    exports: new Map(Object.entries(exports)),
  });
}

test("41. unit declarations are validated at load", async () => {
  const good = { turn_stamp: global(), beat_stamp: global(), turn_limit: LIMIT };
  for (const [turn, exports, why] of [
    ['{"unit": "t", "units": {"t": "turn_stamp"}}', good, /never both/],
    ['{"units": {"t": "turn_stamp", "t": "beat_stamp"}, "primary": "t"}', good, /repeats the unit `t`/],
    ['{"units": {"a@b": "turn_stamp"}}', good, /not a unit name/],
    ['{"units": {"a=b": "turn_stamp"}}', good, /not a unit name/],
    ['{"units": {"a/b": "turn_stamp"}}', good, /not a unit name/],
    ['{"units": {"": "turn_stamp"}}', good, /not a unit name/],
    ['{"units": {"a\\u0007": "turn_stamp"}}', good, /not a unit name/],
    [`{"units": {"${"u".repeat(65)}": "turn_stamp"}}`, good, /not a unit name/],
    ['{"units": {"time": "turn_stamp"}}', good, /not a unit name/],
    ['{"unit": "time"}', good, /may not be `time`/],
    ['{"units": {}}', good, /map 1 to 8/],
    ['{"units": []}', good, /map 1 to 8/],
    [
      '{"units": {"a": "a", "b": "b", "c": "c", "d": "d", "e": "e", "f": "f", "g": "g", "h": "h", "t": "turn_stamp"}, "primary": "t"}',
      good,
      /map 1 to 8/,
    ],
    ['{"units": {"t": 5}}', good, /must name its counter's global/],
    ['{"units": {"t": "turn_stamp", "b": "missing"}, "primary": "t"}', good, /does not export/],
    ['{"units": {"t": "turn_stamp", "b": "turn_limit"}, "primary": "t"}', good, /not a global/],
    ['{"units": {"t": "turn_stamp", "b": "beat_stamp"}, "primary": "t"}', { ...good, beat_stamp: global("i64", false) }, /not a mutable i64/],
    ['{"units": {"t": "turn_stamp", "b": "beat_stamp"}, "primary": "t"}', { ...good, beat_stamp: global("i32") }, /not a mutable i64/],
    ['{"units": {"t": "turn_stamp", "u": "turn_stamp"}, "primary": "t"}', good, /same global/],
    ['{"units": {"t": "turn_stamp", "b": "beat_stamp"}}', good, /must name the primary unit/],
    ['{"units": {"t": "turn_stamp", "b": "beat_stamp"}, "primary": "v"}', good, /names no unit/],
    ['{"units": {"t": "turn_stamp", "b": "beat_stamp"}, "primary": "b"}', good, /must be `turn_stamp`/],
    ['{"unit": "t", "primary": "t"}', good, /beside `turn.unit`/],
    [
      '{"units": {"t": "turn_stamp", "b": "beat_stamp"}, "primary": "t"}',
      { turn_stamp: global(), beat_stamp: global() },
      /does not export `turn_limit`/,
    ],
    [
      '{"units": {"t": "turn_stamp", "b": "beat_stamp"}, "primary": "t"}',
      { ...good, turn_limit: { kind: "func", params: ["i32", "i32"], results: [] } },
      /must be exported as \(i32, i64\) -> \(\)/,
    ],
    // One unit may export `turn_limit`, typed the same way.
    ['{"unit": "t"}', { turn_limit: { kind: "func", params: ["i64"], results: [] } }, /must be exported as/],
  ] as [string, Record<string, ExportShape>, RegExp][]) {
    assert.throws(() => declare(turn, exports), isError(status.INVALID_ARGUMENT, why), turn);
  }
  // The primary first, the others by their names' bytes.
  const spec = declare(
    '{"units": {"z": "z_n", "ticks": "turn_stamp", "beats": "b"}, "primary": "ticks"}',
    { turn_stamp: global(), z_n: global(), b: global(), turn_limit: LIMIT },
  ) as TurnSpec;
  assert.deepEqual(
    spec.units.map(({ name }) => name),
    ["ticks", "beats", "z"],
  );
  // One unit in `units` needs no primary, and no `turn_limit`.
  assert.equal(declare('{"units": {"t": "turn_stamp"}}', { turn_stamp: global() })?.legacy, false);
  // A legacy unit needs no `turn_stamp` export.
  assert.equal(declare('{"unit": "t"}', {})?.legacy, true);
  // The repeated key is found in the text even past other objects.
  assert.deepEqual(unitsKeys('{"a": {"units": {"x": 1}}, "turn": {"q": [1, {"y": 2}], "units": {"t": "a", "t": "b"}}}'), [
    "t",
    "t",
  ]);
  assert.equal(manifestTurn({ turn: { units: { t: "turn_stamp" } } })?.unit, "t");
  // The fixture loads, its exports read from its binary.
  const bytes = await units();
  const exports = moduleExports(new Uint8Array(bytes));
  assert.deepEqual(exports.get("beat_stamp"), global());
  assert.deepEqual(exports.get("turn_limit"), LIMIT);
  const guest = await instantiate(bytes, { read: () => undefined, write: (path: string) => path });
  const loaded = turnDeclaration(guest.manifest(), guest.exportsTurn, {
    text: guest.manifestText() as string,
    exports,
  }) as TurnSpec;
  assert.deepEqual(loaded.units, [
    { name: "ticks", counter: "turn_stamp" },
    { name: "beats", counter: "beat_stamp" },
  ]);
  checkCounters(exports, loaded);
});

// === 39. A multi-unit transcript replays ===

/// Replay `jsonl` with `artifact`: the run's exit code, or what it threw.
async function replayUnits(jsonl: string, artifact: Buffer = undefined as unknown as Buffer): Promise<unknown> {
  try {
    const block = await prepareBlock(artifact ?? (await units()), {
      replay: jsonl,
      args: UNITS_ARGS,
      determinism: DETERMINISM,
    });
    const code = block.run();
    const divergence = block.built.replaying?.divergence();
    if (divergence !== undefined) return new Error(divergence);
    assert.equal(block.built.replaying?.remaining(), 0);
    return code;
  } catch (error) {
    return error;
  }
}

test("39. a multi-unit transcript replays, and its declaration is checked", async () => {
  const native = (await fixture("turns-units-recorded.jsonl")).toString();
  const lines = fromJsonl(native);
  // The native recording: a compat record with `units`, turn lines with
  // `limits`, stamp maps, and repeat lines holding a progression per unit.
  assert.deepEqual(lines[0], { op: "compat", replay_key: "turn-counter-units/1", units: ["ticks", "beats"] });
  assert.ok(lines.some((line) => (line as unknown as Record<string, unknown>)["limits"] !== undefined));
  const repeats = lines.filter((line) => (line.op as string) === "repeat" && (line as { stamp?: unknown }).stamp !== undefined);
  assert.ok(repeats.length > 0);
  for (const { entry } of operations(lines)) {
    if (entry.op === "read" || entry.op === "write" || (entry.op as string) === "turned") {
      const stamp = stampOf(entry);
      assert.ok(stamp !== undefined && typeof stamp !== "bigint", JSON.stringify(entry));
    }
  }
  // It replays whole, every limit armed and every stamp map compared (the
  // recorder's side, repeat lines included, is test 39's cross-host half:
  // this host records the same run byte for byte).
  assert.equal(await replayUnits(native), 0);
  // An edited `beats` stamp diverges at its entry.
  const at = lines.findIndex((line) => line.op === "read" && (line as { path?: string }).path === "iso/random/int");
  const edited = lines.map((line, i) => {
    if (i !== at) return line;
    const stamp = stampFrom((line as { stamp?: unknown }).stamp) as Record<string, bigint>;
    return { ...line, stamp: { beats: Number(stamp["beats"]) + 1, ticks: Number(stamp["ticks"]) } };
  });
  const diverged = await replayUnits(toJsonl(edited as TranscriptLine[]));
  assert.ok(diverged instanceof Error, String(diverged));
  assert.match(diverged.message, new RegExp(`replay diverged at entry ${at}: read iso/random/int came at stamp`));
  // An artifact declaring other units is refused before start.
  const other = (await fixture("turns-units-recorded.jsonl"))
    .toString()
    .replace('"units":["ticks","beats"]', '"units":["ticks","bars"]');
  const refused = await replayUnits(other);
  assert.ok(refused instanceof UnitsMismatch, String(refused));
  assert.match(refused.message, /unit declaration mismatch: recorded `ticks, bars`, artifact declares `ticks, beats`/);
});

test("39. a turn line limit outside the declared units diverges", async () => {
  const native = (await fixture("turns-units-recorded.jsonl")).toString();
  const recorded = '"limits":{"beats":9123}';
  assert.ok(native.includes(recorded));
  for (const [limits, unit, n] of [
    ['"limits":{"ticks":3}', "ticks", 3],
    ['"limits":{"bars":4}', "bars", 4],
    ['"limits":{"beats":0}', "beats", 0],
  ] as [string, string, number][]) {
    const failed = await replayUnits(native.replace(recorded, limits));
    assert.ok(failed instanceof StoreError, String(failed));
    assert.match(failed.message, new RegExp(`replay diverged: a turn line limits '${unit}' to ${n}`));
  }
});

// === 40. Single-unit transcripts read unchanged ===

test("40. single-unit transcripts read unchanged", async () => {
  // An integer stamp is the primary unit's, whatever unit is asked.
  assert.equal(counterOf(5n, undefined, "ticks"), 5n);
  assert.equal(counterOf({ ticks: 5n, beats: 7n }, "beats", "ticks"), 7n);
  assert.equal(counterOf({ ticks: 5n, beats: 7n }, undefined, "ticks"), 5n);
  // A one-unit transcript (its compat record without `units`) replayed
  // with the multi-unit artifact is refused, as a declaration mismatch.
  const native = (await fixture("turns-units-recorded.jsonl")).toString();
  const single = native.replace(',"units":["ticks","beats"]', "");
  const refused = await replayUnits(single);
  assert.ok(refused instanceof UnitsMismatch, String(refused));
  assert.match(refused.message, /recorded `one unit`, artifact declares `ticks, beats`/);
  // And the reverse: the multi-unit transcript with a one-unit artifact
  // (its replay key edited to the counter's).
  const reverse = await replayUnits(
    native.replace('"replay_key":"turn-counter-units/1"', '"replay_key":"turn-counter/1"'),
    await fixture("turn-counter.wasm"),
  );
  assert.ok(reverse instanceof UnitsMismatch, String(reverse));
  // A single-unit Block's stamps stay integers (turns.test.ts holds its
  // recordings byte-identical to the native ones).
  const guest = await instantiate(await fixture("turn-counter.wasm"), { read: () => undefined, write: (p: string) => p });
  const spec = turnDeclaration(guest.manifest(), true) as TurnSpec;
  assert.equal(typeof stampReader(spec, guest)(), "bigint");
});

// === 33. Split turns reach the same state in every unit ===

/// The fixture's world, answered deterministically, keeping the
/// operations the guest made.
class World implements HostStore {
  woke: unknown = { reason: "start" };
  readonly ops: string[] = [];
  private draws = 0;

  read(path: string): StoreValue | undefined {
    let answer: StoreValue;
    if (path === "iso/turn/woke") return this.woke;
    if (path === "iso/self/args/0") answer = "100000";
    else if (path === "iso/self/args/1") answer = "10";
    else if (path === "iso/random/int") answer = (this.draws += 1) * 7919;
    else if (path === "iso/server/requests/pending") answer = [];
    else if (path === "iso/time/monotonic") answer = 42;
    else return undefined;
    this.ops.push(`read ${path}`);
    return answer;
  }

  write(path: string, value: StoreValue): string {
    this.ops.push(`write ${path} ${JSON.stringify(value)}`);
    return path;
  }
}

const I64_MAX = 2n ** 63n - 1n;

/// A units counter driven by hand over a `World`.
async function handDriven() {
  const world = new World();
  const guest = await instantiate(await units(), world);
  const spec = turnDeclaration(guest.manifest(), true) as TurnSpec;
  const stamp = (): Record<string, bigint> => stampReader(spec, guest)() as Record<string, bigint>;
  /// Its last ordinary result, which tells it a continuation.
  let last = "start";
  const turn = (budget: bigint, beats?: bigint): number => {
    world.woke = { reason: last };
    if (beats !== undefined) guest.turnLimit?.(1, beats);
    const result = guest.turn(budget);
    last = result === 0 ? "budget" : "wake";
    return result;
  };
  const state = () => {
    const memory = new Uint8Array(guest.exports.memory.buffer);
    let hash = 0xcbf29ce484222325n;
    for (const byte of memory) hash = BigInt.asUintN(64, (hash ^ BigInt(byte)) * 0x100000001b3n);
    return { stamp: stamp(), hash, ops: [...world.ops] };
  };
  return { world, stamp, turn, state };
}

test("33. split turns reach the same state in every unit", async () => {
  // Starting points: at 0, inside a coarse step's ticks, and inside a wake
  // turn's beat run (after the idle at 5000 ticks).
  for (const start of [0n, 1234n, 5000n]) {
    for (const [first, target] of [
      [7n, 40n],
      [333n, 1000n],
      [3n, 3n],
    ] as [bigint, bigint][]) {
      const run = async (split: boolean) => {
        const driven = await handDriven();
        while ((driven.stamp()["ticks"] as bigint) < start) {
          const result = driven.turn(start - (driven.stamp()["ticks"] as bigint));
          assert.ok(result === 0 || result === 1, `turn returned ${result}`);
        }
        if (start === 5000n) {
          // The wake turn: stop inside its beat run.
          assert.equal(driven.turn(I64_MAX, 50n), 0);
        }
        driven.world.ops.length = 0;
        const from = driven.stamp()["beats"] as bigint;
        if (split) {
          // A limit in `beats` toward `first`, then the continuation
          // toward the same target, computed from the counters.
          assert.equal(driven.turn(I64_MAX, first), 0);
          const left = from + target - (driven.stamp()["beats"] as bigint);
          if (left > 0n) assert.equal(driven.turn(I64_MAX, left), 0);
        } else {
          assert.equal(driven.turn(I64_MAX, target), 0);
        }
        return driven.state();
      };
      const split = await run(true);
      const whole = await run(false);
      assert.deepEqual(split, whole, `from ${start}: ${first} then to ${target}`);
      // The first stopping point at or past the target (beats are coarse).
      const beats = split.stamp["beats"] as bigint;
      assert.ok(beats >= target, `from ${start}`);
    }
    // `turn(300)` with a limit in `beats`: it ends where the nearer of the
    // two targets is reached, as one turn toward that target alone does.
    for (const limit of [120n, 2000n]) {
      const [both, ticks, beats] = [await handDriven(), await handDriven(), await handDriven()];
      for (const driven of [both, ticks, beats]) {
        while ((driven.stamp()["ticks"] as bigint) < start) driven.turn(start - (driven.stamp()["ticks"] as bigint));
        driven.world.ops.length = 0;
      }
      assert.equal(both.turn(300n, limit), 0);
      ticks.turn(300n);
      beats.turn(I64_MAX, limit);
      const [t, b] = [ticks.state(), beats.state()];
      const nearer = (t.stamp["ticks"] as bigint) <= (b.stamp["ticks"] as bigint) ? t : b;
      assert.deepEqual(both.state(), nearer, `from ${start}, limit ${limit}`);
    }
  }
  // A continuation computed from the counters runs nothing when its
  // counter is already past the target (a coarse step stepped over it).
  const driven = await handDriven();
  assert.equal(driven.turn(I64_MAX, 1n), 0);
  const past = driven.stamp()["beats"] as bigint;
  assert.ok(past >= 1n);
  assert.ok(1n - past <= 0n);
});

// === 47. A turn_limit trap replays as a trap ===

test("47. a turn_limit trap replays as a trap", async () => {
  const native = (await fixture("turns-units-recorded.jsonl")).toString();
  const trapped = await replayUnits(native, await fixture("turn-counter-units-limittrap.wasm"));
  assert.ok(trapped instanceof Error && !(trapped instanceof StoreError), String(trapped));
  assert.match(trapped.message, /unreachable/);
});

// === 34. A seek lands exactly in a second unit ===

/// The units counter's counters from a meter report: `{ticks, beats}`.
const metered = (counters: { name: string; value: bigint }[]): Record<string, bigint> => {
  const stamp: Record<string, bigint> = {};
  for (const { name, value } of counters) stamp[name === "stamp" ? "ticks" : name.replace(/^stamp:/, "")] = value;
  return stamp;
};

/// A straight seeded run of the units counter, recorded here: to 12000
/// ticks, with no breakpoint of its own (a run that stops short of a
/// seek's point refuses the seek), its idle phases waiting out their
/// deadlines.
let straight: string | undefined;
async function straightRecording(): Promise<string> {
  if (straight !== undefined) return straight;
  const block = await prepareBlock(await units(), {
    record: true,
    args: ["12000", "10"],
    determinism: DETERMINISM,
    console: new QuietConsole(),
  });
  assert.equal(block.run(), 0);
  straight = block.built.recording?.jsonl() ?? "";
  return straight;
}

/// Seek the straight units recording to `point`: every stamp the driver
/// metered, the stamp it landed at, and the block.
async function seekUnits(point: { unit: string; at: bigint } | { stamp: bigint }, pause: boolean, replay?: string) {
  const stamps: Record<string, bigint>[] = [];
  let landed: Record<string, bigint> | undefined;
  const block = await prepareBlock(
    await units(),
    {
      replay: replay ?? (await straightRecording()),
      args: ["12000", "10"],
      determinism: DETERMINISM,
      console: new QuietConsole(),
      seekStamp: { ...point, pause },
    },
    {
      drive: {
        meter: (_, counters) => stamps.push(metered(counters)),
        release: () => {
          landed ??= stamps[stamps.length - 1] ?? { ticks: 0n, beats: 0n };
        },
      },
    },
  );
  const code = block.run();
  return { stamps, landed, block, code };
}

/// The first stopping point at which `beats` is at least `at`, in a
/// straight run driven by hand toward it with limits.
async function straightTo(at: bigint): Promise<Record<string, bigint>> {
  const driven = await handDriven();
  for (;;) {
    const left = at - (driven.stamp()["beats"] as bigint);
    if (left <= 0n) return driven.stamp();
    const result = driven.turn(I64_MAX, left);
    assert.ok(result === 0 || result === 1, `turn returned ${result}`);
  }
}

test("34. a seek lands exactly in a second unit", async () => {
  const lines = fromJsonl(await straightRecording());
  const turned = Array.from(operations(lines), ({ entry }) => entry as unknown as Record<string, unknown>)
    .filter((line) => line["op"] === "turned")
    .map((line) => stampFrom(line["stamp"]) as Record<string, bigint>);
  // On a turn boundary, inside a turn, inside the wake turn's beat run
  // (after the idle at 5000 ticks, 8330 beats), and inside a coarse step.
  const boundary = turned[3]?.["beats"] as bigint;
  for (const at of [boundary, 1234n, 8331n + 500n, 2003n]) {
    const { landed } = await seekUnits({ unit: "beats", at }, true);
    assert.deepEqual(landed, await straightTo(at), `beats ${at}`);
    // Run on live from there: the continuation's first turn takes the
    // remainder — the recorded targets less what the short turn spent —
    // and so ends where the recorded turn did.
    const { stamps, code } = await seekUnits({ unit: "beats", at }, false);
    assert.equal(code, 0);
    const landing = stamps.findIndex((stamp) => (stamp["beats"] as bigint) >= at);
    const recordedEnd = turned.find((stamp) => (stamp["beats"] as bigint) >= at);
    // (An empty remainder: the landing was the recorded turn's own end.)
    const next = stampsEqual(stamps[landing], recordedEnd) ? landing : landing + 1;
    assert.deepEqual(stamps[next], recordedEnd, `beats ${at}: the remainder`);
    assert.equal(stamps[stamps.length - 1]?.["ticks"], 12000n);
  }
  // A unit the Block does not declare is `invalid_argument`.
  await assert.rejects(
    async () => {
      const { code } = await seekUnits({ unit: "bars", at: 10n }, true);
      return code;
    },
    isError(status.INVALID_ARGUMENT, /cannot seek to bars 10: the block declares no unit 'bars' \(it declares ticks, beats\)/),
  );
  // A point the run never reaches is refused, naming where it got.
  await assert.rejects(
    async () => (await seekUnits({ unit: "beats", at: 10n ** 9n }, true)).code,
    isError(status.CONFLICT, /cannot seek to beats 1000000000: the replayed run reached beats/),
  );
});

// === 43. A primary split lands before work stamped at its count ===

test("43. a primary split lands before work stamped at its count", async () => {
  // At 500 ticks the counter reads `iso/time/monotonic` after its stopping
  // point: a seek by `turn_stamp` lands before it.
  const lines = fromJsonl(await straightRecording());
  const ops = Array.from(operations(lines), ({ entry }) => entry as unknown as Record<string, unknown>);
  const read = ops.findIndex(
    (line) => line["path"] === "iso/time/monotonic" && (stampFrom(line["stamp"]) as Record<string, bigint>)["ticks"] === 1500n,
  );
  assert.ok(read > 0);
  const { landed } = await seekUnits({ stamp: 1500n }, true);
  assert.equal(landed?.["ticks"], 1500n);
  // The read is the continuation's first operation: run live from the
  // landing to the end, the `< N` check passed.
  const { code, stamps } = await seekUnits({ stamp: 1500n }, false);
  assert.equal(code, 0);
  assert.equal(stamps[stamps.length - 1]?.["ticks"], 12000n);
  // A transcript edited so that an operation stamped below N follows the
  // split diverges: the read moved to 1499.
  const edited = fromJsonl(await straightRecording());
  let at = -1;
  edited.forEach((line, i) => {
    const map = line as unknown as Record<string, unknown>;
    const stamp = stampFrom(map["stamp"]) as Record<string, bigint> | undefined;
    if (at < 0 && map["path"] === "iso/time/monotonic" && stamp?.["ticks"] === 1500n) {
      at = i;
      map["stamp"] = { beats: Number(stamp["beats"]), ticks: 1499 };
    }
  });
  const block = await prepareBlock(await units(), {
    replay: toJsonl(edited),
    args: ["12000", "10"],
    determinism: DETERMINISM,
    seekStamp: { stamp: 1500n },
  });
  assert.throws(() => block.run(), isError(status.CONFLICT, new RegExp(`replay diverged at entry ${at}: the turn split at stamp \\{beats=\\d+, ticks=1500\\} returned without read iso/time/monotonic`)));
});

// === 37. A time target lands inside an idle stretch (the seek half) ===

const MS = 1_000_000n;

/// Seek `turn-counter`'s waited recording (its idle phases wait out their
/// deadlines: the first idle return at 5000 ticks, clock 1 ms, the next
/// line advancing 9 ms) to `time` `at`, under `mode`: where it landed —
/// the turns run, the clock, the scheduling state's last result — and the
/// block.
async function seekTime(at: bigint, pause: boolean, live = false) {
  let landed: { turns: number; clock: bigint | undefined } | undefined;
  let turns = 0;
  const config: Parameters<typeof prepareBlock>[1] = {
    replay: (await fixture("turns-waited-recorded.jsonl")).toString(),
    args: ["12000"],
    console: new QuietConsole(),
    seekStamp: { unit: "time", at, pause },
  };
  if (!live) config.determinism = DETERMINISM;
  let block: Awaited<ReturnType<typeof prepareBlock>> | undefined;
  block = await prepareBlock(await fixture("turn-counter.wasm"), config, {
    drive: {
      meter: (count) => (turns = count),
      release: () => {
        landed ??= { turns, clock: block?.built.sources?.peekMonotonicNs() };
      },
    },
  });
  const code = block.run();
  return { landed, code, block };
}

test("37. a time target lands inside an idle stretch, or at the boundary a turn's reads pass it", async () => {
  // Inside the first idle stretch (from 1 ms at the idle return to the
  // 10 ms deadline): the Block idle after its idle turn (the fifth), its
  // clock at the instant.
  for (const at of [5n * MS, 5n * MS + 1n, 10n * MS]) {
    const { landed, code } = await seekTime(at, true);
    assert.equal(code, 0);
    assert.equal(landed?.turns, 5, `time ${at}`);
    // Rounded up to a whole tick.
    assert.equal(landed?.clock, ((at + MS - 1n) / MS) * MS, `time ${at}`);
  }
  // 1 ms: the idle turn's own clock read passes it, so it lands at the
  // boundary that ends that turn.
  const boundary = await seekTime(MS, true);
  assert.deepEqual(boundary.landed, { turns: 5, clock: MS });
  // Run on from inside the stretch: the Block wakes when the straight run
  // did, so the run's clock ends where the straight run's does.
  const straight = await prepareBlock(await fixture("turn-counter.wasm"), {
    record: true,
    args: ["12000"],
    determinism: DETERMINISM,
    console: new QuietConsole(),
  });
  assert.equal(straight.run(), 0);
  const handed = await seekTime(5n * MS, false);
  assert.equal(handed.code, 0);
  assert.equal(handed.block.built.sources?.peekMonotonicNs(), straight.built.sources?.peekMonotonicNs());
  // Under Live time, a target in `time` is `conflict`.
  await assert.rejects(
    async () => (await seekTime(5n * MS, true, true)).code,
    isError(status.CONFLICT, /cannot seek to time 5000000: the time unit needs a virtual clock/),
  );
  // A point the clock never reaches is refused.
  await assert.rejects(
    async () => (await seekTime(10n ** 15n, true)).code,
    isError(status.CONFLICT, /cannot seek to time 1000000000000000: the replayed run reached time/),
  );
});

export { isError };
export type { Stamp };
