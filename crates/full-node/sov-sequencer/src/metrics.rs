use std::io::Write;

use sov_metrics::Metric;

/// Gauge of the latest sequence number produced by the sequencer.
/// Emitted as `sov_rollup_current_sequence_number`. Should increase monotonically;
/// flatlining while the rollup is live indicates the sequencer is stalled.
#[derive(Debug)]
struct CurrentSequenceNumberMetric {
    /// Latest sequence number emitted.
    sequence_number: u64,
}

impl Metric for CurrentSequenceNumberMetric {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_current_sequence_number"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{} current_sequence_number={}",
            self.measurement_name(),
            self.sequence_number,
        )
    }

    fn track_in_prometheus(&self) {
        static SEQUENCE_NUMBER: std::sync::LazyLock<sov_metrics::prometheus::IntGauge> =
            std::sync::LazyLock::new(|| {
                sov_metrics::prometheus::register_int_gauge!(
                    "sov_rollup_current_sequence_number",
                    "Latest sequence number produced by the sequencer"
                )
                .unwrap()
            });
        SEQUENCE_NUMBER.set(self.sequence_number as i64);
    }
}

/// Gauge of the transaction count in the currently-open batch.
/// Emitted as `sov_rollup_in_progress_batch_size`. Growing unboundedly means the sequencer
/// is accumulating txs but not closing the batch; cross-check `sov_rollup_preferred_sequencer_channel`.
#[derive(Debug)]
struct InProgressBatchSizeMetric {
    /// Number of transactions in the currently-open batch.
    num_txs: u64,
}

impl Metric for InProgressBatchSizeMetric {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_in_progress_batch_size"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{} num_txs={}",
            self.measurement_name(),
            self.num_txs,
        )
    }

    fn track_in_prometheus(&self) {
        static NUM_TXS: std::sync::LazyLock<sov_metrics::prometheus::IntGauge> =
            std::sync::LazyLock::new(|| {
                sov_metrics::prometheus::register_int_gauge!(
                    "sov_rollup_in_progress_batch_size_num_txs",
                    "Transactions in the currently open batch"
                )
                .unwrap()
            });
        NUM_TXS.set(self.num_txs as i64);
    }
}

pub fn track_sequence_number(sequence_number: u64) {
    sov_metrics::track_metrics(|tracker| {
        tracker.submit(CurrentSequenceNumberMetric { sequence_number });
    });
}

pub fn track_in_progress_batch_size(num_txs: u64) {
    sov_metrics::track_metrics(|tracker| {
        tracker.submit(InProgressBatchSizeMetric { num_txs });
    });
}

/// Gauge of the signed gap between the sequencer's next-unassigned sequence number and
/// what the node observes. Emitted as `sov_rollup_sequence_number_delta`.
///
/// Brief non-zero values during rebase are normal; sustained non-zero = desync between
/// sequencer and node.
#[derive(Debug)]
struct SequenceNumberDeltaMetric {
    /// `sequencer_next - node_next`. Signed because either side can be ahead transiently.
    delta: i64,
}

impl Metric for SequenceNumberDeltaMetric {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_sequence_number_delta"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(buffer, "{} delta={}i", self.measurement_name(), self.delta,)
    }

    fn track_in_prometheus(&self) {
        static DELTA: std::sync::LazyLock<sov_metrics::prometheus::IntGauge> =
            std::sync::LazyLock::new(|| {
                sov_metrics::prometheus::register_int_gauge!(
                    "sov_rollup_sequence_number_delta",
                    "Sequencer's next sequence number minus the node's"
                )
                .unwrap()
            });
        DELTA.set(self.delta);
    }
}

pub fn track_sequence_number_delta(delta: i64) {
    sov_metrics::track_metrics(|tracker| {
        tracker.submit(SequenceNumberDeltaMetric { delta });
    });
}

#[derive(Debug)]
pub struct PreferredSequencerUpdateStateMetrics {
    pub duration: std::time::Duration,
    pub total_message_processing_duration: std::time::Duration,
    pub batches_count: u64,
    pub transactions_count: u64,
    pub in_progress_batch: bool,
    pub time_spent_fetching_batches: std::time::Duration,
}

impl Metric for PreferredSequencerUpdateStateMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_preferred_sequencer_update_state"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{} duration_ms={},total_message_processing_duration_ms={},fetch_batches_duration_us={},batches_count={},transactions_count={},in_progress_batch={}",
            self.measurement_name(),
            self.duration.as_millis(),
            self.total_message_processing_duration.as_millis(),
            self.time_spent_fetching_batches.as_micros(),
            self.batches_count,
            self.transactions_count,
            self.in_progress_batch
        )
    }

    fn track_in_prometheus(&self) {
        static TIMES: std::sync::LazyLock<sov_metrics::prometheus::HistogramVec> =
            std::sync::LazyLock::new(|| {
                sov_metrics::prometheus::register_histogram_vec!(
                    "sov_rollup_preferred_sequencer_update_state_seconds",
                    "Time spent in each stage of a preferred sequencer state update",
                    &["stage"],
                    sov_metrics::duration_buckets()
                )
                .unwrap()
            });
        static COUNTS: std::sync::LazyLock<[sov_metrics::prometheus::IntCounter; 2]> =
            std::sync::LazyLock::new(|| {
                [
                    (
                        "batches",
                        "Batches replayed by preferred sequencer state updates",
                    ),
                    (
                        "transactions",
                        "Transactions replayed by preferred sequencer state updates",
                    ),
                ]
                .map(|(field, help)| {
                    sov_metrics::prometheus::register_int_counter!(
                        format!("sov_rollup_preferred_sequencer_update_state_{field}_total"),
                        help
                    )
                    .unwrap()
                })
            });
        static IN_PROGRESS_BATCH: std::sync::LazyLock<sov_metrics::prometheus::IntGauge> =
            std::sync::LazyLock::new(|| {
                sov_metrics::prometheus::register_int_gauge!(
                    "sov_rollup_preferred_sequencer_update_state_in_progress_batch",
                    "1 if the last state update left a batch open, else 0"
                )
                .unwrap()
            });
        for (stage, time) in [
            ("total", self.duration),
            ("message_processing", self.total_message_processing_duration),
            ("fetch_batches", self.time_spent_fetching_batches),
        ] {
            TIMES
                .with_label_values(&[stage])
                .observe(time.as_secs_f64());
        }
        COUNTS[0].inc_by(self.batches_count);
        COUNTS[1].inc_by(self.transactions_count);
        IN_PROGRESS_BATCH.set(self.in_progress_batch as i64);
    }
}

#[derive(Debug)]
pub struct PreferredSequencerChannelMetrics {
    pub duration: std::time::Duration,
    pub reason: &'static str,
    pub channel_size: u32,
}

impl Metric for PreferredSequencerChannelMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_preferred_sequencer_channel"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{},reason={} duration_us={},channel_size={}",
            self.measurement_name(),
            self.reason,
            self.duration.as_micros(),
            self.channel_size,
        )
    }

    fn track_in_prometheus(&self) {
        static DURATION: std::sync::LazyLock<sov_metrics::prometheus::HistogramVec> =
            std::sync::LazyLock::new(|| {
                sov_metrics::prometheus::register_histogram_vec!(
                    "sov_rollup_preferred_sequencer_channel_duration_seconds",
                    "Time spent handling a preferred sequencer channel message, by reason",
                    &["reason"],
                    sov_metrics::duration_buckets()
                )
                .unwrap()
            });
        static CHANNEL_SIZE: std::sync::LazyLock<sov_metrics::prometheus::IntGauge> =
            std::sync::LazyLock::new(|| {
                sov_metrics::prometheus::register_int_gauge!(
                    "sov_rollup_preferred_sequencer_channel_size",
                    "Messages queued in the preferred sequencer channel"
                )
                .unwrap()
            });
        DURATION
            .with_label_values(&[self.reason])
            .observe(self.duration.as_secs_f64());
        CHANNEL_SIZE.set(self.channel_size.into());
    }
}

#[derive(Debug)]
pub struct PreferredSequencerChannelMetricsBatch {
    pub metrics: Vec<PreferredSequencerChannelMetrics>,
}

