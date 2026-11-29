//! ネイティブ版のエンジン（段階0の計画03）。
//!
//! エンジンは論理名と物理名の対応を持たない（正本は制御プレーン。仕様書 §3.2）。文ごとに、
//! 制御プレーンから「論理名 → 物理名（と、固定する版）」の束縛を受け取り、その版を固定して実行する。

use std::collections::HashMap;
use std::sync::Arc;

use datafusion::arrow::array::{ArrayRef, Int64Array, RecordBatch, new_null_array};
use datafusion::arrow::compute::{CastOptions, cast_with_options};
use datafusion::arrow::datatypes::{DataType, Field, Schema as ArrowSchema, SchemaRef};
use datafusion::catalog::{
    CatalogProvider, MemoryCatalogProvider, MemorySchemaProvider, SchemaProvider,
};
use datafusion::execution::SessionStateBuilder;
use datafusion::optimizer::Analyzer;
use datafusion::optimizer::analyzer::type_coercion::TypeCoercion;
use datafusion::prelude::{SessionConfig, SessionContext};
use datafusion::sql::parser::{DFParser, Statement as DFStatement};
use datafusion::sql::sqlparser::ast::{Insert, ObjectNamePart, Statement, TableObject};
use datafusion::sql::sqlparser::dialect::SnowflakeDialect;
use iceberg::arrow::schema_to_arrow_schema;
use iceberg::spec::{DataFileFormat, NestedField, Schema};
use iceberg::table::Table;
use iceberg::transaction::{ApplyTransactionAction, Transaction};
use iceberg::writer::base_writer::data_file_writer::DataFileWriterBuilder;
use iceberg::writer::file_writer::ParquetWriterBuilder;
use iceberg::writer::file_writer::location_generator::{
    DefaultFileNameGenerator, DefaultLocationGenerator,
};
use iceberg::writer::file_writer::rolling_writer::RollingFileWriterBuilder;
use iceberg::writer::{IcebergWriter, IcebergWriterBuilder};
use iceberg::{Catalog, CatalogBuilder, NamespaceIdent, TableCreation, TableIdent};
use iceberg_catalog_rest::{RestCatalog, RestCatalogBuilder};
use iceberg_storage_opendal::OpenDalStorageFactory;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::barrier::ShirokumaQueryPlanner;
use crate::context::SecurityContext;
use crate::error::{EngineError, ErrorCode, Result};
use crate::numeric::NumericRules;
use crate::physical::Evidence;
use crate::pinned::{PinnedTable, PinnedVersion};
use crate::policy::{
    MaskSpec, ResolvedPolicies, ResolvedTable, ResolvedView, RowAccessSpec, Scope, build_session,
};
use crate::rest::{CommitResponse, RawRest};
use crate::types::iceberg_type;

/// 接続先の設定。カタログとS3の接続先は設定で切り替える（R2 Data CatalogとR2にも同じ形で向ける）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EngineConfig {
    /// Iceberg RESTカタログのURI（例: `http://localhost:8181/catalog`）。
    pub catalog_uri: String,
    pub warehouse: String,
    pub s3_endpoint: Option<String>,
    pub s3_region: String,
    pub s3_access_key_id: Option<String>,
    pub s3_secret_access_key: Option<String>,
    pub s3_path_style: bool,
}

impl EngineConfig {
    /// 環境変数から読む（`SHIROKUMA_CATALOG_URI` など）。資格情報はリポジトリに置かない。
    pub fn from_env() -> Result<EngineConfig> {
        let get = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        Ok(EngineConfig {
            catalog_uri: get("SHIROKUMA_CATALOG_URI")
                .ok_or_else(|| EngineError::internal("SHIROKUMA_CATALOG_URI is not set"))?,
            warehouse: get("SHIROKUMA_WAREHOUSE").unwrap_or_else(|| "shirokuma".into()),
            s3_endpoint: get("SHIROKUMA_S3_ENDPOINT"),
            s3_region: get("SHIROKUMA_S3_REGION").unwrap_or_else(|| "us-east-1".into()),
            s3_access_key_id: get("SHIROKUMA_S3_ACCESS_KEY_ID"),
            s3_secret_access_key: get("SHIROKUMA_S3_SECRET_ACCESS_KEY"),
            s3_path_style: get("SHIROKUMA_S3_PATH_STYLE").is_none_or(|v| v != "false"),
        })
    }
}

/// 作るテーブルの列。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ColumnSpec {
    pub name: String,
    /// 論理型（仕様書 §10.1）。
    pub logical_type: String,
    #[serde(default = "default_true")]
    pub nullable: bool,
}

