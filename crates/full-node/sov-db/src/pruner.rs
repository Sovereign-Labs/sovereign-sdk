use std::sync::Arc;

use rockbound::schema::{KeyCodec, Schema};
use rockbound::{SchemaBatch, SchemaIterator, SchemaKey, SeekKeyEncoder, DB};
use sov_rollup_interface::common::SlotNumber;

use crate::metrics::nomt::PrunerMetric;
use crate::schema::tables::ModuleAccessoryState;
use crate::storage_manager::{PrunerJobOutput, DEFAULT_MAX_PRUNING_BATCH_SIZE};

type VersionedSchemaKey = (SchemaKey, SlotNumber);

/// Allows pruning old versions of keys.
pub struct Pruner {
    db: Arc<DB>,
    max_batch_size: Option<usize>,
}

impl Pruner {
    /// Creates a new pruner instance with the given database.
    pub fn new(db: Arc<DB>, max_batch_size: Option<usize>) -> Self {
        Self { db, max_batch_size }
    }

    /// Gathers delete operations for every version older than each key's newest version at
    /// or before `cutoff`, walking base keys downwards from below `resume_from` (or from the
    /// end of the key space).
    ///
    /// Both the keys examined and the keys queued for deletion are capped by
    /// `max_batch_size`. Capping inspection is what bounds the pass: a pass that finds
    /// nothing to prune would otherwise walk every base key in the database, so the scan is
    /// most expensive exactly when there is no work to do. The returned cursor names the last
    /// key this pass handled, so the next one starts strictly below it; `None` once the whole
    /// key space has been swept.
    pub fn collect_pruning_batch<T>(
        &self,
        cutoff: SlotNumber,
        resume_from: Option<SchemaKey>,
    ) -> anyhow::Result<(PrunerJobOutput, Option<SchemaKey>)>
    where
        T: Schema<Key = VersionedSchemaKey>,
        VersionedSchemaKey: SeekKeyEncoder<T> + KeyCodec<T>,
    {
        let start = std::time::Instant::now();
        let mut keys_inspected = 0;
        let mut keys_to_prune = 0;
        let mut pruning_batch = SchemaBatch::new();
        let mut hit_size_limit = false;
        let mut next_cursor = None;
        let max_batch_size = self
            .max_batch_size
            .unwrap_or(DEFAULT_MAX_PRUNING_BATCH_SIZE);

        let unique_base_keys = UniqueBaseKeysIterator::new(&self.db, resume_from)?;

        // For each unique base key, find versions to prune
        for base_key in unique_base_keys {
            keys_inspected += 1;
            let base_key = base_key?;
            if let Some((oldest_version, floor_version)) =
                self.prunable_range_for_base_key::<T>(&base_key, cutoff)?
            {
                keys_to_prune += 1;
                pruning_batch.delete_range::<T>(
                    &(base_key.clone(), oldest_version),
                    &(base_key.clone(), floor_version),
                )?;
            }
            if keys_to_prune >= max_batch_size || keys_inspected >= max_batch_size {
                hit_size_limit = true;
                next_cursor = Some(base_key);
                break;
            }
        }
        let pruning_time = start.elapsed();
        // Use the schema's column family name so user / kernel / accessory pruning runs
        // are distinguishable in metrics even when several schemas share one physical DB.
        sov_metrics::track_metrics(|tracker| {
            tracker.submit(PrunerMetric {
                db: T::COLUMN_FAMILY_NAME,
                keys_inspected,
                keys_to_prune,
                time: pruning_time,
            });
        });

        Ok((
            PrunerJobOutput {
                pruning_batch,
                hit_size_limit,
            },
            next_cursor,
        ))
    }

    /// The half-open range of versions of `base_key` that may be deleted: from its oldest
    /// version up to, but excluding, its newest version at or before `cutoff`.
    ///
    /// Keeping that floor entry is what makes a height cutoff safe. A read at any height at
    /// or after `cutoff` resolves to the newest version at or before it, so dropping the
    /// floor would make the key read as absent (or resolve to a newer value) rather than
    /// merely losing history. `None` when the key has no version at or before `cutoff`, or
    /// nothing older than it.
    fn prunable_range_for_base_key<T>(
        &self,
        base_key: &SchemaKey,
        cutoff: SlotNumber,
    ) -> anyhow::Result<Option<(SlotNumber, SlotNumber)>>
    where
        T: Schema<Key = VersionedSchemaKey>,
        VersionedSchemaKey: SeekKeyEncoder<T>,
    {
        let start = (base_key.clone(), SlotNumber::GENESIS);
        // `iter_range`'s upper bound is exclusive, so step past `cutoff` to include it.
        let end = (base_key.clone(), cutoff.saturating_add(1));

        let mut iter = self.db.iter_range::<T>(&start, &end)?.rev();
        iter.seek_to_last();
        let Some(floor) = iter.next().transpose()? else {
            return Ok(None);
        };

        let mut iter = self.db.iter_range::<T>(&start, &end)?;
        iter.seek_to_first();
        let oldest = iter
            .next()
            .transpose()?
            .expect("a floor version implies at least one version in range");

        if oldest.key.1 >= floor.key.1 {
            return Ok(None);
        }
        Ok(Some((oldest.key.1, floor.key.1)))
    }