impl Metric for PreferredSequencerChannelMetricsBatch {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_preferred_sequencer_channel"
    }

    fn track_in_prometheus(&self) {
        for metric in &self.metrics {
            metric.track_in_prometheus();
        }
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        if self.metrics.is_empty() {
            return Ok(());
        }
        for (i, metric) in self.metrics.iter().enumerate() {
            metric.serialize_for_telegraf(buffer)?;
            if i != (self.metrics.len() - 1) {
                buffer.push(b'\n');
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct PreferredSequencerExecutorEventMetrics {
    pub event_type: &'static str,
    pub duration: std::time::Duration,
    pub batch_size: usize,
}

impl Metric for PreferredSequencerExecutorEventMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_preferred_sequencer_executor_event"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{},event_type={} duration_us={},batch_size={}",
            self.measurement_name(),
            self.event_type,
            self.duration.as_micros(),
            self.batch_size,
        )
    }

    fn track_in_prometheus(&self) {
        static DURATION: std::sync::LazyLock<sov_metrics::prometheus::HistogramVec> =
            std::sync::LazyLock::new(|| {
                sov_metrics::prometheus::register_histogram_vec!(
                    "sov_rollup_preferred_sequencer_executor_event_duration_seconds",
                    "Time the side effects executor spent on an event, by event type",
                    &["event_type"],
                    sov_metrics::duration_buckets()
                )
                .unwrap()
            });
        static BATCH_SIZE: std::sync::LazyLock<sov_metrics::prometheus::IntCounterVec> =
            std::sync::LazyLock::new(|| {
                sov_metrics::prometheus::register_int_counter_vec!(
                    "sov_rollup_preferred_sequencer_executor_event_batch_size_total",
                    "Sum of the batch sizes of side effects executor events, by event type",
                    &["event_type"]
                )
                .unwrap()
            });
        DURATION
            .with_label_values(&[self.event_type])
            .observe(self.duration.as_secs_f64());
        BATCH_SIZE
            .with_label_values(&[self.event_type])
            .inc_by(self.batch_size as u64);
    }
}

#[derive(Debug)]
pub struct PreferredSequencerFetchBatchesToReplayMetrics {
    pub duration: std::time::Duration,
    pub num_batches: u64,
    pub num_transactions: usize,
}

impl Metric for PreferredSequencerFetchBatchesToReplayMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_preferred_sequencer_fetch_batches_to_replay"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{} duration_us={},num_batches={},num_transactions={}",
            self.measurement_name(),
            self.duration.as_micros(),
            self.num_batches,
            self.num_transactions,
        )
    }

    fn track_in_prometheus(&self) {
        static DURATION: std::sync::LazyLock<sov_metrics::prometheus::Histogram> =
            std::sync::LazyLock::new(|| {
                sov_metrics::prometheus::register_histogram!(
                    "sov_rollup_preferred_sequencer_fetch_batches_to_replay_duration_seconds",
                    "Time to fetch completed batches to replay",
                    sov_metrics::duration_buckets()
                )
                .unwrap()
            });
        static COUNTERS: std::sync::LazyLock<[sov_metrics::prometheus::IntCounter; 2]> =
            std::sync::LazyLock::new(|| {
                [
                    ("batches", "Batches fetched to replay"),
                    ("transactions", "Transactions fetched to replay"),
                ]
                .map(|(field, help)| {
                    sov_metrics::prometheus::register_int_counter!(
                        format!(
                            "sov_rollup_preferred_sequencer_fetch_batches_to_replay_{field}_total"
                        ),
                        help
                    )
                    .unwrap()
                })
            });
        let [batches, transactions] = &*COUNTERS;
        DURATION.observe(self.duration.as_secs_f64());
        batches.inc_by(self.num_batches);
        transactions.inc_by(self.num_transactions as u64);
    }
}

#[derive(Debug)]
pub struct PreferredSequencerSlotNumberMetrics {
    pub true_slot_number: u64,
    pub latest_finalized_slot_number: u64,
    pub node_visible_slot_number: u64,
    pub seq_visible_slot_number: u64,
}

impl Metric for PreferredSequencerSlotNumberMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_preferred_sequencer_slot_numbers"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{} true_slot={},last_finalized_slot={},node_visible_slot={},seq_visible_slot={}",
            self.measurement_name(),
            self.true_slot_number,
            self.latest_finalized_slot_number,
            self.node_visible_slot_number,
            self.seq_visible_slot_number,
        )
    }

    fn track_in_prometheus(&self) {
        static GAUGES: std::sync::LazyLock<[sov_metrics::prometheus::IntGauge; 4]> =
            std::sync::LazyLock::new(|| {
                [
                    ("true_slot", "Current true slot number"),
                    ("last_finalized_slot", "Last finalized slot number"),
                    ("node_visible_slot", "Visible slot number of the node"),
                    ("seq_visible_slot", "Visible slot number of the sequencer"),
                ]
                .map(|(field, help)| {
                    sov_metrics::prometheus::register_int_gauge!(
                        format!("sov_rollup_preferred_sequencer_slot_numbers_{field}"),
                        help
                    )
                    .unwrap()
                })
            });
        let [true_slot, last_finalized_slot, node_visible_slot, seq_visible_slot] = &*GAUGES;
        true_slot.set(self.true_slot_number as i64);
        last_finalized_slot.set(self.latest_finalized_slot_number as i64);
        node_visible_slot.set(self.node_visible_slot_number as i64);
        seq_visible_slot.set(self.seq_visible_slot_number as i64);
    }
}

