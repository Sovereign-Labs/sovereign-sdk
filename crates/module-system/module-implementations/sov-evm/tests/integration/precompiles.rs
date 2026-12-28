use crate::helpers::EvmAccount;

use alloy_consensus::{TxEip1559, TypedTransaction};
use alloy_eips::eip1559::MIN_PROTOCOL_BASE_FEE;
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{address, Address, Bytes, TxKind, B256, U256};
use alloy_rpc_types::{BlockOverrides, TransactionRequest};
use alloy_rpc_types_trace::geth::{GethDebugBuiltInTracerType, GethDebugTracingOptions, GethTrace};
use sov_address::{EthereumAddress, FromVmAddress, MultiAddress, MultiAddressEvm};
use sov_bank::{config_gas_token_id, Amount, Coins};
use sov_eth_dev_signer::Signer;
use sov_evm::precompiles::{
    BankBalancePrecompile, EvmPrecompileEnv, EvmPrecompileSet, PrecompileError, PrecompileResult,
    SequencingTimestampPrecompile, BANK_BALANCE_PRECOMPILE_ADDRESS,
    SEQUENCING_TIMESTAMP_PRECOMPILE_ADDRESS,
};
use sov_evm::{
    AccountData, CallMessage, ContractCreationPolicy, EnabledCustomPrecompilesUpdate,
    EthereumAuthenticator, Evm, EvmAuthenticatorInput, EvmChainSpec, EvmGenesisConfig,
    RlpEvmTransaction, SpecId,
};
use sov_evm_test_utils::{PrecompileTester, SolCall};
use sov_modules_api::capabilities::TransactionAuthenticator;
use sov_modules_api::configurable_spec::ConfigurableSpec;
use sov_modules_api::macros::config_value;
use sov_modules_api::sov_universal_wallet::schema::UniversalWallet;
use sov_modules_api::transaction::Transaction;
use sov_modules_api::{RawTx, SafeVec, Spec, TxEffect, TxState};
use sov_rollup_interface::da::Time;
use sov_rollup_interface::execution_mode::Native;
use sov_test_utils::runtime::genesis::optimistic::HighLevelOptimisticGenesisConfig;
use sov_test_utils::runtime::traits::MinimalGenesis;
use sov_test_utils::runtime::{Runtime, TestRunner};
use sov_test_utils::{
    generate_runtime, AsUser, BatchTestCase, MockDaSpec, MockZkvm, MockZkvmCryptoSpec, TestStorage,
    TestUser, TransactionTestCase, TransactionType, TEST_DEFAULT_USER_BALANCE,
};

type PrecompileTestSpec = ConfigurableSpec<
    MockDaSpec,
    MockZkvm,
    MockZkvm,
    MultiAddressEvm,
    Native,
    MockZkvmCryptoSpec,
    TestStorage,
>;

type S = PrecompileTestSpec;

struct PrecompileSetup<Runner> {
    runner: Runner,
    caller: EvmAccount,
    balance_holder: EvmAccount,
    bank_sender: TestUser<S>,
}

const IDENTITY_PRECOMPILE: Address = address!("0000000000000000000000000000000000000004");
const TIMESTAMP_SECONDS: i64 = 1_234_567;
const TRANSFER_AMOUNT: Amount = Amount::new(123_456);

sov_evm::generate_precompile_set! {
    struct CompositePrecompiles<S> {
        bank_balance: BankBalancePrecompile<S>,
        sequencing_timestamp: SequencingTimestampPrecompile<S>,
    }
}

const REVERTING_PRECOMPILE_ADDRESS: Address = address!("0000000000000000000000000000000000010003");
const REVERTING_PRECOMPILE_GAS: u64 = 1_234;

/// Always reverts, echoing its input as the revert data.
#[derive(Clone, Default)]
struct RevertingPrecompile;

impl<S: Spec> EvmPrecompileSet<S> for RevertingPrecompile {
    const ADDRESSES: &'static [Address] = &[REVERTING_PRECOMPILE_ADDRESS];

    fn execute<ST: TxState<S>>(
        &self,
        _address: Address,
        input: &[u8],
        _gas_limit: u64,
        _env: &mut EvmPrecompileEnv<'_, S, ST>,
    ) -> PrecompileResult {
        Err(PrecompileError::Revert {
            gas_used: REVERTING_PRECOMPILE_GAS,
            output: Bytes::copy_from_slice(input),
        })
    }
}

