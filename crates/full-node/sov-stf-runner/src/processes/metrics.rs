use std::io::Write;

use sov_metrics::Metric;

/// Metrics tracking the depth of the STF info channel between the state manager and the ZK prover.
/// Emitted after each `Sender::notify()` batch to detect backpressure.
#[derive(Debug)]
pub(crate) struct ZkStfInfoChannelMetrics {
    /// Number of items currently in the mpsc channel.
    pub channel_depth: usize,
    /// Maximum capacity of the channel.
    pub channel_capacity: usize,
}

impl Metric for ZkStfInfoChannelMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_zk_stf_info_channel"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{} channel_depth={}i,channel_capacity={}i",
            self.measurement_name(),
            self.channel_depth,
            self.channel_capacity,
        )
    }

    fn track_in_prometheus(&self) {
        static GAUGES: std::sync::LazyLock<[sov_metrics::prometheus::IntGauge; 2]> =
            std::sync::LazyLock::new(|| {
                [
                    (
                        "channel_depth",
                        "Items in the STF info channel to the ZK prover",
                    ),
                    (
                        "channel_capacity",
                        "Capacity of the STF info channel to the ZK prover",
                    ),
                ]
                .map(|(field, help)| {
                    sov_metrics::prometheus::register_int_gauge!(
                        format!("sov_rollup_zk_stf_info_channel_{field}"),
                        help
                    )
                    .unwrap()
                })
            });
        GAUGES[0].set(self.channel_depth as i64);
        GAUGES[1].set(self.channel_capacity as i64);
    }
}

/// Metrics tracking the state of the ZK proof manager pipeline.
/// Emitted on every `process_stf_info()` call.
#[derive(Debug)]
pub(crate) struct ZkProofManagerMetrics {
    /// Difference between latest received slot and the first unproven height.
    /// Represents the total proving lag across the pipeline.
    pub proving_lag: u64,
    /// Number of blocks in the current aggregation batch.
    pub proofs_to_create: usize,
    /// The slot number of the most recently received state transition.
    pub slot_number: u64,
    /// Number of pending aggregated-proof metadata items currently buffered in the
    /// intake-to-aggregator channel (capacity `max_number_of_aggregated_proofs_in_memory`).
    pub pending_agg_metadata: usize,
}

impl Metric for ZkProofManagerMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_zk_proof_manager"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{} proving_lag={}i,proofs_to_create={}i,slot_number={}i,pending_agg_metadata={}i",
            self.measurement_name(),
            self.proving_lag,
            self.proofs_to_create,
            self.slot_number,
            self.pending_agg_metadata,
        )
    }

    fn track_in_prometheus(&self) {
        static GAUGES: std::sync::LazyLock<[sov_metrics::prometheus::IntGauge; 4]> =
            std::sync::LazyLock::new(|| {
                [
                    (
                        "proving_lag",
                        "Slots between the latest received slot and the first unproven one",
                    ),
                    (
                        "proofs_to_create",
                        "Blocks in the current aggregation batch",
                    ),
                    (
                        "slot_number",
                        "Slot of the most recently received state transition",
                    ),
                    (
                        "pending_agg_metadata",
                        "Aggregated-proof metadata items waiting for the aggregator",
                    ),
                ]
                .map(|(field, help)| {
                    sov_metrics::prometheus::register_int_gauge!(
                        format!("sov_rollup_zk_proof_manager_{field}"),
                        help
                    )
                    .unwrap()
                })
            });
        GAUGES[0].set(self.proving_lag as i64);
        GAUGES[1].set(self.proofs_to_create as i64);
        GAUGES[2].set(self.slot_number as i64);
        GAUGES[3].set(self.pending_agg_metadata as i64);
    }
}

/// Metrics emitted after each completed aggregated proof.
#[derive(Debug)]
pub(crate) struct ZkAggregatedProofMetrics {
    /// Wall-clock time for the full aggregated proof cycle, in milliseconds.
    pub aggregation_duration_ms: u128,
}

impl Metric for ZkAggregatedProofMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_zk_aggregated_proof"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{} aggregation_duration_ms={}i",
            self.measurement_name(),
            self.aggregation_duration_ms,
        )
    }

    fn track_in_prometheus(&self) {
        static DURATION: std::sync::LazyLock<sov_metrics::prometheus::Histogram> =
            std::sync::LazyLock::new(|| {
                sov_metrics::prometheus::register_histogram!(
                    "sov_rollup_zk_aggregated_proof_aggregation_duration_seconds",
                    "Wall-clock time of a full aggregated proof cycle",
                    sov_metrics::duration_buckets()
                )
                .unwrap()
            });
        DURATION.observe(self.aggregation_duration_ms as f64 / 1e3);
    }
}

/// Metrics tracking the number of in-flight proving tasks in the parallel prover service.
/// Emitted on every increment / decrement of the pending task counter.
#[derive(Debug)]
pub(crate) struct PendingProverTasksMetric {
    /// Number of proving tasks currently in flight.
    pub pending_tasks_count: usize,
}

impl Metric for PendingProverTasksMetric {
    fn measurement_name(&self) -> &'static str {
        "sov_prover_service_pending_tasks"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{} pending_tasks_count={}i",
            self.measurement_name(),
            self.pending_tasks_count,
        )
    }

    fn track_in_prometheus(&self) {
        static GAUGES: std::sync::LazyLock<[sov_metrics::prometheus::IntGauge; 1]> =
            std::sync::LazyLock::new(|| {
                [(
                    "count",
                    "Proving tasks in flight in the parallel prover service",
                )]
                .map(|(field, help)| {
                    sov_metrics::prometheus::register_int_gauge!(
                        format!("sov_prover_service_pending_tasks_{field}"),
                        help
                    )
                    .unwrap()
                })
            });
        GAUGES[0].set(self.pending_tasks_count as i64);
    }
}

#[cfg(test)]
mod prometheus_tests {
    use sov_metrics::Metric;

    #[test]
    fn proof_manager_state_is_tracked_as_gauges() {
        super::ZkProofManagerMetrics {
            proving_lag: 0x1001,
            proofs_to_create: 0x1002,
            slot_number: 0x1003,
            pending_agg_metadata: 0x1004,
        }
        .track_in_prometheus();

        let exposition = sov_metrics::prometheus::TextEncoder::new()
            .encode_to_string(&sov_metrics::prometheus::gather())
            .unwrap();
        let mut samples: Vec<_> = exposition
            .lines()
            .filter(|line| line.starts_with("sov_rollup_zk_proof_manager_"))
            .collect();
        samples.sort_unstable();
        assert_eq!(
            samples,
            [
                r#"sov_rollup_zk_proof_manager_pending_agg_metadata 4100"#,
                r#"sov_rollup_zk_proof_manager_proofs_to_create 4098"#,
                r#"sov_rollup_zk_proof_manager_proving_lag 4097"#,
                r#"sov_rollup_zk_proof_manager_slot_number 4099"#,
            ]
        );
    }
}
