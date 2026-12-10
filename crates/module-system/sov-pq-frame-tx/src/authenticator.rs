//! [`PqEvmAuthenticator`]: authenticates ECDSA EVM transactions, standard Sovereign transactions,
//! and post-quantum frame transactions, whose signatures may be covered by a batch-level
//! aggregate proof.

use std::collections::BTreeSet;
use std::marker::PhantomData;

use borsh::{BorshDeserialize, BorshSerialize};
use sov_address::{EthereumAddress, FromVmAddress};
use sov_evm::{
    build_authenticated_tx_data, extract_evm_authorization_data, validate_chain_id, CallMessage,
    EvmAuthenticator, EvmAuthenticatorInput, RlpEvmTransaction,
};
use sov_modules_api::capabilities::{
    fatal_deserialization_error, AuthenticationError, AuthenticationOutput,
    BatchFromUnregisteredSequencer, FatalError, TransactionAuthenticator,
    UnregisteredAuthenticationError,
};
use sov_modules_api::transaction::{chain_hash_fragment, AuthenticatedTransactionAndRawHash};
use sov_modules_api::{
    DispatchCall, FullyBakedTx, GasSpec, GetGasPrice, ProvableStateReader, RawTx, Runtime, Spec,
    TxHash, VersionReader,
};
use sov_state::User;

use crate::frame::{self, Claim, PqFrameTx, PQ_KEY_REGISTRY_ADDRESS};
use crate::proof_system::{ActiveProofSystem, DependencyProofSystem};
use crate::PqKeyRegistry;

/// Identifies the proof system of a [`DependencyProofEnvelope`].
const LEAN_VM_PROOF_SYSTEM_ID: u8 = 0;

#[cfg(feature = "native")]
static SIGNATURE_CACHE: std::sync::LazyLock<
    sov_modules_api::capabilities::SignatureVerificationCache<(), (TxHash, [u8; 32])>,
> = std::sync::LazyLock::new(|| {
    sov_modules_api::capabilities::SignatureVerificationCache::new(
        sov_modules_api::capabilities::DEFAULT_SIGNATURE_CACHE_SIZE,
    )
});

/// See [`TransactionAuthenticator::Input`]. The first two variants are byte-compatible with
/// [`EvmAuthenticatorInput`].
#[derive(std::fmt::Debug, Clone, BorshSerialize, BorshDeserialize)]
pub enum PqEvmAuthenticatorInput {
    /// An ECDSA-signed EIP-1559 transaction; see [`EvmAuthenticatorInput::Evm`].
    Evm(RawTx),
    /// A standard Sovereign transaction; see [`EvmAuthenticatorInput::Standard`].
    Standard(RawTx),
    /// A type-0x06 frame transaction: the network wrapper (with its signature) or, in batches
    /// that carry an aggregate proof, the bare transaction.
    PqFrame(RawTx),
    /// Batch-level data, not a transaction: a borsh-encoded [`DependencyProofEnvelope`]. Only
    /// valid as the first entry of a batch; see [`TransactionAuthenticator::begin_batch`].
    DependencyProof(RawTx),
}

/// The EIP-8288 dependency proof of a batch: proves every signature claim of the bare frame
/// transactions in the batch.
#[derive(std::fmt::Debug, Clone, BorshSerialize, BorshDeserialize)]
pub struct DependencyProofEnvelope {
    /// Which proof system produced `proof`.
    pub proof_system: u8,
    /// The proof.
    pub proof: Vec<u8>,
}

/// A runtime that contains the [`PqKeyRegistry`] module.
pub trait PqKeyRegistryRuntime<S: Spec>: Runtime<S> {
    /// Wraps a key-registry call into a runtime call.
    fn wrap_rotate(msg: crate::CallMessage) -> <Self as DispatchCall>::Decodable;
}

/// Authenticator for EVM rollups that accept post-quantum frame transactions in addition to
/// ECDSA EVM transactions and standard Sovereign transactions.
pub struct PqEvmAuthenticator<S, Rt>(PhantomData<(S, Rt)>);

type Decodable<S, Rt> = EvmAuthenticatorInput<CallMessage<S>, <Rt as DispatchCall>::Decodable>;

