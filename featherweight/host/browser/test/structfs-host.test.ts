// The binding host's renderings: canonical JSON (the native key order),
// and malformed write payloads typed as codec failures with the native
// diagnostic envelope.

import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";

import { IsoStore } from "../iso-store.ts";
import { SessionLog } from "../session.ts";
import {
  canonicalText,
  compareUtf8,
  decodePayload,
  failurePayload,
  floatText,
  GuestContractError,
  instantiate,
  JsonFloat,
  RawJson,
  status,
  StoreError,
  wireText,
  type HostStore,
} from "../structfs-host.ts";
import { RecordingStore, toJsonl } from "../transcript.ts";

const decoder = new TextDecoder();
const encoder = new TextEncoder();

test("floats render exactly as serde_json (ryu) renders them", () => {
  const cases: [number, string][] = [
    [1, "1.0"],
    [1e21, "1e21"],
    [1.2345678901234568e20, "1.2345678901234568e20"],
    [-0, "-0.0"],
    [0, "0.0"],
    [5e-324, "5e-324"],
    [0.1, "0.1"],
    [1e-7, "1e-7"],
    [1e-5, "0.00001"],
    [1.5e-5, "0.000015"],
    [123456.789, "123456.789"],
    [1e15, "1000000000000000.0"],
    [1e16, "1e16"],
    [1.7976931348623157e308, "1.7976931348623157e308"],
    [-2.5e-10, "-2.5e-10"],
    [2500, "2500.0"],
    [0.3, "0.3"],
    [123.456e5, "12345600.0"],
  ];
  for (const [x, text] of cases) {
    assert.equal(floatText(x), text, String(x));
    assert.equal(canonicalText(new JsonFloat(x)), text, String(x));
    // The rendering round-trips to the same double.
    assert.ok(Object.is(Number(text), x), text);
  }
  // Non-finite floats have no JSON form; serde_json writes null.
  assert.equal(floatText(Number.NaN), "null");
  assert.equal(floatText(Number.POSITIVE_INFINITY), "null");
  // A bare JS number is an integer when it is a safe one, else a float.
  assert.equal(canonicalText(1), "1");
  assert.equal(canonicalText(-0), "0");
  assert.equal(canonicalText(0.5), "0.5");
  assert.equal(canonicalText(1e21), "1e21");
});

test("decoding a payload keeps float-ness and exact integers", () => {
  const decode = (text: string): string =>
    canonicalText(decodePayload(encoder.encode(text)));
  assert.equal(decode("1.0"), "1.0");
  assert.equal(decode("[1, 1.0, 1e2, -0.0, -0]"), "[1,1.0,100.0,-0.0,0]");
  assert.equal(decode("9007199254740993"), "9007199254740993");
  assert.equal(decode("18446744073709551615"), "18446744073709551615");
  assert.equal(decode("-9223372036854775808"), "-9223372036854775808");
  for (const text of ["1e999", "-1e999", "18446744073709551616", "-9223372036854775809"]) {
    assert.throws(
      () => decodePayload(encoder.encode(text)),
      (error: unknown) =>
        error instanceof StoreError &&
        error.code === status.OTHER &&
        error.detail.kind === "codec" &&
        error.detail.codec?.kind === "out_of_range",
      text,
    );
  }
});

test("plain JSON cannot carry bytes or non-finite floats to a guest", () => {
  assert.equal(wireText({ a: new JsonFloat(2) }), '{"a":2.0}');
  for (const value of [new Uint8Array([1]), [Number.NaN], { x: new JsonFloat(Infinity) }]) {
    assert.throws(
      () => wireText(value),
      (error: unknown) =>
        error instanceof StoreError && error.detail.codec?.kind === "unsupported_value",
    );
  }
  // In a transcript, bytes render as serde renders a byte string.
  assert.equal(canonicalText(new Uint8Array([0, 255])), "[0,255]");
});

test("canonical text sorts keys recursively and splices RawJson", () => {
  assert.equal(
    canonicalText({ b: 1, a: { d: [3, { z: true, y: null }], c: "x" } }),
    '{"a":{"c":"x","d":[3,{"y":null,"z":true}]},"b":1}',
  );
  assert.equal(
    canonicalText({ n: new RawJson("18446744073709551615"), skipped: undefined }),
    '{"n":18446744073709551615}',
  );
  assert.equal(canonicalText([undefined, "é"]), '[null,"é"]');
  assert.equal(canonicalText("a\nb"), JSON.stringify("a\nb"));
});

test("keys compare in UTF-8 byte order, as BTreeMap<String> does", () => {
  // U+FF61 is one UTF-16 unit above the surrogates; U+1F600 is astral.
  // UTF-16 order puts the emoji first; UTF-8 (code point) order does not.
  assert.ok("\u{1F600}" < "｡");
  assert.equal(compareUtf8("｡", "\u{1F600}"), -1);
  assert.equal(
    canonicalText({ "\u{1F600}": 1, "｡": 2, B: 3, a: 4 }),
    '{"B":3,"a":4,"｡":2,"\u{1F600}":1}',
  );
});