    /// For accessory DB
    pub fn collect_pruning_batch_for_module_accessory_state(
        &self,
        cutoff: SlotNumber,
        resume_from: Option<SchemaKey>,
    ) -> anyhow::Result<(PrunerJobOutput, Option<SchemaKey>)> {
        self.collect_pruning_batch::<ModuleAccessoryState>(cutoff, resume_from)
    }
}

struct UniqueBaseKeysIterator<'a, T>
where
    T: Schema<Key = VersionedSchemaKey> + 'a,
    VersionedSchemaKey: SeekKeyEncoder<T>,
{
    iter: SchemaIterator<'a, T>,
}

impl<'a, T> UniqueBaseKeysIterator<'a, T>
where
    T: Schema<Key = VersionedSchemaKey> + 'a,
    VersionedSchemaKey: SeekKeyEncoder<T>,
{
    /// Walks base keys from the end of the key space downwards, or from below `resume_from`
    /// when a previous capped pass stopped there - that pass processed the key it names.
    fn new(db: &'a DB, resume_from: Option<SchemaKey>) -> anyhow::Result<Self> {
        let mut iter = db.iter::<T>()?.rev();
        match resume_from {
            // `seek` is "first key at or after the target" whichever way the iterator runs,
            // so seeking the cursor's highest version lands on the key *above* it and the
            // pass hands back what the last one already did. Step past its lowest version
            // instead, the same way `next` steps from one base key to the one below it.
            Some(key) => {
                iter.seek(&(key, SlotNumber::GENESIS))?;
                iter.next();
            }
            None => iter.seek_to_last(),
        }
        Ok(Self { iter })
    }
}