impl<S, Rt> TransactionAuthenticator<S> for PqEvmAuthenticator<S, Rt>
where
    S: Spec,
    S::Address: FromVmAddress<EthereumAddress>,
    Rt: PqKeyRegistryRuntime<S> + DispatchCall<Spec = S>,
{
    type Decodable = Decodable<S, Rt>;
    type Input = PqEvmAuthenticatorInput;
    /// The signature claims proven by the batch's aggregate proof.
    type BatchContext = BTreeSet<Claim>;

    #[cfg(feature = "native")]
    fn decode_serialized_tx(tx: &FullyBakedTx) -> Result<Self::Decodable, FatalError> {
        let input: PqEvmAuthenticatorInput = borsh::from_slice(&tx.data)
            .map_err(|e| FatalError::DeserializationFailed(e.to_string()))?;
        match input {
            PqEvmAuthenticatorInput::Evm(_) | PqEvmAuthenticatorInput::Standard(_) => {
                EvmAuthenticator::<S, Rt>::decode_serialized_tx(tx)
            }
            PqEvmAuthenticatorInput::PqFrame(raw) => {
                let pq = frame::decode(&raw.data).map_err(FatalError::DeserializationFailed)?;
                Ok(runtime_call::<S, Rt>(&pq))
            }
            PqEvmAuthenticatorInput::DependencyProof(_) => Err(batch_level_entry()),
        }
    }

    fn authenticate<
        Accessor: ProvableStateReader<User, Spec = S> + GetGasPrice<Spec = S> + VersionReader,
    >(
        tx: &FullyBakedTx,
        batch_ctx: &Self::BatchContext,
        state: &mut Accessor,
    ) -> Result<AuthenticationOutput<S, Self::Decodable>, AuthenticationError> {
        let input: PqEvmAuthenticatorInput = borsh::from_slice(&tx.data)
            .map_err(|e| fatal_deserialization_error::<_, S, _>(&tx.data, e, state))?;
        match input {
            PqEvmAuthenticatorInput::Evm(_) | PqEvmAuthenticatorInput::Standard(_) => {
                EvmAuthenticator::<S, Rt>::authenticate(tx, &(), state)
            }
            PqEvmAuthenticatorInput::PqFrame(raw) => {
                authenticate_pq_frame::<_, S, Rt>(&raw.data, batch_ctx, state)
            }
            PqEvmAuthenticatorInput::DependencyProof(raw) => Err(AuthenticationError::FatalError(
                batch_level_entry(),
                sov_modules_api::capabilities::calculate_hash::<S>(&raw.data),
            )),
        }
    }

    #[cfg(feature = "native")]
    fn compute_tx_hash(tx: &FullyBakedTx) -> anyhow::Result<TxHash> {
        let input: PqEvmAuthenticatorInput = borsh::from_slice(&tx.data)?;
        match input {
            PqEvmAuthenticatorInput::Evm(_) | PqEvmAuthenticatorInput::Standard(_) => {
                EvmAuthenticator::<S, Rt>::compute_tx_hash(tx)
            }
            PqEvmAuthenticatorInput::PqFrame(raw) => {
                let pq = frame::decode(&raw.data).map_err(anyhow::Error::msg)?;
                Ok(TxHash::new(pq.sig_hash().0))
            }
            PqEvmAuthenticatorInput::DependencyProof(_) => {
                anyhow::bail!("a dependency proof is batch-level data, not a transaction")
            }
        }
    }

    fn authenticate_unregistered<
        Accessor: ProvableStateReader<User, Spec = S> + GetGasPrice<Spec = S> + VersionReader,
    >(
        batch: &BatchFromUnregisteredSequencer,
        state: &mut Accessor,
    ) -> Result<AuthenticationOutput<S, Self::Decodable>, UnregisteredAuthenticationError> {
        match borsh::from_slice(&batch.tx.data)
            .map_err(|_| UnregisteredAuthenticationError::InvalidAuthenticationDiscriminant)?
        {
            PqEvmAuthenticatorInput::Evm(_) | PqEvmAuthenticatorInput::Standard(_) => {
                EvmAuthenticator::<S, Rt>::authenticate_unregistered(batch, state)
            }
            // Forced registration only needs standard transactions.
            PqEvmAuthenticatorInput::PqFrame(_) | PqEvmAuthenticatorInput::DependencyProof(_) => {
                Err(UnregisteredAuthenticationError::InvalidAuthenticationDiscriminant)
            }
        }
    }

    fn add_standard_auth(tx: RawTx) -> Self::Input {
        PqEvmAuthenticatorInput::Standard(tx)
    }

    fn begin_batch(txs: &[FullyBakedTx]) -> (usize, Self::BatchContext) {
        let Some(PqEvmAuthenticatorInput::DependencyProof(raw)) =
            txs.first().and_then(|tx| borsh::from_slice(&tx.data).ok())
        else {
            return (0, BTreeSet::new());
        };
        // The leading entry is consumed whether or not its proof is valid. An invalid proof proves
        // nothing, so every bare frame transaction of the batch then fails authentication.
        (1, proven_claims(&raw.data, &txs[1..]))
    }

    #[cfg(feature = "native")]
    fn prepare_batch_for_da(txs: &[FullyBakedTx]) -> anyhow::Result<Option<Vec<FullyBakedTx>>> {
        let mut signed = Vec::new();
        let mut prepared = Vec::with_capacity(txs.len() + 1);
        for tx in txs {
            match signed_frame_tx(tx) {
                Some(pq) => {
                    let signature = pq.signature.clone().expect("checked by signed_frame_tx");
                    signed.push((pq.claim(), signature));
                    prepared.push(FullyBakedTx {
                        data: borsh::to_vec(&PqEvmAuthenticatorInput::PqFrame(RawTx::new(
                            pq.bare.raw().to_vec(),
                        )))?
                        .into(),
                        sequencing_data: tx.sequencing_data.clone(),
                    });
                }
                None => prepared.push(tx.clone()),
            }
        }
        if signed.is_empty() {
            return Ok(None);
        }

        let inputs: Vec<_> = signed.iter().map(|(claim, sig)| (*claim, &**sig)).collect();
        let proof = ActiveProofSystem::aggregate(&inputs)?;
        let claims: Vec<Claim> = signed.iter().map(|(claim, _)| *claim).collect();
        anyhow::ensure!(
            ActiveProofSystem::verify(&proof, &claims),
            "the aggregate proof does not verify"
        );
        tracing::debug!(
            num_signatures = claims.len(),
            proof_len = proof.len(),
            "Aggregated post-quantum signatures for DA"
        );

        let envelope = DependencyProofEnvelope {
            proof_system: LEAN_VM_PROOF_SYSTEM_ID,
            proof,
        };
        let carrier = FullyBakedTx::new(borsh::to_vec(&PqEvmAuthenticatorInput::DependencyProof(
            RawTx::new(borsh::to_vec(&envelope)?),
        ))?);
        prepared.insert(0, carrier);
        Ok(Some(prepared))
    }
}

