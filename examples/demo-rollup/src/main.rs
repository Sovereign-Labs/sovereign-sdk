use std::path::PathBuf;
use std::process::exit;

use anyhow::Context as _;
use clap::Parser;
use demo_stf::genesis_config::GenesisPaths;
use demo_stf::MultiAddressEvmSolana;
use sov_db::config::{
    RocksDbKind, RocksdbCfCustomization, RocksdbOptionsCustomization, RollupDbConfig,
    RollupDbConfigWithCustomizations, VersionedColumnFamilyKind,
};
use sov_demo_rollup::{override_code_commitments_in_chain_state, SupportedZkVm};
use sov_modules_api::capabilities::RollupHeight;
use sov_modules_api::execution_mode::Native;
use sov_modules_rollup_blueprint::logging::initialize_logging;
use sov_modules_rollup_blueprint::{FullNodeBlueprint, Rollup};
use sov_stf_runner::processes::RollupProverConfig;
use sov_stf_runner::{from_toml_path, RollupConfig};
use tracing::debug;

#[cfg(not(any(
    feature = "mock_da",
    feature = "celestia_da",
    feature = "celestia_fibre_da"
)))]
compile_error!("enable at least one DA feature: `mock_da`, `celestia_da` or `celestia_fibre_da`");

/// Main demo runner. Initializes a DA chain, and starts a demo-rollup using the provided.
/// If you're trying to sign or submit transactions to the rollup, the `sov-cli` binary
/// is the one you want. You can run it `cargo run --bin sov-cli`.
#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// The data layer type. Defaults to `mock` whenever `mock_da` is compiled in
    /// (so `--all-features` picks mock DA), and to `celestia` for a celestia-only build.
    #[cfg_attr(feature = "mock_da", arg(long, default_value = "mock"))]
    #[cfg_attr(
        all(feature = "celestia_da", not(feature = "mock_da")),
        arg(long, default_value = "celestia")
    )]
    da_layer: SupportedDaLayer,

    /// The zk VM to use.
    #[arg(long, default_value = "mock")]
    zk_vm: SupportedZkVm,

    /// The path to the rollup config.
    #[cfg_attr(
        feature = "mock_da",
        arg(long, default_value = "configs/mock_rollup_config.toml")
    )]
    #[cfg_attr(
        all(feature = "celestia_da", not(feature = "mock_da")),
        arg(long, default_value = "configs/celestia_rollup_config.toml")
    )]
    rollup_config_path: String,

    /// The path to the genesis configs.
    #[cfg_attr(
        feature = "mock_da",
        arg(long, default_value = "../test-data/genesis/demo/mock")
    )]
    #[cfg_attr(
        all(feature = "celestia_da", not(feature = "mock_da")),
        arg(long, default_value = "../test-data/genesis/demo/celestia")
    )]
    genesis_config_dir: PathBuf,

    /// Stops the rollup at a given height.
    #[arg(long, default_value = None)]
    stop_at_rollup_height: Option<u64>,

    /// Asserts that the rollup starts at a given height.
    #[arg(long, default_value = None)]
    start_at_rollup_height: Option<u64>,

    /// When true, overrides `inner_code_commitment` and `outer_code_commitment`
    /// in `chain_state.json` with values computed from the selected rollup's
    /// zkVM guest ELFs before starting the rollup.
    #[arg(long, default_value_t = false)]
    override_code_commitments: bool,

    /// When true, the rollup skips proving unsynced blocks; once it catches up,
    /// it issues a fresh outer proof that replaces any previous one.
    #[arg(long, default_value_t = false)]
    start_fresh_outer_proof_on_resync: bool,

    /// Serves Prometheus metrics at `http://<ADDR>/metrics`, e.g. `127.0.0.1:9184`.
    /// The exporter is disabled when omitted.
    #[arg(long, value_name = "ADDR")]
    prometheus_exporter_bind: Option<std::net::SocketAddr>,
}

