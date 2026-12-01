// Repeat lines (spec 12, *Repeated Operations*): a polling block's idle
// stretches recorded as one line each, decided exactly as the native
// recorder decides — the committed polling fixture holds the two hosts to
// the same bytes — and expanded identically on replay, seek, preamble
// profiles and session links.

import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";

import { createBlockStore } from "../block-store.ts";
import { SeededSources } from "../determinism.ts";
import { IsoStore } from "../iso-store.ts";
import { SessionLog } from "../session.ts";
import { splitmix64, splitmix64Skip } from "../hash.ts";
import { instantiate, JsonFloat, status, StoreError, type HostStore } from "../structfs-host.ts";
import {
  fromJsonl,
  MAX_REPEAT_COUNT,
  RECORDED_REPEAT_LIMIT,
  operations,
  preambleProfile,
  RecordingStore,
  ReplayingStore,
  toJsonl,
  type TranscriptEntry,
  type TranscriptLine,
} from "../transcript.ts";

const DRAIN = "iso/server/requests/pending";

/// Answers by path: an empty mailbox, absent shutdown checks and polls,
/// and the `values` given (each read takes the next).
class Polled implements HostStore {
  private readonly values: Map<string, unknown[]>;

  constructor(values: Map<string, unknown[]> = new Map()) {
    this.values = values;
  }

  read(path: string): unknown {
    if (path === DRAIN) return [];
    const queued = this.values.get(path);
    if (queued !== undefined && queued.length > 0) return queued.shift();
    return undefined;
  }

  write(path: string, _value: unknown): string {
    return path;
  }
}

const repeat = (period: number, count: number): string =>
  JSON.stringify({ count, op: "repeat", period });

test("repeated operations are one line, linking every operation to it", () => {
  const recording = new RecordingStore(new Polled());
  const reads = [
    "iso/time/now",
    ...Array<string>(10).fill(DRAIN),
    "iso/self/id",
    ...Array.from({ length: 5 }, () => [DRAIN, "iso/shutdown/requested", "svc/tcp/ready"]).flat(),
    "iso/random/uuid",
  ];
  const linked = reads.map((path) => {
    recording.read(path);
    return recording.linked();
  });
  const lines = recording.jsonl().trimEnd().split("\n");
  // The native `repeated_operations_are_one_line`, decision for decision.
  assert.equal(lines.length, 13);
  assert.equal(lines[3], repeat(1, 8));
  assert.equal(lines[11], repeat(3, 9));
  assert.deepEqual(linked, [
    0, 1, 2,
    ...Array<number>(8).fill(3),
    4, 5, 6, 7, 8, 9, 10,
    ...Array<number>(9).fill(11),
    12,
  ]);
  const ops = [...operations(fromJsonl(recording.jsonl()))];
  assert.deepEqual(ops.map((op) => op.entry.path), reads);
  assert.deepEqual(ops.map((op) => op.line), linked);

  const replay = new ReplayingStore(fromJsonl(recording.jsonl()));
  assert.equal(replay.remaining(), reads.length);
  reads.forEach((path, i) => {
    replay.read(path);
    assert.equal(replay.linked(), linked[i]);
  });
  assert.equal(replay.remaining(), 0);
  assert.throws(() => replay.read("iso/time/now"), /ran out after entry 12/);
  assert.equal(replay.linked(), undefined);
});

