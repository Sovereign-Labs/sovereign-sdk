//! Type-`0x06` "frame transactions": a structural subset of the (draft) EIP-8141.
//!
//! `sov-evm` only stores, hashes, executes and serves these transactions. It checks their
//! structure (strict canonical RLP, the type byte, at most one SENDER frame) but does not
//! authenticate them: the authenticator that admits a frame transaction is responsible for any
//! scheme-specific shape rules and for proving that the transaction was authorized by `sender`.
//!
//! The bytes stored and hashed for a frame transaction are always the *bare* encoding
//! `0x06 ‖ rlp(TxFrame)` (see [`FrameTxBare`]).

use alloy_primitives::{keccak256, Address, Bytes, TxKind, B256, U256};
use alloy_rlp::{Encodable, RlpDecodable, RlpEncodable};

/// EIP-2718 type byte of a frame transaction.
pub const FRAME_TX_TYPE_ID: u8 = 0x06;
/// Frame mode of the SENDER frame, whose call is executed by the EVM on behalf of `sender`.
pub const FRAME_MODE_SENDER: u8 = 2;
/// Frame mode of an EIP-8288 dependency-verification frame.
pub const FRAME_MODE_DEP_VERIFY: u8 = 5;

/// Gas limits of a single frame.
#[derive(Debug, Clone, PartialEq, Eq, Default, RlpEncodable, RlpDecodable)]
pub struct FrameLimits {
    /// Execution gas limit of the frame.
    pub exec: u64,
    /// State gas limit of the frame.
    pub state: u64,
}

/// A single frame of a frame transaction.
#[derive(Debug, Clone, PartialEq, Eq, RlpEncodable, RlpDecodable)]
pub struct Frame {
    /// Frame mode (for example [`FRAME_MODE_SENDER`] or [`FRAME_MODE_DEP_VERIFY`]).
    pub mode: u8,
    /// Frame flags. Not interpreted by `sov-evm`.
    pub flags: u8,
    /// Call target, or [`TxKind::Create`] (encoded as the empty string).
    pub target: TxKind,
    /// Gas limits of the frame.
    pub limits: FrameLimits,
    /// Value transferred by the frame.
    pub value: U256,
    /// Frame calldata (or init code for a CREATE frame).
    pub data: Bytes,
}

/// EIP-1559 style fee caps of a frame transaction.
#[derive(Debug, Clone, PartialEq, Eq, Default, RlpEncodable, RlpDecodable)]
pub struct FrameFees {
    /// Maximum total fee per gas.
    pub max_fee_per_gas: u128,
    /// Maximum priority fee per gas.
    pub max_priority_fee_per_gas: u128,
}

/// The payload of a frame transaction, RLP-encoded as a list in field order.
#[derive(Debug, Clone, PartialEq, Eq, RlpEncodable, RlpDecodable)]
pub struct TxFrame {
    /// Chain id the transaction is valid for.
    pub chain_id: u64,
    /// Nonce keys (2D nonces). Not interpreted by `sov-evm`.
    pub nonce_keys: Vec<U256>,
    /// Sender nonce.
    pub nonce: u64,
    /// Account on whose behalf the SENDER frame executes.
    pub sender: Address,
    /// Frames of the transaction, in execution order.
    pub frames: Vec<Frame>,
    /// Fee caps.
    pub fees: FrameFees,
    /// Blob versioned hashes. Not interpreted by `sov-evm`.
    pub blob_hashes: Vec<B256>,
}

impl TxFrame {
    /// Returns the single SENDER frame, or `None` if there is none or more than one.
    pub fn sender_frame(&self) -> Option<&Frame> {
        let mut senders = self
            .frames
            .iter()
            .filter(|frame| frame.mode == FRAME_MODE_SENDER);
        match (senders.next(), senders.next()) {
            (Some(frame), None) => Some(frame),
            _ => None,
        }
    }

    /// Returns the bare EIP-2718 encoding `0x06 ‖ rlp(self)`.
    pub fn encode_bare(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(1 + self.length());
        out.push(FRAME_TX_TYPE_ID);
        self.encode(&mut out);
        out
    }
}

/// Errors returned by [`FrameTxBare::decode_bare`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FrameTxError {
    /// The input does not start with [`FRAME_TX_TYPE_ID`].
    #[error("not a frame transaction: expected type byte 0x06, got {0:?}")]
    WrongType(Option<u8>),
    /// The payload is not a valid RLP-encoded [`TxFrame`], or has trailing bytes.
    #[error("invalid frame transaction RLP: {0}")]
    Rlp(#[from] alloy_rlp::Error),
    /// The payload decodes, but its canonical re-encoding differs from the input.
    #[error("frame transaction is not canonically encoded")]
    NonCanonical,
}

