#![allow(dead_code, missing_docs)]
use crate::postgres::connection_string_from_postgres_container;
use std::net::SocketAddr;
use std::num::NonZero;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use crate::postgres::create_postgres_container;
use crate::postgres::CreatePostgresError;
use crate::{
    default_test_signed_transaction_with_nonce, TestUser, Transaction,
    TEST_MOCK_DA_POLLING_INTERVAL,
};
use crate::{
    TEST_DEFAULT_PROVER_ADDRESS, TEST_DEFAULT_SEQUENCER_ADDRESS, TEST_MAX_BATCH_SIZE,
    TEST_MAX_CONCURRENT_BATCH_BLOBS, TEST_MAX_CONCURRENT_PROOF_BLOBS,
};
use anyhow::Context;
use borsh::BorshDeserialize;
use serde::Deserialize;
use sov_api_spec::types;
use sov_api_spec::types::TxInfoWithConfirmation;
use sov_api_spec::WsSubscription;
use sov_blob_sender::{BlobExecutionStatus, BlobSubmissionStatus};
use sov_blob_storage::PreferredBatchData;
use sov_cli::wallet_state::PrivateKeyAndAddress;
use sov_cli::NodeClient;
use sov_db::config::{PrunerConfig, RollupDbConfig};
use sov_db::ledger_db::LedgerDb;
use sov_mock_da::storable::rpc::MockDaClientConfig;
use sov_mock_da::storable::rpc::StorableMockDaClient;
use sov_mock_da::storable::StorableMockDaService;
use sov_mock_da::{BlockProducingConfig, MockAddress, MockDaConfig, MockDaSpec};
use sov_modules_api::capabilities::RollupHeight;
use sov_modules_api::capabilities::TransactionAuthenticator;
use sov_modules_api::execution_mode::Native;
use sov_modules_api::prelude::axum;
use sov_modules_api::prelude::axum::extract::Request;
use sov_modules_api::prelude::axum::ServiceExt;
use sov_modules_api::Spec;
use sov_modules_api::{
    ApiTxEffect, CredentialId, DispatchCall, EventModuleName, ModuleExecutionConfig,
    RuntimeEventProcessor, TxReceiptContents,
};
use sov_modules_api::{BlobReaderTrait, FullyBakedTx};
pub use sov_modules_rollup_blueprint::FullNodeBlueprint;
use sov_modules_rollup_blueprint::RollupBlueprint;
use sov_modules_stf_blueprint::Runtime;
use sov_rollup_full_node_interface::DaSyncState;
use sov_rollup_full_node_interface::StateUpdateInfo;
use sov_rollup_interface::common::SlotNumber;
use sov_rollup_interface::node::da::DaService;
use sov_rollup_interface::node::SyncStatus;
use sov_rollup_interface::storage::HierarchicalStorageManager;
use sov_rollup_interface::TxHash;
use sov_sequencer::preferred::{ConfiguredNodeRole, PostgresConfig, PreferredSequencerConfig};
use sov_sequencer::test_stateless::TestStatelessSequencer;
use sov_sequencer::SeqConfigExtension;
use sov_sequencer::{
    ForcedTxBatchNotification, SequencerApis, SequencerConfig, SequencerKindConfig, SequencerRole,
    SovRateLimiterConfig, StateUpdateNotification,
};
use sov_shutdown::{BackgroundHandle, PrimaryShutdownController};
pub use sov_stf_runner::processes::RollupProverConfig;
use sov_stf_runner::{
    HttpServerConfig, MonitoringConfig, ProofManagerConfig, RollupConfig, RunnerConfig,
};
use testcontainers::ContainerAsync;
use testcontainers_modules::postgres::Postgres;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio::time::Duration;
use tokio_stream::StreamExt;

pub use sov_modules_rollup_blueprint::GenesisSource;

#[derive(Clone)]
pub enum StoragePath {
    Tmp(Arc<tempfile::TempDir>),
    Buf(PathBuf),
}

impl StoragePath {
    pub fn path(&self) -> &Path {
        match self {
            Self::Tmp(tmp) => tmp.path(),
            Self::Buf(buf) => buf.as_path(),
        }
    }
}

/// Various configuration options for [`RollupBuilder`].
#[derive(Clone)]
pub struct RollupBuilderConfig<S: Spec> {
    pub automatic_batch_production: bool,
    pub max_allowed_node_distance_behind: u64,
    pub sequencer_config: SequencerKindConfig<S::Address>,
    pub prover_address: String,
    pub sequencer_address: String,
    pub aggregated_proof_block_jump: usize,
    pub max_infos_in_db: u64,
    pub max_channel_size: u64,
    pub telegraf_address: sov_stf_runner::TelegrafSocketConfig,
    pub rollup_prover_config: RollupProverConfig,
    pub storage: StoragePath,
    pub axum_host: String,
    pub axum_port: u16,
    pub max_batch_size_bytes: usize,
    pub max_concurrent_batch_blobs: usize,
    pub max_concurrent_proof_blobs: usize,
    pub blob_processing_timeout_secs: u64,
    pub start_at_rollup_height: Option<RollupHeight>,
    pub stop_at_rollup_height: Option<RollupHeight>,
    pub extension: Option<SeqConfigExtension>,
    pub start_fresh_outer_proof_on_resync: bool,
    /// State-version pruning policy applied to the node's DB config. Defaults to
    /// `PrunerConfig::Off`, matching production defaults for fresh test nodes.
    pub pruner: PrunerConfig,
}

/// A one-stop shop for building entire rollups and starting them in the
/// background to test node APIs.
#[derive(Clone)]
pub struct RollupBuilder<R: FullNodeBlueprint<Native>> {
    genesis: GenesisSource<R::Spec, R::Runtime>,
    da_config: <<R as FullNodeBlueprint<sov_modules_api::execution_mode::Native>>::DaService as DaService>::Config,
    config: RollupBuilderConfig<R::Spec>,
    postgres_container_opt: Option<Arc<PostgresData>>,
    with_secondary_sequencer: Option<MockAddress>,
    exec_config: Option<<<R::Runtime as Runtime<R::Spec>>::ModuleExecutionConfig as ModuleExecutionConfig>::Input>,
}