macro_rules! define_runtime {
    ($module:ident, $runtime:ident, $runtime_call:ident, $evm_ty:ty) => {
        mod $module {
            use super::*;

            type TestEvm<S> = $evm_ty;

            generate_runtime! {
                name: $runtime,
                modules: [evm: TestEvm<S>],
                operating_mode: sov_modules_api::runtime::OperatingMode::Zk,
                minimal_genesis_config_type: sov_test_utils::runtime::genesis::optimistic::MinimalOptimisticGenesisConfig<S>,
                runtime_trait_impl_bounds: [S::Address: FromVmAddress<EthereumAddress>],
                kernel_type: sov_kernels::basic::BasicKernel<'a, S>,
                auth_type: sov_evm::EvmAuthenticator<S, Self>,
                auth_call_wrapper: |call| match call {
                    EvmAuthenticatorInput::Evm(call) => $runtime_call::Evm(call),
                    EvmAuthenticatorInput::Standard(call) => call,
                },
            }

            impl<S: Spec> sov_evm::EthereumAuthenticator<S> for $runtime<S>
            where
                S::Address: FromVmAddress<EthereumAddress>,
                Transaction<Self, S>: UniversalWallet,
            {
                fn add_ethereum_auth(
                    tx: RawTx,
                ) -> <Self::Auth as TransactionAuthenticator<S>>::Input {
                    EvmAuthenticatorInput::Evm(tx)
                }
            }

            pub type RT = $runtime<super::S>;

            pub(super) fn setup_with_enabled_custom_precompiles(
                enabled_custom_precompiles: impl IntoIterator<Item = Address>,
            ) -> PrecompileSetup<TestRunner<RT, super::S>> {
                let caller = EvmAccount::generate();
                let balance_holder = EvmAccount::generate();
                let genesis_config = HighLevelOptimisticGenesisConfig::generate()
                    .add_accounts_with_default_balance(1);
                let bank_sender = genesis_config
                    .additional_accounts()
                    .first()
                    .expect("setup should create a bank sender")
                    .clone();

                let evm_config = EvmGenesisConfig {
                    accounts: vec![
                        AccountData::empty_with_address(caller.address()),
                        AccountData::empty_with_address(balance_holder.address()),
                    ],
                    chain_spec: EvmChainSpec {
                        limit_contract_code_size: None,
                        coinbase: Address::ZERO,
                        block_gas_limit: 1_000_000_000,
                        tx_gas_limit: Some(30_000_000),
                        hardforks: vec![(0, SpecId::CANCUN)],
                    },
                    contract_creation_policy: ContractCreationPolicy::Everyone,
                    enabled_custom_precompiles: enabled_custom_precompiles.into_iter().collect(),
                    initial_base_fee: 0,
                    genesis_timestamp: 0,
                    admin: bank_sender.address(),
                };

                let mut genesis =
                    GenesisConfig::from_minimal_config(genesis_config.into(), evm_config);
                if let Some(config) = genesis.bank.gas_token_config.as_mut() {
                    config.address_and_balances.push((
                        MultiAddress::Vm(EthereumAddress::from(caller.address())),
                        TEST_DEFAULT_USER_BALANCE,
                    ));
                    config.address_and_balances.push((
                        MultiAddress::Vm(EthereumAddress::from(balance_holder.address())),
                        TEST_DEFAULT_USER_BALANCE,
                    ));
                }

                let runner =
                    TestRunner::new_with_genesis(genesis.into_genesis_params(), RT::default());
                PrecompileSetup {
                    runner,
                    caller,
                    balance_holder,
                    bank_sender,
                }
            }
        }
    };
}

define_runtime!(default_runtime, DefaultRuntime, DefaultRuntimeCall, Evm<S>);
define_runtime!(
    bank_runtime,
    BankRuntime,
    BankRuntimeCall,
    Evm<S, BankBalancePrecompile<S>>
);
define_runtime!(
    timestamp_runtime,
    TimestampRuntime,
    TimestampRuntimeCall,
    Evm<S, SequencingTimestampPrecompile<S>>
);
define_runtime!(
    composite_runtime,
    CompositeRuntime,
    CompositeRuntimeCall,
    Evm<S, CompositePrecompiles<S>>
);
define_runtime!(
    reverting_runtime,
    RevertingRuntime,
    RevertingRuntimeCall,
    Evm<S, RevertingPrecompile>
);

#[track_caller]
fn deploy_tester<RT, Sp>(runner: &mut TestRunner<RT, Sp>, caller: &EvmAccount) -> Address
where
    RT: Runtime<Sp> + EthereumAuthenticator<Sp> + MinimalGenesis<Sp>,
    Sp: Spec<Da = MockDaSpec, CryptoSpec = MockZkvmCryptoSpec, Storage = TestStorage>,
{
    let tester = caller.address().create(0);
    runner.execute_transaction(TransactionTestCase {
        input: create_evm_tx::<RT, Sp>(
            0,
            caller,
            TxKind::Create,
            Bytes::from(PrecompileTester::BYTECODE.to_vec()),
            3_000_000,
        ),
        assert: Box::new(|ctx, state| {
            assert!(ctx.tx_receipt.is_successful());
            let receipt = Evm::<Sp>::default()
                .receipt(0, state)
                .expect("deployment should have an EVM receipt");
            assert!(receipt.0.receipt.success);
        }),
    });
    tester
}

