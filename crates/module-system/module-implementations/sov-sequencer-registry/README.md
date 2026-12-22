# `sov-sequencer-registry` module

The `sov-sequencer-registry` module manages sequencer registration, stake, slashing, and DA address rotation.

## DA address rotation

`UpdateDaAddress { old_da_address, new_da_address }` rotates a sequencer's DA address without unstaking. Rotation is authorized by the rollup key (`context.sender()`), so a sequencer whose DA signing key is compromised (but whose rollup key is safe) can recover without going through withdrawal.

Balance, balance state, and the preferred-sequencer pointer are preserved. The old DA address is retired: escrow refunds addressed to it go to the sequencer's current DA address, and it cannot be registered or rotated to until the sequencer withdraws or is slashed, and in any case not before `DEFERRED_SLOTS_COUNT` slots after the rotation, once blobs it posted earlier are settled.

## Activating DA address rotation

`UpdateDaAddress` is accepted from rollup execution height `SEQUENCER_DA_ROTATION_ACTIVATION_HEIGHT` onward. Below it, every registry call keeps its previous state and gas behaviour, so historical replay is unchanged, as long as no blob below that height carries an `UpdateDaAddress` transaction: the previous binary fails to decode it, while this one decodes and reverts it, and the gas used differs. Fresh chains set it to `0`. Existing chains pick a future height and ship it as a hard fork: every node and verifier must run the new binary before that height is reached. Before shipping, resync the chain from genesis with the new binary and compare state roots with the running nodes: that is the check that replay below the activation height is unchanged.

The new call message changes the chain hash. An existing chain must add a `CHAIN_HASH_OVERRIDES` entry (see `constants.toml`) with its previous chain hash for the heights executed before the upgrade, otherwise transactions signed against the old hash are rejected.

Each registration is tracked by a registration ID that follows it across rotations. Registrations made before activation get one lazily, on their first `UpdateDaAddress`. Every registration stays rotatable, including several DA addresses registered by one rollup address.

## Recovery procedure

1. Sign and submit `UpdateDaAddress` from the rollup key. It can be included in any sequencer's batch, so a lost DA key does not block it. If a sequencer rotates its own address inside its own batch, the move lands at the end of that rollup block. When the preferred sequencer rotates, preferred blobs it posted ahead of sequence from the old address and that are still stored are dropped.
2. Once the tx lands, restart the sequencer binary with the new DA signing keys. Blobs signed with the old key after the rotation lands are dropped as `NotRegistered`. A preferred sequencer node that sequences the rotation itself rejects further transactions, reports not ready on `/sequencer/ready` and drops proofs and attestations submitted to it, but keeps running and publishing its pending batches, so the rotation lands; restarting it with the new key before that fails with a DA address mismatch. Restart it before the chain is `max_number_of_transitions_in_db` slots past the last proof that landed, otherwise the inputs of the dropped proofs are pruned. For the preferred sequencer, stop the node before the rotation lands (or submit the rotation through another sequencer with the preferred node stopped): blobs it posts with the old key afterwards still consume local sequence numbers, and the chain waits for the missing numbers until the node's recovery republishes them (`RecoveryStrategy::TryToSave`) or the node exits (`RecoveryStrategy::None`), stalling soft confirmations for up to `DEFERRED_SLOTS_COUNT` slots.
3. If the sequencer uses `sov-paymaster`, update the payer: paymaster state is keyed by DA address and is not rotated, so sponsorship stops until the payer sends `UpdatePolicy` replacing the old DA address with the new one (followed by `SetPayerForSequencer` in one of the sequencer's batches, unless the update itself was included in a batch from the new DA address).

## Security notes

- The rollup key alone authorizes a rotation, including moving the preferred sequencer to a new DA address. Keep it colder than the DA signing key.
- `new_da_address` is not proven to be controlled by the caller, and a retired address stays unregistrable while the registration that left it is active. A registered sequencer can therefore reserve DA addresses by rotating through them, and can never rotate back to one of its own earlier addresses. Retired addresses stay reserved because `sov-paymaster` state is keyed by DA address (see below).

## Preferred sequencer node

When a preferred sequencer rotates its own DA address, the rotation takes effect at the end of the rollup block. Proofs and attestations submitted before the block closes can still be signed with the old DA key. After the block closes, the node rejects further transactions, reports not ready on `/sequencer/ready`, and drops new proofs and attestations. It keeps running and publishing its pending batches.

Once the rotation has landed on DA, restart the node with the new DA signing key. Restarting with the new key earlier fails with a DA address mismatch, because the registry still holds the old address. Do not leave it running for long. The node's prover treats the dropped proofs as submitted, so once the chain is `max_number_of_transitions_in_db` slots past the last proof that landed, their inputs are pruned and a zk prover can no longer extend that proof.

## Paymaster state is not rotated

`sov-paymaster` keys its sequencer-to-payer mapping and each payer's `authorized_sequencers` list by DA address, and `UpdateDaAddress` does not touch either. After a rotation the sequencer's batches are no longer sponsored until the payer (or one of its authorized updaters) sends `UpdatePolicy` replacing the old DA address with the new one. If that transaction is not included in a batch produced by the new DA address, the sequencer must also include `SetPayerForSequencer` in one of its batches.
