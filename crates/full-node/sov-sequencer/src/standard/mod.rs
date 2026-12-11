//! Standard, "vanilla" non-preferred sequencer implementation.

mod mempool;

use self::mempool::{Mempool, MempoolCursor, MempoolTx};
use crate::common::{
    loop_call_update_state, loop_send_tx_notifications, pre_exec_err_to_accept_tx_err,
    sender_is_allowed, tx_auth, AcceptedTx, EmptyConfirmation, Sequencer, TxStatusBlobSenderHooks,
    WithCachedTxHashes,
};
use crate::{
    ProofBlobSender, SequencerConfig, SequencerNotReadyDetails, SerializedProofWithDetailsBytes,
    TxHash, TxStatus, TxStatusManager,
};
use anyhow::Context;
use async_trait::async_trait;
use axum::http::StatusCode;
use sov_blob_sender::{new_blob_id, BlobSender};
use sov_db::ledger_db::LedgerDb;
pub use sov_full_node_configs::sequencer::StdSequencerConfig;
use sov_metrics::{AuthAndProcessMetrics, AuthAndProcessTimings};
use sov_modules_api::capabilities::{AuthenticationError, ChainState};
use sov_modules_api::macros::config_value;
use sov_modules_api::rest::utils::ErrorObject;
use sov_modules_api::rest::ApiState;
use sov_modules_api::transaction::SequencerReward;
use sov_modules_api::*;
use sov_modules_stf_blueprint::{process_tx_and_reward_prover, ApplyTxResult, PreExecError};
use sov_rest_utils::json_obj;
use sov_rollup_full_node_interface::DaSyncState;
use sov_rollup_full_node_interface::StateUpdateInfo;
use sov_rollup_full_node_interface::StateUpdateReceiver;
use sov_rollup_interface::node::da::{DaService, DaWriteRole};
use sov_rollup_interface::stf::BlobSenderStatus;
use sov_shutdown::{BackgroundHandle, PrimaryShutdownController};
use std::boxed::Box;
use std::marker::PhantomData;
use std::net::IpAddr;
use std::num::NonZero;
use std::path::Path;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::{watch, Mutex};
use tokio::time::Duration;
use tracing::{debug, trace, warn};

struct Inner<S, Rt, Da>
where
    S: Spec,
    Rt: Runtime<S>,
    Da: DaService<Spec = S::Da>,
{
    assembled_batch: Option<WithCachedTxHashes<Vec<FullyBakedTx>>>,
    blob_sender: BlobSender<Da, TxStatusBlobSenderHooks<Da::Spec>, LedgerDb>,
    checkpoint: Option<StateCheckpoint<S>>,
    mempool: Mempool<Da::Spec>,
    phantom: PhantomData<Rt>, // TODO(@neysofu): remove this if possible.
}

/// A [`Sequencer`] that creates batches of transactions in a way that's
/// reasonably "fair" to everybody.
///
/// Transactions are included in batches by following a largest-first,
/// least-recent-first priority. Only transactions that were successfully
/// dispatched are included.
#[derive(derivative::Derivative)]
#[derivative(Clone(bound = ""))]
pub struct StdSequencer<S, Rt, Da>(Arc<StdSequencerFields<S, Rt, Da>>)
where
    S: Spec,
    Rt: Runtime<S>,
    Da: DaService<Spec = S::Da>;

