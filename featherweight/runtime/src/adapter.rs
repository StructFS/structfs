//! Engine hooks for binding adapters (hidden from the documented API).
//!
//! The runtime core knows only the Block ABI and its own core-wasm
//! binding; it has no WIT or component-model knowledge. Adapters that
//! run other artifact kinds on Wasmtime (such as `featherweight-component`)
//! must still configure, tick, and arm their engines exactly as the core
//! binding does, or metering and cancellation would differ between
//! bindings. These hooks are that shared policy.
//!
//! They expose Wasmtime types, so they are `#[doc(hidden)]` and outside
//! the crate's semver contract. [`wasmtime`] is re-exported here, and an
//! adapter should build on this re-export rather than depend on Wasmtime
//! itself: it then names the exact engine release the runtime links and
//! adds no Wasmtime features of its own (the `component-model` feature of
//! this crate switches the component model on in the re-exported engine).
//!
//! An adapter whose guest blocks on namespace calls must run that work
//! through [`crate::blocking`], never plain `spawn_blocking` (spec 13).

use std::time::Duration;

use crate::error::{Result, RuntimeError};

pub use wasmtime;

/// The default epoch tick: how often a running guest checks cancellation.
pub const DEFAULT_EPOCH_INTERVAL: Duration = Duration::from_millis(10);

/// Fuel granted to a guest's `manifest` export: bounded, so a misbehaving
/// manifest cannot hang the loader. It bounds the export's call alone,
/// never instantiation ([`instantiation_fuel`]).
pub const MANIFEST_FUEL: u64 = 10_000_000;

/// The fuel a store may spend instantiating an artifact of
/// `artifact_bytes` bytes: [`MANIFEST_FUEL`] plus two units per byte.
///
/// Wasmtime charges fuel for the active data segments it copies when it
/// cannot map the memory from a copy-on-write image (about one unit per
/// byte: always on macOS for a module compiled in memory, never on Linux,
/// where the image is a memfd). That cost is the platform's, not the
/// guest's, so it is kept out of every limit and every count:
/// instantiation runs on this allowance (it scales with the artifact, so
/// any segment it holds fits, while a `start` function still cannot spin
/// forever), and the run's own fuel is set afresh once the instance
/// exists ([`begin_instantiation`], [`end_instantiation`]).
pub fn instantiation_fuel(artifact_bytes: usize) -> u64 {
    MANIFEST_FUEL.saturating_add((artifact_bytes as u64).saturating_mul(2))
}

/// Grant `store` the instantiation allowance ([`instantiation_fuel`]) for
/// an artifact of `artifact_bytes` bytes, or the fuel it holds when that is
/// more (an unbounded run instantiates unbounded, still cancellable at its
/// epochs). Returns the fuel it held, for [`end_instantiation`] to put
/// back.
pub fn begin_instantiation<T: 'static>(
    store: &mut wasmtime::Store<T>,
    artifact_bytes: usize,
) -> Result<u64> {
    let held = store
        .get_fuel()
        .map_err(|e| RuntimeError::wasm("fuel", e))?;
    store
        .set_fuel(held.max(instantiation_fuel(artifact_bytes)))
        .map_err(|e| RuntimeError::wasm("fuel", e))?;
    Ok(held)
}

/// Put back the fuel `store` held before [`begin_instantiation`]: what
/// instantiation spent is neither charged nor counted.
pub fn end_instantiation<T: 'static>(store: &mut wasmtime::Store<T>, fuel: u64) -> Result<()> {
    store
        .set_fuel(fuel)
        .map_err(|e| RuntimeError::wasm("fuel", e))
}

/// Engine settings every binding shares: deterministic floating point
/// (spec 12, runtime obligation 2 — the same guest bytes on the same
/// answers compute the same result on every host), fuel accounting, and
/// epoch interruption.
pub fn configure_engine(config: &mut wasmtime::Config) {
    config.cranelift_nan_canonicalization(true);
    config.relaxed_simd_deterministic(true);
    config.consume_fuel(true);
    config.epoch_interruption(true);
}

