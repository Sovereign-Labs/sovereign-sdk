//! ML-DSA-65 (FIPS 204) signatures for general purpose use.
//!
//! Public keys and signatures store their FIPS 204 encodings. Any byte string of the right length
//! is accepted when decoding; malformed keys or signatures are rejected by [`Signature::verify`].
//!
//! Signing uses the deterministic variant of ML-DSA with an empty context string
//! ([`SIGNING_CONTEXT`]), so signatures made by any standard ML-DSA-65 signer (pure mode, empty
//! context) verify here.
//!
//! [`Signature::verify`]: sov_rollup_interface::crypto::Signature::verify
use std::str::FromStr;

use borsh::{BorshDeserialize, BorshSerialize};
use ml_dsa::{EncodedSignature, EncodedVerifyingKey, MlDsa65};
use schemars::JsonSchema;
use sha2::Digest;
use sov_rollup_interface::common::HexString;
use sov_rollup_interface::crypto::{CredentialId, SigVerificationError};
use sov_universal_wallet::schema::OverrideSchema;

/// Length in bytes of an encoded ML-DSA-65 public key.
pub const PUBLIC_KEY_LENGTH: usize = 1952;

/// Length in bytes of an encoded ML-DSA-65 signature.
pub const SIGNATURE_LENGTH: usize = 3309;

/// The FIPS 204 context string used for signing and verification.
///
/// It is empty, which is also what [`ml_dsa::signature::Signer`] uses, so it must stay empty
/// as long as [`private_key::MlDsa65PrivateKey::sign`](sov_rollup_interface::crypto::PrivateKey::sign)
/// signs through that trait.
pub const SIGNING_CONTEXT: &[u8] = b"";

/// Defines private key types and operations
#[cfg(feature = "native")]
pub mod private_key {
    use ml_dsa::signature::{Keypair, Signer};
    use ml_dsa::{MlDsa65, SigningKey};

    use super::{MlDsa65PublicKey, MlDsa65Signature};

    /// An ML-DSA-65 private key, stored as its 32-byte FIPS 204 seed (ξ) together with the
    /// signing key expanded from it.
    ///
    /// Serialized as `{"seed": [<32 bytes>]}`.
    #[derive(Clone, serde::Serialize, serde::Deserialize)]
    #[serde(from = "KeyFile", into = "KeyFile")]
    pub struct MlDsa65PrivateKey {
        seed: [u8; 32],
        key: SigningKey<MlDsa65>,
    }

    #[derive(serde::Serialize, serde::Deserialize)]
    struct KeyFile {
        seed: [u8; 32],
    }

    impl From<MlDsa65PrivateKey> for KeyFile {
        fn from(key: MlDsa65PrivateKey) -> Self {
            Self { seed: key.seed }
        }
    }

    impl From<KeyFile> for MlDsa65PrivateKey {
        fn from(file: KeyFile) -> Self {
            Self::from_seed(file.seed)
        }
    }

    impl MlDsa65PrivateKey {
        /// Deterministically derives the key pair from a 32-byte seed (FIPS 204 `KeyGen_internal`).
        pub fn from_seed(seed: [u8; 32]) -> Self {
            let key = SigningKey::<MlDsa65>::from_seed(&seed.into());
            Self { seed, key }
        }

        /// Returns the seed as a hex string.
        pub fn as_hex(&self) -> String {
            hex::encode(self.seed)
        }

        /// Returns the seed.
        pub fn as_bytes(&self) -> [u8; 32] {
            self.seed
        }
    }

    impl AsRef<[u8]> for MlDsa65PrivateKey {
        fn as_ref(&self) -> &[u8] {
            &self.seed
        }
    }

    impl TryFrom<Vec<u8>> for MlDsa65PrivateKey {
        type Error = anyhow::Error;

        fn try_from(value: Vec<u8>) -> Result<Self, Self::Error> {
            let seed: [u8; 32] = value.try_into().map_err(|v: Vec<u8>| {
                anyhow::anyhow!("Invalid private key seed size: {}", v.len())
            })?;
            Ok(Self::from_seed(seed))
        }
    }

