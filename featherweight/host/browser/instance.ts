// Instances with holds (isotope/spec/16-turns-and-checkpoints.md, *Holds*,
// *Controlling turns*, *Checkpoints*): the browser host's smallest model
// of what the native runtime's assemblies and `hold.rs` give the
// management store (manage.ts).
//
// An instance here is one turn-driven Block, driven on the thread that
// holds it (a page's worker, or Node) between that thread's other work:
// each ordinary turn is one synchronous call, and between turns the
// instance yields, so the management side — `paused`, a step, a capture —
// acts only at a boundary, when no turn is in flight. A hold taken from
// outside the instance is therefore established at once. Holds are
// counted: the management hold (`paused`), the Block's stop hold (a
// `stopped` return), each step and capture queued or running, and a held
// fork's unaccepted effects. The instance runs ordinary turns only while
// it holds none; while held its live clock stands still, its wake set is
// disarmed, and its timers and timed watches keep their remaining spans.
// Actions run one at a time, in arrival order.
//
// One Block means no call between two Blocks of an instance, so no serve
// turn is ever owed: a hold never waits on one.

import { createBlockStore, type BlockStore } from "./block-store.ts";
import {
  baseKey,
  captureGlobals,
  CaptureJob,
  capturePages,
  guestIn,
  guestOut,
  GUEST_ISO_FIELDS,
  restoreInto,
  RollbackBase,
  Tracker,
  type BlockPlan,
} from "./checkpoint.ts";
import { watchError } from "./net-grant.ts";
import type { ResumeView } from "./net-resume.ts";
import type { TriedRead } from "./net-store.ts";
import { Observations } from "./observe.ts";
import type { SessionEvent } from "./session.ts";
import type { Archive } from "./archive.ts";
import { itemLink, PAGE_SIZE } from "./archive.ts";
import type { ConsoleSide } from "./console.ts";
import { HELD_AT_BREAK, type IdleWait } from "./iso-store.ts";
import { exactInteger } from "./iso-store.ts";
import type { Mount } from "./meta-lens.ts";
import {
  canonicalText,
  instantiate,
  status,
  StoreError,
  type Guest,
  type HostStore,
  type StoreValue,
} from "./structfs-host.ts";
import {
  checkReplayKey,
  FINISHED,
  IDLE,
  manifestArena,
  manifestCaches,
  manifestReplayKey,
  parseWakeSet,
  ReplayKeyMismatch,
  RUNNING,
  STOPPED,
  budgetOf,
  budgetsEqual,
  budgetValue,
  resolveUnit,
  restOf,
  sameUnits,
  stampReader,
  TIME_UNIT,
  unitIndex,
  TurnDriver,
  turnDeclaration,
  Turns,
  unitDeclaration,
  UnitsMismatch,
  woke,
  type TurnBudget,
  type TurnGuest,
  type TurnSpec,
} from "./turns.ts";
import { stampValue, u64Of, type Stamp } from "./stamp.ts";
import { kindOf, type UnitPoint } from "./transcript.ts";
import { breakpointRequest, Breakpoints, counterAt, type Breakpoint, type Counters } from "./breakpoint.ts";
import { moduleExports, PIN_GLOBAL, type ModuleShape } from "./wasm-module.ts";

/// A step's `woke` on an idle Block (spec 16, *Stepping an idle Block*):
/// `{"reason": "step"}` with the wakes found due, when any is (`undefined`
/// otherwise: the plain step reason).
function stepWokeOf(found: unknown): unknown {
  if (typeof found !== "object" || found === null) return undefined;
  const wakes = found as Record<string, unknown>;
  const watches = wakes["watches"];
  const fired =
    wakes["mailbox"] === true ||
    wakes["shutdown"] === true ||
    wakes["deadline"] === true ||
    (Array.isArray(watches) && watches.length > 0);
  return fired ? { ...wakes, reason: "step" } : undefined;
}

/** A Block's turn status, as `<inst>/blocks/<b>/turn` reads it (`failed` only reads: a failed run is
 * `finished` with an `error`). */
export type BlockStatus = "created" | "running" | "idle" | "stopped" | "finished" | "failed";

/** How an instance's time and entropy run (spec 12). */
export type Determinism = { mode: "live" } | { mode: "seeded"; seed: number };

/**
 * The network a management store's instances are granted (spec 15), as
 * natively fw's instanced `$net` import: each Block its own view, wrapped
 * in a `ResumeView`, so a checkpoint holds its handles (`providers`) and
 * a restore reconciles them (spec 16, *Restoring*, 4). `instanceNetwork`
 * makes one of a `BrowserNetwork`.
 */
export interface InstanceNetwork {
  /**
   * The import name a definition wires to reach it: `net` by default
   * (`"imports": {"net": …}`, `"c:/services/network -> $net"`).
   */
  import?: string;
  /** A fresh view for the Block whose transcript key is `key`. */
  view(key: string): ResumeView;
  /**
   * The Block stopped: its view is released (its listeners close, its
   * connections reset). Without it, the view is released.
   */
  drop?(key: string): void;
}

/// The profile a network provider's checkpoint state names (spec 15).
const NETWORK_PROFILE = "structfs.network";

/// A network provider's checkpoint state, as fw's `$net` writes it
/// (featherweight/src/network.rs `NetView`): `{profile:
/// "structfs.network", state}` — the view's own state; anything else is
/// `invalid_argument`.
function networkState(value: StoreValue): StoreValue {
  const map = value as Record<string, StoreValue> | null;
  if (
    map === null ||
    typeof map !== "object" ||
    Array.isArray(map) ||
    Object.keys(map).length !== 2 ||
    map["profile"] !== NETWORK_PROFILE ||
    !Object.hasOwn(map, "state")
  ) {
    throw new StoreError(
      status.INVALID_ARGUMENT,
      `a network provider's checkpoint state is {profile: "${NETWORK_PROFILE}", state}`,
      { kind: "invalid_argument" },
    );
  }
  return map["state"] as StoreValue;
}

/// A Block's network view, wired at `prefix`.
interface NetworkWire {
  prefix: string;
  view: ResumeView;
  drop: () => void;
}

/// What an instance is made of.
export interface InstanceOptions {
  /// The handle id (`instances/outstanding/<id>`).
  id: number;
  /// The assembly's name and its one Block's: its transcript key is
  /// `<assembly>/<block>`, with `#n` for the nth instance of that key in
  /// one management store (as natively).
  assembly: string;
  block: string;
  key: string;
  /// The fully resolved definition a checkpoint holds.
  definition: Record<string, unknown>;
  /// The module's bytes, its blob's name, and the module compiled from
  /// them (compiled once per artifact; manage.ts caches it).
  artifact: Uint8Array;
  artifactName: string;
  module: WebAssembly.Module;
  /// The module's shape (wasm-module.ts), read once per artifact.
  shape: ModuleShape;
  /// Whether `module` is the artifact rewritten to pin its memory in
  /// observation turns (wasm-module.ts `pinnable`): its pin global is then
  /// the host's.
  pinned?: boolean;
  args?: string[];
  env?: Record<string, string>;
  /// Host stores wired into the Block's namespace (its imports).
  mounts?: Mount[];
  /// Its network view and where it is wired (a resumable mount).
  network?: { prefix: string; view: ResumeView; drop?: () => void };
  determinism: Determinism;
  /// Keep a transcript of the run (spec 12): a checkpoint then holds the
  /// Block's `cursor`.
  record?: boolean;
  /// With `record`: each recorded line once final, `fw --record`'s format.
  transcriptSink?: (line: string) => void;
  /// A restore that continues in replay from the checkpoint's cursor.
  replay?: string;
  /// With `replay`: where the replay ends and the Block hands off (spec
  /// 16, *Restoring*, `until`): an operation horizon, or a point in a unit.
  until?: { operations: number } | UnitPoint;
  /// The page's console (console.ts); none by default.
  console?: ConsoleSide;
  /// A restore: the Block's captured state, the replay key its checkpoint
  /// recorded, and the archive its pages come from.
  restore?: { plan: BlockPlan; replayKey: string | undefined; archive: Archive };
  /// Restore held: the management hold is taken from the start.
  held?: boolean;
  /// A held fork's effects not yet accepted.
  unaccepted?: Set<string>;
  accepted?: Set<string>;
  /// Told of every stdout/stderr line and log the Block writes.
  onStdio?: (stream: string, text: string) => void;
  onLog?: (level: string, value: unknown) => void;
  /// The page store in-place observations roll back from (spec 16): the
  /// management store's archive.
  archive?: Archive;
  /// The session log's witness (spec 12): every boundary operation and
  /// turn line, under the Block's key.
  session?: (event: SessionEvent) => void;
  /// The observation log's witness (spec 16, *A separate witness*): every
  /// operation of the Block's observation turns.
  onObservation?: (event: SessionEvent) => void;
}

/// An action serialized on the instance: a capture or a step, each holding
/// its own hold until it ends.
interface Action {
  run(): Promise<void>;
  fail(error: unknown): void;
}

/// A step's turn failed (it trapped): the Block fails with `error`.
class TurnFailed extends Error {
  readonly error: unknown;

  constructor(error: unknown) {
    super(error instanceof Error ? error.message : String(error));
    this.error = error;
  }
}

/// What a capture asks of the instance (manage.ts mints the checkpoint).
export interface CaptureRequest {
  archive: Archive;
  label?: string;
  /// The id a capture requested from inside the instance reserved.
  id?: number;
}

const conflict = (message: string): StoreError => new StoreError(status.CONFLICT, message, { kind: "conflict" });

/// A server-protocol response, as a store answer: a read's value (absent
/// when not present), a write's path, or the error it carries.
function answerOf(op: string, path: string, response: unknown): StoreValue | undefined {
  const map = (response ?? {}) as Record<string, unknown>;
  if (map["result"] === "error") {
    const error = (map["error"] ?? {}) as Record<string, unknown>;
    const message = typeof error["message"] === "string" ? error["message"] : canonicalText(map["error"]);
    throw new StoreError(status.OTHER, message);
  }
  if (op === "write") return typeof map["path"] === "string" ? map["path"] : path;
  return map["present"] === false ? undefined : (map["value"] as StoreValue);
}

