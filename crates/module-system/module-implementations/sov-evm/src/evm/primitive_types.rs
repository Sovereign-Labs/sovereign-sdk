use std::ops::Range;

use super::eth_receipt::serde_bincode_compat::Receipt as ReceiptBincodeCompat;
use super::eth_receipt::EthReceipt;
use super::frame_tx::FrameTxBare;
use alloy_consensus::proofs::{calculate_receipt_root, calculate_transaction_root};
use alloy_consensus::{
    serde_bincode_compat::Header as HeaderBincodeCompat, transaction::Recovered, Header,
};
use alloy_consensus::{EthereumTxEnvelope, Transaction, TxEip4844, TxReceipt, EMPTY_ROOT_HASH};
use alloy_eips::{Encodable2718, Typed2718};
use alloy_primitives::private::alloy_rlp::Encodable;
use alloy_primitives::{Address, Bytes, Sealable, Sealed, TxKind, B256, U256};
use alloy_primitives::{Bloom, TxHash};
use bytes::BufMut;
use derive_more::{Deref, DerefMut};
use derive_new::new;
use serde_with::serde_as;
use sov_modules_api::macros::UniversalWallet;
use sov_rollup_interface::da::Time;

const SYNTHETIC_BLOCK_HASH_PLACEHOLDER: &[u8; 32] =
    b"synthetic_block_hash\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";

pub fn synthetic_block_hash_for(block_number: u64, num_txs: u32) -> B256 {
    let mut hash = *SYNTHETIC_BLOCK_HASH_PLACEHOLDER;
    hash[20..28].copy_from_slice(&block_number.to_be_bytes());
    hash[28..32].copy_from_slice(&num_txs.to_be_bytes());
    hash.into()
}

#[cfg(feature = "native")]
pub fn is_synthetic_block_hash(hash: &B256) -> bool {
    hash.iter()
        .take(20)
        .eq(SYNTHETIC_BLOCK_HASH_PLACEHOLDER.iter().take(20))
}

#[cfg(feature = "native")]
pub fn parse_synthetic_block_hash(hash: &B256) -> Option<(u64, u32)> {
    if !is_synthetic_block_hash(hash) {
        return None;
    }
    let block_number = u64::from_be_bytes(hash[20..28].try_into().unwrap());
    let num_txs = u32::from_be_bytes(hash[28..32].try_into().unwrap());
    Some((block_number, num_txs))
}

/// Signed ethereum transaction
pub type TransactionSigned = EthereumTxEnvelope<TxEip4844>;
/// A transaction stored by `sov-evm`: either a signed Ethereum transaction or a bare type-0x06
/// frame transaction.
///
/// Serialized (via `evm_tx_envelope_bincode_compat`) exactly like alloy's bincode-compatible
/// `EthereumTxEnvelope` for the `Eth` variant, so stored ECDSA transactions are byte-identical.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvmTxEnvelope {
    /// A signed Ethereum transaction (types 0-4).
    Eth(TransactionSigned),
    /// A bare type-0x06 frame transaction.
    Frame(FrameTxBare),
}

impl From<TransactionSigned> for EvmTxEnvelope {
    fn from(tx: TransactionSigned) -> Self {
        Self::Eth(tx)
    }
}

impl From<FrameTxBare> for EvmTxEnvelope {
    fn from(tx: FrameTxBare) -> Self {
        Self::Frame(tx)
    }
}

/// Returned by [`EvmTxEnvelope::input`] for a frame transaction without a SENDER frame.
static EMPTY_BYTES: Bytes = Bytes::new();

impl EvmTxEnvelope {
    /// The transaction hash. For frame transactions this is `keccak256(0x06 ‖ rlp(payload))`.
    pub fn hash(&self) -> &B256 {
        match self {
            Self::Eth(tx) => tx.hash(),
            Self::Frame(tx) => tx.hash(),
        }
    }

    /// The inner Ethereum transaction, if this is not a frame transaction.
    pub fn as_eth(&self) -> Option<&TransactionSigned> {
        match self {
            Self::Eth(tx) => Some(tx),
            Self::Frame(_) => None,
        }
    }

    /// The inner frame transaction, if this is one.
    pub fn as_frame(&self) -> Option<&FrameTxBare> {
        match self {
            Self::Eth(_) => None,
            Self::Frame(tx) => Some(tx),
        }
    }

    /// The transaction nonce.
    pub fn nonce(&self) -> u64 {
        match self {
            Self::Eth(tx) => tx.nonce(),
            Self::Frame(tx) => tx.tx().nonce,
        }
    }

    /// The gas limit. For frame transactions this is the SENDER frame's execution limit.
    pub fn gas_limit(&self) -> u64 {
        match self {
            Self::Eth(tx) => tx.gas_limit(),
            Self::Frame(tx) => tx.sender_frame().map_or(0, |frame| frame.limits.exec),
        }
    }

    /// The chain id, if any.
    pub fn chain_id(&self) -> Option<u64> {
        match self {
            Self::Eth(tx) => tx.chain_id(),
            Self::Frame(tx) => Some(tx.tx().chain_id),
        }
    }

    /// The call target. For frame transactions this is the SENDER frame's target.
    pub fn kind(&self) -> TxKind {
        match self {
            Self::Eth(tx) => tx.kind(),
            Self::Frame(tx) => tx
                .sender_frame()
                .map_or(TxKind::Create, |frame| frame.target),
        }
    }

    /// The call recipient, or `None` for contract creation.
    pub fn to(&self) -> Option<Address> {
        self.kind().to().copied()
    }

    /// The transferred value. For frame transactions this is the SENDER frame's value.
    pub fn value(&self) -> U256 {
        match self {
            Self::Eth(tx) => tx.value(),
            Self::Frame(tx) => tx.sender_frame().map_or(U256::ZERO, |frame| frame.value),
        }
    }

