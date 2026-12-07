//! End-to-end tests for [`MockPqDemoRollup`] (`--zk-vm mock-pq`), whose transactions are signed
//! with ML-DSA-65.

use anyhow::Context;
use demo_stf::genesis_config::create_genesis_config;
use demo_stf::runtime::{DemoCryptoSpec, Runtime, RuntimeCall};
use futures::StreamExt;
use sov_bank::{config_gas_token_id, Coins};
use sov_demo_rollup::{MockPqDemoRollup, MockPqRollupSpec};
use sov_modules_api::capabilities::UniquenessData;
use sov_modules_api::execution_mode::Native;
use sov_modules_api::sov_universal_wallet::schema::{RollupRoots, Schema};
use sov_modules_api::transaction::Transaction;
use sov_modules_api::{Address, Amount, CryptoSpec, OperatingMode, PrivateKey, PublicKey, Spec};
use sov_modules_stf_blueprint::GenesisParams;
use sov_rollup_interface::common::HexHash;
use sov_test_utils::test_rollup::{GenesisSource, RollupBuilder, TestRollup};
use sov_test_utils::TEST_DEFAULT_MOCK_DA_PERIODIC_PRODUCING;
use sov_test_utils::{default_test_tx_details, test_signed_transaction};

use crate::test_helpers::{build_transfer_token_tx, test_genesis_paths, DemoRollupSpec};

type PqSpec = MockPqRollupSpec<Native>;
type PqPrivateKey = <<PqSpec as Spec>::CryptoSpec as CryptoSpec>::PrivateKey;
type PqTransaction = Transaction<Runtime<PqSpec>, PqSpec>;

const TRANSFER_AMOUNT: u128 = 0x1234_5678;

fn address_of(key: &PqPrivateKey) -> <PqSpec as Spec>::Address {
    let address: Address = key.pub_key().credential_id().into();
    address.into()
}

/// Starts a PQ rollup whose genesis funds `sender` with the gas token. The shared genesis files
/// fund Ed25519/EVM addresses only.
async fn start_rollup_funding(
    sender: &PqPrivateKey,
) -> anyhow::Result<TestRollup<MockPqDemoRollup<Native>>> {
    let mut runtime_config =
        create_genesis_config::<PqSpec>(&test_genesis_paths(OperatingMode::Operator))?;
    runtime_config
        .bank
        .gas_token_config
        .as_mut()
        .expect("The integration-test genesis configures the gas token")
        .address_and_balances
        .push((
            address_of(sender),
            Amount::from(100_000_000_000_000_000_u128),
        ));
    let genesis = GenesisSource::CustomParams(GenesisParams {
        runtime: runtime_config,
    });

    let test_rollup = RollupBuilder::<MockPqDemoRollup<Native>>::new(
        genesis,
        TEST_DEFAULT_MOCK_DA_PERIODIC_PRODUCING,
        0,
    )
    .start()
    .await?;
    test_rollup.wait_for_sequencer_ready().await?;
    Ok(test_rollup)
}

/// Submits `tx` and waits until the sequencer has processed it.
async fn submit_and_wait(
    test_rollup: &TestRollup<MockPqDemoRollup<Native>>,
    tx: PqTransaction,
) -> anyhow::Result<()> {
    let client = &test_rollup.client.client;
    let responses = client.send_txs_to_sequencer(&[tx]).await?;
    let tx_hash = &responses
        .last()
        .expect("One transaction was sent, so there is one response")
        .id;
    let mut tx_status = client
        .subscribe_to_tx_status_updates(tx_hash.parse()?)
        .await
        .context("Failed to subscribe to tx status")?;
    while let Some(info) = tx_status.next().await {
        if info?.status == sov_api_spec::types::TxStatus::Processed {
            break;
        }
    }
    Ok(())
}

#[test]
fn pq_runtime_has_its_own_chain_hash() {
    assert_ne!(
        <<PqSpec as Spec>::CryptoSpec as DemoCryptoSpec>::CHAIN_HASH,
        <<DemoRollupSpec as Spec>::CryptoSpec as DemoCryptoSpec>::CHAIN_HASH,
        "The ML-DSA schema has different key and signature sizes, so its chain hash must differ"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ml_dsa_signed_transfer_updates_balance() -> anyhow::Result<()> {
    let sender = PqPrivateKey::generate();
    let recipient = address_of(&PqPrivateKey::generate());
    let token_id = config_gas_token_id();
    let test_rollup = start_rollup_funding(&sender).await?;

    let tx = build_transfer_token_tx::<PqSpec>(&sender, token_id, recipient, TRANSFER_AMOUNT, 0);
    submit_and_wait(&test_rollup, tx).await?;

    let balance = test_rollup
        .client
        .get_balance::<PqSpec>(&recipient, &token_id, None)
        .await?;
    assert_eq!(
        balance,
        Amount::from(TRANSFER_AMOUNT),
        "Recipient should hold exactly the amount sent by the ML-DSA signer"
    );

    Ok(())
}

#[derive(serde::Deserialize)]
struct SchemaResponse {
    schema: Schema,
    chain_hash: HexHash,
}

/// Follows what schema-driven clients (such as the web3 SDK) do: sign with the chain hash the
/// node serves and encode the transaction through the schema it serves.
#[tokio::test(flavor = "multi_thread")]
async fn transfer_encoded_with_served_schema_is_accepted() -> anyhow::Result<()> {
    let sender = PqPrivateKey::generate();
    let recipient = address_of(&PqPrivateKey::generate());
    let token_id = config_gas_token_id();
    let test_rollup = start_rollup_funding(&sender).await?;

    let served: SchemaResponse = test_rollup
        .client
        .query_rest_endpoint("/rollup/schema")
        .await?;
    let call = RuntimeCall::<PqSpec>::Bank(sov_bank::CallMessage::<PqSpec>::Transfer {
        to: recipient,
        coins: Coins {
            amount: TRANSFER_AMOUNT.into(),
            token_id,
        },
    });
    let tx: PqTransaction = test_signed_transaction(
        &sender,
        &call,
        UniquenessData::Nonce(0),
        &served.chain_hash.0,
        default_test_tx_details(),
    );

    // The JSON a schema-driven client builds: the serde JSON of the transaction, except that
    // `MultiAddressEvmSolana` addresses name their variant.
    let mut tx_json = serde_json::to_value(&tx)?;
    let to = &mut tx_json["V0"]["runtime_call"]["bank"]["transfer"]["to"];
    *to = serde_json::json!({ "Standard": to.take() });
    let schema_encoded = served.schema.json_to_borsh(
        served
            .schema
            .rollup_expected_index(RollupRoots::Transaction)?,
        &tx_json.to_string(),
    )?;
    assert_eq!(
        schema_encoded,
        borsh::to_vec(&tx)?,
        "The served schema must encode ML-DSA keys and signatures like the node decodes them"
    );
    let schema_encoded_tx: PqTransaction = borsh::from_slice(&schema_encoded)?;
    submit_and_wait(&test_rollup, schema_encoded_tx).await?;

    let balance = test_rollup
        .client
        .get_balance::<PqSpec>(&recipient, &token_id, None)
        .await?;
    assert_eq!(balance, Amount::from(TRANSFER_AMOUNT));

    Ok(())
}
