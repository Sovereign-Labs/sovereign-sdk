use std::num::NonZero;
use std::path::Path;

use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sov_db::config::RollupDbConfig;
use sov_rollup_interface::node::da::DaService;

use crate::sequencer::{SeqConfigExtension, SequencerConfig, SequencerKindConfig};

pub const DEFAULT_CONCURRENT_SYNC_TASKS: u8 = 5;

/// Configuration for StateTransitionRunner.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunnerConfig {
    /// Polling interval for the DA service to check the sync status (in milliseconds).
    pub da_polling_interval_ms: u64,
    /// HTTP Server configuration: On this socket REST API and RPC endpoints are going to listen.
    pub http_config: HttpServerConfig,
    /// How many concurrent tasks to prefetch DA block during sync.
    #[serde(default = "default_concurrent_sync_tasks")]
    pub concurrent_sync_tasks: u8,
    /// How many blocks maximum will be stored in memory.
    /// It affects total concurrent requests done do DA service.
    /// It should be larger than `concurrent_sync_tasks`.
    #[serde(default = "default_prefetch_blocks_capacity")]
    pub pre_fetched_blocks_capacity: NonZero<usize>,
    /// Whether to save transaction bodies to the database.
    #[serde(default)]
    pub save_tx_bodies: bool,
}

fn default_concurrent_sync_tasks() -> u8 {
    5
}

fn default_prefetch_blocks_capacity() -> NonZero<usize> {
    NonZero::new(20).unwrap()
}

/// Configuration for HTTP server(s) exposed by the node.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct HttpServerConfig {
    /// Server host.
    pub bind_host: String,
    /// Server port.
    pub bind_port: u16,
    /// The fully qualified public name of the server, in case the rollup node is running behind a proxy.
    /// For instance:
    /// ```toml
    /// public_address = "https://rollup.example.com"
    /// ```
    pub public_address: Option<String>,
    /// Enable or disable CORS policy headers. Enabled by default.
    #[serde(default)]
    pub cors: CorsConfiguration,
    /// Maximum size in bytes of a single JSON-RPC response. Requests whose response would
    /// exceed this fail with a "Response is too big" error. Defaults to 10 MiB.
    #[serde(default = "default_max_rpc_response_body_size")]
    pub max_rpc_response_body_size: u32,
    /// Maximum time in seconds to serve a single REST request, JSON-RPC call or JSON-RPC batch.
    /// Requests that take longer fail with a timeout error: HTTP 504 for REST, and JSON-RPC error
    /// -32002 for JSON-RPC. The timeout stops work only at an `.await`. Synchronous JSON-RPC
    /// methods, CPU-bound code and work on another task (such as `spawn_blocking`) run to
    /// completion. Subscription calls and transaction submissions are not timed out. The same
    /// value is also the idle timeout for JSON-RPC HTTP request bodies: a body that sends nothing
    /// for this long fails with HTTP 500. The whole request body of a REST transaction submission
    /// must arrive within this time, or the request fails with HTTP 408. Defaults to 30 seconds.
    #[serde(default = "default_request_timeout_secs")]
    pub request_timeout_secs: NonZero<u64>,
    /// Maximum number of concurrent WebSocket subscriptions on the REST API of this node
    /// (sequencer, ledger and module subscription routes together). A subscription over the
    /// limit receives a JSON error object with status 503 and is then closed with WebSocket
    /// close code 1013. The JSON-RPC WebSocket at `/rpc` and `/sequencer/txs/submit/ws` are
    /// not counted. `0` refuses all subscriptions. Defaults to 256.
    #[serde(default = "default_max_ws_subscriptions")]
    pub max_ws_subscriptions: u32,
    /// Maximum number of concurrent WebSocket subscriptions that replay history
    /// (`/sequencer/txs/ws` with `start_from`). Each one also counts against
    /// `max_ws_subscriptions`, and keeps its slot until the connection closes. `0` refuses
    /// all subscriptions with `start_from`. Defaults to 8.
    #[serde(default = "default_max_ws_backfill_subscriptions")]
    pub max_ws_backfill_subscriptions: u32,
}

