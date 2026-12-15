//! Building and signing post-quantum frame transactions (for clients and tests).

use alloy_primitives::{Address, Bytes, TxKind, B256, U256};
use sov_evm::{FrameTxBare, TxFrame};

use crate::frame::{self, PqPublicKey, PQ_KEY_REGISTRY_ADDRESS};

/// A leanSPHINCS key pair that signs frame transactions.
#[derive(Clone)]
pub struct PqSigner {
    secret_key: lean_sphincs::SecretKey,
    public_key: PqPublicKey,
}

/// Fee and gas parameters of a frame transaction.
#[derive(Debug, Clone, Copy)]
pub struct FrameTxFees {
    /// Gas limit of the `SENDER` frame.
    pub gas_limit: u64,
    /// See EIP-1559.
    pub max_fee_per_gas: u128,
    /// See EIP-1559.
    pub max_priority_fee_per_gas: u128,
}

impl PqSigner {
    /// The key pair derived from `seed`.
    pub fn from_seed(seed: [u8; 32]) -> Self {
        let public_key = lean_sphincs::key_gen(&seed).to_bytes();
        Self {
            secret_key: seed,
            public_key,
        }
    }

    /// The public key.
    pub fn public_key(&self) -> PqPublicKey {
        self.public_key
    }

    /// The address of the account whose initial key is this key.
    pub fn address(&self) -> Address {
        frame::pq_address(&self.public_key)
    }

    /// Signs `tx` and returns its network wrapper encoding, for `eth_sendRawTransaction`.
    pub fn sign(&self, tx: &TxFrame) -> Vec<u8> {
        let hash = *FrameTxBare::from_tx(tx.clone()).hash();
        let signature = lean_sphincs::sign(&self.secret_key, &hash.0).to_bytes();
        frame::encode_wrapper(tx, &self.public_key, &signature)
    }

    /// A signed call (or contract creation, with `to = TxKind::Create`) from `sender`.
    #[allow(clippy::too_many_arguments)]
    pub fn build_call(
        &self,
        sender: Address,
        chain_id: u64,
        nonce: u64,
        to: TxKind,
        value: U256,
        data: Bytes,
        fees: FrameTxFees,
    ) -> Vec<u8> {
        self.sign(&frame::build_tx(
            chain_id,
            nonce,
            sender,
            &self.public_key,
            to,
            value,
            data,
            fees.gas_limit,
            fees.max_fee_per_gas,
            fees.max_priority_fee_per_gas,
        ))
    }

    /// A signed rotation of `sender`'s key to `new_key`.
    pub fn build_rotation(
        &self,
        sender: Address,
        chain_id: u64,
        nonce: u64,
        new_key: PqPublicKey,
        fees: FrameTxFees,
    ) -> Vec<u8> {
        self.build_call(
            sender,
            chain_id,
            nonce,
            TxKind::Call(PQ_KEY_REGISTRY_ADDRESS),
            U256::ZERO,
            Bytes::copy_from_slice(&new_key),
            fees,
        )
    }
}

/// The bare transaction of a frame transaction in wrapper form.
pub fn bare_bytes(wrapper: &[u8]) -> anyhow::Result<Vec<u8>> {
    Ok(frame::decode(wrapper)
        .map_err(anyhow::Error::msg)?
        .bare
        .raw()
        .to_vec())
}

/// The transaction hash of a frame transaction (in either form).
pub fn tx_hash(raw: &[u8]) -> anyhow::Result<B256> {
    Ok(frame::decode(raw).map_err(anyhow::Error::msg)?.sig_hash())
}