/// How the instance yields between turns: never through `setTimeout`,
/// which a browser clamps to 4 ms once nested (so a Block of 1 ms turns
/// would run a fifth of the time). `scheduler.postTask` where the host has
/// it, then `setImmediate` (Node), then a `MessageChannel` message.
export type YieldKind = "postTask" | "setImmediate" | "message";

interface PostTaskScheduler {
  postTask(callback: () => void): Promise<unknown>;
}

/// The mechanism this host yields through.
export function yieldKind(): YieldKind {
  const scheduler = (globalThis as { scheduler?: Partial<PostTaskScheduler> }).scheduler;
  if (typeof scheduler?.postTask === "function") return "postTask";
  if (typeof (globalThis as { setImmediate?: unknown }).setImmediate === "function") return "setImmediate";
  return "message";
}

/// The channel `message` yields use, made on first use.
let channel: { post(): Promise<void> } | undefined;

function messageChannel(): { post(): Promise<void> } {
  const ports = new MessageChannel();
  const waiting: (() => void)[] = [];
  (ports.port1 as unknown as { onmessage: () => void }).onmessage = () => {
    waiting.shift()?.();
    if (waiting.length === 0) {
      // Closed once nothing waits: an open port would keep a host (Node)
      // alive for good.
      ports.port1.close();
      channel = undefined;
    }
  };
  return {
    post: () =>
      new Promise((resolve) => {
        waiting.push(resolve);
        ports.port2.postMessage(null);
      }),
  };
}

/// Yield to the host's other tasks once, through `kind`.
export function yieldVia(kind: YieldKind): Promise<void> {
  switch (kind) {
    case "postTask":
      return (globalThis as unknown as { scheduler: PostTaskScheduler }).scheduler.postTask(() => {}).then(() => {});
    case "setImmediate":
      return new Promise((resolve) => (globalThis as unknown as { setImmediate(f: () => void): void }).setImmediate(resolve));
    case "message":
      channel ??= messageChannel();
      return channel.post();
  }
}

/// Wait for the next task: the instance yields between turns.
export const nextTask = (): Promise<void> => yieldVia(yieldKind());

/// Keep the host alive while an instance lives: its release. An idle,
/// held or stopped instance waits on a promise and maybe no timer, which
/// would not keep Node's event loop alive, so a script whose only work is
/// a live instance would exit under it. A live instance keeps its host
/// alive, as a native `fw run` keeps its process: one interval that never
/// fires (its longest delay), cleared when the run ends — at its finish or
/// failure, or when it is released (`ManagementStore.close()`, or Null
/// written to its handle). Harmless in a page, which lives anyway.
export function keepAlive(): () => void {
  const interval = setInterval(() => {}, 2 ** 31 - 1);
  return () => clearInterval(interval);
}

export class Instance {
  readonly id: number;
  readonly assembly: string;
  readonly block: string;
  readonly key: string;
  readonly definition: Record<string, unknown>;
  readonly artifact: Uint8Array;
  readonly artifactName: string;
  readonly determinism: Determinism;
  readonly shape: ModuleShape;
  /// The linear memory the manifest declares at most (`memory.max`,
  /// bytes), if it declares one.
  readonly memoryMax: number | undefined;
  readonly spec: TurnSpec;
  readonly replayKey: string | undefined;
  private readonly guest: Guest;
  readonly built: BlockStore;
  private readonly turns: Turns;
  private readonly driver: TurnDriver;
  private tracker = new Tracker();

  /// The Block's turn status and counters.
  status: BlockStatus = "created";
  private stamp: Stamp | undefined;
  /// The Block's stamp now, read from its counters.
  private readonly readStamp: () => Stamp | undefined;

  // Breakpoints (spec 16, *Breakpoints*).
  private breakpoints = new Breakpoints();
  /// A live turn of the Block is in flight (its trim decided): a
  /// breakpoint written now — only the Block itself can, from inside it —
  /// takes effect when the turn returns.
  private turning = false;
  /// The `time` counter where the turn in flight began.
  private turnTime: bigint | undefined;
  /// The rest an ordinary turn a breakpoint trimmed and stopped owes: its
  /// untrimmed targets and the counters it began at (spec 16, *The rest of
  /// the trimmed turn*). It runs as the next ordinary turn, less what
  /// steps spent meanwhile; an idle return ends it.
  private owed: { targets: TurnBudget; from: Stamp | undefined } | undefined;
  /// Whether the Block replayed at the last boundary: its breakpoints wait
  /// for its handoff.
  private replayedLast = false;
  /// The instance's state as its handle reads it, and its exit code.
  state: "created" | "running" | "stopped" | "failed" = "created";
  code = 0;
  error: unknown;

  // Holds (spec 16, *Holds*).
  private paused: "released" | "pending" | "taken" = "released";
  private stopHold = false;
  private readonly actions: Action[] = [];
  private acting = 0;
  private readonly unaccepted: Set<string>;
  readonly accepted: Set<string>;
  private shutDown = false;
  private immediate = false;
  /// Whether the instance was held when its shutdown was asked for: then
  /// it ends without another turn.
  private heldAtShutdown = false;
  /// Requested from inside the instance during a turn: applied once the
  /// turn returns, in the order written.
  private readonly deferred: (() => void)[] = [];
  /// A step requested from inside, not yet run (`turn.step`), or how the
  /// last such one failed.
  private stepPending = false;
  private stepFailed: string | undefined;
  /// A restored Block's arms, re-armed when it goes live — its mounts
  /// reconciled first.
  private pendingLive: (() => void) | undefined;
  /// Restored held: it goes live only once its last hold is released (one
  /// restored running goes live unless its management hold is taken).
  private readonly restoredHeld: boolean;
  private readonly network: NetworkWire | undefined;
  private readonly netWatches: Map<number, AbortController>;

  // Observation (spec 16, *Observation*).
  /// The Block's observation Requests.
  readonly observations: Observations;
  /// Its declared observation arena, in bytes (empty without one).
  private readonly arena: [number, number];
  /// Its declared caches (spec 16, *Declared caches*), as `turn` reads them.
  private readonly caches: { first: number; pages: number }[];
  /// The global that pins its memory in an observation turn
  /// (wasm-module.ts `pinnable`); none for a module that never grows it.
  private readonly pin: WebAssembly.Global | undefined;
  private readonly archive: Archive | undefined;
  /// This boundary's batch of observations was served: what is posted
  /// from now on waits for the next one, unless the Block waits here
  /// anyway (idle with no wake due, or held).
  private observed = false;
  private idle: IdleWait | undefined;
  /// How many idle waits the instance has begun: one per idle return,
  /// plus one each time a hold made a wait begin afresh. An observation
  /// served while idle resumes the wait, never begins another.
  idleWaitsBegun = 0;
  /// How many batches of observations were served while the Block idled
  /// with no wake due (its wait resumed after each).
  idleBatchesServed = 0;
  private wakeUp: (() => void) | undefined;
  /// Signalled while the drive loop was not waiting: its next wait ends at
  /// once (no wakeup is lost). Belt and braces today: every path back to a
  /// wait looks again first (the idle wait's `poll`, the held state, the
  /// actions), so a signal it missed would be seen anyway. It keeps that so
  /// if a path ever waits without looking; a stale one costs one extra
  /// pass of the loop, never a turn (`woke` comes only from a wake found).
  private signalled = false;
  private readonly waiters = new Map<number, { op: string; path: string; resolve: (v: unknown) => void; reject: (e: unknown) => void }>();
  private readonly ended: Promise<void>;
  private ending!: () => void;
  private started = false;
  /// Held from the start until the run ends (`keepAlive`).
  private alive: (() => void) | undefined;

  private constructor(
    options: InstanceOptions,
    guest: Guest,
    built: BlockStore,
    spec: TurnSpec,
    turns: Turns,
    netWatches: Map<number, AbortController>,
    observations: Observations,
    stamp: () => Stamp | undefined,
  ) {
    this.readStamp = stamp;
    this.id = options.id;
    this.restoredHeld = options.held === true;
    this.netWatches = netWatches;
    this.observations = observations;
    observations.onPosted = () => this.signal();
    // The pin is the host's only where it rewrote the module.
    const pin = options.pinned === true ? (guest.exports as unknown as Record<string, unknown>)[PIN_GLOBAL] : undefined;
    this.pin = pin instanceof WebAssembly.Global ? pin : undefined;
    this.archive = options.archive;
    const network = options.network;
    this.network =
      network === undefined
        ? undefined
        : { prefix: network.prefix, view: network.view, drop: network.drop ?? (() => network.view.release()) };
    this.assembly = options.assembly;
    this.block = options.block;
    this.key = options.key;
    this.definition = options.definition;
    this.artifact = options.artifact;
    this.artifactName = options.artifactName;
    this.determinism = options.determinism;
    this.shape = options.shape;
    this.guest = guest;
    this.built = built;
    this.spec = spec;
    this.turns = turns;
    const manifest = guest.manifest();
    this.replayKey = manifestReplayKey(manifest);
    this.arena = manifestArena(manifest) ?? [0, 0];
    this.caches = manifestCaches(manifest, guest.manifestText());
    const max = (manifest.memory as { max?: unknown } | undefined)?.max;
    this.memoryMax = typeof max === "number" ? max : undefined;
    this.unaccepted = new Set(options.unaccepted ?? []);
    this.accepted = new Set(options.accepted ?? []);
    if (options.held === true) this.paused = "taken";
    this.ended = new Promise((resolve) => {
      this.ending = resolve;
    });
    const turnGuest: TurnGuest = { turn: (budget) => guest.turn(budget), stamp };
    if (guest.turnLimit !== undefined) turnGuest.turnLimit = (unit, n) => guest.turnLimit?.(unit, n);
    const drive: ConstructorParameters<typeof TurnDriver>[0] = {
      guest: turnGuest,
      spec,
      turns,
      recording: built.recording,
      replaying: built.replaying,
      idleWait: () => {
        throw new Error("an instance waits between turns");
      },
      idleReturned: () => built.iso.fixWake(),
      cancelled: () => this.immediate,
      clock: () => built.sources?.peekMonotonicNs(),
      advanceClockTo: (at) => built.sources?.advanceMonotonicTo(at),
      // Breakpoints (spec 16, *Breakpoints*): a live ordinary turn (a step
      // included) is trimmed toward the nearest one in each unit, and the
      // rest a trimmed turn owes runs as the next ordinary turn.
      trim: (targets, before) => this.trim(targets, before),
      rest: (now) => this.takeRest(now),
      // A restore's `until` landed in a unit: seeded sources are
      // fast-forwarded past what the replay drew, before the clock moves
      // into an idle stretch.
      landed: () => this.forward(),
    };
    const session = options.session;
    if (session !== undefined) drive.witness = (event) => session({ block: options.key, ...event });
    this.driver = new TurnDriver(drive);
  }

