#![deny(missing_docs)]
#![doc = include_str!("../README.md")]

#[cfg(feature = "native")]
mod notifier;
use borsh::{BorshDeserialize, BorshSerialize};
use thiserror::Error;
mod guest;
pub use guest::MockZkGuest;
#[cfg(feature = "native")]
mod host;
#[cfg(feature = "native")]
pub use host::MockZkvmHost;
#[cfg(feature = "native")]
pub mod light_client;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
pub mod crypto;
use sov_rollup_interface::common::strict_bincode_deserialize;
use sov_rollup_interface::zk::aggregated_proof::common::SerializedPubValues;
use sov_rollup_interface::zk::aggregated_proof::{CodeCommitmentDecodeError, CodeCommitmentHash};
use sov_rollup_interface::zk::{CryptoSpec, SerializedZkProof, Zkvm};

use crate::crypto::{MlDsa65PublicKey, MlDsa65Signature};

/// The cryptographic primitives provided for general purpose use: ML-DSA-65 (FIPS 204)
/// signatures and SHA-256.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Copy, schemars::JsonSchema)]
pub struct MockZkvmMlDsa65CryptoSpec;

/// Encoded ML-DSA-65 key returned by [`MockZkvmMlDsa65CryptoSpec::sovereign_admin_pubkey`]. It was
/// generated from a random seed that was not kept, so nobody holds the matching private key.
const SOVEREIGN_ADMIN_PUBKEY: &[u8; crypto::PUBLIC_KEY_LENGTH] =
    include_bytes!("sovereign_admin_pubkey.bin");

impl CryptoSpec for MockZkvmMlDsa65CryptoSpec {
    #[cfg(feature = "native")]
    type PrivateKey = crate::crypto::private_key::MlDsa65PrivateKey;
    type PublicKey = MlDsa65PublicKey;
    type Hasher = sha2::Sha256;
    type Signature = MlDsa65Signature;

    fn sovereign_admin_pubkey() -> Self::PublicKey {
        MlDsa65PublicKey::from_bytes(SOVEREIGN_ADMIN_PUBKEY)
    }
}

/// A mock zk virtual machine.
#[derive(Debug, Clone, Default, PartialEq, Eq, schemars::JsonSchema, Serialize, Deserialize)]
pub struct MockZkvm;

impl Zkvm for MockZkvm {
    type Guest = MockZkGuest;
    type Verifier = MockZkVerifier;

    #[cfg(feature = "native")]
    type Host = crate::host::MockZkvmHost;

    #[cfg(feature = "native")]
    type OuterHost = crate::host::MockZkvmHost;
}
/// A mock commitment to a particular zkVM program.
#[derive(
    Debug, Clone, PartialEq, Eq, BorshDeserialize, BorshSerialize, Serialize, Deserialize, Default,
)]
pub struct MockCodeCommitment(pub [u8; 8]);

impl sov_rollup_interface::zk::CodeCommitmentTrait for MockCodeCommitment {
    fn to_hash(&self) -> CodeCommitmentHash {
        // Pad the 8-byte mock commitment to 32 bytes to match the canonical hash layout.
        let mut bytes = [0u8; CodeCommitmentHash::HASH_LEN];
        bytes[..8].copy_from_slice(&self.0);
        CodeCommitmentHash::from_u8_array(bytes)
    }

    fn try_from_hash(hash: CodeCommitmentHash) -> Result<Self, CodeCommitmentDecodeError> {
        let words = hash.to_u32_array()?;
        let mut bytes = [0u8; 8];
        bytes[..4].copy_from_slice(&words[0].to_be_bytes());
        bytes[4..].copy_from_slice(&words[1].to_be_bytes());
        Ok(Self(bytes))
    }
}

/// An error that can occur when converting a byte vector to a `MockCodeCommitment`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MockCodeCommitmentError {
    /// The input was not 32 bytes long.
    #[error("MockCodeCommitment must be 32 bytes long, but the input was {found} bytes long")]
    InvalidLength {
        /// The size of the input.
        found: usize,
    },
}

/// A helper type capable of simulating invalid proofs.
#[derive(Serialize, Deserialize)]
struct MockProof {
    /// Is proof valid.
    is_valid: bool,
    /// Public input.
    pub_data: Vec<u8>,
    /// The commitment.
    code_commitment: MockCodeCommitment,
}

impl MockProof {
    /// Bincode-encodes this proof. Only the native host path produces
    /// `MockProof`s; verifiers read them via [`Self::deserialize`].
    #[cfg(feature = "native")]
    pub(crate) fn serialize(&self) -> bincode::Result<Vec<u8>> {
        bincode::serialize(self)
    }

    /// Bincode-decodes a proof from `bytes`.
    pub(crate) fn deserialize(bytes: &[u8]) -> bincode::Result<Self> {
        strict_bincode_deserialize(bytes)
    }
}

/// The verifier for mock zk proofs.
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct MockZkVerifier;

