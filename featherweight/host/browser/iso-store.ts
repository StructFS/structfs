// A minimal /iso surface for browser-hosted blocks
// (isotope/spec/04-system-paths.md, 07-server-protocol.md).
//
// Serves what a resident server block needs: the mailbox
// (iso/server/requests), response paths (iso/server/responses/{n}),
// identity (self, self/id, self/args, env), stdio, the console (spec 09:
// the page's, console.ts, or none), logs, time, randomness, timers,
// watches, and
// shutdown/complete — answering as the native runtime's
// /iso surface answers (featherweight/runtime/src/iso.rs), messages
// included, so a recording made here is byte-identical to one made
// there. The shared parity fixture (test/fixtures/iso-parity.jsonl)
// holds both hosts to it.
//
// A path this surface does not serve — beneath an unknown section
// (`iso/net/...`), or off a fixed-shape section's META templates
// (`iso/console/stderr`) — is refused at routing (`no_route`; `proc`,
// never granted here, is `permission_denied`) for reads, writes and
// watches. An open section (env, timers, watches) answers absent for a
// name it does not hold; writes to a served path this surface does not
// accept are refused as not writable; any path outside iso/ is denied as
// an unwired namespace path would be.

import {
  CONSOLE_BUFFER,
  MAX_CONSOLE_READ,
  NullConsole,
  type ConsoleSide,
  type TtyMode,
  type TtyState,
} from "./console.ts";
import { sharedClock } from "./channel.ts";
import { AFTER_TOO_LONG, MAX_AFTER_MS, SeededSources, seededIdleUntil } from "./determinism.ts";
import { MAX_TEMPLATES, unwatchable, type MetaLens } from "./meta-lens.ts";
import { keyOf } from "./namecode.ts";
import { watchError } from "./net-grant.ts";
import type { Observations } from "./observe.ts";
import { parseWakeSet, wakesValue, type Turns } from "./turns.ts";
import {
  canonicalText,
  JsonFloat,
  RawJson,
  status,
  StoreError,
  type HostStore,
  type StoreValue,
} from "./structfs-host.ts";

export interface ServerEnvelope {
  op: string;
  path: string;
  respond_to: string;
  data?: unknown;
}

/** How an `IsoStore` serves a Block's `/iso` surface. */
export interface IsoStoreOptions {
  /**
   * The block's stable key (its assembly-scoped transcript key); the
   * surface answers `block:{key}` at iso/self/id, as the native
   * runtime does. Defaults to "block".
   */
  block?: string;
  /** The block's arguments (`iso/self/args`). */
  args?: string[];
  /** The block's environment (`iso/env`). */
  env?: Record<string, string>;
  /**
   * Overrides the built-in queue: (timeoutMs?) => request value | null
   * (null is the shutdown signal). With a timeout it may give up and
   * answer `undefined` (nothing arrived); without one it parks until
   * something does. Armed watches pass the time to their deadline.
   */
  mailbox?: (timeoutMs?: number) => unknown;
  /**
   * When the event `mailbox` last answered was sent, on the clock both
   * threads share (`sharedClock`). Events are delivered in the order
   * they arrived or fell due, as natively: a timer or timed watch that
   * fell due before an event was sent comes first, and none after a
   * shutdown that was sent first. Without it, an event counts as sent
   * when it is taken.
   */
  mailboxSentAt?: () => number | undefined;
  /** Called for iso/server/responses/{id} writes. */
  onResponse?: (id: number, value: unknown) => void;
  /** Called for stdout/stderr writes. */
  onStdio?: (stream: string, text: string) => void;
  /** Called for iso/log/{level} writes. */
  onLog?: (level: string, value: unknown) => void;
  /**
   * Deterministic time and entropy (spec 12): seeded sources instead
   * of the world. Same seed and block key as the native runtime give
   * the same run.
   */
  sources?: SeededSources;
  /**
   * How watches reach targets outside `iso/` (a granted store's
   * watchable paths): the namespace's meta lens, and the waiter that
   * fires them into the mailbox. Without it every such target is
   * unwired.
   */
  watchRoute?: WatchRoute;
  /** The granted mount prefixes `iso/capabilities` lists. */
  capabilities?: string[];
  /**
   * The block's console (spec 09): the page's (`GuestConsole`, through
   * `WorkerHost`'s `console`). Without one, `iso/console` is served as
   * natively for a block with none attached — input at EOF, no terminal,
   * `tx`/`err` to `onStdio`.
   */
  console?: ConsoleSide;
  /**
   * Deterministic simulation (spec 12): mailbox timers and watches are
   * refused as `Conflict`, as natively — their delivery order would be
   * wall-clock, not seeded — and a seek re-arms none.
   */
  simulated?: boolean;
  /**
   * A turn-driven Block's turn state (spec 16): `iso/turn` is served,
   * declared-blocking reads inside a turn never wait, and an idle Block
   * waits on its wake set (`idleWait`). Without it, `iso/turn` is refused
   * `not_found`.
   */
  turns?: Turns;
  /**
   * Whether the host has requested the Block's shutdown (a worker's
   * shutdown word): a turn-driven Block's `iso/shutdown/requested` reads
   * it at once, before the mailbox's Null is taken.
   */
  shuttingDown?: () => boolean;
  /**
   * The Block's observation Requests (spec 16): taken at
   * `iso/server/observe` and `observe/pending`, answered at
   * `observe/responses/{token}`, only in an observation turn. Without
   * them the paths answer as outside one.
   */
  observations?: Observations;
}

/// Watches on granted stores (spec 09): judged by the target's descriptor
/// as the mount's meta lens reads it, waited on elsewhere; a firing
/// arrives on the mailbox as `{"$watch": id, error?}`.
export interface WatchRoute {
  lens: MetaLens;
  /// Whether the mount namespace path `at` routes to waits on its paths
  /// (a watch on one that does not is refused as unwired). Every mount
  /// does, without it.
  watches?(at: string): boolean;
  /// Wait on namespace path `at` for watch `id`.
  arm(id: number, at: string): void;
  /// Stop waiting for watch `id`.
  cancel(id: number): void;
  /// Whether a read of namespace path `at` would answer now (tried once,
  /// never waiting; a refusal counts as ready): an idle wait's check of
  /// its wake set before it waits (spec 16).
  ready?(at: string): boolean;
}

/// What an idle wait's `poll` answers when the Block's clock reached a
/// `time` breakpoint inside the idle stretch (spec 16, *Breakpoints*): no
/// turn is woken; the Block takes its stop hold, idle.
export const HELD_AT_BREAK = Symbol("held at a time breakpoint");

/// An idle turn-driven Block's wait, begun (`IsoStore.beginIdle`).
export interface IdleWait {
  /// The `woke` of the turn a wake begins, once one fired (then the wait
  /// has ended); `undefined` while none has.
  poll(): unknown;
  /// Milliseconds until something falls due (a deadline, a time wake, a
  /// timer); `undefined` when nothing will without an input.
  waitMs(): number | undefined;
  /// Disarm the wait without ending it (a hold): the clock stays where it
  /// stood.
  cancel(): void;
}

/// Park the calling thread for `ms` milliseconds. The /iso surface runs
/// synchronously inside the guest's import call, so a live
/// `time/after` really blocks: Atomics.wait in a worker or under Node;
/// where waiting is forbidden (a browser main thread) a busy wait.
export function sleepSync(ms: number): void {
  if (ms <= 0) return;
  try {
    Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
  } catch {
    const until = performance.now() + ms;
    while (performance.now() < until) {
      // Spin: nothing else may run while the guest is inside an import.
    }
  }
}

const LOG_LEVELS = new Set(["debug", "info", "warn", "error"]);

/// The most bytes one `random/bytes/{n}` read may ask for.
const MAX_RANDOM_BYTES = 1 << 20;

// The native runtime's section listings (featherweight/runtime/src/iso.rs),
// word for word, for the sections this host serves.
const SECTIONS = {
  server: "Server protocol: the event mailbox, responses",
  execution: "Instance budget and measured usage",
  capabilities: "Granted mount prefixes; listing grants no authority",
  meta: "Path descriptors: readable/writable/blocking/consuming",
  self: "Block identity: id, state, args, interface",
  shutdown: "Lifecycle control: requested, mode, complete",
  time: "Time services: now, now_unix_ns, monotonic, zone, after/{ms}",
  random: "Randomness: uuid, int, bytes/{n}",
  log: "Logging: debug, info, warn, error",
  env: "Environment variables",
  stdio: "Standard streams: stdin, stdout, stderr",
  timers: "Mailbox timers: write {ms, tag}",
  watches:
    "Mailbox watches: write {path, tag}; one ready event when path is ready",
};
const EXECUTION = { budget: "read: instance budget and measured usage" };

/// `{readable, writable, blocking, consuming}` for one path; consuming
/// reads take something away (the mailbox, stdin).
const descriptor = (
  readable: boolean,
  writable: boolean,
  blocking: boolean,
  consuming: boolean,
) => ({
  readable,
  writable,
  blocking,
  consuming,
});

/// This host's `iso/meta`: the paths it serves, described as the native
/// runtime describes its own: the native lens without `proc`, which this
/// host never grants.
const META = {
  timers: descriptor(true, true, false, false),
  "timers/{id}": descriptor(true, true, false, false),
  "server/cancelled/{token}": descriptor(true, false, false, false),
  // Served, and absent: this host records no last error.
  "self/last_error": descriptor(true, false, false, false),
  "server/requests": descriptor(true, false, true, true),
  "stdio/stdin": descriptor(true, false, true, true),
  "time/after/{ms}": descriptor(true, false, true, false),
  "console/ready": descriptor(true, false, true, false),
  "console/tty/size/changed/{rev}": descriptor(true, false, true, false),
  "console/rx/{max}": descriptor(true, false, false, true),
  console: descriptor(true, false, false, false),
  "console/tx": descriptor(true, true, false, false),
  "console/tx/room": descriptor(true, false, false, false),
  "console/tx/ready": descriptor(true, false, true, false),
  "console/err": descriptor(true, true, false, false),
  "console/tty": descriptor(true, false, false, false),
  "console/tty/mode": descriptor(true, true, false, false),
  "console/tty/size": descriptor(true, false, false, false),
  "server/requests/pending": descriptor(true, false, false, true),
  "server/responses/{token}": descriptor(false, true, false, false),
  // The observation path (spec 16): delivered only in observation turns,
  // absent otherwise; never parks.
  "server/observe": descriptor(true, false, false, true),
  "server/observe/pending": descriptor(true, false, false, true),
  "server/observe/responses/{token}": descriptor(false, true, false, false),
  "self/id": descriptor(true, false, false, false),
  "shutdown/mode": descriptor(true, false, false, false),
  "time/monotonic": descriptor(true, false, false, false),
  "time/zone": descriptor(true, false, false, false),
  "random/int": descriptor(true, false, false, false),
  "random/bytes/{n}": descriptor(true, false, false, false),
  "execution/budget": descriptor(true, false, false, false),
  capabilities: descriptor(true, false, false, false),
  "self/state": descriptor(true, false, false, false),
  "self/args": descriptor(true, false, false, false),
  "self/interface": descriptor(true, true, false, false),
  "shutdown/requested": descriptor(true, false, false, false),
  "shutdown/complete": descriptor(false, true, false, false),
  "time/now": descriptor(true, false, false, false),
  "time/now_unix_ns": descriptor(true, false, false, false),
  "random/uuid": descriptor(true, false, false, false),
  env: descriptor(true, false, false, false),
  "stdio/stdout": descriptor(false, true, false, false),
  "stdio/stderr": descriptor(false, true, false, false),
  "log/{level}": descriptor(false, true, false, false),
  watches: descriptor(true, true, false, false),
  "watches/{id}": descriptor(true, true, false, false),
};

