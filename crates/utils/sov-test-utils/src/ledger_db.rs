//! Utilities for writing integration tests against ledger APIs (both Rust API and REST APIs).

use std::net::SocketAddr;
use std::str::FromStr;

use sha2::Digest;
use sov_bank::utils::TokenHolder;
use sov_bank::{Amount, Coins, TokenId};
use sov_db::ledger_db::{LedgerDb, SlotCommit};
use sov_db::schema::SchemaBatch;
use sov_ledger_apis::{LedgerRoutes, LedgerState};
use sov_mock_da::{MockBlock, MockBlockHeader, MockHash};
use sov_modules_api::da::Time;
use sov_modules_api::{ModuleId, StoredEvent};
use sov_rollup_interface::stf::{BatchReceipt, FullyBakedTx, TransactionReceipt, TxEffect};
use sov_rollup_interface::zk::aggregated_proof::SerializedAggregatedProof;
use sov_rollup_interface::TxHash;
use sov_shutdown::PrimaryShutdownController;
use tempfile::{tempdir, TempDir};

use crate::storage::SimpleLedgerStorageManager;
use crate::{TestSpec, TestTxReceiptContents};

type TestEvent = crate::runtime::TestOptimisticRuntimeEvent<TestSpec>;

pub extern crate sov_api_spec;

/// Very simple utility function: it just persists some dummy data to the
/// [`LedgerDb`], so that it's not empty when you read it within tests.
pub async fn materialize_simple_ledger_db_data(
    ledger_db: &LedgerDb,
) -> anyhow::Result<SchemaBatch> {
    let tx_receipts = vec![TransactionReceipt {
        tx_hash: TxHash::new([1; 32]),
        body_to_save: Some(FullyBakedTx::new(b"tx-body".to_vec())),
        events: events(0),
        receipt: TxEffect::Successful(0),
    }];

    let slot_num = ledger_db.get_next_items_numbers()?.slot_number;
    let mut ledger_data = materialize_single_batch_slot(ledger_db, [10; 32], tx_receipts)?;

    ledger_data.merge(ledger_db.materialize_aggregated_proof(
        slot_num,
        SerializedAggregatedProof {
            raw_aggregated_proof: b"aggregated-proof".to_vec(),
        },
    )?);

    Ok(ledger_data)
}

/// Materializes one slot holding a single batch with the given transactions.
fn materialize_single_batch_slot(
    ledger_db: &LedgerDb,
    batch_hash: [u8; 32],
    tx_receipts: Vec<TransactionReceipt<TestTxReceiptContents>>,
) -> anyhow::Result<SchemaBatch> {
    let mut block = MockBlock::default();
    // Use a non-zero time to test that the time is serialized correctly, but
    // hard-code it to make sure the test is deterministic.
    block.header.time = Time::from_secs(100);
    let mut slot: SlotCommit<MockBlock, i32, TestTxReceiptContents> =
        SlotCommit::new(block, Vec::default());

    slot.add_batch(BatchReceipt {
        batch_hash,
        tx_receipts,
        ignored_tx_receipts: vec![],
        inner: 0,
    });

    ledger_db.materialize_slot(slot, b"state-root")
}

const TEST_TOKEN_ID: &str = "token_1rwrh8gn2py0dl4vv65twgctmlwck6esm2as9dftumcw89kqqn3nqrduss6";

fn events(number: u64) -> Vec<StoredEvent> {
    let holder = TokenHolder::Module(ModuleId::from([0; 32]));
    let token_id = TokenId::from_str(TEST_TOKEN_ID).unwrap();

    let event_value2 = TestEvent::Bank(sov_bank::event::Event::TokenFrozen {
        token_id,
        freezer: holder,
    });

    vec![
        StoredEvent::new(
            format!("foo{number}").as_bytes(),
            &borsh::to_vec(&token_created_event(number)).unwrap(),
            [0; 32],
        ),
        StoredEvent::new(
            format!("bar{number}").as_bytes(),
            &borsh::to_vec(&event_value2).unwrap(),
            [0; 32],
        ),
    ]
}

