use sov_bank::IntoPayable;
use sov_mock_da::{MockAddress, MockBlob, MockBlockHeader};
use sov_modules_api::capabilities::TransactionAuthenticator;
use sov_modules_api::macros::config_value;
use sov_modules_api::prelude::serde_json;
use sov_modules_api::{
    Amount, EncodeCall, ExecutionContext, ModuleInfo, Runtime, StateTransitionFunction, TxEffect,
    VersionReader,
};
use sov_test_utils::runtime::genesis::optimistic::HighLevelOptimisticGenesisConfig;
use sov_test_utils::runtime::{SequencerRegistry as RuntimeRegistry, TestRunner};
use sov_test_utils::storage::ForklessStorageManager;
use sov_test_utils::{
    default_test_tx_details, generate_optimistic_runtime, get_gas_used, AsUser, BatchType,
    TestSequencer, TestSpec, TestStfBlueprint, TestUser, TransactionType,
};

use crate::SequencerRegistry;

type S = TestSpec;
generate_optimistic_runtime!(ActivationRuntime <=);
type RT = ActivationRuntime<S>;
type Message = sov_sequencer_registry::CallMessage<S>;

const BOND: Amount = Amount::new(100_000_000_000);
const HEIGHT_OVERRIDE: &str = "SOV_TEST_CONST_OVERRIDE_SEQUENCER_DA_ROTATION_ACTIVATION_HEIGHT";

fn setup(height: u64) -> (TestSequencer<S>, TestUser<S>, TestRunner<RT, S>) {
    let (preferred, [user], runner) = setup_with_users(height);
    (preferred, user, runner)
}

fn setup_with_users<const N: usize>(
    height: u64,
) -> (TestSequencer<S>, [TestUser<S>; N], TestRunner<RT, S>) {
    std::env::set_var(HEIGHT_OVERRIDE, height.to_string());
    let config = HighLevelOptimisticGenesisConfig::generate().add_accounts_with_default_balance(N);
    let preferred = config.initial_sequencer.clone();
    let users = config.additional_accounts().to_vec().try_into().unwrap();
    let genesis = GenesisConfig::from_minimal_config(config.into());
    let runner = TestRunner::new_with_genesis(genesis.into_genesis_params(), RT::default());
    (preferred, users, runner)
}

fn execute(runner: &mut TestRunner<RT, S>, user: &impl AsUser<S>, message: Message) -> TxEffect<S> {
    let (receipt, _) = runner.execute(user.create_plain_message::<RT, RuntimeRegistry<S>>(message));
    receipt.last_tx_receipt().receipt.clone()
}

fn register(runner: &mut TestRunner<RT, S>, user: &impl AsUser<S>, da_address: MockAddress) {
    assert!(execute(
        runner,
        user,
        Message::Register {
            da_address,
            amount: BOND
        }
    )
    .is_successful());
}

#[test]
fn registration_before_activation_is_tracked_on_first_rotation() {
    let (_, user, mut runner) = setup(3);
    let da = MockAddress::new([11; 32]);
    let rotated = MockAddress::new([12; 32]);
    let reg = SequencerRegistry::<S>::default();
    register(&mut runner, &user, da);
    runner.advance_slots(1);
    runner.query_visible_state(|state| {
        assert_eq!(state.rollup_height_to_access().get(), 2);
        assert_eq!(reg.registration_id_counter.get(state).unwrap(), None);
        assert_eq!(
            reg.registration_id_by_da_address.get(&da, state).unwrap(),
            None
        );
    });

    assert!(execute(
        &mut runner,
        &user,
        Message::UpdateDaAddress {
            old_da_address: da,
            new_da_address: rotated
        }
    )
    .is_successful());

    runner.query_visible_state(|state| {
        assert_eq!(state.rollup_height_to_access().get(), 3);
        assert_eq!(reg.registration_id_counter.get(state).unwrap(), Some(1));
        assert_eq!(
            reg.registration_id_by_da_address
                .get(&rotated, state)
                .unwrap(),
            Some(1)
        );
        assert_eq!(
            reg.current_da_address_by_registration
                .get(&1, state)
                .unwrap(),
            Some(rotated)
        );
        assert_eq!(
            reg.known_sequencers
                .get(&rotated, state)
                .unwrap()
                .map(|known| known.address),
            Some(user.address())
        );
        assert_eq!(
            reg.retired_da_addresses
                .get(&da, state)
                .unwrap()
                .map(|retired| retired.registration_id),
            Some(1)
        );
    });
}