fn default_max_rpc_response_body_size() -> u32 {
    10 * 1024 * 1024
}

fn default_request_timeout_secs() -> NonZero<u64> {
    NonZero::new(30).unwrap()
}

fn default_max_ws_subscriptions() -> u32 {
    256
}

fn default_max_ws_backfill_subscriptions() -> u32 {
    8
}

/// See [`HttpServerConfig::cors`].
///
/// # Default
///
/// Cross-origin resource sharing (CORS) makes local development easier, so it's enabled by default
///
/// In production, one may want to disable it and let your reverse proxy
/// handle CORS instead.
/// Security note:
/// Allowing CORS in production allows making requests to rollup node any website on the Internet.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CorsConfiguration {
    /// Enables CORS with a permissive policy, intended for local development.
    #[default]
    Permissive,
    /// Disables CORS.
    Restrictive,
}

impl HttpServerConfig {
    /// Creates an [`HttpServerConfig`] that requests the operating system to bind to any available port.
    /// Useful for testing as it prevents multiple threads from binding to the same port.
    pub fn localhost_on_free_port() -> Self {
        Self::localhost_on_port(0)
    }

    /// Creates an [`HttpServerConfig`] that listens on the provided port using sensible defaults
    /// for local testing.
    pub fn localhost_on_port(port: u16) -> Self {
        HttpServerConfig {
            bind_host: "127.0.0.1".to_string(),
            bind_port: port,
            public_address: None,
            cors: CorsConfiguration::Permissive,
            max_rpc_response_body_size: default_max_rpc_response_body_size(),
            request_timeout_secs: default_request_timeout_secs(),
            max_ws_subscriptions: default_max_ws_subscriptions(),
            max_ws_backfill_subscriptions: default_max_ws_backfill_subscriptions(),
        }
    }

    /// Creates an [`HttpServerConfig`] that listens on provided host and port,
    /// using sensible default for local testing
    pub fn on_host_port(host: impl Into<String>, port: u16) -> Self {
        HttpServerConfig {
            bind_host: host.into(),
            bind_port: port,
            public_address: None,
            cors: CorsConfiguration::Permissive,
            max_rpc_response_body_size: default_max_rpc_response_body_size(),
            request_timeout_secs: default_request_timeout_secs(),
            max_ws_subscriptions: default_max_ws_subscriptions(),
            max_ws_backfill_subscriptions: default_max_ws_backfill_subscriptions(),
        }
    }

    /// Creates socket address from this config.
    pub fn socket_address(&self) -> anyhow::Result<std::net::SocketAddr> {
        Ok(std::net::SocketAddr::new(
            self.bind_host.parse()?,
            self.bind_port,
        ))
    }
}

/// Prover service configuration.
#[derive(Debug, Clone, Deserialize, Serialize, Copy, PartialEq, Eq, JsonSchema)]
pub struct ProofManagerConfig<Address> {
    /// The "distance" measured in the number of blocks between two consecutive aggregated proofs.
    pub aggregated_proof_block_jump: NonZero<usize>,
    /// The prover receives rewards to this address.
    pub prover_address: Address,
    /// A number of state transition info entries are allowed to be stored in the database.
    /// When the number is exceeded, older entries are removed.
    pub max_number_of_transitions_in_db: NonZero<u64>,
    /// A number of state transition info entries are allowed to be kept in memory.
    /// If the number is exceeded, rollup execution will be blocked until provers cathes up.
    pub max_number_of_transitions_in_memory: NonZero<u64>,
    /// When true, proofs are submitted as each block arrives.
    /// When false, submission is deferred until the batch is full, then submitted concurrently.
    #[serde(default = "default_eager_proof_submission")]
    pub eager_proof_submission: bool,
    /// Override for the number of prover threads. When `None`, defaults to
    /// `2 * aggregated_proof_block_jump + 1`, which covers inner proofs for
    /// the current and next batch plus one outer-aggregation worker.
    #[serde(default)]
    pub prover_thread_count_override: Option<NonZero<usize>>,
    /// Maximum number of completed aggregation windows that can be buffered in
    /// memory between the intake task and the aggregator task. When the
    /// aggregator falls behind by this many windows, intake stalls and
    /// back-pressure propagates upstream.
    pub max_number_of_aggregated_proofs_in_memory: NonZero<usize>,
    /// Maximum number of proof blobs sent in parallel. Batch blobs are not
    /// counted against this limit.
    pub max_concurrent_proof_blobs: usize,
}

