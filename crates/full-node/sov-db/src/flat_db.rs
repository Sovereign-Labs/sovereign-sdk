//! A database to store the flat state of the rollup (i.e. the raw key-value pairs)
//! used by NOMT.

use crate::historical_state::{HistoricalStateReader, STATE_ROOT_HASH_SINGLETON};
use crate::metrics::nomt::{FlatStateCommitMetric, FlatStateReadsMetric};
use crate::{
    config::{RocksDbKind, RollupDbConfigWithCustomizations},
    historical_state::StateChanges,
    namespaces::{KernelNamespace, UserNamespace},
    rocks_db_config,
    schema::{namespace::NomtStateValues, tables::StateRootHashes},
    DbOptions,
};
use parking_lot::{MappedRwLockReadGuard, MappedRwLockWriteGuard, RwLock};
use parking_lot::{RwLockReadGuard, RwLockWriteGuard};
use rockbound::cache::delta_reader::DeltaReader;
use rockbound::versioned_db::CacheForVersionedDB;
use rockbound::versioned_db::SchemaWithVersion;
use rockbound::{
    default_cf_descriptor_with, rocksdb::ColumnFamilyDescriptor, versioned_db::VersionedDB,
};
use rockbound::{rocksdb, SchemaBatch, DB};
use sov_rollup_interface::common::{IntoSlotNumber, SlotNumber};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const ROCKSDB_TICKERS: [(&str, rocksdb::statistics::Ticker); 9] = {
    use rocksdb::statistics::Ticker;
    [
        ("rocksdb_memtable_hit", Ticker::MemtableHit),
        ("rocksdb_memtable_miss", Ticker::MemtableMiss),
        ("rocksdb_get_hit_l0", Ticker::GetHitL0),
        ("rocksdb_get_hit_l1", Ticker::GetHitL1),
        ("rocksdb_get_hit_l2_and_up", Ticker::GetHitL2AndUp),
        ("rocksdb_bloom_filter_useful", Ticker::BloomFilterUseful),
        (
            "rocksdb_bloom_filter_full_positive",
            Ticker::BloomFilterFullPositive,
        ),
        ("rocksdb_block_cache_data_hit", Ticker::BlockCacheDataHit),
        ("rocksdb_block_cache_data_miss", Ticker::BlockCacheDataMiss),
    ]
};

/// `(count field, sum field, histogram)`.
const ROCKSDB_HISTOGRAMS: [(&str, &str, rocksdb::statistics::Histogram); 2] = [
    (
        "rocksdb_get_count",
        "rocksdb_get_sum_us",
        rocksdb::statistics::Histogram::DbGet,
    ),
    (
        "rocksdb_sst_read_count",
        "rocksdb_sst_read_sum_us",
        rocksdb::statistics::Histogram::SstReadMicros,
    ),
];

/// A database to store the flat state of the rollup (i.e. the raw key-value pairs)
#[derive(Clone)]
pub struct FlatStateDb {
    pub(crate) user: Arc<VersionedDB<NomtStateValues<UserNamespace>, DbCache>>,
    pub(crate) kernel: Arc<VersionedDB<NomtStateValues<KernelNamespace>, DbCache>>,
    pub(crate) live_db: Arc<rockbound::DB>,
    pub(crate) archival_db: Arc<rockbound::DB>,
    db_cache: DbCache,
    /// Options `live_db` was opened with, kept when RocksDB statistics are enabled: they share
    /// the statistics object with the open DB.
    live_db_statistics: Option<rocksdb::Options>,
    /// Values of [`Self::read_counters`] at the previous commit, for [`FlatStateReadsMetric`] deltas.
    previous_read_counters: Arc<parking_lot::Mutex<Vec<u64>>>,
}

impl FlatStateDb {
    const DB_NAME: &'static str = "state";
    const DB_PATH_SUFFIX: &'static str = "state-db";
    const ARCHIVAL_DB_PATH_SUFFIX: &'static str = "archival-state-db";

    /// Create a new [`FlatStateDb`] from a path.
    pub fn new(path: std::path::PathBuf, cache_size: usize) -> anyhow::Result<Self> {
        Self::new_with_customizations(path, cache_size, None)
    }

