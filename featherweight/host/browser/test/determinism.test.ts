// Determinism tests: the seeded sources' pinned derivations, and the
// flagship — the same seed is the same run on both hosts, held to the
// committed fixture the native runtime recorded.

import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";

import { createBlockStore } from "../block-store.ts";
import { MAX_AFTER_MS, SeededSources } from "../determinism.ts";
import { IsoStore } from "../iso-store.ts";
import {
  instantiate,
  status,
  StoreError,
  valueText,
  type HostStore,
} from "../structfs-host.ts";
import {
  fromJsonl,
  preambleProfile,
  RecordingStore,
  toJsonl,
  type TranscriptEntry,
} from "../transcript.ts";
import { opsJson, PARITY_OPS, parityJsonl, recordParity, type ParityOp } from "./parity.ts";

test("seeded sources are stable per block and distinct across blocks", () => {
  const a1 = new SeededSources(42, "demo/api").entropyBytes(16);
  const a2 = new SeededSources(42, "demo/api").entropyBytes(16);
  const b = new SeededSources(42, "demo/cache").entropyBytes(16);
  assert.deepEqual(a1, a2);
  assert.notDeepEqual(a1, b);
});

test("the virtual clock starts at the epoch and moves one tick per read", () => {
  const sources = new SeededSources(7, "demo/api");
  assert.equal(sources.nowUnixNs().text, "946684800000000000");
  assert.equal(sources.nowUnixNs().text, "946684800001000000");
  sources.advanceAfter(30_000);
  assert.equal(sources.nowUnixNs().text, "946684830002000000");
});

test("seeded uuids carry the version and variant bits", () => {
  const uuid = new SeededSources(42, "demo/api").uuid();
  assert.match(
    uuid,
    /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/,
  );
});

test("unserved iso sections are no_route; non-iso paths are denied", () => {
  const iso = new IsoStore();
  // The parity rule both hosts pin: no route to an unserved iso section,
  // absent beneath a served one, unwired-namespace denial outside iso.
  assert.throws(
    () => iso.read("iso/secrets"),
    (error: unknown) =>
      error instanceof StoreError && error.code === status.NOT_FOUND && error.detail.kind === "no_route",
  );
  assert.equal(iso.read("iso/env/secrets"), undefined);
  assert.throws(
    () => iso.read("secrets"),
    (error: unknown) =>
      error instanceof StoreError && error.code === status.PERMISSION_DENIED,
  );
});

test("cross-host: the same seed is the same run on both hosts", async () => {
  const wasm = await readFile(
    new URL("./fixtures/transcript-probe.wasm", import.meta.url),
  );
  const iso = new IsoStore({
    sources: new SeededSources(42, "cross-host/probe"),
    block: "cross-host/probe",
  });
  const recording = new RecordingStore(iso);
  assert.equal((await instantiate(wasm, recording)).run(), 0);

  const committed = await readFile(
    new URL("./fixtures/seeded-recorded.jsonl", import.meta.url),
    "utf8",
  );
  // Byte-identical: canonical key order, the native refusal messages,
  // the seeded uuid, the virtual timestamp, acknowledgements, digests.
  assert.equal(recording.jsonl(), committed);
  // Spot-check the seeded uuid against the committed run.
  assert.equal(
    valueText(new SeededSources(42, "cross-host/probe").uuid()),
    '"a536d69f-7aef-4ce7-a22f-6ceb48463b4d"',
  );
});

test("cross-host: live recordings differ only in the world's values", async () => {
  const read = (name: string) =>
    readFile(new URL(`./fixtures/${name}`, import.meta.url), "utf8");
  // The uuid and the wall clock are the world's; every other byte —
  // key order, messages, digests — is the hosts' and must agree.
  const mask = (text: string): string[] =>
    text
      .trimEnd()
      .split("\n")
      .map((line) => {
        const entry = fromJsonl(line)[0] as TranscriptEntry;
        const worldly =
          entry.op === "read" &&
          (entry.path === "iso/random/uuid" ||
            entry.path === "iso/time/now_unix_ns");
        return worldly
          ? toJsonl([{ ...entry, answer: { found: { parsed: "<world>" } } }])
          : line;
      });
  const js = mask(await read("js-recorded.jsonl"));
  const rust = mask(await read("rust-recorded.jsonl"));
  assert.equal(js.length, rust.length);
  js.forEach((line, index) => assert.equal(line, rust[index], `line ${index + 1}`));
});

