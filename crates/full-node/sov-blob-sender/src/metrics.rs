use std::io::Write;

use sov_metrics::{write_escaped_field_value, Metric};
use sov_modules_api::DaSpec;

use crate::in_flight_blob::{InFlightBlobInfo, InFlightBlobsCount};

impl<Da: DaSpec> Metric for InFlightBlobInfo<Da> {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_in_flight_blobs_snapshot"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        let last_known_state_json = serde_json::to_string(&self.last_known_state).unwrap();
        write!(
            buffer,
            "{} blob_iid=\"{}\",is_batch={},size_in_bytes={}i,was_resurrected={},duration_ms={}i,last_known_state=\"",
            self.measurement_name(),
            uuid::Uuid::from_u128(self.blob_iid).as_simple(),
            self.is_batch,
            self.size_in_bytes,
            self.was_resurrected,
            self.start_time.elapsed().as_millis(),
        )?;
        write_escaped_field_value(buffer, &last_known_state_json)?;
        buffer.write_all(b"\"")
    }
}

/// Gauge of in-flight blobs, split by batch vs proof. Emitted as
/// `sov_rollup_num_of_in_flight_blobs`.
///
/// Either field growing unboundedly indicates the DA submission pipeline cannot keep
/// up with blob production; correlate with `sov_rollup_in_flight_blobs_snapshot` to
/// see per-blob state.
impl Metric for InFlightBlobsCount {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_num_of_in_flight_blobs"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{} num_of_in_flight_batch_blobs={}i,num_of_in_flight_proof_blobs={}i",
            self.measurement_name(),
            self.batch,
            self.proof,
        )
    }

    fn track_in_prometheus(&self) {
        static IN_FLIGHT: std::sync::LazyLock<sov_metrics::prometheus::IntGaugeVec> =
            std::sync::LazyLock::new(|| {
                sov_metrics::prometheus::register_int_gauge_vec!(
                    "sov_rollup_num_of_in_flight_blobs",
                    "Blobs submitted to DA and not yet finalized, by blob kind",
                    &["kind"]
                )
                .unwrap()
            });
        IN_FLIGHT
            .with_label_values(&["batch"])
            .set(self.batch as i64);
        IN_FLIGHT
            .with_label_values(&["proof"])
            .set(self.proof as i64);
    }
}

/// InfluxDB line protocol requires at least one field per point; markers have no payload
/// of their own, so we emit a constant marker field.
const MARKER_FIELD: &str = "marker=1i";

#[derive(Debug)]
struct BlobScopeMarker {
    measurement_name: &'static str,
}

impl Metric for BlobScopeMarker {
    fn measurement_name(&self) -> &'static str {
        self.measurement_name
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(buffer, "{} {MARKER_FIELD}", self.measurement_name())
    }
}

pub(super) fn submit_blobs_enter_scope_marker(tracker: &sov_metrics::MetricsTracker) {
    tracker.submit(BlobScopeMarker {
        measurement_name: "sov_rollup_blobs_enter_scope",
    });
}

pub(super) fn submit_blobs_exit_scope_marker(tracker: &sov_metrics::MetricsTracker) {
    tracker.submit(BlobScopeMarker {
        measurement_name: "sov_rollup_blobs_exit_scope",
    });
}

#[cfg(test)]
mod tests {
    use sov_metrics::Metric;

    #[test]
    fn in_flight_counts_are_tracked_per_blob_kind() {
        super::InFlightBlobsCount {
            batch: 0x1234,
            proof: 0x5678,
        }
        .track_in_prometheus();

        let exposition = sov_metrics::prometheus::TextEncoder::new()
            .encode_to_string(&sov_metrics::prometheus::gather())
            .unwrap();
        let samples: Vec<_> = exposition
            .lines()
            .filter(|l| l.starts_with("sov_rollup_num_of_in_flight_blobs{"))
            .collect();
        assert_eq!(
            samples,
            [
                r#"sov_rollup_num_of_in_flight_blobs{kind="batch"} 4660"#,
                r#"sov_rollup_num_of_in_flight_blobs{kind="proof"} 22136"#,
            ]
        );
    }
}
