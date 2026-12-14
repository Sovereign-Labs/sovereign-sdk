#[cfg(test)]
mod tests;

pub use crate::config::{CelestiaConfig, VerifyOnFetchMode};
use crate::metrics::client::{
    BlobGetAllMeasurement, GetBlockHeaderMeasurement, GetChainHeadMeasurement,
    GetNamespaceDataMeasurement, HeaderSyncStateMeasurement, StateBalanceForAddressMeasurement,
    StateEstimateGasPriceMeasurement, SubmitPayForBlob,
};
use crate::metrics::full::{
    BlobCompressionMeasurement, BlobSubmitMeasurement, CelestiaAdapterStateMeasurement,
    GetBlockMeasurement, NamespaceDataMetrics,
};
use crate::metrics::RollupNamespace;
use crate::types::{
    BlobWithSender, FilteredCelestiaBlock, NamespaceRelevantData, TmHash, SUPPORTED_SHARE_VERSION,
};
use crate::verifier::address::CelestiaAddress;
use crate::verifier::{CelestiaSpec, CelestiaVerifier, RollupParams};
use crate::CelestiaHeader;
use anyhow::Context;
use async_trait::async_trait;
use backon::ExponentialBuilder;
use celestia_types::blob::Blob as JsonBlob;
use celestia_types::namespace_data::{NamespaceData, NamespaceReadProof};
use celestia_types::nmt::Namespace;
use celestia_types::ExtendedHeader;
use futures::stream::BoxStream;
use futures::StreamExt;
use sov_rollup_interface::common::HexHash;
use sov_rollup_interface::da::{
    BlobReaderTrait, DaProof, DaSpec, DaVerifier, RelevantBlobs, RelevantProofs,
};
use sov_rollup_interface::node::da::{
    run_maybe_retryable_async_fn_with_retries, DaService, MaybeRetryable, SubmitBlobReceipt,
};
use sov_shutdown::SecondaryShutdownController;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tracing::instrument;

type BoxError = anyhow::Error;

#[derive(Debug, Clone)]
pub struct CelestiaService {
    client: Arc<celestia_client::Client>,
    rollup_batch_namespace: Namespace,
    rollup_proof_namespace: Namespace,
    verify_on_fetch_mode: VerifyOnFetchMode,
    signer_address: Option<CelestiaAddress>,
    safe_lead_time: Duration,
    backoff_policy: ExponentialBuilder,
    request_timeout: Duration,
    tx_priority: celestia_client::tx::TxPriority,
    tx_status_polling_millis: u64,
    compression: crate::config::CompressOnSubmit,
    compression_chunk_size: usize,
}

impl CelestiaService {
    // Private all-fields constructor; the field count is inherent to the service config.
    #[allow(clippy::too_many_arguments)]
    fn with_client(
        client: celestia_client::Client,
        rollup_batch_namespace: Namespace,
        rollup_proof_namespace: Namespace,
        verify_on_fetch_mode: VerifyOnFetchMode,
        signer_address: Option<CelestiaAddress>,
        safe_lead_time: Duration,
        backoff_policy: ExponentialBuilder,
        request_timeout: Duration,
        tx_priority: celestia_client::tx::TxPriority,
        tx_status_polling_millis: u64,
        compression: crate::config::CompressOnSubmit,
        compression_chunk_size: usize,
    ) -> Self {
        Self {
            client: Arc::new(client),
            rollup_batch_namespace,
            rollup_proof_namespace,
            verify_on_fetch_mode,
            signer_address,
            safe_lead_time,
            backoff_policy,
            request_timeout,
            tx_priority,
            tx_status_polling_millis,
            compression,
            compression_chunk_size,
        }
    }

    fn rollup_namespace(&self, namespace: &Namespace) -> RollupNamespace {
        if namespace == &self.rollup_batch_namespace {
            RollupNamespace::Batch
        } else if namespace == &self.rollup_proof_namespace {
            RollupNamespace::Proof
        } else {
            panic!("Passed unknown namespace: {namespace:?}. Bug and misconfiguration")
        }
    }

