use std::str::FromStr;

use base64::prelude::*;
use borsh::BorshDeserialize;
use sov_api_spec::types;
use sov_mock_da::storable::StorableMockDaService;
use sov_modules_api::capabilities::UniquenessData;
use sov_modules_api::prelude::*;
use sov_modules_api::transaction::{Transaction, UnsignedTransaction};
use sov_modules_api::{Address, BlobReaderTrait, CredentialId, DispatchCall, FullyBakedTx, RawTx};
use sov_paymaster::PaymasterPolicyInitializer;
use sov_rollup_interface::crypto::{PrivateKey, PublicKey};
use sov_rollup_interface::node::da::DaService;
use sov_sequencer::standard::StdSequencerConfig;
use sov_test_utils::runtime::genesis::optimistic::HighLevelOptimisticGenesisConfig;
use sov_test_utils::runtime::sov_paymaster::{AuthorizedSequencers, PayeePolicy, SafeVec};
use sov_test_utils::runtime::{
    config_gas_token_id, Accounts, Coins, Paymaster, Runtime, TestOptimisticRuntime,
};
use sov_test_utils::sequencer::TestSequencerSetup;
use sov_test_utils::{
    default_test_tx_details, EncodeCall, TestPrivateKey, TestSpec, TEST_DEFAULT_MAX_FEE,
    TEST_DEFAULT_USER_BALANCE,
};

use crate::utils::{
    build_tx, generate_paymaster_tx, new_sequencer, valid_tx_bytes, wrap_with_auth, RT,
};

