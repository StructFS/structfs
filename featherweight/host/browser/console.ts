// A block's console in the browser (isotope/spec/09-posix-closure.md,
// *Console*): the page's terminal — think xterm.js — on one side, a
// guest's `iso/console` on the other.
//
// The guest's worker is parked in Atomics.wait whenever it waits, so it
// can process no postMessage: everything it reads crosses in
// SharedArrayBuffers, as the network channel's answers do.
//
// - **Input** is a `ByteRing` (64 KiB, the native `CONSOLE_BUFFER`), the
//   page its producer: `BrowserConsole.write` resolves once the queue took
//   every byte, so a full queue backs input up into the page (the native
//   pump stops reading stdin while it is full). A one-shot EOF (a
//   terminal's Ctrl-D, `eof()`) is a *mark*: the ring position it was
//   typed at, in a small mark queue beside the ring; one read consumes it
//   and input continues after it. `end()` ends input for good (a pipe's
//   end). Bytes, marks and the end are put in the order they were asked
//   for, so the guest never sees one ahead of another.
// - **Output** is a second `ByteRing` (64 KiB), the guest its producer:
//   `tx` moves a whole chunk or answers `overloaded`, and the room is the
//   ring's — honest, because the page takes bytes only as its reader pulls
//   (`output` is a ReadableStream with no high-water mark). Standard error
//   has a lane of its own (a third ring of frames, each tagged with the
//   stdout position it was written at) and is delivered behind the stdout
//   written before it — up to 64 KiB of it waiting; past that it crosses
//   by postMessage and is delivered at once, ahead (out of order, never
//   lost), as natively.
// - **The terminal**: its size (rows, cols, and a revision counting the
//   changes this console has seen) and mode live in a control block;
//   `resize` takes the next revision; the guest's mode writes reach the
//   page as `onMode` calls — every write, never skipped (a mode applied
//   behind the console's back is put right by the next write).
// - **Waiting**: every page event (bytes, a mark, the end, a resize,
//   output taken, a cancel) bumps one epoch word and notifies it; a guest
//   wait loads the epoch, checks, and parks only on the value it loaded —
//   no lost wakeup. A guest with console watches armed says so in the
//   control block, and the page then nudges its mailbox (one nudge in
//   flight at a time), so a watch fires into the mailbox as natively.
//
// One console serves one block at a time (a second attach is refused);
// the native host terminal's shared raw holds have no page counterpart.

import { ByteRing, createRing } from "./byte-ring.ts";
import { status, StoreError } from "./structfs-host.ts";

/// The console queues' capacity, in bytes (the native `CONSOLE_BUFFER`).
export const CONSOLE_BUFFER = 64 * 1024;

/// The most bytes one `iso/console/rx/{max}` read may ask for.
export const MAX_CONSOLE_READ = CONSOLE_BUFFER;

/// A terminal's input mode.
export type TtyMode = "raw" | "cooked";

/// A terminal's state as `iso/console/tty` reports it.
export interface TtyState {
  mode: TtyMode;
  rows: number;
  cols: number;
  rev: number;
}

/// One piece of a console's output, in the order the guest wrote it.
export interface ConsoleChunk {
  stream: "tx" | "err";
  bytes: Uint8Array;
}

/// What a guest's worker is given to reach its console.
export interface ConsoleInit {
  control: SharedArrayBuffer;
  input: SharedArrayBuffer;
  output: SharedArrayBuffer;
  /// The stderr lane (framed: output position, length, bytes).
  errors: SharedArrayBuffer;
}

/// A stderr frame's header: the stdout position it follows, its length.
const ERR_HEADER = 8;

// The control block: Int32 words, then the mark queue.
const EPOCH = 0;
const FINISHED = 1;
const MARK_W = 2;
const MARK_R = 3;
const TTY = 4;
const ROWS = 5;
const COLS = 6;
const REV = 7;
const MODE = 8;
const WATCHING = 9;
const NUDGED = 10;
const CANCEL = 11;
const MARKS = 16;
/// One-shot EOFs that may wait unread at once; the page holds more.
const MARK_CAP = 256;

