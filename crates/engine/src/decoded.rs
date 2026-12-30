//! Optional, local cache of complete projections of immutable managed files.
//! Manifests, admission, policies and DataFusion filters are always evaluated.
//! Never cache partial row groups, result sets, delete or encrypted tasks.
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use datafusion::arrow::record_batch::RecordBatch;
use datafusion::error::Result;
use futures::StreamExt;
use futures::stream::{self, BoxStream};
use iceberg::scan::FileScanTask;
use uuid::Uuid;

type Batches = BoxStream<'static, Result<RecordBatch>>;
// Keep incomplete projections bounded across simultaneous queries. A permit
// is released on clean EOF, rejection, error or stream cancellation.
struct Filling {
    cache: Arc<Cache>,
    bytes: usize,
}

impl Drop for Filling {
    fn drop(&mut self) {
        self.cache
            .filling
            .fetch_sub(self.bytes, std::sync::atomic::Ordering::Relaxed);
    }
}

impl Filling {
    fn reserve(&mut self, size: usize) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        let budget = self.cache.limit.min(512 << 20);
        if self
            .cache
            .filling
            .try_update(Relaxed, Relaxed, |n| {
                n.checked_add(size).filter(|x| *x <= budget)
            })
            .is_err()
        {
            return false;
        }
        self.bytes += size;
        true
    }
}

pub(crate) struct Cache {
    limit: usize,
    entries: Mutex<VecDeque<Entry>>,
    filling: std::sync::atomic::AtomicUsize,
}
impl std::fmt::Debug for Cache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cache")
            .field("limit", &self.limit)
            .finish_non_exhaustive()
    }
}

struct Entry {
    uuid: Uuid,
    file: FileScanTask,
    size: usize,
    rows: u64,
    data: Vec<RecordBatch>,
}

fn managed(path: &str) -> bool {
    let Some(name) = path
        .rsplit('/')
        .next()
        .and_then(|n| n.strip_suffix(".parquet"))
    else {
        return false;
    };
    let Some((prefix, index)) = name.rsplit_once('-') else {
        return false;
    };
    let Some((tag, id)) = prefix.split_once('-') else {
        return false;
    };
    index.len() == 5
        && index.bytes().all(|b| b.is_ascii_digit())
        && tag.len() == 32
        && tag.bytes().all(|b| b.is_ascii_hexdigit())
        && uuid::Uuid::parse_str(id).is_ok_and(|u| u.get_version_num() == 7)
}

impl Entry {
    fn matches(&self, uuid: Uuid, f: &FileScanTask) -> bool {
        self.uuid == uuid && same_projection(&self.file, f)
    }
}

pub(crate) fn same_projection(t: &FileScanTask, f: &FileScanTask) -> bool {
    // Only the pruning predicate may differ. PinnedTable advertises
    // Inexact pushdown, so the caller filters the full projection again.
    t.data_file_path() == f.data_file_path()
        && t.project_field_ids() == f.project_field_ids()
        && t.schema() == f.schema()
        && t.case_sensitive() == f.case_sensitive()
        && t.file_size_in_bytes() == f.file_size_in_bytes()
        && t.start() == f.start()
        && t.length() == f.length()
        && t.record_count() == f.record_count()
        && t.data_file_format() == f.data_file_format()
        && t.first_row_id() == f.first_row_id()
        && t.data_sequence_number() == f.data_sequence_number()
        && t.partition() == f.partition()
        && t.partition_spec() == f.partition_spec()
        && t.name_mapping() == f.name_mapping()
        && t.unified_partition_type() == f.unified_partition_type()
}

impl Cache {
    pub(crate) fn local(vended: bool) -> Option<Arc<Self>> {
        let limit = std::env::var("SHIROKUMA_DECODED_CACHE_MIB")
            .ok()?
            .parse::<usize>()
            .ok()?;
        (!vended && (1..=2048).contains(&limit)).then(|| {
            Arc::new(Self {
                limit: limit << 20,
                entries: Default::default(),
                filling: Default::default(),
            })
        })
    }
    // Skip filling a projection that cannot fit even without variable
    // payloads. This is an admission hint, never a row-count shortcut.
    pub(crate) fn fits_scan(&self, rows: Option<u64>, width: usize) -> bool {
        rows.and_then(|n| usize::try_from(n).ok())
            .and_then(|n| n.checked_mul(width))
            .is_none_or(|bytes| bytes <= self.limit)
    }