/// The frame transaction in `tx`, if it is one in wrapper form with a valid signature.
#[cfg(feature = "native")]
fn signed_frame_tx(tx: &FullyBakedTx) -> Option<PqFrameTx> {
    let PqEvmAuthenticatorInput::PqFrame(raw) = borsh::from_slice(&tx.data).ok()? else {
        return None;
    };
    let pq = frame::decode(&raw.data).ok()?;
    let signature = pq.signature.as_deref()?;
    // The sequencer only accepted transactions with valid signatures, but proving fails on any
    // invalid one, so never risk it.
    verify_signature(&pq, signature).then_some(pq)
}

/// The claims proven by `envelope` for the bare frame transactions in `txs`, or none.
fn proven_claims(envelope: &[u8], txs: &[FullyBakedTx]) -> BTreeSet<Claim> {
    let Ok(envelope) = borsh::from_slice::<DependencyProofEnvelope>(envelope) else {
        return BTreeSet::new();
    };
    if envelope.proof_system != LEAN_VM_PROOF_SYSTEM_ID {
        return BTreeSet::new();
    }
    // Entries that are not well-formed bare frame transactions make no claim; they are
    // authenticated (and rejected, if malformed) on their own later.
    let claims: BTreeSet<Claim> = txs
        .iter()
        .filter_map(|tx| match borsh::from_slice(&tx.data) {
            Ok(PqEvmAuthenticatorInput::PqFrame(raw)) => frame::decode(&raw.data).ok(),
            _ => None,
        })
        .filter(|pq| pq.signature.is_none())
        .map(|pq| pq.claim())
        .collect();
    if claims.is_empty() {
        return claims;
    }
    let claims_vec: Vec<Claim> = claims.iter().copied().collect();
    if ActiveProofSystem::verify(&envelope.proof, &claims_vec) {
        claims
    } else {
        tracing::warn!(
            num_claims = claims.len(),
            "Batch carries an invalid dependency proof"
        );
        BTreeSet::new()
    }
}

fn verify_signature(pq: &PqFrameTx, signature: &frame::PqSignature) -> bool {
    let verify = || {
        lean_sphincs::verify(
            &lean_sphincs::LeanSphincsPublicKey::from_bytes(&pq.public_key),
            &pq.sig_hash().0,
            &lean_sphincs::LeanSphincsSignature::from_bytes(signature),
        )
    };
    #[cfg(feature = "native")]
    {
        // The transaction hash does not commit to the signature, so the signature is part of the key.
        let key = (
            TxHash::new(pq.sig_hash().0),
            alloy_primitives::keccak256(signature).0,
        );
        if let Some(cached) = SIGNATURE_CACHE.get(&key) {
            return cached.is_ok();
        }
        let valid = verify();
        SIGNATURE_CACHE.insert(
            key,
            if valid {
                Ok(())
            } else {
                Err(AuthenticationError::FatalError(
                    FatalError::SigVerificationFailed("invalid leanSPHINCS signature".into()),
                    key.0,
                ))
            },
        );
        valid
    }
    #[cfg(not(feature = "native"))]
    verify()
}