#[track_caller]
fn execute_noop_call_and_get_gas<RT, Sp>(
    runner: &mut TestRunner<RT, Sp>,
    caller: &EvmAccount,
    recipient: Address,
) -> u64
where
    RT: Runtime<Sp> + EthereumAuthenticator<Sp> + MinimalGenesis<Sp>,
    Sp: Spec<Da = MockDaSpec, CryptoSpec = MockZkvmCryptoSpec, Storage = TestStorage>,
{
    runner.execute_transaction(TransactionTestCase {
        input: create_evm_tx::<RT, Sp>(0, caller, TxKind::Call(recipient), Bytes::new(), 100_000),
        assert: Box::new(|ctx, _state| {
            assert!(ctx.tx_receipt.is_successful());
        }),
    });

    runner.query_visible_state(|state| {
        Evm::<Sp>::default()
            .receipt(0, state)
            .expect("noop call should have an EVM receipt")
            .0
            .gas_used
    })
}

#[track_caller]
fn assert_precompile_result<RT, Sp>(
    runner: &mut TestRunner<RT, Sp>,
    caller: &EvmAccount,
    tester: Address,
    nonce: u64,
    precompile: Address,
    input: Bytes,
    expected_output: Bytes,
) -> B256
where
    RT: Runtime<Sp> + EthereumAuthenticator<Sp> + MinimalGenesis<Sp>,
    Sp: Spec<Da = MockDaSpec, CryptoSpec = MockZkvmCryptoSpec, Storage = TestStorage>,
{
    let input = precompile_assertion_input(precompile, input, expected_output);
    let (tx, tx_hash) =
        create_evm_tx_with_hash::<RT, Sp>(nonce, caller, TxKind::Call(tester), input, 1_000_000);

    runner.execute_transaction(TransactionTestCase {
        input: tx,
        assert: Box::new(move |ctx, state| {
            assert!(ctx.tx_receipt.is_successful());
            let receipt = Evm::<Sp>::default()
                .receipt(nonce, state)
                .expect("precompile assertion call should have an EVM receipt");
            assert!(
                receipt.0.receipt.success,
                "precompile assertion call reverted at EVM receipt index {nonce}"
            );
        }),
    });
    tx_hash
}

#[track_caller]
fn assert_identity_precompile<RT, Sp>(
    runner: &mut TestRunner<RT, Sp>,
    caller: &EvmAccount,
    tester: Address,
    nonce: u64,
) where
    RT: Runtime<Sp> + EthereumAuthenticator<Sp> + MinimalGenesis<Sp>,
    Sp: Spec<Da = MockDaSpec, CryptoSpec = MockZkvmCryptoSpec, Storage = TestStorage>,
{
    let input = Bytes::from_static(b"sov-identity");
    assert_precompile_result::<RT, Sp>(
        runner,
        caller,
        tester,
        nonce,
        IDENTITY_PRECOMPILE,
        input.clone(),
        input,
    );
}

#[track_caller]
fn assert_empty_precompile<RT, Sp>(
    runner: &mut TestRunner<RT, Sp>,
    caller: &EvmAccount,
    tester: Address,
    nonce: u64,
    precompile: Address,
    input: Bytes,
) where
    RT: Runtime<Sp> + EthereumAuthenticator<Sp> + MinimalGenesis<Sp>,
    Sp: Spec<Da = MockDaSpec, CryptoSpec = MockZkvmCryptoSpec, Storage = TestStorage>,
{
    assert_precompile_result::<RT, Sp>(
        runner,
        caller,
        tester,
        nonce,
        precompile,
        input,
        Bytes::new(),
    );
}

#[track_caller]
fn assert_bank_balance_precompile<RT, Sp>(
    runner: &mut TestRunner<RT, Sp>,
    caller: &EvmAccount,
    tester: Address,
    nonce: u64,
    balance_holder: Address,
    expected_balance: Amount,
) where
    RT: Runtime<Sp> + EthereumAuthenticator<Sp> + MinimalGenesis<Sp>,
    Sp: Spec<Da = MockDaSpec, CryptoSpec = MockZkvmCryptoSpec, Storage = TestStorage>,
{
    assert_precompile_result::<RT, Sp>(
        runner,
        caller,
        tester,
        nonce,
        BANK_BALANCE_PRECOMPILE_ADDRESS,
        bank_input(balance_holder),
        u256_bytes(expected_balance.0),
    );
}

#[track_caller]
fn assert_timestamp_precompile<RT, Sp>(
    runner: &mut TestRunner<RT, Sp>,
    caller: &EvmAccount,
    tester: Address,
    nonce: u64,
) where
    RT: Runtime<Sp> + EthereumAuthenticator<Sp> + MinimalGenesis<Sp>,
    Sp: Spec<Da = MockDaSpec, CryptoSpec = MockZkvmCryptoSpec, Storage = TestStorage>,
{
    assert_precompile_result::<RT, Sp>(
        runner,
        caller,
        tester,
        nonce,
        SEQUENCING_TIMESTAMP_PRECOMPILE_ADDRESS,
        Bytes::new(),
        u256_bytes((TIMESTAMP_SECONDS as u128) * 1_000_000_000),
    );
}