    /// Create a new [`FlatStateDb`] from a path using RocksDB customizations from
    /// [`RollupDbConfigWithCustomizations`].
    pub(crate) fn new_with_customizations(
        path: std::path::PathBuf,
        cache_size: usize,
        custom_config: Option<&RollupDbConfigWithCustomizations>,
    ) -> anyhow::Result<Self> {
        let mut live_db_options = custom_config
            .map(|custom_config| custom_config.get_rocksdb_options(RocksDbKind::FlatStateLive))
            .unwrap_or_else(|| rocks_db_config::gen_rocksdb_options(&Default::default(), false));
        let rocksdb_statistics =
            custom_config.is_some_and(|config| config.config().flat_state_rocksdb_statistics);
        if rocksdb_statistics {
            live_db_options.enable_statistics();
        }

        let open_live_db = || -> anyhow::Result<Arc<DB>> {
            let mut live_columns = vec![Self::default_cf_descriptor(
                RocksDbKind::FlatStateLive,
                StateRootHashes::table_name(),
                custom_config,
            )];

            VersionedDB::<NomtStateValues<UserNamespace>, DbCache>::add_live_db_column_families_with(
                &mut live_columns,
                |cf_name, versioned_kind, builder| {
                    Self::customize_cf(
                        RocksDbKind::FlatStateLive,
                        cf_name,
                        Some(versioned_kind),
                        builder,
                        custom_config,
                    );
                },
            )?;
            VersionedDB::<NomtStateValues<KernelNamespace>, DbCache>::add_live_db_column_families_with(
                &mut live_columns,
                |cf_name, versioned_kind, builder| {
                    Self::customize_cf(
                        RocksDbKind::FlatStateLive,
                        cf_name,
                        Some(versioned_kind),
                        builder,
                        custom_config,
                    );
                },
            )?;

            let live_path = custom_config
                .and_then(|config| config.config().live_db_path.clone())
                .unwrap_or_else(|| path.join(Self::DB_PATH_SUFFIX));
            let live =
                DB::open_with_cfds(&live_db_options, live_path, Self::DB_NAME, live_columns)?;
            Ok(Arc::new(live))
        };

        let open_archival_db = || -> anyhow::Result<Arc<DB>> {
            let archival_path = path.join(Self::ARCHIVAL_DB_PATH_SUFFIX);

            let mut archival_columns = vec![Self::default_cf_descriptor(
                RocksDbKind::FlatStateArchival,
                StateRootHashes::table_name(),
                custom_config,
            )];

            VersionedDB::<NomtStateValues<UserNamespace>, DbCache>::add_archival_db_column_families_with(
                &mut archival_columns,
                |cf_name, versioned_kind, builder| {
                    Self::customize_cf(
                        RocksDbKind::FlatStateArchival,
                        cf_name,
                        Some(versioned_kind),
                        builder,
                        custom_config,
                    );
                },
            )?;

            VersionedDB::<NomtStateValues<KernelNamespace>, DbCache>::add_archival_db_column_families_with(
                &mut archival_columns,
                |cf_name, versioned_kind, builder| {
                    Self::customize_cf(
                        RocksDbKind::FlatStateArchival,
                        cf_name,
                        Some(versioned_kind),
                        builder,
                        custom_config,
                    );
                },
            )?;

            let archival_db_options = custom_config
                .map(|custom_config| {
                    custom_config.get_rocksdb_options(RocksDbKind::FlatStateArchival)
                })
                .unwrap_or_else(|| {
                    rocks_db_config::gen_rocksdb_options(&Default::default(), false)
                });

            let archival = Self::get_rockbound_options(archival_columns)
                .setup_db_in_path_with_column_descriptors_with_options(
                    archival_path,
                    &archival_db_options,
                )?;

            Ok(Arc::new(archival))
        };

        // The two RocksDB instances are independent, so open them concurrently.
        // Opening can take seconds (e.g. WAL replay), and this is on the node startup path.
        let (live_db, archival_db) = std::thread::scope(|s| {
            let archival_db =
                s.spawn(|| crate::timed_open("flat_state_archival", open_archival_db));
            let live_db = crate::timed_open("flat_state_live", open_live_db);
            (live_db, crate::join_scoped(archival_db))
        });
        let (live_db, archival_db) = (live_db?, archival_db?);

        let inner = Arc::new(RwLock::new(Inner {
            user_cache: rockbound::new_cache_for_schema::<NomtStateValues<UserNamespace>>(
                cache_size,
            ),
            kernel_cache: rockbound::new_cache_for_schema::<NomtStateValues<KernelNamespace>>(
                100_000,
            ),
        }));

        let db_cache = DbCache {
            inner,
            user_bypasses: Default::default(),
            kernel_bypasses: Default::default(),
        };

        let user = Arc::new(
            VersionedDB::<NomtStateValues<UserNamespace>, DbCache>::from_dbs(
                live_db.clone(),
                archival_db.clone(),
                db_cache.clone(),
            )?,
        );

        let kernel = Arc::new(
            VersionedDB::<NomtStateValues<KernelNamespace>, DbCache>::from_dbs(
                live_db.clone(),
                archival_db.clone(),
                db_cache.clone(),
            )?,
        );

        Ok(Self {
            db_cache,
            user,
            kernel,
            live_db,
            archival_db,
            live_db_statistics: rocksdb_statistics.then_some(live_db_options),
            previous_read_counters: Default::default(),
        })
    }

    /// Cumulative read counters since the DB was opened.
    fn read_counters(&self) -> Vec<(&'static str, u64)> {
        let mut counters = vec![
            (
                "user_cache_bypasses",
                self.db_cache.user_bypasses.load(Ordering::Relaxed),
            ),
            (
                "kernel_cache_bypasses",
                self.db_cache.kernel_bypasses.load(Ordering::Relaxed),
            ),
        ];
        {
            use crate::historical_state::read_path_stats as rp;
            counters.extend([
                ("fresh_reads", rp::FRESH_READS.load(Ordering::Relaxed)),
                ("fresh_read_ns", rp::FRESH_NANOS.load(Ordering::Relaxed)),
                ("stale_reads", rp::STALE_READS.load(Ordering::Relaxed)),
                ("stale_read_ns", rp::STALE_NANOS.load(Ordering::Relaxed)),
            ]);
        }
        #[cfg(feature = "cache-stats")]
        {
            let inner = self.db_cache.inner.read();
            counters.extend([
                ("user_cache_hits", inner.user_cache.hits()),
                ("user_cache_misses", inner.user_cache.misses()),
                ("kernel_cache_hits", inner.kernel_cache.hits()),
                ("kernel_cache_misses", inner.kernel_cache.misses()),
            ]);
        }
        if let Some(options) = &self.live_db_statistics {
            for (name, ticker) in ROCKSDB_TICKERS {
                counters.push((name, options.get_ticker_count(ticker)));
            }
            for (count_name, sum_name, histogram) in ROCKSDB_HISTOGRAMS {
                let data = options.get_histogram_data(histogram);
                counters.push((count_name, data.count()));
                counters.push((sum_name, data.sum()));
            }
        }
        counters
    }

