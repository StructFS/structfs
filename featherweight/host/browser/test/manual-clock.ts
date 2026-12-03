// Clocks a test moves itself, for the tests whose spans would otherwise
// be on the wall clock: what a test arms and checks then passes only as
// the test says, however long a loaded machine takes between two of its
// lines. Both stand in for `performance.now` (which `sharedClock`, an
// instance's live clock and its timers read), and put it back after.

/// Replace `performance.now` with `read` for the length of `body` (until
/// the promise it returns settles).
export function standIn<T>(read: () => number, body: () => T): T {
  Object.defineProperty(performance, "now", { configurable: true, writable: true, value: read });
  let async = false;
  try {
    const result = body();
    if (result instanceof Promise) {
      async = true;
      return result.finally(() => delete (performance as { now?: unknown }).now) as T;
    }
    return result;
  } finally {
    if (!async) delete (performance as { now?: unknown }).now;
  }
}

/// `body`, as a synchronous test run on a clock that moves only as the
/// code under test runs: each `performance.now` reading is a microsecond
/// past the last (so a loop waiting for an instant to pass sees it pass),
/// and a park (`Atomics.wait`, which `sleepSync` uses) returns at once,
/// its whole timeout passed. A park with no timeout would never end, so it
/// fails the test.
export const onManualClock = (body: () => void) => (): void => {
  // Binary fractions of a millisecond, so the shared clock's sums are exact.
  const TICK = 2 ** -10;
  let now = Math.ceil(performance.now());
  const wait = Atomics.wait;
  Atomics.wait = ((_array: Int32Array, _index: number, _value: number, timeout?: number) => {
    if (timeout === undefined || !Number.isFinite(timeout)) throw new Error("parked with no timeout");
    now += timeout;
    return "timed-out";
  }) as typeof Atomics.wait;
  try {
    standIn(() => {
      now += TICK;
      return now;
    }, body);
  } finally {
    Atomics.wait = wait;
  }
};

/// Run `body` with `performance.now` standing still but for `advance`
/// (whole milliseconds, so spans subtract exactly). The event loop and
/// its timers run on as ever: only what reads the clock is held to it.
export function withManualClock(body: (advance: (ms: number) => void) => Promise<void>): Promise<void> {
  let now = Math.ceil(performance.now());
  return standIn(
    () => now,
    () =>
      body((ms) => {
        now += ms;
      }),
  );
}
