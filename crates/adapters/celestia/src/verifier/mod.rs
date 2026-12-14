pub mod address;

use borsh::{BorshDeserialize, BorshSerialize};
use celestia_types::blob::shares_needed_for_blob;
use celestia_types::namespace_data::{NamespaceReadProof, ProvenSequence};
use celestia_types::nmt::Namespace;
use sov_rollup_interface::da::{self, DaSpec, RelevantBlobs, RelevantProofs};

use self::address::CelestiaAddress;
use crate::types::NamespaceValidationError::{InvalidBlobData, InvalidNamespaceProof};
use crate::types::{
    BlobDataError, BlobWithSender, NamespaceType, NamespaceValidationError, TmHash,
    ValidationError, SUPPORTED_SHARE_VERSION,
};
use crate::CelestiaHeader;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RollupParams {
    pub rollup_batch_namespace: Namespace,
    pub rollup_proof_namespace: Namespace,
}

#[derive(Clone)]
pub struct CelestiaVerifier {
    rollup_batch_namespace: Namespace,
    rollup_proof_namespace: Namespace,
}

#[derive(
    Default,
    serde::Serialize,
    serde::Deserialize,
    Debug,
    PartialEq,
    Eq,
    Clone,
    BorshDeserialize,
    BorshSerialize,
    schemars::JsonSchema,
)]
pub struct CelestiaSpec;

impl DaSpec for CelestiaSpec {
    type SlotHash = TmHash;

    type BlockHeader = CelestiaHeader;

    type BlobTransaction = BlobWithSender;

    type TransactionId = TmHash;

    type Address = CelestiaAddress;

    type InclusionMultiProof = NamespaceReadProof;

    // Nothing is left to prove separately: verification of `NamespaceReadProof` fails
    // unless it covers the namespace from its first share to the last one without gaps.
    type CompletenessProof = ();

    type ChainParams = RollupParams;
}

impl da::DaVerifier for CelestiaVerifier {
    type Spec = CelestiaSpec;

    type Error = ValidationError;

    fn new(params: <Self::Spec as DaSpec>::ChainParams) -> Self {
        Self {
            rollup_proof_namespace: params.rollup_proof_namespace,
            rollup_batch_namespace: params.rollup_batch_namespace,
        }
    }

    #[cfg_attr(feature = "bench", sov_modules_macros::cycle_tracker)]
    fn verify_relevant_tx_list(
        &self,
        block_header: &<Self::Spec as DaSpec>::BlockHeader,
        relevant_blobs: &RelevantBlobs<<Self::Spec as DaSpec>::BlobTransaction>,
        relevant_proofs: RelevantProofs<
            <Self::Spec as DaSpec>::InclusionMultiProof,
            <Self::Spec as DaSpec>::CompletenessProof,
        >,
    ) -> Result<(), Self::Error> {
        block_header.validate_dah()?;

        // Batch blobs
        Self::verify_blobs(
            block_header,
            &relevant_blobs.batch_blobs,
            self.rollup_batch_namespace,
            &relevant_proofs.batch.inclusion_proof,
        )
        .map_err(|error| ValidationError::NamespaceValidationError {
            namespace: NamespaceType::Batch,
            error,
        })?;

        // Proof blobs
        Self::verify_blobs(
            block_header,
            &relevant_blobs.proof_blobs,
            self.rollup_proof_namespace,
            &relevant_proofs.proof.inclusion_proof,
        )
        .map_err(|error| ValidationError::NamespaceValidationError {
            namespace: NamespaceType::Proof,
            error,
        })?;

        Ok(())
    }
}