#[track_caller]
fn update_enabled_custom_precompiles(
    runner: &mut TestRunner<composite_runtime::RT, S>,
    admin: &TestUser<S>,
    add: Vec<Address>,
    remove: Vec<Address>,
) {
    runner.execute_transaction(TransactionTestCase {
        input: admin
            .create_plain_message::<composite_runtime::RT, Evm<S, CompositePrecompiles<S>>>(
                CallMessage::UpdateEnabledCustomPrecompiles(EnabledCustomPrecompilesUpdate {
                    add: SafeVec::try_from(
                        add.into_iter()
                            .map(EthereumAddress::from)
                            .collect::<Vec<_>>(),
                    )
                    .unwrap(),
                    remove: SafeVec::try_from(
                        remove
                            .into_iter()
                            .map(EthereumAddress::from)
                            .collect::<Vec<_>>(),
                    )
                    .unwrap(),
                }),
            ),
        assert: Box::new(|ctx, _state| {
            assert!(ctx.tx_receipt.is_successful());
        }),
    });
}

#[test]
fn default_evm_keeps_eth_precompiles_and_custom_addresses_are_empty() {
    let PrecompileSetup {
        mut runner,
        caller,
        balance_holder,
        ..
    } = default_runtime::setup_with_enabled_custom_precompiles(vec![]);
    let tester = deploy_tester(&mut runner, &caller);

    assert_identity_precompile(&mut runner, &caller, tester, 1);
    assert_empty_precompile(
        &mut runner,
        &caller,
        tester,
        2,
        BANK_BALANCE_PRECOMPILE_ADDRESS,
        bank_input(balance_holder.address()),
    );
    assert_empty_precompile(
        &mut runner,
        &caller,
        tester,
        3,
        SEQUENCING_TIMESTAMP_PRECOMPILE_ADDRESS,
        Bytes::new(),
    );
}

#[test]
fn provider_read_gas_depends_on_stored_enabled_set_not_compiled_set() {
    let PrecompileSetup {
        mut runner,
        caller,
        balance_holder,
        ..
    } = default_runtime::setup_with_enabled_custom_precompiles(vec![]);
    let no_compiled_gas =
        execute_noop_call_and_get_gas(&mut runner, &caller, balance_holder.address());

    let PrecompileSetup {
        mut runner,
        caller,
        balance_holder,
        ..
    } = bank_runtime::setup_with_enabled_custom_precompiles(vec![]);
    let one_compiled_gas =
        execute_noop_call_and_get_gas(&mut runner, &caller, balance_holder.address());

    let PrecompileSetup {
        mut runner,
        caller,
        balance_holder,
        ..
    } = composite_runtime::setup_with_enabled_custom_precompiles(vec![]);
    let two_compiled_gas =
        execute_noop_call_and_get_gas(&mut runner, &caller, balance_holder.address());

    assert_eq!(no_compiled_gas, one_compiled_gas);
    assert_eq!(no_compiled_gas, two_compiled_gas);

    let PrecompileSetup {
        mut runner,
        caller,
        balance_holder,
        ..
    } = composite_runtime::setup_with_enabled_custom_precompiles(vec![
        BANK_BALANCE_PRECOMPILE_ADDRESS,
    ]);
    let one_enabled_gas =
        execute_noop_call_and_get_gas(&mut runner, &caller, balance_holder.address());

    let PrecompileSetup {
        mut runner,
        caller,
        balance_holder,
        ..
    } = composite_runtime::setup_with_enabled_custom_precompiles(vec![
        BANK_BALANCE_PRECOMPILE_ADDRESS,
        SEQUENCING_TIMESTAMP_PRECOMPILE_ADDRESS,
    ]);
    let two_enabled_gas =
        execute_noop_call_and_get_gas(&mut runner, &caller, balance_holder.address());

    assert!(one_enabled_gas > two_compiled_gas);
    assert!(two_enabled_gas > one_enabled_gas);
}

#[test]
fn bank_precompile_runtime_enables_only_bank_precompile() {
    let PrecompileSetup {
        mut runner,
        caller,
        balance_holder,
        ..
    } = bank_runtime::setup_with_enabled_custom_precompiles(vec![BANK_BALANCE_PRECOMPILE_ADDRESS]);
    let tester = deploy_tester(&mut runner, &caller);

    assert_identity_precompile(&mut runner, &caller, tester, 1);
    assert_bank_balance_precompile(
        &mut runner,
        &caller,
        tester,
        2,
        balance_holder.address(),
        TEST_DEFAULT_USER_BALANCE,
    );
    assert_empty_precompile(
        &mut runner,
        &caller,
        tester,
        3,
        SEQUENCING_TIMESTAMP_PRECOMPILE_ADDRESS,
        Bytes::new(),
    );
}

#[test]
fn timestamp_precompile_runtime_enables_only_timestamp_precompile() {
    let PrecompileSetup {
        mut runner,
        caller,
        balance_holder,
        ..
    } = timestamp_runtime::setup_with_enabled_custom_precompiles(vec![
        SEQUENCING_TIMESTAMP_PRECOMPILE_ADDRESS,
    ]);
    runner.config.freeze_time = Some(Time::from_secs(TIMESTAMP_SECONDS));
    let tester = deploy_tester(&mut runner, &caller);

    assert_identity_precompile(&mut runner, &caller, tester, 1);
    assert_timestamp_precompile(&mut runner, &caller, tester, 2);
    assert_empty_precompile(
        &mut runner,
        &caller,
        tester,
        3,
        BANK_BALANCE_PRECOMPILE_ADDRESS,
        bank_input(balance_holder.address()),
    );
}