const encoder = new TextEncoder();
const decoder = new TextDecoder();

/// A page event happened: wake whatever the guest waits on.
const bump = (control: Int32Array): void => {
  Atomics.add(control, EPOCH, 1);
  Atomics.notify(control, EPOCH);
};

type WaitAsync = (
  array: Int32Array,
  index: number,
  value: number,
) => { async: boolean; value: Promise<string> | string };

/// Resolves once `control[index]` is no longer `seen` (or soon, where the
/// platform has no Atomics.waitAsync).
const changed = async (control: Int32Array, index: number, seen: number): Promise<void> => {
  const waitAsync = (Atomics as unknown as { waitAsync?: WaitAsync }).waitAsync;
  if (waitAsync === undefined) {
    await new Promise((resolve) => setTimeout(resolve, 4));
    return;
  }
  const result = waitAsync(control, index, seen);
  if (result.async) await result.value;
};

const asBytes = (input: Uint8Array | string): Uint8Array =>
  typeof input === "string" ? encoder.encode(input) : input;

type Pending =
  | { kind: "bytes"; bytes: Uint8Array; done: () => void }
  | { kind: "eof" }
  | { kind: "end" };

export interface BrowserConsoleOptions {
  /// A terminal of this size: `tty` reads `tty: true` with it, and raw mode
  /// is available. Without one the console is a pipe (`{tty: false, mode:
  /// "cooked"}`, raw refused).
  tty?: { rows: number; cols: number };
  /// Told the mode the block applies, on every `tty/mode` write it makes
  /// (and `"cooked"` when a block holding it raw stops).
  onMode?: (mode: TtyMode) => void;
}

/// The page's side of a console: input in, output out, the terminal's size
/// announced and its mode observed. Attach it to a block with
/// `WorkerHost.start({console})`.
export class BrowserConsole {
  /// Everything the block writes, `tx` and `err` in the order the native
  /// console delivers them. Bytes are taken from the block's output queue
  /// only as this stream is read, so a page that stops reading stops the
  /// block's `tx` (it answers `overloaded`; `tx/ready` waits).
  readonly output: ReadableStream<ConsoleChunk>;

  private readonly init: ConsoleInit;
  private readonly control: Int32Array;
  private readonly input: ByteRing;
  private readonly out: ByteRing;
  private readonly onMode: BrowserConsoleOptions["onMode"];
  /// The stderr lane: frames of `[after, len, bytes]`, each delivered once
  /// stdout has been taken up to `after`.
  private readonly errs: ByteRing;
  private readonly pending: Pending[] = [];
  private pumping = false;
  private controller: ReadableStreamDefaultController<ConsoleChunk> | undefined;
  /// Wakes a pull waiting for output when stderr arrives or the console
  /// closes.
  private wakeOutput: (() => void) | undefined;
  private attached = false;
  private closed = false;
  private nudge: (() => void) | undefined;
  private applied: TtyMode = "cooked";

  constructor(options: BrowserConsoleOptions = {}) {
    this.init = {
      control: new SharedArrayBuffer((MARKS + MARK_CAP) * 4),
      input: createRing(CONSOLE_BUFFER),
      output: createRing(CONSOLE_BUFFER),
      errors: createRing(CONSOLE_BUFFER),
    };
    this.control = new Int32Array(this.init.control);
    this.input = new ByteRing(this.init.input);
    this.out = new ByteRing(this.init.output);
    this.errs = new ByteRing(this.init.errors);
    this.onMode = options.onMode;
    if (options.tty !== undefined) {
      Atomics.store(this.control, TTY, 1);
      Atomics.store(this.control, ROWS, options.tty.rows);
      Atomics.store(this.control, COLS, options.tty.cols);
    }
    this.output = new ReadableStream<ConsoleChunk>(
      {
        start: (controller) => {
          this.controller = controller;
        },
        pull: (controller) => this.pull(controller),
      },
      { highWaterMark: 0 },
    );
  }

