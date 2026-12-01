//! Public execution context for artifact adapters. Preparation belongs to the
//! embedding host; each run receives a fresh namespace and instance accounting.
use crate::{BlockId, CallBudget, ExecutionScope, Metering, Namespace};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use structfs_core_store::Format;
use structfs_service::handles::CancelToken;

/// A measurement with a stable, explicit unit. Driver counters must not be
/// interpreted as host-enforced limits (e.g. x86 instructions are not Wasm fuel).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
pub struct DriverCounter {
    pub unit: String,
    pub value: u64,
}
/// Measured execution usage. Snapshots are observations; limits are
/// enforced separately by the driver/engine and admission budgets.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExecutionUsage {
    /// None means this driver does not report the measurement.
    pub wasm_fuel_consumed: Option<u64>,
    pub wasm_fuel_limit: Option<u64>,
    pub linear_memory_limit_bytes: Option<usize>,
    pub linear_memory_bytes: Option<usize>,
    pub peak_linear_memory_bytes: Option<usize>,
    pub counters: BTreeMap<String, DriverCounter>,
    /// A turn-driven block's per-turn fuel backstop (spec 16, *Declared
    /// metering*): the fuel each turn is granted afresh. Such a run has no
    /// whole-run limit (`wasm_fuel_limit` is `None`), while
    /// `wasm_fuel_consumed` counts the whole run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wasm_fuel_turn_backstop: Option<u64>,
    /// Set by the runtime after execution terminates, including failures.
    pub finished: bool,
}
/// Instance-local accounting, retained after teardown. Samples are observations;
/// limits are enforced separately by the driver/engine and admission budgets.
#[derive(Clone, Default)]
pub struct ExecutionMeter(Arc<Mutex<ExecutionUsage>>);
impl ExecutionMeter {
    pub fn snapshot(&self) -> ExecutionUsage {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
    pub fn configure_wasm(&self, fuel: Option<u64>, memory: Option<usize>) {
        let mut usage = self.0.lock().unwrap_or_else(|e| e.into_inner());
        usage.wasm_fuel_limit = fuel;
        usage.linear_memory_limit_bytes = memory;
    }
    /// Report fuel as a turn-driven run's: `fuel` granted per turn, no
    /// whole-run limit.
    pub(crate) fn configure_turn_backstop(&self, fuel: Option<u64>) {
        let mut usage = self.0.lock().unwrap_or_else(|e| e.into_inner());
        usage.wasm_fuel_limit = None;
        usage.wasm_fuel_turn_backstop = fuel;
    }
    pub fn sample_fuel(&self, fuel: u64) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .wasm_fuel_consumed = Some(fuel);
    }
    pub fn sample_wasm(&self, fuel: u64, memory: usize) {
        let mut usage = self.0.lock().unwrap_or_else(|e| e.into_inner());
        usage.wasm_fuel_consumed = Some(fuel);
        usage.linear_memory_bytes = Some(memory);
        usage.peak_linear_memory_bytes =
            Some(usage.peak_linear_memory_bytes.unwrap_or(0).max(memory));
    }
    /// Bounded diagnostic labels; counters cannot change units once introduced.
    pub fn counter(
        &self,
        name: &str,
        unit: &str,
        value: u64,
    ) -> Result<(), structfs_core_store::Error> {
        let mut usage = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if name.len() > 128 || unit.len() > 64 || name.is_empty() || unit.is_empty() {
            return Err(structfs_core_store::Error::resource_limit(
                "invalid counter label",
            ));
        }
        if let Some(old) = usage.counters.get(name) {
            if old.unit != unit {
                return Err(structfs_core_store::Error::conflict("counter unit changed"));
            }
        } else if usage.counters.len() >= 64 {
            return Err(structfs_core_store::Error::resource_limit(
                "too many driver counters",
            ));
        }
        usage.counters.insert(
            name.into(),
            DriverCounter {
                unit: unit.into(),
                value,
            },
        );
        Ok(())
    }
    pub(crate) fn finish(&self) {
        let mut usage = self.0.lock().unwrap_or_else(|e| e.into_inner());
        usage.finished = true;
        if usage.linear_memory_bytes.is_some() {
            usage.linear_memory_bytes = Some(0);
        }
    }
}

