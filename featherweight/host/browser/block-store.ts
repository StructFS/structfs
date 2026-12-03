// The store a hosted block runs against: its /iso surface, wrapped for
// transcripts (spec 12) and the session tap as requested. worker.ts
// builds every resident block's boundary here; factored out so the
// composition — the seek fast-forward in particular — is testable
// without a worker or a guest.

import type { ConsoleSide } from "./console.ts";
import { SeededSources } from "./determinism.ts";
import { IsoStore, type IsoStoreOptions } from "./iso-store.ts";
import { MetaLens, type Mount } from "./meta-lens.ts";
import { Namespace } from "./namespace.ts";
import type { Observations } from "./observe.ts";
import { tapStore, type SessionEvent } from "./session.ts";
import type { Turns } from "./turns.ts";
import { WOULD_WAIT, type TriedRead } from "./net-store.ts";
import { status, StoreError, type HostStore, type StoreValue } from "./structfs-host.ts";
import {
  fromJsonl,
  preambleProfile,
  RecordingStore,
  PrefixArms,
  ReplayingStore,
  type LineFormat,
  type RecordingOptions,
  type Replayed,
  type ReplayOptions,
  type UnitPoint,
} from "./transcript.ts";
import type { Stamp } from "./stamp.ts";

/**
 * A seek to a unit: `{stamp}` in the primary unit, or `{unit, at}` in any
 * unit the Block declares, or `time`; `pause` holds the Block at the
 * landing until it is released.
 */
export type SeekStamp = ({ stamp: bigint } | { unit: string; at: bigint }) & { pause?: boolean };

/**
 * How `prepareBlock` composes a Block's boundary: its `/iso` surface,
 * granted mounts, transcript (record, replay, seek) and session witness.
 */
export interface BlockStoreConfig {
  /// The block's stable key: served as `block:{key}` at iso/self/id.
  /// Defaults to `determinism.block`, then "block".
  block?: string;
  args?: string[];
  env?: Record<string, string>;
  /// Keep a transcript of the run.
  record?: boolean;
  /// Replay from this JSONL instead of running live.
  replay?: string;
  /// With `replay`: a seek — replay `seek` entries (or, when `true`,
  /// the whole transcript) and then hand off to live execution.
  seek?: number | true;
  /// Witness every boundary operation under this block name.
  session?: string;
  /// Where witnessed events go (with `session`).
  witness?: (event: SessionEvent) => void;
  /// Deterministic time and entropy, derived from `seed` and `block`.
  determinism?: { seed: number | bigint; block: string };
  mailbox?: IsoStoreOptions["mailbox"];
  mailboxSentAt?: IsoStoreOptions["mailboxSentAt"];
  onResponse?: IsoStoreOptions["onResponse"];
  onStdio?: IsoStoreOptions["onStdio"];
  onLog?: IsoStoreOptions["onLog"];
  /// The network profile (spec 15), granted at `services/network`: the
  /// store serving it, and how a watch on one of its paths is waited on
  /// (`watch(id, rest, at)`, `rest` beneath the mount) and cancelled.
  network?: {
    store: HostStore;
    watch(id: number, rest: string, at: string): void;
    unwatch(id: number): void;
    /// A seek: show the view the prefix's operations beneath the mount,
    /// and reconcile it at the horizon (a resumable mount).
    replayedRead?(rest: string, found: unknown): void;
    replayedWrite?(rest: string, data: unknown, written: string | undefined): void;
    resume?(): void;
  };
  /// Keep `effect` writes' payloads on the transcript (with `record`).
  recordEffects?: boolean;
  /// The recorded line format (with `record`): `spec12` (default) or
  /// `value-json`, `fw --record`'s own.
  format?: LineFormat;
  /// With `record`: each recorded line once final, in `fw --record`'s
  /// format (`RecordingOptions.sink`).
  sink?: (line: string) => void;
  /// With `sink`: it threw (`RecordingOptions.onSinkError`).
  onSinkError?: (error: unknown) => void;
  /// The block's console (spec 09; console.ts): served at `iso/console`
  /// and behind `iso/stdio`. A whole-run replay never touches it.
  console?: ConsoleSide;
  /// Whether the block's shutdown has been requested (a replay that runs
  /// out then answers `cancelled`, not a divergence).
  shuttingDown?: () => boolean;
  /// The block's configuration, served read-only at `config` (spec 02),
  /// as an assembly's `config` entry for the block is natively.
  config?: Record<string, unknown>;
  /// A replay's (or a seek prefix's) recorded console output — the
  /// payloads of `iso/console/tx`/`err` and `iso/stdio/stdout`/`stderr`
  /// writes a recording kept (`recordEffects`) — as it is replayed.
  onReplayedOutput?: (stream: "tx" | "err", bytes: Uint8Array) => void;
  /// A seek reached its horizon (after the live world reconciled).
  onLive?: () => void;
  /// A turn-driven Block's turn state (spec 16, turns.ts): `iso/turn` is
  /// served, its reads of `iso/turn/woke` bypass the transcript and the
  /// session (the turn line holds the answer), and declared-blocking
  /// reads inside a turn never wait.
  turns?: Turns;
  /// The Block's stamp at each operation (spec 16): stamps every recorded
  /// entry, and is checked against a replayed one.
  stamp?: () => Stamp | undefined;
  /// With `replay`: a seek to a unit (spec 16, *Seek to a unit*, *In any
  /// unit*) — replay turn by turn to the first stopping point at `stamp`
  /// (the primary unit), or at which the counter in `unit` is at least
  /// `at` (a declared unit, or `time` under seeded sources), then hand off
  /// (after holding there, with `pause`, until released). Not with `seek`.
  seekStamp?: SeekStamp;
  /// With `replay` and `replayFrom`: a restore's `until` (spec 16,
  /// *Restoring*) — replay to the operation horizon, or to the first
  /// stopping point at a unit's point, and hand off there. Not with
  /// `seek` or `seekStamp`.
  until?: { operations: number } | UnitPoint;
  /// With `until`: the clock ticks the checkpoint held pending, already in
  /// the restored clock (counted once).
  replayCredit?: bigint;
  /// Host stores wired into the namespace at their prefixes (spec 03; an
  /// instance's imports, instance.ts).
  mounts?: Mount[];
  /// With `replay`: a restore that continues in replay from a checkpoint's
  /// cursor (spec 16, *Restoring*): the first `from` operations are passed
  /// over.
  replayFrom?: number;
  /// The Block's observation Requests (spec 16, *Observation*;
  /// observe.ts): while an observation turn runs, every operation is
  /// outside the run — served live and confined (`observationStore`),
  /// recorded, replayed and witnessed by nothing but `onObservation`.
  observations?: Observations;
  /// The observation log (spec 16, *A separate witness*): every operation
  /// of an observation turn, under `block`.
  onObservation?: (event: SessionEvent) => void;
}

