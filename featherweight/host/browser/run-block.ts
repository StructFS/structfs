// Run one block to its end: instantiate the guest, read its manifest,
// compose its boundary (block-store.ts), check its replay key, and drive
// it — through `run`, or in turns when it exports `turn` (spec 16,
// turns.ts). worker.ts runs a resident block this way; tests and
// test/record-fixture.ts run a batch one.

import { createBlockStore, type BlockStore, type BlockStoreConfig } from "./block-store.ts";
import { instantiate, type Guest, type GuestManifest, type HostStore, type InstantiateOptions } from "./structfs-host.ts";
import { checkReplayKey, driveTurns, turnDeclaration, Turns, type DriveOptions, type TurnSpec } from "./turns.ts";

export interface BlockRun {
  guest: Guest;
  manifest: GuestManifest;
  built: BlockStore;
  /// The turn declaration, for a turn-driven block.
  spec?: TurnSpec;
  turns?: Turns;
  /// Drive the block to its end: its exit code.
  run(): number;
}

export interface PrepareOptions extends InstantiateOptions {
  /// Drive options a host adds (the stop-hold release, the session
  /// witness of turn lines, immediate shutdown, the meter).
  drive?: Partial<Pick<DriveOptions, "release" | "witness" | "cancelled" | "meter">>;
}

/// Instantiate `wasm` and compose its boundary from `config`. The store
/// is composed after the manifest is read, since a turn-driven block's
/// surface differs (`iso/turn`, stamps); the guest's imports reach it
/// through a forwarding store, and nothing calls them before `run`.
export async function prepareBlock(
  wasm: BufferSource,
  config: BlockStoreConfig,
  options: PrepareOptions = {},
): Promise<BlockRun> {
  let target: HostStore | undefined;
  const forward: HostStore = {
    read: (path) => (target as HostStore).read(path),
    write: (path, value) => (target as HostStore).write(path, value),
  };
  const guest = await instantiate(wasm, forward, options);
  const manifest = guest.manifest();
  const spec = turnDeclaration(manifest, guest.exportsTurn);
  const composed: BlockStoreConfig = { ...config, stamp: () => guest.stamp() };
  let turns: Turns | undefined;
  if (spec !== undefined) {
    turns = new Turns(spec.unit);
    composed.turns = turns;
  }
  const built = createBlockStore(composed);
  target = built.store;
  // Before the block starts: a recording opens with its compat record, a
  // replay of another artifact's transcript is refused.
  checkReplayKey(manifest, built);
  const prepared: BlockRun = {
    guest,
    manifest,
    built,
    run: () => {
      if (spec === undefined || turns === undefined) return guest.run();
      const drive: DriveOptions = {
        guest,
        spec,
        turns,
        recording: built.recording,
        replaying: built.replaying,
        idleWait: () => built.iso.idleWait(),
        idleReturned: () => built.iso.fixWake(),
        landed: (profile) => built.sources?.fastForward(profile.entropyWords, profile.clockTicks),
        // Only a shutdown releases a hold in this stage: a batch run has
        // no one to ask for one, so a hold is released at once, as a
        // shutdown — which the Block then sees requested.
        release: () => built.iso.requestShutdown(),
        ...options.drive,
      };
      return driveTurns(drive);
    },
  };
  if (spec !== undefined) prepared.spec = spec;
  if (turns !== undefined) prepared.turns = turns;
  return prepared;
}
