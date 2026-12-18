//! InfluxDB metrics for Sovereign rollups.

use std::collections::HashMap;
use std::io::Write;
use std::sync::LazyLock;
mod config;
#[cfg(feature = "gas-constant-estimation")]
mod csv_helper;
#[cfg(feature = "gas-constant-estimation")]
mod gas_constant_estimation;
mod publisher;
mod rpc_aggregator;
mod tracker;

pub use config::{MonitoringConfig, TelegrafSocketConfig};
#[cfg(feature = "gas-constant-estimation")]
pub use gas_constant_estimation::{GasConstantTracker, GAS_CONSTANTS};
pub use rpc_aggregator::{
    AggregatedRpcMetrics, RecordedCall, RpcAggregationConfig, RpcStatsAggregator,
    SlowRpcCallMetrics, BATCH_PSEUDO_METHOD, UNKNOWN_METHOD,
};
pub use tracker::{
    init_metrics_tracker, spawn_tokio_runtime_metrics_task, timestamp, BatchMetrics, BatchOutcome,
    HttpMetrics, RateLimiterMetrics, RpcMetrics, RunnerMetrics, RunnerProcessStfChangesMetrics,
    SlotProcessingMetrics, TransactionEffect, TransactionProcessingMetrics,
    UserSpaceSlotProcessingMetrics, ZkCircuit, ZkProvingTime, ZkVmExecutionChunk,
};

#[derive(Debug)]
pub(crate) enum SubmittableMetricKind {
    Boxed(Box<dyn Metric>),
    Http(HttpMetrics),
    Batch(BatchMetrics),
    Rpc(RpcMetrics),
    TransactionProcessing(TransactionProcessingMetrics),
}

impl Metric for SubmittableMetricKind {
    fn measurement_name(&self) -> &'static str {
        match self {
            SubmittableMetricKind::Boxed(metric) => metric.measurement_name(),
            SubmittableMetricKind::Http(metric) => metric.measurement_name(),
            SubmittableMetricKind::Batch(metric) => metric.measurement_name(),
            SubmittableMetricKind::Rpc(metric) => metric.measurement_name(),
            SubmittableMetricKind::TransactionProcessing(metric) => metric.measurement_name(),
        }
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        match self {
            SubmittableMetricKind::Boxed(metric) => metric.serialize_for_telegraf(buffer),
            SubmittableMetricKind::Http(metric) => metric.serialize_for_telegraf(buffer),
            SubmittableMetricKind::Batch(metric) => metric.serialize_for_telegraf(buffer),
            SubmittableMetricKind::Rpc(metric) => metric.serialize_for_telegraf(buffer),
            SubmittableMetricKind::TransactionProcessing(metric) => {
                metric.serialize_for_telegraf(buffer)
            }
        }
    }
}

#[derive(Debug)]
pub struct SubmittableMetric {
    contents: SubmittableMetricKind,
    timestamp: u128,
}

impl SubmittableMetric {
    pub(crate) fn new(contents: SubmittableMetricKind, timestamp: u128) -> Self {
        Self {
            contents,
            timestamp,
        }
    }

    pub(crate) fn now(contents: SubmittableMetricKind) -> Self {
        Self::new(contents, timestamp())
    }
}

impl Metric for SubmittableMetric {
    fn measurement_name(&self) -> &'static str {
        self.contents.measurement_name()
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        self.contents.serialize_for_telegraf(buffer)?;
        write!(buffer, " {}", self.timestamp)
    }
}

/// Count of metrics that have been dropped.
pub(crate) static DROPPED_METRICS_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
/// Struct for tracking Sovereign metrics.
///
/// Hides underlying monitoring system implementation.
#[derive(Debug, Clone)]
pub struct MetricsTracker {
    sender: tokio::sync::mpsc::Sender<SubmittableMetric>,
}

