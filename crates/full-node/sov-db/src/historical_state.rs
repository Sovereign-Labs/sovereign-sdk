use std::fmt::Debug;
use std::sync::Arc;

use rockbound::cache::delta_reader::DeltaReader;
use rockbound::versioned_db::{VersionedDeltaReader, VersionedSchemaBatch};
use rockbound::{SchemaBatch, SchemaValue};
use sov_rollup_interface::common::SlotNumber;

use crate::flat_db::DbCache;
use crate::metrics::StateMaterializationMetrics;
use crate::namespaces::{KernelNamespace, UserNamespace};
use crate::schema::namespace::NomtStateValues;
use crate::schema::tables::StateRootHashes;
use crate::schema::types::slot_key::{SlotKey, SlotValue};
use crate::schema::types::StateRootHashId;

pub(crate) const STATE_ROOT_HASH_SINGLETON: StateRootHashId = StateRootHashId(0);

/// Soak instrumentation: classifies `get_latest_borrowed` reads by whether the reader's version is
/// older than the last flat-state commit. Stale readers fall back to the archival seek for keys not
/// found in their snapshots.
pub(crate) mod read_path_stats {
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Last committed flat-state version, `u64::MAX` until the first commit.
    pub(crate) static COMMITTED_VERSION: AtomicU64 = AtomicU64::new(u64::MAX);
    pub(crate) static FRESH_READS: AtomicU64 = AtomicU64::new(0);
    pub(crate) static FRESH_NANOS: AtomicU64 = AtomicU64::new(0);
    pub(crate) static STALE_READS: AtomicU64 = AtomicU64::new(0);
    pub(crate) static STALE_NANOS: AtomicU64 = AtomicU64::new(0);

    pub(crate) fn timed<T>(reader_version: Option<u64>, read: impl FnOnce() -> T) -> T {
        let committed = COMMITTED_VERSION.load(Ordering::Relaxed);
        let stale = committed != u64::MAX && reader_version.is_some_and(|v| committed > v);
        let start = std::time::Instant::now();
        let result = read();
        let nanos = start.elapsed().as_nanos() as u64;
        let (reads, total) = if stale {
            (&STALE_READS, &STALE_NANOS)
        } else {
            (&FRESH_READS, &FRESH_NANOS)
        };
        reads.fetch_add(1, Ordering::Relaxed);
        total.fetch_add(nanos, Ordering::Relaxed);
        result
    }
}

type KvPair = (SlotKey, Option<SlotValue>);

/// A typed wrapper around the [`DeltaReader`] for reading materializing historical rollup state.
#[derive(Clone)]
pub struct HistoricalStateReader {
    /// The underlying [`DeltaReader`] correctly routes requests to previous snapshots and/or [`rockbound::DB`]
    user: VersionedDeltaReader<NomtStateValues<UserNamespace>, DbCache>,
    /// The underlying [`DeltaReader`] correctly routes requests to previous snapshots and/or [`rockbound::DB`]
    kernel: VersionedDeltaReader<NomtStateValues<KernelNamespace>, DbCache>,
    root_hash_reader: DeltaReader,

    /// The [`SlotNumber`] that will be used for the next batch of writes to the DB
    /// This [`SlotNumber`] is also used for querying data,
    /// so if this instance of [`HistoricalStateReader`] is used as read-only, it won't see newer data.
    next_version: SlotNumber,
}

/// A collection of changes to the state db. Includes versioned changes to user/kernel state, and a plain schema batch of changes to any other columns.
#[derive(Debug, Default, Clone)]
pub struct StateChanges {
    pub(crate) user: Arc<VersionedSchemaBatch<NomtStateValues<UserNamespace>>>,
    pub(crate) kernel: Arc<VersionedSchemaBatch<NomtStateValues<KernelNamespace>>>,
    pub(crate) root_hash_batch: Arc<SchemaBatch>,
}