test("only identical answers repeat", () => {
  // Two of a kind, then one alike but not identical: were it taken for
  // the same, the third would start a repeat line.
  const answers = [
    1, 1, new JsonFloat(1), "s1",
    new JsonFloat(-0), new JsonFloat(-0), new JsonFloat(0), "s2",
    new Uint8Array([1]), new Uint8Array([1]), [1], "s3",
    undefined, undefined, null,
  ];
  const recording = new RecordingStore(new Polled(new Map([["iso/x", answers.slice()]])));
  for (let i = 0; i < answers.length; i += 1) recording.read("iso/x");
  const lines = recording.jsonl().trimEnd().split("\n");
  assert.equal(lines.length, answers.length);
  assert.ok(!lines.some((line) => line.includes('"repeat"')));
  // And three identical ones do.
  const again = new RecordingStore(new Polled(new Map([["iso/x", [new JsonFloat(-0), new JsonFloat(-0), new JsonFloat(-0)]]])));
  for (let i = 0; i < 3; i += 1) again.read("iso/x");
  assert.equal(again.jsonl().trimEnd().split("\n")[2], repeat(1, 1));
});

const committedPoll = (): Promise<string> =>
  readFile(new URL("./fixtures/poll-recorded.jsonl", import.meta.url), "utf8");
const pollProbe = (): Promise<Buffer> =>
  readFile(new URL("./fixtures/poll-probe.wasm", import.meta.url));

test("cross-host: a polling guest records the native repeat lines byte for byte", async () => {
  const iso = new IsoStore({
    sources: new SeededSources(42, "cross-host/probe"),
    block: "cross-host/probe",
  });
  const recording = new RecordingStore(iso);
  assert.equal((await instantiate(await pollProbe(), recording)).run(), 0);
  assert.equal(recording.jsonl(), await committedPoll());

  // Tagged lines (`fw --record`'s form) hold the same lines, and replay.
  const tagged = new RecordingStore(
    new IsoStore({ sources: new SeededSources(42, "cross-host/probe"), block: "cross-host/probe" }),
    { format: "value-json" },
  );
  assert.equal((await instantiate(await pollProbe(), tagged)).run(), 0);
  assert.deepEqual(
    toJsonl(fromJsonl(tagged.jsonl())),
    (await committedPoll()).trimEnd(),
  );
});

test("the polling fixture replays, and seeks into the middle of each repeat line", async () => {
  const committed = await committedPoll();
  const replay = new ReplayingStore(fromJsonl(committed));
  assert.equal(replay.remaining(), 33);
  assert.equal((await instantiate(await pollProbe(), replay)).run(), 0);
  assert.equal(replay.remaining(), 0);
  assert.equal(replay.divergence(), undefined);

  const determinism = { seed: 42, block: "cross-host/probe" };
  for (const horizon of [5, 17, 26, 31]) {
    const session = new SessionLog();
    const sought = createBlockStore({
      replay: committed,
      seek: horizon,
      determinism,
      session: "cross-host/probe",
      witness: (event) => session.witness(event),
    });
    assert.equal(sought.replaying?.remaining(), horizon);
    assert.equal((await instantiate(await pollProbe(), sought.store)).run(), 0, `horizon ${horizon}`);
    assert.ok(sought.replaying?.handedOff());
    // The prefix links the lines it consumed; the live rest links none.
    const lines = Array.from(operations(fromJsonl(committed)), (op) => op.line);
    assert.deepEqual(
      session.entries.map((entry) => entry.entry),
      [...lines.slice(0, horizon), ...Array<undefined>(33 - horizon).fill(undefined)],
    );
  }
});

test("a divergence inside a repeat line names its line, and sticks", () => {
  const recording = new RecordingStore(new Polled());
  recording.read("iso/time/now");
  for (let i = 0; i < 6; i += 1) {
    recording.read(DRAIN);
    recording.read("iso/shutdown/requested");
  }
  const lines = fromJsonl(recording.jsonl());
  assert.equal(JSON.stringify(lines[5]), repeat(2, 8));
  const replay = new ReplayingStore(lines);
  replay.read("iso/time/now");
  for (let i = 0; i < 3; i += 1) {
    replay.read(DRAIN);
    replay.read("iso/shutdown/requested");
  }
  replay.read(DRAIN);
  const diverged =
    "replay diverged at entry 5: the transcript recorded read iso/shutdown/requested, " +
    `the run asked read ${DRAIN}`;
  assert.throws(() => replay.read(DRAIN), (error: unknown) => error instanceof StoreError && error.message.startsWith(diverged));
  assert.throws(() => replay.read("iso/shutdown/requested"), (error: unknown) => error instanceof StoreError && error.message.startsWith(diverged));
  assert.ok(replay.divergence()?.startsWith(diverged));
});

