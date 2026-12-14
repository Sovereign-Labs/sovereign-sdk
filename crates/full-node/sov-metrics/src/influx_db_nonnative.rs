use derive_new::new;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use crate::MaybeTimer;
#[cfg(feature = "native")]
use crate::Metric;

type ArcFormatFn =
    Arc<dyn (Fn(&[u8], &mut fmt::Formatter<'_>) -> fmt::Result) + Send + Sync + 'static>;

/// Metrics for a single state access.
#[derive(Debug)]
pub struct StateAccessMetric {
    #[allow(missing_docs)]
    pub storage_read_size: Option<u32>,
    #[allow(missing_docs)]
    pub duration: MaybeTimer,
    /// The type of access.
    pub access_type: StateAccessType,
}

/// The type of state access.
#[derive(Debug)]
pub enum StateAccessType {
    /// Fetch the size of the value
    GetSize,
    /// Fetch the value itself
    GetValue,
}

/// A key for a metric.
#[derive(Default, new)]
pub struct MetricSlotKey {
    key: Option<Arc<Vec<u8>>>,
    display_fn: Option<ArcFormatFn>,
}

impl std::fmt::Display for MetricSlotKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(key) = self.key.as_ref() else {
            return write!(f, "null");
        };
        if let Some(display_fn) = &self.display_fn {
            display_fn(key.as_slice(), f)
        } else {
            write!(f, "unknown")
        }
    }
}
impl std::fmt::Debug for MetricSlotKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(key) = self.key.as_ref() else {
            return write!(f, "null");
        };

        if let Some(display_fn) = &self.display_fn {
            write!(f, "MetricKey {{ key: ")?;
            display_fn(key.as_slice(), f)?;
            write!(f, " }}")
        } else {
            write!(f, "MetricKey {{ key: {:?} }}", key.as_slice())
        }
    }
}

impl StateAccessMetric {
    /// Creates a new state access metric.
    pub fn new_size() -> Self {
        Self {
            storage_read_size: None,
            duration: MaybeTimer::started(),
            access_type: StateAccessType::GetSize,
        }
    }

    /// Creates a new state access metric.
    pub fn new_read() -> Self {
        Self {
            storage_read_size: None,
            duration: MaybeTimer::started(),
            access_type: StateAccessType::GetValue,
        }
    }

    /// Returns a serializable placeholder metric.
    pub fn placeholder() -> Self {
        Self {
            storage_read_size: None,
            duration: MaybeTimer::Completed(Duration::from_secs(0)),
            access_type: StateAccessType::GetSize,
        }
    }
}
#[cfg(feature = "native")]
fn summarize(metrics: &StateMetrics, prefix: &str, target: &mut Vec<u8>) -> std::io::Result<()> {
    use std::io::Write;
    let total_reads = metrics.total_reads;
    let cache_misses = metrics.total_read_misses;
    let cache_miss_bytes = metrics.total_read_bytes;
    let total_read_timing = metrics.total_read_timing.as_micros();
    let slowest_read = metrics.slowest_access.duration.elapsed();
    let slowest_read_storage_read_size = metrics.slowest_access.storage_read_size.unwrap_or(0);
    let slowest_deserialization_bytes = metrics.slowest_deserialize.deserialized_bytes;
    let slowest_deserialization_duration = metrics.slowest_deserialize.duration.as_micros();
    let total_deserialize_bytes = metrics.total_deserialize_bytes;
    let total_deserialize_duration = metrics.total_deserialize_timing.as_micros();
    write!(
        target,
        ",{prefix}_total_reads={total_reads},{prefix}_total_read_duration_us={total_read_timing},{prefix}_cache_misses={cache_misses},{prefix}_cache_miss_bytes={cache_miss_bytes},{prefix}_total_deserialize_bytes={total_deserialize_bytes},{prefix}_total_deserialize_duration_us={total_deserialize_duration}",
    )?;
    write!(target, ",{prefix}_slowest_read={},{prefix}_slowest_read_storage_read_size={slowest_read_storage_read_size}", slowest_read.as_micros())?;
    write!(target, ",{prefix}_slowest_deserialization_bytes={slowest_deserialization_bytes},{prefix}_slowest_deserialization_duration_us={slowest_deserialization_duration}")?;
    if metrics.slowest_deserialize.key.display_fn.is_some() {
        write!(
            target,
            ",{prefix}_slowest_deserialization_key=\"{}\"",
            metrics.slowest_deserialize.key
        )?;
    }
    Ok(())
}