/// Anything that makes sense to serialize for telegraf.
pub trait Metric: Send + Sync + std::fmt::Debug {
    /// The name of the measurement for use in Flux queries.
    fn measurement_name(&self) -> &'static str;

    /// Write InfluxDb [`line protocol`](https://docs.influxdata.com/influxdb/cloud/reference/syntax/line-protocol/) format.
    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()>;

    /// Records the measurement in Prometheus collectors. Does nothing by default.
    ///
    /// Called on the submitting thread on every submit, in addition to the telegraf pipeline,
    /// so implementations should keep their collectors in statics.
    fn track_in_prometheus(&self) {}

    /// Optionally writes metrics to a CSV file.  
    /// By default, this implementation does not write to the file.
    #[cfg(feature = "gas-constant-estimation")]
    fn write_to_csv(&self, _writers: &mut csv_helper::CsvWriters) -> std::io::Result<()> {
        Ok(())
    }
}

/// Anything that makes sense to serialize for telegraf.
pub trait KnownMetric: Metric {
    fn to_known_submittable(self) -> SubmittableMetric;
}

impl Metric for Box<dyn Metric> {
    fn measurement_name(&self) -> &'static str {
        self.as_ref().measurement_name()
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        self.as_ref().serialize_for_telegraf(buffer)
    }

    fn track_in_prometheus(&self) {
        self.as_ref().track_in_prometheus();
    }

    #[cfg(feature = "gas-constant-estimation")]
    fn write_to_csv(&self, writers: &mut csv_helper::CsvWriters) -> std::io::Result<()> {
        self.as_ref().write_to_csv(writers)
    }
}

/// Histogram bounds in seconds for short operations, doubling from 10 µs to 42 s.
pub fn duration_buckets() -> Vec<f64> {
    prometheus::exponential_buckets(0.00001, 2.0, 23).unwrap()
}

/// Applies a function to the global [`MetricsTracker`] instance.
pub fn track_metrics<F>(f: F)
where
    F: FnOnce(&MetricsTracker),
{
    match std::sync::OnceLock::get(&tracker::METRICS_TRACKER) {
        None => {
            tracing::warn!("Submitting metrics to uninitialized metrics tracker. Submitted metrics will be dropped. Please call `sov_metrics::init_metrics_tracker` to prevent data loss.");
        }
        Some(m) => {
            f(m);
        }
    };
}

/// A simple helper that replace characters from the input using the char map.
fn replace_chars(input: &str, char_map: &HashMap<char, &str>) -> String {
    let mut result = String::with_capacity(input.len());

    for c in input.chars() {
        match char_map.get(&c) {
            Some(replacement) => result.push_str(replacement),
            None => result.push(c),
        }
    }
    result
}

static TELEGRAF_ESCAPED_CHARS: LazyLock<HashMap<char, &'static str>> =
    LazyLock::new(|| HashMap::from([(' ', r"\ "), ('=', r"\="), (',', r"\,")]));

/// Returns a string that is the right format for telegraf.
/// Source: (Special telegraf characters)[`https://docs.influxdata.com/influxdb/cloud/reference/syntax/line-protocol/#special-characters`]
pub fn safe_telegraf_string(string: &str) -> String {
    replace_chars(string, &TELEGRAF_ESCAPED_CHARS)
}

/// Writes an InfluxDB line-protocol string-field *value* into `buffer`, escaping `\`
/// and `"` in a single pass. Does not emit the surrounding quotes; callers own the `"..."`
/// wrapping. Allocation-free in the common case (no `\` or `"` in the input).
pub fn write_escaped_field_value(buffer: &mut Vec<u8>, value: &str) -> std::io::Result<()> {
    for chunk in value.split_inclusive(['\\', '"']) {
        let (head, trailer) = match chunk.as_bytes().last() {
            Some(&b'\\') => (&chunk[..chunk.len() - 1], &b"\\\\"[..]),
            Some(&b'"') => (&chunk[..chunk.len() - 1], &b"\\\""[..]),
            _ => (chunk, &b""[..]),
        };
        buffer.write_all(head.as_bytes())?;
        buffer.write_all(trailer)?;
    }
    Ok(())
}