    fn get_tx_config(&self) -> celestia_client::tx::TxConfig {
        let mut tx_config = celestia_client::tx::TxConfig::default();
        tx_config = tx_config
            .with_priority(self.tx_priority)
            .with_confirmation_interval_ms(self.tx_status_polling_millis);
        tx_config
    }

    #[instrument(skip(self, blob, namespace))]
    async fn submit_blob_to_namespace(
        &self,
        blob: &[u8],
        namespace: Namespace,
    ) -> anyhow::Result<SubmitBlobReceipt<TmHash>> {
        let start = std::time::Instant::now();
        let rollup_len = blob.len();
        let ns = self.rollup_namespace(&namespace);

        let Some(signer) = &self.signer_address else {
            // TODO: Follow up: Better error when switched to `thiserror`.
            anyhow::bail!("Signer must be set for submitting blobs");
        };

        // Compress batch blobs when configured; proofs always post verbatim. This is
        // emission only — read/verify semantics never depend on it.
        let da_payload = if matches!(ns, RollupNamespace::Batch) {
            let da_payload = crate::envelope::encode_for_submission(
                blob,
                self.compression.is_enabled(),
                self.compression_chunk_size,
            );
            sov_metrics::track_metrics(|tracker| {
                tracker.submit(BlobCompressionMeasurement::new(
                    self.compression,
                    rollup_len,
                    da_payload.len(),
                ));
            });
            da_payload
        } else {
            blob.to_vec()
        };
        let bytes = da_payload.len();
        tracing::debug!(rollup_len, bytes, namespace = ?ns, "Sending data to Celestia");

        let blob =
            JsonBlob::new(namespace, da_payload, Some(signer.0)).expect("Bug in CelestiaAdapter");
        let blob_hash = HexHash::new(*blob.commitment.hash());
        tracing::debug!(
            namespace = ?ns,
            commitment = %blob_hash,
            bytes,
            "Submitting a blob"
        );

        let lock_acquisition = std::time::Duration::from_secs(0);
        let submit_client = self.client.clone();

        let start_submit = std::time::Instant::now();
        let blobs = &[blob];
        let method_name = format!("submit_{ns}_blob");
        let tx_response = run_maybe_retryable_async_fn_with_retries(
            self.backoff_policy,
            || async {
                let tx_config = self.get_tx_config();
                let start = std::time::Instant::now();
                let result = tokio::time::timeout(
                    self.request_timeout,
                    submit_client.state().submit_pay_for_blob(blobs, tx_config),
                )
                .await;
                let result = flatten_timeout(result);
                let is_success = result.is_ok();
                let measurement = SubmitPayForBlob::new(ns, start.elapsed(), is_success);
                sov_metrics::track_metrics(|tracker| tracker.submit(measurement));
                result
            },
            &method_name,
        )
        .await?;
        drop(submit_client);

        let submit_time = start_submit.elapsed();
        let total_time = start.elapsed();
        let measurement = BlobSubmitMeasurement {
            namespace: ns,
            bytes,
            lock_acquisition_time: lock_acquisition,
            submit_time,
            total_time,
        };
        sov_metrics::track_metrics(|tracker| {
            tracker.submit(measurement);
        });

        let tx_hash = TmHash(tx_response.hash);
        tracing::info!(
            da_height = tx_response.height,
            tx_hash = %tx_hash,
            blob_hash = %blob_hash,
            bytes,
            namespace = ?ns,
            ?lock_acquisition,
            ?submit_time,
            ?total_time,
            "Blob has been submitted to Celestia"
        );

        Ok(SubmitBlobReceipt {
            blob_hash,
            da_transaction_id: tx_hash,
        })
    }
}

