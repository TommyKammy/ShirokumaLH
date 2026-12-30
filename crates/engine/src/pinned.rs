//! スナップショットと列の解決に使うメタデータを固定して読むテーブルプロバイダ（仕様書 §4.3の13）。
//!
//! 文の開始時に、テーブルのメタデータ（テーブルUUID、スナップショット、schema ID）を固定する。
//! 実行中にカタログの最新のメタデータを取り直さない。
//!
//! 列の改名や追加はスナップショットを変えないので、スナップショットだけを固定しても列の名前は固定されない。
//! そこで、列の名前と型は固定したschema IDのスキーマで決め、データはスナップショットから field ID で読む。

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use datafusion::arrow::datatypes::{DataType, SchemaRef};
use datafusion::catalog::Session;
use datafusion::common::metadata::FieldMetadata;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::datasource::{TableProvider, TableType};
use datafusion::error::{DataFusionError, Result as DFResult};
use datafusion::logical_expr::{Expr, Operator, TableProviderFilterPushDown};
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
    pub(crate) decoded: Option<Arc<crate::decoded::Cache>>,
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

/// フィルタの押し下げに使える列の対応。同じfield IDで同じArrow型の列だけを入れる。
#[derive(Clone, Debug)]
struct SnapshotFilterColumn {
    snapshot_name: String,
    data_type: DataType,
}

/// 固定したスキーマの列名から、スナップショットのスキーマの列名への対応を作る。
/// 型が一致しない列と、スナップショットにない列（後から追加した列）は含めない。
fn snapshot_filter_columns(
    metadata: &iceberg::spec::TableMetadata,
    snapshot_id: i64,
    pinned_schema: &IcebergSchemaRef,
    pinned_arrow: &SchemaRef,
) -> Option<HashMap<String, SnapshotFilterColumn>> {
    let snapshot = metadata.snapshot_by_id(snapshot_id)?;
    let snapshot_schema = snapshot.schema(metadata).ok()?;
    let snapshot_arrow = schema_to_arrow_schema(&snapshot_schema).ok()?;
    let snapshot_fields = snapshot_schema.as_struct().fields();
    let mut columns = HashMap::new();
    for (index, pinned_field) in pinned_schema.as_struct().fields().iter().enumerate() {
        let Some(position) = snapshot_fields
            .iter()
            .position(|field| field.id == pinned_field.id)
        else {
            continue;
        };
        let pinned_field_arrow = pinned_arrow.fields().get(index)?;
        let snapshot_field_arrow = snapshot_arrow.fields().get(position)?;
        if pinned_field_arrow.data_type() != snapshot_field_arrow.data_type() {
            continue;
        }
        columns.insert(
            pinned_field.name.clone(),
            SnapshotFilterColumn {
                snapshot_name: snapshot_field_arrow.name().clone(),
                data_type: pinned_field_arrow.data_type().clone(),
            },
        );
    }
    Some(columns)
}

/// Icebergの述語変換が列の値と同じ意味で比較できる、非NULLの同型リテラルか。
fn supported_filter_literal(value: &ScalarValue) -> bool {
    matches!(
        value,
        ScalarValue::Boolean(Some(_))
            | ScalarValue::Int32(Some(_))
            | ScalarValue::Int64(Some(_))
            | ScalarValue::Float64(Some(_))
            | ScalarValue::Utf8(Some(_))
            | ScalarValue::LargeUtf8(Some(_))
            | ScalarValue::Binary(Some(_))
            | ScalarValue::LargeBinary(Some(_))
            | ScalarValue::Date32(Some(_))
            | ScalarValue::TimestampMicrosecond(Some(_), _)
            | ScalarValue::TimestampNanosecond(Some(_), _)
    )
}

