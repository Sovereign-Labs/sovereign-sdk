//! End-to-end tests of post-quantum frame transactions (type 0x06, leanSPHINCS, EIP-8288
//! aggregation): submission over JSON-RPC, signature aggregation on DA, and resync from DA.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use alloy_primitives::{keccak256, Address, Bytes, TxKind, B256, U256};
use borsh::BorshDeserialize;
use reqwest::Client;
use serde_json::{json, Value};
use sov_address::{EthereumAddress, FromVmAddress, MultiAddress};
use sov_blob_storage::PreferredBatchData;
use sov_evm::{
    AccountData, ContractCreationPolicy, Evm, EvmAuthenticatorInput, EvmChainSpec,
    EvmGenesisConfig, SpecId,
};
use sov_evm_test_utils::SimpleStorage;
use sov_mock_da::BlockProducingConfig;
use sov_modules_api::capabilities::TransactionAuthenticator;
use sov_modules_api::sov_universal_wallet::schema::UniversalWallet;
use sov_modules_api::transaction::Transaction;
use sov_modules_api::{Amount, FullyBakedTx, RawTx, Spec};
use sov_modules_stf_blueprint::GenesisParams;
use sov_paymaster::Paymaster;
use sov_pq_frame_tx::client::{bare_bytes, tx_hash};
use sov_pq_frame_tx::{
    FrameTxFees, PqEvmAuthenticator, PqEvmAuthenticatorInput, PqSigner, PQ_KEY_REGISTRY_ADDRESS,
};
use sov_rollup_interface::da::BlobReaderTrait;
use sov_rollup_interface::node::da::DaService;
use sov_sequencer::SequencerKindConfig;
use sov_stf_runner::processes::RollupProverConfig;
use sov_test_utils::runtime::genesis::optimistic::HighLevelOptimisticGenesisConfig;
use sov_test_utils::test_rollup::{GenesisSource, RollupBuilder, StoragePath, TestRollup};
use sov_test_utils::{generate_runtime, RtAgnosticBlueprintWithApis};

use crate::common::{
    raw_signed_eip1559, rpc_call, DEFAULT_EVM_BALANCE, DEFAULT_FUNDED_EVM_ACCOUNTS, EVM_EXTENSION,
    MAX_FEE_PER_GAS, SENDER_PRIV_KEY,
};
use crate::runtime::{EvmAdditionalApis, EvmTestSpec};

const FINALIZATION_BLOCKS: u32 = 2;
const RECIPIENT: Address = Address::new([0x5a; 20]);
const ECDSA_RECIPIENT: Address = Address::new([0x7b; 20]);
/// Multi-byte, asymmetric, so that encoding bugs show.
const TRANSFER_VALUE: u64 = 0x1234_5678;
const FEES: FrameTxFees = FrameTxFees {
    gas_limit: 1_000_000,
    max_fee_per_gas: MAX_FEE_PER_GAS,
    max_priority_fee_per_gas: 0,
};

generate_runtime! {
    name: PqRuntime,
    modules: [evm: Evm<S>, paymaster: Paymaster<S>],
    operating_mode: OperatingMode::Optimistic,
    minimal_genesis_config_type: sov_test_utils::runtime::genesis::optimistic::MinimalOptimisticGenesisConfig<S>,
    gas_enforcer: paymaster: Paymaster<S>,
    runtime_trait_impl_bounds: [S::Address: FromVmAddress<EthereumAddress>],
    kernel_type: sov_kernels::soft_confirmations::SoftConfirmationsKernel<'a, S>,
    auth_type: PqEvmAuthenticator<S, Self>,
    auth_call_wrapper: |call| match call {
        EvmAuthenticatorInput::Evm(call) => PqRuntimeCall::Evm(call),
        EvmAuthenticatorInput::Standard(call) => call,
    },
}

impl<S: Spec> sov_evm::EthereumAuthenticator<S> for PqRuntime<S>
where
    S::Address: FromVmAddress<EthereumAddress>,
    Transaction<Self, S>: UniversalWallet,
{
    fn add_ethereum_auth(tx: RawTx) -> <Self::Auth as TransactionAuthenticator<S>>::Input {
        PqEvmAuthenticatorInput::Evm(tx)
    }

    fn add_pq_frame_auth(tx: RawTx) -> Option<<Self::Auth as TransactionAuthenticator<S>>::Input> {
        Some(PqEvmAuthenticatorInput::PqFrame(tx))
    }
}

