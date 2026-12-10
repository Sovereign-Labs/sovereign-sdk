// Much of this code was copy-pasted from reth-evm, and we'd rather keep it as
// similar as possible to upstream than clean it up.
#![allow(clippy::match_same_arms)]

pub(crate) mod conversions;
pub(crate) mod eth_receipt;
/// EVM execution utilities
pub mod executor;
/// Type-0x06 frame transactions (EIP-8141 subset).
pub mod frame_tx;
pub(crate) mod primitive_types;
pub use frame_tx::{
    Frame, FrameFees, FrameLimits, FrameTxBare, FrameTxError, TxFrame, FRAME_MODE_DEP_VERIFY,
    FRAME_MODE_SENDER, FRAME_TX_TYPE_ID,
};
pub use primitive_types::{EvmTxEnvelope, RlpEvmTransaction};