    /// The calldata. For frame transactions this is the SENDER frame's data.
    pub fn input(&self) -> &Bytes {
        match self {
            Self::Eth(tx) => tx.input(),
            Self::Frame(tx) => tx.sender_frame().map_or(&EMPTY_BYTES, |frame| &frame.data),
        }
    }

    /// The maximum fee per gas.
    pub fn max_fee_per_gas(&self) -> u128 {
        match self {
            Self::Eth(tx) => tx.max_fee_per_gas(),
            Self::Frame(tx) => tx.tx().fees.max_fee_per_gas,
        }
    }

    /// The maximum priority fee per gas, if the transaction has dynamic fees.
    pub fn max_priority_fee_per_gas(&self) -> Option<u128> {
        match self {
            Self::Eth(tx) => tx.max_priority_fee_per_gas(),
            Self::Frame(tx) => Some(tx.tx().fees.max_priority_fee_per_gas),
        }
    }

    /// The EIP-1559 effective gas price for the given base fee.
    pub fn effective_gas_price(&self, base_fee: Option<u64>) -> u128 {
        match self {
            Self::Eth(tx) => tx.effective_gas_price(base_fee),
            Self::Frame(tx) => {
                let fees = &tx.tx().fees;
                match base_fee {
                    None => fees.max_fee_per_gas,
                    Some(base_fee) => {
                        let tip = fees
                            .max_fee_per_gas
                            .saturating_sub(base_fee as u128)
                            .min(fees.max_priority_fee_per_gas);
                        tip.saturating_add(base_fee as u128)
                    }
                }
            }
        }
    }
}

impl Typed2718 for EvmTxEnvelope {
    fn ty(&self) -> u8 {
        match self {
            Self::Eth(tx) => tx.ty(),
            Self::Frame(_) => super::frame_tx::FRAME_TX_TYPE_ID,
        }
    }
}

impl Encodable2718 for EvmTxEnvelope {
    fn encode_2718_len(&self) -> usize {
        match self {
            Self::Eth(tx) => tx.encode_2718_len(),
            Self::Frame(tx) => tx.raw().len(),
        }
    }

    fn encode_2718(&self, out: &mut dyn BufMut) {
        match self {
            Self::Eth(tx) => tx.encode_2718(out),
            Self::Frame(tx) => out.put_slice(tx.raw()),
        }
    }
}

/// Network encoding: the EIP-2718 bytes wrapped in an RLP string header (bare RLP for legacy).
impl Encodable for EvmTxEnvelope {
    fn encode(&self, out: &mut dyn BufMut) {
        match self {
            Self::Eth(tx) => tx.encode(out),
            Self::Frame(_) => self.network_encode(out),
        }
    }

    fn length(&self) -> usize {
        match self {
            Self::Eth(tx) => tx.length(),
            Self::Frame(_) => self.network_len(),
        }
    }
}

/// Bincode-compatible (and BCS-compatible) serialization of [`EvmTxEnvelope`].
///
/// Mirrors the layout of alloy's `serde_bincode_compat::EthereumTxEnvelope` — a
/// `{ signature, transaction }` struct whose `transaction` enum lists Legacy, Eip2930, Eip1559,
/// Eip4844 and Eip7702 in that order — and appends a `Frame(Bytes)` variant at index 5 holding
/// the bare frame transaction. Frame transactions carry no ECDSA signature, so a fixed all-zero
/// signature is written for them and enforced on read.
pub mod evm_tx_envelope_bincode_compat {
    use alloc::borrow::Cow;
    use alloy_consensus::transaction::serde_bincode_compat as alloy_compat;
    use alloy_consensus::{EthereumTypedTransaction, TxEip4844};
    use alloy_primitives::{Bytes, Signature, U256};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use serde_with::{DeserializeAs, SerializeAs};

    extern crate alloc;

    use super::{EvmTxEnvelope, FrameTxBare, TransactionSigned};

    /// The placeholder signature stored with frame transactions.
    pub(crate) const FRAME_TX_SIGNATURE: Signature = Signature::new(U256::ZERO, U256::ZERO, false);