/// The registry cannot tell that an owner already has a registration from before activation, so
/// the owner can register another DA address after activation. Both registrations must stay
/// rotatable.
#[test]
fn registration_before_activation_stays_rotatable_after_owner_registers_again() {
    let (_, user, mut runner) = setup(3);
    let legacy = MockAddress::new([11; 32]);
    let registered_after_activation = MockAddress::new([12; 32]);
    let rotated = MockAddress::new([13; 32]);
    register(&mut runner, &user, legacy);
    runner.advance_slots(1);
    register(&mut runner, &user, registered_after_activation);

    assert!(execute(
        &mut runner,
        &user,
        Message::UpdateDaAddress {
            old_da_address: legacy,
            new_da_address: rotated
        }
    )
    .is_successful());

    runner.query_visible_state(|state| {
        let reg = SequencerRegistry::<S>::default();
        let owner_of = |da: &MockAddress, state: &mut _| {
            reg.known_sequencers
                .get(da, state)
                .unwrap()
                .map(|known| known.address)
        };
        assert_eq!(owner_of(&legacy, state), None);
        assert_eq!(owner_of(&rotated, state), Some(user.address()));
        assert_eq!(
            owner_of(&registered_after_activation, state),
            Some(user.address())
        );
    });
}

#[test]
fn rotation_is_rejected_before_activation_and_accepted_at_activation() {
    let (preferred, _, mut runner) = setup(2);
    let new_da = MockAddress::new([12; 32]);
    let reg = SequencerRegistry::<S>::default();
    let message = Message::UpdateDaAddress {
        old_da_address: preferred.da_address,
        new_da_address: new_da,
    };
    let TxEffect::Reverted(reverted) = execute(&mut runner, &preferred, message.clone()) else {
        panic!("Rotation must revert before activation");
    };
    assert_eq!(
        reverted.reason.to_string(),
        "Custom error: Sequencer DA rotation has not been activated"
    );
    runner.query_visible_state(|state| {
        assert_eq!(state.rollup_height_to_access().get(), 1);
        assert_eq!(reg.pending_da_address_updates.get(state).unwrap(), None);
        assert!(reg
            .known_sequencers
            .get(&preferred.da_address, state)
            .unwrap()
            .is_some());
    });
    assert!(execute(&mut runner, &preferred, message).is_successful());
    runner.query_visible_state(|state| {
        assert_eq!(state.rollup_height_to_access().get(), 2);
        assert_eq!(
            reg.get_preferred_sequencer(state).unwrap(),
            Some((new_da, preferred.user_info.address()))
        );
        assert!(reg
            .known_sequencers
            .get(&preferred.da_address, state)
            .unwrap()
            .is_none());
        assert_eq!(reg.pending_da_address_updates.get(state).unwrap(), None);
    });
}

#[test]
fn genesis_activation_tracks_initial_sequencer() {
    let (preferred, _, runner) = setup(0);
    runner.query_visible_state(|state| {
        let reg = SequencerRegistry::<S>::default();
        assert_eq!(reg.registration_id_counter.get(state).unwrap(), Some(1));
        assert_eq!(
            reg.registration_id_by_da_address
                .get(&preferred.da_address, state)
                .unwrap(),
            Some(1)
        );
    });
}