/// A `TokenCreated` event whose token name embeds `number`, so that events
/// are distinguishable from one another.
fn token_created_event(number: u64) -> TestEvent {
    let holder = TokenHolder::Module(ModuleId::from([0; 32]));
    TestEvent::Bank(sov_bank::event::Event::TokenCreated {
        token_name: format!("token{number}"),
        coins: Coins {
            amount: Amount::ZERO,
            token_id: TokenId::from_str(TEST_TOKEN_ID).unwrap(),
        },
        minter: holder.clone(),
        mint_to_address: holder,
        admins: vec![],
        supply_cap: Amount::MAX,
    })
}

/// Materialize some complex data for the [`LedgerDb`]. Returns a [`SchemaBatch`] containing the description of the data to be stored.
pub fn materialize_and_commit_complex_ledger_db_data(
    ledger_db: &LedgerDb,
    storage_manager: &mut SimpleLedgerStorageManager,
) -> anyhow::Result<()> {
    let mut slots: Vec<SlotCommit<MockBlock, u32, TestTxReceiptContents>> = vec![
        SlotCommit::new(
            MockBlock {
                header: MockBlockHeader {
                    prev_hash: MockHash(sha2::Sha256::digest(b"prev_header_0").into()),
                    hash: MockHash(sha2::Sha256::digest(b"slot_data_0").into()),
                    height: 0,
                    time: Time::from_secs(100),
                },
                batch_blobs: Default::default(),
                proof_blobs: Default::default(),
            },
            Vec::default(),
        ),
        SlotCommit::new(
            MockBlock {
                header: MockBlockHeader {
                    prev_hash: MockHash(sha2::Sha256::digest(b"prev_header_1").into()),
                    hash: MockHash(sha2::Sha256::digest(b"slot_data_1").into()),
                    height: 1,
                    time: Time::from_secs(200),
                },
                batch_blobs: Default::default(),
                proof_blobs: Default::default(),
            },
            Vec::default(),
        ),
    ];

    // Create batches for slot 0
    let slot0_batches = vec![
        BatchReceipt {
            ignored_tx_receipts: vec![],
            batch_hash: sha2::Sha256::digest(b"batch0").into(),
            tx_receipts: vec![
                TransactionReceipt::<TestTxReceiptContents> {
                    tx_hash: sha2::Sha256::digest(b"tx0").into(),
                    body_to_save: Some(FullyBakedTx::new(b"tx0 body".to_vec())),
                    events: events(0),
                    receipt: TxEffect::Successful(0),
                },
                TransactionReceipt::<TestTxReceiptContents> {
                    tx_hash: sha2::Sha256::digest(b"tx1").into(),
                    body_to_save: Some(FullyBakedTx::new(b"tx1 body".to_vec())),
                    events: events(1),
                    receipt: TxEffect::Successful(1),
                },
            ],
            inner: 0,
        },
        BatchReceipt {
            ignored_tx_receipts: vec![],
            batch_hash: sha2::Sha256::digest(b"batch1").into(),
            tx_receipts: vec![
                TransactionReceipt::<TestTxReceiptContents> {
                    tx_hash: sha2::Sha256::digest(b"tx2").into(),
                    body_to_save: Some(FullyBakedTx::new(b"tx2 body".to_vec())),
                    events: events(2),
                    receipt: TxEffect::Successful(2),
                },
                TransactionReceipt::<TestTxReceiptContents> {
                    tx_hash: sha2::Sha256::digest(b"tx3").into(),
                    body_to_save: Some(FullyBakedTx::new(b"tx3 body".to_vec())),
                    events: events(3),
                    receipt: TxEffect::Successful(3),
                },
            ],
            inner: 1,
        },
    ];

    // Create batches for slot 1
    let slot1_batches = vec![
        BatchReceipt {
            ignored_tx_receipts: vec![],
            batch_hash: sha2::Sha256::digest(b"batch2").into(),
            tx_receipts: vec![
                TransactionReceipt::<TestTxReceiptContents> {
                    tx_hash: sha2::Sha256::digest(b"tx4").into(),
                    body_to_save: Some(FullyBakedTx::new(b"tx4 body".to_vec())),
                    events: events(4),
                    receipt: TxEffect::Successful(4),
                },
                TransactionReceipt::<TestTxReceiptContents> {
                    tx_hash: sha2::Sha256::digest(b"tx5").into(),
                    body_to_save: Some(FullyBakedTx::new(b"tx5 body".to_vec())),
                    events: events(5),
                    receipt: TxEffect::Successful(5),
                },
            ],
            inner: 2,
        },
        BatchReceipt {
            ignored_tx_receipts: vec![],
            batch_hash: sha2::Sha256::digest(b"batch3").into(),
            tx_receipts: batch3_tx_receipts(),
            inner: 3,
        },
    ];

    // Add batches to slots
    for batch in slot0_batches {
        slots.get_mut(0).unwrap().add_batch(batch);
    }
    for batch in slot1_batches {
        slots.get_mut(1).unwrap().add_batch(batch);
    }

    let mut ledger_data = SchemaBatch::new();
    for slot in slots {
        let state_root = format!("state-root-{}", slot.slot_data().header.height);
        ledger_data.merge(ledger_db.materialize_slot(slot, state_root.as_bytes())?);
        ledger_db.send_notifications();
        storage_manager.commit(&ledger_data);
    }

    let slot_num = ledger_db.get_next_items_numbers()?.slot_number;

    let mut ledger_data = SchemaBatch::new();
    ledger_data.merge(ledger_db.materialize_aggregated_proof(
        slot_num,
        SerializedAggregatedProof {
            raw_aggregated_proof: b"aggregated-proof".to_vec(),
        },
    )?);
    ledger_db.send_notifications();
    storage_manager.commit(&ledger_data);

    Ok(())
}

