// Transcript tests: the store wrappers, the wire format's fidelity,
// worker-mode record/replay — and the cross-host half of the fixture
// contract: a transcript recorded by the native runtime replays here,
// against the same committed guest, byte-for-byte.

import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";
import { Worker } from "node:worker_threads";

import {
  instantiate,
  JsonFloat,
  RawJson,
  status,
  StoreError,
  valueText,
  type HostStore,
} from "../structfs-host.ts";
import {
  digestOf,
  fromJsonl,
  RecordingStore,
  ReplayingStore,
  toJsonl,
} from "../transcript.ts";
import { IsoStore } from "../iso-store.ts";
import { WorkerHost } from "../worker-host.ts";

/// A world of canned answers, for exercising the wrappers without a
/// guest: values by path, absences, and one refusal.
class CannedStore implements HostStore {
  read(path: string): unknown {
    if (path === "iso/random/uuid") return "u-1";
    if (path === "missing") return undefined;
    throw new StoreError(status.PERMISSION_DENIED, `not wired: ${path}`);
  }

  write(path: string, _value: unknown): string {
    return path;
  }
}

test("record then replay answers in order, refusals included", () => {
  const recording = new RecordingStore(new CannedStore());
  assert.equal(recording.read("iso/random/uuid"), "u-1");
  assert.equal(recording.read("missing"), undefined);
  assert.throws(() => recording.read("secrets"), StoreError);
  assert.equal(recording.write("iso/log/info", "ran"), "iso/log/info");

  const replay = new ReplayingStore(recording.entries);
  assert.equal(replay.read("iso/random/uuid"), "u-1");
  assert.equal(replay.read("missing"), undefined);
  assert.throws(
    () => replay.read("secrets"),
    (error: unknown) =>
      error instanceof StoreError &&
      error.code === status.PERMISSION_DENIED,
  );
  assert.equal(replay.write("iso/log/info", "ran"), "iso/log/info");
  assert.equal(replay.remaining(), 0);
});

test("divergence, different data, and exhaustion fail loudly", () => {
  const recording = new RecordingStore(new CannedStore());
  recording.read("iso/random/uuid");
  recording.write("iso/log/info", "ran");

  // A different question, with the entry index in the error.
  const asked = new ReplayingStore(recording.entries);
  assert.throws(
    () => asked.read("iso/time/now"),
    (error: unknown) =>
      error instanceof StoreError &&
      error.code === status.CONFLICT &&
      error.message.includes("diverged at entry 0"),
  );

  // The same path with different data is a diverged run.
  const lied = new ReplayingStore(recording.entries);
  lied.read("iso/random/uuid");
  assert.throws(
    () => lied.write("iso/log/info", "different"),
    (error: unknown) =>
      error instanceof StoreError &&
      error.message.includes("different data"),
  );

  // Asking more than the transcript holds runs it out.
  const out = new ReplayingStore(recording.entries);
  out.read("iso/random/uuid");
  out.write("iso/log/info", "ran");
  assert.throws(
    () => out.read("iso/random/uuid"),
    (error: unknown) =>
      error instanceof StoreError && error.message.includes("ran out"),
  );
});

test("class records are skipped but keep their lines (shared fixture)", async () => {
  // The same fixture, and the same messages, as the native runtime's
  // `the_class_record_fixture_reports_lines` test.
  const jsonl = await readFile(
    new URL("./fixtures/class-records.jsonl", import.meta.url),
    "utf8",
  );
  const entries = fromJsonl(jsonl);
  const diverged = new ReplayingStore(entries);
  diverged.read("iso/time/now");
  assert.equal(diverged.position(), 2, "the next operation is line 2");
  assert.throws(
    () => diverged.read("iso/self/id"),
    (error: unknown) =>
      error instanceof StoreError &&
      error.message.startsWith(
        "replay diverged at entry 2: the transcript recorded read iso/random/uuid",
      ),
  );
  const out = new ReplayingStore(entries);
  out.read("iso/time/now");
  out.read("iso/random/uuid");
  assert.equal(out.remaining(), 0);
  // Running out is a divergence, and it is sticky: every later operation
  // fails with the first one's message (spec 12), whatever it asks.
  for (const path of ["iso/time/now", "iso/self/id"]) {
    assert.throws(
      () => out.read(path),
      (error: unknown) =>
        error instanceof StoreError &&
        error.message.startsWith(
          "replay diverged: the transcript ran out after entry 2, at read iso/time/now",
        ),
    );
  }
  assert.match(out.divergence() ?? "", /ran out after entry 2/);
});

test("a divergence fails the run: every later operation fails with it", () => {
  const replay = new ReplayingStore([
    { op: "read", path: "iso/time/now", answer: { found: { parsed: "t" } } },
    { op: "read", path: "iso/self/id", answer: { found: { parsed: "block:b" } } },
  ]);
  assert.equal(replay.divergence(), undefined);
  assert.throws(() => replay.read("iso/random/uuid"), /replay diverged at entry 0/);
  // Asking the recorded question next does not recover the run.
  assert.throws(() => replay.read("iso/self/id"), /replay diverged at entry 0/);
  assert.match(replay.divergence() ?? "", /^replay diverged at entry 0/);
});

