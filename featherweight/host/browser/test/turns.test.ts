// Turn-driven Blocks (spec 16, *Turns* and *Transcript Additions*) in the
// browser host, against the `turn-counter` fixture guest — the browser
// counterparts of featherweight-runtime's `tests/turns.rs`, named after
// the spec's numbered tests — and the turns half of the cross-host
// fixture (test 23): the native recording `turns-recorded.jsonl` replays
// here, a recording made here is byte-identical to it, and this host's
// own recording (`turns-js-recorded.jsonl`, by test/record-fixture.ts)
// replays natively (featherweight-runtime's `tests/turns_cross_host.rs`).

import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";
import { Worker } from "node:worker_threads";

import { BrowserConsole, NullConsole } from "../console.ts";
import { SeededSources, seededIdleUntil } from "../determinism.ts";
import { HELD_AT_BREAK, IsoStore, sleepSync } from "../iso-store.ts";
import { MetaLens } from "../meta-lens.ts";
import { Namespace } from "../namespace.ts";
import { prepareBlock, type BlockRun } from "../run-block.ts";
import { SessionLog } from "../session.ts";
import { instantiate, status, StoreError, type HostStore, type StoreValue } from "../structfs-host.ts";
import {
  fromJsonl,
  operations,
  RecordingStore,
  ReplayingStore,
  stampOf,
  type TranscriptLine,
} from "../transcript.ts";
import {
  checkCaches,
  driveTurns,
  manifestCaches,
  manifestTurn,
  parseWakeSet,
  ReplayKeyMismatch,
  turnDeclaration,
  Turns,
  type TurnGuest,
  type TurnSpec,
} from "../turns.ts";
import { WorkerHost } from "../worker-host.ts";
import type { Stamp } from "../stamp.ts";
import { ByteRing, createRing } from "../byte-ring.ts";
import { BrowserNetwork, GrantedView, NetServer } from "../net-grant.ts";
import { WOULD_WAIT, type TriedRead } from "../net-store.ts";
import { decodeValueJsonBytes } from "../value-json.ts";
import { onManualClock, standIn } from "./manual-clock.ts";

const fixture = (name: string): Promise<Buffer> => readFile(new URL(`./fixtures/${name}`, import.meta.url));
const counter = (): Promise<Buffer> => fixture("turn-counter.wasm");

/// A legacy one-unit declaration (`{"unit": u, "quantum": q}`).
const legacySpec = (unit: string, quantum: bigint): TurnSpec => ({
  unit,
  quantum,
  units: [{ name: unit, counter: "turn_stamp" }],
  legacy: true,
});

/// The cross-host run: seed 7, block `cross-host/counter`, counting to
/// 12000 (two idle phases, woken by their deadlines in virtual time).
const DETERMINISM = { seed: 7, block: "cross-host/counter" };
const ARGS = ["12000"];

/// Record the cross-host run here: its JSONL.
async function recordCounter(): Promise<string> {
  const block = await prepareBlock(await counter(), { record: true, args: ARGS, determinism: DETERMINISM });
  assert.equal(block.run(), 0);
  return block.built.recording?.jsonl() ?? "";
}

const op = (line: unknown): string => String((line as Record<string, unknown>)["op"]);

/// A console that is never ready (input never arrives), so an idle
/// counter's `iso/console/ready` watch never fires on its own — unless
/// `ready` says it is.
class QuietConsole extends NullConsole {
  ready_ = (): boolean => false;
  override readiness(): { readable: number; eof: boolean } {
    return this.ready_() ? { readable: 1, eof: false } : { readable: 0, eof: false };
  }
}

// === 1. Split invariance ===

/// The fixture's world, answered deterministically, keeping the
/// operations the guest made (`iso/turn/woke` is not an operation).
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

test("1. split turns reach the same state", async () => {
  const wasm = await counter();
  for (const start of [0n, 1234n, 2950n, 6100n]) {
    const run = async (split: boolean) => {
      const world = new World();
      const guest = await instantiate(wasm, world);
      guest.manifest();
      const turn = (why: string, budget: bigint): number => {
        world.woke = { reason: why };
        return guest.turn(budget);
      };
      let first = "start";
      while ((guest.stamp() ?? 0n) < start) {
        const result = turn(first, start - (guest.stamp() ?? 0n));
        assert.ok(result === 0 || result === 1, `turn returned ${result}`);
        first = result === 0 ? "budget" : "wake";
      }
      world.ops.length = 0;
      if (split) {
        assert.equal(turn(first, 300n), 0);
        assert.equal(turn("budget", 700n), 0);
      } else {
        assert.equal(turn(first, 1000n), 0);
      }
      const memory = new Uint8Array(guest.exports.memory.buffer);
      let hash = 0xcbf29ce484222325n;
      for (const byte of memory) hash = BigInt.asUintN(64, (hash ^ BigInt(byte)) * 0x100000001b3n);
      const sp = (guest.exports as unknown as { __stack_pointer: { value: number } }).__stack_pointer.value;
      return { stamp: guest.stamp(), sp, hash, ops: [...world.ops] };
    };
    const split = await run(true);
    const whole = await run(false);
    assert.equal(split.stamp, start + 1000n);
    assert.deepEqual(split, whole, `from ${start}`);
    if (start === 2950n) assert.ok(split.ops.some((op) => op.includes("iso/random/int")));
  }
});

// === Loading ===

