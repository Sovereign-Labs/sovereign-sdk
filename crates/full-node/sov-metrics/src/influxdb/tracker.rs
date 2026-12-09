//! Implementation of the [`MetricsTracker`] and the metrics emitted by the SDK.

use std::fmt::Debug;
// Used by `write!` in the `influxdb`-gated `serialize_for_telegraf` impls.
#[cfg_attr(not(feature = "influxdb"), allow(unused_imports))]
use std::io::Write;

use crate::influxdb::{KnownMetric, Metric};
use crate::{MetricsTracker, MonitoringConfig};
use sov_shutdown::{BackgroundHandle, FutureOrShutdownOutput, SecondaryShutdownController};

#[cfg(feature = "influxdb")]
pub(crate) static METRICS_TRACKER: std::sync::OnceLock<MetricsTracker> = std::sync::OnceLock::new();

/// Spawns task that published metrics in the background.
///
/// Only the `influxdb` backend has a background publisher; otherwise this returns `None`.
#[cfg(not(feature = "influxdb"))]
pub fn init_metrics_tracker(
    _config: &MonitoringConfig,
    _secondary_shutdown_controller: &SecondaryShutdownController,
) -> Option<BackgroundHandle<()>> {
    None
}

/// Spawns task that published metrics in the background.
#[cfg(feature = "influxdb")]
pub fn init_metrics_tracker(
    config: &MonitoringConfig,
    secondary_shutdown_controller: &SecondaryShutdownController,
) -> Option<BackgroundHandle<()>> {
    let (sender, receiver) = tokio::sync::mpsc::channel(config.get_max_pending_metrics() as usize);
    let config_for_task = config.clone();
    let secondary_shutdown_controller = secondary_shutdown_controller.clone();
    if METRICS_TRACKER.get().is_none() {
        let handle = BackgroundHandle::spawn("metrics-publisher", async move {
            super::publisher::metrics_publisher_task(
                receiver,
                &config_for_task,
                secondary_shutdown_controller,
            )
            .await;
        });
        tracing::debug!(?config, "Metrics tracker initialized");
        match std::sync::OnceLock::set(&METRICS_TRACKER, MetricsTracker { sender }) {
            Ok(_) => Some(handle),
            Err(_) => {
                tracing::trace!("Metrics have been initialized in another thread already, terminating this task");
                handle.abort();
                None
            }
        }
    } else {
        None
    }
}

impl MetricsTracker {
    /// Quick way to submit a string metric without dealing with [`Metric`].
    ///
    /// Prefer defining a dedicated struct that implements [`Metric`] and calling
    /// [`MetricsTracker::submit`] — this keeps the wire format reviewable and avoids the
    /// per-call allocation that `ToString` forces. `submit_inline` is retained for
    /// external SDK users whose downstream code still depends on it.
    pub fn submit_inline(&self, measurement: &'static str, rest: impl ToString) {
        #[derive(Debug)]
        #[cfg_attr(not(feature = "influxdb"), allow(dead_code))]
        struct InlineMetric(&'static str, String);

        impl Metric for InlineMetric {
            fn measurement_name(&self) -> &'static str {
                self.0
            }

            #[cfg(feature = "prometheus")]
            fn track_in_prometheus(&self) {}

            #[cfg(feature = "influxdb")]
            fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
                write!(buffer, "{} {}", self.measurement_name(), self.1)
            }
        }

