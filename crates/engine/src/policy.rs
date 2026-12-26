//! エンジン内のポリシー強制（ADR-0001 §8、仕様書 §4.3の11〜13、§8.1〜§8.3）。
//!
//! 制御プレーンが決めた「どの表のどの列に、どのポリシーが掛かるか」と、ポリシー本体のSQLを受け取り、
//! 保護する表を次の形で包む。
//!
//! ```text
//! 利用者のプラン
//!   └─ PolicyBarrier                     利用者の条件はここより下へ押し下げない
//!        └─ マスク（列ごとに CASE ... などのマスク式）
//!             └─ 行アクセスの条件（WHERE 本体）
//!                  └─ 生の表（ポリシー専用のセッションにだけ隠れた名前で登録する）
//! ```
//!
//! 包んだプランは、利用者のセッションに元の名前のビューとして登録する。DataFusionはSQLの計画の時点で
//! ビューをそのプランに展開するので、ビュー・CTE・副問い合わせ・DMLの元の行のどこから参照しても、同じ包みを通る。
//! 生の表は利用者のセッションに名前を持たないので、利用者のSQLから直接は読めない（仕様書 §1の7）。
//!
//! - ポリシー本体の中の `CURRENT_ROLE()`・`IS_ROLE_IN_SESSION()` は、元の実行者の値を返す（invoker）。
//! - マッピングテーブルは、ポリシー専用のセッションにだけ登録する（利用者のSQLからは見えない）。
//!   マッピングテーブル自身のポリシーも、同じ実行者の文脈で包む（仕様書 §4.3の12）。
//! - ビューの定義は、ビューの所有者向けに解決した束縛だけを持つセッションで計画する（definer）。

use std::sync::Arc;

use datafusion::arrow::datatypes::{DataType, Field, SchemaRef};
use datafusion::catalog::TableProvider;
use datafusion::common::DFSchema;
use datafusion::common::metadata::FieldMetadata;
use datafusion::datasource::ViewTable;
use datafusion::logical_expr::{
    Cast, Expr, ExprSchemable, LogicalPlan, LogicalPlanBuilder, Projection, TryCast, cast,
};
use datafusion::prelude::SessionContext;
use datafusion::sql::sqlparser::dialect::SnowflakeDialect;
use datafusion::sql::sqlparser::parser::Parser;
use datafusion::sql::sqlparser::tokenizer::Token;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};

use crate::access::{AccessProvider, StreamAccessProvider};
use crate::barrier::{Barrier, BarrierKind};
use crate::context::SecurityContext;
use crate::engine::{base_session, register_provider};
use crate::error::{EngineError, ErrorCode, Result};

/// 生の表を登録する隠れた名前（ポリシー専用のセッションの中だけ）。
const RAW: &str = "__shirokuma_raw";

/// ポリシーの引数と、それに束縛する列（仕様書 §8.2）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyArg {
    pub name: String,
    pub column: String,
}

/// 行アクセスポリシーの割り当て。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowAccessSpec {
    /// ポリシーの名前（所有者にだけ見せる）。
    pub policy: String,
    /// 本体の式（真偽値）。
    pub body: String,
    pub args: Vec<PolicyArg>,
    /// 実行者がポリシーの所有者か（境界の内側を見てよいか。仕様書 §8.5）。
    #[serde(default)]
    pub visible: bool,
}

/// マスキングポリシーの割り当て。`args` の先頭がマスクする列（仕様書 §8.1）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaskSpec {
    pub policy: String,
    pub column: String,
    pub body: String,
    pub args: Vec<PolicyArg>,
    #[serde(default)]
    pub visible: bool,
}

/// 制御プレーンが解決したポリシーの束縛（プロバイダ付き）。
#[derive(Clone)]
pub struct ResolvedPolicies {
    pub row_access: Option<RowAccessSpec>,
    pub masks: Vec<MaskSpec>,
    /// 本体が参照するマッピングテーブル（ポリシー専用のセッションにだけ登録する）。
    pub mapping: Vec<ResolvedTable>,
    /// Declared logical types of the protected relation, carried across every context.
    pub column_types: Vec<(String, String)>,
}

impl ResolvedPolicies {
    pub fn none() -> ResolvedPolicies {
        ResolvedPolicies {
            row_access: None,
            masks: Vec::new(),
            mapping: Vec::new(),
            column_types: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.row_access.is_none() && self.masks.is_empty()
    }

    /// 境界の内側を見てよいか: すべてのポリシーの所有者であること。
    fn visible(&self) -> bool {
        self.row_access.as_ref().is_none_or(|r| r.visible) && self.masks.iter().all(|m| m.visible)
    }

    fn label(&self) -> String {
        let mut names: Vec<&str> = self.row_access.iter().map(|r| r.policy.as_str()).collect();
        names.extend(self.masks.iter().map(|m| m.policy.as_str()));
        names.join(", ")
    }
}

/// 解決したオブジェクトの由来。アクセス履歴の対象は名前ではなく由来で決める。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    /// 利用者が作った管理テーブル・ビュー。
    Managed,
    /// Stream。直接参照は STREAM、元表は TABLE として記録する。
    Stream { source: String, user_columns: usize },
    /// 監査表・システムビュー・ステージ・内部の隠れた表。
    Internal,
}