fn default_true() -> bool {
    true
}

/// 文が参照するテーブルの束縛。`snapshot_id`・`schema_id` を省くと、文の開始時の現在の版で固定する。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Binding {
    /// SQL の中の名前（`DB.SCHEMA.TABLE`、`SCHEMA.TABLE`、`TABLE`）。識別子の正規化は計画11で入れる。
    pub name: String,
    pub namespace: String,
    pub table: String,
    #[serde(default)]
    pub snapshot_id: Option<i64>,
    #[serde(default)]
    pub schema_id: Option<i32>,
    /// この表に掛かるポリシー（計画04）。
    #[serde(default)]
    pub policies: Option<BindingPolicies>,
}

impl Binding {
    /// ポリシーのない表の束縛。
    pub fn table(
        name: impl Into<String>,
        namespace: impl Into<String>,
        table: impl Into<String>,
    ) -> Binding {
        Binding {
            name: name.into(),
            namespace: namespace.into(),
            table: table.into(),
            snapshot_id: None,
            schema_id: None,
            policies: None,
        }
    }
}

/// 表に掛かるポリシーと、本体が参照するマッピングテーブルの束縛（制御プレーンが決める）。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BindingPolicies {
    #[serde(default)]
    pub row_access: Option<RowAccessSpec>,
    #[serde(default)]
    pub masks: Vec<MaskSpec>,
    #[serde(default)]
    pub mapping: Vec<Binding>,
}

/// ビューの束縛。`bindings`・`views` はビューの所有者向けに解決したもの（definer）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ViewBinding {
    pub name: String,
    pub sql: String,
    #[serde(default)]
    pub secure: bool,
    /// 実行者がビューの所有者か。
    #[serde(default)]
    pub visible: bool,
    #[serde(default)]
    pub bindings: Vec<Binding>,
    #[serde(default)]
    pub views: Vec<ViewBinding>,
    #[serde(default)]
    pub row_access: Option<RowAccessSpec>,
    /// ビューの行アクセスポリシーの本体が参照するマッピングテーブル。
    #[serde(default)]
    pub row_access_mapping: Vec<Binding>,
}

/// 文が参照する表・ビューと、実行者の文脈。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StatementScope {
    #[serde(default)]
    pub bindings: Vec<Binding>,
    #[serde(default)]
    pub views: Vec<ViewBinding>,
    #[serde(default)]
    pub security: SecurityContext,
}

/// 文の結果。
#[derive(Debug, Clone)]
pub struct StatementResult {
    pub schema: SchemaRef,
    pub batches: Vec<RecordBatch>,
    /// 束縛ごとに固定した版。
    pub pinned: Vec<(String, PinnedVersion)>,
    /// 書き込みでコミットしたスナップショット。
    pub committed_snapshot: Option<i64>,
}

pub struct Engine {
    catalog: Arc<RestCatalog>,
    rest: RawRest,
}

impl Engine {
    pub async fn connect(cfg: &EngineConfig) -> Result<Engine> {
        let mut props = HashMap::from([
            ("uri".to_string(), cfg.catalog_uri.clone()),
            ("warehouse".to_string(), cfg.warehouse.clone()),
            ("s3.region".to_string(), cfg.s3_region.clone()),
            (
                "s3.path-style-access".to_string(),
                cfg.s3_path_style.to_string(),
            ),
        ]);
        if let Some(e) = &cfg.s3_endpoint {
            props.insert("s3.endpoint".into(), e.clone());
        }
        if let Some(k) = &cfg.s3_access_key_id {
            props.insert("s3.access-key-id".into(), k.clone());
        }
        if let Some(s) = &cfg.s3_secret_access_key {
            props.insert("s3.secret-access-key".into(), s.clone());
        }
        let catalog = RestCatalogBuilder::default()
            .with_storage_factory(Arc::new(OpenDalStorageFactory::S3 {
                customized_credential_load: None,
            }))
            .load("shirokuma", props)
            .await?;
        let rest = RawRest::connect(&cfg.catalog_uri, &cfg.warehouse).await?;
        Ok(Engine {
            catalog: Arc::new(catalog),
            rest,
        })
    }

    /// カタログが広告する冪等キーの有効期間（`/v1/config` の `idempotency-key-lifetime`）。
    pub fn idempotency_key_lifetime(&self) -> Option<&str> {
        self.rest.config().idempotency_key_lifetime.as_deref()
    }

    pub fn rest(&self) -> &RawRest {
        &self.rest
    }

    fn ident(namespace: &str, table: &str) -> TableIdent {
        TableIdent::new(
            NamespaceIdent::new(namespace.to_string()),
            table.to_string(),
        )
    }