impl<R: FullNodeBlueprint<Native> + Default + 'static> RollupBuilder<R> {
    /// See [`PreferredSequencerConfig::rate_limiter`].
    pub fn with_rate_limiter(
        mut self,
        rate_limiter: Option<
            SovRateLimiterConfig<<<R as RollupBlueprint<Native>>::Spec as Spec>::Address>,
        >,
    ) -> Self {
        if let SequencerKindConfig::Preferred(ref mut config) = &mut self.config.sequencer_config {
            config.rate_limiter = rate_limiter;
        } else {
            self.config.sequencer_config =
                SequencerKindConfig::Preferred(PreferredSequencerConfig {
                    rate_limiter,
                    ..PreferredSequencerConfig::default()
                });
        }
        self
    }

    /// Sets the node role to Leader for the Postgres configuration.
    /// Used when a replica node needs to transition to leader role.
    pub fn set_as_leader(&mut self) {
        if let SequencerKindConfig::Preferred(ref mut config) = &mut self.config.sequencer_config {
            if let Some(c) = config.postgres_config.as_mut() {
                c.node_role = ConfiguredNodeRole::Leader;
            }
        }
    }

    /// See [`PreferredSequencerConfig::minimum_profit_per_tx`].
    pub fn with_preferred_seq_min_profit_per_tx(mut self, minimum_profit_per_tx: u128) -> Self {
        if let SequencerKindConfig::Preferred(ref mut config) = &mut self.config.sequencer_config {
            config.minimum_profit_per_tx = minimum_profit_per_tx;
        } else {
            self.config.sequencer_config =
                SequencerKindConfig::Preferred(PreferredSequencerConfig {
                    minimum_profit_per_tx,
                    ..PreferredSequencerConfig::default()
                });
        }
        self
    }

    /// See [`PreferredSequencerConfig::recovery_strategy`].
    pub fn with_preferred_seq_recovery_strategy(
        mut self,
        recovery_strategy: sov_sequencer::preferred::RecoveryStrategy,
    ) -> Self {
        if let SequencerKindConfig::Preferred(ref mut config) = &mut self.config.sequencer_config {
            config.recovery_strategy = recovery_strategy;
        } else {
            self.config.sequencer_config =
                SequencerKindConfig::Preferred(PreferredSequencerConfig {
                    recovery_strategy,
                    ..PreferredSequencerConfig::default()
                });
        }
        self
    }

    /// Modifies the [`PreferredSequencerConfig`].
    ///
    /// # Panics
    /// If the rollup is not configured with a preferred sequencer.
    pub fn with_preferred_seq_config(
        mut self,
        config_f: impl FnOnce(&mut PreferredSequencerConfig<<R::Spec as Spec>::Address>),
    ) -> Self {
        let SequencerKindConfig::Preferred(config) = &mut self.config.sequencer_config else {
            panic!("with_preferred_seq_config requires a preferred sequencer");
        };
        config_f(config);
        self
    }

    /// Enables the prover for this rollup. Equivalent to setting
    /// [`RollupBuilderConfig::rollup_prover_config`] to [`RollupProverConfig::Prove`].
    pub fn enable_prover(mut self) -> Self {
        self.config.rollup_prover_config = RollupProverConfig::Prove;

        self.disable_state_root_consistency_checks()
    }

    /// Sets [`RollupBuilderConfig::start_fresh_outer_proof_on_resync`].
    pub fn set_start_fresh_outer_proof_on_resync(mut self, start_fresh: bool) -> Self {
        self.config.start_fresh_outer_proof_on_resync = start_fresh;
        self
    }

    /// Disable the state root consistency checks.
    pub fn disable_state_root_consistency_checks(mut self) -> Self {
        if let SequencerKindConfig::Preferred(ref mut config) = &mut self.config.sequencer_config {
            config.disable_state_root_consistency_checks = true;
        }
        self
    }

    /// Allows to modify configuration options.
    pub fn set_config(mut self, config_f: impl FnOnce(&mut RollupBuilderConfig<R::Spec>)) -> Self {
        config_f(&mut self.config);
        self
    }

    /// Allows to modify DA configuration options.
    pub fn set_da_config(
        mut self,
        config_f: impl FnOnce(&mut <<R as FullNodeBlueprint<sov_modules_api::execution_mode::Native>>::DaService as DaService>::Config),
    ) -> Self {
        config_f(&mut self.da_config);
        self
    }

    /// Sets the sequencer "kind" to [`SequencerKindConfig::Standard`].
    pub fn with_standard_sequencer(self) -> Self {
        self.set_config(|c| {
            c.sequencer_config = SequencerKindConfig::Standard(Default::default());
        })
    }

    /// Runs a secondary sequencer with [`TestStatelessSequencer`] on the same DA layer
    /// with the provided DA Address.
    pub fn with_secondary_sequencer(mut self, sequencer_da_address: MockAddress) -> Self {
        self.with_secondary_sequencer = Some(sequencer_da_address);
        self
    }

    /// A reference to the storage directory the rollup will run in
    pub fn storage_path(&self) -> StoragePath {
        self.config.storage.clone()
    }

    pub async fn start_test_rollup(self) -> anyhow::Result<TestRollup<R>> {
        let blueprint: R = Default::default();

        let mut node_id = None;
        if let SequencerKindConfig::Preferred(sequencer_conf) = &self.config.sequencer_config {
            if self.config.rollup_prover_config.is_enabled()
                && !sequencer_conf.disable_state_root_consistency_checks
            {
                tracing::warn!("Prover process is enabled, but state root consistency checks are not disabled. This will cause crashes in the sequencer since proofs are created but not yet handled by the sequencer. Consider disabling one of the two options.");
            }

            node_id = sequencer_conf
                .postgres_config
                .as_ref()
                .map(|postgres_config| postgres_config.node_id.clone());
        }

        std::fs::create_dir_all(self.config.storage.path()).with_context(|| {
            format!(
                "Failed to create storage directory: {}",
                self.config.storage.path().display()
            )
        })?;

        let rollup_config = self.rollup_config();
        let rollup = blueprint
            .create_new_rollup_with_genesis_source(
                self.genesis.clone(),
                rollup_config.clone(),
                self.config.rollup_prover_config,
                self.config.start_at_rollup_height,
                self.config.stop_at_rollup_height,
                self.exec_config.clone(),
                self.config.start_fresh_outer_proof_on_resync,
            )
            .await?;

        let primary_shutdown = rollup.primary_shutdown.clone();

        let mut other_handles = Vec::new();
        let da_service = rollup.runner.da_service();

        if let Some(handle) = da_service.take_background_join_handle().await {
            other_handles.push(handle);
        }

        let rest_addr = rollup.runner.axum_socket_address()?;
        let rollup_task = tokio::spawn(async move {
            match rollup.run().await {
                Ok(()) => {
                    tracing::info!("Completed running a rollup");
                    Ok(())
                }
                Err(error) => {
                    tracing::error!(?error, "Rollup execution returned an error");
                    Err(error)
                }
            }
        });

        let rest_url = format!("http://{}:{}", rest_addr.ip(), rest_addr.port());
        let client = match NodeClient::new(&rest_url).await {
            Ok(client) => client,
            Err(e) => {
                tracing::warn!(
                    "Unable to instantiate standard NodeClient for node at {}: {e}",
                    rest_url,
                );
                NodeClient::new_unchecked(&rest_url)
            }
        };

        Ok(TestRollup {
            builder: self,
            rollup_task,
            http_addr: rest_addr,
            rollup_config,
            node_id,
            client,
            da_service,
            _shutdown_on_drop: ShutdownOnDrop(primary_shutdown.clone()),
            primary_shutdown,
            secondary_test_sequencer_client: None,
            _secondary_sequencer_state_sender: None,
            other_handles,
            nonces: Default::default(),
        })
    }

    pub fn rollup_config(&self) -> RollupConfig<<R::Spec as Spec>::Address, R::DaService> {
        let mut rollup_db_config =
            RollupDbConfig::default_in_path(self.config.storage.path().to_path_buf());
        // Apply the configured pruning policy (default test config leaves pruning disabled).
        rollup_db_config.pruner = self.config.pruner;

        RollupConfig {
            storage: rollup_db_config,
            runner: RunnerConfig {
                da_polling_interval_ms: TEST_MOCK_DA_POLLING_INTERVAL.as_millis() as u64,
                http_config: HttpServerConfig::on_host_port(
                    &self.config.axum_host,
                    self.config.axum_port,
                ),
                concurrent_sync_tasks: 1,
                pre_fetched_blocks_capacity: NonZero::new(3).unwrap(),
                save_tx_bodies: false,
            },
            da: self.da_config.clone(),
            proof_manager: Some(ProofManagerConfig {
                aggregated_proof_block_jump: NonZero::new(self.config.aggregated_proof_block_jump)
                    .unwrap(),
                prover_address: FromStr::from_str(&self.config.prover_address)
                    .expect("Prover address is not valid"),
                max_number_of_transitions_in_db: NonZero::new(self.config.max_infos_in_db).unwrap(),
                max_number_of_transitions_in_memory: NonZero::new(self.config.max_channel_size)
                    .unwrap(),
                eager_proof_submission: true,
                prover_thread_count_override: None,
                max_number_of_aggregated_proofs_in_memory: NonZero::new(5).unwrap(),
                max_concurrent_proof_blobs: self.config.max_concurrent_proof_blobs,
            }),
            sequencer: SequencerConfig {
                automatic_batch_production: self.config.automatic_batch_production,
                max_allowed_node_distance_behind: self.config.max_allowed_node_distance_behind,
                // Set ttl to zero to disable for testing. This prevents nondeterminism.
                dropped_tx_ttl_secs: 0,
                rollup_address: FromStr::from_str(&self.config.sequencer_address)
                    .expect("Sequencer address is not valid"),
                admin_addresses: vec![],
                sequencer_kind_config: self.config.sequencer_config.clone(),
                max_batch_size_bytes: self.config.max_batch_size_bytes,
                max_concurrent_batch_blobs: self.config.max_concurrent_batch_blobs,
                blob_processing_timeout_secs: self.config.blob_processing_timeout_secs,
                extension: self.config.extension,
            },

            monitoring: MonitoringConfig {
                telegraf_address: self.config.telegraf_address,
                max_datagram_size: None,
                max_pending_metrics: None,
                tokio_runtime_metrics_interval_millis: 500,
                rpc_aggregation: sov_stf_runner::RpcAggregationConfig::standard(),
            },
        }
    }

    fn default_config(
        finalization_blocks: u32,
        storage_path: StoragePath,
        postgres_config: Option<PostgresConfig>,
    ) -> RollupBuilderConfig<R::Spec> {
        RollupBuilderConfig {
            max_allowed_node_distance_behind: 10,
            max_batch_size_bytes: TEST_MAX_BATCH_SIZE,
            max_concurrent_batch_blobs: TEST_MAX_CONCURRENT_BATCH_BLOBS,
            max_concurrent_proof_blobs: TEST_MAX_CONCURRENT_PROOF_BLOBS,
            max_channel_size: 60,
            max_infos_in_db: 250 + finalization_blocks as u64,
            automatic_batch_production: true,
            sequencer_config: SequencerKindConfig::Preferred(PreferredSequencerConfig {
                postgres_config,
                ..PreferredSequencerConfig::default()
            }),
            prover_address: TEST_DEFAULT_PROVER_ADDRESS.to_string(),
            sequencer_address: TEST_DEFAULT_SEQUENCER_ADDRESS.to_string(),
            aggregated_proof_block_jump: 1,
            rollup_prover_config: RollupProverConfig::Disabled,
            storage: storage_path,
            telegraf_address: MonitoringConfig::standard().telegraf_address,
            axum_host: "127.0.0.1".to_string(),
            axum_port: 0,
            blob_processing_timeout_secs: 60,
            start_at_rollup_height: None,
            stop_at_rollup_height: None,
            extension: Some(SeqConfigExtension {
                max_log_limit: 20000,
                response_size_limit: (1024 * 1024) - (1024 * 30), // Limit our response size to 1MB, leaving 30kb for headers, overhead, and misestimation.
            }),
            start_fresh_outer_proof_on_resync: false,
            pruner: PrunerConfig::Off,
        }
    }
}

