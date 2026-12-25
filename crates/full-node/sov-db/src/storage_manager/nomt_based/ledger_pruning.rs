use std::sync::Arc;
use std::thread::JoinHandle;

use anyhow::Context;
use rockbound::{SchemaBatch, DB};
use sov_rollup_interface::stf::EventKey;

use super::groups::DbGroup;
use crate::config::LedgerPrunerConfig;
use crate::ledger_db::pruner::LedgerPruneStats;
use crate::ledger_db::LedgerDb;

/// Never prune right behind the tip, however small `slots_to_keep` is.
///
/// The preferred sequencer backfills from the ledger for whatever its cache does not hold, so
/// `get_next_chunk` and `list_events` read the slots immediately behind the head; deleting
/// those out from under them turns an ordinary read into a pruned-history error. The
/// sequencer's own store keeps a margin behind its tip for the same reason, though
/// `PRUNING_LAG` there counts sequence numbers in that store rather than ledger slots.
pub(super) const MIN_PRUNING_LAG: u64 = 10;

type CollectJob = JoinHandle<anyhow::Result<(SchemaBatch, LedgerPruneStats)>>;

/// Drives ledger pruning from `finalize`.
///
/// The `in_flight` / `last_finish_at_height` pacing mirrors `PruningController`, which does
/// the same job for state pruning; the two have to stay in step. This one additionally tracks
/// compaction and whether the last pass left work behind.
///
/// The reads happen on a background thread and only the batch write lands on the finalize
/// path, so a cold ledger slows pruning down rather than block production. Compaction, which
/// is far heavier, runs on its own thread too.
pub(crate) struct LedgerPruningController {
    config: LedgerPrunerConfig,
    /// `retain_event_keys` in the form the pruner wants, built once rather than per pass.
    retain: Arc<[EventKey]>,
    /// Reads in progress; its batch is written on a later finalize.
    in_flight: Option<CollectJob>,
    /// A compaction started after a catch-up, joined opportunistically for its result.
    compaction: Option<JoinHandle<anyhow::Result<()>>>,
    /// Height at which a pass last caught up with the cutoff. While behind, passes are started
    /// on every finalize rather than waiting out `block_interval`, so a backlog drains promptly.
    last_finish_at_height: Option<u64>,
    /// Whether the previous pass left work behind, so the catch-up is compacted once.
    was_behind: bool,
}

impl LedgerPruningController {
    pub(crate) fn new(config: LedgerPrunerConfig) -> Self {
        let retain = match &config {
            LedgerPrunerConfig::Periodic {
                retain_event_keys, ..
            } => retain_event_keys
                .iter()
                .map(|key| EventKey::new(key.as_bytes()))
                .collect(),
            LedgerPrunerConfig::Off => Arc::from([]),
        };
        Self {
            config,
            retain,
            in_flight: None,
            compaction: None,
            last_finish_at_height: None,
            was_behind: false,
        }
    }

    pub(crate) fn on_finalize<H, K>(
        &mut self,
        db: &DbGroup<H, K>,
        height: u64,
    ) -> anyhow::Result<()>
    where
        H: digest::Digest<OutputSize = digest::typenum::U32> + Send + Sync,
        K: Eq + std::hash::Hash + Clone + std::fmt::Debug,
    {
        let LedgerPrunerConfig::Periodic {
            block_interval,
            slots_to_keep,
            max_slots_per_pass,
            ..
        } = self.config
        else {
            return Ok(());
        };
        let ledger = db.ledger();

        self.reap_compaction()?;
        self.commit_finished_pass(&ledger, height)?;

        let due = self.in_flight.is_none()
            && self
                .last_finish_at_height
                .is_none_or(|last| height.saturating_sub(last) > block_interval);
        if !due {
            return Ok(());
        }
        // `height` paces the passes and nothing else. It is a DA block height, so it is not
        // a slot number and cannot be a cutoff; the job derives that from the ledger's head.
        let lag = slots_to_keep.get().max(MIN_PRUNING_LAG);
        let max_slots = max_slots_per_pass.get();
        let retain = self.retain.clone();
        self.in_flight = Some(std::thread::spawn(move || {
            let Some(cutoff) = LedgerDb::cutoff_behind_head(ledger.clone(), lag)? else {
                return Ok((SchemaBatch::new(), LedgerPruneStats::default()));
            };
            LedgerDb::collect_prune_batch(ledger, cutoff, max_slots, &retain)
        }));
        Ok(())
    }

    /// Writes the batch of a pass that has finished reading, leaving one that is still running
    /// for a later finalize.
    fn commit_finished_pass(&mut self, ledger: &Arc<DB>, height: u64) -> anyhow::Result<()> {
        let Some(job) = self.in_flight.take() else {
            return Ok(());
        };
        if !job.is_finished() {
            self.in_flight = Some(job);
            return Ok(());
        }
        let (batch, stats) = job
            .join()
            .map_err(|e| anyhow::anyhow!("ledger pruner panicked: {e:?}"))?
            .with_context(|| format!("ledger pruning failed at finalized height {height}"))?;
        ledger
            .write_schemas(&batch)
            .context("failed to write the ledger pruning batch")?;

        if stats.slots > 0 {
            tracing::info!(
                height,
                slots = stats.slots,
                batches = stats.batches,
                transactions = stats.transactions,
                events = stats.events,
                more_to_prune = stats.more_to_prune,
                "Pruned ledger history"
            );
        }

        if !stats.more_to_prune {
            self.last_finish_at_height = Some(height);
            // Only on the edge from behind to caught up. The ledger's keys are monotonic, so
            // nothing rewrites the pruned range on its own; in steady state each pass removes
            // little and the column families' TTL is what eventually drops it.
            if self.was_behind && self.compaction.is_none() {
                tracing::info!("Ledger prune caught up; compacting to reclaim the space");
                let ledger = ledger.clone();
                self.compaction = Some(std::thread::spawn(move || {
                    LedgerDb::compact_pruned_cfs(&ledger)
                }));
            }
        }
        self.was_behind = stats.more_to_prune;
        Ok(())
    }

    fn reap_compaction(&mut self) -> anyhow::Result<()> {
        let Some(job) = self.compaction.take() else {
            return Ok(());
        };
        if !job.is_finished() {
            self.compaction = Some(job);
            return Ok(());
        }
        job.join()
            .map_err(|e| anyhow::anyhow!("ledger compaction panicked: {e:?}"))?
            .context("ledger compaction after pruning failed")?;
        tracing::info!("Ledger compaction after pruning completed");
        Ok(())
    }
}