  /// Instantiate an instance's Block (restored from `options.plan` when
  /// given), not yet started: `start` runs it.
  static async create(options: InstanceOptions): Promise<Instance> {
    let target: HostStore | undefined;
    const forward: HostStore = {
      read: (path) => (target as HostStore).read(path),
      write: (path, value) => (target as HostStore).write(path, value),
    };
    // A manifest naming no serialization speaks its definition's.
    const blocks = options.definition["blocks"] as Record<string, Record<string, unknown>> | undefined;
    const serialization = blocks?.[options.block]?.["serialization"];
    const guest = await instantiate(options.module, forward, typeof serialization === "string" ? { serialization } : {});
    const manifest = guest.manifest();
    const declared: { text?: string; exports: ReturnType<typeof moduleExports>; initialBytes: number } = {
      exports: moduleExports(options.artifact),
      initialBytes: guest.initialBytes,
    };
    const text = guest.manifestText();
    if (text !== undefined) declared.text = text;
    const spec = turnDeclaration(manifest, guest.exportsTurn, declared);
    if (spec === undefined) {
      throw conflict(
        `block '${options.key}' is run-driven: this host's instances are turn-driven (a run-driven Block holds the thread)`,
      );
    }
    // A restore runs exactly the captured code's replay key and unit
    // declaration (spec 16, *Restoring*, 1), before anything runs.
    const restore = options.restore;
    if (restore !== undefined) {
      const key = manifestReplayKey(manifest);
      if (restore.replayKey !== key) throw new ReplayKeyMismatch(restore.replayKey, key);
      const units = unitDeclaration(spec);
      if (!sameUnits(restore.plan.units, units)) throw new UnitsMismatch(restore.plan.units, units);
    }
    const turns = new Turns(spec.unit);
    let instance: Instance | undefined;
    // The network, wired as a resumable mount that waits on its own paths:
    // a watch's firing is posted to the Block's mailbox and wakes the
    // instance.
    const netWatches = new Map<number, AbortController>();
    const mounts = [...(options.mounts ?? [])];
    const network = options.network;
    if (network !== undefined) {
      const { view } = network;
      const fired = (event: { $watch: number; error?: unknown }): void => {
        netWatches.delete(event.$watch);
        instance?.post(event);
      };
      const store: HostStore & { tryRead(path: string): TriedRead } = {
        read: (path) => view.read(path),
        write: (path, value) => view.write(path, value),
        tryRead: (path) => view.tryRead(path),
      };
      mounts.push({
        prefix: network.prefix,
        store,
        resumable: true,
        // A restore's replayed prefix is shown to the view, which
        // reconciles what it opened when the fork goes live.
        replayed: (rest, replayed) => {
          if (replayed.op === "read") view.observeRead(rest, replayed.found as StoreValue | undefined);
          else view.observeWrite(rest, replayed.data as StoreValue, replayed.written);
        },
        watch: (id, rest, at) => {
          const abort = new AbortController();
          netWatches.set(id, abort);
          view.wait(rest, abort.signal).then(
            (value) => {
              if (abort.signal.aborted) return;
              fired(
                value === undefined
                  ? { $watch: id, error: watchError(new StoreError(status.NOT_FOUND, ""), at) }
                  : { $watch: id },
              );
            },
            (error: unknown) => {
              if (!abort.signal.aborted) fired({ $watch: id, error: watchError(error, at) });
            },
          );
        },
        unwatch: (id) => {
          netWatches.get(id)?.abort();
          netWatches.delete(id);
        },
      });
    }
    const observations = new Observations();
    const stamp = stampReader(spec, guest);
    const config: Parameters<typeof createBlockStore>[0] = {
      block: options.key,
      args: options.args ?? [],
      env: options.env ?? {},
      turns,
      stamp,
      mounts,
      observations,
    };
    if (options.onObservation !== undefined) config.onObservation = options.onObservation;
    if (options.session !== undefined) {
      config.session = options.key;
      config.witness = options.session;
    }
    if (options.determinism.mode === "seeded") {
      config.determinism = { seed: options.determinism.seed, block: options.key };
    }
    if (options.replay !== undefined) {
      config.replay = options.replay;
      if (restore?.plan.cursor !== undefined) config.replayFrom = restore.plan.cursor;
      if (options.until !== undefined) {
        // A restore's `until` (spec 16, *Restoring*): the clock advance
        // its checkpoint held pending is already in the restored clock.
        config.until = options.until;
        const sources = restore?.plan.iso["sources"] as Record<string, unknown> | null | undefined;
        const pending = u64Of(sources?.["advance_ns"]) ?? 0n;
        config.replayCredit = (pending + 999_999n) / 1_000_000n;
      }
    } else if (options.record === true) {
      config.record = true;
      if (options.transcriptSink !== undefined) {
        config.sink = options.transcriptSink;
        config.onSinkError = (error) => instance?.sinkFailed(error);
      }
    }
    if (options.console !== undefined) config.console = options.console;
    if (options.onStdio !== undefined) config.onStdio = options.onStdio;
    if (options.onLog !== undefined) config.onLog = options.onLog;
    config.onResponse = (id, value) => instance?.answered(id, value);
    const built = createBlockStore(config);
    target = built.store;
    checkReplayKey(manifest, built, spec);
    const made = new Instance(options, guest, built, spec, turns, netWatches, observations, stamp);
    instance = made;
    // A sink that failed already (on the compat record, written before
    // the instance existed) fails it at its first boundary.
    const early = built.recording?.sinkError;
    if (early !== undefined) made.sinkFailed(early);
    // A restore that fails here started nothing; its caller releases the
    // network view it made.
    if (restore !== undefined) made.restore(restore.plan, restore.archive);
    return made;
  }

  /// A routed watch fired (a mount waiting on its own paths): its event
  /// reaches the Block's mailbox, and the instance looks again.
  private post(event: { $watch: number; error?: unknown }): void {
    if (this.terminal()) return;
    this.built.iso.post(event);
    this.signal();
  }

  // === Breakpoints (spec 16, *Breakpoints*) ===

  /// The `time` counter now: the Block's virtual clock, peeked (undefined
  /// when time is live).
  private time(): bigint | undefined {
    return this.built.sources?.peekMonotonicNs();
  }

  /// Where the Block stands for its breakpoints: its counters as reported
  /// at its last boundary, and its clock (`time`: where the turn in flight
  /// began, while one is).
  private counters(boundary = false): Counters {
    return {
      stamp: this.stamp,
      primary: this.spec.unit,
      time: boundary && this.turning ? this.turnTime : this.time(),
    };
  }

  /// Before a live ordinary turn (a step included), from `before`: what
  /// was written takes effect (missed when passed), and the turn is
  /// trimmed toward the nearest breakpoint in force in each unit — the
  /// primary's lowers its budget, another declared unit's is a limit. The
  /// turn is in flight from here: a breakpoint written after this waits
  /// for its boundary.
  private trim(targets: TurnBudget, before: Stamp | undefined): TurnBudget {
    if (before !== undefined) this.stamp = before;
    const now = this.counters();
    this.breakpoints.takeEffect(now);
    const trimmed: TurnBudget = { budget: targets.budget, limits: { ...targets.limits } };
    for (const [unit, distance] of this.breakpoints.nearest(now)) {
      if (unit === this.spec.unit) {
        if (distance < trimmed.budget) trimmed.budget = distance;
      } else if (unitIndex(this.spec, unit) !== undefined) {
        const limit = trimmed.limits[unit];
        trimmed.limits[unit] = limit === undefined || distance < limit ? distance : limit;
      }
    }
    this.turnTime = now.time;
    this.turning = true;
    return trimmed;
  }

  /// The rest a trimmed turn owes, by the counters `now`, taken: the next
  /// ordinary turn's targets.
  private takeRest(now: Stamp | undefined): TurnBudget | undefined {
    const owed = this.owed;
    this.owed = undefined;
    return this.restOwed(owed, now);
  }

  private restOwed(owed: Instance["owed"], now: Stamp | undefined): TurnBudget | undefined {
    if (owed === undefined || owed.from === undefined || now === undefined) return undefined;
    return restOf(owed.targets, owed.from, now, this.spec.unit);
  }

  /// After a live ordinary turn that returned `result` and left the Block
  /// at its stamp: every breakpoint in force it reached is hit (dropped
  /// when the run is over), and what was written meanwhile takes effect.
  /// The status the result leaves is reported with the stamp, before any
  /// stop hold is taken. Answers whether any was hit.
  private evaluate(result: number): boolean {
    this.turning = false;
    const hit = this.breakpoints.evaluate(this.counters(), result === FINISHED);
    if (result === RUNNING) this.status = hit ? "stopped" : "running";
    else if (result === IDLE) this.status = "idle";
    else if (result === STOPPED) this.status = "stopped";
    return hit;
  }

  /// At a boundary the Block reached without an evaluation (a replayed
  /// turn, a handoff): what was written takes effect there.
  private settle(): void {
    this.turning = false;
    if (!this.driver.replayingNow()) this.breakpoints.takeEffect(this.counters());
  }

