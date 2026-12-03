//! Guest metering: the per-run fuel cap, and the host's turn quantum.
//!
//! Store operations are governed by deadlines and cancellation; guest
//! *code* between host calls is governed by two engine mechanisms:
//!
//! - **Epoch interruption** is an engine concern, always on in both wasm
//!   bindings. One ticker per engine advances the epoch (every 10 ms by
//!   default; see [`crate::CoreWasmEngine::with_epoch_interval`]); at each
//!   tick a running guest checks its cancellation token and deadline and is
//!   trapped once either has fired, otherwise it continues (or yields, when
//!   run asynchronously). Parked host calls are unaffected — a block
//!   waiting on its mailbox is *supposed* to wait. There is no per-run
//!   epoch knob: a run cannot change a shared engine's ticker, and turning
//!   interruption off would make a spinning guest unstoppable.
//! - **Fuel** is per run, and this type selects it: `None` (the default)
//!   leaves fuel unbounded but still counted; `Some(n)` traps the guest
//!   after `n` units of Wasmtime fuel.
//!
//! Both the core-wasm binding and the component adapter honour the same
//! `Metering` value's fuel. Its turn quantum ([`Metering::turn_quantum`],
//! the budget of a turn-driven Block's ordinary turn) applies to the
//! core-wasm binding only: the component adapter drives no turns.

/// Per-run metering for wasm guests: fuel for both bindings, the turn
/// quantum for the core-wasm binding.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Metering {
    /// Total Wasmtime fuel per run; `None` means unbounded (still counted).
    pub fuel: Option<u64>,
    /// The budget of an ordinary turn of a turn-driven core-wasm Block,
    /// in its primary unit, in place of its manifest's `turn.quantum`
    /// (spec 16, *The manifest*: the host chooses each budget); `None`
    /// keeps the Block's own quantum. A turn still ends at a breakpoint,
    /// a remainder it owes, or a step's budget first.
    pub turn_quantum: Option<u64>,
}

impl Metering {
    /// Cap each run at `fuel` units of Wasmtime fuel.
    pub fn with_fuel(fuel: u64) -> Self {
        Self {
            fuel: Some(fuel),
            ..Self::default()
        }
    }

    /// Give every ordinary turn a budget of `quantum` (positive) instead
    /// of the Block's own (spec 16, *The manifest*).
    pub fn with_turn_quantum(mut self, quantum: u64) -> Self {
        self.turn_quantum = Some(quantum.max(1));
        self
    }
}
