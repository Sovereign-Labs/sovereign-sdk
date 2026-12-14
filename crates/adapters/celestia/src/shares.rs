use prost::bytes::Buf;
use serde::{Deserialize, Serialize};
use sov_rollup_interface::Bytes;

const PARITY_SHARE_PANIC: &str = "Attempted to read the payload of a parity share, but only data shares have payloads. Parity shares should never be read by the adapter - this is a bug, please report it.";

#[derive(Debug, Clone, PartialEq)]
pub enum ShareError {
    NotAStartShare,
    InvalidVersion,
    InvalidEncoding,
    InvalidSigner(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Blob(pub Vec<celestia_types::Share>);

impl Blob {
    #[cfg(feature = "native")]
    pub(crate) fn signer(&self) -> Option<crate::verifier::address::CelestiaAddress> {
        self.0[0]
            .signer()
            .map(crate::verifier::address::CelestiaAddress)
    }
}

impl IntoIterator for Blob {
    type Item = u8;

    type IntoIter = BlobIterator;

    fn into_iter(self) -> Self::IntoIter {
        let sequence_length = self.0[0]
            .sequence_length()
            .expect("blob must contain start share at idx 0");
        BlobIterator {
            sequence_len: sequence_length as usize,
            consumed: 0,
            current: Bytes::copy_from_slice(self.0[0].payload().expect("Parity namespace share!")),
            current_idx: 0,
            blob: self,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BlobIterator {
    sequence_len: usize,
    consumed: usize,
    current: Bytes,
    current_idx: usize,
    blob: Blob,
}

impl BlobIterator {
    /// A source-less iterator carrying no shares, used to rebuild a blob from a pruned
    /// witness. `remaining()` is `total_len - consumed` (arithmetic only), so the guest's
    /// `total_len()`/`accumulator()` reads work without any shares present. The `Buf`/iterator
    /// read methods (`chunk`/`advance`/`next`) fail fast on it by construction — pruned blobs
    /// must be read via the accumulator (`verified_data`); the guest never advances.
    pub(crate) fn verified_placeholder(total_len: usize, consumed: usize) -> Self {
        BlobIterator {
            sequence_len: total_len,
            consumed,
            current: Bytes::new(),
            current_idx: 0,
            blob: Blob(Vec::new()),
        }
    }
}

impl Iterator for BlobIterator {
    type Item = u8;

    fn next(&mut self) -> Option<Self::Item> {
        if self.consumed == self.sequence_len {
            return None;
        }
        if self.current.has_remaining() {
            self.consumed += 1;
            return Some(self.current.get_u8());
        }
        self.current_idx += 1;
        assert!(
            self.current_idx < self.blob.0.len(),
            "BlobIterator::next called on a source-less pruned blob with {} bytes remaining; read it via the accumulator (verified_data), not Iterator",
            self.remaining()
        );
        self.current = Bytes::copy_from_slice(
            self.blob.0[self.current_idx]
                .payload()
                .expect(PARITY_SHARE_PANIC),
        );
        self.next()
    }
}

impl std::io::Read for BlobIterator {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut written = 0;
        for byte in buf.iter_mut() {
            *byte = match self.next() {
                Some(byte) => {
                    written += 1;
                    byte
                }
                None => return Ok(written),
            };
        }
        Ok(written)
    }
}

impl Buf for BlobIterator {
    fn remaining(&self) -> usize {
        self.sequence_len
            .checked_sub(self.consumed)
            .expect("BlobIterator has consumed more than available bytes")
    }

    fn chunk(&self) -> &[u8] {
        let chunk = if self.current.has_remaining() {
            self.current.as_ref()
        } else {
            // If the current share is exhausted, try to take the data from the next one.
            if self.current_idx + 1 >= self.blob.0.len() {
                // No next share. A well-formed, fully-read blob reaches here with
                // `remaining() == 0` (genuinely done) and returns the empty slice. A
                // source-less pruned placeholder reaches here with bytes still "remaining"
                // and no shares — fail fast instead of returning `&[]`, which would violate
                // `Buf`'s progress contract and hang a `chunk`/`advance` loop. Pruned blobs
                // must be read via the accumulator (`verified_data`), never `Buf`.
                assert_eq!(
                    self.remaining(),
                    0,
                    "BlobIterator::chunk called on a source-less pruned blob with {} bytes remaining; read it via the accumulator (verified_data), not Buf",
                    self.remaining()
                );
                return &[];
            }
            // Otherwise, take the next chunk
            self.blob.0[self.current_idx + 1]
                .payload()
                .expect(PARITY_SHARE_PANIC)
        };
        // Chunks are zero-padded, so truncate if necessary
        let remaining = self.remaining();
        if chunk.len() > remaining {
            return &chunk[..remaining];
        }
        chunk
    }

    fn advance(&mut self, mut cnt: usize) {
        self.consumed += cnt;
        while cnt > 0 {
            let remaining_in_current_share = self.current.remaining();
            if remaining_in_current_share > cnt {
                self.current.advance(cnt);
                return;
            } else {
                // Exhaust the current share
                self.current.advance(remaining_in_current_share);
                // If possible, advance the current share idx so that any future calls to `chunk` return
                // a non-empty array.
                if (self.current_idx + 1) < self.blob.0.len() {
                    self.current_idx += 1;
                    self.current = Bytes::copy_from_slice(
                        self.blob.0[self.current_idx]
                            .payload()
                            .expect(PARITY_SHARE_PANIC),
                    );
                } else {
                    // If advancing the current share was not possible, then we must have exactly used up the bytes
                    // in this blob. Assert that this is the case
                    assert_eq!(
                        remaining_in_current_share, cnt,
                        "Exhausted last share without fulfilling request!"
                    );
                }
                cnt -= remaining_in_current_share;
            }
        }
    }
}

#[cfg(test)]
impl BlobIterator {
    /// Test-only constructor that reports `sequence_len` as the blob length while carrying no
    /// share data. Wrapped in [`sov_rollup_interface::da::CountedBufReader::new`] (which starts
    /// with an empty accumulator) it yields a blob whose `total_len()` is decoupled from the
    /// length proven from the DA shares — i.e. a forged length, as a malicious prover could
    /// supply via the witness. The share data is never read in that scenario, so the inner
    /// shares are intentionally empty.
    pub(crate) fn with_forged_len(sequence_len: usize) -> Self {
        Self {
            sequence_len,
            consumed: 0,
            current: Bytes::new(),
            current_idx: 0,
            blob: Blob(Vec::new()),
        }
    }
}

/// Converts a target share count into payload bytes, accounting for v1 signer bytes.
/// `share_count <= 1` maps to the first-share payload capacity.
#[cfg(test)]
pub(crate) fn payload_bytes_for_shares_with_signer(share_count: usize, has_signer: bool) -> usize {
    let first_share_content_size = payload_bytes_in_first_share(has_signer);
    if share_count <= 1 {
        return first_share_content_size;
    }
    first_share_content_size
        + (share_count - 1).saturating_mul(
            celestia_types::consts::appconsts::CONTINUATION_SPARSE_SHARE_CONTENT_SIZE,
        )
}

#[cfg(test)]
fn payload_bytes_in_first_share(has_signer: bool) -> usize {
    use celestia_types::consts::appconsts;

    if has_signer {
        appconsts::FIRST_SPARSE_SHARE_CONTENT_SIZE
            .checked_sub(appconsts::SIGNER_SIZE)
            .expect("signer size should fit into first share content size")
    } else {
        appconsts::FIRST_SPARSE_SHARE_CONTENT_SIZE
    }
}

#[cfg(test)]
mod tests {
    use celestia_types::consts::appconsts;
    use celestia_types::namespace_data::NamespaceData;
    use celestia_types::nmt::{Namespace, NS_ID_V0_SIZE, NS_SIZE};
    use proptest::collection::vec;
    use proptest::prelude::*;
    use sov_rollup_interface::da::CountedBufReader;

    use super::*;

    /// This test detects a regression, where we panic on trying to read the entire contents of a blob using the `Buf` trait.
    /// A previous implementation caused buf.advance(buf.remaining()) to panic because an internal state change of
    /// `current_share = blob.shares[blob.current_idx+1]` would be triggered as soon as the
    /// current share's data was read - even if the next share did not exist and would never be read.
    #[test]
    fn test_reading_full_blob_regression() {
        let data: NamespaceData = serde_json::from_str("[{\"shares\":[\"AAAAAAAAAAAAAAAAAAAAAAAAAAAAc292LXRlc3QBAAAB3gEAAADWAQAA2EYzlAhN9KIdK3QP5WgAxmNMAiO3KOZd54PG1ndFjNud8Ij/Tn3TfZMkgVVIPduDBwKbg/S5/ShVT2cNHhn7CvitJDeieeHIkywHNYyR3E/jSGSpjGwl8pjioBmcFQn/UQEAAAIBSwEAAEZCB10foCn5JspyMO6m5QA8qYnV44fWffQU2E57kHzs4hKqnEjNwYnUJABmr6B1OJ/5+v7+BgPeOpxnaK4M5XovSUs8ExC7QtzrZxZT08DiU8nKCzK0VEUcDiu72Iyhnycjfxep9Nk7NuWt18/cz7YyUWYzlQcn6AN12JxkNF/Afx+DJzDJEzFE7bpzdjvFrl0im+L+wFF/T0IWonUXPL+oCvKoNDrDr+xA25mn9/rMDG/UGT0FI+KXHqx7c3ZR+5lLQheaxdVMRQcz2Mnst9uh8JKxVVVl9Fg4d7Jh6n2f9ZbBAfwg3YhW/5szA8YPKNg6o6nVnb90Cgk2RFVSOvxym4BijKId47SK6dfCS7G69iRFrDU+OcQTxsvkNb3mmnYa4TI9TGRHwl2N1yMHoJcWIboQPcLsKuykcJV+w4bvuB+uu8/pMVPjIDYAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\"],\"proof\":{\"start\":1,\"end\":2,\"nodes\":[\"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABH1fFJqiHwbfG4vQXdK1Oh9vrkjlqWB365SYrsZxmaER\",\"/////////////////////////////////////////////////////////////////////////////yu8ipB5WivrLzIkx/iKuwyXvQFePPFTx9ZGUEhlxazq\"],\"leaf_hash\":\"\",\"is_max_namespace_ignored\":true}}]").unwrap();
        let sequence = data.sequences().next().unwrap().unwrap();
        let blob = Blob(sequence.shares.into_iter().cloned().collect());
        let mut blob = CountedBufReader::new(blob.into_iter());
        // Try to read the entire contents of the blob
        blob.advance(blob.total_len());
    }

    /// A source-less pruned placeholder must fail fast (a clear panic) rather than return an
    /// empty chunk while bytes remain — the latter violates `Buf`'s progress contract and would
    /// hang a `chunk`/`advance` loop.
    #[test]
    #[should_panic(expected = "source-less pruned blob")]
    fn placeholder_chunk_fails_fast_when_bytes_remain() {
        // `remaining()` == 100 - 10 == 90, with no backing shares.
        let placeholder = BlobIterator::verified_placeholder(100, 10);
        let _ = Buf::chunk(&placeholder);
    }

    #[test]
    #[should_panic(expected = "source-less pruned blob")]
    fn placeholder_next_fails_fast_when_bytes_remain() {
        // `remaining()` == 100 - 10 == 90, with no backing shares.
        let mut placeholder = BlobIterator::verified_placeholder(100, 10);
        let _ = placeholder.next();
    }

    prop_compose! {
        fn share_bytes_strategy()(
            ns in vec(0u8.., NS_ID_V0_SIZE),
            mut share in vec(0u8.., appconsts::SHARE_SIZE),
            version in prop::bool::ANY, // Randomly choose between version 0 and 1
        ) -> Vec<u8> {
            let namespace = Namespace::new_v0(&ns).expect("doesn't exceed size");
            // overwrite namespace
            share[..NS_SIZE].copy_from_slice(namespace.as_ref());

            let version = if version {
                1u8
            } else {
                0u8
            };
            share[NS_SIZE] = (version << 1) | (share[NS_SIZE] & 0x01);

            share
        }
    }

    prop_compose! {
        fn blob_strategy()(
            ns in vec(0u8.., NS_ID_V0_SIZE),
            payload in vec(0u8.., 10_000),
            // Different version is not supported by Lumina now.
            // version in prop::bool::ANY,
        ) -> (celestia_types::Blob, Vec<u8>) {
            let namespace = Namespace::new_v0(&ns).expect("doesn't exceed size");
            // let version = if version {
            //     1u8
            // } else {
            //     0u8
            // };
            let blob = celestia_types::Blob::new(namespace, payload.clone(), None).unwrap();
            // blob.share_version = ;
            (blob, payload)
        }
    }
}