test("a class record ends a repeat line", () => {
  const marker = { op: "class", path: "svc" };
  let pending: unknown[] = [];
  const lens = {
    classOf: () => undefined,
    takePending: () => {
      const taken = pending;
      pending = [];
      return taken;
    },
  };
  const recording = new RecordingStore(new Polled(), { lens: lens as never });
  for (let i = 0; i < 4; i += 1) recording.read(DRAIN);
  pending = [marker];
  for (let i = 0; i < 3; i += 1) {
    recording.read(DRAIN);
    assert.equal(recording.linked(), 4);
  }
  const lines = recording.jsonl().trimEnd().split("\n");
  assert.equal(lines.length, 5);
  assert.deepEqual([lines[2], lines[4]], [repeat(1, 2), repeat(1, 3)]);
  assert.equal(lines[3], JSON.stringify(marker));
  const replay = new ReplayingStore(fromJsonl(recording.jsonl()));
  assert.equal(replay.remaining(), 7);
  for (let i = 0; i < 7; i += 1) replay.read(DRAIN);
  assert.equal(replay.remaining(), 0);
});

test("malformed repeat lines are refused", () => {
  const entry: TranscriptLine = { op: "read", path: "iso/time/now", answer: "absent" };
  for (const bad of [
    { op: "repeat", period: 0, count: 1 },
    { op: "repeat", period: 2, count: 1 },
    { op: "repeat", period: 65, count: 1 },
    { op: "repeat", period: 1, count: 0 },
    { op: "repeat", period: 1, count: MAX_REPEAT_COUNT + 2 },
    { op: "repeat", period: "1", count: 1 },
    { op: "repeat", period: new JsonFloat(1), count: 1 },
  ]) {
    const lines = [entry, bad as unknown as TranscriptLine];
    assert.throws(() => new ReplayingStore(lines), /malformed repeat line at line 1/, JSON.stringify(bad));
    assert.throws(() => operations(lines), /malformed repeat line at line 1/);
  }
  // The largest count is counted, not expanded.
  const replay = new ReplayingStore([entry, { op: "repeat", period: 1, count: MAX_REPEAT_COUNT }]);
  assert.equal(replay.remaining(), MAX_REPEAT_COUNT + 1);
});

test("preamble profiles count repeated operations", () => {
  const found = (path: string): TranscriptEntry => ({ op: "read", path, answer: { found: { parsed: "x" } } });
  const lines: TranscriptLine[] = [found("iso/random/uuid"), found("iso/time/now"), found("iso/random/uuid"), found("iso/time/now"), { op: "repeat", period: 2, count: 7 }];
  assert.deepEqual(preambleProfile(lines), { entropyWords: 12n, clockTicks: 5n });
  assert.deepEqual(preambleProfile(lines, 7), { entropyWords: 8n, clockTicks: 3n });
  // Entropy is exact past 2^53 and saturates at 2^64 − 1, as natively
  // (`preamble_profiles_count_repeated_operations` pins the same counts).
  const bytes = found("iso/random/bytes/1048576");
  for (const [count, words] of [
    [MAX_REPEAT_COUNT, 2n ** 64n - 1n],
    [2 ** 40, 2n ** 40n * 131_072n + 131_072n],
  ] as const) {
    assert.equal(preambleProfile([bytes, { op: "repeat", period: 1, count }]).entropyWords, words);
  }
  const hostile: TranscriptLine[] = [found("iso/time/after/9223372036854"), { op: "repeat", period: 1, count: MAX_REPEAT_COUNT }];
  assert.equal(preambleProfile(hostile).clockTicks, 2n ** 64n - 1n);
});

