//! High level metrics of CelestiaService.
//! Can include multiple API calls.
//! Always measured on success.
use crate::metrics::RollupNamespace;
use crate::verifier::address::CelestiaAddress;
use crate::CompressOnSubmit;
use celestia_types::namespace_data::NamespaceData;
use sov_metrics::Metric;
use std::io::Write;

/// High level metrics about fetching full block data: header and data.
#[derive(Debug)]
pub(crate) struct GetBlockMeasurement {
    pub height: u64,
    pub square_width: u16,
    // This includes all futures running concurrently
    pub futures_time: std::time::Duration,
    pub build_relevant_data: std::time::Duration,
    pub batch_ns_metrics: NamespaceDataMetrics,
    pub proof_ns_metrics: NamespaceDataMetrics,
    pub total_time: std::time::Duration,
}

impl Metric for GetBlockMeasurement {
    fn measurement_name(&self) -> &'static str {
        "sov_celestia_adapter_get_block"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        let name = self.measurement_name();
        let height = self.height;
        let square_width = self.square_width;
        let futures_us = self.futures_time.as_micros();
        let build_data_us = self.build_relevant_data.as_micros();
        let total_time_us = self.total_time.as_micros();
        let batch_rows = self.batch_ns_metrics.rows;
        let batch_shares = self.batch_ns_metrics.shares;
        let proof_rows = self.proof_ns_metrics.rows;
        let proof_shares = self.proof_ns_metrics.shares;

        write!(
            buffer,
            "{name} height={height},square_width={square_width},futures_us={futures_us},build_data_us={build_data_us},total_time_us={total_time_us},batch_rows={batch_rows},batch_shares={batch_shares},proof_rows={proof_rows},proof_shares={proof_shares}",
        )
    }

    fn track_in_prometheus(&self) {
        static TIMES: std::sync::LazyLock<sov_metrics::prometheus::HistogramVec> =
            std::sync::LazyLock::new(|| {
                sov_metrics::prometheus::register_histogram_vec!(
                    "sov_celestia_adapter_get_block_seconds",
                    "Time spent in each stage of fetching a Celestia block",
                    &["stage"],
                    sov_metrics::duration_buckets()
                )
                .unwrap()
            });
        static BLOCK: std::sync::LazyLock<[sov_metrics::prometheus::IntGauge; 2]> =
            std::sync::LazyLock::new(|| {
                [
                    ("height", "Height of the last fetched Celestia block"),
                    (
                        "square_width",
                        "Square width of the last fetched Celestia block",
                    ),
                ]
                .map(|(field, help)| {
                    sov_metrics::prometheus::register_int_gauge!(
                        format!("sov_celestia_adapter_get_block_{field}"),
                        help
                    )
                    .unwrap()
                })
            });
        static NAMESPACE_DATA: std::sync::LazyLock<[sov_metrics::prometheus::IntCounterVec; 2]> =
            std::sync::LazyLock::new(|| {
                [
                    (
                        "rows",
                        "Rows holding rollup namespace data in fetched blocks",
                    ),
                    (
                        "shares",
                        "Shares of rollup namespace data in fetched blocks",
                    ),
                ]
                .map(|(field, help)| {
                    sov_metrics::prometheus::register_int_counter_vec!(
                        format!("sov_celestia_adapter_get_block_{field}_total"),
                        help,
                        &["namespace"]
                    )
                    .unwrap()
                })
            });
        for (stage, time) in [
            ("futures", self.futures_time),
            ("build_data", self.build_relevant_data),
            ("total", self.total_time),
        ] {
            TIMES
                .with_label_values(&[stage])
                .observe(time.as_secs_f64());
        }
        BLOCK[0].set(self.height as i64);
        BLOCK[1].set(self.square_width as i64);
        for (namespace, data) in [
            (RollupNamespace::Batch, &self.batch_ns_metrics),
            (RollupNamespace::Proof, &self.proof_ns_metrics),
        ] {
            let namespace = [namespace.as_str()];
            NAMESPACE_DATA[0]
                .with_label_values(&namespace)
                .inc_by(data.rows as u64);
            NAMESPACE_DATA[1]
                .with_label_values(&namespace)
                .inc_by(data.shares as u64);
        }
    }
}

