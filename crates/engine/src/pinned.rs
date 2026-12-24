//! スナップショットと列の解決に使うメタデータを固定して読むテーブルプロバイダ（仕様書 §4.3の13）。
//!
//! 文の開始時に、テーブルのメタデータ（テーブルUUID、スナップショット、schema ID）を固定する。
//! 実行中にカタログの最新のメタデータを取り直さない。
//!
//! 列の改名や追加はスナップショットを変えないので、スナップショットだけを固定しても列の名前は固定されない。
//! そこで、列の名前と型は固定したschema IDのスキーマで決め、データはスナップショットから field ID で読む。

use std::sync::Arc;

use async_trait::async_trait;
use datafusion::arrow::datatypes::SchemaRef;
use datafusion::catalog::Session;
use datafusion::common::metadata::FieldMetadata;
use datafusion::datasource::{TableProvider, TableType};
use datafusion::error::{DataFusionError, Result as DFResult};
use datafusion::logical_expr::Expr;
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_expr::expressions::{CastExpr, Column, Literal};
use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_plan::empty::EmptyExec;
use datafusion::physical_plan::projection::ProjectionExec;
use datafusion::scalar::ScalarValue;
use iceberg::arrow::schema_to_arrow_schema;
use iceberg::spec::SchemaRef as IcebergSchemaRef;
use iceberg::table::Table;
use iceberg_datafusion::IcebergStaticTableProvider;
use serde::{Deserialize, Serialize};

use crate::error::{EngineError, Result};
use crate::vector_storage::{VectorColumn, VectorReadExec, arrow_schema_with_vectors};

/// 文が固定したテーブルの版。結果と一緒に返し、制御プレーンの照合に使う。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedVersion {
    pub table_uuid: String,
    /// 空のテーブルでは `None`。
    pub snapshot_id: Option<i64>,
    pub schema_id: i32,
}

/// 固定したテーブル。
#[derive(Debug, Clone)]
pub struct PinnedTable {
    pub(crate) lease: Option<Arc<tokio::sync::OwnedRwLockReadGuard<()>>>,
    table: Table,
    snapshot_id: Option<i64>,
    schema: IcebergSchemaRef,
    arrow_schema: SchemaRef,
    vectors: Vec<VectorColumn>,
}

/// 固定したスキーマのArrowの形。field IDのメタデータ（`PARQUET:field_id`）を付けたままにする。
/// スナップショットから読んだ列も同じfield IDを持つので、論理プランと物理プランのスキーマが揃う。
fn pinned_arrow_schema(schema: &iceberg::spec::Schema) -> Result<SchemaRef> {
    Ok(Arc::new(schema_to_arrow_schema(schema)?))
}

impl PinnedTable {
    /// 読み込んだメタデータで固定する。`snapshot_id`・`schema_id` を省くと、そのメタデータの現在の値を使う。
    pub fn pin(
        table: Table,
        snapshot_id: Option<i64>,
        schema_id: Option<i32>,
    ) -> Result<PinnedTable> {
        let metadata = table.metadata();
        let snapshot_id = match snapshot_id {
            Some(id) => {
                metadata.snapshot_by_id(id).ok_or_else(|| {
                    EngineError::new(
                        shirokuma_core::ErrorCode::CatalogVersionChanged,
                        format!("snapshot {id} is not in the table metadata"),
                    )
                })?;
                Some(id)
            }
            None => metadata.current_snapshot_id(),
        };
        let schema = match schema_id {
            Some(id) => metadata.schema_by_id(id).cloned().ok_or_else(|| {
                EngineError::new(
                    shirokuma_core::ErrorCode::CatalogVersionChanged,
                    format!("schema {id} is not in the table metadata"),
                )
            })?,
            None => metadata.current_schema().clone(),
        };
        let schema = crate::row_identity::logical_schema(metadata, schema)?;
        let arrow_schema = pinned_arrow_schema(&schema)?;
        Ok(PinnedTable {
            lease: None,
            table,
            snapshot_id,
            schema,
            arrow_schema,
            vectors: Vec::new(),
        })
    }

    /// 束縛の論理型からVECTOR列を解決し、読み出しを FixedSizeList<Float32> にする。
    pub(crate) fn attach_vectors(&mut self, column_types: &[(String, String)]) -> Result<()> {
        let vectors =
            crate::vector_storage::vectors_from_schema_and_types(&self.schema, column_types)?;
        self.arrow_schema = if vectors.is_empty() {
            pinned_arrow_schema(&self.schema)?
        } else {
            arrow_schema_with_vectors(&self.schema, &vectors)?
        };
        self.vectors = vectors;
        Ok(())
    }

    pub(crate) fn vectors(&self) -> &[VectorColumn] {
        &self.vectors
    }

    pub(super) fn reopen(table: Table, expected: &PinnedVersion) -> Result<Self> {
        if table.metadata().uuid().to_string() != expected.table_uuid {
            return Err(EngineError::new(
                shirokuma_core::ErrorCode::CatalogVersionChanged,
                "The admitted table was replaced.",
            ));
        }
        let mut pinned = Self::pin(table, expected.snapshot_id, Some(expected.schema_id))?;
        pinned.snapshot_id = expected.snapshot_id;
        Ok(pinned)
    }

