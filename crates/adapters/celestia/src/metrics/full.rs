//! High level metrics of CelestiaService.
//! Can include multiple API calls.
//! Always measured on success.
use crate::metrics::RollupNamespace;
use crate::verifier::address::CelestiaAddress;
use crate::CompressOnSubmit;
use celestia_types::namespace_data::NamespaceData;
use sov_metrics::Metric;
// Used by `write!` in the `influxdb`-gated `serialize_for_telegraf` impls.
#[cfg_attr(not(feature = "influxdb"), allow(unused_imports))]
use std::io::Write;

/// High level metrics about fetching full block data: header and data.
#[derive(Debug)]
#[cfg_attr(not(feature = "influxdb"), allow(dead_code))]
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

    #[cfg(feature = "prometheus")]
    fn track_in_prometheus(&self) {}

    #[cfg(feature = "influxdb")]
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
}

#[derive(Debug)]
#[cfg_attr(not(feature = "influxdb"), allow(dead_code))]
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
#[cfg_attr(not(feature = "influxdb"), allow(dead_code))]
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

    #[cfg(feature = "prometheus")]
    fn track_in_prometheus(&self) {}

    #[cfg(feature = "influxdb")]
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
}

/// Batch-blob compression outcome at submission. Emitted for every batch submit
/// (including `mode=off`) so the compression ratio is observable as a baseline.
#[derive(Debug)]
#[cfg_attr(not(feature = "influxdb"), allow(dead_code))]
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

    #[cfg(feature = "prometheus")]
    fn track_in_prometheus(&self) {}

    #[cfg(feature = "influxdb")]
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
}

#[derive(Debug)]
#[cfg_attr(not(feature = "influxdb"), allow(dead_code))]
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

    #[cfg(feature = "prometheus")]
    fn track_in_prometheus(&self) {}

    #[cfg(feature = "influxdb")]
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
}