/// `iso/turn`'s children (spec 16), and how `iso/meta` describes them
/// for a turn-driven Block: none parks. `turn/woke` is recorded on the
/// turn line, not as an entry.
const TURN_PATHS = ["unit", "wake", "woke"];
const TURN_META = {
  "turn/unit": descriptor(true, false, false, false),
  "turn/wake": descriptor(true, true, false, false),
  "turn/woke": descriptor(true, false, false, false),
};
const TURN_SECTION = "Turns: unit, wake (the wake set), woke (why this turn began)";

/// What `readTurns` answers for a read a turn-driven Block makes as a
/// run-driven one would.
const NOT_TURNS = Symbol("not a turn read");

/// Ids of a wake set's watches on granted stores, apart from
/// `iso/watches` ids: their firings end an idle wait and are no events.
/// Each idle wait is a generation of its own (`WAKE_WATCH_BASE +
/// generation × 64 + index`), so a firing of an earlier wait's watch, late
/// to its cancel, wakes no later wait.
const WAKE_WATCH_BASE = 2 ** 40;
const wakeWatchId = (generation: number, index: number): number => WAKE_WATCH_BASE + generation * 64 + index;

/// One armed watch: what `iso/watches/{id}` reads as, and when it fires
/// (a `sharedClock` deadline: wall-clock, as natively, even under seeded
/// sources).
interface ArmedWatch {
  path: string;
  tag: unknown;
  /// Absent for a watch on a granted store: it fires from the mailbox.
  deadline?: number;
  /// A console target (`ready`, `tx/ready`, `tty/size/changed/{rev}`),
  /// judged here before each mailbox park.
  console?: ConsoleTarget;
}

type ConsoleTarget = { kind: "ready" } | { kind: "tx" } | { kind: "resized"; rev: bigint };

/// What a seek's replayed prefix left armed (`PrefixArms`), for
/// [`IsoStore.rearm`]: the timers and watches by id, and the next ids.
export interface RearmedArms {
  watches: ReadonlyMap<number, { path: string; tag: unknown }>;
  timers?: ReadonlyMap<number, { ms: bigint; tag: unknown }>;
  nextWatch?: number;
  nextTimer?: number;
  /// The prefix's last acknowledged `iso/turn/wake` write (`null`: a
  /// clear), the wake set in force at the handoff (spec 16).
  wake?: unknown;
}

/// A timer or watch event delivered but not read, as a checkpoint holds
/// it (`entry`: `{timer, tag}` or `{watch, path, tag, error?}`) and as the
/// mailbox delivers it again (`event`).
interface Unread {
  event: Record<string, unknown>;
  entry: Record<string, unknown>;
}

/// A timed watch or timer, by when it falls due.
interface Due {
  kind: "watch" | "timer";
  id: number;
  deadline: number;
}

/// The mailbox's order for what falls due: by deadline; on a tie, a
/// watch before a timer, then the lower id.
const deadlineOrder = (a: Due, b: Due): number =>
  a.deadline - b.deadline || (a.kind === b.kind ? 0 : a.kind === "watch" ? -1 : 1) || a.id - b.id;

/// What a restore re-arms when the Block goes live (`IsoStore.restore`).
export interface RestoredArms extends RearmedArms {
  unread: Unread[];
  ttyMode?: TtyMode;
}

/// An integer value (a number, a bigint, or RawJson's digits).
const integerValue = (value: unknown): bigint | undefined => {
  if (typeof value === "number") return Number.isSafeInteger(value) ? BigInt(value) : undefined;
  if (typeof value === "bigint") return value;
  if (value instanceof RawJson && /^-?(0|[1-9]\d*)$/.test(value.text)) return BigInt(value.text);
  return undefined;
};

/// An integer as a store value: a number while it is exact, RawJson past
/// that (a bigint renders nowhere).
export const exactInteger = (n: bigint): number | RawJson =>
  n >= BigInt(Number.MIN_SAFE_INTEGER) && n <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(n) : new RawJson(n.toString());

/// What `iso/timers` lists for a pending timer, and `timers/{id}` reads.
const ARMED_TIMER = "armed: write Null to cancel";

/// An armed mailbox timer: its span, its tag, and when it fires.
interface ArmedTimer {
  ms: bigint;
  tag: unknown;
  deadline: number;
}

/// `{ms, tag}`, as `iso/timers` takes it (the native `timer_request`): a
/// map whose `ms` is a non-negative integer (a float, even `1.0`, is not).
const timerRequest = (value: StoreValue): { ms: bigint; tag: unknown } => {
  if (value === null || typeof value !== "object" || Array.isArray(value) || value instanceof Uint8Array) {
    throw new StoreError(status.INVALID_ARGUMENT, "timers: expected {ms, tag}");
  }
  const request = value as Record<string, unknown>;
  const ms = request["ms"];
  let span: bigint | undefined;
  if (typeof ms === "number" && Number.isSafeInteger(ms) && ms >= 0) span = BigInt(ms);
  else if (ms instanceof RawJson && /^\d+$/.test(ms.text)) span = BigInt(ms.text);
  else if (typeof ms === "bigint" && ms >= 0n) span = ms;
  // A u64, as natively (the boundary decoder already refuses larger).
  if (span !== undefined && span > U64_MAX) span = undefined;
  if (span === undefined) throw new StoreError(status.INVALID_ARGUMENT, "timers: missing ms");
  return { ms: span, tag: request["tag"] ?? null };
};

/// What a refused simulated arm says (the native messages, word for word).
const SIMULATED_TIMERS =
  "iso timers: mailbox timers are not supported under deterministic simulation: " +
  "their delivery order would be wall-clock, not seeded";
const SIMULATED_WATCHES =
  "iso watches: watches are not supported under deterministic simulation: " +
  "their delivery order would be wall-clock, not seeded";

const U64_MAX = 2n ** 64n - 1n;

/// The u64 a canonical decimal names (`PathComponent::id_of`): `1`, never
/// `01` or `+1`.
const u64Of = (text: string): bigint | undefined =>
  /^(0|[1-9]\d*)$/.test(text) && BigInt(text) <= U64_MAX ? BigInt(text) : undefined;

/// `console/rx/{max}`'s size: a canonical decimal in 1..=65536.
const consoleReadSize = (component: string): number => {
  const max = u64Of(component);
  if (max === undefined || max < 1n || max > BigInt(MAX_CONSOLE_READ)) {
    throw new StoreError(
      status.INVALID_ARGUMENT,
      `console/rx: read size '${component}' is not a decimal in 1..=${MAX_CONSOLE_READ}`,
    );
  }
  return Number(max);
};

/// `console/tty/size/changed/{rev}`'s revision: a canonical decimal.
const sizeRevision = (component: string): bigint => {
  const rev = u64Of(component);
  if (rev === undefined) {
    throw new StoreError(
      status.INVALID_ARGUMENT,
      `console/tty/size/changed: bad revision '${component}'`,
    );
  }
  return rev;
};

/// The console target a watchable `iso/console/...` path names.
const consoleTarget = (rel: readonly string[]): ConsoleTarget | undefined => {
  const at = rel.join("/");
  if (at === "console/ready") return { kind: "ready" };
  if (at === "console/tx/ready") return { kind: "tx" };
  if (rel.length === 5 && at.startsWith("console/tty/size/changed/")) {
    return { kind: "resized", rev: sizeRevision(rel[4] ?? "") };
  }
  return undefined;
};

// The native console's descriptions (featherweight/runtime/src/iso.rs).
const CONSOLE_SECTION = "Console: rx/{max}, ready, tx, err, tty";
const CONSOLE_RX =
  `read rx/{max}: at most max bytes (1..=${MAX_CONSOLE_READ}); ` +
  "empty is EOF, absent is nothing yet; never parks (consuming)";
const CONSOLE_READY = "read: park until rx would answer (blocking; watchable)";
const CONSOLE_TX =
  "write: Bytes or a string to standard output (at most 65536 bytes), " +
  "whole or unavailable (overloaded) beyond tx/room; tx/ready parks until it has room " +
  "(watchable)";
const CONSOLE_ERR = "write: Bytes or a string to standard error, whole";

const encoder = new TextEncoder();
const decoder = new TextDecoder();

/// What `console/tx` and `console/err` send: Bytes, or a string's UTF-8.
const consoleBytes = (value: StoreValue, what: string): Uint8Array => {
  if (value instanceof Uint8Array) return value;
  if (typeof value === "string") return encoder.encode(value);
  throw new StoreError(status.INVALID_ARGUMENT, `console/${what} expects Bytes (or a string)`);
};

/// The mode a `tty/mode` write names.
const ttyModeOf = (value: StoreValue): TtyMode => {
  if (value === "raw" || value === "cooked") return value;
  throw new StoreError(
    status.INVALID_ARGUMENT,
    'console/tty/mode: expected "raw" or "cooked"',
  );
};

/// `{rows, cols, rev}`, as `iso/console/tty/size` reads.
const sizeValue = (state: TtyState): Record<string, number> => ({
  rows: state.rows,
  cols: state.cols,
  rev: state.rev,
});

/// The node's value at `rest` (a lens: the node, then the path in it).
const lens = (node: unknown, rest: readonly string[]): StoreValue | undefined => {
  let at: unknown = node;
  for (const key of rest) {
    if (at === null || typeof at !== "object" || Array.isArray(at) || !Object.hasOwn(at, key)) {
      return undefined;
    }
    at = (at as Record<string, unknown>)[key];
  }
  return at as StoreValue;
};

const notWatchable = (path: string, reason: string): StoreError =>
  new StoreError(
    status.INVALID_ARGUMENT,
    `watches: ${path} is not watchable: ${reason}`,
  );

/// This host's descriptor for `rel` (a path beneath `iso/`): its template's
/// in `META`, a `{placeholder}` matching any one component.
const describeIso = (
  rel: string[],
): { blocking: boolean; consuming: boolean } | undefined => {
  for (const [template, descriptor] of Object.entries(META)) {
    const parts = template.split("/");
    if (
      parts.length === rel.length &&
      parts.every(
        (part, i) =>
          (part.length > 2 && part.startsWith("{") && part.endsWith("}")) ||
          part === rel[i],
      )
    ) {
      return descriptor;
    }
  }
  return undefined;
};

/// Why a watch on `target` is refused, from its descriptor (as natively:
/// watchable exactly when it says `blocking` and not `consuming`).
const watchability = (
  target: string,
  descriptor: { blocking: boolean; consuming: boolean } | undefined,
): void => {
  if (descriptor === undefined) {
    throw notWatchable(target, "the target declares no meta");
  }
  if (!descriptor.blocking) {
    throw notWatchable(target, "its meta does not declare it blocking");
  }
  if (descriptor.consuming) {
    throw notWatchable(target, "its meta declares it consuming");
  }
};

/// The canonical decimal id `text` names, if any (`1`, never `01`).
const idOf = (text: string): number | undefined =>
  /^(0|[1-9]\d{0,14})$/.test(text) ? Number(text) : undefined;

// Every child `iso/meta` describes, the observation path (spec 16)
// included.
const SERVER = {
  cancelled: "read cancelled/{token}: whether the caller gave up",
  observe: "read: next observation Request, in an observation turn; write observe/responses/{token}",
  requests: "read: next mailbox event (blocking)",
  responses: "write responses/{token}",
};
const TIME = {
  now: "read: ISO 8601 UTC, millisecond precision",
  now_unix_ns: "read: nanoseconds since the unix epoch",
  monotonic: "read: nanoseconds since block start",
  zone: "read: the time zone (UTC)",
  after: "read after/{ms}: wait ms milliseconds (blocking)",
};
const RANDOM = {
  uuid: "read: a random v4 uuid",
  int: "read: a random signed 64-bit integer",
  bytes: "read bytes/{n}: n random bytes (n <= 1MiB)",
};
const LOG = {
  debug: "write: a debug log line",
  info: "write: an info log line",
  warn: "write: a warning log line",
  error: "write: an error log line",
};
const STDIO = {
  stdin: "read: the next input line (blocking)",
  stdout: "write: text to standard output",
  stderr: "write: text to standard error",
};