  /// Whether this console is a terminal.
  get isTty(): boolean {
    return Atomics.load(this.control, TTY) === 1;
  }

  /// The mode the block last applied (`"cooked"` until one sets it raw).
  get mode(): TtyMode {
    return this.applied;
  }

  /// The terminal's size and revision; `undefined` for a pipe.
  get size(): { rows: number; cols: number; rev: number } | undefined {
    if (!this.isTty) return undefined;
    return {
      rows: Atomics.load(this.control, ROWS),
      cols: Atomics.load(this.control, COLS),
      rev: Atomics.load(this.control, REV),
    };
  }

  // === input ===

  /// Type `input`: resolves once the block's input queue has taken all of
  /// it (in order with every earlier write, EOF and end). Ignored after
  /// `end()`.
  write(input: Uint8Array | string): Promise<void> {
    const bytes = asBytes(input).slice();
    return new Promise((done) => {
      this.pending.push({ kind: "bytes", bytes, done });
      void this.pump();
    });
  }

  /// A one-shot EOF after everything written so far (a terminal's Ctrl-D
  /// in cooked mode): one read answers EOF there, and input written later
  /// reads after it.
  eof(): void {
    this.pending.push({ kind: "eof" });
    void this.pump();
  }

  /// End the input for good (a pipe's end): once what was written drains,
  /// every read answers EOF.
  end(): void {
    this.pending.push({ kind: "end" });
    void this.pump();
  }

  /// The terminal is now `rows` by `cols`: a different size takes the next
  /// revision and wakes what waits on `tty/size/changed/{rev}`. Ignored for
  /// a pipe, and for the size it already has.
  resize(rows: number, cols: number): void {
    if (!this.isTty) return;
    if (Atomics.load(this.control, ROWS) === rows && Atomics.load(this.control, COLS) === cols) return;
    Atomics.store(this.control, ROWS, rows);
    Atomics.store(this.control, COLS, cols);
    Atomics.add(this.control, REV, 1);
    this.changed();
  }

  /// Move what is pending into the guest's queue, in order, as room
  /// allows; one pump runs at a time.
  private async pump(): Promise<void> {
    if (this.pumping) return;
    this.pumping = true;
    try {
      for (;;) {
        const next = this.pending[0];
        if (next === undefined) return;
        if (Atomics.load(this.control, FINISHED) === 1) {
          // Ended: later input is ignored (as natively), its writes resolved.
          this.pending.shift();
          if (next.kind === "bytes") next.done();
          continue;
        }
        if (next.kind === "bytes") {
          const n = this.input.tryWrite(next.bytes);
          if (n > 0) this.changed();
          if (n === next.bytes.length) {
            this.pending.shift();
            next.done();
            continue;
          }
          next.bytes = next.bytes.subarray(n);
          await this.input.waitRoom(1);
          continue;
        }
        if (next.kind === "eof") {
          const written = Atomics.load(this.control, MARK_W);
          const read = Atomics.load(this.control, MARK_R);
          if (((written - read) >>> 0) >= MARK_CAP) {
            await changed(this.control, MARK_R, read);
            continue;
          }
          Atomics.store(this.control, MARKS + ((written >>> 0) % MARK_CAP), this.input.written() | 0);
          Atomics.store(this.control, MARK_W, (written + 1) | 0);
          this.pending.shift();
          this.changed();
          continue;
        }
        Atomics.store(this.control, FINISHED, 1);
        this.pending.shift();
        this.changed();
      }
    } finally {
      this.pumping = false;
    }
  }

  /// After a page event: wake the guest's waits, and nudge its mailbox when
  /// it has console watches armed (one nudge in flight at a time).
  private changed(): void {
    bump(this.control);
    if (
      this.nudge !== undefined &&
      Atomics.load(this.control, WATCHING) !== 0 &&
      Atomics.compareExchange(this.control, NUDGED, 0, 1) === 0
    ) {
      this.nudge();
    }
  }

