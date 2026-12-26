//! 実行したデータ文が実際に参照・変更した表・ビューと列（仕様書 §9.10.1）。
//!
//! 名前の解決は DataFusion が行う。テーブル・ビューのプロバイダを包み、物理計画が
//! 投影した列だけを記録する。未参照列や COUNT(*) の値を必要としない列は記録しない。
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use datafusion::arrow::datatypes::SchemaRef;
use datafusion::catalog::{Session, TableProvider};
use datafusion::datasource::TableType;
use datafusion::error::Result as DFResult;
use datafusion::logical_expr::{Expr, TableProviderFilterPushDown};
use datafusion::physical_plan::ExecutionPlan;
use serde::Serialize;

#[derive(Default)]
struct Collector {
    direct: BTreeMap<(String, String), BTreeSet<String>>,
    base: BTreeMap<(String, String), BTreeSet<String>>,
    modified: BTreeMap<(String, String), BTreeSet<String>>,
}

#[derive(Serialize)]
struct OutColumn {
    #[serde(rename = "columnName")]
    column_name: String,
}

#[derive(Serialize)]
struct OutObject {
    #[serde(rename = "objectDomain")]
    domain: String,
    #[serde(rename = "objectName")]
    name: String,
    columns: Vec<OutColumn>,
}

#[derive(Serialize)]
struct OutAccess {
    direct: Vec<OutObject>,
    base: Vec<OutObject>,
    modified: Vec<OutObject>,
}

impl Collector {
    fn add(
        map: &mut BTreeMap<(String, String), BTreeSet<String>>,
        domain: &str,
        name: &str,
        columns: impl IntoIterator<Item = String>,
    ) {
        let entry = map
            .entry((domain.to_string(), name.to_string()))
            .or_default();
        entry.extend(columns);
    }

    fn out(map: &BTreeMap<(String, String), BTreeSet<String>>) -> Vec<OutObject> {
        map.iter()
            .map(|((domain, name), columns)| OutObject {
                domain: domain.clone(),
                name: name.clone(),
                columns: columns
                    .iter()
                    .map(|column_name| OutColumn {
                        column_name: column_name.clone(),
                    })
                    .collect(),
            })
            .collect()
    }

    fn json(&self) -> String {
        serde_json::to_string(&OutAccess {
            direct: Self::out(&self.direct),
            base: Self::out(&self.base),
            modified: Self::out(&self.modified),
        })
        .unwrap_or_else(|_| "{}".into())
    }
}

tokio::task_local! {
    static COLLECTOR: RefCell<Collector>;
}

/// 文の実行の間だけ参照・変更を集める。入れ子の呼び出しでは外側の記録に集める。
///
/// 返す Future はヒープに置く。文の実行の Future が `prepare_with_lease` の
/// 大きな状態機械を二重に抱えてデバッグビルドのスタックを超えないようにする。
pub fn scope<'a, T, F>(work: F) -> Pin<Box<dyn Future<Output = (T, Option<String>)> + Send + 'a>>
where
    F: Future<Output = T> + Send + 'a,
    T: 'a,
{
    Box::pin(async move {
        let work: Pin<Box<dyn Future<Output = T> + Send + 'a>> = Box::pin(work);
        if COLLECTOR.try_with(|_| ()).is_ok() {
            return (work.await, None);
        }
        COLLECTOR
            .scope(RefCell::new(Collector::default()), async move {
                let out = work.await;
                let json = COLLECTOR.with(|c| c.borrow().json());
                (out, Some(json))
            })
            .await
    })
}

pub fn record_scan(domain: &str, name: &str, columns: Vec<String>, direct: bool, base: bool) {
    let _ = COLLECTOR.try_with(|c| {
        let mut c = c.borrow_mut();
        if direct {
            Collector::add(&mut c.direct, domain, name, columns.clone());
        }
        if base {
            Collector::add(&mut c.base, domain, name, columns);
        }
    });
}

pub fn record_modified(name: &str, columns: impl IntoIterator<Item = String>) {
    let _ = COLLECTOR.try_with(|c| {
        Collector::add(&mut c.borrow_mut().modified, "TABLE", name, columns);
    });
}

/// プロバイダの scan に渡された投影列を記録する包み。
#[derive(Debug)]
pub struct AccessProvider {
    inner: Arc<dyn TableProvider>,
    domain: &'static str,
    name: String,
    direct: bool,
    base: bool,
    skip: BTreeSet<String>,
}

impl AccessProvider {
    pub fn wrap(
        inner: Arc<dyn TableProvider>,
        domain: &'static str,
        name: String,
        direct: bool,
        base: bool,
    ) -> Arc<dyn TableProvider> {
        Self::with_skip(inner, domain, name, direct, base, Vec::new())
    }