/// 名前と生のプロバイダと、それに掛かるポリシー。
#[derive(Clone)]
pub struct ResolvedTable {
    pub name: String,
    pub provider: Arc<dyn TableProvider>,
    pub policies: ResolvedPolicies,
    pub origin: Origin,
}

/// ビュー（仕様書 §3.2、§8.2、§8.3）。`tables`・`views` は、ビューの所有者向けに解決したもの（definer）。
#[derive(Clone)]
pub struct ResolvedView {
    pub name: String,
    pub sql: String,
    pub secure: bool,
    /// 実行者がビューの所有者か（Secure Viewの内側を見てよいか）。
    pub visible: bool,
    pub tables: Vec<ResolvedTable>,
    pub views: Vec<ResolvedView>,
    /// ビューに割り当てた行アクセスポリシー（ビューの出力に掛ける）。
    pub row_access: Option<(RowAccessSpec, Vec<ResolvedTable>)>,
    /// Declared logical types of this view's output columns.
    pub column_types: Vec<(String, String)>,
    pub origin: Origin,
}

/// 文が見る表とビュー。
#[derive(Clone, Default)]
pub struct Scope {
    pub tables: Vec<ResolvedTable>,
    pub views: Vec<ResolvedView>,
}

fn quote(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn arrow_logical_type(data_type: &DataType) -> String {
    match data_type {
        DataType::Boolean => "BOOLEAN",
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::UInt8
        | DataType::UInt16
        | DataType::UInt32
        | DataType::UInt64 => "BIGINT",
        DataType::Float32 | DataType::Float64 => "DOUBLE",
        DataType::Decimal128(p, s) if *s >= 0 && (*s as u8) <= *p && *p <= 38 => {
            return format!("NUMBER({p},{s})");
        }
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => "VARCHAR",
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView => "BINARY",
        DataType::Date32 | DataType::Date64 => "DATE",
        DataType::Null => "NULL",
        _ => "UNKNOWN",
    }
    .into()
}

fn policy_columns(
    column_types: &[(String, String)],
    schema: &SchemaRef,
    args: &[PolicyArg],
) -> Vec<(String, String)> {
    let logical_of = |column: &str| -> String {
        let field = schema
            .fields()
            .iter()
            .find(|f| f.name() == column || f.name().eq_ignore_ascii_case(column));
        column_types
            .iter()
            .find(|(name, _)| name == column)
            .or_else(|| {
                column_types
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(column))
            })
            .map(|(_, ty)| ty.clone())
            .or_else(|| field.map(|f| arrow_logical_type(f.data_type())))
            .unwrap_or_else(|| "VARCHAR".into())
    };
    let mut out: Vec<(String, String)> = schema
        .fields()
        .iter()
        .map(|field| {
            let name = field.name().clone();
            let ty = logical_of(&name);
            (name, ty)
        })
        .collect();
    for arg in args {
        out.push((arg.name.clone(), logical_of(&arg.column)));
    }
    out
}

/// ポリシー本体を1つの式として読み、正規の形に書き戻す（埋め込んだSQLの構造を壊させない）。
fn canonical_expr(
    body: &str,
    security: &SecurityContext,
    columns: &[(String, String)],
) -> Result<String> {
    let dialect = SnowflakeDialect {};
    let mut parser = Parser::new(&dialect)
        .try_with_sql(body)
        .map_err(|e| EngineError::syntax(format!("invalid policy body: {e}")))?;
    let mut expr = parser
        .parse_expr()
        .map_err(|e| EngineError::syntax(format!("invalid policy body: {e}")))?;
    if parser.peek_token().token != Token::EOF {
        return Err(EngineError::syntax(
            "a policy body must be a single expression",
        ));
    }
    crate::routine::expand(&mut expr, security)?;
    crate::vector::rewrite_expr(&mut expr)?;
    crate::variant::rewrite_expr_typed(&mut expr, columns)?;
    Ok(expr.to_string())
}

fn args_select(args: &[PolicyArg], columns: &[String]) -> Result<String> {
    let mut parts = Vec::with_capacity(args.len());
    for a in args {
        if !columns.contains(&a.column) {
            return Err(EngineError::new(
                ErrorCode::ObjectNotFound,
                format!("policy argument column {} does not exist", a.column),
            ));
        }
        if columns.contains(&a.name) {
            // 仕様書 §8.2: 引数と列が同じ名前のポリシーは作成時にエラー。ここでも束縛を曖昧にしない。
            return Err(EngineError::syntax(format!(
                "policy argument {} has the same name as a column",
                a.name
            )));
        }
        parts.push(format!("{} AS {}", quote(&a.column), quote(&a.name)));
    }
    Ok(parts.join(", "))
}

/// 所有者でない保護対象を作る途中のエラーは、中身（表・列・ポリシーの名前）を伏せる（仕様書 §8.5）。
fn redact_unless(
    visible: bool,
    r: Result<Arc<dyn TableProvider>>,
) -> Result<Arc<dyn TableProvider>> {
    match r {
        Err(e) if !visible => Err(EngineError::new(e.code, crate::barrier::REDACTED_ERROR)),
        other => other,
    }
}