#[derive(Debug)]
pub struct PreferredSequencerPruneMetrics {
    pub duration_ms: u64,
}

impl Metric for PreferredSequencerPruneMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_preferred_sequencer_prune"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{} duration_ms={}",
            self.measurement_name(),
            self.duration_ms,
        )
    }

    fn track_in_prometheus(&self) {
        static DURATION: std::sync::LazyLock<sov_metrics::prometheus::Histogram> =
            std::sync::LazyLock::new(|| {
                sov_metrics::prometheus::register_histogram!(
                    "sov_rollup_preferred_sequencer_prune_duration_seconds",
                    "Time to prune the preferred sequencer's database",
                    sov_metrics::duration_buckets()
                )
                .unwrap()
            });
        DURATION.observe(std::time::Duration::from_millis(self.duration_ms).as_secs_f64());
    }
}

#[derive(Debug, Default)]
pub struct PreferredSequencerExecutorEventSendingMetrics {
    pub blocked_for_us: u64,
    pub queue_depth: usize,
}

impl Metric for PreferredSequencerExecutorEventSendingMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_preferred_sequencer_executor_event_sending"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{} blocked_for_us={},queue_depth={}",
            self.measurement_name(),
            self.blocked_for_us,
            self.queue_depth,
        )
    }

    fn track_in_prometheus(&self) {
        static BLOCKED: std::sync::LazyLock<sov_metrics::prometheus::Counter> =
            std::sync::LazyLock::new(|| {
                sov_metrics::prometheus::register_counter!(
                    "sov_rollup_preferred_sequencer_executor_event_sending_blocked_seconds_total",
                    "Time spent blocked sending events to the side effects executor"
                )
                .unwrap()
            });
        static QUEUE_DEPTH: std::sync::LazyLock<sov_metrics::prometheus::IntGauge> =
            std::sync::LazyLock::new(|| {
                sov_metrics::prometheus::register_int_gauge!(
                    "sov_rollup_preferred_sequencer_executor_event_sending_queue_depth",
                    "Events queued for the side effects executor"
                )
                .unwrap()
            });
        BLOCKED.inc_by(std::time::Duration::from_micros(self.blocked_for_us).as_secs_f64());
        QUEUE_DEPTH.set(self.queue_depth as i64);
    }
}

/// Metric for main queue blocked time (sender side).
/// Only submitted when the send was actually blocked (blocked_for_us > 0).
#[derive(Debug)]
pub struct NonceBufferMainQueueBlockedMetric {
    /// How long the send was blocked waiting for capacity (microseconds).
    pub blocked_for_us: u64,
}

impl Metric for NonceBufferMainQueueBlockedMetric {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_nonce_buffer_main_queue_blocked"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{} blocked_for_us={}",
            self.measurement_name(),
            self.blocked_for_us,
        )
    }

    fn track_in_prometheus(&self) {
        static BLOCKED: std::sync::LazyLock<sov_metrics::prometheus::Histogram> =
            std::sync::LazyLock::new(|| {
                sov_metrics::prometheus::register_histogram!(
                "sov_rollup_nonce_buffer_main_queue_blocked_seconds",
                "Time a send to the nonce buffer main queue was blocked, for blocked sends only",
                sov_metrics::duration_buckets()
            )
                .unwrap()
            });
        BLOCKED.observe(std::time::Duration::from_micros(self.blocked_for_us).as_secs_f64());
    }
}

/// Metric for main queue depth, meant to be used batched.
#[derive(Debug)]
pub struct NonceBufferMainQueueDepthMetric {
    /// Current depth of the queue.
    pub queue_depth: usize,
}

impl Metric for NonceBufferMainQueueDepthMetric {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_nonce_buffer_main_queue_depth"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{} queue_depth={}",
            self.measurement_name(),
            self.queue_depth,
        )
    }

    fn track_in_prometheus(&self) {
        static QUEUE_DEPTH: std::sync::LazyLock<sov_metrics::prometheus::IntGauge> =
            std::sync::LazyLock::new(|| {
                sov_metrics::prometheus::register_int_gauge!(
                    "sov_rollup_nonce_buffer_main_queue_depth",
                    "Items in the nonce buffer main queue"
                )
                .unwrap()
            });
        QUEUE_DEPTH.set(self.queue_depth as i64);
    }
}

/// Combined metric for timeout queue, meant to be used batched.
#[derive(Debug)]
pub struct NonceBufferTimeoutQueueMetric {
    /// How long the send was blocked waiting for capacity (microseconds).
    pub blocked_for_us: u64,
    /// Current depth of the queue after sending.
    pub queue_depth: usize,
}