  /// The instant of the nearest `time` breakpoint in force, on the Block's
  /// `iso/time/monotonic` scale: a time wake of the runtime's own for its
  /// idle wait.
  private timeBreak(): bigint | undefined {
    const now = this.counters();
    const distance = this.breakpoints.nearest(now).get(TIME_UNIT);
    return distance === undefined || now.time === undefined ? undefined : now.time + distance;
  }

  /// `write <inst>/blocks/<b>/breakpoints {"unit"?: u, "at": n}`: mint a
  /// breakpoint; its id. It takes effect at the Block's next boundary — at
  /// once when no turn of it is in flight and it does not replay. A unit
  /// the Block does not declare is `invalid_argument`; `time` under
  /// `Live`, an `at` its counter had already reached at its last boundary,
  /// and a finished Block are `conflict`. No hold is taken, so it is
  /// answered at once, from inside the instance too.
  setBreakpoint(value: StoreValue): bigint {
    const { unit, at } = breakpointRequest(value);
    const refused = (why: string): StoreError => conflict(`cannot set a breakpoint on block '${this.key}': ${why}`);
    const named = resolveUnit(this.spec, unit, true) ?? this.spec.unit;
    if (named === TIME_UNIT && this.determinism.mode === "live") throw refused("the time unit needs a virtual clock");
    if (this.status === "finished" || this.terminal()) throw refused("it has finished");
    // Already passed means at its last boundary: a turn in flight is
    // judged where it began.
    const now = this.counters(true);
    const counter = counterAt(now, named) ?? (this.status === "created" ? 0n : undefined);
    if (counter === undefined) throw refused(`it exports no counter in ${named}`);
    if (at <= counter) {
      throw refused(`${named} ${at} is already passed: the block's counter in ${named} is ${counter}`);
    }
    const id = this.breakpoints.add({ unit: named, at });
    if (!this.turning && !this.driver.replayingNow()) this.breakpoints.takeEffect(now);
    // An idle wait keeps its time wakes: one in `time` joins them.
    if (named === TIME_UNIT) this.signal();
    return id;
  }

  /// `blocks/<b>/breakpoints`: the ids of the Block's breakpoints.
  breakpointIds(): bigint[] {
    return this.breakpoints.ids();
  }

  /// `blocks/<b>/breakpoints/<id>`: `{unit, at}`.
  breakpoint(id: bigint): Breakpoint | undefined {
    return this.breakpoints.get(id);
  }

  /// Delete breakpoint `id` (undefined: every one); false when it is gone.
  /// An idle wait that kept a `time` one among its time wakes looks again,
  /// and never wakes for one gone.
  deleteBreakpoint(id: bigint | undefined): boolean {
    let timed: boolean;
    if (id === undefined) {
      timed = this.breakpoints.ids().some((each) => this.breakpoints.get(each)?.unit === TIME_UNIT);
      this.breakpoints.clear();
    } else {
      const breakpoint = this.breakpoints.get(id);
      if (breakpoint === undefined) return false;
      timed = breakpoint.unit === TIME_UNIT;
      this.breakpoints.delete(id);
    }
    if (timed) this.signal();
    return true;
  }

  /// Whether the instance was held when last looked at.
  private wasHeld = false;

  /// Look at the holds: the last one released releases the Block, and its
  /// breakpoints' `hit` and `missed` go (spec 16, *Breakpoints*).
  private noteHolds(): void {
    const held = this.held();
    if (this.wasHeld && !held) this.breakpoints.released();
    this.wasHeld = held;
  }

  // === Restoring ===

  /// Apply a checkpoint's state before the first turn (spec 16,
  /// *Restoring*, 2 and 3).
  private restore(plan: BlockPlan, archive: Archive): void {
    // Only the module's own mutable globals are set: a checkpoint naming
    // any other (the host's pin among them) is refused, as natively ("the
    // restored module exports no global …").
    const exported = this.guest.globals();
    const own = new Map<string, WebAssembly.Global>();
    for (const { name } of this.shape.globals) {
      const global = exported.get(name);
      if (global !== undefined) own.set(name, global);
    }
    restoreInto(this.guest.exports.memory, own, plan, archive);
    // The restore's own writes are the image: nothing is dirty.
    this.guest.takeHostWritten();
    this.tracker = Tracker.restored(plan.size, plan.pages);
    const arms = this.built.iso.restore(plan.iso);
    this.built.namespace.restoreEffects(plan.effects);
    // Each resumable mount takes back its state now (its ids known before
    // the Block's first operation), and reconciles when the Block goes
    // live; a state no mount of the restored namespace takes is refused.
    const network = this.network;
    for (const [prefix, state] of Object.entries(plan.providers)) {
      if (network?.prefix !== prefix) {
        throw conflict(
          `the checkpoint holds the state of the resumable mount '${prefix}', which the restored namespace does not wire`,
        );
      }
      network.view.import(networkState(guestIn(state as StoreValue)));
    }
    if (plan.wake !== undefined) {
      try {
        this.turns.wake = parseWake(plan.wake);
      } catch {
        this.turns.wake = undefined;
      }
      if (plan.wakeAfter !== undefined) this.turns.afters = plan.wakeAfter;
    }
    this.stamp = plan.stamp;
    this.driver.count = plan.turns;
    switch (plan.status) {
      case "idle":
        this.status = "idle";
        this.driver.state = { kind: "idle" };
        break;
      case "stopped":
        this.status = "stopped";
        this.driver.state = { kind: "stopped", held: false };
        // Captured stopped: its stop hold is taken now (a replayed Block
        // takes none).
        if (this.built.replaying === undefined) this.stopHold = true;
        // Stopped at a breakpoint that trimmed its turn: the rest it owes
        // runs at the release, as the original's does.
        if (plan.remainder !== undefined) this.owed = { targets: plan.remainder, from: plan.stamp };
        break;
      default: {
        this.status = "running";
        const state: { kind: "running"; remainder?: TurnBudget; restored: true } = { kind: "running", restored: true };
        if (plan.remainder !== undefined) state.remainder = plan.remainder;
        this.driver.state = state;
      }
    }
    // Its breakpoints, under the same ids: in force at once, or at its
    // handoff when it replays; captured stopped at one (`hit`), it holds its
    // stop hold from its instantiation.
    if (plan.breakpoints !== undefined) {
      const replays = this.built.replaying !== undefined;
      const restored = Breakpoints.restored(plan.breakpoints, replays);
      if (restored !== undefined) {
        this.breakpoints = restored;
        if (restored.isHit() && !replays) this.stopHold = true;
      }
    }
    // When it goes live: its mounts reconcile (spec 15: connections reset,
    // listeners re-bound at the ports it saw, or lost), then its unread
    // events, timers and watches are armed.
    // Under `until`, what the replayed prefix arms, cancels and reads
    // changes them: they are the prefix's when it hands off, and a mount
    // it first used there reconciles too.
    this.restoredCursor = plan.cursor;
    const prefix = this.built.prefixArms;
    prefix?.seed(arms);
    // Its ids are taken at once: a timer or watch armed before it goes
    // live (in a step) numbers past them.
    this.built.iso.reserveIds(arms.nextTimer ?? 0, arms.nextWatch ?? 0);
    // What it holds but has not armed yet counts as armed in a capture
    // (spec 16, *What a checkpoint holds*): the restored arms, or the
    // replayed prefix's once it replays.
    this.waiting = prefix ?? arms;
    // A cancel written before it goes live (in a step) withdraws one of
    // them, with its unread event, as it would withdraw it armed.
    this.built.iso.waitingCancel = (kind, id) => {
      const waiting = this.waiting;
      if (this.pendingLive === undefined || waiting === undefined) return;
      if (kind === "timer") (waiting.timers as Map<number, unknown> | undefined)?.delete(id);
      else (waiting.watches as Map<number, unknown>).delete(id);
      const unread = waiting.unread as { entry: Record<string, unknown> }[];
      const at = unread.findIndex(({ entry }) => Number(entry[kind]) === id);
      if (at >= 0) unread.splice(at, 1);
    };
    const reconciled = Object.keys(plan.providers).length > 0 || prefix !== undefined ? network : undefined;
    this.pendingLive = () => {
      reconciled?.view.resume();
      if (prefix === undefined) {
        this.built.iso.goLive(arms);
        return;
      }
      const live: Parameters<typeof this.built.iso.goLive>[0] = {
        watches: prefix.watches,
        timers: prefix.timers,
        nextWatch: prefix.nextWatch,
        nextTimer: prefix.nextTimer,
        unread: prefix.unread,
      };
      if (prefix.consoleMode === "raw") live.ttyMode = "raw";
      this.built.iso.goLive(live);
    };
  }

  /// The replay of a restore's `until` handed off (spec 16, *Restoring*):
  /// seeded sources fast-forwarded past what it drew (once), the wake set
  /// the prefix left in force, the ids it minted reserved, its time wakes
  /// fixed again after an idle return, and — landed at a boundary — its
  /// place in the transcript kept as the cursor a checkpoint here holds.
  private forwarded = false;
  private landedCursor: number | undefined;
  /// Breakpoints written while a held fork replayed take effect when it
  /// goes live.
  private settleAtLive = false;
  /// The arms a restored Block waits to arm when it goes live.
  private waiting:
    | {
        watches: ReadonlyMap<number, { path: string; tag: unknown }>;
        timers?: ReadonlyMap<number, { ms: bigint; tag: unknown }>;
        nextWatch?: number;
        nextTimer?: number;
        unread: { entry: Record<string, unknown> }[];
      }
    | undefined;
  private restoredCursor: number | undefined;

  private forward(): void {
    const replaying = this.built.replaying;
    if (this.forwarded || replaying === undefined) return;
    this.forwarded = true;
    const profile = replaying.forwardSince();
    this.built.sources?.fastForward(profile.entropyWords, profile.clockTicks);
    // The first replayed line carried the checkpoint's pending advance:
    // no later line carries it again.
    if (replaying.consumedOperations() > (this.restoredCursor ?? 0)) {
      this.built.sources?.takeUnrecordedNs();
    }
    const prefix = this.built.prefixArms;
    if (prefix !== undefined) {
      if (prefix.wake !== undefined) {
        try {
          this.turns.wake = prefix.wake === null ? undefined : parseWakeSet(prefix.wake as StoreValue);
        } catch {
          this.turns.wake = undefined;
        }
      }
      this.built.iso.reserveIds(prefix.nextTimer, prefix.nextWatch);
    }
    if (this.driver.state.kind === "idle") this.built.iso.fixWake();
    const split = this.driver.state.kind === "running" && this.driver.state.remainder !== undefined;
    this.landedCursor = split ? undefined : replaying.consumedOperations();
  }