        self.submit(InlineMetric(measurement, rest.to_string()));
    }

    /// Submits a metric.
    pub fn submit(&self, measurement: impl Metric + 'static) {
        self.submit_with_time(timestamp(), measurement);
    }

    /// Submits a metric with a timestamp.
    pub fn submit_known_metric(&self, measurement: impl KnownMetric + 'static) {
        #[cfg(feature = "influxdb")]
        self.send_to_publisher(measurement.to_known_submittable());
        #[cfg(feature = "prometheus")]
        measurement.track_in_prometheus();
        #[cfg(not(any(feature = "influxdb", feature = "prometheus")))]
        let _ = measurement;
    }

    /// Submits a metric with a timestamp.
    ///
    /// Prometheus samples carry no timestamp, so `timestamp` is only used by the `influxdb` backend.
    pub fn submit_with_time(&self, timestamp: u128, measurement: impl Metric + 'static) {
        #[cfg(feature = "influxdb")]
        self.send_to_publisher(super::SubmittableMetric::new(
            super::SubmittableMetricKind::Boxed(Box::new(measurement)),
            timestamp,
        ));
        #[cfg(feature = "prometheus")]
        measurement.track_in_prometheus();
        #[cfg(not(feature = "influxdb"))]
        let _ = timestamp;
        #[cfg(not(any(feature = "influxdb", feature = "prometheus")))]
        let _ = measurement;
    }

    #[cfg(feature = "influxdb")]
    fn send_to_publisher(&self, metric: super::SubmittableMetric) {
        if self.sender.try_send(metric).is_err() {
            super::DROPPED_METRICS_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        };
    }

    /// Tracks all runner-related metrics
    pub fn track_runner_metrics(&self, point: RunnerMetrics) {
        let timestamp = timestamp();
        let RunnerMetrics {
            da_height: da_height_processed,
            rollup_height,
            start_at_rollup_height,
            stop_at_rollup_height,
            sync_distance,
            get_block_time,
            batches_processed,
            batch_bytes_processed,
            transactions_processed,
            proofs_processed,
            proof_bytes_processed,
            process_slot_time,
            apply_slot_time,
            stf_transition_time,
            extract_blobs_time,
            extraction_proof_time,
            processing_changes_time,
        } = point;
        self.submit_with_time(
            timestamp,
            RunnerDaMetrics {
                da_height: da_height_processed,
                rollup_height,
                start_at_rollup_height,
                stop_at_rollup_height,
                sync_distance,
                get_block_time,
            },
        );
        self.submit_with_time(
            timestamp,
            RunnerCountMetrics {
                da_height: da_height_processed,
                batches: batches_processed,
                batch_bytes: batch_bytes_processed,
                transactions: transactions_processed,
                proofs_processed,
                proof_bytes_processed,
            },
        );
        self.submit_with_time(
            timestamp,
            RunnerTimeMetrics {
                da_height: da_height_processed,
                process_slot_time,
                apply_slot_time,
                stf_transition_time,
                extract_blobs_time,
                extraction_proof_time,
                processing_changes_time,
            },
        );
    }
}

/// Returns the current timestamp in nanoseconds since the UNIX epoch.
pub fn timestamp() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

/// Metrics related to the main loop of STF runner.
pub struct RunnerMetrics {
    /// DA height processed in this iteration.
    pub da_height: u64,
    /// Rollup height produced in this iteration.
    pub rollup_height: u64,
    /// Configured rollup height the runner started syncing from, if set.
    pub start_at_rollup_height: Option<u64>,
    /// Configured rollup height the runner should stop at, if set.
    pub stop_at_rollup_height: Option<u64>,
    /// Distance between processed DA height and DA head.
    pub sync_distance: i64,
    /// Time it took to fetch given block from DA layer.
    pub get_block_time: std::time::Duration,
    /// Number of batches with transactions processed in this iteration.
    pub batches_processed: u64,
    /// Total size of blobs with transactions being processed.
    pub batch_bytes_processed: u64,
    /// Total number of transactions being processed
    pub transactions_processed: u64,
    /// Total number of proofs being processed in this iteration.
    pub proofs_processed: u64,
    /// Total size of proofs.
    pub proof_bytes_processed: u64,
    /// Full time it took to process slot.
    /// Includes all operations required together with pre/post-processing.
    /// process_slot_time == (get_block_time + extract_blobs_time + extraction_proof_time + stf_transition_time)
    pub process_slot_time: std::time::Duration,
    /// Time it took to execute only STF transition without post-processing or committing to the DB.
    pub apply_slot_time: std::time::Duration,
    /// Time it took to execute the STF transition, post-process, and commit all results to the DB,
    /// but without fetching data from DA and extracting it.
    pub stf_transition_time: std::time::Duration,
    /// Time it took to extract relevant blobs from the whole DA block.
    pub extract_blobs_time: std::time::Duration,
    /// Time it took to build proof that the relevant blobs were extracted correctly.
    pub extraction_proof_time: std::time::Duration,
    /// Time it took to process changes after slot has been applied proofs has been processed.
    pub processing_changes_time: std::time::Duration,
}

