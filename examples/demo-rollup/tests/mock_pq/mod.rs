//! End-to-end test for [`MockPqDemoRollup`] (`--zk-vm mock-pq`), whose transactions are signed
//! with ML-DSA-65.

use anyhow::Context;
use demo_stf::genesis_config::create_genesis_config;
use futures::StreamExt;
use sov_bank::config_gas_token_id;
use sov_demo_rollup::{MockPqDemoRollup, MockPqRollupSpec};
use sov_modules_api::execution_mode::Native;
use sov_modules_api::{Address, Amount, CryptoSpec, OperatingMode, PrivateKey, PublicKey, Spec};
use sov_modules_stf_blueprint::GenesisParams;
use sov_test_utils::test_rollup::{GenesisSource, RollupBuilder};
use sov_test_utils::TEST_DEFAULT_MOCK_DA_PERIODIC_PRODUCING;

use crate::test_helpers::{build_transfer_token_tx, test_genesis_paths};

type PqSpec = MockPqRollupSpec<Native>;
type PqPrivateKey = <<PqSpec as Spec>::CryptoSpec as CryptoSpec>::PrivateKey;

fn address_of(key: &PqPrivateKey) -> <PqSpec as Spec>::Address {
    let address: Address = key.pub_key().credential_id().into();
    address.into()
}

#[tokio::test(flavor = "multi_thread")]
async fn ml_dsa_signed_transfer_updates_balance() -> anyhow::Result<()> {
    let sender = PqPrivateKey::generate();
    let recipient = address_of(&PqPrivateKey::generate());
    let token_id = config_gas_token_id();
    let amount = 0x1234_5678_u128;

    // The shared genesis files fund Ed25519/EVM addresses only, so fund the ML-DSA sender here.
    let mut runtime_config =
        create_genesis_config::<PqSpec>(&test_genesis_paths(OperatingMode::Operator))?;
    runtime_config
        .bank
        .gas_token_config
        .as_mut()
        .expect("The integration-test genesis configures the gas token")
        .address_and_balances
        .push((
            address_of(&sender),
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
    let client = &test_rollup.client;

    let tx = build_transfer_token_tx::<PqSpec>(&sender, token_id, recipient, amount, 0);
    let responses = client.client.send_txs_to_sequencer(&[tx]).await?;
    let tx_hash = &responses
        .last()
        .expect("One transaction was sent, so there is one response")
        .id;
    let mut tx_status = client
        .client
        .subscribe_to_tx_status_updates(tx_hash.parse()?)
        .await
        .context("Failed to subscribe to tx status")?;
    while let Some(info) = tx_status.next().await {
        if info?.status == sov_api_spec::types::TxStatus::Processed {
            break;
        }
    }

    let balance = client
        .get_balance::<PqSpec>(&recipient, &token_id, None)
        .await?;
    assert_eq!(
        balance,
        Amount::from(amount),
        "Recipient should hold exactly the amount sent by the ML-DSA signer"
    );

    Ok(())
}