#[derive(Debug)]
pub struct SlowDeserialization {
    #[cfg_attr(not(feature = "native"), allow(dead_code))]
    key: MetricSlotKey,
    duration: Duration,
    #[cfg_attr(not(feature = "native"), allow(dead_code))]
    deserialized_bytes: u32,
}

impl SlowDeserialization {
    pub fn new(key: MetricSlotKey, duration: Duration, deserialized_bytes: u32) -> Self {
        Self {
            key,
            duration,
            deserialized_bytes,
        }
    }

    pub fn placeholder() -> Self {
        Self {
            key: MetricSlotKey {
                key: None,
                display_fn: None,
            },
            duration: Duration::from_secs(0),
            deserialized_bytes: 0,
        }
    }
}

/// Metrics on recent state accesses
#[derive(Debug)]
pub struct StateMetrics {
    #[allow(missing_docs)]
    slowest_access: StateAccessMetric,
    /// The number of reads that were dropped because the metric was full.
    pub total_reads: u64,
    /// The number of reads that did not hit the cache.
    pub total_read_misses: u64,
    /// The total time spent reading from the state.
    pub total_read_timing: Duration,
    /// The total number of bytes read from the state.
    pub total_read_bytes: u64,
    /// The total number of bytes deserialized, including cache hits
    pub total_deserialize_bytes: u64,
    /// The total time spent deserializing.
    pub total_deserialize_timing: Duration,
    /// The slowest deserialization.
    pub slowest_deserialize: SlowDeserialization,
}

impl Default for StateMetrics {
    fn default() -> Self {
        Self {
            slowest_access: StateAccessMetric::placeholder(),
            total_reads: 0,
            total_read_misses: 0,
            total_read_timing: Duration::from_secs(0),
            total_read_bytes: 0,
            total_deserialize_bytes: 0,
            total_deserialize_timing: Duration::from_secs(0),
            slowest_deserialize: SlowDeserialization::placeholder(),
        }
    }
}

impl StateMetrics {
    /// Pushes a new state access metric.
    pub fn push(&mut self, mut metric: StateAccessMetric) {
        self.total_reads = self.total_reads.saturating_add(1);
        if let Some(size) = metric.storage_read_size {
            self.total_read_bytes = self.total_read_bytes.saturating_add(size as u64);
            self.total_read_misses = self.total_read_misses.saturating_add(1);
        }
        self.total_read_timing += metric.duration.stop_and_get_elapsed();
        if metric.duration.elapsed() > self.slowest_access.duration.elapsed() {
            self.slowest_access = metric;
        }
    }

    /// Adds metrics for a deserialization.
    pub fn add_deserialize_metric(
        &mut self,
        key_bytes: Arc<Vec<u8>>,
        format_fn: Option<ArcFormatFn>,
        deserialized_bytes: u32,
        duration: Duration,
    ) {
        let key = MetricSlotKey {
            key: Some(key_bytes),
            display_fn: format_fn,
        };

        self.total_deserialize_bytes = self
            .total_deserialize_bytes
            .saturating_add(deserialized_bytes as u64);
        self.total_deserialize_timing += duration;
        if duration > self.slowest_deserialize.duration {
            self.slowest_deserialize = SlowDeserialization::new(key, duration, deserialized_bytes);
        }
    }

    /// Takes the state access metrics.
    pub fn take(&mut self) -> StateMetrics {
        std::mem::take(self)
    }

    /// Returns the number of accesses. in the current state metrics.
    pub fn len(&self) -> usize {
        self.total_reads.try_into().expect("Performed more than 4 billion state accesses in a single block on a 32-bit system. This is impossible!")
    }

    /// Returns true if there are no state accesses since the last flush
    pub fn is_empty(&self) -> bool {
        self.total_reads == 0
    }
}

/// Metrics for `auth_and_process_tx`, and the tx hash
pub struct AuthAndProcessMetrics {
    /// The transaction hash
    pub tx_hash: [u8; 32],
    /// The metrics.
    pub timings: AuthAndProcessTimings,
}

impl std::fmt::Debug for AuthAndProcessMetrics {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tx_hash_hex = hex::encode(self.tx_hash);
        write!(
            f,
            "AuthAndProcessMetrics {{ tx_hash: 0x{tx_hash_hex}, timings: {:?} }}",
            self.timings
        )
    }
}

impl AuthAndProcessMetrics {
    /// Creates a new `AuthAndProcessMetrics` instance.
    pub fn new(tx_hash: [u8; 32], timings: AuthAndProcessTimings) -> Self {
        Self { tx_hash, timings }
    }
}

