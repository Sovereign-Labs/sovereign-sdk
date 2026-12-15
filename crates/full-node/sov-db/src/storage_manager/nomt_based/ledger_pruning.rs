use anyhow::Context;
use sov_rollup_interface::common::SlotNumber;

use super::groups::DbGroup;
use crate::config::LedgerPrunerConfig;
use crate::ledger_db::LedgerDb;

/// Drives ledger pruning from `finalize`.
pub(crate) struct LedgerPruningController {
    config: LedgerPrunerConfig,
    /// Height at which a pass last caught up with the cutoff. While behind, passes run on
    /// every finalize rather than waiting out `block_interval`, so a backlog drains promptly.
    last_finish_at_height: Option<u64>,
    /// Whether the previous pass left work behind, so the catch-up can be compacted once.
    was_behind: bool,
}

impl LedgerPruningController {
    pub(crate) fn new(config: LedgerPrunerConfig) -> Self {
        Self {
            config,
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
        } = self.config
        else {
            return Ok(());
        };

        let due = self
            .last_finish_at_height
            .is_none_or(|last| height.saturating_sub(last) > block_interval);
        if !due {
            return Ok(());
        }
        let Some(cutoff) = height.checked_sub(slots_to_keep.get()) else {
            return Ok(());
        };

        let ledger = db.ledger();
        let stats = LedgerDb::prune_up_to(
            ledger.clone(),
            SlotNumber::new(cutoff),
            max_slots_per_pass.get(),
        )
        .with_context(|| format!("ledger pruning failed at finalized height {height}"))?;

        if stats.slots > 0 {
            tracing::info!(
                height,
                cutoff,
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
            // Only once, on the edge from behind to caught up. The ledger's keys are
            // monotonic, so nothing rewrites the pruned range on its own; in steady state the
            // column families' TTL is what eventually drops it.
            if self.was_behind {
                tracing::info!("Ledger prune caught up; compacting to reclaim the space");
                LedgerDb::compact_pruned_cfs(&ledger)
                    .context("ledger compaction after pruning failed")?;
            }
        }
        self.was_behind = stats.more_to_prune;
        Ok(())
    }
}
