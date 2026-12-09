// Used by `write!` in the `influxdb`-gated `serialize_for_telegraf` impls.
#[cfg_attr(not(feature = "influxdb"), allow(unused_imports))]
use std::io::Write;

use sov_metrics::Metric;
use sov_modules_api::DaSpec;

use crate::in_flight_blob::{InFlightBlobInfo, InFlightBlobsCount};

impl<Da: DaSpec> Metric for InFlightBlobInfo<Da> {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_in_flight_blobs_snapshot"
    }

    #[cfg(feature = "prometheus")]
    fn track_in_prometheus(&self) {}

    #[cfg(feature = "influxdb")]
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
        sov_metrics::write_escaped_field_value(buffer, &last_known_state_json)?;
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

    #[cfg(feature = "prometheus")]
    fn track_in_prometheus(&self) {}

    #[cfg(feature = "influxdb")]
    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{} num_of_in_flight_batch_blobs={}i,num_of_in_flight_proof_blobs={}i",
            self.measurement_name(),
            self.batch,
            self.proof,
        )
    }
}

/// InfluxDB line protocol requires at least one field per point; markers have no payload
/// of their own, so we emit a constant marker field.
#[cfg(feature = "influxdb")]
const MARKER_FIELD: &str = "marker=1i";

#[derive(Debug)]
struct BlobScopeMarker {
    measurement_name: &'static str,
}

impl Metric for BlobScopeMarker {
    fn measurement_name(&self) -> &'static str {
        self.measurement_name
    }

    #[cfg(feature = "prometheus")]
    fn track_in_prometheus(&self) {}

    #[cfg(feature = "influxdb")]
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