/// Advances one engine's epoch on a Tokio timer task; stops on drop.
pub struct EpochTicker(tokio::task::JoinHandle<()>);

impl Drop for EpochTicker {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Start `engine`'s ticker on the current Tokio runtime.
pub fn start_ticker(engine: &wasmtime::Engine, interval: Duration) -> Result<EpochTicker> {
    if interval.is_zero() {
        return Err(RuntimeError::EngineConfig(
            "epoch interval must be positive".into(),
        ));
    }
    let handle = tokio::runtime::Handle::try_current().map_err(|_| {
        RuntimeError::EngineConfig("create the engine inside a live Tokio runtime".into())
    })?;
    let engine = engine.clone();
    Ok(EpochTicker(handle.spawn(async move {
        let mut ticks = tokio::time::interval(interval);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            engine.increment_epoch();
        }
    })))
}

/// The linear memory every binding grants a block whose manifest declares
/// no need (spec 11, *Declared memory*) when no explicit limit is set:
/// 64 MiB.
pub const DEFAULT_MEMORY_LIMIT: usize = 64 * 1024 * 1024;

/// The memory ceiling of the runtime's own engines when no explicit limit
/// is set: the most a manifest may declare before instantiation is
/// refused. 4 GiB, the whole wasm32 address space (`usize::MAX` on a
/// 32-bit host). An explicit limit (`fw --memory-limit`) replaces it.
pub const DEFAULT_MEMORY_CEILING: usize = (u32::MAX as usize).saturating_add(1);

/// The linear memory a block's manifest declares it needs: the `memory`
/// object's `max`, in bytes (spec 11, *Declared memory*). `None` when the
/// manifest declares none. A `memory` that is not an object, or a `max`
/// that is not a positive integer, is a [`RuntimeError::Manifest`].
pub fn declared_memory(manifest: &[u8]) -> Result<Option<usize>> {
    let manifest: serde_json::Value = serde_json::from_slice(manifest)
        .map_err(|e| RuntimeError::Manifest(format!("manifest is not JSON: {e}")))?;
    let Some(memory) = manifest.get("memory") else {
        return Ok(None);
    };
    let memory = memory
        .as_object()
        .ok_or_else(|| RuntimeError::Manifest("`memory` must be an object".into()))?;
    let Some(max) = memory.get("max") else {
        return Ok(None);
    };
    max.as_u64()
        .filter(|bytes| *bytes > 0)
        .and_then(|bytes| usize::try_from(bytes).ok())
        .map(Some)
        .ok_or_else(|| {
            RuntimeError::Manifest(format!(
                "`memory.max` must be a positive integer of bytes, not {max}"
            ))
        })
}

/// An engine's linear-memory budget (spec 11, *Declared memory*): the
/// ceiling a manifest's declared need is admitted against, and what a
/// block that declares nothing gets.
///
/// Without an explicit limit ([`MemoryBudget::default`]) the ceiling is
/// 4 GiB and an undeclared block gets 64 MiB. An operator's explicit limit
/// ([`MemoryBudget::explicit`], `fw --memory-limit`) is both: the ceiling
/// for declared needs and the grant for undeclared blocks, as a single
/// limit was before blocks could declare. [`MemoryBudget::new`] sets the
/// two apart. Engines take one with `with_memory_budget`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryBudget {
    ceiling: usize,
    undeclared: usize,
}

impl Default for MemoryBudget {
    fn default() -> Self {
        Self {
            ceiling: DEFAULT_MEMORY_CEILING,
            undeclared: DEFAULT_MEMORY_LIMIT,
        }
    }
}

impl MemoryBudget {
    /// A budget with a `ceiling` for declared needs and an `undeclared`
    /// grant. Both must be positive, and the grant within the ceiling.
    pub fn new(ceiling: usize, undeclared: usize) -> Result<Self> {
        if ceiling == 0 || undeclared == 0 || undeclared > ceiling {
            return Err(RuntimeError::EngineConfig(format!(
                "memory budget must be positive with the undeclared grant \
                 ({undeclared}) within the ceiling ({ceiling})"
            )));
        }
        Ok(Self {
            ceiling,
            undeclared,
        })
    }