    /// 空のテーブルを作る。作成の要求のテーブルのプロパティに証跡を含める（仕様書 §3.6.3）。
    /// namespace がなければ作る。
    pub async fn create_table(
        &self,
        namespace: &str,
        table: &str,
        columns: &[ColumnSpec],
        evidence: Evidence,
    ) -> Result<PinnedVersion> {
        let ns = NamespaceIdent::new(namespace.to_string());
        if !self.catalog.namespace_exists(&ns).await? {
            match self.catalog.create_namespace(&ns, HashMap::new()).await {
                Ok(_) => {}
                Err(e) if e.kind() == iceberg::ErrorKind::NamespaceAlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        let mut fields = Vec::with_capacity(columns.len());
        for (i, c) in columns.iter().enumerate() {
            let ty = iceberg_type(&c.logical_type)?;
            let id = i as i32 + 1;
            fields.push(Arc::new(if c.nullable {
                NestedField::optional(id, &c.name, ty)
            } else {
                NestedField::required(id, &c.name, ty)
            }));
        }
        let schema = Schema::builder().with_fields(fields).build()?;
        let creation = TableCreation::builder()
            .name(table.to_string())
            .schema(schema)
            .properties(HashMap::from([(evidence.key(), "create".to_string())]))
            .build();
        let created = self.catalog.create_table(&ns, creation).await?;
        Ok(PinnedTable::pin(created, None, None)?.version())
    }

    /// 作成の応答を失った場合に、物理名と証跡でテーブルを探す（仕様書 §3.6.3、§3.6.4）。
    /// 物理名のテーブルがあり、そのプロパティに証跡があれば、そのテーブルの版を返す。
    pub async fn find_created(
        &self,
        namespace: &str,
        table: &str,
        evidence: Evidence,
    ) -> Result<Option<PinnedVersion>> {
        match self
            .catalog
            .load_table(&Self::ident(namespace, table))
            .await
        {
            Ok(t) if t.metadata().properties().contains_key(&evidence.key()) => {
                Ok(Some(PinnedTable::pin(t, None, None)?.version()))
            }
            Ok(_) => Ok(None),
            Err(e) if e.kind() == iceberg::ErrorKind::TableNotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub async fn load(&self, namespace: &str, table: &str) -> Result<Table> {
        Ok(self
            .catalog
            .load_table(&Self::ident(namespace, table))
            .await?)
    }

    /// 束縛を固定する（文の開始時に1回だけ読む）。
    pub async fn pin(&self, binding: &Binding) -> Result<PinnedTable> {
        let table = self.load(&binding.namespace, &binding.table).await?;
        PinnedTable::pin(table, binding.snapshot_id, binding.schema_id)
    }

    /// 現在の版。
    pub async fn current_version(&self, namespace: &str, table: &str) -> Result<PinnedVersion> {
        Ok(PinnedTable::pin(self.load(namespace, table).await?, None, None)?.version())
    }

    /// 文を実行する（ポリシーのない表だけ、既定の実行者の文脈）。
    pub async fn execute(
        &self,
        sql: &str,
        bindings: &[Binding],
        evidence: Option<Evidence>,
    ) -> Result<StatementResult> {
        let scope = StatementScope {
            bindings: bindings.to_vec(),
            ..Default::default()
        };
        self.execute_scoped(sql, &scope, evidence).await
    }

    /// 文を実行する。束縛（ポリシーのマッピングテーブルとビューの中の束縛を含む）はすべて文の開始時に固定し、
    /// 実行中に取り直さない。保護する表はポリシーで包み、ビューは所有者の文脈で計画する（計画04）。
    pub async fn execute_scoped(
        &self,
        sql: &str,
        scope: &StatementScope,
        evidence: Option<Evidence>,
    ) -> Result<StatementResult> {
        let mut pinned = Vec::with_capacity(scope.bindings.len());
        let mut tables = Vec::with_capacity(scope.bindings.len());
        let mut protected = Vec::new();
        // 固定したすべての依存先の版（ビューの中の表とマッピングテーブルを含む）。制御プレーンの照合に使う。
        let report: VersionReport = std::sync::Mutex::new(Vec::new());
        for b in &scope.bindings {
            let t = self.pin(b).await?;
            if b.policies.as_ref().is_some_and(|p| p.row_access.is_some()) {
                protected.push(b.name.clone());
            }
            push_version(&report, b.name.clone(), t.version());
            tables.push(self.resolve_table(b, Arc::new(t.clone()), &report).await?);
            pinned.push((b.name.clone(), t));
        }
        let mut views = Vec::with_capacity(scope.views.len());
        for v in &scope.views {
            views.push(self.resolve_view(v, v.name.clone(), &report).await?);
        }
        let ctx = build_session(scope.security.clone(), Scope { tables, views }).await?;
        let versions = report.into_inner().unwrap_or_default();
        execute_on(
            &ctx,
            sql,
            &pinned,
            &protected,
            versions,
            evidence,
            self.catalog.as_ref(),
        )
        .await
    }

    fn resolve_table<'a>(
        &'a self,
        b: &'a Binding,
        provider: Arc<dyn datafusion::catalog::TableProvider>,
        report: &'a VersionReport,
    ) -> futures::future::BoxFuture<'a, Result<ResolvedTable>> {
        Box::pin(async move {
            let policies = match &b.policies {
                None => ResolvedPolicies::none(),
                Some(p) => {
                    let mut mapping = Vec::with_capacity(p.mapping.len());
                    for m in &p.mapping {
                        let t = self.pin(m).await?;
                        push_version(
                            report,
                            format!("{} policy mapping {}", b.name, m.name),
                            t.version(),
                        );
                        mapping.push(self.resolve_table(m, Arc::new(t), report).await?);
                    }
                    ResolvedPolicies {
                        row_access: p.row_access.clone(),
                        masks: p.masks.clone(),
                        mapping,
                    }
                }
            };
            Ok(ResolvedTable {
                name: b.name.clone(),
                provider,
                policies,
            })
        })
    }

    /// `path` はビューの入れ子をたどった名前（版の報告に使う）。
    fn resolve_view<'a>(
        &'a self,
        v: &'a ViewBinding,
        path: String,
        report: &'a VersionReport,
    ) -> futures::future::BoxFuture<'a, Result<ResolvedView>> {
        Box::pin(async move {
            let mut tables = Vec::with_capacity(v.bindings.len());
            for b in &v.bindings {
                let t = self.pin(b).await?;
                push_version(report, format!("{path} > {}", b.name), t.version());
                tables.push(self.resolve_table(b, Arc::new(t), report).await?);
            }
            let mut views = Vec::with_capacity(v.views.len());
            for inner in &v.views {
                views.push(
                    self.resolve_view(inner, format!("{path} > {}", inner.name), report)
                        .await?,
                );
            }
            let row_access = match &v.row_access {
                None => None,
                Some(spec) => {
                    let mut mapping = Vec::with_capacity(v.row_access_mapping.len());
                    for m in &v.row_access_mapping {
                        let t = self.pin(m).await?;
                        push_version(
                            report,
                            format!("{path} policy mapping {}", m.name),
                            t.version(),
                        );
                        mapping.push(self.resolve_table(m, Arc::new(t), report).await?);
                    }
                    Some((spec.clone(), mapping))
                }
            };
            Ok(ResolvedView {
                name: v.name.clone(),
                sql: v.sql.clone(),
                secure: v.secure,
                visible: v.visible,
                tables,
                views,
                row_access,
            })
        })
    }

