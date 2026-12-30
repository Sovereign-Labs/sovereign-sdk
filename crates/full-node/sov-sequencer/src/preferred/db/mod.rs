//! Database for sequencer-related data.
//!
//! TODO(@neysofu): Remove *all* blocking code inside async functions.
//!
//! # About [`assert!`]
//!
//! Preferred sequencer logic is hard to reason about, hard to get right, and
//! most importantly business-critical. We strive to be intentional about
//! invariants and we'd rather have an application crash due to broken
//! invariants than to have bugs that result in subtle state inconsistencies.

pub mod heartbeat_task;
pub mod postgres;
pub mod rocksdb;
use crate::preferred::PostgresBackend;
use crate::preferred::PreferredProofToReplay;
use crate::preferred::RocksDbBackend;
use crate::PreferredProofDataBytes;
use anyhow::Result;
use async_trait::async_trait;
use borsh::{BorshDeserialize, BorshSerialize};
use sov_blob_sender::{new_blob_id, BlobInternalId};
use sov_blob_storage::{PreferredBatchData, PreferredProofData, SequenceNumber};
use sov_full_node_configs::sequencer::ConfiguredNodeRole;
use sov_full_node_configs::sequencer::PostgresConfig;
use sov_modules_api::capabilities::BlobSelector;
use sov_modules_api::proof_metadata::{ProofType, SerializeProofWithDetails};
use sov_modules_api::{DaSpec, Storage};
use sov_modules_api::{
    FullyBakedTx, KernelStateAccessor, Runtime, Spec, StateCheckpoint, TxHash, VisibleSlotNumber,
};
use sov_rollup_full_node_interface::StateUpdateInfo;
use sov_rollup_interface::node::da::DaWriteRole;
use sov_shutdown::PrimaryShutdownController;
use sov_state::StorageProof;
use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::num::NonZero;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::mpsc;

use crate::common::WithCachedTxHashes;
use crate::preferred::{exit_rollup, track_in_progress_batch_size};

#[derive(Debug)]
pub(crate) enum DbReadOutcome<T> {
    Success(T),
    AbortedBecauseReplica { db_leader: Option<String> },
}

#[derive(Debug, PartialEq, strum::Display)]
pub(crate) enum FailedOperation {
    BeginBlock,
    BatchAddTxs,
    AddTx,
    EndBlock,
    Prune { db_leader: Option<String> },
    ReadBatch,
    AddProof,
    CurrentData { db_leader: Option<String> },
}

#[derive(Debug)]
pub(crate) enum DbError {
    Database(anyhow::Error),
    ReplicaDisallowed {
        self_node_id: String,
        operation: FailedOperation,
    },
}

impl<T: Into<anyhow::Error>> From<T> for DbError {
    fn from(error: T) -> Self {
        DbError::Database(error.into())
    }
}

// Don’t prune the data from the database immediately — give the replica some time to read it before it is pruned.
const PRUNING_LAG: u64 = 10;

#[async_trait]
pub trait DbBackend: Send + Sync + 'static {
    async fn begin_rollup_block(&mut self, stored_batch: BatchToStore) -> Result<(), DbError>;

    /// Calls to this method MUST be "sandwiched" between
    /// [`DbBackend::begin_rollup_block`] and
    /// [`DbBackend::end_rollup_block`].
    async fn add_tx(
        &mut self,
        sequence_number_of_in_progress_batch: SequenceNumber,
        tx_idx_within_batch: u64,
        tx: FullyBakedTx,
        hash: TxHash,
    ) -> anyhow::Result<(), DbError>;

    async fn batch_add_txs(
        &mut self,
        sequence_number_of_in_progress_batch: SequenceNumber,
        mut tx_idx_within_batch: u64,
        txs: &[(FullyBakedTx, TxHash)],
    ) -> anyhow::Result<(), DbError> {
        for (tx, hash) in txs {
            self.add_tx(
                sequence_number_of_in_progress_batch,
                tx_idx_within_batch,
                tx.clone(),
                *hash,
            )
            .await?;
            tx_idx_within_batch += 1;
        }
        Ok(())
    }

    async fn end_rollup_block(&mut self, stored_batch: BatchToStore) -> Result<(), DbError>;

    async fn read_in_progress_batch(&self) -> Result<Option<InProgressBatch>, DbError>;

    /// Reads completed blobs, in-progress batch, and latest event_id.
    /// Bundling this as a single function allows the Postgres backend to do this atomically, which
    /// is necessary to support replica initialization in the presence of concurrent writes.
    async fn current_data(&self) -> Result<SnapshotData, DbError>;

    async fn add_proof_blob(
        &mut self,
        sequence_number: SequenceNumber,
        blob_id: BlobInternalId,
        data: PreferredProofDataBytes,
    ) -> Result<(), DbError>;

    /// Instructs the database it MAY delete all data up to the given
    /// [`SequenceNumber`] (included).
    ///
    /// This method exists because the sequencer has no use for data that is
    /// already finalized.
    async fn prune(&mut self, up_to_including: SequenceNumber) -> Result<(), DbError>;
}

/// The return type of `DbBackend::current_data()`.
/// Primarily used to populate in-memory caches on initialization.
#[derive(Debug, Default, Clone)]
pub struct SnapshotData {
    pub completed_blobs: Vec<ReadBlob>,
    pub in_progress_batch: Option<InProgressBatch>,
}

impl SnapshotData {
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.completed_blobs.is_empty() && self.in_progress_batch.is_none()
    }
}