    pub(crate) fn eligible(f: &FileScanTask) -> bool {
        f.deletes().is_empty()
            && f.key_metadata().is_none()
            && f.file_size_in_bytes() <= 64 << 20
            && f.start() == 0
            && f.length() == f.file_size_in_bytes()
            && matches!(f.record_count(), Some(1..=1_000_000))
            && managed(f.data_file_path())
    }
    fn put(&self, item: Entry) {
        if let Ok(mut entries) = self.entries.lock() {
            if entries.iter().any(|e| e.matches(item.uuid, &item.file)) {
                return;
            }
            let mut bytes = entries.iter().map(|e| e.size).sum::<usize>() + item.size;
            while entries.len() >= 1024 || bytes > self.limit {
                let Some(old) = entries.pop_front() else {
                    return;
                };
                bytes -= old.size;
            }
            entries.push_back(item);
        }
    }
    pub(crate) fn read(
        self: &Arc<Self>,
        uuid: Uuid,
        file: FileScanTask,
        load: impl FnOnce(FileScanTask) -> Result<Batches>,
    ) -> Result<Batches> {
        if !Self::eligible(&file) {
            return load(file);
        }
        if let Ok(entries) = self.entries.lock()
            && let Some(hit) = entries.iter().find(|e| e.matches(uuid, &file))
        {
            return Ok(stream::iter(hit.data.clone().into_iter().map(Ok)).boxed());
        }
        let source = load(file.clone())?;
        let entry = Entry {
            uuid,
            file,
            size: 0,
            rows: 0,
            data: vec![],
        };
        let max_file = (self.limit / 16).clamp(8 << 20, 64 << 20).min(self.limit);
        let guard = Filling {
            cache: self.clone(),
            bytes: 0,
        };
        Ok(stream::unfold(
            (source, Some((entry, guard))),
            move |(mut source, mut saving)| async move {
                let Some(batch) = source.next().await else {
                    if let Some((e, guard)) = saving
                        && Some(e.rows) == e.file.record_count()
                    {
                        guard.cache.put(e)
                    }
                    return None;
                };
                if let (Ok(b), Some((e, guard))) = (&batch, &mut saving) {
                    let bytes = b.get_array_memory_size();
                    e.size = e.size.saturating_add(bytes);
                    if e.size <= max_file && guard.reserve(bytes) {
                        e.rows += b.num_rows() as u64;
                        e.data.push(b.clone());
                    } else {
                        saving = None
                    }
                } else {
                    saving = None
                }
                Some((batch, (source, saving)))
            },
        )
        .boxed())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use datafusion::arrow::array::Int64Array;
    use futures::TryStreamExt;
    use iceberg::spec::{DataFileFormat, Schema};

    #[tokio::test]
    async fn only_reuse_complete_matching_projections_after_clean_eof() {
        let cache = Arc::new(Cache {
            limit: 1 << 20,
            entries: Default::default(),
            filling: Default::default(),
        });
        let uuid = Uuid::now_v7();
        let path = format!("data/{:032x}-{uuid}-00000.parquet", 42);
        let task = |col| {
            FileScanTask::builder()
                .with_file_size_in_bytes(42)
                .with_start(0)
                .with_length(42)
                .with_record_count(Some(2))
                .with_data_file_path(path.clone())
                .with_data_file_format(DataFileFormat::Parquet)
                .with_schema(Arc::new(Schema::builder().build().unwrap()))
                .with_project_field_ids(vec![col])
                .with_case_sensitive(true)
                .build()
                .unwrap()
        };
        assert!(cache.fits_scan(Some(32768), 32));
        assert!(!cache.fits_scan(Some(32769), 32));
        assert!(cache.fits_scan(None, 32));
        assert!(Cache::eligible(&task(1)));
        assert!(!managed("external.parquet"));
        let batch = |n| {
            RecordBatch::try_from_iter([("v", Arc::new(Int64Array::from(vec![42; n])) as _)])
                .unwrap()
        };
        let load = |n| move |_| Ok(stream::iter([Ok(batch(n))]).boxed());
        let mut cancelled = cache.read(uuid, task(1), load(2)).unwrap();
        cancelled.try_next().await.unwrap().unwrap();
        use std::sync::atomic::Ordering::Relaxed;
        assert!(cache.filling.load(Relaxed) > 0);
        drop(cancelled);
        assert_eq!(cache.filling.load(Relaxed), 0);
        let mut a = Filling {
            cache: cache.clone(),
            bytes: 0,
        };
        let mut b = Filling {
            cache: cache.clone(),
            bytes: 0,
        };
        assert!(a.reserve(cache.limit));
        assert!(!b.reserve(1));
        drop(a);
        assert!(b.reserve(1));
        drop(b);
        let partial = cache
            .read(uuid, task(1), load(1))
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(partial[0].num_rows(), 1);
        assert!(cache.entries.lock().unwrap().is_empty());
        cache
            .read(uuid, task(1), load(2))
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(cache.entries.lock().unwrap().len(), 1);
        let hit = cache
            .read(uuid, task(1), |_| panic!("unexpected read"))
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(hit[0].num_rows(), 2);
        for (id, c) in [(Uuid::now_v7(), 1), (uuid, 2)] {
            assert_eq!(
                cache
                    .read(id, task(c), load(1))
                    .unwrap()
                    .try_next()
                    .await
                    .unwrap()
                    .unwrap()
                    .num_rows(),
                1
            );
        }
    }
}