    /// 固定済みのテーブルで文を実行する（固定の時点と実行の時点を分けて確かめるため）。
    pub async fn execute_with(
        &self,
        sql: &str,
        pinned: &[(String, PinnedTable)],
        evidence: Option<Evidence>,
    ) -> Result<StatementResult> {
        let ctx = session(pinned)?;
        let versions = pinned
            .iter()
            .map(|(n, t)| (n.clone(), t.version()))
            .collect();
        execute_on(
            &ctx,
            sql,
            pinned,
            &[],
            versions,
            evidence,
            self.catalog.as_ref(),
        )
        .await
    }

    /// データを書かずに列を改名する（メタデータだけのコミット）。同じコミットで証跡のプロパティを書き、
    /// `Idempotency-Key` を付ける。期待するschema IDと違えば `CATALOG_VERSION_CHANGED`。
    pub async fn rename_column(
        &self,
        namespace: &str,
        table: &str,
        from: &str,
        to: &str,
        expected_schema_id: i32,
        evidence: Evidence,
    ) -> Result<(CommitResponse, PinnedVersion)> {
        let current = self.load(namespace, table).await?;
        let metadata = current.metadata();
        // 応答を失った改名の再試行: 同じ操作・子要求の証跡がすでにあれば、完了した操作として扱う
        // （確定した版は証跡から決める。仕様書 §3.6.3）。
        if let Some(recorded) = metadata.properties().get(&evidence.key()) {
            // 証跡に記録した、この操作のコミットの版を返す（後のコミットの版ではない）。
            let version = parse_rename_evidence(recorded, metadata.uuid().to_string())?;
            let replay = CommitResponse {
                status: 200,
                body: json!({ "completed-by-evidence": evidence.key() }),
            };
            return Ok((replay, version));
        }
        let schema = metadata.current_schema();
        if !schema.as_struct().fields().iter().any(|f| f.name == from) {
            return Err(EngineError::new(
                ErrorCode::ObjectNotFound,
                format!("column {from} does not exist"),
            ));
        }
        let new_id = metadata
            .schemas_iter()
            .map(|s| s.schema_id())
            .max()
            .unwrap_or(0)
            + 1;
        let fields: Vec<_> = schema
            .as_struct()
            .fields()
            .iter()
            .map(|f| {
                if f.name == from {
                    let mut g = (**f).clone();
                    g.name = to.to_string();
                    Arc::new(g)
                } else {
                    Arc::clone(f)
                }
            })
            .collect();
        let new_schema = Schema::builder()
            .with_schema_id(new_id)
            .with_fields(fields)
            .with_identifier_field_ids(schema.identifier_field_ids())
            .build()?;
        // 改名の版（テーブルUUID、スナップショット、新しいschema ID）をコミットの前に決め、証跡に記録する。
        // スナップショットも要件にするので、このコミットの直前の状態は読み込んだメタデータと同じになる。
        let snapshot = metadata.current_snapshot_id();
        let version = PinnedVersion {
            table_uuid: metadata.uuid().to_string(),
            snapshot_id: snapshot,
            schema_id: new_id,
        };
        let requirements = json!([
            { "type": "assert-table-uuid", "uuid": metadata.uuid().to_string() },
            { "type": "assert-current-schema-id", "current-schema-id": expected_schema_id },
            { "type": "assert-ref-snapshot-id", "ref": "main", "snapshot-id": snapshot },
        ]);
        let updates = json!([
            { "action": "add-schema", "schema": serde_json::to_value(&new_schema)? },
            { "action": "set-current-schema", "schema-id": -1 },
            { "action": "set-properties", "updates": { evidence.key(): rename_evidence(&version) } },
        ]);
        let key = evidence.idempotency_key();
        let resp = self
            .rest
            .commit(namespace, table, requirements, updates, Some(&key))
            .await?;
        match resp.status {
            200..=299 => {}
            409 => {
                return Err(EngineError::new(
                    ErrorCode::CatalogVersionChanged,
                    format!(
                        "schema changed before the rename was committed: {}",
                        resp.body
                    ),
                ));
            }
            s => {
                return Err(EngineError::internal(format!(
                    "rename commit failed ({s}): {}",
                    resp.body
                )));
            }
        }
        // カタログがschema IDを付け替えていないことを、このコミットの応答で確かめる。
        let committed = resp
            .body
            .get("metadata")
            .and_then(|m| m.get("current-schema-id"))
            .and_then(|v| v.as_i64());
        if committed != Some(i64::from(new_id)) {
            return Err(EngineError::internal(format!(
                "the catalog assigned schema {committed:?} instead of {new_id}"
            )));
        }
        Ok((resp, version))
    }