/// 列とリテラルが同じ型で、変換なしにIcebergの述語にできる比較か。
fn safe_column_literal_comparison(
    column_expr: &Expr,
    literal_expr: &Expr,
    columns: &HashMap<String, SnapshotFilterColumn>,
) -> bool {
    let (Expr::Column(column), Expr::Literal(literal, _)) = (column_expr, literal_expr) else {
        return false;
    };
    let Some(info) = columns.get(&column.name) else {
        return false;
    };
    !literal.is_null() && literal.data_type() == info.data_type && supported_filter_literal(literal)
}

/// Small disjoint ranges, IN sets and their optimizer-generated OR form. Iceberg 0.11 checks
/// the two bounds of IN independently. Separate equalities also skip files
/// and row groups that lie entirely *between* two requested keys.
fn sparse_filter(expr: &Expr, columns: &HashMap<String, SnapshotFilterColumn>) -> Option<Expr> {
    const MAX_KEYS: usize = 32;
    let mut pending = vec![expr];
    let mut key = None;
    let mut terms = Vec::new();
    while let Some(node) = pending.pop() {
        let (col, values) = match node {
            Expr::BinaryExpr(b) if b.op == Operator::Or => {
                if pending.len() + terms.len() + 2 > MAX_KEYS {
                    return None;
                }
                pending.extend([b.left.as_ref(), b.right.as_ref()]);
                continue;
            }
            Expr::BinaryExpr(b)
                if matches!(
                    b.op,
                    Operator::Lt | Operator::LtEq | Operator::Gt | Operator::GtEq
                ) =>
            {
                // Keep orientation and inclusivity. Never push only one arm of OR.
                let Expr::Column(column) = b.left.as_ref() else {
                    return None;
                };
                if key.get_or_insert(column) != &column
                    || terms.len() >= MAX_KEYS
                    || !matches!(
                        columns.get(&column.name)?.data_type,
                        DataType::Int32 | DataType::Int64 | DataType::Date32
                    )
                    || !safe_column_literal_comparison(&b.left, &b.right, columns)
                {
                    return None;
                }
                terms.push(node.clone());
                continue;
            }
            Expr::BinaryExpr(b) if b.op == Operator::Eq => {
                let (col, value) = if matches!(b.left.as_ref(), Expr::Column(_)) {
                    (&b.left, &b.right)
                } else {
                    (&b.right, &b.left)
                };
                (col.as_ref(), std::slice::from_ref(value.as_ref()))
            }
            Expr::InList(list) if !list.negated => (list.expr.as_ref(), list.list.as_slice()),
            _ => return None,
        };
        let Expr::Column(column) = col else {
            return None;
        };
        if key.get_or_insert(column) != &column
            || !matches!(
                columns.get(&column.name)?.data_type,
                DataType::Int32 | DataType::Int64 | DataType::Date32
            )
            || values.is_empty()
            || values.len() > MAX_KEYS - terms.len()
        {
            return None;
        }
        for value in values {
            if !safe_column_literal_comparison(col, value, columns) {
                return None;
            }
            terms.push(col.clone().eq(value.clone()));
        }
    }
    terms.into_iter().reduce(Expr::or)
}

/// 同型の列と非NULLリテラルの比較と、そのANDを許す。
fn safe_filter_expr(expr: &Expr, columns: &HashMap<String, SnapshotFilterColumn>) -> bool {
    match expr {
        Expr::BinaryExpr(binary) => match binary.op {
            Operator::Eq
            | Operator::NotEq
            | Operator::Lt
            | Operator::LtEq
            | Operator::Gt
            | Operator::GtEq => {
                safe_column_literal_comparison(&binary.left, &binary.right, columns)
                    || safe_column_literal_comparison(&binary.right, &binary.left, columns)
            }
            Operator::And => {
                safe_filter_expr(&binary.left, columns) && safe_filter_expr(&binary.right, columns)
            }
            _ => false,
        },
        _ => false,
    }
}

