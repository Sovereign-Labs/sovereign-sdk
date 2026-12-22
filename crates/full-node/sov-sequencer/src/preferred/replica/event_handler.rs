use crate::preferred::replica::db_data::DbData;
use crate::preferred::replica::replica_sync_task::DBDataRejected;
use crate::preferred::replica::replica_sync_task::ReplicaEventHandler;
use crate::preferred::sync_sequencer_state::SequencerStateUpdator;
use crate::preferred::BatchCreationError;
use crate::preferred::DoNewTxError;
use crate::preferred::SequencerStateUpdatorError;
use crate::SequencerNotReadyDetails;
use async_trait::async_trait;
use sov_modules_api::Runtime;
use sov_modules_api::Spec;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub(crate) enum ReplicaError<S: Spec> {
    #[error("The replica rejected the db data. DbData: {0:?}")]
    Rejected(DBDataRejected),

    #[error("Replica is not ready. Details: {0:?}. DbData: {1:?}")]
    NotReady(SequencerNotReadyDetails, Box<DbData>),

    #[error("Failed to create a new batch on the replica.")]
    Creation(#[from] BatchCreationError),

    #[error("Failed to apply a new transaction on the replica.")]
    NewTx(DoNewTxError<S>),

    #[error("The replica is shutting down.")]
    Shutdown,
    #[error("The replica encountered an unexpected shutdown.")]
    UnexpectedShutdown,
}

impl<S: Spec> From<SequencerStateUpdatorError> for ReplicaError<S> {
    fn from(value: SequencerStateUpdatorError) -> Self {
        match value {
            SequencerStateUpdatorError::Shutdown => Self::Shutdown,
            SequencerStateUpdatorError::Unexpected => Self::UnexpectedShutdown,
        }
    }
}

#[async_trait]
impl<S, Rt> ReplicaEventHandler for Arc<SequencerStateUpdator<S, Rt>>
where
    S: Spec,
    Rt: Runtime<S>,
{
    #[allow(clippy::match_same_arms)]
    async fn on_db_event(&self, data: DbData) -> Result<(), DBDataRejected> {
        let res: Result<(), ReplicaError<S>> = match data {
            DbData::BatchStart(batch_to_store) => {
                self.do_batch_start_msg_replica(batch_to_store, "replica_start_batch")
                    .await
            }
            DbData::Transaction(seq, tx, tx_hash) => {
                self.do_new_tx_msg_replica(seq, tx_hash, tx, "replica_new_tx")
                    .await
            }
            DbData::BatchEnd(batch_to_store) => {
                self.close_current_batch_msg_replica(batch_to_store, "replica_close_batch")
                    .await
            }
            DbData::NewProof(sequence_number, proof_bytes) => {
                self.do_new_proof_msg_replica(sequence_number, proof_bytes, "replica_new_proof")
                    .await
            }
        };

        match res {
            Ok(_) => return Ok(()),
            Err(ReplicaError::Rejected(db_data_rejected)) => return Err(db_data_rejected),
            Err(ReplicaError::NotReady(_sequencer_not_ready_details, db_data_rejected)) => {
                return Err(DBDataRejected::ExecutorBehind(*db_data_rejected))
            }
            Err(ReplicaError::Creation(BatchCreationError::PreferredSequencerAtStopHeight {
                current_height,
                height_to_stop_at,
            })) => {
                tracing::info!(
                    current_height = %current_height,
                    height_to_stop_at = %height_to_stop_at,
                    "Replica reached stop height, stopping event processing"
                );
                return Err(DBDataRejected::StopHeightReached);
            }
            Err(ReplicaError::Creation(
                error @ (BatchCreationError::NotPreferredSequencer
                | BatchCreationError::NoPreferredSequencer),
            )) => {
                tracing::info!(%error, "Replica is no longer preferred, shutting down");
                self.primary_shutdown.shutdown();
                return Ok(());
            }
            Err(ReplicaError::Creation(batch_creation_error)) => {
                panic!("Replica failed to create a new batch. Error: {batch_creation_error:?}");
            }
            Err(ReplicaError::NewTx(error)) => {
                panic!("Replica failed to apply a new transaction. Error: {error:?}");
            }
            Err(ReplicaError::Shutdown) => {
                // Replica shut down gracefully, this case is handled by the caller.
                return Ok(());
            }
            Err(ReplicaError::UnexpectedShutdown) => {
                panic!("Replica unexpectedly shut down");
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preferred::db::BatchToStore;
    use crate::preferred::sync_sequencer_state::Message;
    use sov_modules_api::VisibleSlotNumber;
    use sov_shutdown::PrimaryShutdownController;
    use sov_test_utils::{runtime::TestOptimisticRuntime, TestSpec};
    use std::num::NonZero;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn replica_shuts_down_when_no_longer_preferred() {
        for error in [
            BatchCreationError::NotPreferredSequencer,
            BatchCreationError::NoPreferredSequencer,
        ] {
            let (message_sender, mut receiver) = mpsc::channel(1);
            let handler = Arc::new(SequencerStateUpdator::<
                TestSpec,
                TestOptimisticRuntime<TestSpec>,
            > {
                channel_size: Default::default(),
                message_sender,
                primary_shutdown: PrimaryShutdownController::new(),
            });
            let mut event = handler.on_db_event(DbData::BatchStart(BatchToStore {
                sequence_number: 0,
                blob_id: 0,
                visible_slot_number_after_increase: VisibleSlotNumber::new_dangerous(1),
                visible_slots_to_advance: NonZero::new(1).unwrap(),
            }));
            assert!(futures::poll!(&mut event).is_pending());
            let Message::ReplicaBatchStartMsg { resp, .. } = receiver.try_recv().unwrap() else {
                panic!("expected replica batch start");
            };
            assert!(!handler.primary_shutdown.is_triggered());
            resp.send(Err(ReplicaError::Creation(error))).unwrap();
            event.await.unwrap();
            assert!(handler.primary_shutdown.is_triggered());
        }
    }
}