impl CelestiaService {
    pub async fn new(
        config: CelestiaConfig,
        chain_params: RollupParams,
        secondary_shutdown_controller: &SecondaryShutdownController,
    ) -> Self {
        tracing::info!(?config, "Initializing Celestia Adapter");
        let request_timeout = Duration::from_secs(config.request_timeout_secs.get());

        let backoff_policy = config.get_backoff_policy();

        let client = config
            .build_client()
            .await
            .expect("Failed to build celestia-client");

        let fetched_signer = client.address().ok().map(CelestiaAddress);
        if fetched_signer.is_none() {
            tracing::info!(
                "CelestiaService is configured as read-only and won't be able to submit blobs"
            );
        }

        let tx_priority = config.tx_priority.clone().into();
        if config.background_stat_polling_interval_secs > 0 {
            if let Some(signer) = fetched_signer {
                let bg_client = config
                    .build_client()
                    .await
                    .expect("Failed to build celestia-client for background task");
                let stat_polling_period =
                    Duration::from_secs(config.background_stat_polling_interval_secs);
                // Background stat collection timeout is 2x the individual API request timeout
                let stat_request_timeout =
                    Duration::from_secs(config.api_request_timeout_secs.get() * 2);
                tokio::spawn(stat_collection_task(
                    bg_client,
                    signer,
                    tx_priority,
                    secondary_shutdown_controller.clone(),
                    stat_polling_period,
                    stat_request_timeout,
                ));
            }
        }

        Self::with_client(
            client,
            chain_params.rollup_batch_namespace,
            chain_params.rollup_proof_namespace,
            config.verify_on_fetch_mode,
            fetched_signer,
            Duration::from_millis(config.safe_lead_time_ms),
            backoff_policy,
            request_timeout,
            tx_priority,
            config.tx_status_polling_millis,
            config.compression,
            config.compression_chunk_size,
        )
    }
}

/// Allows consuming the [`futures::Stream`] of BlockHeaders.
type HeaderStream = BoxStream<'static, Result<CelestiaHeader, anyhow::Error>>;

impl CelestiaService {
    async fn get_block_header_at_inner(
        &self,
        height: u64,
    ) -> Result<CelestiaHeader, MaybeRetryable<anyhow::Error>> {
        tracing::trace!(height, "Making call to header.GetByHeight");
        let start = std::time::Instant::now();
        let client = &self.client;
        let result =
            tokio::time::timeout(self.request_timeout, client.header().get_by_height(height)).await;
        let response_time = start.elapsed();
        let is_success = matches!(result, Ok(Ok(_)));
        tracing::trace!(
            height,
            is_success,
            ?response_time,
            "Call to header.GetByHeight is completed"
        );
        sov_metrics::track_metrics(|tracker| {
            tracker.submit(GetBlockHeaderMeasurement::new(response_time, is_success));
        });
        let extended_header = flatten_timeout(result)?;
        if extended_header.header.height.value() != height {
            return Err(MaybeRetryable::Transient(anyhow::anyhow!(
                "Received wrong height {}, when requested {height}",
                extended_header.header.height.value()
            )));
        }
        Ok(extended_header.into())
    }

    async fn get_namespace_data_at_inner(
        &self,
        height: u64,
        namespace: Namespace,
    ) -> Result<NamespaceData, MaybeRetryable<anyhow::Error>> {
        let start = std::time::Instant::now();
        let client = &self.client;
        let ns = self.rollup_namespace(&namespace);
        tracing::trace!(height, %ns, "Making call to share.GetNamespaceData");
        let result = tokio::time::timeout(
            self.request_timeout,
            client.share().get_namespace_data(height, namespace),
        )
        .await;
        let is_success = matches!(result, Ok(Ok(_)));
        let response_time = start.elapsed();
        tracing::trace!(height, %ns, ?is_success, ?response_time, "Call to share.GetNamespaceData is completed");
        let measurement = GetNamespaceDataMeasurement::new(ns, response_time, is_success);
        sov_metrics::track_metrics(|tracker| tracker.submit(measurement));
        flatten_timeout(result)
    }

