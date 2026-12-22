//! A node running the preferred sequencer and a node running a registered, non-preferred
//! standard sequencer, side by side on the same mock DA layer.

use std::collections::HashSet;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures::{FutureExt, StreamExt};
use sov_api_spec::types::{self as api_types, IntOrHash, TxReceiptResult};
use sov_mock_da::{BlockProducingConfig, MockAddress};
use sov_modules_api::{Amount, RawTx, Runtime};
use sov_modules_stf_blueprint::GenesisParams;
use sov_rollup_interface::TxHash;
use sov_sequencer::SequencerKindConfig;
use sov_test_utils::runtime::genesis::optimistic::HighLevelOptimisticGenesisConfig;
use sov_test_utils::test_rollup::{GenesisSource, RollupBuilder, TestRollup};
use sov_test_utils::{
    generate_optimistic_runtime_with_kernel, RtAgnosticBlueprint, TestSequencer, TestSpec,
    TestUser, TEST_FINALIZATION_BLOCKS,
};

use crate::utils::{encode_call, tempdir_inside_codebase_dir};

generate_optimistic_runtime_with_kernel!(
    TestRuntime <=
    kernel_type: sov_kernels::soft_confirmations::SoftConfirmationsKernel<'a, S>,
    modules: [],
);

type S = TestSpec;
type RT = TestRuntime<S>;
type TestBlueprint = RtAgnosticBlueprint<S, RT>;

const STANDARD_SEQUENCER_DA_ADDRESS: MockAddress = MockAddress::new([0x5e; 32]);

struct SideBySide {
    preferred: TestRollup<TestBlueprint>,
    standard: TestRollup<TestBlueprint>,
    /// The genesis (preferred) sequencer.
    preferred_operator: TestSequencer<S>,
    /// The account that sent `preferred_tx_hash` with generation 0.
    preferred_sender: TestUser<S>,
    /// Transfer sent through the preferred sequencer, by an account that touches nothing else.
    preferred_tx_hash: TxHash,
    /// Two transfers sent through the standard sequencer after it got registered, by an account
    /// that touches nothing else. Two, so they land in one multi-tx batch.
    standard_tx_hashes: [TxHash; 2],
    /// The preferred sequencer's own soft-confirmations, subscribed to before the standard
    /// transfers were sent.
    preferred_tx_stream:
        futures::stream::BoxStream<'static, anyhow::Result<api_types::ApiAcceptedTx>>,
}

fn create_genesis_params() -> (
    GenesisParams<GenesisConfig<S>>,
    TestSequencer<S>,
    Vec<TestUser<S>>,
) {
    let genesis_config =
        HighLevelOptimisticGenesisConfig::generate().add_accounts_with_default_balance(5);
    let sequencer = genesis_config.initial_sequencer.clone();
    let users = genesis_config.additional_accounts().to_vec();
    let runtime = <RT as Runtime<S>>::GenesisConfig::from_minimal_config(genesis_config.into());
    (GenesisParams { runtime }, sequencer, users)
}

fn rotate_da_address(sequencer: &TestSequencer<S>, generation: u64) -> RawTx {
    encode_call::<RT>(
        &sequencer.user_info.private_key,
        generation,
        &TestRuntimeCall::SequencerRegistry(
            sov_test_utils::sov_sequencer_registry::CallMessage::UpdateDaAddress {
                old_da_address: sequencer.da_address,
                new_da_address: MockAddress::new([0x7a; 32]),
            },
        ),
    )
}

/// Starts a lone, ready preferred sequencer node and returns it with its genesis sequencer.
async fn start_preferred_node(with_prover: bool) -> (TestRollup<TestBlueprint>, TestSequencer<S>) {
    let dir = tempdir_inside_codebase_dir();
    let (genesis_params, sequencer, _) = create_genesis_params();
    let builder = RollupBuilder::<TestBlueprint>::new(
        GenesisSource::CustomParams(genesis_params),
        BlockProducingConfig::Manual,
        TEST_FINALIZATION_BLOCKS,
    )
    .set_config(|c| c.storage = sov_test_utils::test_rollup::StoragePath::Tmp(dir))
    .set_da_config(|c| c.sender_address = sequencer.da_address);
    let builder = if with_prover {
        builder.enable_prover()
    } else {
        builder
    };
    let preferred = builder.start().await.unwrap();
    preferred.produce_enough_finalized_slots().await;
    preferred.wait_for_sequencer_ready().await.unwrap();
    (preferred, sequencer)
}