test("turn declarations must match the exports", () => {
  for (const [manifest, exportsTurn] of [
    [{ serialization: "application/json" }, true],
    [{ turn: { unit: "ticks" } }, false],
    [{ turn: { unit: "ticks", quantum: 0 } }, true],
    [{ turn: { unit: "ticks" }, replay_key: 7 }, true],
    [{ turn: { unit: "" } }, true],
    [{ turn: 5 }, true],
    [{ turn: { unit: "t" }, replay_key: "k".repeat(257) }, true],
    // Declared caches are page ranges (spec 16, *Declared caches*), as natively.
    [{ turn: { unit: "t" }, caches: [{ first: 1 }] }, true],
    [{ turn: { unit: "t" }, caches: [{ first: 65535, pages: 2 }] }, true],
    [{ turn: { unit: "t" }, caches: { first: 1, pages: 1 } }, true],
  ] as [Record<string, unknown>, boolean][]) {
    assert.throws(
      () => turnDeclaration(manifest, exportsTurn),
      (error: unknown) => error instanceof StoreError && error.code === status.INVALID_ARGUMENT,
      JSON.stringify(manifest),
    );
  }
  assert.deepEqual(turnDeclaration({ turn: { unit: "ticks" } }, true), legacySpec("ticks", 1_000_000n));
  assert.equal(manifestTurn({ turn: { unit: "ticks", quantum: 1000 } })?.quantum, 1000n);
  assert.equal(turnDeclaration({}, false), undefined);
  assert.deepEqual(manifestCaches({ caches: [{ first: 7, pages: 1 }] }), [{ first: 7, pages: 1 }]);
  assert.deepEqual(manifestCaches({}), []);
  // As natively (`turn::check_caches`, `manifest_caches`): caches lie apart,
  // inside the memory, leave some page compared, and `7.0` is no page.
  const invalid = (error: unknown): boolean => error instanceof StoreError && error.code === status.INVALID_ARGUMENT;
  checkCaches([], 8);
  checkCaches([{ first: 7, pages: 1 }, { first: 2, pages: 3 }], 8);
  for (const caches of [
    [{ first: 2, pages: 3 }, { first: 4, pages: 1 }],
    [{ first: 7, pages: 2 }],
    [{ first: 0, pages: 4 }, { first: 4, pages: 4 }],
  ]) {
    assert.throws(() => checkCaches(caches, 8), invalid, JSON.stringify(caches));
  }
  // Judged against the memory present, not `memory.max`.
  assert.throws(() => checkCaches([{ first: 0, pages: 65535 }], 65536, 100), invalid);
  checkCaches([{ first: 1, pages: 65535 }], 65536, 100);
  const text = '{"caches": [{"first": 7.0, "pages": 1}]}';
  assert.throws(() => manifestCaches(JSON.parse(text) as Record<string, unknown>, text), invalid);
  assert.throws(
    () =>
      turnDeclaration({ turn: { unit: "t" }, memory: { max: 131072 }, caches: [{ first: 0, pages: 2 }] }, true, {
        initialBytes: 65536,
      }),
    invalid,
  );
});

// === 2. A turn never waits ===

test("2. a turn never waits on a declared wait", () => {
  const turns = new Turns("ticks");
  const iso = new IsoStore({ turns, console: new QuietConsole() });
  turns.begin({ reason: "start" });
  const started = performance.now();
  assert.equal(iso.read("iso/time/after/60000"), undefined);
  assert.equal(iso.read("iso/server/requests"), undefined);
  assert.equal(iso.read("iso/console/ready"), undefined);
  assert.equal(iso.read("iso/stdio/stdin"), undefined);
  assert.deepEqual(iso.read("iso/timers"), {});
  assert.ok(performance.now() - started < 1000);
  // Under the virtual clock a wait completes at once, the clock advanced.
  const seeded = new IsoStore({ turns, sources: new SeededSources(7, "b") });
  assert.equal(seeded.read("iso/time/after/5"), 5);
  // A requested shutdown still answers null.
  iso.requestShutdown();
  assert.equal(iso.read("iso/server/requests"), null);
  turns.end();
});

test("iso/turn is a turn-driven block's: unit, wake, woke, meta", () => {
  const notFound = (error: unknown): boolean =>
    error instanceof StoreError && error.code === status.NOT_FOUND && error.detail.kind === "not_found";
  const runDriven = new IsoStore();
  assert.throws(() => runDriven.read("iso/turn/wake"), notFound);
  assert.throws(() => runDriven.write("iso/turn/wake", null), notFound);
  assert.equal((runDriven.read("iso") as Record<string, unknown>)["turn"], undefined);

  const turns = new Turns("ticks");
  const iso = new IsoStore({ turns });
  assert.deepEqual(iso.read("iso/turn"), { unit: "ticks", woke: { reason: "start" } });
  assert.equal(iso.read("iso/turn/unit"), "ticks");
  assert.equal(iso.read("iso/turn/wake"), undefined);
  assert.match(String((iso.read("iso") as Record<string, unknown>)["turn"]), /^Turns:/);
  const meta = iso.read("iso/meta") as Record<string, unknown>;
  assert.deepEqual(meta["turn/wake"], { readable: true, writable: true, blocking: false, consuming: false });
  assert.throws(() => iso.read("iso/turn/woke/reason"), (e: unknown) => e instanceof StoreError && e.detail.kind === "no_route");

  const wake = { deadline: { monotonic_ns: 5 }, watches: [{ path: "iso/console/ready", tag: "tty" }] };
  assert.equal(iso.write("iso/turn/wake", wake), "iso/turn/wake");
  assert.deepEqual(iso.read("iso/turn/wake"), wake);
  // A refused wake set leaves the previous one in place.
  for (const bad of [
    [],
    { other: 1 },
    { watches: {} },
    { watches: [{ tag: 1 }] },
    { deadline: 5 },
    { watches: [{ path: "iso/server/requests" }] },
    { watches: Array.from({ length: 65 }, () => ({ path: "iso/console/ready" })) },
  ]) {
    assert.throws(() => iso.write("iso/turn/wake", bad), (e: unknown) => e instanceof StoreError, JSON.stringify(bad));
    assert.deepEqual(iso.read("iso/turn/wake"), wake);
  }
  assert.throws(() => iso.write("iso/turn/wake", { watches: [{ path: "services/x" }] }), (e: unknown) =>
    e instanceof StoreError && e.code === status.PERMISSION_DENIED);
  iso.write("iso/turn/wake", null);
  assert.equal(iso.read("iso/turn/wake"), undefined);
  assert.equal(parseWakeSet({}).watches.length, 0);
});

test("a turn tries a mounted blocking read once, or answers its expired answer", () => {
  /// `jobs/{id}/wait` is declared blocking (`expired` per `expired`); a
  /// read of it parks unless `ready`, and `tryRead` answers it now.
  const mount = (expired: string | undefined, ready: boolean | "absent", tries: boolean) => {
    const store: HostStore & { tryRead?: (path: string) => TriedRead } = {
      read: (path) => {
        if (path === "meta") return {};
        if (path.startsWith("meta/")) {
          const descriptor: Record<string, unknown> = {
            readable: true, blocking: true, consuming: false, template: "jobs/{id}/wait",
          };
          if (expired !== undefined) descriptor["expired"] = expired;
          return descriptor;
        }
        if (ready === "absent") return undefined;
        if (ready) return "done";
        throw new Error("would park");
      },
      write: (path) => path,
    };
    if (tries) {
      store.tryRead = () => (ready === "absent" ? { value: undefined } : ready ? { value: "done" } : WOULD_WAIT);
    }
    const turns = new Turns("ticks");
    const iso = new IsoStore({ turns });
    const lens = new MetaLens([{ prefix: "services/jobs", store }]);
    const namespace = new Namespace(iso, lens.mounts);
    namespace.turnView = { inTurn: () => turns.inTurn, lens };
    turns.begin({ reason: "start" });
    return namespace;
  };
  assert.equal(mount(undefined, false, true).read("services/jobs/jobs/1/wait"), undefined);
  assert.equal(mount(undefined, true, true).read("services/jobs/jobs/1/wait"), "done");
  assert.equal(mount("absent", false, false).read("services/jobs/jobs/1/wait"), undefined);
  // Absent now is an answer, not a wait: no expired answer.
  assert.equal(mount("deadline_exceeded", "absent", true).read("services/jobs/jobs/1/wait"), undefined);
  assert.throws(
    () => mount("deadline_exceeded", false, false).read("services/jobs/jobs/1/wait"),
    (error: unknown) => error instanceof StoreError && error.code === status.DEADLINE_EXCEEDED,
  );
});