pub struct PostgresData {
    pub postgres: ContainerAsync<Postgres>,
    connection_string: String,
}

impl PostgresData {
    pub async fn create_postgres() -> Result<Arc<PostgresData>, CreatePostgresError> {
        let pg = create_postgres_container().await?;

        Ok(Arc::new(PostgresData {
            connection_string: connection_string_from_postgres_container(&pg).await?,
            postgres: pg,
        }))
    }

    /// Returns the PostgreSQL connection string.
    pub fn connection_string(&self) -> &str {
        &self.connection_string
    }
}

impl<R> RollupBuilder<R>
where
    R: FullNodeBlueprint<Native, DaService = StorableMockDaClient> + Default + 'static,
{
    pub async fn new_with_external_da(
        genesis: GenesisSource<R::Spec, R::Runtime>,
        da_config: MockDaClientConfig,
        postgres: Option<(Arc<PostgresData>, String, ConfiguredNodeRole)>,
    ) -> Self {
        let storage_path = StoragePath::Tmp(Arc::new(tempfile::tempdir().unwrap()));

        let postgres_container_opt: Option<Arc<PostgresData>> = postgres
            .as_ref()
            .map(|(postgres_container, _, _)| postgres_container.clone());

        let post_config = postgres.as_ref().map(|p| PostgresConfig {
            postgres_connection_string: p.0.connection_string.clone(),
            node_id: p.1.clone(),
            node_role: p.2,
            leader_election: Default::default(),
        });

        Self {
            genesis,
            da_config,
            config: Self::default_config(0, storage_path, post_config),
            postgres_container_opt,
            with_secondary_sequencer: None,
            exec_config: None,
        }
    }
}