    /// Bincode-compatible representation of [`EvmTxEnvelope`].
    #[derive(Debug, Serialize, Deserialize)]
    #[serde(rename = "EthereumTxEnvelope")]
    pub struct EvmTxEnvelopeCompat<'a> {
        signature: Signature,
        transaction: EvmTypedTransactionCompat<'a>,
    }

    #[derive(Debug, Serialize, Deserialize)]
    #[serde(rename = "EthereumTypedTransaction")]
    enum EvmTypedTransactionCompat<'a> {
        Legacy(alloy_compat::TxLegacy<'a>),
        Eip2930(alloy_compat::TxEip2930<'a>),
        Eip1559(alloy_compat::TxEip1559<'a>),
        Eip4844(Cow<'a, TxEip4844>),
        Eip7702(alloy_compat::TxEip7702<'a>),
        /// Appended variant: the bare `0x06 ‖ rlp(payload)` bytes of a frame transaction.
        Frame(Bytes),
    }

    impl SerializeAs<EvmTxEnvelope> for EvmTxEnvelopeCompat<'_> {
        fn serialize_as<S: Serializer>(
            source: &EvmTxEnvelope,
            serializer: S,
        ) -> Result<S::Ok, S::Error> {
            match source {
                // Delegate to alloy so ECDSA bytes are identical by construction.
                EvmTxEnvelope::Eth(tx) => {
                    alloy_compat::EthereumTxEnvelope::<'_, TxEip4844>::from(tx)
                        .serialize(serializer)
                }
                EvmTxEnvelope::Frame(tx) => EvmTxEnvelopeCompat {
                    signature: FRAME_TX_SIGNATURE,
                    transaction: EvmTypedTransactionCompat::Frame(tx.raw().clone()),
                }
                .serialize(serializer),
            }
        }
    }

    impl<'de> DeserializeAs<'de, EvmTxEnvelope> for EvmTxEnvelopeCompat<'de> {
        fn deserialize_as<D: Deserializer<'de>>(
            deserializer: D,
        ) -> Result<EvmTxEnvelope, D::Error> {
            let EvmTxEnvelopeCompat {
                signature,
                transaction,
            } = EvmTxEnvelopeCompat::deserialize(deserializer)?;
            let typed: EthereumTypedTransaction<TxEip4844> = match transaction {
                EvmTypedTransactionCompat::Legacy(tx) => {
                    EthereumTypedTransaction::Legacy(tx.into())
                }
                EvmTypedTransactionCompat::Eip2930(tx) => {
                    EthereumTypedTransaction::Eip2930(tx.into())
                }
                EvmTypedTransactionCompat::Eip1559(tx) => {
                    EthereumTypedTransaction::Eip1559(tx.into())
                }
                EvmTypedTransactionCompat::Eip4844(tx) => {
                    EthereumTypedTransaction::Eip4844(tx.into_owned())
                }
                EvmTypedTransactionCompat::Eip7702(tx) => {
                    EthereumTypedTransaction::Eip7702(tx.into())
                }
                EvmTypedTransactionCompat::Frame(raw) => {
                    if signature != FRAME_TX_SIGNATURE {
                        return Err(serde::de::Error::custom(
                            "frame transaction must be stored with the zero signature",
                        ));
                    }
                    let tx = FrameTxBare::decode_bare(&raw).map_err(serde::de::Error::custom)?;
                    return Ok(EvmTxEnvelope::Frame(tx));
                }
            };
            Ok(EvmTxEnvelope::Eth(TransactionSigned::new_unhashed(
                typed, signature,
            )))
        }
    }
}

/// Block body with TransactionSigned
pub type BlockBody<T = TransactionSigned, H = Header> = alloy_consensus::BlockBody<T, H>;

/// RLP encoded evm transaction.
#[derive(
    borsh::BorshDeserialize,
    borsh::BorshSerialize,
    Debug,
    PartialEq,
    Eq,
    Clone,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
    UniversalWallet,
)]
pub struct RlpEvmTransaction {
    /// Rlp data.
    pub rlp: Vec<u8>,
}

#[serde_as]
#[derive(Debug, PartialEq, Clone, serde::Serialize, serde::Deserialize, Deref, DerefMut, new)]
pub struct TxSignedAndRecovered {
    /// Signer of the transaction
    pub(crate) signer: Address,
    /// Signed transaction
    /// https://reth.rs/docs/reth_primitives/serde_bincode_compat/index.html
    #[serde_as(as = "evm_tx_envelope_bincode_compat::EvmTxEnvelopeCompat<'_>")]
    #[deref]
    #[deref_mut]
    pub(crate) signed_transaction: EvmTxEnvelope,
    /// Block the transaction was added to
    pub block_number: u64,
}

impl Encodable2718 for TxSignedAndRecovered {
    fn encode_2718(&self, out: &mut dyn BufMut) {
        self.signed_transaction.encode_2718(out);
    }

    fn encode_2718_len(&self) -> usize {
        self.signed_transaction.encode_2718_len()
    }
}

impl Typed2718 for TxSignedAndRecovered {
    fn ty(&self) -> u8 {
        self.signed_transaction.ty()
    }
}

impl Encodable for TxSignedAndRecovered {
    fn encode(&self, out: &mut dyn BufMut) {
        self.signed_transaction.encode(out);
    }
}

impl TxSignedAndRecovered {
    /// The stored transaction.
    pub fn signed_transaction(&self) -> &EvmTxEnvelope {
        &self.signed_transaction
    }
}

/// A pending Ethereum transaction.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PendingTransaction {
    pub(crate) transaction: TxSignedAndRecovered,
    pub(crate) receipt: Receipt,
    pub(crate) time: Time,
}

impl PendingTransaction {
    pub(crate) fn new(transaction: TxSignedAndRecovered, receipt: Receipt, time: Time) -> Self {
        Self {
            transaction,
            receipt,
            time,
        }
    }
}

#[serde_as]
#[derive(Debug, PartialEq, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct Block {
    /// Block header.
    /// https://reth.rs/docs/reth_primitives/serde_bincode_compat/index.html
    #[serde_as(as = "HeaderBincodeCompat")]
    pub header: Header,

    /// Transactions in this block.
    pub transactions: Range<u64>,
}

impl Block {
    pub(crate) fn seal(self) -> SealedBlock {
        SealedBlock {
            header: self.header.seal_slow(),
            transactions: self.transactions,
            rlp_size: 0, // Will be set in finalize_hook when transactions are available
        }
    }

    #[cfg(feature = "native")]
    pub(crate) fn seal_with_size(self, transactions: Vec<EvmTxEnvelope>) -> SealedBlock {
        let rlp_size = self.calculate_rlp_size(transactions);
        SealedBlock {
            header: self.header.seal_slow(),
            transactions: self.transactions,
            rlp_size,
        }
    }

    #[cfg(feature = "native")]
    fn calculate_rlp_size(&self, transactions: Vec<EvmTxEnvelope>) -> usize {
        let body = BlockBody {
            transactions,
            ommers: vec![],
            withdrawals: None,
        };
        alloy_consensus::Block::rlp_length_for(&self.header, &body)
    }
}