#[derive(Debug)]
pub(crate) struct NamespaceDataMetrics {
    rows: usize,
    shares: usize,
}

impl NamespaceDataMetrics {
    pub fn new(data: &NamespaceData) -> Self {
        let rows = data.rows();
        let shares = rows.iter().map(|r| r.shares.len()).sum();
        Self {
            rows: rows.len(),
            shares,
        }
    }
}

#[derive(Debug)]
pub(crate) struct BlobSubmitMeasurement {
    pub namespace: RollupNamespace,
    pub bytes: usize,
    pub lock_acquisition_time: std::time::Duration,
    pub submit_time: std::time::Duration,
    pub total_time: std::time::Duration,
}

impl Metric for BlobSubmitMeasurement {
    fn measurement_name(&self) -> &'static str {
        "sov_celestia_adapter_submit_blob"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        let name = self.measurement_name();
        let namespace = self.namespace;
        let bytes = self.bytes;
        let lock_acquisition_us = self.lock_acquisition_time.as_micros();
        let submit_time_us = self.submit_time.as_micros();
        let total_time_us = self.total_time.as_micros();
        write!(
            buffer,
            "{name},namespace={namespace} bytes={bytes},lock_acquisition_us={lock_acquisition_us},submit_time_us={submit_time_us},total_time_us={total_time_us}"
        )
    }

    fn track_in_prometheus(&self) {
        static TIMES: std::sync::LazyLock<sov_metrics::prometheus::HistogramVec> =
            std::sync::LazyLock::new(|| {
                sov_metrics::prometheus::register_histogram_vec!(
                    "sov_celestia_adapter_submit_blob_seconds",
                    "Time spent in each stage of submitting a blob to Celestia",
                    &["namespace", "stage"],
                    sov_metrics::duration_buckets()
                )
                .unwrap()
            });
        static BYTES: std::sync::LazyLock<sov_metrics::prometheus::IntCounterVec> =
            std::sync::LazyLock::new(|| {
                sov_metrics::prometheus::register_int_counter_vec!(
                    "sov_celestia_adapter_submit_blob_bytes_total",
                    "Bytes of blobs submitted to Celestia",
                    &["namespace"]
                )
                .unwrap()
            });
        let namespace = self.namespace.as_str();
        // `lock_acquisition_time` is left out: it is always zero.
        for (stage, time) in [("submit", self.submit_time), ("total", self.total_time)] {
            TIMES
                .with_label_values(&[namespace, stage])
                .observe(time.as_secs_f64());
        }
        BYTES
            .with_label_values(&[namespace])
            .inc_by(self.bytes as u64);
    }
}

/// Batch-blob compression outcome at submission. Emitted for every batch submit
/// (including `mode=off`) so the compression ratio is observable as a baseline.
#[derive(Debug)]
pub(crate) struct BlobCompressionMeasurement {
    /// Emission mode tag: `off` or `lz4` (the configured policy).
    pub mode: CompressOnSubmit,
    /// Rollup (pre-encoding) payload length.
    pub rollup_bytes: usize,
    /// DA (post-encoding) payload length.
    pub da_bytes: usize,
}

impl BlobCompressionMeasurement {
    pub fn new(mode: CompressOnSubmit, rollup_bytes: usize, da_bytes: usize) -> Self {
        Self {
            mode,
            rollup_bytes,
            da_bytes,
        }
    }
}