#[derive(Debug)]
#[cfg_attr(not(feature = "influxdb"), allow(dead_code))]
pub(crate) struct RunnerDaMetrics {
    pub da_height: u64,
    pub rollup_height: u64,
    pub start_at_rollup_height: Option<u64>,
    pub stop_at_rollup_height: Option<u64>,
    pub sync_distance: i64,
    pub get_block_time: std::time::Duration,
}

#[derive(Debug)]
#[cfg_attr(not(feature = "influxdb"), allow(dead_code))]
pub(crate) struct RunnerCountMetrics {
    pub da_height: u64,
    pub batches: u64,
    pub batch_bytes: u64,
    pub transactions: u64,
    pub proofs_processed: u64,
    pub proof_bytes_processed: u64,
}

#[derive(Debug)]
#[cfg_attr(not(feature = "influxdb"), allow(dead_code))]
pub(crate) struct RunnerTimeMetrics {
    pub da_height: u64,
    pub process_slot_time: std::time::Duration,
    pub apply_slot_time: std::time::Duration,
    pub stf_transition_time: std::time::Duration,
    pub extract_blobs_time: std::time::Duration,
    pub extraction_proof_time: std::time::Duration,
    pub processing_changes_time: std::time::Duration,
}

/// Detailed metrics on how much time it took to process changes after a slot has been applied.
#[derive(Debug)]
pub struct RunnerProcessStfChangesMetrics {
    /// DA height at which changes were processed.
    pub da_height: u64,
    /// Number of aggregated proofs were to process.
    pub aggregated_proofs_count: usize,
    /// A number of transitions have to be finalized.
    pub finalized_transitions_count: usize,
    /// Slot number of the most recently finalized transition, if any were finalized in this batch.
    pub last_finalized_slot_number: Option<u64>,
    /// Time the whole operation took.
    pub total_time: std::time::Duration,
    /// Time it took to identify which of the seen transitions can be considered as finalized.
    pub processing_finalized_transitions_time: std::time::Duration,
    /// Time it took to materialize all ledger-related changes.
    pub ledger_changes_materializing_time: std::time::Duration,
    /// Time to save changes to the storage manager.
    pub saving_to_storage_time: std::time::Duration,
    /// Time to commit all finalized block headers in the storage manager.
    pub committing_storage_time: std::time::Duration,
    /// Time it took to send updated API and LedgerDB storage.
    pub updating_api_storage_time: std::time::Duration,
    /// Time it took to send STF info to the prover, if prover is enabled.
    pub sending_stf_info_time_to_prover_time: std::time::Duration,
}

/// Simplified version of a transaction effect.
#[derive(Debug)]
pub enum TransactionEffect {
    /// The transaction was skipped.
    Skipped,
    /// The transaction was reverted during execution.
    Reverted,
    /// The transaction was processed successfully.
    Successful,
}

/// Collection of metrics related to transaction processing.
#[derive(Debug)]
pub struct TransactionProcessingMetrics {
    /// Time it took a transaction to be executed
    pub execution_time: std::time::Duration,
    /// The effect of the transaction.
    pub tx_effect: TransactionEffect,
    /// Execution context.
    pub execution_context: &'static str,
    /// Height at which transaction is being executed
    pub visible_slot_number: u64,
    /// Human-readable address of sequencer.
    pub sequencer_address: String,
    /// Call message
    pub call_message: String,
    /// Gas used by given transaction expressed in gas units
    pub gas_used: Vec<u64>,
}

