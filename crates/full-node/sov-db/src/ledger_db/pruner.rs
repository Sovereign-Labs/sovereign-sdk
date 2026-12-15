//! Deletes ledger history older than a slot cutoff.

use std::sync::Arc;

use rockbound::cache::delta_reader::DeltaReader;
use rockbound::{SchemaBatch, DB};
use sov_rollup_interface::common::SlotNumber;
use sov_rollup_interface::stf::EventKey;

use crate::schema::tables::{
    BatchByHash, BatchByNumber, EventByKey, EventByNumber, EventCountByKey, SlotByHash,
    SlotByNumber, TxByNumber,
};
use crate::schema::types::{BatchNumber, EventKeyNumber, EventNumber, TxNumber};

use super::{LedgerDb, LEDGER_PRUNED_UP_TO_ID};

/// What one prune pass deleted, for logging and metrics.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LedgerPruneStats {
    /// Slots removed.
    pub slots: u64,
    /// Batches removed.
    pub batches: u64,
    /// Transactions removed.
    pub transactions: u64,
    /// Events removed.
    pub events: u64,
    /// The pass stopped at `max_slots` rather than reaching the cutoff, so another is due.
    pub more_to_prune: bool,
}

/// The number-indexed cutoffs implied by a slot cutoff: the first entry of each kind that
/// belongs to a retained slot.
struct Cutoffs {
    slot: SlotNumber,
    batch: BatchNumber,
    tx: TxNumber,
    event: EventNumber,
}

impl LedgerDb {
    /// The oldest slot still present, or `None` if nothing has been pruned.
    pub fn pruned_up_to(db: &DB) -> anyhow::Result<Option<SlotNumber>> {
        db.get::<crate::schema::tables::StfInfoMetadata>(&LEDGER_PRUNED_UP_TO_ID)
    }

    /// Deletes slots, batches, transactions and events below `cutoff`, at most `max_slots`
    /// slots per call. Resumes from the recorded floor, so a caller drains a backlog by
    /// re-invoking while `more_to_prune` is set.
    ///
    /// Bounding the pass bounds the write batch. The number-indexed tables go in a handful of
    /// range deletes however wide the range, but the hash-indexed slot and batch rows are one
    /// delete each, and a mainnet-sized ledger holds millions of them.
    ///
    /// `TxByHash` is deliberately left behind: it is keyed by hash, so there is no range to
    /// delete and clearing it would mean reading every pruned transaction. A lookup for a
    /// pruned hash resolves to a transaction number whose row is gone, which the API reports
    /// as not found. `EventCountByKey` is likewise left alone, making those counts lifetime
    /// totals rather than a count of stored rows.
    pub fn prune_up_to(
        db: Arc<DB>,
        cutoff: SlotNumber,
        max_slots: u64,
    ) -> anyhow::Result<LedgerPruneStats> {
        anyhow::ensure!(max_slots > 0, "max_slots must be at least 1");
        let reader = DeltaReader::new(db.clone(), Vec::new());

        let Some((oldest, _)) = reader.get_smallest::<SlotByNumber>()? else {
            return Ok(LedgerPruneStats::default());
        };
        if cutoff <= oldest {
            return Ok(LedgerPruneStats::default());
        }
        let target = cutoff.min(SlotNumber::new(oldest.get().saturating_add(max_slots)));

        let (Some(from), Some(to)) = (
            Self::resolve_cutoffs(&reader, oldest)?,
            Self::resolve_cutoffs(&reader, target)?,
        ) else {
            return Ok(LedgerPruneStats::default());
        };

        let mut batch = SchemaBatch::new();

        // Hash-indexed secondary rows have no range to delete, so they are visited per row.
        // This is what `max_slots` bounds.
        for slot_number in from.slot.get()..to.slot.get() {
            let slot_number = SlotNumber::new(slot_number);
            if let Some(slot) = reader.get::<SlotByNumber>(&slot_number)? {
                batch.delete::<SlotByHash>(&slot.hash)?;
            }
        }
        for batch_number in from.batch.0..to.batch.0 {
            let batch_number = BatchNumber(batch_number);
            if let Some(stored) = reader.get::<BatchByNumber>(&batch_number)? {
                batch.delete::<BatchByHash>(&stored.hash)?;
            }
        }

        batch.delete_range::<SlotByNumber>(&from.slot, &to.slot)?;
        batch.delete_range::<BatchByNumber>(&from.batch, &to.batch)?;
        batch.delete_range::<TxByNumber>(&from.tx, &to.tx)?;
        batch.delete_range::<EventByNumber>(&from.event, &to.event)?;

        // `EventByKey` is `(EventKey, TxNumber, EventNumber)`, so one exact key is a
        // contiguous range. `EventCountByKey` holds the key set, which is small - a row per
        // event variant, not per event - so the whole index is cleared without a scan.
        for (event_key, _) in Self::all_event_keys(&reader)? {
            batch.delete_range::<EventByKey>(
                &(event_key.clone(), from.tx, EventNumber(0)),
                &(event_key, to.tx, EventNumber(0)),
            )?;
        }

        batch.put::<crate::schema::tables::StfInfoMetadata>(&LEDGER_PRUNED_UP_TO_ID, &to.slot)?;
        db.write_schemas(&batch)?;

        Ok(LedgerPruneStats {
            slots: to.slot.get() - from.slot.get(),
            batches: to.batch.0 - from.batch.0,
            transactions: to.tx.0 - from.tx.0,
            events: to.event.0 - from.event.0,
            more_to_prune: to.slot < cutoff,
        })
    }

