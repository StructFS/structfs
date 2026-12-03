// The package's public entry point: the supported API of the browser
// host, `featherweight-browser-host` on npm. Everything this module does
// not export is internal and may change in any release.
//
// The management store is the API: instances, holds, turns, steps,
// breakpoints, checkpoints and observation are all paths on it, as on the
// reference runtime's `ManagementStore` (isotope/spec/16, *The Management
// Store*; spec 08, no separate management API). The README's *Package*
// section maps each Rust operation to its call here.
//
// Two worker entry points are separate subpaths, since they start serving
// as soon as they load in a worker:
//
// - `featherweight-browser-host/worker`: a resident Block (`WorkerHost`'s
//   `createWorker`);
// - `featherweight-browser-host/net-worker`: the page's network in a worker
//   of its own (the worker `new RemoteNetwork(worker)` drives).

// === The management store: instances, turns, checkpoints, observation ===
export { BROWSER_QUOTA, blockName, checkpointItemPaths, ManagementStore, type ManagementOptions } from "./manage.ts";
export type { BlockStatus, Determinism, InstanceNetwork } from "./instance.ts";

// === Values, errors and the binding ===
export {
  canonicalText,
  GuestContractError,
  instantiate,
  JsonFloat,
  RawJson,
  SERIALIZATIONS,
  status,
  StoreError,
  type ErrorDetail,
  type Guest,
  type GuestManifest,
  type HostStore,
  type InstantiateOptions,
  type Status,
  type StoreValue,
} from "./structfs-host.ts";
export { errorKinds, type ErrorKindRow } from "./errors.ts";
export { decodeValueJson, encodeValueJson, VALUE_JSON } from "./value-json.ts";
export { CBOR, decodeCbor, encodeCbor } from "./cbor.ts";
export { encodeComponent, keyOf } from "./namecode.ts";

// === One Block outside an instance: batch runs and turn-driven Blocks ===
export { IsoStore, type IsoStoreOptions } from "./iso-store.ts";
export { prepareBlock, type BlockRun, type PrepareOptions } from "./run-block.ts";
export type { BlockStoreConfig, SeekStamp } from "./block-store.ts";
export { ReplayKeyMismatch, UnitsMismatch } from "./turns.ts";
export type { Stamp } from "./stamp.ts";

// === Resident Blocks in a worker ===
export { DivergedRun, WorkerHost, type WorkerHostOptions, type WorkerLike } from "./worker-host.ts";

// === Transcripts and the session log (spec 12) ===
export {
  fromJsonl,
  operations,
  preambleProfile,
  RecordingStore,
  ReplayingStore,
  toJsonl,
  type LineFormat,
  type TranscriptLine,
} from "./transcript.ts";
export { SessionLog, type SessionEntry, type SessionEvent } from "./session.ts";

// === The console (spec 09) ===
export { BrowserConsole, CookedLine, GuestConsole, NullConsole, type ConsoleSide } from "./console.ts";

// === The network (spec 15) ===
export {
  BrowserNetwork,
  endpointName,
  instanceNetwork,
  type BrowserNetworkOptions,
  type NetworkGrant,
  type PageConnection,
} from "./net-grant.ts";
// From net-remote.ts, which runs nothing when imported (net-worker.ts, the
// entry that serves, is never part of this module's graph).
export { RemoteNetwork } from "./net-remote.ts";
export { MemoryNetwork } from "./net-store.ts";
export { ResumeView } from "./net-resume.ts";