  // === output ===

  private emit(controller: ReadableStreamDefaultController<ConsoleChunk>, chunk: ConsoleChunk): void {
    controller.enqueue(chunk);
  }

  /// One chunk for a reader that asked: stderr whose turn it is, else the
  /// stdout before the next stderr — waiting for either. Stdout's count is
  /// loaded before the stderr lane, the reverse of the order the guest
  /// writes them in, so no stdout written after a stderr is taken ahead of
  /// it.
  private async pull(controller: ReadableStreamDefaultController<ConsoleChunk>): Promise<void> {
    for (;;) {
      // What has been written, loaded before looking: a write after the
      // look changes it, so the wait below cannot miss it.
      const outSeen = this.out.written();
      const errSeen = this.errs.written();
      const available = this.out.available();
      const err = this.errs.peek(ERR_HEADER);
      if (err.length === ERR_HEADER) {
        const view = new DataView(err.buffer, err.byteOffset, ERR_HEADER);
        const before = (view.getUint32(0, true) - this.out.taken()) >>> 0;
        if (before === 0) {
          const frame = this.errs.tryRead(ERR_HEADER + view.getUint32(4, true));
          if (frame !== undefined) {
            this.emit(controller, { stream: "err", bytes: frame.subarray(ERR_HEADER) });
          }
          return;
        }
        if (this.take(controller, Math.min(available, before))) return;
      } else if (this.take(controller, available)) return;
      if (this.closed) {
        controller.close();
        return;
      }
      await Promise.race([
        this.out.waitData(outSeen),
        this.errs.waitData(errSeen),
        new Promise<void>((resolve) => {
          this.wakeOutput = resolve;
        }),
      ]);
      this.wakeOutput = undefined;
    }
  }

  /// Take `n` stdout bytes (if any) as one chunk.
  private take(controller: ReadableStreamDefaultController<ConsoleChunk>, n: number): boolean {
    if (n <= 0) return false;
    const bytes = this.out.tryRead(n);
    // Room freed: tx/ready can answer.
    this.changed();
    if (bytes !== undefined) this.emit(controller, { stream: "tx", bytes });
    return true;
  }

  /// Standard error that did not fit the stderr lane (64 KiB of it already
  /// waits behind a stuck reader): out at once, ahead of the stdout queued —
  /// out of order, never lost.
  receiveErr(bytes: Uint8Array): void {
    if (bytes.length === 0) return;
    this.controller?.enqueue({ stream: "err", bytes });
  }

  /// No more output will be read: the output stream ends once what is
  /// queued is read, and the console attaches to no further block.
  close(): void {
    this.closed = true;
    this.wakeOutput?.();
  }

  // === the host's side ===

  /// Attach to a block's worker: the buffers it reaches the console by.
  /// `nudge` wakes its mailbox (a watch may be ready). Refused while
  /// another block is attached, or once closed.
  attach(nudge: () => void): ConsoleInit {
    if (this.closed) throw new Error("the console is closed");
    if (this.attached) throw new Error("the console is already attached to a running block");
    this.attached = true;
    this.nudge = nudge;
    Atomics.store(this.control, CANCEL, 0);
    Atomics.store(this.control, WATCHING, 0);
    Atomics.store(this.control, NUDGED, 0);
    Atomics.store(this.control, MODE, 0);
    return this.init;
  }

  /// The block stopped: its hold on raw mode ends (the terminal is cooked
  /// again) and the console is free for another block.
  detach(): void {
    if (!this.attached) return;
    this.attached = false;
    this.nudge = undefined;
    this.cancelWaits();
    if (this.isTty && this.applied === "raw") this.applyMode("cooked");
    Atomics.store(this.control, MODE, 0);
  }

  /// End the guest's console waits (`cancelled`): the block is shutting
  /// down.
  cancelWaits(): void {
    Atomics.store(this.control, CANCEL, 1);
    bump(this.control);
  }