/// 固定したスキーマの式を、スナップショットの列名と型で解釈できる式に直す。
/// 安全と確認できない式は押し下げない（`None`）。
fn snapshot_filter(expr: &Expr, columns: &HashMap<String, SnapshotFilterColumn>) -> Option<Expr> {
    let filter = if safe_filter_expr(expr, columns) {
        expr.clone()
    } else {
        sparse_filter(expr, columns)?
    };
    let rewritten = filter
        .transform_up(|node| match node {
            Expr::Column(column) => match columns.get(&column.name) {
                Some(info) if info.snapshot_name != column.name => Ok(Transformed::yes(
                    Expr::Column(datafusion::common::Column::new(
                        column.relation,
                        info.snapshot_name.clone(),
                    )),
                )),
                _ => Ok(Transformed::no(Expr::Column(column))),
            },
            other => Ok(Transformed::no(other)),
        })
        .ok()?
        .data;
    Some(rewritten)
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
            decoded: None,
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

    /// A later SET NOT NULL cannot justify simplifying IS NULL on old data.
    /// Missing fields are projected as NULL even if required today.
    pub(crate) fn allow_historical_nulls(&mut self) -> Result<()> {
        let metadata = self.table.metadata();
        let Some(snapshot) = self.snapshot_id.and_then(|id| metadata.snapshot_by_id(id)) else {
            return Ok(());
        };
        let source = snapshot.schema(metadata)?;
        if source.schema_id() == self.schema.schema_id() {
            return Ok(());
        }
        let fields = self
            .arrow_schema
            .fields()
            .iter()
            .zip(self.schema.as_struct().fields())
            .map(|(field, logical)| {
                if !field.is_nullable()
                    && !source.field_by_id(logical.id).is_some_and(|f| f.required)
                {
                    Arc::new(field.as_ref().clone().with_nullable(true))
                } else {
                    field.clone()
                }
            })
            .collect::<Vec<_>>();
        self.arrow_schema = Arc::new(datafusion::arrow::datatypes::Schema::new_with_metadata(
            fields,
            self.arrow_schema.metadata().clone(),
        ));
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

    fn filter_columns(&self) -> Option<HashMap<String, SnapshotFilterColumn>> {
        let snapshot_id = self.snapshot_id?;
        snapshot_filter_columns(
            self.table.metadata(),
            snapshot_id,
            &self.schema,
            &self.arrow_schema,
        )
    }

    // DML only uses exact integral/date bounds on fields known to both schemas.
    pub(crate) fn rewrite_filter(&self, expr: &Expr) -> Option<Expr> {
        let mut columns = self.filter_columns()?;
        columns.retain(|_, c| {
            matches!(
                c.data_type,
                DataType::Int32 | DataType::Int64 | DataType::Date32
            ) && !c.snapshot_name.contains('.')
        });
        snapshot_filter(expr, &columns)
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

    fn supports_filters_pushdown(
        &self,
        filters: &[&Expr],
    ) -> DFResult<Vec<TableProviderFilterPushDown>> {
        let columns = self.filter_columns();
        Ok(filters
            .iter()
            .map(|expr| {
                match columns
                    .as_ref()
                    .and_then(|columns| snapshot_filter(expr, columns))
                {
                    // 条件はスナップショットの述語としてファイル・行グループの省略に使うが、
                    // 型や述語の解釈をDataFusionの条件と同じとみなさず、外側でも必ず再評価する。
                    Some(_) => TableProviderFilterPushDown::Inexact,
                    None => TableProviderFilterPushDown::Unsupported,
                }
            })
            .collect())
    }

    async fn scan(
        &self,
        state: &dyn Session,
        projection: Option<&Vec<usize>>,
        filters: &[Expr],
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
        let mapped_filters: Vec<Expr> = match self.filter_columns() {
            Some(columns) => filters
                .iter()
                .filter_map(|filter| snapshot_filter(filter, &columns))
                .collect(),
            None => Vec::new(),
        };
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
            .scan(state, Some(&inner_projection), &mapped_filters, limit)
            .await?;
        let inner_plan = crate::parallel_scan::split(
            inner_plan,
            state.config().target_partitions(),
            self.decoded.clone(),
        )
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