const unwired = (path: string): StoreError =>
  new StoreError(
    status.PERMISSION_DENIED,
    `path is not wired into this namespace: ${path}`,
  );

const withinIso = (path: string): boolean =>
  path === "iso" || path.startsWith("iso/");

/// The sections whose children are named by data (variables, armed timer
/// and watch ids), so a name they do not hold reads absent. Every other
/// section has a fixed shape its `META` templates spell (as natively).
const OPEN_SECTIONS = new Set(["env", "timers", "watches"]);

/// Readable lenses beneath a fixed node that `META` describes only as the
/// node: the fields of `console/tty` and of its `size`.
const LENSES = [
  "console/tty/tty",
  "console/tty/rows",
  "console/tty/cols",
  "console/tty/size/rows",
  "console/tty/size/cols",
  "console/tty/size/rev",
];

/// The templates whose value is a container that reads take nothing from
/// and never park: lens nodes, as natively. A path beneath one is served
/// — the node is built, then the rest of the path is looked up in it —
/// so each key or index the node holds reads back beneath it (read
/// consistency), and one it does not hold reads absent.
const CONTAINERS = ["self/args", "self/interface", "capabilities", "execution/budget", "meta"];

/// The lens node `rel` lies strictly beneath, as its component count.
const containerOf = (rel: readonly string[]): number | undefined => {
  for (const template of CONTAINERS) {
    const spelled = template.split("/");
    if (rel.length > spelled.length && spelled.every((part, i) => rel[i] === part)) {
      return spelled.length;
    }
  }
  return undefined;
};

/// `Value::get` of `rest` in `node`: a map's child by its key's one
/// address (`keyOf`), an array's by its canonical index.
const valueLens = (node: unknown, rest: readonly string[]): StoreValue | undefined => {
  let at: unknown = node;
  for (const component of rest) {
    if (Array.isArray(at)) {
      const index = idOf(component);
      if (index === undefined || index >= at.length) return undefined;
      at = at[index];
    } else if (
      at !== null &&
      typeof at === "object" &&
      !(at instanceof Uint8Array) &&
      !(at instanceof RawJson) &&
      !(at instanceof JsonFloat)
    ) {
      const key = keyOf(component);
      if (key === undefined || !Object.hasOwn(at, key)) return undefined;
      at = (at as Record<string, unknown>)[key];
    } else {
      return undefined;
    }
  }
  return at as StoreValue;
};

/// Whether `rel`, in a fixed-shape section, is the section itself, a
/// `META` template or a node on the way to one (`time/after`), a lens, or
/// beneath a lens node.
const spells = (rel: readonly string[]): boolean =>
  rel.length === 1 ||
  containerOf(rel) !== undefined ||
  [...Object.keys(META), ...LENSES].some((template) => {
    const parts = template.split("/");
    return (
      parts.length >= rel.length &&
      rel.every(
        (component, i) =>
          ((parts[i] ?? "").length > 2 &&
            (parts[i] ?? "").startsWith("{") &&
            (parts[i] ?? "").endsWith("}")) ||
          parts[i] === component,
      )
    );
  });

/// Refuse, at routing, an `iso/` path this surface does not serve — for
/// reads, writes and watches alike, as natively (spec 04, *Routing*):
/// absent is "nothing yet" on a served path, so an unserved one must not
/// answer it. An unknown section, or a path off a fixed-shape section's
/// templates (`iso/console/stderr`), is `no_route` (status -1, the whole
/// path, no message); `proc`, which this host never grants, is
/// `permission_denied`, as an ungranted wiring is.
const route = (path: string, turnDriven = false): void => {
  const rel = path.split("/").slice(1);
  const section = rel[0];
  if (section === undefined || OPEN_SECTIONS.has(section)) return;
  if (section === "turn") {
    // A turn-driven Block's own section (spec 16): a run-driven Block is
    // refused it `not_found`, so it cannot mistake "no turn" for "no wake
    // set".
    if (!turnDriven) throw new StoreError(status.NOT_FOUND, "", { kind: "not_found", path });
    if (rel.length === 1 || (rel.length === 2 && TURN_PATHS.includes(rel[1] ?? ""))) return;
    throw new StoreError(status.NOT_FOUND, "", { kind: "no_route", path });
  }
  if (section === "proc") {
    throw new StoreError(status.PERMISSION_DENIED, "spawn capability not granted to this block");
  }
  if ((section === "console" || Object.hasOwn(SECTIONS, section)) && spells(rel)) return;
  throw new StoreError(status.NOT_FOUND, "", { kind: "no_route", path });
};

/**
 * A Block's `/iso` surface (spec 04), answering as the native runtime's:
 * the mailbox, responses, identity, env, stdio, logs, time, randomness,
 * timers, watches, the console and shutdown. Queue requests with
 * `enqueue` for a batch run; a resident Block's mailbox is its worker's.
 */
export class IsoStore implements HostStore {
  readonly block: string;
  readonly args: string[];
  readonly env: Record<string, string>;
  readonly responses = new Map<number, unknown>();
  interface: unknown = undefined;
  shutdownComplete: unknown = undefined;

  private readonly mailbox: IsoStoreOptions["mailbox"];
  private readonly mailboxSentAt: IsoStoreOptions["mailboxSentAt"];
  private readonly onResponse: IsoStoreOptions["onResponse"];
  private readonly onStdio: IsoStoreOptions["onStdio"];
  private readonly onLog: IsoStoreOptions["onLog"];
  private readonly sources: SeededSources | undefined;
  /// The batch queue, each envelope with when it was enqueued.
  private readonly queue: { envelope: ServerEnvelope; at: number }[] = [];
  /// An event taken from the mailbox (or the batch queue) and not yet
  /// delivered, with when it was sent: what fell due before then goes
  /// first. A null is the shutdown.
  /// `watch`: the routed watch whose firing it is, so a cancel before the
  /// block reads it withdraws it, as natively.
  private held: { event: unknown; at: number; watch?: number } | undefined;
  private nextResponse = 0;
  /// Request tokens in flight: queued or delivered, not yet answered.
  private readonly inFlight = new Set<number>();
  private readonly watches = new Map<number, ArmedWatch>();
  private nextWatch = 0;
  /// Mailbox timers (`iso/timers`), by id. One whose deadline has passed
  /// has fired (natively its event is queued then): it is no longer
  /// listed, and its event is delivered from here unless a cancel
  /// withdraws it first.
  private readonly timers = new Map<number, ArmedTimer>();
  private nextTimer = 0;
  private readonly simulated: boolean;
  /// The shutdown was delivered: every later read answers null, and
  /// nothing armed fires (natively, nothing is delivered once shutdown is
  /// requested).
  private shutdownSeen = false;
  private readonly watchRoute: WatchRoute | undefined;
  private readonly capabilities: string[];
  private readonly console: ConsoleSide;
  /// Spec 16: the turn state, a shutdown requested of a turn-driven
  /// Block, and the wake-set watches on granted stores that fired while
  /// it was idle (by index), and whether its console wake watches wait.
  private readonly turns: Turns | undefined;
  private shutdownAsked = false;
  private readonly wakeFired = new Set<number>();
  private wakeGeneration = 0;
  private wakeWatching = false;

  private readonly shuttingDown: (() => boolean) | undefined;
  private readonly observations: Observations | undefined;
  /// The live clock (spec 16): its offset (a restore continues it), and
  /// when it stopped, while held (on both clocks).
  private clockOffsetNs = 0n;
  private frozenAt: number | undefined;
  private frozenShared = 0;
  /// Events a restore posts again (a checkpoint's `unread`), delivered
  /// ahead of anything else, in order.
  private readonly reposted: Unread[] = [];

  constructor(options: IsoStoreOptions = {}) {
    this.turns = options.turns;
    this.shuttingDown = options.shuttingDown;
    this.observations = options.observations;
    this.console =
      options.console ??
      new NullConsole((stream, bytes) => options.onStdio?.(stream, decoder.decode(bytes)));
    this.watchRoute = options.watchRoute;
    this.capabilities = options.capabilities ?? [];
    this.block = options.block ?? "block";
    this.args = options.args ?? [];
    this.env = options.env ?? {};
    this.mailbox = options.mailbox;
    this.mailboxSentAt = options.mailboxSentAt;
    this.onResponse = options.onResponse;
    this.onStdio = options.onStdio;
    this.onLog = options.onLog;
    this.sources = options.sources;
    this.simulated = options.simulated ?? false;
  }

  /// The block's identity, as iso/self/id answers it.
  get id(): string {
    return `block:${this.block}`;
  }

  /// Post a routed watch's firing (`{"$watch": id, error?}`) to the batch
  /// queue, as a worker's mailbox receives one: an instance's mounts wait
  /// on their own paths (instance.ts).
  /** @internal */
  post(event: { $watch: number; error?: unknown }): void {
    this.queue.push({ envelope: event as unknown as ServerEnvelope, at: sharedClock() });
  }

  /**
   * Queue a server-protocol request (batch mode): mints the
   * respond_to path and returns the response id to collect afterward.
   */
  enqueue(op: string, path: string, data: unknown = null): number {
    const id = this.nextResponse++;
    const envelope: ServerEnvelope = {
      op,
      path,
      respond_to: `iso/server/responses/${id}`,
    };
    if (data !== null) envelope.data = data;
    this.queue.push({ envelope, at: sharedClock() });
    this.inFlight.add(id);
    return id;
  }

  /// `write iso/timers {ms, tag}` (spec 09): one `{"op": "timer", tag}`
  /// mailbox event after `ms` milliseconds, as natively. Refused as
  /// `Conflict` under simulation. No event budget is kept here, so an arm
  /// is never `unavailable`.
  private armTimer(value: StoreValue): string {
    if (this.simulated) throw new StoreError(status.CONFLICT, SIMULATED_TIMERS);
    const { ms, tag } = timerRequest(value);
    const id = this.nextTimer++;
    this.startTimer(id, ms, tag);
    return `iso/timers/${id}`;
  }

  /// Arm timer `id` for its whole span from now.
  private startTimer(id: number, ms: bigint, tag: unknown): void {
    this.timers.set(id, { ms, tag, deadline: this.now() + Number(ms) });
  }

  /// `write iso/timers/{id} null`: cancel a timer (idempotent). Cancel
  /// wins, as natively: a pending timer never fires, and one that has
  /// fired but whose event the block has not read is withdrawn — so an
  /// acknowledged cancel means no event will come. Only the canonical id
  /// names one.
  private cancelTimer(at: string, value: StoreValue): void {
    if (value !== null) {
      throw new StoreError(status.INVALID_ARGUMENT, "timers accept only Null (cancel)");
    }
    const id = idOf(at);
    if (id !== undefined) {
      this.timers.delete(id);
      this.waitingCancel?.("timer", id);
    }
  }

  /// A restored Block not yet live (spec 16, *What a checkpoint holds*):
  /// a cancel it writes (in a step) reaches the timers and watches it
  /// waits to arm, with their unread events, as it would reach them armed
  /// (the native `PrefixArms::cancel`).
  /** @internal */
  waitingCancel: ((kind: "timer" | "watch", id: number) => void) | undefined;

  /// `iso/timers`: the pending timers by id.
  private timerListing(): Record<string, string> {
    const now = this.now();
    const listing: Record<string, string> = {};
    for (const [id, timer] of this.timers) {
      if (timer.deadline >= now) listing[String(id)] = ARMED_TIMER;
    }
    return listing;
  }