// === 3. Idle wakes ===

/// The `woke` of every turn line a recording holds.
const wokes = (jsonl: string): unknown[] =>
  Array.from(operations(fromJsonl(jsonl)), ({ entry }) => entry as unknown as Record<string, unknown>)
    .filter((line) => line["op"] === "turn")
    .map((line) => line["woke"]);

const wokenBy = (woke: unknown): string | undefined => {
  const w = woke as Record<string, unknown>;
  if (w["reason"] !== "wake") return undefined;
  const watches = w["watches"] as unknown[];
  if (w["mailbox"] === true && w["deadline"] === false && watches.length === 0) return "mailbox";
  if (w["mailbox"] === false && w["deadline"] === true && watches.length === 0) return "deadline";
  if (w["mailbox"] === false && w["deadline"] === false && JSON.stringify(watches) === '["tty"]') return "watch";
  return "several";
};

test("3. idle wakes on mailbox, deadline and watch", async () => {
  for (const kind of ["mailbox", "deadline", "watch"]) {
    const console = new QuietConsole();
    let block: BlockRun | undefined;
    const idle = (): boolean => block?.turns !== undefined && !block.turns.inTurn && block.turns.wake !== undefined;
    let sent = false;
    const responses: unknown[] = [];
    if (kind === "watch") console.ready_ = idle;
    block = await prepareBlock(await counter(), {
      record: true,
      args: ["6000", kind === "deadline" ? "10" : "60000"],
      console,
      // The request arrives while the block is idle.
      mailbox: () => {
        if (kind !== "mailbox" || sent || !idle()) return undefined;
        sent = true;
        return { op: "read", path: "woke", respond_to: "iso/server/responses/0" };
      },
      onResponse: (_id, value) => responses.push(value),
    });
    assert.equal(block.run(), 0, kind);
    const woken = wokes(block.built.recording?.jsonl() ?? "").map(wokenBy).filter((w) => w !== undefined);
    assert.deepEqual(woken, [kind]);
    if (kind === "mailbox") {
      // The turn it began served the request, and read the woke it named.
      const answer = responses[0] as Record<string, unknown>;
      assert.equal(wokenBy(answer["value"]), "mailbox");
    }
  }
});

// === 5. Turn lines ===

/// A turn-driven guest that, for `turns` turns, spends one unit, reads
/// `iso/self/id`, spends another, and returns idle; its first turn writes
/// a wake set. Then it returns 2. With `trap`, its second turn traps
/// after its read.
function idler(store: () => HostStore, turns: number, trap: boolean): TurnGuest {
  let stamp = 0n;
  return {
    stamp: () => stamp,
    turn: () => {
      if (stamp === 0n) store().write("iso/turn/wake", { deadline: { monotonic_ns: 0 } });
      stamp += 1n;
      store().read("iso/self/id");
      stamp += 1n;
      if (trap && stamp === 4n) throw new Error("unreachable");
      return stamp >= 2n * BigInt(turns) ? 2 : 1;
    },
  };
}

class Plain implements HostStore {
  read(path: string): StoreValue | undefined {
    return path === "iso/self/id" ? "block:idler" : undefined;
  }
  write(path: string): string {
    return path;
  }
}

const WOKEN = { deadline: true, mailbox: false, reason: "wake", shutdown: false, watches: [] };

/// Drive an idler, recorded: the recording.
function recordIdler(turns: number, trap: boolean): { recording: RecordingStore; error?: unknown } {
  let stamp: () => Stamp | undefined = () => undefined;
  const recording = new RecordingStore(new Plain(), { stamp: () => stamp() });
  const guest = idler(() => recording, turns, trap);
  stamp = guest.stamp;
  try {
    driveTurns({ guest, spec: legacySpec("ticks", 7n), turns: new Turns("ticks"), recording, idleWait: () => WOKEN });
    return { recording };
  } catch (error) {
    return { recording, error };
  }
}

/// Replay an idler's recording: the error it ends with, if any.
function replayIdler(lines: readonly TranscriptLine[], turns: number, trap: boolean): unknown {
  let stamp: () => Stamp | undefined = () => undefined;
  const replaying = new ReplayingStore(lines, { stamp: () => stamp() });
  const guest = idler(() => replaying, turns, trap);
  stamp = guest.stamp;
  try {
    driveTurns({ guest, spec: legacySpec("ticks", 7n), turns: new Turns("ticks"), replaying, idleWait: () => assert.fail("a replay evaluates no wake") });
  } catch (error) {
    return error;
  }
  assert.equal(replaying.remaining(), 0);
  return undefined;
}

