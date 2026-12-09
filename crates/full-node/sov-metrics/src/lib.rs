#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

#[cfg(all(feature = "influxdb", feature = "prometheus"))]
compile_error!("sov-metrics: features `influxdb` and `prometheus` are mutually exclusive; enable at most one metrics backend.");

/// Contains utilities to track zkVM cycles.
pub mod cycle_utils;

mod influx_db_nonnative;
#[cfg(feature = "native")]
mod influxdb;
mod maybe_timer;
pub use influx_db_nonnative::{
    AuthAndProcessMetrics, AuthAndProcessTimings, StateAccessMetric, StateMetrics,
};

#[cfg(feature = "native")]
pub use influxdb::{
    init_metrics_tracker, spawn_tokio_runtime_metrics_task, timestamp, track_metrics,
    AggregatedRpcMetrics, BatchMetrics, BatchOutcome, HttpMetrics, Metric, MetricsTracker,
    MonitoringConfig, RateLimiterMetrics, RecordedCall, RpcAggregationConfig, RpcMetrics,
    RpcStatsAggregator, RunnerMetrics, RunnerProcessStfChangesMetrics, SlotProcessingMetrics,
    SlowRpcCallMetrics, TransactionEffect, TransactionProcessingMetrics,
    UserSpaceSlotProcessingMetrics, ZkCircuit, ZkProvingTime, ZkVmExecutionChunk,
    BATCH_PSEUDO_METHOD, UNKNOWN_METHOD,
};
#[cfg(feature = "influxdb")]
pub use influxdb::{safe_telegraf_string, write_escaped_field_value, TelegrafSocketConfig};
#[cfg(all(feature = "native", feature = "gas-constant-estimation"))]
pub use influxdb::{GasConstantTracker, GAS_CONSTANTS};
pub use maybe_timer::MaybeTimer;
/// Re-exported so [`Metric::track_in_prometheus`] implementations use the same `prometheus`
/// version as the SDK. Register metrics in [`prometheus::default_registry`], which nodes expose.
#[cfg(feature = "prometheus")]
pub use prometheus;