impl<S: Spec> sov_evm::HasEvm<S> for PqRuntime<S>
where
    S::Address: FromVmAddress<EthereumAddress>,
{
    type EvmPrecompiles = sov_evm::precompiles::NoCustomPrecompiles<S>;

    fn evm(&self) -> &Evm<S, Self::EvmPrecompiles> {
        &self.evm
    }
}

type S = EvmTestSpec;
type RT = PqRuntime<S>;
type PqBlueprint = RtAgnosticBlueprintWithApis<S, RT, EvmAdditionalApis>;

/// Two transfers and a contract creation from post-quantum accounts, plus an ECDSA transaction,
/// are soft-confirmed with their signatures, posted to DA with one aggregate proof instead of
/// their signatures, and replayed from DA to the same results.
#[tokio::test(flavor = "multi_thread")]
async fn pq_frame_tx_aggregated_and_resynced_from_da() -> anyhow::Result<()> {
    let alice = PqSigner::from_seed([0x11; 32]);
    let bob = PqSigner::from_seed([0x22; 32]);
    let rollup = setup_pq_rollup(&[alice.address(), bob.address()]).await;
    rollup.produce_enough_finalized_slots().await;
    rollup.wait_for_sequencer_ready().await?;
    let rpc = Rpc::new(&rollup);
    let chain_id = rpc.chain_id().await?;
    let start_height = rollup.da_service.get_head_block_header().await?.height;

    let transfer = alice.build_call(
        alice.address(),
        chain_id,
        0,
        TxKind::Call(RECIPIENT),
        U256::from(TRANSFER_VALUE),
        Bytes::new(),
        FEES,
    );
    let creation = bob.build_call(
        bob.address(),
        chain_id,
        0,
        TxKind::Create,
        U256::ZERO,
        SimpleStorage::BYTECODE.clone(),
        FEES,
    );
    // Every transaction's canonical (stored, rooted) bytes, by hash.
    let mut canonical_bytes = BTreeMap::new();
    let mut pq_hashes = Vec::new();
    for raw in [&transfer, &creation] {
        let hash = rpc.send_raw(raw).await?;
        assert_eq!(
            hash,
            keccak256(bare_bytes(raw)?),
            "the transaction hash of a frame transaction is the hash of its bare encoding"
        );
        pq_hashes.push(hash);
        canonical_bytes.insert(hash, bare_bytes(raw)?);
    }
    let ecdsa_signer: alloy::signers::local::PrivateKeySigner = SENDER_PRIV_KEY.parse()?;
    let ecdsa_raw = hex::decode(
        raw_signed_eip1559(
            &ecdsa_signer,
            chain_id,
            rpc.nonce(ecdsa_signer.address()).await?,
            100_000,
            TxKind::Call(ECDSA_RECIPIENT),
            U256::from(TRANSFER_VALUE),
            Bytes::new(),
            MAX_FEE_PER_GAS,
            0,
        )
        .await?
        .trim_start_matches("0x"),
    )?;
    let ecdsa_hash = rpc.send_raw(&ecdsa_raw).await?;
    canonical_bytes.insert(ecdsa_hash, ecdsa_raw.clone());

    for hash in canonical_bytes.keys() {
        assert_eq!(rpc.wait_for_receipt(*hash).await?["status"], "0x1");
    }
    let transfer_tx = rpc.transaction(pq_hashes[0]).await?;
    assert_eq!(transfer_tx["type"], "0x6");
    assert_eq!(transfer_tx["hash"], json!(pq_hashes[0]));
    assert_eq!(transfer_tx["from"], json!(alice.address()));
    assert_eq!(transfer_tx["to"], json!(RECIPIENT));
    assert_eq!(transfer_tx["value"], json!(U256::from(TRANSFER_VALUE)));
    let creation_receipt = rpc.wait_for_receipt(pq_hashes[1]).await?;
    assert_eq!(creation_receipt["type"], "0x6");
    assert!(
        !creation_receipt["contractAddress"].is_null(),
        "a frame transaction with an empty SENDER target creates a contract"
    );
    let creation_block = rpc
        .call(
            "eth_getBlockByNumber",
            json!([creation_receipt["blockNumber"], true]),
        )
        .await?;
    let creation_in_block = creation_block["transactions"]
        .as_array()
        .and_then(|txs| txs.iter().find(|tx| tx["hash"] == json!(pq_hashes[1])))
        .expect("the creation is in its receipt's block");
    assert_eq!(creation_in_block["type"], "0x6");
    assert_eq!(creation_in_block["from"], json!(bob.address()));
    assert_eq!(
        creation_in_block["input"],
        json!(Bytes::from(SimpleStorage::BYTECODE.to_vec()))
    );
    assert_eq!(
        rpc.balance(RECIPIENT).await?,
        U256::from(TRANSFER_VALUE),
        "the recipient receives the transferred value"
    );

    rollup.force_close_batch().await?;
    let mut all_hashes: BTreeSet<B256> = pq_hashes.iter().copied().collect();
    all_hashes.insert(ecdsa_hash);
    let batches = wait_for_batches_on_da(&rollup, &all_hashes, start_height).await?;
    assert_aggregated(&batches);
    // The ECDSA path posts the borsh-encoded `RlpEvmTransaction`, as before this change.
    let ecdsa_on_da = borsh::to_vec(&sov_evm::RlpEvmTransaction {
        rlp: ecdsa_raw.clone(),
    })?;
    assert!(
        batches.iter().flatten().any(|tx| matches!(
            borsh::from_slice(&tx.data),
            Ok(PqEvmAuthenticatorInput::Evm(raw)) if raw.data.to_vec() == ecdsa_on_da
        )),
        "the ECDSA transaction is posted to DA unchanged"
    );

    rollup.produce_enough_finalized_slots().await;
    rollup.wait_for_node_synced().await?;
    assert_transactions_roots(&rpc, &canonical_bytes).await?;
    let before = Snapshot::take(&rpc, &pq_hashes, alice.address()).await?;

    let (resynced, _keep_da_storage_alive) = restart_from_scratch_on_same_da(rollup).await?;
    resynced.wait_for_node_synced().await?;
    let resynced_rpc = Rpc::new(&resynced);
    for hash in &pq_hashes {
        resynced_rpc.wait_for_receipt(*hash).await?;
    }
    let after = Snapshot::take(&resynced_rpc, &pq_hashes, alice.address()).await?;
    assert_eq!(
        after, before,
        "replaying the aggregated batches from DA must reproduce the soft-confirmed results"
    );

    resynced.shutdown().await?;
    Ok(())
}

