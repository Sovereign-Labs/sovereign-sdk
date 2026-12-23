use futures::StreamExt;
use rockbound::SchemaBatch;
use sov_db::ledger_db::pruner::LedgerPruneStats;
use sov_db::ledger_db::{LedgerDb, SlotCommit};
use sov_db::schema::types::{EventNumber, StoredTransaction, TxNumber};
use sov_db::{
    define_table_with_seek_key_codec, define_table_without_codec, impl_borsh_value_codec,
};
use sov_mock_da::{MockAddress, MockBlob, MockBlock, MockDaSpec, MockHash};
use sov_mock_zkvm::MockZkvmHost;
use sov_rollup_interface::common::{HexHash, IntoSlotNumber, SlotNumber};
use sov_rollup_interface::node::ledger_api::{LedgerStateProvider, QueryMode, SlotIdentifier};
use sov_rollup_interface::stf::{BatchReceipt, BlobDiscardReason, TransactionReceipt, TxEffect};
use sov_rollup_interface::stf::{DiscardedBlob, StoredEvent};
use sov_rollup_interface::zk::aggregated_proof::{
    AggregatedProofPublicData, CodeCommitmentHash, SerializedAggregatedProof,
};
use sov_rollup_interface::TxHash;
use sov_test_utils::ledger_db::sov_api_spec::types::IntOrHash;
use sov_test_utils::ledger_db::{LedgerTestService, LedgerTestServiceData};
use sov_test_utils::storage::SimpleLedgerStorageManager;
use sov_test_utils::TestTxReceiptContents;

define_table_with_seek_key_codec!((EventByNumber) EventNumber => StoredEvent);
define_table_with_seek_key_codec!((SlotByNumber) SlotNumber => sov_db::schema::types::StoredSlot);
define_table_with_seek_key_codec!((TxByNumber) TxNumber => StoredTransaction);
define_table_with_seek_key_codec!((SlotByHash) sov_db::schema::types::DbHash => SlotNumber);
define_table_with_seek_key_codec!((BatchByHash) sov_db::schema::types::DbHash => sov_db::schema::types::BatchNumber);

#[derive(Debug, serde::Deserialize)]
struct TestEventKeyOnly;

impl TryFrom<(u64, &StoredEvent)> for TestEventKeyOnly {
    type Error = anyhow::Error;

    fn try_from(_: (u64, &StoredEvent)) -> Result<Self, Self::Error> {
        Ok(Self)
    }
}

/// Keeps the event number, so a test can say which rows a by-key query returned.
#[derive(Debug)]
struct TestEventNumber(u64);

impl TryFrom<(u64, &StoredEvent)> for TestEventNumber {
    type Error = anyhow::Error;

