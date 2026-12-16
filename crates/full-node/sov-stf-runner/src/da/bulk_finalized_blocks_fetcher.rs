//! Continuously prefetch finalized DA blocks and deliver them in height order.

use futures_util::stream::FuturesUnordered;
use futures_util::{StreamExt, TryFutureExt};
use sov_rollup_interface::da::BlockHeaderTrait;
use sov_rollup_interface::node::da::{DaService, SlotData};
use sov_shutdown::{BackgroundHandle, RunnerShutdownController};
use std::collections::BTreeMap;
use std::future::Future;
use std::ops::Range;
use std::sync::Arc;
use tokio::sync::mpsc::{self, Receiver};
use tracing::{info_span, Instrument as _};

/// Prefetches finalized blocks in `[start_height, last_finalized_height)`.
/// The runner consumes them in order and falls back to direct DA calls outside
/// that range or if the producer exits early.
pub struct FinalizedBlocksBulkFetcher<Da: DaService> {
    da_service: Arc<Da>,
    blocks: Receiver<Da::FilteredBlock>,
    start_height: u64,
    pub(crate) last_finalized_height: u64,
}

impl<Da> FinalizedBlocksBulkFetcher<Da>
where
    Da: DaService,
{
    pub async fn new(
        da_service: Arc<Da>,
        start_height: u64,
        concurrency: u8,
        channel_capacity: usize,
        shutdown: RunnerShutdownController,
    ) -> anyhow::Result<(Self, BackgroundHandle<anyhow::Result<()>>)> {
        if concurrency as usize > channel_capacity {
            anyhow::bail!("pre_fetched_blocks_capacity={channel_capacity} must be at least concurrent_sync_tasks={concurrency}");
        }
        tracing::info!(%start_height, %concurrency, ?channel_capacity, "Initializing FinalizedBlocksBulkFetcher");
        let (blocks_sender, blocks_receiver) = mpsc::channel(channel_capacity);

        let last_finalized_height = da_service
            .get_last_finalized_block_header()
            .await
            .map_err(|e| anyhow::anyhow!(e))?
            .height();

        let start_height = if concurrency == 0 {
            last_finalized_height
        } else {
            start_height
        };
        let da = da_service.clone();
        let background_handle = BackgroundHandle::spawn("finalized-blocks-fetcher", async move {
            let result = prefetch_blocks(
                start_height..last_finalized_height,
                usize::from(concurrency),
                blocks_sender,
                shutdown,
                |height| da.get_block_at(height).map_err(|e| anyhow::anyhow!(e)),
            )
            .await;
            if let Err(error) = result {
                tracing::error!(
                    ?error,
                    "Finalized block prefetch failed, falling back to direct reads"
                );
            }
            Ok(())
        });

        Ok((
            Self {
                da_service,
                blocks: blocks_receiver,
                start_height,
                last_finalized_height,
            },
            background_handle,
        ))
    }

    /// Wrapper around [`DaService::get_block_at`]
    #[tracing::instrument(skip(self))]
    pub async fn get_block_at(&mut self, height: u64) -> Result<Da::FilteredBlock, Da::Error> {
        tracing::trace!(height, "getting block");
        // Expects pre-fetched blocks in range [start_height, last_finalized_height) (exclusive)
        if height >= self.last_finalized_height || height < self.start_height {
            // TODO: followup: Do reorg aware call here.
            // Matches existing behaviour, but duplicates logic between runner and this service
            tracing::trace!(
                height,
                start_height = self.start_height,
                last_finalized_height = self.last_finalized_height,
                "Requested height is outside of pre-fetched range, querying DaService directly"
            );
            return self.da_service.get_block_at(height).await;
        }
        tracing::trace!(height, "Requested height is inside pre-fetched range.");

        let span = info_span!("recv_channel_blocks");
        let block_opt = async {
            while let Some(block) = self.blocks.recv().await {
                let block_height = block.header().height();
                tracing::trace!(height = block_height, "Inspecting block");
                self.start_height = block_height;
                if block_height == height {
                    return Some(block);
                }
                tracing::warn!(
                    block_header = %block.header().display(),
                    "Skipping pre-fetched block from the channel. Reading out of order might've been occurred"
                );
            }
            None
        }
            .instrument(span)
            .await;

        if let Some(block) = block_opt {
            tracing::trace!("Return block fetched from channel");
            Ok(block)
        } else {
            tracing::info!(
                height,
                "Didn't find block in pre-fetched when it should've been, calling DaService"
            );
            self.da_service.get_block_at(height).await
        }
    }
}