fn transfer(sender: &TestUser<S>, recipient: &TestUser<S>, generation: u64) -> RawTx {
    encode_call::<RT>(
        &sender.private_key,
        generation,
        &TestRuntimeCall::Bank(sov_test_utils::sov_bank::CallMessage::Transfer {
            to: recipient.address(),
            coins: sov_test_utils::runtime::Coins {
                amount: Amount::new(0x1234),
                token_id: sov_test_utils::runtime::config_gas_token_id(),
            },
        }),
    )
}

async fn accept_tx(client: &sov_api_spec::Client, tx: &RawTx) -> TxHash {
    client
        .send_raw_tx_to_sequencer(tx)
        .await
        .expect("sequencer should accept the transaction")
        .id
        .parse()
        .unwrap()
}

/// Returns `None` while the node hasn't executed the transaction yet.
async fn ledger_tx(
    rollup: &TestRollup<TestBlueprint>,
    tx_hash: &TxHash,
) -> Option<api_types::LedgerTx> {
    let hash = tx_hash.to_string().parse().unwrap();
    match rollup
        .api_client()
        .get_tx_by_id(&IntOrHash::Hash(hash), None)
        .await
    {
        Ok(response) => Some(response.into_inner()),
        Err(e) if e.status() == Some(axum::http::StatusCode::NOT_FOUND) => None,
        Err(e) => panic!("failed to query tx {tx_hash}: {e}"),
    }
}

async fn slot_number_containing(rollup: &TestRollup<TestBlueprint>, tx_hash: &TxHash) -> u64 {
    let tx = ledger_tx(rollup, tx_hash).await.unwrap();
    rollup
        .api_client()
        .get_batch_by_id(&IntOrHash::Integer(tx.batch_number), None)
        .await
        .unwrap()
        .into_inner()
        .slot_number
}

/// Produces DA blocks through the preferred node (the only block producer on the shared layer)
/// until `done` returns true. Fails if either node crashes, including while `done` is evaluated.
async fn produce_blocks_until<F, Fut>(
    preferred: &TestRollup<TestBlueprint>,
    standard: &TestRollup<TestBlueprint>,
    description: &str,
    mut done: F,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    preferred
        .wait_for_condition(
            || {
                let done = done();
                async move {
                    let done = done.await;
                    anyhow::ensure!(
                        !preferred.is_rollup_crashed() && !standard.is_rollup_crashed(),
                        "a node crashed while waiting for {description}"
                    );
                    if !done {
                        preferred.tenderly_produce_blocks(1).await?;
                        // Two nodes on one machine process slots slower than blocks are
                        // produced. Without waiting, the lag grows until the preferred
                        // sequencer pauses as `Syncing`.
                        for node in [preferred, standard] {
                            node.wait_for_node_synced().await?;
                        }
                    }
                    Ok(done)
                }
            },
            description,
        )
        .await
        .unwrap();
}

