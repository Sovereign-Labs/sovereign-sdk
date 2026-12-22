#![deny(missing_docs)]
#![doc = include_str!("../README.md")]

use alloy_consensus::crypto::secp256k1::{public_key_to_address, sign_message};
use alloy_consensus::{
    EthereumTxEnvelope, EthereumTypedTransaction, SignableTransaction, TxEip4844, TypedTransaction,
};
use alloy_primitives::{Address, B256};
use secp256k1::{PublicKey, SecretKey};

/// Signed ethereum transaction (EIP-2718 envelope).
pub type TransactionSigned = EthereumTxEnvelope<TxEip4844>;

/// Unsigned ethereum transaction.
type Transaction = EthereumTypedTransaction<TxEip4844>;

/// Ethereum transaction signer.
#[derive(Clone)]
pub struct Signer(SecretKey);

/// Signature error.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Error occurred while trying to sign data.
    #[error("Could not sign")]
    CouldNotSign,
    /// Invalid transaction request in `sign_transaction`.
    #[error("invalid transaction request")]
    InvalidTransactionRequest,
}

impl Signer {
    /// Creates a new Signer.
    pub fn new(key: SecretKey) -> Self {
        Self(key)
    }

    /// Public key
    pub fn public_key(&self) -> PublicKey {
        PublicKey::from_secret_key(secp256k1::SECP256K1, &self.0)
    }

    /// Address
    pub fn address(&self) -> Address {
        public_key_to_address(self.public_key())
    }

    /// Signs an ethereum transaction.
    pub fn sign_transaction(&self, request: TypedTransaction) -> Result<TransactionSigned, Error> {
        let transaction: Transaction = request.into();
        let tx_signature_hash = transaction.signature_hash();
        let sk = B256::from_slice(self.0.as_ref());
        let signature = sign_message(sk, tx_signature_hash).map_err(|_| Error::CouldNotSign)?;
        Ok(TransactionSigned::new_unhashed(transaction, signature))
    }
}