/// Authenticates a frame transaction. Everything that touches state (the key read, the gas
/// charged) depends on the bare transaction only, so a transaction authenticated through its
/// signature (live) and through the batch's aggregate proof (replay from DA) has the same effects.
fn authenticate_pq_frame<Accessor, S, Rt>(
    raw: &[u8],
    batch_ctx: &BTreeSet<Claim>,
    state: &mut Accessor,
) -> Result<AuthenticationOutput<S, Decodable<S, Rt>>, AuthenticationError>
where
    Accessor: ProvableStateReader<User, Spec = S> + GetGasPrice<Spec = S> + VersionReader,
    S: Spec,
    S::Address: FromVmAddress<EthereumAddress>,
    Rt: PqKeyRegistryRuntime<S> + DispatchCall<Spec = S>,
{
    let pq =
        frame::decode(raw).map_err(|e| fatal_deserialization_error::<_, S, _>(raw, e, state))?;
    let tx_hash = TxHash::new(pq.sig_hash().0);
    let fatal = |reason: String| {
        AuthenticationError::FatalError(FatalError::SigVerificationFailed(reason), tx_hash)
    };
    let tx = pq.bare.tx();
    validate_chain_id(Some(tx.chain_id), tx_hash)?;

    let sender = pq.sender();
    let is_current_key = PqKeyRegistry::<S>::default()
        .is_current_key(&sender, &pq.public_key, state)
        .map_err(|e| AuthenticationError::OutOfGas(e.to_string()))?;
    if !is_current_key {
        return Err(fatal(format!(
            "the declared leanSPHINCS key does not authorize transactions from {sender}"
        )));
    }

    state
        .charge_linear_gas(
            <S as GasSpec>::gas_to_charge_per_evm_gas(),
            u32::try_from(pq.dependency_gas()).expect("constant fits"),
        )
        .map_err(|e| AuthenticationError::OutOfGas(e.to_string()))?;

    let proven = match pq.signature.as_deref() {
        Some(signature) => verify_signature(&pq, signature),
        None => batch_ctx.contains(&pq.claim()),
    };
    if !proven {
        return Err(fatal(match pq.signature {
            Some(_) => "invalid leanSPHINCS signature".into(),
            None => "the transaction carries no signature and the batch proves none for it".into(),
        }));
    }

    let gas_limit = pq
        .sender_frame()
        .limits
        .exec
        .checked_add(pq.dependency_gas())
        .ok_or_else(|| fatal("gas limit overflow".into()))?;
    let authenticated_tx = build_authenticated_tx_data::<_, S>(
        tx_hash,
        chain_hash_fragment(&Rt::chain_hash()),
        gas_limit,
        tx.fees.max_fee_per_gas,
        state,
    )?;
    let auth_data = extract_evm_authorization_data::<S>(sender, tx_hash, tx.nonce);

    tracing::debug!(
        nonce = tx.nonce,
        %sender,
        ?tx_hash,
        aggregated = pq.signature.is_none(),
        "Authenticated post-quantum frame transaction"
    );

    Ok((
        AuthenticatedTransactionAndRawHash {
            raw_tx_hash: tx_hash,
            authenticated_tx,
        },
        auth_data,
        runtime_call::<S, Rt>(&pq),
    ))
}

fn runtime_call<S, Rt>(pq: &PqFrameTx) -> Decodable<S, Rt>
where
    S: Spec,
    Rt: PqKeyRegistryRuntime<S> + DispatchCall<Spec = S>,
{
    let sender_frame = pq.sender_frame();
    if sender_frame.target == alloy_primitives::TxKind::Call(PQ_KEY_REGISTRY_ADDRESS) {
        let new_key = sender_frame.data[..]
            .try_into()
            .expect("frame::decode checks the length of key rotations");
        EvmAuthenticatorInput::Standard(Rt::wrap_rotate(crate::CallMessage::Rotate {
            current_key: pq.public_key,
            new_key,
        }))
    } else {
        EvmAuthenticatorInput::Evm(CallMessage::Call(RlpEvmTransaction {
            rlp: pq.bare.raw().to_vec(),
        }))
    }
}

fn batch_level_entry() -> FatalError {
    FatalError::Other("a dependency proof is only valid as the first entry of a batch".into())
}
