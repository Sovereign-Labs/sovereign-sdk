//! End-to-end tests for hyperlane implementation that utilize real relayer, validators and evm devnet.
//!
//! The docker setup uses several containers:
//! 1. Hyperlane agents are built from official [Dockerfile](https://github.com/Sovereign-Labs/hyperlane-monorepo/blob/integration-2025-09-17-rebase/rust/Dockerfile)
//! 2. Hyperlane CLI is built from [docker/hyperlane/hyperlane-cli.Dockerfile](https://github.com/Sovereign-Labs/sovereign-sdk/blob/39e6ee0e94b7a8a5d1e23c346efdab856814c62a/docker/hyperlane/hyperlane-cli.Dockerfile)j
//! 3. EVM uses official anvil image: `ghcr.io/foundry-rs/foundry`
//!
//! Rollup is running on host machine and accesses via host docker network.
//!
//! For tests reliability all images use hard coded tags.
//!
//! For more information about the setup, check the [`HyperlaneBuilder`].

use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;

use anyhow::Result;
use base64::prelude::BASE64_STANDARD;
use base64::Engine;
use futures::Stream;
use helpers::{
    generate_setup, parse_eth_addr, setup_rollup, HyperlaneBuilder, ANVIL_ACCOUNTS,
    DEFAULT_FINALIZATION_BLOCKS, EVM_CHAIN_ID, EVM_DOMAIN,
};
use preferred_sequencer_runtime::{TestRuntime, TestRuntimeCall};
use reqwest::Client as ReqwestClient;
use serde_json::{json, Map, Value};
use sov_api_spec::types::{self as api_types, IntOrHash, LedgerEvent, Slot};
use sov_api_spec::Client;
use sov_bank::Amount;
use sov_hyperlane_integration::igp::ExchangeRateAndGasPrice;
use sov_hyperlane_integration::warp::{self, Admin, TokenKind};
use sov_hyperlane_integration::{
    test_recipient, CallMessage, HyperlaneAddress, InterchainGasPaymasterCallMessage, Ism,
};
use sov_modules_api::macros::config_value;
use sov_modules_api::{
    CryptoSpec, DispatchCall, HexHash, HexString, RawTx, Runtime, SafeVec, Spec,
};
use sov_test_utils::docker::prepull_image_best_effort;
use sov_test_utils::{default_test_signed_transaction, TestSpec, TestUser};
use testcontainers::runners::AsyncRunner;
use testcontainers::{GenericImage, ImageExt};
use testcontainers_modules::anvil::AnvilNode;
use tokio_stream::StreamExt;

use crate::igp::{default_gas_hashmap_to_safe_vec, oracle_data_hashmap_to_safe_vec};
use crate::with_agent::helpers::wait::{wait_for_messages_processed, RelayerWaitConfig};
use crate::with_agent::helpers::RELAYER_ACCOUNT;

mod configs;
mod helpers;
mod preferred_sequencer_runtime;