    /// An explicit limit: the ceiling for declared needs and the grant
    /// for undeclared blocks. Engines refuse a zero limit.
    pub fn explicit(limit: usize) -> Self {
        Self {
            ceiling: limit,
            undeclared: limit,
        }
    }

    /// The most a block may declare.
    pub fn ceiling(&self) -> usize {
        self.ceiling
    }

    /// What a block that declares nothing gets.
    pub fn undeclared(&self) -> usize {
        self.undeclared
    }

    /// Admit a block's memory need: the declared need when it fits the
    /// ceiling, otherwise a typed `resource_limit` error naming both
    /// numbers and the ceiling that would admit it (`fw --memory-limit`
    /// sets it); an undeclared need gets the undeclared grant.
    ///
    /// A need above the ceiling is refused, never capped: a guest may rely
    /// on growing to the maximum it declares (spec 11, *Declared memory*),
    /// and one capped silently would fail later, at a `memory.grow`, far
    /// from the cause.
    pub fn admit(&self, declared: Option<usize>) -> Result<usize> {
        let ceiling = self.ceiling;
        match declared {
            None => Ok(self.undeclared.min(ceiling)),
            Some(need) if need <= ceiling => Ok(need),
            Some(need) => {
                let default = if need <= DEFAULT_MEMORY_CEILING {
                    format!(", or omit the flag (its default ceiling is {DEFAULT_MEMORY_CEILING} bytes)")
                } else {
                    String::new()
                };
                Err(structfs_core_store::Error::resource_limit(format!(
                    "the block declares {need} bytes of linear memory (`memory.max`); the \
                     ceiling is {ceiling} bytes. A ceiling of at least {need} bytes admits it: \
                     pass fw `--memory-limit {}` or more{default}",
                    byte_size(need),
                ))
                .into())
            }
        }
    }

    /// The memory a pre-wiring `manifest` call may use, before the block's
    /// declaration is known: what the artifact needs to instantiate at all
    /// (`initial`, see [`InitialMemory::total_at_most`]) plus the
    /// undeclared grant as headroom — a `manifest` may allocate its answer
    /// (a component's `list<u8>` result always does) — within the ceiling.
    pub fn inspection(&self, initial: &InitialMemory) -> usize {
        initial
            .total_at_most
            .saturating_add(self.undeclared)
            .min(self.ceiling)
    }
}

/// `bytes` as `fw --memory-limit` spells it: with the largest K, M or G
/// suffix (powers of 1024) that is exact, rounded up to whole MiB
/// otherwise, so the value admits `bytes`.
fn byte_size(bytes: usize) -> String {
    const UNITS: [(usize, &str); 3] = [(1 << 30, "G"), (1 << 20, "M"), (1 << 10, "K")];
    for (unit, suffix) in UNITS {
        if bytes >= unit && bytes.is_multiple_of(unit) {
            return format!("{}{suffix}", bytes / unit);
        }
    }
    if bytes < 1 << 20 {
        return bytes.to_string();
    }
    format!("{}M", bytes.div_ceil(1 << 20))
}

/// The linear memory an artifact needs to instantiate, from Wasmtime's
/// [`wasmtime::ResourcesRequired`] (64 KiB pages).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InitialMemory {
    /// The largest initial size of any one memory, in bytes.
    pub largest: usize,
    /// An upper bound on all memories' initial sizes together (the largest
    /// times the count; exact for a core module's single memory).
    pub total_at_most: usize,
}

impl InitialMemory {
    /// Read from an artifact's resources (`Module::resources_required`,
    /// or `Component::resources_required`).
    pub fn of(resources: &wasmtime::ResourcesRequired) -> Self {
        let largest = resources
            .max_initial_memory_size
            .unwrap_or(0)
            .saturating_mul(65_536);
        let largest = usize::try_from(largest).unwrap_or(usize::MAX);
        Self {
            largest,
            total_at_most: largest.saturating_mul(resources.num_memories as usize),
        }
    }