/// 生の表をポリシーで包んだプロバイダを作る。ポリシーがなければ生のプロバイダをそのまま返す。
/// 所有者でなければ、作る途中のエラーの中身を伏せる。
pub fn guard(
    security: SecurityContext,
    table: ResolvedTable,
) -> BoxFuture<'static, Result<Arc<dyn TableProvider>>> {
    Box::pin(async move {
        let visible = table.policies.visible();
        redact_unless(visible, guard_inner(security, table).await)
    })
}

fn guard_inner(
    security: SecurityContext,
    table: ResolvedTable,
) -> BoxFuture<'static, Result<Arc<dyn TableProvider>>> {
    Box::pin(async move {
        if table.policies.is_empty() {
            return Ok(table.provider);
        }
        let policies = table.policies.clone();
        let pctx = build_session_mode(
            security.clone(),
            Scope {
                tables: policies.mapping.clone(),
                views: Vec::new(),
            },
            false,
            false,
            false,
        )
        .await?;
        let raw = crate::scan_pruning::no_filter_pushdown(Arc::clone(&table.provider));
        register_provider(&pctx, RAW, raw)?;

        let schema = table.provider.schema();
        let columns: Vec<String> = schema.fields().iter().map(|f| f.name().clone()).collect();
        let column_list = columns
            .iter()
            .map(|c| quote(c))
            .collect::<Vec<_>>()
            .join(", ");

        // 行アクセスの条件は生の値で評価する（マスクより先）。
        let mut from = RAW.to_string();
        if let Some(ra) = &policies.row_access {
            let columns_for_policy = policy_columns(&policies.column_types, &schema, &ra.args);
            let body = canonical_expr(&ra.body, &security, &columns_for_policy)?;
            let args = args_select(&ra.args, &columns)?;
            from = format!(
                "(SELECT {column_list} FROM (SELECT *, {args} FROM {from}) AS __ra_in WHERE ({body})) AS __ra"
            );
        }
        // マスクは、すべて同じ元の値（行アクセスで絞った後、どのマスクも掛ける前）に対して評価する。
        // マスクごとに1段ずつ、元の列はそのまま残して結果を別の列 `__shirokuma_mask_<k>` に足していく
        // （引数の名前がマスクごとに同じでもよいように）。最後に、マスクした列をその結果に差し替える。
        let mut carried: Vec<String> = columns.clone();
        // 内部の列名は、元の列名とすべてのポリシーの引数名のどれとも重ならないものを選ぶ。
        let mut reserved: std::collections::BTreeSet<String> = columns.iter().cloned().collect();
        for a in policies.row_access.iter().flat_map(|r| r.args.iter()) {
            reserved.insert(a.name.clone());
        }
        for a in policies.masks.iter().flat_map(|m| m.args.iter()) {
            reserved.insert(a.name.clone());
        }
        let mut aliases: Vec<String> = Vec::with_capacity(policies.masks.len());
        for k in 0..policies.masks.len() {
            let mut n = 0usize;
            let alias = loop {
                let candidate = if n == 0 {
                    format!("__shirokuma_mask_{k}")
                } else {
                    format!("__shirokuma_mask_{k}_{n}")
                };
                if !reserved.contains(&candidate) {
                    break candidate;
                }
                n += 1;
            };
            reserved.insert(alias.clone());
            aliases.push(alias);
        }
        for (k, m) in policies.masks.iter().enumerate() {
            if m.args.first().map(|a| &a.column) != Some(&m.column) {
                return Err(EngineError::syntax(format!(
                    "the first argument of masking policy {} must bind the masked column",
                    m.policy
                )));
            }
            if !columns.contains(&m.column) {
                return Err(EngineError::new(
                    ErrorCode::ObjectNotFound,
                    format!("masked column {} does not exist", m.column),
                ));
            }
            let columns_for_policy = policy_columns(&policies.column_types, &schema, &m.args);
            let body = canonical_expr(&m.body, &security, &columns_for_policy)?;
            let args = args_select(&m.args, &columns)?;
            let keep = carried
                .iter()
                .map(|c| quote(c))
                .collect::<Vec<_>>()
                .join(", ");
            let out = aliases[k].clone();
            from = format!(
                "(SELECT {keep}, ({body}) AS {} FROM (SELECT *, {args} FROM {from}) AS __m{k}_in) AS __m{k}",
                quote(&out)
            );
            carried.push(out);
        }
        let select = columns
            .iter()
            .map(
                |c| match policies.masks.iter().position(|m| m.column == *c) {
                    Some(k) => format!("{} AS {}", quote(&aliases[k]), quote(c)),
                    None => quote(c),
                },
            )
            .collect::<Vec<_>>()
            .join(", ");
        from = format!("(SELECT {select} FROM {from}) AS __masked");
        let sql = format!("SELECT * FROM {from}");
        let plan = pctx.state().create_logical_plan(&sql).await?;

        // マスク式の型を元の列の型に揃える（'***' や NULL を返すポリシーでも、列の型を変えない）。
        let mut exprs: Vec<Expr> = Vec::with_capacity(columns.len());
        for (i, field) in schema.fields().iter().enumerate() {
            let (q, f) = plan.schema().qualified_field(i);
            let c = Expr::Column(datafusion::common::Column::new(q.cloned(), f.name()));
            // マスクした列には常に元の型への変換を付ける。数値演算の規則（§10.2）が後でマスク式の型を変えても
            // （`val / 2` が decimal になるなど）、公開する列の型は変わらない。
            let masked = policies.masks.iter().any(|m| m.column == *field.name());
            let e = if masked {
                // マスク式が最適化で元の列に簡約されると、物理側だけが元の列の
                // `PARQUET:field_id` メタデータを引き継ぐ。論理側の型・識別子と
                // 一致させるため、変換先と別名に元の列のメタデータを固定する。
                // マスク式は NULL を返し得るため、公開する列は NULL 可能にする。
                // 内側の Cast は従来どおり変換失敗をエラーにし、外側の TryCast は
                // 同じ型への変換なので値を変えず、最適化後の nullability を揃える。
                let target = Arc::new(
                    Field::new(field.name(), field.data_type().clone(), true)
                        .with_metadata(field.metadata().clone()),
                );
                let cast = Expr::Cast(Cast::new_from_field(Box::new(c), target));
                Expr::TryCast(TryCast::new(Box::new(cast), field.data_type().clone()))
            } else if c.get_type(plan.schema())? == *field.data_type() {
                c
            } else {
                cast(c, field.data_type().clone())
            };
            exprs.push(if masked {
                e.alias_with_metadata(
                    field.name(),
                    Some(FieldMetadata::from(field.metadata().clone())),
                )
            } else {
                e.alias(field.name())
            });
        }
        let computed = LogicalPlanBuilder::from(plan.clone())
            .project(exprs.clone())?
            .build()?;
        let qualified_fields = computed
            .schema()
            .iter()
            .enumerate()
            .map(|(i, (qualifier, field))| {
                let original = &schema.fields()[i];
                if policies.masks.iter().any(|m| m.column == *original.name()) {
                    (
                        qualifier.cloned(),
                        Arc::new(
                            Field::new(field.name(), field.data_type().clone(), true)
                                .with_metadata(original.metadata().clone()),
                        ) as Arc<Field>,
                    )
                } else {
                    (qualifier.cloned(), Arc::clone(field))
                }
            })
            .collect();
        let projection_schema = Arc::new(DFSchema::new_with_metadata(
            qualified_fields,
            computed.schema().metadata().clone(),
        )?);
        let plan = LogicalPlan::Projection(Projection::try_new_with_schema(
            exprs,
            Arc::new(plan),
            projection_schema,
        )?);
        let plan = Barrier::wrap(
            plan,
            BarrierKind::Policy,
            policies.label(),
            policies.visible(),
        );
        Ok(Arc::new(ViewTable::new(plan, None)) as Arc<dyn TableProvider>)
    })
}