    /// 同じ要求を同じ冪等キーでもう一度送る（再送で返る応答の種類を採る。計画03・05b）。
    pub async fn resend_commit(
        &self,
        namespace: &str,
        table: &str,
        requirements: serde_json::Value,
        updates: serde_json::Value,
        key: &str,
    ) -> Result<CommitResponse> {
        self.rest
            .commit(namespace, table, requirements, updates, Some(key))
            .await
    }
}

/// 列の改名の証跡の値。この操作のコミットの版を記録する。
fn rename_evidence(v: &PinnedVersion) -> String {
    match v.snapshot_id {
        Some(s) => format!("rename-column schema-id={} snapshot-id={s}", v.schema_id),
        None => format!("rename-column schema-id={} snapshot-id=none", v.schema_id),
    }
}

fn parse_rename_evidence(value: &str, table_uuid: String) -> Result<PinnedVersion> {
    let bad = || EngineError::internal(format!("unexpected rename evidence: {value}"));
    let mut schema_id = None;
    let mut snapshot_id = None;
    for part in value.split_whitespace().skip(1) {
        match part.split_once('=') {
            Some(("schema-id", v)) => schema_id = Some(v.parse::<i32>().map_err(|_| bad())?),
            Some(("snapshot-id", "none")) => snapshot_id = Some(None),
            Some(("snapshot-id", v)) => {
                snapshot_id = Some(Some(v.parse::<i64>().map_err(|_| bad())?))
            }
            _ => return Err(bad()),
        }
    }
    Ok(PinnedVersion {
        table_uuid,
        snapshot_id: snapshot_id.ok_or_else(bad)?,
        schema_id: schema_id.ok_or_else(bad)?,
    })
}

