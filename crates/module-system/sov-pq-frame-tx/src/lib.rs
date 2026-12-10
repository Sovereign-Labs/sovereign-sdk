#![doc = include_str!("../README.md")]

mod authenticator;
#[cfg(feature = "native")]
pub mod client;
pub mod frame;
mod proof_system;

use alloy_primitives::Address;
pub use authenticator::{
    DependencyProofEnvelope, PqEvmAuthenticator, PqEvmAuthenticatorInput, PqKeyRegistryRuntime,
};
#[cfg(feature = "native")]
pub use client::{FrameTxFees, PqSigner};
pub use frame::{pq_address, Claim, PqPublicKey, PQ_KEY_REGISTRY_ADDRESS};
pub use proof_system::{ActiveProofSystem, DependencyProofSystem, LeanVmAggregate};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sov_modules_api::macros::{serialize, UniversalWallet};
use sov_modules_api::{
    Context, DaSpec, GenesisState, Module, ModuleId, ModuleInfo, ModuleRestApi, Spec, StateMap,
    StateReader, TxState,
};
use sov_state::codec::BcsCodec;
use sov_state::User;

/// Genesis configuration of [`PqKeyRegistry`]. Accounts need no registration: an account's
/// initial key is the one its address is derived from (see [`pq_address`]).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct PqKeyRegistryConfig {}

/// Calls of [`PqKeyRegistry`]. Produced by the authenticator from a frame transaction whose
/// `SENDER` frame targets [`PQ_KEY_REGISTRY_ADDRESS`]; not meant to be submitted directly.
#[derive(Debug, PartialEq, Eq, Clone, JsonSchema, UniversalWallet)]
#[serialize(Borsh, Serde)]
#[serde(rename_all = "snake_case")]
pub enum CallMessage {
    /// Replace the sender's leanSPHINCS key.
    Rotate {
        /// The key that signed this transaction.
        current_key: [u8; 32],
        /// The key that authorizes the sender's transactions from now on.
        new_key: [u8; 32],
    },
}

/// Tracks the current leanSPHINCS key of post-quantum EVM accounts, so that keys can be rotated.
#[derive(Clone, ModuleInfo, ModuleRestApi)]
pub struct PqKeyRegistry<S: Spec> {
    /// Id of the module.
    #[id]
    pub id: ModuleId,

    /// The current key of every account that has rotated its key at least once. An account
    /// without an entry is authorized by the key its address is derived from.
    #[state]
    pub keys: StateMap<Address, [u8; 32], BcsCodec>,

    #[phantom]
    phantom: std::marker::PhantomData<S>,
}

impl<S: Spec> PqKeyRegistry<S> {
    /// Whether `key` currently authorizes transactions from `account`.
    pub fn is_current_key<Accessor: StateReader<User>>(
        &self,
        account: &Address,
        key: &[u8; 32],
        state: &mut Accessor,
    ) -> Result<bool, Accessor::Error> {
        Ok(match self.keys.get(account, state)? {
            Some(current) => &current == key,
            None => pq_address(key) == *account,
        })
    }
}

impl<S: Spec> Module for PqKeyRegistry<S> {
    type Spec = S;
    type Config = PqKeyRegistryConfig;
    type CallMessage = CallMessage;
    type Event = ();
    type Error = anyhow::Error;

    fn genesis(
        &mut self,
        _genesis_rollup_header: &<<S as Spec>::Da as DaSpec>::BlockHeader,
        _config: &Self::Config,
        _state: &mut impl GenesisState<S>,
    ) -> anyhow::Result<()> {
        // Nothing is written at genesis: a missing entry reads as the derived key.
        Ok(())
    }

    fn call(
        &mut self,
        msg: Self::CallMessage,
        context: &Context<Self::Spec>,
        state: &mut impl TxState<S>,
    ) -> Result<(), Self::Error> {
        match msg {
            CallMessage::Rotate {
                current_key,
                new_key,
            } => {
                // Only the post-quantum authenticator puts an EVM address credential next to a
                // leanSPHINCS key it has checked. The key check below also makes sure that no
                // other authenticator can install a key on an ECDSA account.
                let account = *context.get_sender_credential::<Address>().ok_or_else(|| {
                    anyhow::anyhow!("key rotations must come from a post-quantum EVM account")
                })?;
                anyhow::ensure!(
                    self.is_current_key(&account, &current_key, state)?,
                    "{current_key:?} is not the current key of {account}"
                );
                self.keys.set(&account, &new_key, state)?;
                tracing::debug!(%account, "Rotated post-quantum key");
                Ok(())
            }
        }
    }
}