/// Passed through the same entry point to built-in and external drivers.
/// Drivers own their execution resources until this run returns. Async drivers
/// must release parked operations on cancellation and join child tasks before
/// returning. A blocking driver must cooperate; it cannot be forcibly stopped.
#[non_exhaustive]
pub struct DriverContext {
    pub id: BlockId,
    pub namespace: Namespace,
    pub format: Format,
    pub metering: Metering,
    pub cancel: CancelToken,
    pub execution: Option<ExecutionScope>,
    pub calls: Arc<CallBudget>,
    pub usage: ExecutionMeter,
}

#[cfg(test)]
mod tests {
    use super::*;
    use structfs_core_store::Error;

    #[test]
    fn a_fresh_meter_reports_nothing() {
        assert_eq!(
            ExecutionMeter::default().snapshot(),
            ExecutionUsage::default()
        );
    }

    #[test]
    fn wasm_limits_and_samples_track_the_peak() {
        let meter = ExecutionMeter::default();
        meter.configure_wasm(Some(1_000), Some(65_536));
        meter.sample_wasm(10, 4_096);
        meter.sample_wasm(20, 1_024);
        meter.sample_fuel(30);
        let usage = meter.snapshot();
        assert_eq!(usage.wasm_fuel_limit, Some(1_000));
        assert_eq!(usage.linear_memory_limit_bytes, Some(65_536));
        assert_eq!(usage.wasm_fuel_consumed, Some(30));
        assert_eq!(usage.linear_memory_bytes, Some(1_024));
        assert_eq!(usage.peak_linear_memory_bytes, Some(4_096));
        assert!(!usage.finished);
    }

    #[test]
    fn finishing_reclaims_sampled_memory() {
        let meter = ExecutionMeter::default();
        meter.sample_wasm(5, 2_048);
        meter.finish();
        let usage = meter.snapshot();
        assert!(usage.finished);
        assert_eq!(usage.linear_memory_bytes, Some(0));
        assert_eq!(usage.peak_linear_memory_bytes, Some(2_048));
    }

    #[test]
    fn finishing_an_unsampled_meter_reports_no_memory() {
        let meter = ExecutionMeter::default();
        meter.finish();
        let usage = meter.snapshot();
        assert!(usage.finished);
        assert_eq!(usage.linear_memory_bytes, None);
    }

    #[test]
    fn counters_record_and_update_values_in_their_unit() {
        let meter = ExecutionMeter::default();
        meter.counter("instructions", "x86-insn", 7).unwrap();
        meter.counter("instructions", "x86-insn", 9).unwrap();
        let usage = meter.snapshot();
        assert_eq!(
            usage.counters.get("instructions"),
            Some(&DriverCounter {
                unit: "x86-insn".into(),
                value: 9
            })
        );
    }

    #[test]
    fn counters_refuse_a_unit_change() {
        let meter = ExecutionMeter::default();
        meter.counter("time", "ns", 1).unwrap();
        assert!(matches!(
            meter.counter("time", "ms", 1),
            Err(Error::Conflict { .. })
        ));
    }

    #[test]
    fn counter_labels_are_bounded() {
        let meter = ExecutionMeter::default();
        for (name, unit) in [
            ("", "ns"),
            ("time", ""),
            (&*"n".repeat(129), "ns"),
            ("time", &*"u".repeat(65)),
        ] {
            assert!(
                matches!(
                    meter.counter(name, unit, 1),
                    Err(Error::ResourceLimit { .. })
                ),
                "{name:?}/{unit:?}"
            );
        }
        assert!(meter.snapshot().counters.is_empty());
    }

    #[test]
    fn counters_are_capped_at_sixty_four_names() {
        let meter = ExecutionMeter::default();
        for i in 0..64 {
            meter.counter(&format!("c{i}"), "n", i).unwrap();
        }
        assert!(matches!(
            meter.counter("c64", "n", 0),
            Err(Error::ResourceLimit { .. })
        ));
        // Existing names still update at the cap.
        meter.counter("c0", "n", 100).unwrap();
        assert_eq!(meter.snapshot().counters["c0"].value, 100);
    }

    #[test]
    fn usage_round_trips_through_serde() {
        let meter = ExecutionMeter::default();
        meter.configure_wasm(Some(1), None);
        meter.counter("x", "y", 2).unwrap();
        let usage = meter.snapshot();
        let json = serde_json::to_string(&usage).unwrap();
        let back: ExecutionUsage = serde_json::from_str(&json).unwrap();
        assert_eq!(back, usage);
        assert!(format!("{:?}", back.counters["x"]).contains("y"));
    }
}
