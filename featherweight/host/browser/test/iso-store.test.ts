// The /iso surface's answers, held to the native runtime's
// (featherweight/runtime/src/iso.rs): identity, live sleeps, the full
// random/int range, the canonical time/now rendering, and the refusal
// messages for unwritable and unwired paths.

import assert from "node:assert/strict";
import { test } from "node:test";

import { SeededSources } from "../determinism.ts";
import { IsoStore, sleepSync } from "../iso-store.ts";
import { RawJson, status, StoreError } from "../structfs-host.ts";

const refused = (code: number, message: string) => (error: unknown) =>
  error instanceof StoreError && error.code === code && error.message === message;

test("live time/after really sleeps and answers the duration", () => {
  const iso = new IsoStore();
  const start = performance.now();
  assert.equal(iso.read("iso/time/after/30"), 30);
  assert.ok(performance.now() - start >= 29.5, "slept at least 30ms");
});

test("seeded time/after completes at once, advancing virtual time", () => {
  const iso = new IsoStore({ sources: new SeededSources(1, "b") });
  const start = performance.now();
  assert.equal(iso.read("iso/time/after/5000"), 5000);
  assert.ok(performance.now() - start < 1000);
  assert.equal(iso.read("iso/time/now"), "2000-01-01T00:00:05.000Z");
});

test("iso/self/id is block:{key}; iso/self is the identity map", () => {
  assert.equal(new IsoStore().read("iso/self/id"), "block:block");
  const iso = new IsoStore({ block: "cross-host/probe", args: ["a"] });
  assert.equal(iso.read("iso/self/id"), "block:cross-host/probe");
  assert.deepEqual(iso.read("iso/self"), {
    id: "block:cross-host/probe",
    args: ["a"],
    state: "running",
  });
  iso.write("iso/self/interface", { name: "x" });
  assert.deepEqual(iso.read("iso/self"), {
    id: "block:cross-host/probe",
    args: ["a"],
    state: "running",
    interface: { name: "x" },
  });
  assert.equal(iso.read("iso/self/state"), "running");
});

test("log levels are debug, info, warn, error; nothing else is writable", () => {
  const logged: string[] = [];
  const iso = new IsoStore({ onLog: (level) => logged.push(level) });
  for (const level of ["debug", "info", "warn", "error"]) {
    assert.equal(iso.write(`iso/log/${level}`, "m"), `iso/log/${level}`);
  }
  assert.deepEqual(logged, ["debug", "info", "warn", "error"]);
  for (const path of ["iso/log/bogus", "iso/log/other", "iso/time/now", "iso/self/id", "iso"]) {
    assert.throws(
      () => iso.write(path, "m"),
      refused(status.PERMISSION_DENIED, `iso path is not writable: ${path}`),
    );
  }
  assert.deepEqual(logged, ["debug", "info", "warn", "error"]);
});

test("server/cancelled is false while a request is in flight, as natively", () => {
  const iso = new IsoStore();
  const id = iso.enqueue("read", "a");
  // Queued and delivered: in flight.
  assert.equal(iso.read(`iso/server/cancelled/${id}`), false);
  const request = iso.read("iso/server/requests") as Record<string, unknown>;
  assert.equal(request["respond_to"], `iso/server/responses/${id}`);
  assert.equal(iso.read(`iso/server/cancelled/${id}`), false);
  // Answered, or never a request: finished.
  iso.write(`iso/server/responses/${id}`, { result: "ok" });
  assert.equal(iso.read(`iso/server/cancelled/${id}`), true);
  assert.equal(iso.read("iso/server/cancelled/99"), true);
  // Only the canonical token names one.
  assert.throws(
    () => iso.read("iso/server/cancelled/01"),
    refused(status.INVALID_ARGUMENT, "bad response token '01'"),
  );
  // A request from a custom mailbox is in flight once delivered.
  const mailbox = [{ op: "read", path: "b", respond_to: "iso/server/responses/7" }];
  const custom = new IsoStore({ mailbox: () => mailbox.shift() ?? null });
  assert.equal(custom.read("iso/server/cancelled/7"), true);
  custom.read("iso/server/requests");
  assert.equal(custom.read("iso/server/cancelled/7"), false);
  // Served, and absent: this host records no last error.
  assert.equal(iso.read("iso/self/last_error"), undefined);
});