impl HistoricalStateReader {
    // Used for testing only.
    #[cfg(test)]
    fn new_empty(flat_state: &crate::storage_manager::FlatStateDb) -> Self {
        let version = flat_state
            .latest_version_and_root_hash_live_db()
            .unwrap()
            .map(|(v, _)| v);

        let kernel = VersionedDeltaReader::new(flat_state.get_kernel_db().clone(), version, vec![]);
        let user = VersionedDeltaReader::new(flat_state.get_user_db().clone(), version, vec![]);

        let root_hash_reader = DeltaReader::new(flat_state.get_db(), vec![]);
        let next_version = match user.latest_version() {
            Some(latest_version) => SlotNumber::new(
                latest_version
                    .checked_add(1)
                    .expect("State version overflow. It's all over."),
            ),
            None => SlotNumber::GENESIS,
        };
        Self {
            user,
            kernel,
            root_hash_reader,
            next_version,
        }
    }

    /// Create a new instance of [`HistoricalStateReader`].
    pub fn new(
        user: VersionedDeltaReader<NomtStateValues<UserNamespace>, DbCache>,
        kernel: VersionedDeltaReader<NomtStateValues<KernelNamespace>, DbCache>,
        root_hash_reader: DeltaReader,
    ) -> Self {
        // Cross check the versions across all three dbs
        assert_eq!(
            user.latest_version(),
            kernel.latest_version(),
            "User and kernel must have the same latest version"
        );
        assert_eq!(
            user.latest_version(),
            Self::last_version_from_reader(&root_hash_reader)
                .expect("Failed to get last version from db")
                .map(|v| v.get()),
            "Other must have the same last version as user"
        );
        let next_version = match user.latest_version() {
            Some(latest_version) => SlotNumber::new(
                latest_version
                    .checked_add(1)
                    .expect("State version overflow. It's all over."),
            ),
            None => SlotNumber::GENESIS,
        };
        Self {
            user,
            kernel,
            root_hash_reader,
            next_version,
        }
    }

    /// Get the latest root hash entry from [`DeltaReader`].
    pub fn last_version_from_reader(reader: &DeltaReader) -> anyhow::Result<Option<SlotNumber>> {
        let last_root_hash = reader.get_largest::<StateRootHashes>()?;
        let last_root_hash_version = last_root_hash.map(|((version, _key), _)| version);

        Ok(last_root_hash_version)
    }

    /// Get the current value of the `next_version` counter
    pub fn get_next_version(&self) -> SlotNumber {
        self.next_version
    }

    /// The last version used for writes.
    pub fn last_version(&self) -> Option<SlotNumber> {
        self.next_version.checked_sub(1)
    }

    /// The last version committed to the database.
    /// Can differ from [`Self::last_version`] in case if a newer version has been written to the underlying database.
    pub fn last_version_unbound(&self) -> anyhow::Result<SlotNumber> {
        Self::last_version_from_reader(&self.root_hash_reader)
            .map(|v| v.unwrap_or(SlotNumber::GENESIS))
    }

    /// The latest root hash available. This is the newer of the value from the newest delta in memory and the value from the underlying db.
    pub fn latest_root_and_version_unbound(
        &self,
    ) -> anyhow::Result<Option<(SlotNumber, SchemaValue)>> {
        let reader = &self.root_hash_reader;
        let last_root_hash_entry = reader.get_largest::<StateRootHashes>()?;
        Ok(last_root_hash_entry.map(|((version, _), root)| (version, root)))
    }

    /// Get an optional value from the database, given a version and a key hash.
    pub fn get_user_value_option_by_key(&self, key: &SlotKey) -> anyhow::Result<Option<SlotValue>> {
        read_path_stats::timed(self.user.latest_version(), || {
            self.user.get_latest_borrowed(key)
        })
    }

    /// Get the very latest version of the given key from the database.
    pub fn get_user_value_option_by_key_unbound(
        &self,
        key: &SlotKey,
    ) -> anyhow::Result<Option<SlotValue>> {
        self.user.get_latest_borrowed_unbound(key)
    }