test("5. turn lines record the budget before and the result after", async () => {
  // The counter: turn lines bracket every turn's operations.
  const block = await prepareBlock(await counter(), { record: true, args: ["7000"], console: new QuietConsole() });
  assert.equal(block.run(), 0);
  const jsonl = block.built.recording?.jsonl() ?? "";
  const ops = Array.from(operations(fromJsonl(jsonl)), ({ entry }) => entry as unknown as Record<string, unknown>);
  let open = false;
  let count = 0;
  for (const line of ops) {
    if (line["op"] === "turn") {
      assert.ok(!open);
      assert.equal(line["budget"], 1000);
      open = true;
      count += 1;
    } else if (line["op"] === "turned") {
      assert.ok(open);
      assert.notEqual(line["stamp"], undefined);
      open = false;
    } else assert.ok(open, `an operation outside a turn: ${JSON.stringify(line)}`);
  }
  assert.ok(!open);
  assert.equal(count, 7);
  assert.deepEqual(ops[0]?.["woke"], { reason: "start" });
  // The compat record opens it; operations carry stamps.
  assert.equal(op(fromJsonl(jsonl)[0]), "compat");
  const draw = ops.find((line) => line["path"] === "iso/random/int");
  assert.equal(draw?.["stamp"], 1000);
  const replay = await prepareBlock(await counter(), { replay: jsonl, args: ["7000"] });
  assert.equal(replay.run(), 0);
  assert.equal(replay.built.replaying?.remaining(), 0);

  // A turn that traps: its turn line is there, no turned line, and the
  // replay reaches the same trap.
  const trapped = recordIdler(5, true);
  assert.match(String(trapped.error), /unreachable/);
  assert.deepEqual(trapped.recording.entries.map(op), ["turn", "write", "read", "turned", "turn", "read"]);
  assert.equal((trapped.recording.entries[4] as unknown as Record<string, unknown>)["budget"], 7);
  const replayed = replayIdler(trapped.recording.entries, 5, true);
  assert.match(String(replayed), /unreachable/);

  // 1000 identical idle turns: one repeat line, its stamps a progression
  // that expands to exactly what each operation carried.
  const { recording, error } = recordIdler(1002, false);
  assert.equal(error, undefined);
  const lines = fromJsonl(recording.jsonl());
  const repeats = lines.filter((line) => op(line) === "repeat") as unknown as Record<string, unknown>[];
  assert.equal(repeats.length, 1);
  assert.equal(repeats[0]?.["period"], 3);
  assert.equal((repeats[0]?.["stamp"] as Record<string, unknown>)["step"], 1);
  assert.ok(lines.length < 20, `${lines.length} lines`);
  const expanded = Array.from(operations(lines), ({ entry }) => entry);
  assert.equal(expanded.length, 3 * 1002 + 1);
  assert.equal(op(expanded[1]), "write");
  for (let turn = 1; turn <= 1001; turn += 1) {
    const [t, read, turned] = expanded.slice(4 + 3 * (turn - 1), 7 + 3 * (turn - 1));
    assert.equal(op(t), "turn");
    assert.equal(stampOf(t), undefined);
    assert.equal(stampOf(read), BigInt(2 * turn + 1));
    assert.equal(stampOf(turned), BigInt(2 * turn + 2));
    assert.equal((turned as unknown as Record<string, unknown>)["result"], turn === 1001 ? 2 : 1);
  }
  assert.equal(replayIdler(lines, 1002, false), undefined);
});

// === 15. A changed stamp diverges ===

/// Replay `lines` against the counter: the divergence it ends with.
async function replayEdited(lines: readonly TranscriptLine[]): Promise<string | undefined> {
  const block = await prepareBlock(await counter(), {
    replay: lines.map((line) => JSON.stringify(line)).join("\n"),
    args: ["3000"],
  });
  try {
    block.run();
  } catch {
    // The run fails with its divergence.
  }
  return block.built.replaying?.divergence();
}

test("15. a changed stamp diverges", async () => {
  const block = await prepareBlock(await counter(), { record: true, args: ["3000"], console: new QuietConsole() });
  assert.equal(block.run(), 0);
  const lines = fromJsonl(block.built.recording?.jsonl() ?? "") as unknown as Record<string, unknown>[];
  const edited = (at: number, key: string, value: unknown) =>
    lines.map((line, i) => (i === at ? { ...line, [key]: value } : line)) as unknown as TranscriptLine[];

  const draw = lines.findIndex((line) => line["path"] === "iso/random/int");
  const stamped = await replayEdited(edited(draw, "stamp", 1001));
  assert.match(stamped ?? "", new RegExp(`^replay diverged at entry ${draw}: `));
  assert.ok(stamped?.includes("stamp 1000") && stamped.includes("stamp 1001"), stamped);

  const turned = lines.findIndex((line) => line["op"] === "turned");
  const changed = await replayEdited(edited(turned, "result", 1));
  assert.match(changed ?? "", new RegExp(`diverged at entry ${turned}: .*returned`));
  const restamped = await replayEdited(edited(turned, "stamp", 999));
  assert.match(restamped ?? "", new RegExp(`diverged at entry ${turned}: .*stamp 999`));

  assert.equal(await replayEdited(lines as unknown as TranscriptLine[]), undefined);
});

// === 14. The replay key ===

/// The counter's binary with `from` replaced by `to` (same length).
async function counterWith(from: string, to: string): Promise<Uint8Array> {
  const bytes = new Uint8Array(await counter());
  const needle = new TextEncoder().encode(from);
  const at = bytes.findIndex((_, i) => needle.every((b, j) => bytes[i + j] === b));
  assert.ok(at >= 0);
  bytes.set(new TextEncoder().encode(to), at);
  return bytes;
}

test("14. a mismatched replay key is refused before start", async () => {
  const native = (await fixture("turns-recorded.jsonl")).toString();
  for (const [wasm, declared] of [
    [await counterWith("turn-counter/1", "turn-counter/2"), "turn-counter/2"],
    [await counterWith("replay_key", "replay_kez"), undefined],
  ] as [Uint8Array, string | undefined][]) {
    const session = new SessionLog();
    await assert.rejects(
      prepareBlock(wasm, { replay: native, args: ARGS, session: "c", witness: (e) => session.witness(e) }),
      (error: unknown) => {
        assert.ok(error instanceof ReplayKeyMismatch);
        assert.equal(error.code, status.CONFLICT);
        assert.equal(error.recorded, "turn-counter/1");
        assert.equal(error.declared, declared);
        assert.equal(
          error.message,
          `replay key mismatch: recorded \`turn-counter/1\`, artifact declares \`${declared ?? "none"}\``,
        );
        return true;
      },
    );
    assert.equal(session.entries.length, 0);
  }
});

// === 13. Seek to a unit ===