/// A synthetic block header without the roots (txs, receipts) and bloom, and gas used.
/// "synthetic" here means that the header has a fake hash which we can reverse engineer to identify which transaction are in the block.
#[derive(Debug, PartialEq, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct SyntheticBlockWithoutRootsAndBloom {
    /// The synthetic block header. All fields are set except for the roots (txs, receipts) and bloom, and gas used.
    /// Note that the state root is also synthetic;
    /// https://reth.rs/docs/reth_primitives/serde_bincode_compat/index.html
    header_without_roots_bloom_and_gas_used: Header,

    /// Transactions in this synthetic block.
    pub transactions: Range<u64>,
}

fn xor_hashes(a: B256, b: B256) -> B256 {
    let mut result = B256::ZERO;
    for ((a_byte, b_byte), result_byte) in a.iter().zip(b.iter()).zip(result.iter_mut()) {
        *result_byte = a_byte ^ b_byte;
    }
    result
}

impl SyntheticBlockWithoutRootsAndBloom {
    /// Creates a new synthetic block header.
    pub fn new(mut header: Header, transactions: Range<u64>) -> Self {
        if header.state_root == EMPTY_ROOT_HASH {
            header.state_root = xor_hashes(header.parent_hash, header.transactions_root);
        }
        Self {
            header_without_roots_bloom_and_gas_used: header,
            transactions,
        }
    }

    /// Returns the block number of the synthetic block.
    pub fn block_number(&self) -> u64 {
        self.header_without_roots_bloom_and_gas_used.number
    }

    /// Returns the synthetic block hash.
    pub fn hash(&self) -> B256 {
        synthetic_block_hash_for(
            self.header_without_roots_bloom_and_gas_used.number,
            (self.transactions.end - self.transactions.start)
                .try_into()
                .expect("Transactions range should be less than u32::MAX"),
        )
    }

    /// Returns the number of transactions in the synthetic block.
    pub fn num_transactions(&self) -> u64 {
        self.transactions.end - self.transactions.start
    }

    /// Returns the index of the first transaction in the synthetic block.
    pub fn first_tx_index(&self) -> u64 {
        self.transactions.start
    }

    /// Returns the index of the last transaction in the synthetic block. If the block is empty, returns the index of the last tx in the previous block.
    pub fn last_tx_index(&self) -> u64 {
        self.transactions.end.saturating_sub(1)
    }

    /// Returns the header of the synthetic block.
    pub fn partial_header(&self) -> &Header {
        &self.header_without_roots_bloom_and_gas_used
    }

    /// Finishes the synthetic block and seals it. Returns the sealed synthetic block and the transactions that were added to the block.
    /// This function is relatively heavy, since it computes the tx and receipts roots.
    ///
    /// We pass the transactions as an owned type and return it rather than using a reference since some reth helpers require constructing types
    /// with Vec<Tx>.
    pub fn finish_and_seal(
        mut self,
        transactions: Vec<TxSignedAndRecovered>,
        receipts: &[EthReceipt],
    ) -> (SealedSynthetic, Vec<TxSignedAndRecovered>) {
        assert_eq!(
            transactions.len(),
            receipts.len(),
            "Transactions and receipts must have the same length"
        );
        let gas_used = receipts.last().map_or(0, |r| r.cumulative_gas_used);

        let hash = self.hash();
        let tx_root = calculate_transaction_root(transactions.as_slice());
        let receipts_root = calculate_receipt_root(receipts);
        let bloom = receipts
            .iter()
            .fold(Bloom::ZERO, |bloom, r| bloom | r.bloom());
        self.header_without_roots_bloom_and_gas_used.logs_bloom = bloom;
        self.header_without_roots_bloom_and_gas_used.gas_used = gas_used;
        self.header_without_roots_bloom_and_gas_used
            .transactions_root = tx_root;
        self.header_without_roots_bloom_and_gas_used.receipts_root = receipts_root;

        let body = BlockBody {
            transactions,
            ommers: vec![],
            withdrawals: None,
        };
        let rlp_size = alloy_consensus::Block::rlp_length_for(
            &self.header_without_roots_bloom_and_gas_used,
            &body,
        );
        let txs = body.transactions;

        (
            SealedSynthetic {
                header: Sealed::new_unchecked(self.header_without_roots_bloom_and_gas_used, hash),
                transactions: self.transactions,
                rlp_size,
            },
            txs,
        )
    }
}

#[serde_as]
#[derive(Debug, PartialEq, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct SealedSynthetic {
    // The synthetic block header. Contains real bloom, tx root, and receipts root but, but the block hash will be fake.
    pub header: Sealed<Header>,
    /// The transactions in the synthetic block.
    pub transactions: Range<u64>,
    /// The RLP encoded size of the block (header + body).
    pub rlp_size: usize,
}

/// Block with sealed header.
#[derive(Debug, PartialEq, Clone, Deref, DerefMut)]
pub struct SealedBlock {
    /// Block header.
    #[deref]
    #[deref_mut]
    pub header: Sealed<Header>,

    /// Transactions in this block.
    pub transactions: Range<u64>,

    /// RLP encoded size of the block (header + body).
    /// Cached to avoid re-fetching transactions for RPC queries.
    pub rlp_size: usize,
}

impl SealedBlock {
    /// Returns the block header.
    pub fn header(&self) -> &Sealed<Header> {
        &self.header
    }

    /// Returns the block transactions.
    pub fn transactions(&self) -> &Range<u64> {
        &self.transactions
    }

    /// EIP1559 base fee.
    pub fn base_fee(&self) -> u64 {
        self.header
            .base_fee_per_gas
            .expect("We set it at genesis and never remove it — only overwrite it")
    }
}

impl serde::Serialize for SealedBlock {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;

        let mut s = serializer.serialize_struct("SealedBlock", 4)?;
        // serialize inner Header using bincode-compat wrapper
        s.serialize_field("header", &HeaderBincodeCompat::from(self.header.inner()))?;
        s.serialize_field("seal", &self.header.seal())?;
        s.serialize_field("transactions", &self.transactions)?;
        s.serialize_field("rlp_size", &self.rlp_size)?;
        s.end()
    }
}