    /// Constraint validation reads every live row without applying masks or row filters.
    pub(crate) async fn validate_not_null(&self, column: &str) -> Result<()> {
        use datafusion::physical_plan::execute_stream;
        use futures::TryStreamExt;

        let ctx = crate::engine::base_session(&crate::context::SecurityContext::default());
        let projection = vec![self.arrow_schema.index_of(column)?];
        let plan = self
            .scan(&ctx.state(), Some(&projection), &[], None)
            .await?;
        let mut batches = execute_stream(plan, ctx.task_ctx())?;
        while let Some(batch) = batches.try_next().await? {
            if batch.column(0).null_count() != 0 {
                return Err(EngineError::new(
                    shirokuma_core::ErrorCode::PolicyViolation,
                    "Cannot set NOT NULL on a column containing NULL values.",
                ));
            }
        }
        Ok(())
    }

    pub fn version(&self) -> PinnedVersion {
        PinnedVersion {
            table_uuid: self.table.metadata().uuid().to_string(),
            snapshot_id: self.snapshot_id,
            schema_id: self.schema.schema_id(),
        }
    }

    pub fn table(&self) -> &Table {
        &self.table
    }

    pub fn iceberg_schema(&self) -> &IcebergSchemaRef {
        &self.schema
    }
}

#[async_trait]
impl TableProvider for PinnedTable {
    fn schema(&self) -> SchemaRef {
        self.arrow_schema.clone()
    }

    fn table_type(&self) -> TableType {
        TableType::Base
    }

    async fn scan(
        &self,
        state: &dyn Session,
        projection: Option<&Vec<usize>>,
        _filters: &[Expr],
        limit: Option<usize>,
    ) -> DFResult<Arc<dyn ExecutionPlan>> {
        let wanted: Vec<usize> = match projection {
            Some(p) => p.clone(),
            None => (0..self.arrow_schema.fields().len()).collect(),
        };
        let out_schema = Arc::new(self.arrow_schema.project(&wanted)?);
        let Some(snapshot_id) = self.snapshot_id else {
            return Ok(Arc::new(EmptyExec::new(out_schema)));
        };

        // スナップショットのスキーマで読み、field IDで固定したスキーマの列に対応付ける。
        let inner = IcebergStaticTableProvider::try_new_from_table_snapshot(
            self.table.clone(),
            snapshot_id,
        )
        .await
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let snapshot = self
            .table
            .metadata()
            .snapshot_by_id(snapshot_id)
            .ok_or_else(|| DataFusionError::Plan(format!("snapshot {snapshot_id} disappeared")))?;
        let snapshot_schema = snapshot
            .schema(self.table.metadata())
            .map_err(|e| DataFusionError::External(Box::new(e)))?;

        let pinned_fields = self.schema.as_struct().fields();
        let mut inner_projection: Vec<usize> = Vec::new();
        let mut sources: Vec<Option<usize>> = Vec::new();
        for i in &wanted {
            let field_id = pinned_fields[*i].id;
            match snapshot_schema
                .as_struct()
                .fields()
                .iter()
                .position(|f| f.id == field_id)
            {
                Some(pos) => {
                    sources.push(Some(inner_projection.len()));
                    inner_projection.push(pos);
                }
                // 固定したスキーマにあってスナップショットにない列（後から追加した列）はNULL。
                None => sources.push(None),
            }
        }
        let inner_plan = inner
            .scan(state, Some(&inner_projection), &[], limit)
            .await?;
        let inner_schema = inner_plan.schema();

        let mut exprs: Vec<(Arc<dyn PhysicalExpr>, String)> = Vec::with_capacity(wanted.len());
        for (k, source) in sources.iter().enumerate() {
            let target = out_schema.field(k);
            let is_vector_target = matches!(
                target.data_type(),
                datafusion::arrow::datatypes::DataType::FixedSizeList(_, _)
            );
            let expr: Arc<dyn PhysicalExpr> = match source {
                Some(j) => {
                    let col: Arc<dyn PhysicalExpr> =
                        Arc::new(Column::new(inner_schema.field(*j).name(), *j));
                    if inner_schema.field(*j).data_type() == target.data_type() {
                        col
                    } else if is_vector_target {
                        // VectorReadExec が List<Float32> を FixedSizeList に変換し、値を検査する。
                        col
                    } else {
                        // 型の拡大（int → long など）。
                        Arc::new(CastExpr::new(col, target.data_type().clone(), None))
                    }
                }
                None => Arc::new(Literal::new_with_metadata(
                    ScalarValue::try_from(target.data_type())?,
                    Some(FieldMetadata::from(target.metadata().clone())),
                )),
            };
            exprs.push((expr, target.name().clone()));
        }
        let projected: Arc<dyn ExecutionPlan> =
            Arc::new(ProjectionExec::try_new(exprs, inner_plan)?);
        if out_schema.fields().iter().any(|field| {
            matches!(
                field.data_type(),
                datafusion::arrow::datatypes::DataType::FixedSizeList(_, _)
            )
        }) {
            Ok(Arc::new(VectorReadExec::new(projected, out_schema)))
        } else {
            Ok(projected)
        }
    }
}