    fn submit_read_metrics(&self) {
        let mut previous = self.previous_read_counters.lock();
        let counters = self.read_counters();
        let deltas = counters
            .iter()
            .enumerate()
            .map(|(i, &(name, value))| {
                (
                    name,
                    value.saturating_sub(previous.get(i).copied().unwrap_or(0)),
                )
            })
            .collect();
        *previous = counters.into_iter().map(|(_, value)| value).collect();
        sov_metrics::track_metrics(|tracker| {
            tracker.submit(FlatStateReadsMetric { counters: deltas });
        });
    }

    fn default_cf_descriptor(
        db_kind: RocksDbKind,
        cf_name: &'static str,
        custom_config: Option<&RollupDbConfigWithCustomizations>,
    ) -> ColumnFamilyDescriptor {
        default_cf_descriptor_with(cf_name, |cf_name, builder| {
            Self::customize_cf(db_kind, cf_name, None, builder, custom_config);
        })
    }

    fn customize_cf(
        db_kind: RocksDbKind,
        cf_name: &str,
        versioned_kind: Option<rockbound::VersionedColumnFamilyKind>,
        builder: &mut rockbound::CfDescriptorBuilder,
        custom_config: Option<&RollupDbConfigWithCustomizations>,
    ) {
        if let Some(custom_config) = custom_config {
            custom_config.customize_rocksdb_cf(db_kind, cf_name, versioned_kind, builder);
        }
    }

    pub(crate) fn root_hash_from_live_db(&self) -> anyhow::Result<Option<[u8; 64]>> {
        let Some((delta_reader, version)) = Self::latest_reader_and_version(self.live_db.clone())?
        else {
            return Ok(None);
        };

        Self::root_hash_from_db(&delta_reader, version)
    }

    pub(crate) fn root_hash_from_archival_db(&self) -> anyhow::Result<Option<[u8; 64]>> {
        let Some((delta_reader, version)) =
            Self::latest_reader_and_version(self.archival_db.clone())?
        else {
            return Ok(None);
        };

        Self::root_hash_from_db(&delta_reader, version)
    }

    /// Latest state root hash from live db
    pub fn latest_version_and_root_hash_live_db(&self) -> anyhow::Result<Option<(u64, [u8; 64])>> {
        let Some((delta_reader, version)) = Self::latest_reader_and_version(self.live_db.clone())?
        else {
            return Ok(None);
        };
        let root_hash = Self::root_hash_from_db(&delta_reader, version)?.unwrap();
        Ok(Some((version.get(), root_hash)))
    }

    /// Latest state root hash from archival db.
    pub fn latest_version_and_root_hash_archival_db(
        &self,
    ) -> anyhow::Result<Option<(u64, [u8; 64])>> {
        let Some((delta_reader, version)) =
            Self::latest_reader_and_version(self.archival_db.clone())?
        else {
            return Ok(None);
        };
        let root_hash = Self::root_hash_from_db(&delta_reader, version)?.unwrap();
        Ok(Some((version.get(), root_hash)))
    }

    /// Historical state root hash from archival db.
    pub(crate) fn root_hash_from_archival_db_for_version(
        &self,
        version: SlotNumber,
    ) -> anyhow::Result<Option<[u8; 64]>> {
        let Some((delta_reader, _)) = Self::latest_reader_and_version(self.archival_db.clone())?
        else {
            return Ok(None);
        };

        Self::root_hash_from_db(&delta_reader, version)
    }

    fn root_hash_from_db(
        delta_reader: &DeltaReader,
        version: SlotNumber,
    ) -> anyhow::Result<Option<[u8; 64]>> {
        let state_root_hash =
            HistoricalStateReader::get_serialized_root_hash_from_reader(delta_reader, version)?
                .unwrap_or_else(|| {
                    // If `last_version` is present we must always have root hash.
                    panic!("Root hash missing for the latest DB version {version}",);
                });

        Ok(Some(state_root_hash.try_into().unwrap()))
    }

    fn latest_reader_and_version(
        db: Arc<rockbound::DB>,
    ) -> anyhow::Result<Option<(DeltaReader, SlotNumber)>> {
        let delta_reader = DeltaReader::new(db, Vec::new());
        let last_version = HistoricalStateReader::last_version_from_reader(&delta_reader)?;
        Ok(last_version.map(|v| (delta_reader, v)))
    }

    /// Get the underlying [`rockbound::DB`] for the historical state. Used for testing only.
    pub fn get_db(&self) -> Arc<rockbound::DB> {
        self.live_db.clone()
    }

    /// Get the underlying [`VersionedDB`] for the user state.
    pub fn get_user_db(&self) -> &Arc<VersionedDB<NomtStateValues<UserNamespace>, DbCache>> {
        &self.user
    }

    /// Get the underlying [`VersionedDB`] for the kernel state.
    pub fn get_kernel_db(&self) -> &Arc<VersionedDB<NomtStateValues<KernelNamespace>, DbCache>> {
        &self.kernel
    }

    /// [`DbOptions`] for [`HistoricalStateReader`].
    pub fn get_rockbound_options(
        columns: Vec<ColumnFamilyDescriptor>,
    ) -> DbOptions<ColumnFamilyDescriptor> {
        DbOptions {
            name: Self::DB_NAME,
            path_suffix: Self::DB_PATH_SUFFIX,
            columns,
        }
    }

    /// Commit the `state_changes`.
    pub fn commit(&self, state_changes: StateChanges) -> anyhow::Result<FlatStateCommitMetric> {
        let version = self
            .latest_version_and_root_hash_live_db()?
            .and_then(|(v, _)| v.checked_add(1))
            .unwrap_or(0);

        self.commit_internal(state_changes, version, true)
    }

