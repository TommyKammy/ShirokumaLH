//! Local multiplicities for grouped COUNT joins. Each input batch with
//! one non-null key becomes one weighted row. Mixed batches pass through
//! with weight one. No second scan, frequency estimate or hash state.
use datafusion::{
    arrow::{
        array::{Array, Int64Array},
        datatypes::{DataType, SchemaRef},
        record_batch::RecordBatch,
    },
    common::{DFSchemaRef, Result},
    execution::{SendableRecordBatchStream, TaskContext},
    logical_expr::{
        Aggregate, Expr, Extension, LogicalPlan, UserDefinedLogicalNode, UserDefinedLogicalNodeCore,
    },
    physical_expr::EquivalenceProperties,
    physical_plan::{
        DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties,
        stream::RecordBatchStreamAdapter,
    },
};
use futures::TryStreamExt;
use std::{fmt, sync::Arc};

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd)]
struct HotCount(Aggregate);

pub(crate) fn weighted(first: Aggregate, eligible: bool) -> LogicalPlan {
    if eligible
        && first.input.schema().fields().len() == 1
        && first.schema.field(0).data_type() == &DataType::Int64
    {
        LogicalPlan::Extension(Extension {
            node: Arc::new(HotCount(first)),
        })
    } else {
        LogicalPlan::Aggregate(first)
    }
}

impl UserDefinedLogicalNodeCore for HotCount {
    fn name(&self) -> &str {
        "HotCount"
    }
    fn inputs(&self) -> Vec<&LogicalPlan> {
        vec![&self.0.input]
    }
    fn schema(&self) -> &DFSchemaRef {
        &self.0.schema
    }
    fn expressions(&self) -> Vec<Expr> {
        vec![]
    }
    fn fmt_for_explain(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("HotCount")
    }
    fn with_exprs_and_inputs(&self, _: Vec<Expr>, mut inputs: Vec<LogicalPlan>) -> Result<Self> {
        let mut a = self.0.clone();
        a.input = Arc::new(inputs.remove(0));
        Ok(Self(a))
    }
}

pub(crate) fn plan(
    node: &dyn UserDefinedLogicalNode,
    inputs: &[Arc<dyn ExecutionPlan>],
) -> Option<Arc<dyn ExecutionPlan>> {
    let hot = node.as_any().downcast_ref::<HotCount>()?;
    Some(Arc::new(HotExec::new(
        inputs[0].clone(),
        Arc::new(hot.0.schema.as_arrow().clone()),
    )))
}

#[derive(Debug)]
struct HotExec {
    input: Arc<dyn ExecutionPlan>,
    props: Arc<PlanProperties>,
}
impl HotExec {
    fn new(input: Arc<dyn ExecutionPlan>, schema: SchemaRef) -> Self {
        let p = input.properties();
        let props = PlanProperties::new(
            EquivalenceProperties::new(schema),
            Partitioning::UnknownPartitioning(p.partitioning.partition_count()),
            p.emission_type,
            p.boundedness,
        );
        Self {
            input,
            props: Arc::new(props),
        }
    }
}
impl DisplayAs for HotExec {
    fn fmt_as(&self, _: DisplayFormatType, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("HotCountExec")
    }
}
impl ExecutionPlan for HotExec {
    fn name(&self) -> &str {
        "HotCountExec"
    }
    fn properties(&self) -> &Arc<PlanProperties> {
        &self.props
    }
    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        vec![&self.input]
    }
    fn with_new_children(
        self: Arc<Self>,
        mut children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(Self::new(children.remove(0), self.schema())))
    }
    fn execute(
        &self,
        partition: usize,
        ctx: Arc<TaskContext>,
    ) -> Result<SendableRecordBatchStream> {
        let schema = self.schema();
        let stream = self
            .input
            .execute(partition, ctx)?
            .and_then(move |b| futures::future::ready(weight(&schema, &b)));
        Ok(Box::pin(RecordBatchStreamAdapter::new(
            self.schema(),
            stream,
        )))
    }
}
fn weight(schema: &SchemaRef, b: &RecordBatch) -> Result<RecordBatch> {
    use datafusion::arrow::array::AsArray;
    let key = b.column(0);
    let a = key.as_primitive::<datafusion::arrow::datatypes::Int64Type>();
    let n = a.len();
    let columns = if n > 1 && a.null_count() == 0 && a.values().iter().all(|v| *v == a.value(0)) {
        vec![
            Arc::new(Int64Array::from(vec![a.value(0)])) as _,
            Arc::new(Int64Array::from(vec![n as i64])) as _,
        ]
    } else {
        vec![key.clone(), Arc::new(Int64Array::from(vec![1i64; n]))]
    };
    Ok(RecordBatch::try_new(schema.clone(), columns)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use datafusion::arrow::datatypes::{Field, Schema};
    #[test]
    fn weights_preserve_uniform_mixed_empty_and_null_batches() {
        let input = Arc::new(Schema::new(vec![Field::new("k", DataType::Int64, true)]));
        let output = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Int64, true),
            Field::new("count", DataType::Int64, false),
        ]));
        for keys in [
            vec![],
            vec![Some(-9)],
            vec![Some(0); 8192],
            vec![Some(1), Some(2), Some(1)],
            vec![None, Some(0), None],
            vec![None; 3],
        ] {
            let batch = RecordBatch::try_new(
                input.clone(),
                vec![Arc::new(Int64Array::from(keys.clone()))],
            )
            .unwrap();
            let result = weight(&output, &batch).unwrap();
            if keys.len() == 8192 {
                assert_eq!(result.num_rows(), 1);
            }
            let col = |i| {
                result
                    .column(i)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .unwrap()
            };
            let restored: Vec<_> = col(0)
                .iter()
                .zip(col(1))
                .flat_map(|(k, n)| std::iter::repeat_n(k, n.unwrap() as usize))
                .collect();
            assert_eq!(restored, keys);
        }
    }
}