#[test]
fn bank_precompile_reflects_bank_transfer() {
    let PrecompileSetup {
        mut runner,
        caller,
        balance_holder,
        bank_sender,
    } = bank_runtime::setup_with_enabled_custom_precompiles(vec![BANK_BALANCE_PRECOMPILE_ADDRESS]);
    let tester = deploy_tester(&mut runner, &caller);

    assert_bank_balance_precompile(
        &mut runner,
        &caller,
        tester,
        1,
        balance_holder.address(),
        TEST_DEFAULT_USER_BALANCE,
    );

    let recipient =
        <S as Spec>::Address::from_vm_address(EthereumAddress::from(balance_holder.address()));
    runner.execute_transaction(TransactionTestCase {
        input: bank_sender.create_plain_message::<bank_runtime::RT, sov_bank::Bank<S>>(
            sov_bank::CallMessage::Transfer {
                to: recipient,
                coins: Coins {
                    amount: TRANSFER_AMOUNT,
                    token_id: config_gas_token_id(),
                },
            },
        ),
        assert: Box::new(|ctx, _state| {
            assert!(ctx.tx_receipt.is_successful());
        }),
    });

    assert_bank_balance_precompile(
        &mut runner,
        &caller,
        tester,
        2,
        balance_holder.address(),
        TEST_DEFAULT_USER_BALANCE
            .checked_add(TRANSFER_AMOUNT)
            .expect("test balance should not overflow"),
    );
}

#[test]
fn composite_precompile_runtime_includes_both_custom_precompiles() {
    let PrecompileSetup {
        mut runner,
        caller,
        balance_holder,
        ..
    } = composite_runtime::setup_with_enabled_custom_precompiles(vec![
        BANK_BALANCE_PRECOMPILE_ADDRESS,
        SEQUENCING_TIMESTAMP_PRECOMPILE_ADDRESS,
    ]);
    runner.config.freeze_time = Some(Time::from_secs(TIMESTAMP_SECONDS));
    let tester = deploy_tester(&mut runner, &caller);

    assert_identity_precompile(&mut runner, &caller, tester, 1);
    assert_bank_balance_precompile(
        &mut runner,
        &caller,
        tester,
        2,
        balance_holder.address(),
        TEST_DEFAULT_USER_BALANCE,
    );
    assert_timestamp_precompile(&mut runner, &caller, tester, 3);
}

#[test]
fn admin_update_enables_and_disables_custom_precompiles() {
    let PrecompileSetup {
        mut runner,
        caller,
        balance_holder,
        bank_sender: admin,
    } = composite_runtime::setup_with_enabled_custom_precompiles(vec![]);
    let tester = deploy_tester(&mut runner, &caller);

    assert_identity_precompile(&mut runner, &caller, tester, 1);
    assert_empty_precompile(
        &mut runner,
        &caller,
        tester,
        2,
        BANK_BALANCE_PRECOMPILE_ADDRESS,
        bank_input(balance_holder.address()),
    );

    update_enabled_custom_precompiles(
        &mut runner,
        &admin,
        vec![BANK_BALANCE_PRECOMPILE_ADDRESS],
        vec![],
    );
    assert_bank_balance_precompile(
        &mut runner,
        &caller,
        tester,
        3,
        balance_holder.address(),
        TEST_DEFAULT_USER_BALANCE,
    );

    update_enabled_custom_precompiles(
        &mut runner,
        &admin,
        vec![],
        vec![BANK_BALANCE_PRECOMPILE_ADDRESS],
    );
    assert_empty_precompile(
        &mut runner,
        &caller,
        tester,
        4,
        BANK_BALANCE_PRECOMPILE_ADDRESS,
        bank_input(balance_holder.address()),
    );
}

#[test]
fn admin_update_rejects_unavailable_custom_precompile() {
    let PrecompileSetup {
        mut runner,
        bank_sender: admin,
        ..
    } = composite_runtime::setup_with_enabled_custom_precompiles(vec![]);
    let unavailable_precompile = address!("0000000000000000000000000000000000010002");

    runner.execute_transaction(TransactionTestCase {
        input: admin
            .create_plain_message::<composite_runtime::RT, Evm<S, CompositePrecompiles<S>>>(
                CallMessage::UpdateEnabledCustomPrecompiles(EnabledCustomPrecompilesUpdate {
                    add: SafeVec::try_from(vec![EthereumAddress::from(unavailable_precompile)])
                        .unwrap(),
                    remove: SafeVec::try_from(vec![]).unwrap(),
                }),
            ),
        assert: Box::new(|ctx, _state| {
            let TxEffect::Reverted(reverted) = &ctx.tx_receipt else {
                panic!("Expected a reverted transaction");
            };
            assert!(reverted
                .reason
                .to_string()
                .contains("is not available in this runtime"));
        }),
    });
}