/// ビューのプロバイダを作る。定義はビューの所有者向けの束縛だけを持つセッションで計画する。
/// 所有者でなければ、Secure Viewの定義を計画する途中のエラーの中身を伏せる。
pub fn view(
    security: SecurityContext,
    v: ResolvedView,
) -> BoxFuture<'static, Result<Arc<dyn TableProvider>>> {
    let track_base_tables = matches!(v.origin, Origin::Managed);
    view_with_tracking(security, v, track_base_tables)
}

fn view_with_tracking(
    security: SecurityContext,
    v: ResolvedView,
    track_base_tables: bool,
) -> BoxFuture<'static, Result<Arc<dyn TableProvider>>> {
    Box::pin(async move {
        let visible = !v.secure || v.visible;
        redact_unless(visible, view_inner(security, v, track_base_tables).await)
    })
}

fn view_inner(
    security: SecurityContext,
    v: ResolvedView,
    track_base_tables: bool,
) -> BoxFuture<'static, Result<Arc<dyn TableProvider>>> {
    Box::pin(async move {
        let dctx = build_session_mode(
            security.clone(),
            Scope {
                tables: v.tables.clone(),
                views: v.views.clone(),
            },
            false,
            track_base_tables,
            false,
        )
        .await?;
        let types = crate::variant::TypeCatalog::from_resolved(&v.tables, &v.views);
        let mut parsed = crate::engine::parse_bound(&v.sql, &security)?;
        crate::vector::rewrite_statement(&mut parsed)?;
        crate::variant::rewrite_statement(&mut parsed, &types)?;
        let mut plan = dctx
            .state()
            .create_logical_plan(&parsed.to_string())
            .await?;
        if v.secure {
            // 利用者の条件をビューの内側へ押し下げさせない（ビュー自身の条件の推測を防ぐ）。
            plan = Barrier::wrap(plan, BarrierKind::SecureView, v.name.clone(), v.visible);
        }
        let provider: Arc<dyn TableProvider> = Arc::new(ViewTable::new(plan, None));
        match v.row_access.clone() {
            // ビューに割り当てた行アクセスポリシーは、ビューの出力全体を包む（仕様書 §8.2）。
            Some((spec, mapping)) => {
                guard(
                    security,
                    ResolvedTable {
                        name: v.name.clone(),
                        provider,
                        policies: ResolvedPolicies {
                            row_access: Some(spec),
                            masks: Vec::new(),
                            mapping,
                            column_types: v.column_types.clone(),
                        },
                        origin: v.origin.clone(),
                    },
                )
                .await
            }
            None => Ok(provider),
        }
    })
}

/// 表とビューを登録したセッション。保護する表は包み、ビューは所有者の文脈で計画する。
pub fn build_session(
    security: SecurityContext,
    scope: Scope,
) -> BoxFuture<'static, Result<SessionContext>> {
    build_session_mode(security, scope, false, false, false)
}