/// A key rotation (an EVM call to the key registry contract), then a transfer and a contract
/// creation signed with the new key, all in one aggregated batch; afterwards the old key no longer
/// authorizes the account.
#[tokio::test(flavor = "multi_thread")]
async fn pq_key_rotation_in_one_aggregated_batch() -> anyhow::Result<()> {
    let old_key = PqSigner::from_seed([0x33; 32]);
    let new_key = PqSigner::from_seed([0x44; 32]);
    let account = old_key.address();
    let rollup = setup_pq_rollup(&[account]).await;
    rollup.produce_enough_finalized_slots().await;
    rollup.wait_for_sequencer_ready().await?;
    let rpc = Rpc::new(&rollup);
    let chain_id = rpc.chain_id().await?;
    let start_height = rollup.da_service.get_head_block_header().await?.height;

    // Hold the batch open so that all three transactions land in one aggregated batch.
    rollup.pause_preferred_batches_and_wait().await?;
    // A malformed rotation (31-byte key) reverts in the key registry, so the sequencer refuses it
    // and the key is unchanged: the old key still signs the real rotation below.
    let malformed = old_key.build_call(
        account,
        chain_id,
        0,
        TxKind::Call(PQ_KEY_REGISTRY_ADDRESS),
        U256::ZERO,
        Bytes::copy_from_slice(&new_key.public_key()[..31]),
        FEES,
    );
    let error = rpc
        .send_raw(&malformed)
        .await
        .expect_err("a malformed rotation reverts");
    assert!(
        error.to_string().contains("Revert"),
        "unexpected error: {error}"
    );
    let rotation = old_key.build_rotation(account, chain_id, 0, new_key.public_key(), FEES);
    let rotation_hash = rpc.send_raw(&rotation).await?;
    let rotation_receipt = rpc.wait_for_receipt(rotation_hash).await?;
    assert_eq!(rotation_receipt["status"], "0x1");
    assert_eq!(
        rotation_receipt["to"],
        json!(PQ_KEY_REGISTRY_ADDRESS),
        "a rotation is an EVM call to the key registry"
    );

    let transfer = new_key.build_call(
        account,
        chain_id,
        1,
        TxKind::Call(RECIPIENT),
        U256::from(TRANSFER_VALUE),
        Bytes::new(),
        FEES,
    );
    let transfer_hash = rpc.send_raw(&transfer).await?;
    assert_eq!(rpc.wait_for_receipt(transfer_hash).await?["status"], "0x1");

    // The rotation advanced the account's EVM nonce like any call, so the receipt of a later
    // creation reports the address the contract was actually deployed at.
    let creation = new_key.build_call(
        account,
        chain_id,
        2,
        TxKind::Create,
        U256::ZERO,
        SimpleStorage::BYTECODE.clone(),
        FEES,
    );
    let creation_hash = rpc.send_raw(&creation).await?;
    let creation_receipt = rpc.wait_for_receipt(creation_hash).await?;
    assert_eq!(creation_receipt["status"], "0x1");
    let contract = account.create(2);
    assert_eq!(creation_receipt["contractAddress"], json!(contract));
    assert_ne!(
        rpc.code(contract).await?,
        Bytes::new(),
        "the receipt's contract address holds the deployed code"
    );

    let stale = old_key.build_call(
        account,
        chain_id,
        3,
        TxKind::Call(RECIPIENT),
        U256::from(1),
        Bytes::new(),
        FEES,
    );
    assert_unauthorized(
        &rpc,
        &stale,
        "the rotated-out key must no longer authorize the account",
    )
    .await;
    let unrelated = PqSigner::from_seed([0x55; 32]).build_call(
        account,
        chain_id,
        3,
        TxKind::Call(RECIPIENT),
        U256::from(1),
        Bytes::new(),
        FEES,
    );
    assert_unauthorized(
        &rpc,
        &unrelated,
        "a key the account's address is not derived from must not authorize it",
    )
    .await;

    rollup.resume_preferred_batches().await;
    rollup.force_close_batch().await?;
    let batches = wait_for_batches_on_da(
        &rollup,
        &BTreeSet::from([rotation_hash, transfer_hash, creation_hash]),
        start_height,
    )
    .await?;
    assert_eq!(
        batches.len(),
        1,
        "the rotation and the transactions signed with the new key share one aggregated batch"
    );
    assert_aggregated(&batches);

    rollup.produce_enough_finalized_slots().await;
    rollup.wait_for_node_synced().await?;
    let (resynced, _keep_da_storage_alive) = restart_from_scratch_on_same_da(rollup).await?;
    resynced.wait_for_node_synced().await?;
    let resynced_rpc = Rpc::new(&resynced);
    assert_eq!(
        resynced_rpc.wait_for_receipt(creation_hash).await?["status"],
        "0x1",
        "the transactions signed with the rotated-in key replay from DA"
    );
    assert_ne!(resynced_rpc.code(contract).await?, Bytes::new());
    assert_eq!(resynced_rpc.nonce(account).await?, 3);

    resynced.shutdown().await?;
    Ok(())
}