impl Metric for NonceBufferTimeoutQueueMetric {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_nonce_buffer_timeout_queue"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{} blocked_for_us={},queue_depth={}",
            self.measurement_name(),
            self.blocked_for_us,
            self.queue_depth,
        )
    }

    fn track_in_prometheus(&self) {
        static BLOCKED: std::sync::LazyLock<sov_metrics::prometheus::Counter> =
            std::sync::LazyLock::new(|| {
                sov_metrics::prometheus::register_counter!(
                    "sov_rollup_nonce_buffer_timeout_queue_blocked_seconds_total",
                    "Time spent blocked sending to the nonce buffer timeout queue"
                )
                .unwrap()
            });
        static QUEUE_DEPTH: std::sync::LazyLock<sov_metrics::prometheus::IntGauge> =
            std::sync::LazyLock::new(|| {
                sov_metrics::prometheus::register_int_gauge!(
                    "sov_rollup_nonce_buffer_timeout_queue_queue_depth",
                    "Items in the nonce buffer timeout queue"
                )
                .unwrap()
            });
        BLOCKED.inc_by(std::time::Duration::from_micros(self.blocked_for_us).as_secs_f64());
        QUEUE_DEPTH.set(self.queue_depth as i64);
    }
}

/// Generic batch wrapper for any metric type.
/// Serializes multiple metrics separated by newlines.
#[derive(Debug)]
pub struct MetricBatch<M: Metric> {
    pub metrics: Vec<M>,
}

impl<M: Metric> Metric for MetricBatch<M> {
    fn measurement_name(&self) -> &'static str {
        // Return empty string since each metric has its own name
        // TODO: in practice measurement names are usually static, if this is always the case then
        // we could refactor it to not take `&self` and use `M::measurement_name()` here. #2264
        ""
    }

    fn track_in_prometheus(&self) {
        for metric in &self.metrics {
            metric.track_in_prometheus();
        }
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        if self.metrics.is_empty() {
            return Ok(());
        }
        for (i, metric) in self.metrics.iter().enumerate() {
            metric.serialize_for_telegraf(buffer)?;
            if i != (self.metrics.len() - 1) {
                buffer.push(b'\n');
            }
        }
        Ok(())
    }
}

/// Helper struct for batching metrics and flushing when batch is full.
/// Accumulates metrics and submits them in batches for efficiency.
pub struct MetricBatcher<M: Metric> {
    batch: Vec<M>,
    batch_size: usize,
}

impl<M: Metric + 'static> MetricBatcher<M> {
    /// Create a new batcher with the specified batch size.
    pub fn new(batch_size: usize) -> Self {
        Self {
            batch: Vec::with_capacity(batch_size),
            batch_size,
        }
    }

    /// Add a metric to the batch. Flushes automatically when batch is full.
    pub fn push(&mut self, metric: M) {
        self.batch.push(metric);
        if self.batch.len() >= self.batch_size {
            self.flush();
        }
    }

    /// Flush any accumulated metrics immediately.
    pub fn flush(&mut self) {
        if !self.batch.is_empty() {
            let metrics = std::mem::replace(&mut self.batch, Vec::with_capacity(self.batch_size));
            sov_metrics::track_metrics(|t| {
                t.submit(MetricBatch { metrics });
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use sov_metrics::Metric;

    #[test]
    fn slot_numbers_are_tracked_in_matching_gauges() {
        super::PreferredSequencerSlotNumberMetrics {
            true_slot_number: 0x1234,
            latest_finalized_slot_number: 0x1235,
            node_visible_slot_number: 0x1236,
            seq_visible_slot_number: 0x1237,
        }
        .track_in_prometheus();

        let exposition = sov_metrics::prometheus::TextEncoder::new()
            .encode_to_string(&sov_metrics::prometheus::gather())
            .unwrap();
        let samples: Vec<_> = exposition
            .lines()
            .filter(|l| l.starts_with("sov_rollup_preferred_sequencer_slot_numbers_"))
            .collect();
        assert_eq!(
            samples,
            [
                r#"sov_rollup_preferred_sequencer_slot_numbers_last_finalized_slot 4661"#,
                r#"sov_rollup_preferred_sequencer_slot_numbers_node_visible_slot 4662"#,
                r#"sov_rollup_preferred_sequencer_slot_numbers_seq_visible_slot 4663"#,
                r#"sov_rollup_preferred_sequencer_slot_numbers_true_slot 4660"#,
            ]
        );
    }
}