#[test]
fn registration_id_is_not_reused_after_slashing() {
    let (_, user, mut runner) = setup(0);
    let da = MockAddress::new([11; 32]);
    register(&mut runner, &user, da);
    let reg = SequencerRegistry::<S>::default();
    let previous_id = runner.query_visible_state(|state| {
        reg.registration_id_by_da_address
            .get(&da, state)
            .unwrap()
            .unwrap()
    });
    runner.__apply_to_state(|state| {
        let mut reg = SequencerRegistry::<S>::default();
        reg.slash_sequencer(&da, state);
        assert_eq!(
            reg.registration_id_counter.get(state).unwrap(),
            Some(previous_id)
        );
    });
    register(&mut runner, &user, da);
    runner.query_visible_state(|state| {
        assert_eq!(
            reg.registration_id_by_da_address.get(&da, state).unwrap(),
            Some(previous_id + 1)
        );
    });
}

/// A sequencer waiting to withdraw is not active, so its blobs take the unregistered-sender path,
/// where its own `UpdateDaAddress` is deferred to the end of the block. A `Withdraw` later in that
/// block must be refused: it would delete the entry the deferred rotation is about to move.
#[test]
fn withdraw_is_refused_while_rotation_away_from_address_is_pending() {
    let (_, user, mut runner) = setup(0);
    let da = MockAddress::new([11; 32]);
    let new_da = MockAddress::new([12; 32]);
    let other_da = MockAddress::new([13; 32]);
    register(&mut runner, &user, da);
    register(&mut runner, &user, other_da);
    assert!(execute(
        &mut runner,
        &user,
        Message::InitiateWithdrawal { da_address: da }
    )
    .is_successful());
    runner.advance_slots(config_value!("DEFERRED_SLOTS_COUNT") + 1);

    let mut nonces = runner.nonces().clone();
    let rotation = <RT as Runtime<S>>::Auth::encode_with_standard_auth(
        TransactionType::<RT, S>::sign_and_serialize(
            <RT as EncodeCall<RuntimeRegistry<S>>>::to_decodable(Message::UpdateDaAddress {
                old_da_address: da,
                new_da_address: new_da,
            }),
            user.private_key().clone(),
            &RT::chain_hash(),
            default_test_tx_details::<S>(),
            &mut nonces,
        ),
    );
    let (mut blobs, _) = TestRunner::<RT, S>::batches_to_blobs(
        vec![(
            BatchType(vec![user.create_plain_message::<RT, RuntimeRegistry<S>>(
                Message::Withdraw { da_address: da },
            )]),
            other_da,
        )],
        &mut nonces,
    );
    blobs.batch_blobs.insert(
        0,
        MockBlob::new_with_hash(borsh::to_vec(&rotation).unwrap(), da),
    );

    let (receipt, _) = runner.execute(blobs);
    let [rotation_batch, withdraw_batch] = &receipt.batch_receipts[..] else {
        panic!("Expected two batches, got {:?}", receipt.batch_receipts);
    };
    assert!(
        rotation_batch.tx_receipts[0].receipt.is_successful(),
        "The rotation must be scheduled: {:?}",
        rotation_batch.tx_receipts[0].receipt
    );
    let TxEffect::Reverted(reverted) = &withdraw_batch.tx_receipts[0].receipt else {
        panic!("Withdraw must be refused while a rotation away from the address is pending");
    };
    assert!(
        reverted
            .reason
            .to_string()
            .contains("pending until the end of the rollup block"),
        "{}",
        reverted.reason
    );
}

