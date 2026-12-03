// Run one block to its end: instantiate the guest, read its manifest,
// compose its boundary (block-store.ts), check its replay key, and drive
// it — through `run`, or in turns when it exports `turn` (spec 16,
// turns.ts). worker.ts runs a resident block this way; tests and
// test/record-fixture.ts run a batch one.

import { createBlockStore, type BlockStore, type BlockStoreConfig } from "./block-store.ts";
import { instantiate, type Guest, type GuestManifest, type HostStore, type InstantiateOptions } from "./structfs-host.ts";
import {
  checkReplayKey,
  driveTurns,
  stampReader,
  turnDeclaration,
  Turns,
  type DriveOptions,
  type TurnGuest,
  type TurnSpec,
} from "./turns.ts";
import { moduleExports } from "./wasm-module.ts";

/// A module's bytes, when given as bytes (a compiled module's are not).
function bytesOf(wasm: BufferSource | WebAssembly.Module): Uint8Array | undefined {
  if (wasm instanceof WebAssembly.Module) return undefined;
  if (wasm instanceof ArrayBuffer) return new Uint8Array(wasm);
  return new Uint8Array(wasm.buffer, wasm.byteOffset, wasm.byteLength);
}

/** A Block instantiated and composed by `prepareBlock`, ready to run. */
export interface BlockRun {
  /** The instantiated guest. */
  guest: Guest;
  /** Its manifest. */
  manifest: GuestManifest;
  /** Its composed boundary: the store, and the recording when `record`. */
  built: BlockStore;
  /** The turn declaration, for a turn-driven block. */
  spec?: TurnSpec;
  /** The turn state, for a turn-driven block. */
  turns?: Turns;
  /** Drive the block to its end (its turns, or `run`): its exit code. */
  run(): number;
}

/** How `prepareBlock` instantiates and drives a Block. */
export interface PrepareOptions extends InstantiateOptions {
  /**
   * Drive options a host adds (the stop-hold release, the session
   * witness of turn lines, immediate shutdown, the meter).
   */
  drive?: Partial<Pick<DriveOptions, "release" | "witness" | "cancelled" | "meter">>;
}

/**
 * Instantiate `wasm` and compose its boundary from `config`: one Block
 * outside an instance, in a batch run. The store is composed after the
 * manifest is read, since a turn-driven block's surface differs
 * (`iso/turn`, stamps); the guest's imports reach it through a forwarding
 * store, and nothing calls them before `run`.
 */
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
  const text = guest.manifestText();
  const declared: { text?: string; exports?: ReturnType<typeof moduleExports>; initialBytes?: number } = {
    initialBytes: guest.initialBytes,
  };
  if (text !== undefined) declared.text = text;
  const bytes = bytesOf(wasm);
  if (bytes !== undefined) declared.exports = moduleExports(bytes);
  const spec = turnDeclaration(manifest, guest.exportsTurn, declared);
  // The stamp is every declared unit's counter (spec 16, *The stamp*).
  const stamp = stampReader(spec, guest);
  const composed: BlockStoreConfig = { ...config, stamp };
  let turns: Turns | undefined;
  if (spec !== undefined) {
    turns = new Turns(spec.unit);
    composed.turns = turns;
  }
  const built = createBlockStore(composed);
  target = built.store;
  // Before the block starts: a recording opens with its compat record, a
  // replay of another artifact's transcript (or unit declaration) is
  // refused.
  checkReplayKey(manifest, built, spec);
  const prepared: BlockRun = {
    guest,
    manifest,
    built,
    run: () => {
      if (spec === undefined || turns === undefined) return guest.run();
      const turnGuest: TurnGuest = { turn: (budget) => guest.turn(budget), stamp };
      if (guest.turnLimit !== undefined) turnGuest.turnLimit = (unit, n) => guest.turnLimit?.(unit, n);
      const drive: DriveOptions = {
        guest: turnGuest,
        spec,
        clock: () => built.sources?.peekMonotonicNs(),
        advanceClockTo: (at) => built.sources?.advanceMonotonicTo(at),
        turns,
        recording: built.recording,
        replaying: built.replaying,
        idleWait: () => built.iso.idleWait(),
        idleReturned: () => built.iso.fixWake(),
        landed: (profile) => built.sources?.fastForward(profile.entropyWords, profile.clockTicks),
        // Outside an instance only a shutdown ends a hold: a batch run has
        // no one to ask for one, so a held Block is shut down at once, and
        // ends at its gate.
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