pub(crate) fn build_session_mode(
    security: SecurityContext,
    scope: Scope,
    direct_tables: bool,
    base_tables: bool,
    direct_views: bool,
) -> BoxFuture<'static, Result<SessionContext>> {
    Box::pin(async move {
        let ctx = base_session(&security);
        for t in scope.tables {
            let name = t.name.clone();
            let origin = t.origin.clone();
            let provider = guard(security.clone(), t).await?;
            let provider = match origin {
                Origin::Managed if direct_tables || base_tables => AccessProvider::wrap(
                    provider,
                    "TABLE",
                    name.clone(),
                    direct_tables,
                    base_tables,
                ),
                Origin::Stream {
                    source,
                    user_columns,
                } if direct_tables || base_tables => StreamAccessProvider::wrap(
                    provider,
                    name.clone(),
                    source,
                    user_columns,
                    direct_tables,
                    base_tables,
                ),
                _ => provider,
            };
            register_provider(&ctx, &name, provider)?;
        }
        for v in scope.views {
            let name = v.name.clone();
            let track = matches!(v.origin, Origin::Managed);
            let provider = view_with_tracking(security.clone(), v, track && base_tables).await?;
            let provider = if track && direct_views {
                AccessProvider::wrap(provider, "VIEW", name.clone(), true, false)
            } else {
                provider
            };
            register_provider(&ctx, &name, provider)?;
        }
        Ok(ctx)
    })
}

