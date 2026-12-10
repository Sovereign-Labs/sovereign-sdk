//! The post-quantum frame transaction: the EIP-8141 frame-transaction subset this prototype
//! accepts, and its EIP-8288 network wrapper.
//!
//! A transaction has exactly two frames:
//! 1. a `DEP_VERIFY` frame (EIP-8288, mode 5) declaring one leanSPHINCS dependency: the 96-byte
//!    triple `(scheme = 0x10, data_hash = 0 (the signature hash), verification_key_hash = public key)`;
//! 2. a `SENDER` frame (mode 2): the call (or contract creation, with an empty target) to execute.
//!
//! The *bare* form `0x06 ‖ rlp(payload)` is what is executed, stored, hashed and posted to DA.
//! The *wrapper* form additionally carries the signature (EIP-8288 mempool wrapper, mode 0):
//! `0x06 ‖ rlp([payload, 0, [resolved_triple], [signature]])`, where the resolved triple carries
//! the signature hash in place of the zero `data_hash`.
//!
//! The signature hash, and the transaction hash, are both `keccak256(bare)`.

use alloy_primitives::{address, keccak256, Address, Bytes, TxKind, B256, U256};
use alloy_rlp::{Decodable, RlpDecodable, RlpEncodable};
use sov_evm::{FrameTxBare, TxFrame, FRAME_MODE_DEP_VERIFY, FRAME_MODE_SENDER, FRAME_TX_TYPE_ID};

/// EIP-8288 scheme id of leanSPHINCS.
pub const LEANSPHINCS_SCHEME: u8 = 0x10;
/// EIP-8288 gas for one leanSPHINCS dependency, charged whether the signature is checked
/// individually or covered by a batch's aggregate proof.
pub const LEANSPHINCS_VERIFICATION_GAS: u64 = 3_000;
/// Length of an EIP-8288 dependency triple.
pub const DEP_TRIPLE_LEN: usize = 96;
/// Length of a leanSPHINCS signature.
pub const SIGNATURE_LEN: usize = lean_sphincs::SIG_SIZE;
/// Version byte of the network wrapper (EIP-8288 wrapper mode 0: one proof per dependency).
pub const WRAPPER_VERSION: u8 = 0;

/// Reserved address: a `SENDER` frame targeting it rotates the sender's leanSPHINCS key to the
/// 32-byte public key in the frame's data, instead of executing in the EVM.
pub const PQ_KEY_REGISTRY_ADDRESS: Address = address!("0000000000000000000000000000000000008288");

/// A leanSPHINCS public key.
pub type PqPublicKey = [u8; 32];
/// A leanSPHINCS signature.
pub type PqSignature = [u8; SIGNATURE_LEN];
/// A signature claim: this public key signed this 32-byte message (the transaction hash).
pub type Claim = (PqPublicKey, [u8; 32]);

/// The address of an account whose initial key is `public_key`. The scheme byte separates the
/// address space from secp256k1-derived addresses.
pub fn pq_address(public_key: &PqPublicKey) -> Address {
    let mut preimage = [0u8; 33];
    preimage[0] = LEANSPHINCS_SCHEME;
    preimage[1..].copy_from_slice(public_key);
    Address::from_slice(&keccak256(preimage)[12..])
}

/// Encodes an EIP-8288 dependency triple.
pub fn dep_triple(data_hash: B256, public_key: &PqPublicKey) -> [u8; DEP_TRIPLE_LEN] {
    let mut triple = [0u8; DEP_TRIPLE_LEN];
    triple[31] = LEANSPHINCS_SCHEME;
    triple[32..64].copy_from_slice(data_hash.as_slice());
    triple[64..].copy_from_slice(public_key);
    triple
}

#[derive(RlpEncodable, RlpDecodable)]
struct WrapperRlp {
    tx: TxFrame,
    version: u8,
    triples: Vec<Bytes>,
    proofs: Vec<Bytes>,
}

/// A decoded and shape-checked post-quantum frame transaction.
#[derive(Debug, Clone)]
pub struct PqFrameTx {
    /// The bare transaction (what is executed and stored).
    pub bare: FrameTxBare,
    /// The leanSPHINCS public key declared by the `DEP_VERIFY` frame.
    pub public_key: PqPublicKey,
    /// The signature, present only in the network wrapper form.
    pub signature: Option<Box<PqSignature>>,
}

impl PqFrameTx {
    /// The transaction hash, which is also the message signed with leanSPHINCS.
    pub fn sig_hash(&self) -> B256 {
        *self.bare.hash()
    }

    /// The signature claim of this transaction.
    pub fn claim(&self) -> Claim {
        (self.public_key, self.sig_hash().0)
    }

    /// The `SENDER` frame (guaranteed to exist by [`decode`]).
    pub fn sender_frame(&self) -> &sov_evm::Frame {
        &self.bare.tx().frames[1]
    }

    /// The account sending the transaction.
    pub fn sender(&self) -> Address {
        self.bare.tx().sender
    }

    /// Gas to charge for verifying the transaction's dependencies, in EVM gas.
    pub fn dependency_gas(&self) -> u64 {
        LEANSPHINCS_VERIFICATION_GAS
    }
}

