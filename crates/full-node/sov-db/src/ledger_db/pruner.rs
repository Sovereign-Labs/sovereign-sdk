//! Deletes ledger history older than a slot cutoff.

use std::sync::Arc;

use rockbound::cache::delta_reader::DeltaReader;
use rockbound::{SchemaBatch, DB};
use sov_rollup_interface::common::SlotNumber;
use sov_rollup_interface::node::ledger_api::LedgerFloor;
use sov_rollup_interface::stf::EventKey;

use crate::schema::tables::{
    BatchByHash, BatchByNumber, EventByKey, EventByNumber, EventCountByKey, LedgerPruningFloor,
    SlotByHash, SlotByNumber, TxByNumber,
};
use crate::schema::types::{
    BatchNumber, EventKeyNumber, EventNumber, LedgerPruningFloorSingleton, StoredLedgerFloor,
    TxNumber,
};

use super::LedgerDb;

/// What one prune pass deleted. The counts are for logging and metrics; `more_to_prune` is
/// what the caller loops on.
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
    /// Drives the caller's drain loop rather than reporting anything.
    pub more_to_prune: bool,
}

impl LedgerDb {
    /// The oldest slot still present, or `None` if nothing has been pruned.
    pub fn pruned_up_to(db: &DB) -> anyhow::Result<Option<SlotNumber>> {
        Ok(db
            .get::<LedgerPruningFloor>(&LedgerPruningFloorSingleton)?
            .map(|floor| floor.slot))
    }

    /// The oldest slot, batch, transaction and event still held. One read: the floor is
    /// recorded by the pass that pruned to it, not re-derived from rows that pass deleted.
    pub fn ledger_floor(reader: &DeltaReader) -> anyhow::Result<Option<LedgerFloor>> {
        Ok(reader
            .get::<LedgerPruningFloor>(&LedgerPruningFloorSingleton)?
            .map(|floor| LedgerFloor {
                slot: floor.slot.get(),
                batch: floor.batch.0,
                tx: floor.tx.0,
                event: floor.event.0,
            }))
    }

    /// The slot `lag` behind the ledger's own head, or `None` while the ledger holds fewer
    /// slots than that.
    ///
    /// The head has to come from the ledger. The height a node finalizes at is a DA block
    /// height, and the two differ by `genesis_da_height` - millions of blocks on a real DA
    /// layer, which would put the cutoff permanently above the head and leave retention with
    /// no effect at all.
    pub fn cutoff_behind_head(db: Arc<DB>, lag: u64) -> anyhow::Result<Option<SlotNumber>> {
        let reader = DeltaReader::new(db, Vec::new());
        let Some((head, _)) = reader.get_largest::<SlotByNumber>()? else {
            return Ok(None);
        };
        Ok(head.get().checked_sub(lag).map(SlotNumber::new))
    }

    /// Deletes slots, batches, transactions and events below `cutoff`, at most `max_slots`
    /// slots per call. Resumes from the recorded floor, so a caller drains a backlog by
    /// re-invoking while `more_to_prune` is set.
    ///
    /// The node does not take this path: it runs [`Self::collect_prune_batch`] on a background
    /// thread and writes the result itself, to keep the reads off `finalize`.
    ///
    /// Bounding the pass bounds the write batch. The number-indexed tables go in a handful of
    /// range deletes however wide the range, but the hash-indexed slot and batch rows are one
    /// delete each.
    ///
    /// `TxByHash` is deliberately left behind: it is keyed by hash, so there is no range to
    /// delete and clearing it would mean reading every pruned transaction. It therefore names
    /// inclusions that no longer exist, which is why `get_tx_by_hash` walks all of a hash's
    /// numbers rather than trusting the first. `EventCountByKey` is likewise left alone,
    /// making those counts lifetime totals rather than a count of stored rows.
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

        // Where the last pass stopped, which is exactly what it deleted up to. Falling back
        // to the oldest slot still present only covers the first pass ever: afterwards the
        // rows this would read are the ones earlier passes removed, and the batch, tx and
        // event ends in particular are no longer derivable from them.
        let from = match reader.get::<LedgerPruningFloor>(&LedgerPruningFloorSingleton)? {
            Some(floor) => floor,
            None => {
                let Some((oldest, _)) = reader.get_smallest::<SlotByNumber>()? else {
                    return Ok((SchemaBatch::new(), LedgerPruneStats::default()));
                };
                let Some(from) = Self::resolve_cutoffs(&reader, oldest)? else {
                    return Ok((SchemaBatch::new(), LedgerPruneStats::default()));
                };
                from
            }
        };
        if cutoff <= from.slot {
            return Ok((SchemaBatch::new(), LedgerPruneStats::default()));
        }
        let target = cutoff.min(SlotNumber::new(from.slot.get().saturating_add(max_slots)));

        let Some(to) = Self::resolve_cutoffs(&reader, target)? else {
            return Ok((SchemaBatch::new(), LedgerPruneStats::default()));
        };
        // `resolve_cutoffs` walks a slot down to its first batch, transaction and event, and
        // a slot that carries none of them borrows the end of the last row that exists. Once
        // those rows are themselves pruned that lookup reads zero, so a floor is only ever
        // raised, never lowered.
        let to = StoredLedgerFloor {
            slot: to.slot.max(from.slot),
            batch: to.batch.max(from.batch),
            tx: to.tx.max(from.tx),
            event: to.event.max(from.event),
        };

        let mut batch = SchemaBatch::new();

        // Hash-indexed secondary rows have no range to delete, so they are visited per row.
        // This is what `max_slots` bounds. Point reads rather than one range scan on purpose:
        // `DeltaReader` only offers `collect_in_range`, which would hold every row in the
        // range at once, and these reads are off the finalize path anyway.
        //
        // Each holds one number per hash and the last write wins, so a hash that a retained
        // row also carries now names that row rather than the pruned one. Deleting it blind
        // would drop the lookup for history that is still here, so the mapping is only
        // removed while it still points into the range being deleted.
        for slot_number in from.slot.get()..to.slot.get() {
            let slot_number = SlotNumber::new(slot_number);
            let Some(slot) = reader.get::<SlotByNumber>(&slot_number)? else {
                continue;
            };
            if reader
                .get::<SlotByHash>(&slot.hash)?
                .is_some_and(|mapped| mapped < to.slot)
            {
                batch.delete::<SlotByHash>(&slot.hash)?;
            }
        }
        for batch_number in from.batch.0..to.batch.0 {
            let batch_number = BatchNumber(batch_number);
            let Some(stored) = reader.get::<BatchByNumber>(&batch_number)? else {
                continue;
            };
            if reader
                .get::<BatchByHash>(&stored.hash)?
                .is_some_and(|mapped| mapped < to.batch)
            {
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

        batch.put::<LedgerPruningFloor>(&LedgerPruningFloorSingleton, &to)?;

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
        from: &StoredLedgerFloor,
        to: &StoredLedgerFloor,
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
        reader.collect_in_range::<EventCountByKey, EventKey>(super::event_key_range(&max_key))
    }

    /// Walks a slot down to the first batch, transaction and event that belong to it. Each
    /// cutoff is exclusive: everything strictly below it belongs to an earlier slot.
    ///
    /// A slot need not carry batches, and the first batch of a retained slot may not have been
    /// written yet, so each level falls back to the end of the last row that does exist.
    pub(crate) fn resolve_cutoffs(
        reader: &DeltaReader,
        slot_number: SlotNumber,
    ) -> anyhow::Result<Option<StoredLedgerFloor>> {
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

        Ok(Some(StoredLedgerFloor {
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