impl sov_rollup_interface::zk::ZkVerifier for MockZkVerifier {
    type CodeCommitment = MockCodeCommitment;

    type CryptoSpec = MockZkvmMlDsa65CryptoSpec;

    type Error = anyhow::Error;

    fn verify_with_pub_values<T: DeserializeOwned>(
        public_values: &SerializedPubValues,
        code_commitment: &Self::CodeCommitment,
    ) -> Result<T, Self::Error> {
        // The mock encodes a complete `MockProof` in `pub_values.pub_values` —
        // mirroring SP1's deferred-proof channel, but in-band so the circuit
        // can run natively.
        let MockProof {
            is_valid,
            pub_data,
            code_commitment: claimed,
        } = MockProof::deserialize(&public_values.pub_values)?;
        if !is_valid {
            anyhow::bail!("Proof is not valid");
        }
        if &claimed != code_commitment {
            anyhow::bail!(
                "Code commitment mismatch: proof claims {claimed:?}, verifier expects {code_commitment:?}"
            );
        }
        Ok(strict_bincode_deserialize(&pub_data)?)
    }

    fn verify_with_proof<T: DeserializeOwned>(
        serialized_proof: &SerializedZkProof,
        code_commitment: &Self::CodeCommitment,
    ) -> Result<T, Self::Error> {
        let MockProof {
            is_valid,
            pub_data: input,
            code_commitment: claimed,
        } = MockProof::deserialize(&serialized_proof.raw_proof)?;
        if !is_valid {
            anyhow::bail!("Proof is not valid");
        }
        if &claimed != code_commitment {
            anyhow::bail!(
                "Code commitment mismatch: proof claims {claimed:?}, verifier expects {code_commitment:?}"
            );
        }
        Ok(strict_bincode_deserialize(&input)?)
    }

    fn extract_public_data<T: DeserializeOwned>(
        serialized_proof: &SerializedZkProof,
    ) -> Result<T, Self::Error> {
        let MockProof {
            pub_data: input, ..
        } = MockProof::deserialize(&serialized_proof.raw_proof)?;
        Ok(strict_bincode_deserialize(&input)?)
    }
}

#[cfg(test)]
mod tests {
    use sov_rollup_interface::zk::{ZkVerifier, ZkvmHost};

    use super::*;

    #[derive(Serialize, Deserialize, Debug, PartialEq, Eq, Clone)]
    struct TestPublicData {
        hint: String,
    }

    #[test]
    fn test_sovereign_admin_pubkey() {
        let pub_key = MockZkvmMlDsa65CryptoSpec::sovereign_admin_pubkey();

        assert_eq!(pub_key.bytes(), SOVEREIGN_ADMIN_PUBKEY.as_slice());
    }

    #[test]
    fn test_mock_vm() -> anyhow::Result<()> {
        let mut vm = MockZkvmHost::new();
        vm.make_proof();
        // Inner mock proofs commit nothing (no guest to derive public output
        // from the hint); verification asserts validity + matching commitment.
        let proof = vm.add_hint_deferred_and_run(&(), Default::default())?;
        MockZkVerifier::verify_with_proof::<()>(&proof, &Default::default())?;
        Ok(())
    }

    #[test]
    fn test_proof_serialization() -> anyhow::Result<()> {
        let proof = MockZkvmHost::create_serialized_proof(true, "Valid");
        let verified_pub_data =
            MockZkVerifier::verify_with_proof::<TestPublicData>(&proof, &Default::default());

        assert!(verified_pub_data.is_ok());

        let proof = MockZkvmHost::create_serialized_proof(false, "Invalid");
        let verified_pub_data =
            MockZkVerifier::verify_with_proof::<TestPublicData>(&proof, &Default::default());

        assert!(verified_pub_data.is_err());

        Ok(())
    }

    #[test]
    fn test_verify_accepts_matching_code_commitment() -> anyhow::Result<()> {
        let commitment = MockCodeCommitment(*b"binary01");
        let mut vm = MockZkvmHost::new().with_code_commitment(commitment.clone());
        vm.make_proof();
        let proof = vm.add_hint_deferred_and_run(&(), Default::default())?;
        MockZkVerifier::verify_with_proof::<()>(&proof, &commitment)?;
        Ok(())
    }

    #[test]
    fn test_verify_rejects_mismatched_code_commitment() {
        let v1 = MockCodeCommitment(*b"binary01");
        let v2 = MockCodeCommitment(*b"binary02");

        let mut vm = MockZkvmHost::new().with_code_commitment(v1);
        vm.make_proof();
        let proof = vm
            .add_hint_deferred_and_run(&(), Default::default())
            .unwrap();

        let err = MockZkVerifier::verify_with_proof::<()>(&proof, &v2).unwrap_err();
        assert!(
            err.to_string().contains("Code commitment mismatch"),
            "expected commitment-mismatch error, got: {err}"
        );
    }
}
