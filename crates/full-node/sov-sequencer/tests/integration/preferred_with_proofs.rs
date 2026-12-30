use sov_mock_da::BlockProducingConfig;
use sov_mock_zkvm::crypto::private_key::Ed25519PrivateKey;
use sov_modules_api::{RawTx, Runtime};
use sov_modules_stf_blueprint::GenesisParams;
use sov_stf_runner::processes::RollupProverConfig;
use sov_test_utils::runtime::genesis::zk::config::HighLevelZkGenesisConfig;
use sov_test_utils::{
    generate_zk_runtime_with_kernel, test_rollup::TestRollup, RtAgnosticBlueprint, TestSpec,
    TestUser, TEST_DEFAULT_MAX_FEE, TEST_MAX_BATCH_SIZE,
};
use sov_value_setter::{ValueSetter, ValueSetterConfig};
use tokio_stream::StreamExt;

use crate::utils::{new_test_rollup, tempdir_inside_codebase_dir, tx_set_value_with_gas};

generate_zk_runtime_with_kernel!(
    kernel_type: sov_kernels::soft_confirmations::SoftConfirmationsKernel<'a, S>,
    TestRuntime <= value_setter: ValueSetter<S>
);

type TestBlueprint = RtAgnosticBlueprint<TestSpec, TestRuntime<TestSpec>>;

fn create_genesis_params() -> (GenesisParams<GenesisConfig<TestSpec>>, TestUser<TestSpec>) {
    let genesis_config = HighLevelZkGenesisConfig::generate_with_additional_accounts(1);
    let admin = genesis_config.additional_accounts()[0].clone();

    let rt_genesis_config =
        <TestRuntime<TestSpec> as Runtime<TestSpec>>::GenesisConfig::from_minimal_config(
            genesis_config.into(),
            ValueSetterConfig {
                admin: admin.address(),
            },
        );

    (
        GenesisParams {
            runtime: rt_genesis_config,
        },
        admin,
    )
}

fn tx_set_value(key: &Ed25519PrivateKey, generation: u64, value_to_set: u64) -> RawTx {
    tx_set_value_with_gas::<TestRuntime<TestSpec>>(
        key,
        generation,
        value_to_set,
        None,
        TEST_DEFAULT_MAX_FEE,
    )
}

async fn create_test_rollup_with_prover() -> (TestRollup<TestBlueprint>, TestUser<TestSpec>) {
    let (genesis_params, admin) = create_genesis_params();
    let dir = tempdir_inside_codebase_dir();

    (
        new_test_rollup::<TestRuntime<TestSpec>>(
            dir.clone(),
            genesis_params
                .runtime
                .sequencer_registry
                .sequencer_config
                .seq_da_address,
            genesis_params,
            0,
            true,
            TEST_MAX_BATCH_SIZE,
            BlockProducingConfig::Manual,
            Some(RollupProverConfig::Prove),
            60,
            1000,
            None,
            0,
        )
        .await,
        admin,
    )
}