test("non-iso paths are unwired; unserved iso sections are no_route", () => {
  const iso = new IsoStore();
  const message = "path is not wired into this namespace: secrets";
  assert.throws(() => iso.read("secrets"), refused(status.PERMISSION_DENIED, message));
  assert.throws(() => iso.write("secrets", 1), refused(status.PERMISSION_DENIED, message));
  assert.throws(
    () => iso.read("isotope/x"),
    refused(status.PERMISSION_DENIED, "path is not wired into this namespace: isotope/x"),
  );
  // A section this surface does not serve is refused, never absent —
  // reads, writes and watches alike, as natively.
  const noRoute = (path: string) => (error: unknown) =>
    error instanceof StoreError &&
    error.code === status.NOT_FOUND &&
    error.detail.kind === "no_route" &&
    error.detail.path === path;
  // Paths off a fixed-shape section's templates too (`console/stderr`
  // after the rename to `err`).
  for (const path of [
    "iso/nonexistent",
    "iso/net/events",
    "iso/console/stderr",
    "iso/console/tty/size/bogus",
    "iso/time/never",
    "iso/self/bogus",
    "iso/capabilities/0",
  ]) {
    assert.throws(() => iso.read(path), noRoute(path));
    assert.throws(() => iso.write(path, 1), noRoute(path));
    assert.throws(() => iso.write("iso/watches", { path, tag: "t" }), noRoute(path));
  }
  // Never granted here: proc is refused as an ungranted wiring is.
  const ungranted = "spawn capability not granted to this block";
  assert.throws(() => iso.read("iso/proc"), refused(status.PERMISSION_DENIED, ungranted));
  assert.throws(() => iso.write("iso/proc", {}), refused(status.PERMISSION_DENIED, ungranted));
  // On a served path, absent keeps its meaning: a name an open section
  // does not hold, or a lens field that is not there.
  assert.equal(iso.read("iso/env/UNSET"), undefined);
  assert.equal(iso.read("iso/watches/7"), undefined);
  assert.equal(iso.read("iso/console/tty/rows"), undefined);
  assert.equal(iso.read("iso/console/tty/tty"), false);
});

test("a time/after watch fires once, in deadline order, from the batch mailbox", () => {
  const iso = new IsoStore();
  // Before any deadline is set, so each is at least its delay past this.
  const start = performance.now();
  assert.equal(
    iso.write("iso/watches", { path: "iso/time/after/250", tag: "late" }),
    "iso/watches/0",
  );
  assert.equal(
    iso.write("iso/watches", { path: "iso/time/after/100", tag: "early" }),
    "iso/watches/1",
  );
  iso.write("iso/watches", { path: "iso/time/after/50", tag: "cancelled" });
  iso.write("iso/watches/2", null);
  const queued = iso.enqueue("read", "x");
  // A queued request comes first: nothing is due yet (the earliest
  // deadline leaves a loaded machine 100 ms to get here).
  assert.equal(
    (iso.read("iso/server/requests") as { respond_to: string }).respond_to,
    `iso/server/responses/${queued}`,
  );
  assert.deepEqual(iso.read("iso/server/requests"), {
    op: "ready",
    path: "iso/time/after/100",
    tag: "early",
  });
  assert.ok(performance.now() - start >= 100, "parked for the deadline");
  assert.deepEqual(iso.read("iso/watches"), {
    "0": { path: "iso/time/after/250", tag: "late" },
  });
  assert.deepEqual(iso.read("iso/server/requests"), {
    op: "ready",
    path: "iso/time/after/250",
    tag: "late",
  });
  assert.ok(performance.now() - start >= 250);
  // One-shot: gone, and the drained batch mailbox shuts down.
  assert.deepEqual(iso.read("iso/watches"), {});
  assert.equal(iso.read("iso/watches/0"), undefined);
  assert.equal(iso.read("iso/server/requests"), null);
});

