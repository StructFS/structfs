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
import { IsoStore, sleepSync } from "../iso-store.ts";
import { encodeComponent } from "../namecode.ts";
import { canonicalText, decodePayload } from "../structfs-host.ts";
import { operations, RecordingStore } from "../transcript.ts";

export const PARITY_SEED = 42;
export const PARITY_BLOCK = "parity/probe";
/// A write's payload when an op names none.
export const PARITY_PAYLOAD = '"x"';

export interface ParityOp {
  /// `enqueue` sends the block a `read` request for `path` carrying
  /// `data`; `settle` waits until everything armed at the listing `path`
  /// (`iso/timers`, `iso/watches`) has fired — the listing is empty — a
  /// state, not a span of wall time, so a late wake cannot
  /// reorder what follows. Neither is a line of the fixture: they set up
  /// what the reads after them answer.
  op: "read" | "write" | "enqueue" | "settle";
  path: string;
  /// The payload's JSON text, for writes and requests.
  data?: string;
}

const read = (path: string): ParityOp => ({ op: "read", path });
const write = (path: string, data?: string): ParityOp =>
  data === undefined ? { op: "write", path } : { op: "write", path, data };
const enqueue = (path: string, data: string): ParityOp => ({ op: "enqueue", path, data });
const settle = (listing = "iso/timers"): ParityOp => ({ op: "settle", path: listing });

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

/// `iso/console` with no console attached: every section and lens, the
/// error taxonomy (malformed sizes and revisions, bad modes and payloads,
/// a chunk past 64 KiB, raw without a terminal), and console watches.
const CONSOLE_OPS: readonly ParityOp[] = [
  read("iso/console"),
  read("iso/console/rx/16"),
  read("iso/console/rx/65536"),
  read("iso/console/rx/0"),
  read("iso/console/rx/65537"),
  read("iso/console/rx/01"),
  read("iso/console/rx/x"),
  read("iso/console/rx/99999999999999999999999"),
  read("iso/console/rx"),
  read("iso/console/rx/1/2"),
  read("iso/console/ready"),
  read("iso/console/tx"),
  read("iso/console/tx/room"),
  read("iso/console/tx/ready"),
  read("iso/console/err"),
  read("iso/console/tty"),
  read("iso/console/tty/mode"),
  read("iso/console/tty/tty"),
  read("iso/console/tty/size"),
  read("iso/console/tty/size/rows"),
  read("iso/console/tty/bogus"),
  read("iso/console/bogus"),
  read("iso/console/tty/size/changed/0"),
  read("iso/console/tty/size/changed/18446744073709551615"),
  read("iso/console/tty/size/changed/01"),
  read("iso/console/tty/size/changed/soon"),
  read("iso/console/tty/size/changed/18446744073709551616"),
  read("iso/stdio/stdin"),
  write("iso/console/tty/mode", '"raw"'),
  write("iso/console/tty/mode", '"cooked"'),
  write("iso/console/tty/mode", '"bogus"'),
  write("iso/console/tty/mode", "null"),
  write("iso/console/tty/mode", '"RAW"'),
  read("iso/console/tty/mode"),
  write("iso/console/tx"),
  write("iso/console/tx", '""'),
  write("iso/console/tx", "1"),
  write("iso/console/tx", "{}"),
  write("iso/console/tx", JSON.stringify("y".repeat(65536))),
  write("iso/console/tx", JSON.stringify("y".repeat(65537))),
  write("iso/console/err"),
  write("iso/console/err", "[1]"),
  write("iso/console/bogus"),
  write("iso/console"),
  write("iso/console/tx/room"),
  write("iso/console/tty"),
  write("iso/watches", '{"path":"iso/console/ready","tag":"c"}'),
  write("iso/watches", '{"path":"iso/console/tx/ready","tag":"o"}'),
  write("iso/watches", '{"path":"iso/console/tty/size/changed/0","tag":"r"}'),
  write("iso/watches", '{"path":"iso/console/tty/size/changed/01"}'),
  write("iso/watches", '{"path":"iso/console/rx/1"}'),
  write("iso/watches", '{"path":"iso/console"}'),
  write("iso/watches", '{"path":"iso/console/tty/mode"}'),
  write("iso/watches/2", "null"),
  write("iso/watches/3", "null"),
  write("iso/watches/4", "null"),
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
  // The console of a block with none attached (spec 09): served, at EOF,
  // no terminal, cooked; its refusals, word for word.
  ...CONSOLE_OPS,
  // Unserved sections are refused at routing (spec 04): no route to an
  // unknown one, and proc (granted to neither surface) denied — reads,
  // writes and watches alike.
  read("iso/net/events"),
  write("iso/net/events"),
  write("iso/watches", '{"path":"iso/net/events","tag":"t"}'),
  read("iso/proc"),
  write("iso/proc", "{}"),
  write("iso/watches", '{"path":"iso/proc/outstanding/0/wait","tag":"t"}'),
  // Paths off a fixed-shape section's templates are refused too; a lens
  // field and an open section's unheld name stay absent.
  read("iso/console/stderr"),
  write("iso/console/stderr"),
  read("iso/time/never"),
  read("iso/console/tty/rows"),
  read("iso/env/UNSET"),
  // Request cancellation (spec 13): no request holds these tokens, so
  // each reads finished; a non-canonical token is malformed. No last
  // error is recorded.
  read("iso/server/cancelled/0"),
  read("iso/server/cancelled/01"),
  read("iso/server/cancelled/x"),
  read("iso/self/last_error"),
  // Mailbox timers (spec 09): an arm, its listing, a padded cancel that
  // cancels nothing, refusals, the cancel; none fires within the run.
  write("iso/timers", '{"ms":60000,"tag":"t"}'),
  write("iso/timers", '{"ms":60000}'),
  read("iso/timers"),
  read("iso/timers/0"),
  write("iso/timers/00", "null"),
  read("iso/timers"),
  write("iso/timers/0"),
  write("iso/timers/0", "null"),
  write("iso/timers/0", "null"),
  read("iso/timers"),
  write("iso/timers"),
  write("iso/timers", '{"ms":1.0}'),
  write("iso/timers", '{"ms":-1}'),
  write("iso/timers", '{"tag":"t"}'),
  write("iso/timers/1", "null"),
  read("iso/timers"),
  // Lens nodes (container-valued templates): each key or index reads
  // back beneath them; one they do not hold reads absent; beneath a
  // scalar or a consuming path stays refused.
  write("iso/self/interface", '{"x":[1,2],"a b":{"c":true}}'),
  read("iso/self/interface/x/1"),
  read(`iso/self/interface/${encodeComponent("a b")}/c`),
  read("iso/self/interface/x/01"),
  read("iso/self/interface/y"),
  read("iso/execution/budget/scope"),
  read("iso/capabilities/0"),
  read(`iso/meta/${encodeComponent("time/now")}/blocking`),
  read("iso/meta/x"),
  read("iso/self/id/x"),
  read("iso/server/requests/pending/0"),
  write("iso/self/interface/x"),
  // Mailbox order (spec 09): a request sent before a timer's deadline is
  // delivered before it; one sent after, after it. A request is in flight
  // until answered; any u64 is a token. (`kv/a` is sent at once, so
  // before the deadline on both hosts; `kv/b` only once the timer has
  // fired.)
  write("iso/timers", '{"ms":100,"tag":"t"}'),
  enqueue("kv/a", '"x"'),
  settle(),
  enqueue("kv/b", '"y"'),
  read("iso/server/cancelled/0"),
  read("iso/server/requests"),
  read("iso/server/requests"),
  read("iso/server/requests"),
  write("iso/server/responses/0", '"done"'),
  read("iso/server/cancelled/0"),
  read("iso/server/cancelled/1"),
  write("iso/server/responses/1", '"done"'),
  read("iso/server/cancelled/18446744073709551615"),
  read("iso/server/cancelled/18446744073709551616"),
  // A cancel after its timer fell due withdraws the event.
  write("iso/timers", '{"ms":0,"tag":"gone"}'),
  settle(),
  write("iso/timers/3", "null"),
  read("iso/server/requests/pending"),
  read("iso/timers"),
  // A timed watch that fired is no longer listed or readable, and a
  // cancel still withdraws its event.
  write("iso/watches", '{"path":"iso/time/after/0","tag":"fw"}'),
  settle("iso/watches"),
  read("iso/watches"),
  read("iso/watches/5"),
  write("iso/watches/5", "null"),
  read("iso/server/requests/pending"),
];