test("13. a seek to a unit lands exactly", async () => {
  const native = (await fixture("turns-recorded.jsonl")).toString();
  // (stamp, the turns a straight run takes to its first boundary there)
  for (const [stamp, turns] of [
    [0n, 0], [1000n, 1], [3000n, 3], [1234n, 2], [2950n, 3], [4999n, 5],
    [5000n, 5], [5001n, 6], [7777n, 8], [10000n, 10], [11500n, 12], [12000n, 12],
  ] as [bigint, number][]) {
    let counted = 0;
    let last: bigint | undefined;
    let held: [bigint | undefined, number] | undefined;
    let live = false;
    const block = await prepareBlock(
      await counter(),
      {
        replay: native,
        args: ARGS,
        determinism: DETERMINISM,
        seekStamp: { stamp, pause: true },
        onLive: () => {
          live = true;
        },
      },
      {
        drive: {
          meter: (count, counters) => {
            counted = count;
            last = counters.find((counter) => counter.name === "stamp")?.value;
          },
          release: () => {
            held ??= [last ?? 0n, counted];
          },
        },
      },
    );
    assert.equal(block.run(), 0, `stamp ${stamp}`);
    assert.deepEqual(held, [stamp, turns], `stamp ${stamp}`);
    // Outside an instance only its shutdown releases the landing, and that
    // releases nothing into a turn: the Block ended there, never handed
    // off (spec 16, *Driving*, *Shutdown*).
    assert.equal(last, stamp === 0n ? undefined : stamp, `stamp ${stamp}`);
    assert.equal(live, false, `stamp ${stamp}`);
  }
  // A seek that does not pause hands off at its landing and runs on live
  // to the recorded end.
  let last: bigint | undefined;
  const ran = await prepareBlock(
    await counter(),
    { replay: native, args: ARGS, determinism: DETERMINISM, seekStamp: { stamp: 5001n } },
    { drive: { meter: (_, counters) => (last = counters.find((counter) => counter.name === "stamp")?.value) } },
  );
  assert.equal(ran.run(), 0);
  assert.equal(last, 12000n);
  assert.ok(ran.built.replaying?.handedOff());
  const block = await prepareBlock(await counter(), {
    replay: native,
    args: ARGS,
    determinism: DETERMINISM,
    seekStamp: { stamp: 12001n },
  });
  assert.throws(() => block.run(), (error: unknown) =>
    error instanceof StoreError && error.code === status.CONFLICT && /cannot seek to stamp 12001/.test(error.message));
});

// === 23. Cross-host ===

test("23. the native turns recording is recorded here byte-identically", async () => {
  const native = (await fixture("turns-recorded.jsonl")).toString();
  assert.equal(await recordCounter(), native);
});

test("23. either host's turns recording replays here", async () => {
  for (const name of ["turns-recorded.jsonl", "turns-js-recorded.jsonl"]) {
    const session = new SessionLog();
    const block = await prepareBlock(
      await counter(),
      { replay: (await fixture(name)).toString(), args: ARGS, session: "cross-host/counter", witness: (e) => session.witness(e) },
      { drive: { witness: (event) => session.witness({ block: "cross-host/counter", ...event }) } },
    );
    assert.equal(block.run(), 0, name);
    assert.equal(block.built.replaying?.remaining(), 0, name);
    assert.equal(block.built.replaying?.divergence(), undefined, name);
    // Turn lines are witnessed, linked to their lines.
    const turnEntries = session.entries.filter((entry) => entry.op === "turn");
    assert.equal(turnEntries.length, 12);
    assert.ok(turnEntries.every((entry) => entry.path === "iso/turn" && entry.entry !== undefined));
    assert.ok(session.entries.some((entry) => entry.outcome === "turned:2"));
  }
});

test("23. this host's committed recording is what it records", async () => {
  assert.equal(await recordCounter(), (await fixture("turns-js-recorded.jsonl")).toString());
});

// === The Seeded idle rule (spec 16, *Turns Under Determinism*) ===

/// Record the cross-host run with a console nobody types into: each idle
/// phase waits out its 10 ms deadline in wall time. The block run.
async function recordWaited(): Promise<BlockRun> {
  const block = await prepareBlock(await counter(), {
    record: true,
    args: ARGS,
    determinism: DETERMINISM,
    console: new QuietConsole(),
  });
  assert.equal(block.run(), 0);
  return block;
}

test("a Seeded idle waits out its time wake and records the advance, as natively", async () => {
  const block = await recordWaited();
  const jsonl = block.built.recording?.jsonl() ?? "";
  assert.equal(jsonl, (await fixture("turns-waited-recorded.jsonl")).toString());
  assert.equal(jsonl, (await fixture("turns-waited-js-recorded.jsonl")).toString());
  // The deadline fired: the clock reached it, the advance on the next turn line.
  const woken = Array.from(operations(fromJsonl(jsonl)), ({ entry }) => entry as unknown as Record<string, unknown>)
    .filter((line) => line["advance_ns"] !== undefined);
  assert.equal(woken.length, 2);
  assert.ok(woken.every((line) => line["op"] === "turn" && (line["woke"] as Record<string, unknown>)["deadline"] === true));
  // Both hosts' recordings replay here.
  for (const name of ["turns-waited-recorded.jsonl", "turns-waited-js-recorded.jsonl"]) {
    const replay = await prepareBlock(await counter(), { replay: (await fixture(name)).toString(), args: ARGS });
    assert.equal(replay.run(), 0, name);
    assert.equal(replay.built.replaying?.divergence(), undefined, name);
  }
});

test("a seek past a recorded clock advance fast-forwards the clock by it", async () => {
  const straight = await recordWaited();
  const recorded = (await fixture("turns-waited-recorded.jsonl")).toString();
  const ops = Array.from(operations(fromJsonl(recorded)), ({ entry }) => entry as unknown as Record<string, unknown>);
  // Just past the first line carrying an advance (the turn after the
  // first idle phase).
  const horizon = ops.findIndex((line) => line["advance_ns"] !== undefined) + 1;
  const sought = await prepareBlock(await counter(), {
    replay: recorded,
    seek: horizon,
    args: ARGS,
    determinism: DETERMINISM,
    console: new QuietConsole(),
  });
  assert.equal(sought.run(), 0);
  // The continuation's clock is the straight run's: the prefix's advance
  // was added back (it would lag by it otherwise).
  assert.equal(sought.built.sources?.peekMonotonicNs(), straight.built.sources?.peekMonotonicNs());
});

const MS = 1_000_000n;

/// A seeded turn-driven surface, idle with `wake` written: the `woke` its
/// idle wait answers, and the virtual time it advanced (also what it left
/// for the transcript).
function seededIdle(
  wake: Record<string, unknown>,
  options: { console?: NullConsole; mailbox?: (timeoutMs?: number) => unknown } = {},
): { woke: Record<string, unknown>; advanced: bigint; unrecorded: bigint } {
  const turns = new Turns("ticks");
  const sources = new SeededSources(7, "idle");
  const iso = new IsoStore({ turns, sources, console: options.console ?? new QuietConsole(), ...options.mailbox !== undefined ? { mailbox: options.mailbox } : {} });
  const now = sources.peekMonotonicNs();
  iso.write("iso/turn/wake", wake);
  const woke = iso.idleWait() as Record<string, unknown>;
  return { woke, advanced: sources.peekMonotonicNs() - now, unrecorded: sources.takeUnrecordedNs() };
}