fn batch3_tx_receipts() -> Vec<TransactionReceipt<TestTxReceiptContents>> {
    (0..260u64)
        .map(|i| TransactionReceipt::<TestTxReceiptContents> {
            tx_hash: ::sha2::Sha256::digest(format!("tx{}", 6 + i)).into(),
            body_to_save: Some(FullyBakedTx::new(format!("tx{} body", 6 + i).into_bytes())),
            events: events(6 + i),
            receipt: TxEffect::Skipped(0),
        })
        .collect()
}

/// Materializes one slot with one batch of `txs` transactions, each with `events_per_tx` events.
fn materialize_single_batch(
    ledger_db: &LedgerDb,
    txs: u64,
    events_per_tx: u64,
) -> anyhow::Result<SchemaBatch> {
    let event = events(0).remove(0);
    let tx_receipts = (0..txs)
        .map(|i| TransactionReceipt::<TestTxReceiptContents> {
            tx_hash: sha2::Sha256::digest(i.to_le_bytes()).into(),
            body_to_save: Some(FullyBakedTx::new(b"tx-body".to_vec())),
            events: vec![event.clone(); events_per_tx as usize],
            receipt: TxEffect::Successful(0),
        })
        .collect();
    let mut slot: SlotCommit<MockBlock, u32, TestTxReceiptContents> =
        SlotCommit::new(MockBlock::default(), Vec::default());
    slot.add_batch(BatchReceipt {
        batch_hash: [10; 32],
        tx_receipts,
        ignored_tx_receipts: vec![],
        inner: 0,
    });
    ledger_db.materialize_slot(slot, b"state-root")
}

/// Number of events stored under the same key by
/// [`LedgerTestServiceData::RepeatedEventKey`].
pub const REPEATED_EVENT_COUNT: u64 = 25;
/// The key those events share.
pub const REPEATED_EVENT_KEY: &str = "Repeated/Event";
/// How many of those events each transaction emits. Tests pick page sizes
/// that are not a multiple of this, so page boundaries fall inside a
/// transaction and cursors have to resume mid-transaction.
pub const REPEATED_EVENTS_PER_TX: u64 = 3;

/// The different types of data that can be used to test the [`LedgerDb`].
pub enum LedgerTestServiceData {
    /// The data used to test the [`LedgerDb`] is simple.
    Simple,
    /// The data used to test the [`LedgerDb`] is complex.
    Complex,
    /// Many events sharing a single key, spread over several transactions, for
    /// exercising per-key cursor pagination.
    RepeatedEventKey,
    /// One slot with one batch of `txs` transactions, each with `events_per_tx` events.
    SingleBatch {
        /// The number of transactions in the batch.
        txs: u64,
        /// The number of events in each transaction.
        events_per_tx: u64,
    },
}