  /// `write iso/watches {path, tag}` (spec 09): validated as natively —
  /// a target is watchable when its descriptor (this host's `iso/meta`)
  /// says `blocking` and not `consuming`. This host wires no mounts, so
  /// the only target it can wait on is `iso/time/after/{ms}`; any path
  /// outside `iso/` is unwired (`permission_denied`, as the read would
  /// be). No event budget is kept here, so an arm is never `unavailable`.
  private armWatch(value: StoreValue): string {
    if (this.simulated) throw new StoreError(status.CONFLICT, SIMULATED_WATCHES);
    if (value === null || typeof value !== "object" || Array.isArray(value)) {
      throw new StoreError(status.INVALID_ARGUMENT, "watches: expected {path, tag}");
    }
    const request = value as Record<string, unknown>;
    const at = request["path"];
    if (typeof at !== "string") {
      throw new StoreError(status.INVALID_ARGUMENT, "watches: missing path");
    }
    const parts = at.split("/").filter((part) => part !== "");
    const target = parts.join("/");
    const kind = this.watchTarget(target);
    if (kind.kind === "routed") return this.armRouted(target, request["tag"] ?? null);
    if (kind.kind === "console") {
      const id = this.nextWatch++;
      this.watches.set(id, { path: target, tag: request["tag"] ?? null, console: kind.target });
      this.syncWatching();
      return `iso/watches/${id}`;
    }
    const id = this.nextWatch++;
    this.watches.set(id, {
      path: target,
      tag: request["tag"] ?? null,
      deadline: this.now() + Number(kind.ms),
    });
    return `iso/watches/${id}`;
  }

  /// What a watch on `target` waits on, refused as an arm is when it
  /// cannot wait there: a console target, a `time/after/{ms}` span, or a
  /// granted store's path (judged by `armRouted`'s descriptor checks).
  private watchTarget(
    target: string,
  ): { kind: "routed" } | { kind: "console"; target: ConsoleTarget } | { kind: "after"; ms: bigint } {
    const parts = target === "" ? [] : target.split("/");
    if (parts.length === 0) {
      watchability(target, undefined);
    } else if (parts[0] !== "iso") {
      return { kind: "routed" };
    } else {
      // Refused as its read would be where this surface does not serve it.
      route(target, this.turns !== undefined);
    }
    watchability(target, describeIso(parts.slice(1)));
    if (parts[1] === "console") {
      const console = consoleTarget(parts.slice(1));
      if (console === undefined) throw notWatchable(target, "the target declares no meta");
      return { kind: "console", target: console };
    }
    // The other blocking, non-consuming path this host serves.
    if (!/^\d+$/.test(parts[3] ?? "")) {
      throw new StoreError(status.INVALID_ARGUMENT, "time/after: bad duration");
    }
    const ms = BigInt(parts[3] ?? "0");
    if (ms > MAX_AFTER_MS) {
      throw new StoreError(status.INVALID_ARGUMENT, AFTER_TOO_LONG);
    }
    return { kind: "after", ms };
  }

  /// A watch on a granted store's path (spec 09), judged as natively: by
  /// the descriptor the mount's meta lens reads (and pins) for it —
  /// watchable exactly when `blocking` and not `consuming`. Unwired (as the
  /// read would be) when nothing is mounted there.
  private armRouted(target: string, tag: unknown): string {
    this.checkRouted(target);
    const id = this.nextWatch++;
    this.watches.set(id, { path: target, tag });
    this.watchRoute?.arm(id, target);
    return `iso/watches/${id}`;
  }

  /// Refuse a watch on a granted store's path as its arm would be.
  private checkRouted(target: string): void {
    const route = this.watchRoute;
    const described = route?.lens.describe(target) ?? { kind: "unrouted" as const };
    switch (described.kind) {
      case "unrouted":
        throw unwired(target);
      case "no-lens":
        throw notWatchable(target, "the mount declares no meta lens");
      case "undescribed":
        throw notWatchable(target, "the target declares no meta");
      case "found": {
        if (!described.pinned) {
          throw new StoreError(
            status.RESOURCE_LIMIT,
            `watches: ${target}: its mount already pins ${MAX_TEMPLATES} descriptors`,
          );
        }
        const reason = unwatchable(described.descriptor);
        if (reason !== undefined) throw notWatchable(target, reason);
        // A mount that cannot wait on its paths is no watch target.
        if (route?.watches?.(target) === false) throw unwired(target);
      }
    }
  }

  /// Reserve timer and watch ids below these: ids a restore (or its
  /// replayed prefix) holds, before its arms are armed (a step before
  /// going live numbers past them).
  /** @internal */
  reserveIds(nextTimer: number, nextWatch: number): void {
    this.nextTimer = Math.max(this.nextTimer, nextTimer);
    this.nextWatch = Math.max(this.nextWatch, nextWatch);
  }

  /// A seek's handoff: re-arm the timers and watches its prefix left
  /// armed, under the ids the block holds (spec 12, *Seek*) — a timer, or
  /// a watch on a time target, for its full span again (the transcript
  /// holds no wall-clock times, so a timer never fires early), a granted
  /// store's watch judged by the pinned descriptors (one no longer
  /// watchable is dropped). New ids count past every id the prefix
  /// minted. Under simulation none is re-armed, as natively.
  /** @internal */
  rearm(arms: RearmedArms): void {
    if (this.turns !== undefined && arms.wake !== undefined) {
      try {
        this.turns.wake = arms.wake === null ? undefined : parseWakeSet(arms.wake);
      } catch {
        this.turns.wake = undefined;
      }
    }
    this.nextTimer = Math.max(this.nextTimer, arms.nextTimer ?? 0);
    this.nextWatch = Math.max(this.nextWatch, arms.nextWatch ?? 0);
    if (this.simulated && (arms.watches.size > 0 || (arms.timers?.size ?? 0) > 0)) {
      this.log("warn", "a seek's armed timers and watches are not re-armed under deterministic simulation");
      return;
    }
    for (const [id, { ms, tag }] of arms.timers ?? []) {
      this.nextTimer = Math.max(this.nextTimer, id + 1);
      this.startTimer(id, ms, tag);
    }
    for (const [id, { path, tag }] of arms.watches) {
      this.nextWatch = Math.max(this.nextWatch, id + 1);
      const parts = path.split("/");
      if (parts[0] === "iso" && parts[1] === "console") {
        // Judged against the live console from here (a ready one fires at
        // once).
        let console: ConsoleTarget | undefined;
        try {
          console = consoleTarget(parts.slice(1));
        } catch {
          console = undefined;
        }
        if (console !== undefined) this.watches.set(id, { path, tag, console });
        continue;
      }
      if (parts[0] === "iso") {
        const ms = /^iso\/time\/after\/(\d+)$/.exec(path)?.[1];
        if (ms === undefined || BigInt(ms) > MAX_AFTER_MS) continue;
        this.watches.set(id, { path, tag, deadline: this.now() + Number(ms) });
        continue;
      }
      const described = this.watchRoute?.lens.describe(path);
      if (described?.kind !== "found" || unwatchable(described.descriptor) !== undefined) continue;
      this.watches.set(id, { path, tag });
      this.watchRoute?.arm(id, path);
    }
    this.syncWatching();
  }

  /// A seek's handoff: the terminal mode the prefix last set, applied to
  /// the live console (a replay never touched it). One the live console
  /// cannot take (raw without a terminal) is reported as a warning, not
  /// fatal — as natively.
  /** @internal */
  setTtyMode(mode: TtyMode): void {
    try {
      this.console.setMode(mode);
    } catch (error) {
      const why = error instanceof Error ? error.message : String(error);
      this.log("warn", `a seek's terminal mode was not re-established: ${why}`);
    }
  }

  /// A log line (`iso/log/{level}`, or the host's own): to `onLog`, and —
  /// where a console is attached — onto its standard error behind the
  /// stdout written before it, as the native log sink writes the host's,
  /// `[level] block: text`, ending `\r\n` while the terminal is raw.
  private log(level: string, value: unknown): void {
    this.onLog?.(level, value);
    if (!this.console.attached) return;
    let text: string;
    if (typeof value === "string") text = value;
    else if (
      value !== null &&
      typeof value === "object" &&
      typeof (value as Record<string, unknown>)["msg"] === "string"
    ) {
      text = (value as Record<string, string>)["msg"] ?? "";
    } else text = canonicalText(value);
    const end = this.console.isTty() && this.console.mode() === "raw" ? "\r\n" : "\n";
    this.console.writeErr(encoder.encode(`[${level}] ${this.block}: ${text}${end}`));
  }

  /// Tell the console whether a watch waits on it: the page then nudges
  /// the mailbox when something changes.
  private syncWatching(): void {
    let armed = this.wakeWatching;
    for (const watch of this.watches.values()) {
      if (watch.console !== undefined) armed = true;
    }
    this.console.watching(armed);
  }

  /// The first armed console watch that is ready now, fired: a resize
  /// watch without a terminal fires with the refusal a read would give.
  private consoleDue(): unknown {
    for (const [id, watch] of this.watches) {
      const target = watch.console;
      if (target === undefined) continue;
      let error: unknown;
      let ready = false;
      if (target.kind === "ready") {
        const { readable, eof } = this.console.readiness();
        ready = readable > 0 || eof;
      } else if (target.kind === "tx") {
        ready = this.console.room() > 0;
      } else {
        const state = this.console.tty();
        if (state === undefined) {
          ready = true;
          try {
            this.console.sizeChanged(target.rev);
          } catch (refusal) {
            error = watchError(refusal, watch.path);
          }
        } else {
          ready = BigInt(state.rev) !== target.rev;
        }
      }
      if (!ready) continue;
      this.watches.delete(id);
      this.syncWatching();
      const event: Record<string, unknown> = { op: "ready", path: watch.path, tag: watch.tag };
      if (error !== undefined) event["error"] = error;
      return event;
    }
    return undefined;
  }

  /// The timed watch or mailbox timer due first, if any: its deadline,
  /// and how to fire it (one-shot, so it leaves its table as its event is
  /// made).
  private nextDue(): { deadline: number; fire: () => unknown } | undefined {
    const first = this.dueInOrder()[0];
    if (first === undefined) return undefined;
    return {
      deadline: first.deadline,
      fire: () => {
        if (first.kind === "watch") return this.fire(first.id, this.watches.get(first.id) as ArmedWatch);
        const timer = this.timers.get(first.id) as ArmedTimer;
        this.timers.delete(first.id);
        return { op: "timer", tag: timer.tag };
      },
    };
  }

  /// Every timed watch and timer, in the order the mailbox delivers them
  /// once they fall due (`deadlineOrder`): what `nextDue` takes first, and
  /// the order a checkpoint's `unread` holds.
  private dueInOrder(): Due[] {
    const due: Due[] = [];
    for (const [id, watch] of this.watches) {
      if (watch.deadline !== undefined) due.push({ kind: "watch", id, deadline: watch.deadline });
    }
    for (const [id, timer] of this.timers) due.push({ kind: "timer", id, deadline: timer.deadline });
    return due.sort(deadlineOrder);
  }

  /// A routed watch's firing, from the mailbox: its one event when it is
  /// still armed (a cancel that came first wins: nothing is delivered).
  private routedEvent(event: { $watch: number; error?: unknown }): unknown {
    const watch = this.watches.get(event.$watch);
    if (watch === undefined || watch.deadline !== undefined || watch.console !== undefined) return undefined;
    this.watches.delete(event.$watch);
    const ready: Record<string, unknown> = { op: "ready", path: watch.path, tag: watch.tag };
    if (event.error !== undefined) ready["error"] = event.error;
    return ready;
  }

  /// Fire watch `id`: one-shot, so it leaves the table as its event is
  /// made.
  private fire(id: number, watch: ArmedWatch): unknown {
    this.watches.delete(id);
    return { op: "ready", path: watch.path, tag: watch.tag };
  }