/// A bare frame transaction, as stored and hashed by `sov-evm`.
///
/// Invariants: `raw == 0x06 ‖ rlp(tx)` byte-for-byte and `hash == keccak256(raw)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameTxBare {
    raw: Bytes,
    hash: B256,
    tx: TxFrame,
}

impl FrameTxBare {
    /// Encodes `tx` into its bare form.
    pub fn from_tx(tx: TxFrame) -> Self {
        let raw = Bytes::from(tx.encode_bare());
        let hash = keccak256(&raw);
        Self { raw, hash, tx }
    }

    /// Strictly decodes a bare frame transaction: the type byte must be `0x06`, the RLP payload
    /// must be consumed exactly, and re-encoding it must reproduce the input byte-for-byte.
    pub fn decode_bare(bytes: &[u8]) -> Result<Self, FrameTxError> {
        let (&ty, payload) = bytes.split_first().ok_or(FrameTxError::WrongType(None))?;
        if ty != FRAME_TX_TYPE_ID {
            return Err(FrameTxError::WrongType(Some(ty)));
        }
        let tx: TxFrame = alloy_rlp::decode_exact(payload)?;
        let decoded = Self::from_tx(tx);
        if decoded.raw.as_ref() != bytes {
            return Err(FrameTxError::NonCanonical);
        }
        Ok(decoded)
    }

    /// The bare encoding `0x06 ‖ rlp(tx)`.
    pub fn raw(&self) -> &Bytes {
        &self.raw
    }

    /// The transaction hash, `keccak256(raw)`.
    pub fn hash(&self) -> &B256 {
        &self.hash
    }

    /// The decoded payload.
    pub fn tx(&self) -> &TxFrame {
        &self.tx
    }

    /// Returns the single SENDER frame, or `None` if there is none or more than one.
    pub fn sender_frame(&self) -> Option<&Frame> {
        self.tx.sender_frame()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn sample_tx() -> TxFrame {
        TxFrame {
            chain_id: 0x1234,
            nonce_keys: vec![U256::from(0x0102_0304u64)],
            nonce: 0x0506,
            sender: Address::with_last_byte(0x42),
            frames: vec![
                Frame {
                    mode: FRAME_MODE_DEP_VERIFY,
                    flags: 0,
                    target: TxKind::Create,
                    limits: FrameLimits {
                        exec: 3000,
                        state: 0,
                    },
                    value: U256::ZERO,
                    data: Bytes::from_static(&[0x10; 96]),
                },
                Frame {
                    mode: FRAME_MODE_SENDER,
                    flags: 0,
                    target: TxKind::Call(Address::with_last_byte(0x99)),
                    limits: FrameLimits {
                        exec: 0x0001_2345,
                        state: 0x0678,
                    },
                    value: U256::from(0x1234_5678u64),
                    data: Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]),
                },
            ],
            fees: FrameFees {
                max_fee_per_gas: 0x0012_3456,
                max_priority_fee_per_gas: 0x0102,
            },
            blob_hashes: vec![],
        }
    }

    #[test]
    fn bare_round_trip() {
        let bare = FrameTxBare::from_tx(sample_tx());
        assert_eq!(bare.raw()[0], FRAME_TX_TYPE_ID);
        assert_eq!(*bare.hash(), keccak256(bare.raw()));

        let decoded = FrameTxBare::decode_bare(bare.raw()).unwrap();
        assert_eq!(decoded, bare);
        assert_eq!(decoded.tx(), &sample_tx());
    }

    #[test]
    fn sender_frame_requires_exactly_one() {
        let mut tx = sample_tx();
        assert_eq!(tx.sender_frame(), Some(&tx.frames[1]));

        tx.frames.push(tx.frames[1].clone());
        assert_eq!(tx.sender_frame(), None, "two SENDER frames");

        tx.frames.retain(|frame| frame.mode != FRAME_MODE_SENDER);
        assert_eq!(tx.sender_frame(), None, "no SENDER frame");
    }

    #[test]
    fn decode_rejects_trailing_bytes() {
        let mut raw = FrameTxBare::from_tx(sample_tx()).raw().to_vec();
        raw.push(0x00);
        assert_eq!(
            FrameTxBare::decode_bare(&raw),
            Err(FrameTxError::Rlp(alloy_rlp::Error::UnexpectedLength))
        );
    }

    #[test]
    fn decode_rejects_wrong_type_byte() {
        let mut raw = FrameTxBare::from_tx(sample_tx()).raw().to_vec();
        raw[0] = 0x02;
        assert_eq!(
            FrameTxBare::decode_bare(&raw),
            Err(FrameTxError::WrongType(Some(0x02)))
        );
        assert_eq!(
            FrameTxBare::decode_bare(&[]),
            Err(FrameTxError::WrongType(None))
        );
    }
}