/// See [`PreferredSequencerReadBlob::Batch`].
#[derive(Debug, Clone)]
pub struct ReadBatch<Txs = Arc<Vec<FullyBakedTx>>, TxHashes = Arc<Vec<TxHash>>> {
    pub sequence_number: SequenceNumber,
    pub visible_slot_number_after_increase: VisibleSlotNumber,
    pub visible_slots_to_advance: NonZero<u8>,
    pub blob_id: BlobInternalId,
    pub txs: Txs,
    pub tx_hashes: TxHashes,
}

pub type InProgressBatch = ReadBatch<Vec<FullyBakedTx>, Vec<TxHash>>;

impl From<InProgressBatch> for ReadBatch {
    fn from(batch: InProgressBatch) -> Self {
        ReadBatch {
            sequence_number: batch.sequence_number,
            visible_slot_number_after_increase: batch.visible_slot_number_after_increase,
            visible_slots_to_advance: batch.visible_slots_to_advance,
            blob_id: batch.blob_id,
            txs: Arc::new(batch.txs),
            tx_hashes: batch.tx_hashes.into(),
        }
    }
}

impl ReadBatch {
    pub(crate) fn into_with_cached_tx_hashes(self) -> WithCachedTxHashes<PreferredBatchData> {
        WithCachedTxHashes {
            tx_hashes: self.tx_hashes.clone(),
            inner: PreferredBatchData {
                sequence_number: self.sequence_number,
                visible_slots_to_advance: self.visible_slots_to_advance,
                data: self.txs,
            },
        }
    }
}

/// See [`DbBackend::read_completed_blobs`].
#[derive(Debug, Clone)]
pub enum ReadBlob<Inner = ReadBatch> {
    Batch(Inner),
    Proof {
        blob_id: BlobInternalId,
        sequence_number: SequenceNumber,
        data: PreferredProofDataBytes,
    },
}

