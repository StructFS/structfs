// The store a hosted block runs against: its /iso surface, wrapped for
// transcripts (spec 12) and the session tap as requested. worker.ts
// builds every resident block's boundary here; factored out so the
// composition — the seek fast-forward in particular — is testable
// without a worker or a guest.

import { SeededSources } from "./determinism.ts";
import { IsoStore, type IsoStoreOptions } from "./iso-store.ts";
import { MetaLens, type Mount } from "./meta-lens.ts";
import { Namespace } from "./namespace.ts";
import { tapStore, type SessionEvent } from "./session.ts";
import { type HostStore } from "./structfs-host.ts";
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
} from "./transcript.ts";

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
}

/// Where the network profile is granted (spec 15's suggested mount).
export const NETWORK_MOUNT = "services/network";

export interface BlockStore {
  /// The live /iso surface.
  iso: IsoStore;
  /// The block's live namespace (what a seek hands off to).
  namespace: HostStore;
  /// The namespace's meta lens.
  lens: MetaLens;
  /// The store the guest is instantiated over.
  store: HostStore;
  recording?: RecordingStore;
  replaying?: ReplayingStore;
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
      const prefix = seek === true ? entries : entries.slice(0, seek);
      const profile = preambleProfile(prefix);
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
  if (config.onResponse !== undefined) options.onResponse = config.onResponse;
  if (config.onStdio !== undefined) options.onStdio = config.onStdio;
  if (config.onLog !== undefined) options.onLog = config.onLog;
  const network = config.network;
  const mounts: Mount[] = network === undefined ? [] : [{ prefix: NETWORK_MOUNT, store: network.store }];
  const lens = new MetaLens(mounts, entries === undefined && record === true ? "recording" : "live");
  if (network !== undefined) {
    options.capabilities = [NETWORK_MOUNT];
    options.watchRoute = {
      lens,
      arm: (id, at) => network.watch(id, at.slice(NETWORK_MOUNT.length + 1), at),
      cancel: (id) => network.unwatch(id),
    };
  }
  const iso = new IsoStore(options);
  const namespace = new Namespace(iso, mounts);

  const built: BlockStore = { iso, namespace, lens, store: namespace };
  if (entries !== undefined) {
    const replayOptions: ReplayOptions = { lens };
    if (seek !== undefined) {
      // A seek: the network is resumable (spec 12, *Seek*). The prefix's
      // operations beneath it are shown to the view, and at the horizon
      // it reconciles (connections reset; listeners and sockets re-bound,
      // or lost) before the prefix's watches re-arm under the ids the
      // block holds.
      replayOptions.live = namespace;
      if (seek !== true) replayOptions.until = seek;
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
        iso.rearm(arms.watches);
      };
    }
    built.replaying = new ReplayingStore(entries, replayOptions);
    built.store = built.replaying;
  } else if (record === true) {
    const recording: RecordingOptions = { lens };
    if (config.recordEffects !== undefined) recording.recordEffects = config.recordEffects;
    if (config.format !== undefined) recording.format = config.format;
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
  return built;
}