    pub fn with_skip(
        inner: Arc<dyn TableProvider>,
        domain: &'static str,
        name: String,
        direct: bool,
        base: bool,
        skip: Vec<String>,
    ) -> Arc<dyn TableProvider> {
        Arc::new(AccessProvider {
            inner,
            domain,
            name,
            direct,
            base,
            skip: skip.into_iter().collect(),
        })
    }
}

#[async_trait]
impl TableProvider for AccessProvider {
    fn schema(&self) -> SchemaRef {
        self.inner.schema()
    }

    fn table_type(&self) -> TableType {
        self.inner.table_type()
    }

    fn supports_filters_pushdown(
        &self,
        filters: &[&Expr],
    ) -> DFResult<Vec<TableProviderFilterPushDown>> {
        if self.domain.eq_ignore_ascii_case("VIEW") {
            // ビューの参照列はscanの投影で記録する。条件をビューへ押し下げると条件専用列が
            // 投影から外れ、ACCESS_HISTORYのdirect（VIEW）から条件列が消えるため従来どおり止める。
            return Ok(vec![
                TableProviderFilterPushDown::Unsupported;
                filters.len()
            ]);
        }
        // 参照の記録はscanの投影で行う。押し下げの可否は内側のプロバイダの契約に従う。
        self.inner.supports_filters_pushdown(filters)
    }

    async fn scan(
        &self,
        state: &dyn Session,
        projection: Option<&Vec<usize>>,
        filters: &[Expr],
        limit: Option<usize>,
    ) -> DFResult<Arc<dyn ExecutionPlan>> {
        let schema = self.inner.schema();
        let columns: Vec<String> = match projection {
            Some(indices) => indices
                .iter()
                .filter_map(|i| schema.fields().get(*i))
                .map(|f| f.name().clone())
                .filter(|name| !self.skip.contains(name))
                .collect(),
            None => schema
                .fields()
                .iter()
                .map(|f| f.name().clone())
                .filter(|name| !self.skip.contains(name))
                .collect(),
        };
        record_scan(
            &self.domain.to_ascii_uppercase(),
            &self.name,
            columns,
            self.direct,
            self.base,
        );
        self.inner.scan(state, projection, filters, limit).await
    }
}

/// Stream の scan を、直接参照の STREAM と元表の TABLE に分けて記録する包み。
/// Stream の出力末尾 3 列のメタデータは直接参照だけに含め、元表には利用者列だけを記録する。
#[derive(Debug)]
pub struct StreamAccessProvider {
    inner: Arc<dyn TableProvider>,
    name: String,
    source: String,
    user_columns: usize,
    direct: bool,
    base: bool,
}

impl StreamAccessProvider {
    pub fn wrap(
        inner: Arc<dyn TableProvider>,
        name: String,
        source: String,
        user_columns: usize,
        direct: bool,
        base: bool,
    ) -> Arc<dyn TableProvider> {
        Arc::new(StreamAccessProvider {
            inner,
            name,
            source,
            user_columns,
            direct,
            base,
        })
    }
}

#[async_trait]
impl TableProvider for StreamAccessProvider {
    fn schema(&self) -> SchemaRef {
        self.inner.schema()
    }

    fn table_type(&self) -> TableType {
        self.inner.table_type()
    }