    impl core::fmt::Debug for MlDsa65PrivateKey {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            use sov_rollup_interface::crypto::PrivateKey;

            f.debug_struct("MlDsa65PrivateKey")
                .field("public_key", &self.pub_key())
                .field("private_key", &"***REDACTED***")
                .finish()
        }
    }

    impl sov_rollup_interface::crypto::PrivateKey for MlDsa65PrivateKey {
        type PublicKey = MlDsa65PublicKey;

        type Signature = MlDsa65Signature;

        fn generate() -> Self {
            let mut seed = [0u8; 32];
            rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut seed);
            Self::from_seed(seed)
        }

        fn pub_key(&self) -> Self::PublicKey {
            MlDsa65PublicKey {
                bytes: self.key.verifying_key().encode(),
            }
        }

        fn sign(&self, msg: &[u8]) -> Self::Signature {
            // `Signer` is the deterministic ML-DSA variant with an empty context
            // (`SIGNING_CONTEXT`). It only fails if rejection sampling exhausts its iteration
            // bound, which FIPS 204 sets so that this does not happen in practice.
            let sig = self
                .key
                .try_sign(msg)
                .expect("ML-DSA deterministic signing with an empty context cannot fail");
            MlDsa65Signature {
                bytes: sig.encode(),
            }
        }
    }

    #[cfg(feature = "arbitrary")]
    impl<'a> arbitrary::Arbitrary<'a> for MlDsa65PrivateKey {
        fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
            // The key is derived from the arbitrary input so that fuzz cases replay.
            Ok(Self::from_seed(u.arbitrary()?))
        }
    }

    #[cfg(feature = "arbitrary")]
    impl<'a> arbitrary::Arbitrary<'a> for MlDsa65PublicKey {
        fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
            use sov_rollup_interface::crypto::PrivateKey;

            MlDsa65PrivateKey::arbitrary(u).map(|p| p.pub_key())
        }
    }

    #[cfg(feature = "arbitrary")]
    impl<'a> arbitrary::Arbitrary<'a> for MlDsa65Signature {
        fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
            use sov_rollup_interface::crypto::PrivateKey;

            // The key pair is lost; to verify, generate the keys and payload individually.
            let payload_len = u.arbitrary_len::<u8>()?;
            let payload = u.bytes(payload_len)?;
            MlDsa65PrivateKey::arbitrary(u).map(|s| s.sign(payload))
        }
    }
}

/// An ML-DSA-65 public key, stored in its 1952-byte FIPS 204 encoding.
#[derive(PartialEq, Eq, PartialOrd, Ord, Clone, Debug, Hash, JsonSchema)]
pub struct MlDsa65PublicKey {
    #[schemars(with = "&[u8]", length(equal = "PUBLIC_KEY_LENGTH"))]
    bytes: EncodedVerifyingKey<MlDsa65>,
}

impl MlDsa65PublicKey {
    /// Builds a public key from its FIPS 204 encoding.
    pub fn from_bytes(bytes: &[u8; PUBLIC_KEY_LENGTH]) -> Self {
        Self {
            bytes: (*bytes).into(),
        }
    }

    /// Returns the FIPS 204 encoding of the public key.
    pub fn bytes(&self) -> &[u8] {
        self.bytes.as_slice()
    }

    fn try_from_slice(value: &[u8]) -> anyhow::Result<Self> {
        let bytes: &[u8; PUBLIC_KEY_LENGTH] = value.try_into().map_err(|_| {
            anyhow::anyhow!(
                "Invalid ML-DSA-65 public key size: expected {PUBLIC_KEY_LENGTH} bytes, got {}",
                value.len()
            )
        })?;
        Ok(Self::from_bytes(bytes))
    }
}

impl TryFrom<Vec<u8>> for MlDsa65PublicKey {
    type Error = anyhow::Error;