/// Run `ops` against a fresh seeded surface behind this host's boundary
/// decoder, recording every answer — refusals are answers, so a thrown
/// error is recorded and passed over. A payload the decoder refuses never
/// reaches the store; its refusal is recorded as the write's answer.
export function recordParity(ops: readonly ParityOp[]): RecordingStore {
  const iso = new IsoStore({
    sources: new SeededSources(PARITY_SEED, PARITY_BLOCK),
    block: PARITY_BLOCK,
  });
  const recording = new RecordingStore(iso);
  for (const { op, path, data } of ops) {
    if (op === "enqueue") {
      iso.enqueue("read", path, decodePayload(new TextEncoder().encode(data ?? PARITY_PAYLOAD)));
      continue;
    }
    if (op === "settle") {
      // Until everything armed at the listing has fired (natively:
      // posted its event).
      while (Object.keys(iso.read(path) as object).length > 0) sleepSync(1);
      continue;
    }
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

/// The parity fixture's text: one canonical line per operation, in op-list
/// order — every answer on its own line, repeat lines (spec 12) expanded,
/// as the native half renders each answer.
export function parityJsonl(recording: RecordingStore): string {
  const lines = Array.from(operations(recording.entries), ({ entry }) => canonicalText(entry));
  return lines.length === 0 ? "" : `${lines.join("\n")}\n`;
}

/// The op list as committed in iso-parity-ops.json.
export function opsJson(ops: readonly ParityOp[]): string {
  return `[\n${ops.map((op) => JSON.stringify(op)).join(",\n")}\n]\n`;
}