    async fn scan(
        &self,
        state: &dyn Session,
        projection: Option<&Vec<usize>>,
        filters: &[Expr],
        limit: Option<usize>,
    ) -> DFResult<Arc<dyn ExecutionPlan>> {
        let schema = self.inner.schema();
        let fields = schema.fields();
        let mut direct_columns = Vec::new();
        let mut base_columns = Vec::new();
        match projection {
            Some(indices) => {
                for &i in indices {
                    if let Some(field) = fields.get(i) {
                        if self.direct {
                            direct_columns.push(field.name().clone());
                        }
                        if self.base && i < self.user_columns {
                            base_columns.push(field.name().clone());
                        }
                    }
                }
            }
            None => {
                for (i, field) in fields.iter().enumerate() {
                    if self.direct {
                        direct_columns.push(field.name().clone());
                    }
                    if self.base && i < self.user_columns {
                        base_columns.push(field.name().clone());
                    }
                }
            }
        }
        if self.direct {
            record_scan("STREAM", &self.name, direct_columns, true, false);
        }
        if self.base {
            record_scan("TABLE", &self.source, base_columns, false, true);
        }
        self.inner.scan(state, projection, filters, limit).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::SecurityContext;
    use crate::policy::{ResolvedPolicies, ResolvedTable, ResolvedView, Scope};
    use datafusion::arrow::array::{Array, BooleanArray, Int64Array, StringArray};
    use datafusion::arrow::datatypes::{DataType, Field, Schema};
    use datafusion::datasource::MemTable;

    fn table_provider() -> Arc<dyn TableProvider> {
        let schema = Arc::new(Schema::new(vec![
            Field::new("ID", DataType::Int64, false),
            Field::new("A", DataType::Utf8, true),
            Field::new("B", DataType::Utf8, true),
            Field::new("C", DataType::Utf8, true),
        ]));
        let batch = datafusion::arrow::record_batch::RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![1, 2])),
                Arc::new(StringArray::from(vec!["x1", "x2"])),
                Arc::new(StringArray::from(vec!["b1", "b2"])),
                Arc::new(StringArray::from(vec!["c1", "c2"])),
            ],
        )
        .unwrap();
        Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap())
    }

    fn parsed_access(json: &str) -> serde_json::Value {
        serde_json::from_str(json).unwrap()
    }

    fn columns(access: &serde_json::Value, bucket: &str, name: &str) -> Vec<String> {
        access[bucket]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["objectName"] == name)
            .unwrap_or_else(|| panic!("missing {name} in {access}"))["columns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["columnName"].as_str().unwrap().to_string())
            .collect()
    }

    async fn collected_in(
        tables: Vec<ResolvedTable>,
        views: Vec<ResolvedView>,
        sql: &str,
    ) -> serde_json::Value {
        let sql = sql.to_string();
        let (rows, json) = scope(async move {
            let ctx = crate::policy::build_session_mode(
                SecurityContext::default(),
                Scope { tables, views },
                true,
                true,
                true,
            )
            .await
            .unwrap();
            let batches = ctx.sql(&sql).await.unwrap().collect().await.unwrap();
            let n: usize = batches.iter().map(|b| b.num_rows()).sum();
            (n, sql)
        })
        .await;
        assert!(rows.0 > 0, "{}: no rows", rows.1);
        parsed_access(&json.expect("access json"))
    }

    async fn collected(sql: &str) -> serde_json::Value {
        let base = ResolvedTable {
            name: "DB.S.T".into(),
            provider: table_provider(),
            policies: ResolvedPolicies::none(),
            origin: crate::policy::Origin::Managed,
        };
        let view = ResolvedView {
            name: "DB.S.V".into(),
            sql: r#"SELECT "A" AS "X", "C" FROM "DB"."S"."T" WHERE "B" = 'b2'"#.into(),
            secure: false,
            visible: true,
            tables: vec![ResolvedTable {
                name: "DB.S.T".into(),
                provider: table_provider(),
                policies: ResolvedPolicies::none(),
                origin: crate::policy::Origin::Managed,
            }],
            views: vec![],
            row_access: None,
            column_types: Vec::new(),
            origin: crate::policy::Origin::Managed,
        };
        let (result, json) = scope(async move {
            let ctx = crate::policy::build_session_mode(
                SecurityContext::default(),
                Scope {
                    tables: vec![base],
                    views: vec![view],
                },
                true,
                true,
                true,
            )
            .await
            .unwrap();
            let batches = ctx.sql(sql).await.unwrap().collect().await.unwrap();
            let n: usize = batches.iter().map(|b| b.num_rows()).sum();
            let rows: Vec<String> = batches
                .iter()
                .flat_map(|b| {
                    (0..b.num_rows()).map(move |i| {
                        let mut cells = Vec::new();
                        for col in b.columns() {
                            let a = datafusion::arrow::compute::cast(col, &DataType::Utf8).unwrap();
                            let a = a.as_any().downcast_ref::<StringArray>().unwrap();
                            cells.push(a.value(i).to_string());
                        }
                        cells.join(",")
                    })
                })
                .collect();
            (n, rows)
        })
        .await;
        assert!(result.0 > 0, "{sql}: no rows: {:?}", result.1);
        parsed_access(&json.expect("access json"))
    }

    #[tokio::test]
    async fn access_history_select_resolves_aliases_conditions_and_unreferenced_columns() {
        let access = collected(r#"SELECT t."A" FROM "DB"."S"."T" AS t WHERE t."B" = 'b2'"#).await;
        assert_eq!(columns(&access, "direct", "DB.S.T"), ["A", "B"]);
        assert_eq!(columns(&access, "base", "DB.S.T"), ["A", "B"]);
        assert!(access["modified"].as_array().unwrap().is_empty());
        let count = collected(r#"SELECT COUNT(*) FROM "DB"."S"."T""#).await;
        assert_eq!(columns(&count, "direct", "DB.S.T"), Vec::<String>::new());
        assert_eq!(columns(&count, "base", "DB.S.T"), Vec::<String>::new());
    }

    #[tokio::test]
    async fn access_history_view_distinguishes_direct_view_and_base_columns() {
        let access = collected(r#"SELECT "X" FROM "DB"."S"."V""#).await;
        assert_eq!(columns(&access, "direct", "DB.S.V"), ["X"]);
        assert_eq!(columns(&access, "base", "DB.S.T"), ["A", "B"]);
        assert!(
            access["direct"]
                .as_array()
                .unwrap()
                .iter()
                .all(|o| o["objectDomain"] == "VIEW")
        );
        assert_eq!(access["base"][0]["objectDomain"], "TABLE");
        let mut both = collected(r#"SELECT "X", "C" FROM "DB"."S"."V""#).await;
        assert_eq!(columns(&both, "base", "DB.S.T"), ["A", "B", "C"]);
        both["modified"] = serde_json::json!([]);
    }

    #[tokio::test]
    async fn access_history_view_records_filter_columns_without_pushdown() {
        let access =
            collected(r#"SELECT v."X" AS "ALIAS" FROM "DB"."S"."V" AS v WHERE v."C" = 'c2'"#).await;
        let mut direct = columns(&access, "direct", "DB.S.V");
        direct.sort();
        assert_eq!(direct, ["C", "X"]);
        let mut base = columns(&access, "base", "DB.S.T");
        base.sort();
        assert_eq!(base, ["A", "B", "C"]);
    }

    #[tokio::test]
    async fn access_history_wraps_masked_table_without_losing_masking() {
        let table = ResolvedTable {
            name: "DB.S.T".into(),
            provider: table_provider(),
            policies: ResolvedPolicies {
                row_access: None,
                masks: vec![crate::policy::MaskSpec {
                    policy: "DB.S.MASK_A".into(),
                    column: "A".into(),
                    body: "'***'".into(),
                    args: vec![crate::policy::PolicyArg {
                        name: "VAL".into(),
                        column: "A".into(),
                    }],
                    visible: false,
                }],
                mapping: vec![],
                column_types: Vec::new(),
            },
            origin: crate::policy::Origin::Managed,
        };
        let (rows, json) = scope(async move {
            let ctx = crate::policy::build_session_mode(
                SecurityContext::default(),
                Scope {
                    tables: vec![table],
                    views: vec![],
                },
                true,
                true,
                true,
            )
            .await
            .unwrap();
            let batches = ctx
                .sql(r#"SELECT "A" FROM "DB"."S"."T" ORDER BY "ID""#)
                .await
                .unwrap()
                .collect()
                .await
                .unwrap();
            let mut values = Vec::new();
            for b in batches {
                let a = b.column(0).as_any().downcast_ref::<StringArray>().unwrap();
                values.extend((0..a.len()).map(|i| a.value(i).to_string()));
            }
            values
        })
        .await;
        assert_eq!(rows, ["***", "***"]);
        let access = parsed_access(&json.unwrap());
        assert_eq!(columns(&access, "direct", "DB.S.T"), ["A", "ID"]);
        assert_eq!(columns(&access, "base", "DB.S.T"), ["A", "ID"]);
    }

    #[tokio::test]
    async fn access_history_modified_columns_are_separate_from_reads() {
        let (_, json) = scope(async {
            record_scan("TABLE", "DB.S.T", vec!["ID".into()], true, true);
            record_modified("DB.S.T", vec!["A".into(), "C".into()]);
        })
        .await;
        let access = parsed_access(&json.unwrap());
        assert_eq!(columns(&access, "base", "DB.S.T"), ["ID"]);
        assert_eq!(columns(&access, "modified", "DB.S.T"), ["A", "C"]);
    }

    #[tokio::test]
    async fn access_history_unicode_names_and_boxed_scope_roundtrip() {
        let future = scope(async {
            record_scan("TABLE", "DB.S.顧客", vec!["名".into()], true, true);
            record_modified("DB.S.顧客", vec!["名".into()]);
        });
        assert!(std::mem::size_of_val(&future) <= 2 * std::mem::size_of::<usize>());
        let (_, json) = future.await;
        let access = parsed_access(&json.unwrap());
        assert_eq!(columns(&access, "direct", "DB.S.顧客"), ["名"]);
        assert_eq!(columns(&access, "modified", "DB.S.顧客"), ["名"]);
    }

    #[tokio::test]
    async fn access_history_uses_origin_not_internal_names() {
        let managed = || ResolvedTable {
            name: "__DB.S.HISTORY_INTERNAL".into(),
            provider: table_provider(),
            policies: ResolvedPolicies::none(),
            origin: crate::policy::Origin::Managed,
        };
        let view = ResolvedView {
            name: "DB.S.INFORMATION_SCHEMA".into(),
            sql: r#"SELECT "A" FROM "__DB"."S"."HISTORY_INTERNAL""#.into(),
            secure: false,
            visible: true,
            tables: vec![managed()],
            views: vec![],
            row_access: None,
            column_types: Vec::new(),
            origin: crate::policy::Origin::Managed,
        };
        let access = collected_in(
            vec![managed()],
            vec![view.clone()],
            r#"SELECT "A" FROM "__DB"."S"."HISTORY_INTERNAL""#,
        )
        .await;
        assert_eq!(columns(&access, "direct", "__DB.S.HISTORY_INTERNAL"), ["A"]);
        assert_eq!(columns(&access, "base", "__DB.S.HISTORY_INTERNAL"), ["A"]);
        let access = collected_in(
            vec![managed()],
            vec![view],
            r#"SELECT "A" FROM "DB"."S"."INFORMATION_SCHEMA""#,
        )
        .await;
        assert_eq!(columns(&access, "direct", "DB.S.INFORMATION_SCHEMA"), ["A"]);
        assert_eq!(columns(&access, "base", "__DB.S.HISTORY_INTERNAL"), ["A"]);

        let internal = ResolvedTable {
            name: "DB.S.INTERNAL_TABLE".into(),
            provider: table_provider(),
            policies: ResolvedPolicies::none(),
            origin: crate::policy::Origin::Internal,
        };
        let access = collected_in(
            vec![internal],
            vec![],
            r#"SELECT "A" FROM "DB"."S"."INTERNAL_TABLE""#,
        )
        .await;
        assert!(access["direct"].as_array().unwrap().is_empty());
        assert!(access["base"].as_array().unwrap().is_empty());
        let internal_view = ResolvedView {
            name: "DB.S.INTERNAL_VIEW".into(),
            sql: r#"SELECT "A" FROM "__DB"."S"."HISTORY_INTERNAL""#.into(),
            secure: false,
            visible: true,
            tables: vec![managed()],
            views: vec![],
            row_access: None,
            column_types: Vec::new(),
            origin: crate::policy::Origin::Internal,
        };
        let access = collected_in(
            vec![managed()],
            vec![internal_view],
            r#"SELECT "A" FROM "DB"."S"."INTERNAL_VIEW""#,
        )
        .await;
        assert!(access["direct"].as_array().unwrap().is_empty());
        assert!(access["base"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn access_history_stream_separates_direct_metadata_and_base_source() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("ID", DataType::Int64, false),
            Field::new("A", DataType::Utf8, true),
            Field::new("METADATA$ACTION", DataType::Utf8, false),
            Field::new("METADATA$ISUPDATE", DataType::Boolean, false),
            Field::new("METADATA$ROW_ID", DataType::Utf8, false),
        ]));
        let batch = datafusion::arrow::record_batch::RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![1])),
                Arc::new(StringArray::from(vec!["x"])),
                Arc::new(StringArray::from(vec!["INSERT"])),
                Arc::new(BooleanArray::from(vec![false])),
                Arc::new(StringArray::from(vec!["r1"])),
            ],
        )
        .unwrap();
        let stream = ResolvedTable {
            name: "DB.S.STREAM_S".into(),
            provider: Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
            policies: ResolvedPolicies::none(),
            origin: crate::policy::Origin::Stream {
                source: "DB.S.SRC".into(),
                user_columns: 2,
            },
        };
        let access = collected_in(
            vec![stream.clone()],
            vec![],
            r#"SELECT "ID", "A", "METADATA$ACTION" FROM "DB"."S"."STREAM_S""#,
        )
        .await;
        assert_eq!(
            columns(&access, "direct", "DB.S.STREAM_S"),
            ["A", "ID", "METADATA$ACTION"]
        );
        assert_eq!(columns(&access, "base", "DB.S.SRC"), ["A", "ID"]);
        let count = collected_in(
            vec![stream],
            vec![],
            r#"SELECT COUNT(*) FROM "DB"."S"."STREAM_S""#,
        )
        .await;
        assert_eq!(
            columns(&count, "direct", "DB.S.STREAM_S"),
            Vec::<String>::new()
        );
        assert_eq!(columns(&count, "base", "DB.S.SRC"), Vec::<String>::new());
    }
}