test("a custom mailbox waits no longer than the next watch", () => {
  const timeouts: (number | undefined)[] = [];
  let request: unknown = undefined;
  const iso = new IsoStore({
    mailbox: (timeoutMs) => {
      timeouts.push(timeoutMs);
      if (request !== undefined) return request;
      if (timeoutMs !== undefined) sleepSync(timeoutMs);
      return undefined;
    },
  });
  const armed = performance.now();
  iso.write("iso/watches", { path: "iso/time/after/100", tag: 7 });
  assert.deepEqual(iso.read("iso/server/requests"), {
    op: "ready",
    path: "iso/time/after/100",
    tag: 7,
  });
  assert.ok(timeouts.every((t) => t !== undefined && t <= 100), `waited unbounded or too long: ${timeouts}`);
  // The mailbox was asked to wait unless the watch was already due when
  // the read came (a machine stalled past its 100 ms).
  assert.ok(timeouts.length >= 1 || performance.now() - armed >= 100, "the mailbox was never waited on");
  // With nothing armed the mailbox parks without a timeout.
  request = { op: "read" };
  timeouts.length = 0;
  assert.deepEqual(iso.read("iso/server/requests"), { op: "read" });
  assert.deepEqual(timeouts, [undefined]);
});

test("watch refusals match the native surface", () => {
  const iso = new IsoStore();
  const invalid = (message: string) => refused(status.INVALID_ARGUMENT, message);
  assert.throws(() => iso.write("iso/watches", "x"), invalid("watches: expected {path, tag}"));
  assert.throws(() => iso.write("iso/watches", [1]), invalid("watches: expected {path, tag}"));
  assert.throws(() => iso.write("iso/watches", { tag: 1 }), invalid("watches: missing path"));
  // Watchability is the descriptor's: each refusal names its reason.
  for (const [path, reason] of [
    ["iso/time/after", "the target declares no meta"],
    ["iso/stdio/stdin", "its meta declares it consuming"],
    ["iso/time/now", "its meta does not declare it blocking"],
    ["", "the target declares no meta"],
  ] as const) {
    assert.throws(
      () => iso.write("iso/watches", { path }),
      invalid(`watches: ${path} is not watchable: ${reason}`),
    );
  }
  // Outside iso/ nothing is wired here, whatever the path is called.
  for (const path of ["a/ready/read", "services/kv/value"]) {
    assert.throws(
      () => iso.write("iso/watches", { path }),
      refused(status.PERMISSION_DENIED, `path is not wired into this namespace: ${path}`),
    );
  }
  assert.throws(() => iso.write("iso/watches/0", 1), invalid("watches accept only Null (cancel)"));
  // Cancelling what is not armed, or a non-canonical id, is a no-op.
  assert.equal(iso.write("iso/watches/01", null), "iso/watches/01");
  assert.deepEqual(iso.read("iso/watches"), {});
});

/// Every one of `bits` bit positions takes both values across samples.
const everyBitVaries = (samples: readonly bigint[], bits: number): void => {
  for (let bit = 0n; bit < BigInt(bits); bit += 1n) {
    const values = new Set(samples.map((s) => (s >> bit) & 1n));
    assert.equal(values.size, 2, `bit ${bit} never varied`);
  }
};

test("live random/int covers the full signed 64-bit range", () => {
  const iso = new IsoStore();
  const samples: bigint[] = [];
  for (let i = 0; i < 512; i += 1) {
    const value = iso.read("iso/random/int");
    assert.ok(value instanceof RawJson);
    assert.match(value.text, /^-?\d+$/);
    samples.push(BigInt(value.text));
  }
  assert.ok(samples.some((s) => s < 0n), "some negative");
  assert.ok(
    samples.some((s) => (s < 0n ? -s : s) > 2n ** 53n),
    "some beyond 2^53",
  );
  assert.ok(samples.every((s) => s >= -(2n ** 63n) && s < 2n ** 63n));
  everyBitVaries(samples.map((s) => BigInt.asUintN(64, s)), 64);
});

test("live random/bytes varies every bit", () => {
  const iso = new IsoStore();
  const samples: bigint[] = [];
  for (let i = 0; i < 256; i += 1) {
    const bytes = iso.read("iso/random/bytes/8") as Uint8Array;
    assert.equal(bytes.length, 8);
    let word = 0n;
    for (const byte of bytes) {
      assert.ok(Number.isInteger(byte) && byte >= 0 && byte < 256);
      word = (word << 8n) | BigInt(byte);
    }
    samples.push(word);
  }
  everyBitVaries(samples, 64);
});

test("time/now is millisecond ISO 8601 UTC with a Z, live and seeded", () => {
  const canonical = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$/;
  assert.match(String(new IsoStore().read("iso/time/now")), canonical);
  const seeded = new IsoStore({ sources: new SeededSources(42, "b") });
  assert.match(String(seeded.read("iso/time/now")), canonical);
  assert.equal(seeded.read("iso/time/now"), "2000-01-01T00:00:00.001Z");
});
