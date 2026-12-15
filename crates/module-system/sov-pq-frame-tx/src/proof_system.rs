//! The batch-level dependency proof (EIP-8288): one proof that every signature claim of a batch
//! is valid.

use crate::frame::Claim;

/// A proof system that aggregates leanSPHINCS signatures into one proof.
pub trait DependencyProofSystem {
    /// Whether `proof` proves exactly the claims in `claims` (a set: order does not matter).
    fn verify(proof: &[u8], claims: &[Claim]) -> bool;

    /// Aggregates valid signatures into one proof of their claims.
    #[cfg(feature = "native")]
    fn aggregate(inputs: &[(Claim, &crate::frame::PqSignature)]) -> anyhow::Result<Vec<u8>>;
}

/// The leanVM aggregation STARK.
pub struct LeanVmAggregate;

/// The proof system used by [`crate::PqEvmAuthenticator`].
pub type ActiveProofSystem = LeanVmAggregate;

#[cfg(feature = "native")]
fn ensure_lean_vm_setup() {
    static SETUP: std::sync::Once = std::sync::Once::new();
    SETUP.call_once(|| lean_vm::setup(0));
}

#[cfg(feature = "native")]
fn lean_vm_claims(claims: &[Claim]) -> lean_vm::AggregateClaims {
    let mut lean_sphincs: Vec<_> = claims
        .iter()
        .map(|(public_key, message)| {
            (
                lean_vm::lean_sphincs::LeanSphincsPublicKey::from_bytes(public_key),
                *message,
            )
        })
        .collect();
    // leanVM requires its claims strictly sorted.
    lean_sphincs.sort_unstable();
    lean_sphincs.dedup();
    lean_vm::AggregateClaims {
        lean_xmss: vec![],
        lean_sphincs,
        da_commitment: None,
    }
}

impl DependencyProofSystem for LeanVmAggregate {
    #[cfg(feature = "native")]
    fn verify(proof: &[u8], claims: &[Claim]) -> bool {
        ensure_lean_vm_setup();
        let Some(proof) = lean_vm::AggregateProof::from_bytes(proof) else {
            return false;
        };
        proof.verify(&lean_vm_claims(claims))
    }

    #[cfg(not(feature = "native"))]
    fn verify(_proof: &[u8], _claims: &[Claim]) -> bool {
        // Deliberately loud: diverging from native nodes would be worse.
        unimplemented!("leanVM aggregate verification is not yet supported in zk guests")
    }

    #[cfg(feature = "native")]
    fn aggregate(inputs: &[(Claim, &crate::frame::PqSignature)]) -> anyhow::Result<Vec<u8>> {
        ensure_lean_vm_setup();
        let raw_lean_sphincs = inputs
            .iter()
            .map(|((public_key, message), signature)| {
                (
                    lean_vm::lean_sphincs::LeanSphincsPublicKey::from_bytes(public_key),
                    *message,
                    lean_vm::lean_sphincs::LeanSphincsSignature::from_bytes(signature),
                )
            })
            .collect();
        let (claims, proof) = lean_vm::aggregate(
            &[],
            vec![],
            raw_lean_sphincs,
            None,
            lean_vm::OutputClaims::All,
            // Code rate: the reference examples' default trade-off between size and speed.
            2,
        )
        .map_err(|e| anyhow::anyhow!("leanVM aggregation failed: {e:?}"))?;
        let expected: Vec<Claim> = inputs.iter().map(|(claim, _)| *claim).collect();
        anyhow::ensure!(
            claims == lean_vm_claims(&expected),
            "leanVM proved different claims than requested"
        );
        Ok(proof.to_bytes())
    }
}
