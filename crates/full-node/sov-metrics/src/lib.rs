#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

/// Contains utilities to track zkVM cycles.
pub mod cycle_utils;

mod influx_db_nonnative;
#[cfg(feature = "native")]
mod influxdb;
mod maybe_timer;
#[cfg(feature = "test-utils")]
pub mod test_utils;
pub use influx_db_nonnative::{
    AuthAndProcessMetrics, AuthAndProcessTimings, StateAccessMetric, StateMetrics,
};

#[cfg(feature = "native")]
pub use influxdb::{
    duration_buckets, init_metrics_tracker, safe_telegraf_string, spawn_tokio_runtime_metrics_task,
    timestamp, track_metrics, write_escaped_field_value, AggregatedRpcMetrics, BatchMetrics,
    BatchOutcome, HttpMetrics, Metric, MetricsTracker, MonitoringConfig, RateLimiterMetrics,
    RecordedCall, RpcAggregationConfig, RpcMetrics, RpcStatsAggregator, RunnerMetrics,
    RunnerProcessStfChangesMetrics, SlotProcessingMetrics, SlowRpcCallMetrics,
    TelegrafSocketConfig, TransactionEffect, TransactionProcessingMetrics,
    UserSpaceSlotProcessingMetrics, ZkCircuit, ZkProvingTime, ZkVmExecutionChunk,
    BATCH_PSEUDO_METHOD, UNKNOWN_METHOD,
};
#[cfg(all(feature = "native", feature = "gas-constant-estimation"))]
pub use influxdb::{GasConstantTracker, GAS_CONSTANTS};
pub use maybe_timer::MaybeTimer;
/// Re-exported so that all [`Metric::track_in_prometheus`] implementations use the same
/// `prometheus` version, and with it the same default registry.
#[cfg(feature = "native")]
pub use prometheus;