    fn try_from(value: Vec<u8>) -> Result<Self, Self::Error> {
        Self::try_from_slice(&value)
    }
}

impl AsRef<[u8]> for MlDsa65PublicKey {
    fn as_ref(&self) -> &[u8] {
        self.bytes()
    }
}

impl sov_rollup_interface::crypto::PublicKey for MlDsa65PublicKey {
    fn credential_id(&self) -> CredentialId {
        // The key is larger than a credential id, so it is hashed.
        let hash: [u8; 32] = sha2::Sha256::digest(self.bytes()).into();
        CredentialId(HexString(hash))
    }
}

impl OverrideSchema for MlDsa65PublicKey {
    type Output = [u8; PUBLIC_KEY_LENGTH];
}

impl BorshSerialize for MlDsa65PublicKey {
    fn serialize<W: std::io::Write>(&self, writer: &mut W) -> std::io::Result<()> {
        writer.write_all(self.bytes())
    }
}

impl BorshDeserialize for MlDsa65PublicKey {
    fn deserialize_reader<R: std::io::Read>(reader: &mut R) -> std::io::Result<Self> {
        let mut bytes = [0; PUBLIC_KEY_LENGTH];
        reader.read_exact(&mut bytes)?;
        Ok(Self::from_bytes(&bytes))
    }
}

/// Lowercase hex, no prefix. `PublicKeyHex` is not used because its `SafeString` holds at most
/// 128 characters, and an encoded key is 3904.
impl serde::Serialize for MlDsa65PublicKey {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_bytes(self.bytes(), serializer)
    }
}

impl<'de> serde::Deserialize<'de> for MlDsa65PublicKey {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let bytes = deserialize_bytes(deserializer)?;
        Self::try_from_slice(&bytes).map_err(serde::de::Error::custom)
    }
}

/// Parses lowercase or uppercase hex, with or without a `0x` prefix.
impl FromStr for MlDsa65PublicKey {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_from_slice(&decode_hex(s)?)
    }
}

/// An ML-DSA-65 signature, stored in its 3309-byte FIPS 204 encoding.
#[derive(PartialEq, Eq, Clone, Debug, JsonSchema)]
pub struct MlDsa65Signature {
    #[schemars(with = "&[u8]", length(equal = "SIGNATURE_LENGTH"))]
    bytes: EncodedSignature<MlDsa65>,
}

impl MlDsa65Signature {
    fn from_bytes(bytes: &[u8; SIGNATURE_LENGTH]) -> Self {
        Self {
            bytes: (*bytes).into(),
        }
    }
}

impl TryFrom<&[u8]> for MlDsa65Signature {
    type Error = anyhow::Error;

    fn try_from(value: &[u8]) -> Result<Self, Self::Error> {
        let bytes: &[u8; SIGNATURE_LENGTH] = value.try_into().map_err(|_| {
            anyhow::anyhow!(
                "Invalid ML-DSA-65 signature size: expected {SIGNATURE_LENGTH} bytes, got {}",
                value.len()
            )
        })?;
        Ok(Self::from_bytes(bytes))
    }
}

impl TryFrom<Vec<u8>> for MlDsa65Signature {
    type Error = anyhow::Error;

    fn try_from(value: Vec<u8>) -> Result<Self, Self::Error> {
        Self::try_from(value.as_slice())
    }
}

impl AsRef<[u8]> for MlDsa65Signature {
    fn as_ref(&self) -> &[u8] {
        self.bytes.as_slice()
    }
}

impl OverrideSchema for MlDsa65Signature {
    type Output = [u8; SIGNATURE_LENGTH];
}

impl BorshSerialize for MlDsa65Signature {
    fn serialize<W: std::io::Write>(&self, writer: &mut W) -> std::io::Result<()> {
        writer.write_all(self.as_ref())
    }
}

impl BorshDeserialize for MlDsa65Signature {
    fn deserialize_reader<R: std::io::Read>(reader: &mut R) -> std::io::Result<Self> {
        let mut bytes = [0; SIGNATURE_LENGTH];
        reader.read_exact(&mut bytes)?;
        Ok(Self::from_bytes(&bytes))
    }
}