#[tokio::test(flavor = "multi_thread")]
async fn test_submit_happy_path() {
    let sequencer = new_sequencer().await;
    let tx1 = valid_tx_bytes(&sequencer, 0, 0);
    let tx2 = valid_tx_bytes(&sequencer, 1, 1);
    sequencer
        .client()
        .accept_tx(&types::AcceptTxBody {
            body: BASE64_STANDARD.encode(&tx1),
        })
        .await
        .unwrap();

    sequencer
        .client()
        .accept_tx(&types::AcceptTxBody {
            body: BASE64_STANDARD.encode(&tx2),
        })
        .await
        .unwrap();
    let _ = sequencer.sequencer.produce_and_submit_batch().await;

    let mut submitted_block = sequencer.da_service.get_block_at(1).await.unwrap();
    let block_data = submitted_block.batch_blobs[0].full_data();

    let batch = Vec::<FullyBakedTx>::try_from_slice(block_data).unwrap();

    assert_eq!(batch.len(), 2);
    assert_eq!(wrap_with_auth(tx1), batch[0]);
    assert_eq!(wrap_with_auth(tx2), batch[1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_accept_tx() {
    let sequencer = new_sequencer().await;

    let client = sequencer.client();

    let tx = valid_tx_bytes(&sequencer, 0, 0);

    client
        .accept_tx(&types::AcceptTxBody {
            body: BASE64_STANDARD.encode(&tx.data),
        })
        .await
        .unwrap();
    let _ = sequencer.sequencer.produce_and_submit_batch().await;

    let mut submitted_block = sequencer.da_service.get_block_at(1).await.unwrap();
    let block_data = submitted_block.batch_blobs[0].full_data();
    let batch = Vec::<FullyBakedTx>::try_from_slice(block_data).unwrap();

    assert_eq!(wrap_with_auth(tx).data, batch[0].data);
}

#[tokio::test(flavor = "multi_thread")]
// Test how the batch builder handles invalid transactions inside the mempool by
// inserting two valid transactions, then draining the sender's balance so that
// the second one has insufficient gas. This is a regression test for the bug
// where an out-of-gas error during batch creation prevented the entire
// batch from being submitted.
async fn test_batch_building_with_out_of_gas_error() {
    let sequencer = new_sequencer().await;

    // -- Build a transaction which drains the user's wallet --
    let drain_wallet_msg = sov_test_utils::runtime::BankCallMessage::<TestSpec>::Transfer {
        to: Address::from_str("sov1pv9skzctpv9skzctpv9skzctpv9skzctpv9skzctpv9skqm7ehv").unwrap(),
        coins: Coins {
            amount: TEST_DEFAULT_USER_BALANCE
                .checked_sub(TEST_DEFAULT_MAX_FEE)
                .unwrap(),
            // Leave enough tokens to pay gas for the first tx
            token_id: config_gas_token_id(),
        },
    };
    let drain_wallet_msg =
        <TestOptimisticRuntime<TestSpec> as DispatchCall>::Decodable::Bank(drain_wallet_msg);
    // --  END tx construction --

    let drainer = build_tx(&sequencer, 0, &drain_wallet_msg);
    let tx_with_insufficient_gas = valid_tx_bytes(&sequencer, 1, 1);

    // Send the two transactions, drainer first. Since the default builder
    // uses FIFO, this ensures that it gets included first, leaving the other one out of gas.
    let client = sequencer.client();
    client
        .accept_tx(&types::AcceptTxBody {
            body: BASE64_STANDARD.encode(&drainer.data),
        })
        .await
        .unwrap();

    client
        .accept_tx(&types::AcceptTxBody {
            body: BASE64_STANDARD.encode(&tx_with_insufficient_gas.data),
        })
        .await
        .unwrap();
    let _ = sequencer.sequencer.produce_and_submit_batch().await;

    // As a sanity check, assert that the second transaction wasn't included
    let mut submitted_block = sequencer.da_service.get_block_at(1).await.unwrap();
    let block_data = submitted_block.batch_blobs[0].full_data();
    let batch = Vec::<FullyBakedTx>::try_from_slice(block_data).unwrap();
    assert_eq!(wrap_with_auth(drainer).data, batch[0].data);
    assert_eq!(batch.len(), 1);
}

// Checks that transactions that are not sequencer safe are rejected
// when the sender address is not configured as an admin in the sequencer config.
#[tokio::test(flavor = "multi_thread")]
async fn not_sequencer_safe_txs_are_restricted() {
    let dir = tempfile::tempdir().unwrap();
    let sequencer_addr = HighLevelOptimisticGenesisConfig::<TestSpec>::sequencer_da_addr();
    let da_service = StorableMockDaService::new_in_memory(sequencer_addr, 0).await;
    let sequencer_config = StdSequencerConfig {
        mempool_max_txs_count: None,
        max_batch_size_bytes: None,
    };

    let sequencer = TestSequencerSetup::<RT>::new(dir, da_service, sequencer_config, false)
        .await
        .unwrap();

    let tx = generate_paymaster_tx::<TestOptimisticRuntime<TestSpec>>(
        sequencer.admin_private_key.clone(),
    );
    {
        let client = sequencer.client();

        client
            .accept_tx(&types::AcceptTxBody {
                body: BASE64_STANDARD.encode(&tx),
            })
            .await
            .unwrap();

        assert!(
            sequencer
                .sequencer
                .produce_and_submit_batch()
                .await
                .is_none(),
            "Sequencer accepted admin tx from non-admin sender"
        );
    }
}

// Checks that transactions that are not sequencer safe are accepted
// if the sender address is configured as an admin in the sequencer config.
#[tokio::test(flavor = "multi_thread")]
async fn sequencer_safe_txs_from_admins_are_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let sequencer_addr = HighLevelOptimisticGenesisConfig::<TestSpec>::sequencer_da_addr();
    let da_service = StorableMockDaService::new_in_memory(sequencer_addr, 0).await;
    let sequencer_config = StdSequencerConfig {
        mempool_max_txs_count: None,
        max_batch_size_bytes: None,
    };

    let sequencer = TestSequencerSetup::<RT>::new(dir, da_service, sequencer_config, true)
        .await
        .unwrap();

    let tx = generate_paymaster_tx::<TestOptimisticRuntime<TestSpec>>(
        sequencer.admin_private_key.clone(),
    );
    {
        let client = sequencer.client();

        client
            .accept_tx(&types::AcceptTxBody {
                body: BASE64_STANDARD.encode(&tx),
            })
            .await
            .unwrap();

        assert!(
            sequencer
                .sequencer
                .produce_and_submit_batch()
                .await
                .is_some(),
            "Batch publication should succeed because the provided tx is valid and comes from an admin"
        );
    }
}

/// Signs `call` with `key`. With `address_override`, the transaction executes as that address
/// instead of the key's default address.
fn build_tx_with_override(
    key: &TestPrivateKey,
    call: <RT as DispatchCall>::Decodable,
    generation: u64,
    address_override: Option<Address>,
) -> RawTx {
    let details = default_test_tx_details::<TestSpec>();
    let chain_hash = RT::chain_hash();
    let tx = Transaction::<RT, TestSpec>::new_signed_tx(
        key,
        &chain_hash,
        UnsignedTransaction::new(
            call,
            chain_hash,
            details.max_priority_fee_bips,
            details.max_fee,
            UniquenessData::Generation(generation),
            details.gas_limit,
            address_override,
        ),
    );
    RawTx::new(borsh::to_vec(&tx).unwrap())
}

/// A call to a module that is not sequencer safe, so only sequencer admins may submit it.
fn register_paymaster_call() -> <RT as DispatchCall>::Decodable {
    <RT as EncodeCall<Paymaster<TestSpec>>>::to_decodable(
        sov_test_utils::runtime::sov_paymaster::CallMessage::RegisterPaymaster {
            policy: PaymasterPolicyInitializer {
                default_payee_policy: PayeePolicy::Deny,
                payees: SafeVec::new(),
                authorized_updaters: SafeVec::new(),
                authorized_sequencers: AuthorizedSequencers::All,
            },
        },
    )
}

/// Authorizes `credential` to sign transactions that execute as `address`.
fn add_credential_call(
    address: Address,
    credential: CredentialId,
) -> <RT as DispatchCall>::Decodable {
    <RT as EncodeCall<Accounts<TestSpec>>>::to_decodable(
        sov_accounts::CallMessage::AddCredentialToAddress {
            address,
            credential,
        },
    )
}

/// Creates a standard sequencer whose genesis admin account is a sequencer admin.
async fn sequencer_with_admin(dir: tempfile::TempDir) -> TestSequencerSetup<RT> {
    let sequencer_addr = HighLevelOptimisticGenesisConfig::<TestSpec>::sequencer_da_addr();
    let da_service = StorableMockDaService::new_in_memory(sequencer_addr, 0).await;
    let sequencer_config = StdSequencerConfig {
        mempool_max_txs_count: None,
        max_batch_size_bytes: None,
    };
    TestSequencerSetup::<RT>::new(dir, da_service, sequencer_config, true)
        .await
        .unwrap()
}

/// Submits `txs` in order and returns the batch the sequencer publishes to DA.
async fn submit_and_get_batch(
    sequencer: &TestSequencerSetup<RT>,
    txs: &[RawTx],
) -> Vec<FullyBakedTx> {
    let client = sequencer.client();
    for tx in txs {
        client
            .accept_tx(&types::AcceptTxBody {
                body: BASE64_STANDARD.encode(&tx.data),
            })
            .await
            .unwrap();
    }
    sequencer
        .sequencer
        .produce_and_submit_batch()
        .await
        .expect("The sequencer should publish a batch");

    let mut submitted_block = sequencer.da_service.get_block_at(1).await.unwrap();
    Vec::<FullyBakedTx>::try_from_slice(submitted_block.batch_blobs[0].full_data()).unwrap()
}

// A non-admin credential that is authorized to act as the admin address, and uses
// `address_override` to do so, executes as the admin. The sequencer must gate on that
// effective sender, not on the credential's default address.
#[tokio::test(flavor = "multi_thread")]
async fn not_sequencer_safe_tx_is_accepted_when_override_resolves_to_admin() {
    let dir = tempfile::tempdir().unwrap();
    let sequencer = sequencer_with_admin(dir).await;

    let admin_key = sequencer.admin_private_key.clone();
    let admin_address = Address::from(admin_key.pub_key().credential_id());
    let delegate_key = TestPrivateKey::generate();
    let delegate_credential = delegate_key.pub_key().credential_id();

    let authorize_delegate = build_tx_with_override(
        &admin_key,
        add_credential_call(admin_address, delegate_credential),
        0,
        None,
    );
    let unsafe_tx_as_admin = build_tx_with_override(
        &delegate_key,
        register_paymaster_call(),
        0,
        Some(admin_address),
    );

    let batch = submit_and_get_batch(
        &sequencer,
        &[authorize_delegate.clone(), unsafe_tx_as_admin.clone()],
    )
    .await;

    assert_eq!(
        batch,
        vec![
            wrap_with_auth(authorize_delegate),
            wrap_with_auth(unsafe_tx_as_admin)
        ],
        "A tx that executes as the admin address via `address_override` must be accepted"
    );
}

// An admin credential that uses `address_override` to act as a non-admin address executes as
// that non-admin. The sequencer must reject it even though the credential's default address
// is an admin.
#[tokio::test(flavor = "multi_thread")]
async fn not_sequencer_safe_tx_is_rejected_when_override_resolves_to_non_admin() {
    let dir = tempfile::tempdir().unwrap();
    let sequencer = sequencer_with_admin(dir).await;

    let admin_key = sequencer.admin_private_key.clone();
    let admin_credential = admin_key.pub_key().credential_id();
    let user_key = TestPrivateKey::generate();
    let user_address = Address::from(user_key.pub_key().credential_id());

    // The user needs funds to pay for its own transaction.
    let fund_user = build_tx_with_override(
        &admin_key,
        <RT as DispatchCall>::Decodable::Bank(
            sov_test_utils::runtime::BankCallMessage::<TestSpec>::Transfer {
                to: user_address,
                coins: Coins {
                    amount: TEST_DEFAULT_MAX_FEE
                        .checked_add(TEST_DEFAULT_MAX_FEE)
                        .unwrap(),
                    token_id: config_gas_token_id(),
                },
            },
        ),
        0,
        None,
    );
    let user_authorizes_admin = build_tx_with_override(
        &user_key,
        add_credential_call(user_address, admin_credential),
        0,
        None,
    );
    let unsafe_tx_as_user =
        build_tx_with_override(&admin_key, register_paymaster_call(), 1, Some(user_address));

    let batch = submit_and_get_batch(
        &sequencer,
        &[
            fund_user.clone(),
            user_authorizes_admin.clone(),
            unsafe_tx_as_user,
        ],
    )
    .await;

    assert_eq!(
        batch,
        vec![
            wrap_with_auth(fund_user),
            wrap_with_auth(user_authorizes_admin)
        ],
        "A tx that executes as a non-admin address via `address_override` must be rejected"
    );
}
