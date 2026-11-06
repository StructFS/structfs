// The store a hosted block runs against: its /iso surface, wrapped for
// transcripts (spec 12) and the session tap as requested. worker.ts
// builds every resident block's boundary here; factored out so the
// composition — the seek fast-forward in particular — is testable
// without a worker or a guest.

import { SeededSources } from "./determinism.ts";
import { IsoStore, type IsoStoreOptions } from "./iso-store.ts";
import { tapStore, type SessionEvent } from "./session.ts";
import { type HostStore } from "./structfs-host.ts";
import {
  fromJsonl,
  preambleProfile,
  RecordingStore,
  ReplayingStore,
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
}

export interface BlockStore {
  /// The live /iso surface (what a seek hands off to).
  iso: IsoStore;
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
  const iso = new IsoStore(options);

  const built: BlockStore = { iso, store: iso };
  if (entries !== undefined) {
    const replayOptions =
      seek === undefined
        ? {}
        : seek === true
          ? { live: iso as HostStore }
          : { until: seek, live: iso as HostStore };
    built.replaying = new ReplayingStore(entries, replayOptions);
    built.store = built.replaying;
  } else if (record === true) {
    built.recording = new RecordingStore(iso);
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
