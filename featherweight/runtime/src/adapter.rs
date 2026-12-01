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
/// manifest cannot hang the loader.
pub const MANIFEST_FUEL: u64 = 10_000_000;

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
/// limit was before blocks could declare.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryBudget {
    /// The most a block may declare.
    pub ceiling: usize,
    /// What a block that declares nothing gets (never above the ceiling).
    pub undeclared: usize,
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
    /// An explicit limit: the ceiling for declared needs and the grant
    /// for undeclared blocks.
    pub fn explicit(limit: usize) -> Self {
        Self {
            ceiling: limit,
            undeclared: limit,
        }
    }

    /// Admit a block's memory need: the declared need when it fits the
    /// ceiling, otherwise a typed `resource_limit` error naming both
    /// numbers; an undeclared need gets the undeclared grant.
    pub fn admit(&self, declared: Option<usize>) -> Result<usize> {
        let ceiling = self.ceiling;
        match declared {
            None => Ok(self.undeclared.min(ceiling)),
            Some(need) if need <= ceiling => Ok(need),
            Some(need) => Err(structfs_core_store::Error::resource_limit(format!(
                "the block declares {need} bytes of linear memory; the ceiling is {ceiling} bytes"
            ))
            .into()),
        }
    }
}

/// The resource limiter every binding installs on its stores
/// (`store.limiter(|state| &mut state.limits)`): each linear memory is
/// capped at `memory_bytes`, tables at 100,000 elements, and a failed
/// growth traps when `trap_on_grow_failure` (otherwise the guest sees
/// `memory.grow` return -1). The core binding adds its one-instance,
/// one-memory, one-table shape on top; a component, which links several
/// core instances, keeps the counts this leaves generous.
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