  /// Whether a restored Block may go live now (spec 16, *Restoring*, 4):
  /// a fork restored held once its last hold is released; one restored
  /// running unless its management hold is taken (a stop hold does not
  /// keep it from going live), as natively.
  private mayGoLive(): boolean {
    if (this.restoredHeld) return !this.held();
    return this.paused === "released";
  }

  // === Running ===

  /// Start driving the Block (once).
  start(): void {
    if (this.started) return;
    this.started = true;
    this.state = "running";
    this.alive = keepAlive();
    // A restore's `until` hands off once, even at its very cursor (an
    // `until` there replays nothing, and still lands).
    this.replayedLast = this.driver.replayingNow() || this.built.prefixArms !== undefined;
    void this.drive();
  }

  /// Whether the instance holds any hold.
  held(): boolean {
    if (this.shutDown) return false;
    return this.paused === "taken" || this.stopHold || this.actions.length > 0 || this.acting > 0 || this.unaccepted.size > 0;
  }

  /// Wake the drive loop (something changed); one not waiting now ends its
  /// next wait at once.
  private signal(): void {
    const wake = this.wakeUp;
    this.wakeUp = undefined;
    if (wake === undefined) {
      this.signalled = true;
      return;
    }
    wake();
  }

  /// The transcript sink threw (its first error, inside the operation that
  /// recorded a line): the operation and the recording stand; the instance
  /// fails at its next boundary, its error naming the sink.
  private sinkFault: StoreError | undefined;

  sinkFailed(error: unknown): void {
    if (this.sinkFault !== undefined) return;
    const why = error instanceof Error ? error.message : String(error);
    this.sinkFault = new StoreError(
      status.OTHER,
      `block '${this.key}': its transcript sink (ManagementOptions.transcriptSink) failed: ${why}`,
      { kind: "other" },
    );
    this.signal();
  }

  /// The Block's console changed while it waits on it (the page's nudge:
  /// `ManagementOptions.console`'s `wake`): the console may nudge again,
  /// and the instance looks.
  consoleChanged(): void {
    if (this.terminal()) return;
    this.built.iso.consoleNudged();
    this.signal();
  }

  /// Wait until signalled, or `ms` passes.
  private changed(ms?: number): Promise<void> {
    if (this.signalled) {
      this.signalled = false;
      return Promise.resolve();
    }
    return new Promise((resolve) => {
      const timer = ms === undefined ? undefined : setTimeout(() => this.signal(), ms);
      this.wakeUp = () => {
        if (timer !== undefined) clearTimeout(timer);
        resolve();
      };
    });
  }

  private async drive(): Promise<void> {
    try {
      for (;;) {
        // A failed transcript sink fails the run at the boundary after it.
        if (this.sinkFault !== undefined) throw this.sinkFault;
        // Shut down while held, or immediately: the instance ends where it
        // stands — no turn, and it never goes live (no thaw, no re-armed
        // timers, no restored terminal mode) — and serves no observation
        // pending then, which would now be a live view of it.
        if (this.shutDown && (this.immediate || this.heldAtShutdown)) {
          if (this.heldAtShutdown) {
            this.observations.failAll(
              conflict(`cannot observe block '${this.key}': its instance was shut down while held`),
            );
          }
          break;
        }
        this.noteHolds();
        // A restore's `until` at its very cursor hands off here, before
        // anything runs (held or not).
        this.handedOff();
        // Actions are serialized, in arrival order; each runs while its
        // own hold is established (no turn is in flight between turns).
        const action = this.actions.shift();
        if (action !== undefined) {
          this.acting += 1;
          this.idle?.cancel();
          this.idle = undefined;
          this.built.iso.freeze();
          try {
            await action.run();
          } catch (error) {
            if (error instanceof TurnFailed) {
              // A step's turn trapped: the Block has failed, as any turn
              // that traps fails it.
              action.fail(error.error);
              throw error.error;
            }
            action.fail(error);
          } finally {
            this.acting -= 1;
          }
          if (this.status === "finished" && !this.held()) break;
          continue;
        }
        if (this.status === "finished") {
          // Finished by a step while held: the run ends once the last hold
          // is released. It has no more observation turns.
          this.observations.failAll(conflict(`cannot observe block '${this.key}': it has finished`));
          if (!this.held()) break;
          await this.changed();
          continue;
        }
        // A Block replaying to its `until` goes live only from its handoff.
        const replaying = this.driver.replayingNow();
        if (this.pendingLive !== undefined && this.mayGoLive() && !replaying) {
          // A restored Block goes live (spec 16, *Restoring*, 4). Armed
          // while held, its timers are armed on the stopped clock and keep
          // their spans until the release.
          const live = this.pendingLive;
          this.pendingLive = undefined;
          live();
          if (this.settleAtLive) {
            this.settleAtLive = false;
            this.settle();
          }
        }
        // A held fork replays to its `until` all the same: replayed turns
        // pass no gate (spec 16, *Restoring*).
        if (this.held() && !replaying) {
          // Established at once: the wake set is disarmed, the clock stops.
          this.idle?.cancel();
          this.idle = undefined;
          this.built.iso.freeze();
          // Where the Block waits anyway, observations are served as they
          // come, in place.
          if (this.observations.hasPending()) {
            await this.observeBatch();
            continue;
          }
          await this.changed();
          continue;
        }
        if (!this.held()) this.built.iso.thaw();
        // At each boundary of a running Block, one batch of observations
        // (spec 16, *One batch per boundary*): those pending as it begins.
        // What is posted meanwhile waits for the next boundary, after the
        // Block's next turn.
        if (!this.observed && this.observations.hasPending()) {
          await this.observeBatch();
          this.observed = true;
          continue;
        }
        const gate = this.driver.gate();
        // A seek's (or a restore's) replay may have handed off here.
        this.handedOff();
        if (gate === "end") break;
        if (gate === "release") {
          // A replayed stop gone live keeps its stop hold.
          this.stopHold = true;
          this.driver.released();
          continue;
        }
        if (gate === "wait") {
          if (this.idle === undefined) {
            // A `time` breakpoint is a time wake of the runtime's own: it
            // bounds the wait, and reached, holds the Block idle.
            this.idle = this.built.iso.beginIdle({ timeBreak: () => this.timeBreak() });
            this.idleWaitsBegun += 1;
          }
          const woke = this.idle.poll();
          if (woke === HELD_AT_BREAK) {
            // The clock reached a `time` breakpoint inside the idle
            // stretch: it is hit, and the Block takes its stop hold, idle
            // (no turn is woken).
            this.idle = undefined;
            if (this.breakpoints.evaluate(this.counters(), false)) this.stopHold = true;
            continue;
          }
          if (woke === undefined) {
            // Idle with no wake due: observations are served as they come,
            // without waking it — its wait resumes with the same instants,
            // so a viewer never delays a wake.
            if (this.observations.hasPending()) {
              this.idleBatchesServed += 1;
              await this.observeBatch();
              continue;
            }
            // Until something falls due, or a wakeup: a Request, a hold, a
            // step, a shutdown, the console's nudge, a routed watch firing,
            // an observation.
            await this.changed(this.idle.waitMs());
            continue;
          }
          this.idle = undefined;
          this.driver.woken(woke);
          continue;
        }
        const result = this.runTurn(undefined);
        if (this.sinkFault !== undefined) throw this.sinkFault;
        if (result === FINISHED) break;
        await nextTask();
      }
      this.finish(0);
    } catch (error) {
      this.fail(error);
    }
  }

  /// One turn (an ordinary one, or a step's), its result applied.
  private runTurn(step: TurnBudget | undefined, stepWoke?: unknown): number {
    // The Block runs: an in-place observation's base no longer describes
    // it, and the next boundary serves a batch of its own.
    this.tracker.dropBase();
    this.observed = false;
    // A step clears what the Block was stopped at.
    if (step !== undefined) this.breakpoints.stepped();
    let result: number;
    try {
      result = this.driver.turn(step, stepWoke);
    } catch (error) {
      this.turning = false;
      throw error;
    } finally {
      this.applyDeferred();
    }
    this.stamp = this.readStamp();
    const run = this.driver.last;
    // Breakpoints (spec 16): after a live ordinary turn, whatever it
    // returned, every one in force that the Block reached is hit, and what
    // was written meanwhile takes effect; a replayed turn is never
    // evaluated, its breakpoints waiting for the handoff.
    const hit = run?.live === true ? this.evaluate(result) : false;
    // A live turn (a step included) leaves no point of the transcript.
    if (run?.live === true) this.landedCursor = undefined;
    this.handedOff();
    // A breakpoint stopped an ordinary turn it trimmed: the turn owes its
    // rest, which runs at the release. A step owes none (spec 16, *A
    // trimmed step owes nothing*); a rest owed before it stays owed, less
    // what it spends.
    if (hit && result === RUNNING && run !== undefined && !run.step && !budgetsEqual(run.targets, run.untrimmed)) {
      this.owed = { targets: run.untrimmed, from: run.before };
    }
    switch (result) {
      case RUNNING:
        this.status = hit ? "stopped" : "running";
        if (hit) {
          // Stopped at a breakpoint: its stop hold, as for `3`; its next
          // ordinary turn is a continuation.
          this.driver.state = { kind: "stopped", held: false };
          this.stopHold = true;
        }
        break;
      case IDLE:
        this.status = "idle";
        // An idle return ends what a trimmed turn owed (a step returning
        // `1` included): the next turn is a wake turn of its own.
        this.owed = undefined;
        // A breakpoint reached where it returned idle: its stop hold, the
        // Block idle, its wake set armed only at the release.
        if (hit) this.stopHold = true;
        break;
      case STOPPED:
        this.status = "stopped";
        if (!this.driver.replayingNow()) {
          // The stop hold.
          this.stopHold = true;
          this.driver.released();
        }
        break;
      case FINISHED:
        this.status = "finished";
        break;
    }
    return result;
  }