/// Metrics related to processing of a single slot.
#[derive(Debug)]
pub struct SlotProcessingMetrics {
    /// Time it took from slot initialization till blobs have been selected.
    /// Includes kernel and state initialization + chain_state logic.
    pub blobs_selection_time: std::time::Duration,

    /// Time it took to materialize slot changes and finalize slot hooks.
    pub slot_finalization_time: std::time::Duration,

    /// Height of DA layer when this slot has been applied.
    pub da_height: u64,

    /// Visible slot number at given slot.
    pub visible_slot_number: u64,

    /// Execution context.
    pub execution_context: &'static str,

    /// Gas used during slot processing, expressed in gas units
    pub gas_used: Vec<u64>,
}

/// Metrics related to processing of a single slot.
#[derive(Debug)]
pub struct UserSpaceSlotProcessingMetrics {
    /// Time taken by begin_rollup_block hook.
    pub begin_block_hook_time: std::time::Duration,

    /// Time it took to process all blobs: Batches, Proofs and Forced registration
    pub blobs_processing_time: std::time::Duration,

    /// Time taken by end_rollup_block hook.
    pub end_block_hook_time: std::time::Duration,

    /// The visible slot number associated with these metrics.
    pub visible_slot_number: u64,

    /// Execution context.
    pub execution_context: &'static str,

    /// Gas used during slot processing, expressed in gas units
    pub gas_used: Vec<u64>,
}

impl Metric for RunnerDaMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_runner_da"
    }

    #[cfg(feature = "prometheus")]
    fn track_in_prometheus(&self) {}

    #[cfg(feature = "influxdb")]
    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{} da_height={},rollup_height={},sync_distance={},get_block_time_ms={}",
            self.measurement_name(),
            self.da_height,
            self.rollup_height,
            self.sync_distance,
            self.get_block_time.as_millis(),
        )?;
        if let Some(h) = self.start_at_rollup_height {
            write!(buffer, ",start_at_rollup_height={h}")?;
        }
        if let Some(h) = self.stop_at_rollup_height {
            write!(buffer, ",stop_at_rollup_height={h}")?;
        }
        Ok(())
    }
}

impl Metric for RunnerCountMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_runner_counts"
    }

    #[cfg(feature = "prometheus")]
    fn track_in_prometheus(&self) {}

    #[cfg(feature = "influxdb")]
    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{} da_height={},batches_c={},transactions_c={},proofs_c={},batch_bytes={},proof_bytes={}",
            self.measurement_name(),
            self.da_height,
            self.batches,
            self.transactions,
            self.proofs_processed,
            self.batch_bytes,
            self.proof_bytes_processed,
        )
    }
}

impl Metric for RunnerTimeMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_runner_times_us"
    }

    #[cfg(feature = "prometheus")]
    fn track_in_prometheus(&self) {}

    #[cfg(feature = "influxdb")]
    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{} da_height={},process_slot={},apply_slot={},stf_transition={},extract_blobs={},blob_extraction_proof={},processing_changes_time={}",
            self.measurement_name(),
            self.da_height,
            self.process_slot_time.as_micros(),
            self.apply_slot_time.as_micros(),
            self.stf_transition_time.as_micros(),
            self.extract_blobs_time.as_micros(),
            self.extraction_proof_time.as_micros(),
            self.processing_changes_time.as_micros(),
        )
    }
}

impl Metric for RunnerProcessStfChangesMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_runner_process_stf_changes"
    }

    #[cfg(feature = "prometheus")]
    fn track_in_prometheus(&self) {}

    #[cfg(feature = "influxdb")]
    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{} da_height={},proofs_count={},finalized_transitions_count={},total_time_us={},processing_finalized_transitions_time_us={},ledger_materializing_time_us={},saving_to_storage_time={},committing_storage_time={},update_api_storage_time={},sending_stf_to_prover_time={}",
            self.measurement_name(),
            self.da_height,
            self.aggregated_proofs_count,
            self.finalized_transitions_count,
            self.total_time.as_micros(),
            self.processing_finalized_transitions_time.as_micros(),
            self.ledger_changes_materializing_time.as_micros(),
            self.saving_to_storage_time.as_micros(),
            self.committing_storage_time.as_micros(),
            self.updating_api_storage_time.as_micros(),
            self.sending_stf_info_time_to_prover_time.as_micros(),
        )?;
        if let Some(slot) = self.last_finalized_slot_number {
            write!(buffer, ",last_finalized_slot_number={slot}")?;
        }
        Ok(())
    }
}

impl Metric for TransactionProcessingMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_transaction_execution_us"
    }

    #[cfg(feature = "prometheus")]
    fn track_in_prometheus(&self) {}

    #[cfg(feature = "influxdb")]
    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{},status={:?},context={},call_message={},sequencer={} value={},rollup_height={}",
            self.measurement_name(),
            // tags
            self.tx_effect,
            self.execution_context,
            self.call_message,
            self.sequencer_address,
            //fields
            self.execution_time.as_micros(),
            self.visible_slot_number,
        )?;
        if self.gas_used.len() >= 2 {
            write!(
                buffer,
                ",gas_used_compute={},gas_used_mem={}",
                self.gas_used[0], self.gas_used[1],
            )?;
        }

        Ok(())
    }
}

impl KnownMetric for TransactionProcessingMetrics {
    #[cfg(feature = "influxdb")]
    fn to_known_submittable(self) -> super::SubmittableMetric {
        super::SubmittableMetric::now(super::SubmittableMetricKind::TransactionProcessing(self))
    }
}

impl Metric for SlotProcessingMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_slot_execution_time_us"
    }

    #[cfg(feature = "prometheus")]
    fn track_in_prometheus(&self) {}

    #[cfg(feature = "influxdb")]
    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{},context={} blobs_selection={},finalization={},visible_slot_number={},da_height={}",
            self.measurement_name(),
            // Tags
            self.execution_context,
            // Fields
            self.blobs_selection_time.as_micros(),
            self.slot_finalization_time.as_micros(),
            self.visible_slot_number,
            self.da_height,
        )?;
        if self.gas_used.len() >= 2 {
            write!(
                buffer,
                ",gas_used_compute={},gas_used_mem={}",
                self.gas_used[0], self.gas_used[1],
            )?;
        }
        Ok(())
    }
}

impl Metric for UserSpaceSlotProcessingMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_slot_execution_time_us"
    }

    #[cfg(feature = "prometheus")]
    fn track_in_prometheus(&self) {}

    #[cfg(feature = "influxdb")]
    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{},context={} begin_hooks={},blobs_processing={},end_hooks={},rollup_height={}",
            self.measurement_name(),
            // Tags
            self.execution_context,
            // Fields
            self.begin_block_hook_time.as_micros(),
            self.blobs_processing_time.as_micros(),
            self.end_block_hook_time.as_micros(),
            self.visible_slot_number,
        )?;
        if self.gas_used.len() >= 2 {
            write!(
                buffer,
                ",gas_used_compute={},gas_used_mem={}",
                self.gas_used[0], self.gas_used[1],
            )?;
        }
        Ok(())
    }
}

/// Simplified version of a batch outcome.
#[derive(Debug)]
pub enum BatchOutcome {
    #[allow(missing_docs)]
    Executed,
    #[allow(missing_docs)]
    Ignored,
}

/// Metrics for batch with transactions.
#[derive(Debug)]
pub struct BatchMetrics {
    #[allow(missing_docs)]
    pub processing_time: std::time::Duration,
    /// Number of transactions have been processed in batch.
    pub transactions_count: usize,
    /// Number of transactions have been ignored..
    pub ignored_transactions_count: usize,
}