impl serde::Serialize for MlDsa65Signature {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_bytes(self.as_ref(), serializer)
    }
}

impl<'de> serde::Deserialize<'de> for MlDsa65Signature {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let bytes = deserialize_bytes(deserializer)?;
        Self::try_from(bytes.as_slice()).map_err(serde::de::Error::custom)
    }
}

/// Parses lowercase or uppercase hex, with or without a `0x` prefix.
impl FromStr for MlDsa65Signature {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_from(decode_hex(s)?.as_slice())
    }
}

impl sov_rollup_interface::crypto::Signature for MlDsa65Signature {
    type PublicKey = MlDsa65PublicKey;

    fn verify(&self, pub_key: &Self::PublicKey, msg: &[u8]) -> Result<(), SigVerificationError> {
        let sig = ml_dsa::Signature::<MlDsa65>::decode(&self.bytes).ok_or_else(|| {
            SigVerificationError {
                error: "Malformed ML-DSA-65 signature".to_string(),
            }
        })?;
        let vk = ml_dsa::VerifyingKey::<MlDsa65>::decode(&pub_key.bytes);
        if vk.verify_with_context(msg, SIGNING_CONTEXT, &sig) {
            Ok(())
        } else {
            Err(SigVerificationError {
                error: "ML-DSA-65 signature verification failed".to_string(),
            })
        }
    }
}

/// Hex string for human-readable formats, raw bytes otherwise.
fn serialize_bytes<S: serde::Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    if serializer.is_human_readable() {
        serializer.serialize_str(&hex::encode(bytes))
    } else {
        serializer.serialize_bytes(bytes)
    }
}

fn deserialize_bytes<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<u8>, D::Error> {
    if deserializer.is_human_readable() {
        let s: std::borrow::Cow<'de, str> = serde::Deserialize::deserialize(deserializer)?;
        decode_hex(&s).map_err(serde::de::Error::custom)
    } else {
        serde::Deserialize::deserialize(deserializer)
    }
}

fn decode_hex(s: &str) -> anyhow::Result<Vec<u8>> {
    Ok(hex::decode(s.strip_prefix("0x").unwrap_or(s))?)
}

#[cfg(test)]
mod tests {
    use sov_rollup_interface::crypto::{PrivateKey, PublicKey, Signature};

    use super::private_key::MlDsa65PrivateKey;
    use super::*;

    const SEED: [u8; 32] = [
        0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd,
        0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54, 0x32, 0x10, 0x0f, 0x1e, 0x2d, 0x3c, 0x4b, 0x5a,
        0x69, 0x78,
    ];

    fn key() -> MlDsa65PrivateKey {
        MlDsa65PrivateKey::from_seed(SEED)
    }

    #[test]
    fn test_sign_verify_roundtrip() {
        let key = key();
        let sig = key.sign(b"message");

        sig.verify(&key.pub_key(), b"message").unwrap();
    }

    #[test]
    fn test_verify_rejects_wrong_message() {
        let key = key();
        let sig = key.sign(b"message");

        assert!(sig.verify(&key.pub_key(), b"other message").is_err());
    }

    #[test]
    fn test_verify_rejects_other_key() {
        let sig = key().sign(b"message");
        let other = MlDsa65PrivateKey::from_seed([0x42; 32]).pub_key();

        assert!(sig.verify(&other, b"message").is_err());
    }

    #[test]
    fn test_verify_rejects_tampered_signature() {
        let key = key();
        let mut bytes = key.sign(b"message").as_ref().to_vec();
        bytes[0] ^= 0x01;
        let sig = MlDsa65Signature::try_from(bytes).unwrap();

        assert!(sig.verify(&key.pub_key(), b"message").is_err());
    }

    #[test]
    fn test_signing_is_deterministic() {
        assert_eq!(key().sign(b"message"), key().sign(b"message"));
    }