test("a time breakpoint is reached by a poll whose thread stalls past the deadline mid-poll", () => {
  // Idle on a deadline 10 ms ahead, a `time` breakpoint 5 ms ahead. The
  // first poll comes just before the breakpoint's wall instant, and the
  // thread stalls 6 ms after the poll's second clock reading (its input
  // check reads it first): a poll judging the breakpoint and the deadline
  // on two readings would find the first not reached and the second past,
  // and wake the Block at its deadline, the clock past its breakpoint.
  const turns = new Turns("ticks");
  const sources = new SeededSources(7, "stall");
  const iso = new IsoStore({ turns, sources, console: new QuietConsole() });
  const start = sources.peekMonotonicNs();
  iso.write("iso/turn/wake", { deadline: { monotonic_ns: Number(start + 10n * MS) } });
  let now = Math.ceil(performance.now());
  let readings: number | undefined;
  // The readings each poll took: the stall lands after the second, so the
  // test means something only while a poll reads the clock exactly twice
  // before it judges (asserted below, so a change to `poll` fails here
  // rather than passing without a stall in the window).
  const perPoll: number[] = [];
  const woke = standIn(
    () => {
      const reading = now;
      if (readings !== undefined && (readings += 1) === 2) now += 6;
      return reading;
    },
    () => {
      const wait = iso.beginIdle({ timeBreak: () => start + 5n * MS });
      now += 4.5;
      for (let polls = 0; polls < 3; polls += 1) {
        readings = 0;
        const woken = wait.poll();
        perPoll.push(readings);
        readings = undefined;
        if (woken !== undefined) return woken;
      }
      return undefined;
    },
  );
  assert.equal(woke, HELD_AT_BREAK);
  assert.equal(sources.peekMonotonicNs(), start + 5n * MS);
  // The first poll, before the breakpoint, read the clock twice (its
  // input check, then its judgement) and found nothing due; the stall then
  // came, and the second poll found the breakpoint. Any other count means
  // the stall no longer falls where this test needs it.
  assert.deepEqual(perPoll.slice(0, 1), [2], `readings per poll: ${perPoll}`);
  assert.equal(perPoll.length, 2, `readings per poll: ${perPoll}`);
});

test("a Seeded idle woken by an input mid-span advances by the wall time waited", onManualClock(() => {
  // A request arrives about 3 ms into a 60 ms span (on the test's clock,
  // so no stall can stretch the wait to the deadline).
  let start: number | undefined;
  let sent = false;
  const due = (): boolean => start !== undefined && performance.now() - start >= 3;
  const { woke, advanced, unrecorded } = seededIdle(
    { deadline: { monotonic_ns: 60_000_000 } },
    {
      mailbox: (timeoutMs) => {
        start ??= performance.now();
        if (sent) return undefined;
        if (!due() && (timeoutMs ?? 0) > 0) sleepSync(Math.max(1, 3 - (performance.now() - (start ?? 0))));
        if (!due()) return undefined;
        sent = true;
        return { op: "read", path: "count", respond_to: "iso/server/responses/0" };
      },
    },
  );
  assert.equal(woke["mailbox"], true);
  assert.equal(woke["deadline"], false);
  // Whole ticks of the wall time waited, below the deadline.
  assert.ok(advanced >= 3n * MS && advanced < 60n * MS, `advanced ${advanced}`);
  assert.equal(advanced % MS, 0n);
  assert.equal(unrecorded, advanced);
}));

test("a Seeded idle with a time/after watch alone waits it out and reaches it", () => {
  const { woke, advanced, unrecorded } = seededIdle({ watches: [{ path: "iso/time/after/5", tag: "t" }] });
  assert.deepEqual(woke, { deadline: false, mailbox: false, reason: "wake", shutdown: false, watches: ["t"] });
  assert.equal(advanced, 5n * MS);
  assert.equal(unrecorded, 5n * MS);
});

test("a Seeded idle with an input already ready advances nothing", () => {
  const { woke, advanced, unrecorded } = seededIdle(
    { deadline: { monotonic_ns: 60_000_000 }, watches: [{ path: "iso/console/ready", tag: "tty" }] },
    { console: new NullConsole() },
  );
  assert.deepEqual(woke, { deadline: false, mailbox: false, reason: "wake", shutdown: false, watches: ["tty"] });
  assert.equal(advanced, 0n);
  assert.equal(unrecorded, 0n);
});

test("a Seeded idle whose routed wake target is ready now advances nothing", () => {
  const jobs: HostStore = {
    read: (path) =>
      path === "meta"
        ? {}
        : path.startsWith("meta/")
          ? { readable: true, blocking: true, consuming: false, template: "jobs/{id}/wait" }
          : undefined,
    write: (path) => path,
  };
  const lens = new MetaLens([{ prefix: "services/jobs", store: jobs }]);
  const armed: number[] = [];
  const turns = new Turns("ticks");
  const sources = new SeededSources(7, "idle");
  const iso = new IsoStore({
    turns,
    sources,
    console: new QuietConsole(),
    watchRoute: { lens, arm: (id) => armed.push(id), cancel: () => {}, ready: () => true },
  });
  iso.write("iso/turn/wake", {
    deadline: { monotonic_ns: 60_000_000 },
    watches: [{ path: "services/jobs/jobs/1/wait", tag: "job" }],
  });
  const woke = iso.idleWait();
  assert.deepEqual(woke, { deadline: false, mailbox: false, reason: "wake", shutdown: false, watches: ["job"] });
  assert.equal(sources.peekMonotonicNs(), 0n);
  // Tried, not armed.
  assert.deepEqual(armed, []);
});