impl Metric for BatchMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_batch_processing"
    }

    #[cfg(feature = "prometheus")]
    fn track_in_prometheus(&self) {}

    #[cfg(feature = "influxdb")]
    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{} processing_time_us={},transactions={},ignored_transactions={}",
            self.measurement_name(),
            self.processing_time.as_micros(),
            self.transactions_count,
            self.ignored_transactions_count,
        )
    }
}

impl KnownMetric for BatchMetrics {
    #[cfg(feature = "influxdb")]
    fn to_known_submittable(self) -> super::SubmittableMetric {
        super::SubmittableMetric::now(super::SubmittableMetricKind::Batch(self))
    }
}

/// Metrics for an WebSocket request with a single response - for example `eth_sendRawTransaction`.
#[derive(Debug)]
pub struct RpcMetrics {
    /// HTTP method.
    pub request_name: &'static str,
    /// Time it took for the inner handler to finish processing.
    /// Does not include request reading and response writing.
    pub handler_processing_time: std::time::Duration,
    /// The status code of the response.
    pub status: i32,
}

impl Metric for RpcMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_rpc_handlers"
    }

    #[cfg(feature = "prometheus")]
    fn track_in_prometheus(&self) {}

    #[cfg(feature = "influxdb")]
    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        // TODO: Avoid allocating with safe_telegraf_string if needed for perf.
        let request_name = super::safe_telegraf_string(self.request_name);
        let status = self.status;
        let processing_time_us = self.handler_processing_time.as_micros();
        write!(
            buffer,
            "{},request_name={request_name},status={status} processing_time_us={processing_time_us}",
            self.measurement_name(),
        )
    }
}

impl KnownMetric for RpcMetrics {
    #[cfg(feature = "influxdb")]
    fn to_known_submittable(self) -> super::SubmittableMetric {
        super::SubmittableMetric::now(super::SubmittableMetricKind::Rpc(self))
    }
}

/// Metrics for an HTTP subsystem.
/// Can be applied to REST API or JSON RPC.
#[derive(Debug)]
pub struct HttpMetrics {
    /// HTTP method.
    pub request_method: http::Method,
    /// Route template path (e.g. `/ledger/slots/{slotId}`).
    pub request_path: String,
    /// Status code of the response.
    pub response_status: http::StatusCode,
    /// Approximate size of the response body.
    pub response_body_size: u64,
    /// Time it took for the inner handler to finish processing.
    /// Does not include request reading and response writing.
    pub handler_processing_time: std::time::Duration,
    /// Whether this request came through a WebSocket connection.
    pub is_ws: bool,
}

impl Metric for HttpMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_http_handlers"
    }

    #[cfg(feature = "prometheus")]
    fn track_in_prometheus(&self) {}

    #[cfg(feature = "influxdb")]
    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{},req_method={},resp_status={},path={},is_ws={} processing_time_us={},response_body_bytes={}",
            self.measurement_name(),
            // Tags
            self.request_method,
            self.response_status.as_u16(),
            self.request_path,
            self.is_ws,
            // Fields
            self.handler_processing_time.as_micros(),
            self.response_body_size,
        )
    }
}

impl KnownMetric for HttpMetrics {
    #[cfg(feature = "influxdb")]
    fn to_known_submittable(self) -> super::SubmittableMetric {
        super::SubmittableMetric::now(super::SubmittableMetricKind::Http(self))
    }
}

/// Representation of cycle count and free heap for a particular chunk of execution inside ZK VM guest.
#[derive(Debug)]
pub struct ZkVmExecutionChunk {
    /// Name of the caller site, usually a function or method. Emitted as the `name` tag.
    pub name: String,
    /// Arbitrary key/value metadata captured from the caller's arguments.
    /// Emitted as string **fields** (not tags) so unbounded values like hashes or heights
    /// do not cause series-cardinality explosion in InfluxDB.
    pub metadata: Vec<(String, String)>,
    /// A number of ZKVM cycles have been spent on this call.
    pub cycles_count: u64,
    /// Available bytes on the heap after execution of the block is complete.
    pub free_heap_bytes: u64,
    /// Amount of bytes of memory used during the execution of the block (and not reclaimed after execution is complete).
    pub memory_used: u64,
}