impl<'de> serde::Deserialize<'de> for SealedBlock {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[serde_as]
        #[derive(serde::Deserialize)]
        struct Raw {
            /// https://reth.rs/docs/reth_primitives/serde_bincode_compat/index.html
            #[serde_as(as = "HeaderBincodeCompat")]
            header: Header,
            seal: B256,
            transactions: Range<u64>,
            #[serde(default)]
            rlp_size: usize,
        }

        let Raw {
            header,
            seal,
            transactions,
            rlp_size,
        } = Raw::deserialize(deserializer)?;
        Ok(SealedBlock {
            header: Sealed::new_unchecked(header, seal),
            transactions,
            rlp_size,
        })
    }
}

#[cfg(feature = "native")]
/// Sealed or pending block.
#[derive(Debug)]
pub enum MaybeSealedBlock {
    /// SealedBlock
    Sealed(SealedBlock),
    /// A synthetic block whose number matches the pending block number. It may be slightly older than the newest pending block
    PendingSynthetic(SyntheticBlockWithoutRootsAndBloom),
    /// A synthetic block whose number is different from the pending block number.
    /// This block is either in the past, or it doesn't exist yet
    PastSynthetic(SyntheticBlockWithoutRootsAndBloom),
}

#[cfg(feature = "native")]
impl MaybeSealedBlock {
    /// Hash of the block.
    pub fn hash(&self) -> Option<B256> {
        Some(match self {
            Self::Sealed(block) => block.header.hash(),
            Self::PendingSynthetic(block) => block.hash(),
            Self::PastSynthetic(block) => block.hash(),
        })
    }

    /// The block number.
    pub fn number(&self) -> u64 {
        match self {
            Self::Sealed(block) => block.header.number,
            Self::PendingSynthetic(block) => block.header_without_roots_bloom_and_gas_used.number,
            Self::PastSynthetic(block) => block.header_without_roots_bloom_and_gas_used.number,
        }
    }

    /// The range of transactions in the block
    pub fn tx_range(&self) -> Range<u64> {
        self.transactions_start()..self.transactions_end()
    }

    /// Index of the first transaction in the block.
    pub fn transactions_start(&self) -> u64 {
        match self {
            Self::Sealed(block) => block.transactions.start,
            Self::PendingSynthetic(block) => block.transactions.start,
            Self::PastSynthetic(block) => block.transactions.start,
        }
    }

    /// Index of the last transaction in the block.
    pub fn transactions_end(&self) -> u64 {
        match self {
            Self::Sealed(block) => block.transactions.end,
            Self::PendingSynthetic(block) => block.transactions.end,
            Self::PastSynthetic(block) => block.transactions.end,
        }
    }

    /// The block timestamp.
    pub fn timestamp(&self) -> u64 {
        match self {
            Self::Sealed(block) => block.header.timestamp,
            Self::PendingSynthetic(block) => {
                block.header_without_roots_bloom_and_gas_used.timestamp
            }
            Self::PastSynthetic(block) => block.header_without_roots_bloom_and_gas_used.timestamp,
        }
    }

    /// The block header.
    pub fn maybe_partial_header(&self) -> &Header {
        match self {
            Self::Sealed(block) => block.header.inner(),
            Self::PendingSynthetic(block) => &block.header_without_roots_bloom_and_gas_used,
            Self::PastSynthetic(block) => &block.header_without_roots_bloom_and_gas_used,
        }
    }

    /// The block header.
    pub fn into_maybe_partial_header(self) -> Header {
        match self {
            Self::Sealed(block) => block.header.into_inner(),
            Self::PendingSynthetic(block) => block.header_without_roots_bloom_and_gas_used,
            Self::PastSynthetic(block) => block.header_without_roots_bloom_and_gas_used,
        }
    }

    /// Returns the header if the block has been sealed. Returns None for synthetic blocks.
    pub fn header_if_sealed(&self) -> Option<&Header> {
        match self {
            Self::Sealed(block) => Some(block.header.inner()),
            Self::PendingSynthetic(_) => None,
            Self::PastSynthetic(_) => None,
        }
    }
}

#[serde_as]
#[derive(Debug, PartialEq, Clone, serde::Serialize, serde::Deserialize, Deref, DerefMut)]
/// Receipt
pub struct Receipt {
    /// https://reth.rs/docs/reth_primitives/serde_bincode_compat/index.html
    #[serde_as(as = "ReceiptBincodeCompat")]
    #[deref]
    #[deref_mut]
    pub receipt: EthReceipt,
    /// tx hash
    pub transaction_hash: TxHash,
    /// tx index
    pub transaction_index: u64,
    /// block number
    pub block_number: u64,
    /// gas used
    pub gas_used: u64,
    /// log index start
    pub log_index_start: u64,
}