impl ReadBlob {
    pub fn sequence_number(&self) -> SequenceNumber {
        match &self {
            ReadBlob::Batch(batch) => batch.sequence_number,
            ReadBlob::Proof {
                sequence_number, ..
            } => *sequence_number,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DbEvent {
    TxAccepted(FullyBakedTx, TxHash),
    BatchStarted {
        sequence_number: SequenceNumber,
        visible_slot_number_after_increase: VisibleSlotNumber,
        visible_slots_to_advance: NonZero<u8>,
    },
    BatchClosed(SequenceNumber),
    ProofBlobAccepted {
        sequence_number: SequenceNumber,
        proof_bytes: PreferredProofDataBytes,
    },
}

/// Function computing the deduplication key for a raw proof payload (`PreferredProofData::data`).
pub type ProofDedupKeyFn = fn(&[u8]) -> Box<[u8]>;

const DEDUP_TAG_RAW: u8 = 0;
const DEDUP_TAG_ATTESTATION: u8 = 1;

/// Default deduplication key: exact raw proof payload bytes (domain-separated).
pub fn raw_proof_dedup_key(payload: &[u8]) -> Box<[u8]> {
    let mut key = Vec::with_capacity(1 + payload.len());
    key.push(DEDUP_TAG_RAW);
    key.extend_from_slice(payload);
    key.into_boxed_slice()
}

/// Spec-aware deduplication key for pending proof payloads.
///
/// For optimistic attestations (`ProofType::OptimisticProofAttestation`), deduplicates by
/// `(initial_state_root, slot_hash, post_state_root, claimed_slot_number)`, ignoring the
/// `proof_of_bond.proof` Merkle proof bytes which change whenever the latest storage root
/// advances between restarts. All other proof types fall back to exact raw payload bytes.
pub fn proof_dedup_key<S: Spec>(payload: &[u8]) -> Box<[u8]> {
    if let Ok(SerializeProofWithDetails {
        proof: ProofType::OptimisticProofAttestation(att),
        ..
    }) = SerializeProofWithDetails::<S>::try_from_slice(payload)
    {
        type AttestationFor<S> = sov_rollup_interface::optimistic::Attestation<
            <<S as Spec>::Da as DaSpec>::SlotHash,
            <<S as Spec>::Storage as Storage>::Root,
            StorageProof<<<S as Spec>::Storage as Storage>::Proof>,
        >;
        if let Ok(attestation) = att.to_attestation().map(|a: AttestationFor<S>| a) {
            if let Ok(key) = borsh::to_vec(&(
                DEDUP_TAG_ATTESTATION,
                attestation.initial_state_root,
                attestation.slot_hash,
                attestation.post_state_root,
                attestation.proof_of_bond.claimed_slot_number,
            )) {
                return key.into_boxed_slice();
            }
        }
    }
    raw_proof_dedup_key(payload)
}

fn extract_pending_proof_payload(
    data: &PreferredProofDataBytes,
    key_fn: ProofDedupKeyFn,
) -> Option<Box<[u8]>> {
    match PreferredProofData::try_from_slice(&data.0) {
        Ok(proof) => Some(key_fn(&proof.data)),
        Err(err) => {
            tracing::warn!(
                %err,
                "Failed to deserialize PreferredProofData while indexing pending proofs; skipping deduplication entry"
            );
            None
        }
    }
}

pub struct BlobsCache {
    proofs_and_completed_batches: BTreeMap<SequenceNumber, ReadBlob>,
    in_progress_batch: Option<InProgressBatch>,
    /// Deduplication keys of proofs currently pending replay into the next batch.
    pending_proofs: HashSet<Box<[u8]>>,
    proof_dedup_key: ProofDedupKeyFn,
    event_stream: Option<mpsc::Sender<DbEvent>>,
    primary_shutdown: PrimaryShutdownController,
}

impl BlobsCache {
    pub fn new(
        completed_blobs: BTreeMap<SequenceNumber, ReadBlob>,
        in_progress_batch: Option<InProgressBatch>,
        primary_shutdown: PrimaryShutdownController,
    ) -> Self {
        let mut cache = Self {
            proofs_and_completed_batches: completed_blobs,
            in_progress_batch,
            pending_proofs: HashSet::new(),
            proof_dedup_key: raw_proof_dedup_key,
            event_stream: None,
            primary_shutdown,
        };
        cache.rebuild_pending_proofs();
        cache
    }

    fn rebuild_pending_proofs(&mut self) {
        self.pending_proofs.clear();
        let highest_completed_batch =
            self.proofs_and_completed_batches
                .values()
                .rev()
                .find_map(|blob| match blob {
                    ReadBlob::Batch(batch) => Some(batch.sequence_number),
                    ReadBlob::Proof { .. } => None,
                });
        let last_batch_seq = match (
            self.in_progress_batch.as_ref().map(|b| b.sequence_number),
            highest_completed_batch,
        ) {
            (Some(in_progress), Some(completed)) => Some(in_progress.max(completed)),
            (Some(in_progress), None) => Some(in_progress),
            (None, Some(completed)) => Some(completed),
            (None, None) => None,
        };

        for blob in self.proofs_and_completed_batches.values().rev() {
            match blob {
                ReadBlob::Proof {
                    sequence_number,
                    data,
                    ..
                } => {
                    if last_batch_seq.is_some_and(|b| *sequence_number <= b) {
                        break;
                    }
                    if let Some(payload) = extract_pending_proof_payload(data, self.proof_dedup_key)
                    {
                        self.pending_proofs.insert(payload);
                    }
                }
                ReadBlob::Batch(batch) => {
                    if last_batch_seq.is_some_and(|b| batch.sequence_number <= b) {
                        break;
                    }
                }
            }
        }
    }

    /// Configures the deduplication key function and rebuilds the pending proof set.
    pub fn set_proof_dedup_key(&mut self, key_fn: ProofDedupKeyFn) {
        self.proof_dedup_key = key_fn;
        self.rebuild_pending_proofs();
    }

    /// Returns true if a proof with the same deduplication key is already
    /// pending replay into the next batch.
    pub fn has_pending_proof(&self, proof_data: &[u8]) -> bool {
        let key = (self.proof_dedup_key)(proof_data);
        self.pending_proofs.contains(&key)
    }

    pub fn in_progress_batch_opt(&self) -> Option<&InProgressBatch> {
        self.in_progress_batch.as_ref()
    }

    pub fn all_proofs_and_completed_blobs(&self) -> Vec<ReadBlob> {
        self.proofs_and_completed_batches
            .values()
            .cloned()
            .collect()
    }

    // Ensure that the provided batch number is wihin the range of sequence numbers that might plausibly be needed for replay.
    fn sanity_check_batch_sequence_number_is_in_range(
        &self,
        batch_sequence_number: SequenceNumber,
    ) {
        // The highest allowed sequence number is either the in-progress batch sequence number (if one exists) or the next sequence number (if no batch is in progress).
        // If no batch is in progress *and* we don't have any completed blobs in cache, we don't know what the next sequence number should be so we allow any value.
        let highest_allowed_sequence_number = self
            .in_progress_batch
            .as_ref()
            .map(|b| b.sequence_number)
            .unwrap_or_else(|| {
                self.proofs_and_completed_batches
                    .keys()
                    .next_back()
                    .map(|k| k.saturating_add(1))
                    .unwrap_or(u64::MAX)
            });

        // The lowest allowed sequence number is either the sequence number of the first completed blob (if one exists) or the sequence number of the in-progress batch (if one exists).
        // If no batch is in progress *and* we don't have any completed blobs in cache, we don't know what the next sequence number should be so we allow any value.
        let lowest_allowed_sequence_number = self
            .proofs_and_completed_batches
            .keys()
            .cloned()
            .next()
            .unwrap_or_else(|| {
                self.in_progress_batch
                    .as_ref()
                    .map(|b| b.sequence_number)
                    .unwrap_or(0)
            });

        assert!(batch_sequence_number <= highest_allowed_sequence_number, "The requested batch sequence number {batch_sequence_number} is greater than the highest allowed sequence number {highest_allowed_sequence_number}. This is a bug, please report it.");
        assert!(batch_sequence_number >= lowest_allowed_sequence_number, "The requested batch sequence number {batch_sequence_number} is less than the lowest allowed sequence number {lowest_allowed_sequence_number}. This is a bug, please report it.");
    }

    /// Fetch all proofs that need to be played at the start of the batch with the given sequence number.
    pub fn proofs_for_replay(
        &self,
        target_batch_sequence_number: SequenceNumber,
    ) -> Vec<PreferredProofToReplay> {
        self.sanity_check_batch_sequence_number_is_in_range(target_batch_sequence_number);

        let mut output = Vec::new();
        // Given the sequence number of a batch, we want to return all proofs with sequence numbers between the previous batch and the requested batch.
        for blob in self.proofs_and_completed_batches.values() {
            match blob {
                ReadBlob::Batch(batch) => {
                    // Since we're looking for all proofs in between two batches, we either need to return (if the batch has the sequence number we're looking for)
                    // or we need to reset our output (since the proofs we've already seen would have been handled during processing of the batch we just hit).
                    if batch.sequence_number == target_batch_sequence_number {
                        break;
                    }
                    output.retain(|p: &PreferredProofToReplay| {
                        p.sequence_number > batch.sequence_number
                    });
                }
                ReadBlob::Proof {
                    sequence_number,
                    data,
                    ..
                } => {
                    // We might have some proofs in cache that come *after* the in-progress batch
                    // If we've passed the requested batch number, we're done.
                    if *sequence_number > target_batch_sequence_number {
                        break;
                    }
                    assert_ne!(*sequence_number, target_batch_sequence_number, "A proof sequence number {sequence_number} was provided to proof_for_replay, which must have a batch sequence number. This is a bug, please report it.");
                    // It it's a proof, just push it to our current output.
                    output.push(PreferredProofToReplay {
                        sequence_number: *sequence_number,
                        data: data.clone(),
                    });
                }
            }
        }
        assert!(
            output
                .last()
                .map(|p| p.sequence_number == target_batch_sequence_number.saturating_sub(1))
                .unwrap_or(true),
            "The last proof in the list should be the one before the sequence number"
        );
        output
    }

    pub fn all_proofs_and_completed_batches_greater_than_or_equal_to(
        &self,
        sequence_number: SequenceNumber,
    ) -> Vec<ReadBlob> {
        self.proofs_and_completed_batches
            .values()
            .filter(|b| {
                // Pruning invariants say it MAY remove older blobs, but we don't know for sure.
                b.sequence_number() >= sequence_number
            })
            .cloned()
            .collect()
    }

    pub async fn insert_tx(&mut self, tx: FullyBakedTx, hash: TxHash) {
        let Some(batch) = self.in_progress_batch.as_mut() else {
            tracing::error!("No in-progress batch; this is a bug, please report it");
            exit_rollup(&self.primary_shutdown).await;
            unreachable!();
        };
        batch.txs.push(tx.clone());
        batch.tx_hashes.push(hash);
        // If there are no receivers, we don't send the tx. This is as it should be.
        self.send_event_if_necessary(DbEvent::TxAccepted(tx, hash))
            .await;
    }

    async fn send_event_if_necessary(&mut self, event: DbEvent) {
        let Some(open_stream) = &self.event_stream else {
            return;
        };

        match open_stream.try_send(event) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(event)) => {
                // If the operation would block, print a warning before blocking.
                tracing::warn!("DbEvent stream is full, accepting txs is temporarily blocked; this means that `update_state` is taking too long to catch up causing the channel to become full. Consider bumping the db event channel size.");
                let res = open_stream.send(event).await;
                // If the receiver was dropped, we don't need to send events anymore.
                tracing::info!(
                    max_capacity = open_stream.max_capacity(),
                    remaining_capacity = open_stream.capacity(),
                    "The event stream is no longer full. accepting txs is unblocked"
                );
                if res.is_err() {
                    self.event_stream = None;
                }
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                // If the receiver was dropped, we don't need to send events anymore.
                self.event_stream = None;
            }
        }
    }

    #[must_use]
    pub async fn start_batch(
        &mut self,
        visible_slot_number_after_increase: VisibleSlotNumber,
        visible_slots_to_advance: NonZero<u8>,
        sequence_number: SequenceNumber,
    ) -> BlobInternalId {
        if self.in_progress_batch.is_some() {
            tracing::error!(
                "There's already an in-progress batch; this is a bug, please report it"
            );
            exit_rollup(&self.primary_shutdown).await;
        };
        let blob_id = new_blob_id();
        self.in_progress_batch = Some(ReadBatch {
            sequence_number,
            visible_slot_number_after_increase,
            visible_slots_to_advance,
            blob_id,
            txs: vec![],
            tx_hashes: vec![],
        });

        // All proofs with sequence numbers strictly below `sequence_number` are now
        // claimed for replay by this batch and are no longer pending.
        if self
            .proofs_and_completed_batches
            .keys()
            .next_back()
            .is_none_or(|&k| k < sequence_number)
        {
            self.pending_proofs.clear();
        } else {
            self.rebuild_pending_proofs();
        }

        self.send_event_if_necessary(DbEvent::BatchStarted {
            sequence_number,
            visible_slot_number_after_increase,
            visible_slots_to_advance,
        })
        .await;
        blob_id
    }

    pub fn clean_all_batches(&mut self) {
        self.proofs_and_completed_batches.clear();
        self.in_progress_batch = None;
        self.pending_proofs.clear();
    }

    pub async fn insert_proof_blob(
        &mut self,
        blob_id: BlobInternalId,
        data: PreferredProofDataBytes,
        sequence_number: SequenceNumber,
    ) {
        if self
            .in_progress_batch
            .as_ref()
            .is_none_or(|b| sequence_number > b.sequence_number)
        {
            if let Some(payload) = extract_pending_proof_payload(&data, self.proof_dedup_key) {
                self.pending_proofs.insert(payload);
            }
        }
        self.proofs_and_completed_batches.insert(
            sequence_number,
            ReadBlob::Proof {
                blob_id,
                sequence_number,
                data: data.clone(),
            },
        );

        self.send_event_if_necessary(DbEvent::ProofBlobAccepted {
            sequence_number,
            proof_bytes: data,
        })
        .await;
    }

    pub async fn terminate_batch(&mut self) -> ReadBatch {
        let Some(in_progress_batch) = self.in_progress_batch.as_ref() else {
            tracing::error!("No in-progress batch; this is a bug, please report it");
            exit_rollup(&self.primary_shutdown).await;
            unreachable!();
        };

        let sequence_number = in_progress_batch.sequence_number;
        let Some(batch) = self.in_progress_batch.take() else {
            tracing::error!("No in-progress batch; this is a bug, please report it");
            exit_rollup(&self.primary_shutdown).await;
            unreachable!();
        };

        let batch: ReadBatch = batch.into();

        self.proofs_and_completed_batches
            .insert(sequence_number, ReadBlob::Batch(batch.clone()));

        self.send_event_if_necessary(DbEvent::BatchClosed(sequence_number))
            .await;

        // Update the metrics.
        track_in_progress_batch_size(
            self.in_progress_batch_opt()
                .map(|b| b.txs.len() as u64)
                .unwrap_or(0),
        );

        batch
    }

    pub async fn prune(&mut self, prune_up_to_including: SequenceNumber) {
        self.proofs_and_completed_batches
            .retain(|sequence_number, _| *sequence_number > prune_up_to_including);
        self.rebuild_pending_proofs();
    }

    pub fn subscribe_to_events(&mut self, sender: mpsc::Sender<DbEvent>) {
        self.event_stream = Some(sender);
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub(crate) struct BatchToStore {
    pub blob_id: BlobInternalId,
    pub sequence_number: SequenceNumber,
    pub visible_slot_number_after_increase: VisibleSlotNumber,
    pub visible_slots_to_advance: NonZero<u8>,
}

impl From<BatchToStore> for StoredBlob {
    fn from(batch: BatchToStore) -> Self {
        StoredBlob::Batch {
            blob_id: batch.blob_id,
            visible_slot_number_after_increase: batch.visible_slot_number_after_increase,
            visible_slots_to_advance: batch.visible_slots_to_advance,
        }
    }
}

/// The role of the sequencer in a distributed setup.
#[derive(Copy, Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SequencerRole {
    /// Node that does not sync with the `BatchProducer` and relies on DA for updates.
    DaOnlyReplica,
    /// Node that syncs with the `BatchProducer` via PostgreSQL.
    PgSyncReplica,
    /// Node that accepts transactions and produces batches.
    BatchProducer,
}

impl SequencerRole {
    /// True when the node will operate as any kind of replica.
    pub fn is_replica(self) -> bool {
        matches!(
            self,
            SequencerRole::PgSyncReplica | SequencerRole::DaOnlyReplica
        )
    }

    /// The write permission this role grants on the DA service.
    pub fn da_write_role(self) -> DaWriteRole {
        match self {
            SequencerRole::BatchProducer => DaWriteRole::Writer,
            SequencerRole::PgSyncReplica | SequencerRole::DaOnlyReplica => DaWriteRole::ReadOnly,
        }
    }
}

pub(crate) struct PreferredSequencerDb {
    backend: Option<Box<dyn DbBackend>>,
    primary_shutdown: PrimaryShutdownController,
}

impl PreferredSequencerDb {
    pub(crate) async fn new(
        primary_shutdown: PrimaryShutdownController,
        storage_path: &Path,
        postgres_config: &Option<PostgresConfig>,
        bind_addr: SocketAddr,
    ) -> anyhow::Result<(Self, SequencerRole)> {
        let (backend, role): (Option<Box<dyn DbBackend>>, _) = {
            if let Some(postgres_config) = &postgres_config {
                match postgres_config.node_role {
                    ConfiguredNodeRole::ReplicaNoLeaderSync => (None, SequencerRole::DaOnlyReplica),
                    ConfiguredNodeRole::Replica => (None, SequencerRole::PgSyncReplica),
                    ConfiguredNodeRole::Leader => {
                        let backend = PostgresBackend::connect(postgres_config, bind_addr).await?;
                        let _ = backend
                            .heartbeat(Some(postgres_config.leader_election))
                            .await?;

                        (Some(Box::new(backend)), SequencerRole::BatchProducer)
                    }
                    ConfiguredNodeRole::DbElected => {
                        let backend = PostgresBackend::connect(postgres_config, bind_addr).await?;
                        let maybe_leader = backend
                            .heartbeat(Some(postgres_config.leader_election))
                            .await?;

                        let is_leader = maybe_leader
                            .map(|leader| leader.node_id == postgres_config.node_id)
                            .unwrap_or(false);

                        if is_leader {
                            tracing::info!(
                                node_id = %postgres_config.node_id,
                                "DbElected node acquired leadership, running as BatchProducer"
                            );
                            (Some(Box::new(backend)), SequencerRole::BatchProducer)
                        } else {
                            tracing::info!(
                                node_id = %postgres_config.node_id,
                                "DbElected node did not acquire leadership, running as PgSyncReplica"
                            );
                            (None, SequencerRole::PgSyncReplica)
                        }
                    }
                }
            } else {
                (
                    Some(Box::new(RocksDbBackend::new(storage_path).await?)),
                    SequencerRole::BatchProducer,
                )
            }
        };
        Ok((
            Self {
                backend,
                primary_shutdown,
            },
            role,
        ))
    }

    /// Builds a database on top of an arbitrary backend, so that tests can inject failures.
    #[cfg(test)]
    pub(crate) fn with_backend(
        backend: Box<dyn DbBackend>,
        primary_shutdown: PrimaryShutdownController,
    ) -> Self {
        Self {
            backend: Some(backend),
            primary_shutdown,
        }
    }

    pub(crate) async fn initial_data(&self) -> Result<(SequenceNumber, BlobsCache)> {
        if let Some(backend) = &self.backend {
            match backend.current_data().await {
                Ok(SnapshotData {
                    completed_blobs,
                    in_progress_batch,
                }) => {
                    let completed_blobs: BTreeMap<u64, ReadBlob> = completed_blobs
                        .into_iter()
                        .map(|blob| (blob.sequence_number(), blob))
                        .collect();

                    let sequence_number_of_next_blob =
                        match (completed_blobs.keys().next_back(), &in_progress_batch) {
                            (Some(sequence_number), None) => sequence_number + 1,
                            (None, Some(batch)) => batch.sequence_number + 1,
                            (Some(sequence_number), Some(batch)) => {
                                std::cmp::max(*sequence_number, batch.sequence_number) + 1
                            }
                            (None, None) => 0,
                        };

                    Ok((
                        sequence_number_of_next_blob,
                        BlobsCache::new(
                            completed_blobs,
                            in_progress_batch,
                            self.primary_shutdown.clone(),
                        ),
                    ))
                }
                Err(DbError::Database(err)) => Err(err),
                Err(DbError::ReplicaDisallowed {
                    self_node_id,
                    operation,
                }) => {
                    tracing::error!(
                        %self_node_id,
                        %operation,
                        "The primary has become a replica. Shutting down.",
                    );
                    exit_rollup(&self.primary_shutdown).await;
                    unreachable!()
                }
            }
        } else {
            Ok((
                0, // Replicas start without sequencer DB snapshot; state sync/replica sync catches this up.
                BlobsCache::new(
                    Default::default(),
                    Option::None,
                    self.primary_shutdown.clone(),
                ),
            ))
        }
    }

    #[tracing::instrument(skip_all, level = "info")]
    pub(crate) async fn bulk_insert_txs(
        &mut self,
        txs: Vec<(FullyBakedTx, TxHash)>,
        sequence_number: SequenceNumber,
        tx_idx_within_batch: u64,
    ) -> Result<()> {
        if let Some(backend) = &mut self.backend {
            if let Err(err) = backend
                .batch_add_txs(sequence_number, tx_idx_within_batch, &txs)
                .await
            {
                return Err(self.check_replica_err(err).await);
            }
        }

        Ok(())
    }

    #[tracing::instrument(skip_all, level = "info")]
    pub(crate) async fn start_batch(
        &mut self,
        visible_slot_number_after_increase: VisibleSlotNumber,
        visible_slots_to_advance: NonZero<u8>,
        sequence_number: SequenceNumber,
        blob_id: BlobInternalId,
    ) -> Result<()> {
        if let Some(backend) = &mut self.backend {
            Self::debug_assert_in_progress_batch_is_none(
                "Cached in-progress batch state (None) didn't match backend db state",
                backend,
                &self.primary_shutdown,
            )
            .await;

            tracing::debug!(
                sequence_number,
                blob_id,
                %visible_slot_number_after_increase,
                visible_slots_to_advance,
                "Storing new rollup block"
            );

            let batch_to_store = BatchToStore {
                sequence_number,
                blob_id,
                visible_slot_number_after_increase,
                visible_slots_to_advance,
            };

            if let Err(err) = backend.begin_rollup_block(batch_to_store).await {
                return Err(self.check_replica_err(err).await);
            }
        }

        Ok(())
    }

    async fn check_replica_err(&self, err: DbError) -> anyhow::Error {
        match err {
            DbError::Database(err) => err,
            DbError::ReplicaDisallowed {
                self_node_id,
                operation,
            } => {
                tracing::error!(
                    %self_node_id,
                    %operation,
                    "The primary has become a replica. Shutting down.",
                );
                exit_rollup(&self.primary_shutdown).await;
                unreachable!()
            }
        }
    }

    #[tracing::instrument(skip_all, level = "info")]
    pub(crate) async fn insert_proof_blob(
        &mut self,
        blob_id: BlobInternalId,
        data: PreferredProofDataBytes,
        sequence_number: SequenceNumber,
    ) -> Result<()> {
        if let Some(backend) = &mut self.backend {
            if let Err(err) = backend.add_proof_blob(sequence_number, blob_id, data).await {
                return Err(self.check_replica_err(err).await);
            };
        }

        Ok(())
    }

    #[tracing::instrument(skip_all, level = "info")]
    pub(crate) async fn terminate_batch(&mut self, batch: BatchToStore) -> Result<()> {
        if let Some(backend) = &mut self.backend {
            if let Err(err) = backend.end_rollup_block(batch).await {
                return Err(self.check_replica_err(err).await);
            };
            Self::debug_assert_in_progress_batch_is_none(
                "Backend didn't remove in-progress batch from database when ending rollup block",
                backend,
                &self.primary_shutdown,
            )
            .await;
        }

        Ok(())
    }

    #[tracing::instrument(skip_all, level = "info")]
    pub(super) async fn prune_db(&mut self, prune_up_to_including: SequenceNumber) -> Result<()> {
        if let Some(backend) = &mut self.backend {
            if let Some(prune_up_to_including) = prune_up_to_including.checked_sub(PRUNING_LAG) {
                if let Err(err) = backend.prune(prune_up_to_including).await {
                    return Err(self.check_replica_err(err).await);
                }
            }
        }
        Ok(())
    }

    async fn debug_assert_in_progress_batch_is_none(
        msg: &str,
        backend: &mut Box<dyn DbBackend>,
        primary_shutdown: &PrimaryShutdownController,
    ) {
        if cfg!(debug_assertions) {
            match backend.read_in_progress_batch().await {
                Ok(_) => {}
                other => {
                    tracing::error!("{msg}: {other:?}");
                    exit_rollup(primary_shutdown).await;
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub enum StoredBlob {
    Batch {
        blob_id: BlobInternalId,
        visible_slot_number_after_increase: VisibleSlotNumber,
        visible_slots_to_advance: NonZero<u8>,
    },
    Proof {
        blob_id: BlobInternalId,
        data: Arc<[u8]>,
    },
}

pub(crate) fn latest_finalized_sequence_number<S, Rt>(
    latest_state_info: &StateUpdateInfo<S::Storage>,
    runtime: &mut Rt,
) -> Option<SequenceNumber>
where
    S: Spec,
    Rt: Runtime<S>,
{
    let mut checkpoint = StateCheckpoint::new(latest_state_info.storage.clone(), &runtime.kernel());
    let mut state = KernelStateAccessor::from_checkpoint(&runtime.kernel(), &mut checkpoint);
    state.read_from_storage_at_slot_number(latest_state_info.latest_finalized_slot_number);

    runtime
        .kernel()
        .next_sequence_number(&mut state)
        .checked_sub(1)
}

#[cfg(test)]
mod tests {
    use std::num::NonZero;
    use std::sync::Arc;

    use sov_blob_sender::new_blob_id;
    use sov_modules_api::VisibleSlotNumber;
    use sov_shutdown::PrimaryShutdownController;
    use tempfile::TempDir;

    use super::*;
    use crate::preferred::preferred_blob_sender::proof_bytes;

    #[tokio::test(flavor = "multi_thread")]
    async fn pending_proofs_dedup_across_batch_lifecycle_and_restart() {
        let dir = TempDir::new().unwrap();
        let shutdown = PrimaryShutdownController::new();

        let proof_a = b"serialized-proof-a";
        let proof_b = b"serialized-proof-b";

        // 1. Insert proof_a into BlobsCache and persist it to RocksDB.
        {
            let mut backend = RocksDbBackend::new(dir.path()).await.unwrap();
            let mut cache = BlobsCache::new(Default::default(), None, shutdown.clone());

            assert!(!cache.has_pending_proof(proof_a));
            let blob_id = new_blob_id();
            let encoded_a = proof_bytes(proof_a, 0).unwrap();
            cache.insert_proof_blob(blob_id, encoded_a.clone(), 0).await;
            backend.add_proof_blob(0, blob_id, encoded_a).await.unwrap();

            assert!(cache.has_pending_proof(proof_a));
            assert!(!cache.has_pending_proof(proof_b));
            assert_eq!(cache.proofs_for_replay(1).len(), 1);
        }

        // 2. Simulate a sequencer restart: reopen RocksDB and rebuild BlobsCache via initial_data().
        {
            let backend = RocksDbBackend::new(dir.path()).await.unwrap();
            let db = PreferredSequencerDb::with_backend(Box::new(backend), shutdown.clone());
            let (next_seq, mut cache) = db.initial_data().await.unwrap();

            assert_eq!(next_seq, 1);
            assert!(
                cache.has_pending_proof(proof_a),
                "pending proof must still be tracked after restart"
            );
            assert!(!cache.has_pending_proof(proof_b));
            assert_eq!(cache.proofs_for_replay(next_seq).len(), 1);

            // Start batch at seq 1 — proof_a is now claimed by this batch and no longer pending.
            let batch_blob_id = cache
                .start_batch(
                    VisibleSlotNumber::new_dangerous(1),
                    NonZero::new(1).unwrap(),
                    next_seq,
                )
                .await;
            assert!(
                !cache.has_pending_proof(proof_a),
                "proof claimed by started batch must no longer be pending"
            );

            // Proof_b arrives while batch 1 is in progress (seq 2).
            let proof_b_blob_id = new_blob_id();
            let encoded_b = proof_bytes(proof_b, 2).unwrap();
            cache
                .insert_proof_blob(proof_b_blob_id, encoded_b.clone(), 2)
                .await;
            assert!(cache.has_pending_proof(proof_b));

            // Close batch 1: proof_b (seq 2 > 1) must stay pending for the next batch.
            let _closed = cache.terminate_batch().await;
            assert!(cache.has_pending_proof(proof_b));
            assert!(!cache.has_pending_proof(proof_a));
            assert_eq!(cache.proofs_for_replay(3).len(), 1);

            // Persist batch 1 and proof_b to RocksDB so we can test restart after a closed batch.
            drop(db);
            let mut backend = RocksDbBackend::new(dir.path()).await.unwrap();
            let batch_to_store = BatchToStore {
                blob_id: batch_blob_id,
                sequence_number: 1,
                visible_slot_number_after_increase: VisibleSlotNumber::new_dangerous(1),
                visible_slots_to_advance: NonZero::new(1).unwrap(),
            };
            backend.begin_rollup_block(batch_to_store).await.unwrap();
            backend.end_rollup_block(batch_to_store).await.unwrap();
            backend
                .add_proof_blob(2, proof_b_blob_id, encoded_b)
                .await
                .unwrap();
        }

        // 3. Restart again: proof_a was before batch 1 (not pending), proof_b is after batch 1 (pending).
        {
            let backend = RocksDbBackend::new(dir.path()).await.unwrap();
            let db = PreferredSequencerDb::with_backend(Box::new(backend), shutdown.clone());
            let (next_seq, cache) = db.initial_data().await.unwrap();

            assert_eq!(next_seq, 3);
            assert!(
                !cache.has_pending_proof(proof_a),
                "already-replayed proof before last batch must not be pending"
            );
            assert!(
                cache.has_pending_proof(proof_b),
                "proof after last completed batch must be pending after restart"
            );
            let replay = cache.proofs_for_replay(next_seq);
            assert_eq!(replay.len(), 1);
            assert_eq!(replay[0].sequence_number, 2);
        }
    }

    #[tokio::test]
    async fn pending_proofs_cleared_on_prune_and_clean_all_batches() {
        let shutdown = PrimaryShutdownController::new();
        let mut cache = BlobsCache::new(Default::default(), None, shutdown);

        let proof_a = b"proof-a";
        let proof_b = b"proof-b";
        cache
            .insert_proof_blob(new_blob_id(), proof_bytes(proof_a, 0).unwrap(), 0)
            .await;
        cache
            .insert_proof_blob(new_blob_id(), proof_bytes(proof_b, 1).unwrap(), 1)
            .await;
        assert!(cache.has_pending_proof(proof_a));
        assert!(cache.has_pending_proof(proof_b));

        cache.prune(0).await;
        assert!(!cache.has_pending_proof(proof_a));
        assert!(cache.has_pending_proof(proof_b));

        cache.clean_all_batches();
        assert!(!cache.has_pending_proof(proof_b));
    }

    #[tokio::test]
    async fn pending_proofs_tolerates_non_borsh_payload() {
        let shutdown = PrimaryShutdownController::new();
        let mut cache = BlobsCache::new(Default::default(), None, shutdown);

        let raw = PreferredProofDataBytes(Arc::new(*b"raw_non_borsh_bytes"));
        cache.insert_proof_blob(new_blob_id(), raw, 0).await;
        assert!(!cache.has_pending_proof(b"raw_non_borsh_bytes"));
    }

    #[tokio::test]
    async fn pending_proofs_dedup_attestations_with_different_bonding_proofs() {
        use sov_modules_api::transaction::{PriorityFeeBips, TxDetails};
        use sov_rollup_interface::common::SlotNumber;
        use sov_rollup_interface::optimistic::{Attestation, ProofOfBond, SerializedAttestation};
        use sov_state::namespaces::ProvableNamespace;
        use sov_state::storage::{SlotKey, SlotValue};

        type S = sov_test_utils::TestSpec;
        type TestSlotHash = <<S as Spec>::Da as DaSpec>::SlotHash;
        type TestStateRoot = <<S as Spec>::Storage as Storage>::Root;
        type TestBondProof = StorageProof<<<S as Spec>::Storage as Storage>::Proof>;
        type TestAttestation = Attestation<TestSlotHash, TestStateRoot, TestBondProof>;

        let make_attestation_payload = |slot: u64, post_root_byte: u8, bond_proof_bytes: &[u8]| {
            let attestation: TestAttestation = Attestation {
                initial_state_root: BorshDeserialize::try_from_slice(&[0u8; 64]).unwrap(),
                slot_hash: BorshDeserialize::try_from_slice(&[0u8; 32]).unwrap(),
                post_state_root: BorshDeserialize::try_from_slice(&[post_root_byte; 64]).unwrap(),
                proof_of_bond: ProofOfBond {
                    claimed_slot_number: SlotNumber::new(slot),
                    proof: StorageProof {
                        key: SlotKey::from_slice(b"bond-key"),
                        value: Some(SlotValue::from(bond_proof_bytes.to_vec())),
                        proof: BorshDeserialize::try_from_slice(&[0u8; 8]).unwrap(),
                        namespace: ProvableNamespace::User,
                    },
                },
            };
            let serialized = SerializedAttestation::from_attestation(&attestation).unwrap();
            let with_details = SerializeProofWithDetails::<S> {
                proof: ProofType::OptimisticProofAttestation(serialized),
                details: TxDetails {
                    max_priority_fee_bips: PriorityFeeBips::ZERO,
                    max_fee: sov_modules_api::Amount::from(100u64),
                    gas_limit: None,
                    chain_hash_fragment: 0,
                },
            };
            borsh::to_vec(&with_details).unwrap()
        };

        let att_slot1_bond_v1 = make_attestation_payload(1, 0xAA, b"merkle-proof-at-root-1");
        let att_slot1_bond_v2 = make_attestation_payload(1, 0xAA, b"merkle-proof-at-root-2-longer");
        let att_slot2 = make_attestation_payload(2, 0xAA, b"merkle-proof-at-root-1");
        let att_slot1_diff_root = make_attestation_payload(1, 0xBB, b"merkle-proof-at-root-1");

        // Sanity: the two slot-1 attestations have different raw bytes.
        assert_ne!(att_slot1_bond_v1, att_slot1_bond_v2);

        let shutdown = PrimaryShutdownController::new();
        let mut cache = BlobsCache::new(Default::default(), None, shutdown);
        cache.set_proof_dedup_key(proof_dedup_key::<S>);

        cache
            .insert_proof_blob(
                new_blob_id(),
                proof_bytes(&att_slot1_bond_v1, 0).unwrap(),
                0,
            )
            .await;

        assert!(
            cache.has_pending_proof(&att_slot1_bond_v1),
            "exact same attestation must be detected as pending"
        );
        assert!(
            cache.has_pending_proof(&att_slot1_bond_v2),
            "same attestation with a newer bonding Merkle proof must be deduplicated"
        );
        assert!(
            !cache.has_pending_proof(&att_slot2),
            "attestation for a different slot must not be deduplicated"
        );
        assert!(
            !cache.has_pending_proof(&att_slot1_diff_root),
            "attestation with a different post_state_root must not be deduplicated"
        );
    }
}