#[derive(clap::ValueEnum, Clone, Debug)]
enum SupportedDaLayer {
    Celestia,
    CelestiaFibre,
    Mock,
    ExternalMock,
}

#[tokio::main]
async fn main() {
    // Keep for preventing a opentelemtry export shutdown
    let _guard = initialize_logging();

    match run().await {
        Ok(_) => {
            tracing::debug!("Rollup execution complete. Shutting down.");
        }
        Err(e) => {
            tracing::error!(error = ?e, backtrace= e.backtrace().to_string(), "Rollup execution failed");
            exit(1);
        }
    }
}

async fn run() -> anyhow::Result<()> {
    let args = Args::parse();

    rustls::crypto::ring::default_provider()
        .install_default()
        .map_err(|e| anyhow::anyhow!("Failed to setup ring crypto provider: {e:?}"))?;

    if let Some(addr) = args.prometheus_exporter_bind {
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .with_context(|| format!("Failed to bind the Prometheus exporter to {addr}"))?;
        tracing::info!(%addr, "Serving Prometheus metrics at /metrics");
        tokio::spawn(async move {
            if let Err(error) = serve_prometheus_metrics(listener).await {
                tracing::error!(?error, "Prometheus exporter stopped");
            }
        });
    }

    let rollup_config_path = args.rollup_config_path.as_str();

    let prover_config = parse_prover_config().expect("Failed to parse prover config");
    tracing::info!(?prover_config, "Running demo rollup with prover config");

    let start_at_rollup_height = args.start_at_rollup_height.map(RollupHeight::new);
    let stop_at_rollup_height = args.stop_at_rollup_height.map(RollupHeight::new);

    match (args.da_layer, args.zk_vm) {
        #[cfg(feature = "mock_da")]
        (SupportedDaLayer::Mock, SupportedZkVm::Mock) => {
            let rollup = new_rollup_with_mock_da(
                &GenesisPaths::from_dir(&args.genesis_config_dir),
                rollup_config_path,
                prover_config,
                start_at_rollup_height,
                stop_at_rollup_height,
                args.override_code_commitments,
                args.start_fresh_outer_proof_on_resync,
            )
            .await
            .context("Failed to initialize MockDa rollup")?;
            rollup.run().await
        }
        #[cfg(feature = "mock_da")]
        (SupportedDaLayer::Mock, SupportedZkVm::Sp1) => {
            let rollup = new_rollup_with_sp1_mock_da(
                &GenesisPaths::from_dir(&args.genesis_config_dir),
                rollup_config_path,
                prover_config,
                start_at_rollup_height,
                stop_at_rollup_height,
                args.override_code_commitments,
                args.start_fresh_outer_proof_on_resync,
            )
            .await
            .context("Failed to initialize SP1 MockDa rollup")?;
            rollup.run().await
        }
        #[cfg(feature = "mock_da")]
        (SupportedDaLayer::ExternalMock, SupportedZkVm::Mock) => {
            let rollup = new_rollup_with_external_mock_da(
                &GenesisPaths::from_dir(&args.genesis_config_dir),
                rollup_config_path,
                prover_config,
                start_at_rollup_height,
                stop_at_rollup_height,
                args.override_code_commitments,
                args.start_fresh_outer_proof_on_resync,
            )
            .await
            .context("Failed to initialize ExternalMockDa rollup")?;
            rollup.run().await
        }
        #[cfg(feature = "mock_da")]
        (SupportedDaLayer::ExternalMock, SupportedZkVm::Sp1) => {
            let rollup = new_rollup_with_external_mock_sp1_da(
                &GenesisPaths::from_dir(&args.genesis_config_dir),
                rollup_config_path,
                prover_config,
                start_at_rollup_height,
                stop_at_rollup_height,
                args.override_code_commitments,
                args.start_fresh_outer_proof_on_resync,
            )
            .await
            .context("Failed to initialize SP1 ExternalMockDa rollup")?;
            rollup.run().await
        }
        #[cfg(feature = "celestia_da")]
        (SupportedDaLayer::Celestia, SupportedZkVm::Mock) => {
            let rollup = new_rollup_with_celestia_da(
                &GenesisPaths::from_dir(&args.genesis_config_dir),
                rollup_config_path,
                prover_config,
                start_at_rollup_height,
                stop_at_rollup_height,
                args.override_code_commitments,
                args.start_fresh_outer_proof_on_resync,
            )
            .await
            .context("Failed to initialize Celestia rollup")?;
            rollup.run().await
        }
        #[cfg(feature = "celestia_fibre_da")]
        (SupportedDaLayer::CelestiaFibre, SupportedZkVm::Mock) => {
            let rollup = new_rollup_with_celestia_fibre_da(
                &GenesisPaths::from_dir(&args.genesis_config_dir),
                rollup_config_path,
                prover_config,
                start_at_rollup_height,
                stop_at_rollup_height,
                args.override_code_commitments,
                args.start_fresh_outer_proof_on_resync,
            )
            .await
            .context("Failed to initialize Celestia Fibre rollup")?;
            rollup.run().await
        }
        (da, zk) => {
            anyhow::bail!(
                "da_layer={da:?} + zk_vm={zk:?} is not available in this build. \
                 Celestia runs only with `--zk-vm mock`; mock / external-mock need the \
                 `mock_da` feature, and celestia needs the `celestia_da` feature.",
            );
        }
    }
}