test("a malformed write payload is a codec failure", () => {
  assert.deepEqual(decodePayload(encoder.encode('{"a":1}')), { a: 1 });
  let caught: unknown;
  try {
    decodePayload(encoder.encode("{not json"));
  } catch (error) {
    caught = error;
  }
  assert.ok(caught instanceof StoreError);
  assert.equal(caught.code, status.OTHER);
  assert.equal(caught.detail.kind, "codec");
  const codec = caught.detail.codec;
  assert.ok(codec !== undefined);
  assert.equal(codec.kind, "syntax");
  assert.equal(codec["operation"], "decode");
  assert.equal(codec["format"], "application/json");
  assert.equal(
    caught.message,
    `decode failed for format application/json: ${String(codec["message"])}`,
  );

  // The guest receives the native diagnostic envelope, canonical.
  const payload = JSON.parse(decoder.decode(failurePayload(caught))) as Record<
    string,
    unknown
  >;
  assert.deepEqual(payload, {
    structfs_error: 1,
    message: caught.message,
    codec,
  });
  assert.ok(decoder.decode(failurePayload(caught)).startsWith('{"codec":{'));
  // Everything else stays plain text.
  assert.equal(
    decoder.decode(failurePayload(new StoreError(status.CONFLICT, "busy"))),
    "busy",
  );
  assert.equal(decoder.decode(failurePayload(new Error("boom"))), "boom");
});

test("typed not-found and no-route failures carry the native rendering", () => {
  // They carry a path, not a message; the guest reads what the native
  // binding sends (the core error's Display).
  assert.equal(
    decoder.decode(
      failurePayload(
        new StoreError(status.NOT_FOUND, "", { kind: "no_route", path: "iso/net/events" }),
      ),
    ),
    "no route to iso/net/events",
  );
  assert.equal(
    decoder.decode(
      failurePayload(new StoreError(status.NOT_FOUND, "", { kind: "not_found", path: "a/b" })),
    ),
    "not found: a/b",
  );
  // As a guest of the iso surface sees it: an unserved path.
  let caught: unknown;
  try {
    new IsoStore().read("iso/console/stderr");
  } catch (error) {
    caught = error;
  }
  assert.equal(decoder.decode(failurePayload(caught)), "no route to iso/console/stderr");
});

test("transcripts and session logs label a decode failure codec", () => {
  // A store that, like the binding's write import, decodes first.
  const decoding: HostStore = {
    read: () => undefined,
    write: (path, value) => {
      decodePayload(encoder.encode(String(value)));
      return path;
    },
  };
  const session = new SessionLog();
  const recording = new RecordingStore(decoding);
  const tapped = session.tap(recording, "b", recording);
  assert.throws(() => tapped.write("iso/log/info", "{oops"), StoreError);
  assert.equal(session.entries[0]?.outcome, "failed:codec");
  const answer = recording.entries[0]?.answer;
  assert.ok(typeof answer === "object" && "failed" in answer);
  assert.equal(answer.failed.kind, "codec");
  assert.equal(answer.failed.codec?.kind, "syntax");
  // Canonical: the failed object's keys sorted, codec's too.
  assert.match(
    toJsonl(recording.entries),
    /^\{"answer":\{"failed":\{"codec":\{"format":"application\/json","kind":"syntax","message":".*?","operation":"decode"\},"kind":"codec","message":/,
  );
});

// The binding's guest contract (contract-probe.wat; featherweight-runtime's
// tests/console.rs runs the same cases natively): a transfer over 64 MiB, a
// block_alloc buffer or ret record past the memory's end, or a data range
// outside memory traps the call; an invalid path is answered (-7) before
// the data range is looked at.
const contractProbe = await readFile(new URL("./fixtures/contract-probe.wasm", import.meta.url));
const contractCases: [string, number | undefined][] = [
  ["oversized", undefined],
  ["stray_alloc", undefined],
  ["stray_ret", undefined],
  ["wild_data", undefined],
  ["wild_data_invalid_path", status.INVALID_PATH],
];

for (const [name, answers] of contractCases) {
  test(`the binding's guest contract: ${name}`, async () => {
    const world = new Map<string, unknown>([["x", new Uint8Array([104, 101, 108, 108, 111])]]);
    const store: HostStore = {
      read: (path) => world.get(path),
      write: (path, value) => {
        world.set(path, value);
        return path;
      },
    };
    const guest = await instantiate(contractProbe, store);
    const call = (guest.exports as unknown as Record<string, () => number>)[name];
    assert.ok(call !== undefined, name);
    if (answers === undefined) {
      assert.throws(() => call(), GuestContractError, name);
    } else {
      assert.equal(call(), answers, name);
    }
  });
}
