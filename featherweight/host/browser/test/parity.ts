// The shared /iso parity fixtures: one seeded run of a fixed operation
// list against the /iso surface, recorded in canonical form.
//
// - iso-parity-ops.json: the operation list — `{op, path, data?}`, where
//   `data` is a write's payload as the JSON text a guest would send
//   (`"x"` when absent).
// - iso-parity.jsonl: what this host's surface answered, behind this
//   host's guest-boundary decoder.
//
// record-fixture.ts writes both; each host's tests run the committed op
// list against their own surface and decoder (featherweight-runtime's
// `the_iso_parity_fixture_matches_this_surface` is the native half) and
// must reproduce the transcript byte for byte.

import { SeededSources } from "../determinism.ts";
import { IsoStore } from "../iso-store.ts";
import { decodePayload } from "../structfs-host.ts";
import { RecordingStore } from "../transcript.ts";

export const PARITY_SEED = 42;
export const PARITY_BLOCK = "parity/probe";
/// A write's payload when an op names none.
export const PARITY_PAYLOAD = '"x"';

export interface ParityOp {
  op: "read" | "write";
  path: string;
  /// The payload's JSON text, for writes.
  data?: string;
}

const read = (path: string): ParityOp => ({ op: "read", path });
const write = (path: string, data?: string): ParityOp =>
  data === undefined ? { op: "write", path } : { op: "write", path, data };

/// Floats both hosts must render exactly as serde_json does (spec 12):
/// written through the boundary decoder, then read back.
const FLOATS = [
  "1.0",
  "1e21",
  "1.2345678901234568e20",
  "-0.0",
  "5e-324",
  "0.1",
  "1e-7",
  "0.00001",
  "123456.789",
  "1e15",
  "1e16",
  "1.7976931348623157e308",
  "2.5E+3",
  '[1.5,{"b":2.0,"a":-1e-5,"c":3}]',
  "9007199254740993",
  "18446744073709551615",
  "-9223372036854775808",
  "-0",
];

/// The operation list the fixture records, in order.
export const PARITY_OPS: readonly ParityOp[] = [
  read("iso/self/id"),
  read("iso/self"),
  read("iso/self/state"),
  read("iso/random/uuid"),
  read("iso/random/int"),
  read("iso/random/bytes/5"),
  read("iso/random/bytes/0"),
  read("iso/time/now_unix_ns"),
  read("iso/time/after/250"),
  read("iso/time/now"),
  read("iso/time/monotonic"),
  read("iso/time/zone"),
  read("iso/time/after/soon"),
  read("iso/time/after/9223372036855"),
  read("iso/time/after/99999999999999999999999"),
  read("iso/random/bytes/2000000"),
  read("iso/random/bytes/99999999999999999999999"),
  read("iso/random/bytes/x"),
  read("iso/nonexistent"),
  read("iso/env"),
  read("iso/self/args"),
  read("iso/server"),
  read("iso/shutdown"),
  read("iso/shutdown/requested"),
  read("iso/shutdown/mode"),
  read("iso/time"),
  read("iso/random"),
  read("iso/log"),
  read("iso/stdio"),
  read("iso/timers"),
  read("iso/watches"),
  // Watches (spec 09): an arm, its readback, refusals, and the cancel.
  write("iso/watches", '{"path":"iso/time/after/60000","tag":"t"}'),
  read("iso/watches"),
  read("iso/watches/0"),
  read("iso/watches/0/tag"),
  read("iso/watches/00"),
  write("iso/watches/0"),
  write("iso/watches/0", "null"),
  write("iso/watches/0", "null"),
  read("iso/watches"),
  write("iso/watches"),
  write("iso/watches", '{"tag":1}'),
  write("iso/watches", '{"path":"iso/stdio/stdin"}'),
  write("iso/watches", '{"path":"services/net/ready"}'),
  write("iso/watches", '{"path":"services/net/conns/1/ready/read"}'),
  write("iso/watches", '{"path":"services/kv/value"}'),
  write("iso/watches", '{"path":"iso/time/after/soon"}'),
  write("iso/watches", '{"path":"iso/time/after/99999999999999999999999"}'),
  write("iso/watches", '{"path":"iso//time/after/60001/","tag":null}'),
  read("iso/watches/1/path"),
  write("iso/watches/1", "null"),
  read("iso"),
  read("iso/capabilities"),
  read("iso/execution"),
  write("iso/log/info"),
  write("iso/log/bogus"),
  write("iso/time/now"),
  write("iso/stdio/stdout"),
  ...FLOATS.flatMap((data) => [
    write("iso/self/interface", data),
    read("iso/self/interface"),
  ]),
  // Plain JSON has no non-finite floats and no integers past u64: both
  // hosts refuse them at the boundary decoder, with the same codec error.
  write("iso/self/interface", "1e999"),
  write("iso/self/interface", "18446744073709551616"),
  // Malformed payloads: the codec's refusal, word for word.
  ...["{not json", "[1,", "", "nul", "1 2", '{"a":1,"a":2}', '"\\ud800"', "[1]x"].map(
    (data) => write("iso/self/interface", data),
  ),
  read("iso/self"),
  // The longest wait either host allows, then the clock saturating.
  read("iso/time/after/9223372036854"),
  read("iso/time/after/9223372036854"),
  read("iso/time/now_unix_ns"),
  read("iso/time/now"),
  read("iso/time/monotonic"),
];

/// Run `ops` against a fresh seeded surface behind this host's boundary
/// decoder, recording every answer — refusals are answers, so a thrown
/// error is recorded and passed over. A payload the decoder refuses never
/// reaches the store; its refusal is recorded as the write's answer.
export function recordParity(ops: readonly ParityOp[]): RecordingStore {
  const recording = new RecordingStore(
    new IsoStore({
      sources: new SeededSources(PARITY_SEED, PARITY_BLOCK),
      block: PARITY_BLOCK,
    }),
  );
  for (const { op, path, data } of ops) {
    try {
      if (op === "read") {
        recording.read(path);
        continue;
      }
      let value: unknown;
      try {
        value = decodePayload(new TextEncoder().encode(data ?? PARITY_PAYLOAD));
      } catch (error) {
        recording.recordRefusal("write", path, error);
        continue;
      }
      recording.write(path, value);
    } catch {
      // Recorded by the RecordingStore.
    }
  }
  return recording;
}

/// The op list as committed in iso-parity-ops.json.
export function opsJson(ops: readonly ParityOp[]): string {
  return `[\n${ops.map((op) => JSON.stringify(op)).join(",\n")}\n]\n`;
}