/// 列の参照（テストで、押し下げた条件が生の列を参照しないことを確かめるのに使う）。
pub fn column_names(expr: &Expr) -> Vec<String> {
    expr.column_refs().iter().map(|c| c.name.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use datafusion::arrow::array::{Int64Array, RecordBatch, StringArray};
    use datafusion::arrow::util::display::array_value_to_string;
    use datafusion::datasource::MemTable;

    fn fixture_table() -> Arc<dyn TableProvider> {
        let schema = Arc::new(datafusion::arrow::datatypes::Schema::new(vec![
            datafusion::arrow::datatypes::Field::new(
                "ID",
                datafusion::arrow::datatypes::DataType::Int64,
                false,
            ),
            datafusion::arrow::datatypes::Field::new(
                "VAL",
                datafusion::arrow::datatypes::DataType::Utf8,
                true,
            ),
            datafusion::arrow::datatypes::Field::new(
                "PLAIN",
                datafusion::arrow::datatypes::DataType::Utf8,
                true,
            ),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![1, 2, 3, 4])),
                Arc::new(StringArray::from(vec![
                    Some("\"abc\""),
                    Some("null"),
                    Some("\"keep\""),
                    None,
                ])),
                Arc::new(StringArray::from(vec![
                    Some("abc"),
                    Some("null"),
                    Some("keep"),
                    Some("abc"),
                ])),
            ],
        )
        .unwrap();
        let provider: Arc<dyn TableProvider> =
            Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap());
        provider
    }

    fn fixture_column_types() -> Vec<(String, String)> {
        vec![
            ("ID".into(), "BIGINT".into()),
            ("VAL".into(), "VARIANT".into()),
            ("PLAIN".into(), "VARCHAR".into()),
        ]
    }

    async fn run(sql: &str, policies: ResolvedPolicies) -> Vec<Vec<Option<String>>> {
        let security = SecurityContext {
            role: "ANALYST".into(),
            roles: vec!["ANALYST".into(), "PUBLIC".into()],
            ..Default::default()
        };
        let ctx = build_session(
            security,
            Scope {
                tables: vec![ResolvedTable {
                    name: "D.S.T".into(),
                    provider: fixture_table(),
                    policies,
                    origin: Origin::Managed,
                }],
                views: Vec::new(),
            },
        )
        .await
        .unwrap();
        let batches = ctx.sql(sql).await.unwrap().collect().await.unwrap();
        batches
            .iter()
            .flat_map(|batch| {
                (0..batch.num_rows()).map(|i| {
                    (0..batch.num_columns())
                        .map(|c| {
                            if batch.column(c).is_null(i) {
                                None
                            } else {
                                Some(array_value_to_string(batch.column(c), i).unwrap())
                            }
                        })
                        .collect()
                })
            })
            .collect()
    }

    #[tokio::test]
    async fn row_access_validation_reads_carried_logical_types() {
        let schema = Arc::new(datafusion::arrow::datatypes::Schema::new(vec![
            datafusion::arrow::datatypes::Field::new(
                "ID",
                datafusion::arrow::datatypes::DataType::Int64,
                false,
            ),
            datafusion::arrow::datatypes::Field::new(
                "VAL",
                datafusion::arrow::datatypes::DataType::Utf8,
                true,
            ),
        ]));
        let policies = ResolvedPolicies {
            row_access: Some(RowAccessSpec {
                policy: "RAP".into(),
                body: "val::VARCHAR <> 'abc'".into(),
                args: vec![PolicyArg {
                    name: "val".into(),
                    column: "VAL".into(),
                }],
                visible: false,
            }),
            masks: Vec::new(),
            mapping: Vec::new(),
            column_types: vec![
                ("ID".into(), "BIGINT".into()),
                ("VAL".into(), "VARIANT".into()),
            ],
        };
        let batch = |value: &str| {
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(vec![1])),
                    Arc::new(StringArray::from(vec![value])),
                ],
            )
            .unwrap()
        };
        let err = crate::dml::check_row_access(
            &SecurityContext::default(),
            &policies,
            &[],
            &schema,
            vec![batch("\"abc\"")],
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::PolicyViolation);
        crate::dml::check_row_access(
            &SecurityContext::default(),
            &policies,
            &[],
            &schema,
            vec![batch("\"keep\"")],
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn variant_policy_casts_use_declared_types_and_preserve_varchar() {
        let row_access_var = ResolvedPolicies {
            row_access: Some(RowAccessSpec {
                policy: "RAP".into(),
                body: "val::VARCHAR <> 'abc'".into(),
                args: vec![PolicyArg {
                    name: "val".into(),
                    column: "VAL".into(),
                }],
                visible: false,
            }),
            masks: Vec::new(),
            mapping: Vec::new(),
            column_types: fixture_column_types(),
        };
        assert_eq!(
            run(
                "SELECT \"ID\" FROM \"D\".\"S\".\"T\" ORDER BY \"ID\"",
                row_access_var
            )
            .await,
            vec![vec![Some("3".into())]]
        );

        let row_access_plain = ResolvedPolicies {
            row_access: Some(RowAccessSpec {
                policy: "RAP_PLAIN".into(),
                body: "val::VARCHAR <> 'abc'".into(),
                args: vec![PolicyArg {
                    name: "val".into(),
                    column: "PLAIN".into(),
                }],
                visible: false,
            }),
            masks: Vec::new(),
            mapping: Vec::new(),
            column_types: fixture_column_types(),
        };
        assert_eq!(
            run(
                "SELECT \"ID\" FROM \"D\".\"S\".\"T\" ORDER BY \"ID\"",
                row_access_plain
            )
            .await,
            vec![vec![Some("2".into())], vec![Some("3".into())]]
        );

        let mask_var = ResolvedPolicies {
            row_access: None,
            masks: vec![MaskSpec {
                policy: "MASK_VAR".into(),
                column: "VAL".into(),
                body: "CASE WHEN val::VARCHAR = 'abc' THEN PARSE_JSON('\"masked\"') ELSE val END"
                    .into(),
                args: vec![PolicyArg {
                    name: "val".into(),
                    column: "VAL".into(),
                }],
                visible: false,
            }],
            mapping: Vec::new(),
            column_types: fixture_column_types(),
        };
        assert_eq!(
            run(
                "SELECT \"ID\", \"VAL\" FROM \"D\".\"S\".\"T\" ORDER BY \"ID\"",
                mask_var
            )
            .await,
            vec![
                vec![Some("1".into()), Some("\"masked\"".into())],
                vec![Some("2".into()), Some("null".into())],
                vec![Some("3".into()), Some("\"keep\"".into())],
                vec![Some("4".into()), None],
            ]
        );

        let mask_plain = ResolvedPolicies {
            row_access: None,
            masks: vec![MaskSpec {
                policy: "MASK_PLAIN".into(),
                column: "PLAIN".into(),
                body: "CASE WHEN val::VARCHAR = 'null' THEN '***' ELSE val END".into(),
                args: vec![PolicyArg {
                    name: "val".into(),
                    column: "PLAIN".into(),
                }],
                visible: false,
            }],
            mapping: Vec::new(),
            column_types: fixture_column_types(),
        };
        assert_eq!(
            run(
                "SELECT \"ID\", \"PLAIN\" FROM \"D\".\"S\".\"T\" ORDER BY \"ID\"",
                mask_plain
            )
            .await,
            vec![
                vec![Some("1".into()), Some("abc".into())],
                vec![Some("2".into()), Some("***".into())],
                vec![Some("3".into()), Some("keep".into())],
                vec![Some("4".into()), Some("abc".into())],
            ]
        );
    }

    #[tokio::test]
    async fn vector_cast_row_access_policy_filters_with_cosine_similarity() {
        let policies = ResolvedPolicies {
            row_access: Some(RowAccessSpec {
                policy: "RAP_VECTOR".into(),
                body: "VECTOR_COSINE_SIMILARITY('[1,0]'::VECTOR(FLOAT,2), CAST('[1,0]' AS VECTOR(FLOAT,2))) = 1.0 AND id <= 2".into(),
                args: vec![PolicyArg {
                    name: "id".into(),
                    column: "ID".into(),
                }],
                visible: false,
            }),
            masks: Vec::new(),
            mapping: Vec::new(),
            column_types: fixture_column_types(),
        };
        assert_eq!(
            run(
                "SELECT \"ID\" FROM \"D\".\"S\".\"T\" ORDER BY \"ID\"",
                policies
            )
            .await,
            vec![vec![Some("1".into())], vec![Some("2".into())]]
        );
    }

    #[tokio::test]
    async fn vector_cast_mask_policy_uses_cast_and_double_colon() {
        let policies = ResolvedPolicies {
            row_access: None,
            masks: vec![MaskSpec {
                policy: "MASK_VECTOR".into(),
                column: "PLAIN".into(),
                body: "CASE WHEN VECTOR_INNER_PRODUCT(CAST('[1,0]' AS VECTOR(FLOAT,2)), '[1,0]'::VECTOR(FLOAT,2)) = 1.0 AND val = 'null' THEN '***' ELSE val END".into(),
                args: vec![PolicyArg {
                    name: "val".into(),
                    column: "PLAIN".into(),
                }],
                visible: false,
            }],
            mapping: Vec::new(),
            column_types: fixture_column_types(),
        };
        assert_eq!(
            run(
                "SELECT \"ID\", \"PLAIN\" FROM \"D\".\"S\".\"T\" ORDER BY \"ID\"",
                policies
            )
            .await,
            vec![
                vec![Some("1".into()), Some("abc".into())],
                vec![Some("2".into()), Some("***".into())],
                vec![Some("3".into()), Some("keep".into())],
                vec![Some("4".into()), Some("abc".into())],
            ]
        );
    }

    async fn field_id_rows(ctx: &SessionContext, sql: &str) -> Vec<Vec<Option<String>>> {
        let batches = ctx.sql(sql).await.unwrap().collect().await.unwrap();
        batches
            .iter()
            .flat_map(|batch| {
                (0..batch.num_rows()).map(|i| {
                    (0..batch.num_columns())
                        .map(|c| {
                            if batch.column(c).is_null(i) {
                                None
                            } else {
                                Some(array_value_to_string(batch.column(c), i).unwrap())
                            }
                        })
                        .collect()
                })
            })
            .collect()
    }

    fn field_id_table() -> Arc<dyn TableProvider> {
        let schema = Arc::new(datafusion::arrow::datatypes::Schema::new(vec![
            datafusion::arrow::datatypes::Field::new(
                "ID",
                datafusion::arrow::datatypes::DataType::Int64,
                true,
            )
            .with_metadata(std::collections::HashMap::from([(
                "PARQUET:field_id".to_string(),
                "1".to_string(),
            )])),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![3, 7, 11]))],
        )
        .unwrap();
        Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap())
    }

    async fn masked_field_id_ctx(
        role: &str,
        visible: bool,
        body: &str,
        tracked: bool,
    ) -> SessionContext {
        let security = SecurityContext {
            role: role.into(),
            roles: vec![role.into(), "PUBLIC".into()],
            ..Default::default()
        };
        let scope = Scope {
            tables: vec![ResolvedTable {
                name: "D.S.T".into(),
                provider: field_id_table(),
                policies: ResolvedPolicies {
                    row_access: None,
                    masks: vec![MaskSpec {
                        policy: "MP".into(),
                        column: "ID".into(),
                        body: body.into(),
                        args: vec![PolicyArg {
                            name: "id".into(),
                            column: "ID".into(),
                        }],
                        visible,
                    }],
                    mapping: Vec::new(),
                    column_types: vec![("ID".into(), "BIGINT".into())],
                },
                origin: Origin::Managed,
            }],
            views: Vec::new(),
        };
        if tracked {
            build_session_mode(security, scope, true, true, true)
                .await
                .unwrap()
        } else {
            build_session(security, scope).await.unwrap()
        }
    }

    #[tokio::test]
    async fn masked_field_id_column_aggregates_keep_original_and_replacement_values() {
        let body = "CASE WHEN CURRENT_ROLE()='ANALYST' THEN id ELSE 0 END";
        for tracked in [true, false] {
            for (role, visible, expected_projection, expected_aggregates) in [
                (
                    "ANALYST",
                    true,
                    vec![
                        vec![Some("3".into())],
                        vec![Some("7".into())],
                        vec![Some("11".into())],
                    ],
                    vec![vec![Some("11".into()), Some("3".into()), Some("21".into())]],
                ),
                (
                    "OTHER",
                    false,
                    vec![
                        vec![Some("0".into())],
                        vec![Some("0".into())],
                        vec![Some("0".into())],
                    ],
                    vec![vec![Some("0".into()), Some("0".into()), Some("0".into())]],
                ),
            ] {
                let ctx = masked_field_id_ctx(role, visible, body, tracked).await;
                let batches = ctx
                    .sql("SELECT \"ID\" FROM \"D\".\"S\".\"T\" ORDER BY \"ID\"")
                    .await
                    .unwrap()
                    .collect()
                    .await
                    .unwrap();
                let field = batches[0].schema().field(0).clone();
                assert_eq!(
                    field.data_type(),
                    &datafusion::arrow::datatypes::DataType::Int64
                );
                assert_eq!(
                    field.metadata().get("PARQUET:field_id").map(String::as_str),
                    Some("1"),
                    "masked column keeps its original physical identifier"
                );
                assert_eq!(
                    field_id_rows(&ctx, "SELECT \"ID\" FROM \"D\".\"S\".\"T\" ORDER BY \"ID\"")
                        .await,
                    expected_projection
                );
                assert_eq!(
                    field_id_rows(
                        &ctx,
                        "SELECT MAX(\"ID\"), MIN(\"ID\"), SUM(\"ID\") FROM \"D\".\"S\".\"T\""
                    )
                    .await,
                    expected_aggregates
                );
                let scalar_expected = expected_aggregates[0][0].clone();
                assert_eq!(
                    field_id_rows(&ctx, "SELECT (SELECT MAX(\"ID\") FROM \"D\".\"S\".\"T\")").await,
                    vec![vec![scalar_expected]]
                );
            }
        }
    }

    #[tokio::test]
    async fn masked_field_id_column_aggregates_row_dependent_expression() {
        for tracked in [true, false] {
            let ctx = masked_field_id_ctx(
                "ANALYST",
                false,
                "CASE WHEN id > 5 THEN id ELSE 0 END",
                tracked,
            )
            .await;
            assert_eq!(
                field_id_rows(
                    &ctx,
                    "SELECT MAX(\"ID\"), MIN(\"ID\"), SUM(\"ID\") FROM \"D\".\"S\".\"T\""
                )
                .await,
                vec![vec![Some("11".into()), Some("0".into()), Some("18".into())]]
            );
        }
    }

    #[tokio::test]
    async fn masked_field_id_keeps_original_identifier_when_value_comes_from_another_column() {
        let schema = Arc::new(datafusion::arrow::datatypes::Schema::new(vec![
            datafusion::arrow::datatypes::Field::new(
                "ID",
                datafusion::arrow::datatypes::DataType::Int64,
                true,
            )
            .with_metadata(std::collections::HashMap::from([(
                "PARQUET:field_id".to_string(),
                "1".to_string(),
            )])),
            datafusion::arrow::datatypes::Field::new(
                "OTHER",
                datafusion::arrow::datatypes::DataType::Int64,
                true,
            )
            .with_metadata(std::collections::HashMap::from([(
                "PARQUET:field_id".to_string(),
                "2".to_string(),
            )])),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![3, 7, 11])),
                Arc::new(Int64Array::from(vec![4, 8, 12])),
            ],
        )
        .unwrap();
        let provider: Arc<dyn TableProvider> =
            Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap());
        let policies = ResolvedPolicies {
            row_access: None,
            masks: vec![MaskSpec {
                policy: "MP".into(),
                column: "ID".into(),
                body: "other".into(),
                args: vec![
                    PolicyArg {
                        name: "id".into(),
                        column: "ID".into(),
                    },
                    PolicyArg {
                        name: "other".into(),
                        column: "OTHER".into(),
                    },
                ],
                visible: false,
            }],
            mapping: Vec::new(),
            column_types: vec![
                ("ID".into(), "BIGINT".into()),
                ("OTHER".into(), "BIGINT".into()),
            ],
        };
        let security = SecurityContext {
            role: "ANALYST".into(),
            roles: vec!["ANALYST".into(), "PUBLIC".into()],
            ..Default::default()
        };
        let ctx = build_session_mode(
            security,
            Scope {
                tables: vec![ResolvedTable {
                    name: "D.S.T".into(),
                    provider,
                    policies,
                    origin: Origin::Managed,
                }],
                views: Vec::new(),
            },
            true,
            true,
            true,
        )
        .await
        .unwrap();
        let batches = ctx
            .sql("SELECT \"ID\" FROM \"D\".\"S\".\"T\" ORDER BY \"ID\"")
            .await
            .unwrap()
            .collect()
            .await
            .unwrap();
        assert_eq!(
            batches[0]
                .schema()
                .field(0)
                .metadata()
                .get("PARQUET:field_id")
                .map(String::as_str),
            Some("1")
        );
        assert_eq!(
            field_id_rows(
                &ctx,
                "SELECT MAX(\"ID\"), MIN(\"ID\"), SUM(\"ID\") FROM \"D\".\"S\".\"T\""
            )
            .await,
            vec![vec![Some("12".into()), Some("4".into()), Some("24".into())]]
        );
    }

    #[tokio::test]
    async fn policy_expressions_reject_direct_internal_vector_function_calls() {
        let cases = [
            ResolvedPolicies {
                row_access: Some(RowAccessSpec {
                    policy: "RAP_INTERNAL".into(),
                    body: "__lh_vector_cast(pl, 2) IS NOT NULL".into(),
                    args: vec![PolicyArg {
                        name: "pl".into(),
                        column: "PLAIN".into(),
                    }],
                    visible: true,
                }),
                masks: Vec::new(),
                mapping: Vec::new(),
                column_types: fixture_column_types(),
            },
            ResolvedPolicies {
                row_access: None,
                masks: vec![MaskSpec {
                    policy: "MASK_INTERNAL".into(),
                    column: "PLAIN".into(),
                    body: "\"__LH_VECTOR_CAST\"(val, 2) IS NOT NULL".into(),
                    args: vec![PolicyArg {
                        name: "val".into(),
                        column: "PLAIN".into(),
                    }],
                    visible: true,
                }],
                mapping: Vec::new(),
                column_types: fixture_column_types(),
            },
        ];
        for policies in cases {
            let err = build_session(
                SecurityContext {
                    role: "ANALYST".into(),
                    roles: vec!["ANALYST".into(), "PUBLIC".into()],
                    ..Default::default()
                },
                Scope {
                    tables: vec![ResolvedTable {
                        name: "D.S.T".into(),
                        provider: fixture_table(),
                        policies,
                        origin: Origin::Managed,
                    }],
                    views: Vec::new(),
                },
            )
            .await
            .err()
            .expect("direct internal VECTOR call should be rejected");
            assert_eq!(err.code, ErrorCode::SyntaxError);
            assert!(
                err.message
                    .contains("Internal VECTOR function cannot be called directly."),
                "{err}"
            );
        }
    }
}