#[tokio::test(flavor = "multi_thread")]
async fn test_validator_announces_itself() {
    let builder = HyperlaneBuilder::setup_image().await;
    let setup = generate_setup();
    let validator = setup.validators[0].clone();
    let rollup = setup_rollup(setup, false).await;

    let mut slot_subscription = rollup.api_client().subscribe_slots().await.unwrap();

    let mut hyperlane = builder
        .with_rollup_port(rollup.http_addr.port())
        .with_validators([&validator])
        .start()
        .await;

    // wait for the first finalized block
    for i in 0..DEFAULT_FINALIZATION_BLOCKS * 30 {
        let events = next_slot_events(rollup.api_client(), &mut slot_subscription).await;
        println!("ROUND {i}, events: {events:?}");
        if let Some(process_event) = find_event(&events, "Mailbox/ValidatorAnnouncement") {
            assert_eq!(
                process_event["validator_announcement"]["address"],
                ANVIL_ACCOUNTS[1].0.to_string(),
            );
            let pattern = "file:///app/validator-0/signatures";
            assert!(
                process_event["validator_announcement"]["storage_location"]
                    .as_str()
                    .unwrap()
                    .starts_with(pattern),
                "Found event does not contain pattern {pattern}. Event: {process_event:?}"
            );

            rollup.shutdown().await.unwrap();
            return;
        }
    }

    rollup.shutdown().await.unwrap();
    hyperlane.print_stdout().await;
    panic!("Mailbox/ValidatorAnnouncement event not found");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_relayer_basic_dispatch_process() {
    let builder = HyperlaneBuilder::setup_image().await;
    let setup = generate_setup();
    let relayer = setup.relayer.clone();
    let prover = setup.prover.clone();
    let prover_addr = prover.user_info.address();
    let rollup = setup_rollup(setup, true).await;

    let mut hyperlane = builder
        .with_rollup_port(rollup.http_addr.port())
        .with_relayer(&relayer)
        .start()
        .await;

    // wait for the first finalized block
    let mut slot_subscription = rollup.api_client().subscribe_slots().await.unwrap();
    for _ in 0..DEFAULT_FINALIZATION_BLOCKS {
        slot_subscription.next().await.unwrap().unwrap();
    }

    // set relayer igp config
    let relayer_config_tx = tx_set_relayer_config(&relayer);
    submit_tx(rollup.api_client(), relayer_config_tx).await;

    // register prover as a recipient
    let register_call = TestRuntimeCall::TestRecipient(test_recipient::CallMessage::Register {
        address: prover_addr.to_sender(),
        ism: Ism::AlwaysTrust,
    });
    let register_tx = encode_call(prover.user_info.private_key(), &register_call);
    submit_tx(rollup.api_client(), register_tx).await;

    // dispatch message to prover
    let dispatch_tx = tx_send_message(&relayer, prover_addr.to_sender(), None, b"Hello there");
    submit_tx(rollup.api_client(), dispatch_tx).await;

    // look for `process` event
    for _ in 0..DEFAULT_FINALIZATION_BLOCKS * 15 {
        let events = next_slot_events(rollup.api_client(), &mut slot_subscription).await;

        if let Some(process_event) = find_event(&events, "Mailbox/Process") {
            assert_eq!(
                process_event["process"]["recipient_address"],
                prover_addr.to_sender().to_string(),
            );
            assert_eq!(
                process_event["process"]["sender_address"],
                relayer.address().to_sender().to_string(),
            );

            let test_recipient_event =
                find_event(&events, "TestRecipient/MessageReceivedGeneric").unwrap();
            assert_eq!(
                test_recipient_event["MessageReceivedGeneric"]["body"],
                format!("0x{}", hex::encode("Hello there"))
            );

            rollup.shutdown().await.unwrap();
            return;
        }
    }

    rollup.shutdown().await.unwrap();
    hyperlane.print_stdout().await;
    panic!("Mailbox/Process event not found");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_multisig_ism() {
    let builder = HyperlaneBuilder::setup_image().await;
    let setup = generate_setup();
    let relayer = setup.relayer.clone();
    let prover = setup.prover.clone();
    let prover_addr = prover.user_info.address();
    let validators = setup.validators.clone();
    let rollup = setup_rollup(setup, true).await;

    let mut hyperlane = builder
        .with_rollup_port(rollup.http_addr.port())
        .with_relayer(&relayer)
        .with_validators(&validators[..2])
        .start()
        .await;

    // wait for the first finalized block
    let mut slot_subscription = rollup.api_client().subscribe_slots().await.unwrap();
    for _ in 0..DEFAULT_FINALIZATION_BLOCKS {
        slot_subscription.next().await.unwrap().unwrap();
    }

    // set relayer igp config
    let relayer_config_tx = tx_set_relayer_config(&relayer);
    submit_tx(rollup.api_client(), relayer_config_tx).await;

    // register prover as a recipient with the first 3 validators addresses for multisig
    let val_addresses: Vec<_> = ANVIL_ACCOUNTS[1..4]
        .iter()
        .map(|(addr, _)| addr.parse().unwrap())
        .collect();
    let register_call = TestRuntimeCall::TestRecipient(test_recipient::CallMessage::Register {
        address: prover_addr.to_sender(),
        ism: Ism::MessageIdMultisig {
            validators: val_addresses.try_into().unwrap(),
            threshold: 2,
        },
    });
    let register_tx = encode_call(prover.user_info.private_key(), &register_call);
    submit_tx(rollup.api_client(), register_tx).await;

    // dispatch message to prover
    let dispatch_tx = tx_send_message(&relayer, prover_addr.to_sender(), None, b"Hello there");
    submit_tx(rollup.api_client(), dispatch_tx).await;

    // look for `process` event
    for _ in 0..DEFAULT_FINALIZATION_BLOCKS * 15 {
        let events = next_slot_events(rollup.api_client(), &mut slot_subscription).await;

        if let Some(process_event) = find_event(&events, "Mailbox/Process") {
            assert_eq!(
                process_event["process"]["recipient_address"],
                prover_addr.to_sender().to_string(),
            );
            assert_eq!(
                process_event["process"]["sender_address"],
                relayer.address().to_sender().to_string(),
            );

            rollup.shutdown().await.unwrap();
            return;
        }
    }

    rollup.shutdown().await.unwrap();
    hyperlane.print_stdout().await;
    panic!("Mailbox/Process event not found");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_process_message_from_evm_counterparty() {
    let builder = HyperlaneBuilder::setup_image().await;
    let setup = generate_setup();
    let relayer = setup.relayer.clone();
    let prover = setup.prover.clone();
    let prover_addr = prover.user_info.address();
    let rollup = setup_rollup(setup, true).await;

    let mut hyperlane = builder
        .with_rollup_port(rollup.http_addr.port())
        .with_relayer(&relayer)
        .with_evm_counterparty()
        .start()
        .await;
    tracing::info!("Hyperlane stack has started");

    // wait for first finalized block
    // TODO: Should we subscribe to finalized slots then?
    let mut slot_subscription = rollup.api_client().subscribe_slots().await.unwrap();
    for _ in 0..DEFAULT_FINALIZATION_BLOCKS {
        slot_subscription.next().await.unwrap().unwrap();
    }
    tracing::info!("Finalization slots have been reached");

    // register prover as a recipient
    let register_call = TestRuntimeCall::TestRecipient(test_recipient::CallMessage::Register {
        address: prover_addr.to_sender(),
        ism: Ism::AlwaysTrust,
    });
    let register_tx = encode_call(prover.user_info.private_key(), &register_call);
    submit_tx(rollup.api_client(), register_tx).await;

    // dispatch test message to prover from evm
    let evm_dispatch = hyperlane
        .dispatch_msg_from_counterparty(prover_addr.to_sender())
        .await;

    let sender_addr = parse_eth_addr(RELAYER_ACCOUNT.0);

    assert_eq!(evm_dispatch.message.origin_domain, EVM_DOMAIN);
    assert_eq!(
        evm_dispatch.destination_domain,
        config_value!("HYPERLANE_BRIDGE_DOMAIN")
    );
    assert_eq!(evm_dispatch.sender_address, sender_addr);
    assert_eq!(evm_dispatch.recipient_address, prover_addr.to_sender());

    // finalize the block with a dispatched message
    hyperlane.mine_next_block_on_counterparty().await;

    tracing::info!("Waiting for relayer to process inbound message...");
    if let Err(err) = wait_for_messages_processed(
        hyperlane.metrics(),
        "ethtest",
        "sovtest",
        1,
        RelayerWaitConfig::default(),
    )
    .await
    {
        hyperlane.print_stdout().await;
        panic!("Relayer metrics check failed for inbound message: {err}");
    }

    // look for `process` event
    for _ in 0..DEFAULT_FINALIZATION_BLOCKS * 15 {
        let events = next_slot_events(rollup.api_client(), &mut slot_subscription).await;

        if let Some(process_event) = find_event(&events, "Mailbox/Process") {
            assert_eq!(
                process_event["process"]["recipient_address"],
                prover_addr.to_sender().to_string(),
            );
            assert_eq!(
                process_event["process"]["sender_address"],
                sender_addr.to_string(),
            );

            let test_recipient_event =
                find_event(&events, "TestRecipient/MessageReceivedGeneric").unwrap();
            assert_eq!(
                test_recipient_event["MessageReceivedGeneric"]["body"],
                evm_dispatch.message.body.to_string(),
            );

            let process_id_event = find_event(&events, "Mailbox/ProcessId").unwrap();
            assert_eq!(
                process_id_event["process_id"]["id"],
                evm_dispatch.message_id.to_string()
            );

            rollup.shutdown().await.unwrap();
            return;
        }
    }

    rollup.shutdown().await.unwrap();
    hyperlane.print_stdout().await;
    panic!("Mailbox/Process event not found in the stream of events");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_dispatch_message_to_evm_counterparty() {
    let builder = HyperlaneBuilder::setup_image().await;
    let setup = generate_setup();
    let relayer = setup.relayer.clone();
    let rollup = setup_rollup(setup, true).await;

    let mut hyperlane = builder
        .with_rollup_port(rollup.http_addr.port())
        .with_relayer(&relayer)
        .with_evm_counterparty()
        .start()
        .await;

    // wait for first finalized block
    let mut slot_subscription = rollup.api_client().subscribe_slots().await.unwrap();
    for _ in 0..DEFAULT_FINALIZATION_BLOCKS {
        let _slot = slot_subscription.next().await.unwrap().unwrap();
    }

    // set relayer igp config
    let relayer_config_tx = tx_set_relayer_config(&relayer);
    submit_tx(rollup.api_client(), relayer_config_tx).await;

    let evm_recipient = hyperlane.evm_counter_party.as_ref().unwrap().evm_recipient;
    // dispatch message to evm test recipient
    let dispatch_tx = tx_send_message(&relayer, evm_recipient, Some(EVM_DOMAIN), b"Hello there");
    submit_tx(rollup.api_client(), dispatch_tx).await;

    // look for `dispatch` event
    for _ in 0..DEFAULT_FINALIZATION_BLOCKS * 15 {
        let events = next_slot_events(rollup.api_client(), &mut slot_subscription).await;

        if let Some(process_event) = find_event(&events, "Mailbox/Dispatch") {
            assert_eq!(process_event["dispatch"]["destination_domain"], EVM_DOMAIN,);
            assert_eq!(
                process_event["dispatch"]["recipient_address"],
                evm_recipient.to_string(),
            );

            tracing::info!(event = ?process_event, "Found Mailbox/Dispatch call");

            let message_id_event = find_event(&events, "Mailbox/DispatchId").unwrap();
            let message_id = message_id_event["dispatch_id"]["id"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();

            // Wait for the relayer to process the message and submit to EVM
            tracing::info!("Waiting for relayer to submit transaction to EVM...");
            if let Err(err) = wait_for_messages_processed(
                hyperlane.metrics(),
                "sovtest",
                "ethtest",
                1,
                RelayerWaitConfig::default(),
            )
            .await
            {
                hyperlane.print_stdout().await;
                panic!("Relayer metrics check failed: {err}");
            }

            // Check for events on EVM
            tracing::info!("Checking for events on EVM counterparty...");
            let evm_event = match hyperlane.latest_message_on_counterparty().await {
                Ok(event) => event,
                Err(err) => {
                    hyperlane.print_stdout().await;
                    panic!("Failed to parse EVM Process logs: {err}");
                }
            };
            assert_eq!(
                evm_event.origin_domain,
                config_value!("HYPERLANE_BRIDGE_DOMAIN")
            );
            assert_eq!(evm_event.sender_address, relayer.address().to_sender());
            assert_eq!(evm_event.recipient_address, evm_recipient);
            assert_eq!(evm_event.id, message_id);

            rollup.shutdown().await.unwrap();
            return;
        }
    }

    rollup.shutdown().await.unwrap();
    hyperlane.print_stdout().await;
    panic!("Mailbox/Dispatch event not found");
}

async fn test_warp_transfer_back_and_forth_with_evm_counterparty(
    local_decimals: u8,
    inbound_sent_amount: Amount,
    inbound_received_amount: Amount,
    outbound_sent_amount: Amount,
    outbound_received_amount: Amount,
) {
    let builder = HyperlaneBuilder::setup_image().await;
    let setup = generate_setup();
    let relayer = setup.relayer.clone();
    let prover = setup.prover.clone();
    let rollup = setup_rollup(setup, true).await;

    let mut hyperlane = builder
        .with_rollup_port(rollup.http_addr.port())
        .with_relayer(&relayer)
        .with_evm_counterparty()
        .start()
        .await;

    // wait for the first finalized block
    let mut slot_subscription = rollup.api_client().subscribe_slots().await.unwrap();
    for _ in 0..DEFAULT_FINALIZATION_BLOCKS {
        slot_subscription.next().await.unwrap().unwrap();
    }

    // set relayer igp config
    let relayer_config_tx = tx_set_relayer_config(&relayer);
    submit_tx(rollup.api_client(), relayer_config_tx).await;

    // native ETH doesn't have its own address, so let's create a dummy one
    let addr = format!(
        "{}_{}_warp_nativeETH",
        config_value!("HYPERLANE_BRIDGE_DOMAIN"),
        EVM_DOMAIN
    );
    let mut token_addr_on_counterparty = [0; 32];
    token_addr_on_counterparty[32 - addr.len()..].copy_from_slice(addr.as_bytes());
    let token_addr_on_counterparty = HexString(token_addr_on_counterparty);

    // register warp route for nativeETH
    let register_call = TestRuntimeCall::Warp(warp::CallMessage::Register {
        admin: Admin::InsecureOwner(relayer.address()),
        token_source: TokenKind::Synthetic {
            // use the warp route address for token id
            remote_token_id: token_addr_on_counterparty,
            local_decimals: Some(local_decimals),
            remote_decimals: 18,
        },
        ism: Ism::AlwaysTrust,
        remote_routers: SafeVec::new(),
        inbound_transferrable_tokens_limit: Amount::MAX,
        inbound_limit_replenishment_per_slot: Amount::MAX,
        outbound_transferrable_tokens_limit: Amount::MAX,
        outbound_limit_replenishment_per_slot: Amount::MAX,
    });
    let register_tx = encode_call(relayer.private_key(), &register_call);
    submit_tx(rollup.api_client(), register_tx).await;

    let mut route_deployed = false;
    let mut local_route_id = HexString([0; 32]);
    let mut remote_route_id = HexString([0; 32]);
    // look for `route registered` event
    for _ in 0..DEFAULT_FINALIZATION_BLOCKS * 30 {
        let events = next_slot_events(rollup.api_client(), &mut slot_subscription).await;

        if let Some(route_registered_event) = find_event(&events, "Warp/RouteRegistered") {
            assert_eq!(
                route_registered_event["route_registered"]["token_source"]["Synthetic"]
                    ["remote_token_id"],
                token_addr_on_counterparty.to_string()
            );
            local_route_id = route_registered_event["route_registered"]["route_id"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();

            // deploy warp route on counterparty
            remote_route_id = hyperlane
                .deploy_warp_route_on_counterparty(local_route_id)
                .await;
            // enroll local router on sovereign as workaround of `protocol not supported`:

            // enroll remote router on rollup
            let enroll_router_call = TestRuntimeCall::Warp(warp::CallMessage::EnrollRemoteRouter {
                warp_route: local_route_id,
                remote_domain: EVM_DOMAIN,
                remote_router_address: remote_route_id,
            });
            let enroll_router_tx = encode_call(relayer.private_key(), &enroll_router_call);
            submit_tx(rollup.api_client(), enroll_router_tx).await;

            route_deployed = true;
            break;
        }
    }

    if !route_deployed {
        rollup.shutdown().await.unwrap();
        hyperlane.print_stdout().await;
        panic!("Warp/RouteRegistered event not found");
    }
    tracing::info!(%local_route_id, %remote_route_id, "routes deployed");

    // transfer native eth from evm counterparty to prover
    let prover_addr = prover.user_info.address().to_sender();
    hyperlane
        .send_warp_token_transfer_from_counterparty(
            remote_route_id,
            prover_addr,
            inbound_sent_amount,
        )
        .await;
    hyperlane.mine_next_block_on_counterparty().await;

    // Wait for the inbound EVM→Sovereign warp transfer to be relayed and finalized.
    // Uses a time-based deadline that continuously consumes from the slot subscription,
    // preventing buffer overflow from accumulating during a separate metrics wait.
    tracing::info!("Waiting for inbound warp transfer to be relayed and finalized...");
    let inbound_deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    let mut transfer_received = false;
    let mut last_metrics_check = std::time::Instant::now();
    loop {
        if std::time::Instant::now() > inbound_deadline {
            break;
        }

        // Periodically check relayer metrics for fast failure on critical errors
        if last_metrics_check.elapsed() >= std::time::Duration::from_millis(500) {
            last_metrics_check = std::time::Instant::now();
            if hyperlane
                .metrics()
                .has_critical_error()
                .await
                .unwrap_or(false)
            {
                rollup.shutdown().await.unwrap();
                hyperlane.print_stdout().await;
                panic!("Relayer reported a critical error during inbound transfer");
            }
        }

        let events = next_slot_events(rollup.api_client(), &mut slot_subscription).await;

        if let Some(token_recv_event) = find_event(&events, "Warp/TokenTransferReceived") {
            assert_eq!(
                token_recv_event["token_transfer_received"]["route_id"],
                local_route_id.to_string()
            );
            assert_eq!(
                token_recv_event["token_transfer_received"]["from_domain"],
                EVM_DOMAIN
            );
            assert_eq!(
                token_recv_event["token_transfer_received"]["recipient"],
                prover_addr.to_string()
            );
            assert_eq!(
                token_recv_event["token_transfer_received"]["amount"],
                inbound_received_amount.to_string(),
            );

            transfer_received = true;
            break;
        }
    }

    if !transfer_received {
        rollup.shutdown().await.unwrap();
        hyperlane.print_stdout().await;
        panic!("Warp/TokenTransferReceived event not found");
    }

    // Now transfer it back to the remote
    // choose some account which didn't have to pay for anything yet
    // to simplify balance asserts
    let evm_recipient = parse_eth_addr(ANVIL_ACCOUNTS[8].0);
    let recipient_balance_before_transfer = hyperlane.counterparty_balance_of(evm_recipient).await;
    assert_eq!(
        recipient_balance_before_transfer,
        10_000_000_000_000_000_000_000
    );

    let transfer_call = TestRuntimeCall::Warp(warp::CallMessage::TransferRemote {
        warp_route: local_route_id,
        destination_domain: EVM_DOMAIN,
        recipient: evm_recipient,
        amount: outbound_sent_amount,
        relayer: Some(relayer.address()),
        gas_payment_limit: Amount::MAX,
    });
    let transfer_tx = encode_call(prover.user_info.private_key(), &transfer_call);
    submit_tx(rollup.api_client(), transfer_tx).await;

    for _ in 0..DEFAULT_FINALIZATION_BLOCKS * 30 {
        let events = next_slot_events(rollup.api_client(), &mut slot_subscription).await;

        // look for event that sent outbound transfer
        if let Some(token_sent_event) = find_event(&events, "Warp/TokenTransferredRemote") {
            assert_eq!(
                token_sent_event["token_transferred_remote"]["route_id"],
                local_route_id.to_string()
            );
            assert_eq!(
                token_sent_event["token_transferred_remote"]["to_domain"],
                EVM_DOMAIN
            );
            assert_eq!(
                token_sent_event["token_transferred_remote"]["recipient"],
                evm_recipient.to_string()
            );
            let mut amount_hex = [0; 32];
            amount_hex[16..].copy_from_slice(&outbound_received_amount.0.to_be_bytes());
            assert_eq!(
                token_sent_event["token_transferred_remote"]["amount"],
                HexString(amount_hex).to_string()
            );

            // check if transfer was received by counterparty
            tracing::info!("Waiting for warp transfer to be relayed to EVM...");
            if let Err(err) = wait_for_messages_processed(
                hyperlane.metrics(),
                "sovtest",
                "ethtest",
                1,
                RelayerWaitConfig::default(),
            )
            .await
            {
                hyperlane.print_stdout().await;
                panic!("Relayer metrics check failed: {err}");
            }
            let (origin_domain, recipient) = hyperlane
                .latest_warp_transfer_on_counterparty(remote_route_id)
                .await;
            assert_eq!(origin_domain, config_value!("HYPERLANE_BRIDGE_DOMAIN"));
            assert_eq!(recipient, evm_recipient);

            let recipient_balance_after_transfer =
                hyperlane.counterparty_balance_of(evm_recipient).await;
            assert_eq!(
                recipient_balance_before_transfer
                    .checked_add(outbound_received_amount)
                    .unwrap(),
                recipient_balance_after_transfer
            );

            rollup.shutdown().await.unwrap();
            return;
        }
    }

    rollup.shutdown().await.unwrap();
    hyperlane.print_stdout().await;
    panic!("Warp/TokenTransferredRemote event not found");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_warp_transfer_back_and_forth_with_evm_without_scaling() {
    test_warp_transfer_back_and_forth_with_evm_counterparty(
        18,
        Amount(1234),
        Amount(1234),
        Amount(1234),
        Amount(1234),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_warp_transfer_back_and_forth_with_evm_scaled_down() {
    test_warp_transfer_back_and_forth_with_evm_counterparty(
        16,
        Amount(1234),
        Amount(12),
        Amount(12),
        Amount(1200),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_warp_transfer_back_and_forth_with_evm_scaled_up() {
    test_warp_transfer_back_and_forth_with_evm_counterparty(
        20,
        Amount(1234),
        Amount(123400),
        Amount(123333),
        Amount(1233),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "manual: regenerate fixtures/anvil_core_state.json"]
async fn regenerate_anvil_core_state() {
    let host_address = if cfg!(target_os = "macos") || cfg!(target_os = "windows") {
        "host.docker.internal".to_string()
    } else {
        helpers::get_docker_gateway_ip().await
    };

    let fixtures_dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/integration/with_agent/fixtures");
    std::fs::create_dir_all(&fixtures_dir).expect("Failed to create fixtures directory");

    let state_path = fixtures_dir.join("anvil_core_state.json");
    let temp_state_path = fixtures_dir.join("anvil_core_state.json.tmp");
    let _ = std::fs::remove_file(&temp_state_path);
    let _ = std::fs::remove_file(&state_path);

    prepull_image_best_effort(GenericImage::new("ghcr.io/foundry-rs/foundry", "v1.3.6")).await;

    let anvil = AnvilNode::default()
        .with_chain_id(EVM_CHAIN_ID as u64)
        .with_tag("v1.3.6")
        .start()
        .await
        .expect("Failed to start anvil");
    let anvil_port = anvil
        .get_host_port_ipv4(8545)
        .await
        .expect("Failed to get anvil port");

    let hyperlane_cli = helpers::HyperlaneCliRunner::new_core_deploy(anvil_port, &host_address);
    let deployments = hyperlane_cli.deploy_core_with_output().await;

    let mut keys: Vec<_> = deployments.keys().collect();
    keys.sort();
    println!("Core deployments (copy into configs.rs/helpers/mod.rs):");
    for key in keys {
        println!("  {key}: {}", deployments[key]);
    }

    let state = anvil_rpc_value(anvil_port, "anvil_dumpState", json!([])).await;
    let state_bytes = maybe_decompress_gzip(rpc_result_to_bytes(state));

    std::fs::write(&temp_state_path, &state_bytes).expect("Failed to write temp anvil state");
    std::fs::rename(&temp_state_path, &state_path).expect("Failed to persist anvil state");

    anvil.stop().await.expect("Failed to stop anvil");

    let state_size = std::fs::metadata(&state_path)
        .expect("Failed to stat anvil state")
        .len();
    assert!(state_size > 0, "Anvil state snapshot is empty");
}

fn tx_send_message(
    relayer: &TestUser<TestSpec>,
    recipient_address: HexHash,
    domain: Option<u32>,
    message_body: &[u8],
) -> RawTx {
    let call = TestRuntimeCall::Mailbox(CallMessage::Dispatch {
        domain: domain.unwrap_or(config_value!("HYPERLANE_BRIDGE_DOMAIN")),
        recipient: recipient_address,
        body: HexString(message_body.to_vec().try_into().unwrap()),
        metadata: None,
        relayer: Some(relayer.address()),
        gas_payment_limit: Amount::MAX,
    });

    encode_call(relayer.private_key(), &call)
}

fn encode_call(
    key: &<<TestSpec as Spec>::CryptoSpec as CryptoSpec>::PrivateKey,
    call_message: &<TestRuntime<TestSpec> as DispatchCall>::Decodable,
) -> RawTx {
    let tx = default_test_signed_transaction::<TestRuntime<TestSpec>, TestSpec>(
        key,
        call_message,
        generation(),
        &<TestRuntime<TestSpec> as Runtime<TestSpec>>::chain_hash(),
    );

    RawTx::new(borsh::to_vec(&tx).unwrap())
}

async fn submit_tx(client: &Client, tx_body: RawTx) {
    let response = client
        .accept_tx(&api_types::AcceptTxBody {
            body: BASE64_STANDARD.encode(&tx_body),
        })
        .await
        .unwrap();
    tracing::info!(?response, "Transaction submitted");
}

async fn next_slot_events<S>(client: &Client, subscription: &mut S) -> Vec<LedgerEvent>
where
    S: Stream<Item = Result<Slot>> + Unpin,
{
    let slot = subscription.next().await.unwrap().unwrap();
    client
        .get_slot_filtered_events(&IntOrHash::Integer(slot.number), None)
        .await
        .unwrap()
        .clone()
}

fn find_event(events: &[LedgerEvent], event: &str) -> Option<Map<String, Value>> {
    events
        .iter()
        .find(|ev| ev.key == event)
        .map(|ev| ev.value.clone())
}

fn tx_set_relayer_config(relayer: &TestUser<TestSpec>) -> RawTx {
    let default_gas = Amount(2000);
    let domain_oracles = HashMap::from([
        (
            config_value!("HYPERLANE_BRIDGE_DOMAIN"),
            ExchangeRateAndGasPrice {
                gas_price: Amount(1),
                token_exchange_rate: 1,
            },
        ),
        (
            EVM_DOMAIN,
            ExchangeRateAndGasPrice {
                gas_price: Amount(1),
                token_exchange_rate: 1,
            },
        ),
    ]);
    let domain_gas = HashMap::from([
        (config_value!("HYPERLANE_BRIDGE_DOMAIN"), default_gas),
        (EVM_DOMAIN, default_gas),
    ]);
    let call = TestRuntimeCall::InterchainGasPaymaster(
        InterchainGasPaymasterCallMessage::SetRelayerConfig {
            domain_oracle_data: oracle_data_hashmap_to_safe_vec(domain_oracles),
            domain_default_gas: default_gas_hashmap_to_safe_vec(domain_gas),
            default_gas,
            beneficiary: Some(relayer.address()),
        },
    );

    encode_call(relayer.private_key(), &call)
}

fn generation() -> u64 {
    // The dockerized Hyperlane agent uses Unix milliseconds for generations.
    // Keep test-created transactions in the same range for shared credentials.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system time should be after the Unix epoch");

    now.as_secs()
        .saturating_mul(1_000)
        .saturating_add(u64::from(now.subsec_millis()))
}

async fn anvil_rpc_value(port: u16, method: &str, params: Value) -> Value {
    let resp = ReqwestClient::new()
        .post(format!("http://127.0.0.1:{port}"))
        .json(&json!({
            "id": 1,
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
        .send()
        .await
        .expect("Failed to call anvil")
        .json::<Value>()
        .await
        .expect("Failed to parse anvil response");

    if let Some(error) = resp.get("error") {
        panic!("Errors calling anvil json-rpc: {error:?}");
    }

    resp["result"].clone()
}

fn rpc_result_to_bytes(result: Value) -> Vec<u8> {
    match result {
        Value::String(text) => {
            if let Some(hex_str) = text.strip_prefix("0x") {
                hex::decode(hex_str).expect("Failed to decode hex state")
            } else {
                text.into_bytes()
            }
        }
        other => serde_json::to_vec(&other).expect("Failed to serialize anvil state"),
    }
}

// anvil_dumpState can return gzip-compressed bytes; keep flate2 to decode those snapshots.
fn maybe_decompress_gzip(bytes: Vec<u8>) -> Vec<u8> {
    if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut decoder = flate2::read::GzDecoder::new(bytes.as_slice());
        let mut out = Vec::new();
        decoder
            .read_to_end(&mut out)
            .expect("Failed to decompress anvil state");
        out
    } else {
        bytes
    }
}
