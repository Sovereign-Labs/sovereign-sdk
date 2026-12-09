# `sov-mock-zkvm-mldsa`

Mock implementation of zkVM for testing purposes, paired with a post-quantum
[`CryptoSpec`](https://docs.rs/sov-rollup-interface): ML-DSA-65 signatures (FIPS 204), implemented
by the RustCrypto [`ml-dsa`](https://crates.io/crates/ml-dsa) crate.

The mock zkVM itself is a copy of `sov-mock-zkvm`; only the crypto spec differs.