impl From<TxSignedAndRecovered> for Recovered<EvmTxEnvelope> {
    fn from(value: TxSignedAndRecovered) -> Self {
        Recovered::new_unchecked(value.signed_transaction, value.signer)
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::{EthereumTxEnvelope, Signed, TxEip1559};
    use alloy_primitives::Signature;

    use super::*;

    #[test]
    fn tx_conversion() {
        let signer = Address::random();
        let tx = TxSignedAndRecovered {
            signer,
            signed_transaction: EthereumTxEnvelope::Eip1559(Signed::new_unchecked(
                TxEip1559::default(),
                Signature::test_signature(),
                Default::default(),
            ))
            .into(),
            block_number: 5u64,
        };

        let alloy_tx: Recovered<EvmTxEnvelope> = tx.into();

        assert_eq!(signer, alloy_tx.signer());
    }

    /// Storage of type-0x06 frame transactions and their receipts.
    mod frame_storage {
        use alloy_primitives::{Address, Signature};
        use sov_state::codec::{BcsCodec, StateItemDecoder, StateItemEncoder};

        use super::super::evm_tx_envelope_bincode_compat::FRAME_TX_SIGNATURE;
        use super::super::{EvmTxEnvelope, Receipt, TxSignedAndRecovered};
        use crate::evm::eth_receipt::EthReceipt;
        use crate::evm::frame_tx::{tests::sample_tx, FrameTxBare};

        fn frame_tx() -> TxSignedAndRecovered {
            TxSignedAndRecovered::new(
                Address::with_last_byte(0x42),
                FrameTxBare::from_tx(sample_tx()).into(),
                0x0001_0203,
            )
        }

        fn encode<V: serde::Serialize>(value: &V) -> Vec<u8> {
            StateItemEncoder::<V>::encode_to_vec(&BcsCodec, value)
        }

        fn decode<V: for<'a> serde::Deserialize<'a>>(bytes: &[u8]) -> Result<V, String> {
            StateItemDecoder::<V>::try_decode(&BcsCodec, bytes).map_err(|e| format!("{e:?}"))
        }

        /// Offset of the transaction variant index: after the signer and the signature.
        fn variant_index_offset() -> usize {
            encode(&Address::ZERO).len() + encode(&FRAME_TX_SIGNATURE).len()
        }

        #[test]
        fn frame_tx_round_trips_with_variant_index_5() {
            let tx = frame_tx();
            let bytes = encode(&tx);
            assert_eq!(
                bytes[variant_index_offset()],
                5,
                "Frame must be appended after alloy's five transaction variants"
            );
            assert_eq!(decode::<TxSignedAndRecovered>(&bytes).unwrap(), tx);
        }

        #[test]
        fn frame_tx_with_non_zero_signature_is_rejected() {
            let mut bytes = encode(&frame_tx());
            let signature_offset = encode(&Address::ZERO).len();
            assert_eq!(
                decode::<Signature>(&bytes[signature_offset..variant_index_offset()]).unwrap(),
                FRAME_TX_SIGNATURE
            );
            // The last byte of `r`.
            bytes[signature_offset + 32] = 1;
            let err = decode::<TxSignedAndRecovered>(&bytes).unwrap_err();
            assert!(err.contains("zero signature"), "unexpected error: {err}");
        }

        #[test]
        fn frame_envelope_hash_and_2718_encoding_are_the_bare_bytes() {
            let bare = FrameTxBare::from_tx(sample_tx());
            let envelope = EvmTxEnvelope::from(bare.clone());
            assert_eq!(alloy_eips::Typed2718::ty(&envelope), 0x06);
            assert_eq!(envelope.hash(), bare.hash());
            assert_eq!(
                alloy_eips::Encodable2718::encoded_2718(&envelope),
                bare.raw().to_vec()
            );
        }

        fn receipt(tx_type: u8) -> Receipt {
            Receipt {
                receipt: EthReceipt {
                    tx_type,
                    success: true,
                    cumulative_gas_used: 0x0012_3456,
                    logs: vec![],
                },
                transaction_hash: *FrameTxBare::from_tx(sample_tx()).hash(),
                transaction_index: 0x1234,
                block_number: 0x5678,
                gas_used: 0x9abc,
                log_index_start: 0x0102,
            }
        }

        #[test]
        fn frame_receipt_round_trips() {
            let receipt = receipt(0x06);
            assert_eq!(decode::<Receipt>(&encode(&receipt)).unwrap(), receipt);
        }

        #[test]
        fn receipt_with_unsupported_type_is_rejected() {
            let err = decode::<Receipt>(&encode(&receipt(0x05))).unwrap_err();
            assert!(
                err.contains("unsupported receipt type 5"),
                "unexpected error: {err}"
            );
        }
    }

    /// Golden BCS bytes of stored ECDSA transactions and receipts (the codec used by
    /// `pending_transactions`, `transactions` and `receipts`). Captured before type-0x06 frame
    /// transactions were added; any change here is a state break.
    mod golden_bcs {
        use alloy_consensus::{
            SignableTransaction, TxEip1559, TxEip2930, TxEip4844, TxEip7702, TxLegacy, TxType,
        };
        use alloy_eips::eip2930::{AccessList, AccessListItem};
        use alloy_primitives::{Address, Bytes, Log, TxKind, B256, U256};
        use alloy_signer::SignerSync;
        use alloy_signer_local::PrivateKeySigner;
        use sov_rollup_interface::da::Time;
        use sov_state::codec::{BcsCodec, StateItemDecoder, StateItemEncoder};

        use super::super::{PendingTransaction, Receipt, TransactionSigned, TxSignedAndRecovered};
        use crate::evm::eth_receipt::EthReceipt;

        fn signer() -> PrivateKeySigner {
            "dcf2cbdd171a21c480aa7f53d77f31bb102282b3ff099c78e3118b37348c72f7"
                .parse()
                .unwrap()
        }

        fn sign<T: SignableTransaction<alloy_primitives::Signature>>(
            tx: T,
        ) -> alloy_consensus::Signed<T> {
            let sig = signer().sign_hash_sync(&tx.signature_hash()).unwrap();
            tx.into_signed(sig)
        }

        fn to() -> Address {
            Address::from_slice(&alloy_primitives::hex!(
                "0aa7420c43b8c1a7b165d216948870c8ecfe1ee1"
            ))
        }

        fn access_list() -> AccessList {
            AccessList(vec![AccessListItem {
                address: Address::with_last_byte(0x42),
                storage_keys: vec![B256::with_last_byte(0x17)],
            }])
        }

        fn input() -> Bytes {
            Bytes::from_static(&[0x6e, 0xcd, 0x23, 0x06, 0x01, 0x02, 0x03])
        }

        fn eip1559() -> TransactionSigned {
            sign(TxEip1559 {
                chain_id: 0x1234,
                nonce: 0x0102_0304,
                gas_limit: 0x0001_2345,
                max_fee_per_gas: 0x0012_3456_789a,
                max_priority_fee_per_gas: 0x0001_0203,
                to: TxKind::Call(to()),
                value: U256::from(0x1234_5678_9abc_def0u64),
                input: input(),
                access_list: access_list(),
            })
            .into()
        }

        fn all_txs() -> Vec<(&'static str, TransactionSigned)> {
            vec![
                (
                    "legacy",
                    sign(TxLegacy {
                        chain_id: Some(0x1234),
                        nonce: 0x0102,
                        gas_price: 0x0012_3456,
                        gas_limit: 0x0001_2345,
                        to: TxKind::Create,
                        value: U256::from(0x0506u64),
                        input: input(),
                    })
                    .into(),
                ),
                (
                    "eip2930",
                    sign(TxEip2930 {
                        chain_id: 0x1234,
                        nonce: 0x0102,
                        gas_price: 0x0012_3456,
                        gas_limit: 0x0001_2345,
                        to: TxKind::Call(to()),
                        value: U256::from(0x0506u64),
                        input: input(),
                        access_list: access_list(),
                    })
                    .into(),
                ),
                ("eip1559", eip1559()),
                (
                    "eip4844",
                    TransactionSigned::Eip4844(sign(TxEip4844 {
                        chain_id: 0x1234,
                        nonce: 0x0102,
                        gas_limit: 0x0001_2345,
                        max_fee_per_gas: 0x0012_3456,
                        max_priority_fee_per_gas: 0x0102,
                        to: to(),
                        value: U256::from(0x0506u64),
                        access_list: access_list(),
                        blob_versioned_hashes: vec![B256::with_last_byte(0x01)],
                        max_fee_per_blob_gas: 0x0304,
                        input: input(),
                    })),
                ),
                (
                    "eip7702",
                    sign(TxEip7702 {
                        chain_id: 0x1234,
                        nonce: 0x0102,
                        gas_limit: 0x0001_2345,
                        max_fee_per_gas: 0x0012_3456,
                        max_priority_fee_per_gas: 0x0102,
                        to: to(),
                        value: U256::from(0x0506u64),
                        access_list: access_list(),
                        authorization_list: vec![],
                        input: input(),
                    })
                    .into(),
                ),
            ]
        }

        fn receipt(tx_type: TxType) -> Receipt {
            let tx_type = tx_type as u8;
            Receipt {
                receipt: EthReceipt {
                    tx_type,
                    success: true,
                    cumulative_gas_used: 0x0012_3456,
                    logs: vec![Log::new_unchecked(
                        Address::with_last_byte(0xab),
                        vec![B256::with_last_byte(0x01)],
                        Bytes::from_static(&[0xde, 0xad]),
                    )],
                },
                transaction_hash: B256::with_last_byte(0x99),
                transaction_index: 0x1234,
                block_number: 0x5678,
                gas_used: 0x9abc,
                log_index_start: 0x0102,
            }
        }

        fn tx_signed_and_recovered(tx: TransactionSigned) -> TxSignedAndRecovered {
            TxSignedAndRecovered::new(signer().address(), tx.into(), 0x0001_0203)
        }

        fn encode<V: serde::Serialize>(value: &V) -> String {
            hex::encode(StateItemEncoder::<V>::encode_to_vec(&BcsCodec, value))
        }

        fn assert_golden<V>(name: &str, value: &V, expected: &str)
        where
            V: serde::Serialize + for<'a> serde::Deserialize<'a> + core::fmt::Debug,
        {
            let actual = encode(value);
            assert_eq!(actual, expected, "Golden BCS bytes changed for {name}");
            let decoded: V =
                StateItemDecoder::<V>::try_decode(&BcsCodec, &hex::decode(expected).unwrap())
                    .unwrap();
            assert_eq!(
                encode(&decoded),
                expected,
                "Golden BCS bytes do not round-trip for {name}"
            );
        }

        #[test]
        fn tx_signed_and_recovered_bytes_are_unchanged() {
            for (name, tx) in all_txs() {
                let expected = GOLDEN_TXS
                    .iter()
                    .find(|(n, _)| *n == name)
                    .unwrap_or_else(|| panic!("missing golden tx {name}"))
                    .1;
                assert_golden(name, &tx_signed_and_recovered(tx), expected);
            }
        }

        #[test]
        fn receipt_bytes_are_unchanged() {
            for (ty, expected) in GOLDEN_RECEIPTS {
                let tx_type = TxType::try_from(*ty).unwrap();
                assert_golden(&format!("receipt type {ty}"), &receipt(tx_type), expected);
            }
        }

        #[test]
        fn pending_transaction_bytes_are_unchanged() {
            let pending = PendingTransaction::new(
                tx_signed_and_recovered(eip1559()),
                receipt(TxType::Eip1559),
                Time::from_secs(0x6543_2101),
            );
            assert_golden("pending eip1559", &pending, GOLDEN_PENDING_EIP1559);
        }

        const GOLDEN_TXS: &[(&str, &str)] = &[
            (
                "legacy",
                "1463f9725f107358c9115bc9d86c72dd5823e9b1e6209f39b8869ce3072601218fb288ba50f70905c1984109c9c5d2fe5af9713a481f203d488a41bf874c9583b6258205af21a5bc26a1db83f1abb048e716bf84ef99f90800000000000000000001080000000000001234020100000000000056341200000000000000000000000000452301000000000000200000000000000000000000000000000000000000000000000000000000000506076ecd23060102030302010000000000",
            ),
            (
                "eip2930",
                "1463f9725f107358c9115bc9d86c72dd5823e9b1e620c6948902ab5f5f6b588ac5e6085ebe0ae2831e2d748a3819c6f24371aa8fdd7d20786f36ff620d890c1c8e588a362afc85ac8fb5263495f232cc61baf7629c49fc080000000000000001013412000000000000020100000000000056341200000000000000000000000000452301000000000001140aa7420c43b8c1a7b165d216948870c8ecfe1ee12000000000000000000000000000000000000000000000000000000000000005060114000000000000000000000000000000000000004201200000000000000000000000000000000000000000000000000000000000000017076ecd23060102030302010000000000",
            ),
            (
                "eip1559",
                "1463f9725f107358c9115bc9d86c72dd5823e9b1e62039331e4a895fbea3d94f93432af21fe056f23232053cd47c5b6b72ec7157a1b920744088a590cb1596e589342693d08f1945b017e223899e2e4262dbe959357030080000000000000000023412000000000000040302010000000045230100000000009a7856341200000000000000000000000302010000000000000000000000000001140aa7420c43b8c1a7b165d216948870c8ecfe1ee120000000000000000000000000000000000000000000000000123456789abcdef00114000000000000000000000000000000000000004201200000000000000000000000000000000000000000000000000000000000000017076ecd23060102030302010000000000",
            ),
            (
                "eip4844",
                "1463f9725f107358c9115bc9d86c72dd5823e9b1e62041535731e08a8f2d8730e8f8b2cc61b7569135c27a48d13ece68f7a65d6cce4f206b570a1b0e3a31f367bc61ea9aeb73e92edbd594ea6e36e8b784a4c7648979090800000000000000000308000000000000123408000000000000010208000000000001234510000000000000000000000000001234561000000000000000000000000000000102140aa7420c43b8c1a7b165d216948870c8ecfe1ee12000000000000000000000000000000000000000000000000000000000000005060114000000000000000000000000000000000000004201200000000000000000000000000000000000000000000000000000000000000017012000000000000000000000000000000000000000000000000000000000000000011000000000000000000000000000000304076ecd23060102030302010000000000",
            ),
            (
                "eip7702",
                "1463f9725f107358c9115bc9d86c72dd5823e9b1e6201a2938b7aac838d46789e8c0cf1a255e1f51f519fc8550f1753e892cc668b0cd20176c056b1ed9500282b044c79b24caf34f2138c451d16ec0da96e9cbbc2d2223080000000000000001043412000000000000020100000000000045230100000000005634120000000000000000000000000002010000000000000000000000000000140aa7420c43b8c1a7b165d216948870c8ecfe1ee1200000000000000000000000000000000000000000000000000000000000000506011400000000000000000000000000000000000000420120000000000000000000000000000000000000000000000000000000000000001700076ecd23060102030302010000000000",
            ),
        ];

        const GOLDEN_RECEIPTS: &[(u8, &str)] = &[
            (
                0,
                "0100015634120000000000011400000000000000000000000000000000000000ab0120000000000000000000000000000000000000000000000000000000000000000102dead20000000000000000000000000000000000000000000000000000000000000009934120000000000007856000000000000bc9a0000000000000201000000000000",
            ),
            (
                1,
                "0101015634120000000000011400000000000000000000000000000000000000ab0120000000000000000000000000000000000000000000000000000000000000000102dead20000000000000000000000000000000000000000000000000000000000000009934120000000000007856000000000000bc9a0000000000000201000000000000",
            ),
            (
                2,
                "0102015634120000000000011400000000000000000000000000000000000000ab0120000000000000000000000000000000000000000000000000000000000000000102dead20000000000000000000000000000000000000000000000000000000000000009934120000000000007856000000000000bc9a0000000000000201000000000000",
            ),
            (
                3,
                "0103015634120000000000011400000000000000000000000000000000000000ab0120000000000000000000000000000000000000000000000000000000000000000102dead20000000000000000000000000000000000000000000000000000000000000009934120000000000007856000000000000bc9a0000000000000201000000000000",
            ),
            (
                4,
                "0104015634120000000000011400000000000000000000000000000000000000ab0120000000000000000000000000000000000000000000000000000000000000000102dead20000000000000000000000000000000000000000000000000000000000000009934120000000000007856000000000000bc9a0000000000000201000000000000",
            ),
        ];

        const GOLDEN_PENDING_EIP1559: &str = "1463f9725f107358c9115bc9d86c72dd5823e9b1e62039331e4a895fbea3d94f93432af21fe056f23232053cd47c5b6b72ec7157a1b920744088a590cb1596e589342693d08f1945b017e223899e2e4262dbe959357030080000000000000000023412000000000000040302010000000045230100000000009a7856341200000000000000000000000302010000000000000000000000000001140aa7420c43b8c1a7b165d216948870c8ecfe1ee120000000000000000000000000000000000000000000000000123456789abcdef00114000000000000000000000000000000000000004201200000000000000000000000000000000000000000000000000000000000000017076ecd230601020303020100000000000102015634120000000000011400000000000000000000000000000000000000ab0120000000000000000000000000000000000000000000000000000000000000000102dead20000000000000000000000000000000000000000000000000000000000000009934120000000000007856000000000000bc9a0000000000000201000000000000e8eb388e8b010000";
    }

    #[test]
    fn test_synthetic_block_hash() {
        let hash = synthetic_block_hash_for(100, 10);
        assert!(is_synthetic_block_hash(&hash));
        assert_eq!(parse_synthetic_block_hash(&hash), Some((100, 10)));
        assert!(!is_synthetic_block_hash(&B256::ZERO));
    }
}