/// Decodes a frame transaction in either bare or wrapper form and checks the prototype's shape
/// rules. Does not verify the signature.
pub fn decode(raw: &[u8]) -> Result<PqFrameTx, String> {
    if raw.first() != Some(&FRAME_TX_TYPE_ID) {
        return Err("not a type-0x06 frame transaction".into());
    }
    // A bare payload's first item is an integer, so it never decodes as a wrapper (whose first
    // item is a list), and vice versa.
    let mut buf = &raw[1..];
    let (bare, wrapper) = match WrapperRlp::decode(&mut buf) {
        Ok(wrapper) if buf.is_empty() => (FrameTxBare::from_tx(wrapper.tx.clone()), Some(wrapper)),
        _ => (
            FrameTxBare::decode_bare(raw).map_err(|e| format!("invalid frame transaction: {e}"))?,
            None,
        ),
    };
    let public_key = check_shape(bare.tx())?;

    let signature = match wrapper {
        None => None,
        Some(wrapper) => {
            if wrapper.version != WRAPPER_VERSION {
                return Err(format!("unsupported wrapper version {}", wrapper.version));
            }
            let ([triple], [proof]) = (&wrapper.triples[..], &wrapper.proofs[..]) else {
                return Err("the wrapper must carry exactly one dependency and one proof".into());
            };
            if triple.as_ref() != dep_triple(*bare.hash(), &public_key).as_slice() {
                return Err("the wrapper's dependency does not match the transaction".into());
            }
            let signature: PqSignature = proof
                .as_ref()
                .try_into()
                .map_err(|_| format!("a leanSPHINCS signature has {SIGNATURE_LEN} bytes"))?;
            Some(Box::new(signature))
        }
    };

    Ok(PqFrameTx {
        bare,
        public_key,
        signature,
    })
}

/// Checks the frames and fields this prototype supports; returns the declared public key.
fn check_shape(tx: &TxFrame) -> Result<PqPublicKey, String> {
    if !tx.nonce_keys.is_empty() || !tx.blob_hashes.is_empty() {
        return Err("nonce keys and blobs are not supported".into());
    }
    if tx.fees.max_priority_fee_per_gas > tx.fees.max_fee_per_gas {
        return Err("max priority fee per gas higher than max fee per gas".into());
    }
    let [dep, sender] = &tx.frames[..] else {
        return Err("expected exactly a DEP_VERIFY frame followed by a SENDER frame".into());
    };

    if dep.mode != FRAME_MODE_DEP_VERIFY
        || dep.flags != 0
        || dep.target != TxKind::Create
        || dep.value != U256::ZERO
        || dep.limits.exec != LEANSPHINCS_VERIFICATION_GAS
        || dep.limits.state != 0
        || dep.data.len() != DEP_TRIPLE_LEN
    {
        return Err("malformed DEP_VERIFY frame".into());
    }
    let public_key: PqPublicKey = dep.data[64..].try_into().expect("length checked above");
    if dep.data.as_ref() != dep_triple(B256::ZERO, &public_key).as_slice() {
        return Err(
            "the DEP_VERIFY frame must declare one leanSPHINCS key over the signature hash".into(),
        );
    }

    if sender.mode != FRAME_MODE_SENDER || sender.flags != 0 || sender.limits.state != 0 {
        return Err("malformed SENDER frame".into());
    }
    if sender.target == TxKind::Call(PQ_KEY_REGISTRY_ADDRESS)
        && (sender.data.len() != 32 || sender.value != U256::ZERO)
    {
        return Err(
            "a key rotation carries exactly the new 32-byte public key and no value".into(),
        );
    }

    Ok(public_key)
}

/// Builds the payload of a frame transaction.
#[allow(clippy::too_many_arguments)]
pub fn build_tx(
    chain_id: u64,
    nonce: u64,
    sender: Address,
    public_key: &PqPublicKey,
    to: TxKind,
    value: U256,
    data: Bytes,
    gas_limit: u64,
    max_fee_per_gas: u128,
    max_priority_fee_per_gas: u128,
) -> TxFrame {
    TxFrame {
        chain_id,
        nonce_keys: vec![],
        nonce,
        sender,
        frames: vec![
            sov_evm::Frame {
                mode: FRAME_MODE_DEP_VERIFY,
                flags: 0,
                target: TxKind::Create,
                limits: sov_evm::FrameLimits {
                    exec: LEANSPHINCS_VERIFICATION_GAS,
                    state: 0,
                },
                value: U256::ZERO,
                data: Bytes::copy_from_slice(&dep_triple(B256::ZERO, public_key)),
            },
            sov_evm::Frame {
                mode: FRAME_MODE_SENDER,
                flags: 0,
                target: to,
                limits: sov_evm::FrameLimits {
                    exec: gas_limit,
                    state: 0,
                },
                value,
                data,
            },
        ],
        fees: sov_evm::FrameFees {
            max_fee_per_gas,
            max_priority_fee_per_gas,
        },
        blob_hashes: vec![],
    }
}

/// Encodes the network wrapper of `tx`, signed by `signature` over `keccak256(bare)`.
pub fn encode_wrapper(tx: &TxFrame, public_key: &PqPublicKey, signature: &PqSignature) -> Vec<u8> {
    let bare = FrameTxBare::from_tx(tx.clone());
    let wrapper = WrapperRlp {
        tx: tx.clone(),
        version: WRAPPER_VERSION,
        triples: vec![Bytes::copy_from_slice(&dep_triple(
            *bare.hash(),
            public_key,
        ))],
        proofs: vec![Bytes::copy_from_slice(signature)],
    };
    let mut out = vec![FRAME_TX_TYPE_ID];
    alloy_rlp::Encodable::encode(&wrapper, &mut out);
    out
}