async fn prefetch_blocks<B, F: Future<Output = anyhow::Result<B>>>(
    heights: Range<u64>,
    concurrency: usize,
    blocks: mpsc::Sender<B>,
    shutdown: RunnerShutdownController,
    fetch: impl Fn(u64) -> F,
) -> anyhow::Result<()> {
    let mut next_to_fetch = heights.start;
    let mut next_to_send = heights.start;
    let mut in_flight = FuturesUnordered::new();
    let mut ready = BTreeMap::new();

    while next_to_send < heights.end {
        tokio::select! {
            biased;
            _ = shutdown.wait_for_shutdown() => return Ok(()),
            _ = blocks.closed() => return Ok(()),
            // Hold one slot through both the fetch and any wait for earlier heights.
            permit = blocks.reserve(), if next_to_fetch < heights.end && in_flight.len() < concurrency => {
                let permit = permit?;
                let height = next_to_fetch;
                next_to_fetch += 1;
                let request = fetch(height);
                in_flight.push(async move { (height, permit, request.await) });
            }
            Some((height, permit, result)) = in_flight.next(), if !in_flight.is_empty() => {
                if result.is_err() {
                    // Stop issuing requests, but deliver the successful prefix before falling back.
                    next_to_fetch = heights.end;
                }
                ready.insert(height, (permit, result));
                while let Some((permit, result)) = ready.remove(&next_to_send) {
                    permit.send(result?);
                    next_to_send += 1;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use futures::poll;
    use sov_mock_da::storable::StorableMockDaService;
    use std::cell::RefCell;
    use tokio::sync::Notify;

    use super::*;

    #[tokio::test]
    async fn refills_behind_a_slow_height_and_respects_capacity() -> anyhow::Result<()> {
        let (tx, mut rx) = mpsc::channel(4);
        let started = &RefCell::new(Vec::new());
        let first = &Notify::new();
        let second = &Notify::new();
        let producer = prefetch_blocks(
            100..105,
            2,
            tx,
            RunnerShutdownController::new(),
            |height| async move {
                started.borrow_mut().push(height);
                match height {
                    100 => first.notified().await,
                    101 => second.notified().await,
                    _ => {}
                }
                Ok(height)
            },
        );
        tokio::pin!(producer);

        assert!(poll!(&mut producer).is_pending());
        assert_eq!(*started.borrow(), [100, 101]);
        second.notify_one();
        assert!(poll!(&mut producer).is_pending());
        assert_eq!(*started.borrow(), [100, 101, 102, 103]);
        assert!(rx.is_empty());

        first.notify_one();
        assert!(poll!(&mut producer).is_pending());
        assert_eq!(rx.len(), 4);
        assert_eq!(started.borrow().len(), 4);
        assert_eq!(rx.try_recv()?, 100);
        producer.await?;
        assert_eq!(*started.borrow(), [100, 101, 102, 103, 104]);
        for height in 101..105 {
            assert_eq!(rx.try_recv()?, height);
        }
        assert_eq!(rx.recv().await, None);
        Ok(())
    }

    #[tokio::test]
    async fn delivers_only_the_successful_prefix_on_failure() {
        let (tx, mut rx) = mpsc::channel(5);
        let first = &Notify::new();
        let producer = prefetch_blocks(
            1..6,
            3,
            tx,
            RunnerShutdownController::new(),
            |height| async move {
                match height {
                    1 => first.notified().await,
                    2 => anyhow::bail!("fetch failed"),
                    3 => {}
                    _ => panic!("started another fetch after failure"),
                }
                Ok(height)
            },
        );
        tokio::pin!(producer);
        assert!(poll!(&mut producer).is_pending());
        assert!(rx.is_empty());
        first.notify_one();
        assert_eq!(producer.await.unwrap_err().to_string(), "fetch failed");
        assert_eq!(rx.recv().await, Some(1));
        assert_eq!(rx.recv().await, None);
    }

    #[tokio::test]
    async fn shutdown_releases_permits_while_fetching() -> anyhow::Result<()> {
        let (tx, rx) = mpsc::channel::<u64>(2);
        let shutdown = RunnerShutdownController::new();
        let producer = prefetch_blocks(0..3, 2, tx, shutdown.clone(), |_| std::future::pending());
        tokio::pin!(producer);
        assert!(poll!(&mut producer).is_pending());
        assert_eq!(rx.capacity(), 0);
        shutdown.shutdown();
        producer.await?;
        assert_eq!(rx.capacity(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn dropping_receiver_stops_a_stalled_fetch() -> anyhow::Result<()> {
        let (tx, rx) = mpsc::channel::<u64>(1);
        let producer = prefetch_blocks(0..1, 1, tx, RunnerShutdownController::new(), |_| {
            std::future::pending()
        });
        tokio::pin!(producer);
        assert!(poll!(&mut producer).is_pending());
        drop(rx);
        producer.await
    }

    #[tokio::test]
    async fn prefetch_range_and_disabled_prefetch() -> anyhow::Result<()> {
        let da = Arc::new(StorableMockDaService::new_in_memory(Default::default(), 0).await);
        for i in 1..=3 {
            da.send_transaction(&[i; 32]).await.await??;
        }
        for (start, concurrency, expected) in [(1, 2, 2), (3, 2, 0), (1, 0, 0)] {
            let (mut fetcher, handle) = FinalizedBlocksBulkFetcher::new(
                da.clone(),
                start,
                concurrency,
                2,
                RunnerShutdownController::new(),
            )
            .await?;
            handle.await??;
            assert_eq!(fetcher.blocks.len(), expected);
            for height in start..=3 {
                assert_eq!(
                    fetcher.get_block_at(height).await?.header().height(),
                    height
                );
            }
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn check_that_all_blocks_are_collected_instant_finality() -> anyhow::Result<()> {
        let da_service = StorableMockDaService::new_in_memory(Default::default(), 0).await;
        let blocks_number = 200;
        for i in 1..=blocks_number {
            da_service.send_transaction(&[i; 32]).await.await??;
        }

        let shutdown = RunnerShutdownController::new();

        let (mut fetcher, handle) =
            FinalizedBlocksBulkFetcher::new(Arc::new(da_service), 0, 3, 30, shutdown.clone())
                .await?;

        for i in 0..blocks_number {
            let block = fetcher.get_block_at(i as u64).await?;
            assert_eq!(i as u64, block.header().height());
        }

        // pre-fetcher might exit by that point.
        shutdown.shutdown();
        handle.await??;
        Ok(())
    }
}