  /// The event taken from the mailbox (or the batch queue) and not yet
  /// delivered, taking the next one — parking up to `timeoutMs`
  /// (`undefined`: until one arrives) — when none is held. A console
  /// nudge is acted on, and a routed watch's firing becomes its event (or
  /// nothing, when a cancel came first); either way the take goes on
  /// without parking.
  private peek(timeoutMs: number | undefined): { event: unknown; at: number } | undefined {
    let wait = timeoutMs;
    while (this.held === undefined) {
      let event: unknown;
      let at: number;
      if (this.mailbox !== undefined) {
        event = this.mailbox(wait);
        if (event === undefined) return undefined;
        at = this.mailboxSentAt?.() ?? sharedClock();
      } else {
        const queued = this.queue.shift();
        if (queued === undefined) return undefined;
        event = queued.envelope;
        at = queued.at;
      }
      wait = 0;
      if (event !== null && typeof event === "object" && "$console" in event) {
        this.console.nudged();
        continue;
      }
      if (
        event !== null &&
        typeof event === "object" &&
        "$watch" in event &&
        (event as { $watch: number }).$watch >= WAKE_WATCH_BASE
      ) {
        // A wake-set watch fired (spec 16): it ends an idle wait, and is
        // no mailbox event. One of an earlier wait's is dropped.
        const offset = (event as { $watch: number }).$watch - WAKE_WATCH_BASE;
        if (Math.floor(offset / 64) === this.wakeGeneration) this.wakeFired.add(offset % 64);
        continue;
      }
      if (event !== null && typeof event === "object" && "$watch" in event) {
        const ready = this.routedEvent(event as { $watch: number; error?: unknown });
        if (ready !== undefined) {
          this.held = { event: ready, at, watch: (event as { $watch: number }).$watch };
        }
        continue;
      }
      this.held = { event, at };
    }
    return this.held;
  }

  /// The next event in the order the mailbox would hold it natively: a
  /// timer or timed watch due before the held event was sent goes ahead
  /// of it (natively it was queued when it fell due). Without parking;
  /// `undefined` when there is none yet. A held shutdown is not taken.
  private nextInOrder(): { event: unknown; shutdown: boolean } | undefined {
    // A restore's unread events come first, in their order (spec 16).
    const reposted = this.reposted.shift();
    if (reposted !== undefined) return { event: reposted.event, shutdown: false };
    const ready = this.consoleDue();
    if (ready !== undefined) return { event: ready, shutdown: false };
    const due = this.nextDue();
    // Fallen due once its deadline is strictly past: an event sent at any
    // later instant was sent after it (a listed timer has not fired).
    const fallen = due !== undefined && due.deadline < this.now() ? due : undefined;
    const held = this.peek(0);
    if (fallen !== undefined && (held === undefined || fallen.deadline < held.at)) {
      return { event: fallen.fire(), shutdown: false };
    }
    if (held === undefined) return undefined;
    if (held.event === null) return { event: null, shutdown: true };
    this.held = undefined;
    return { event: this.delivered(held.event), shutdown: false };
  }

  /// The shutdown is delivered: nothing armed fires from here on, and
  /// every later read answers null, as natively (no event is delivered
  /// once shutdown is requested).
  private shutDown(): null {
    this.held = undefined;
    this.shutdownSeen = true;
    this.timers.clear();
    for (const [id, watch] of this.watches) {
      if (watch.deadline !== undefined || watch.console !== undefined) this.watches.delete(id);
    }
    this.syncWatching();
    return null;
  }

  /// `iso/server/requests/pending`: every event there is now, without
  /// parking — ready console watches, timers and timed watches past their
  /// deadline, and what the mailbox already holds, in order. Never the
  /// shutdown: a null taken here is kept for the next parked read, as
  /// natively.
  private pendingEvents(): unknown[] {
    const events: unknown[] = [];
    if (this.shutdownSeen) return events;
    for (;;) {
      const next = this.nextInOrder();
      if (next === undefined || next.shutdown) return events;
      events.push(next.event);
    }
  }

  /// A request on its way to the guest: its token is in flight until a
  /// response is written for it (`iso/server/cancelled/{token}`).
  private delivered(event: unknown): unknown {
    if (event !== null && typeof event === "object") {
      const to = (event as Record<string, unknown>)["respond_to"];
      const token = typeof to === "string" ? to.match(/^iso\/server\/responses\/([^/]+)$/) : null;
      const id = token === null ? undefined : idOf(token[1] ?? "");
      if (id !== undefined) this.inFlight.add(id);
    }
    return event;
  }

  /// The next mailbox event, in the order natively queued: a ready
  /// console watch, else whichever of the held event and a timer or timed
  /// watch past its deadline came first. Parks no longer than the next
  /// deadline; a console watch that is not ready is woken by the page's
  /// nudge (a `{"$console": true}` mailbox event). The shutdown is
  /// answered once delivered and on every read after it. With nothing
  /// armed and nothing queued, the batch queue answers null.
  private nextEvent(): unknown {
    for (;;) {
      if (this.shutdownSeen) return null;
      const next = this.nextInOrder();
      if (next !== undefined) return next.shutdown ? this.shutDown() : next.event;
      const due = this.nextDue();
      const wait = due === undefined ? undefined : Math.max(0, Math.ceil(due.deadline - this.now()));
      if (this.mailbox !== undefined) {
        this.peek(wait);
        continue;
      }
      if (wait === undefined) return null;
      sleepSync(wait);
    }
  }

  /// `iso/console/tty`: `{tty, mode, rows?, cols?}` — the size only for a
  /// terminal.
  private ttyNode(): Record<string, unknown> {
    const node: Record<string, unknown> = { tty: this.console.isTty(), mode: this.console.mode() };
    const state = this.console.tty();
    if (state !== undefined) {
      node["rows"] = state.rows;
      node["cols"] = state.cols;
    }
    return node;
  }

  /// A read beneath `iso/console` (`rest` is beneath it), as natively.
  private readConsole(rest: readonly string[]): StoreValue | undefined {
    const at = rest.join("/");
    if (rest.length === 0) {
      return { rx: CONSOLE_RX, ready: CONSOLE_READY, tx: CONSOLE_TX, err: CONSOLE_ERR, tty: this.ttyNode() };
    }
    if (at === "tx") return CONSOLE_TX;
    if (at === "tx/room") return this.console.room();
    if (at === "tx/ready") return { room: this.console.outputReady() };
    if (at === "err") return CONSOLE_ERR;
    if (rest.length === 2 && rest[0] === "rx") {
      return this.console.tryRead(consoleReadSize(rest[1] ?? ""));
    }
    if (at === "ready") {
      const { readable, eof } = this.console.ready();
      return { readable, eof };
    }
    if (rest.length === 4 && at.startsWith("tty/size/changed/")) {
      return sizeValue(this.console.sizeChanged(sizeRevision(rest[3] ?? "")));
    }
    if (rest[0] === "tty" && rest[1] === "size") {
      const state = this.console.tty();
      return state === undefined ? undefined : lens(sizeValue(state), rest.slice(2));
    }
    if (rest[0] === "tty") return lens(this.ttyNode(), rest.slice(1));
    return undefined;
  }

  /// A write beneath `iso/console`.
  private writeConsole(rest: readonly string[], value: StoreValue): void {
    const at = rest.join("/");
    if (at === "tx") {
      const bytes = consoleBytes(value, "tx");
      // The cap is the path's, whatever serves it.
      if (bytes.length > CONSOLE_BUFFER) {
        throw new StoreError(
          status.INVALID_ARGUMENT,
          `console/tx: a write is at most ${CONSOLE_BUFFER} bytes (${bytes.length} given)`,
        );
      }
      this.console.write(bytes);
    } else if (at === "err") {
      this.console.writeErr(consoleBytes(value, "err"));
    } else if (at === "tty/mode") {
      this.console.setMode(ttyModeOf(value));
    } else {
      throw new StoreError(status.PERMISSION_DENIED, `iso path is not writable: iso/console/${at}`);
    }
  }

  // === Turns (spec 16) ===

  /// The live `iso/time/monotonic` reading, in nanoseconds: this host's
  /// monotonic clock, offset to continue a restored Block's (spec 16,
  /// *Restoring*), and standing still while the Block is held.
  /** @internal */
  liveMonotonicNs(): bigint {
    const now = this.frozenAt ?? performance.now();
    return BigInt(Math.round(now * 1e6)) + this.clockOffsetNs;
  }

  /// Continue the live clock from `ns` (a restore), now.
  /** @internal */
  continueMonotonicFrom(ns: bigint): void {
    this.clockOffsetNs += ns - this.liveMonotonicNs();
  }

  /// The Block's instance is held (spec 16, *Time stands still while
  /// held*): its live clock stops, and its timers and timed watches keep
  /// their remaining spans until `thaw`.
  /** @internal */
  freeze(): void {
    if (this.frozenAt !== undefined) return;
    this.frozenAt = performance.now();
    this.frozenShared = sharedClock();
  }

  /// The instant timers and timed watches are armed and judged on (a
  /// `sharedClock` reading): it stands still while the Block is held, so a
  /// step sees the clock as it stopped, and a timer armed then is due as
  /// far past the release as its span (spec 16, *Time stands still while
  /// held*).
  private now(): number {
    return this.frozenAt !== undefined ? this.frozenShared : sharedClock();
  }

  /// The last hold was released: the clock moves again from where it
  /// stood, and every timer and timed watch not yet due is due as far
  /// ahead as it was when the hold came.
  /** @internal */
  thaw(): void {
    if (this.frozenAt === undefined) return;
    const stood = performance.now() - this.frozenAt;
    const shared = sharedClock() - this.frozenShared;
    this.clockOffsetNs -= BigInt(Math.round(stood * 1e6));
    this.frozenAt = undefined;
    for (const timer of this.timers.values()) {
      if (timer.deadline >= this.frozenShared) timer.deadline += shared;
    }
    for (const watch of this.watches.values()) {
      if (watch.deadline !== undefined && watch.deadline >= this.frozenShared) watch.deadline += shared;
    }
  }

  /// What a checkpoint holds of this surface (spec 16, *What a checkpoint
  /// holds*, `iso`), read at a boundary; nothing changes. Pending timers
  /// by their remaining spans, armed watches, the timer and watch events
  /// delivered but not read (in mailbox order), the next ids, the terminal
  /// mode, the declared interface, the clock, and the seeded sources. The
  /// guest-chosen fields are as the guest chose them (checkpoint.ts holds
  /// them).
  /** @internal */
  capture(): Record<string, unknown> {
    const now = this.now();
    const timers: Record<string, unknown> = {};
    for (const [id, timer] of this.timers) {
      if (timer.deadline >= now) {
        timers[String(id)] = { remaining_ms: Math.ceil(timer.deadline - now), tag: timer.tag };
      }
    }
    const watches: Record<string, unknown> = {};
    for (const [id, watch] of this.watches) {
      if (watch.deadline === undefined || watch.deadline >= now) {
        watches[String(id)] = { path: watch.path, tag: watch.tag };
      }
    }
    // The events delivered but not read, in exactly the order the mailbox
    // would deliver them (`nextInOrder`): reposted ones first; then every
    // timer and timed watch fallen due, by `deadlineOrder`, with a routed
    // watch's firing already taken from the mailbox placed after those
    // that fell due before it was sent.
    const events: Record<string, unknown>[] = this.reposted.map(({ entry }) => entry);
    const fallen = this.dueInOrder()
      .filter((due) => due.deadline < now)
      .map((due) => {
        if (due.kind === "timer") return { at: due.deadline, entry: { timer: due.id, tag: this.timers.get(due.id)?.tag } };
        const watch = this.watches.get(due.id) as ArmedWatch;
        return { at: due.deadline, entry: { watch: due.id, path: watch.path, tag: watch.tag } };
      });
    const held = this.held;
    let heldEntry: Record<string, unknown> | undefined;
    if (held?.watch !== undefined) {
      const event = held.event as Record<string, unknown>;
      heldEntry = { watch: held.watch, path: event["path"], tag: event["tag"] };
      if (event["error"] !== undefined) heldEntry["error"] = event["error"];
    }
    for (const { at, entry } of fallen) {
      if (heldEntry !== undefined && held !== undefined && !(at < held.at)) {
        events.push(heldEntry);
        heldEntry = undefined;
      }
      events.push(entry as Record<string, unknown>);
    }
    if (heldEntry !== undefined) events.push(heldEntry);
    return {
      timers,
      watches,
      unread: events,
      next_timer: this.nextTimer,
      next_watch: this.nextWatch,
      tty_mode: this.console.mode(),
      interface: this.interface ?? null,
      clock: { monotonic_ns: exactInteger(this.sources?.peekMonotonicNs() ?? this.liveMonotonicNs()) },
      sources:
        this.sources === undefined
          ? null
          : Object.fromEntries(Object.entries(this.sources.export()).map(([key, n]) => [key, exactInteger(n)])),
    };
  }

