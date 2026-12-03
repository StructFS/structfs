// The session log: assembly-wide forensics for the browser host
// (isotope/spec/12-determinism.md), in the native runtime's format.
//
// One arrival-order witness of every boundary operation across every
// block this page runs: `{seq, block, op, path, outcome, entry?}` per
// line, `entry` linking into the block's transcript when one is kept
// or consumed. Observation-class: the log answers nothing, replay
// never reads it, and appending never fails the operation observed.
//
// For blocks resident in workers, entries stream to the main thread as
// they happen and the session log assigns `seq` on arrival — the main
// thread is the witness, and cross-worker order is the order it saw,
// exactly the honest claim a shared capture handle can make.

import {
  canonicalText,
  type HostStore,
  type StoreValue,
} from "./structfs-host.ts";
import { kindOf } from "./transcript.ts";

/** One boundary operation, as the session witnessed it. */
export interface SessionEntry {
  seq: number;
  block: string;
  /// A turn-driven Block's turn and turned lines (spec 16) are witnessed
  /// as `turn` (outcome `turn`) and `turned` (`turned:<result>`) at
  /// `iso/turn`.
  op: "read" | "write" | "turn" | "turned";
  path: string;
  /// `found`, `absent`, `wrote`, or `failed:<kind>`.
  outcome: string;
  entry?: number;
}

/** A witnessed operation before the session assigns its place. */
export type SessionEvent = Omit<SessionEntry, "seq">;

/// A transcript-shaped position source: both RecordingStore and
/// ReplayingStore satisfy it.
export interface Positioned {
  position(): number;
  /// After an operation: the line it occupied or consumed (a repeat line,
  /// for every operation it stands for), or undefined for none. When
  /// present, it is the link; otherwise `position()` before the operation.
  linked?(): number | undefined;
  /// A seek that reached its horizon: live operations link to nothing.
  handedOff?(): boolean;
}

/**
 * The session log (spec 12): an arrival-order timeline across every block
 * the page runs. Witness into it (`witness`, `tap`), read it as JSONL.
 */
export class SessionLog {
  readonly entries: SessionEntry[] = [];

  /// Witness one event, assigning its arrival order.
  witness(event: SessionEvent): void {
    this.entries.push({ seq: this.entries.length, ...event });
  }

  /// The log as JSONL, one entry per line — the native format, in
  /// canonical form (keys sorted as the native BTreeMap sorts them).
  jsonl(): string {
    return this.entries.length === 0
      ? ""
      : `${this.entries.map((entry) => canonicalText(entry)).join("\n")}\n`;
  }

  /// Wrap a store so every operation through it is witnessed under
  /// `block`. See [`tapStore`].
  tap(store: HostStore, block: string, positioned?: Positioned): HostStore {
    return tapStore(store, block, (event) => this.witness(event), positioned);
  }
}

/// Wrap a store so every operation through it is reported to `witness`
/// — transparent, Inspector-style: the store's answers pass through
/// unchanged, and witnessing never fails an operation. `positioned` (a
/// Recording/ReplayingStore) links events into the block's transcript.
/// A worker taps with a forwarding witness and the main thread's
/// [`SessionLog`] assigns arrival order.
export function tapStore(
  store: HostStore,
  block: string,
  witness: (event: SessionEvent) => void,
  positioned?: Positioned,
): HostStore {
  const observe = (event: SessionEvent): void => {
    try {
      witness(event);
    } catch {
      // Forensics must never change the run it observes.
    }
  };
  // Before the operation: whether it links at all (a seek handed off links
  // nothing), and the fallback link. After it: the line it took, when the
  // positioned store says.
  const before = (): { live: boolean; position?: number } =>
    positioned === undefined || positioned.handedOff?.() === true
      ? { live: true }
      : { live: false, position: positioned.position() };
  const link = (taken: { live: boolean; position?: number }): { entry?: number } => {
    if (taken.live || positioned === undefined) return {};
    if (positioned.linked === undefined) return { entry: taken.position as number };
    const line = positioned.linked();
    return line === undefined ? {} : { entry: line };
  };
  return {
    read(path: string): StoreValue | undefined {
      const taken = before();
      try {
        const value = store.read(path);
        observe({
          block,
          op: "read",
          path,
          outcome: value === undefined ? "absent" : "found",
          ...link(taken),
        });
        return value;
      } catch (error) {
        observe({
          block,
          op: "read",
          path,
          outcome: `failed:${kindOf(error)}`,
          ...link(taken),
        });
        throw error;
      }
    },
    write(path: string, value: StoreValue): string {
      const taken = before();
      try {
        const result = store.write(path, value);
        observe({ block, op: "write", path, outcome: "wrote", ...link(taken) });
        return result;
      } catch (error) {
        observe({
          block,
          op: "write",
          path,
          outcome: `failed:${kindOf(error)}`,
          ...link(taken),
        });
        throw error;
      }
    },
  };
}