impl Metric for ZkVmExecutionChunk {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_zkvm"
    }

    #[cfg(all(feature = "influxdb", feature = "gas-constant-estimation"))]
    fn write_to_csv(&self, writers: &mut super::csv_helper::CsvWriters) -> std::io::Result<()> {
        let writer = &mut writers.zk_vm_writer;

        let meta = &self.metadata;
        let maybe_pre_state_root = meta.iter().find(|(k, _)| k == "pre_state_root");
        if let Some(pre_state_root) = maybe_pre_state_root {
            let row = format!(
                "{},{},{},{},{}\n",
                self.name,
                self.cycles_count,
                self.memory_used,
                self.free_heap_bytes,
                pre_state_root.1
            );
            writer.write_all(row.as_bytes())?;
            writer.flush()?;
        }
        Ok(())
    }

    #[cfg(feature = "prometheus")]
    fn track_in_prometheus(&self) {}

    #[cfg(feature = "influxdb")]
    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        // `name` is the only tag (bounded — one value per `#[cycle_tracker]`-annotated
        // function identifier). `metadata` is emitted as string *fields* rather than tags
        // because callers pass unbounded values (hashes, heights, tx ids) and using those
        // as tags would explode InfluxDB series cardinality.
        write!(
            buffer,
            "{},name={} cycles_count={},free_heap_bytes={},memory_used={}",
            self.measurement_name(),
            self.name,
            self.cycles_count,
            self.free_heap_bytes,
            self.memory_used
        )?;
        super::write_metadata_fields_for_telegraf(buffer, &self.metadata)
    }
}

#[derive(Debug, Clone, Copy)]
#[allow(missing_docs)]
pub enum ZkCircuit {
    Inner,
    Outer,
}

/// How much wall clock time it took to run prover
#[derive(Debug)]
pub struct ZkProvingTime {
    #[allow(missing_docs)]
    pub proving_time: std::time::Duration,
    #[allow(missing_docs)]
    pub is_success: bool,
    #[allow(missing_docs)]
    pub zk_circuit: ZkCircuit,
}

impl Metric for ZkProvingTime {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_zkvm_proving"
    }

    #[cfg(feature = "prometheus")]
    fn track_in_prometheus(&self) {}

    #[cfg(feature = "influxdb")]
    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{},is_success={},circuit={:?} proving_time_ms={}",
            self.measurement_name(),
            self.is_success,
            self.zk_circuit,
            self.proving_time.as_millis()
        )
    }
}

/// Metrics for dropped metrics
#[cfg(feature = "influxdb")]
#[derive(Debug)]
pub struct DroppedMetrics {
    /// The number of metrics that have been dropped since last report
    pub dropped_metrics: usize,
}

#[cfg(feature = "influxdb")]
impl Metric for DroppedMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_dropped_metrics"
    }

    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{} dropped_metrics={}",
            self.measurement_name(),
            self.dropped_metrics
        )
    }
}