#[cfg(feature = "native")]
impl Metric for AuthAndProcessMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_auth_and_process_metrics"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        use std::io::Write;
        let metric_name = self.measurement_name();
        let t = &self.timings;

        let fields = [
            ("total_time_us", t.total_timer),
            ("auth_time_us", t.auth),
            ("resolve_context_time_us", t.resolve_context_timer),
            ("check_uniqueness_time_us", t.check_uniqueness_timer),
            ("mark_tx_attempted_time_us", t.mark_tx_attempted_timer),
            ("attempt_tx_time_us", t.attempt_tx_timer),
            ("reserve_gas_time_us", t.reserve_gas_timer),
            ("refund_remaining_gas_time_us", t.refund_remaining_gas_timer),
            ("reward_prover_time_us", t.reward_prover_timer),
        ];

        write!(
            buffer,
            "{metric_name},context={} ",
            self.timings.execution_context
        )?;
        for (i, (field, timer)) in fields.iter().enumerate() {
            if i > 0 {
                write!(buffer, ",")?;
            }
            write!(buffer, "{field}={}", timer.elapsed().as_micros())?;
        }

        summarize(&t.attempt_tx_access_metrics, "attempt_tx", buffer)?;
        Ok(())
    }

    // Recorded per transaction: the labelled children of the known contexts are resolved once.
    fn track_in_prometheus(&self) {
        use prometheus::{Counter, Histogram, IntCounter};

        struct Children {
            stages: [Histogram; 9],
            counts: [IntCounter; 4],
            seconds: [Counter; 2],
        }
        static STAGES: std::sync::LazyLock<prometheus::HistogramVec> =
            std::sync::LazyLock::new(|| {
                prometheus::register_histogram_vec!(
                    "sov_rollup_auth_and_process_seconds",
                    "Time spent in each stage of authenticating and processing a transaction",
                    &["context", "stage"],
                    crate::duration_buckets()
                )
                .unwrap()
            });
        static COUNTS: std::sync::LazyLock<[prometheus::IntCounterVec; 4]> =
            std::sync::LazyLock::new(|| {
                [
                    ("reads", "State reads while executing transactions"),
                    ("read_misses", "State reads that missed the cache"),
                    ("read_bytes", "Bytes read from storage on cache misses"),
                    ("deserialize_bytes", "Bytes of state values deserialized"),
                ]
                .map(|(field, help)| {
                    prometheus::register_int_counter_vec!(
                        format!("sov_rollup_auth_and_process_attempt_tx_{field}_total"),
                        help,
                        &["context"]
                    )
                    .unwrap()
                })
            });
        static SECONDS: std::sync::LazyLock<[prometheus::CounterVec; 2]> =
            std::sync::LazyLock::new(|| {
                [
                    (
                        "read",
                        "Time spent reading state while executing transactions",
                    ),
                    ("deserialize", "Time spent deserializing state values"),
                ]
                .map(|(field, help)| {
                    prometheus::register_counter_vec!(
                        format!("sov_rollup_auth_and_process_attempt_tx_{field}_seconds_total"),
                        help,
                        &["context"]
                    )
                    .unwrap()
                })
            });
        const STAGE_NAMES: [&str; 9] = [
            "total",
            "auth",
            "resolve_context",
            "check_uniqueness",
            "mark_tx_attempted",
            "attempt_tx",
            "reserve_gas",
            "refund_remaining_gas",
            "reward_prover",
        ];
        // The `ExecutionContext` names, which sov-metrics cannot import.
        const CONTEXTS: [&str; 3] = ["SequencerWarmUp", "Sequencer", "Node"];
        fn resolve(context: &str) -> Children {
            Children {
                stages: STAGE_NAMES.map(|stage| STAGES.with_label_values(&[context, stage])),
                counts: COUNTS
                    .each_ref()
                    .map(|counter| counter.with_label_values(&[context])),
                seconds: SECONDS
                    .each_ref()
                    .map(|counter| counter.with_label_values(&[context])),
            }
        }
        static KNOWN: std::sync::LazyLock<[Children; 3]> =
            std::sync::LazyLock::new(|| CONTEXTS.map(resolve));

        let t = &self.timings;
        let unknown;
        let children = match CONTEXTS.iter().position(|c| *c == t.execution_context) {
            Some(i) => &KNOWN[i],
            None => {
                unknown = resolve(t.execution_context);
                &unknown
            }
        };
        let [total, auth, resolve_context, check_uniqueness, mark_tx_attempted, attempt_tx, reserve_gas, refund_remaining_gas, reward_prover] =
            &children.stages;
        for (histogram, timer) in [
            (total, &t.total_timer),
            (auth, &t.auth),
            (resolve_context, &t.resolve_context_timer),
            (check_uniqueness, &t.check_uniqueness_timer),
            (mark_tx_attempted, &t.mark_tx_attempted_timer),
            (attempt_tx, &t.attempt_tx_timer),
            (reserve_gas, &t.reserve_gas_timer),
            (refund_remaining_gas, &t.refund_remaining_gas_timer),
            (reward_prover, &t.reward_prover_timer),
        ] {
            // A stage that never ran must not count as a zero-length sample.
            if !matches!(timer, MaybeTimer::None) {
                histogram.observe(timer.elapsed().as_secs_f64());
            }
        }
        let access = &t.attempt_tx_access_metrics;
        let [reads, read_misses, read_bytes, deserialize_bytes] = &children.counts;
        reads.inc_by(access.total_reads);
        read_misses.inc_by(access.total_read_misses);
        read_bytes.inc_by(access.total_read_bytes);
        deserialize_bytes.inc_by(access.total_deserialize_bytes);
        let [read, deserialize] = &children.seconds;
        read.inc_by(access.total_read_timing.as_secs_f64());
        deserialize.inc_by(access.total_deserialize_timing.as_secs_f64());
    }
}