/// 固定したテーブルを登録したDataFusionのセッション。Snowflakeの方言で読み、§10.2の規則を入れる。
pub fn session(pinned: &[(String, PinnedTable)]) -> Result<SessionContext> {
    let ctx = base_session(&SecurityContext::default());
    for (name, table) in pinned {
        register_provider(&ctx, name, Arc::new(table.clone()))?;
    }
    Ok(ctx)
}

/// 表を登録していないセッション。Snowflakeの方言、§10.2の規則、barrierの物理プランナー、コンテキスト関数。
pub fn base_session(security: &SecurityContext) -> SessionContext {
    let mut config = SessionConfig::new()
        .with_information_schema(false)
        .with_create_default_catalog_and_schema(true);
    let opts = config.options_mut();
    opts.sql_parser.dialect = datafusion::config::Dialect::Snowflake;
    // 識別子の正規化（引用符なしは大文字。仕様書 §3.4）は計画11の crates/sql で入れる。ここでは書いたまま扱う。
    opts.sql_parser.enable_ident_normalization = false;
    // 数値演算の規則は、DataFusionの型の強制（AVG の引数を浮動小数点にするなど）より前に置く。
    let mut rules = Analyzer::new().rules;
    let at = rules
        .iter()
        .position(|r| r.name() == datafusion::optimizer::AnalyzerRule::name(&TypeCoercion::new()))
        .unwrap_or(rules.len());
    rules.insert(at, Arc::new(NumericRules));
    let state = SessionStateBuilder::new()
        .with_config(config)
        .with_default_features()
        .with_analyzer_rules(rules)
        .with_query_planner(Arc::new(ShirokumaQueryPlanner))
        .build();
    let ctx = SessionContext::new_with_state(state);
    crate::context::register(&ctx, security);
    ctx
}

/// `DB.SCHEMA.TABLE` などの名前でプロバイダを登録する。
pub fn register_provider(
    ctx: &SessionContext,
    name: &str,
    provider: Arc<dyn datafusion::catalog::TableProvider>,
) -> Result<()> {
    let parts: Vec<&str> = name.split('.').collect();
    let (catalog, schema, table) = match parts.as_slice() {
        [t] => ("datafusion", "public", *t),
        [s, t] => ("datafusion", *s, *t),
        [c, s, t] => (*c, *s, *t),
        _ => return Err(EngineError::syntax(format!("invalid binding name {name}"))),
    };
    let cat = match ctx.catalog(catalog) {
        Some(c) => c,
        None => {
            let c: Arc<dyn CatalogProvider> = Arc::new(MemoryCatalogProvider::new());
            ctx.register_catalog(catalog, Arc::clone(&c));
            c
        }
    };
    let sch = match cat.schema(schema) {
        Some(s) => s,
        None => {
            let s: Arc<dyn SchemaProvider> = Arc::new(MemorySchemaProvider::new());
            cat.register_schema(schema, Arc::clone(&s))?;
            s
        }
    };
    sch.register_table(table.to_string(), provider)?;
    Ok(())
}

type VersionReport = std::sync::Mutex<Vec<(String, PinnedVersion)>>;

fn push_version(report: &VersionReport, name: String, version: PinnedVersion) {
    if let Ok(mut r) = report.lock() {
        r.push((name, version));
    }
}