fn default_eager_proof_submission() -> bool {
    true
}

impl<Address> ProofManagerConfig<Address> {
    /// Number of prover threads.
    pub fn prover_thread_count(&self) -> usize {
        self.prover_thread_count_override
            .map(|n| n.get())
            .unwrap_or_else(|| 2 * self.aggregated_proof_block_jump.get() + 1)
    }
}

/// Rollup Configuration
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(
    bound = "Address: JsonSchema, Da: DaService, M: JsonSchema",
    rename = "RollupConfig"
)]
#[serde(deny_unknown_fields)]
pub struct RollupConfig<Address: Copy, Da: DaService, M> {
    /// Currently rollup config runner only supports storage path parameter
    pub storage: RollupDbConfig,
    /// Runner own configuration.
    pub runner: RunnerConfig,
    /// Data Availability service configuration.
    pub da: Da::Config,
    /// Proof manager configuration. Required for `zk` and `optimistic` rollups,
    /// optional for `operator` rollups.
    #[serde(default = "Option::<ProofManagerConfig<Address>>::default")]
    pub proof_manager: Option<ProofManagerConfig<Address>>,
    /// Sequencer (and batch builder) configuration.
    pub sequencer: SequencerConfig<Address, SequencerKindConfig<Address>>,
    /// Monitoring configuration.
    pub monitoring: M,
}

impl<Address: Copy, Da: DaService, M> RollupConfig<Address, Da, M> {
    pub fn extension_or_panic(&self) -> SeqConfigExtension {
        *self.sequencer
            .extension
            .as_ref()
            .expect("Sequencer config extension is missing. Verify the [sequencer.extension] section in the rollup configuration.")
    }
}

/// Reads toml file as a specific type.
pub fn from_toml_path<P: AsRef<Path>, R: DeserializeOwned>(path: P) -> anyhow::Result<R> {
    let contents = std::fs::read_to_string(&path)?;

    tracing::info!(
        path = path.as_ref().to_string_lossy().to_string(),
        size_in_bytes = contents.len(),
        line_count = contents.lines().count(),
        "Parsing rollup configuration file"
    );

    Ok(toml::from_str(&contents)?)
}

#[cfg(test)]
mod tests {
    use super::RollupConfig;
    use sov_metrics::MonitoringConfig;
    use sov_mock_da::MockDaService;
    use sov_modules_api::Address;

    #[test]
    fn test_correct_config() {
        let config_s = r#"
            [da]
            connection_string = "sqlite:///tmp/mockda.sqlite?mode=rwc"
            sender_address = "0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f"
            [da.block_producing.periodic]
            block_time_ms = 1_000
            [storage]
            path = "/tmp"
            [runner]
            da_polling_interval_ms = 10000
            concurrent_sync_tasks = 18
            [runner.http_config]
            bind_host = "127.0.0.1"
            bind_port = 12346
            public_address = "https://rollup.sovereign.xyz"
            cors = "restrictive"
            [monitoring]
            telegraf_address = "udp://192.168.4.5:8543"
            max_datagram_size = 1024
            max_pending_metrics = 2560
            [proof_manager]
            aggregated_proof_block_jump = 22
            prover_address = "sov1lzkjgdaz08su3yevqu6ceywufl35se9f33kztu5cu2spja5hyyf"
            max_number_of_transitions_in_db = 1000
            max_number_of_transitions_in_memory = 100
            max_number_of_aggregated_proofs_in_memory = 5
            max_concurrent_proof_blobs = 16
            [sequencer]
            blob_processing_timeout_secs = 60
            max_batch_size_bytes = 1048576
            max_concurrent_batch_blobs = 16
            max_allowed_node_distance_behind = 5
            rollup_address = "sov1lzkjgdaz08su3yevqu6ceywufl35se9f33kztu5cu2spja5hyyf"
            [sequencer.standard]
        "#;

        let config =
            toml::from_str::<RollupConfig<Address, MockDaService, MonitoringConfig>>(config_s)
                .unwrap();
        insta::assert_json_snapshot!(config);
    }