    /// Refuse an artifact whose memory cannot start within `admitted`
    /// bytes, with a typed `resource_limit` error naming both numbers —
    /// at preparation, rather than as an engine error at instantiation.
    /// This checks the largest memory; [`admit_initial`] checks the exact
    /// total an instantiation measured.
    pub fn check(&self, admitted: usize) -> Result<()> {
        admit_initial(self.largest, admitted)
    }
}

/// Refuse a block whose memories start with `initial` bytes in all — as
/// a [`BlockLimiter`] measures them once instantiated
/// ([`BlockLimiter::memory_used`]) — when that exceeds `admitted`, with a
/// typed `resource_limit` error naming both numbers.
pub fn admit_initial(initial: usize, admitted: usize) -> Result<()> {
    if initial > admitted {
        return Err(structfs_core_store::Error::resource_limit(format!(
            "the block's initial linear memory is {initial} bytes; it is admitted {admitted} bytes"
        ))
        .into());
    }
    Ok(())
}

/// The resource limiter for a block's store: `memory_bytes` bounds the
/// sum of all its linear memories (spec 11's `memory.max` is a block's
/// total, however many core memories a component instantiates). Install
/// it with `store.limiter(|data| &mut data.limiter)`. A denied growth
/// traps when `trap_on_grow_failure`, otherwise `memory.grow` returns -1.
/// Tables are capped at 100,000 elements; the instance, memory and table
/// counts are generous (a component links several core instances) unless
/// [`BlockLimiter::single_instance`] narrows them to the core binding's
/// shape.
///
/// An adapter's driver builds it from the block's manifest and its
/// budget with [`BlockLimiter::for_manifest`], so the block's declared
/// memory applies as it does in the runtime's own bindings.
#[derive(Clone, Debug)]
pub struct BlockLimiter {
    memory: usize,
    used: usize,
    pending: usize,
    /// The total the last refused growth would have reached.
    refused: Option<usize>,
    trap: bool,
    /// Memory is held at its current size: growth answers -1 (spec 16, an
    /// observation turn), whatever `trap` says.
    pinned: bool,
    instances: usize,
    memories: usize,
    tables: usize,
    table_elements: usize,
}

impl BlockLimiter {
    /// Hold memory at its current size (`memory.grow` returns -1, never
    /// traps) while `pinned`: an observation turn's limit (spec 16).
    pub(crate) fn pin_memory(&mut self, pinned: bool) {
        self.pinned = pinned;
    }

    /// A limiter bounding all the store's memories together at
    /// `memory_bytes`.
    pub fn new(memory_bytes: usize, trap_on_grow_failure: bool) -> Self {
        Self {
            memory: memory_bytes,
            used: 0,
            pending: 0,
            refused: None,
            trap: trap_on_grow_failure,
            pinned: false,
            instances: 1_000,
            memories: 100,
            tables: 1_000,
            table_elements: 100_000,
        }
    }

    /// The core binding's shape: one instance, one memory, one table.
    pub fn single_instance(mut self) -> Self {
        self.instances = 1;
        self.memories = 1;
        self.tables = 1;
        self
    }

    /// The limiter for a block with this `manifest` under `budget`: its
    /// declared memory, admitted against the ceiling (a need above it is a
    /// typed `resource_limit` error), or the undeclared grant.
    pub fn for_manifest(
        manifest: &[u8],
        budget: &MemoryBudget,
        trap_on_grow_failure: bool,
    ) -> Result<Self> {
        let memory = budget.admit(declared_memory(manifest)?)?;
        Ok(Self::new(memory, trap_on_grow_failure))
    }

    /// The bound on all memories together, in bytes.
    pub fn memory_limit(&self) -> usize {
        self.memory
    }

    /// The bytes of linear memory the store's memories hold together.
    pub fn memory_used(&self) -> usize {
        self.used
    }

    /// The total the store's memories would have reached at the last
    /// growth this limiter refused for exceeding its bound, if any. An
    /// instantiation that fails with this set failed on memory: report it
    /// with [`BlockLimiter::refusal`].
    pub fn refused_total(&self) -> Option<usize> {
        self.refused
    }