/// What an observation turn may not do (spec 16, *Confined*).
const notObservable = (): StoreError =>
  new StoreError(status.PERMISSION_DENIED, "operation not permitted in an observation turn", {
    kind: "permission_denied",
  });

/// What an observation turn's operations reach (spec 16, *Confined*):
/// beneath `/iso` only `iso/turn/*` and the observation Requests, and host
/// paths whose descriptors declare class `observation` (read live, never
/// pinned, tried once where they park); every write but an observation
/// response, and everything else, refused `permission_denied`.
export function observationStore(iso: HostStore, lens: MetaLens): HostStore {
  return {
    read(path: string): StoreValue | undefined {
      const parts = path.split("/");
      if (parts[0] === "iso") {
        if (parts[1] === "turn") return iso.read(path);
        if (path === "iso/server/observe" || path === "iso/server/observe/pending") return iso.read(path);
        throw notObservable();
      }
      const routed = lens.route(path);
      const descriptor = routed === undefined ? undefined : lens.peek(path);
      if (routed === undefined || descriptor?.class !== "observation" || descriptor.readable === false) {
        throw notObservable();
      }
      const rest = routed.rest.join("/");
      if (descriptor.blocking === true) {
        // Tried once, as in any turn: an observation turn never waits.
        const tried = (routed.mount.store as { tryRead?: (path: string) => TriedRead }).tryRead;
        if (tried === undefined) return undefined;
        const now = tried.call(routed.mount.store, rest);
        return now === WOULD_WAIT ? undefined : now.value;
      }
      return routed.mount.store.read(rest);
    },
    write(path: string, value: StoreValue): string {
      if (/^iso\/server\/observe\/responses\/[^/]+$/.test(path)) return iso.write(path, value);
      throw notObservable();
    },
  };
}

/// The stream an output write's path is, if it is one.
const OUTPUT_PATHS: Record<string, "tx" | "err"> = {
  "iso/console/tx": "tx",
  "iso/console/err": "err",
  "iso/stdio/stdout": "tx",
  "iso/stdio/stderr": "err",
};