#[test]
fn restarting_runtime_across_activation_preserves_execution() {
    let (preferred, user, mut runner) = setup(2);
    let time = sov_modules_api::da::Time::from_secs(1_000);
    runner.config.freeze_time = Some(time.clone());
    let old_da = MockAddress::new([11; 32]);
    let new_da = MockAddress::new([12; 32]);
    register(&mut runner, &user, old_da);
    let mut nonces = runner.nonces().clone();
    for message in [
        Message::UpdateDaAddress {
            old_da_address: old_da,
            new_da_address: new_da,
        },
        Message::Deposit {
            da_address: new_da,
            amount: Amount::new(123),
        },
    ] {
        let (blobs, _) = TestRunner::<RT, S>::batches_to_blobs(
            vec![(
                BatchType(vec![
                    user.create_plain_message::<RT, RuntimeRegistry<S>>(message)
                ]),
                preferred.da_address,
            )],
            &mut nonces,
        );
        let storage = runner.storage_manager().create_prover_storage();
        let header = MockBlockHeader::new(runner.true_slot_number().get() + 1, time.clone());
        let restarted = TestStfBlueprint::<RT, S>::new();
        let mut replay_blobs = blobs.clone();
        let replay = restarted.apply_slot(
            runner.state_root(),
            storage,
            Default::default(),
            &header,
            replay_blobs.as_iters(),
            ExecutionContext::Node,
        );
        let (receipt, _) = runner.execute(blobs);
        assert_eq!(replay.state_root, *runner.state_root());
        assert_eq!(
            serde_json::to_value(&replay.batch_receipts).unwrap(),
            serde_json::to_value(&receipt.batch_receipts).unwrap()
        );
        assert!(receipt.last_tx_receipt().receipt.is_successful());
    }
}