  /// Breakpoints written while the Block replayed take effect at its
  /// handoff, the boundary its live turns begin at: those the replay
  /// passed are missed there (spec 16, *Under replay*).
  private handedOff(): void {
    const replaying = this.driver.replayingNow();
    if (this.replayedLast && !replaying) {
      // A restore's `until` reached by its operation horizon (a unit's
      // landing forwarded already, as it landed).
      if (this.built.prefixArms !== undefined) this.forward();
      // A fork that does not go live here takes them where it does, at
      // its release (spec 16, *Under replay*).
      if (this.pendingLive !== undefined && !this.mayGoLive()) this.settleAtLive = true;
      else this.settle();
    }
    this.replayedLast = replaying;
  }

  private applyDeferred(): void {
    for (const apply of this.deferred.splice(0)) apply();
  }

  private finish(code: number): void {
    if (this.state === "stopped" || this.state === "failed") return;
    // The recording ends with the run: what the sink still lacks (a
    // repeat line held open) goes now, and a sink that cannot take it
    // fails the run — as natively a recording that cannot be finished
    // fails it (`fw --record`), a transcript with a hole being worse than
    // a failed run.
    try {
      this.built.recording?.endSink();
    } catch {
      // `endSink` never throws.
    }
    const sinkError = this.built.recording?.sinkError;
    if (sinkError !== undefined) {
      this.sinkFailed(sinkError);
      this.fail(this.sinkFault);
      return;
    }
    this.status = "finished";
    this.state = "stopped";
    this.code = code;
    this.end();
  }

  private fail(error: unknown): void {
    if (this.state === "stopped" || this.state === "failed") return;
    // Its run is over: `turn` reads `failed`, with why.
    this.status = "finished";
    this.state = "failed";
    this.code = 1;
    this.error = error;
    this.end();
  }

  /// Why the run failed, as `<inst>` and `turn` read it (spec 16): `{kind,
  /// message}`, the kind a store error's label, else `other`.
  private errorValue(): Record<string, unknown> | undefined {
    if (this.state !== "failed") return undefined;
    const message = this.error instanceof Error ? this.error.message : String(this.error);
    return { kind: kindOf(this.error), message };
  }

  private end(): void {
    this.shutDown = true;
    // Its recording is complete: the sink gets the rest (`endSink` never
    // throws; nothing here may, or `wait` would never settle).
    try {
      this.built.recording?.endSink();
    } catch {
      // Belt and braces: the end goes on.
    }
    this.alive?.();
    this.alive = undefined;
    this.idle?.cancel();
    this.idle = undefined;
    // A stopped Block's view is released: its watches end unfired, its
    // listeners close.
    for (const abort of this.netWatches.values()) abort.abort();
    this.netWatches.clear();
    try {
      this.network?.drop();
    } catch {
      // Releasing what the Block held never fails its end.
    }
    // Its run is over: no more observations, and its rollback base goes
    // with its pages.
    this.observations.close(this.key, "its run is over");
    this.tracker.dropBase();
    const ended = conflict(`block '${this.key}' ended before it was captured`);
    for (const action of this.actions.splice(0)) action.fail(ended);
    for (const waiter of this.waiters.values()) {
      waiter.reject(new StoreError(status.OVERLOADED, "store temporarily unavailable", { kind: "overloaded" }));
    }
    this.waiters.clear();
    this.ending();
  }

  /// Resolves once the instance's run has ended.
  wait(): Promise<void> {
    return this.ended;
  }

  /// Whether the run has ended.
  terminal(): boolean {
    return this.state === "stopped" || this.state === "failed";
  }

  /// `{name, state, code, error?}`, as the handle reads (`error` once
  /// failed).
  statusValue(): Record<string, unknown> {
    const value: Record<string, unknown> = { name: this.block, state: this.state, code: this.code };
    const error = this.errorValue();
    if (error !== undefined) value["error"] = error;
    return value;
  }

  /// Graceful shutdown (spec 05): requested of the Block, and every hold
  /// released for good. `immediate`: the run ends at the next boundary.
  /// Shutting down a held instance never runs it: it ends where it
  /// stands, every queued step and capture refused (`conflict`), and it
  /// reads `stopped`, as natively a shut-down instance does.
  shutdown(immediate = false): void {
    if (this.shutDown) {
      if (immediate) this.immediate = true;
      this.signal();
      return;
    }
    this.heldAtShutdown = this.held();
    const refused = conflict("the instance is shutting down");
    for (const action of this.actions.splice(0)) action.fail(refused);
    this.shutDown = true;
    this.paused = "released";
    this.stopHold = false;
    this.unaccepted.clear();
    if (immediate) this.immediate = true;
    this.built.iso.requestShutdown();
    if (!this.started) {
      this.finish(0);
      return;
    }
    this.signal();
  }

  // === The public Block's store ===

  /// A read or write through the public Block's store: a server-protocol
  /// Request, answered once the Block responds (while the instance is
  /// held it waits in the mailbox).
  request(op: "read" | "write", path: string, data: unknown = null): Promise<StoreValue | undefined> {
    if (this.terminal()) {
      return Promise.reject(new StoreError(status.OVERLOADED, "store temporarily unavailable", { kind: "overloaded" }));
    }
    const id = this.built.iso.enqueue(op, path, data);
    return new Promise((resolve, reject) => {
      this.waiters.set(id, { op, path, resolve, reject });
      this.signal();
    });
  }

  private answered(id: number, value: unknown): void {
    const waiter = this.waiters.get(id);
    if (waiter === undefined) return;
    this.waiters.delete(id);
    try {
      waiter.resolve(answerOf(waiter.op, waiter.path, value));
    } catch (error) {
      waiter.reject(error);
    }
  }

  // === Holds ===

  /// Why the instance cannot be held, if it cannot.
  private holdable(): void {
    if (this.state === "failed") throw conflict(`the instance cannot be held: block '${this.key}' failed`);
    if (this.shutDown) throw conflict("the instance cannot be held: it is shutting down");
  }

  /// `paused true` also needs the Block not replaying.
  private pausable(): void {
    this.holdable();
    if (this.driver.replayingNow() && this.status !== "finished") {
      throw conflict(`the instance cannot be paused: block '${this.key}' is being replayed`);
    }
  }

  /// Whether the caller is a turn of this instance (its own Block, mid
  /// turn).
  private inside(): boolean {
    return this.turns.inTurn;
  }

  /// `paused` as it reads.
  pausedValue(): boolean | string {
    return this.paused === "pending" ? "pending" : this.paused === "taken";
  }

  /// `write <inst>/paused`: take (`true`) or release the management hold.
  setPaused(paused: boolean): void {
    if (!paused) {
      // A fork acts on nothing until its effects are accepted.
      const mount = [...this.unaccepted].sort()[0];
      if (mount !== undefined) {
        throw conflict(`the fork's checkpoint lists the effect '${mount}', not accepted: write it to accept first`);
      }
      this.paused = "released";
      this.noteHolds();
      this.signal();
      return;
    }
    this.pausable();
    if (this.paused === "taken") return;
    if (this.inside()) {
      // Taken once the caller's turn returns.
      this.paused = "pending";
      this.deferred.push(() => {
        if (this.paused === "pending") this.paused = "taken";
        this.noteHolds();
      });
      return;
    }
    this.paused = "taken";
    this.noteHolds();
    this.signal();
  }

  /// `accept`, as it reads.
  acceptValue(): string[] {
    return [...this.accepted].sort();
  }

  /// `write <inst>/accept [mount, …]`: accept these too.
  accept(mounts: Iterable<string>): void {
    for (const mount of mounts) {
      this.unaccepted.delete(mount);
      this.accepted.add(mount);
    }
    this.noteHolds();
    this.signal();
  }

  /// `write <inst>/blocks/<b>/turn {"resume": true}`: release the stop hold.
  resume(): void {
    // Released: what it stopped at, and what it missed, go.
    if (this.stopHold) this.breakpoints.released();
    this.stopHold = false;
    this.noteHolds();
    this.signal();
  }

  /// `<inst>/blocks/<b>/turn`.
  turnValue(): Record<string, unknown> {
    const error = this.errorValue();
    const value: Record<string, unknown> = {
      status: error === undefined ? this.status : "failed",
      held: this.held(),
      turns: this.driver.count,
      unit: this.spec.unit,
      checkpointable: this.shape.reason === undefined,
    };
    if (this.shape.reason !== undefined) value["reason"] = this.shape.reason;
    // Declared caches, as declared.
    if (this.caches.length > 0) value["caches"] = this.caches.map((range) => ({ ...range }));
    // Several units: their names in index order, and a stamp map.
    const units = unitDeclaration(this.spec);
    if (units !== undefined) value["units"] = units;
    if (this.stamp !== undefined) value["stamp"] = stampValue(this.stamp);
    // Under seeded sources, the `time` counter: the Block's virtual
    // `iso/time/monotonic`, peeked (spec 16).
    const time = this.built.sources?.peekMonotonicNs();
    if (time !== undefined) value["time"] = exactInteger(time);
    // Breakpoints: what the Block is stopped at, and what it missed since
    // its last release.
    const hit = this.breakpoints.hitValue();
    if (hit !== undefined) value["hit"] = hit;
    const missed = this.breakpoints.missedValue();
    if (missed !== undefined) value["missed"] = missed;
    if (this.turns.wake !== undefined) value["wake"] = this.turns.wake.value;
    if (error !== undefined) value["error"] = error;
    if (this.stepPending) value["step"] = "pending";
    else if (this.stepFailed !== undefined) value["step"] = { failed: this.stepFailed };
    return value;
  }

  /// Queue an action; it holds its hold from now until it ends.
  private act(action: Action): void {
    if (this.shutDown) {
      action.fail(conflict("the instance is shutting down"));
      return;
    }
    this.actions.push(action);
    this.noteHolds();
    this.signal();
  }