impl CelestiaVerifier {
    /// Input:
    /// * reference [`CelestiaHeader`] to verify against. This data is trusted by this point.
    /// * the slice of [`BlobWithSender`] that has been extracted. Not trusted.
    /// * Namespace of the blobs. Trusted parameter of the whole rollup
    /// * [`NamespaceReadProof`] of all the sequences of the namespace. Not trusted.
    ///
    /// This method verifies that:
    /// 1. Each blob provided as an input really is included
    /// 2. No blobs were skipped
    /// 3. The provided blobs really do constitute the entirety of the namespace
    fn verify_blobs(
        block_header: &CelestiaHeader,
        blobs: &[BlobWithSender],
        namespace: Namespace,
        proof: &NamespaceReadProof,
    ) -> Result<(), NamespaceValidationError> {
        // The DAH is trusted because it was verified before by block_header.validate_dah()?;
        // On success these are all the sequences of the namespace, in order.
        let sequences = proof
            .verify(namespace, &block_header.dah)
            .map_err(InvalidNamespaceProof)?;

        let mut blobs = blobs.iter();
        // Padding and blobs of non-supported share versions are not read by the rollup.
        for sequence in sequences.iter().filter(|sequence| {
            !sequence.is_padding() && sequence.share_version() == SUPPORTED_SHARE_VERSION
        }) {
            let Some(blob) = blobs.next() else {
                return Err(InvalidBlobData(BlobDataError::MoreProofsThanBlobs));
            };
            authenticate_blob_data(blob, sequence)?;
        }
        if blobs.next().is_some() {
            return Err(InvalidBlobData(BlobDataError::UnexpectedBlobs));
        }

        Ok(())
    }
}

/// Authenticates one supported blob against the sequence proven to be at its place in the namespace.
/// 1. Verifies signer and total length against the first share of the sequence.
/// 2. Verifies that the number of proven shares matches the bytes read by the rollup.
/// 3. Verifies the bytes read by the rollup against the proven shares.
fn authenticate_blob_data(
    blob: &BlobWithSender,
    sequence: &ProvenSequence<'_>,
) -> Result<(), NamespaceValidationError> {
    let Some(signer) = sequence.signer().map(CelestiaAddress) else {
        return Err(InvalidBlobData(BlobDataError::NonMatchingShare));
    };
    if signer != blob.sender {
        return Err(InvalidBlobData(BlobDataError::WrongSender));
    }

    // `compressed_total_len()` is backed by the prover-supplied witness (it backs
    // `BlobReaderTrait::total_len()`), which feeds gas accounting, size gates, and the
    // malformed-blob slash check in the STF / sov-blob-storage. The witness is never
    // otherwise checked against the DA shares (only the accumulator *content* is
    // authenticated, as a prefix), so pin it to the `sequence_length` proven from the
    // authenticated first share — otherwise a malicious prover could attest a state
    // transition computed over a forged blob length. Use the compression-aware
    // `compressed_total_len()` accessor so the comparison stays tied to the DA bytes.
    let sequence_length = u64::from(sequence.sequence_length());
    let claimed_total_len = blob.compressed_total_len() as u64;
    if claimed_total_len != sequence_length {
        return Err(InvalidBlobData(BlobDataError::MismatchedBlobLength {
            expected: sequence_length,
            actual: claimed_total_len,
        }));
    }

    // The accumulator length is considered trusted as a record of the bytes that the rollup saw.
    // This does not mean that it can be trusted to contain the correct bytes.
    // Share-occupancy math is defined over DA bytes, hence the compressed accessor.
    let blob_data_read = blob.compressed_verified_data();
    let Some(first_share_payload) = sequence.shares().first().and_then(|share| share.payload())
    else {
        return Err(InvalidBlobData(BlobDataError::NonMatchingShare));
    };
    if crate::envelope::has_magic_prefix(first_share_payload) {
        let required_prefix_len =
            crate::envelope::ENVELOPE_HEADER_LEN.min(blob.compressed_total_len());
        if blob_data_read.len() < required_prefix_len {
            return Err(InvalidBlobData(BlobDataError::NonMatchingShare));
        }
    }

    let num_shares_to_prove = shares_needed_for_blob(blob_data_read.len(), true);
    let num_shares_with_proofs = sequence.shares().len();
    if num_shares_to_prove != num_shares_with_proofs {
        return Err(InvalidBlobData(BlobDataError::WrongNumberOfShares {
            expected: num_shares_to_prove,
            actual: num_shares_with_proofs,
        }));
    }

    // Verify blob data matching the data of the proven shares.
    let mut unmatched = blob_data_read;
    for chunk in sequence.data() {
        let len = chunk.len().min(unmatched.len());
        let (read, rest) = unmatched.split_at(len);
        if read != &chunk[..len] {
            return Err(InvalidBlobData(BlobDataError::NonMatchingShare));
        }
        unmatched = rest;
    }
    if !unmatched.is_empty() {
        return Err(InvalidBlobData(BlobDataError::NonMatchingShare));
    }

    Ok(())
}