  /// The block applied `mode`.
  applyMode(mode: TtyMode): void {
    this.applied = mode;
    this.onMode?.(mode);
  }

  /// A nudge the block's mailbox took: the next event may nudge again.
  nudged(): void {
    Atomics.store(this.control, NUDGED, 0);
  }
}

const NO_RAW = "console/tty/mode: not a terminal, so it has no raw mode";
const NO_RESIZE = "console/tty/size/changed: not a terminal, so its size never changes";
const INTERRUPTED = "console wait interrupted by shutdown";

/// What a block's `iso/console` is served from: the page's console
/// (`GuestConsole`), or none (`NullConsole`: at EOF, no terminal, output
/// that never fills).
export interface ConsoleSide {
  /// Whether a console is attached: then `read iso` lists it and
  /// `iso/stdio` reads and writes through it.
  readonly attached: boolean;
  isTty(): boolean;
  /// Up to `max` bytes without parking: `undefined` when nothing has
  /// arrived yet, empty bytes at EOF (consuming a one-shot one).
  tryRead(max: number): Uint8Array | undefined;
  /// The bytes a read would take now, and whether it would answer EOF.
  readiness(): { readable: number; eof: boolean };
  /// Park until a read would answer.
  ready(): { readable: number; eof: boolean };
  /// The next line, parking until it is whole: `null` at EOF.
  readLine(): string | null;
  tty(): TtyState | undefined;
  mode(): TtyMode;
  /// A `tty/mode` write: raw takes this block's hold, cooked lets it go.
  setMode(mode: TtyMode): void;
  /// Park until the size's revision differs from `rev`.
  sizeChanged(rev: bigint): TtyState;
  /// The bytes a `tx` write takes now.
  room(): number;
  /// `tx`: the whole chunk, or `overloaded`.
  write(bytes: Uint8Array): void;
  /// A `stdio/stdout` line: all of it, parking for room.
  writeLine(bytes: Uint8Array): void;
  /// `err` (and `stdio/stderr`): never parks.
  writeErr(bytes: Uint8Array): void;
  /// Park until `tx` has room; the room then.
  outputReady(): number;
  /// Whether console watches are armed (the page then nudges the mailbox).
  watching(armed: boolean): void;
  /// The mailbox took a nudge.
  nudged(): void;
}

/// No console attached: input at EOF, no terminal, output that never fills
/// (written to `onOut`).
export class NullConsole implements ConsoleSide {
  readonly attached = false;
  private readonly onOut: (stream: "stdout" | "stderr", bytes: Uint8Array) => void;

  constructor(onOut: (stream: "stdout" | "stderr", bytes: Uint8Array) => void = () => {}) {
    this.onOut = onOut;
  }

  isTty(): boolean {
    return false;
  }
  tryRead(): Uint8Array {
    return new Uint8Array(0);
  }
  readiness(): { readable: number; eof: boolean } {
    return { readable: 0, eof: true };
  }
  ready(): { readable: number; eof: boolean } {
    return this.readiness();
  }
  readLine(): null {
    return null;
  }
  tty(): undefined {
    return undefined;
  }
  mode(): TtyMode {
    return "cooked";
  }
  setMode(mode: TtyMode): void {
    if (mode === "raw") throw new StoreError(status.CONFLICT, NO_RAW);
  }
  sizeChanged(): TtyState {
    throw new StoreError(status.CONFLICT, NO_RESIZE);
  }
  room(): number {
    return CONSOLE_BUFFER;
  }
  write(bytes: Uint8Array): void {
    if (bytes.length > 0) this.onOut("stdout", bytes);
  }
  writeLine(bytes: Uint8Array): void {
    this.write(bytes);
  }
  writeErr(bytes: Uint8Array): void {
    if (bytes.length > 0) this.onOut("stderr", bytes);
  }
  outputReady(): number {
    return CONSOLE_BUFFER;
  }
  watching(): void {}
  nudged(): void {}
}