/// Persist [`REPEATED_EVENT_COUNT`] events that all share
/// [`REPEATED_EVENT_KEY`], [`REPEATED_EVENTS_PER_TX`] per transaction (the
/// last transaction takes the remainder).
pub fn materialize_repeated_event_key_data(ledger_db: &LedgerDb) -> anyhow::Result<SchemaBatch> {
    let event_numbers = (0..REPEATED_EVENT_COUNT).collect::<Vec<_>>();
    let tx_receipts = event_numbers
        .chunks(REPEATED_EVENTS_PER_TX as usize)
        .enumerate()
        .map(|(i, numbers)| TransactionReceipt {
            tx_hash: sha2::Sha256::digest(format!("repeated-tx{i}")).into(),
            body_to_save: Some(FullyBakedTx::new(
                format!("repeated-tx{i} body").into_bytes(),
            )),
            events: numbers
                .iter()
                .map(|number| {
                    StoredEvent::new(
                        REPEATED_EVENT_KEY.as_bytes(),
                        &borsh::to_vec(&token_created_event(*number)).unwrap(),
                        [0; 32],
                    )
                })
                .collect(),
            receipt: TxEffect::Successful(0),
        })
        .collect();

    materialize_single_batch_slot(ledger_db, [11; 32], tx_receipts)
}

/// Everything that one needs to run tests against the ledger APIs.
pub struct LedgerTestService {
    // Must be kept in scope during the test to avoid directory deletion.
    _dir: TempDir,
    /// An Axum server handle.
    pub axum_handle: axum_server::Handle<std::net::SocketAddr>,
    /// An Axum client.
    pub axum_client: sov_api_spec::Client,
    /// Shutdown signal controller to allow for clean shutdowns of the API.
    pub primary_shutdown: PrimaryShutdownController,
}

impl LedgerTestService {
    /// Instantiates a new [`LedgerDb`] and starts serving data over both JSON-RPC and Axum.
    pub async fn new(data: LedgerTestServiceData) -> anyhow::Result<LedgerTestService> {
        let dir = tempdir()?;

        let mut storage_manager = SimpleLedgerStorageManager::new(dir.path());
        let reader = storage_manager.create_ledger_storage();
        let ledger_db = LedgerDb::with_reader(reader)?;

        let uncommitted = match data {
            LedgerTestServiceData::Simple => {
                Some(materialize_simple_ledger_db_data(&ledger_db).await?)
            }
            LedgerTestServiceData::RepeatedEventKey => {
                Some(materialize_repeated_event_key_data(&ledger_db)?)
            }
            LedgerTestServiceData::Complex => {
                materialize_and_commit_complex_ledger_db_data(&ledger_db, &mut storage_manager)?;
                None
            }
            LedgerTestServiceData::SingleBatch { txs, events_per_tx } => {
                Some(materialize_single_batch(&ledger_db, txs, events_per_tx)?)
            }
        };
        if let Some(ledger_data) = uncommitted {
            ledger_db.send_notifications();
            storage_manager.commit(&ledger_data);
        }

        let primary_shutdown = PrimaryShutdownController::new();

        let axum_handle = axum_server::Handle::new();
        let axum_handle1 = axum_handle.clone();
        let ledger_db1 = ledger_db.clone();
        let shutdown = primary_shutdown.clone();
        tokio::spawn(async move {
            let addr = SocketAddr::from_str("127.0.0.1:0").unwrap();
            let ws_limiter = sov_modules_api::rest::utils::WsSubscriptionLimiter::default();
            let state = LedgerState {
                ledger: ledger_db1.clone(),
                primary_shutdown: primary_shutdown.clone(),
                ws_limiter: ws_limiter.clone(),
            };
            axum_server::Server::bind(addr)
                .handle(axum_handle1)
                .serve(
                    LedgerRoutes::<LedgerDb, u32, TestTxReceiptContents, TestEvent>::axum_router(
                        ledger_db1.clone(),
                        primary_shutdown,
                        ws_limiter,
                    )
                    .with_state::<()>(state)
                    .into_make_service(),
                )
                .await
                .unwrap();
        });

        let axum_addr = axum_handle
            .listening()
            .await
            .ok_or(anyhow::anyhow!("Failed to bind"))?;
        let axum_client = sov_api_spec::Client::new(&format!("http://{axum_addr}"));

        Ok(Self {
            _dir: dir,
            axum_handle,
            axum_client,
            primary_shutdown: shutdown,
        })
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::TestSpec;

    #[test]
    fn events_deserialize_correctly() {
        let events = events(0);
        for event in events {
            <crate::runtime::TestOptimisticRuntimeEvent<TestSpec > as borsh::BorshDeserialize>::deserialize(
                &mut &event.value().inner()[..]).unwrap();
        }
    }
}