/// Starts both nodes, registers the standard sequencer through the preferred one, then sends one
/// transfer through each sequencer and waits until both nodes have executed both.
///
/// Every account involved (operator, the two senders, the two recipients) is distinct, so the
/// two sequencers never contend on nonces or balances.
async fn run_side_by_side() -> SideBySide {
    let preferred_dir = tempdir_inside_codebase_dir();
    let standard_dir = tempdir_inside_codebase_dir();
    let (genesis_params, preferred_operator, users) = create_genesis_params();
    let preferred_seq_config = &genesis_params.runtime.sequencer_registry.sequencer_config;
    let (preferred_da_address, sequencer_bond) = (
        preferred_seq_config.seq_da_address,
        preferred_seq_config.seq_bond,
    );
    let [standard_operator, preferred_sender, standard_sender, preferred_recipient, standard_recipient] =
        &users[..]
    else {
        panic!("expected 5 genesis accounts");
    };

    let preferred = RollupBuilder::<TestBlueprint>::new(
        GenesisSource::CustomParams(genesis_params.clone()),
        BlockProducingConfig::Manual,
        TEST_FINALIZATION_BLOCKS,
    )
    .set_config(|c| {
        c.storage = sov_test_utils::test_rollup::StoragePath::Tmp(preferred_dir);
        let SequencerKindConfig::Preferred(p) = &mut c.sequencer_config else {
            unreachable!("Default config is preferred");
        };
        p.ideal_lag_behind_finalized_slot = 3;
    })
    .set_da_config(|c| c.sender_address = preferred_da_address)
    .start()
    .await
    .unwrap();
    preferred.produce_enough_finalized_slots().await;
    preferred.wait_for_sequencer_ready().await.unwrap();

    let da_layer = preferred.da_service.da_layer();
    let standard = RollupBuilder::<TestBlueprint>::new(
        GenesisSource::CustomParams(genesis_params),
        BlockProducingConfig::Manual,
        TEST_FINALIZATION_BLOCKS,
    )
    .set_config(|c| {
        c.storage = sov_test_utils::test_rollup::StoragePath::Tmp(standard_dir);
        c.sequencer_address = standard_operator.address().to_string();
    })
    .set_da_config(|c| {
        c.da_layer = Some(da_layer);
        c.sender_address = STANDARD_SEQUENCER_DA_ADDRESS;
    })
    .with_standard_sequencer()
    .start()
    .await
    .unwrap();
    standard.wait_for_node_synced().await.unwrap();

    let register_tx = encode_call::<RT>(
        &standard_operator.private_key,
        0,
        &TestRuntimeCall::SequencerRegistry(
            sov_test_utils::sov_sequencer_registry::CallMessage::Register {
                da_address: STANDARD_SEQUENCER_DA_ADDRESS,
                // A bond at the registry minimum is too small to cover batch gas reservations, so
                // match the genesis sequencer.
                amount: sequencer_bond,
            },
        ),
    );
    let register_hash = accept_tx(preferred.api_client(), &register_tx).await;
    preferred.force_close_batch().await.unwrap();
    produce_blocks_until(
        &preferred,
        &standard,
        "registration to execute on the standard node",
        || async { ledger_tx(&standard, &register_hash).await.is_some() },
    )
    .await;
    assert_eq!(
        ledger_tx(&standard, &register_hash).await.unwrap().receipt.result,
        TxReceiptResult::Successful,
        "standard sequencer registration must succeed, otherwise its batches go down the unregistered path"
    );

    // Live stream only: the sequencer emits its own results, never ones copied from the node's ledger.
    let preferred_tx_stream = preferred
        .api_client()
        .subscribe_to_txs(None)
        .await
        .expect("should subscribe to preferred sequencer txs");
    let mut standard_tx_hashes = Vec::new();
    for generation in 0..2 {
        standard_tx_hashes.push(
            accept_tx(
                standard.api_client(),
                &transfer(standard_sender, standard_recipient, generation),
            )
            .await,
        );
    }
    let standard_tx_hashes: [TxHash; 2] = standard_tx_hashes.try_into().unwrap();
    let preferred_tx_hash = accept_tx(
        preferred.api_client(),
        &transfer(preferred_sender, preferred_recipient, 0),
    )
    .await;
    preferred.force_close_batch().await.unwrap();
    produce_blocks_until(
        &preferred,
        &standard,
        "both transfers to execute on both nodes",
        || async {
            for node in [&preferred, &standard] {
                for hash in std::iter::once(&preferred_tx_hash).chain(&standard_tx_hashes) {
                    if ledger_tx(node, hash).await.is_none() {
                        return false;
                    }
                }
            }
            true
        },
    )
    .await;

    SideBySide {
        preferred,
        standard,
        preferred_operator,
        preferred_sender: preferred_sender.clone(),
        preferred_tx_hash,
        standard_tx_hashes,
        preferred_tx_stream,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn txs_from_both_sequencers_succeed_on_both_nodes() {
    let run = run_side_by_side().await;

    for (node_name, node) in [("preferred", &run.preferred), ("standard", &run.standard)] {
        for (seq_name, hash) in std::iter::once(("preferred", &run.preferred_tx_hash))
            .chain(run.standard_tx_hashes.iter().map(|h| ("standard", h)))
        {
            assert_eq!(
                ledger_tx(node, hash).await.unwrap().receipt.result,
                TxReceiptResult::Successful,
                "tx sent through the {seq_name} sequencer should succeed on the {node_name} node"
            );
        }
    }
}

/// The preferred sequencer replays non-preferred batches and checks its state root against the
/// node's, panicking on mismatch. Both happen when it processes the node's state update, which can
/// be after the node's ledger already shows the transaction, so wait for that update explicitly.
#[tokio::test(flavor = "multi_thread")]
async fn preferred_sequencer_stays_ready_after_non_preferred_batch() {
    let run = run_side_by_side().await;
    let target_slot = slot_number_containing(&run.preferred, &run.standard_tx_hashes[0]).await;
    let mut state_updates = run
        .preferred
        .subscribe_state_updates()
        .await
        .expect("should subscribe to preferred sequencer state updates");

    // The sequencer processes slots in order, so any update at or past `target_slot` means it has
    // processed `target_slot`.
    produce_blocks_until(
        &run.preferred,
        &run.standard,
        "the preferred sequencer to process the slot with the non-preferred batch",
        || {
            let mut reached = false;
            while let Some(notification) = state_updates.next().now_or_never() {
                let notification = notification
                    .expect("state update stream ended")
                    .expect("state update notification should deserialize");
                reached |= notification.slot_number.get() >= target_slot;
            }
            std::future::ready(reached)
        },
    )
    .await;

    assert!(
        run.preferred.is_sequencer_ready().await,
        "preferred sequencer should stay ready after replaying a non-preferred batch"
    );
}

/// The preferred sequencer executes non-preferred batches itself, and its next state update
/// overwrites the result with the node's, so a divergence (e.g. in escrow accounting) does not
/// crash it. Check its own soft-confirmations of the non-preferred transfers instead.
#[tokio::test(flavor = "multi_thread")]
async fn preferred_sequencer_soft_confirms_non_preferred_txs() {
    let mut run = run_side_by_side().await;
    let first_tx = ledger_tx(&run.preferred, &run.standard_tx_hashes[0])
        .await
        .unwrap();
    let second_tx = ledger_tx(&run.preferred, &run.standard_tx_hashes[1])
        .await
        .unwrap();
    assert_eq!(
        first_tx.batch_number, second_tx.batch_number,
        "standard transfers must share a batch to exercise multi-transaction escrow accounting"
    );

    let mut pending: HashSet<String> = run
        .standard_tx_hashes
        .iter()
        .map(|hash| hash.to_string())
        .collect();

    while !pending.is_empty() {
        let tx = tokio::time::timeout(Duration::from_secs(10), run.preferred_tx_stream.next())
            .await
            .unwrap_or_else(|_| {
                panic!("preferred sequencer never soft-confirmed non-preferred txs {pending:?}")
            })
            .expect("preferred sequencer tx stream ended")
            .expect("tx notification should deserialize");
        if pending.remove(&*tx.id) {
            assert_eq!(
                tx.receipt.result,
                TxReceiptResult::Successful,
                "non-preferred tx {:?} should succeed in the preferred sequencer, as it does on the node",
                tx.id
            );
        }
    }
}

/// The preferred sequencer applies its own `UpdateDaAddress` locally before the batch reaches DA.
/// It must refuse new batches from then on but keep running: shutting down could drop the
/// rotation batch and leave the registry on the old address.
#[tokio::test(flavor = "multi_thread")]
async fn preferred_sequencer_keeps_publishing_after_rotating_its_own_da_address() {
    let (preferred, sequencer) = start_preferred_node(false).await;

    let rotation_tx = accept_tx(preferred.api_client(), &rotate_da_address(&sequencer, 0)).await;
    preferred.force_close_batch().await.unwrap();

    // DA blocks are produced manually, so the rotation batch has not landed yet.
    let err = preferred
        .api_client()
        .send_raw_tx_to_sequencer(&rotate_da_address(&sequencer, 1))
        .await
        .expect_err("the node must not soft-confirm after its DA address was rotated away");
    let sov_api_spec::Error::ErrorResponse(response) = err else {
        panic!("unexpected error: {err:?}");
    };
    assert_eq!(
        response.status(),
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(
        response.message.contains("rotated its DA address"),
        "{response:?}"
    );

    preferred
        .wait_for_txs_on_da(
            &std::collections::BTreeSet::from([rotation_tx]),
            0,
            std::time::Duration::from_secs(10),
        )
        .await
        .unwrap();
    assert!(
        !preferred.primary_shutdown.is_triggered(),
        "the node must keep running until its rotation batch has landed on DA"
    );
}

/// After rotating its own DA address the preferred sequencer rejects transactions, so the
/// readiness endpoint must not report it as ready.
#[tokio::test(flavor = "multi_thread")]
async fn preferred_sequencer_is_not_ready_after_rotating_its_own_da_address() {
    let (preferred, sequencer) = start_preferred_node(false).await;

    accept_tx(preferred.api_client(), &rotate_da_address(&sequencer, 0)).await;
    preferred.force_close_batch().await.unwrap();

    assert!(
        !preferred.is_sequencer_ready().await,
        "the readiness endpoint must report not ready once the DA address was rotated away"
    );
}

/// Attestations submitted after the preferred sequencer rotated its own DA address would be
/// signed with the retired key and dropped on chain, so the node must not publish them.
#[tokio::test(flavor = "multi_thread")]
async fn preferred_sequencer_publishes_no_proofs_after_rotating_its_own_da_address() {
    use sov_rollup_interface::node::da::DaService;

    let (preferred, sequencer) = start_preferred_node(true).await;

    let produce_block = || async {
        preferred.da_service.produce_block_now().await.unwrap();
        preferred.wait_for_node_synced().await.unwrap();
        // Lets the attestation for the new slot reach the DA mempool.
        tokio::time::sleep(Duration::from_millis(300)).await;
        preferred
            .da_service
            .get_head_block_header()
            .await
            .unwrap()
            .height
    };
    let da_service = &preferred.da_service;
    let proofs_at = |height| async move {
        da_service
            .get_block_at(height)
            .await
            .unwrap()
            .proof_blobs
            .len()
    };

    // The check below is meaningless unless attestations reach DA before the rotation.
    let mut proofs_before_rotation = 0;
    for _ in 0..30 {
        proofs_before_rotation = proofs_at(produce_block().await).await;
        if proofs_before_rotation > 0 {
            break;
        }
    }
    assert!(
        proofs_before_rotation > 0,
        "attestations must reach DA before the rotation"
    );

    accept_tx(preferred.api_client(), &rotate_da_address(&sequencer, 0)).await;
    preferred.force_close_batch().await.unwrap();

    // Attestations admitted before the rotation may still be in flight.
    for _ in 0..2 {
        produce_block().await;
    }
    for _ in 0..5 {
        let height = produce_block().await;
        assert_eq!(
            proofs_at(height).await,
            0,
            "a proof was published at DA height {height} after the DA address was rotated away"
        );
    }
}

/// A rotation of the preferred sequencer's DA address can be submitted through another sequencer,
/// which is the recovery path when the DA key is compromised. The preferred node executes that
/// batch itself, so it must stop producing and keep running, as after its own rotation.
#[tokio::test(flavor = "multi_thread")]
async fn preferred_sequencer_stops_producing_after_rotation_through_standard_sequencer() {
    use sov_modules_api::capabilities::TransactionAuthenticator;
    use sov_rollup_interface::node::da::DaService;

    let run = run_side_by_side().await;
    let rotation = <RT as Runtime<S>>::Auth::encode_with_standard_auth(rotate_da_address(
        &run.preferred_operator,
        0,
    ));
    let rotation_hash = <RT as Runtime<S>>::Auth::compute_tx_hash(&rotation).unwrap();
    // Posted from the standard sequencer's DA address directly: the standard sequencer node
    // assembles a single batch per process, which `run_side_by_side` already used.
    run.standard
        .da_service
        .send_transaction(&borsh::to_vec(&vec![rotation]).unwrap())
        .await
        .await
        .unwrap()
        .unwrap();

    // The preferred sequencer keeps producing batches until it refuses, so it has batches in
    // flight when its DA address is rotated away. `run_side_by_side` used generation 0.
    let generation = AtomicU64::new(1);
    let next_transfer = || {
        transfer(
            &run.preferred_sender,
            &run.preferred_operator.user_info,
            generation.fetch_add(1, Ordering::Relaxed),
        )
    };
    produce_blocks_until(
        &run.preferred,
        &run.standard,
        "the preferred sequencer to refuse transactions because of the rotation",
        || async {
            match run
                .preferred
                .api_client()
                .send_raw_tx_to_sequencer(&next_transfer())
                .await
            {
                Ok(_) => {
                    run.preferred.force_close_batch().await.unwrap();
                    false
                }
                Err(error) => error.to_string().contains("rotated its DA address"),
            }
        },
    )
    .await;

    produce_blocks_until(
        &run.preferred,
        &run.standard,
        "the rotation to execute on the preferred node",
        || async { ledger_tx(&run.preferred, &rotation_hash).await.is_some() },
    )
    .await;
    assert_eq!(
        ledger_tx(&run.preferred, &rotation_hash)
            .await
            .unwrap()
            .receipt
            .result,
        TxReceiptResult::Successful,
    );

    // The node replays its unpublished batches on every state update. Let it process the slots
    // after the rotation: `produce_blocks_until` fails if either node crashes meanwhile.
    let slots_after_rotation = AtomicU64::new(0);
    produce_blocks_until(
        &run.preferred,
        &run.standard,
        "the preferred node to process slots after the rotation",
        || std::future::ready(slots_after_rotation.fetch_add(1, Ordering::Relaxed) >= 5),
    )
    .await;
    assert!(
        !run.preferred.is_sequencer_ready().await,
        "the preferred sequencer must stay not ready until it is restarted with the new key"
    );
}