    #[test]
    fn test_correct_config_with_postgres() {
        let config_s = r#"
            [da]
            connection_string = "sqlite:///tmp/mockda.sqlite?mode=rwc"
            sender_address = "0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f"
            [da.block_producing.periodic]
            block_time_ms = 1_000
            [storage]
            path = "/tmp"
            ledger_db_path = "/tmp/ledger-db"
            [runner]
            da_polling_interval_ms = 10000
            concurrent_sync_tasks = 18
            [runner.http_config]
            bind_host = "127.0.0.1"
            bind_port = 12346
            public_address = "https://rollup.sovereign.xyz"
            cors = "restrictive"
            [monitoring]
            telegraf_address = "udp://192.168.4.5:8543"
            max_datagram_size = 1024
            max_pending_metrics = 2560
            [proof_manager]
            aggregated_proof_block_jump = 22
            prover_address = "sov1lzkjgdaz08su3yevqu6ceywufl35se9f33kztu5cu2spja5hyyf"
            max_number_of_transitions_in_db = 1000
            max_number_of_transitions_in_memory = 100
            max_number_of_aggregated_proofs_in_memory = 5
            max_concurrent_proof_blobs = 16
            [sequencer]
            blob_processing_timeout_secs = 60
            max_batch_size_bytes = 1048576
            max_concurrent_batch_blobs = 16
            max_allowed_node_distance_behind = 5
            rollup_address = "sov1lzkjgdaz08su3yevqu6ceywufl35se9f33kztu5cu2spja5hyyf"
            [sequencer.preferred]
            disable_state_root_consistency_checks = true
            recovery_strategy = "TryToSave"
            batch_execution_time_limit_millis = 2000
            num_cache_warmup_workers = 0
            ideal_lag_behind_finalized_slot = 3
            [sequencer.preferred.postgres_config]
            postgres_connection_string = "postgresql://postgres:pass@localhost:5432/db"
            node_id = "node_1"
            node_role = "Leader"
            time_till_leader_update_allowed_ms = 1000
        "#;

        let config =
            toml::from_str::<RollupConfig<Address, MockDaService, MonitoringConfig>>(config_s)
                .unwrap();

        insta::assert_json_snapshot!(config);
    }

    #[test]
    fn test_correct_config_with_rate_limiter() {
        let config_s = r#"
            [da]
            connection_string = "sqlite:///tmp/mockda.sqlite?mode=rwc"
            sender_address = "0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f"
            [da.block_producing.periodic]
            block_time_ms = 1_000
            [storage]
            path = "/tmp"
            [runner]
            da_polling_interval_ms = 10000
            concurrent_sync_tasks = 18
            [runner.http_config]
            bind_host = "127.0.0.1"
            bind_port = 12346
            public_address = "https://rollup.sovereign.xyz"
            cors = "restrictive"
            [monitoring]
            telegraf_address = "udp://192.168.4.5:8543"
            max_datagram_size = 1024
            max_pending_metrics = 2560
            [proof_manager]
            aggregated_proof_block_jump = 22
            prover_address = "sov1lzkjgdaz08su3yevqu6ceywufl35se9f33kztu5cu2spja5hyyf"
            max_number_of_transitions_in_db = 1000
            max_number_of_transitions_in_memory = 100
            max_number_of_aggregated_proofs_in_memory = 5
            max_concurrent_proof_blobs = 16
            [sequencer]
            blob_processing_timeout_secs = 60
            max_batch_size_bytes = 1048576
            max_concurrent_batch_blobs = 16
            max_allowed_node_distance_behind = 5
            rollup_address = "sov1lzkjgdaz08su3yevqu6ceywufl35se9f33kztu5cu2spja5hyyf"
            [sequencer.preferred]
            disable_state_root_consistency_checks = true
            recovery_strategy = "TryToSave"
            batch_execution_time_limit_millis = 2000 
            num_cache_warmup_workers = 0
            ideal_lag_behind_finalized_slot = 3
            [sequencer.preferred.postgres_config]
            postgres_connection_string = "postgresql://postgres:pass@localhost:5432/db"
            node_id = "node_1"
            node_role = "Leader"
            time_till_leader_update_allowed_ms = 1000
            [sequencer.preferred.rate_limiter]
            max_nb_of_concurrent_users_in_rate_limiter = 100000
            max_requests_per_second = 1000000
            address_custom_limits = [["sov1lzkjgdaz08su3yevqu6ceywufl35se9f33kztu5cu2spja5hyyf", { resources_per_bucket = 10, refill_rate = 2}]]
            ip_custom_limits = [
                ["157.180.14.244", { resources_per_bucket = 10, refill_rate = 2}],
                ["157.180.34.249", { resources_per_bucket = 8, refill_rate = 2}]
            ]
            [sequencer.preferred.rate_limiter.default_limits]
            resources_per_bucket = 5
            refill_rate = 2
        "#;

        let config =
            toml::from_str::<RollupConfig<Address, MockDaService, MonitoringConfig>>(config_s)
                .unwrap();

        insta::assert_json_snapshot!(config);
    }

