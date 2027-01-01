//! Keep Iceberg's own bound projection, predicates, sequence numbers and
//! delete tasks. Split its single output stream before DataFusion aggregation.
use std::fmt;
use std::sync::Arc;

use datafusion::error::{DataFusionError, Result};
use datafusion::execution::{SendableRecordBatchStream, TaskContext};
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties,
};
use futures::{StreamExt, TryStreamExt};
use iceberg::{Runtime, arrow::ArrowReaderBuilder, io::FileIO, scan::FileScanTask};
use iceberg_datafusion::physical_plan::IcebergTableScan;

fn external(e: iceberg::Error) -> DataFusionError {
    DataFusionError::External(Box::new(e))
}

#[derive(Debug)]
struct ParallelScan {
    groups: Vec<Vec<FileScanTask>>,
    cache: Option<Arc<crate::decoded::Cache>>,
    uuid: uuid::Uuid,
    io: FileIO,
    properties: Arc<PlanProperties>,
}

pub(crate) async fn split(
    plan: Arc<dyn ExecutionPlan>,
    partitions: usize,
    cache: Option<Arc<crate::decoded::Cache>>,
) -> Result<Arc<dyn ExecutionPlan>> {
    let Some(scan) = plan.downcast_ref::<IcebergTableScan>() else {
        return Ok(plan);
    };
    let Some(id) = scan.snapshot_id() else {
        return Ok(plan);
    };
    if scan.limit().is_some() || partitions < 2 {
        return Ok(plan);
    }
    let builder = scan.table().scan().snapshot_id(id);
    let mut builder = match scan.projection() {
        Some(fields) => builder.select(fields.to_vec()),
        None => builder.select_all(),
    };
    if let Some(filter) = scan.predicates() {
        builder = builder.with_filter(filter.clone());
    }
    let scan_plan = builder.build().map_err(external)?;
    let mut stream = scan_plan.plan_files().await.map_err(external)?;
    let mut tasks = Vec::new();
    while let Some(task) = stream.try_next().await.map_err(external)? {
        if tasks.len() == 4096 {
            return Ok(plan);
        }
        tasks.push(task);
    }
    // Only use the local cache under this table's own managed data path.
    // Clones and externally located files keep their ordinary reader.
    let cache = cache.filter(|cache| {
        let rows = tasks
            .iter()
            .try_fold(0u64, |n, t| n.checked_add(t.record_count()?));
        let width = plan
            .schema()
            .fields()
            .iter()
            .filter_map(|f| f.data_type().primitive_width())
            .sum();
        if !cache.fits_scan(rows, width) {
            return false;
        }
        let root = format!(
            "{}/data/",
            scan.table().metadata().location().trim_end_matches('/')
        );
        tasks.iter().all(|f| {
            f.data_file_path()
                .strip_prefix(&root)
                .is_some_and(|relative| !relative.contains('/'))
        })
    });
    // Retain scan accounting even if all files were pruned.
    // Keep the existing per-batch budget, but feed large narrow integer
    // reductions from more independent files when the executor has headroom.
    let cap = if tasks.len() >= 64
        && (1..=3).contains(&plan.schema().fields().len())
        && plan
            .schema()
            .fields()
            .iter()
            .all(|f| f.data_type().is_integer())
        && tasks
            .iter()
            .try_fold(0_u64, |n, f| n.checked_add(f.record_count()?))
            .is_some_and(|n| n >= 32_000_000)
    {
        16
    } else {
        8
    };
    let n = partitions.min(cap).min(tasks.len()).max(1);
    let mut groups = vec![Vec::new(); n];
    for (i, task) in tasks.into_iter().enumerate() {
        groups[i % n].push(task);
    }
    Ok(Arc::new(ParallelScan {
        groups,
        cache,
        uuid: scan.table().metadata().uuid(),
        io: scan.table().file_io().clone(),
        properties: Arc::new(
            plan.properties()
                .as_ref()
                .clone()
                .with_partitioning(Partitioning::UnknownPartitioning(n)),
        ),
    }))
}

impl DisplayAs for ParallelScan {
    fn fmt_as(&self, _: DisplayFormatType, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "ParallelIcebergScan partitions={}", self.groups.len())
    }
}

impl ExecutionPlan for ParallelScan {
    fn name(&self) -> &str {
        "ParallelIcebergScan"
    }
    fn properties(&self) -> &Arc<PlanProperties> {
        &self.properties
    }
    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        vec![]
    }
    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        if !children.is_empty() {
            return Err(DataFusionError::Plan("Iceberg scan has no inputs".into()));
        }
        Ok(self)
    }
    fn execute(&self, partition: usize, _: Arc<TaskContext>) -> Result<SendableRecordBatchStream> {
        let files = self
            .groups
            .get(partition)
            .ok_or_else(|| DataFusionError::Execution("Invalid Iceberg scan partition".into()))?;
        if files.is_empty() {
            return Ok(Box::pin(
                datafusion::physical_plan::stream::EmptyRecordBatchStream::new(self.schema()),
            ));
        }
        let files = files.clone();
        let io = self.io.clone();
        // Merge adjacent projected chunks across small omitted columns.
        let gap = if (4..=8).contains(&self.schema().fields().len()) {
            64 * 1024
        } else {
            16 * 1024
        };
        let load = move |files: Vec<FileScanTask>| {
            let reader = ArrowReaderBuilder::new(io.clone(), Runtime::current())
                .with_data_file_concurrency_limit(2)
                // Physical compression must not enlarge evaluation batches:
                // text functions share an allocation budget across each batch.
                .with_batch_size(1024)
                // Avoid fetching half a MiB per footer on narrow projections.
                .with_metadata_size_hint(16 * 1024)
                .with_range_coalesce_bytes(gap)
                .build();
            let batches = reader
                .read(Box::pin(futures::stream::iter(files.into_iter().map(Ok))))
                .map_err(external)?
                .stream()
                .map(|b| b.map_err(external));
            Ok::<_, DataFusionError>(batches.boxed())
        };
        let batches = if let Some(cache) = self.cache.clone()
            && self.schema().fields().len() <= 8
            && files.iter().all(crate::decoded::Cache::eligible)
        {
            let id = self.uuid;
            futures::stream::iter(files)
                .map(move |f| cache.read(id, f, |one| load(vec![one])))
                .try_flatten()
                .boxed()
        } else {
            load(files)?
        };
        Ok(Box::pin(RecordBatchStreamAdapter::new(
            self.schema(),
            batches,
        )))
    }
}
