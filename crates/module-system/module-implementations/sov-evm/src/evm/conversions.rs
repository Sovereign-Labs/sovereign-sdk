use alloy_consensus::transaction::{Recovered, SignerRecoverable};
use alloy_eips::eip2718::{Decodable2718, Eip2718Error};
use alloy_primitives::{Address, Bytes, B256, U256};
use revm::{
    context::{BlockEnv, TransactionType, TxEnv},
    context_interface::block::BlobExcessGasAndPrice,
};
use thiserror::Error;

use super::primitive_types::SealedBlock;
#[cfg(feature = "native")]
use crate::primitive_types::TxSignedAndRecovered;
use crate::{
    evm::frame_tx::{FrameTxBare, FrameTxError, FRAME_TX_TYPE_ID},
    evm::primitive_types::{EvmTxEnvelope, TransactionSigned},
    RlpEvmTransaction, SyntheticBlockWithoutRootsAndBloom, BLOB_GAS_PRICE, EXCESS_BLOB_GAS,
};

// BlockEnv from SealedBlock
impl From<SealedBlock> for BlockEnv {
    fn from(block: SealedBlock) -> Self {
        create_block_env(
            block.base_fee(),
            block.header.gas_limit,
            block.header.timestamp,
            block.header.beneficiary,
            block.header.number,
            Some(block.header.mix_hash),
        )
    }
}

impl From<SyntheticBlockWithoutRootsAndBloom> for BlockEnv {
    fn from(block: SyntheticBlockWithoutRootsAndBloom) -> Self {
        let header = block.partial_header();
        create_block_env(
            header
                .base_fee_per_gas
                .expect("Synthetic blocks have their base fee set"),
            header.gas_limit,
            header.timestamp,
            header.beneficiary,
            header.number,
            Some(header.mix_hash),
        )
    }
}

// Converts historical tx to TxEnv
#[cfg(feature = "native")]
pub fn replay_tx_env(tx: &TxSignedAndRecovered) -> TxEnv {
    let TxSignedAndRecovered {
        signed_transaction,
        signer,
        ..
    } = tx;
    create_tx_env(
        signed_transaction,
        *signer,
        signed_transaction.nonce(),
        signed_transaction.gas_limit(),
    )
}

/// Converts tx to TxEnv while overriding the signer and nonce.
///
/// For frame transactions, the call (target, value, calldata) is the SENDER frame's; revm still
/// sees an EIP-1559 transaction.
pub fn create_tx_env(tx: &EvmTxEnvelope, signer: Address, nonce: u64, gas_limit: u64) -> TxEnv {
    TxEnv {
        caller: signer,
        gas_limit,
        nonce,
        tx_type: TransactionType::Eip1559.into(),
        kind: tx.kind(),
        value: tx.value(),
        data: tx.input().clone(),
        chain_id: tx.chain_id(),
        // We don't set gas_price nor the gas_priority_fee.
        // We disable the EVM logic charging gas at the beginning of the TX and instead rely on sov gas metering
        // Default values
        gas_price: 0,
        access_list: vec![].into(),
        gas_priority_fee: None,
        blob_hashes: vec![],
        max_fee_per_blob_gas: 0,
        authorization_list: vec![],
    }
}

/// Error that happened during conversion between types
#[derive(Debug, Error)]
pub enum RlpConversionError {
    /// Raw transaction is empty.
    #[error("Empty raw transaction")]
    EmptyRawTx,
    /// Deserialization has failed.
    #[error("Deserialization failed")]
    DeserializationFailed(#[from] Eip2718Error),
    /// Invalid signature during EC recovery
    #[error("Invalid signature")]
    InvalidSignature,
    /// The transaction has the frame transaction type byte but is not a valid frame transaction.
    #[error("Invalid frame transaction: {0}")]
    InvalidFrameTx(#[from] FrameTxError),
}

/// Coverts RLP encoded transaction to `TransactionSigned`.
pub fn convert_to_tx_signed(
    data: RlpEvmTransaction,
) -> Result<TransactionSigned, RlpConversionError> {
    let data = Bytes::from(data.rlp);
    // We can skip that, it is done inside `decode_enveloped` method
    if data.is_empty() {
        return Err(RlpConversionError::EmptyRawTx);
    }

    let tx = TransactionSigned::decode_2718(&mut data.as_ref())?;
    Ok(tx)
}

/// Decodes the transaction carried by an EVM call message: a bare type-0x06 frame transaction
/// (strictly decoded) or, for any other type byte, a signed Ethereum transaction decoded exactly
/// like [`convert_to_tx_signed`].
pub fn decode_evm_tx_envelope(
    data: &RlpEvmTransaction,
) -> Result<EvmTxEnvelope, RlpConversionError> {
    match data.rlp.first() {
        None => Err(RlpConversionError::EmptyRawTx),
        Some(&FRAME_TX_TYPE_ID) => Ok(EvmTxEnvelope::Frame(FrameTxBare::decode_bare(&data.rlp)?)),
        Some(_) => Ok(EvmTxEnvelope::Eth(TransactionSigned::decode_2718(
            &mut data.rlp.as_slice(),
        )?)),
    }
}

impl TryFrom<RlpEvmTransaction> for Recovered<TransactionSigned> {
    type Error = RlpConversionError;

    fn try_from(evm_tx: RlpEvmTransaction) -> Result<Self, Self::Error> {
        let tx: TransactionSigned = convert_to_tx_signed(evm_tx)?;
        let tx = tx
            .try_into_recovered()
            .map_err(|_| RlpConversionError::InvalidSignature)?;

        Ok(tx)
    }
}

pub(crate) fn create_block_env(
    base_fee: u64,
    gas_limit: u64,
    timestamp: u64,
    beneficiary: Address,
    number: u64,
    prevrandao: Option<B256>,
) -> BlockEnv {
    BlockEnv {
        number: U256::from(number),
        beneficiary,
        timestamp: U256::from(timestamp),
        prevrandao,
        gas_limit,
        basefee: base_fee,
        blob_excess_gas_and_price: Some(BlobExcessGasAndPrice {
            excess_blob_gas: EXCESS_BLOB_GAS,
            blob_gasprice: BLOB_GAS_PRICE,
        }),
        // Default values
        difficulty: U256::ZERO,
    }
}

#[cfg(test)]
mod tests {
    use crate::primitive_types::Block;

    use super::*;

    #[test]
    fn prepare_call_block_env() {
        let mut block = Block::default();
        block.header.base_fee_per_gas = Some(0);

        let sealed_block = block.clone().seal();

        let block_env = BlockEnv::from(sealed_block);

        assert_eq!(block_env.number, block.header.number);
        assert_eq!(block_env.beneficiary, block.header.beneficiary);
        assert_eq!(block_env.timestamp, block.header.timestamp);
        assert_eq!(block_env.basefee, 0);
        assert_eq!(block_env.gas_limit, block.header.gas_limit);
        assert_eq!(block_env.prevrandao, Some(block.header.mix_hash));
    }
}