// Spec 16, *Clock advances*: the counts the native
// `clock_advances_ride_on_the_next_line_and_repeat` and
// `older_clock_records_still_replay_and_seek` pin.
test("preamble profiles add clock advances and older clock records", () => {
  const now: TranscriptEntry = { op: "read", path: "iso/time/monotonic", answer: { found: { parsed: 0 } } };
  const idle = (ns: number): TranscriptEntry => ({ op: "read", path: DRAIN, answer: { found: { parsed: [] } }, advance_ns: ns });
  const lines: TranscriptLine[] = [now, idle(10_000_000), idle(10_000_000), { op: "repeat", period: 1, count: 4 }, idle(5_000_000)];
  for (const [until, ticks] of [[1, 1n], [2, 11n], [5, 41n], [7, 61n], [8, 66n]] as const) {
    assert.equal(preambleProfile(lines, until).clockTicks, ticks, `${until}`);
  }
  // A replay answers every operation, the advances aside.
  const replay = new ReplayingStore(lines);
  replay.read("iso/time/monotonic");
  for (let i = 0; i < 7; i += 1) assert.deepEqual(replay.read(DRAIN), []);
  assert.equal(replay.remaining(), 0);

  const at = (ms: number): TranscriptEntry => ({ op: "read", path: "iso/time/monotonic", answer: { found: { parsed: ms * 1_000_000 } } });
  const clock = (ns: number): TranscriptLine => ({ op: "clock", advance_ns: ns }) as unknown as TranscriptLine;
  const older: TranscriptLine[] = [at(0), clock(10_000_000), at(11), clock(5_000_000), at(17)];
  for (const [until, ticks] of [[1, 1n], [2, 12n], [3, 18n]] as const) {
    assert.equal(preambleProfile(older, until).clockTicks, ticks, `${until}`);
  }
  const replayed = new ReplayingStore(older);
  for (const ms of [0, 11, 17]) assert.equal(replayed.read("iso/time/monotonic"), ms * 1_000_000);
  assert.equal(replayed.remaining(), 0);
});

// As natively (`malformed_clock_advances_are_refused`): an advance that is
// not a u64 refuses the transcript, on an entry or an older clock record.
test("malformed clock advances are refused", () => {
  const entry = `{"advance_ns":ADV,"answer":"absent","op":"read","path":"iso/self/id"}`;
  const clock = `{"advance_ns":ADV,"op":"clock"}`;
  for (const template of [entry, clock]) {
    for (const bad of ["-5", "1.5", `"10"`, "18446744073709551616"]) {
      const lines = fromJsonl(template.replace("ADV", bad));
      assert.throws(() => new ReplayingStore(lines), /malformed clock advance at line 0/, bad);
      assert.throws(() => preambleProfile(lines), /malformed clock advance at line 0/, bad);
    }
    const fine = fromJsonl(template.replace("ADV", "18446744073709551615"));
    new ReplayingStore(fine);
    assert.equal(preambleProfile(fine).clockTicks, 18_446_744_073_710n);
  }
});

test("a seek's fast-forward is a jump: a huge prefix count costs nothing", () => {
  const walked = new SeededSources(3, "j/j");
  for (let i = 0; i < 1000; i += 1) walked.entropyBytes(8);
  const jumped = new SeededSources(3, "j/j");
  jumped.fastForward(1000, 0);
  assert.deepEqual(jumped.entropyBytes(16), walked.entropyBytes(16));
  const started = Date.now();
  new SeededSources(3, "j/j").fastForward(Number.MAX_SAFE_INTEGER, 0);
  assert.ok(Date.now() - started < 1000);
  // A saturated count skips modulo 2^64: the native `skipping_is_drawing`
  // pins the same word.
  const state = { value: 42n };
  splitmix64Skip(state, 2n ** 64n - 1n);
  assert.equal(splitmix64(state), 0xa759ea27d4727622n);
});

