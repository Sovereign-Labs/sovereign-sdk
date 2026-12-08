use std::sync::Arc;

use async_trait::async_trait;
use demo_stf::runtime::Runtime;
use demo_stf::MultiAddressEvmSolana;
use sov_address::{EthereumAddress, FromVmAddress};
use sov_db::ledger_db::LedgerDb;
use sov_db::storage_manager::NomtStorageManager;
use sov_ethereum::EthRpcConfig;
use sov_mock_da::storable::StorableMockDaService;
use sov_mock_da::MockDaSpec;
use sov_mock_zkvm_pq::{
    MockCodeCommitment, MockZkVerifier, MockZkvm, MockZkvmHost, MockZkvmMlDsa65CryptoSpec,
};
use sov_modules_api::configurable_spec::ConfigurableSpec;
use sov_modules_api::execution_mode::{Native, WitnessGeneration};
use sov_modules_api::{CodeCommitmentTrait, NodeEndpoints, Spec};
use sov_modules_rollup_blueprint::pluggable_traits::PluggableSpec;
use sov_modules_rollup_blueprint::proof_sender::SovApiProofSender;
use sov_modules_rollup_blueprint::{FullNodeBlueprint, RollupBlueprint, SequencerCreationReceipt};
use sov_rollup_full_node_interface::StateUpdateReceiver;
use sov_rollup_interface::common::SlotNumber;
use sov_rollup_interface::node::SyncStatus;
use sov_sequencer::{ProofBlobSender, Sequencer};
use sov_state::Storage;
use sov_stf_runner::processes::{ParallelProverService, RollupProverConfig};
use sov_stf_runner::RollupConfig;

use crate::eth_dev_signer;
use crate::solana_offchain_endpoint::solana_offchain_router;
use crate::{
    get_persisted_outer_proof, read_mock_code_commitments_from_env, Hasher, NativeStorage,
};

/// Rollup with a [`ConfigurableSpec`] with [`MockDaSpec`] as Da spec, the post-quantum
/// [`MockZkvm`] (from `sov-mock-zkvm-pq`) as inner and outer vm, and ML-DSA-65 transaction
/// signatures ([`MockZkvmMlDsa65CryptoSpec`]).
#[derive(Default, Clone, Copy)]
pub struct MockPqDemoRollup<M> {
    phantom: std::marker::PhantomData<M>,
}

/// The spec of [`MockPqDemoRollup`].
pub type MockPqRollupSpec<M> = ConfigurableSpec<
    MockDaSpec,
    MockZkvm,
    MockZkvm,
    MultiAddressEvmSolana,
    M,
    MockZkvmMlDsa65CryptoSpec,
    NativeStorage,
>;

impl RollupBlueprint<Native> for MockPqDemoRollup<Native>
where
    MockPqRollupSpec<Native>: PluggableSpec,
    <MockPqRollupSpec<Native> as Spec>::Address: FromVmAddress<EthereumAddress>,
{
    type Spec = MockPqRollupSpec<Native>;
    type Runtime = Runtime<Self::Spec>;
}

impl RollupBlueprint<WitnessGeneration> for MockPqDemoRollup<WitnessGeneration>
where
    MockPqRollupSpec<WitnessGeneration>: PluggableSpec,
    <MockPqRollupSpec<WitnessGeneration> as Spec>::Address: FromVmAddress<EthereumAddress>,
{
    type Spec = MockPqRollupSpec<WitnessGeneration>;
    type Runtime = Runtime<Self::Spec>;
}

#[async_trait]
impl FullNodeBlueprint<Native> for MockPqDemoRollup<Native> {
    type DaService = StorableMockDaService;

    type StorageManager = NomtStorageManager<MockDaSpec, Hasher, NativeStorage>;

    type ProverService = ParallelProverService<
        <Self::Spec as Spec>::Address,
        <<Self::Spec as Spec>::Storage as Storage>::Root,
        <<Self::Spec as Spec>::Storage as Storage>::Witness,
        Self::DaService,
        <Self::Spec as Spec>::InnerZkvm,
        <Self::Spec as Spec>::OuterZkvm,
    >;

    type ProofSender = SovApiProofSender<Self::Spec>;

    async fn create_endpoints(
        &self,
        state_update_receiver: StateUpdateReceiver<<Self::Spec as Spec>::Storage>,
        sync_status_receiver: tokio::sync::watch::Receiver<SyncStatus>,
        primary_shutdown: sov_shutdown::PrimaryShutdownController,
        ledger_db: &LedgerDb,
        sequencer: &SequencerCreationReceipt<Self::Spec>,
        _da_service: &Self::DaService,
        rollup_config: &RollupConfig<<Self::Spec as Spec>::Address, Self::DaService>,
    ) -> anyhow::Result<NodeEndpoints> {
        sov_modules_rollup_blueprint::register_endpoints::<Self, Native>(
            state_update_receiver.clone(),
            sync_status_receiver,
            primary_shutdown,
            ledger_db,
            sequencer,
            rollup_config,
        )
        .await
    }

