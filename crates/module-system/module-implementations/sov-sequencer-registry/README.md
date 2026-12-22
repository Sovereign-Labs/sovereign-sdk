# `sov-sequencer-registry` module

The `sov-sequencer-registry` module manages sequencer registration, stake, slashing, and DA address rotation.

## Activating DA address rotation

`UpdateDaAddress` is accepted from rollup execution height `SEQUENCER_DA_ROTATION_ACTIVATION_HEIGHT` onward. Below it, every registry call keeps its previous state and gas behaviour, so historical replay is unchanged. Fresh chains set it to `0`. Existing chains pick a future height and ship it as a hard fork: every node and verifier must run the new binary before that height is reached.

The new call message changes the chain hash. An existing chain must add a `CHAIN_HASH_OVERRIDES` entry (see `constants.toml`) with its previous chain hash for the heights executed before the upgrade, otherwise transactions signed against the old hash are rejected.

Each registration is tracked by a registration ID that follows it across rotations. Registrations made before activation get one lazily, on their first `UpdateDaAddress`. Every registration stays rotatable, including several DA addresses registered by one rollup address.

## Security notes

- The rollup key alone authorizes a rotation, including moving the preferred sequencer to a new DA address. Keep it colder than the DA signing key.
- `new_da_address` is not proven to be controlled by the caller, and a retired address stays unregistrable while the registration that left it is active. A registered sequencer can therefore reserve DA addresses by rotating through them, and can never rotate back to one of its own earlier addresses. Retired addresses stay reserved because `sov-paymaster` state is keyed by DA address (see below).

## Preferred sequencer node

When a preferred sequencer rotates its own DA address, the rotation takes effect at the end of the rollup block. Proofs and attestations submitted before the block closes can still be signed with the old DA key. After the block closes, the node rejects further transactions, reports not ready on `/sequencer/ready`, and drops new proofs and attestations. It keeps running and publishing its pending batches.

Once the rotation has landed on DA, restart the node with the new DA signing key. Restarting with the new key earlier fails with a DA address mismatch, because the registry still holds the old address. Do not leave it running for long. The node's prover treats the dropped proofs as submitted, so once the chain is `max_number_of_transitions_in_db` slots past the last proof that landed, their inputs are pruned and a zk prover can no longer extend that proof.

## Paymaster state is not rotated

`sov-paymaster` keys its sequencer-to-payer mapping and each payer's `authorized_sequencers` list by DA address, and `UpdateDaAddress` does not touch either. After a rotation the sequencer's batches are no longer sponsored until the payer (or one of its authorized updaters) sends `UpdatePolicy` replacing the old DA address with the new one. If that transaction is not included in a batch produced by the new DA address, the sequencer must also include `SetPayerForSequencer` in one of its batches.
