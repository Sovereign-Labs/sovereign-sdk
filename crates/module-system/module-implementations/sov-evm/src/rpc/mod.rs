pub use crate::primitive_types::MaybeSealedBlock;

pub use block_resolution::HeadView;

/// Transaction object served by the EVM JSON-RPC. ECDSA transactions serialize exactly like
/// `alloy_rpc_types::Transaction`; type-0x06 frame transactions are served as
/// [`alloy_network::AnyTxEnvelope::Unknown`].
pub type EvmRpcTransaction = alloy_rpc_types::Transaction<alloy_network::AnyTxEnvelope>;

/// Block object served by the EVM JSON-RPC.
pub type EvmRpcBlock = alloy_rpc_types::Block<EvmRpcTransaction>;

/// Receipt envelope served by the EVM JSON-RPC: a standard Ethereum receipt, or a receipt of
/// another type (type-0x06 frame transactions).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum EvmReceiptEnvelope<T = alloy_rpc_types::Log> {
    /// A receipt of an Ethereum transaction type (0-4).
    Eth(alloy_rpc_types::ReceiptEnvelope<T>),
    /// A receipt of any other transaction type.
    Other(alloy_network::AnyReceiptEnvelope<T>),
}

/// Transaction receipt served by the EVM JSON-RPC.
pub type EvmRpcReceipt = alloy_rpc_types::TransactionReceipt<
    EvmReceiptEnvelope<sov_rpc_eth_types::LogWithExecutionTimestamp>,
>;

mod block_resolution;
pub(crate) mod error;
pub(crate) mod handlers;
pub(crate) mod maybe_archival_state;
mod receipt_builder;
mod simulation;
mod synthetic_block_cache;

mod estimate_gas;
mod fee_history;
mod trace;

// Re-exports used by sibling submodules (handlers, estimate_gas, etc.)
pub(crate) use simulation::{
    apply_call_overrides, get_cfg_env_template, validate_call_fee_fields,
    validate_simulation_max_fee_against_base_fee,
};