/// The guest's side of a page's console (in the block's worker): the
/// native `Console` and `ConsoleOutput` semantics over the shared buffers.
/// Its parking reads use Atomics.wait, so they run in a worker (or Node).
export class GuestConsole implements ConsoleSide {
  readonly attached = true;
  private readonly control: Int32Array;
  private readonly input: ByteRing;
  private readonly out: ByteRing;
  private readonly errs: ByteRing;
  private readonly post: (message: GuestConsoleMessage) => void;
  /// Whether this block holds the terminal raw.
  private holding = false;

  constructor(init: ConsoleInit, post: (message: GuestConsoleMessage) => void) {
    this.control = new Int32Array(init.control);
    this.input = new ByteRing(init.input);
    this.out = new ByteRing(init.output);
    this.errs = new ByteRing(init.errors);
    this.post = post;
  }

  isTty(): boolean {
    return Atomics.load(this.control, TTY) === 1;
  }

  /// Park until `ready()` answers something, as one wait on the epoch.
  private park<T>(check: () => T | undefined, interrupted = INTERRUPTED): T {
    for (;;) {
      const epoch = Atomics.load(this.control, EPOCH);
      const answer = check();
      if (answer !== undefined) return answer;
      if (Atomics.load(this.control, CANCEL) !== 0) {
        throw new StoreError(status.CANCELLED, interrupted);
      }
      Atomics.wait(this.control, EPOCH, epoch);
    }
  }

  /// The input's state, loaded in the order the page writes it (the end,
  /// then bytes, then marks), so nothing is seen ahead of what came first.
  private state(): { finished: boolean; available: number; mark: number | undefined } {
    const finished = Atomics.load(this.control, FINISHED) === 1;
    const available = this.input.available();
    const read = Atomics.load(this.control, MARK_R);
    const marks = (Atomics.load(this.control, MARK_W) - read) >>> 0;
    const mark =
      marks === 0 ? undefined : Atomics.load(this.control, MARKS + ((read >>> 0) % MARK_CAP)) >>> 0;
    return { finished, available, mark };
  }

  /// The bytes before the next one-shot EOF: what one read may take.
  private readable(available: number, mark: number | undefined): number {
    return mark === undefined ? available : (mark - this.input.taken()) >>> 0;
  }

  private atMark(mark: number | undefined): boolean {
    return mark !== undefined && mark === this.input.taken();
  }

  private popMark(): void {
    Atomics.add(this.control, MARK_R, 1);
    Atomics.notify(this.control, MARK_R);
  }

  tryRead(max: number): Uint8Array | undefined {
    const { finished, available, mark } = this.state();
    if (this.atMark(mark)) {
      this.popMark();
      return new Uint8Array(0);
    }
    if (available === 0) return finished ? new Uint8Array(0) : undefined;
    return this.input.tryRead(Math.min(max, this.readable(available, mark)));
  }

  readiness(): { readable: number; eof: boolean } {
    const { finished, available, mark } = this.state();
    if (this.atMark(mark) || (finished && available === 0)) return { readable: 0, eof: true };
    return { readable: this.readable(available, mark), eof: false };
  }

  ready(): { readable: number; eof: boolean } {
    return this.park(() => {
      const ready = this.readiness();
      return ready.readable > 0 || ready.eof ? ready : undefined;
    });
  }

  /// The next line without parking: `undefined` while none is whole,
  /// `null` at EOF (consuming a one-shot one), the line otherwise — without
  /// its LF or CRLF, invalid UTF-8 replaced. What is left before an EOF is
  /// a last line; a line as long as the queue is answered as it stands.
  tryLine(): string | null | undefined {
    const { finished, available, mark } = this.state();
    const readable = this.readable(available, mark);
    const ahead = this.input.peek(readable);
    const newline = ahead.indexOf(0x0a);
    const whole = finished || mark !== undefined || available >= this.input.capacity || newline >= 0;
    if (!whole) return undefined;
    if (this.atMark(mark)) {
      this.popMark();
      return null;
    }
    if (available === 0) return null;
    let line = this.input.tryRead(newline >= 0 ? newline + 1 : readable) ?? new Uint8Array(0);
    if (newline >= 0) {
      line = line.subarray(0, line.length - 1);
      if (line[line.length - 1] === 0x0d) line = line.subarray(0, line.length - 1);
    }
    return decoder.decode(line);
  }