impl<R> RollupBuilder<R>
where
    R: FullNodeBlueprint<Native, DaService = StorableMockDaService> + Default + 'static,
    R::Spec: Spec<Da = MockDaSpec>,
{
    /// Creates a new [`RollupBuilder`] with automatic [`StorableMockDaService`]
    /// configuration.
    pub fn new(
        genesis: GenesisSource<R::Spec, R::Runtime>,
        block_producing: BlockProducingConfig,
        finalization_blocks: u32,
    ) -> Self {
        Self::new_with_storage_path(
            genesis,
            block_producing,
            finalization_blocks,
            StoragePath::Tmp(Arc::new(tempfile::tempdir().unwrap())),
            true,
        )
    }

    /// Creates a new [`RollupBuilder`] with automatic [`StorableMockDaService`]
    /// configuration.
    pub fn new_with_storage_path(
        genesis: GenesisSource<R::Spec, R::Runtime>,
        block_producing: BlockProducingConfig,
        finalization_blocks: u32,
        storage_path: StoragePath,
        in_memory_da: bool,
    ) -> Self {
        Self::new_with_storage_path_and_exec_config(
            genesis,
            block_producing,
            finalization_blocks,
            storage_path,
            in_memory_da,
            None,
        )
    }

    /// Creates a new [`RollupBuilder`] with automatic [`StorableMockDaService`]
    /// configuration.
    pub fn new_with_storage_path_and_exec_config(
        genesis: GenesisSource<R::Spec, R::Runtime>,
        block_producing: BlockProducingConfig,
        finalization_blocks: u32,
        storage_path: StoragePath,
        in_memory_da: bool,
        exec_config: Option<<<R::Runtime as Runtime<R::Spec>>::ModuleExecutionConfig as ModuleExecutionConfig>::Input>,
    ) -> Self {
        let da_config = MockDaConfig {
            // This will be set later based on the storage path. In case of a bug,
            // SQLite will simply fail to open the file and we'll immediately get a
            // panic, so it's not dangerous.
            connection_string: if in_memory_da {
                MockDaConfig::sqlite_in_memory()
            } else {
                MockDaConfig::sqlite_in_dir(storage_path.path()).unwrap()
            },
            // This value is important and should match `examples/test-data/genesis/integration-tests/sequencer_registry.json`
            // Otherwise batches are going to be rejected in `examples/demo-rollup` tests.
            sender_address: MockAddress::new([0; 32]),
            finalization_blocks,
            block_producing,
            da_layer: None,
            randomization: None,
            failure_behavior: Default::default(),
        };

        Self {
            genesis,
            da_config,
            postgres_container_opt: None,
            config: Self::default_config(finalization_blocks, storage_path, None),
            with_secondary_sequencer: None,
            exec_config,
        }
    }

    /// Creates a new [`TestRollup`] and starts running it in a background Tokio
    /// task. See [`TestRollup`] for usage information.
    pub async fn start(self) -> anyhow::Result<TestRollup<R>> {
        let with_secondary_sequencer = self.with_secondary_sequencer;
        let storage_config = &self.config.storage.clone();
        let mut test_rollup = self.start_test_rollup().await?;

        let da_service = test_rollup.da_service.clone();

        let rollup_config = test_rollup.rollup_config.clone();
        let primary_shutdown = test_rollup.primary_shutdown.clone();
        let (secondary_test_sequencer_client, secondary_sequencer_state_sender) =
            match with_secondary_sequencer {
                Some(addr) => {
                    // We "keep" it because it is going to be deleted when the parent is deleted.
                    let second_sequencer_dir = tempfile::Builder::new()
                        .disable_cleanup(true)
                        .tempdir_in(storage_config.path())?;
                    let mut rollup_config = rollup_config.clone();
                    rollup_config.storage.path = second_sequencer_dir.path().to_path_buf();

                    let (client, sender) = Self::start_secondary_sequencer(
                        da_service.another_on_the_same_layer(addr).await,
                        rollup_config.clone(),
                        primary_shutdown.clone(),
                    )
                    .await?;
                    (Some(client), Some(sender))
                }
                None => (None, None),
            };

        test_rollup.secondary_test_sequencer_client = secondary_test_sequencer_client;
        test_rollup._secondary_sequencer_state_sender = secondary_sequencer_state_sender;

        Ok(test_rollup)
    }

    async fn start_secondary_sequencer(
        secondary_da_service: StorableMockDaService,
        rollup_config: RollupConfig<<R::Spec as Spec>::Address, R::DaService>,
        primary_shutdown: PrimaryShutdownController,
    ) -> anyhow::Result<(
        sov_api_spec::client::Client,
        watch::Sender<StateUpdateInfo<<R::Spec as Spec>::Storage>>,
    )> {
        let blueprint: R = Default::default();

        let mut storage_manager = blueprint.create_storage_manager(&rollup_config, false)?;
        let finalized_header = secondary_da_service
            .get_last_finalized_block_header()
            .await?;
        let (storage, ledger_state) = storage_manager.create_state_after(&finalized_header)?;
        let ledger_db = LedgerDb::with_reader(ledger_state)?;

        let (sync_status_sender, _) = watch::channel(SyncStatus::START);
        let da_sync_state = Arc::new(DaSyncState {
            synced_da_height: AtomicU64::new(0),
            target_da_height: AtomicU64::new(0),
            sync_status_sender,
        });

        let state_update_info = StateUpdateInfo {
            storage: storage.clone(),
            ledger_reader: ledger_db.clone_reader(),
            next_event_number: 0,
            next_tx_number: 0,
            slot_number: SlotNumber::ONE,
            latest_finalized_slot_number: SlotNumber::ONE,
            sync_status: da_sync_state.status(),
        };

        let (sender, state_update_receiver) = watch::channel(state_update_info);

        let (sequencer, _background_handles) =
            TestStatelessSequencer::<R::Runtime, R::Spec, StorableMockDaService>::create(
                secondary_da_service,
                state_update_receiver,
                da_sync_state,
                &rollup_config.storage.path,
                &rollup_config.sequencer.with_seq_config(()),
                ledger_db,
                primary_shutdown.clone(),
            )
            .await?;

        let router = SequencerApis::rest_api_server(sequencer.clone(), primary_shutdown.clone());

        let addr = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0));
        let listener = tokio::net::TcpListener::bind(addr).await?;
        let actual_address = listener.local_addr()?;
        let actual_port = actual_address.port();

        tokio::spawn(async move {
            axum::serve(
                listener,
                ServiceExt::<Request>::into_make_service_with_connect_info::<SocketAddr>(router),
            )
            .with_graceful_shutdown(async move {
                let _ = primary_shutdown.wait_for_shutdown().await;
            })
            .await
        });

        let client = sov_api_spec::client::Client::new(&format!("http://127.0.0.1:{actual_port}"));

        Ok((client, sender))
    }

    /// If rollup needs to be restarted, this needs to be activated.
    pub fn set_persistent_da(mut self) -> Self {
        // We store DA data in the same directory as the rollup data. This
        // ensures that, when reusing the same path, we restore not only node
        // data but also DA history.
        self.da_config.connection_string = MockDaConfig::sqlite_in_dir(self.config.storage.path())
            .expect("storage folder should exist by this time");
        self
    }
}

/// Represents a **running** rollup node while providing access to its
/// [`DaService`] and wallet client
/// to help run end-to-end tests against its APIs.
pub struct TestRollup<R: FullNodeBlueprint<Native>> {
    /// A wallet client that can be used to interact with the node and submit
    /// txs to the sequencer.
    pub client: NodeClient,
    /// Address of the HTTP server.
    pub http_addr: SocketAddr,
    /// The rollup config used to run the rollup.
    pub rollup_config: RollupConfig<<R::Spec as Spec>::Address, R::DaService>,
    /// Configured postgres node id for preferred-sequencer tests, if present.
    pub node_id: Option<String>,
    /// A copy of the [`DaService`]
    /// that the node uses.
    ///
    /// You can use it to query DA layer information or directly submit blobs,
    /// bypassing the sequencer.
    pub da_service:
        Arc<<R as FullNodeBlueprint<sov_modules_api::execution_mode::Native>>::DaService>,
    /// Allows programmatically initialize shutdown of the test-rollup.
    /// Used for checking graceful shutdown and restart.
    pub primary_shutdown: PrimaryShutdownController,
    /// Used for cleanup/shutdown logic.
    pub rollup_task: JoinHandle<anyhow::Result<()>>,
    /// For optional handles to background tasks.
    pub other_handles: Vec<BackgroundHandle<()>>,
    /// In case the rollup was started with a secondary sequencer, this is the
    /// client that can be used to submit transactions.
    pub secondary_test_sequencer_client: Option<sov_api_spec::client::Client>,
    #[allow(missing_docs)]
    pub builder: RollupBuilder<R>,
    // Keep it open, so the secondary sequencer runs without errors
    #[allow(dead_code)]
    _secondary_sequencer_state_sender:
        Option<watch::Sender<StateUpdateInfo<<R::Spec as Spec>::Storage>>>,
    _shutdown_on_drop: ShutdownOnDrop,
    /// Next nonce per user for [`Self::submit`], seeded lazily from the rollup's dedup endpoint.
    nonces: tokio::sync::Mutex<std::collections::BTreeMap<CredentialId, u64>>,
}