test("running out after a shutdown is cancelled, never sticky; before one it diverges", () => {
  let shuttingDown = false;
  const replay = new ReplayingStore(
    [{ op: "read", path: "iso/self/id", answer: { found: { parsed: "block:b" } } }],
    { shuttingDown: () => shuttingDown },
  );
  replay.read("iso/self/id");
  shuttingDown = true;
  for (let i = 0; i < 2; i += 1) {
    assert.throws(
      () => replay.read("iso/time/now"),
      (error: unknown) =>
        error instanceof StoreError &&
        error.code === status.CANCELLED &&
        error.message === "read iso/time/now: the replay's transcript ends at the shutdown",
    );
  }
  assert.equal(replay.divergence(), undefined);
  shuttingDown = false;
  assert.throws(() => replay.read("iso/time/now"), /replay diverged: the transcript ran out/);
  assert.notEqual(replay.divergence(), undefined);
});

test("the JSONL round trip preserves integers beyond 2^53", () => {
  const ns = "1788841819523489123";
  const recording = new RecordingStore({
    read: () => new RawJson(ns),
    write: (path) => path,
  });
  recording.read("iso/time/now_unix_ns");

  const entries = fromJsonl(toJsonl(recording.entries));
  const replay = new ReplayingStore(entries);
  const value = replay.read("iso/time/now_unix_ns");
  // Served back to a guest, the rendering is byte-identical — no
  // JSON.parse rounding anywhere on the path.
  assert.equal(valueText(value), ns);
});

test("digests cover every payload, over its canonical rendering", () => {
  // Matches the native runtime's fnv1a-64 over {"parsed":"hi"} — the
  // committed fixtures pin the rest (maps, floats) end to end.
  assert.equal(digestOf("hi"), "a528605174a7fbcb");
  assert.equal(digestOf(42), digestOf(42));
  // Key order does not change a digest: the rendering is canonical.
  assert.equal(digestOf({ b: 1, a: 2 }), digestOf({ a: 2, b: 1 }));
  // A float stays a float: 1.0 and 1 are different payloads.
  assert.notEqual(digestOf(new JsonFloat(1)), digestOf(1));
  assert.equal(digestOf(new JsonFloat(0.1)), digestOf(0.1));
});

test("cross-host: the native runtime's recording replays this guest", async () => {
  const wasm = await readFile(
    new URL("./fixtures/transcript-probe.wasm", import.meta.url),
  );
  const jsonl = await readFile(
    new URL("./fixtures/rust-recorded.jsonl", import.meta.url),
    "utf8",
  );
  const replay = new ReplayingStore(fromJsonl(jsonl));
  const guest = await instantiate(wasm, replay);
  assert.equal(guest.manifest().name, "transcript-probe");
  // Exit codes name the probe's first failed expectation; 0 means every
  // recorded answer — the uuid, the ns clock, the refusal, both write
  // acknowledgements and digests — crossed identically.
  assert.equal(guest.run(), 0);
  assert.equal(replay.remaining(), 0);
});

test("worker mode records and replays a resident run", async (t) => {
  const wasm = await readFile(new URL("../kv.wasm", import.meta.url));
  const recorded = await WorkerHost.start({
    createWorker: () => {
      const worker = new Worker(new URL("../worker.ts", import.meta.url));
      t.after(async () => { await worker.terminate(); });
      return worker;
    },
    wasm,
    record: true,
  });
  await recorded.request("write", "greeting", "hello");
  const read = await recorded.request("read", "greeting");
  assert.deepEqual(read, { result: "ok", present: true, value: "hello" });
  assert.equal(await recorded.shutdown(), 0);

  const transcript = recorded.transcript();
  assert.ok(transcript !== undefined && transcript.length > 0);

  // Replay: the channel is never waited on, no requests are sent, and
  // the guest re-runs the recorded session to the same exit.
  const replayed = await WorkerHost.start({
    createWorker: () => {
      const worker = new Worker(new URL("../worker.ts", import.meta.url));
      t.after(async () => { await worker.terminate(); });
      return worker;
    },
    wasm,
    replay: transcript,
  });
  assert.equal(await replayed.shutdown(), 0);
  assert.equal(replayed.transcriptRemaining(), 0);
});

test("a seek replays a prefix and the guest serves live from that state", async () => {
  const wasm = await readFile(new URL("../kv.wasm", import.meta.url));

  // Record a session: one write served, one read served, shutdown.
  const iso = new IsoStore();
  iso.enqueue("write", "a", 1);
  iso.enqueue("read", "a");
  const recorded = new RecordingStore(iso);
  assert.equal((await instantiate(wasm, recorded)).run(), 0);

  // Seek to the guest's second mailbox read: the served write is in the
  // prefix, everything after runs live.
  const mailboxReads = recorded.entries
    .map((entry, index) => ({ entry, index }))
    .filter(
      ({ entry }) =>
        entry.op === "read" && entry.path === "iso/server/requests",
    );
  const second = mailboxReads[1];
  assert.ok(second !== undefined, "the recording serves two requests");

  const live = new IsoStore();
  const readBack = live.enqueue("read", "a");
  const replay = new ReplayingStore(recorded.entries, {
    until: second.index,
    live,
  });
  assert.equal((await instantiate(wasm, replay)).run(), 0);

  // The handed-off guest answered a live request from replayed state:
  // the write it "performed" during the prefix is really in its memory.
  assert.ok(replay.handedOff());
  assert.deepEqual(live.responses.get(readBack), { result: "ok", present: true, value: 1 });
});

test("a seek past effects into non-iso targets is refused", () => {
  const entries = fromJsonl(
    '{"op":"write","path":"services/kv/x","answer":{"wrote":"services/kv/x"}}\n',
  );
  assert.throws(
    () => new ReplayingStore(entries, { live: new IsoStore() }),
    (error: unknown) =>
      error instanceof StoreError &&
      error.message.includes("cannot seek past entry 0"),
  );
  // The same prefix without a handoff is a legitimate strict replay.
  new ReplayingStore(entries);
});
