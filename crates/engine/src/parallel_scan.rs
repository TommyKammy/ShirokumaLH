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
    let cache = cache.filter(|_| {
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
    let n = partitions.min(8).min(tasks.len()).max(1);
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
        let narrow = self.schema().fields().len() <= 8
            && files
                .iter()
                .all(|f| f.file_size_in_bytes() <= 4 * 1024 * 1024);
        // A compacted file can contain many batches. Use larger batches for
        // small primitive projections without raising the limit on wide scans.
        let compact = self.schema().fields().len() <= 4
            && self.schema().fields().iter().all(|f| {
                use datafusion::arrow::datatypes::DataType;
                matches!(
                    f.data_type(),
                    DataType::Int64
                        | DataType::Int32
                        | DataType::Date32
                        | DataType::Decimal128(_, _)
                        | DataType::Utf8
                        | DataType::Utf8View
                        | DataType::LargeUtf8
                )
            })
            && files.iter().all(|f| f.file_size_in_bytes() <= 64 << 20);
        let load = move |files: Vec<FileScanTask>| {
            let reader = ArrowReaderBuilder::new(io.clone(), Runtime::current())
                .with_data_file_concurrency_limit(2)
                // Amortize Arrow conversions and aggregate setup on narrow scans.
                .with_batch_size(if narrow {
                    16_384
                } else if compact {
                    8192
                } else {
                    1024
                })
                // Avoid fetching half a MiB per footer on narrow projections.
                .with_metadata_size_hint(16 * 1024)
                .with_range_coalesce_bytes(16 * 1024)
                .build();
            let batches = reader
                .read(Box::pin(futures::stream::iter(files.into_iter().map(Ok))))
                .map_err(external)?
                .stream()
                .map(|b| b.map_err(external));
            Ok::<_, DataFusionError>(batches.boxed())
        };
        let batches = if let Some(cache) = self.cache.clone()
            && (narrow || compact)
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