test("seededIdleUntil moves the clock as natively", () => {
  const until = seededIdleUntil;
  // An input wake: the wall time waited, floored to whole ticks.
  assert.equal(until(10n * MS, 60n * MS, 7n * MS + 400_000n, false), 17n * MS);
  // Kept below the instant: at most one tick short of it.
  assert.equal(until(10n * MS, 60n * MS, 50n * MS - 1n, false), 59n * MS);
  // A wait that lasted the span is the time wake firing.
  assert.equal(until(10n * MS, 60n * MS, 50n * MS, false), 60n * MS);
  // A span under one tick: an input wake moves nothing.
  assert.equal(until(10n * MS, 10n * MS + 500_000n, 400_000n, false), 10n * MS);
  // A deadline off the tick grid: below it, the last whole tick; fired,
  // the instant, which the clock rounds up.
  assert.equal(until(10n * MS, 50n * MS + 1n, 40n * MS, false), 50n * MS);
  assert.equal(until(10n * MS, 50n * MS + 1n, 40n * MS + 1n, false), 50n * MS + 1n);
  const sources = new SeededSources(7, "api");
  sources.advanceMonotonicTo(50n * MS + 1n);
  assert.equal(sources.peekMonotonicNs(), 51n * MS);
  assert.equal(sources.takeUnrecordedNs(), 51n * MS);
  assert.equal(sources.takeUnrecordedNs(), 0n);
  // A time wake already passed, or a ready input.
  assert.equal(until(10n * MS, 4n * MS, 0n, true), 4n * MS);
  assert.equal(until(10n * MS, 60n * MS, 30n * MS, true), 10n * MS);
});

// === Resident ===

test("a resident turn-driven block wakes for a request while idle, and finishes on shutdown", async (t) => {
  const session = new SessionLog();
  const host = await WorkerHost.start({
    createWorker: () => {
      const worker = new Worker(new URL("../worker.ts", import.meta.url));
      t.after(async () => {
        await worker.terminate();
      });
      return worker;
    },
    wasm: await counter(),
    args: ["30000", "60000"],
    record: true,
    session,
    // A terminal nobody types into: its `ready` watch never fires.
    console: new BrowserConsole(),
  });
  // The block idles at 5000 for a minute (its first turn's idle return,
  // as the session witnesses it); the request wakes it.
  const until = Date.now() + 20_000;
  while (!session.entries.some((entry) => entry.outcome === "turned:1")) {
    assert.ok(Date.now() < until, "the block never went idle");
    await new Promise((done) => setTimeout(done, 5));
  }
  const count = (await host.request("read", "count")) as Record<string, unknown>;
  assert.deepEqual(count, { present: true, result: "ok", value: 5000 });
  // A shutdown wakes every idle phase until the run finishes.
  assert.equal(await host.shutdown(), 0);
  const lines = fromJsonl(host.transcript() ?? "") as unknown as Record<string, unknown>[];
  const turned = lines.filter((line) => line["op"] === "turned");
  assert.deepEqual(turned.at(-1), { op: "turned", result: 2, stamp: 30000 });
});

test("a resident turn-driven block's console wake watch fires on input", async (t) => {
  const terminal = new BrowserConsole();
  const host = await WorkerHost.start({
    createWorker: () => {
      const worker = new Worker(new URL("../worker.ts", import.meta.url));
      t.after(async () => {
        await worker.terminate();
      });
      return worker;
    },
    wasm: await counter(),
    args: ["12000", "60000"],
    record: true,
    console: terminal,
  });
  await new Promise((done) => setTimeout(done, 200));
  // Input readies `iso/console/ready` (the counter never reads it, so the
  // later idle phase wakes at once too) and the run finishes.
  void terminal.write("x");
  assert.equal(await host.finished(), 0);
  const woke = wokes(host.transcript() ?? "").map(wokenBy).filter((w) => w !== undefined);
  assert.deepEqual(woke, ["watch", "watch"]);
});

// === Seeks that hand off at an idle boundary ===

/// The operation count just after the native recording's first idle
/// turned line (result 1): a seek's horizon there ends the prefix at an
/// idle boundary.
async function afterFirstIdle(): Promise<number> {
  const ops = Array.from(operations(fromJsonl((await fixture("turns-recorded.jsonl")).toString())), ({ entry }) =>
    entry as unknown as Record<string, unknown>,
  );
  return ops.findIndex((line) => line["op"] === "turned" && line["result"] === 1) + 1;
}

/// Seek the native recording (by operation count or by stamp) in a batch
/// run: the `woke` of its first live turn.
async function firstLiveWoke(seek: { seek?: number; seekStamp?: { stamp: bigint } }): Promise<unknown> {
  let block: BlockRun | undefined;
  let woke: unknown;
  block = await prepareBlock(
    await counter(),
    { replay: (await fixture("turns-recorded.jsonl")).toString(), args: ARGS, determinism: DETERMINISM, ...seek },
    {
      drive: {
        meter: () => {
          if (woke === undefined && block?.built.replaying?.handedOff() === true) woke = block.turns?.woke;
        },
      },
    },
  );
  assert.equal(block.run(), 0);
  return woke;
}

/// What the recorded run's idle turns woke with: the console (at EOF, no
/// console attached, so ready at once and no virtual time passes) — not
/// a shutdown.
const RECORDED_WOKE = { deadline: false, mailbox: false, reason: "wake", shutdown: false, watches: ["tty"] };

test("a seek ending at an idle boundary hands off before it idles", async () => {
  // The prefix's wake set is re-armed at the handoff, before the wait.
  assert.deepEqual(await firstLiveWoke({ seek: await afterFirstIdle() }), RECORDED_WOKE);
  // A seek to a unit landing there (5000) too.
  assert.deepEqual(await firstLiveWoke({ seekStamp: { stamp: 5000n } }), RECORDED_WOKE);
});

test("a resident seek ending at an idle boundary wakes on its re-armed wake set", async (t) => {
  const host = await WorkerHost.start({
    createWorker: () => {
      const worker = new Worker(new URL("../worker.ts", import.meta.url));
      t.after(async () => {
        await worker.terminate();
      });
      return worker;
    },
    wasm: await counter(),
    args: ARGS,
    determinism: DETERMINISM,
    replay: (await fixture("turns-recorded.jsonl")).toString(),
    seek: await afterFirstIdle(),
  });
  // Its deadline (virtual) wakes it, as every later one does: it runs on
  // to its end without a request.
  const finished = await Promise.race([
    host.finished(),
    new Promise((done) => setTimeout(() => done("timed out"), 10_000)),
  ]);
  assert.equal(finished, 0);
});

// === Stops ended by a shutdown ===

const stopper = (): Promise<Buffer> => fixture("turn-stopper.wasm");

/// As featherweight-runtime's `a_stopped_block_shut_down_ends_at_its_gate`
/// (`tests/turns_cross_host.rs`): a stopped Block outside an instance is
/// held by its stop until its shutdown, which runs nothing more — it ends
/// at its gate, one turn run, the one that stopped.
test("a stopped block shut down ends at its gate (batch)", async () => {
  const block = await prepareBlock(await stopper(), {});
  let turns = 0;
  const run = await prepareBlock(await stopper(), {}, {
    drive: {
      meter: (count) => {
        turns = count;
      },
    },
  });
  assert.equal(run.run(), 0);
  assert.equal(turns, 1);
  assert.equal(block.built.iso.read("iso/shutdown/requested"), false);
});