    /// A refusal during instantiation as the typed `resource_limit` the
    /// other admission refusals are, naming the memories' total and this
    /// limiter's bound.
    pub fn refusal(&self) -> Option<RuntimeError> {
        self.refused.map(|total| {
            structfs_core_store::Error::resource_limit(format!(
                "the block's initial linear memory is at least {total} bytes; \
                 it is admitted {} bytes",
                self.memory
            ))
            .into()
        })
    }

    fn refuse(&self, what: String) -> wasmtime::Result<bool> {
        if self.trap {
            Err(wasmtime::Error::msg(what))
        } else {
            Ok(false)
        }
    }
}

impl wasmtime::ResourceLimiter for BlockLimiter {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        self.pending = 0;
        if self.pinned && desired > current {
            return Ok(false);
        }
        let delta = desired.saturating_sub(current);
        let total = self.used.saturating_add(delta);
        if maximum.is_some_and(|max| desired > max) {
            return self.refuse(format!(
                "forcing trap when growing memory to {desired} bytes (past its maximum)"
            ));
        }
        if total > self.memory {
            self.refused = Some(total);
            return self.refuse(format!(
                "forcing trap when growing memory to {desired} bytes: the block's memories \
                 would hold {total} bytes; it is admitted {} bytes",
                self.memory
            ));
        }
        self.used = total;
        self.pending = delta;
        Ok(true)
    }

    fn memory_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        self.used -= std::mem::take(&mut self.pending);
        if self.trap {
            Err(error.context("forcing a memory growth failure to be a trap"))
        } else {
            Ok(())
        }
    }

    fn table_growing(
        &mut self,
        _current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        if desired > self.table_elements || maximum.is_some_and(|max| desired > max) {
            return self.refuse(format!(
                "forcing trap when growing table to {desired} elements"
            ));
        }
        Ok(true)
    }

    fn table_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        if self.trap {
            Err(error.context("forcing a table growth failure to be a trap"))
        } else {
            Ok(())
        }
    }

    fn instances(&self) -> usize {
        self.instances
    }

    fn tables(&self) -> usize {
        self.tables
    }

    fn memories(&self) -> usize {
        self.memories
    }
}

/// A per-memory resource limiter (`store.limiter(|state| &mut
/// state.limits)`): each linear memory is capped at `memory_bytes`, tables
/// at 100,000 elements, and a failed growth traps when
/// `trap_on_grow_failure` (otherwise the guest sees `memory.grow` return
/// -1). The runtime's bindings use [`BlockLimiter`], which bounds a
/// block's memories together; prefer it.
pub fn store_limits(
    memory_bytes: usize,
    trap_on_grow_failure: bool,
) -> wasmtime::StoreLimitsBuilder {
    wasmtime::StoreLimitsBuilder::new()
        .memory_size(memory_bytes)
        .trap_on_grow_failure(trap_on_grow_failure)
        .table_elements(100_000)
        .instances(1_000)
        .memories(100)
        .tables(1_000)
}