/// Serves the default Prometheus registry in the text exposition format at `/metrics`.
async fn serve_prometheus_metrics(listener: tokio::net::TcpListener) -> std::io::Result<()> {
    let router = axum::Router::new().route("/metrics", axum::routing::get(prometheus_metrics));
    axum::serve(listener, router).await
}

async fn prometheus_metrics(
) -> Result<impl axum::response::IntoResponse, (axum::http::StatusCode, String)> {
    let body = sov_metrics::prometheus::TextEncoder::new()
        .encode_to_string(&sov_metrics::prometheus::gather())
        .map_err(|error| {
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                error.to_string(),
            )
        })?;
    Ok((
        [(
            axum::http::header::CONTENT_TYPE,
            sov_metrics::prometheus::TEXT_FORMAT,
        )],
        body,
    ))
}

fn parse_prover_config() -> anyhow::Result<RollupProverConfig> {
    let value = match std::env::var("SOV_PROVER_MODE") {
        Ok(v) => v,
        Err(std::env::VarError::NotPresent) => return Ok(RollupProverConfig::Disabled),
        Err(e) => return Err(e.into()),
    };
    let config = std::str::FromStr::from_str(&value).inspect_err(|&error| {
        tracing::error!(value, ?error, "Unknown `SOV_PROVER_MODE` value; aborting");
    })?;

    if config == RollupProverConfig::Prove {
        tracing::warn!(prover_config = ?config, "Given RollupProverConfig might cause slow rollup progression if not compiled in release mode.");
    }

    Ok(config)
}