    async fn get_block_at_with_retries(
        &self,
        height: u64,
    ) -> anyhow::Result<FilteredCelestiaBlock> {
        tracing::trace!(height, "Getting block, firing requests");
        let start_get_block = Instant::now();

        let header_future = run_maybe_retryable_async_fn_with_retries(
            self.backoff_policy,
            || self.get_block_header_at_inner(height),
            "get_block_header_at",
        );
        let rollup_batch_rows_future = run_maybe_retryable_async_fn_with_retries(
            self.backoff_policy,
            || self.get_namespace_data_at_inner(height, self.rollup_batch_namespace),
            "get_rollup_batch_namespace",
        );
        let rollup_proof_rows_future = run_maybe_retryable_async_fn_with_retries(
            self.backoff_policy,
            || self.get_namespace_data_at_inner(height, self.rollup_proof_namespace),
            "get_rollup_proof_namespace",
        );

        let (header, batch_rows, proof_rows) = tokio::try_join!(
            header_future,
            rollup_batch_rows_future,
            rollup_proof_rows_future,
        )?;
        let futures_time = start_get_block.elapsed();
        tracing::trace!(height, time = ?futures_time, "All requests have been completed, building relevant data..");

        let square_width = header.dah.square_width();

        let build_relevant_data_start = std::time::Instant::now();
        let batch_ns_metrics = NamespaceDataMetrics::new(&batch_rows);
        let rollup_batch_shares =
            NamespaceRelevantData::new(self.rollup_batch_namespace, batch_rows);

        let proof_ns_metrics = NamespaceDataMetrics::new(&proof_rows);
        let rollup_proof_shares =
            NamespaceRelevantData::new(self.rollup_proof_namespace, proof_rows);
        let build_relevant_data = build_relevant_data_start.elapsed();

        let total_time = start_get_block.elapsed();
        tracing::trace!(time_ms = total_time.as_millis(), "Get block total");

        sov_metrics::track_metrics(|tracker| {
            let get_block_measurement = GetBlockMeasurement {
                height,
                square_width,
                futures_time,
                build_relevant_data,
                batch_ns_metrics,
                proof_ns_metrics,
                total_time,
            };
            tracker.submit(get_block_measurement);
        });
        tracing::trace!(height, "get_block_at metrics send, returning");
        let block = FilteredCelestiaBlock::new(rollup_batch_shares, rollup_proof_shares, header)?;
        match self.verify_on_fetch_mode {
            VerifyOnFetchMode::Off => {}
            VerifyOnFetchMode::LogError => {
                if let Err(error) = self.verify_block_integrity(&block) {
                    tracing::error!(
                        height,
                        ?error,
                        "Celestia block integrity verification failed; continuing because \
                         verify_on_fetch_mode is `log_error`"
                    );
                }
            }
            VerifyOnFetchMode::ReturnError => {
                self.verify_block_integrity(&block).with_context(|| {
                    format!("Celestia block integrity verification failed at height {height}")
                })?;
            }
        }
        Ok(block)
    }

    async fn get_head_block_header_inner(
        &self,
    ) -> Result<CelestiaHeader, MaybeRetryable<anyhow::Error>> {
        tracing::trace!("Making call to header.NetworkHead");
        let start = std::time::Instant::now();
        let result =
            tokio::time::timeout(self.request_timeout, self.client.header().network_head()).await;
        let response_time = start.elapsed();
        let is_success = matches!(result, Ok(Ok(_)));
        tracing::trace!(
            is_success,
            ?response_time,
            "Call to header.NetworkHead is completed"
        );
        sov_metrics::track_metrics(|tracker| {
            tracker.submit(GetChainHeadMeasurement::new(response_time, is_success));
        });
        let header = flatten_timeout(result)?;

        Ok(CelestiaHeader::from(header))
    }