/// Arm a store for one run: its fuel budget (`None` = unbounded) and an
/// epoch callback that traps the guest once `check` fails, otherwise
/// continues — or yields to the executor, for asynchronous runs.
pub fn arm_store<T: 'static>(
    store: &mut wasmtime::Store<T>,
    fuel: Option<u64>,
    asynchronous: bool,
    check: impl Fn() -> std::result::Result<(), String> + Send + Sync + 'static,
) -> Result<()> {
    store
        .set_fuel(fuel.unwrap_or(u64::MAX))
        .map_err(|e| RuntimeError::wasm("fuel", e))?;
    if asynchronous {
        store
            .fuel_async_yield_interval(Some(100_000))
            .map_err(|e| RuntimeError::wasm("fuel yield", e))?;
    }
    store.set_epoch_deadline(1);
    store.epoch_deadline_callback(move |_| {
        check().map_err(wasmtime::Error::msg)?;
        Ok(if asynchronous {
            wasmtime::UpdateDeadline::Yield(1)
        } else {
            wasmtime::UpdateDeadline::Continue(1)
        })
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_zero_epoch_interval_is_refused() {
        let engine = wasmtime::Engine::default();
        let err = start_ticker(&engine, Duration::ZERO).err().unwrap();
        assert!(err.to_string().contains("must be positive"), "{err}");
    }

    #[test]
    fn declared_memory_is_the_manifest_memory_max() {
        assert_eq!(declared_memory(br#"{"serialization":"x"}"#).unwrap(), None);
        assert_eq!(declared_memory(br#"{"memory":{}}"#).unwrap(), None);
        assert_eq!(
            declared_memory(br#"{"memory":{"max":134217728}}"#).unwrap(),
            Some(128 << 20)
        );
        for bad in [
            &br#"{"memory":5}"#[..],
            br#"{"memory":{"max":0}}"#,
            br#"{"memory":{"max":-1}}"#,
            br#"{"memory":{"max":"1G"}}"#,
            b"not json",
        ] {
            assert!(
                matches!(declared_memory(bad), Err(RuntimeError::Manifest(_))),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn memory_is_admitted_against_the_ceiling() {
        // No explicit limit: 64 MiB undeclared, declared up to 4 GiB.
        let default = MemoryBudget::default();
        assert_eq!(default.admit(None).unwrap(), DEFAULT_MEMORY_LIMIT);
        assert_eq!(default.admit(Some(1 << 30)).unwrap(), 1 << 30);
        // An explicit limit is the ceiling and the undeclared grant.
        let ceiling = 256 << 20;
        let explicit = MemoryBudget::explicit(ceiling);
        assert_eq!(explicit.admit(None).unwrap(), ceiling);
        assert_eq!(
            MemoryBudget::explicit(1 << 20).admit(None).unwrap(),
            1 << 20
        );
        assert_eq!(explicit.admit(Some(100 << 20)).unwrap(), 100 << 20);
        assert_eq!(explicit.admit(Some(ceiling)).unwrap(), ceiling);
        let err = explicit.admit(Some(ceiling + 1)).unwrap_err();
        assert_eq!(
            crate::ErrorKind::of(match &err {
                RuntimeError::Store(e) => e,
                other => panic!("{other}"),
            }),
            crate::ErrorKind::ResourceLimit
        );
        let message = err.to_string();
        assert!(message.contains(&(ceiling + 1).to_string()), "{message}");
        assert!(message.contains(&ceiling.to_string()), "{message}");

        // zaqaru's case: 4 GiB declared under `--memory-limit 2G` is
        // refused, not capped, and the error names the flag and the value
        // that admits it.
        let err = MemoryBudget::explicit(2 << 30)
            .admit(Some(4 << 30))
            .unwrap_err()
            .to_string();
        assert!(err.contains("4294967296 bytes"), "{err}");
        assert!(err.contains("2147483648 bytes"), "{err}");
        assert!(err.contains("`--memory-limit 4G` or more"), "{err}");
        assert!(err.contains("omit the flag"), "{err}");
        assert_eq!(byte_size(3 << 20), "3M");
        assert_eq!(byte_size((3 << 20) + 1), "4M");
        assert_eq!(byte_size(1536), "1536");
        assert_eq!(byte_size(2048), "2K");
        assert_eq!(byte_size(999), "999");

        // Set apart: a 1 GiB ceiling with a 256 MiB grant.
        let apart = MemoryBudget::new(1 << 30, 256 << 20).unwrap();
        assert_eq!(apart.admit(None).unwrap(), 256 << 20);
        assert_eq!(apart.admit(Some(1 << 30)).unwrap(), 1 << 30);
        for (ceiling, undeclared) in [(0, 0), (1, 0), (1, 2)] {
            assert!(matches!(
                MemoryBudget::new(ceiling, undeclared),
                Err(RuntimeError::EngineConfig(_))
            ));
        }
    }

    #[test]
    fn inspection_runs_under_the_initial_memory_plus_the_grant() {
        let budget = MemoryBudget::default();
        let small = InitialMemory {
            largest: 65_536,
            total_at_most: 65_536,
        };
        assert_eq!(budget.inspection(&small), 65_536 + DEFAULT_MEMORY_LIMIT);
        let large = InitialMemory {
            largest: 81 << 20,
            total_at_most: 81 << 20,
        };
        assert_eq!(budget.inspection(&large), (81 << 20) + DEFAULT_MEMORY_LIMIT);
        assert_eq!(MemoryBudget::explicit(1 << 20).inspection(&large), 1 << 20);
        assert!(admit_initial(3 << 20, 2 << 20).is_err());
        assert!(admit_initial(2 << 20, 2 << 20).is_ok());
        let err = large.check(64 << 20).unwrap_err();
        let message = err.to_string();
        assert!(
            matches!(&err, RuntimeError::Store(e)
                if crate::ErrorKind::of(e) == crate::ErrorKind::ResourceLimit),
            "{message}"
        );
        assert!(message.contains(&(81usize << 20).to_string()), "{message}");
        assert!(message.contains(&(64usize << 20).to_string()), "{message}");
        assert!(large.check(81 << 20).is_ok());
    }

    /// The limiter bounds the memories' sum, not each one, and returns
    /// what a failed allocation took back.
    #[test]
    fn a_block_limiter_bounds_all_memories_together() {
        use wasmtime::ResourceLimiter;
        let page = 65_536;
        let mut limiter = BlockLimiter::new(3 * page, false);
        assert!(limiter.memory_growing(0, 2 * page, None).unwrap());
        assert!(limiter.refusal().is_none());
        // A second memory of two pages would make four in all.
        assert!(!limiter.memory_growing(0, 2 * page, None).unwrap());
        assert_eq!(limiter.refused_total(), Some(4 * page));
        let refusal = limiter.refusal().unwrap().to_string();
        assert!(refusal.contains(&(4 * page).to_string()), "{refusal}");
        assert!(refusal.contains(&(3 * page).to_string()), "{refusal}");
        assert!(limiter.memory_growing(0, page, None).unwrap());
        assert_eq!(limiter.memory_used(), 3 * page);
        assert!(!limiter.memory_growing(page, 2 * page, None).unwrap());
        // A growth allowed, then failing in the allocator, is given back.
        let mut limiter = BlockLimiter::new(3 * page, false);
        assert!(limiter.memory_growing(0, 2 * page, None).unwrap());
        limiter
            .memory_grow_failed(wasmtime::Error::msg("oom"))
            .unwrap();
        assert_eq!(limiter.memory_used(), 0);
        // Past a memory's own maximum is refused; trapping when asked.
        let mut trapping = BlockLimiter::new(3 * page, true);
        assert!(trapping.memory_growing(0, 2 * page, Some(page)).is_err());
        assert!(trapping.memory_growing(0, 4 * page, None).is_err());
        assert_eq!(BlockLimiter::new(1, true).single_instance().memories(), 1);
    }

    #[test]
    fn a_limiter_for_a_manifest_applies_its_declaration() {
        let budget = MemoryBudget::default();
        let declared =
            BlockLimiter::for_manifest(br#"{"memory":{"max":1048576}}"#, &budget, true).unwrap();
        assert_eq!(declared.memory_limit(), 1 << 20);
        let undeclared = BlockLimiter::for_manifest(b"{}", &budget, true).unwrap();
        assert_eq!(undeclared.memory_limit(), DEFAULT_MEMORY_LIMIT);
        assert!(BlockLimiter::for_manifest(
            br#"{"memory":{"max":2097152}}"#,
            &MemoryBudget::explicit(1 << 20),
            true
        )
        .is_err());
    }

    #[test]
    fn the_default_ceiling_spans_the_wasm32_address_space() {
        const { assert!(DEFAULT_MEMORY_CEILING > DEFAULT_MEMORY_LIMIT) };
        #[cfg(target_pointer_width = "64")]
        assert_eq!(DEFAULT_MEMORY_CEILING, 1 << 32);
    }

    #[test]
    fn a_ticker_needs_a_tokio_runtime() {
        let engine = wasmtime::Engine::default();
        let err = start_ticker(&engine, DEFAULT_EPOCH_INTERVAL).err().unwrap();
        assert!(err.to_string().contains("Tokio runtime"), "{err}");
    }
}