  /// `write <inst>/blocks/<b>/step {"budget": n, "unit"?: u}`: one
  /// ordinary turn of `n` units of the primary unit — or of the declared
  /// unit `u`, `turn_limit(u, n)` then `turn(i64::MAX)` — under a hold of
  /// its own; answers when that turn returns (at once, `turn.step` reading
  /// `pending`, from inside the instance). A unit the Block does not
  /// declare, and `time` (never a budget), are `invalid_argument`.
  step(request: { budget: bigint; unit?: string }): Promise<void> {
    const budget = budgetOf(resolveUnit(this.spec, request.unit, false), request.budget);
    this.holdable();
    this.steppable();
    if (this.inside()) {
      this.stepPending = true;
      this.stepFailed = undefined;
      this.deferred.push(() => {
        this.act({
          run: async () => {
            this.stepPending = false;
            this.holdable();
            this.steppable();
            this.stepTurn(budget);
          },
          fail: (error) => {
            this.stepPending = false;
            this.stepFailed = error instanceof Error ? error.message : String(error);
          },
        });
      });
      return Promise.resolve();
    }
    return new Promise((resolve, reject) => {
      this.act({
        run: async () => {
          this.holdable();
          this.steppable();
          this.stepTurn(budget);
          resolve();
        },
        fail: reject,
      });
    });
  }

  /// A step's turn: one that traps fails the Block (`TurnFailed`, which
  /// the drive loop turns into the instance's failure), whereas a step
  /// refused before its turn only fails the step.
  private stepTurn(budget: TurnBudget): void {
    try {
      // On an idle Block the step begins with the wakes due: under seeded
      // sources, after the clock moved to its earliest time wake (spec 16,
      // *Stepping an idle Block*).
      let stepWoke: unknown;
      if (this.status === "idle") {
        const found = this.built.iso.stepWakes({ timeBreak: () => this.timeBreak() });
        if (found === HELD_AT_BREAK) {
          // A `time` breakpoint came first: the Block stops there, idle,
          // and runs no turn (as an idle wait reaching it).
          if (this.breakpoints.evaluate(this.counters(), false)) this.stopHold = true;
          return;
        }
        stepWoke = stepWokeOf(found);
      }
      this.runTurn(budget, stepWoke);
    } catch (error) {
      throw new TurnFailed(error);
    }
  }

  /// Why the Block cannot be stepped, if it cannot. One not started yet
  /// (`created`, as a spawn `start: "held"` leaves it) can be: the step is
  /// its first turn, `start`, under the step's budget.
  private steppable(): void {
    const refused = (why: string): StoreError => conflict(`cannot step block '${this.key}': ${why}`);
    if (this.driver.replayingNow()) throw refused("it is being replayed (seek it by unit instead)");
    if (this.status === "finished") throw refused("it has finished");
  }

  // === Observation (spec 16, *Observation*) ===

  /// `read <inst>/blocks/<b>/observe/<path>`: an observation Request for
  /// `path`, answered in an observation turn at the Block's next boundary.
  /// On a held instance it is an action of its own, in arrival order among
  /// steps and captures, rolled back in place; on a running one a live
  /// view. Refused `permission_denied` from the Block's own turn (no turn
  /// ever waits on an observation), and `conflict` for a Block with no
  /// observation turns: not started, its run over, or not checkpointable
  /// (what its turn did could not all be put back).
  observe(path: string): Promise<StoreValue | undefined> {
    if (this.inside()) {
      return Promise.reject(
        new StoreError(
          status.PERMISSION_DENIED,
          "observation is reachable only from the management side, not from a block",
          { kind: "permission_denied" },
        ),
      );
    }
    const refused = (why: string): Promise<never> => Promise.reject(conflict(`cannot observe block '${this.key}': ${why}`));
    if (!this.started) return refused("it has not started");
    if (this.terminal() || this.shutDown) return refused("its run is over");
    if (this.status === "finished") return refused("it has finished");
    if (this.shape.reason !== undefined) return refused(`it is not checkpointable: ${this.shape.reason}`);
    const answer = this.observations.post(path, this.key);
    if (this.held()) {
      // In place: an action of its own, holding its hold until it ends.
      this.act({
        run: async () => {
          await this.observeBatch();
        },
        fail: (error) => this.observations.failAll(error),
      });
    }
    return answer;
  }

  /// A boundary's observations (spec 16): the Requests pending as it
  /// begins, as one batch — in as many observation turns as re-offering
  /// takes, none offered a Request posted meanwhile.
  private async observeBatch(): Promise<void> {
    const batch = this.observations.pendingTokens();
    while (this.observations.pendingAmong(batch)) await this.observeTurn(batch);
  }

  /// One observation turn (spec 16, *The observation path*): `turn(0)`
  /// with `woke` `observe`, offered the Requests of `batch` still pending.
  /// Unrecorded and confined (block-store.ts `observationStore`); memory
  /// pinned at its size; every import's ret record and answer confined to
  /// the arena; the mutable globals, the arena and `woke` put back after
  /// it; its result ignored. On a held instance every page it wrote is
  /// rolled back from the base. On a running one it is a live view: a trap
  /// fails the Block, and so does — verified — a write outside the arena.
  private async observeTurn(batch: ReadonlySet<number>): Promise<void> {
    const observations = this.observations;
    const refuse = (error: unknown): void => {
      observations.begin(batch);
      observations.end(error);
    };
    // An instance shut down while held runs nothing more — not the rest of
    // a batch, which would now be a live view of it (its shutdown may land
    // while a base is hashed).
    const endedHeld = (): boolean => {
      if (!(this.shutDown && this.heldAtShutdown)) return false;
      observations.failAll(conflict(`cannot observe block '${this.key}': its instance was shut down while held`));
      return true;
    };
    if (endedHeld()) return;
    if (this.shape.reason !== undefined) {
      refuse(conflict(`cannot observe: the block is not checkpointable: ${this.shape.reason}`));
      return;
    }
    const held = this.held();
    const archive = this.archive;
    const verify = archive?.verify === true;
    if (held) {
      if (archive === undefined) {
        refuse(conflict("cannot observe in place: the instance has no page store"));
        return;
      }
      if (this.tracker.base === undefined) {
        try {
          this.tracker.base = await this.rollbackBase(archive);
        } catch (error) {
          refuse(error);
          return;
        }
        if (endedHeld()) return;
      }
    }
    const memory = this.guest.exports.memory;
    const [arenaStart, arenaEnd] = this.arena;
    const saved = this.saveGlobals();
    if (saved instanceof StoreError) {
      refuse(saved);
      return;
    }
    const arena =
      arenaEnd > arenaStart && arenaEnd <= memory.buffer.byteLength
        ? new Uint8Array(memory.buffer, arenaStart, arenaEnd - arenaStart).slice()
        : undefined;
    const savedWoke = this.turns.woke;
    // Live verification: every page outside the arena, before.
    const before = !held && verify ? new Uint8Array(memory.buffer).slice() : undefined;
    observations.begin(batch);
    this.guest.beginObserving([arenaStart, arenaEnd]);
    if (this.pin !== undefined) this.pin.value = 1;
    this.turns.begin(woke("observe"));
    let trapped: StoreError | undefined;
    try {
      this.guest.turn(0n);
    } catch (error) {
      trapped = new StoreError(
        status.OTHER,
        `the observation turn trapped: ${error instanceof Error ? error.message : String(error)}`,
      );
    }
    this.turns.end();
    this.turns.woke = savedWoke;
    if (this.pin !== undefined) this.pin.value = 0;
    const wrote = this.guest.endObserving();
    if (held) {
      let checked: unknown;
      try {
        this.observedInPlace(wrote, trapped !== undefined, verify);
      } catch (error) {
        checked = error;
      }
      this.restoreGlobals(saved);
      observations.end(trapped ?? checked);
      return;
    }
    if (arena !== undefined) new Uint8Array(memory.buffer).set(arena, arenaStart);
    this.restoreGlobals(saved);
    // A running instance: nothing vouches for the Block's state after a
    // trap, or a write outside its arena.
    let failed: StoreError | undefined = trapped;
    if (failed === undefined && before !== undefined && this.wroteOutside(before, new Uint8Array(memory.buffer))) {
      failed = conflict("observation turn wrote outside its arena");
    }
    observations.end(failed);
    if (failed !== undefined) throw failed;
  }

  /// Every mutable global the module exports, and its value now (spec 16,
  /// *Globals are restored, always*); a refusal when one cannot be read.
  private saveGlobals(): [WebAssembly.Global, unknown][] | StoreError {
    const exported = this.guest.globals();
    const saved: [WebAssembly.Global, unknown][] = [];
    for (const { name } of this.shape.globals) {
      const global = exported.get(name);
      if (global === undefined) continue;
      try {
        saved.push([global, global.value]);
      } catch {
        return conflict(`cannot observe: the mutable global '${name}' cannot be read by this host`);
      }
    }
    return saved;
  }

  private restoreGlobals(saved: [WebAssembly.Global, unknown][]): void {
    for (const [global, value] of saved) global.value = value;
  }

  /// Whether any page outside the arena differs between `before` and
  /// `after` (verification of a live view).
  private wroteOutside(before: Uint8Array, after: Uint8Array): boolean {
    const [start, end] = this.arena;
    if (before.length !== after.length) return true;
    for (let page = 0; page * PAGE_SIZE < after.length; page += 1) {
      const at = page * PAGE_SIZE;
      if (at >= start && at < end) continue;
      for (let i = at; i < at + PAGE_SIZE; i += 1) if (before[i] !== after[i]) return true;
    }
    return false;
  }