impl<S, Rt, Da> std::ops::Deref for StdSequencer<S, Rt, Da>
where
    S: Spec,
    Rt: Runtime<S>,
    Da: DaService<Spec = S::Da>,
{
    type Target = StdSequencerFields<S, Rt, Da>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// The inner fields of a `StdSequencer`. Should be accessed through the parent struct's Arc.
pub struct StdSequencerFields<S, Rt, Da>
where
    S: Spec,
    Rt: Runtime<S>,
    Da: DaService<Spec = S::Da>,
{
    txsm: TxStatusManager<S::Da>,
    inner: Mutex<Inner<S, Rt, Da>>,
    checkpoint_sender: watch::Sender<Arc<ConcurrentStateCheckpoint<S>>>,
    api_state: ApiState<S>,
    da_address: <S::Da as DaSpec>::Address,
    config: SequencerConfig<S::Address, StdSequencerConfig>,
    max_concurrent_proof_blobs: usize,
    api_ledger_db: LedgerDb,
}

/// An error that indicates that the transaction could not be added to the batch.
#[derive(Debug, Error)]
enum AddTxToBatchError {
    /// Error occurred during transaction processing.
    #[error("Error occurred during transaction processing")]
    TxProcessing(#[source] TxProcessingError),
    /// Error occurred during pre-execution checks.
    #[error("Error occurred during pre-execution checks")]
    PreExecCheck(#[source] PreExecError),
    /// The transaction was rejected because it is not sequencer safe.
    #[error("The transaction was rejected because the it invokes the `{0}` module which may modify sequencer configurations. You need admin permissions on the sequencer to call this method.")]
    PermissionDenied(&'static str),
}

/// Rejects sequencer-unsafe calls from non-admins. Otherwise behaves like [`NoOpControlFlow`].
///
/// The check runs in [`InjectedControlFlow::pre_flight`], after the STF has resolved the
/// [`sov_modules_api::Context`], so it gates on the sender the transaction will actually execute
/// as. When the transaction uses `address_override`, that is the override address, not the
/// credential's default address.
struct AdminGate<'a, S: Spec> {
    admins: &'a [S::Address],
}

impl<S: Spec> InjectedControlFlow<S> for AdminGate<'_, S> {
    fn try_warm_up_cache(&mut self, _scratchpad: &mut state::TxScratchpad<S, StateCheckpoint<S>>) {}

    fn pre_flight<RT: Runtime<S>>(
        &self,
        runtime: &RT,
        context: &sov_modules_api::Context<S>,
        call: &<RT as DispatchCall>::Decodable,
    ) -> TxControlFlow<()> {
        if sender_is_allowed(
            runtime,
            call,
            context.sender(),
            context.sequencer_da_address(),
            self.admins,
        ) {
            TxControlFlow::ContinueProcessing(())
        } else {
            TxControlFlow::IgnoreTx
        }
    }

    fn post_tx(
        &self,
        provisional_outcome: ProvisionalSequencerOutcome<S>,
        dirty_scratchpad: state::TxScratchpad<S, StateCheckpoint<S>>,
        slot_gas_meter_before_tx: &SlotGasMeter<S>,
        gas_used: <S as Spec>::Gas,
        execution_context: ExecutionContext,
    ) -> (StateCheckpoint<S>, TxControlFlow<TransactionReceipt<S>>) {
        <NoOpControlFlow as InjectedControlFlow<S>>::post_tx(
            &NoOpControlFlow,
            provisional_outcome,
            dirty_scratchpad,
            slot_gas_meter_before_tx,
            gas_used,
            execution_context,
        )
    }
}

impl<S, Rt, Da> StdSequencer<S, Rt, Da>
where
    S: Spec,
    Rt: Runtime<S>,
    Da: DaService<Spec = S::Da>,
{
    /// Creates `StdSequencer`
    #[allow(clippy::too_many_arguments)]
    pub async fn create(
        da: Da,
        state_update_receiver: StateUpdateReceiver<S::Storage>,
        _da_sync_state: Arc<DaSyncState>,
        storage_path: &Path,
        config: &SequencerConfig<S::Address, StdSequencerConfig>,
        max_concurrent_proof_blobs: usize,
        ledger_db: LedgerDb,
        api_ledger_db: LedgerDb,
        primary_shutdown: PrimaryShutdownController,
    ) -> anyhow::Result<(Self, Vec<BackgroundHandle<()>>)> {
        let mut runtime = Rt::default();
        let kernel_with_slot_mapping = runtime.kernel_with_slot_mapping();

        let latest_state_update = state_update_receiver.borrow().clone();
        let checkpoint = Arc::new(
            ConcurrentStateCheckpoint::from_state_checkpoint_with_finalized_slot(
                StateCheckpoint::new(latest_state_update.storage.clone(), &runtime.kernel()),
                latest_state_update.latest_finalized_slot_number,
            )
            // The standard sequencer only publishes node-committed state, whose event numbers
            // are never reissued, so it has no epoch to rotate; see `EventEpoch::ZERO`. A DA
            // reorg on a DA layer without instant finality can still renumber events;
            // `EventEpoch` documents that gap.
            .with_event_frontier(EventFrontier::new(
                EventEpoch::ZERO,
                latest_state_update.next_event_number,
            )),
        );
        let (checkpoint_sender, checkpoint_receiver) = watch::channel(checkpoint);

        let api_state = ApiState::build(
            Arc::new(()),
            checkpoint_receiver,
            kernel_with_slot_mapping,
            None,
            primary_shutdown.clone(),
        );

        let txsm = TxStatusManager::default();
        let checkpoint =
            StateCheckpoint::new(latest_state_update.storage.clone(), &runtime.kernel());

        let da_address = da.get_signer().await.context(
            "Standard sequencer require DaService to be configured with submitting support",
        )?;

        // The standard sequencer is always the writer; tell the DA service before the
        // blob sender is started.
        da.set_write_role(DaWriteRole::Writer).await;

        let nb_of_concurrent_batch_blob_submissions = Arc::new(AtomicUsize::new(0));
        let nb_of_concurrent_proof_blob_submissions = Arc::new(AtomicUsize::new(0));
        let (blob_sender, blob_sender_handle) = BlobSender::new(
            da,
            ledger_db.clone(),
            storage_path,
            TxStatusBlobSenderHooks::new(txsm.clone()),
            primary_shutdown.clone(),
            Duration::from_secs(config.blob_processing_timeout_secs),
            None,
            Default::default(),
            nb_of_concurrent_batch_blob_submissions,
            nb_of_concurrent_proof_blob_submissions,
        )
        .await?;

        let mut handles: Vec<BackgroundHandle<()>> = vec![];
        handles.push(blob_sender_handle);

        let inner = Inner {
            blob_sender,
            checkpoint: Some(checkpoint),
            assembled_batch: None,
            phantom: PhantomData,
            mempool: Mempool::new(
                txsm.clone(),
                config
                    .sequencer_kind_config
                    .mempool_max_txs_count
                    .unwrap_or(default_mempool_max_txs_count()),
            )?,
        };

        let seq = StdSequencer(Arc::new(StdSequencerFields {
            inner: inner.into(),
            txsm,
            api_state,
            checkpoint_sender,
            config: config.clone(),
            max_concurrent_proof_blobs,
            api_ledger_db,
            da_address,
        }));

        handles.push(BackgroundHandle::spawn("std-update-state", {
            loop_call_update_state(
                seq.clone(),
                state_update_receiver.clone(),
                primary_shutdown.clone(),
            )
        }));
        handles.push(BackgroundHandle::spawn("std-tx-notifications", {
            let ledger_db = ledger_db.clone();
            let seq = seq.clone();
            async move {
                loop_send_tx_notifications::<S, Rt>(
                    state_update_receiver,
                    primary_shutdown,
                    &ledger_db,
                    seq.tx_status_manager(),
                )
                .await;
            }
        }));

        Ok((seq, handles))
    }

    /// Returns [`None`] if the transaction does not fit inside the batch.
    #[allow(clippy::type_complexity)]
    fn try_add_tx_to_batch(
        &self,
        mempool_tx: &MempoolTx,
        mut ctx: BatchConstructionContext<S>,
    ) -> (
        BatchConstructionContext<S>,
        Result<Option<(FullyBakedTx, TransactionReceipt<S>)>, AddTxToBatchError>,
    ) {
        let tx = mempool_tx.tx.clone();
        let mut runtime = Rt::default();

        let operating_mode = runtime
            .chain_state()
            .operating_mode(&mut ctx.state_checkpoint);

        // To fill a batch as big as possible, we only check if valid
        // tx can fit in the batch.
        let tx_len = tx.len();
        if ctx.current_batch_size_in_bytes + tx_len > self.max_batch_size_bytes().get() {
            return (ctx, Ok(None));
        }

        let tx_scratchpad = ctx.state_checkpoint.to_tx_scratchpad();

        let (tx_scratchpad, output_res) =
            tx_auth::<S, Rt, _>(tx_scratchpad, ctx.gas_price, &mempool_tx.tx);

        let (auth_output, gas_meter) = match output_res {
            Ok(ok) => ok,

            Err(err) => {
                ctx.state_checkpoint = tx_scratchpad.revert();
                return (ctx, Err(AddTxToBatchError::PreExecCheck(err)));
            }
        };

        // If the module isn't sequencer safe, the caller must be an admin to proceed. This is
        // checked by `AdminGate` once the sender is resolved; remember the target module so a
        // rejection can be reported.
        let target_module: &'static str = auth_output.2.discriminant().into();

        let execution_context = ExecutionContext::Sequencer;
        let pre_exec_working_set = tx_scratchpad.to_pre_exec_working_set(gas_meter);
        let metrics = AuthAndProcessMetrics::new(
            mempool_tx.hash.into(),
            AuthAndProcessTimings::new_with_defaults(execution_context.str()),
        );
        let (res, tx_scratchpad, _gas_meter) = process_tx_and_reward_prover(
            &mut runtime,
            pre_exec_working_set,
            // Currently the sequencer doesn't take into account the slot gas limit.
            <S::Gas>::MAX,
            auth_output,
            mempool_tx.tx.clone(),
            &self.da_address,
            self.config.rollup_address,
            execution_context,
            &AdminGate {
                admins: &self.config.admin_addresses,
            },
            operating_mode,
            metrics,
            SequencerType::NonPreferred,
        );

        match res {
            Err((TxProcessingError::RejectedByPreFlight, _)) => {
                ctx.state_checkpoint = tx_scratchpad.revert();
                (ctx, Err(AddTxToBatchError::PermissionDenied(target_module)))
            }
            Err(reason) => {
                // ...and immediately store the new `StateCheckpoint`.
                ctx.state_checkpoint = tx_scratchpad.revert();
                (ctx, Err(AddTxToBatchError::TxProcessing(reason.0)))
            }
            Ok(ApplyTxResult {
                receipt,
                transaction_consumption,
                ..
            }) => {
                let sequencer_reward = transaction_consumption.priority_fee();
                // ...and immediately store the new `StateCheckpoint`.
                ctx.state_checkpoint = tx_scratchpad.commit();
                ctx.reward.accumulate(sequencer_reward);

                (ctx, Ok(Some((tx, receipt))))
            }
        }
    }

    async fn produce_batch(&self) -> anyhow::Result<Option<WithCachedTxHashes<Vec<FullyBakedTx>>>> {
        tracing::trace!("`produce_batch` has been called");
        let mut inner = self.inner.lock().await;

        // We already have a batch assembled. We'll wait until it's popped
        // before assembling a new one.
        if inner.assembled_batch.is_some() {
            return Ok(None);
        }

        let state_checkpoint = inner.checkpoint.take().unwrap();
        let mempool = &mut inner.mempool;

        // This closure helps us make sure that we always put the
        // `StateCheckpoint` back into `self` at the end of the function.
        let (new_checkpoint, response) = (|mut checkpoint| {
            let mut runtime: Rt = Default::default();
            let gas_price = runtime.chain_state().base_fee_per_gas(&mut checkpoint).expect("Impossible to get the gas price for the current slot. This is a bug. Please report it");

            let mut ctx = BatchConstructionContext {
                reward: SequencerReward::ZERO,
                gas_price,
                state_checkpoint: checkpoint,
                current_batch_size_in_bytes: 0,
            };

            let mut txs = Vec::new();

            let count_before = mempool.len();
            if count_before > 0 {
                tracing::debug!(
                    txs_count = count_before,
                    "Going to build batch from transactions in mempool"
                );
            }

            let mut cursor = self.mempool_cursor(&ctx);

            while let Some(mempool_tx) = mempool.next(&mut cursor) {
                let (context, tx_receipt) = self.try_add_tx_to_batch(&mempool_tx, ctx);
                ctx = context;

                let tx_receipt = match tx_receipt {
                    Ok(txr) => txr,
                    Err(add_tx_error) => match add_tx_error {
                        AddTxToBatchError::PreExecCheck(pre_exec_error) => match pre_exec_error {
                            // If authentication is fatally broken, we can
                            // never submit it succesfully so drop it from the mempool
                            PreExecError::AuthError(AuthenticationError::FatalError(_, _)) => {
                                tracing::info!(hash= %mempool_tx.hash, error = %pre_exec_error, "Invalid tx detected in mempool; dropping tx",);
                                mempool.drop_and_notify(
                                    &mempool_tx.hash,
                                    "Transaction is invalid".to_string(),
                                );
                                continue;
                            }
                            PreExecError::SequencerError(_)
                            | PreExecError::AuthError(AuthenticationError::OutOfGas(_)) => {
                                tracing::info!(hash= %mempool_tx.hash, reason = %pre_exec_error, "The current state of the rollup didn't allow tx inclusion; ignoring tx",);
                                continue;
                            }
                        },
                        AddTxToBatchError::TxProcessing(tx_processing_error) => {
                            tracing::info!(hash= %mempool_tx.hash, reason = %tx_processing_error, "The current state of the rollup didn't allow tx inclusion; ignoring tx",);
                            continue;
                        }
                        AddTxToBatchError::PermissionDenied(module) => {
                            mempool.drop_and_notify(&mempool_tx.hash, add_tx_error.to_string());
                            tracing::info!(hash= %mempool_tx.hash, target_module = %module, "Tx attempted to invoke a sequencer-unsafe module without appropriate permissions; dropping tx");
                            continue;
                        }
                    },
                };

                match tx_receipt.map(|(tx, r)| (tx, r.receipt)) {
                    Some((fully_baked_tx, TxEffect::Successful(_))) => {
                        tracing::info!(
                            hash = %mempool_tx.hash,
                            "Transaction has been included in the batch",
                        );

                        ctx.current_batch_size_in_bytes += fully_baked_tx.len();

                        txs.push(TxWithHash {
                            fully_baked_tx,
                            hash: mempool_tx.hash,
                        });

                        // Update the cursor to reflect the new amount of available
                        // space inside the batch.
                        cursor = cursor.max(self.mempool_cursor(&ctx));
                    }
                    Some((fully_baked_tx, tx_receipt)) => {
                        // Failed transaction; ignore and process the next one.
                        tracing::warn!(
                            ?tx_receipt,
                            tx = hex::encode(&fully_baked_tx),
                            hash = %mempool_tx.hash,
                            "Error during transaction dispatch"
                        );
                        continue;
                    }
                    None => {
                        // We couldn't find any transaction that fits in the
                        // remaining space inside the batch; we're done.
                        break;
                    }
                }
            }

            if txs.is_empty() {
                return (ctx.state_checkpoint, Ok(None));
            }

            trace!(
                txs_count = txs.len(),
                "Batch of transactions has been built"
            );

            let (txs, tx_hashes): (Vec<_>, Vec<_>) = txs
                .into_iter()
                .map(|tx| (tx.fully_baked_tx, tx.hash))
                .unzip();

            (
                ctx.state_checkpoint,
                Ok(Some(WithCachedTxHashes {
                    inner: txs,
                    tx_hashes: tx_hashes.into(),
                })),
            )
        })(state_checkpoint);

        inner.checkpoint = Some(new_checkpoint);

        match response {
            Ok(Some(batch)) => {
                inner.assembled_batch = Some(batch.clone());

                for tx_hash in &*batch.tx_hashes {
                    // We're not dropping transactions because we're evicting them,
                    // but rather because we don't need them anymore after
                    // submitting them. Thus, sending a "drop" notification to users
                    // would be semantically wrong.
                    inner.mempool.drop_without_notifying(tx_hash);
                }

                Ok(Some(batch))
            }
            Ok(None) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn mempool_cursor(&self, ctx: &BatchConstructionContext<S>) -> MempoolCursor {
        MempoolCursor::new(
            self.max_batch_size_bytes()
                .get()
                .saturating_sub(ctx.current_batch_size_in_bytes),
        )
    }

    fn max_batch_size_bytes(&self) -> NonZero<usize> {
        self.config
            .sequencer_kind_config
            .max_batch_size_bytes
            .unwrap_or(self.default_max_batch_size_bytes())
    }

    fn default_max_batch_size_bytes(&self) -> NonZero<usize> {
        // 1 MiB
        NonZero::new(1024 * 1024).unwrap()
    }

    async fn publish_batch(
        &self,
        batch: &WithCachedTxHashes<Vec<FullyBakedTx>>,
    ) -> anyhow::Result<()> {
        let serialized_batch = borsh::to_vec::<Vec<FullyBakedTx>>(&batch.inner)?.into();
        let blob_id = new_blob_id();

        let mut inner = self.inner.lock().await;

        inner
            .blob_sender
            .hooks()
            .add_txs(blob_id, batch.tx_hashes.clone())
            .await;
        inner
            .blob_sender
            .publish_batch_blob(serialized_batch, blob_id)
            .await?;

        Ok(())
    }

    async fn accept_tx_inner(
        &self,
        baked_tx: FullyBakedTx,
    ) -> Result<AcceptedTx<<Self as Sequencer>::Confirmation>, ErrorObject> {
        tracing::trace!(
            baked_tx = hex::encode(&baked_tx),
            "`accept_tx` has been called"
        );

        if baked_tx.len() > self.max_batch_size_bytes().get() {
            return Err(ErrorObject {
                status: StatusCode::PAYLOAD_TOO_LARGE,
                message: "Transaction is too big".to_string(),
                details: json_obj!({
                    "max_allowed_size": self.max_batch_size_bytes(),
                    "submitted_size": baked_tx.len(),
                }),
            });
        }

        let mut inner = self.inner.lock().await;
        let state_checkpoint = inner
            .checkpoint
            .take()
            .expect("Absent checkpoint; this is a bug, please report it");

        // This closure helps us make sure that we always put the
        // state checkpoint back into `self` at the end of the function.
        let (new_checkpoint, response) = (|mut checkpoint: StateCheckpoint<S>| {
            let mut runtime: Rt = Default::default();
            let gas_price = runtime.chain_state().base_fee_per_gas(&mut checkpoint).expect("Impossible to get the gas price for the current slot. This is a bug. Please report it");

            let (tx_scratchpad, output_res) =
                tx_auth::<S, Rt, _>(checkpoint.to_tx_scratchpad(), gas_price, &baked_tx.clone());

            let (auth_output, gas_meter) = match output_res {
                Ok(ok) => ok,
                Err(error) => {
                    return (
                        tx_scratchpad.revert(),
                        Err(pre_exec_err_to_accept_tx_err(error)),
                    );
                }
            };

            let tx_hash = auth_output.0.raw_tx_hash;

            let gas_info = gas_meter.gas_info();
            let tx = auth_output.0.authenticated_tx;

            let working_set_gas_meter = tx.gas_meter(gas_info.gas_price, <S::Gas>::MAX);

            let mut working_set =
                WorkingSet::create_working_set(tx_scratchpad, &tx, working_set_gas_meter);

            if let Err(err) = working_set.charge_gas(gas_info.gas_used) {
                let (scratchpad, _) = working_set.revert();

                return (
                    scratchpad.revert(),
                    Err(ErrorObject {
                        // Not enough gas, so 403 seems appropriate.
                        status: StatusCode::FORBIDDEN,
                        message: "Not enough gas for pre-execution checks".to_string(),
                        details: json_obj!({
                            "error": err.to_string()
                        }),
                    }),
                );
            };

            (working_set.finalize().0.commit(), Ok(tx_hash))
        })(state_checkpoint);

        let tx_hash = response?;
        {
            inner.mempool.add_new_tx(tx_hash, baked_tx.clone());
            tracing::trace!(
                %tx_hash,
                "Transaction has been added to the mempool"
            );
        }

        inner.checkpoint = Some(new_checkpoint);

        self.tx_status_manager()
            .notify(tx_hash, TxStatus::Submitted);

        Ok(AcceptedTx {
            tx: baked_tx,
            tx_hash,
            credential_id: None,
            confirmation: EmptyConfirmation {},
        })
    }
}

#[cfg(feature = "test-utils")]
#[allow(missing_docs)]
impl<S, Rt, Da> StdSequencer<S, Rt, Da>
where
    S: Spec,
    Rt: Runtime<S>,
    Da: DaService<Spec = S::Da>,
{
    pub async fn produce_and_submit_batch(&self) -> Option<WithCachedTxHashes<Vec<FullyBakedTx>>> {
        match self.produce_batch().await {
            Ok(Some(batch)) => {
                self.publish_batch(&batch).await.unwrap();
                Some(batch)
            }
            _ => None,
        }
    }
}

#[async_trait]
impl<S, Rt, Da> Sequencer for StdSequencer<S, Rt, Da>
where
    S: Spec,
    Rt: Runtime<S>,
    Da: DaService<Spec = S::Da>,
{
    // The standard, non-preferred sequencer doesn't provide any information as
    // part of transaction confirmations. In the future, it might return
    // authentication gas usage information.
    type Confirmation = EmptyConfirmation;
    type Spec = S;
    type Rt = Rt;
    type Da = Da;

    async fn is_ready(&self) -> Result<(), SequencerNotReadyDetails> {
        // The non-preferred batch builder is always ready to accept
        // transactions.
        Ok(())
    }

    fn tx_status_manager(&self) -> &TxStatusManager<<Self::Spec as Spec>::Da> {
        &self.txsm
    }

    fn api_state(&self) -> ApiState<Self::Spec> {
        self.api_state.clone()
    }

    async fn update_state(
        &self,
        state_update_info: StateUpdateInfo<S::Storage>,
    ) -> anyhow::Result<()> {
        let StateUpdateInfo {
            storage,
            slot_number,
            ledger_reader,
            latest_finalized_slot_number,
            next_event_number,
            ..
        } = &state_update_info;
        let checkpoint = StateCheckpoint::new(storage.clone(), &Rt::default().kernel());

        tracing::debug!(
            %slot_number,
            "The sequencer received a new state. Notifying the subscribers."
        );

        {
            let mut inner = self.inner.lock().await;
            self.checkpoint_sender
                .send(Arc::new(
                    // Standard sequencer preserves true finality as reported by the node.
                    ConcurrentStateCheckpoint::from_state_checkpoint_with_finalized_slot(
                        checkpoint.clone_with_empty_witness_dropping_temp_cache(),
                        *latest_finalized_slot_number,
                    )
                    // The standard sequencer publishes node-committed state only, with no
                    // soft-confirmation overlay, so the node's number is exact for it.
                    .with_event_frontier(EventFrontier::new(EventEpoch::ZERO, *next_event_number)),
                ))
                .ok();
            inner.checkpoint = Some(checkpoint);
        }

        self.api_ledger_db.replace_reader(ledger_reader.clone());
        self.api_ledger_db.send_notifications_for_slot(*slot_number);

        if self.config.automatic_batch_production {
            match self.produce_batch().await {
                Ok(Some(batch)) => {
                    self.publish_batch(&batch).await?;
                }
                Ok(None) => {}
                Err(e) => {
                    warn!(error = %e, %slot_number, "Couldn't produce a batch at this time (possibly due to imminent shutdown), continuing");
                }
            }
        }

        Ok(())
    }

    async fn accept_tx(
        &self,
        baked_tx: FullyBakedTx,
        _ip_addr: IpAddr,
    ) -> Result<AcceptedTx<Self::Confirmation>, ErrorObject> {
        if baked_tx.data.len() > config_value!("MAX_TX_SIZE") {
            return Err(ErrorObject {
                status: StatusCode::PAYLOAD_TOO_LARGE,
                message: "Transaction is too big".to_string(),
                details: json_obj!({
                    "max_allowed_size": config_value!("MAX_TX_SIZE"),
                    "submitted_size": baked_tx.len(),
                }),
            });
        }

        let sequencer = self.clone();
        tokio::spawn(async move { sequencer.accept_tx_inner(baked_tx).await })
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "A panic occurred while accepting a transaction");
                sov_rest_utils::errors::internal_server_error_500(
                    "An internal error occurred while processing the transaction",
                )
            })?
    }

    async fn tx_status(
        &self,
        tx_hash: &TxHash,
    ) -> anyhow::Result<
        TxStatus<<<Self::Spec as Spec>::Da as sov_modules_api::DaSpec>::TransactionId>,
    > {
        if let Some(status) = self.txsm.get_cached(tx_hash) {
            return Ok(status);
        }

        let inner = self.inner.lock().await;

        if inner.mempool.contains(tx_hash) {
            Ok(TxStatus::Submitted)
        } else {
            Ok(TxStatus::Unknown)
        }
    }

    async fn sequencer_role(&self) -> crate::SequencerRole {
        crate::SequencerRole::BatchProducer
    }
}

#[async_trait]
impl<S, Rt, Da> ProofBlobSender for StdSequencer<S, Rt, Da>
where
    S: Spec,
    Rt: Runtime<S>,
    Da: DaService<Spec = S::Da>,
{
    async fn proof_blob_sender_status(&self) -> anyhow::Result<BlobSenderStatus> {
        let in_flight = self
            .inner
            .lock()
            .await
            .blob_sender
            .nb_of_concurrent_proof_blob_submissions();
        Ok(BlobSenderStatus {
            in_flight,
            max_concurrent: self.max_concurrent_proof_blobs,
        })
    }

    async fn produce_and_publish_proof_blob(
        &self,
        proof_blob: SerializedProofWithDetailsBytes,
    ) -> anyhow::Result<()> {
        let blob_id = new_blob_id();

        // TODO: Put SerializedAggregatedProof directly on chain without
        // wrapping in a vec
        // <https://github.com/Sovereign-Labs/sovereign-sdk-wip/issues/1065>
        // Note: This behavior of double-serializing is leftover from the previous implementation.
        // TODO: Decide whether this can be safely removed (i.e. does the blob selector expect the payload to have been double-serialized?)
        let blob_bytes = borsh::to_vec(&proof_blob.0)?.into();

        debug!(blob_id, "Dispatching proof blob for publishing");

        self.inner
            .lock()
            .await
            .blob_sender
            .publish_proof_blob(blob_bytes, blob_id)
            .await?;

        debug!(blob_id, "Proof blob has been dispatched for publishing");

        Ok(())
    }
}

struct BatchConstructionContext<S: Spec> {
    state_checkpoint: StateCheckpoint<S>,
    reward: SequencerReward,
    gas_price: <S::Gas as Gas>::Price,
    current_batch_size_in_bytes: usize,
}

const fn default_mempool_max_txs_count() -> NonZero<usize> {
    match NonZero::new(100) {
        Some(default) => default,
        None => panic!("100 is greater than 0"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TxWithHash {
    fully_baked_tx: FullyBakedTx,
    hash: TxHash,
}