    async fn sequencer_additional_apis<Seq>(
        &self,
        sequencer: Seq,
        rollup_config: &RollupConfig<<Self::Spec as Spec>::Address, Self::DaService>,
        primary_shutdown: sov_shutdown::PrimaryShutdownController,
        sequencer_da_address: <MockDaSpec as sov_modules_api::DaSpec>::Address,
    ) -> anyhow::Result<NodeEndpoints>
    where
        Seq: Sequencer<Spec = Self::Spec, Rt = Self::Runtime, Da = Self::DaService>,
    {
        let eth_signer = eth_dev_signer();
        let eth_rpc_config = EthRpcConfig {
            eth_signer,
            extension: rollup_config.extension_or_panic(),
            sequencer_rollup_address: rollup_config.sequencer.rollup_address,
            sequencer_da_address,
            sequencer_type: crate::sequencer_type(&rollup_config.sequencer),
            primary_shutdown,
        };
        let axum_router = solana_offchain_router(sequencer.clone());

        Ok(NodeEndpoints {
            axum_router,
            jsonrpsee_module: sov_ethereum::get_ethereum_rpc(eth_rpc_config, sequencer)
                .remove_context(),
        })
    }

    async fn create_da_service(
        &self,
        rollup_config: &RollupConfig<<Self::Spec as Spec>::Address, Self::DaService>,
        secondary_shutdown_controller: &sov_shutdown::SecondaryShutdownController,
    ) -> Self::DaService {
        StorableMockDaService::from_config(rollup_config.da.clone(), secondary_shutdown_controller)
            .await
    }

    async fn create_prover_service(
        &self,
        _prover_config: RollupProverConfig,
        rollup_config: &RollupConfig<<Self::Spec as Spec>::Address, Self::DaService>,
        _da_service: &Self::DaService,
        ledger_db: &LedgerDb,
        start_fresh_outer_proof_on_resync: bool,
    ) -> anyhow::Result<(Self::ProverService, Option<SlotNumber>)> {
        let (inner_code_commitment, outer_code_commitment) = read_pq_code_commitments_from_env();

        let (previous_outer_proof, latest_proof_final_slot) = get_persisted_outer_proof::<
            MockZkVerifier,
            <Self::Spec as Spec>::Address,
            MockDaSpec,
            <NativeStorage as Storage>::Root,
        >(
            ledger_db,
            inner_code_commitment.to_hash(),
            outer_code_commitment.to_hash(),
            start_fresh_outer_proof_on_resync,
        )
        .await?;

        let inner_vm = MockZkvmHost::new_non_blocking().with_code_commitment(inner_code_commitment);
        let outer_vm =
            MockZkvmHost::new_non_blocking_with_previous_outer_proof(previous_outer_proof)
                .with_code_commitment(outer_code_commitment);
        let proof_manager = rollup_config
            .proof_manager
            .as_ref()
            .expect("proof_manager must be set when prover is enabled");
        let prover = ParallelProverService::new_with_default_workers(
            inner_vm,
            outer_vm,
            Default::default(),
            proof_manager.prover_address,
            proof_manager.prover_thread_count(),
        );

        Ok((prover, latest_proof_final_slot))
    }

    fn create_storage_manager(
        &self,
        rollup_config: &RollupConfig<<Self::Spec as Spec>::Address, Self::DaService>,
        witness_generation: bool,
    ) -> anyhow::Result<Self::StorageManager> {
        NomtStorageManager::new(rollup_config.storage.clone(), witness_generation)
    }

    fn create_proof_sender(
        &self,
        _rollup_config: &RollupConfig<<Self::Spec as Spec>::Address, Self::DaService>,
        sequence_number_provider: Arc<dyn ProofBlobSender>,
    ) -> anyhow::Result<Self::ProofSender> {
        Ok(Self::ProofSender::new(sequence_number_provider))
    }

    fn compute_code_commitments() -> anyhow::Result<(MockCodeCommitment, MockCodeCommitment)> {
        Ok(read_pq_code_commitments_from_env())
    }
}

/// Reads the code commitments from the same environment variables as [`crate::MockDemoRollup`]
/// (see [`read_mock_code_commitments_from_env`]) and converts them to
/// [`sov_mock_zkvm_pq::MockCodeCommitment`].
pub fn read_pq_code_commitments_from_env() -> (MockCodeCommitment, MockCodeCommitment) {
    let (inner, outer) = read_mock_code_commitments_from_env();
    (MockCodeCommitment(inner.0), MockCodeCommitment(outer.0))
}
