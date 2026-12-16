//! Deletes ledger history older than a slot cutoff.

use std::sync::Arc;

use rockbound::cache::delta_reader::DeltaReader;
use rockbound::{SchemaBatch, DB};
use sov_rollup_interface::common::SlotNumber;
use sov_rollup_interface::node::ledger_api::LedgerFloor;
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
pub(crate) struct Cutoffs {
    pub(crate) slot: SlotNumber,
    pub(crate) batch: BatchNumber,
    pub(crate) tx: TxNumber,
    pub(crate) event: EventNumber,
}

impl LedgerDb {
    /// The oldest slot still present, or `None` if nothing has been pruned.
    pub fn pruned_up_to(db: &DB) -> anyhow::Result<Option<SlotNumber>> {
        db.get::<crate::schema::tables::StfInfoMetadata>(&LEDGER_PRUNED_UP_TO_ID)
    }

    /// The oldest slot, batch, transaction and event still held, resolved from the recorded
    /// floor. `None` until history has been pruned.
    pub fn ledger_floor(reader: &DeltaReader) -> anyhow::Result<Option<LedgerFloor>> {
        let Some(slot) =
            reader.get::<crate::schema::tables::StfInfoMetadata>(&LEDGER_PRUNED_UP_TO_ID)?
        else {
            return Ok(None);
        };
        Ok(Self::resolve_cutoffs(reader, slot)?.map(|c| LedgerFloor {
            slot: c.slot.get(),
            batch: c.batch.0,
            tx: c.tx.0,
            event: c.event.0,
        }))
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
        retain_event_keys: &[EventKey],
    ) -> anyhow::Result<LedgerPruneStats> {
        let (batch, stats) =
            Self::collect_prune_batch(db.clone(), cutoff, max_slots, retain_event_keys)?;
        db.write_schemas(&batch)?;
        Ok(stats)
    }

    /// The read-only half of [`Self::prune_up_to`]: gathers the deletes without applying them,
    /// so a caller can do the reads away from a latency-sensitive thread and write the batch
    /// itself. An empty batch means there was nothing to prune.
    ///
    /// Events under a key in `retain_event_keys` are left in place, along with their
    /// `EventByKey` index rows; everything else in range goes, their transactions included.
    pub fn collect_prune_batch(
        db: Arc<DB>,
        cutoff: SlotNumber,
        max_slots: u64,
        retain_event_keys: &[EventKey],
    ) -> anyhow::Result<(SchemaBatch, LedgerPruneStats)> {
        anyhow::ensure!(max_slots > 0, "max_slots must be at least 1");
        let reader = DeltaReader::new(db, Vec::new());

        let Some((oldest, _)) = reader.get_smallest::<SlotByNumber>()? else {
            return Ok((SchemaBatch::new(), LedgerPruneStats::default()));
        };
        if cutoff <= oldest {
            return Ok((SchemaBatch::new(), LedgerPruneStats::default()));
        }
        let target = cutoff.min(SlotNumber::new(oldest.get().saturating_add(max_slots)));

        let (Some(from), Some(to)) = (
            Self::resolve_cutoffs(&reader, oldest)?,
            Self::resolve_cutoffs(&reader, target)?,
        ) else {
            return Ok((SchemaBatch::new(), LedgerPruneStats::default()));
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

        // `EventByNumber` is numbered across every key at once, so a retained key's events sit
        // scattered through the range rather than at one end of it. Delete the gaps between
        // them instead of the whole span.
        let retained = Self::retained_event_numbers(&reader, retain_event_keys, &from, &to)?;
        let mut gap_start = from.event;
        for kept in &retained {
            if *kept > gap_start {
                batch.delete_range::<EventByNumber>(&gap_start, kept)?;
            }
            gap_start = EventNumber(kept.0.saturating_add(1));
        }
        if gap_start < to.event {
            batch.delete_range::<EventByNumber>(&gap_start, &to.event)?;
        }

        // `EventByKey` is `(EventKey, TxNumber, EventNumber)`, so one exact key is a
        // contiguous range. `EventCountByKey` holds the key set, which is small - a row per
        // event variant, not per event - so the whole index is cleared without a scan.
        for (event_key, _) in Self::all_event_keys(&reader)? {
            if retain_event_keys.contains(&event_key) {
                continue;
            }
            batch.delete_range::<EventByKey>(
                &(event_key.clone(), from.tx, EventNumber(0)),
                &(event_key, to.tx, EventNumber(0)),
            )?;
        }

        batch.put::<crate::schema::tables::StfInfoMetadata>(&LEDGER_PRUNED_UP_TO_ID, &to.slot)?;

        let stats = LedgerPruneStats {
            slots: to.slot.get() - from.slot.get(),
            batches: to.batch.0 - from.batch.0,
            transactions: to.tx.0 - from.tx.0,
            events: (to.event.0 - from.event.0).saturating_sub(retained.len() as u64),
            more_to_prune: to.slot < cutoff,
        };
        Ok((batch, stats))
    }

    /// Event numbers in `[from.event, to.event)` belonging to a retained key, ascending.
    ///
    /// Scanned through `EventByKey`, which is ordered by key first, so this costs one range
    /// read per retained key rather than a walk of the events being pruned.
    fn retained_event_numbers(
        reader: &DeltaReader,
        retain_event_keys: &[EventKey],
        from: &Cutoffs,
        to: &Cutoffs,
    ) -> anyhow::Result<Vec<EventNumber>> {
        let mut numbers = Vec::new();
        for key in retain_event_keys {
            let rows = reader.collect_in_range::<EventByKey, (EventKey, TxNumber, EventNumber)>(
                (key.clone(), from.tx, EventNumber(0))..(key.clone(), to.tx, EventNumber(0)),
            )?;
            numbers.extend(
                rows.into_iter()
                    .map(|((_, _, event), ())| event)
                    .filter(|event| *event >= from.event && *event < to.event),
            );
        }
        numbers.sort_unstable();
        Ok(numbers)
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

    /// Walks a slot down to the first batch, transaction and event that belong to it. Each
    /// cutoff is exclusive: everything strictly below it belongs to an earlier slot.
    ///
    /// A slot need not carry batches, and the first batch of a retained slot may not have been
    /// written yet, so each level falls back to the end of the last row that does exist.
    pub(crate) fn resolve_cutoffs(
        reader: &DeltaReader,
        slot_number: SlotNumber,
    ) -> anyhow::Result<Option<Cutoffs>> {
        let Some(slot) = reader.get::<SlotByNumber>(&slot_number)? else {
            return Ok(None);
        };
        let batch = slot.batches.start;

        let tx = match reader.get::<BatchByNumber>(&batch)? {
            Some(first) => first.txs.start,
            None => match batch.0.checked_sub(1) {
                Some(prev) => reader
                    .get::<BatchByNumber>(&BatchNumber(prev))?
                    .map(|b| b.txs.end)
                    .unwrap_or(TxNumber(0)),
                None => TxNumber(0),
            },
        };

        let event = match reader.get::<TxByNumber>(&tx)? {
            Some(first) => first.events.start,
            None => match tx.0.checked_sub(1) {
                Some(prev) => reader
                    .get::<TxByNumber>(&TxNumber(prev))?
                    .map(|t| t.events.end)
                    .unwrap_or(EventNumber(0)),
                None => EventNumber(0),
            },
        };

        Ok(Some(Cutoffs {
            slot: slot_number,
            batch,
            tx,
            event,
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