/// Timings for `auth_and_process_tx`
#[derive(Debug)]
pub struct AuthAndProcessTimings {
    /// Time to deserialize and authenticate the tx. Includes no state access in the starter
    pub auth: MaybeTimer,
    /// The total time it took to authenticate and process the tx.
    pub total_timer: MaybeTimer,
    /// Timer for resolving the context.
    pub resolve_context_timer: MaybeTimer,
    /// State Accesses performed while resolving the context.
    pub resolve_context_access_metrics: StateMetrics,
    /// Timer for checking uniqueness.
    pub check_uniqueness_timer: MaybeTimer,
    /// State Accesses performed while checking uniqueness.
    pub check_uniqueness_access_metrics: StateMetrics,
    /// Timer for marking the tx as attempted.
    pub mark_tx_attempted_timer: MaybeTimer,
    /// State Accesses performed while marking the tx as attempted.
    pub mark_tx_attempted_access_metrics: StateMetrics,
    /// Timer for executing the tx.
    pub attempt_tx_timer: MaybeTimer,
    /// State Accesses performed while executing the tx.
    pub attempt_tx_access_metrics: StateMetrics,
    /// Timer for reserving gas.
    pub reserve_gas_timer: MaybeTimer,
    /// State Accesses performed while reserving gas.
    pub reserve_gas_access_metrics: StateMetrics,
    /// Timer for refunding remaining gas.
    pub refund_remaining_gas_timer: MaybeTimer,
    /// State Accesses performed while refunding remaining gas.
    pub refund_remaining_gas_access_metrics: StateMetrics,
    /// Timer for rewarding the prover.
    pub reward_prover_timer: MaybeTimer,
    /// State Accesses performed while rewarding the prover.
    pub reward_prover_access_metrics: StateMetrics,
    /// The execution context for the transaction.
    pub execution_context: &'static str,
}

impl AuthAndProcessTimings {
    /// Creates a new `AuthAndProcessTimings` instance.
    pub fn new_with_defaults(execution_context: &'static str) -> Self {
        Self {
            auth: MaybeTimer::default(),
            total_timer: MaybeTimer::default(),
            resolve_context_timer: MaybeTimer::default(),
            resolve_context_access_metrics: StateMetrics::default(),
            check_uniqueness_timer: MaybeTimer::default(),
            check_uniqueness_access_metrics: StateMetrics::default(),
            mark_tx_attempted_timer: MaybeTimer::default(),
            mark_tx_attempted_access_metrics: StateMetrics::default(),
            attempt_tx_timer: MaybeTimer::default(),
            attempt_tx_access_metrics: StateMetrics::default(),
            reserve_gas_timer: MaybeTimer::default(),
            reserve_gas_access_metrics: StateMetrics::default(),
            refund_remaining_gas_timer: MaybeTimer::default(),
            refund_remaining_gas_access_metrics: StateMetrics::default(),
            reward_prover_timer: MaybeTimer::default(),
            reward_prover_access_metrics: StateMetrics::default(),
            execution_context,
        }
    }
}