test("a turn-driven block reads a worker's shutdown requested before its mailbox's Null", () => {
  let asked = false;
  const iso = new IsoStore({ turns: new Turns("t"), shuttingDown: () => asked, mailbox: () => undefined });
  assert.equal(iso.read("iso/shutdown/requested"), false);
  asked = true;
  assert.equal(iso.read("iso/shutdown/requested"), true);
  assert.deepEqual(iso.read("iso/shutdown"), { requested: true });
});

test("a resident stopped block shut down ends at its gate", async (t) => {
  const host = await WorkerHost.start({
    createWorker: () => {
      const worker = new Worker(new URL("../worker.ts", import.meta.url));
      t.after(async () => {
        await worker.terminate();
      });
      return worker;
    },
    wasm: await stopper(),
    record: true,
  });
  await new Promise((done) => setTimeout(done, 100));
  const finished = await Promise.race([
    host.shutdown(),
    new Promise((done) => setTimeout(() => done("timed out"), 10_000)),
  ]);
  assert.equal(finished, 0);
  const results = fromJsonl(host.transcript() ?? "")
    .filter((line) => op(line) === "turned")
    .map((line) => (line as unknown as Record<string, unknown>)["result"]);
  // The turn that stopped, and none after the shutdown.
  assert.deepEqual(results, [3]);
});

// === Split invariance, broken ===

/// A guest that ticks one unit at a time and reads `iso/self/id` at every
/// 5th tick, before its turn returns at that tick; it finishes at 20.
/// `broken`: a short turn (budget under 10) skips every read it is due.
function ticker(store: () => HostStore, broken: boolean): TurnGuest {
  let stamp = 0n;
  return {
    stamp: () => stamp,
    turn: (budget) => {
      const end = stamp + budget;
      while (stamp < end) {
        stamp += 1n;
        const skip = broken && budget < 10n;
        if (stamp % 5n === 0n && !skip) store().read("iso/self/id");
        if (stamp >= 20n) return 2;
      }
      return 0;
    },
  };
}

/// Seek a ticker's recording to stamp `at` (inside the first turn, of 10,
/// split there).
function seekTicker(broken: boolean, at: bigint): unknown {
  let stamp: () => Stamp | undefined = () => undefined;
  const recording = new RecordingStore(new Plain(), { stamp: () => stamp() });
  const recorded = ticker(() => recording, false);
  stamp = recorded.stamp;
  driveTurns({ guest: recorded, spec: legacySpec("t", 10n), turns: new Turns("t"), recording, idleWait: () => WOKEN });
  const replaying = new ReplayingStore(recording.entries, {
    live: new Plain(),
    unit: { at },
    stamp: () => stamp(),
  });
  const sought = ticker(() => replaying, broken);
  stamp = sought.stamp;
  try {
    driveTurns({ guest: sought, spec: legacySpec("t", 10n), turns: new Turns("t"), replaying, idleWait: () => WOKEN });
  } catch (error) {
    return error;
  }
  return undefined;
}

test("43. a split turn that skips an operation stamped below its landing diverges", () => {
  assert.equal(seekTicker(false, 5n), undefined);
  assert.equal(seekTicker(false, 6n), undefined);
  // The read stamped exactly at the landing (5) may fall on either side
  // of it: the split checks `< N` (spec 16, *What is not checked*).
  assert.equal(seekTicker(true, 5n), undefined);
  // One stamped below it (5, split at 6) is an operation the short turn
  // skipped.
  const error = seekTicker(true, 6n);
  assert.ok(error instanceof StoreError, String(error));
  assert.match(error.message, /the turn split at stamp 6 returned without read iso\/self\/id.*broke split invariance/);
});

// === Repeat lines and stamp progressions ===

test("an operation off a repeat line's stamp progression is its own line", () => {
  let at = 0n;
  const recording = new RecordingStore(new Plain(), { stamp: () => at });
  for (const stamp of [1n, 2n, 3n, 4n, 10n]) {
    at = stamp;
    recording.read("iso/self/id");
  }
  const lines = fromJsonl(recording.jsonl()) as unknown as Record<string, unknown>[];
  assert.deepEqual(
    lines.map((line) => (line["op"] === "repeat" ? line : line["stamp"])),
    [1, 2, { count: 2, op: "repeat", period: 1, stamp: { first: 3, step: 1 } }, 10],
  );
  // Expanded, each operation carries its own stamp back.
  assert.deepEqual(
    Array.from(operations(fromJsonl(recording.jsonl())), ({ entry }) => stampOf(entry)),
    [1n, 2n, 3n, 4n, 10n],
  );
});

// === The network's once read ===

test("the network's once read answers at once, and the next one in order", async () => {
  const network = new BrowserNetwork();
  const view = network.view("probe");
  // Nothing is ready: the aggregate wait would park — through the
  // resumable view and the granted view beneath it alike.
  assert.equal(view.tryRead("tcp/ready/wait"), WOULD_WAIT);
  assert.deepEqual(view.tryRead("tcp/ready"), { value: view.read("tcp/ready") });
  const granted = view.inner as GrantedView;
  assert.equal(granted.tryRead("tcp/ready/wait"), WOULD_WAIT);
  assert.deepEqual(granted.tryRead("tcp/ready"), { value: granted.read("tcp/ready") });
  const ring = new ByteRing(createRing());
  const server = new NetServer(view, ring, () => {});
  const answer = async (): Promise<Record<string, unknown>> => {
    for (let tries = 0; tries < 100 && ring.available() < 4; tries += 1) {
      await new Promise((done) => setTimeout(done, 5));
    }
    const head = ring.readExactly(4, 0);
    assert.equal(head.length, 4, "an answer came");
    const length = new DataView(head.buffer, head.byteOffset).getUint32(0, true);
    return decodeValueJsonBytes(ring.readExactly(length, 0)) as Record<string, unknown>;
  };
  server.handle({ type: "net", seq: 1, op: "read", path: "tcp/ready/wait", once: true });
  assert.deepEqual(await answer(), { parked: true, seq: 1 });
  server.handle({ type: "net", seq: 2, op: "read", path: "tcp/ready" });
  const next = await answer();
  assert.equal(next["seq"], 2);
  assert.ok("ok" in next);
});