    /// Iterate over all user values with the given prefix.
    pub fn iter_user_values_with_prefix<'a>(
        &'a self,
        prefix: &SlotKey,
    ) -> anyhow::Result<Option<impl Iterator<Item = KvPair> + 'a>> {
        Ok(Some(self.user.iter_with_prefix(prefix.clone())?))
    }

    /// Iterate over all kernel values with the given prefix.
    pub fn iter_kernel_values_with_prefix<'a>(
        &'a self,
        prefix: &SlotKey,
    ) -> anyhow::Result<Option<impl Iterator<Item = KvPair> + 'a>> {
        Ok(Some(self.kernel.iter_with_prefix(prefix.clone())?))
    }

    /// Iterate over all user values with the given prefix starting from the given cursor (inclusive)
    pub fn iter_user_values_with_prefix_and_cursor<'a>(
        &'a self,
        prefix: &SlotKey,
        cursor: Option<SlotKey>,
    ) -> anyhow::Result<Option<impl Iterator<Item = KvPair> + 'a>> {
        Ok(Some(
            self.user
                .iter_with_prefix_and_cursor(prefix.clone(), cursor)?,
        ))
    }

    /// Iterate over all kernel values with the given prefix starting from the given cursor (inclusive)
    pub fn iter_kernel_values_with_prefix_and_cursor<'a>(
        &'a self,
        prefix: &SlotKey,
        cursor: Option<SlotKey>,
    ) -> anyhow::Result<Option<impl Iterator<Item = KvPair> + 'a>> {
        Ok(Some(
            self.kernel
                .iter_with_prefix_and_cursor(prefix.clone(), cursor)?,
        ))
    }

    /// Get the very latest version of the given key from the database.
    pub fn get_kernel_value_option_by_key_unbound(
        &self,
        key: &SlotKey,
    ) -> anyhow::Result<Option<SlotValue>> {
        self.kernel.get_latest_borrowed_unbound(key)
    }

    /// Get a value from the historical state, given a version and a key hash.
    pub fn get_user_value_option_by_key_historical(
        &self,
        key: &SlotKey,
        version: SlotNumber,
    ) -> anyhow::Result<Option<SlotValue>> {
        Ok(self.user.get_historical_borrowed(key, version.get())?)
    }

    /// Get an optional value from the database, given a version and a key hash.
    pub fn get_kernel_value_option_by_key(
        &self,
        key: &SlotKey,
    ) -> anyhow::Result<Option<SlotValue>> {
        read_path_stats::timed(self.kernel.latest_version(), || {
            self.kernel.get_latest_borrowed(key)
        })
    }

    /// Get a value from the historical state, given a version and a key hash.
    pub fn get_kernel_value_option_by_key_historical(
        &self,
        key: &SlotKey,
        version: SlotNumber,
    ) -> anyhow::Result<Option<SlotValue>> {
        Ok(self.kernel.get_historical_borrowed(key, version.get())?)
    }

    /// Get the serialized root hash for a given version.
    pub fn get_serialized_root_hash_from_reader(
        reader: &DeltaReader,
        version: SlotNumber,
    ) -> anyhow::Result<Option<SchemaValue>> {
        let key = (version, STATE_ROOT_HASH_SINGLETON);
        let value = reader.get_prev::<StateRootHashes>(&key)?;
        Ok(value.map(|(_, value)| value))
    }

    /// Get the serialized root hash for a given version.
    pub fn get_serialized_root_hash(
        &self,
        version: SlotNumber,
    ) -> anyhow::Result<Option<SchemaValue>> {
        Self::get_serialized_root_hash_from_reader(&self.root_hash_reader, version)
    }

    /// Collects a sequence of key-value pairs into [`SchemaBatch`].
    pub fn materialize_values(
        user_changes: impl IntoIterator<Item = (SlotKey, Option<SlotValue>)>,
        kernel_changes: impl IntoIterator<Item = (SlotKey, Option<SlotValue>)>,
        root_hash: SchemaValue,
        version: SlotNumber,
    ) -> anyhow::Result<StateChanges> {
        let mut root_hash_batch = SchemaBatch::default();

        let (user_batch, kernel_batch) =
            Self::materialize_user_and_kernel_values(user_changes, kernel_changes)?;

        tracing::trace!(
            %version,
            root_hash = %hex::encode(&root_hash),
            "Materialized root hash"
        );

        root_hash_batch
            .put::<StateRootHashes>(&(version, STATE_ROOT_HASH_SINGLETON), &root_hash)?;

        Ok(StateChanges {
            user: Arc::new(user_batch),
            kernel: Arc::new(kernel_batch),
            root_hash_batch: Arc::new(root_hash_batch),
        })
    }

    /// Collects a sequence of key-value pairs into [`SchemaBatch`] for user & kernel changes.
    #[allow(clippy::type_complexity)]
    pub fn materialize_user_and_kernel_values(
        user_changes: impl IntoIterator<Item = (SlotKey, Option<SlotValue>)>,
        kernel_changes: impl IntoIterator<Item = (SlotKey, Option<SlotValue>)>,
    ) -> anyhow::Result<(
        VersionedSchemaBatch<NomtStateValues<UserNamespace>>,
        VersionedSchemaBatch<NomtStateValues<KernelNamespace>>,
    )> {
        let mut metric = StateMaterializationMetrics::new();
        // Collecting builds each map in one pass over the (already sorted) writes, instead of one
        // tree descent per key. A `None` value is a delete, same as `delete_versioned`.
        let kernel_batch =
            VersionedSchemaBatch::from(kernel_changes.into_iter().inspect(|(key, value)| {
                metric.inc_kernel_items();
                metric.track_key_value_size(key, value);
            }));
        let user_batch =
            VersionedSchemaBatch::from(user_changes.into_iter().inspect(|(key, value)| {
                metric.inc_user_items();
                metric.track_key_value_size(key, value);
            }));
        if metric.user_items > 0 && metric.kernel_items == 0 {
            anyhow::bail!(
                "User namespace got updated without kernel namespace, but always should be."
            );
        }

        sov_metrics::track_metrics(|tracker| {
            tracker.submit(metric);
        });

        Ok((user_batch, kernel_batch))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage_manager::FlatStateDb;

    #[test]
    fn verify_last_version_bumped_properly() {
        let tempdir = tempfile::tempdir().unwrap();
        let db_path = tempdir.path();
        let rocksdb = FlatStateDb::new(db_path.to_path_buf(), 1_000_000).unwrap(); // Use a 1MB state cache for tests

        let key1 = b"AAA";
        let key2 = b"BBB";

        let writes = vec![
            vec![(SlotKey::from_slice(key2), Some(vec![1, 1, 1].into()))],
            vec![(SlotKey::from_slice(key1), Some(vec![2, 2, 2].into()))],
            vec![(SlotKey::from_slice(key1), Some(vec![3, 3, 3].into()))],
            vec![(SlotKey::from_slice(key1), Some(vec![4, 4, 4].into()))],
        ];
        for (idx, kernel_writes) in writes.into_iter().enumerate() {
            let historical_state = HistoricalStateReader::new_empty(&rocksdb);
            let slot_number = SlotNumber::new(idx as u64);
            assert_eq!(slot_number.checked_sub(1), historical_state.last_version());
            assert_eq!(slot_number, historical_state.get_next_version());

            let root_hash = [idx as u8; 64].to_vec();

            let changes = HistoricalStateReader::materialize_values(
                vec![],
                kernel_writes,
                root_hash,
                slot_number,
            )
            .unwrap();
            rocksdb.commit(changes).unwrap();
        }
    }

    #[test]
    fn test_no_bound_on_passed_version() {
        let tempdir = tempfile::tempdir().unwrap();
        let db_path = tempdir.path();
        let rocksdb = FlatStateDb::new(db_path.to_path_buf(), 1_000_000).unwrap(); // Use a 1MB state cache for tests

        // Create two independent readers on the same database.
        let reader1 = HistoricalStateReader::new_empty(&rocksdb);
        let reader2 = HistoricalStateReader::new_empty(&rocksdb);

        // --- First set of changes (version 0) ---
        let version0 = SlotNumber::new(0);
        assert_eq!(reader1.get_next_version(), version0);
        assert_eq!(reader2.get_next_version(), version0);

        let root_hash0 = vec![1; 64];
        let changes0 = HistoricalStateReader::materialize_values(
            vec![],
            vec![(
                SlotKey::from_slice(b"key1"),
                Some(b"value1".to_vec().into()),
            )],
            root_hash0.clone(),
            version0,
        )
        .unwrap();
        rocksdb.commit(changes0).unwrap();
        assert_eq!(reader1.get_next_version(), version0);
        assert_eq!(reader2.get_next_version(), version0);

        // Both readers should see the new latest version and be able to query the root hash.
        assert_eq!(
            reader1.get_serialized_root_hash(version0).unwrap(),
            Some(root_hash0.clone())
        );
        assert_eq!(
            reader2.get_serialized_root_hash(version0).unwrap(),
            Some(root_hash0.clone())
        );

        // --- Second set of changes (version 1) ---
        let version1 = SlotNumber::new(1);
        let root_hash1 = vec![2; 64];
        let changes1 = HistoricalStateReader::materialize_values(
            vec![],
            vec![(
                SlotKey::from_slice(b"key2"),
                Some(b"value2".to_vec().into()),
            )],
            root_hash1.clone(),
            version1,
        )
        .unwrap();
        rocksdb.commit(changes1).unwrap();
        assert_eq!(reader1.get_next_version(), version0);
        assert_eq!(reader2.get_next_version(), version0);

        // Both readers should again see the and be able to query the new root hash.
        assert_eq!(
            reader1.get_serialized_root_hash(version1).unwrap(),
            Some(root_hash1.clone())
        );
        assert_eq!(
            reader2.get_serialized_root_hash(version1).unwrap(),
            Some(root_hash1.clone())
        );

        // They should also still be able to query the old root hash.
        assert_eq!(
            reader1.get_serialized_root_hash(version0).unwrap(),
            Some(root_hash0.clone())
        );
        assert_eq!(
            reader2.get_serialized_root_hash(version0).unwrap(),
            Some(root_hash0)
        );
    }

    #[test]
    fn test_unbound_last_version() {
        let tempdir = tempfile::tempdir().unwrap();
        let db_path = tempdir.path();
        let rocksdb = FlatStateDb::new(db_path.to_path_buf(), 1_000_000).unwrap(); // Use a 1MB state cache for tests

        let reader1 = HistoricalStateReader::new_empty(&rocksdb);
        let reader2 = HistoricalStateReader::new_empty(&rocksdb);

        // Initially, both should see no last version
        assert_eq!(reader1.last_version(), None);
        assert_eq!(reader2.last_version(), None);
        assert_eq!(reader1.last_version_unbound().unwrap(), SlotNumber::GENESIS);
        assert_eq!(reader2.last_version_unbound().unwrap(), SlotNumber::GENESIS);

        // Reader1 materializes data at version 0
        let version0 = SlotNumber::new(0);
        let changes0 = HistoricalStateReader::materialize_values(
            vec![],
            vec![(
                SlotKey::from_slice(b"key1"),
                Some(b"value1".to_vec().into()),
            )],
            vec![1; 64],
            version0,
        )
        .unwrap();
        rocksdb.commit(changes0).unwrap();

        // Reader1's bound version stays the same, but unbound sees the update
        assert_eq!(reader1.last_version(), None);
        assert_eq!(reader1.last_version_unbound().unwrap(), SlotNumber::GENESIS);

        // Reader2 also sees the update through unbound, but not through bound
        assert_eq!(reader2.last_version(), None);
        assert_eq!(reader2.last_version_unbound().unwrap(), SlotNumber::GENESIS);

        // Reader2 materializes data at version 1
        let version1 = SlotNumber::new(1);
        let changes1 = HistoricalStateReader::materialize_values(
            vec![],
            vec![(
                SlotKey::from_slice(b"key2"),
                Some(b"value2".to_vec().into()),
            )],
            vec![2; 64],
            version1,
        )
        .unwrap();
        rocksdb.commit(changes1).unwrap();

        // Both readers see the latest version through unbound
        assert_eq!(reader1.last_version_unbound().unwrap(), version1);
        assert_eq!(reader2.last_version_unbound().unwrap(), version1);

        // But their bound versions remain unchanged
        assert_eq!(reader1.last_version(), None);
        assert_eq!(reader2.last_version(), None);
    }
}
