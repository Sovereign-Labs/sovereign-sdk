//! `SKIP_GUEST_BUILD=1 SP1_SKIP_PROGRAM_BUILD=1 cargo bench -p sov-demo-rollup --bench empty_slot_storage`
//! Set `BENCH_DIR` to place the temporary database on the volume under test.
//! Only synchronous storage finalization is timed. The STF and ledger prepare real
//! changes for an empty DA block before each sample.

use std::time::{Duration, Instant};

use demo_stf::genesis_config::{create_genesis_config, GenesisPaths};
use demo_stf::runtime::Runtime;
use sov_db::config::RollupDbConfig;
use sov_db::ledger_db::{LedgerDb, SlotCommit};
use sov_db::storage_manager::NomtStorageManager;
use sov_demo_rollup::{Hasher, MockRollupSpec, NativeStorage};
use sov_mock_da::{MockBlock, MockBlockHeader, MockDaService, MockDaSpec};
use sov_modules_api::execution_mode::Native;
use sov_modules_stf_blueprint::{GenesisParams, StfBlueprint};
use sov_rollup_interface::common::SlotNumber;
use sov_rollup_interface::da::{RelevantBlobs, Time};
use sov_rollup_interface::stf::{ExecutionContext, StateTransitionFunction};
use sov_rollup_interface::storage::HierarchicalStorageManager;
use sov_state::NativeStorage as _;

type Spec = MockRollupSpec<Native>;
type Manager = NomtStorageManager<MockDaSpec, Hasher, NativeStorage>;

const WARMUP: u32 = 50;
const SAMPLES: u32 = 500;

fn header(height: u32) -> MockBlockHeader {
    MockBlockHeader::new(
        height.into(),
        Time::from_secs(1_700_000_000 + i64::from(height)),
    )
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let dir = match std::env::var_os("BENCH_DIR") {
        Some(path) => tempfile::tempdir_in(path)?,
        None => tempfile::tempdir()?,
    };
    let config = RollupDbConfig {
        user_commit_concurrency: Some(6),
        ..RollupDbConfig::default_in_path(dir.path().to_path_buf())
    };
    let mut manager = Manager::new(config.clone(), false)?;
    let stf = StfBlueprint::<Spec, Runtime<Spec>>::new();
    let paths = GenesisPaths::from_dir("../test-data/genesis/demo/mock");
    let mut root = sov_stf_runner::initialize_state::<_, MockDaService, _>(
        &stf,
        &mut manager,
        MockBlock {
            header: header(0),
            ..Default::default()
        },
        GenesisParams {
            runtime: create_genesis_config::<Spec>(&paths)?,
        },
    )
    .await?;

    let mut timings = Vec::with_capacity(SAMPLES as usize);
    for height in 1..=WARMUP + SAMPLES {
        let header = header(height);
        let (storage, reader) = manager.create_state_for(&header)?;
        let mut blobs = RelevantBlobs {
            batch_blobs: vec![],
            proof_blobs: vec![],
        };
        let result = stf.apply_slot(
            &root,
            storage,
            Default::default(),
            &header,
            blobs.as_iters(),
            ExecutionContext::Node,
        );
        assert!(result.batch_receipts.is_empty() && result.proof_receipts.is_empty());
        let slot = result.slot_number;
        assert_eq!(slot, SlotNumber::new(height.into()));
        root = result.state_root;
        let block = MockBlock {
            header: header.clone(),
            ..Default::default()
        };
        let commit = SlotCommit::<_, (), ()>::new(block, result.discarded_blobs);
        let ledger = LedgerDb::with_reader(reader)?;
        let mut changes = ledger.materialize_slot(commit, root.as_ref())?;
        changes.merge(ledger.materialize_latest_finalize_slot(slot, slot)?);
        manager.save_change_set(&header, result.change_set, changes)?;

        let start = Instant::now();
        manager.finalize(&header)?;
        let elapsed = start.elapsed();
        if height > WARMUP {
            timings.push(elapsed);
        }
    }

    drop(manager);
    let mut reopened = Manager::new(config, false)?;
    let (storage, reader) = reopened.create_state_after(&header(WARMUP + SAMPLES))?;
    let ledger = LedgerDb::with_reader(reader)?;
    let last_slot = SlotNumber::new((WARMUP + SAMPLES).into());
    assert_eq!(storage.latest_version(), last_slot);
    assert_eq!(storage.get_latest_root_hash(), Some(root));
    let (height, head) = ledger.get_head_slot()?.unwrap();
    assert_eq!(height, last_slot);
    assert_eq!(head.state_root.as_ref(), root.as_ref());

    timings.sort_unstable();
    let mean = timings.iter().sum::<Duration>() / SAMPLES;
    let percentile = |p: usize| timings[(timings.len() * p).div_ceil(100) - 1].as_micros();
    println!("commit_us_mean: {}", mean.as_micros());
    println!("commit_us_p50: {}", percentile(50));
    println!("commit_us_p99: {}", percentile(99));
    Ok(())
}