  /// A restored Block continues from captured `/iso` state (spec 16,
  /// *Restoring*, 3): its sources, clock and interface now; its timers,
  /// watches, ids, unread events and terminal mode when it goes live
  /// (`goLive` with what this answers).
  /** @internal */
  restore(iso: Record<string, unknown>): RestoredArms {
    const sources = iso["sources"];
    if (this.sources === undefined) {
      if (sources !== undefined && sources !== null) {
        throw new StoreError(status.CONFLICT, "the checkpoint's sources are seeded, and this host's are live");
      }
    } else {
      if (sources === null || typeof sources !== "object") {
        throw new StoreError(status.CONFLICT, "the checkpoint's sources are live, and this host's are seeded");
      }
      const field = (key: string): bigint => {
        const value = (sources as Record<string, unknown>)[key];
        const n = integerValue(value);
        if (n === undefined && key === "advance_ns" && value === undefined) return 0n;
        if (n === undefined || n < 0n) {
          throw new StoreError(status.INVALID_ARGUMENT, `a checkpoint's sources.${key} is a non-negative integer`);
        }
        return n;
      };
      this.sources.import({
        entropy: field("entropy"),
        clockTicks: field("clock_ticks"),
        advanceNs: field("advance_ns"),
      });
    }
    const clock = iso["clock"];
    const monotonic =
      clock !== null && typeof clock === "object" ? integerValue((clock as Record<string, unknown>)["monotonic_ns"]) : undefined;
    // Live time continues from the captured instant (virtual time from the
    // captured tick count).
    if (monotonic !== undefined && this.sources === undefined) this.continueMonotonicFrom(monotonic);
    const declared = iso["interface"];
    if (declared !== undefined && declared !== null) this.interface = declared;
    const arms: RestoredArms = { watches: new Map(), timers: new Map(), unread: [] };
    const timers = iso["timers"];
    if (timers !== null && typeof timers === "object") {
      for (const [key, timer] of Object.entries(timers as Record<string, unknown>)) {
        const id = idOf(key);
        const ms = integerValue((timer as Record<string, unknown> | null)?.["remaining_ms"]);
        if (id === undefined || ms === undefined || ms < 0n) continue;
        (arms.timers as Map<number, { ms: bigint; tag: unknown }>).set(id, {
          ms,
          tag: (timer as Record<string, unknown>)["tag"] ?? null,
        });
      }
    }
    const watches = iso["watches"];
    if (watches !== null && typeof watches === "object") {
      for (const [key, watch] of Object.entries(watches as Record<string, unknown>)) {
        const id = idOf(key);
        const path = (watch as Record<string, unknown> | null)?.["path"];
        if (id === undefined || typeof path !== "string") continue;
        (arms.watches as Map<number, { path: string; tag: unknown }>).set(id, {
          path,
          tag: (watch as Record<string, unknown>)["tag"] ?? null,
        });
      }
    }
    const unread = iso["unread"];
    if (Array.isArray(unread)) {
      for (const entry of unread as unknown[]) {
        const map = (entry ?? {}) as Record<string, unknown>;
        const tag = map["tag"] ?? null;
        if (integerValue(map["timer"]) !== undefined) {
          arms.unread.push({ event: { op: "timer", tag }, entry: map });
        } else if (integerValue(map["watch"]) !== undefined && typeof map["path"] === "string") {
          const event: Record<string, unknown> = { op: "ready", path: map["path"], tag };
          if (map["error"] !== undefined) event["error"] = map["error"];
          arms.unread.push({ event, entry: map });
        } else {
          throw new StoreError(status.INVALID_ARGUMENT, `an unread event: ${canonicalText(entry)}`);
        }
      }
    }
    const next = (key: string): number => {
      const n = integerValue(iso[key]);
      return n === undefined || n < 0n ? 0 : Number(n);
    };
    arms.nextTimer = next("next_timer");
    arms.nextWatch = next("next_watch");
    if (iso["tty_mode"] === "raw") arms.ttyMode = "raw";
    return arms;
  }

  /// A restored Block goes live (spec 16, *Restoring*, 4): its unread
  /// events are posted again, in order, ahead of anything else; then its
  /// timers and watches are armed with their remaining spans, and its
  /// terminal mode set.
  /** @internal */
  goLive(arms: RestoredArms): void {
    this.reposted.push(...arms.unread);
    if (arms.ttyMode !== undefined) this.setTtyMode(arms.ttyMode);
    this.rearm(arms);
  }

  /**
   * Request the shutdown of a turn-driven Block (spec 05): it wakes an
   * idle Block, and `iso/shutdown/requested` reads true. (A worker's
   * mailbox null is the request too.)
   */
  requestShutdown(): void {
    this.shutdownAsked = true;
  }

  /// Whether the Block's shutdown has been requested.
  shutdownRequested(): boolean {
    return (
      this.shutdownAsked ||
      this.shutdownSeen ||
      (this.held !== undefined && this.held.event === null) ||
      this.shuttingDown?.() === true
    );
  }

  /// A turn-driven Block's reads that differ from a run-driven one's:
  /// the directory and `meta` list `turn`, `iso/turn` is its state, a
  /// requested shutdown reads as one, and inside a turn a
  /// declared-blocking read never waits. `NOT_TURNS` for every other
  /// read.
  private readTurns(path: string, rel: readonly string[]): StoreValue | undefined | typeof NOT_TURNS {
    const turns = this.turns as Turns;
    if (path === "iso") {
      const directory = this.console.attached ? { ...SECTIONS, console: CONSOLE_SECTION } : { ...SECTIONS };
      return { ...directory, turn: TURN_SECTION };
    }
    if (path === "iso/meta") return { ...structuredClone(META), ...structuredClone(TURN_META) };
    if (rel[0] === "turn") return valueLens(turns.node(), rel.slice(1));
    if (path === "iso/shutdown") return { requested: this.shutdownRequested() };
    if (path === "iso/shutdown/requested") return this.shutdownRequested();
    if (turns.inTurn && describeIso([...rel])?.blocking === true) return this.readWithoutWaiting(path, rel);
    return NOT_TURNS;
  }

  /// A declared-blocking read inside a turn (spec 16, *A turn never waits
  /// on a declared wait*): tried once, and absent — its wait timed out at
  /// once — unless it would answer at once.
  private readWithoutWaiting(path: string, rel: readonly string[]): StoreValue | undefined {
    const at = rel.join("/");
    if (at === "stdio/stdin") {
      // A host stdin line cannot be tried without taking it: without a
      // console it is absent; with one, the console's queue is tried once.
      if (!this.console.attached) return undefined;
      return this.console.tryLine?.() ?? undefined;
    }
    if (at === "server/requests") {
      if (this.shutdownSeen) return null;
      const next = this.nextInOrder();
      // Nothing yet is absent; a requested shutdown is still Null.
      if (next === undefined) return this.shutdownAsked ? this.shutDown() : undefined;
      return next.shutdown ? this.shutDown() : (next.event as StoreValue);
    }
    if (rel[0] === "time" && rel[1] === "after") {
      if (!/^\d+$/.test(rel[2] ?? "")) {
        throw new StoreError(status.INVALID_ARGUMENT, "time/after: bad duration");
      }
      const ms = BigInt(rel[2] ?? "0");
      if (ms > MAX_AFTER_MS) throw new StoreError(status.INVALID_ARGUMENT, AFTER_TOO_LONG);
      // Under the virtual clock the wait completes at once; live, it
      // never sleeps in a turn.
      if (this.sources !== undefined) {
        this.sources.advanceAfter(ms);
        return Number(ms);
      }
      return ms === 0n ? 0 : undefined;
    }
    if (at === "console/ready") {
      const { readable, eof } = this.console.readiness();
      return readable > 0 || eof ? { readable, eof } : undefined;
    }
    if (at === "console/tx/ready") {
      const room = this.console.room();
      return room > 0 ? { room } : undefined;
    }
    if (rel.length === 5 && at.startsWith("console/tty/size/changed/")) {
      const rev = sizeRevision(rel[4] ?? "");
      const state = this.console.tty();
      // Without a terminal, the refusal a read gives.
      if (state === undefined) return sizeValue(this.console.sizeChanged(rev));
      return BigInt(state.rev) !== rev ? sizeValue(state) : undefined;
    }
    return undefined;
  }

  /// `write iso/turn/wake`: replace the wake set, or clear it with Null.
  /// Each watch is checked as an `iso/watches` arm is, in order, with the
  /// arm's refusals; a refused wake set leaves the previous one in place.
  private setWake(turns: Turns, value: StoreValue): void {
    if (value === null) {
      turns.wake = undefined;
      return;
    }
    const wake = parseWakeSet(value);
    for (const { path } of wake.watches) {
      if (this.watchTarget(path).kind === "routed") this.checkRouted(path);
    }
    turns.wake = wake;
  }

  /// Whether the mailbox holds an event now (a request, a fired timer or
  /// timed watch, a ready console watch), taking nothing.
  private hasEvents(): boolean {
    if (this.reposted.length > 0) return true;
    const held = this.peek(0);
    if (held !== undefined && held.event !== null) return true;
    const now = this.now();
    for (const timer of this.timers.values()) if (timer.deadline < now) return true;
    for (const watch of this.watches.values()) {
      if (watch.deadline !== undefined && watch.deadline < now) return true;
      if (watch.console !== undefined && this.consoleReady(watch.console)) return true;
    }
    return false;
  }

  /// Whether a console target is ready (a resize target without a
  /// terminal is: its read is refused at once).
  private consoleReady(target: ConsoleTarget): boolean {
    if (target.kind === "ready") {
      const { readable, eof } = this.console.readiness();
      return readable > 0 || eof;
    }
    if (target.kind === "tx") return this.console.room() > 0;
    const state = this.console.tty();
    return state === undefined || BigInt(state.rev) !== target.rev;
  }

  /// An idle turn-driven Block's wait (spec 16, *The wake set*): until a
  /// mailbox event, a shutdown request, a watch of its wake set, or its
  /// deadline. Under seeded sources the deadline and `time/after/{ms}`
  /// watches are time wakes on the virtual clock: an input already ready
  /// wakes at once and moves nothing; otherwise the wait lasts at most the
  /// wall time of the span to the earliest time wake — lasting it fires
  /// that wake (the clock reaching its instant, rounded up to a tick), an
  /// input sooner advances the clock by the wall time waited, below the
  /// instant (`seededIdleUntil`), recorded on the next operation line.
  /// Every wake found ready is listed in the `woke` it answers, as
  /// natively.
  /** @internal */
  idleWait(): unknown {
    const wait = this.beginIdle();
    try {
      for (;;) {
        const woke = wait.poll();
        if (woke !== undefined) return woke;
        const ms = wait.waitMs();
        if (this.mailbox !== undefined) {
          this.peek(ms);
        } else if (ms === undefined) {
          // Batch mode: the drained mailbox is the shutdown, as for a
          // run-driven Block.
          this.shutdownAsked = true;
        } else {
          sleepSync(ms);
        }
      }
    } finally {
      wait.cancel();
    }
  }

