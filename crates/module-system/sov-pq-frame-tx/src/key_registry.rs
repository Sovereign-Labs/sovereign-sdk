//! The key registry: a system contract, predeployed at genesis at [`PQ_KEY_REGISTRY_ADDRESS`],
//! that records rotated leanSPHINCS keys.
//!
//! An account rotates its key with an ordinary EVM call to the contract whose calldata is the new
//! 32-byte public key. The contract stores it at the storage slot `uint256(caller)`. Because the
//! rotation executes in the EVM, it bumps the account's EVM nonce, gets a receipt, and is reverted
//! like any other call.
//!
//! An account whose slot is empty is authorized by the key its address is derived from (see
//! [`pq_address`]), so nothing per account is written at genesis.

use alloy_primitives::{keccak256, Address, Bytes, U256};
use sov_address::{EthereumAddress, FromVmAddress};
use sov_modules_api::{Spec, StateReader};
use sov_state::User;

use crate::frame::{pq_address, PqPublicKey};

/// The address of the key registry contract.
pub use crate::frame::PQ_KEY_REGISTRY_ADDRESS;

/// Runtime bytecode of the key registry contract:
///
/// ```text
/// if callvalue != 0 || origin != caller || calldatasize != 32 { revert }
/// key = calldataload(0)
/// if key == 0 { revert }
/// sstore(caller, key)
/// ```
///
/// `origin == caller` restricts rotations to an account's own transactions, so that no contract
/// can install a key on its own address (or be tricked into doing so).
pub const PQ_KEY_REGISTRY_CODE: [u8; 30] = [
    0x34, // CALLVALUE
    0x32, // ORIGIN
    0x33, // CALLER
    0x14, // EQ
    0x15, // ISZERO
    0x17, // OR                 callvalue != 0 || origin != caller
    0x60, 0x20, // PUSH1 32
    0x36, // CALLDATASIZE
    0x03, // SUB                calldatasize - 32
    0x17, // OR
    0x60, 0x19, // PUSH1 revert
    0x57, // JUMPI
    0x60, 0x00, // PUSH1 0
    0x35, // CALLDATALOAD       key
    0x80, // DUP1
    0x15, // ISZERO
    0x60, 0x19, // PUSH1 revert
    0x57, // JUMPI
    0x33, // CALLER
    0x55, // SSTORE             storage[caller] = key
    0x00, // STOP
    0x5b, // JUMPDEST           revert (offset 0x19)
    0x60, 0x00, // PUSH1 0
    0x80, // DUP1
    0xfd, // REVERT
];

/// The EVM genesis account of the key registry contract. Chains that accept frame transactions
/// must include it in their EVM genesis.
pub fn genesis_account() -> sov_evm::AccountData {
    let code = Bytes::from_static(&PQ_KEY_REGISTRY_CODE);
    sov_evm::AccountData {
        address: PQ_KEY_REGISTRY_ADDRESS,
        code_hash: keccak256(&code),
        code,
        nonce: 0,
        storage: Default::default(),
    }
}

/// The storage slot of the key registry that holds `account`'s rotated key.
pub fn key_slot(account: &Address) -> U256 {
    U256::from_be_slice(account.as_slice())
}

/// Whether `key` currently authorizes transactions from `account`: the key in the registry if the
/// account has rotated its key, otherwise the key its address is derived from.
pub fn is_current_key<S, Accessor>(
    account: &Address,
    key: &PqPublicKey,
    state: &mut Accessor,
) -> Result<bool, Accessor::Error>
where
    S: Spec,
    S::Address: FromVmAddress<EthereumAddress>,
    Accessor: StateReader<User>,
{
    let rotated = sov_evm::Evm::<S>::default()
        .storage(&PQ_KEY_REGISTRY_ADDRESS, &key_slot(account), state)?
        .filter(|value| !value.is_zero());
    Ok(match rotated {
        Some(current) => current.to_be_bytes::<32>() == *key,
        None => pq_address(key) == *account,
    })
}