    #[test]
    fn test_signature_matches_plain_ml_dsa_with_empty_context() {
        let ml_key = ml_dsa::ExpandedSigningKey::<MlDsa65>::from_seed(&SEED.into());
        let ml_sig = ml_key.sign_deterministic(b"message", b"").unwrap();

        assert_eq!(
            key().sign(b"message").as_ref(),
            ml_sig.encode().as_slice(),
            "External signers must reproduce this: deterministic ML-DSA-65, empty context"
        );
    }

    #[test]
    fn test_pub_key_matches_plain_ml_dsa_encoding() {
        let ml_key = ml_dsa::ExpandedSigningKey::<MlDsa65>::from_seed(&SEED.into());

        assert_eq!(
            key().pub_key().bytes(),
            ml_key.verifying_key().encode().as_slice()
        );
    }

    #[test]
    fn test_credential_id_is_sha256_of_pub_key() {
        let pub_key = key().pub_key();
        let expected: [u8; 32] = sha2::Sha256::digest(pub_key.bytes()).into();

        assert_eq!(pub_key.credential_id(), CredentialId(HexString(expected)));
    }

    #[test]
    fn test_pub_key_borsh_roundtrip() {
        let pub_key = key().pub_key();
        let bytes = borsh::to_vec(&pub_key).unwrap();

        assert_eq!(bytes.len(), PUBLIC_KEY_LENGTH);
        assert_eq!(MlDsa65PublicKey::try_from_slice(&bytes).unwrap(), pub_key);
    }

    #[test]
    fn test_signature_borsh_roundtrip() {
        let sig = key().sign(b"message");
        let bytes = borsh::to_vec(&sig).unwrap();

        assert_eq!(bytes.len(), SIGNATURE_LENGTH);
        assert_eq!(
            <MlDsa65Signature as BorshDeserialize>::try_from_slice(&bytes).unwrap(),
            sig
        );
    }

    #[test]
    fn test_pub_key_json_roundtrip() {
        let pub_key = key().pub_key();
        let json = serde_json::to_string(&pub_key).unwrap();

        assert_eq!(json, format!("\"{}\"", hex::encode(pub_key.bytes())));
        assert_eq!(
            serde_json::from_str::<MlDsa65PublicKey>(&json).unwrap(),
            pub_key
        );
    }

    #[test]
    fn test_signature_json_roundtrip() {
        let sig = key().sign(b"message");
        let json = serde_json::to_string(&sig).unwrap();

        assert_eq!(
            serde_json::from_str::<MlDsa65Signature>(&json).unwrap(),
            sig
        );
    }

    #[test]
    fn test_pub_key_from_str_accepts_prefixed_hex() {
        let pub_key = key().pub_key();
        let hex = format!("0x{}", hex::encode(pub_key.bytes()));

        assert_eq!(MlDsa65PublicKey::from_str(&hex).unwrap(), pub_key);
    }

    #[test]
    fn test_signature_from_str_roundtrip() {
        let sig = key().sign(b"message");

        assert_eq!(
            MlDsa65Signature::from_str(&hex::encode(sig.as_ref())).unwrap(),
            sig
        );
    }

    #[test]
    fn test_private_key_json_layout() {
        let json = serde_json::to_value(key()).unwrap();

        assert_eq!(json, serde_json::json!({ "seed": SEED }));
    }

    #[test]
    fn test_private_key_json_roundtrip() {
        let key = MlDsa65PrivateKey::generate();
        let json = serde_json::to_vec(&key).unwrap();
        let output = serde_json::from_slice::<MlDsa65PrivateKey>(&json).unwrap();

        assert_eq!(output.pub_key(), key.pub_key());
    }

    #[test]
    fn test_private_key_bincode_roundtrip() {
        let key = MlDsa65PrivateKey::generate();
        let bytes = bincode::serialize(&key).unwrap();
        let output = bincode::deserialize::<MlDsa65PrivateKey>(&bytes).unwrap();

        assert_eq!(output.pub_key(), key.pub_key());
    }
}