test("the virtual clock saturates and over-long waits are refused", () => {
  const sources = new SeededSources(7, "demo/api");
  sources.advanceAfter(MAX_AFTER_MS);
  sources.advanceAfter(MAX_AFTER_MS);
  assert.equal(sources.nowUnixNs().text, "9223372036854775807");
  sources.fastForward(0, 2n ** 70n);
  assert.equal(sources.nowUnixNs().text, "9223372036854775807");
  assert.equal(sources.nowIso(), "2262-04-11T23:47:16.854Z");
  assert.equal(MAX_AFTER_MS, 9_223_372_036_854n);

  const iso = new IsoStore({ sources: new SeededSources(7, "demo/api") });
  for (const ms of ["9223372036855", "99999999999999999999999999"]) {
    assert.throws(
      () => iso.read(`iso/time/after/${ms}`),
      (error: unknown) =>
        error instanceof StoreError &&
        error.code === status.INVALID_ARGUMENT &&
        error.message === "time/after: duration exceeds 9223372036854 ms",
    );
  }
  // Exact at the cap, past 2^53 of nanoseconds and beyond.
  assert.equal(iso.read("iso/time/after/9223372036854"), 9223372036854);

  // A hostile prefix's profile saturates and is bounded.
  const profile = preambleProfile(
    fromJsonl(
      [
        "iso/time/after/99999999999999999999",
        "iso/time/after/18446744073709551615",
        "iso/time/after/18446744073709551615",
        "iso/random/bytes/18446744073709551615",
        "iso/time/now",
      ]
        .map((path) => `{"answer":{"found":{"parsed":null}},"op":"read","path":"${path}"}`)
        .join("\n"),
    ),
  );
  assert.deepEqual(profile, {
    entropyWords: BigInt((1 << 20) / 8),
    clockTicks: 2n * MAX_AFTER_MS + 1n,
  });
});

test("the shared iso parity fixture reproduces byte for byte", async () => {
  const committed = await readFile(
    new URL("./fixtures/iso-parity.jsonl", import.meta.url),
    "utf8",
  );
  // The op list comes from the committed ops fixture — exactly what the
  // native half of this check runs against its own surface — and is the
  // list parity.ts holds.
  const opsText = await readFile(
    new URL("./fixtures/iso-parity-ops.json", import.meta.url),
    "utf8",
  );
  assert.equal(opsText, opsJson(PARITY_OPS));
  const ops = JSON.parse(opsText) as ParityOp[];
  const recorded = parityJsonl(recordParity(ops)).split("\n");
  committed.split("\n").forEach((line, index) =>
    assert.equal(recorded[index], line, `line ${index + 1}`),
  );
  assert.equal(recorded.length, committed.split("\n").length);
});

/// A scripted block: what a guest would ask, without a guest.
const script: readonly string[] = [
  "iso/random/uuid",
  "iso/time/after/500",
  "iso/time/now_unix_ns",
  "iso/random/bytes/12",
  "iso/random/uuid",
  // ← the seek horizon (5 entries replayed)
  "iso/random/uuid",
  "iso/time/now",
  "iso/random/int",
  "iso/time/monotonic",
  "iso/time/after/30",
  "iso/time/now_unix_ns",
  "iso/random/bytes/3",
  "iso/random/uuid",
];

const answersOf = (store: HostStore): string[] =>
  script.map((path) => valueText(store.read(path)));

test("a seek fast-forwards the seeded sources past the replayed prefix", () => {
  const determinism = { seed: 7, block: "seek/probe" };
  const straight = createBlockStore({ record: true, determinism });
  const expected = answersOf(straight.store);
  const transcript = straight.recording?.jsonl() ?? "";

  const horizon = 5;
  assert.deepEqual(preambleProfile(fromJsonl(transcript).slice(0, horizon)), {
    entropyWords: 2n + 2n + 2n, // uuid, bytes/12, uuid
    clockTicks: 500n + 1n, // after/500, now_unix_ns
  });

  const seek = createBlockStore({ replay: transcript, seek: horizon, determinism });
  const continued = answersOf(seek.store);
  assert.ok(seek.replaying?.handedOff());
  assert.deepEqual(continued, expected);

  // Without the fast-forward the continuation would redraw the prefix's
  // entropy and clock — the bug this guards against.
  const fresh = new IsoStore({
    sources: new SeededSources(determinism.seed, determinism.block),
  });
  assert.notEqual(valueText(fresh.read("iso/random/uuid")), expected[horizon]);
});

test("the block key reaches iso/self/id through the block store", () => {
  const id = (config: Parameters<typeof createBlockStore>[0]) =>
    createBlockStore(config).store.read("iso/self/id");
  assert.equal(id({}), "block:block");
  assert.equal(id({ determinism: { seed: 1, block: "a/b" } }), "block:a/b");
  assert.equal(
    id({ block: "c/d", determinism: { seed: 1, block: "a/b" } }),
    "block:c/d",
  );
});