    #[test]
    fn test_correct_config_without_proof_manager() {
        let config_s = r#"
            [da]
            connection_string = "sqlite:///tmp/mockda.sqlite?mode=rwc"
            sender_address = "0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f"
            [da.block_producing.periodic]
            block_time_ms = 1_000
            [storage]
            path = "/tmp"
            [runner]
            da_polling_interval_ms = 10000
            concurrent_sync_tasks = 18
            [runner.http_config]
            bind_host = "127.0.0.1"
            bind_port = 12346
            public_address = "https://rollup.sovereign.xyz"
            cors = "restrictive"
            [monitoring]
            telegraf_address = "udp://192.168.4.5:8543"
            max_datagram_size = 1024
            max_pending_metrics = 2560
            [sequencer]
            blob_processing_timeout_secs = 60
            max_batch_size_bytes = 1048576
            max_concurrent_batch_blobs = 16
            max_allowed_node_distance_behind = 5
            rollup_address = "sov1lzkjgdaz08su3yevqu6ceywufl35se9f33kztu5cu2spja5hyyf"
            [sequencer.standard]
        "#;

        let config =
            toml::from_str::<RollupConfig<Address, MockDaService, MonitoringConfig>>(config_s)
                .unwrap();

        assert_eq!(config.proof_manager, None);
    }

