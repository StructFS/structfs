// The /iso surface's answers, held to the native runtime's
// (featherweight/runtime/src/iso.rs): identity, live sleeps, the full
// random/int range, the canonical time/now rendering, and the refusal
// messages for unwritable and unwired paths.

import assert from "node:assert/strict";
import { test } from "node:test";

import { sharedClock } from "../channel.ts";
import { SeededSources } from "../determinism.ts";
import { encodeComponent } from "../namecode.ts";
import { IsoStore, sleepSync } from "../iso-store.ts";
import type { MetaLens } from "../meta-lens.ts";
import { RawJson, status, StoreError } from "../structfs-host.ts";
import { PrefixArms } from "../transcript.ts";
import { onManualClock } from "./manual-clock.ts";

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

test("iso/server lists every child iso/meta describes, observe included, as natively", () => {
  const iso = new IsoStore();
  const meta = iso.read("iso/meta") as Record<string, unknown>;
  const described = new Set(
    Object.keys(meta)
      .filter((template) => template.startsWith("server/"))
      .map((template) => template.split("/")[1]),
  );
  const listed = new Set(Object.keys(iso.read("iso/server") as Record<string, unknown>));
  assert.deepEqual([...listed].sort(), [...described].sort());
  assert.ok(listed.has("observe"));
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
    "iso/self/id/x",
    "iso/server/requests/pending/0",
    "iso/time/after/5/x",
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

/// The core-store read-consistency walk (`conformance::check_read_consistency`),
/// for this host: every key or index of a map or array read from `root`
/// reads back the same beneath it, at its one address.
const checkReadConsistency = (iso: IsoStore, root: string, depth: number): void => {
  const node = iso.read(root);
  assert.notEqual(node, undefined, `${root} must be readable`);
  if (depth === 0 || node === null || typeof node !== "object") return;
  if (node instanceof Uint8Array || node instanceof RawJson) return;
  const children: [string, unknown][] = Array.isArray(node)
    ? node.map((value, index) => [String(index), value])
    : Object.entries(node).map(([key, value]) => [encodeComponent(key), value]);
  for (const [component, value] of children) {
    const at = `${root}/${component}`;
    assert.deepEqual(iso.read(at), value, `read(${at}) differs from its listing`);
    checkReadConsistency(iso, at, depth - 1);
  }
};

test("value lenses pass the read-consistency walk, as natively", () => {
  const iso = new IsoStore({ args: ["a", "b"], env: { HOME: "/h" }, capabilities: ["services/kv"] });
  iso.write("iso/self/interface", { x: 1, paths: ["a/b", null], "a b": true });
  iso.write("iso/watches", { path: "iso/time/after/60000", tag: "w" });
  iso.write("iso/timers", { ms: 60000, tag: "a" });
  iso.write("iso/timers", { ms: 60000, tag: "b" });
  for (const root of [
    "iso/timers",
    "iso/self",
    "iso/capabilities",
    "iso/execution/budget",
    "iso/meta",
    "iso/shutdown",
    "iso/env",
    "iso/watches",
    "iso/console/tty",
  ]) {
    checkReadConsistency(iso, root, 6);
  }
  assert.equal(iso.read("iso/self/args/1"), "b");
  assert.equal(iso.read("iso/self/interface/paths/0"), "a/b");
  assert.equal(iso.read("iso/capabilities/0"), "services/kv");
  // A key the node does not hold reads absent, as a lens field does.
  assert.equal(iso.read("iso/capabilities/1"), undefined);
  assert.equal(iso.read("iso/self/args/01"), undefined);
  assert.equal(iso.read("iso/meta/x"), undefined);
});

test("a time/after watch fires once, in deadline order, from the batch mailbox", onManualClock(() => {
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
  // A queued request comes first: nothing is due yet.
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
}));

test("a custom mailbox waits no longer than the next watch", onManualClock(() => {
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
  // With nothing armed the mailbox is looked at without parking, then
  // parks without a timeout.
  request = { op: "read" };
  timeouts.length = 0;
  assert.deepEqual(iso.read("iso/server/requests"), { op: "read" });
  assert.deepEqual(timeouts, [0]);
  const waits: (number | undefined)[] = [];
  const parked = new IsoStore({
    mailbox: (timeoutMs) => {
      waits.push(timeoutMs);
      return waits.length === 2 ? { op: "read" } : undefined;
    },
  });
  assert.deepEqual(parked.read("iso/server/requests"), { op: "read" });
  assert.deepEqual(waits, [0, undefined]);
}));

// Mailbox order (spec 09), as natively: an event is delivered after what
// fell due before it was sent, and before what fell due after.

/// A custom mailbox over `events`, each sent at its `at` on the shared
/// clock; a parked take with nothing left waits out its timeout.
const stampedMailbox = (events: { event: unknown; at: number }[]) => {
  let sentAt: number | undefined;
  return {
    mailbox: (timeoutMs?: number) => {
      const next = events.shift();
      if (next === undefined) {
        if (timeoutMs !== undefined) sleepSync(timeoutMs);
        return undefined;
      }
      sentAt = next.at;
      return next.event;
    },
    mailboxSentAt: () => sentAt,
  };
};

test("a request sent before a timer's deadline is delivered first", onManualClock(() => {
  const events: { event: unknown; at: number }[] = [];
  const iso = new IsoStore(stampedMailbox(events));
  iso.write("iso/timers", { ms: 20, tag: "t" });
  events.push({ event: { op: "read", path: "a" }, at: sharedClock() });
  sleepSync(40);
  assert.deepEqual(iso.read("iso/server/requests"), { op: "read", path: "a" });
  assert.deepEqual(iso.read("iso/server/requests"), { op: "timer", tag: "t" });
  // One sent after the deadline comes after the timer; a drain keeps the
  // same order.
  iso.write("iso/timers", { ms: 0, tag: "u" });
  iso.write("iso/watches", { path: "iso/time/after/0", tag: "w" });
  sleepSync(5);
  events.push({ event: { op: "read", path: "b" }, at: sharedClock() });
  assert.deepEqual(iso.read("iso/server/requests/pending"), [
    { op: "timer", tag: "u" },
    { op: "ready", path: "iso/time/after/0", tag: "w" },
    { op: "read", path: "b" },
  ]);
}));

test("after the shutdown nothing fires and every read answers null", onManualClock(() => {
  const events: { event: unknown; at: number }[] = [];
  const iso = new IsoStore(stampedMailbox(events));
  iso.write("iso/timers", { ms: 0, tag: "before" });
  sleepSync(5);
  iso.write("iso/timers", { ms: 20, tag: "after" });
  iso.write("iso/watches", { path: "iso/time/after/20", tag: "after" });
  events.push({ event: null, at: sharedClock() });
  sleepSync(40);
  // Due before the shutdown was sent: delivered (it was queued first).
  assert.deepEqual(iso.read("iso/server/requests/pending"), [{ op: "timer", tag: "before" }]);
  assert.equal(iso.read("iso/server/requests"), null);
  // Due after it: dropped; later reads do not park.
  const start = performance.now();
  assert.equal(iso.read("iso/server/requests"), null);
  assert.deepEqual(iso.read("iso/server/requests/pending"), []);
  assert.ok(performance.now() - start < 1, "a read after the shutdown parked");
  assert.deepEqual(iso.read("iso/timers"), {});
}));

test("server/cancelled takes any u64 token, as natively", () => {
  const iso = new IsoStore();
  assert.equal(iso.read("iso/server/cancelled/18446744073709551615"), true);
  assert.equal(iso.read("iso/server/cancelled/1000000000000000"), true);
  assert.throws(
    () => iso.read("iso/server/cancelled/18446744073709551616"),
    refused(status.INVALID_ARGUMENT, "bad response token '18446744073709551616'"),
  );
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

// Mailbox timers (spec 09), ported from the native surface's tests.

test("timers deliver to the mailbox", onManualClock(() => {
  const iso = new IsoStore();
  assert.equal(iso.write("iso/timers", { ms: 5, tag: "flush" }), "iso/timers/0");
  // Pending: listed, and nothing delivered yet.
  assert.deepEqual(iso.read("iso/timers"), { "0": "armed: write Null to cancel" });
  assert.deepEqual(iso.read("iso/server/requests/pending"), []);
  // Parks until it fires; a fired timer is no longer listed.
  assert.deepEqual(iso.read("iso/server/requests"), { op: "timer", tag: "flush" });
  assert.deepEqual(iso.read("iso/timers"), {});
  // No tag is a null tag.
  iso.write("iso/timers", { ms: 0 });
  sleepSync(2);
  assert.deepEqual(iso.read("iso/server/requests/pending"), [{ op: "timer", tag: null }]);
}));

test("a cancelled timer never fires; only the canonical id cancels", () => {
  const iso = new IsoStore();
  const timer = iso.write("iso/timers", { ms: 60000, tag: "tick" });
  assert.equal(iso.write("iso/timers/00", null), "iso/timers/00");
  assert.ok(Object.hasOwn(iso.read("iso/timers") as object, "0"), "a padded id cancelled");
  // A pending timer reads as its listing value; only at its canonical id,
  // and not once cancelled.
  assert.equal(iso.read(timer), "armed: write Null to cancel");
  assert.equal(iso.read("iso/timers/00"), undefined);
  assert.equal(iso.write(timer, null), timer);
  assert.equal(iso.read(timer), undefined);
  assert.deepEqual(iso.read("iso/timers"), {});
  // Idempotent, and an id that never was is a no-op.
  iso.write(timer, null);
  iso.write("iso/timers/9", null);
  assert.deepEqual(iso.read("iso/server/requests/pending"), []);
  // The batch queue, with nothing armed or queued, answers the shutdown.
  assert.equal(iso.read("iso/server/requests"), null);
});

test("timer refusals match the native surface", () => {
  const iso = new IsoStore();
  const invalid = (message: string) => refused(status.INVALID_ARGUMENT, message);
  for (const value of ["x", [1], null, new Uint8Array([1])]) {
    assert.throws(() => iso.write("iso/timers", value), invalid("timers: expected {ms, tag}"));
  }
  for (const ms of [undefined, -1, "5", true]) {
    assert.throws(() => iso.write("iso/timers", { ms }), invalid("timers: missing ms"));
  }
  assert.throws(() => iso.write("iso/timers/0", 1), invalid("timers accept only Null (cancel)"));
  // A timer id never armed reads absent.
  assert.equal(iso.read("iso/timers/0"), undefined);
  // Exact past 2^53, as natively (a u64 span).
  assert.equal(iso.write("iso/timers", { ms: new RawJson("18446744073709551615") }), "iso/timers/0");
});

test("under simulation timers and watches are refused as Conflict", () => {
  const iso = new IsoStore({ simulated: true });
  const conflict = (what: string) =>
    refused(
      status.CONFLICT,
      `iso ${what}: ${what === "timers" ? "mailbox timers" : "watches"} are not supported under ` +
        "deterministic simulation: their delivery order would be wall-clock, not seeded",
    );
  assert.throws(() => iso.write("iso/timers", { ms: 1 }), conflict("timers"));
  assert.throws(
    () => iso.write("iso/watches", { path: "iso/time/after/1", tag: "t" }),
    conflict("watches"),
  );
});

test("a seek re-arms the prefix's timers and watches, ids continuing past it", onManualClock(() => {
  const arms = new PrefixArms();
  const wrote = (path: string, data: unknown, written: string | undefined) =>
    arms.observe({ op: "write", path, data: data as never, ...(written === undefined ? {} : { written }) });
  const read = (path: string, found: unknown) =>
    arms.observe({ op: "read", path, ...(found === undefined ? {} : { found: found as never }) });
  const far = "iso/time/after/60000";
  wrote("iso/timers", { ms: 60000, tag: "t" }, "iso/timers/0");
  wrote("iso/timers", { ms: 60000, tag: "kept" }, "iso/timers/1");
  wrote("iso/timers", { ms: 60000, tag: "gone" }, "iso/timers/2");
  // A refused arm mints nothing.
  wrote("iso/timers", { ms: 1 }, undefined);
  for (const [tag, id] of [["a", 0], ["twin", 1], ["twin", 2], ["drop", 3], ["kept", 4]] as const) {
    wrote("iso/watches", { path: tag === "kept" ? "iso/time/after/1" : far, tag }, `iso/watches/${id}`);
  }
  // A padded id cancels nothing; canonical ones cancel.
  wrote("iso/watches/03", null, "iso/watches/03");
  wrote("iso/watches/3", null, "iso/watches/3");
  wrote("iso/timers/2", null, "iso/timers/2");
  read("iso/server/requests", { op: "ready", path: far, tag: "a" });
  read("iso/server/requests/pending", [
    { op: "ready", path: far, tag: "twin" },
    { op: "timer", tag: "t" },
    { op: "ready", path: "iso/time/after/1", tag: "nothing" },
    { op: "signal", tag: "kept" },
    "noise",
  ]);
  read("iso/time/now", "x");
  read("iso/server/requests", undefined);
  assert.deepEqual([...arms.watches.keys()], [2, 4]);
  assert.deepEqual([...arms.timers.keys()], [1]);
  assert.deepEqual([arms.nextWatch, arms.nextTimer], [5, 3]);

  const iso = new IsoStore();
  iso.rearm(arms);
  const watches = iso.read("iso/watches") as Record<string, { tag: unknown }>;
  assert.equal(watches["2"]?.tag, "twin");
  assert.equal(watches["4"]?.tag, "kept");
  assert.ok(Object.hasOwn(iso.read("iso/timers") as object, "1"));
  // New ids continue past every id the prefix minted.
  assert.equal(iso.write("iso/watches", { path: far, tag: "n" }), "iso/watches/5");
  assert.equal(iso.write("iso/timers", { ms: 60000, tag: "n" }), "iso/timers/3");

  // Under simulation nothing is re-armed (a warning), as natively.
  const logged: unknown[] = [];
  const simulated = new IsoStore({ simulated: true, onLog: (_level, value) => logged.push(value) });
  simulated.rearm(arms);
  assert.deepEqual(simulated.read("iso/timers"), {});
  assert.equal(logged.length, 1);
}));

test("a cancel after its timer fell due withdraws the event, as natively", onManualClock(() => {
  // Cancel wins exactly, so a seek's reduction (which drops the timer at
  // the cancel) does not credit its event to a same-tagged sibling.
  const iso = new IsoStore();
  const arms = new PrefixArms();
  for (const ms of [10, 60000]) {
    const written = iso.write("iso/timers", { ms, tag: "t" });
    arms.observe({ op: "write", path: "iso/timers", data: { ms, tag: "t" }, written });
  }
  const watch = iso.write("iso/watches", { path: "iso/time/after/10", tag: "w" });
  sleepSync(30);
  assert.deepEqual(iso.read("iso/timers"), { "1": "armed: write Null to cancel" });
  for (const path of ["iso/timers/0", watch]) {
    const written = iso.write(path, null);
    arms.observe({ op: "write", path, data: null, written });
  }
  const pending = iso.read("iso/server/requests/pending");
  assert.deepEqual(pending, []);
  arms.observe({ op: "read", path: "iso/server/requests/pending", found: pending as never });
  assert.deepEqual([...arms.timers], [[1, { ms: 60000n, tag: "t" }]]);
}));

test("a cancel withdraws a routed watch's firing held behind an earlier timer", onManualClock(() => {
  // The routed watch fired (its `$watch` envelope was sent after a timer
  // fell due), so the timer goes first and the firing waits; a cancel
  // between the two reads withdraws it, as natively.
  const events: { event: unknown; at: number }[] = [];
  const cancelled: number[] = [];
  const iso = new IsoStore({
    ...stampedMailbox(events),
    watchRoute: {
      lens: {
        describe: () => ({
          kind: "found",
          descriptor: { blocking: true, consuming: false },
          pinned: true,
        }),
      } as unknown as MetaLens,
      arm: () => {},
      cancel: (id) => cancelled.push(id),
    },
  });
  assert.equal(iso.write("iso/watches", { path: "services/net/ready", tag: "w" }), "iso/watches/0");
  iso.write("iso/timers", { ms: 5, tag: "t" });
  sleepSync(10);
  events.push({ event: { $watch: 0 }, at: sharedClock() });
  assert.deepEqual(iso.read("iso/server/requests"), { op: "timer", tag: "t" });
  assert.equal(iso.write("iso/watches/0", null), "iso/watches/0");
  assert.deepEqual(iso.read("iso/server/requests/pending"), []);
  assert.deepEqual(iso.read("iso/watches"), {});
}));

test("a fired timed watch is unlisted, and a cancel still withdraws it, as natively", onManualClock(() => {
  const iso = new IsoStore();
  iso.write("iso/watches", { path: "iso/time/after/5", tag: "w" });
  iso.write("iso/watches", { path: "iso/time/after/5", tag: "kept" });
  assert.deepEqual(iso.read("iso/watches/0"), { path: "iso/time/after/5", tag: "w" });
  sleepSync(15);
  assert.deepEqual(iso.read("iso/watches"), {});
  assert.equal(iso.read("iso/watches/0"), undefined);
  assert.equal(iso.read("iso/watches/0/tag"), undefined);
  iso.write("iso/watches/0", null);
  // Only the uncancelled one's event comes.
  assert.deepEqual(iso.read("iso/server/requests/pending"), [
    { op: "ready", path: "iso/time/after/5", tag: "kept" },
  ]);
}));

test("a timer span past u64::MAX is refused", () => {
  const iso = new IsoStore();
  assert.throws(
    () => iso.write("iso/timers", { ms: 2n ** 64n }),
    refused(status.INVALID_ARGUMENT, "timers: missing ms"),
  );
  assert.throws(
    () => iso.write("iso/timers", { ms: new RawJson("18446744073709551616") }),
    refused(status.INVALID_ARGUMENT, "timers: missing ms"),
  );
  const arms = new PrefixArms();
  arms.observe({ op: "write", path: "iso/timers", data: { ms: 2n ** 64n }, written: "iso/timers/0" });
  assert.equal(arms.timers.size, 0);
});

test("a fired timer is the shortest of its tag", () => {
  const arms = new PrefixArms();
  for (const [id, ms] of [[0, 60000], [1, 10]] as const) {
    arms.observe({ op: "write", path: "iso/timers", data: { ms, tag: "deadline" }, written: `iso/timers/${id}` });
  }
  arms.observe({ op: "read", path: "iso/server/requests", found: { op: "timer", tag: "deadline" } });
  assert.deepEqual([...arms.timers], [[0, { ms: 60000n, tag: "deadline" }]]);
});