  /// The idle return's time wakes fixed (spec 16, *What a checkpoint
  /// holds*, `wake_after`): under seeded sources, each `time/after/{ms}`
  /// watch of the wake set is due `ms` after the virtual now, as natively
  /// (`fix_wake`). Nothing live.
  /** @internal */
  fixWake(): void {
    const turns = this.turns;
    const now = this.sources?.peekMonotonicNs();
    if (turns === undefined || now === undefined) return;
    turns.afters = (turns.wake?.watches ?? []).map(({ path }) => {
      try {
        const target = this.watchTarget(path);
        return target.kind === "after" ? now + target.ms * 1_000_000n : undefined;
      } catch {
        return undefined;
      }
    });
  }

  /// The wakes a `step` of the idle held Block begins with (spec 16,
  /// *Stepping an idle Block*), as natively (`IsoSurface::step_wakes`): the
  /// wait polled once, never waited. Under seeded sources, when the wake
  /// set holds a time wake of the Block's own, the clock moves to the
  /// earliest — or to a `time` breakpoint before it (`HELD_AT_BREAK`);
  /// live, nothing moves. `undefined` when nothing is due.
  /** @internal */
  stepWakes(options: { timeBreak?: () => bigint | undefined } = {}): unknown {
    const wait = this.beginIdle({ ...options, step: true });
    try {
      return wait.poll();
    } finally {
      wait.cancel();
    }
  }

  /// An idle turn-driven Block's wait, begun: polled without waiting
  /// (`poll` answers the `woke` once a wake fired), and how long until
  /// something falls due (`waitMs`; undefined: nothing will without an
  /// input). `cancel` disarms what is left — a hold disarms a wait so,
  /// leaving the virtual clock where it stood. `idleWait` is the blocking
  /// loop over it; an instance (instance.ts) polls it between its own
  /// work.
  /** @internal */
  beginIdle(options: { timeBreak?: () => bigint | undefined; step?: boolean } = {}): IdleWait {
    const turns = this.turns;
    if (turns === undefined) throw new StoreError(status.CONFLICT, "not a turn-driven block");
    const wake = turns.wake;
    const watches = wake?.watches ?? [];
    const start = this.liveMonotonicNs();
    const generation = (this.wakeGeneration += 1);
    this.wakeFired.clear();
    // Each watch's target, judged now: one refused counts as fired.
    const targets = watches.map(({ path }, i) => {
      try {
        const target = this.watchTarget(path);
        if (target.kind === "routed") {
          this.checkRouted(path);
          // Tried once first, as natively every watch is polled before
          // the wait: a target ready now is a ready input, not a wait.
          if (this.watchRoute?.ready?.(path) === true) return { kind: "ready" as const };
          this.watchRoute?.arm(wakeWatchId(generation, i), path);
        }
        return target;
      } catch {
        return { kind: "refused" as const };
      }
    });
    const deadline = wake?.deadline;
    // The virtual now, under seeded sources (undefined when live). Then
    // the deadline and each `time/after/{ms}` watch (`ms` past now) are
    // time wakes on the virtual clock, kept here rather than waited on as
    // sleeps (spec 16, *Turns Under Determinism*, Under `Seeded`) — at the
    // instants fixed at the idle return, when they are (a hold between
    // left them where they were).
    const virtualStart = this.sources?.peekMonotonicNs();
    const fixed = turns.afters;
    const afters = targets.map((target, i) =>
      virtualStart === undefined || target.kind !== "after"
        ? undefined
        : (fixed?.[i] ?? virtualStart + target.ms * 1_000_000n),
    );
    const timeWakes = [...afters, deadline].filter((at): at is bigint => at !== undefined);
    const earliest =
      virtualStart === undefined || timeWakes.length === 0
        ? undefined
        : timeWakes.reduce((a, b) => (b < a ? b : a));
    /// Whether input watch `i` fired (a time wake is judged by the clock).
    const inputFired = (i: number): boolean => {
      const target = targets[i];
      if (target === undefined || afters[i] !== undefined) return false;
      switch (target.kind) {
        case "refused":
        case "ready":
          return true;
        case "routed":
          return this.wakeFired.has(i);
        case "console":
          return this.consoleReady(target.target);
        case "after":
          // Live: a wait from the idle return, on the Block's live clock
          // (which stands still while it is held).
          return this.liveMonotonicNs() >= start + target.ms * 1_000_000n;
      }
    };
    const inputReady = (): boolean =>
      this.hasEvents() || this.shutdownRequested() || watches.some((_, i) => inputFired(i));
    // Wall time stands in for the virtual span to the earliest time wake:
    // a Seeded idle never spins ahead of its inputs. Live, the deadline is
    // on this host's monotonic scale.
    const span = virtualStart !== undefined && earliest !== undefined ? earliest - virtualStart : undefined;
    // An input already ready wakes the Block at once, advancing nothing.
    const ready = inputReady();
    // The wait is measured from here — after the watches are armed and
    // the ready check, as natively — on the fine `performance.now()`
    // scale; its wall deadline is on the clock both threads share.
    const waitedFrom = performance.now();
    const startWait = sharedClock();
    const wallDeadline =
      span !== undefined
        ? startWait + Number(span > 0n ? span : 0n) / 1e6
        : virtualStart === undefined && deadline !== undefined
          ? startWait + Number(deadline - this.liveMonotonicNs()) / 1e6
          : undefined;
    let timedOut = span !== undefined && span <= 0n;
    // A `time` breakpoint (spec 16, *Units and breakpoints under
    // determinism*) is a time wake of the runtime's own, read live (one set
    // or deleted meanwhile counts, or no longer does): it only bounds the
    // wait — the clock moves to it only when it is the instant reached, so
    // it never changes what the Block reads — and reached, it holds the
    // Block idle (`HELD_AT_BREAK`), waking no turn.
    const timeBreak = (): bigint | undefined =>
      virtualStart === undefined ? undefined : options.timeBreak?.();
    const breakWall = (at: bigint): number => startWait + Number(at > (virtualStart as bigint) ? at - (virtualStart as bigint) : 0n) / 1e6;
    let atBreak: bigint | undefined;
    this.wakeWatching = targets.some((target) => target.kind === "console");
    if (this.wakeWatching) this.syncWatching();
    let done = false;
    const cancel = (): void => {
      if (done) return;
      done = true;
      // The rest are disarmed.
      targets.forEach((target, i) => {
        if (target.kind === "routed") this.watchRoute?.cancel(wakeWatchId(generation, i));
      });
      this.wakeFired.clear();
      if (this.wakeWatching) {
        this.wakeWatching = false;
        this.syncWatching();
      }
    };
    /// The wakes found, once one fired: the virtual clock moved by the
    /// wait, and the rest disarmed.
    const finish = (): unknown => {
      // The breakpoint's instant, before the clock moves to it (where it
      // stands, a breakpoint is no longer ahead).
      const held = timeBreak();
      // The virtual clock moves by the wait (spec 16, *Clock advances*);
      // the advance rides on the next operation line: to the breakpoint
      // reached, or by the Block's own time wakes.
      if (virtualStart !== undefined && atBreak !== undefined) {
        this.sources?.advanceMonotonicTo(seededIdleUntil(virtualStart, atBreak, 2n ** 63n - 1n, false));
      } else if (virtualStart !== undefined && earliest !== undefined) {
        // A wait that reached its wall deadline is the time wake firing,
        // even when an input ended it at the same moment.
        if (!ready && wallDeadline !== undefined && sharedClock() >= wallDeadline) timedOut = true;
        const waited = timedOut ? 2n ** 63n - 1n : BigInt(Math.round((performance.now() - waitedFrom) * 1e6));
        this.sources?.advanceMonotonicTo(seededIdleUntil(virtualStart, earliest, waited, ready));
      }
      const virtualNow = virtualStart === undefined ? undefined : this.sources?.peekMonotonicNs();
      // The clock reached a `time` breakpoint: the Block's stop hold,
      // idle; what woke with it waits for the release.
      if (held !== undefined && virtualNow !== undefined && virtualNow >= held) {
        cancel();
        return HELD_AT_BREAK;
      }
      const fired = (i: number): boolean => {
        const at = afters[i];
        return at !== undefined ? virtualNow !== undefined && at <= virtualNow : inputFired(i);
      };
      const wakes = {
        mailbox: this.hasEvents(),
        shutdown: this.shutdownRequested(),
        deadline:
          virtualNow !== undefined
            ? deadline !== undefined && deadline <= virtualNow
            : wallDeadline !== undefined && sharedClock() >= wallDeadline,
        watches: watches.filter((_, i) => fired(i)).map(({ tag }) => tag),
      };
      cancel();
      return wakesValue(wakes);
    };
    return {
      poll: (): unknown => {
        if (done) throw new StoreError(status.CONFLICT, "the idle wait has ended");
        // An input ready at this poll wakes the Block before any time wake
        // is judged, as natively an input ready when the wait is polled
        // wins its biased select over a sleep that is also due: the clock
        // then moves by the wall time waited (`finish`), and one past a
        // `time` breakpoint holds the Block there, on both hosts alike.
        if (!ready && !timedOut && !inputReady()) {
          // A `time` breakpoint before the Block's own time wakes is the
          // instant reached when the wait has lasted the span to it, however
          // late this poll comes (past the Block's own wake too). Both are
          // judged at one reading of the clock: read twice, a thread stalled
          // between the reads would find the breakpoint not yet reached and
          // then the deadline past, and wake the Block past its breakpoint.
          const now = sharedClock();
          const at = timeBreak();
          if (options.step === true && earliest !== undefined) {
            // A step reaches the Block's earliest time wake at once, on
            // the virtual clock alone, or a `time` breakpoint before it
            // (spec 16, *Stepping an idle Block*).
            if (at !== undefined && at < earliest) atBreak = at;
            else timedOut = true;
          } else if (at !== undefined && (earliest === undefined || at < earliest) && now >= breakWall(at)) {
            atBreak = at;
          } else if (wallDeadline === undefined || now < wallDeadline) {
            return undefined;
          } else timedOut = true;
        }
        return finish();
      },
      waitMs: (): number | undefined => {
        // No longer than the next instant something falls due.
        const instants: number[] = [];
        if (wallDeadline !== undefined) instants.push(wallDeadline);
        const at = timeBreak();
        if (at !== undefined) instants.push(breakWall(at));
        const now = this.liveMonotonicNs();
        targets.forEach((target, i) => {
          if (target.kind === "after" && afters[i] === undefined) {
            instants.push(sharedClock() + Number(start + target.ms * 1_000_000n - now) / 1e6);
          }
        });
        for (const timer of this.timers.values()) instants.push(timer.deadline);
        for (const watch of this.watches.values()) if (watch.deadline !== undefined) instants.push(watch.deadline);
        const next = instants.length === 0 ? undefined : Math.min(...instants);
        return next === undefined ? undefined : Math.max(1, Math.ceil(next - sharedClock()));
      },
      cancel,
    };
  }

  /// The page's console nudged a caller that waits on it without a
  /// mailbox (an instance, instance.ts): it may nudge again.
  /** @internal */
  consoleNudged(): void {
    this.console.nudged();
  }