#[test]
fn rpc_call_paths_initialize_custom_precompiles() {
    let PrecompileSetup {
        mut runner,
        caller,
        balance_holder,
        ..
    } = composite_runtime::setup_with_enabled_custom_precompiles(vec![
        BANK_BALANCE_PRECOMPILE_ADDRESS,
        SEQUENCING_TIMESTAMP_PRECOMPILE_ADDRESS,
    ]);
    runner.config.freeze_time = Some(Time::from_secs(TIMESTAMP_SECONDS));
    let tester = deploy_tester(&mut runner, &caller);

    runner.query_visible_state(|state| {
        let evm = Evm::<S, CompositePrecompiles<S>>::default();

        let bank_request = precompile_request(
            caller.address(),
            BANK_BALANCE_PRECOMPILE_ADDRESS,
            bank_input(balance_holder.address()),
        );
        let bank_output = evm
            .eth_call(bank_request.clone(), None, None, None, state)
            .expect("eth_call should execute the bank precompile");
        assert_eq!(bank_output, u256_bytes(TEST_DEFAULT_USER_BALANCE.0));

        let overridden_bank_output = evm
            .eth_call(
                bank_request,
                None,
                None,
                Some(Box::new(
                    BlockOverrides::default().with_number(U256::from(77u64)),
                )),
                state,
            )
            .expect("eth_call with overrides should execute the bank precompile");
        assert_eq!(
            overridden_bank_output,
            u256_bytes(TEST_DEFAULT_USER_BALANCE.0)
        );

        let invalid_bank_error = evm
            .eth_call(
                precompile_request(
                    caller.address(),
                    BANK_BALANCE_PRECOMPILE_ADDRESS,
                    Bytes::from_static(b"invalid"),
                ),
                None,
                None,
                None,
                state,
            )
            .expect_err("eth_call should expose custom precompile input errors");
        assert!(
            invalid_bank_error
                .message()
                .contains("invalid precompile input: expected 20-byte address or 20-byte address plus 32-byte token id, got 7 bytes"),
            "unexpected eth_call error: {invalid_bank_error}"
        );

        let timestamp_output = evm
            .eth_call(
                precompile_request(
                    caller.address(),
                    SEQUENCING_TIMESTAMP_PRECOMPILE_ADDRESS,
                    Bytes::new(),
                ),
                None,
                None,
                None,
                state,
            )
            .expect("eth_call should execute the timestamp precompile");
        assert_eq!(
            timestamp_output,
            u256_bytes((TIMESTAMP_SECONDS as u128) * 1_000_000_000)
        );

        let invalid_timestamp_error = evm
            .eth_call(
                precompile_request(
                    caller.address(),
                    SEQUENCING_TIMESTAMP_PRECOMPILE_ADDRESS,
                    Bytes::from_static(b"invalid"),
                ),
                None,
                None,
                None,
                state,
            )
            .expect_err("eth_call should expose timestamp precompile input errors");
        assert!(
            invalid_timestamp_error
                .message()
                .contains("invalid precompile input: expected empty input, got 7 bytes"),
            "unexpected eth_call error: {invalid_timestamp_error}"
        );

        let assertion_request = TransactionRequest {
            from: Some(caller.address()),
            to: Some(TxKind::Call(tester)),
            nonce: Some(1),
            input: precompile_assertion_input(
                BANK_BALANCE_PRECOMPILE_ADDRESS,
                bank_input(balance_holder.address()),
                u256_bytes(TEST_DEFAULT_USER_BALANCE.0),
            )
            .into(),
            ..Default::default()
        };

        evm.check_for_evm_revert(&assertion_request, None, state)
            .expect("revert precheck should execute custom precompiles");

        let estimated_gas = evm
            .eth_estimate_gas_helper(assertion_request.clone(), None, None, None, state)
            .expect("eth_estimateGas should execute custom precompiles");
        assert!(estimated_gas.to::<u64>() > 0);

        let access_list = evm
            .eth_create_access_list(assertion_request, None, state)
            .expect("eth_createAccessList should run");
        assert_eq!(access_list.error, None);
    });
}