    async fn get_proofs_at_inner(
        &self,
        height: u64,
    ) -> Result<Vec<Vec<u8>>, MaybeRetryable<anyhow::Error>> {
        tracing::trace!(height, "Making call to blob.GetAll for proofs");
        let start = std::time::Instant::now();
        let result = tokio::time::timeout(
            self.request_timeout,
            self.client
                .blob()
                .get_all(height, &[self.rollup_proof_namespace]),
        )
        .await;
        let response_time = start.elapsed();
        let is_success = matches!(result, Ok(Ok(_)));
        tracing::trace!(
            is_success,
            ?response_time,
            height,
            "Call to blob.GetAll is completed"
        );
        sov_metrics::track_metrics(|tracker| {
            tracker.submit(BlobGetAllMeasurement::new(response_time, is_success));
        });

        let blobs = flatten_timeout(result)?
            .map(|blobs| {
                blobs
                    .into_iter()
                    // Proofs post verbatim, but decode defensively so any node reads
                    // back the rollup bytes regardless of who emitted the blob.
                    .map(|blob| crate::envelope::decode_for_read(&blob.data))
                    .collect()
            })
            .unwrap_or_default();
        Ok(blobs)
    }

    /// Subscribe to finalized headers as they are finalized.
    /// Expect only to receive headers which were finalized after subscription
    /// Optimized version of `get_last_finalized_block_header`.
    pub async fn subscribe_finalized_header(&self) -> Result<HeaderStream, anyhow::Error> {
        Ok(self
            .client
            .header()
            .subscribe()
            .map(|res| res.map(CelestiaHeader::from).map_err(|e| e.into()))
            .boxed())
    }

    fn verify_block_integrity(&self, block: &FilteredCelestiaBlock) -> anyhow::Result<()> {
        verify_block_integrity_for_params(
            block,
            RollupParams {
                rollup_batch_namespace: self.rollup_batch_namespace,
                rollup_proof_namespace: self.rollup_proof_namespace,
            },
        )
    }
}

fn verify_block_integrity_for_params(
    block: &FilteredCelestiaBlock,
    rollup_params: RollupParams,
) -> anyhow::Result<()> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        verify_block_integrity_inner(block, rollup_params)
    }))
    .map_err(|panic| {
        anyhow::anyhow!(
            "Celestia block integrity verification panicked: {}",
            panic_payload_to_string(panic.as_ref())
        )
    })?
}

fn verify_block_integrity_inner(
    block: &FilteredCelestiaBlock,
    rollup_params: RollupParams,
) -> anyhow::Result<()> {
    let verifier = CelestiaVerifier::new(rollup_params);

    let mut relevant_blobs = extract_relevant_blobs(block);
    // Advance full blob data first, then derive proofs for the consumed ranges.
    for blob in relevant_blobs
        .batch_blobs
        .iter_mut()
        .chain(relevant_blobs.proof_blobs.iter_mut())
    {
        blob.advance(blob.total_len());
    }
    let relevant_proofs = get_extraction_proof(block, &relevant_blobs);

    verifier.verify_relevant_tx_list(&block.header, &relevant_blobs, relevant_proofs)?;

    Ok(())
}