test("a full repeat line ends at the recorder's limit, and the next operation opens another", () => {
  const recording = new RecordingStore(new Polled());
  const linked: (number | undefined)[] = [];
  for (let i = 0; i < RECORDED_REPEAT_LIMIT + 12; i += 1) {
    recording.read(DRAIN);
    linked.push(recording.linked());
  }
  const lines = recording.jsonl().trimEnd().split("\n");
  // The native `a_full_repeat_line_is_written_at_once`, line for line.
  assert.equal(lines.length, 4);
  assert.equal(lines[2], repeat(1, RECORDED_REPEAT_LIMIT));
  assert.equal(lines[3], repeat(1, 10));
  assert.deepEqual(
    linked,
    [0, 1, ...Array<number>(RECORDED_REPEAT_LIMIT).fill(2), ...Array<number>(10).fill(3)],
  );
  const replay = new ReplayingStore(fromJsonl(recording.jsonl()));
  assert.equal(replay.remaining(), RECORDED_REPEAT_LIMIT + 12);
});

/// The native `cycling_reads`: a start, 4201 operations cycling
/// x/y/z, an end — unset variables, every one absent on the iso surface.
const cyclingReads = (): string[] => [
  "iso/env/start",
  ...Array.from({ length: 4201 }, (_, i) => `iso/env/${["x", "y", "z"][i % 3]}`),
  "iso/env/end",
];

test("cross-host: a cycle across the repeat limit, mid-phase, is the committed lines", async () => {
  const committed = await readFile(new URL("./fixtures/repeat-cap.jsonl", import.meta.url), "utf8");
  const recording = new RecordingStore(new IsoStore());
  for (const path of cyclingReads()) assert.equal(recording.read(path), undefined);
  assert.equal(recording.jsonl(), committed);
  const lines = committed.trimEnd().split("\n");
  assert.equal(lines.length, 10);
  assert.equal(lines[7], repeat(3, RECORDED_REPEAT_LIMIT));
  assert.equal(lines[8], repeat(3, 99));

  const replay = new ReplayingStore(fromJsonl(committed));
  for (const path of cyclingReads()) assert.equal(replay.read(path), undefined);
  assert.equal(replay.remaining(), 0);
  assert.equal(replay.divergence(), undefined);

  // Past 7 + 4096: inside the second repeat line, then live.
  const sought = new ReplayingStore(fromJsonl(committed), { until: 4150, live: new IsoStore() });
  const reads = cyclingReads();
  reads.forEach((path, i) => {
    assert.equal(sought.handedOff(), i >= 4150);
    if (i === 4149) assert.equal(sought.position(), 8);
    assert.equal(sought.read(path), undefined);
  });
  assert.ok(sought.handedOff());
});

test("operations expand lazily: a hostile count costs what is taken", () => {
  const entry: TranscriptLine = { op: "read", path: "iso/time/now", answer: "absent" };
  const ops = operations([entry, { op: "repeat", period: 1, count: MAX_REPEAT_COUNT }]);
  const taken = [];
  for (const op of ops) {
    taken.push(op.line);
    if (taken.length === 3) break;
  }
  assert.deepEqual(taken, [0, 1, 1]);
});

test("a seek past the transcript's end is refused, not handed off early", () => {
  const recording = new RecordingStore(new Polled());
  for (let i = 0; i < 11; i += 1) recording.read(DRAIN);
  const lines = fromJsonl(recording.jsonl());
  const live = new Polled();
  assert.equal(new ReplayingStore(lines, { until: 11, live }).remaining(), 11);
  assert.throws(
    () => new ReplayingStore(lines, { until: 12, live }),
    (error: unknown) =>
      error instanceof StoreError &&
      error.code === status.CONFLICT &&
      error.message === "cannot seek to operation 12: the transcript holds only 11 operations",
  );
});
