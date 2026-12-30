//! Only an encoder cache. Neither the hit set, rows, file selection nor the
//! commit body is authoritative until recomputed under the real write lease.
use super::*;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_BYTES: usize = 16 * 1024 * 1024;

pub(super) fn small_scan(files: &[&Arc<FilePart>]) -> bool {
    files.len() <= 2
        && files.iter().all(|p| {
            p.task.file_size_in_bytes() <= 4 * 1024 * 1024
                && p.task.record_count().is_some_and(|n| n <= 100_000)
                && p.task.deletes().is_empty()
        })
}

#[derive(Default)]
pub(crate) struct Cache(Mutex<VecDeque<Entry>>, pub(crate) Recent);

// Bounded, advisory only. A recent rewrite of an immutable path makes
// speculative encoding likely to be discarded at lease acquisition.
#[derive(Debug, Default, Clone)]
pub(crate) struct Recent(Arc<Mutex<Footprint>>);

#[derive(Debug, Default)]
struct Footprint {
    files: VecDeque<(String, Instant)>,
    broad: Option<Instant>,
}

impl Recent {
    pub(super) fn admit(&self, paths: &[&str], preview: bool) -> bool {
        let Ok(mut q) = self.0.lock() else {
            return !preview;
        };
        let window = Duration::from_secs(2);
        q.files.retain(|(_, t)| t.elapsed() < window);
        if preview {
            return !paths.is_empty()
                && !q.broad.is_some_and(|t| t.elapsed() < window)
                && !q
                    .files
                    .iter()
                    .any(|(path, _)| paths.contains(&path.as_str()));
        }
        // Never use a truncated set as proof of disjointness. This only
        // gates speculation; actual writes always revalidate their inputs.
        let now = Instant::now();
        if paths.len() > 32 {
            q.broad = Some(now);
            return true;
        }
        for path in paths {
            q.files.retain(|(p, _)| p != path);
            if q.files.len() >= 32 {
                q.broad = Some(now);
                q.files.pop_front();
            }
            q.files.push_back((path.to_string(), now));
        }
        true
    }
}

#[test]
fn hot_file_suppresses_preview_only() {
    let recent = Recent::default();
    assert!(recent.admit(&["file1"], false));
    assert!(!recent.admit(&["file2", "file1"], true));
    assert!(recent.admit(&["file1"], false));
    assert!(recent.admit(&["file2"], true));
    assert!(recent.admit(&["file2", "file3", "file4"], false));
    assert!(!recent.admit(&["file4"], true));
    assert!(recent.admit(&["file5"], true));
    assert!(recent.admit(&["wide"; 33], false));
    assert!(!recent.admit(&["file5"], true));
    assert!(recent.admit(&["file5"], false));
}

struct Entry {
    created: Instant,
    size: usize,
    evidence: Evidence,
    uuid: uuid::Uuid,
    schema: Arc<Schema>,
    spec_id: i32,
    row_id: Option<i32>,
    task: FileScanTask,
    batches: Vec<RecordBatch>,
    files: Vec<(DataFile, bytes::Bytes)>,
}

impl Cache {
    fn put(&self, item: Entry) {
        if let Ok(mut entries) = self.0.lock() {
            while entries.len() >= 2
                || entries.iter().map(|e| e.size).sum::<usize>() + item.size > MAX_BYTES
            {
                if entries.pop_front().is_none() {
                    return;
                }
            }
            entries.push_back(item);
        }
    }

    fn take(&self, task: &FileScanTask, evidence: &Evidence) -> Option<Entry> {
        let mut entries = self.0.lock().ok()?;
        entries.retain(|e| e.created.elapsed() < Duration::from_secs(30));
        let i = entries
            .iter()
            .position(|e| e.evidence == *evidence && e.task == *task)?;
        entries.remove(i)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Mode<'a> {
    Preview(&'a Cache),
    Write(Option<&'a Cache>),
}

impl Mode<'_> {
    pub(crate) async fn file(
        self,
        table: &Table,
        task: &FileScanTask,
        batches: Vec<RecordBatch>,
        evidence: &Evidence,
    ) -> Result<Vec<DataFile>> {
        let meta = table.metadata();
        let simple = meta.default_sort_order().fields.is_empty()
            && meta.default_partition_spec().is_unpartitioned()
            && task.deletes().is_empty();
        match self {
            Self::Preview(cache) => {
                let mut size = batches
                    .iter()
                    .map(RecordBatch::get_array_memory_size)
                    .sum::<usize>();
                if !simple || size > MAX_BYTES / 2 || batches.is_empty() {
                    return Ok(vec![]);
                }
                let schema = meta.current_schema().clone();
                let normalized =
                    crate::vector_storage::normalize_write_batches(&schema, batches.clone())?;
                let io = FileIO::new_with_memory();
                let encoded =
                    encode_parquet(table, normalized, evidence, schema, io.clone()).await?;
                let mut files = Vec::new();
                for file in encoded {
                    let bytes = io.new_input(file.file_path())?.read().await?;
                    size += bytes.len();
                    files.push((file, bytes));
                }
                cache.put(Entry {
                    created: Instant::now(),
                    size,
                    evidence: *evidence,
                    uuid: meta.uuid(),
                    schema: meta.current_schema().clone(),
                    spec_id: meta.default_partition_spec().spec_id(),
                    row_id: crate::row_identity::field_id(meta)?,
                    task: task.clone(),
                    batches,
                    files,
                });
                Ok(vec![])
            }
            Self::Write(cache) => {
                if simple
                    && let Some(entry) = cache.and_then(|c| c.take(task, evidence))
                    && entry.uuid == meta.uuid()
                    && &entry.schema == meta.current_schema()
                    && entry.spec_id == meta.default_partition_spec().spec_id()
                    && entry.row_id == crate::row_identity::field_id(meta)?
                    && entry.batches == batches
                    && entry.files.iter().all(|(file, _)| {
                        file.file_path()
                            .starts_with(&crate::snapshot::write_prefixes(table, evidence)[0])
                    })
                {
                    let mut files = Vec::new();
                    for (file, bytes) in entry.files {
                        table
                            .file_io()
                            .new_output(file.file_path())?
                            .write(bytes)
                            .await?;
                        files.push(file);
                    }
                    if std::env::var_os("SHIROKUMA_TRACE_REWRITES").is_some() {
                        eprintln!("rewrite: reused verified Parquet");
                    }
                    return Ok(files);
                }
                write_data_files(table, batches, evidence).await
            }
        }
    }
}