/// A transaction that the node has executed, as returned by [`TestRollup::submit_and_wait_included`].
pub struct IncludedTx<R: FullNodeBlueprint<Native>> {
    #[allow(missing_docs)]
    pub tx_hash: TxHash,
    #[allow(missing_docs)]
    pub receipt: ApiTxEffect<TxReceiptContents<R::Spec>>,
    /// The events emitted by the transaction, in emission order.
    pub events: Vec<<R::Runtime as RuntimeEventProcessor>::RuntimeEvent>,
}

/// Triggers the rollup's primary shutdown when the owning [`TestRollup`] is dropped.
///
/// Lives in a field rather than as `impl Drop for TestRollup`, so callers can still move
/// fields like `rollup_task` out of a `TestRollup`. Dropping only sends the signal; use
/// [`TestRollup::shutdown`] to wait for the node to stop.
struct ShutdownOnDrop(PrimaryShutdownController);

impl Drop for ShutdownOnDrop {
    fn drop(&mut self) {
        if !self.0.is_triggered() {
            self.0.shutdown();
        }
    }
}

impl<R> TestRollup<R>
where
    R: FullNodeBlueprint<Native> + Default + 'static,
{
    /// Default timeout for polling operations in seconds.
    pub const POLLING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

    /// Helper to get api_client
    pub fn api_client(&self) -> &sov_api_spec::client::Client {
        &self.client.client
    }

    /// Waits for the rollup to shutdown.
    pub async fn wait_for_rollup_to_shutdown(self, t: tokio::time::Duration) -> RollupBuilder<R> {
        timeout(t, self.rollup_task)
            .await
            .expect("Failed to join rollup task before timeout.")
            .expect("Rollup task panicked.")
            .expect("Rollup execution returned an error.");

        self.builder
    }

    /// Waits for the rollup to shutdown without panicking on timeout.
    ///
    /// Unlike [`Self::wait_for_rollup_to_shutdown`], this method returns an error when the
    /// timeout elapses. Useful in flaky-test diagnostics where we want to gather additional
    /// node state before failing the test.
    pub async fn try_wait_for_rollup_to_shutdown(
        &mut self,
        t: tokio::time::Duration,
    ) -> anyhow::Result<()> {
        let join_result = timeout(t, &mut self.rollup_task)
            .await
            .with_context(|| format!("Failed to join rollup task before timeout after {t:?}"))?;
        let join_result = join_result.context("Rollup task panicked.")?;
        join_result.context("Rollup execution returned an error.")
    }

    /// Waits for the rollup to shutdown.
    pub async fn wait_for_rollup_to_shutdown_with_result(
        self,
        t: tokio::time::Duration,
    ) -> anyhow::Result<()> {
        timeout(t, self.rollup_task)
            .await
            .expect("Failed to join rollup task before timeout.")
            .expect("Rollup task panicked.")
    }

    /// Waits for the rollup to shutdown.
    pub async fn wait_for_rollup_to_crash(self, t: tokio::time::Duration) -> anyhow::Result<()> {
        timeout(t, self.rollup_task)
            .await
            .expect("Failed to join rollup task before timeout.")
            .expect_err("Rollup task should have crashed");
        Ok(())
    }

    /// Waits for the rollup to crash and verifies the panic message contains the expected substring.
    ///
    /// This provides stronger guarantee that the crash was due to the expected condition, not some
    /// unrelated bug. Useful in crash resilience tests where we intentionally trigger panics.
    ///
    /// # Arguments
    /// * `t` - Timeout duration
    /// * `expected_panic_substring` - String that must appear in the panic message
    ///   (e.g., `CommitFaultInjectionLocation` variant name)
    ///
    /// # Errors
    /// - If the task doesn't crash within the timeout
    /// - If the task completes successfully instead of panicking
    /// - If the panic message doesn't contain the expected substring
    pub async fn wait_for_rollup_to_crash_with_expected_panic(
        self,
        t: Duration,
        expected_panic_substring: &str,
    ) -> anyhow::Result<()> {
        let result = timeout(t, self.rollup_task)
            .await
            .expect("Failed to join rollup task before timeout.");

        match result {
            Err(join_error) if join_error.is_panic() => {
                let panic_payload = join_error.into_panic();
                let panic_message = if let Some(msg) = panic_payload.downcast_ref::<&str>() {
                    (*msg).to_string()
                } else if let Some(msg) = panic_payload.downcast_ref::<String>() {
                    msg.clone()
                } else {
                    anyhow::bail!("Panic payload is not a string type");
                };

                anyhow::ensure!(
                    panic_message.contains(expected_panic_substring),
                    "Panic message doesn't match expected crash.\n\
                     Expected to contain: {expected_panic_substring}\n\
                     Actual panic message: {panic_message}",
                );
                Ok(())
            }
            Err(join_error) => {
                anyhow::bail!("Task did not panic, but failed with: {join_error}");
            }
            Ok(Ok(())) => {
                anyhow::bail!("Task completed successfully, expected crash");
            }
            Ok(Err(e)) => {
                anyhow::bail!("Task returned error instead of panicking: {e}");
            }
        }
    }

    /// Shuts down the rollup and waits for all background tasks to finish.
    pub async fn shutdown(self) -> anyhow::Result<RollupBuilder<R>> {
        self.primary_shutdown.shutdown();
        self.rollup_task.await.expect("Can't join rollup task")?;

        for handle in self.other_handles {
            handle.await.expect("Can't join other handles");
        }

        Ok(self.builder)
    }

    /// Returns true if any of the rollup tasks have finished.
    pub fn is_rollup_crashed(&self) -> bool {
        if self.rollup_task.is_finished() {
            return true;
        }

        self.other_handles.iter().any(|handle| handle.is_finished())
    }

    /// Force closes the current batch.
    pub async fn force_close_batch(&self) -> anyhow::Result<()> {
        self.client
            .http_post("/sequencer/test-utils/force-close-batch")
            .await?;
        Ok(())
    }

    /// Force closes the current batch and waits until the blob sender reports a blob as published
    /// to DA. The current batch must be non-empty, otherwise no blob is sent and this times out
    /// after [`Self::POLLING_TIMEOUT`].
    pub async fn force_close_batch_and_wait_for_publication(&self) -> anyhow::Result<()> {
        let mut statuses = self.subscribe_to_blobs_from_blob_sender().await?;
        self.force_close_batch().await?;
        timeout(Self::POLLING_TIMEOUT, async {
            loop {
                let status = statuses
                    .next()
                    .await
                    .context("BlobSender status stream closed before the batch was published")??;
                if matches!(
                    status.blob_submission_status,
                    BlobSubmissionStatus::Published { .. }
                ) {
                    return Ok(());
                }
            }
        })
        .await
        .context("Timed out waiting for the closed batch to be published to DA")?
    }

    /// Subscribe to state update completion notifications.
    pub async fn subscribe_state_updates(&self) -> WsSubscription<StateUpdateNotification> {
        self.client
            .client
            .subscribe_to_ws::<StateUpdateNotification>("/sequencer/test-utils/state-updates/ws")
            .await
    }

    /// Subscribe to forced batch notifications.
    pub async fn subscribe_forced_tx_batches(&self) -> WsSubscription<ForcedTxBatchNotification> {
        self.client
            .client
            .subscribe_to_ws::<ForcedTxBatchNotification>(
                "/sequencer/test-utils/forced-tx-batch-notifier/ws",
            )
            .await
    }

    /// Subscribe to blobs from the blob sender.
    pub async fn subscribe_to_blobs_from_blob_sender(
        &self,
    ) -> WsSubscription<BlobExecutionStatus<MockDaSpec>> {
        self.client
            .client
            .subscribe_to_ws::<BlobExecutionStatus<MockDaSpec>>("/sequencer/test-utils/blobs/ws")
            .await
    }

    /// Checks if the sequencer is ready without waiting.
    pub async fn is_sequencer_ready(&self) -> bool {
        match self.client.client.is_ready().await {
            Ok(_) => true,
            Err(error) => {
                tracing::debug!(?error, "Sequencer is not ready");
                false
            }
        }
    }

    /// Check if the sequencer is recovering.
    pub async fn is_sequencer_recovering(&self) -> bool {
        let is_ready = self.client.client.is_ready().await;

        if let Err(err) = is_ready {
            err.to_string()
                .contains("The preferred sequencer is recovering from downtime")
        } else {
            false
        }
    }

    /// Returns the current sequencer role.
    pub async fn sequencer_role(&self) -> anyhow::Result<SequencerRole> {
        self.client.query_rest_endpoint("/sequencer/role").await
    }

    /// Polls the sequencer until is_ready() returns Err(). Useful when you expect the sequencer to
    /// go into resync/recovery/startup mode, to avoid wait_for_sequencer_ready() from resolving
    /// _before_ the sequencer becomes unready.
    ///
    /// Times out after TestRollup::POLLING_TIMEOUT seconds.
    pub async fn wait_for_sequencer_not_ready(&self) -> anyhow::Result<()> {
        self.wait_for_sequencer_state(false).await
    }

    /// Polls the sequencer until is_ready() returns Ok(()).
    ///
    /// Times out after TestRollup::POLLING_TIMEOUT seconds.
    pub async fn wait_for_sequencer_ready(&self) -> anyhow::Result<()> {
        self.wait_for_sequencer_state(true).await
    }

    /// Polls the sequencer until it enters recovery mode.
    ///
    /// Times out after TestRollup::POLLING_TIMEOUT seconds.
    pub async fn wait_for_sequencer_recovering(&self) -> anyhow::Result<()> {
        self.wait_for_condition(
            || async { Ok(self.is_sequencer_recovering().await) },
            "sequencer to enter recovery",
        )
        .await
    }

    /// Checks if the sequencer is not ready specifically because it is syncing, i.e. its node has
    /// fallen behind the DA head (see `SequencerNotReadyDetails::Syncing`).
    pub async fn is_sequencer_syncing(&self) -> bool {
        match self.client.client.is_ready().await {
            Err(err) => err.to_string().contains("fell out of sync"),
            Ok(_) => false,
        }
    }

    /// Polls the sequencer until it reports the syncing (node-behind) not-ready reason.
    ///
    /// Times out after TestRollup::POLLING_TIMEOUT seconds. Fails fast if the rollup crashes (see
    /// [`TestRollup::wait_for_condition`]).
    pub async fn wait_for_sequencer_syncing(&self) -> anyhow::Result<()> {
        self.wait_for_condition(
            || async { Ok(self.is_sequencer_syncing().await) },
            "sequencer to enter syncing",
        )
        .await
    }

    /// Generic helper for waiting on a condition with timeout and polling.
    ///  * condition_string: inserted into "Timeout waiting for {condition_string}", format accordingly
    pub async fn wait_for_condition<F, Fut>(
        &self,
        mut condition_check: F,
        condition_string: &str,
    ) -> anyhow::Result<()>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<bool>>,
    {
        let wait_loop = async {
            loop {
                // Fail fast if the rollup crashed instead of reaching the awaited condition, so a
                // regression surfaces as a clear crash error rather than waiting out the timeout.
                anyhow::ensure!(
                    !self.is_rollup_crashed(),
                    "rollup crashed while waiting for {}",
                    condition_string
                );
                match condition_check().await {
                    Ok(true) => return Ok(()),
                    Ok(false) => tokio::time::sleep(Duration::from_millis(100)).await,
                    Err(e) => return Err(e),
                }
            }
        };

        timeout(Self::POLLING_TIMEOUT, wait_loop)
            .await
            .with_context(|| {
                format!(
                    "Timeout waiting for {condition_string} after {:?}",
                    Self::POLLING_TIMEOUT
                )
            })?
    }

    /// Helper that waits for the sequencer to reach either a ready or un-ready state.
    async fn wait_for_sequencer_state(&self, wait_for_ready: bool) -> anyhow::Result<()> {
        let condition_name = if wait_for_ready {
            "sequencer to be ready"
        } else {
            "sequencer to be not-ready"
        };
        self.wait_for_condition(
            || async { Ok(self.is_sequencer_ready().await == wait_for_ready) },
            condition_name,
        )
        .await
    }

    /// Waits for the node to finish syncing with the DA layer.
    ///
    /// Times out after TestRollup::POLLING_TIMEOUT seconds.
    pub async fn wait_for_node_synced(&self) -> anyhow::Result<()> {
        self.wait_for_condition(
            || async {
                let response = self.client.client.get_sync_status().await?;
                Ok(matches!(
                    response.into_inner(),
                    sov_api_spec::types::SyncStatus::Synced { .. }
                ))
            },
            "node to sync",
        )
        .await
    }

    /// Pauses batch production for the preferred sequencer.
    ///
    /// Transactions accepted by the preferred sequencer after this call (and
    /// before [`TestRollup::resume_preferred_batches`]) will all be part of the
    /// same batch.
    ///
    /// Only this rollup's sequencer is paused; other nodes in the same process keep producing
    /// batches.
    pub async fn pause_preferred_batches(&self) {
        self.set_update_state_paused(true).await;
    }

    /// Same as [`TestRollup::pause_preferred_batches`].
    pub async fn pause_preferred_batches_for_node(&self) {
        self.pause_preferred_batches().await;
    }

    async fn set_update_state_paused(&self, paused: bool) -> bool {
        let path = if paused {
            "/sequencer/test-utils/pause-update-state"
        } else {
            "/sequencer/test-utils/resume-update-state"
        };
        let response = self
            .client
            .http_post(path)
            .await
            .unwrap_or_else(|e| panic!("POST {path} failed: {e}"));
        serde_json::from_str(&response)
            .unwrap_or_else(|e| panic!("POST {path} returned {response:?}, expected a bool: {e}"))
    }

    /// Pauses preferred batch production and waits until the sequencer confirms
    /// that at least one state update was skipped because of the pause flag.
    ///
    /// This is stronger than a timing-based wait because it relies on an explicit
    /// test notification from the update-state loop.
    pub async fn pause_preferred_batches_and_wait(&self) -> anyhow::Result<()> {
        let mut updates = self
            .subscribe_state_updates()
            .await
            .map_err(anyhow::Error::from)?;
        self.pause_preferred_batches().await;

        let wait_loop = async {
            loop {
                let Some(next) = updates.next().await else {
                    return Err(anyhow::anyhow!(
                        "state update subscription closed while waiting for pause acknowledgment"
                    ));
                };
                let notification = next?;
                if notification.update_skipped_due_to_pause {
                    return Ok(());
                }
            }
        };

        timeout(Self::POLLING_TIMEOUT, wait_loop)
            .await
            .with_context(|| {
                format!(
                    "Timeout waiting for pause acknowledgment after {:?}",
                    Self::POLLING_TIMEOUT
                )
            })?
    }

    /// Resumes batch production after [`TestRollup::pause_preferred_batches`].
    ///
    /// Note: calling this method MAY NOT immediately produce a batch.
    pub async fn resume_preferred_batches(&self) {
        assert!(
            self.set_update_state_paused(false).await,
            "Resuming but it was never paused in the first place",
        );
    }

    /// Same as [`TestRollup::resume_preferred_batches`].
    pub async fn resume_preferred_batches_for_node(&self) {
        self.resume_preferred_batches().await;
    }

    pub async fn height(&self) -> RollupHeight {
        get_height(&self.client).await.unwrap()
    }

    /// Wait until sequencer reaches a specific height.
    /// Panics after [`Self::POLLING_TIMEOUT`].
    pub async fn wait_for_height(&self, height: u64) {
        let mut current_height = get_height(&self.client).await.unwrap();
        let wait_loop = async {
            while current_height.get() < height {
                tokio::time::sleep(Duration::from_millis(100)).await;
                current_height = get_height(&self.client).await.unwrap();
            }
        };
        if timeout(Self::POLLING_TIMEOUT, wait_loop).await.is_err() {
            panic!(
                "Rollup did not reach height {height} within {:?}; last observed height: {}",
                Self::POLLING_TIMEOUT,
                current_height.get()
            );
        }
    }

    /// Waits until the rollup_height advances by `delta`.
    /// Note that the rollup_height remains the same while DA is progressing if no batches are being created.
    pub async fn wait_for_rollup_height_advance_by(&self, delta: u64) {
        let current_height = get_height(&self.client).await.unwrap();
        let end_height = current_height.get() + delta;
        self.wait_for_height(end_height).await;
    }

    pub async fn send_tx_to_sequencer(
        &self,
        tx: &Transaction<R::Runtime, R::Spec>,
    ) -> Result<TxInfoWithConfirmation, anyhow::Error> {
        let resp = self.client.client.send_tx_to_sequencer(&tx).await?;
        Ok(resp.into_inner())
    }

    /// Signs `msg` as `user` with the user's next nonce and sends it to the sequencer.
    ///
    /// The first submission for a user reads its next nonce from the rollup's dedup endpoint,
    /// so nonces used before this [`TestRollup`] was started are respected. The nonce only
    /// advances when the sequencer accepts the transaction.
    pub async fn submit(
        &self,
        user: &TestUser<R::Spec>,
        msg: <R::Runtime as DispatchCall>::Decodable,
    ) -> anyhow::Result<TxInfoWithConfirmation> {
        let credential_id = user.credential_id();
        let mut nonces = self.nonces.lock().await;
        let nonce = match nonces.get(&credential_id) {
            Some(nonce) => *nonce,
            None => self.client.client.get_next_nonce(&credential_id).await?,
        };
        let tx = default_test_signed_transaction_with_nonce::<R::Runtime, R::Spec>(
            user.private_key(),
            &msg,
            nonce,
            &<R::Runtime as Runtime<R::Spec>>::chain_hash(),
        );
        let info = self.send_tx_to_sequencer(&tx).await?;
        nonces.insert(credential_id, nonce + 1);
        Ok(info)
    }

    /// Returns the transaction from the node's ledger, or `None` if the node hasn't executed it yet.
    async fn included_tx(&self, tx_hash: TxHash) -> anyhow::Result<Option<IncludedTx<R>>> {
        let tx = match self
            .api_client()
            .get_tx_by_id(
                &types::IntOrHash::Hash(types::Hash::from_str(&tx_hash.to_string())?),
                Some(types::GetTxByIdChildren::X1),
            )
            .await
        {
            Ok(tx) => tx.into_inner(),
            Err(sov_api_spec::Error::ErrorResponse(resp))
                if resp.status() == reqwest::StatusCode::NOT_FOUND =>
            {
                return Ok(None)
            }
            Err(e) => return Err(e.into()),
        };
        let receipt = serde_json::from_value(serde_json::to_value(tx.receipt)?)?;
        let events = tx
            .events
            .into_iter()
            .map(|event| {
                let decoded: <R::Runtime as RuntimeEventProcessor>::RuntimeEvent =
                    serde_json::from_value(serde_json::Value::Object(event.value))?;
                // The runtime event enum is `#[serde(untagged)]`, so a payload that fits several
                // modules' events decodes as the first one.
                anyhow::ensure!(
                    decoded.module_name() == event.module.name,
                    "Event from module {} decoded as an event of module {}",
                    event.module.name,
                    decoded.module_name()
                );
                Ok(decoded)
            })
            .collect::<anyhow::Result<_>>()?;
        Ok(Some(IncludedTx {
            tx_hash,
            receipt,
            events,
        }))
    }

    pub async fn subscribe_finalized_slots(&self) -> WsSubscription<types::Slot> {
        self.client.client.subscribe_finalized_slots().await
    }

    pub async fn subscribe_aggregated_proof(&self) -> WsSubscription<types::AggregatedProof> {
        self.client.client.subscribe_aggregated_proof().await
    }
}

