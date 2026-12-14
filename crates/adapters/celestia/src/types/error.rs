#[derive(Debug, thiserror::Error)]
pub enum ValidationError {
    #[error("Missing data hash in header")]
    MissingDataHash,

    #[error("Data root hash doesn't match computed one")]
    InvalidDataRoot,

    #[error(transparent)]
    DahValidation(#[from] celestia_types::ValidationError),

    #[error("Namespace validation error: {namespace:?} {error:?}")]
    NamespaceValidationError {
        namespace: NamespaceType,
        error: NamespaceValidationError,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum NamespaceValidationError {
    #[error("Invalid proof {0}")]
    InvalidBlobData(BlobDataError),

    /// The proof of the sequences of the namespace is invalid or doesn't cover all of them.
    #[error("Invalid namespace proof: {0}")]
    InvalidNamespaceProof(celestia_types::Error),
}

#[derive(Debug)]
pub enum NamespaceType {
    Batch,
    Proof,
}

#[derive(Debug, thiserror::Error)]
pub enum BlobDataError {
    #[error("More proofs than blobs")]
    MoreProofsThanBlobs,
    #[error("Unexpected blobs. Namespace should have no blobs for this namespace.")]
    UnexpectedBlobs,
    #[error("Share does not match provided blob with sender")]
    NonMatchingShare,
    #[error("Wrong sender")]
    WrongSender,
    #[error("Blob claims total length {actual} but the sequence length proven from its first share is {expected}")]
    MismatchedBlobLength { expected: u64, actual: u64 },
    #[error("Wrong number of shares proven: expected {expected}, actual {actual}")]
    WrongNumberOfShares { expected: usize, actual: usize },
}