    fn try_from((number, _): (u64, &StoredEvent)) -> Result<Self, Self::Error> {
        Ok(Self(number))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_filtered_slot_events() {
    let ledger_service = LedgerTestService::new(LedgerTestServiceData::Simple)
        .await
        .unwrap();
    let client = ledger_service.axum_client;

    let events = &client
        .get_slot_filtered_events(&IntOrHash::Integer(0), None)
        .await
        .unwrap();

    assert_eq!(events.len(), 2);
    assert_eq!(events[0].key, "foo0");

    let events = &client
        .get_slot_filtered_events(&IntOrHash::Integer(0), Some("bar0"))
        .await
        .unwrap();

    assert_eq!(events.len(), 1);
    assert_eq!(events[0].key, "bar0");

    let events = &client
        .get_slot_filtered_events(&IntOrHash::Integer(0), Some("")) // empty prefix
        .await
        .unwrap();

    assert_eq!(events.len(), 2);
    assert_eq!(events[0].key, "foo0");
    assert_eq!(events[1].key, "bar0");
}

#[tokio::test(flavor = "multi_thread")]
async fn get_filtered_slot_events_when_tx_has_no_events() {
    let temp_dir = tempfile::tempdir().unwrap();
    let mut storage_manager = SimpleLedgerStorageManager::new(temp_dir.path());
    let ledger_storage = storage_manager.create_ledger_storage();
    let ledger_db = LedgerDb::with_reader(ledger_storage).unwrap();

    let schema_batch = create_slot_with_keys(0, &[], &ledger_db);
    storage_manager.commit(&schema_batch);

    let events = ledger_db
        .get_filtered_slot_events::<i32, TestTxReceiptContents, TestEventKeyOnly>(
            &SlotIdentifier::Number(0.to_slot_number()),
            None,
        )
        .await
        .unwrap();

    assert!(events.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_filtered_slot_events_fail_on_missing_event_row() {
    let temp_dir = tempfile::tempdir().unwrap();
    let mut storage_manager = SimpleLedgerStorageManager::new(temp_dir.path());
    let ledger_storage = storage_manager.create_ledger_storage();
    let db = storage_manager.get_db();
    let ledger_db = LedgerDb::with_reader(ledger_storage).unwrap();

    let schema_batch = create_slot_with_keys(0, &["foo0", "bar0", "baz0"], &ledger_db);
    storage_manager.commit(&schema_batch);

    let mut delete_batch = SchemaBatch::new();
    delete_batch
        .delete::<EventByNumber>(&EventNumber(1))
        .unwrap();
    db.write_schemas(&delete_batch).unwrap();

    let err = ledger_db
        .get_filtered_slot_events::<i32, TestTxReceiptContents, TestEventKeyOnly>(
            &SlotIdentifier::Number(0.to_slot_number()),
            None,
        )
        .await
        .unwrap_err();

    assert!(
        err.to_string().contains("missing event"),
        "unexpected error: {err:#}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_slot_subscription() {
    let temp_dir = tempfile::tempdir().unwrap();
    let mut storage_manager = SimpleLedgerStorageManager::new(temp_dir.path());
    let ledger_storage = storage_manager.create_ledger_storage();
    let ledger_db = LedgerDb::with_reader(ledger_storage).unwrap();

    let mut slots_subscription = ledger_db.subscribe_slots();
    let _ = ledger_db
        .materialize_slot(
            SlotCommit::<_, MockBlob, ()>::new(MockBlock::default(), Default::default()),
            b"state-root",
        )
        .unwrap();
    ledger_db.send_notifications();

    assert_eq!(
        slots_subscription.next().await.unwrap(),
        SlotNumber::GENESIS
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_save_aggregated_proof() {
    let temp_dir = tempfile::tempdir().unwrap();
    let mut storage_manager = SimpleLedgerStorageManager::new(temp_dir.path());
    let ledger_storage = storage_manager.create_ledger_storage();
    // Storage sender is ignored, because data is immediately committed to the database.
    // Existing DeltaReader has a view to this database.
    let ledger_db = LedgerDb::with_reader(ledger_storage).unwrap();
    let _rx = ledger_db.subscribe_proof_saved();

    let proof_from_db = ledger_db.get_latest_aggregated_proof().await.unwrap();
    assert_eq!(None, proof_from_db);

    for i in 0..10 {
        let public_data = AggregatedProofPublicData::<MockAddress, MockDaSpec, Vec<u8>> {
            initial_slot_number: i.to_slot_number(),
            final_slot_number: i.to_slot_number(),
            origin_slot_number: SlotNumber::GENESIS,
            origin_state_root: vec![1],
            initial_state_root: vec![i],
            final_state_root: vec![i + 1],
            initial_slot_hash: MockHash([i + 2; 32]),
            final_slot_hash: MockHash([i + 3; 32]),
            inner_vkey_hash: CodeCommitmentHash::default(),
            outer_vk_hash: CodeCommitmentHash::default(),
            rewarded_addresses: vec![MockAddress::default()],
        };

        let raw_aggregated_proof =
            MockZkvmHost::create_serialized_proof(true, public_data.clone()).raw_proof;

        let agg_proof = SerializedAggregatedProof {
            raw_aggregated_proof,
        };

        let slot_num = ledger_db.get_next_items_numbers().unwrap().slot_number;
        let proof_change_set = ledger_db
            .materialize_aggregated_proof(slot_num, agg_proof.clone())
            .unwrap();
        storage_manager.commit(&proof_change_set);

        let proof_from_db = ledger_db
            .get_latest_aggregated_proof()
            .await
            .unwrap()
            .unwrap();

        assert_eq!(proof_from_db.proof, agg_proof);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_rollback() {
    let temp_dir = tempfile::tempdir().unwrap();
    let mut storage_manager = SimpleLedgerStorageManager::new(temp_dir.path());
    let ledger_storage = storage_manager.create_ledger_storage();
    let db = storage_manager.get_db();
    let ledger_db = LedgerDb::with_reader(ledger_storage).unwrap();

    // Add a few slots
    for i in 0..3 {
        let mut block = MockBlock::default();
        block.header.height = i;
        let slot_commit = SlotCommit::<_, MockBlob, ()>::new(block, Default::default());
        let mut schema_batch = ledger_db
            .materialize_slot(slot_commit, &[i as u8; 64])
            .unwrap();

        let finalized_slot_number = ledger_db
            .materialize_latest_finalize_slot(SlotNumber::new(i), SlotNumber::new(i))
            .unwrap();

        schema_batch.merge(finalized_slot_number);
        storage_manager.commit(&schema_batch);
    }

    // Verify we have 3 slots (slots 0, 1, 2)
    assert_slot_numbers(2, &ledger_db).await;

    // Rollback slot 2
    {
        LedgerDb::rollback_head_slot(db.clone()).unwrap();
        // Verify the head slot is now slot 1
        let slot_nr_after_rollback = 1;
        assert_slot_numbers(slot_nr_after_rollback, &ledger_db).await;

        let state_root_hash_from_ledger =
            LedgerDb::get_head_root_hash(db.clone()).unwrap().unwrap();
        assert_eq!(
            state_root_hash_from_ledger,
            [slot_nr_after_rollback as u8; 64]
        );
    }

    // Rollback another slot (slot 1)
    {
        LedgerDb::rollback_head_slot(db.clone()).unwrap();
        // Verify the head slot is now slot 0
        let slot_nr_after_rollback = 0;
        assert_slot_numbers(slot_nr_after_rollback, &ledger_db).await;

        let state_root_hash_from_ledger =
            LedgerDb::get_head_root_hash(db.clone()).unwrap().unwrap();
        assert_eq!(
            state_root_hash_from_ledger,
            [slot_nr_after_rollback as u8; 64]
        );
    }

    // Rollback the last slot (slot 0)
    {
        LedgerDb::rollback_head_slot(db.clone()).unwrap();
        // Verify there are no more slots
        assert!(ledger_db.get_head_slot().unwrap().is_none());
        // Try to rollback when there are no slots (should succeed without error)
        LedgerDb::rollback_head_slot(db.clone()).unwrap();

        let state_root_hash_from_ledger = LedgerDb::get_head_root_hash(db.clone()).unwrap();
        assert!(state_root_hash_from_ledger.is_none());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_rollback_with_data() {
    let temp_dir = tempfile::tempdir().unwrap();
    let mut storage_manager = SimpleLedgerStorageManager::new(temp_dir.path());
    let ledger_storage = storage_manager.create_ledger_storage();
    let db = storage_manager.get_db();
    let ledger_db = LedgerDb::with_reader(ledger_storage).unwrap();

    // Create slots with actual data (batches, transactions, events)
    for slot_num in 0..3 {
        let schema_batch = create_slot_schema_batch(slot_num, &ledger_db);
        storage_manager.commit(&schema_batch);
    }

    // Verify item numbers before rollback
    {
        let expected_slot_number = 2;
        let (head_slot_number, head_slot) = ledger_db.get_head_slot().unwrap().unwrap();
        assert_eq!(head_slot_number.get(), expected_slot_number);
        assert_eq!(head_slot.batches.end.0 - head_slot.batches.start.0, 2);
        assert_next_items_numbers(expected_slot_number, &ledger_db);
    }

    // Rollback slot 2
    {
        LedgerDb::rollback_head_slot(db.clone()).unwrap();
        let expected_slot_number = 1;

        // Verify slot 2 is gone
        let (head_slot_number, head_slot) = ledger_db.get_head_slot().unwrap().unwrap();
        assert_eq!(head_slot_number.get(), expected_slot_number);
        assert_eq!(head_slot.batches.end.0 - head_slot.batches.start.0, 2);
        assert_next_items_numbers(expected_slot_number, &ledger_db);
    }

    {
        // Rollback slot 1
        LedgerDb::rollback_head_slot(db.clone()).unwrap();
        let expected_slot_number = 0;

        // Verify slot 1 is gone but slot 0 remains
        let (head_slot_number, head_slot) = ledger_db.get_head_slot().unwrap().unwrap();
        assert_eq!(head_slot_number.get(), expected_slot_number);
        assert_eq!(head_slot.batches.end.0 - head_slot.batches.start.0, 2);
        assert_next_items_numbers(expected_slot_number, &ledger_db);
    }
}

async fn assert_slot_numbers(n: u64, ledger_db: &LedgerDb) {
    let (head_slot_number, _) = ledger_db.get_head_slot().unwrap().unwrap();
    assert_eq!(head_slot_number.get(), n);
    assert_eq!(
        head_slot_number,
        ledger_db.get_latest_finalized_slot_number().await.unwrap()
    );
}

fn assert_next_items_numbers(slot_number: u64, ledger_db: &LedgerDb) {
    let next_slot_number = slot_number + 1;
    // Verify item numbers before rollback
    let item_numbers_before_rollback = ledger_db.get_next_items_numbers().unwrap();
    assert_eq!(
        item_numbers_before_rollback.slot_number.get(),
        next_slot_number
    );
    assert_eq!(
        item_numbers_before_rollback.batch_number,
        next_slot_number * 2
    ); // n slots × 2 batches

    assert_eq!(
        item_numbers_before_rollback.discarded_batch_number,
        next_slot_number * 3
    );

    assert_eq!(item_numbers_before_rollback.tx_number, next_slot_number * 6); // batch_number × 3 txs
    assert_eq!(
        item_numbers_before_rollback.event_number,
        next_slot_number * 12
    );
}

fn create_slot_with_keys(slot_num: u64, keys: &[&str], ledger_db: &LedgerDb) -> SchemaBatch {
    let mut block = MockBlock::default();
    block.header.height = slot_num;

    let mut slot_commit =
        SlotCommit::<_, i32, TestTxReceiptContents>::new(block, Default::default());

    let mut tx_receipts = vec![];
    let mut out = [0u8; 32];
    out[..8].copy_from_slice(&u64::to_le_bytes(1000 + slot_num));
    let tx_hash = TxHash::new(out);

    let events = keys
        .iter()
        .map(|k| StoredEvent::new(k.as_bytes(), b"val", tx_hash.0))
        .collect();

    tx_receipts.push(TransactionReceipt {
        tx_hash,
        body_to_save: None,
        events,
        receipt: TxEffect::Successful(0),
    });

    let batch_receipt = BatchReceipt {
        batch_hash: [slot_num as u8; 32],
        tx_receipts,
        ignored_tx_receipts: vec![],
        inner: 0,
    };

    slot_commit.add_batch(batch_receipt);

    ledger_db
        .materialize_slot(slot_commit, b"state-root")
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn test_event_key_counts_basic() {
    let temp_dir = tempfile::tempdir().unwrap();
    let mut storage_manager = SimpleLedgerStorageManager::new(temp_dir.path());
    let ledger_storage = storage_manager.create_ledger_storage();
    let ledger_db = LedgerDb::with_reader(ledger_storage).unwrap();

    // Insert a slot with 3 events: 2x "alpha", 1x "beta"
    let schema_batch = create_slot_with_keys(0, &["alpha", "alpha", "beta"], &ledger_db);
    storage_manager.commit(&schema_batch);

    let counts: std::collections::HashMap<String, u64> = ledger_db
        .get_event_key_counts()
        .await
        .unwrap()
        .into_iter()
        .collect();

    assert_eq!(counts.get("alpha"), Some(&2), "alpha should have count 2");
    assert_eq!(counts.get("beta"), Some(&1), "beta should have count 1");
    assert_eq!(counts.len(), 2, "should have exactly 2 distinct keys");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_event_key_counts_across_slots() {
    let temp_dir = tempfile::tempdir().unwrap();
    let mut storage_manager = SimpleLedgerStorageManager::new(temp_dir.path());
    let ledger_storage = storage_manager.create_ledger_storage();
    let ledger_db = LedgerDb::with_reader(ledger_storage).unwrap();

    // Slot 0: 1x "alpha", 1x "beta"
    let schema_batch = create_slot_with_keys(0, &["alpha", "beta"], &ledger_db);
    storage_manager.commit(&schema_batch);

    // Slot 1: 2x "alpha", 1x "gamma"
    let schema_batch = create_slot_with_keys(1, &["alpha", "alpha", "gamma"], &ledger_db);
    storage_manager.commit(&schema_batch);

    let counts: std::collections::HashMap<String, u64> = ledger_db
        .get_event_key_counts()
        .await
        .unwrap()
        .into_iter()
        .collect();

    assert_eq!(
        counts.get("alpha"),
        Some(&3),
        "alpha should accumulate across slots"
    );
    assert_eq!(counts.get("beta"), Some(&1));
    assert_eq!(counts.get("gamma"), Some(&1));
    assert_eq!(counts.len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_event_key_counts_after_rollback() {
    let temp_dir = tempfile::tempdir().unwrap();
    let mut storage_manager = SimpleLedgerStorageManager::new(temp_dir.path());
    let ledger_storage = storage_manager.create_ledger_storage();
    let db = storage_manager.get_db();
    let ledger_db = LedgerDb::with_reader(ledger_storage).unwrap();

    // Slot 0: 1x "alpha", 1x "beta"
    let schema_batch = create_slot_with_keys(0, &["alpha", "beta"], &ledger_db);
    storage_manager.commit(&schema_batch);

    // Slot 1: 2x "alpha", 1x "beta"
    let schema_batch = create_slot_with_keys(1, &["alpha", "alpha", "beta"], &ledger_db);
    storage_manager.commit(&schema_batch);

    // Before rollback: alpha=3, beta=2
    let counts: std::collections::HashMap<String, u64> = ledger_db
        .get_event_key_counts()
        .await
        .unwrap()
        .into_iter()
        .collect();
    assert_eq!(counts.get("alpha"), Some(&3));
    assert_eq!(counts.get("beta"), Some(&2));

    // Rollback slot 1
    LedgerDb::rollback_head_slot(db.clone()).unwrap();

    // After rollback: alpha=1, beta=1
    let counts: std::collections::HashMap<String, u64> = ledger_db
        .get_event_key_counts()
        .await
        .unwrap()
        .into_iter()
        .collect();
    assert_eq!(
        counts.get("alpha"),
        Some(&1),
        "alpha should be decremented after rollback"
    );
    assert_eq!(
        counts.get("beta"),
        Some(&1),
        "beta should be decremented after rollback"
    );

    // Rollback slot 0: all counts should go to zero (entries deleted)
    LedgerDb::rollback_head_slot(db.clone()).unwrap();

    let counts: std::collections::HashMap<String, u64> = ledger_db
        .get_event_key_counts()
        .await
        .unwrap()
        .into_iter()
        .collect();
    assert!(
        counts.is_empty(),
        "all event count entries should be deleted after full rollback"
    );
}

fn create_slot_schema_batch(slot_num: u64, ledger_db: &LedgerDb) -> SchemaBatch {
    let mut block = MockBlock::default();
    block.header.height = slot_num;

    let mut discarded_blobs = Vec::new();

    for i in 0..3 {
        let discarded_blob = DiscardedBlob {
            hash: HexHash::new([(slot_num + i) as u8; 32]),
            reason: BlobDiscardReason::OutOfCapacity,
        };
        discarded_blobs.push(discarded_blob);
    }

    let mut slot_commit = SlotCommit::<_, i32, TestTxReceiptContents>::new(block, discarded_blobs);

    // Add 2 batches per slot
    for batch_num in 0..2 {
        let mut tx_receipts = vec![];

        // Add 3 transactions per batch
        for tx_num in 0..3 {
            let mut out = [0u8; 32];
            out[..8].copy_from_slice(&u64::to_le_bytes(10 * batch_num + tx_num));
            let tx_hash = TxHash::new(out);

            let events = vec![
                StoredEvent::new("k1".as_bytes(), "v1".as_bytes(), tx_hash.0),
                StoredEvent::new("k2".as_bytes(), "v2".as_bytes(), tx_hash.0),
            ];

            tx_receipts.push(TransactionReceipt {
                tx_hash,
                body_to_save: None,
                events,
                receipt: TxEffect::Successful(0),
            });
        }

        let mut batch_hash: [u8; 32] = [0u8; 32];
        batch_hash[..8].copy_from_slice(&u64::to_le_bytes(10 * slot_num + batch_num));

        let batch_receipt = BatchReceipt {
            batch_hash,
            tx_receipts,
            ignored_tx_receipts: vec![],
            inner: batch_num as i32,
        };

        slot_commit.add_batch(batch_receipt);
    }

    ledger_db
        .materialize_slot(slot_commit, b"state-root")
        .unwrap()
}

/// A slot carrying no batches at all, which is what empties the number-indexed tables when
/// every slot in the retained window looks like this.
fn create_empty_slot_schema_batch(slot_num: u64, ledger_db: &LedgerDb) -> SchemaBatch {
    let mut block = MockBlock::default();
    block.header.height = slot_num;
    let slot_commit = SlotCommit::<_, i32, TestTxReceiptContents>::new(block, vec![]);
    ledger_db
        .materialize_slot(slot_commit, b"state-root")
        .unwrap()
}

/// Pruning must delete every slot below the cutoff and nothing at or above it. Each slot here
/// holds 2 batches x 3 transactions x 2 events, so the batch, transaction and event cutoffs
/// are all distinct from the slot cutoff and an off-by-one in deriving any of them shows up.
#[tokio::test]
async fn test_prune_up_to() {
    let temp_dir = tempfile::tempdir().unwrap();
    let mut storage_manager = SimpleLedgerStorageManager::new(temp_dir.path());
    let ledger_storage = storage_manager.create_ledger_storage();
    let db = storage_manager.get_db();
    let ledger_db = LedgerDb::with_reader(ledger_storage).unwrap();

    for slot_num in 0..6 {
        let schema_batch = create_slot_schema_batch(slot_num, &ledger_db);
        storage_manager.commit(&schema_batch);
    }
    assert!(LedgerDb::pruned_up_to(&db).unwrap().is_none());

    // Drive it one slot at a time: each pass must bound its own work and resume from the
    // recorded floor, so a backlog drains without ever building one huge write batch.
    let cutoff = SlotNumber::new(3);
    let mut stats = LedgerPruneStats::default();
    let mut passes = 0;
    loop {
        let pass = LedgerDb::prune_up_to(db.clone(), cutoff, 1, &[]).unwrap();
        passes += 1;
        assert_eq!(pass.slots, 1, "max_slots=1 must remove exactly one slot");
        assert_eq!(
            LedgerDb::pruned_up_to(&db).unwrap(),
            Some(SlotNumber::new(passes)),
            "the floor must advance by one slot per pass"
        );
        stats.slots += pass.slots;
        stats.batches += pass.batches;
        stats.transactions += pass.transactions;
        stats.events += pass.events;
        if !pass.more_to_prune {
            break;
        }
        assert!(passes < 10, "chunked pruning failed to terminate");
    }

    // 3 slots x 2 batches x 3 txs x 2 events, same totals a single pass would have deleted.
    assert_eq!(passes, 3);
    assert_eq!(stats.slots, 3);
    assert_eq!(stats.batches, 6);
    assert_eq!(stats.transactions, 18);
    assert_eq!(stats.events, 36);
    assert_eq!(LedgerDb::pruned_up_to(&db).unwrap(), Some(cutoff));

    // The floor the API reports: everything below a field was deleted, so a request for it is
    // answered differently from one for a number that was never assigned.
    let floor = ledger_db.pruned_floor().await.unwrap().unwrap();
    assert_eq!(
        (floor.slot, floor.batch, floor.tx, floor.event),
        (3, 6, 18, 36)
    );

    for slot_num in 0..3u64 {
        assert!(
            db.get::<SlotByNumber>(&SlotNumber::new(slot_num))
                .unwrap()
                .is_none(),
            "slot {slot_num} below the cutoff must be gone"
        );
    }
    for slot_num in 3..6u64 {
        assert!(
            db.get::<SlotByNumber>(&SlotNumber::new(slot_num))
                .unwrap()
                .is_some(),
            "slot {slot_num} at or above the cutoff must survive"
        );
    }

    // The head is untouched: pruning trims the tail, it does not move the tip.
    let (head_slot_number, _) = ledger_db.get_head_slot().unwrap().unwrap();
    assert_eq!(head_slot_number.get(), 5);

    // Events below the cutoff are gone and the retained ones still resolve.
    assert!(db.get::<EventByNumber>(&EventNumber(0)).unwrap().is_none());
    assert!(db.get::<EventByNumber>(&EventNumber(35)).unwrap().is_none());
    assert!(db.get::<EventByNumber>(&EventNumber(36)).unwrap().is_some());

    // Pruning below the oldest remaining slot is a no-op rather than an error.
    let again = LedgerDb::prune_up_to(db.clone(), SlotNumber::new(1), 100, &[]).unwrap();
    assert_eq!(again, Default::default());
    assert_eq!(LedgerDb::pruned_up_to(&db).unwrap(), Some(cutoff));

    // Compaction after a prune must leave the surviving rows readable.
    LedgerDb::compact_pruned_cfs(&db).unwrap();
    assert!(db
        .get::<SlotByNumber>(&SlotNumber::new(5))
        .unwrap()
        .is_some());
    assert!(db.get::<EventByNumber>(&EventNumber(36)).unwrap().is_some());
}

/// A hash shared with retained history keeps its lookup.
///
/// `SlotByHash` and `BatchByHash` hold one number per hash and the last write wins, so when
/// a pruned row and a retained row carry the same hash the mapping already names the
/// retained one. Deleting it because the pruned row had that hash loses the lookup for
/// history that is still here.
#[tokio::test(flavor = "multi_thread")]
async fn a_hash_shared_with_retained_history_keeps_its_mapping() {
    let temp_dir = tempfile::tempdir().unwrap();
    let mut storage_manager = SimpleLedgerStorageManager::new(temp_dir.path());
    let ledger_storage = storage_manager.create_ledger_storage();
    let db = storage_manager.get_db();
    let ledger_db = LedgerDb::with_reader(ledger_storage).unwrap();

    // Four slots, every one of them carrying the same slot hash and the same batch hash.
    let shared = [7u8; 32];
    for slot_num in 0..4 {
        let mut block = MockBlock::default();
        block.header.height = slot_num;
        block.header.hash = MockHash(shared);
        let mut slot = SlotCommit::<_, i32, TestTxReceiptContents>::new(block, vec![]);
        slot.add_batch(BatchReceipt::<i32, TestTxReceiptContents> {
            batch_hash: shared,
            tx_receipts: vec![],
            ignored_tx_receipts: vec![],
            inner: 0,
        });
        storage_manager.commit(&ledger_db.materialize_slot(slot, b"state-root").unwrap());
    }
    assert_eq!(
        db.get::<SlotByHash>(&shared).unwrap(),
        Some(SlotNumber::new(3))
    );
    assert_eq!(
        db.get::<BatchByHash>(&shared).unwrap(),
        Some(sov_db::schema::types::BatchNumber(3))
    );

    LedgerDb::prune_up_to(db.clone(), SlotNumber::new(3), 100, &[]).unwrap();

    assert_eq!(
        db.get::<SlotByHash>(&shared).unwrap(),
        Some(SlotNumber::new(3)),
        "the mapping names a retained slot and must survive"
    );
    assert_eq!(
        db.get::<BatchByHash>(&shared).unwrap(),
        Some(sov_db::schema::types::BatchNumber(3)),
        "the mapping names a retained batch and must survive"
    );
}

/// Emptying a table must not restart its numbering.
///
/// `get_next_items_numbers` reads the largest key in each table and falls back to zero when
/// there is none, which was safe while nothing ever deleted from the tail. A retained window
/// holding no batches empties `BatchByNumber`, `TxByNumber` and `EventByNumber` outright, and
/// the numbers would then be handed out a second time: a later slot's batch range would sit
/// below an earlier slot's, and the next pass would compute `to - from` with `to` the smaller
/// of the two. All it takes is a quiet spell longer than the retention window.
#[tokio::test(flavor = "multi_thread")]
async fn pruning_an_empty_window_does_not_reset_numbering() {
    let temp_dir = tempfile::tempdir().unwrap();
    let mut storage_manager = SimpleLedgerStorageManager::new(temp_dir.path());
    let ledger_storage = storage_manager.create_ledger_storage();
    let db = storage_manager.get_db();
    let ledger_db = LedgerDb::with_reader(ledger_storage).unwrap();

    for slot_num in 0..3 {
        storage_manager.commit(&create_slot_schema_batch(slot_num, &ledger_db));
    }
    for slot_num in 3..6 {
        storage_manager.commit(&create_empty_slot_schema_batch(slot_num, &ledger_db));
    }
    let before = ledger_db.get_next_items_numbers().unwrap();
    assert_eq!(
        (before.batch_number, before.tx_number, before.event_number),
        (6, 18, 36)
    );

    LedgerDb::prune_up_to(db.clone(), SlotNumber::new(3), 100, &[]).unwrap();
    ledger_db.replace_reader(storage_manager.create_ledger_storage());

    let after = ledger_db.get_next_items_numbers().unwrap();
    assert_eq!(
        (after.batch_number, after.tx_number, after.event_number),
        (before.batch_number, before.tx_number, before.event_number),
        "pruning must not change the next item numbers"
    );
    // The floor is what carries them, and it is exact rather than re-derived from rows the
    // pass deleted - those reads are what used to report tx and event as 0.
    let floor = ledger_db.pruned_floor().await.unwrap().unwrap();
    assert_eq!(
        (floor.slot, floor.batch, floor.tx, floor.event),
        (3, 6, 18, 36)
    );

    // A slot committed after the prune numbers above the floor, so nothing is reused.
    storage_manager.commit(&create_slot_schema_batch(6, &ledger_db));
    ledger_db.replace_reader(storage_manager.create_ledger_storage());
    let slot = ledger_db
        .get_slot_by_number::<i32, TestTxReceiptContents, TestEventKeyOnly>(
            SlotNumber::new(6),
            sov_rollup_interface::node::ledger_api::QueryMode::Compact,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(slot.batch_range, 6..8, "batch numbers must not be reused");

    // And the pass that follows does not underflow on `to - from`.
    storage_manager.commit(&create_empty_slot_schema_batch(7, &ledger_db));
    let stats = LedgerDb::prune_up_to(db, SlotNumber::new(7), 100, &[]).unwrap();
    assert_eq!(stats.slots, 4);
}

/// A hash whose earliest inclusion was pruned resolves to a retained one.
///
/// `TxByHash` is left behind by the pruner, so the index still names every inclusion of a
/// hash, pruned ones included. Resolving to the first number alone reported a retained
/// transaction as missing, and fetching the row it named panicked on an `unwrap`.
// Multi-threaded: the by-hash lookup uses `block_in_place`.
#[tokio::test(flavor = "multi_thread")]
async fn a_pruned_inclusion_resolves_to_a_retained_one() {
    let temp_dir = tempfile::tempdir().unwrap();
    let mut storage_manager = SimpleLedgerStorageManager::new(temp_dir.path());
    let ledger_storage = storage_manager.create_ledger_storage();
    let db = storage_manager.get_db();
    let ledger_db = LedgerDb::with_reader(ledger_storage).unwrap();

    // The fixture reuses its tx hashes across slots, so this hash is included once per slot:
    // tx numbers 0, 6, 12, 18, 24, 30.
    for slot_num in 0..6 {
        storage_manager.commit(&create_slot_schema_batch(slot_num, &ledger_db));
    }
    let hash = [0u8; 32];
    assert_eq!(
        ledger_db.get_tx_numbers_by_hash(&hash).await.unwrap(),
        vec![0, 6, 12, 18, 24, 30]
    );

    LedgerDb::prune_up_to(db.clone(), SlotNumber::new(3), 100, &[]).unwrap();

    let found = ledger_db
        .get_tx_by_hash::<TestTxReceiptContents, TestEventKeyOnly>(&hash, QueryMode::Compact)
        .await
        .unwrap();
    assert_eq!(
        found.map(|(number, _)| number),
        Some(18),
        "the oldest retained inclusion must be returned, not the pruned first one"
    );

    // The answer follows the floor as it advances. Slot 5 is the highest that exists, so
    // this prunes everything below it and leaves tx 30 as the only inclusion left.
    LedgerDb::prune_up_to(db.clone(), SlotNumber::new(5), 100, &[]).unwrap();
    let found = ledger_db
        .get_tx_by_hash::<TestTxReceiptContents, TestEventKeyOnly>(&hash, QueryMode::Compact)
        .await
        .unwrap();
    assert_eq!(found.map(|(number, _)| number), Some(30));
}

/// A retained key's events outlive the transactions that emitted them.
///
/// This is what lets a Hyperlane validator rebuild its merkle tree from
/// `MerkleTreeHook/InsertedIntoTree` after the history around it is gone: `/ledger/events/
/// by-key` reads `EventByKey` and then `EventByNumber`, and touches neither the transaction
/// nor the slot. The fixture alternates `k1` and `k2` within every transaction, so retaining
/// one of them leaves the pruned event numbers non-contiguous and the range delete has to be
/// split around each survivor.
// Multi-threaded: the by-key walk uses `block_in_place`.
#[tokio::test(flavor = "multi_thread")]
async fn retained_event_keys_outlive_their_transactions() {
    let temp_dir = tempfile::tempdir().unwrap();
    let mut storage_manager = SimpleLedgerStorageManager::new(temp_dir.path());
    let ledger_storage = storage_manager.create_ledger_storage();
    let db = storage_manager.get_db();
    let ledger_db = LedgerDb::with_reader(ledger_storage).unwrap();

    for slot_num in 0..6 {
        let schema_batch = create_slot_schema_batch(slot_num, &ledger_db);
        storage_manager.commit(&schema_batch);
    }

    let retain = [sov_rollup_interface::stf::EventKey::new(b"k1")];
    let stats = LedgerDb::prune_up_to(db.clone(), SlotNumber::new(3), 100, &retain).unwrap();

    assert_eq!(stats.slots, 3);
    assert_eq!(stats.transactions, 18);
    // 3 slots x 2 batches x 3 txs x 2 events, half of them under the retained key.
    assert_eq!(
        stats.events, 18,
        "retained events must not be counted as deleted"
    );

    // `k1` is the first event of each transaction, so it holds the even numbers.
    for number in 0..36u64 {
        let row = db.get::<EventByNumber>(&EventNumber(number)).unwrap();
        if number % 2 == 0 {
            assert!(row.is_some(), "retained event {number} must survive");
        } else {
            assert!(row.is_none(), "pruned event {number} must be gone");
        }
    }

    // Their transactions are gone all the same: retention is per event, not per transaction.
    for tx in 0..18u64 {
        assert!(
            db.get::<TxByNumber>(&TxNumber(tx)).unwrap().is_none(),
            "transaction {tx} below the cutoff must be pruned"
        );
    }

    // The point of all of it: the by-key walk still serves the orphaned events.
    let page = sov_db::ledger_db::event_helper::get_events_by_key_helper::<TestEventNumber>(
        &ledger_db, "k1", None, 100, None,
    )
    .await
    .unwrap();
    let returned: Vec<u64> = page.events_response.iter().map(|e| e.0).collect();
    assert_eq!(
        returned,
        (0..72u64).step_by(2).collect::<Vec<_>>(),
        "every k1 event must still be readable, pruned slots included"
    );

    // And the pruned key is absent from the index rather than resolving to deleted rows.
    let pruned = sov_db::ledger_db::event_helper::get_events_by_key_helper::<TestEventNumber>(
        &ledger_db, "k2", None, 100, None,
    )
    .await
    .unwrap();
    let returned: Vec<u64> = pruned.events_response.iter().map(|e| e.0).collect();
    assert_eq!(
        returned,
        (37..72u64).step_by(2).collect::<Vec<_>>(),
        "k2 must keep only what is at or above the cutoff"
    );

    // Compaction drops the tombstones around the survivors without taking them too.
    LedgerDb::compact_pruned_cfs(&db).unwrap();
    assert!(db.get::<EventByNumber>(&EventNumber(0)).unwrap().is_some());
    assert!(db.get::<EventByNumber>(&EventNumber(1)).unwrap().is_none());
}