  /// Ask the module which pages it wrote since the last call (`undefined`:
  /// it exports no `written_pages`). A bitmap that cannot be read has
  /// reset the guest's tracking all the same: the tracker forgets its
  /// image, so the next capture hashes all (`conflict`).
  private writtenPages(): Set<number> | undefined {
    const exports = this.guest.exports as unknown as Record<string, unknown>;
    const written = exports["written_pages"];
    if (typeof written !== "function") return undefined;
    const memory = this.guest.exports.memory;
    const pages = memory.buffer.byteLength / PAGE_SIZE;
    let ptr: number;
    try {
      ptr = (written as () => number)() >>> 0;
    } catch (error) {
      this.tracker.forget();
      throw conflict(`written_pages trapped: ${error instanceof Error ? error.message : String(error)}`);
    }
    const length = Math.ceil(pages / 8);
    if (ptr + length > memory.buffer.byteLength) {
      this.tracker.forget();
      throw conflict(`written_pages: the bitmap at ${ptr} lies outside the memory`);
    }
    const bitmap = new Uint8Array(memory.buffer, ptr, length);
    const hint = new Set<number>();
    for (let page = 0; page < pages; page += 1) {
      if (((bitmap[page >> 3] ?? 0) & (1 << (page & 7))) !== 0) hint.add(page);
    }
    return hint;
  }

  /// The rollback base at this boundary: the pages `written_pages` reports
  /// now and those replies were written into since the last capture, with
  /// the last committed image.
  private async rollbackBase(archive: Archive): Promise<RollbackBase> {
    const hint = this.writtenPages();
    const host = this.guest.takeHostWritten();
    return RollbackBase.take(new Uint8Array(this.guest.exports.memory.buffer), this.tracker, hint, host, archive);
  }

  /// After an observation turn on a held instance (spec 16, *Inspecting a
  /// held instance in place*): find the pages it wrote — those
  /// `written_pages` reports, the arena, and those the host wrote into;
  /// every page that differs from the base without the hint, after a trap,
  /// or when the hint cannot be read — and put them back from the base.
  /// Under verification every page is compared, and a page that changed
  /// which neither the hint nor the host's own writes account for fails
  /// the observation `conflict` (it is put back all the same).
  private observedInPlace(wrote: [number, number][], trapped: boolean, verify: boolean): void {
    // The hint resets the guest's tracking; the rollback restores the
    // tracking as the base holds it, so nothing is added to the dirty
    // union. (A bitmap that cannot be read compares every page.)
    let hint: Set<number> | undefined;
    if (!trapped) {
      try {
        hint = this.writtenPages();
      } catch {
        hint = undefined;
      }
    }
    const base = this.tracker.base;
    if (base === undefined) throw conflict("the rollback base is gone");
    const data = new Uint8Array(this.guest.exports.memory.buffer);
    const pages = new Set<number>();
    for (const [start, end] of wrote) {
      if (end <= start) continue;
      for (let page = Math.floor(start / PAGE_SIZE); page <= Math.floor((end - 1) / PAGE_SIZE); page += 1) {
        pages.add(page);
      }
    }
    const [arenaStart, arenaEnd] = this.arena;
    for (let page = arenaStart / PAGE_SIZE; page < arenaEnd / PAGE_SIZE; page += 1) pages.add(page);
    let under: number | undefined;
    if (hint !== undefined && !verify) {
      for (const page of hint) pages.add(page);
    } else if (hint !== undefined) {
      for (const page of hint) pages.add(page);
      for (const changed of base.differing(data)) {
        if (!hint.has(changed) && under === undefined && !base.onlyHostWrote(data, changed, wrote)) under = changed;
        pages.add(changed);
      }
    } else {
      for (const page of base.differing(data)) pages.add(page);
    }
    base.restore(data, pages);
    this.tracker.rolledBack += pages.size;
    if (under !== undefined) throw conflict(`written_pages under-reported page ${under}`);
  }

  /// The pages in-place observations have rolled back, in all (spec 16's
  /// cost gate measures it).
  get pagesRolledBack(): number {
    return this.tracker.rolledBack;
  }

  // === Checkpoints ===

  /// Why the instance cannot be captured, if it cannot.
  capturable(): void {
    this.pausable();
    if (this.shape.reason !== undefined) {
      throw conflict(`cannot checkpoint: block '${this.key}' is not checkpointable: ${this.shape.reason}`);
    }
    if (this.status === "finished") throw conflict(`cannot checkpoint: block '${this.key}' has finished`);
  }

  /// Take a checkpoint (spec 16, *Taking a checkpoint*): under a hold of
  /// its own, at the boundary, the Block's part, then the whole value,
  /// committed. `assemble` builds the value from the part (manage.ts).
  /// From inside the instance the request was answered already, with the
  /// pending `request.id`; the capture runs after the caller's turn.
  capture(
    request: CaptureRequest,
    assemble: (part: Record<string, unknown> | undefined, job: CaptureJob) => Promise<{ id: number; value: StoreValue }>,
  ): Promise<number> {
    this.capturable();
    const job = (): Promise<number> =>
      new Promise((resolve, reject) => {
        this.act({
          run: async () => {
            this.capturable();
            const capture = new CaptureJob(request.archive);
            try {
              const part = this.status === "created" ? undefined : await this.part(capture);
              const { id, value } = await assemble(part, capture);
              capture.commit(id, value);
              resolve(id);
            } catch (error) {
              capture.fail();
              throw error;
            }
          },
          fail: (error) => {
            if (request.id !== undefined && request.archive.checkpoint(request.id) !== undefined) {
              request.archive.fail(request.id, error);
            }
            reject(error);
          },
        });
      });
    if (this.inside() && request.id !== undefined) {
      const id = request.id;
      this.deferred.push(() => {
        job().catch(() => {
          // Its failure is the pending entry's (`{"failed": …}`).
        });
      });
      return Promise.resolve(id);
    }
    return job();
  }

  /// This Block's part of a checkpoint (spec 16, *What a checkpoint
  /// holds*), read at its boundary: its status, stamp, turns and wake set;
  /// its memory, as pages (asking `written_pages` when it exports it); its
  /// mutable globals; and its namespace's state.
  private async part(job: CaptureJob): Promise<Record<string, unknown>> {
    const memory = this.guest.exports.memory;
    // The capture calls into the guest (`written_pages` rewrites its
    // tracking): an observation's base no longer describes it. It goes
    // once the capture has selected its pages, so those they share stay.
    let memoryValue: Record<string, unknown>;
    try {
      const hint = this.writtenPages();
      const host = this.guest.takeHostWritten();
      ({ value: memoryValue } = await capturePages(new Uint8Array(memory.buffer), this.tracker, hint, host, job));
    } finally {
      this.tracker.dropBase();
    }
    const globals = captureGlobals(this.shape.globals, this.guest.globals());
    const iso = this.built.iso.capture();
    // Not live yet: the timers, watches and unread events it waits to arm
    // count as armed, its unread ones first (as going live posts them).
    const waiting = this.pendingLive === undefined ? undefined : this.waiting;
    if (waiting !== undefined) {
      const timers = { ...(iso["timers"] as Record<string, unknown>) };
      for (const [id, { ms, tag }] of waiting.timers ?? []) timers[String(id)] = { remaining_ms: exactInteger(ms), tag };
      const watches = { ...(iso["watches"] as Record<string, unknown>) };
      for (const [id, { path, tag }] of waiting.watches) watches[String(id)] = { path, tag };
      iso["timers"] = timers;
      iso["watches"] = watches;
      iso["unread"] = [...waiting.unread.map(({ entry }) => entry), ...(iso["unread"] as unknown[])];
      const next = (key: string, n: number | undefined): void => {
        iso[key] = Math.max(Number(iso[key] ?? 0), n ?? 0);
      };
      next("next_timer", waiting.nextTimer);
      next("next_watch", waiting.nextWatch);
    }
    for (const field of GUEST_ISO_FIELDS) if (Object.hasOwn(iso, field)) iso[field] = guestOut(iso[field]);
    const part: Record<string, unknown> = {
      status: this.status,
      turns: this.driver.count,
      globals,
      memory: memoryValue,
      iso,
      // Each resumable mount's own state: the network view's handles.
      providers:
        this.network === undefined
          ? {}
          : { [this.network.prefix]: guestOut({ profile: NETWORK_PROFILE, state: this.network.view.export() }) },
      effects: this.built.namespace.effects(this.built.lens),
    };
    if (this.stamp !== undefined) part["stamp"] = stampValue(this.stamp);
    const wake = this.turns.wake;
    if (wake !== undefined) part["wake"] = guestOut(wake.value);
    if (this.turns.afters !== undefined) {
      part["wake_after"] = this.turns.afters.map((at) => (at === undefined ? null : exactInteger(at)));
    }
    // The rest of a split turn (after a seek landed inside one), or of one
    // a breakpoint trimmed and stopped (less what steps spent since): the
    // next turn's targets.
    const state = this.driver.state;
    const remainder =
      state.kind === "running" && state.remainder !== undefined ? state.remainder : this.restOwed(this.owed, this.stamp);
    if (remainder !== undefined) part["remainder"] = budgetValue(remainder);
    // Its breakpoints, when it has any or has minted any: those in force
    // where it stands.
    if (this.breakpoints.any()) part["breakpoints"] = this.breakpoints.capture(this.counters(true));
    const recording = this.built.recording;
    if (recording !== undefined) part["cursor"] = { operations: recording.operations };
    // A fork landed at its `until` at a boundary, before any live turn:
    // its cursor is the checkpoint's plus what it replayed, so a restore of
    // this checkpoint can replay on (spec 16, *Restoring*).
    else if (this.landedCursor !== undefined && !this.driver.replayingNow()) {
      part["cursor"] = { operations: this.landedCursor };
    }
    return part;
  }

  /// The Block's artifact blob Reference and declared names, for the
  /// checkpoint's entry.
  entryFields(artifact: string): Record<string, unknown> {
    const fields: Record<string, unknown> = { artifact: itemLink("blobs", artifact), unit: this.spec.unit };
    if (this.replayKey !== undefined) fields["replay_key"] = this.replayKey;
    const units = unitDeclaration(this.spec);
    if (units !== undefined) fields["units"] = units;
    return fields;
  }

  /// The key a restore matches this Block's entry by.
  get baseKey(): string {
    return baseKey(this.key);
  }
}

/// A wake set's value as `iso/turn/wake` holds it.
function parseWake(value: StoreValue): Turns["wake"] {
  return parseWakeSet(value);
}
