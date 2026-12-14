use std::io::Write;

use sov_metrics::Metric;

use crate::schema::types::slot_key::{SlotKey, SlotValue};

pub mod nomt;

/// Shape of the state writes performed during one slot's materialization, split into
/// user-space (module state) and kernel-space (kernel state). Emitted as `sov_state_db_materialization`.
///
/// **What healthy looks like:** all fields scale roughly with transaction volume; `max_*` sizes
/// are stable across slots.
///
/// **Diagnostic signals:**
/// - `max_value_size` suddenly jumping → a module is writing a large blob to state (potential
///   unbounded-growth bug; find the module via slot replay).
/// - `cumulative_values_size` climbing without matching transaction volume → state bloat.
/// - `kernel_items` spiking while user workload is flat → kernel-level anomaly worth tracing.
///
/// **Correlate with:** `sov_rollup_slot_execution_time_us` (large materializations slow slot
/// processing) and `sov_nomt_commit_detailed` (downstream commit cost).
#[derive(Debug)]
pub struct StateMaterializationMetrics {
    /// How many key-value items have been materialized for user space.
    pub user_items: usize,
    /// How many key-value items have been materialized for kernel space.
    pub kernel_items: usize,
    /// Cumulative size of keys across both namespaces.
    pub cumulative_keys_size: usize,
    /// Cumulative size of values across both namespaces.
    pub cumulative_values_size: usize,
    /// Max key size across all namespaces.
    pub max_key_size: usize,
    /// Max value size across all namespaces.
    pub max_value_size: usize,
}

impl StateMaterializationMetrics {
    pub(crate) fn new() -> Self {
        Self {
            user_items: 0,
            kernel_items: 0,
            cumulative_keys_size: 0,
            cumulative_values_size: 0,
            max_key_size: 0,
            max_value_size: 0,
        }
    }

    pub(crate) fn inc_user_items(&mut self) {
        self.user_items += 1;
    }

    pub(crate) fn inc_kernel_items(&mut self) {
        self.kernel_items += 1;
    }

    pub(crate) fn track_key_value_size(&mut self, key: &SlotKey, value: &Option<SlotValue>) {
        self.cumulative_keys_size += key.len();
        if let Some(value) = value {
            self.cumulative_values_size += value.as_ref().len();
        }
        self.max_key_size = std::cmp::max(self.max_key_size, key.len());
        if let Some(value) = value {
            self.max_value_size = std::cmp::max(self.max_value_size, value.as_ref().len());
        }
    }
}

impl Metric for StateMaterializationMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_state_db_materialization"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{} user_items={},kernel_items={},c_key_size={},c_value_size={},max_key_size={},max_value_size={}",
            self.measurement_name(),
            self.user_items,
            self.kernel_items,
            self.cumulative_keys_size,
            self.cumulative_values_size,
            self.max_key_size,
            self.max_value_size,
        )
    }

    fn track_in_prometheus(&self) {
        static COUNTS: std::sync::LazyLock<[sov_metrics::prometheus::IntCounter; 4]> =
            std::sync::LazyLock::new(|| {
                [
                    ("user_items", "Key-value items materialized in user space"),
                    (
                        "kernel_items",
                        "Key-value items materialized in kernel space",
                    ),
                    ("key_bytes", "Bytes of materialized keys"),
                    ("value_bytes", "Bytes of materialized values"),
                ]
                .map(|(field, help)| {
                    sov_metrics::prometheus::register_int_counter!(
                        format!("sov_state_db_materialization_{field}_total"),
                        help
                    )
                    .unwrap()
                })
            });
        static MAX_SIZES: std::sync::LazyLock<[sov_metrics::prometheus::IntGauge; 2]> =
            std::sync::LazyLock::new(|| {
                [
                    ("max_key_bytes", "Largest key materialized in the last slot"),
                    (
                        "max_value_bytes",
                        "Largest value materialized in the last slot",
                    ),
                ]
                .map(|(field, help)| {
                    sov_metrics::prometheus::register_int_gauge!(
                        format!("sov_state_db_materialization_{field}"),
                        help
                    )
                    .unwrap()
                })
            });
        for (counter, value) in COUNTS.iter().zip([
            self.user_items,
            self.kernel_items,
            self.cumulative_keys_size,
            self.cumulative_values_size,
        ]) {
            counter.inc_by(value as u64);
        }
        MAX_SIZES[0].set(self.max_key_size as i64);
        MAX_SIZES[1].set(self.max_value_size as i64);
    }
}