#[test]
fn rpc_trace_paths_initialize_custom_precompiles() {
    let PrecompileSetup {
        mut runner,
        caller,
        balance_holder,
        ..
    } = composite_runtime::setup_with_enabled_custom_precompiles(vec![
        BANK_BALANCE_PRECOMPILE_ADDRESS,
        SEQUENCING_TIMESTAMP_PRECOMPILE_ADDRESS,
    ]);
    let tester = deploy_tester(&mut runner, &caller);

    let assertion_input = precompile_assertion_input(
        BANK_BALANCE_PRECOMPILE_ADDRESS,
        bank_input(balance_holder.address()),
        u256_bytes(TEST_DEFAULT_USER_BALANCE.0),
    );
    let (first_tx, _) = create_evm_tx_with_hash::<composite_runtime::RT, S>(
        1,
        &caller,
        TxKind::Call(tester),
        assertion_input.clone(),
        1_000_000,
    );
    let (second_tx, second_tx_hash) = create_evm_tx_with_hash::<composite_runtime::RT, S>(
        2,
        &caller,
        TxKind::Call(tester),
        assertion_input,
        1_000_000,
    );

    runner.execute_batch(BatchTestCase {
        input: vec![first_tx, second_tx].into(),
        assert: Box::new(|ctx, state| {
            assert!(ctx
                .batch_receipt
                .as_ref()
                .expect("batch should have a receipt")
                .tx_receipts
                .iter()
                .all(|receipt| receipt.receipt.is_successful()));
            assert!(
                Evm::<S>::default()
                    .receipt(1, state)
                    .expect("first precompile assertion should have an EVM receipt")
                    .0
                    .receipt
                    .success
            );
            assert!(
                Evm::<S>::default()
                    .receipt(2, state)
                    .expect("second precompile assertion should have an EVM receipt")
                    .0
                    .receipt
                    .success
            );
        }),
    });

    runner.query_state(|state| {
        let evm = Evm::<S, CompositePrecompiles<S>>::default();
        let opts = GethDebugTracingOptions::new_tracer(GethDebugBuiltInTracerType::CallTracer);
        let trace = evm
            .debug_trace_transaction(&Default::default(), second_tx_hash, Some(opts), state)
            .expect("debug_traceTransaction should replay and trace custom precompiles");
        let GethTrace::CallTracer(frame) = trace else {
            panic!("expected call tracer output");
        };
        assert_eq!(frame.error, None);
        assert_eq!(frame.revert_reason, None);
    });
}

#[test]
fn reverting_precompile_returns_output_and_unspent_gas_to_calling_contract() {
    let PrecompileSetup {
        mut runner, caller, ..
    } = reverting_runtime::setup_with_enabled_custom_precompiles(vec![
        REVERTING_PRECOMPILE_ADDRESS,
    ]);
    let tester = deploy_tester(&mut runner, &caller);

    let revert_data = Bytes::from_static(b"revert data");
    let call = PrecompileTester::callPrecompileCall {
        precompile: REVERTING_PRECOMPILE_ADDRESS,
        input: revert_data.clone(),
    };
    let (tx, tx_hash) = create_evm_tx_with_hash::<reverting_runtime::RT, S>(
        1,
        &caller,
        TxKind::Call(tester),
        Bytes::from(call.abi_encode()),
        1_000_000,
    );
    runner.execute_transaction(TransactionTestCase {
        input: tx,
        assert: Box::new(|ctx, _state| {
            assert!(ctx.tx_receipt.is_successful());
        }),
    });

    runner.query_state(|state| {
        let opts = GethDebugTracingOptions::new_tracer(GethDebugBuiltInTracerType::CallTracer);
        let trace = Evm::<S, RevertingPrecompile>::default()
            .debug_trace_transaction(&Default::default(), tx_hash, Some(opts), state)
            .expect("debug_traceTransaction should trace the reverting precompile");
        let GethTrace::CallTracer(frame) = trace else {
            panic!("expected call tracer output");
        };

        assert_eq!(frame.error, None, "the calling contract should not fail");
        let output = PrecompileTester::callPrecompileCall::abi_decode_returns(
            &frame.output.expect("callPrecompile should return data"),
        )
        .expect("callPrecompile output should decode");
        assert!(!output.success);
        assert_eq!(output.result, revert_data);
        assert_eq!(
            frame.calls[0].gas_used,
            U256::from(REVERTING_PRECOMPILE_GAS),
            "the precompile should consume only the gas it reported, not all forwarded gas"
        );
    });
}

#[test]
fn eth_call_exposes_revert_data_of_reverting_precompile() {
    let PrecompileSetup { runner, caller, .. } =
        reverting_runtime::setup_with_enabled_custom_precompiles(vec![
            REVERTING_PRECOMPILE_ADDRESS,
        ]);
    let revert_data = Bytes::from_static(b"revert data");

    runner.query_visible_state(|state| {
        let error = Evm::<S, RevertingPrecompile>::default()
            .eth_call(
                precompile_request(
                    caller.address(),
                    REVERTING_PRECOMPILE_ADDRESS,
                    revert_data.clone(),
                ),
                None,
                None,
                None,
                state,
            )
            .expect_err("eth_call to a reverting precompile should fail");
        let data = error.data().expect("revert error should carry data").get();
        assert_eq!(data, format!("\"{revert_data}\""));
    });
}

#[test]
fn top_level_transaction_to_reverting_precompile_commits_failed_receipt_without_burning_gas() {
    let PrecompileSetup {
        mut runner, caller, ..
    } = reverting_runtime::setup_with_enabled_custom_precompiles(vec![
        REVERTING_PRECOMPILE_ADDRESS,
    ]);
    let gas_limit = 1_000_000;

    runner.execute_transaction(TransactionTestCase {
        input: create_evm_tx::<reverting_runtime::RT, S>(
            0,
            &caller,
            TxKind::Call(REVERTING_PRECOMPILE_ADDRESS),
            Bytes::from_static(b"revert data"),
            gas_limit,
        ),
        assert: Box::new(move |ctx, state| {
            assert!(ctx.tx_receipt.is_successful());
            let receipt = Evm::<S>::default()
                .receipt(0, state)
                .expect("reverted call should have an EVM receipt")
                .0;
            assert!(!receipt.receipt.success);
            assert!(
                receipt.gas_used < gas_limit,
                "a revert should not consume the full gas limit, but used {}",
                receipt.gas_used
            );
        }),
    });
}