impl Metric for BlobCompressionMeasurement {
    fn measurement_name(&self) -> &'static str {
        "sov_celestia_adapter_compress_blob"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        let name = self.measurement_name();
        let mode = self.mode;
        let rollup_bytes = self.rollup_bytes;
        let da_bytes = self.da_bytes;
        let saved_bytes = rollup_bytes.saturating_sub(da_bytes);
        // da/rollup in basis points (10000 = no reduction). Integer-only.
        let ratio_bps = if rollup_bytes == 0 {
            10_000
        } else {
            (da_bytes as u64 * 10_000) / rollup_bytes as u64
        };
        write!(
            buffer,
            "{name},mode={mode} rollup_bytes={rollup_bytes},da_bytes={da_bytes},saved_bytes={saved_bytes},ratio_bps={ratio_bps}"
        )
    }

    fn track_in_prometheus(&self) {
        static BYTES: std::sync::LazyLock<[sov_metrics::prometheus::IntCounterVec; 2]> =
            std::sync::LazyLock::new(|| {
                [
                    ("rollup_bytes", "Batch blob bytes before DA encoding"),
                    ("da_bytes", "Batch blob bytes after DA encoding"),
                ]
                .map(|(field, help)| {
                    sov_metrics::prometheus::register_int_counter_vec!(
                        format!("sov_celestia_adapter_compress_blob_{field}_total"),
                        help,
                        &["mode"]
                    )
                    .unwrap()
                })
            });
        let mode = [self.mode.to_string()];
        BYTES[0]
            .with_label_values(&mode)
            .inc_by(self.rollup_bytes as u64);
        BYTES[1]
            .with_label_values(&mode)
            .inc_by(self.da_bytes as u64);
    }
}

#[derive(Debug)]
pub struct CelestiaAdapterStateMeasurement {
    pub signer: CelestiaAddress,
    pub balance: u64,
    pub gas_price: f64,
    pub sync_distance: u64,
}

impl Metric for CelestiaAdapterStateMeasurement {
    fn measurement_name(&self) -> &'static str {
        "sov_celestia_adapter_periodic_data"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        let name = self.measurement_name();
        let signer = &self.signer;
        let balance = self.balance;
        let gas_price = self.gas_price;
        let sync_distance = self.sync_distance;
        // Celestia minimum gas price can be 0.000001 utia, so 6 decimal places is sufficient.
        // See: https://forum.celestia.org/t/cip-price-enforcement/1351/5
        write!(
            buffer,
            "{name},signer={signer} balance={balance},gas_price={gas_price:.6},sync_distance={sync_distance}"
        )
    }

    // The signer is left out: one node has one signer, and the address would be an unbounded label.
    fn track_in_prometheus(&self) {
        static GAUGES: std::sync::LazyLock<[sov_metrics::prometheus::Gauge; 3]> =
            std::sync::LazyLock::new(|| {
                [
                    ("balance", "Balance of the node's Celestia signer, in utia"),
                    ("gas_price", "Estimated Celestia gas price, in utia"),
                    (
                        "sync_distance",
                        "Blocks the Celestia node is behind the network head",
                    ),
                ]
                .map(|(field, help)| {
                    sov_metrics::prometheus::register_gauge!(
                        format!("sov_celestia_adapter_periodic_data_{field}"),
                        help
                    )
                    .unwrap()
                })
            });
        GAUGES[0].set(self.balance as f64);
        GAUGES[1].set(self.gas_price);
        GAUGES[2].set(self.sync_distance as f64);
    }
}

#[cfg(test)]
mod prometheus_tests {
    use sov_metrics::Metric;
    use std::time::Duration;

    #[test]
    fn submitted_blob_is_tracked_by_namespace() {
        super::BlobSubmitMeasurement {
            namespace: super::RollupNamespace::Batch,
            bytes: 0x1234,
            lock_acquisition_time: Duration::ZERO,
            submit_time: Duration::from_micros(0x1001),
            total_time: Duration::from_micros(0x1002),
        }
        .track_in_prometheus();

        let exposition = sov_metrics::prometheus::TextEncoder::new()
            .encode_to_string(&sov_metrics::prometheus::gather())
            .unwrap();
        let mut samples: Vec<_> = exposition
            .lines()
            .filter(|line| {
                line.starts_with("sov_celestia_adapter_submit_blob_") && !line.contains("_bucket")
            })
            .collect();
        samples.sort_unstable();
        assert_eq!(
            samples,
            [
                r#"sov_celestia_adapter_submit_blob_bytes_total{namespace="batch"} 4660"#,
                r#"sov_celestia_adapter_submit_blob_seconds_count{namespace="batch",stage="submit"} 1"#,
                r#"sov_celestia_adapter_submit_blob_seconds_count{namespace="batch",stage="total"} 1"#,
                r#"sov_celestia_adapter_submit_blob_seconds_sum{namespace="batch",stage="submit"} 0.004097"#,
                r#"sov_celestia_adapter_submit_blob_seconds_sum{namespace="batch",stage="total"} 0.004098"#,
            ]
        );
    }
}