/// Example: tune the live flat-state RocksDB instance for a workload with frequent small writes.
///
/// Call this after loading `RollupDbConfig` and before constructing
/// `NomtStorageManager::new_with_custom_config`.
/// This example does all three of...
/// - Setting db_wide options, setting cf-specific options, and setting table-specific options.
#[allow(dead_code)]
fn example_tune_live_nomt_table_for_small_writes(
    storage: RollupDbConfig,
) -> RollupDbConfigWithCustomizations {
    RollupDbConfigWithCustomizations::new(storage)
        .with_rocksdb_options(RocksdbOptionsCustomization::new(|db_kind, db_opts| {
            if db_kind != RocksDbKind::FlatStateLive {
                return;
            }

            // Keep background flushing steady so bursts of small writes do not stall as hard.
            db_opts.set_bytes_per_sync(1 << 20);
            db_opts.set_max_background_jobs(4);
        }))
        // Set some options at the cf and table levels. Note that this function is shared
        // across all DBs, so you'll want to filter on db_kind if you need separate
        // cf-level options for different DBs.
        .with_rocksdb_cf_options(RocksdbCfCustomization::new(
            |db_kind, _cf_name, versioned_kind, builder| {
                // Apply these changes to the live nomt tables. We could also filter on
                // cf_name if we wanted.
                // Note that all 3 of db_kind, cf_name, and versioned_kind are provided to
                // support easy filtering but can be safely ignored if you want to apply
                // the changes indiscriminately.
                if db_kind != RocksDbKind::FlatStateLive
                    || versioned_kind != Some(VersionedColumnFamilyKind::Live)
                {
                    return;
                }

                // Set some options at the cf level.
                let cf_opts = builder.options_mut();
                cf_opts.set_write_buffer_size(8 * 1024 * 1024);
                cf_opts.set_target_file_size_base(64 * 1024 * 1024);

                // Set some options at the table level.
                let table_opts = builder.block_based_table_options_mut();
                table_opts.set_block_size(4 * 1024);
                table_opts.set_cache_index_and_filter_blocks(true);
                table_opts.set_pin_l0_filter_and_index_blocks_in_cache(true);
                table_opts.set_whole_key_filtering(true);
            },
        ))
}

/// Computes code commitments for `B` and rewrites them into `chain_state.json`
/// when `override_code_commitments` is true. No-op otherwise.
async fn apply_code_commitments_override<B>(
    rt_genesis_paths: &GenesisPaths,
    override_code_commitments: bool,
) -> anyhow::Result<()>
where
    B: FullNodeBlueprint<Native>,
{
    if !override_code_commitments {
        return Ok(());
    }

    let (inner, outer) = tokio::task::spawn_blocking(B::compute_code_commitments)
        .await
        .context("Code-commitment computation task panicked")?
        .context("Failed to compute code commitments")?;

    let chain_state_path = &rt_genesis_paths.chain_state_genesis_path;
    override_code_commitments_in_chain_state::<B::Spec>(chain_state_path, &inner, &outer)
        .with_context(|| {
            format!(
                "Failed to override code commitments in {}",
                chain_state_path.display()
            )
        })?;

    tracing::info!(
        path = %chain_state_path.display(),
        "Overrode inner/outer code commitments in chain_state.json",
    );
    Ok(())
}

#[cfg(feature = "celestia_da")]
async fn new_rollup_with_celestia_da(
    rt_genesis_paths: &GenesisPaths,
    rollup_config_path: &str,
    prover_config: RollupProverConfig,
    start_at_rollup_height: Option<RollupHeight>,
    stop_at_rollup_height: Option<RollupHeight>,
    override_code_commitments: bool,
    start_fresh_outer_proof_on_resync: bool,
) -> anyhow::Result<Rollup<sov_demo_rollup::CelestiaDemoRollup<Native>, Native>> {
    debug!(config_path = rollup_config_path, "Starting Celestia rollup");

    apply_code_commitments_override::<sov_demo_rollup::CelestiaDemoRollup<Native>>(
        rt_genesis_paths,
        override_code_commitments,
    )
    .await?;

    let rollup_config: RollupConfig<MultiAddressEvmSolana, sov_celestia_adapter::CelestiaService> =
        from_toml_path(rollup_config_path).with_context(|| {
            format!("Failed to read rollup configuration from {rollup_config_path}")
        })?;

    let celestia_rollup = sov_demo_rollup::CelestiaDemoRollup::<Native>::default();
    celestia_rollup
        .create_new_rollup(
            rt_genesis_paths,
            rollup_config,
            prover_config,
            start_at_rollup_height,
            stop_at_rollup_height,
            None,
            start_fresh_outer_proof_on_resync,
        )
        .await
}