/// A registry call and the gas it used.
type CallGas = (&'static str, [u64; 2]);

/// Gas used by each registry call on dev commit 509a482, before `UpdateDaAddress` existed.
/// A value changes only when gas constants change or when a path below the activation height
/// gains or loses a metered state access. Rule out the second before updating a value.
const RELEASED_GAS: [CallGas; 10] = [
    ("register", [15565, 15565]),
    ("register_second_da_same_owner", [15817, 15817]),
    ("register_duplicate", [10764, 10764]),
    ("deposit", [17055, 17055]),
    ("deposit_wrong_owner", [10512, 10512]),
    ("withdraw_not_initiated", [11514, 11514]),
    ("initiate_withdrawal", [12499, 12499]),
    ("withdraw_too_early", [11706, 11706]),
    ("initiate_twice", [11706, 11706]),
    ("withdraw", [16600, 16600]),
];

const RELEASED_DA_A: MockAddress = MockAddress::new([10; 32]);
const RELEASED_DA_B: MockAddress = MockAddress::new([11; 32]);

/// Runs the calls of `RELEASED_GAS` below the activation height and returns the gas each used.
/// `RELEASED_DA_A` ends up withdrawn and `RELEASED_DA_B` registered.
fn run_released_calls() -> (TestRunner<RT, S>, Vec<CallGas>) {
    let (_, [owner, stranger], mut runner) = setup_with_users(1_000);
    let (da_a, da_b) = (RELEASED_DA_A, RELEASED_DA_B);
    let deposit = Amount::new(1234);
    let mut gas = Vec::new();
    let mut call = |runner: &mut TestRunner<RT, S>, name, user: &TestUser<S>, message: Message| {
        let (receipt, _) =
            runner.execute(user.create_plain_message::<RT, RuntimeRegistry<S>>(message));
        let used: [u64; 2] = *get_gas_used(receipt.last_tx_receipt()).as_ref();
        gas.push((name, used));
    };
    let register = |da_address| Message::Register {
        da_address,
        amount: BOND,
    };
    call(&mut runner, "register", &owner, register(da_a));
    call(
        &mut runner,
        "register_second_da_same_owner",
        &owner,
        register(da_b),
    );
    call(&mut runner, "register_duplicate", &owner, register(da_a));
    call(
        &mut runner,
        "deposit",
        &owner,
        Message::Deposit {
            da_address: da_a,
            amount: deposit,
        },
    );
    call(
        &mut runner,
        "deposit_wrong_owner",
        &stranger,
        Message::Deposit {
            da_address: da_a,
            amount: deposit,
        },
    );
    let withdraw = Message::Withdraw { da_address: da_a };
    let initiate = Message::InitiateWithdrawal { da_address: da_a };
    call(
        &mut runner,
        "withdraw_not_initiated",
        &owner,
        withdraw.clone(),
    );
    call(&mut runner, "initiate_withdrawal", &owner, initiate.clone());
    call(&mut runner, "withdraw_too_early", &owner, withdraw.clone());
    call(&mut runner, "initiate_twice", &owner, initiate);
    runner.advance_slots(config_value!("DEFERRED_SLOTS_COUNT") + 1);
    call(&mut runner, "withdraw", &owner, withdraw);
    (runner, gas)
}

#[test]
fn gas_below_activation_matches_released_code() {
    let (_, gas) = run_released_calls();
    assert_eq!(gas, RELEASED_GAS.to_vec());
}

/// Below the activation height the registry may only add reads: any write to the state added
/// with rotation would change the state root of replayed history.
#[test]
fn rotation_state_is_untouched_below_activation() {
    let (mut runner, _) = run_released_calls();
    runner.__apply_to_state(|state| {
        let mut reg = SequencerRegistry::<S>::default();
        reg.slash_sequencer(&RELEASED_DA_B, state);
        let refund = reg.add_to_stake(
            reg.id().clone().to_payable(),
            &RELEASED_DA_B,
            Amount::new(777),
            state,
        );
        assert!(refund.is_err(), "A slashed sequencer cannot be refunded");
    });

    runner.query_visible_state(|state| {
        let reg = SequencerRegistry::<S>::default();
        assert_eq!(reg.registration_id_counter.get(state).unwrap(), None);
        assert_eq!(reg.pending_da_address_updates.get(state).unwrap(), None);
        assert_eq!(reg.preferred_da_address_rotated.get(state).unwrap(), None);
        assert_eq!(
            reg.current_da_address_by_registration
                .get(&1, state)
                .unwrap(),
            None
        );
        for da in [RELEASED_DA_A, RELEASED_DA_B] {
            assert_eq!(
                reg.registration_id_by_da_address.get(&da, state).unwrap(),
                None
            );
            assert_eq!(reg.retired_da_addresses.get(&da, state).unwrap(), None);
        }
    });
}

/// A pointer left at the withdrawn address could be claimed by anyone: register the address,
/// then rotate it to a DA address they control.
#[test]
fn withdrawing_the_preferred_sequencer_clears_the_preferred_pointer() {
    let (preferred, user, mut runner) = setup(0);
    let carrier = MockAddress::new([21; 32]);
    register(&mut runner, &user, carrier);

    // A sequencer cannot unregister in its own batch, so the preferred one exits through another's.
    let mut nonces = runner.nonces().clone();
    let mut exit = |runner: &mut TestRunner<RT, S>, message: Message| {
        let (blobs, _) = TestRunner::<RT, S>::batches_to_blobs(
            vec![(
                BatchType(vec![preferred
                    .user_info
                    .create_plain_message::<RT, RuntimeRegistry<S>>(message)]),
                carrier,
            )],
            &mut nonces,
        );
        let (receipt, _) = runner.execute(blobs);
        let effect = &receipt.batch_receipts[0].tx_receipts[0].receipt;
        assert!(effect.is_successful(), "{effect:?}");
    };
    let da_address = preferred.da_address;
    exit(&mut runner, Message::InitiateWithdrawal { da_address });
    runner.advance_slots(config_value!("DEFERRED_SLOTS_COUNT") + 1);
    exit(&mut runner, Message::Withdraw { da_address });

    runner.query_visible_state(|state| {
        assert_eq!(
            SequencerRegistry::<S>::default()
                .preferred_sequencer
                .get(state)
                .unwrap(),
            None
        );
    });
}