  readLine(): string | null {
    const line = this.park(() => {
      const line = this.tryLine();
      return line === undefined ? undefined : { line };
    }, "stdin read interrupted by shutdown");
    return line.line;
  }

  tty(): TtyState | undefined {
    if (!this.isTty()) return undefined;
    return {
      mode: this.mode(),
      rows: Atomics.load(this.control, ROWS),
      cols: Atomics.load(this.control, COLS),
      rev: Atomics.load(this.control, REV),
    };
  }

  mode(): TtyMode {
    return this.isTty() && Atomics.load(this.control, MODE) === 1 ? "raw" : "cooked";
  }

  /// Raw takes this block's hold (once), cooked lets it go; either way the
  /// mode is applied to the page's terminal again.
  setMode(mode: TtyMode): void {
    if (!this.isTty()) {
      if (mode === "raw") throw new StoreError(status.CONFLICT, NO_RAW);
      return;
    }
    this.holding = mode === "raw";
    Atomics.store(this.control, MODE, this.holding ? 1 : 0);
    this.post({ type: "console-mode", mode });
  }

  sizeChanged(rev: bigint): TtyState {
    if (!this.isTty()) throw new StoreError(status.CONFLICT, NO_RESIZE);
    return this.park(() => {
      const state = this.tty();
      return state !== undefined && BigInt(state.rev) !== rev ? state : undefined;
    });
  }

  room(): number {
    return this.out.room();
  }

  write(bytes: Uint8Array): void {
    if (bytes.length === 0) return;
    const room = this.out.room();
    if (bytes.length > room) {
      throw new StoreError(
        status.OVERLOADED,
        `console/tx: ${bytes.length} bytes do not fit the room of ${room} (read tx/room, or wait on tx/ready)`,
      );
    }
    this.out.writeAll(bytes);
  }

  writeLine(bytes: Uint8Array): void {
    for (let at = 0; at < bytes.length; at += CONSOLE_BUFFER) {
      const chunk = bytes.subarray(at, at + CONSOLE_BUFFER);
      this.park(() => (this.out.room() >= chunk.length ? true : undefined));
      this.out.writeAll(chunk);
    }
  }

  /// Behind the stdout written before it, in the stderr lane — while it
  /// fits; past that (64 KiB of stderr waiting behind a stuck reader) out
  /// at once by message, ahead: out of order, never lost.
  writeErr(bytes: Uint8Array): void {
    if (bytes.length === 0) return;
    const frame = new Uint8Array(ERR_HEADER + bytes.length);
    const view = new DataView(frame.buffer);
    view.setUint32(0, this.out.written(), true);
    view.setUint32(4, bytes.length, true);
    frame.set(bytes, ERR_HEADER);
    if (!this.errs.writeAll(frame)) this.post({ type: "console-err", bytes: bytes.slice() });
  }

  outputReady(): number {
    return this.park(() => {
      const room = this.out.room();
      return room > 0 ? room : undefined;
    });
  }

  watching(armed: boolean): void {
    Atomics.store(this.control, WATCHING, armed ? 1 : 0);
  }

  nudged(): void {
    Atomics.store(this.control, NUDGED, 0);
  }

  /// Whether this block holds the terminal raw.
  holdsRaw(): boolean {
    return this.holding;
  }
}

/// What a guest's console tells the page (through its worker's messages).
export type GuestConsoleMessage =
  | { type: "console-mode"; mode: TtyMode }
  | { type: "console-err"; bytes: Uint8Array };