fn panic_payload_to_string(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

#[async_trait]
impl DaService for CelestiaService {
    type Spec = CelestiaSpec;
    type Config = CelestiaConfig;
    type Verifier = CelestiaVerifier;
    type FilteredBlock = FilteredCelestiaBlock;
    type Error = BoxError;

    #[instrument(skip(self))]
    async fn get_block_at(&self, height: u64) -> Result<Self::FilteredBlock, Self::Error> {
        self.get_block_at_with_retries(height).await
    }

    #[instrument(skip(self))]
    async fn get_block_header_at(
        &self,
        height: u64,
    ) -> Result<<Self::Spec as DaSpec>::BlockHeader, Self::Error> {
        run_maybe_retryable_async_fn_with_retries(
            self.backoff_policy,
            || self.get_block_header_at_inner(height),
            "get_block_header_at",
        )
        .await
    }

    fn safe_lead_time(&self) -> Duration {
        self.safe_lead_time
    }

    #[instrument(skip(self))]
    async fn get_last_finalized_block_header(
        &self,
    ) -> Result<<Self::Spec as DaSpec>::BlockHeader, Self::Error> {
        // Tendermint has instant finality, so head block is the one that finalized
        // and network is always guaranteed to be secure,
        // it can work even if the node is still catching up.
        self.get_head_block_header().await
    }

    #[instrument(skip(self))]
    async fn get_head_block_header(
        &self,
    ) -> Result<<Self::Spec as DaSpec>::BlockHeader, Self::Error> {
        run_maybe_retryable_async_fn_with_retries(
            self.backoff_policy,
            || self.get_head_block_header_inner(),
            "get_head_block_header",
        )
        .await
    }

    fn extract_relevant_blobs(
        &self,
        block: &Self::FilteredBlock,
    ) -> RelevantBlobs<<Self::Spec as DaSpec>::BlobTransaction> {
        // NOTE: Does not add logic here, it should go directly into the function below,
        // otherwise tests won't cover the change
        extract_relevant_blobs(block)
    }

    /// Generates inclusion and completeness proofs for the provided blobs against the block.
    ///
    /// # Panics
    ///
    /// Panics if proof generation fails due to inconsistent inputs (e.g. the block data
    /// doesn't match the provided blobs). This indicates a bug in extraction plumbing.
    async fn get_extraction_proof(
        &self,
        block: &Self::FilteredBlock,
        blobs: &RelevantBlobs<<Self::Spec as DaSpec>::BlobTransaction>,
    ) -> RelevantProofs<
        <Self::Spec as DaSpec>::InclusionMultiProof,
        <Self::Spec as DaSpec>::CompletenessProof,
    > {
        // NOTE: Does not add logic here, it should go directly into the function below,
        // otherwise tests won't cover the change
        get_extraction_proof(block, blobs)
    }

    async fn send_transaction(
        &self,
        blob: &[u8],
    ) -> oneshot::Receiver<
        Result<SubmitBlobReceipt<<Self::Spec as DaSpec>::TransactionId>, Self::Error>,
    > {
        let (tx, rx) = oneshot::channel();
        let res = self
            .submit_blob_to_namespace(blob, self.rollup_batch_namespace)
            .await
            .context("Batch submit");
        // UNWRAP: Not possible because the receiver is in the scope still
        tx.send(res).unwrap();
        rx
    }

    async fn send_proof(
        &self,
        aggregated_proof: &[u8],
    ) -> oneshot::Receiver<
        Result<SubmitBlobReceipt<<Self::Spec as DaSpec>::TransactionId>, Self::Error>,
    > {
        let (tx, rx) = oneshot::channel();
        let res = self
            .submit_blob_to_namespace(aggregated_proof, self.rollup_proof_namespace)
            .await
            .context("Proof submit");
        // UNWRAP: Not possible because the receiver is in the scope still
        tx.send(res).unwrap();
        rx
    }

    #[instrument(err)]
    async fn get_proofs_at(&self, height: u64) -> Result<Vec<Vec<u8>>, Self::Error> {
        run_maybe_retryable_async_fn_with_retries(
            self.backoff_policy,
            || self.get_proofs_at_inner(height),
            "get_proofs_at",
        )
        .await
    }

    async fn get_signer(&self) -> Option<<Self::Spec as DaSpec>::Address> {
        self.signer_address
    }

    async fn get_approximate_block_time(&self) -> Duration {
        std::time::Duration::from_secs(3)
    }
}

pub fn extract_relevant_blobs(block: &FilteredCelestiaBlock) -> RelevantBlobs<BlobWithSender> {
    let proof_blobs = block.rollup_proof_data.get_blobs_with_sender();
    let batch_blobs = block.rollup_batch_data.get_blobs_with_sender();
    RelevantBlobs {
        proof_blobs,
        batch_blobs,
    }
}

pub fn get_extraction_proof(
    block: &FilteredCelestiaBlock,
    blobs: &RelevantBlobs<BlobWithSender>,
) -> RelevantProofs<NamespaceReadProof, ()> {
    let batch = DaProof {
        inclusion_proof: new_read_proof(
            &block.header,
            &block.rollup_batch_data,
            &blobs.batch_blobs,
        ),
        completeness_proof: (),
    };
    let proof = DaProof {
        inclusion_proof: new_read_proof(
            &block.header,
            &block.rollup_proof_data,
            &blobs.proof_blobs,
        ),
        completeness_proof: (),
    };

    RelevantProofs { proof, batch }
}

/// Proves all the sequences of the namespace, revealing only the shares which hold
/// the bytes read from each of the blobs.
fn new_read_proof(
    header: &CelestiaHeader,
    rollup_data: &NamespaceRelevantData,
    blobs: &[BlobWithSender],
) -> NamespaceReadProof {
    let mut blobs = blobs.iter().peekable();
    let proof = NamespaceReadProof::new(
        &rollup_data.data,
        rollup_data.namespace,
        &header.dah,
        |sequence| {
            match blobs.next_if(|blob| blob.range_in_namespace.start == sequence.range.start) {
                // Share ranges are defined over DA bytes, hence the compressed accessor.
                Some(blob) => blob.compressed_verified_data().len(),
                // Skipped sequence: padding or a blob of non-supported share version.
                None => {
                    let is_supported = !sequence.is_padding()
                        && sequence.shares[0]
                            .info_byte()
                            .is_some_and(|info_byte| info_byte.version() == SUPPORTED_SHARE_VERSION);
                    // Invariant: extraction produces a blob for each supported sequence.
                    assert!(
                        !is_supported,
                        "supported shares exist in namespace {:?}, but no blob was extracted at share index {}",
                        rollup_data.namespace,
                        sequence.range.start,
                    );
                    0
                }
            }
        },
    )
    .expect("invalid proof self-check");
    assert!(
        blobs.next().is_none(),
        "extracted blobs are not found in namespace {:?}",
        rollup_data.namespace,
    );
    proof
}

#[doc(hidden)]
pub fn filtered_block_from_json_path(
    batch_namespace: Namespace,
    proof_namespace: Namespace,
    path: &Path,
) -> anyhow::Result<FilteredCelestiaBlock> {
    const HEADER_JSON: &str = "header.json";
    const ROLLUP_BATCH_ROWS_JSON: &str = "rollup_batch_rows.json";
    const ROLLUP_PROOF_ROWS_JSON: &str = "rollup_proof_rows.json";

    let header: ExtendedHeader = load_json_from_fixture(path, HEADER_JSON)?;
    let rollup_batch_rows: NamespaceData = load_json_from_fixture(path, ROLLUP_BATCH_ROWS_JSON)?;
    let rollup_proof_rows: NamespaceData = load_json_from_fixture(path, ROLLUP_PROOF_ROWS_JSON)?;

    let rollup_batch_shares = NamespaceRelevantData::new(batch_namespace, rollup_batch_rows);
    let rollup_proof_shares = NamespaceRelevantData::new(proof_namespace, rollup_proof_rows);

    FilteredCelestiaBlock::new(rollup_batch_shares, rollup_proof_shares, header.into())
}

fn load_json_from_fixture<T: serde::de::DeserializeOwned>(
    path: &Path,
    name: &str,
) -> anyhow::Result<T> {
    let path = path.join(name);
    let contents = std::fs::read_to_string(&path)
        .with_context(|| format!("Failed to open {}", path.display()))?;
    serde_json::from_str(&contents).with_context(|| format!("Failed to parse {}", path.display()))
}

fn flatten_timeout<T>(
    response: Result<Result<T, celestia_client::Error>, tokio::time::error::Elapsed>,
) -> Result<T, MaybeRetryable<anyhow::Error>> {
    match response {
        Ok(Ok(response)) => Ok(response),
        Ok(Err(e)) => Err(MaybeRetryable::Transient(e.into())),
        Err(_) => Err(MaybeRetryable::Transient(anyhow::anyhow!("await timeout"))),
    }
}

async fn stat_collection_task(
    client: celestia_client::Client,
    signer: CelestiaAddress,
    priority: celestia_client::tx::TxPriority,
    secondary_shutdown_controller: SecondaryShutdownController,
    period: Duration,
    request_timeout: Duration,
) {
    let chain_id = client.chain_id();
    tracing::info!(%chain_id, ?period, "Starting celestia stat collection task");

    let mut interval = tokio::time::interval(period);

    loop {
        tokio::select! {
            _ = secondary_shutdown_controller.wait_for_shutdown() => {
                tracing::info!("Shutting down celestia stat collection task");
                return;
            }
            _ = interval.tick() => {
                match gather_stat(&client, &signer, priority, request_timeout).await {
                    Ok(measurement) => {
                        sov_metrics::track_metrics(|tracker| {
                            tracker.submit(measurement);
                        });
                    }
                    Err(error) => {
                        tracing::info!(
                            ?error,
                            "Error gathering background statistics for celestia adapter"
                        );
                    }
                }
            }
        }
    }
}

async fn gather_stat(
    client: &celestia_client::Client,
    signer: &CelestiaAddress,
    priority: celestia_client::tx::TxPriority,
    request_timeout: Duration,
) -> anyhow::Result<CelestiaAdapterStateMeasurement> {
    // Balance
    let balance_start = std::time::Instant::now();
    let balance_response = tokio::time::timeout(
        request_timeout,
        client.state().balance_for_address(&signer.0),
    )
    .await;
    let response_time = balance_start.elapsed();
    let is_success = matches!(balance_response, Ok(Ok(_)));
    sov_metrics::track_metrics(|tracker| {
        tracker.submit(StateBalanceForAddressMeasurement::new(
            response_time,
            is_success,
        ));
    });
    let balance = flatten_timeout::<u64>(balance_response).context("state.BalanceForAddress")?;

    // Sync state
    let sync_state_start = std::time::Instant::now();
    let sync_state_response =
        tokio::time::timeout(request_timeout, client.header().sync_state()).await;
    let response_time = sync_state_start.elapsed();
    let is_success = matches!(sync_state_response, Ok(Ok(_)));
    sov_metrics::track_metrics(|tracker| {
        tracker.submit(HeaderSyncStateMeasurement::new(response_time, is_success));
    });
    let sync_state = flatten_timeout(sync_state_response).context("header.SyncState")?;
    let sync_distance = sync_state.to_height.saturating_sub(sync_state.from_height);

    // Gas price
    let gas_price_start = std::time::Instant::now();
    let gas_price_response =
        tokio::time::timeout(request_timeout, client.state().estimate_gas_price(priority)).await;
    let response_time = gas_price_start.elapsed();
    let is_success = matches!(gas_price_response, Ok(Ok(_)));
    sov_metrics::track_metrics(|tracker| {
        tracker.submit(StateEstimateGasPriceMeasurement::new(
            response_time,
            is_success,
        ));
    });
    let gas_price = flatten_timeout(gas_price_response).context("state.EstimateGasPrice")?;

    Ok(CelestiaAdapterStateMeasurement {
        signer: *signer,
        balance,
        gas_price,
        sync_distance,
    })
}