/// A recorded output payload as bytes: Bytes, a string's UTF-8, or (from
/// plain spec 12 lines) an array of byte values.
const payloadBytes = (payload: unknown): Uint8Array | undefined => {
  if (payload instanceof Uint8Array) return payload;
  if (typeof payload === "string") return new TextEncoder().encode(payload);
  if (Array.isArray(payload) && payload.every((b) => Number.isInteger(b) && b >= 0 && b < 256)) {
    return Uint8Array.from(payload as number[]);
  }
  return undefined;
};

/// Where a block's configuration is served.
export const CONFIG_MOUNT = "config";

/// A block's configuration: a read-only tree (the native
/// `ReadOnly<MemoryStore>`).
class ConfigStore implements HostStore {
  private readonly root: Record<string, unknown>;

  constructor(root: Record<string, unknown>) {
    this.root = structuredClone(root);
  }

  read(path: string): StoreValue | undefined {
    let at: unknown = this.root;
    for (const key of path === "" ? [] : path.split("/")) {
      if (at === null || typeof at !== "object" || !Object.hasOwn(at, key)) return undefined;
      at = (at as Record<string, unknown>)[key];
    }
    return structuredClone(at) as StoreValue;
  }

  write(path: string): string {
    throw new StoreError(status.PERMISSION_DENIED, `store is read-only (write to ${path})`);
  }
}

/// Where the network profile is granted (spec 15's suggested mount).
export const NETWORK_MOUNT = "services/network";

export interface BlockStore {
  /// The live /iso surface.
  iso: IsoStore;
  /// The block's live namespace (what a seek hands off to).
  namespace: Namespace;
  /// The namespace's meta lens.
  lens: MetaLens;
  /// The store the guest is instantiated over.
  store: HostStore;
  recording?: RecordingStore;
  replaying?: ReplayingStore;
  /// The seeded sources, under determinism (a unit seek's landing
  /// fast-forwards them).
  sources?: SeededSources;
  /// With a restore's `until`: the timers, watches, wake set and terminal
  /// mode the replayed prefix leaves (seeded with the restored ones).
  prefixArms?: PrefixArms;
}