/// 用意したセッションで文を実行する。`pinned` は束縛の生の表（書き込みの対象）、`protected` は
/// 行アクセスポリシーのある表の名前、`versions` は固定したすべての依存先の版。
async fn execute_on(
    ctx: &SessionContext,
    sql: &str,
    pinned: &[(String, PinnedTable)],
    protected: &[String],
    versions: Vec<(String, PinnedVersion)>,
    evidence: Option<Evidence>,
    catalog: &dyn Catalog,
) -> Result<StatementResult> {
    let mut statements = DFParser::parse_sql_with_dialect(sql, &SnowflakeDialect {})?;
    if statements.len() != 1 {
        return Err(EngineError::syntax("exactly one statement is expected"));
    }
    match statements.pop_front() {
        Some(DFStatement::Statement(stmt)) => match *stmt {
            Statement::Insert(insert) => {
                let evidence = evidence
                    .ok_or_else(|| EngineError::internal("a write needs an operation ID"))?;
                // 書き込みと同じ方法（識別子の値）で対象の名前を決めてから、保護を確かめる。
                let target = insert_target_name(&insert)?;
                if protected.contains(&target) {
                    // 書き込み後の行の検査（ADR-0001 §8、仕様書 §8.4）は計画05aで入れる。それまでは書かせない。
                    return Err(EngineError::unsupported(
                        "writing to a table with a row access policy is not supported yet",
                    ));
                }
                let (rows, snapshot) = insert_into(ctx, pinned, &insert, evidence, catalog).await?;
                let schema = Arc::new(ArrowSchema::new(vec![Field::new(
                    "number of rows inserted",
                    DataType::Int64,
                    false,
                )]));
                let batch = RecordBatch::try_new(
                    Arc::clone(&schema),
                    vec![Arc::new(Int64Array::from(vec![rows]))],
                )?;
                Ok(StatementResult {
                    schema,
                    batches: vec![batch],
                    pinned: versions,
                    committed_snapshot: snapshot,
                })
            }
            Statement::Query(_) => {
                // 結果のスキーマは実行する物理プランから取る（解析規則で型が変わるため、解析前の論理プランでは古い）。
                let df = ctx.sql(sql).await?;
                let plan = df.create_physical_plan().await?;
                let schema: SchemaRef = plan.schema();
                let batches = datafusion::physical_plan::collect(plan, ctx.task_ctx()).await?;
                Ok(StatementResult {
                    schema,
                    batches,
                    pinned: versions,
                    committed_snapshot: None,
                })
            }
            other => Err(EngineError::unsupported(format!(
                "statement is not supported by the engine yet: {}",
                other
                    .to_string()
                    .split_whitespace()
                    .take(2)
                    .collect::<Vec<_>>()
                    .join(" ")
            ))),
        },
        // EXPLAIN は境界の内側を伏せて自前で描く（仕様書 §8.5）。DataFusionの EXPLAIN には渡さない。
        Some(DFStatement::Explain(e)) => {
            // EXPLAIN [ANALYZE] の中の文は問い合わせだけ（書き込みや COPY を診断の経路で実行させない）。
            if !matches!(e.statement.as_ref(), DFStatement::Statement(s) if matches!(s.as_ref(), Statement::Query(_)))
            {
                return Err(EngineError::unsupported("EXPLAIN supports queries only"));
            }
            let (schema, batches) =
                crate::explain::explain(ctx, &e.statement.to_string(), e.analyze).await?;
            Ok(StatementResult {
                schema,
                batches,
                pinned: versions,
                committed_snapshot: None,
            })
        }
        _ => Err(EngineError::unsupported(
            "statement is not supported by the engine yet",
        )),
    }
}

/// INSERTの対象の名前。引用符を外した各部分の値で作る（`"DB"."S"."T"` は DB.S.T）。
/// 保護の判定と実際の書き込みで、必ず同じ関数を使う。
fn insert_target_name(insert: &Insert) -> Result<String> {
    match &insert.table {
        TableObject::TableName(n) => {
            let mut parts = Vec::with_capacity(n.0.len());
            for p in &n.0 {
                match p {
                    ObjectNamePart::Identifier(i) => parts.push(i.value.clone()),
                    _ => return Err(EngineError::syntax(format!("invalid table name '{n}'"))),
                }
            }
            Ok(parts.join("."))
        }
        other => Err(EngineError::unsupported(format!(
            "insert target {other} is not supported"
        ))),
    }
}