impl<R> TestRollup<R>
where
    R: FullNodeBlueprint<Native, DaService = StorableMockDaService> + Default + 'static,
    R::Spec: Spec<Da = MockDaSpec>,
{
    /// Restarts the rollup.
    pub async fn restart(self) -> anyhow::Result<Self> {
        self.restart_with_heights(None, None).await
    }

    /// Restarts the rollup. With an option to stop at a specific height.
    pub async fn restart_with_heights(
        self,
        start_at_height: Option<RollupHeight>,
        stop_at_height: Option<RollupHeight>,
    ) -> anyhow::Result<Self> {
        let builder = self.shutdown().await?;
        let in_memory = MockDaConfig::sqlite_in_memory();
        if builder.da_config.connection_string.contains(&in_memory) {
            anyhow::bail!("Cannot restart in-memory DA, call `set_persistent_da` on RollupBuilder before starting");
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let builder = builder.set_config(|c| {
            c.start_at_rollup_height = start_at_height;
            c.stop_at_rollup_height = stop_at_height;
        });
        let rollup = builder.start().await?;
        Ok(rollup)
    }

    pub async fn produce_enough_finalized_slots(&self) {
        // We do we need slot?
        let mut slot_subscription = self.api_client().subscribe_slots().await.unwrap();
        let finalization_blocks = self.rollup_config.da.finalization_blocks;
        self.da_service
            .produce_n_blocks_now(finalization_blocks as usize)
            .await
            .expect("Failed to produce finalization blocks");
        self.wait_for_node_synced().await.unwrap();
        // Extra
        let ideal_lag = match &self.rollup_config.sequencer.sequencer_kind_config {
            SequencerKindConfig::Standard(_) => 5,
            SequencerKindConfig::Preferred(c) => c.ideal_lag_behind_finalized_slot,
        }
        .saturating_add(2);
        self.tenderly_produce_blocks(ideal_lag as usize)
            .await
            .unwrap();

        for _ in 0..finalization_blocks {
            let _slot = tokio::time::timeout(
                std::time::Duration::from_millis(3000),
                slot_subscription.next(),
            )
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        }
    }

    /// Produces DA blocks and scans new batch blobs until every hash in `tx_hashes` has been
    /// published in a preferred-sequencer batch, returning the published txs keyed by hash.
    ///
    /// Hashes are computed with the blueprint runtime's transaction authenticator.
    /// Scanning starts after `last_checked_height`. Panics if `timeout` elapses first, or if a
    /// requested tx is published more than once within the scanned blocks.
    pub async fn wait_for_txs_on_da(
        &self,
        tx_hashes: &std::collections::BTreeSet<TxHash>,
        mut last_checked_height: u64,
        timeout: Duration,
    ) -> anyhow::Result<std::collections::BTreeMap<TxHash, FullyBakedTx>> {
        tokio::time::timeout(timeout, async {
            let mut found = std::collections::BTreeMap::new();
            loop {
                self.da_service.produce_block_now().await?;
                let head_height = self.da_service.get_head_block_header().await?.height;
                for height in last_checked_height + 1..=head_height {
                    let mut block = self.da_service.get_block_at(height).await?;
                    for blob in block.batch_blobs.iter_mut() {
                        let batch = PreferredBatchData::try_from_slice(blob.full_data())?;
                        for tx in batch.data.iter() {
                            let tx_hash = <<R::Runtime as sov_modules_api::Runtime<R::Spec>>::Auth
                                as TransactionAuthenticator<R::Spec>>::compute_tx_hash(tx)?;
                            if tx_hashes.contains(&tx_hash) {
                                let previous = found.insert(tx_hash, tx.clone());
                                assert!(
                                    previous.is_none(),
                                    "tx {tx_hash} was published more than once on the DA layer"
                                );
                            }
                        }
                    }
                }
                if found.len() == tx_hashes.len() {
                    return Ok(found);
                }
                last_checked_height = head_height;
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("timed out waiting for the submitted txs to be published on the DA layer")
    }

    /// Like [`Self::submit`], then waits until the node has executed the transaction and returns
    /// its receipt and events from the ledger.
    ///
    /// With [`BlockProducingConfig::Manual`] this drives inclusion itself: it closes the preferred
    /// sequencer's batch, waits for the blob to be published, then produces one DA block at a time
    /// until the node has executed the transaction. Otherwise it only waits for new slots.
    /// Panics after [`TestRollup::POLLING_TIMEOUT`].
    pub async fn submit_and_wait_included(
        &self,
        user: &TestUser<R::Spec>,
        msg: <R::Runtime as DispatchCall>::Decodable,
    ) -> anyhow::Result<IncludedTx<R>> {
        let manual = matches!(
            self.rollup_config.da.block_producing,
            BlockProducingConfig::Manual
        );
        let preferred = matches!(
            self.rollup_config.sequencer.sequencer_kind_config,
            SequencerKindConfig::Preferred(_)
        );
        // Subscribe before submitting, so neither the slot nor the blob publication can be missed.
        let mut slots = self.api_client().subscribe_slots().await?;
        let mut blobs = if manual && preferred {
            Some(self.subscribe_to_blobs_from_blob_sender().await?)
        } else {
            None
        };

        let info = self.submit(user, msg).await?;
        let tx_hash = TxHash::from_str(&info.id.to_string())?;

        timeout(Self::POLLING_TIMEOUT, async {
            if let Some(blobs) = blobs.as_mut() {
                self.force_close_batch().await?;
                // The batch may already have been closed automatically, in which case this
                // observes that publication instead.
                loop {
                    let status = blobs.next().await.context(
                        "BlobSender status stream closed before the batch was published",
                    )??;
                    if matches!(
                        status.blob_submission_status,
                        BlobSubmissionStatus::Published { .. }
                    ) {
                        break;
                    }
                }
            }
            loop {
                if let Some(included) = self.included_tx(tx_hash).await? {
                    return Ok(included);
                }
                if manual {
                    self.da_service.produce_block_now().await?;
                }
                slots
                    .next()
                    .await
                    .context("Slot subscription closed before the transaction was included")??;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "Transaction {tx_hash} was not included within {:?}",
                Self::POLLING_TIMEOUT
            )
        })
    }

    /// Produce DA blocks, but wait enough time in between, that finalized header poller sees each of them.
    pub async fn tenderly_produce_blocks(&self, n: usize) -> anyhow::Result<()> {
        let da_polling_interval =
            Duration::from_millis(self.rollup_config.runner.da_polling_interval_ms);
        let pause_between = da_polling_interval * 2;
        for _ in 0..n {
            self.da_service.produce_block_now().await?;
            tokio::time::sleep(pause_between).await;
        }
        Ok(())
    }
}

/// Reads and parses a private key from the test data directory.
pub fn read_private_key<S: Spec>(suffix: &str) -> PrivateKeyAndAddress<S> {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();

    let private_keys_dir = Path::new(&manifest_dir).join("../test-data/keys");

    let data = std::fs::read_to_string(private_keys_dir.join(suffix))
        .expect("Unable to read file to string");

    let key_and_address: PrivateKeyAndAddress<S> =
        serde_json::from_str(&data).unwrap_or_else(|_| {
            panic!("Unable to convert data {} to PrivateKeyAndAddress", &data);
        });

    assert!(
        key_and_address.is_matching_to_default(),
        "Inconsistent key data"
    );

    key_and_address
}

/// Get rollup height
pub async fn get_height(client: &NodeClient) -> anyhow::Result<RollupHeight> {
    #[derive(Deserialize, Debug)]
    struct Data {
        value: (u64, u64),
    }

    let url = "/modules/chain-state/state/current-heights";
    let response = client.http_get(url).await?;
    let heights: Data = serde_json::from_str(&response)?;
    Ok(RollupHeight::new(heights.value.0))
}

/// Awaits the next item of `stream`, panicking if none arrives within `d` or the stream ends.
///
/// Not an `async fn`, so that `#[track_caller]` can record the call site for the panic message.
#[track_caller]
pub fn next_within<'a, S: tokio_stream::Stream + Unpin>(
    stream: &'a mut S,
    d: Duration,
) -> impl std::future::Future<Output = S::Item> + 'a {
    let caller = std::panic::Location::caller();
    async move {
        match timeout(d, stream.next()).await {
            Ok(Some(item)) => item,
            Ok(None) => panic!("stream ended before yielding an item (awaited at {caller})"),
            Err(_) => panic!("no stream item within {d:?} (awaited at {caller})"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[should_panic(expected = "no stream item within 10ms")]
    async fn next_within_panics_on_timeout() {
        next_within(
            &mut tokio_stream::pending::<()>(),
            Duration::from_millis(10),
        )
        .await;
    }

    #[tokio::test]
    #[should_panic(expected = "stream ended before yielding an item")]
    async fn next_within_panics_when_stream_ends() {
        next_within(&mut tokio_stream::empty::<()>(), Duration::from_secs(60)).await;
    }
}