/// Every batch that carries a post-quantum transaction leads with a dependency proof and carries
/// its post-quantum transactions bare, without signatures.
fn assert_aggregated(batches: &[Vec<FullyBakedTx>]) {
    let mut pq_txs = 0;
    for batch in batches {
        let inputs: Vec<PqEvmAuthenticatorInput> = batch
            .iter()
            .map(|tx| borsh::from_slice(&tx.data).expect("valid authenticator input"))
            .collect();
        let frames: Vec<&RawTx> = inputs
            .iter()
            .filter_map(|input| match input {
                PqEvmAuthenticatorInput::PqFrame(raw) => Some(raw),
                _ => None,
            })
            .collect();
        if frames.is_empty() {
            continue;
        }
        assert!(
            matches!(inputs[0], PqEvmAuthenticatorInput::DependencyProof(_)),
            "a batch with post-quantum transactions leads with their dependency proof"
        );
        for raw in frames {
            pq_txs += 1;
            assert_eq!(
                raw.data.to_vec(),
                bare_bytes(&raw.data).expect("valid frame transaction"),
                "post-quantum transactions are posted without their signatures"
            );
            assert!(raw.data.len() < sov_pq_frame_tx::frame::SIGNATURE_LEN);
        }
    }
    assert!(
        pq_txs > 0,
        "the batches carry the post-quantum transactions"
    );
}