#[cfg(feature = "celestia_fibre_da")]
async fn new_rollup_with_celestia_fibre_da(
    rt_genesis_paths: &GenesisPaths,
    rollup_config_path: &str,
    prover_config: RollupProverConfig,
    start_at_rollup_height: Option<RollupHeight>,
    stop_at_rollup_height: Option<RollupHeight>,
    override_code_commitments: bool,
    start_fresh_outer_proof_on_resync: bool,
) -> anyhow::Result<Rollup<sov_demo_rollup::CelestiaFibreDemoRollup<Native>, Native>> {
    debug!(
        config_path = rollup_config_path,
        "Starting Celestia Fibre rollup"
    );

    apply_code_commitments_override::<sov_demo_rollup::CelestiaFibreDemoRollup<Native>>(
        rt_genesis_paths,
        override_code_commitments,
    )
    .await?;

    let rollup_config: RollupConfig<
        MultiAddressEvmSolana,
        sov_celestia_fibre_adapter::CelestiaFibreDaService,
    > = from_toml_path(rollup_config_path).with_context(|| {
        format!("Failed to read rollup configuration from {rollup_config_path}")
    })?;

    sov_demo_rollup::CelestiaFibreDemoRollup::<Native>::default()
        .create_new_rollup(
            rt_genesis_paths,
            rollup_config,
            prover_config,
            start_at_rollup_height,
            stop_at_rollup_height,
            None,
            start_fresh_outer_proof_on_resync,
        )
        .await
}

#[cfg(feature = "mock_da")]
async fn new_rollup_with_mock_da(
    rt_genesis_paths: &GenesisPaths,
    rollup_config_path: &str,
    prover_config: RollupProverConfig,
    start_at_rollup_height: Option<RollupHeight>,
    stop_at_rollup_height: Option<RollupHeight>,
    override_code_commitments: bool,
    start_fresh_outer_proof_on_resync: bool,
) -> anyhow::Result<Rollup<sov_demo_rollup::MockDemoRollup<Native>, Native>> {
    debug!(
        config_path = rollup_config_path,
        "Starting rollup on mock DA"
    );

    apply_code_commitments_override::<sov_demo_rollup::MockDemoRollup<Native>>(
        rt_genesis_paths,
        override_code_commitments,
    )
    .await?;

    let rollup_config: RollupConfig<
        MultiAddressEvmSolana,
        sov_mock_da::storable::StorableMockDaService,
    > = from_toml_path(rollup_config_path).with_context(|| {
        format!("Failed to read rollup configuration from {rollup_config_path}")
    })?;

    let mock_rollup = sov_demo_rollup::MockDemoRollup::<Native>::default();
    mock_rollup
        .create_new_rollup(
            rt_genesis_paths,
            rollup_config,
            prover_config,
            start_at_rollup_height,
            stop_at_rollup_height,
            None,
            start_fresh_outer_proof_on_resync,
        )
        .await
}

#[cfg(feature = "mock_da")]
async fn new_rollup_with_sp1_mock_da(
    rt_genesis_paths: &GenesisPaths,
    rollup_config_path: &str,
    prover_config: RollupProverConfig,
    start_at_rollup_height: Option<RollupHeight>,
    stop_at_rollup_height: Option<RollupHeight>,
    override_code_commitments: bool,
    start_fresh_outer_proof_on_resync: bool,
) -> anyhow::Result<Rollup<sov_demo_rollup::MockSp1DemoRollup<Native>, Native>> {
    debug!(
        config_path = rollup_config_path,
        "Starting rollup on mock DA with SP1 zkVM"
    );

    apply_code_commitments_override::<sov_demo_rollup::MockSp1DemoRollup<Native>>(
        rt_genesis_paths,
        override_code_commitments,
    )
    .await?;

    let rollup_config: RollupConfig<
        MultiAddressEvmSolana,
        sov_mock_da::storable::StorableMockDaService,
    > = from_toml_path(rollup_config_path).with_context(|| {
        format!("Failed to read rollup configuration from {rollup_config_path}")
    })?;

    let mock_rollup = sov_demo_rollup::MockSp1DemoRollup::<Native>::default();
    mock_rollup
        .create_new_rollup(
            rt_genesis_paths,
            rollup_config,
            prover_config,
            start_at_rollup_height,
            stop_at_rollup_height,
            None,
            start_fresh_outer_proof_on_resync,
        )
        .await
}