#[test]
fn eth_estimate_gas_exposes_revert_data_of_reverting_precompile() {
    let PrecompileSetup { runner, caller, .. } =
        reverting_runtime::setup_with_enabled_custom_precompiles(vec![
            REVERTING_PRECOMPILE_ADDRESS,
        ]);
    let revert_data = Bytes::from_static(b"revert data");

    runner.query_visible_state(|state| {
        let error = Evm::<S, RevertingPrecompile>::default()
            .eth_estimate_gas_helper(
                precompile_request(
                    caller.address(),
                    REVERTING_PRECOMPILE_ADDRESS,
                    revert_data.clone(),
                ),
                None,
                None,
                None,
                state,
            )
            .expect_err("eth_estimateGas for a reverting precompile should fail");
        let data = error.data().expect("revert error should carry data").get();
        assert_eq!(data, format!("\"{revert_data}\""));
    });
}

#[test]
fn eth_create_access_list_reports_reverting_precompile() {
    let PrecompileSetup { runner, caller, .. } =
        reverting_runtime::setup_with_enabled_custom_precompiles(vec![
            REVERTING_PRECOMPILE_ADDRESS,
        ]);

    runner.query_visible_state(|state| {
        let access_list = Evm::<S, RevertingPrecompile>::default()
            .eth_create_access_list(
                precompile_request(caller.address(), REVERTING_PRECOMPILE_ADDRESS, Bytes::new()),
                None,
                state,
            )
            .expect("eth_createAccessList should report the revert in its result");
        assert_eq!(access_list.error, Some("execution reverted".to_string()));
        assert_eq!(
            access_list.gas_used,
            U256::from(REVERTING_PRECOMPILE_GAS),
            "only the gas reported by the precompile should be used, as rollup metering has no intrinsic gas"
        );
    });
}

fn create_evm_tx<RT, Sp>(
    nonce: u64,
    caller: &EvmAccount,
    to: TxKind,
    input: Bytes,
    gas_limit: u64,
) -> TransactionType<RT, Sp>
where
    RT: Runtime<Sp> + EthereumAuthenticator<Sp>,
    Sp: Spec,
{
    let (raw_tx, _) = create_raw_evm_tx_with_hash(nonce, caller, to, input, gas_limit);
    TransactionType::PreAuthenticated(RT::encode_with_ethereum_auth(raw_tx))
}

fn create_evm_tx_with_hash<RT, Sp>(
    nonce: u64,
    caller: &EvmAccount,
    to: TxKind,
    input: Bytes,
    gas_limit: u64,
) -> (TransactionType<RT, Sp>, B256)
where
    RT: Runtime<Sp> + EthereumAuthenticator<Sp>,
    Sp: Spec,
{
    let (raw_tx, tx_hash) = create_raw_evm_tx_with_hash(nonce, caller, to, input, gas_limit);
    (
        TransactionType::PreAuthenticated(RT::encode_with_ethereum_auth(raw_tx)),
        tx_hash,
    )
}

fn create_raw_evm_tx_with_hash(
    nonce: u64,
    caller: &EvmAccount,
    to: TxKind,
    input: Bytes,
    gas_limit: u64,
) -> (RawTx, B256) {
    let tx = TxEip1559 {
        to,
        input,
        nonce,
        gas_limit,
        max_fee_per_gas: MIN_PROTOCOL_BASE_FEE as u128 * 2,
        chain_id: config_value!("CHAIN_ID"),
        ..Default::default()
    };

    let signer = Signer::new(caller.secret_key());
    let signed_tx = signer
        .sign_transaction(TypedTransaction::Eip1559(tx))
        .unwrap();
    let tx_hash = *signed_tx.hash();
    let rlp = signed_tx.encoded_2718();

    (
        RawTx {
            data: borsh::to_vec(&RlpEvmTransaction { rlp }).unwrap(),
        },
        tx_hash,
    )
}

fn precompile_request(from: Address, precompile: Address, input: Bytes) -> TransactionRequest {
    TransactionRequest {
        from: Some(from),
        to: Some(TxKind::Call(precompile)),
        input: input.into(),
        ..Default::default()
    }
}

fn precompile_assertion_input(precompile: Address, input: Bytes, expected_output: Bytes) -> Bytes {
    let call = PrecompileTester::assertPrecompileResultCall {
        precompile,
        input,
        expectedOutput: expected_output,
    };
    Bytes::from(call.abi_encode())
}

fn bank_input(address: Address) -> Bytes {
    Bytes::copy_from_slice(address.as_slice())
}

fn u256_bytes(value: u128) -> Bytes {
    Bytes::copy_from_slice(&U256::from(value).to_be_bytes::<32>())
}
