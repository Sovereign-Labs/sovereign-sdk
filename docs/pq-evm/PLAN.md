# Prototype: PQ EVM txs (leanSPHINCS + EIP-8141 frame subset + EIP-8288 aggregation)

## Context
Prototype Ethereum's post-quantum tx roadmap for the Sovereign SDK EVM, new chains only (no ECDSA freezing/rescue). User decisions:
- **Tx model:** EIP-8141 subset — type `0x06` frame tx with one EIP-8288 `DEP_VERIFY` frame (mode 5, leanSPHINCS triple) + one SENDER frame; validation natively in Rust, no new revm opcodes.
- **Aggregation:** real leanVM STARK; sequencer strips 7,740-byte signatures from DA batches and attaches one proof; nodes verify once per batch. Swappable trait.
- **Key rotation:** account's current PQ key lives in state.
- **Batch context:** explicit argument on `TransactionAuthenticator::authenticate` (no thread-local).
- **Faithful 0x06:** stored, hashed, rooted and served over RPC as real type-0x06 txs.
- **Native-only** (mock prover, `SKIP_GUEST_BUILD=1`); test runtime only (demo-rollup untouched). ECDSA path behaviour and stored bytes unchanged.
- PR-size limits waived; few e2e tests.

Specs are Drafts in flux (EIP-8141, EIP-8288; leanSPHINCS params "not definitive"); we match shape only.

**Scope note:** although user-facing scope is EVM-only, batch-level aggregation requires touching generic SDK code (`TransactionAuthenticator` signature + all 5 impls, `IncrementalBatch`, `apply_batch`, preferred blob sender). Rough size: ~1.5–2k non-test LOC (new crate ~600–800, sov-evm faithful 0x06 ~700–850, SDK plumbing ~100).

## Core idea: state-root parity between live sequencing and DA replay
The preferred sequencer soft-confirms txs (signature inline, "wrapper") before the batch proof exists; full nodes replay DA batches with stripped ("bare") PQ txs + a leading proof carrier. Everything touching state is derived from the **bare body**: stored tx bytes, tx hash, metered key read, fixed gas (3,000 EVM-gas × triples). Only the stateless "claim proven?" check differs: wrapper → `lean_sphincs::verify`; bare → membership in the batch context's verified-claim set (filled only after the STARK verifies).

**Invariant: every gas charge/state access on the PQ path is computed from the bare body only.** Verified: the only tx-length auth charge is the standard path's `charge_gas_for_signature(serialized_tx.len())` (`sov-modules-api/.../authentication.rs:414`); blob per-byte deserialization charge (`sov-blob-storage/src/capabilities.rs:1076`) applies only to non-preferred blobs, which have no live/replay split; cache warm-up runs only on the live async path (`sov-sequencer/src/preferred/async_batch.rs:80`).