/// Test proof generation doesn't break the sequencer.
///
/// We run for 50 slots while submitting transactions  and ensure that some aggregated proofs were both produced and processed.
/// (Note that this test uses the mockzkvm, so these proofs are not resource intensive to produce.)
///
/// Aggregate proofs are generated automatically about once every 10 slots, so 50 slots gives us plenty of time to produce a few proofs *and land them on chain*.
/// Any errors should cause a panic in the meantime.
#[tokio::test(flavor = "multi_thread")]
async fn flaky_test_proof_generation_doesnt_break_sequencer() -> anyhow::Result<()> {
    let (test_rollup, admin) = create_test_rollup_with_prover().await;

    test_rollup.produce_enough_finalized_slots().await;
    test_rollup.wait_for_sequencer_ready().await.unwrap();

    let client = test_rollup.api_client().clone();
    let mut slot_subscription = client.subscribe_slots().await.unwrap();
    let mut aggregated_proofs = client.subscribe_aggregated_proof().await.unwrap();

    let mut proofs = 0usize;
    let mut tx_generation = 0u64;

    for _ in 0..50 {
        let tx = tx_set_value(&admin.private_key, tx_generation, tx_generation);

        // Retry sending the tx 10 times, with a 3 second delay between attempts.
        for attempt in 0..10 {
            match client.send_raw_tx_to_sequencer(&tx).await {
                Ok(_) => {
                    tx_generation += 1;
                    break;
                }
                Err(e) => {
                    let err_string = e.to_string();
                    let is_503 = err_string.contains("status: 503")
                        || err_string.contains("Service Unavailable");

                    if !is_503 || attempt == 9 {
                        anyhow::bail!(e);
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                }
            }
        }

        // Produce one block and wait for the corresponding slot notification.
        test_rollup.da_service.produce_block_now().await?;
        let _slot = slot_subscription.next().await.unwrap().unwrap();

        while let Ok(Some(Ok(_proof))) = tokio::time::timeout(
            std::time::Duration::from_millis(150),
            aggregated_proofs.next(),
        )
        .await
        {
            proofs += 1;
        }

        if proofs > 1 {
            break;
        }
    }
    assert!(proofs > 1, "Expected at least 2 proofs, got {proofs}");

    Ok(())
}

/// Regression test for #3140: duplicate pending proof blobs submitted before and after a
/// preferred sequencer restart must be deduplicated so only one proof is persisted, replayed,
/// and escrowed when the next block starts.
#[tokio::test(flavor = "multi_thread")]
async fn test_duplicate_pending_proof_deduplicated_across_restart_and_escrowed_once(
) -> anyhow::Result<()> {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::Arc;
    use std::time::Duration;

    use sov_db::ledger_db::LedgerDb;
    use sov_mock_da::{MockBlob, MockBlockHeader, MockDaService};
    use sov_modules_api::capabilities::TransactionAuthenticator;
    use sov_modules_api::{Amount, ExecutionContext, Gas, GasSpec, StateTransitionFunction};
    use sov_modules_stf_blueprint::StfBlueprint;
    use sov_rollup_full_node_interface::StateUpdateInfo;
    use sov_rollup_interface::common::SlotNumber;
    use sov_rollup_interface::da::RelevantBlobs;
    use sov_rollup_interface::node::SyncStatus;
    use sov_sequencer::preferred::{
        PreferredSequencer, PreferredSequencerConfig, RecoveryStrategy,
    };
    use sov_sequencer::{
        ProofBlobSender, Sequencer, SequencerConfig, SerializedProofWithDetailsBytes,
    };
    use sov_shutdown::PrimaryShutdownController;
    use sov_test_utils::storage::{SimpleLedgerStorageManager, SimpleStorageManager};
    use sov_test_utils::TestStorageSpec;
    use tokio::sync::watch;

    let (mut genesis_params, admin) = create_genesis_params();
    let seq_rollup_address = genesis_params
        .runtime
        .sequencer_registry
        .sequencer_config
        .seq_rollup_address;
    let seq_da_address = genesis_params
        .runtime
        .sequencer_registry
        .sequencer_config
        .seq_da_address;

    // Give the preferred sequencer enough stake for exactly 1 batch + 1 proof escrow.
    // If duplicate pending proofs are not deduplicated, replaying >= 2 proofs panics on
    // `escrow_funds_for_preferred_sequencer` when starting the block.
    let standard_gas_escrow = <TestSpec as GasSpec>::max_tx_check_costs()
        .checked_value(<TestSpec as GasSpec>::initial_base_fee_per_gas())
        .expect("initial gas escrow must not overflow");
    genesis_params.runtime.sequencer_registry.minimum_bond = Amount::ZERO;
    genesis_params
        .runtime
        .sequencer_registry
        .sequencer_config
        .seq_bond = standard_gas_escrow
        .checked_mul(Amount::from(2u64))
        .expect("2x escrow must not overflow");

    let mut storage_manager = SimpleStorageManager::<TestStorageSpec>::new();
    let genesis_storage = storage_manager.create_storage();
    let stf = StfBlueprint::<TestSpec, TestRuntime<TestSpec>>::new();
    let (genesis_root, change_set) =
        stf.init_chain(&Default::default(), genesis_storage, genesis_params);
    storage_manager.commit(change_set);

    // Advance one empty DA slot so the kernel records a visible hash for height 1.
    let block_header = MockBlockHeader::from_height(1);
    let mut blobs = RelevantBlobs::<MockBlob> {
        proof_blobs: vec![],
        batch_blobs: vec![],
    };
    let slot_result = stf.apply_slot(
        &genesis_root,
        storage_manager.create_storage(),
        Default::default(),
        &block_header,
        blobs.as_iters(),
        ExecutionContext::Node,
    );
    storage_manager.commit(slot_result.change_set);
    let storage = storage_manager.create_storage();

    let storage_dir = tempdir_inside_codebase_dir();
    let ledger_db = LedgerDb::with_reader(
        SimpleLedgerStorageManager::new(storage_dir.path()).create_ledger_storage(),
    )?;

    let initial_info = StateUpdateInfo {
        storage,
        ledger_reader: ledger_db.clone_reader(),
        next_event_number: 0,
        next_tx_number: 0,
        slot_number: SlotNumber::new(1),
        latest_finalized_slot_number: SlotNumber::new(1),
        sync_status: SyncStatus::Synced {
            synced_da_height: 1,
        },
    };

    let build_config = || SequencerConfig {
        automatic_batch_production: false,
        max_allowed_node_distance_behind: 100,
        dropped_tx_ttl_secs: 60,
        rollup_address: seq_rollup_address,
        admin_addresses: vec![],
        sequencer_kind_config: PreferredSequencerConfig {
            recovery_strategy: RecoveryStrategy::TryToSave,
            disable_state_root_consistency_checks: true,
            ideal_lag_behind_finalized_slot: 0,
            ..PreferredSequencerConfig::default()
        },
        max_batch_size_bytes: TEST_MAX_BATCH_SIZE,
        max_concurrent_batch_blobs: 10,
        blob_processing_timeout_secs: 60,
        extension: None,
    };

    let wait_ready = |seq: PreferredSequencer<TestSpec, TestRuntime<TestSpec>, MockDaService>| async move {
        let mut last_err = None;
        let res = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match seq.is_ready().await {
                    Ok(()) => return,
                    Err(e) => {
                        last_err = Some(e);
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            }
        })
        .await;
        if res.is_err() {
            panic!("preferred sequencer did not become ready in time; last_err={last_err:?}");
        }
    };

    let duplicate_proof =
        SerializedProofWithDetailsBytes(Arc::from(b"duplicate-proof-payload".as_slice()));
    let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);

    // 1. First run: submit the exact same proof blob twice before any batch starts, then shut down.
    {
        let shutdown = PrimaryShutdownController::new();
        let (tx, rx) = watch::channel(initial_info.clone());
        let da = MockDaService::new(seq_da_address);
        let mut proof_posted_rx = da.subscribe_proof_posted();
        let (seq, handles) =
            PreferredSequencer::<TestSpec, TestRuntime<TestSpec>, MockDaService>::create(
                da,
                rx,
                storage_dir.path(),
                build_config(),
                10,
                ledger_db.clone(),
                ledger_db.clone(),
                shutdown.clone(),
                None,
                bind_addr,
            )
            .await?;

        tx.send(initial_info.clone()).unwrap();
        wait_ready(seq.clone()).await;

        seq.produce_and_publish_proof_blob(duplicate_proof.clone())
            .await?;
        seq.produce_and_publish_proof_blob(duplicate_proof.clone())
            .await?;

        // Deterministically wait for the first proof blob to be persisted to RocksDB and published
        // to MockDaService (the side-effects task writes to RocksDB before publishing to DA).
        tokio::time::timeout(Duration::from_secs(5), proof_posted_rx.recv())
            .await
            .expect("timed out waiting for first proof blob to be posted")
            .expect("proof_posted channel closed unexpectedly");

        // Ensure the duplicate submission did not publish a second proof blob.
        assert!(
            matches!(
                proof_posted_rx.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ),
            "duplicate proof blob must not be published a second time"
        );

        shutdown.shutdown();
        for handle in handles {
            let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
        }
    }

    // 2. Restart on the same storage directory, submit the same proof blob a third time,
    //    then start a block by submitting a transaction.
    {
        let shutdown = PrimaryShutdownController::new();
        let (tx, rx) = watch::channel(initial_info.clone());
        let da = MockDaService::new(seq_da_address);
        let mut proof_posted_rx = da.subscribe_proof_posted();
        let (seq, handles) =
            PreferredSequencer::<TestSpec, TestRuntime<TestSpec>, MockDaService>::create(
                da,
                rx,
                storage_dir.path(),
                build_config(),
                10,
                ledger_db.clone(),
                ledger_db.clone(),
                shutdown.clone(),
                None,
                bind_addr,
            )
            .await?;

        tx.send(initial_info.clone()).unwrap();
        wait_ready(seq.clone()).await;

        // Resubmit the exact same proof after restart (as the prover does on restart).
        seq.produce_and_publish_proof_blob(duplicate_proof.clone())
            .await?;

        // Submit a valid transaction to trigger starting a rollup block and replaying pending proofs.
        // With stake == 2 * standard_gas_escrow:
        // - If >= 2 proofs were replayed, block start panics in escrow_funds_for_preferred_sequencer.
        // - Below we also assert that the post-block-start stake reflects exactly 1 batch + 1 proof escrow.
        let tx = tx_set_value(&admin.private_key, 0, 42);
        let baked_tx =
            <<TestRuntime<TestSpec> as Runtime<TestSpec>>::Auth as TransactionAuthenticator<
                TestSpec,
            >>::encode_with_standard_auth(tx);
        seq.accept_tx(baked_tx, IpAddr::V4(Ipv4Addr::LOCALHOST))
            .await
            .map_err(|e| anyhow::anyhow!("accept_tx failed: {e:?}"))?;

        // The 3rd (post-restart) duplicate submission must not have been published to DA.
        assert!(
            matches!(
                proof_posted_rx.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ),
            "post-restart duplicate proof blob must not be published to DA"
        );

        // Verify via ApiState that the replayed proof actually ran and consumed gas from its escrow.
        // Initial stake was 2 * standard_gas_escrow:
        // - The open batch holds 1 * standard_gas_escrow (unrefunded until batch close).
        // - If 0 proofs had been replayed, remaining stake would equal exactly standard_gas_escrow.
        // - Because 1 proof was replayed, it escrowed the 2nd standard_gas_escrow, paid its
        //   pre-execution check fee, and refunded the remainder, leaving strictly less than
        //   standard_gas_escrow.
        // Combined with accept_tx succeeding (at most 1 proof escrowed), this proves exactly 1
        // proof was replayed and escrowed.
        let api_state = seq.api_state();
        let runtime = TestRuntime::<TestSpec>::default();
        let mut checkpoint_rx = api_state.checkpoint_receiver();
        let remaining_stake = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let mut accessor = api_state.default_api_state_accessor();
                let bal = runtime
                    .sequencer_registry
                    .get_sender_balance_via_api(&seq_da_address, &mut accessor);
                if bal.is_some_and(|b| b < standard_gas_escrow) {
                    return bal;
                }
                if checkpoint_rx.changed().await.is_err() {
                    return bal;
                }
            }
        })
        .await
        .unwrap_or_else(|_| {
            let mut accessor = api_state.default_api_state_accessor();
            runtime
                .sequencer_registry
                .get_sender_balance_via_api(&seq_da_address, &mut accessor)
        });
        assert!(
            remaining_stake.is_some_and(|b| b < standard_gas_escrow),
            "expected remaining stake ({remaining_stake:?}) to be strictly less than standard_gas_escrow ({standard_gas_escrow}), proving 1 proof was replayed and charged from its escrow"
        );

        shutdown.shutdown();
        for handle in handles {
            let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
        }
    }

    Ok(())
}