    #[cfg(feature = "migration-script")]
    /// Commit the `state_changes` at the current latest version after checking an expected head.
    ///
    /// This is used by offline migration tooling that rewrites state at the current head version
    /// rather than appending a new slot/version pair. The expected version acts as a safety check
    /// against stale callers.
    pub fn commit_at_latest_checked(
        &self,
        state_changes: StateChanges,
        expected_latest: SlotNumber,
    ) -> anyhow::Result<FlatStateCommitMetric> {
        let current_latest = self.latest_version_and_root_hash_live_db()?.map(|(v, _)| v);
        let Some(current_latest) = current_latest else {
            anyhow::bail!(
                "cannot commit at latest: state database is empty (expected latest {})",
                expected_latest
            );
        };

        if current_latest != expected_latest.get() {
            anyhow::bail!(
                "latest version mismatch: expected {}, current latest {}",
                expected_latest,
                current_latest
            );
        }

        self.commit_internal(state_changes, current_latest, true)
    }

    fn commit_internal(
        &self,
        state_changes: StateChanges,
        version: u64,
        is_commit: bool,
    ) -> anyhow::Result<FlatStateCommitMetric> {
        let start_prepare = std::time::Instant::now();
        let prepare = start_prepare.elapsed();
        let start_write = std::time::Instant::now();

        let mut live_db_batch = rocksdb::WriteBatch::default();
        let mut archival_db_batch = rocksdb::WriteBatch::default();

        // 1. Lock caches.
        let inner = self.db_cache.inner.write();

        let kernel_cache = &inner.kernel_cache;
        let user_cache = &inner.user_cache;

        // 2. Update batches with kernel values.
        let metrics_kernel = VersionedDB::<_, DbCache>::update_versioned_db_batch(
            &mut live_db_batch,
            &mut archival_db_batch,
            &state_changes.kernel,
            version,
            kernel_cache,
            &self.live_db,
            &self.archival_db,
            is_commit,
        )?;

        let serialized_size_kernel = live_db_batch.size_in_bytes();
        let archival_serialized_size_kernel = archival_db_batch.size_in_bytes();

        // 3. Update batches with user values.
        let metrics_user = VersionedDB::<_, DbCache>::update_versioned_db_batch(
            &mut live_db_batch,
            &mut archival_db_batch,
            &state_changes.user,
            version,
            user_cache,
            &self.live_db,
            &self.archival_db,
            is_commit,
        )?;

        let serialized_size_user = live_db_batch.size_in_bytes() - serialized_size_kernel;
        let archival_serialized_size_user =
            archival_db_batch.size_in_bytes() - archival_serialized_size_kernel;

        // 4.Update root hash.
        DB::update_db_batch_with_schema_data(
            &mut archival_db_batch,
            &state_changes.root_hash_batch,
            &self.archival_db,
        )?;

        DB::update_db_batch_with_schema_data(
            &mut live_db_batch,
            &state_changes.root_hash_batch,
            &self.live_db,
        )?;

        // Write archival db batches.
        #[cfg(feature = "test-utils")]
        crate::test_utils::CommitFaultInjectionLocation::BeforeCommittingArchival
            .inject_fault_if_configured();
        self.archival_db.write_db_batch(archival_db_batch)?;

        // rockbound requirement:  `store_committed_archival_version` has to be called before before writing `live_db_batch`.
        self.kernel.store_committed_archival_version(version);
        self.user.store_committed_archival_version(version);
        crate::historical_state::read_path_stats::COMMITTED_VERSION
            .store(version, Ordering::Relaxed);

        // Write live db batch.
        if is_commit {
            #[cfg(feature = "test-utils")]
            crate::test_utils::CommitFaultInjectionLocation::BeforeCommittingLive
                .inject_fault_if_configured();
            self.live_db.write_db_batch(live_db_batch)?;
        }

        // 5. Release caches.
        drop(inner);

        // Update metrics once the cache lock is released.
        self.kernel.update_metrics(
            metrics_kernel,
            serialized_size_kernel,
            archival_serialized_size_kernel,
        );

        self.user.update_metrics(
            metrics_user,
            serialized_size_user,
            archival_serialized_size_user,
        );

        let write = start_write.elapsed();
        if is_commit {
            self.submit_read_metrics();
        }
        Ok(FlatStateCommitMetric { prepare, write })
    }

    /// Validate consistency between live and archival DBs, rollback archival changes if necessary.
    pub fn validate_and_rollback_archival(&self) -> anyhow::Result<()> {
        let live_version_and_root_hash = self.latest_version_and_root_hash_live_db()?;

        let Some((current_version_archival, root_hash_archival)) =
            self.latest_version_and_root_hash_archival_db()?
        else {
            assert!(live_version_and_root_hash.is_none());
            tracing::info!("Rollup Archival & Live DBs are empty, nothing to rollback");
            return Ok(());
        };

        let Some((current_version_live, root_hash_live)) = live_version_and_root_hash else {
            assert_eq!(current_version_archival, 0);
            anyhow::bail!("The Live DB is empty; please remove the Archival DB manually.")
        };

        if current_version_archival == current_version_live {
            assert_eq!(root_hash_archival, root_hash_live);
            return Ok(());
        }

        assert_eq!(
            current_version_archival,
            current_version_live + 1,
            "Live and Archival DBs are in unrecoverable state."
        );

        let prev_root_hash_archival = self
            .root_hash_from_archival_db_for_version(SlotNumber::new(current_version_live))?
            .unwrap_or_else(|| {
                panic!("Missing archival root hash for version {current_version_live}")
            });

        assert_eq!(prev_root_hash_archival, root_hash_live);

        self.rollback_archival(current_version_archival)
    }

