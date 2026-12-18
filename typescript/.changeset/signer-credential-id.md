---
"@sovereign-sdk/signers": minor
"@sovereign-sdk/web3": patch
---

`Signer` gains an optional `credentialId()` method returning the 32-byte credential id the rollup derives from the signer's public key. `StandardRollup.simulate` sends it as the `sender` when present and falls back to the public key otherwise, so Ed25519 signers are unaffected. Signers for schemes that hash their public key into a credential id (such as ML-DSA, where it is the SHA-256 of the encoded key) must implement it for simulation to work.