impl<'a, T> Iterator for UniqueBaseKeysIterator<'a, T>
where
    T: Schema<Key = VersionedSchemaKey> + 'a,
    VersionedSchemaKey: SeekKeyEncoder<T>,
{
    type Item = anyhow::Result<SchemaKey>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.iter.next()? {
            Ok(n) => {
                let (base, _version) = n.key;
                let zero = (base.clone(), SlotNumber::GENESIS);
                if let Err(e) = self.iter.seek(&zero) {
                    return Some(Err(e));
                }
                self.iter.next();
                Some(Ok(base))
            }
            Err(err) => Some(Err(err)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rockbound::DB;
    use sov_rollup_interface::common::SlotNumber;

    use crate::accessory_db::AccessoryDb;
    use crate::pruner::Pruner;
    use crate::schema::tables::ModuleAccessoryState;
    use crate::schema::types::slot_key::SlotValue;

    #[test]
    fn test_pruner() {
        // Here is data, where the first column is a key,
        // other columns are versions, cells are values:
        //
        // | _ | 0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9 |
        // | A | _ | _ | _ | _ | _ | _ | 0 | 1 | 2 | 3 |
        // | B | _ | _ | _ | _ | _ | _ | _ | 0 | 1 | 2 |
        // | C | 0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9 |
        // | D | 0 | _ | _ | 1 | _ | _ | 2 | _ | _ | 3 |
        // | E | 0 | 1 | 2 | _ | _ | _ | _ | _ | _ | _ |
        // | F | 0 | 1 | 2 | 3 | _ | _ | _ | _ | _ | _ |
        // | G | 0 | _ | _ | _ | _ | _ | _ | 1 | 2 | 3 |
        //
        // We set to keep only 3 versions.

        let tempdir = tempfile::tempdir().unwrap();
        let rocksdb = Arc::new(
            AccessoryDb::get_rockbound_options()
                .default_setup_db_as_subdir(tempdir.path())
                .unwrap(),
        );

        // Version 0: C=0, D=0, E=0, F=0, G=0
        let data_0 = AccessoryDb::materialize_values(
            vec![
                (b"C".to_vec(), Some(SlotValue::from(vec![0]))),
                (b"D".to_vec(), Some(SlotValue::from(vec![0]))),
                (b"E".to_vec(), Some(SlotValue::from(vec![0]))),
                (b"F".to_vec(), Some(SlotValue::from(vec![0]))),
                (b"G".to_vec(), Some(SlotValue::from(vec![0]))),
            ],
            SlotNumber::new(0),
        )
        .unwrap();
        rocksdb.write_schemas(&data_0).unwrap();

        // Version 1: C=1, E=1, F=1
        let data_1 = AccessoryDb::materialize_values(
            vec![
                (b"C".to_vec(), Some(SlotValue::from(vec![1]))),
                (b"E".to_vec(), Some(SlotValue::from(vec![1]))),
                (b"F".to_vec(), Some(SlotValue::from(vec![1]))),
            ],
            SlotNumber::new(1),
        )
        .unwrap();
        rocksdb.write_schemas(&data_1).unwrap();

        // Version 2: C=2, E=2, F=2
        let data_2 = AccessoryDb::materialize_values(
            vec![
                (b"C".to_vec(), Some(SlotValue::from(vec![2]))),
                (b"E".to_vec(), Some(SlotValue::from(vec![2]))),
                (b"F".to_vec(), Some(SlotValue::from(vec![2]))),
            ],
            SlotNumber::new(2),
        )
        .unwrap();
        rocksdb.write_schemas(&data_2).unwrap();

        // Version 3: C=3, D=1, F=3
        let data_3 = AccessoryDb::materialize_values(
            vec![
                (b"C".to_vec(), Some(SlotValue::from(vec![3]))),
                (b"D".to_vec(), Some(SlotValue::from(vec![1]))),
                (b"F".to_vec(), Some(SlotValue::from(vec![3]))),
            ],
            SlotNumber::new(3),
        )
        .unwrap();
        rocksdb.write_schemas(&data_3).unwrap();

        // Version 4: C=4
        let data_4 = AccessoryDb::materialize_values(
            vec![(b"C".to_vec(), Some(SlotValue::from(vec![4])))],
            SlotNumber::new(4),
        )
        .unwrap();
        rocksdb.write_schemas(&data_4).unwrap();

        // Version 5: C=5
        let data_5 = AccessoryDb::materialize_values(
            vec![(b"C".to_vec(), Some(SlotValue::from(vec![5])))],
            SlotNumber::new(5),
        )
        .unwrap();
        rocksdb.write_schemas(&data_5).unwrap();

        // Version 6: A=0, C=6, D=2
        let data_6 = AccessoryDb::materialize_values(
            vec![
                (b"A".to_vec(), Some(SlotValue::from(vec![0]))),
                (b"C".to_vec(), Some(SlotValue::from(vec![6]))),
                (b"D".to_vec(), Some(SlotValue::from(vec![2]))),
            ],
            SlotNumber::new(6),
        )
        .unwrap();
        rocksdb.write_schemas(&data_6).unwrap();

        // Version 7: A=1, B=0, C=7, G=1
        let data_7 = AccessoryDb::materialize_values(
            vec![
                (b"A".to_vec(), Some(SlotValue::from(vec![1]))),
                (b"B".to_vec(), Some(SlotValue::from(vec![0]))),
                (b"C".to_vec(), Some(SlotValue::from(vec![7]))),
                (b"G".to_vec(), Some(SlotValue::from(vec![1]))),
            ],
            SlotNumber::new(7),
        )
        .unwrap();
        rocksdb.write_schemas(&data_7).unwrap();

        // Version 8: A=2, B=1, C=8, G=2
        let data_8 = AccessoryDb::materialize_values(
            vec![
                (b"A".to_vec(), Some(SlotValue::from(vec![2]))),
                (b"B".to_vec(), Some(SlotValue::from(vec![1]))),
                (b"C".to_vec(), Some(SlotValue::from(vec![8]))),
                (b"G".to_vec(), Some(SlotValue::from(vec![2]))),
            ],
            SlotNumber::new(8),
        )
        .unwrap();
        rocksdb.write_schemas(&data_8).unwrap();

        // Version 9: A=3, B=2, C=9, D=3, G=3
        let data_9 = AccessoryDb::materialize_values(
            vec![
                (b"A".to_vec(), Some(SlotValue::from(vec![3]))),
                (b"B".to_vec(), Some(SlotValue::from(vec![2]))),
                (b"C".to_vec(), Some(SlotValue::from(vec![9]))),
                (b"D".to_vec(), Some(SlotValue::from(vec![3]))),
                (b"G".to_vec(), Some(SlotValue::from(vec![3]))),
            ],
            SlotNumber::new(9),
        )
        .unwrap();
        rocksdb.write_schemas(&data_9).unwrap();

        let pruner = Pruner::new(rocksdb.clone(), None);

        // Head is version 9 and we keep 3, so the cutoff is 6: every key keeps its newest
        // version at or before 6 (its floor) plus everything after, and loses the rest.
        let (output, next_cursor) = pruner
            .collect_pruning_batch::<ModuleAccessoryState>(SlotNumber::new(6), None)
            .unwrap();
        rocksdb.write_schemas(&output.pruning_batch).unwrap();
        assert!(!output.hit_size_limit, "uncapped pass must sweep every key");
        assert!(next_cursor.is_none(), "a complete sweep leaves no cursor");

        // B has no version at or before the cutoff, so there is no floor to keep and nothing
        // older to drop. G's floor is its oldest version, so it is already minimal. E and F
        // are the cold keys a per-key count would never have touched.
        let expected: &[(&[u8], &[u64])] = &[
            (b"A", &[6, 7, 8, 9]),
            (b"B", &[7, 8, 9]),
            (b"C", &[6, 7, 8, 9]),
            (b"D", &[6, 9]),
            (b"E", &[2]),
            (b"F", &[3]),
            (b"G", &[0, 7, 8, 9]),
        ];
        for (key, kept) in expected {
            for version in 0..=9u64 {
                let present = rocksdb
                    .get::<ModuleAccessoryState>(&(key.to_vec(), SlotNumber::new(version)))
                    .unwrap()
                    .is_some();
                assert_eq!(
                    present,
                    kept.contains(&version),
                    "key {} version {version}: expected present={}",
                    String::from_utf8_lossy(key),
                    kept.contains(&version),
                );
            }
        }
    }

    /// A capped pass must resume where the last one stopped: inspecting at most
    /// `max_batch_size` base keys per pass is only safe if the cursor eventually reaches every
    /// key, so draining in small passes has to land on the same state as one uncapped pass.
    #[test]
    fn capped_passes_sweep_the_whole_key_space() {
        fn seed(db: &DB) {
            for version in 0..6u64 {
                let writes = (0..20u8)
                    .map(|k| (vec![b'k', k], Some(SlotValue::from(vec![version as u8]))))
                    .collect::<Vec<_>>();
                let batch =
                    AccessoryDb::materialize_values(writes, SlotNumber::new(version)).unwrap();
                db.write_schemas(&batch).unwrap();
            }
        }
        fn surviving(db: &DB) -> Vec<(Vec<u8>, u64)> {
            let mut out = Vec::new();
            for k in 0..20u8 {
                for version in 0..6u64 {
                    let key = (vec![b'k', k], SlotNumber::new(version));
                    if db.get::<ModuleAccessoryState>(&key).unwrap().is_some() {
                        out.push((key.0, version));
                    }
                }
            }
            out
        }

        let cutoff = SlotNumber::new(4);

        let uncapped_dir = tempfile::tempdir().unwrap();
        let uncapped = Arc::new(
            AccessoryDb::get_rockbound_options()
                .default_setup_db_as_subdir(uncapped_dir.path())
                .unwrap(),
        );
        seed(&uncapped);
        let (output, cursor) = Pruner::new(uncapped.clone(), None)
            .collect_pruning_batch::<ModuleAccessoryState>(cutoff, None)
            .unwrap();
        uncapped.write_schemas(&output.pruning_batch).unwrap();
        assert!(cursor.is_none());

        // A cap of 1 makes no progress at all if the cursor resumes at or above the key it
        // names, and a cap of 2 repeats the same pair forever; both used to pass silently,
        // one by skipping every key below the first and the other by never terminating.
        for cap in [1usize, 2, 3, 7, 20, 50] {
            let capped_dir = tempfile::tempdir().unwrap();
            let capped = Arc::new(
                AccessoryDb::get_rockbound_options()
                    .default_setup_db_as_subdir(capped_dir.path())
                    .unwrap(),
            );
            seed(&capped);
            let pruner = Pruner::new(capped.clone(), Some(cap));
            let mut resume = None;
            let mut passes = 0;
            loop {
                let (output, next) = pruner
                    .collect_pruning_batch::<ModuleAccessoryState>(cutoff, resume)
                    .unwrap();
                capped.write_schemas(&output.pruning_batch).unwrap();
                passes += 1;
                assert!(passes <= 30, "cap {cap} failed to terminate");
                match next {
                    Some(_) => resume = next,
                    None => break,
                }
            }
            assert_eq!(
                surviving(&capped),
                surviving(&uncapped),
                "cap {cap} must drain to the same state as a single uncapped pass"
            );
            // 20 keys at a full `cap` of progress each, plus at most one pass that finds
            // nothing left. Resuming at or above the cursor key costs a key per pass and
            // shows up here long before it shows up as a stall.
            assert!(
                passes <= 20_usize.div_ceil(cap) + 1,
                "cap {cap} took {passes} passes; each must advance a full cap"
            );
        }
    }
}
