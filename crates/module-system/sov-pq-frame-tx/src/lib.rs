#![doc = include_str!("../README.md")]

mod authenticator;
#[cfg(feature = "native")]
pub mod client;
pub mod frame;
pub mod key_registry;
mod proof_system;

pub use authenticator::{DependencyProofEnvelope, PqEvmAuthenticator, PqEvmAuthenticatorInput};
#[cfg(feature = "native")]
pub use client::{FrameTxFees, PqSigner};
pub use frame::{pq_address, Claim, PqPublicKey, PQ_KEY_REGISTRY_ADDRESS};
pub use proof_system::{ActiveProofSystem, DependencyProofSystem, LeanVmAggregate};