/// Compose a block's boundary store.
///
/// A seek under determinism fast-forwards the live sources past what
/// the replayed prefix consumed (transcript.ts `preambleProfile`, the
/// native rules), so the live continuation answers exactly what a
/// straight run under the same seed would have.
export function createBlockStore(config: BlockStoreConfig): BlockStore {
  const { record, replay, seek, session, determinism } = config;
  const entries = replay === undefined ? undefined : fromJsonl(replay);

  let sources: SeededSources | undefined;
  if (determinism !== undefined) {
    sources = new SeededSources(determinism.seed, determinism.block);
    if (entries !== undefined && seek !== undefined) {
      // The horizon counts operations, as the replay's `until` does.
      const profile = preambleProfile(entries, seek === true ? Infinity : seek);
      sources.fastForward(profile.entropyWords, profile.clockTicks);
    }
  }

  const options: IsoStoreOptions = {
    block: config.block ?? determinism?.block ?? "block",
  };
  if (config.args !== undefined) options.args = config.args;
  if (config.env !== undefined) options.env = config.env;
  if (sources !== undefined) options.sources = sources;
  if (config.mailbox !== undefined) options.mailbox = config.mailbox;
  if (config.mailboxSentAt !== undefined) options.mailboxSentAt = config.mailboxSentAt;
  if (config.onResponse !== undefined) options.onResponse = config.onResponse;
  if (config.onStdio !== undefined) options.onStdio = config.onStdio;
  if (config.onLog !== undefined) options.onLog = config.onLog;
  if (config.console !== undefined) options.console = config.console;
  if (config.turns !== undefined) options.turns = config.turns;
  if (config.shuttingDown !== undefined) options.shuttingDown = config.shuttingDown;
  if (config.observations !== undefined) options.observations = config.observations;
  const network = config.network;
  const mounts: Mount[] = [];
  if (config.config !== undefined) mounts.push({ prefix: CONFIG_MOUNT, store: new ConfigStore(config.config) });
  if (network !== undefined) {
    mounts.push({
      prefix: NETWORK_MOUNT,
      store: network.store,
      resumable: network.resume !== undefined,
      watch: (id, rest, at) => network.watch(id, rest, at),
      unwatch: (id) => network.unwatch(id),
    });
  }
  // Host stores wired into the namespace (an instance's imports).
  for (const mount of config.mounts ?? []) mounts.push(mount);
  const lens = new MetaLens(mounts, entries === undefined && record === true ? "recording" : "live");
  if (mounts.length > 0) options.capabilities = mounts.map((mount) => mount.prefix);
  if (mounts.some((mount) => mount.watch !== undefined)) {
    // Watches on a mount that waits on its paths: each is armed with the
    // mount it routes to; a cancel reaches every such mount (one that never
    // armed the id ignores it).
    options.watchRoute = {
      lens,
      watches: (at) => lens.route(at)?.mount.watch !== undefined,
      arm: (id, at) => {
        const routed = lens.route(at);
        routed?.mount.watch?.(id, routed.rest.join("/"), at);
      },
      cancel: (id) => {
        for (const mount of mounts) mount.unwatch?.(id);
      },
      // A wake-set target tried once before an idle wait (spec 16).
      ready: (at) => {
        const routed = lens.route(at);
        const store = routed?.mount.store;
        const tried = (store as { tryRead?: (path: string) => TriedRead } | undefined)?.tryRead;
        if (store === undefined || tried === undefined) return false;
        try {
          return tried.call(store, (routed as { rest: string[] }).rest.join("/")) !== WOULD_WAIT;
        } catch {
          // A refused or failed target counts as fired, as natively.
          return true;
        }
      },
    };
  }
  const iso = new IsoStore(options);
  const namespace = new Namespace(iso, mounts);
  const turns = config.turns;
  if (turns !== undefined) namespace.turnView = { inTurn: () => turns.inTurn, lens };

  const built: BlockStore = { iso, namespace, lens, store: namespace };
  if (sources !== undefined) built.sources = sources;
  if (entries !== undefined) {
    const replayOptions: ReplayOptions = { lens };
    if (config.replayFrom !== undefined) replayOptions.from = config.replayFrom;
    if (config.stamp !== undefined) replayOptions.stamp = config.stamp;
    if (config.shuttingDown !== undefined) replayOptions.shuttingDown = config.shuttingDown;
    const replayedOutput = config.onReplayedOutput;
    if (replayedOutput !== undefined) {
      replayOptions.onEffect = (path, payload) => {
        const stream = OUTPUT_PATHS[path];
        const bytes = stream === undefined ? undefined : payloadBytes(payload);
        if (stream !== undefined && bytes !== undefined) replayedOutput(stream, bytes);
      };
    }
    if (config.seekStamp !== undefined) {
      if (seek !== undefined) throw new Error("a seek is by operation count or by stamp, not both");
      const point = config.seekStamp;
      const unit: ReplayOptions["unit"] = "stamp" in point ? { at: point.stamp } : { unit: point.unit, at: point.at };
      if (point.pause !== undefined) unit.pause = point.pause;
      replayOptions.unit = unit;
    }
    const until = config.until;
    if (until !== undefined) {
      // A restore's `until` (spec 16, *Restoring*): replay on from the
      // checkpoint's cursor to the horizon, then hand off; the instance
      // decides when it goes live. The prefix's writes beneath a resumable
      // mount, or that a mount judges its own sink writes as recorded, are
      // no peer writes; the prefix's arms join the restored ones.
      if (seek !== undefined || config.seekStamp !== undefined) throw new Error("a restore's until is not a seek");
      replayOptions.live = namespace;
      if ("operations" in until) replayOptions.until = until.operations;
      else replayOptions.unit = until.unit === undefined ? { at: until.at } : { unit: until.unit, at: until.at };
      if (config.replayCredit !== undefined) replayOptions.credit = config.replayCredit;
      const arms = new PrefixArms();
      built.prefixArms = arms;
      // The longest prefix wins, as the namespace routes.
      const routed = (path: string): { mount: Mount; rest: string } | undefined => {
        let found: { mount: Mount; rest: string } | undefined;
        for (const mount of mounts) {
          const rest = path === mount.prefix ? "" : path.startsWith(`${mount.prefix}/`) ? path.slice(mount.prefix.length + 1) : undefined;
          if (rest !== undefined && (found === undefined || mount.prefix.length > found.mount.prefix.length)) found = { mount, rest };
        }
        return found;
      };
      replayOptions.resumable = (path) => {
        const at = routed(path);
        return at !== undefined && (at.mount.resumable === true || at.mount.replaySink?.(at.rest) === true);
      };
      replayOptions.witness = (replayed: Replayed) => {
        arms.observe(replayed);
        const at = routed(replayed.path);
        if (at === undefined) return;
        if (replayed.op === "read") {
          at.mount.replayed?.(at.rest, replayed);
          return;
        }
        // The acknowledgement names the namespace path: the mount is shown
        // its own (as a seek's network is, `beneath`).
        const own = (written: string): string | undefined =>
          written === at.mount.prefix ? "" : written.startsWith(`${at.mount.prefix}/`) ? written.slice(at.mount.prefix.length + 1) : undefined;
        const shown: Replayed = { op: "write", path: replayed.path, data: replayed.data };
        const written = replayed.written === undefined ? undefined : own(replayed.written);
        if (written !== undefined) shown.written = written;
        at.mount.replayed?.(at.rest, shown);
      };
      replayOptions.onHandoff = () => {
        lens.mode = "live";
        config.onLive?.();
      };
    }
    if (seek !== undefined || config.seekStamp !== undefined) {
      // A seek: the network is resumable (spec 12, *Seek*). The prefix's
      // operations beneath it are shown to the view, and at the horizon
      // it reconciles (connections reset; listeners and sockets re-bound,
      // or lost) before the prefix's watches re-arm under the ids the
      // block holds.
      replayOptions.live = namespace;
      if (seek !== true && seek !== undefined) replayOptions.until = seek;
      const arms = new PrefixArms();
      const beneath = (path: string): string | undefined =>
        path === NETWORK_MOUNT ? "" : path.startsWith(`${NETWORK_MOUNT}/`) ? path.slice(NETWORK_MOUNT.length + 1) : undefined;
      replayOptions.resumable = (path) => network?.resume !== undefined && beneath(path) !== undefined;
      replayOptions.witness = (replayed: Replayed) => {
        arms.observe(replayed);
        const rel = beneath(replayed.path);
        if (rel === undefined || network === undefined) return;
        if (replayed.op === "read") network.replayedRead?.(rel, replayed.found);
        else {
          const written = replayed.written === undefined ? undefined : beneath(replayed.written);
          network.replayedWrite?.(rel, replayed.data, written);
        }
      };
      replayOptions.onHandoff = () => {
        network?.resume?.();
        lens.mode = "live";
        // The terminal mode the prefix left (the replay never touched the
        // live console), set live — and the run's end restores it.
        if (arms.consoleMode !== undefined) iso.setTtyMode(arms.consoleMode);
        iso.rearm(arms);
        config.onLive?.();
      };
    }
    built.replaying = new ReplayingStore(entries, replayOptions);
    built.store = built.replaying;
  } else if (record === true) {
    const recording: RecordingOptions = { lens };
    if (config.recordEffects !== undefined) recording.recordEffects = config.recordEffects;
    if (config.format !== undefined) recording.format = config.format;
    if (config.sink !== undefined) recording.sink = config.sink;
    if (config.onSinkError !== undefined) recording.onSinkError = config.onSinkError;
    if (config.stamp !== undefined) recording.stamp = config.stamp;
    if (sources !== undefined) {
      const seeded = sources;
      recording.advance = () => seeded.takeUnrecordedNs();
    }
    built.recording = new RecordingStore(namespace, recording);
    built.store = built.recording;
  }
  if (session !== undefined) {
    // The session tap observes the boundary as the guest sees it —
    // outside the transcript wrapper, linked into it when one exists.
    built.store = tapStore(
      built.store,
      session,
      config.witness ?? (() => {}),
      built.recording ?? built.replaying,
    );
  }
  if (turns !== undefined) {
    // `iso/turn/woke` is not an operation (spec 16): its answer is the
    // turn line's, so it is served from the turn state in every mode —
    // recorded nowhere, replayed from nothing, witnessed by no one.
    const inner = built.store;
    built.store = {
      read: (path) => (path === "iso/turn/woke" || path.startsWith("iso/turn/woke/") ? iso.read(path) : inner.read(path)),
      write: (path, value) => inner.write(path, value),
    };
  }
  const observations = config.observations;
  if (observations !== undefined) {
    // An observation turn's operations are outside the run (spec 16):
    // none reaches the recorder, the replayer or the session tap; each is
    // witnessed in the observation log, `iso/turn/woke` included.
    const inner = built.store;
    const confined = observationStore(iso, lens);
    const witness = config.onObservation;
    const observed = witness === undefined ? confined : tapStore(confined, options.block ?? "block", witness);
    built.store = {
      read: (path) => (observations.observing ? observed.read(path) : inner.read(path)),
      write: (path, value) => (observations.observing ? observed.write(path, value) : inner.write(path, value)),
    };
  }
  return built;
}