/// Submitting `raw` fails because its key does not authorize its sender.
async fn assert_unauthorized(rpc: &Rpc, raw: &[u8], context: &str) {
    let error = rpc.send_raw(raw).await.expect_err(context).to_string();
    assert!(
        error.contains("does not authorize transactions from"),
        "{context}; failed for another reason: {error}"
    );
}

/// Every block holding one of `canonical_bytes`' transactions commits to exactly those bytes:
/// the frame transactions' bare encodings and the ECDSA transactions' signed encodings.
async fn assert_transactions_roots(
    rpc: &Rpc,
    canonical_bytes: &BTreeMap<B256, Vec<u8>>,
) -> anyhow::Result<()> {
    let mut block_numbers = BTreeSet::new();
    for hash in canonical_bytes.keys() {
        let receipt = rpc.wait_for_receipt(*hash).await?;
        let number: alloy_primitives::U64 = serde_json::from_value(receipt["blockNumber"].clone())?;
        block_numbers.insert(number);
    }
    for number in block_numbers {
        let block = rpc
            .call("eth_getBlockByNumber", json!([number, false]))
            .await?;
        let hashes: Vec<B256> = serde_json::from_value(block["transactions"].clone())?;
        let txs = hashes
            .iter()
            .map(|hash| {
                let rlp = canonical_bytes
                    .get(hash)
                    .unwrap_or_else(|| panic!("block {number} holds unknown transaction {hash}"))
                    .clone();
                sov_evm::decode_evm_tx_envelope(&sov_evm::RlpEvmTransaction { rlp })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let expected = alloy::consensus::proofs::calculate_transaction_root(&txs);
        assert_eq!(
            serde_json::from_value::<B256>(block["transactionsRoot"].clone())?,
            expected,
            "block {number}'s transactionsRoot commits to the canonical transaction bytes"
        );
    }
    Ok(())
}

/// What must be identical before and after a resync from DA.
#[derive(Debug, PartialEq)]
struct Snapshot {
    sender_balance: U256,
    recipient_balance: U256,
    receipts: Vec<Value>,
    blocks: Vec<Value>,
}

impl Snapshot {
    async fn take(rpc: &Rpc, hashes: &[B256], sender: Address) -> anyhow::Result<Self> {
        let mut receipts = Vec::new();
        let mut blocks = Vec::new();
        for hash in hashes {
            let receipt = rpc.wait_for_receipt(*hash).await?;
            let block = rpc
                .call(
                    "eth_getBlockByNumber",
                    json!([receipt["blockNumber"], false]),
                )
                .await?;
            // The roots commit to the 0x06 encodings and receipts.
            blocks.push(json!([
                block["hash"],
                block["transactionsRoot"],
                block["receiptsRoot"],
                block["transactions"]
            ]));
            receipts.push(receipt);
        }
        Ok(Self {
            sender_balance: rpc.balance(sender).await?,
            recipient_balance: rpc.balance(RECIPIENT).await?,
            receipts,
            blocks,
        })
    }
}

struct Rpc {
    client: Client,
    addr: std::net::SocketAddr,
}

impl Rpc {
    fn new(rollup: &TestRollup<PqBlueprint>) -> Self {
        Self {
            client: Client::new(),
            addr: rollup.http_addr,
        }
    }

    async fn call(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        let response = rpc_call(&self.client, self.addr, method, params).await?;
        match response.get("error") {
            Some(error) => anyhow::bail!("{method} failed: {error}"),
            None => Ok(response["result"].clone()),
        }
    }

    async fn send_raw(&self, raw: &[u8]) -> anyhow::Result<B256> {
        let result = self
            .call(
                "eth_sendRawTransaction",
                json!([format!("0x{}", hex::encode(raw))]),
            )
            .await?;
        let hash: B256 = serde_json::from_value(result)?;
        if raw.first() == Some(&sov_evm::FRAME_TX_TYPE_ID) {
            assert_eq!(hash, tx_hash(raw)?);
        }
        Ok(hash)
    }

    async fn chain_id(&self) -> anyhow::Result<u64> {
        let id: alloy_primitives::U64 =
            serde_json::from_value(self.call("eth_chainId", json!([])).await?)?;
        Ok(id.to())
    }

    async fn balance(&self, address: Address) -> anyhow::Result<U256> {
        Ok(serde_json::from_value(
            self.call("eth_getBalance", json!([address, "latest"]))
                .await?,
        )?)
    }

    async fn nonce(&self, address: Address) -> anyhow::Result<u64> {
        let nonce: alloy_primitives::U64 = serde_json::from_value(
            self.call("eth_getTransactionCount", json!([address, "pending"]))
                .await?,
        )?;
        Ok(nonce.to())
    }

    async fn code(&self, address: Address) -> anyhow::Result<Bytes> {
        Ok(serde_json::from_value(
            self.call("eth_getCode", json!([address, "latest"])).await?,
        )?)
    }

    async fn transaction(&self, hash: B256) -> anyhow::Result<Value> {
        self.call("eth_getTransactionByHash", json!([hash])).await
    }

    async fn wait_for_receipt(&self, hash: B256) -> anyhow::Result<Value> {
        poll(|| async {
            let receipt = self
                .call("eth_getTransactionReceipt", json!([hash]))
                .await?;
            Ok((!receipt.is_null()).then_some(receipt))
        })
        .await
    }
}

async fn poll<T, F, Fut>(mut f: F) -> anyhow::Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Option<T>>>,
{
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut interval = tokio::time::interval(Duration::from_millis(50));
        loop {
            interval.tick().await;
            if let Some(value) = f().await? {
                return Ok(value);
            }
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("timed out"))?
}

/// The batches published on DA since `last_checked_height` that contain any of `tx_hashes`,
/// once all of them are published.
async fn wait_for_batches_on_da(
    rollup: &TestRollup<PqBlueprint>,
    tx_hashes: &BTreeSet<B256>,
    mut last_checked_height: u64,
) -> anyhow::Result<Vec<Vec<FullyBakedTx>>> {
    tokio::time::timeout(Duration::from_secs(60), async {
        let mut found = BTreeSet::new();
        let mut batches = Vec::new();
        // Paced, unlike `TestRollup::wait_for_txs_on_da`: aggregation delays publication by
        // hundreds of milliseconds, and producing DA blocks in a tight loop meanwhile would push
        // the resynced node's sequencer past the deferred-slots limit.
        let mut interval = tokio::time::interval(Duration::from_millis(100));
        loop {
            interval.tick().await;
            rollup.da_service.produce_block_now().await?;
            let head_height = rollup.da_service.get_head_block_header().await?.height;
            for height in last_checked_height + 1..=head_height {
                let mut block = rollup.da_service.get_block_at(height).await?;
                for blob in block.batch_blobs.iter_mut() {
                    let batch = PreferredBatchData::try_from_slice(blob.full_data())?;
                    let hashes: BTreeSet<B256> = batch
                        .data
                        .iter()
                        // The dependency proof has no transaction hash.
                        .filter_map(|tx| {
                            <PqEvmAuthenticator<S, RT> as TransactionAuthenticator<S>>::compute_tx_hash(tx).ok()
                        })
                        .map(|hash| B256::from(<[u8; 32]>::from(hash)))
                        .filter(|hash| tx_hashes.contains(hash))
                        .collect();
                    if !hashes.is_empty() {
                        found.extend(hashes);
                        batches.push(batch.data.to_vec());
                    }
                }
            }
            if found == *tx_hashes {
                return Ok(batches);
            }
            last_checked_height = head_height;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("timed out waiting for the transactions on DA"))?
}

async fn setup_pq_rollup(pq_accounts: &[Address]) -> TestRollup<PqBlueprint> {
    let (genesis, seq_da_address) = pq_genesis(pq_accounts);
    let storage = StoragePath::Tmp(Arc::new(tempfile::tempdir().expect("create tempdir")));

    RollupBuilder::<PqBlueprint>::new_with_storage_path(
        GenesisSource::CustomParams(GenesisParams { runtime: genesis }),
        BlockProducingConfig::Periodic {
            block_time_ms: 1_000,
        },
        FINALIZATION_BLOCKS,
        storage,
        false,
    )
    .set_config(|c| {
        c.max_concurrent_batch_blobs = 65536;
        c.rollup_prover_config = RollupProverConfig::Disabled;
        c.aggregated_proof_block_jump = 5;
        c.max_infos_in_db = 30;
        c.max_channel_size = 20;
        c.extension = Some(EVM_EXTENSION);
        if let SequencerKindConfig::Preferred(ref mut seq) = c.sequencer_config {
            seq.ideal_lag_behind_finalized_slot = 3;
        }
    })
    .set_da_config(|c| {
        c.sender_address = seq_da_address;
    })
    .start()
    .await
    .expect("start post-quantum test rollup")
}

fn pq_genesis(
    pq_accounts: &[Address],
) -> (
    GenesisConfig<S>,
    <<S as Spec>::Da as sov_rollup_interface::da::DaSpec>::Address,
) {
    let hl_genesis = HighLevelOptimisticGenesisConfig::<S>::generate();
    let seq_da_address = hl_genesis.initial_sequencer.da_address;
    let admin = hl_genesis.initial_sequencer.user_info.address();

    let funded: Vec<Address> = DEFAULT_FUNDED_EVM_ACCOUNTS
        .iter()
        .map(|addr| Address::from_str(addr).unwrap())
        .chain(pq_accounts.iter().copied())
        .collect();
    let evm_config = EvmGenesisConfig::<S> {
        accounts: funded
            .iter()
            .map(|addr| AccountData::empty_with_address(*addr))
            .chain([sov_pq_frame_tx::key_registry::genesis_account()])
            .collect(),
        initial_base_fee: 10,
        genesis_timestamp: 0,
        chain_spec: EvmChainSpec {
            block_gas_limit: 100_000_000_000,
            tx_gas_limit: Some(30_000_000),
            hardforks: vec![(0, SpecId::CANCUN)],
            ..EvmChainSpec::default()
        },
        contract_creation_policy: ContractCreationPolicy::Everyone,
        enabled_custom_precompiles: BTreeSet::new(),
        admin,
    };

    let mut genesis = GenesisConfig::from_minimal_config(
        hl_genesis.into(),
        evm_config,
        sov_paymaster::PaymasterConfig::default(),
    );
    if let Some(token_cfg) = genesis.bank.gas_token_config.as_mut() {
        for addr in funded {
            token_cfg.address_and_balances.push((
                MultiAddress::Vm(EthereumAddress::from(addr)),
                Amount::new(DEFAULT_EVM_BALANCE),
            ));
        }
    }

    (genesis, seq_da_address)
}

async fn restart_from_scratch_on_same_da(
    rollup: TestRollup<PqBlueprint>,
) -> anyhow::Result<(TestRollup<PqBlueprint>, StoragePath)> {
    let builder = rollup.shutdown().await?;
    let keep_da_storage_alive = builder.storage_path();
    let fresh_storage = StoragePath::Tmp(Arc::new(tempfile::tempdir()?));
    let rollup = builder
        .set_config(|c| c.storage = fresh_storage)
        .start()
        .await?;
    Ok((rollup, keep_da_storage_alive))
}

/// Batches applied by the STF: a bare (unsigned) frame transaction is only accepted when a valid
/// dependency proof for exactly the batch's claims leads the batch.
#[test]
fn pq_bare_frame_txs_require_a_valid_leading_dependency_proof() {
    type Auth = PqEvmAuthenticator<S, RT>;
    let signers: Vec<PqSigner> = (0x60..0x6a)
        .map(|seed| PqSigner::from_seed([seed; 32]))
        .collect();
    let addresses: Vec<Address> = signers.iter().map(PqSigner::address).collect();
    let (genesis, preferred_sequencer) = pq_genesis(&addresses);
    let mut runner: sov_test_utils::runtime::TestRunner<RT, S> =
        sov_test_utils::runtime::TestRunner::new_with_genesis(
            genesis.into_genesis_params(),
            RT::default(),
        );
    let chain_id: u64 = sov_modules_api::macros::config_value!("CHAIN_ID");

    // A signed transfer (network wrapper form) from each signer.
    let wrappers: Vec<Vec<u8>> = signers
        .iter()
        .map(|signer| {
            signer.build_call(
                signer.address(),
                chain_id,
                0,
                TxKind::Call(RECIPIENT),
                U256::from(TRANSFER_VALUE),
                Bytes::new(),
                FEES,
            )
        })
        .collect();
    let frame = |raw: Vec<u8>| {
        FullyBakedTx::new(
            borsh::to_vec(&PqEvmAuthenticatorInput::PqFrame(RawTx::new(raw))).unwrap(),
        )
    };
    let signed = |i: usize| frame(wrappers[i].clone());
    let bare = |i: usize| frame(bare_bytes(&wrappers[i]).unwrap());
    // `[dependency proof, bare txs...]` as the sequencer would post it to DA.
    let aggregated = |indices: &[usize]| {
        let txs: Vec<FullyBakedTx> = indices.iter().map(|i| signed(*i)).collect();
        Auth::prepare_batch_for_da(&txs)
            .expect("aggregation succeeds")
            .expect("the batch has post-quantum transactions")
    };
    let garbage_proof = FullyBakedTx::new(
        borsh::to_vec(&PqEvmAuthenticatorInput::DependencyProof(RawTx::new(
            borsh::to_vec(&sov_pq_frame_tx::DependencyProofEnvelope {
                proof_system: 0,
                proof: vec![0x42; 1000],
            })
            .unwrap(),
        )))
        .unwrap(),
    );

    let proof_for_2 = aggregated(&[2]);
    let proof_for_6 = aggregated(&[6]);
    /// A batch, and whether each listed signer's transaction in it succeeds.
    type Case = (&'static str, Vec<FullyBakedTx>, Vec<(usize, bool)>);
    let cases: Vec<Case> = vec![
        (
            "an invalid proof proves nothing",
            vec![garbage_proof, bare(0)],
            vec![(0, false)],
        ),
        (
            "a bare transaction needs a proof",
            vec![bare(1)],
            vec![(1, false)],
        ),
        (
            "a proof must cover every bare transaction of its batch",
            [proof_for_2.clone(), vec![bare(3)]].concat(),
            vec![(2, false), (3, false)],
        ),
        (
            "a valid proof authenticates its bare transactions",
            aggregated(&[4, 5]),
            vec![(4, true), (5, true)],
        ),
        (
            "a signed transaction needs no proof",
            vec![signed(7)],
            vec![(7, true)],
        ),
        (
            "a proof is only valid as the first entry of a batch",
            [vec![signed(8)], proof_for_6].concat(),
            vec![(8, true), (6, false)],
        ),
    ];

    for (sequence_number, (case, batch, expected)) in (0..).zip(cases) {
        let txs = batch
            .into_iter()
            .map(sov_test_utils::TransactionType::PreAuthenticated)
            .collect::<Vec<_>>();
        // Posted by the preferred sequencer, as the sequencer posts aggregated batches.
        let mut nonces = runner.nonces().clone();
        let blobs =
            sov_test_utils::runtime::TestRunner::<RT, S>::soft_confirmation_batches_to_blobs(
                vec![sov_test_utils::SoftConfirmationBlobInfo {
                    batch_type: txs.into(),
                    sequencer_address: preferred_sequencer,
                    sequencer_info: sov_test_utils::SequencerInfo::Preferred {
                        slots_to_advance: 1,
                        sequence_number,
                    },
                }],
                &mut nonces,
            );
        let (slot, _) = runner.execute(blobs);
        assert_eq!(
            slot.batch_receipts.len(),
            1,
            "{case}: discarded blobs: {:?}",
            slot.discarded_blobs
        );
        let receipts = &slot.batch_receipts[0].tx_receipts;
        for (i, should_succeed) in expected {
            let hash = sov_rollup_interface::TxHash::new(tx_hash(&wrappers[i]).unwrap().0);
            let succeeded = receipts
                .iter()
                .find(|receipt| receipt.tx_hash == hash)
                .is_some_and(|receipt| receipt.receipt.is_successful());
            assert_eq!(succeeded, should_succeed, "{case}: transaction {i}");
        }
    }
}