/// `INSERT INTO t [(cols)] VALUES|SELECT`。元の行をDataFusionで作り、Parquetに書いてappendでコミットする。
/// コミットするスナップショットのsummaryに証跡を書く（仕様書 §3.6.3）。
async fn insert_into(
    ctx: &SessionContext,
    pinned: &[(String, PinnedTable)],
    insert: &Insert,
    evidence: Evidence,
    catalog: &dyn Catalog,
) -> Result<(i64, Option<i64>)> {
    let target_name = insert_target_name(insert)?;
    let target = pinned
        .iter()
        .find(|(n, _)| *n == target_name)
        .map(|(_, t)| t)
        .ok_or_else(|| {
            EngineError::new(
                ErrorCode::ObjectNotFound,
                format!("Object '{target_name}' does not exist or not authorized."),
            )
        })?;
    if insert.overwrite {
        return Err(EngineError::unsupported(
            "INSERT OVERWRITE is not supported yet",
        ));
    }
    let source = insert
        .source
        .as_ref()
        .ok_or_else(|| EngineError::syntax("INSERT needs VALUES or SELECT"))?;
    let df = ctx.sql(&source.to_string()).await?;
    // 列の数は、行の有無にかかわらず元の問い合わせのスキーマで確かめる（0行でも同じエラーにする）。
    let expected = if insert.columns.is_empty() {
        target.iceberg_schema().as_struct().fields().len()
    } else {
        insert.columns.len()
    };
    let source_columns = df.schema().fields().len();
    if source_columns != expected {
        return Err(EngineError::syntax(format!(
            "INSERT has {expected} target columns but the source has {source_columns}"
        )));
    }
    let batches = df.collect().await?;

    // 書く先は「書き込みの時点の現在のスキーマ」。固定したスキーマと違えば止める（列の変更と競合した）。
    let table = target.table();
    let current_schema = table.metadata().current_schema();
    if current_schema.schema_id() != target.iceberg_schema().schema_id() {
        return Err(EngineError::new(
            ErrorCode::CatalogVersionChanged,
            "the table schema changed after the statement started",
        ));
    }
    let arrow_target = Arc::new(schema_to_arrow_schema(current_schema)?);
    let target_fields = current_schema.as_struct().fields();
    let positions: Vec<Option<usize>> = if insert.columns.is_empty() {
        (0..target_fields.len()).map(Some).collect()
    } else {
        // 引用符は外した値で比べる（`"ID"` は ID）。
        let mut names: Vec<String> = Vec::with_capacity(insert.columns.len());
        for c in &insert.columns {
            match c.0.as_slice() {
                [ObjectNamePart::Identifier(i)] => names.push(i.value.clone()),
                _ => {
                    return Err(EngineError::syntax(format!(
                        "invalid column name '{c}' in INSERT"
                    )));
                }
            }
        }
        // 指定した列がすべて表にあり、重複しないこと（黙って値を捨てない）。
        for (i, n) in names.iter().enumerate() {
            if !target_fields.iter().any(|f| f.name == *n) {
                return Err(EngineError::syntax(format!("invalid identifier '{n}'")));
            }
            if names[..i].contains(n) {
                return Err(EngineError::syntax(format!(
                    "duplicate column name '{n}' in INSERT"
                )));
            }
        }
        target_fields
            .iter()
            .map(|f| names.iter().position(|n| *n == f.name))
            .collect()
    };
    let mut rows: i64 = 0;
    let mut aligned = Vec::with_capacity(batches.len());
    for b in batches {
        if b.num_columns() != expected {
            return Err(EngineError::syntax(format!(
                "INSERT has {} target columns but the source has {}",
                expected,
                b.num_columns()
            )));
        }
        let mut cols: Vec<ArrayRef> = Vec::with_capacity(target_fields.len());
        for (i, field) in arrow_target.fields().iter().enumerate() {
            let col = match positions[i] {
                // 変換できない値をNULLにしない（安全でない変換はエラー）。
                Some(p) => cast_with_options(
                    b.column(p),
                    field.data_type(),
                    &CastOptions {
                        safe: false,
                        ..Default::default()
                    },
                )?,
                None => new_null_array(field.data_type(), b.num_rows()),
            };
            if !field.is_nullable() && col.null_count() > 0 {
                return Err(EngineError::new(
                    ErrorCode::PolicyViolation,
                    format!("NULL result in a non-nullable column {}", field.name()),
                ));
            }
            cols.push(col);
        }
        rows += b.num_rows() as i64;
        aligned.push(RecordBatch::try_new(Arc::clone(&arrow_target), cols)?);
    }

    // 0行なら何も書かず、コミットもしない。
    if rows == 0 {
        return Ok((0, None));
    }
    let parquet = ParquetWriterBuilder::new(Default::default(), current_schema.clone());
    let location = DefaultLocationGenerator::new(table.metadata())?;
    let file_name = DefaultFileNameGenerator::new(
        uuid::Uuid::now_v7().to_string(),
        None,
        DataFileFormat::Parquet,
    );
    let rolling = RollingFileWriterBuilder::new_with_default_file_size(
        parquet,
        table.file_io().clone(),
        location,
        file_name,
    );
    let mut writer = DataFileWriterBuilder::new(rolling).build(None).await?;
    for b in aligned {
        writer.write(b).await?;
    }
    let data_files = writer.close().await?;

    let tx = Transaction::new(table);
    let action = tx
        .fast_append()
        .add_data_files(data_files)
        .set_snapshot_properties(HashMap::from([(evidence.key(), "insert".to_string())]));
    let tx = action.apply(tx)?;
    let committed = tx.commit(catalog).await?;
    let snapshot = committed
        .metadata()
        .current_snapshot_id()
        .ok_or_else(|| EngineError::internal("append produced no snapshot"))?;
    Ok((rows, Some(snapshot)))
}