    fn rollback_archival(&self, current_version_archival: u64) -> anyhow::Result<()> {
        let user_changes = keys_for_rollback(&self.user, current_version_archival)?;
        let kernel_changes = keys_for_rollback(&self.kernel, current_version_archival)?;

        let (user_batch, kernel_batch) = HistoricalStateReader::materialize_user_and_kernel_values(
            user_changes,
            kernel_changes,
        )?;

        let mut root_hash_batch = SchemaBatch::default();
        root_hash_batch.delete::<StateRootHashes>(&(
            current_version_archival.to_slot_number(),
            STATE_ROOT_HASH_SINGLETON,
        ))?;

        let state_changes = StateChanges {
            user: Arc::new(user_batch),
            kernel: Arc::new(kernel_batch),
            root_hash_batch: Arc::new(root_hash_batch),
        };

        // We rollback only archival db.
        self.commit_internal(state_changes, current_version_archival, false)?;

        Ok(())
    }
}

#[allow(clippy::type_complexity)]
fn keys_for_rollback<V, C>(
    db: &VersionedDB<V, C>,
    version_to_rollback: u64,
) -> anyhow::Result<Vec<(V::Key, Option<V::Value>)>>
where
    C: CacheForVersionedDB<V>,
    V::Key: Ord + Clone + std::hash::Hash + AsRef<[u8]>,
    V::Value: Clone + AsRef<[u8]>,
    V: SchemaWithVersion + Ord,
{
    // Get all keys committed at `version_to_rollback` and delete them.
    let prunable_keys = db.iter_pruning_keys_at_version(version_to_rollback)?;
    let mut data_to_materialize = Vec::new();

    for key in prunable_keys {
        let (version, key) = key.version_and_key();
        assert_eq!(version, version_to_rollback);
        data_to_materialize.push((key, None));
    }
    Ok(data_to_materialize)
}

struct Inner {
    user_cache: rockbound::CacheForSchema<NomtStateValues<UserNamespace>>,
    kernel_cache: rockbound::CacheForSchema<NomtStateValues<KernelNamespace>>,
}

/// Cache for the database.
#[derive(Clone)]
pub struct DbCache {
    inner: Arc<RwLock<Inner>>,
    /// Reads that skipped the cache because a commit held or was acquiring its write lock.
    user_bypasses: Arc<AtomicU64>,
    kernel_bypasses: Arc<AtomicU64>,
}

impl CacheForVersionedDB<NomtStateValues<UserNamespace>> for DbCache {
    fn write(
        &self,
    ) -> MappedRwLockWriteGuard<'_, rockbound::CacheForSchema<NomtStateValues<UserNamespace>>> {
        RwLockWriteGuard::map(self.inner.write(), |c: &mut Inner| &mut c.user_cache)
    }

    fn read(
        &self,
    ) -> MappedRwLockReadGuard<'_, rockbound::CacheForSchema<NomtStateValues<UserNamespace>>> {
        RwLockReadGuard::map(self.inner.read(), |c: &Inner| &c.user_cache)
    }

    fn try_read(
        &self,
    ) -> Option<MappedRwLockReadGuard<'_, rockbound::CacheForSchema<NomtStateValues<UserNamespace>>>>
    {
        let Some(lock) = self.inner.try_read() else {
            self.user_bypasses.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        Some(RwLockReadGuard::map(lock, |c: &Inner| &c.user_cache))
    }
}

impl CacheForVersionedDB<NomtStateValues<KernelNamespace>> for DbCache {
    fn write(
        &self,
    ) -> MappedRwLockWriteGuard<'_, rockbound::CacheForSchema<NomtStateValues<KernelNamespace>>>
    {
        RwLockWriteGuard::map(self.inner.write(), |c: &mut Inner| &mut c.kernel_cache)
    }

    fn read(
        &self,
    ) -> MappedRwLockReadGuard<'_, rockbound::CacheForSchema<NomtStateValues<KernelNamespace>>>
    {
        RwLockReadGuard::map(self.inner.read(), |c: &Inner| &c.kernel_cache)
    }