// See https://docs.rs/tokio-metrics/latest/tokio_metrics/struct.RuntimeMetrics.html for an up to date list of available fields and their descriptions.
impl Metric for tokio_metrics::RuntimeMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_tokio_runtime"
    }

    #[cfg(feature = "prometheus")]
    fn track_in_prometheus(&self) {}

    #[cfg(feature = "influxdb")]
    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        let workers_count = self.workers_count;
        let total_park_count = self.total_park_count;
        let total_busy_duration = self.total_busy_duration.as_micros();
        let global_queue_depth = self.global_queue_depth;

        write!(buffer, "{} workers_count={workers_count},total_park_count={total_park_count},total_busy_duration_us={total_busy_duration},global_queue_depth={global_queue_depth}", self.measurement_name())?;

        #[cfg(tokio_unstable)]
        {
            let mean_poll_duration_us = self.mean_poll_duration.as_micros();
            let mean_poll_duration_worker_max_us = self.mean_poll_duration_worker_max.as_micros();
            let mean_poll_duration_worker_min_us = self.mean_poll_duration_worker_min.as_micros();
            let total_noop_count = self.total_noop_count;
            let max_noop_count = self.max_noop_count;
            let num_remote_schedules = self.num_remote_schedules;
            let total_local_schedule_count = self.total_local_schedule_count;
            let max_local_schedule_count = self.max_local_schedule_count;
            let total_polls_count = self.total_polls_count;
            let min_polls_count = self.min_polls_count;
            let max_polls_count = self.max_polls_count;
            let total_local_queue_depth = self.total_local_queue_depth;
            let max_local_queue_depth = self.max_local_queue_depth;
            let blocking_queue_depth = self.blocking_queue_depth;
            let blocking_threads_count = self.blocking_threads_count;
            let idle_blocking_threads_count = self.idle_blocking_threads_count;
            let live_tasks_count = self.live_tasks_count;
            let budget_forced_yield_count = self.budget_forced_yield_count;
            let io_driver_ready_count = self.io_driver_ready_count;
            write!(buffer, ",mean_poll_duration_us={mean_poll_duration_us},mean_poll_duration_worker_max_us={mean_poll_duration_worker_max_us},mean_poll_duration_worker_min_us={mean_poll_duration_worker_min_us},total_noop_count={total_noop_count},max_noop_count={max_noop_count},num_remote_schedules={num_remote_schedules},total_local_schedule_count={total_local_schedule_count},max_local_schedule_count={max_local_schedule_count},total_polls_count={total_polls_count},min_polls_count={min_polls_count},max_polls_count={max_polls_count},total_local_queue_depth={total_local_queue_depth},max_local_queue_depth={max_local_queue_depth},blocking_queue_depth={blocking_queue_depth},blocking_threads_count={blocking_threads_count},idle_blocking_threads_count={idle_blocking_threads_count},live_tasks_count={live_tasks_count},budget_forced_yield_count={budget_forced_yield_count},io_driver_ready_count={io_driver_ready_count}")?;
        }

        Ok(())
    }
}

/// Spawns a task to monitor tokio runtime metrics and submit them to the metrics tracker.
pub fn spawn_tokio_runtime_metrics_task(
    metrics_interval: std::time::Duration,
    secondary_shutdown_controller: &SecondaryShutdownController,
) -> BackgroundHandle<()> {
    let handle = tokio::runtime::Handle::current();
    let runtime_monitor = tokio_metrics::RuntimeMonitor::new(&handle);
    let secondary_shutdown_controller = secondary_shutdown_controller.clone();

    // print runtime metrics every metrics_interval
    BackgroundHandle::spawn("tokio-runtime-metrics", async move {
        for interval in runtime_monitor.intervals() {
            crate::track_metrics(|tracker| {
                tracker.submit(interval);
            });
            match secondary_shutdown_controller
                .future_or_shutdown(tokio::time::sleep(metrics_interval))
                .await
            {
                FutureOrShutdownOutput::Output(_) => {}
                FutureOrShutdownOutput::Shutdown => break,
            }
        }
    })
}

/// Metrics for rate limiter.
#[derive(Debug)]
pub struct RateLimiterMetrics {
    /// Type of the limiter
    pub limiter_type: &'static str,
    /// Total number of items stored in the cache.
    pub count: u64,
}

impl Metric for RateLimiterMetrics {
    fn measurement_name(&self) -> &'static str {
        "sov_rollup_rate_limiter"
    }

    #[cfg(feature = "prometheus")]
    fn track_in_prometheus(&self) {}

    #[cfg(feature = "influxdb")]
    fn serialize_for_telegraf(&self, buffer: &mut Vec<u8>) -> std::io::Result<()> {
        write!(
            buffer,
            "{},limiter_type={:?} count={}",
            self.measurement_name(),
            self.limiter_type,
            self.count,
        )?;

        Ok(())
    }
}