  read(path: string): StoreValue | undefined {
    if (!withinIso(path)) throw unwired(path);
    route(path, this.turns !== undefined);
    // A lens node: build it, then the rest of the path in it.
    const rel = path.split("/").slice(1);
    if (this.turns !== undefined) {
      const turned = this.readTurns(path, rel);
      if (turned !== NOT_TURNS) return turned;
    }
    const depth = containerOf(rel);
    if (depth !== undefined) {
      return valueLens(this.read(["iso", ...rel.slice(0, depth)].join("/")), rel.slice(depth));
    }
    if (path === "iso/console" || path.startsWith("iso/console/")) {
      return this.readConsole(path.split("/").slice(2));
    }
    if (path === "iso/stdio/stdin" && this.console.attached) {
      // The console's queue, shared with `console/rx/{max}`.
      return this.console.readLine() ?? undefined;
    }
    const timer = path.match(/^iso\/timers\/([^/]+)$/);
    if (timer !== null) {
      // A pending timer reads as its listing value (read consistency); a
      // fired, cancelled or unknown one, or a non-canonical id, is absent.
      const id = idOf(timer[1] ?? "");
      const armed = id === undefined ? undefined : this.timers.get(id);
      return armed !== undefined && armed.deadline >= this.now() ? ARMED_TIMER : undefined;
    }
    const watch = path.match(/^iso\/watches\/([^/]+)(?:\/(path|tag))?$/);
    if (watch !== null) {
      const id = idOf(watch[1] ?? "");
      const armed = id === undefined ? undefined : this.watches.get(id);
      // Fired (a timed watch past its deadline): gone, as natively.
      if (armed === undefined || (armed.deadline !== undefined && armed.deadline < this.now())) {
        return undefined;
      }
      const node = { path: armed.path, tag: armed.tag } as Record<string, unknown>;
      return (watch[2] === undefined ? node : node[watch[2]]) as StoreValue;
    }
    // The observation path (spec 16): Requests are delivered only in an
    // observation turn.
    if (path === "iso/server/observe") return this.observations?.take();
    if (path === "iso/server/observe/pending") return this.observations?.takeAll() ?? [];
    const cancelled = path.match(/^iso\/server\/cancelled\/([^/]+)$/);
    if (cancelled !== null) {
      // As natively: false while the request is in flight, true once it
      // is answered and for a token no request holds. Only the canonical
      // token names a request (`1`, never `01`); any u64 is a token. One
      // past this host's safe integers names no request it minted.
      const id = u64Of(cancelled[1] ?? "");
      if (id === undefined) {
        throw new StoreError(
          status.INVALID_ARGUMENT,
          `bad response token '${cancelled[1] ?? ""}'`,
        );
      }
      return id > BigInt(Number.MAX_SAFE_INTEGER) || !this.inFlight.has(Number(id));
    }
    // Numeric arguments are arguments: a non-numeric one is malformed
    // regardless of state (the native surface's invalid_argument).
    const argument = path.match(/^iso\/(random\/bytes|time\/after)\/([^/]+)$/);
    if (argument !== null && !/^\d+$/.test(argument[2] ?? "")) {
      throw new StoreError(
        status.INVALID_ARGUMENT,
        argument[1] === "time/after"
          ? "time/after: bad duration"
          : "random/bytes: bad byte count",
      );
    }
    const randomBytes = path.match(/^iso\/random\/bytes\/(\d+)$/);
    if (randomBytes !== null) {
      // Exact whatever its length: a count past the limit, however many
      // digits, is the limit (as natively).
      const n = BigInt(randomBytes[1] ?? "0");
      if (n > BigInt(MAX_RANDOM_BYTES)) {
        throw new StoreError(
          status.RESOURCE_LIMIT,
          "random/bytes limited to 1MiB",
        );
      }
      // A byte string, as natively: its transcript form is an array of
      // numbers, and plain JSON cannot carry it to a guest.
      if (this.sources !== undefined) {
        return Uint8Array.from(this.sources.entropyBytes(Number(n)));
      }
      const bytes = new Uint8Array(Number(n));
      crypto.getRandomValues(bytes);
      return bytes;
    }
    const after = path.match(/^iso\/time\/after\/(\d+)$/);
    if (after !== null) {
      const ms = BigInt(after[1] ?? "0");
      if (ms > MAX_AFTER_MS) {
        throw new StoreError(status.INVALID_ARGUMENT, AFTER_TOO_LONG);
      }
      if (this.sources !== undefined) {
        // Simulation semantics under the virtual clock: the wait
        // completes at once, having advanced virtual time.
        this.sources.advanceAfter(ms);
      } else {
        // Live: really wait, as the native surface does.
        sleepSync(Number(ms));
      }
      // Below MAX_AFTER_MS, so exact as a number.
      return Number(ms);
    }
    const env = path.match(/^iso\/env\/([^/]+)$/);
    if (env !== null) {
      const name = env[1] ?? "";
      return Object.hasOwn(this.env, name) ? this.env[name] : undefined;
    }
    switch (path) {
      // Every section the directory lists reads as a map (spec 04): the
      // values where reading a child has no effect, the native runtime's
      // child descriptions where it would consume an input or park.
      case "iso":
        // `console` is listed where one is attached (spec 09), as
        // natively; it is served to every block either way.
        return this.console.attached ? { ...SECTIONS, console: CONSOLE_SECTION } : { ...SECTIONS };
      case "iso/server":
        return { ...SERVER };
      case "iso/execution":
        return { ...EXECUTION };
      case "iso/execution/budget":
        // Per-host data: this host keeps no call, event or reply budgets
        // and meters no fuel, so its view holds only the scope. (The
        // native view adds calls, events, replies, execution, units.)
        return { scope: "instance" };
      case "iso/capabilities":
        // The granted mount prefixes (the network, when granted).
        return [...this.capabilities];
      case "iso/meta":
        return structuredClone(META);
      case "iso/time":
        return { ...TIME };
      case "iso/random":
        return { ...RANDOM };
      case "iso/log":
        return { ...LOG };
      case "iso/stdio":
        return { ...STDIO };
      case "iso/timers":
        // The pending timers' ids, each describing its cancel.
        return this.timerListing();
      case "iso/watches": {
        // Armed watches by value: each entry reads back beneath it.
        // A timed watch past its deadline has fired (natively it left the
        // table as it posted): unlisted, though a cancel still withdraws
        // its event until the block reads it.
        const listing: Record<string, unknown> = {};
        const now = this.now();
        for (const [id, armed] of this.watches) {
          if (armed.deadline !== undefined && armed.deadline < now) continue;
          listing[String(id)] = { path: armed.path, tag: armed.tag };
        }
        return listing as StoreValue;
      }
      case "iso/shutdown":
        // This host's shutdown is the mailbox's null; it is never
        // requested through the surface, so there is no mode either.
        return { requested: false };
      case "iso/shutdown/requested":
        return false;
      case "iso/server/requests":
        // The built-in queue serves batch mode: drain, then null — the
        // shutdown signal — so the guest exits cleanly when done.
        return this.nextEvent() as StoreValue;
      case "iso/server/requests/pending":
        return this.pendingEvents() as StoreValue;
      case "iso/self": {
        // As natively: id, state, args, and the declared interface once
        // there is one (this host records no last_error).
        const self: Record<string, unknown> = {
          id: this.id,
          args: this.args,
          state: "running",
        };
        if (this.interface !== undefined) self["interface"] = this.interface;
        return self;
      }
      case "iso/self/id":
        return this.id;
      case "iso/self/state":
        return "running";
      case "iso/self/args":
        return this.args;
      case "iso/self/interface":
        return this.interface;
      case "iso/env":
        return this.env;
      case "iso/time/now":
        // Millisecond ISO 8601 UTC with a Z — the format both hosts pin.
        return this.sources?.nowIso() ?? new Date().toISOString();
      case "iso/time/now_unix_ns":
        // Nanoseconds exceed 2^53; RawJson keeps the integer exact.
        return (
          this.sources?.nowUnixNs() ??
          new RawJson((BigInt(Date.now()) * 1000000n).toString())
        );
      case "iso/time/monotonic": {
        if (this.sources !== undefined) return this.sources.monotonicNs();
        const ns = this.liveMonotonicNs();
        return ns <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(ns) : new RawJson(ns.toString());
      }
      case "iso/time/zone":
        return "UTC";
      case "iso/random/uuid":
        return this.sources?.uuid() ?? crypto.randomUUID();
      case "iso/random/int": {
        if (this.sources !== undefined) return this.sources.int();
        // The full signed 64-bit range, as native: eight random bytes,
        // little-endian, as an i64 — RawJson keeps it exact.
        const bytes = new Uint8Array(8);
        crypto.getRandomValues(bytes);
        let word = 0n;
        for (let i = 7; i >= 0; i -= 1) {
          word = (word << 8n) | BigInt(bytes[i] ?? 0);
        }
        return new RawJson(BigInt.asIntN(64, word).toString());
      }
      default:
        // Unknown paths beneath a served section are absent — the store
        // convention, and the native runtime's answer (an unserved
        // section was refused by `route`). The two hosts must agree, or
        // a recording made on one diverges on the other.
        return undefined;
    }
  }

  write(path: string, value: StoreValue): string {
    if (!withinIso(path)) throw unwired(path);
    route(path, this.turns !== undefined);
    if (path === "iso/turn/wake" && this.turns !== undefined) {
      this.setWake(this.turns, value);
      return path;
    }
    const observed = path.match(/^iso\/server\/observe\/responses\/([^/]+)$/);
    if (observed !== null) {
      // An observation token's answer; one the Block was not given in this
      // observation turn is acknowledged and dropped.
      const token = u64Of(observed[1] ?? "");
      if (token === undefined) {
        throw new StoreError(status.INVALID_ARGUMENT, `bad response token '${observed[1] ?? ""}'`);
      }
      if (token <= BigInt(Number.MAX_SAFE_INTEGER)) this.observations?.respond(Number(token), value);
      return path;
    }
    const response = path.match(/^iso\/server\/responses\/([^/]+)$/);
    if (response !== null) {
      // Only the canonical token names a request (`1`, never `01`).
      const id = idOf(response[1] ?? "");
      if (id === undefined) {
        throw new StoreError(
          status.INVALID_ARGUMENT,
          `bad response token '${response[1] ?? ""}'`,
        );
      }
      this.inFlight.delete(id);
      this.responses.set(id, value);
      this.onResponse?.(id, value);
      return path;
    }
    if (path === "iso/console" || path.startsWith("iso/console/")) {
      this.writeConsole(path.split("/").slice(2), value);
      return path;
    }
    const stdio = path.match(/^iso\/stdio\/(stdout|stderr)$/);
    if (stdio !== null && stdio[1] !== undefined) {
      // A string prints as itself, anything else as its canonical JSON —
      // the native host's rendering, so both print the same bytes.
      const text = typeof value === "string" ? value : canonicalText(value);
      if (this.console.attached) {
        // Through the console's output, so lines and `tx` keep their
        // order: stdout parks for room, stderr takes its lane.
        const bytes = encoder.encode(text);
        if (stdio[1] === "stdout") this.console.writeLine(bytes);
        else this.console.writeErr(bytes);
        return path;
      }
      this.onStdio?.(stdio[1], text);
      return path;
    }
    const log = path.match(/^iso\/log\/([^/]+)$/);
    if (log !== null && log[1] !== undefined && LOG_LEVELS.has(log[1])) {
      this.log(log[1], value);
      return path;
    }
    const timer = path.match(/^iso\/timers\/([^/]+)$/);
    if (timer !== null) {
      this.cancelTimer(timer[1] ?? "", value);
      return path;
    }
    const cancel = path.match(/^iso\/watches\/([^/]+)$/);
    if (cancel !== null) {
      // Null cancels a watch (idempotent); only the canonical id names
      // one. Cancel wins until the block reads the event: a routed
      // watch's firing held behind an earlier timer is withdrawn too.
      if (value !== null) {
        throw new StoreError(
          status.INVALID_ARGUMENT,
          "watches accept only Null (cancel)",
        );
      }
      const id = idOf(cancel[1] ?? "");
      if (id !== undefined) {
        if (this.held?.watch === id) this.held = undefined;
        const armed = this.watches.get(id);
        this.watches.delete(id);
        if (armed?.console !== undefined) this.syncWatching();
        else if (armed !== undefined && armed.deadline === undefined) this.watchRoute?.cancel(id);
        this.waitingCancel?.("watch", id);
      }
      return path;
    }
    switch (path) {
      case "iso/watches":
        return this.armWatch(value);
      case "iso/timers":
        return this.armTimer(value);
      case "iso/self/interface":
        this.interface = value;
        return path;
      case "iso/shutdown/complete":
        this.shutdownComplete = value;
        return path;
      default:
        throw new StoreError(
          status.PERMISSION_DENIED,
          `iso path is not writable: ${path}`,
        );
    }
  }
}