## Step 0: dependency spike (before anything else)
Git deps pinned to leanVM rev `f26be5b12a353776deca4bd44c5834c9bc773691` (EIP-8141's pin): `lean_sphincs` (`default-features=false`, `std` under `native`; no_std verify), `aggregation` (native; `AggregateProof::{from_bytes, verify}`), `lean_vm` (native; `aggregate`). Not `lean-pq` bindings (pull `experimental_tiers`, custom rustc script). Spike: stub crate `cargo check` with/without `native` on our toolchain (leanVM is edition 2024); measure `unified_guest()` first-use cost; rayon/allocator conflicts; prover memory (2.7–5 GiB) vs CI. Also capture **golden BCS bytes** of a fixed 1559 `PendingTransaction`/`TxSignedAndRecovered`/receipts from current code before any type change. **If the spike fails, stop and report — no mock aggregation.**

## Part 1 — sov-evm: faithful 0x06 storage, execution, RPC

### `sov-evm/src/evm/frame_tx.rs` (new, non-native)
- `FRAME_TX_TYPE_ID = 0x06`; `TxFrame { chain_id, nonce_keys, nonce, sender, frames: Vec<Frame>, fees, blob_hashes }`, `Frame { mode, flags, target: TxKind, limits {exec, state}, value, data }` (alloy-rlp derives).
- `FrameTxBare { raw: Bytes /* 0x06 ‖ rlp(payload) verbatim */, hash: B256, tx: TxFrame }`; strict `decode_bare` (type byte, `decode_exact`, re-encode == raw); `encode_2718` writes `raw`; `hash = keccak256(raw)`; `sender_frame()`.
- Structure only; PQ shape rules live in the authenticator.

### Storage envelope (`primitive_types.rs`) — byte-compatible
- `enum EvmTxEnvelope { Eth(TransactionSigned), Frame(FrameTxBare) }`; `TxSignedAndRecovered.signed_transaction: EvmTxEnvelope` via a custom bincode-compat adapter mirroring alloy's `{signature, typed-enum}` struct with the 5 existing variants in order and **`Frame(Bytes)` appended at index 5** (constant zero signature for Frame, enforced on read). ECDSA bytes identical ⇒ no state break (per-byte storage gas on provable `pending_transactions`).
- Inherent methods on `EvmTxEnvelope` (`hash`, `ty`, `nonce`, `gas_limit` (= SENDER exec limit for Frame), `kind`, `value`, `input`, fees, `effective_gas_price`) + `Typed2718`, `Encodable2718`, `alloy_rlp::Encodable` so most call sites are unchanged. `seal_with_size`/`calculate_rlp_size` take `Vec<EvmTxEnvelope>`.
- `eth_receipt.rs`: `tx_type: TxType` → `u8` (serialized as `U8`, byte-identical; accepts 0–4, 6).

### Execution
- `conversions.rs`: `decode_evm_tx_envelope` (0x06 → `FrameTxBare`, else today's path); `create_tx_env(&EvmTxEnvelope, …)` — Frame takes kind/value/input from SENDER frame, revm `tx_type` stays Eip1559 internally.
- `call.rs`: `execute_call` uses the new decoder; `fetch_state` adds Frame-only check `tx.sender == signer`; `create_receipt` uses `ty()`. `CallMessage`/`RlpEvmTransaction` unchanged (0x06 bare bytes flow through) ⇒ no chain-hash/schema change.
- `hooks.rs:103`: roots over `EvmTxEnvelope::encode_2718` (raw bare bytes for Frame).
- ECDSA authenticator ingress stays 1559-only (`decode_evm_tx`); 0x06 enters only via `PqEvmAuthenticator`. Update sov-evm `AGENTS.md` invariant 6.

### RPC
- `EvmRpcTransaction = alloy_rpc_types::Transaction<alloy_network::AnyTxEnvelope>` (untagged ⇒ ECDSA JSON unchanged; Frame → `Unknown{ty: 0x06, fields: chainId, nonce, sender, nonceKeys, frames[...], fees, + SENDER projections to/value/input/gas}`). `EvmRpcBlock = Block<EvmRpcTransaction>`. Receipts: untagged `EvmReceiptEnvelope { Eth(ReceiptEnvelope), Other(AnyReceiptEnvelope) }`.
- Files: `helpers.rs`, `rpc/receipt_builder.rs`, `rpc/block_resolution.rs`, `rpc/handlers.rs`, `lib.rs` exports, sov-evm `Cargo.toml` (`alloy-network` 1.8.3, `default-features=false`, optional under `native`; already in lockfile), `sov-ethereum/src/handlers/mod.rs` receipt type; fix `sov-evm/tests/integration/transactions.rs:330`.

## Part 2 — explicit batch context + aggregation hooks (generic SDK)
1. `sov-modules-api/.../authentication.rs` (`TransactionAuthenticator`):
   - `type BatchContext: Default;` (each impl declares; `()` for existing ones)
   - `fn begin_batch(_txs: &[FullyBakedTx]) -> (usize, Self::BatchContext) { (0, Default::default()) }`
   - `authenticate(tx, batch_ctx: &Self::BatchContext, state)`
   - native `fn prepare_batch_for_da(_txs) -> anyhow::Result<Option<Vec<FullyBakedTx>>> { Ok(None) }`
2. `sov-modules-api/src/batch.rs`: `IncrementalBatch::remaining_txs() -> Option<&[FullyBakedTx]> { None }`; `IterableBatchWithId` returns `Some(&batch[offset..])`.
3. `sov-modules-stf-blueprint/.../registered.rs`: in `apply_batch`, **after** the bond-divisor block (~:433-449) and before the tx loop: `begin_batch(remaining_txs)`, skip the returned count (carrier gets no receipt/index; divisor counts it consistently for sequencer-sync and node). Thread `batch_ctx` through `auth_and_process_tx_and_incentivize_sequencer` (:714) → `deserialize_and_authenticate` (:346).
4. `sov-sequencer/src/preferred/async_batch.rs`: `MaybeAsyncBatch::Sync` delegates `remaining_txs` (Async → `None`).
5. Live callers pass `&Default::default()`: `sov-sequencer/src/common.rs:725`, `preferred/mod.rs:424`, `test_stateless.rs:170`, `sov-ethereum/src/handlers/mod.rs:281`.
6. Other impls add `type BatchContext = ()` + unused param: `RollupAuthenticator`, sov-evm `EvmAuthenticator`, `sov-solana-offchain-auth`, `sov-eip712-auth`, `examples/demo-rollup/stf/src/authentication.rs`.
7. `sov-sequencer/src/preferred/preferred_blob_sender.rs` + `initialization.rs`: store `Rt::Auth::prepare_batch_for_da` fn pointer; apply at both `batch_bytes` sites (publish + restart recovery) in `spawn_blocking`; fall back to original if over `max_batch_size_bytes`. Local DB keeps full txs (sequencer replay/replicas unchanged).
8. `sov-evm/src/authenticate.rs`: make `build_authenticated_tx_data`, `extract_evm_authorization_data`, `validate_chain_id` `pub`; `EthereumAuthenticator::add_pq_frame_auth(RawTx) -> Option<Input> { None }`.
9. `sov-ethereum/src/handlers/mod.rs` `precheck_raw_transaction`: `0x06` ⇒ `add_pq_frame_auth` (`None` ⇒ unsupported type), authenticate against snapshot, skip 1559 affordability preflight; returns `keccak(bare)`.

Carrier location: leading entry of `PreferredBatchData.data` (only wire-compatible option: preferred batch blobs are bare borsh `PreferredBatchData`; enum/struct changes would break layout).

## Part 3 — new crate `crates/module-system/sov-pq-frame-tx/`
Features: `native = [sov-modules-api/native, sov-evm/native, lean_sphincs/std, dep:lean_vm, dep:aggregation, ...]`.
- `frame.rs`: wrapper `0x06 ‖ rlp([[payload], 0, [[resolved_triple], [sig]]])` parse/encode; shape validation (exactly DEP_VERIFY: mode 5, empty target, value 0, limits `[3000,0]`, 96-byte triple `scheme=0x10 ‖ data_hash=0 ‖ pk`; then SENDER: mode 2, empty target = CREATE); `to_bare`; address `keccak256(0x10 ‖ pk)[12..]`. `tx_hash = sig_hash = keccak256(bare)` (SDK TxHash, `transaction_hashes` key, RPC hash).
- `proof_system.rs`: `trait DependencyProofSystem { fn verify(proof, canonical_claims: &[Claim]) -> bool; #[native] fn aggregate(&[(Claim, &[u8;7740])]) -> Result<Vec<u8>> }`, `Claim = (pk, msg)`; `LeanVmAggregate` impl; non-native `verify` = `unimplemented!` (aggregated batches unsupported in zk guests; inline-sig txs work).
- `lib.rs` — `PqKeyRegistry<S>` module: `#[state] keys: StateMap<Address, [u8;32]>`, no genesis writes (absent ⇒ key must derive to address); `CallMessage::Rotate { current_key, new_key }` (sender `Address` credential must match stored key, or no entry and address == derive(current_key)). Discriminant in `constants.toml`/`constants.testing.toml`.
- `authenticator.rs` — `PqEvmAuthenticator<S, Rt>`: input `{ Evm=0, Standard=1, PqFrame=2, DependencyProof=3 }` (0/1 byte-identical, delegate to `EvmAuthenticator`); `type BatchContext = BTreeSet<Claim>`.
  - `authenticate(PqFrame)`: decode + shape + chain id → sig_hash/pk/bare → metered `PqKeyRegistry.keys[sender]` read + key check (always) → fixed gas → proven check (wrapper: verify, native cache keyed by `(tx_hash, keccak(sig))`; bare: `batch_ctx.contains`, else `FatalError`) → tx details/authorization (nonce via sov-uniqueness, padded address) → call: SENDER target == `PQ_KEY_REGISTRY_ADDRESS` ⇒ `Rotate`, else `Evm(CallMessage::Call(RlpEvmTransaction{ rlp: bare.raw }))`.
  - `DependencyProof` in tx position ⇒ `FatalError`; `compute_tx_hash` errs.
  - `begin_batch`: if `txs[0]` is a carrier, collect claims from all bare PqFrame txs (sorted, dedup), verify STARK over exactly that set ⇒ ctx = claims or empty; return `(1, ctx)`. Else `(0, empty)`.
  - `prepare_batch_for_da` (native): aggregate wrapper PQ txs, self-verify, return `[carrier] ++ txs` with wrappers → bare; any error ⇒ `None` (publish unstripped). Always aggregate when ≥1 PQ tx.
- `client.rs` (native): `PqSigner::from_seed` → `public_key`, `address`, `build_call`, `build_rotation`, `bare_bytes`, `tx_hash`.

Invalid/missing proof ⇒ empty set ⇒ each bare PQ tx fails auth ⇒ existing skip + sequencer-penalty path.

## Flows
1. Submit: wrapper → `eth_sendRawTransaction` → `PqFrame` → `accept_tx` (sig verified).
2. Live: executed one by one with default (empty) ctx; wrapper verified individually; sov-evm stores bare bytes.
3. Seal: `publish_batch` → `prepare_batch_for_da` → DA blob `[carrier, bare txs…]`.
4. Replay: `apply_batch` → `begin_batch` verifies STARK → skip carrier → per-tx set lookup.
5. Rotation: 0x06 tx signed by current key, SENDER target `PQ_KEY_REGISTRY_ADDRESS`, data = new pk → `Rotate` (works within one aggregated batch).

## Tests
Unit (small, guarding state-break): golden BCS bytes for ECDSA `PendingTransaction`/`TxSignedAndRecovered`/receipts unchanged; Frame round-trip (variant index 5); strict bare decoding.

E2E in new `crates/full-node/sov-ethereum/tests/integration/evm/evm_pq_frame_tx.rs` (custom runtime modeled on `evm_sequencing_data_pruning.rs`: `[evm, paymaster, pq_keys]`, `auth_type: PqEvmAuthenticator`, PQ address funded at genesis):
1. `pq_frame_tx_aggregated_and_resynced_from_da`: 2 PQ txs (transfer + CREATE) + 1 ECDSA tx via raw JSON-RPC. Assert returned hash == `keccak(bare)`; `eth_getTransactionByHash`/receipt/`eth_getBlockByNumber(n, true)` show `type 0x6`, correct hash/from/to/value/input (pending and sealed); `transactionsRoot` recomputed from test-side bytes matches. Force-close batch → DA blob `data[0]` is carrier, PQ entries bare (<7,740 B), ECDSA entry unchanged. Restart from scratch on same DA → PQ sender post-fee balance, receipts, state root and `transactionsRoot` identical.
2. `pq_key_rotation_in_one_aggregated_batch`: rotate A→B + transfer signed by B in one batch (carrier present); afterwards A-signed tx rejected; tx whose `sender` doesn't derive from its key rejected; resync succeeds.
3. STF negative test in `sov-pq-frame-tx/tests/` (TestRunner, real proof): garbage carrier + bare tx ⇒ skipped; bare tx without carrier ⇒ skipped; proof for tx1 with bare tx1+tx2 ⇒ both skipped; wrapper tx without carrier ⇒ applied; carrier in non-leading position ⇒ skipped.

## Verification
- `SKIP_GUEST_BUILD=1 cargo nextest run -p sov-pq-frame-tx`, `-p sov-ethereum evm_pq`, `-p sov-evm`, `-p sov-ethereum`, `-p sov-demo-rollup evm` (ECDSA regression + resync parity).
- `cargo check` new crate with/without `native`; `make lint`.
- `check-for-breaking-changes` skill: expect sov-evm type diffs but no state break and no `demo-rollup-schema.json` change.

## Known limits / follow-ups
- zk guests: aggregated batches panic in non-native builds until leanVM verifier runs in-guest.
- Aggregated blob larger than raw below ~35 PQ txs; no recursion — cap PQ txs per batch; restart recovery re-proves.
- STARK verify (~5 ms) unmetered per batch.
- `eth_estimateGas` for PQ senders is approximate; typed clients (alloy/ethers/viem) can't parse 0x06.
- Spec deviations: one DEP + one SENDER frame only; signed DEP triple; standard receipt payload with type 6; non-normative RPC field names.

## Status (2026-12-09): implemented locally, not committed

Deviations from the approved plan:
- STF negative test lives in `sov-ethereum/tests/integration/evm/evm_pq_frame_tx.rs` (reuses the test runtime), not `sov-pq-frame-tx/tests/`; `-p sov-pq-frame-tx` runs no tests.
- sov-evm's frame-sender check runs in `execute_call` before any state access (not in `fetch_state`), so 0x06 bytes sent through other authenticators fail with no state reads, as undecodable bytes did before.
- `FrameTxBare` has private fields with accessors; `decode_evm_tx_envelope`/`FrameTxError` exported; `alloy-network` workspace dep added; no separate `aggregation` crate dep (`lean_vm` covers it).
- Test 1's DA check compares the ECDSA entry against its borsh-encoded `RlpEvmTransaction` (the existing ECDSA wire form).

Open items:
- 1.97.1 adds ~40 new clippy warnings in untouched crates (CI uses `-D warnings`).
- demo-rollup EVM tests not run (needs `protoc` locally); zepter/machete/dylint not installed.

## Change (2026-12-10): key rotation is an EVM call

Supersedes the `PqKeyRegistry` module above. A rotation dispatched to a separate module consumed a
transaction nonce without bumping the account's EVM nonce, so the receipt of any later CREATE
reported the wrong `contractAddress` (it is derived from the transaction nonce).

- Keys live in a hand-written system contract predeployed at `PQ_KEY_REGISTRY_ADDRESS` (`0x…8288`)
  via `key_registry::genesis_account()`. Calldata is the new 32-byte key; the contract stores it at
  slot `uint256(caller)` and reverts on value, `origin != caller`, wrong length or a zero key.
- The authenticator reads that slot (metered EVM storage read); an empty slot means the key the
  address is derived from. Every frame transaction, rotations included, executes in the EVM, so
  rotations bump the EVM nonce, get receipts and are visible over RPC.
- A precompile was rejected: sov-evm precompiles do not see the immediate caller and their state
  writes bypass revm's revert journal.
- Removed: `PqKeyRegistry` module, `PqKeyRegistryRuntime`, its discriminant in `constants*.toml`,
  and the rotation-specific frame shape rule.
- Consequence: an ECDSA account can also register a leanSPHINCS key by calling the contract
  directly; both keys then authorize it.
- A rotation that reverts is refused by the sequencer, like any reverting transaction.