#[cfg(feature = "mock_da")]
async fn new_rollup_with_external_mock_sp1_da(
    rt_genesis_paths: &GenesisPaths,
    rollup_config_path: &str,
    prover_config: RollupProverConfig,
    start_at_rollup_height: Option<RollupHeight>,
    stop_at_rollup_height: Option<RollupHeight>,
    override_code_commitments: bool,
    start_fresh_outer_proof_on_resync: bool,
) -> anyhow::Result<Rollup<sov_demo_rollup::ExternalMockSp1DemoRollup<Native>, Native>> {
    debug!(
        config_path = rollup_config_path,
        "Starting rollup on external-mock DA with SP1 zkVM"
    );

    apply_code_commitments_override::<sov_demo_rollup::ExternalMockSp1DemoRollup<Native>>(
        rt_genesis_paths,
        override_code_commitments,
    )
    .await?;

    let rollup_config: RollupConfig<
        MultiAddressEvmSolana,
        sov_mock_da::storable::rpc::StorableMockDaClient,
    > = from_toml_path(rollup_config_path).with_context(|| {
        format!("Failed to read rollup configuration from {rollup_config_path}")
    })?;

    let mock_rollup = sov_demo_rollup::ExternalMockSp1DemoRollup::<Native>::default();
    mock_rollup
        .create_new_rollup(
            rt_genesis_paths,
            rollup_config,
            prover_config,
            start_at_rollup_height,
            stop_at_rollup_height,
            None,
            start_fresh_outer_proof_on_resync,
        )
        .await
}

#[cfg(feature = "mock_da")]
async fn new_rollup_with_external_mock_da(
    rt_genesis_paths: &GenesisPaths,
    rollup_config_path: &str,
    prover_config: RollupProverConfig,
    start_at_rollup_height: Option<RollupHeight>,
    stop_at_rollup_height: Option<RollupHeight>,
    override_code_commitments: bool,
    start_fresh_outer_proof_on_resync: bool,
) -> anyhow::Result<Rollup<sov_demo_rollup::ExternalMockDemoRollup<Native>, Native>> {
    debug!(
        config_path = rollup_config_path,
        "Starting rollup on external-mock DA"
    );

    apply_code_commitments_override::<sov_demo_rollup::ExternalMockDemoRollup<Native>>(
        rt_genesis_paths,
        override_code_commitments,
    )
    .await?;

    let rollup_config: RollupConfig<
        MultiAddressEvmSolana,
        sov_mock_da::storable::rpc::StorableMockDaClient,
    > = from_toml_path(rollup_config_path).with_context(|| {
        format!("Failed to read rollup configuration from {rollup_config_path}")
    })?;

    let mock_rollup = sov_demo_rollup::ExternalMockDemoRollup::<Native>::default();
    mock_rollup
        .create_new_rollup(
            rt_genesis_paths,
            rollup_config,
            prover_config,
            start_at_rollup_height,
            stop_at_rollup_height,
            None,
            start_fresh_outer_proof_on_resync,
        )
        .await
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn prometheus_exporter_serves_registered_metrics() -> anyhow::Result<()> {
        let counter = sov_metrics::prometheus::register_int_counter!(
            "sov_demo_rollup_exporter_test_total",
            "Test counter"
        )?;
        counter.inc_by(0x1234);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        tokio::spawn(super::serve_prometheus_metrics(listener));

        let body = reqwest::get(format!("http://{addr}/metrics"))
            .await?
            .text()
            .await?;

        assert_eq!(
            body,
            "# HELP sov_demo_rollup_exporter_test_total Test counter\n\
             # TYPE sov_demo_rollup_exporter_test_total counter\n\
             sov_demo_rollup_exporter_test_total 4660\n",
            "The exporter must serve the default registry in the Prometheus text format"
        );
        Ok(())
    }
}