    /// Locks in the externally-tagged TOML representation of `PrunerConfig`: an omitted section
    /// (and an explicit `"off"`) means no pruning, while `periodic` / `once_at_startup` parse into
    /// the matching variants.
    #[test]
    fn pruner_config_round_trips_through_toml() {
        use sov_db::config::{default_max_pruning_batch_size, PrunerConfig, RollupDbConfig};
        use std::num::{NonZeroU64, NonZeroUsize};

        // Omitted `pruner` defaults to `Off`.
        let omitted: RollupDbConfig = toml::from_str(r#"path = "/tmp""#).unwrap();
        assert_eq!(omitted.pruner, PrunerConfig::Off);

        // Explicit `off`.
        let off: RollupDbConfig = toml::from_str(
            r#"
            path = "/tmp"
            pruner = "off"
            "#,
        )
        .unwrap();
        assert_eq!(off.pruner, PrunerConfig::Off);

        // Periodic (max_batch_size omitted -> default).
        let periodic: RollupDbConfig = toml::from_str(
            r#"
            path = "/tmp"
            [pruner.periodic]
            block_interval = 100
            versions_to_keep = 20
            "#,
        )
        .unwrap();
        assert_eq!(
            periodic.pruner,
            PrunerConfig::Periodic {
                block_interval: 100,
                versions_to_keep: NonZeroU64::new(20).unwrap(),
                max_batch_size: default_max_pruning_batch_size(),
            }
        );

        // OnceAtStartup with every knob set.
        let once: RollupDbConfig = toml::from_str(
            r#"
            path = "/tmp"
            [pruner.once_at_startup]
            versions_to_keep = 500
            max_batch_size = 4096
            compact_after = true
            "#,
        )
        .unwrap();
        assert_eq!(
            once.pruner,
            PrunerConfig::OnceAtStartup {
                versions_to_keep: NonZeroU64::new(500).unwrap(),
                max_batch_size: NonZeroUsize::new(4096).unwrap(),
                compact_after: true,
            }
        );
    }

    /// A config still carrying the deprecated flat `pruner_*` keys must fail to deserialize
    /// (`RollupDbConfig` uses `deny_unknown_fields`) rather than being silently parsed with
    /// pruning disabled.
    #[test]
    fn legacy_flat_pruner_keys_are_rejected() {
        use sov_db::config::RollupDbConfig;

        let result: Result<RollupDbConfig, _> = toml::from_str(
            r#"
            path = "/tmp"
            pruner_block_interval = 100
            pruner_versions_to_keep = 20
            "#,
        );
        assert!(
            result.is_err(),
            "legacy flat pruner_* keys must be rejected by deny_unknown_fields, got {result:?}",
        );
    }

    /// An unknown key inside a `[pruner.*]` subtable must also be rejected (`PrunerConfig` uses
    /// `deny_unknown_fields`), catching typos like `block_intervl`.
    #[test]
    fn unknown_pruner_subkey_is_rejected() {
        use sov_db::config::RollupDbConfig;

        let result: Result<RollupDbConfig, _> = toml::from_str(
            r#"
            path = "/tmp"
            [pruner.periodic]
            block_interval = 100
            versions_to_keep = 20
            bogus_key = 1
            "#,
        );
        assert!(
            result.is_err(),
            "unknown pruner subkey must be rejected by deny_unknown_fields, got {result:?}",
        );
    }

    /// `versions_to_keep = 0` and `max_batch_size = 0` are rejected at parse time by the `NonZero`
    /// field types (zero versions is meaningless; a zero batch would stop the pruner from making
    /// progress).
    #[test]
    fn zero_pruner_values_are_rejected() {
        use sov_db::config::RollupDbConfig;

        let zero_versions: Result<RollupDbConfig, _> = toml::from_str(
            r#"
            path = "/tmp"
            [pruner.periodic]
            block_interval = 100
            versions_to_keep = 0
            "#,
        );
        assert!(
            zero_versions.is_err(),
            "versions_to_keep = 0 must be rejected by NonZeroU64, got {zero_versions:?}",
        );

        let zero_batch: Result<RollupDbConfig, _> = toml::from_str(
            r#"
            path = "/tmp"
            [pruner.periodic]
            block_interval = 100
            versions_to_keep = 20
            max_batch_size = 0
            "#,
        );
        assert!(
            zero_batch.is_err(),
            "max_batch_size = 0 must be rejected by NonZeroUsize, got {zero_batch:?}",
        );
    }

    #[test]
    fn test_http_config_ws_limits_default_when_omitted() {
        let config: super::HttpServerConfig = toml::from_str(
            r#"
            bind_host = "127.0.0.1"
            bind_port = 12346
            "#,
        )
        .unwrap();

        assert_eq!(
            (
                config.max_ws_subscriptions,
                config.max_ws_backfill_subscriptions
            ),
            (256, 8)
        );
    }

    #[test]
    fn test_http_config_ws_limits_are_read_from_toml() {
        let config: super::HttpServerConfig = toml::from_str(
            r#"
            bind_host = "127.0.0.1"
            bind_port = 12346
            max_ws_subscriptions = 0x1234
            max_ws_backfill_subscriptions = 0x0123
            "#,
        )
        .unwrap();

        assert_eq!(
            (
                config.max_ws_subscriptions,
                config.max_ws_backfill_subscriptions
            ),
            (0x1234, 0x0123)
        );
    }
}