    fn try_read(
        &self,
    ) -> Option<
        MappedRwLockReadGuard<'_, rockbound::CacheForSchema<NomtStateValues<KernelNamespace>>>,
    > {
        let Some(lock) = self.inner.try_read() else {
            self.kernel_bypasses.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        Some(RwLockReadGuard::map(lock, |c: &Inner| &c.kernel_cache))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::CommitFaultInjectionLocation;
    use sov_db_types::{SlotKey, SlotValue};
    use std::{collections::HashMap, panic::AssertUnwindSafe, vec};
    use tempfile::TempDir;

    type Changes = Vec<(SlotKey, Option<SlotValue>)>;

    #[test]
    fn test_rollback_crash_before_commiting_archival() -> anyhow::Result<()> {
        test_rollback(CommitFaultInjectionLocation::BeforeCommittingArchival, 0)
    }

    #[test]
    fn test_rollback_crash_before_committing_live() -> anyhow::Result<()> {
        test_rollback(CommitFaultInjectionLocation::BeforeCommittingLive, 1)
    }

    fn assert_key_value(
        key: &SlotKey,
        value: Option<SlotValue>,
        version: u64,
        flat_db: &FlatStateDb,
    ) {
        {
            let key_version = flat_db
                .kernel
                .get_version_for_key(key, 99)
                .unwrap()
                .unwrap();
            assert_eq!(key_version, version);

            let value_from_fb = flat_db.kernel.get_historical_value(key, 99).unwrap();
            assert_eq!(value_from_fb, value);
        }
    }

    // This test commits data for version 0 of the rollup state and panics at various points during the commit for version 1.
    // Afterward, it checks whether the rollback logic correctly reverted the archival state.
    fn test_rollback(
        injection_location: CommitFaultInjectionLocation,
        archival_version: u64,
    ) -> anyhow::Result<()> {
        let tempdir = tempfile::tempdir().unwrap();
        let db_path = tempdir.path();
        let data = data_to_insert_per_version();

        // Key was inserted in version 0 and deleted in version 1
        let kernel_key1 = &make_key("kernel_key1");

        // Key was inserted in version 0 and overriden in version 1
        let kernel_key2 = &make_key("kernel_key2");

        // Commit version 0.
        {
            let version = 0;
            let flat_db = FlatStateDb::new(db_path.to_path_buf(), 1_000_000)?;

            let state_changes = data.change_set(version);
            flat_db.commit(state_changes).unwrap();
            assert_flat_state(version, version, &flat_db);

            let value_1 = make_value("kernel_key1", version);
            let value_2 = make_value("kernel_key2", version);

            assert_key_value(kernel_key1, Some(value_1), version, &flat_db);
            assert_key_value(kernel_key2, Some(value_2), version, &flat_db);
        }

        unlock_dbs(&tempdir);
        injection_location.set_crash_env();

        // Crash during commit of version 1.
        {
            let version = 1;
            let flat_db = FlatStateDb::new(db_path.to_path_buf(), 1_000_000)?;

            let state_changes = data.change_set(version);
            let res = std::panic::catch_unwind(AssertUnwindSafe(|| {
                flat_db.commit(state_changes).unwrap();
            }));

            assert!(res.is_err());
            assert_flat_state(0, archival_version, &flat_db);
        }

        unlock_dbs(&tempdir);

        // Rollback to version 0.
        {
            let flat_db = FlatStateDb::new(db_path.to_path_buf(), 1_000_000).unwrap();

            flat_db.validate_and_rollback_archival().unwrap();
            assert_flat_state(0, 0, &flat_db);

            // After rollback, the latest archival state must match version 0.
            for (k, v) in data.get_user_data_for_version(0).iter() {
                let value_from_archival_db = flat_db.user.get_historical_value(k, 99).unwrap();
                assert_eq!(v, &value_from_archival_db);
            }

            for (k, v) in data.get_kernel_data_for_version(0).iter() {
                let value_from_archival_db = flat_db.kernel.get_historical_value(k, 99).unwrap();
                assert_eq!(v, &value_from_archival_db);
            }

            let value_1 = make_value("kernel_key1", 0);
            let value_2 = make_value("kernel_key2", 0);

            assert_key_value(kernel_key1, Some(value_1), 0, &flat_db);
            assert_key_value(kernel_key2, Some(value_2), 0, &flat_db);
        }

        Ok(())
    }

    /// This test rolls back the archival state regardless of the version of the live state.
    #[test]
    fn test_rollback_skip_validation() -> anyhow::Result<()> {
        let tempdir = tempfile::tempdir().unwrap();
        let db_path = tempdir.path();

        let data = data_to_insert_per_version();

        {
            let version = 0;
            let flat_db = FlatStateDb::new(db_path.to_path_buf(), 1_000_000).unwrap();

            let state_changes = data.change_set(version);
            flat_db.commit(state_changes).unwrap();
            assert_flat_state(version, version, &flat_db);
        }

        unlock_dbs(&tempdir);

        {
            let version = 1;
            let flat_db = FlatStateDb::new(db_path.to_path_buf(), 1_000_000).unwrap();

            let state_changes = data.change_set(version);
            flat_db.commit(state_changes).unwrap();

            assert_flat_state(version, version, &flat_db);
        }

        unlock_dbs(&tempdir);

        {
            let version = 2;
            let flat_db = FlatStateDb::new(db_path.to_path_buf(), 1_000_000).unwrap();

            let state_changes = data.change_set(version);
            flat_db.commit(state_changes).unwrap();

            assert_flat_state(version, version, &flat_db);
        }

        unlock_dbs(&tempdir);

        // Rollbacks

        {
            let flat_db = FlatStateDb::new(db_path.to_path_buf(), 1_000_000).unwrap();

            flat_db.rollback_archival_one_slot().unwrap();

            let version = 2;
            assert_flat_state(version, version - 1, &flat_db);
        }

        unlock_dbs(&tempdir);

        {
            let flat_db = FlatStateDb::new(db_path.to_path_buf(), 1_000_000).unwrap();
            flat_db.rollback_archival_one_slot().unwrap();

            let version = 2;
            assert_flat_state(version, version - 2, &flat_db);

            for (k, v) in data.get_user_data_for_version(0).iter() {
                let value_from_archival_db = flat_db.user.get_historical_value(k, 99).unwrap();
                assert_eq!(v, &value_from_archival_db);
            }

            for (k, v) in data.get_kernel_data_for_version(0).iter() {
                let value_from_archival_db = flat_db.kernel.get_historical_value(k, 99).unwrap();
                assert_eq!(v, &value_from_archival_db);
            }
        }

        Ok(())
    }

    impl FlatStateDb {
        fn rollback_archival_one_slot(&self) -> anyhow::Result<()> {
            let (current_version_archival, _) =
                self.latest_version_and_root_hash_archival_db()?.unwrap();

            let _prev_root_hash_archival = self
                .root_hash_from_archival_db_for_version(SlotNumber::new(
                    current_version_archival - 1,
                ))?
                .unwrap();

            self.rollback_archival(current_version_archival)
        }
    }

    /// Pruning (which removes the OLDEST versions) and archival rollback (which removes the NEWEST
    /// version) must coexist without racing or corrupting each other. The pre-#2197/#2301 rollback
    /// depended on a dedicated pruning-hint table that no longer exists — rockbound now owns the
    /// pruning column families and `iter_pruning_keys_at_version`. This test commits several
    /// versions, runs a real pruning batch (advancing the pruned floor), then rolls back the newest
    /// archival version and asserts the result is self-consistent: no panic, pruned versions stay
    /// pruned, the rolled-back version is gone, and the surviving window reads correctly.
    #[test]
    fn test_rollback_after_pruning_is_consistent() {
        let tempdir = tempfile::tempdir().unwrap();
        let db_path = tempdir.path();

        let user_hot = make_key("hot_user");
        let kernel_hot = make_key("hot_kernel");
        let last_version = 5u64;
        let keep = 2u64;

        // Commit the same keys at every version 0..=5 (a fresh handle per commit, mirroring the
        // other rollback tests). After this the pruned floor will be `last_committed - keep`.
        for version in 0..=last_version {
            let flat_db = FlatStateDb::new(db_path.to_path_buf(), 1_000_000).unwrap();
            let user_changes = vec![(user_hot.clone(), Some(make_value("hot_user", version)))];
            let kernel_changes =
                vec![(kernel_hot.clone(), Some(make_value("hot_kernel", version)))];
            flat_db
                .commit(make_change_set(user_changes, kernel_changes, version))
                .unwrap();
            assert_flat_state(version, version, &flat_db);
            drop(flat_db);
            unlock_dbs(&tempdir);
        }

        // Run a real pruning batch the same way the pruner does: collect for user + kernel, merge,
        // and write into the archival DB.
        {
            let flat_db = FlatStateDb::new(db_path.to_path_buf(), 1_000_000).unwrap();
            let user_out = flat_db.user.collect_pruning_batch(keep, None).unwrap();
            let kernel_out = flat_db.kernel.collect_pruning_batch(keep, None).unwrap();
            let mut pruning_batch = user_out.batch;
            pruning_batch.merge(kernel_out.batch);
            flat_db.archival_db.write_schemas(&pruning_batch).unwrap();
            drop(flat_db);
            unlock_dbs(&tempdir);
        }

        // With last_committed = 5 and keep = 2, the cutoff is 3, so the historical rows for
        // versions 0,1,2 are physically deleted and versions 3,4,5 are retained. (The
        // `PrunedVersion` *error* surfaced by the higher-level reader is covered separately by the
        // sov-state and storage-manager tests; here we assert the physical effect on the archival
        // DB so we can reason about its interaction with rollback.)
        let oldest_available = last_version - keep; // = 3
        {
            let flat_db = FlatStateDb::new(db_path.to_path_buf(), 1_000_000).unwrap();

            // Pruned versions: the historical row is gone, so an as-of read finds nothing.
            for version in 0..oldest_available {
                assert_eq!(
                    flat_db
                        .user
                        .get_historical_value(&user_hot, version)
                        .unwrap(),
                    None,
                    "user hot key at pruned version {version} should have no historical row",
                );
                assert_eq!(
                    flat_db
                        .kernel
                        .get_historical_value(&kernel_hot, version)
                        .unwrap(),
                    None,
                    "kernel hot key at pruned version {version} should have no historical row",
                );
            }
            // Retained versions still read their exact value.
            for version in oldest_available..=last_version {
                assert_eq!(
                    flat_db
                        .user
                        .get_historical_value(&user_hot, version)
                        .unwrap(),
                    Some(make_value("hot_user", version)),
                    "retained user version {version} should read correctly after pruning",
                );
            }

            // Roll back the NEWEST archival version — the opposite end from pruning.
            flat_db.rollback_archival_one_slot().unwrap();
            // Live stays at 5, archival rolls back to 4: proves the newest version was removed
            // without panicking despite the pruned floor underneath.
            assert_flat_state(last_version, last_version - 1, &flat_db);

            // The new archival tip still reads correctly...
            assert_eq!(
                flat_db
                    .user
                    .get_historical_value(&user_hot, last_version - 1)
                    .unwrap(),
                Some(make_value("hot_user", last_version - 1)),
                "the new archival tip should still read correctly after rollback",
            );
            // ...and the rollback did NOT resurrect the pruned versions.
            for version in 0..oldest_available {
                assert_eq!(
                    flat_db
                        .user
                        .get_historical_value(&user_hot, version)
                        .unwrap(),
                    None,
                    "after rollback, pruned version {version} must stay gone (not resurrected)",
                );
            }
        }
    }

    fn assert_flat_state(live_db_version: u64, archival_db_version: u64, flat_db: &FlatStateDb) {
        let expected_root_hash_live_db = [live_db_version as u8; 64].to_vec();
        let root_hash_from_live_db = flat_db.root_hash_from_live_db().unwrap().unwrap();
        let root_hash_from_archival_db = flat_db.root_hash_from_archival_db().unwrap().unwrap();

        assert_eq!(expected_root_hash_live_db, root_hash_from_live_db);

        let expected_root_hash_archival_db = [archival_db_version as u8; 64].to_vec();
        assert_eq!(expected_root_hash_archival_db, root_hash_from_archival_db);

        assert_eq!(
            live_db_version,
            flat_db
                .latest_version_and_root_hash_live_db()
                .unwrap()
                .unwrap()
                .0
        );
        assert_eq!(
            archival_db_version,
            flat_db
                .latest_version_and_root_hash_archival_db()
                .unwrap()
                .unwrap()
                .0
        );
    }

    struct TestData {
        data: HashMap<u64, (Changes, Changes)>,
    }

    impl TestData {
        fn new() -> Self {
            Self {
                data: HashMap::new(),
            }
        }

        fn insert(
            &mut self,
            version: u64,
            op_user: Vec<OperationType>,
            op_kernel: Vec<OperationType>,
        ) {
            let user = make_data(op_user, version);
            let kernel = make_data(op_kernel, version);
            self.data.insert(version, (user, kernel));
        }

        fn get_user_data_for_version(&self, version: u64) -> Changes {
            self.data.get(&version).unwrap().0.clone()
        }

        fn get_kernel_data_for_version(&self, version: u64) -> Changes {
            self.data.get(&version).unwrap().1.clone()
        }

        fn change_set(&self, version: u64) -> StateChanges {
            make_change_set(
                self.get_user_data_for_version(version),
                self.get_kernel_data_for_version(version),
                version,
            )
        }
    }

    fn data_to_insert_per_version() -> TestData {
        let mut data = TestData::new();
        data.insert(
            0,
            vec![
                OperationType::Insert("user_key1"),
                OperationType::Insert("user_key2"),
                OperationType::Insert("user_key3"),
            ],
            vec![
                OperationType::Insert("kernel_key1"),
                OperationType::Insert("kernel_key2"),
            ],
        );

        data.insert(
            1,
            vec![
                OperationType::Delete("user_key1"),
                OperationType::Insert("user_key2"),
            ],
            vec![
                OperationType::Delete("kernel_key1"),
                OperationType::Insert("kernel_key2"),
            ],
        );

        data.insert(
            2,
            vec![
                OperationType::Delete("user_key1"),
                OperationType::Insert("user_key2"),
            ],
            vec![
                OperationType::Delete("kernel_key3"),
                OperationType::Insert("kernel_key11"),
            ],
        );

        data
    }

    enum OperationType {
        Insert(&'static str),
        Delete(&'static str),
    }

    fn make_key(key: &str) -> SlotKey {
        SlotKey::from_slice(key.as_bytes())
    }

    fn make_value(key_str: &str, version: u64) -> SlotValue {
        SlotValue::from(format!("{key_str}_value_{version}").as_str())
    }

    fn make_data(ops: Vec<OperationType>, version: u64) -> Changes {
        let mut data = Vec::new();

        for op in ops {
            match op {
                OperationType::Insert(key_str) => {
                    let key = make_key(key_str);
                    let value = make_value(key_str, version);
                    data.push((key, Some(value)));
                }
                OperationType::Delete(key) => {
                    let key = make_key(key);
                    data.push((key, None));
                }
            }
        }

        data
    }

    fn make_change_set(
        user_changes: Changes,
        kernel_changes: Changes,
        version: u64,
    ) -> StateChanges {
        let root_hash = [version as u8; 64].to_vec();
        let version = SlotNumber::new(version);
        HistoricalStateReader::materialize_values(user_changes, kernel_changes, root_hash, version)
            .unwrap()
    }

    fn unlock_dbs(temp_dir: &TempDir) {
        let lock_files = ["LOCK", "LOG", "LOG.old"];
        let dbs = ["state-db", "archival-state-db", "accessory", "blob_sender"];
        for lock_file in &lock_files {
            for db in &dbs {
                let _ = std::fs::remove_file(temp_dir.path().join(db).join(lock_file));
            }
        }
    }

    fn read_counter(flat_db: &FlatStateDb, name: &str) -> u64 {
        flat_db
            .read_counters()
            .into_iter()
            .find(|(counter, _)| *counter == name)
            .unwrap_or_else(|| panic!("counter {name} is not reported"))
            .1
    }

    #[cfg(feature = "cache-stats")]
    #[test]
    fn cache_hits_and_misses_are_counted() {
        let tempdir = tempfile::tempdir().unwrap();
        let flat_db = FlatStateDb::new(tempdir.path().to_path_buf(), 1_000_000).unwrap();
        flat_db
            .commit(data_to_insert_per_version().change_set(0))
            .unwrap();
        let hits_before = read_counter(&flat_db, "user_cache_hits");
        let misses_before = read_counter(&flat_db, "user_cache_misses");

        flat_db.user.get_live_value(&make_key("user_key1")).unwrap();
        flat_db.user.get_live_value(&make_key("missing")).unwrap();

        assert_eq!(
            read_counter(&flat_db, "user_cache_hits") - hits_before,
            1,
            "A committed key is served from the cache"
        );
        assert_eq!(
            read_counter(&flat_db, "user_cache_misses") - misses_before,
            1,
            "A key never seen before misses the cache"
        );
    }

    #[test]
    fn reads_during_a_commit_are_counted_as_bypasses() {
        let tempdir = tempfile::tempdir().unwrap();
        let flat_db = FlatStateDb::new(tempdir.path().to_path_buf(), 1_000_000).unwrap();

        let commit_lock = flat_db.db_cache.inner.write();
        flat_db.user.get_live_value(&make_key("user_key1")).unwrap();
        flat_db
            .kernel
            .get_live_value(&make_key("kernel_key1"))
            .unwrap();
        drop(commit_lock);

        assert_eq!(read_counter(&flat_db, "user_cache_bypasses"), 1);
        assert_eq!(read_counter(&flat_db, "kernel_cache_bypasses"), 1);
    }

    #[test]
    fn rocksdb_statistics_count_live_db_reads() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut config = crate::config::RollupDbConfig::default_in_path(tempdir.path().into());
        config.flat_state_rocksdb_statistics = true;
        let flat_db = FlatStateDb::new_with_customizations(
            tempdir.path().to_path_buf(),
            1_000_000,
            Some(&config.into()),
        )
        .unwrap();
        let gets_before = read_counter(&flat_db, "rocksdb_get_count");

        flat_db.user.get_live_value(&make_key("missing")).unwrap();

        assert_eq!(
            read_counter(&flat_db, "rocksdb_get_count") - gets_before,
            1,
            "A cache miss reads the live RocksDB once"
        );
    }
}