pub(crate) fn write_metadata_fields_for_telegraf(
    buffer: &mut Vec<u8>,
    metadata: &[(String, String)],
) -> std::io::Result<()> {
    for (key, value) in metadata {
        let safe_key = safe_telegraf_string(key);
        write!(buffer, ",{safe_key}=\"")?;
        write_escaped_field_value(buffer, value)?;
        buffer.write_all(b"\"")?;
    }

    Ok(())
}

#[cfg(test)]
mod prometheus_tests {
    static BYTES_PROCESSED: std::sync::LazyLock<prometheus::IntCounter> =
        std::sync::LazyLock::new(|| {
            prometheus::register_int_counter!("sov_test_bytes_processed_total", "Test counter")
                .unwrap()
        });

    #[derive(Debug)]
    struct BytesProcessed(u64);

    impl super::Metric for BytesProcessed {
        fn measurement_name(&self) -> &'static str {
            "sov_test_bytes_processed"
        }

        fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
            use std::io::Write;
            write!(buffer, "{} bytes={}i", self.measurement_name(), self.0)
        }

        fn track_in_prometheus(&self) {
            BYTES_PROCESSED.inc_by(self.0);
        }
    }

    #[test]
    fn submit_tracks_metric_in_prometheus() {
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);

        super::MetricsTracker { sender }.submit(BytesProcessed(0x1234));

        assert_eq!(
            BYTES_PROCESSED.get(),
            0x1234,
            "submit must record the metric in Prometheus besides queueing it for telegraf"
        );
    }

    #[test]
    fn accepted_ws_submission_updates_last_accepted_tx_timestamp() {
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        let before = super::timestamp() / 1_000_000_000;

        super::MetricsTracker { sender }.submit_known_metric(super::HttpMetrics {
            request_method: http::Method::GET,
            request_path: "/sequencer/txs/submit/ws".to_owned(),
            response_status: http::StatusCode::OK,
            response_body_size: 0,
            handler_processing_time: std::time::Duration::from_micros(1),
            is_ws: true,
        });

        assert!(
            last_accepted_tx_timestamp() >= before,
            "an accepted WS submission must move the last accepted tx timestamp"
        );
    }

    #[test]
    fn accepted_rest_submission_updates_last_accepted_tx_timestamp() {
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        let before = super::timestamp() / 1_000_000_000;

        super::MetricsTracker { sender }.submit_known_metric(super::HttpMetrics {
            request_method: http::Method::POST,
            request_path: "/sequencer/txs".to_owned(),
            response_status: http::StatusCode::OK,
            response_body_size: 0,
            handler_processing_time: std::time::Duration::from_micros(1),
            is_ws: false,
        });

        assert!(
            last_accepted_tx_timestamp() >= before,
            "an accepted REST submission must move the last accepted tx timestamp"
        );
    }

    #[test]
    fn accepted_eth_rpc_submission_updates_last_accepted_tx_timestamp() {
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        let before = super::timestamp() / 1_000_000_000;

        super::MetricsTracker { sender }.submit_known_metric(super::RpcMetrics {
            request_name: "eth_sendRawTransaction",
            handler_processing_time: std::time::Duration::from_micros(1),
            status: 0,
        });

        assert!(
            last_accepted_tx_timestamp() >= before,
            "an accepted Ethereum RPC submission must move the last accepted tx timestamp"
        );
    }

    fn last_accepted_tx_timestamp() -> u128 {
        prometheus::TextEncoder::new()
            .encode_to_string(&prometheus::gather())
            .unwrap()
            .lines()
            .find_map(|l| l.strip_prefix("sov_rollup_last_accepted_tx_timestamp_seconds "))
            .expect("the gauge must be exported once a submission is accepted")
            .parse()
            .unwrap()
    }

    #[test]
    fn auth_and_process_stages_that_never_ran_are_not_observed() {
        let mut timings = crate::AuthAndProcessTimings::new_with_defaults("Node");
        timings.total_timer =
            crate::MaybeTimer::Completed(std::time::Duration::from_micros(0x1234));

        super::Metric::track_in_prometheus(&crate::AuthAndProcessMetrics::new([0; 32], timings));

        let exposition = prometheus::TextEncoder::new()
            .encode_to_string(&prometheus::gather())
            .unwrap();
        let observed: Vec<_> = exposition
            .lines()
            .filter(|l| {
                l.starts_with(r#"sov_rollup_auth_and_process_seconds_count{context="Node""#)
                    && !l.ends_with(" 0")
            })
            .collect();
        assert_eq!(
            observed,
            [r#"sov_rollup_auth_and_process_seconds_count{context="Node",stage="total"} 1"#]
        );
    }

    #[test]
    fn submitted_transaction_is_recorded_under_its_labels() {
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);

        super::MetricsTracker { sender }.submit_known_metric(super::TransactionProcessingMetrics {
            execution_time: std::time::Duration::from_micros(0x1234),
            tx_effect: super::TransactionEffect::Reverted,
            execution_context: "Node",
            visible_slot_number: 0x5678,
            sequencer_address: "sov1sequencer".to_string(),
            call_message: "Bank_Transfer".to_string(),
            gas_used: vec![0x1234, 0x5678],
        });

        let exposition = prometheus::TextEncoder::new()
            .encode_to_string(&prometheus::gather())
            .unwrap();
        let counts: Vec<_> = exposition
            .lines()
            .filter(|l| l.starts_with("sov_rollup_transaction_execution_seconds_count"))
            .collect();
        assert_eq!(
            counts,
            [
                r#"sov_rollup_transaction_execution_seconds_count{call_message="Bank_Transfer",context="Node",status="Reverted"} 1"#
            ]
        );
    }

    #[test]
    fn batch_metrics_are_exported() {
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        super::MetricsTracker { sender }.submit(super::BatchMetrics {
            processing_time: std::time::Duration::from_millis(250),
            transactions_count: 7,
            ignored_transactions_count: 2,
        });

        let exposition = prometheus::TextEncoder::new()
            .encode_to_string(&prometheus::gather())
            .unwrap();
        for expected in [
            "sov_rollup_batch_processing_seconds_sum 0.25",
            "sov_rollup_batch_processing_transactions_sum 7",
            "sov_rollup_batch_processing_ignored_transactions_sum 2",
        ] {
            assert!(
                exposition.lines().any(|line| line == expected),
                "missing {expected}"
            );
        }
    }

    #[test]
    fn http_metrics_bound_methods_and_preserve_route_and_status_labels() {
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        let tracker = super::MetricsTracker { sender };
        let submit = |method: &str, path: &str, status: u16, is_ws: bool| {
            tracker.submit_known_metric(super::HttpMetrics {
                request_method: method.parse().unwrap(),
                request_path: path.to_owned(),
                response_status: status.try_into().unwrap(),
                response_body_size: 0,
                handler_processing_time: std::time::Duration::from_micros(1),
                is_ws,
            });
        };

        // Paths no other test of this binary records: they all share the default registry.
        for i in 0..1_000 {
            submit(&format!("CUSTOM{i}"), "/ledger/slots", 405, false);
        }
        submit("POST", "/ledger/slots", 200, false);
        submit("POST", "/ledger/slots", 400, false);
        submit("GET", "/ledger/slots/{slot_id}", 200, false);
        submit("GET", "/ledger/slots/{slot_id}", 200, true);

        let exposition = prometheus::TextEncoder::new()
            .encode_to_string(&prometheus::gather())
            .unwrap();
        let mut counts: Vec<_> = exposition
            .lines()
            .filter(|line| {
                line.starts_with("sov_rollup_http_handlers_processing_time_seconds_count{")
                    && line.contains(r#"path="/ledger/slots"#)
            })
            .collect();
        counts.sort_unstable();
        assert_eq!(
            counts,
            [
                r#"sov_rollup_http_handlers_processing_time_seconds_count{is_ws="false",path="/ledger/slots",req_method="OTHER",resp_status="405"} 1000"#,
                r#"sov_rollup_http_handlers_processing_time_seconds_count{is_ws="false",path="/ledger/slots",req_method="POST",resp_status="200"} 1"#,
                r#"sov_rollup_http_handlers_processing_time_seconds_count{is_ws="false",path="/ledger/slots",req_method="POST",resp_status="400"} 1"#,
                r#"sov_rollup_http_handlers_processing_time_seconds_count{is_ws="false",path="/ledger/slots/{slot_id}",req_method="GET",resp_status="200"} 1"#,
                r#"sov_rollup_http_handlers_processing_time_seconds_count{is_ws="true",path="/ledger/slots/{slot_id}",req_method="GET",resp_status="200"} 1"#,
            ]
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::influxdb::config::TelegrafSocketConfig;
    use crate::influxdb::publisher::{
        metrics_publisher_task, receive_with_timeout, spawn_metrics_udp_receiver,
    };
    use crate::influxdb::tracker::timestamp;
    use sov_shutdown::SecondaryShutdownController;
    use std::io::Write;
    use std::str::FromStr;

    #[test]
    fn escaped_field_value_preserves_plain_input() {
        let mut buffer = Vec::new();
        write_escaped_field_value(&mut buffer, "plain utf-8 – no escape").unwrap();
        assert_eq!(
            std::str::from_utf8(&buffer).unwrap(),
            "plain utf-8 – no escape"
        );
    }

    #[test]
    fn escaped_field_value_escapes_backslash_and_quote() {
        let mut buffer = Vec::new();
        write_escaped_field_value(&mut buffer, r#"a\b"c"\"#).unwrap();
        assert_eq!(std::str::from_utf8(&buffer).unwrap(), r#"a\\b\"c\"\\"#);
    }

    #[test]
    fn metadata_fields_are_written_as_escaped_string_fields() {
        let mut buffer = b"my_metric,tag=value count=1".to_vec();
        let metadata = vec![
            ("block height".to_string(), "10".to_string()),
            ("path".to_string(), r#"a\b"c"#.to_string()),
        ];

        write_metadata_fields_for_telegraf(&mut buffer, &metadata).unwrap();

        assert_eq!(
            std::str::from_utf8(&buffer).unwrap(),
            r#"my_metric,tag=value count=1,block\ height="10",path="a\\b\"c""#
        );
    }

    /// Starts publisher tasks and checks that tracker pushes all required metrics
    #[tokio::test(flavor = "multi_thread")]
    async fn test_runner_metrics_published() -> anyhow::Result<()> {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
        let monitoring_config = MonitoringConfig {
            telegraf_address: TelegrafSocketConfig::udp(socket.local_addr()?),
            // Setting low, so each metric is published immediately
            max_datagram_size: Some(1),
            max_pending_metrics: None,
            tokio_runtime_metrics_interval_millis: 500,
            rpc_aggregation: RpcAggregationConfig::standard(),
        };

        let (metrics_back_sender, mut metrics_back_receiver) = tokio::sync::mpsc::channel(100);
        let secondary_shutdown_controller = SecondaryShutdownController::new();
        spawn_metrics_udp_receiver(socket, metrics_back_sender.clone());

        let (sender, receiver) = tokio::sync::mpsc::channel(10);
        let _task_handle = tokio::spawn(async move {
            metrics_publisher_task(receiver, &monitoring_config, secondary_shutdown_controller)
                .await;
        });

        let tracker = MetricsTracker { sender };

        let start = timestamp();
        tracker.track_runner_metrics(RunnerMetrics {
            da_height: 12333,
            rollup_height: 8421,
            start_at_rollup_height: None,
            stop_at_rollup_height: None,
            sync_distance: 55768,
            get_block_time: std::time::Duration::from_millis(1000),
            batches_processed: 2084,
            batch_bytes_processed: 785,
            transactions_processed: 4444,
            proofs_processed: 123854,
            proof_bytes_processed: 5432341,
            process_slot_time: std::time::Duration::from_millis(1001),
            apply_slot_time: std::time::Duration::from_millis(1002),
            stf_transition_time: std::time::Duration::from_millis(1003),
            extract_blobs_time: std::time::Duration::from_millis(1004),
            extraction_proof_time: std::time::Duration::from_millis(1005),
            processing_changes_time: std::time::Duration::from_millis(1006),
        });
        let finish = timestamp();

        let exposition = prometheus::TextEncoder::new().encode_to_string(&prometheus::gather())?;
        assert!(exposition
            .lines()
            .any(|line| line == "sov_rollup_runner_da_height 12333"));
        assert!(exposition
            .lines()
            .any(|line| line == "sov_rollup_runner_rollup_height 8421"));

        // TODO: Verify exact metrics values;
        let total_expected_number_of_metrics = 14;
        let mut received_number_of_metrics = 0;
        loop {
            let metric = match receive_with_timeout(&mut metrics_back_receiver).await {
                None => break,
                Some(m) => m,
            };
            received_number_of_metrics += 1;
            let timestamp = u128::from_str(
                metric
                    .split(' ')
                    .next_back()
                    .expect("Timestamp not found for metric"),
            )
            .expect("Failed to parse timestamp");
            assert!(
                timestamp >= start,
                "Incorrect timestamp from metric: lagging behind"
            );
            assert!(
                timestamp <= finish,
                "Incorrect timestamp from metric: running upfront"
            );
        }

        assert_eq!(3, received_number_of_metrics);
        assert!(received_number_of_metrics <= total_expected_number_of_metrics);

        Ok(())
    }

    #[derive(Debug)]
    struct MyCustomMetric {
        value: u64,
        tag: u8,
    }

    impl Metric for MyCustomMetric {
        fn measurement_name(&self) -> &'static str {
            "my_custom_metric"
        }

        fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
            write!(
                buffer,
                "{} my_tag={} my_value={}",
                self.measurement_name(),
                self.tag,
                self.value,
            )
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_custom_metric_is_published() -> anyhow::Result<()> {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
        let monitoring_config = MonitoringConfig {
            telegraf_address: TelegrafSocketConfig::udp(socket.local_addr()?),
            // Setting low, so each metric is published immediately
            max_datagram_size: Some(1),
            max_pending_metrics: None,
            tokio_runtime_metrics_interval_millis: 500,
            rpc_aggregation: RpcAggregationConfig::standard(),
        };

        let (metrics_back_sender, mut metrics_back_receiver) = tokio::sync::mpsc::channel(100);
        spawn_metrics_udp_receiver(socket, metrics_back_sender.clone());
        let secondary_shutdown_controller = SecondaryShutdownController::new();

        let (sender, receiver) = tokio::sync::mpsc::channel(10);
        let _task_handle = tokio::spawn(async move {
            metrics_publisher_task(receiver, &monitoring_config, secondary_shutdown_controller)
                .await;
        });

        let tracker = MetricsTracker { sender };

        let my_metric = MyCustomMetric { value: 120, tag: 3 };

        tracker.submit(my_metric);

        let sent_metric = receive_with_timeout(&mut metrics_back_receiver)
            .await
            .unwrap();

        assert!(
            sent_metric.starts_with("my_custom_metric my_tag=3 my_value=120 "),
            "Metrics {sent_metric} does not contain expected prefix"
        );

        Ok(())
    }
}