    /// Every event key the ledger has ever seen. `EventCountByKey` holds one row per event
    /// variant, so this is a short list even on a large ledger.
    fn all_event_keys(reader: &DeltaReader) -> anyhow::Result<Vec<(EventKey, EventKeyNumber)>> {
        let Some((max_key, _)) = reader.get_largest::<EventCountByKey>()? else {
            return Ok(Vec::new());
        };
        // `collect_in_range`'s upper bound is exclusive, so step past the largest key.
        let mut upper = max_key.inner().clone();
        upper.push(0x00);
        reader.collect_in_range::<EventCountByKey, EventKey>(
            EventKey::new(&[])..EventKey::new(&upper),
        )
    }

    /// Walks the first retained slot down to the first event it contains. Each cutoff is
    /// exclusive: everything strictly below it is removable.
    fn resolve_cutoffs(
        reader: &DeltaReader,
        cutoff: SlotNumber,
    ) -> anyhow::Result<Option<Cutoffs>> {
        let Some(slot) = reader.get::<SlotByNumber>(&cutoff)? else {
            return Ok(None);
        };
        let batch_cutoff = slot.batches.start;
        let Some(first_batch) = reader.get::<BatchByNumber>(&batch_cutoff)? else {
            return Ok(None);
        };
        let tx_cutoff = first_batch.txs.start;
        let Some(first_tx) = reader.get::<TxByNumber>(&tx_cutoff)? else {
            return Ok(None);
        };
        Ok(Some(Cutoffs {
            slot: cutoff,
            batch: batch_cutoff,
            tx: tx_cutoff,
            event: first_tx.events.start,
        }))
    }

    /// Compacts the column families `prune_up_to` deletes from, so the tombstones are
    /// dropped and the space returned. Heavy, and worth running only after a prune.
    pub fn compact_pruned_cfs(db: &DB) -> anyhow::Result<()> {
        db.trigger_compaction::<EventByNumber>()?;
        db.trigger_compaction::<TxByNumber>()?;
        db.trigger_compaction::<EventByKey>()?;
        db.trigger_compaction::<SlotByNumber>()?;
        db.trigger_compaction::<SlotByHash>()?;
        db.trigger_compaction::<BatchByNumber>()?;
        db.trigger_compaction::<BatchByHash>()?;
        Ok(())
    }
}
