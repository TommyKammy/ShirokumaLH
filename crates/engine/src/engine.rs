//! ネイティブ版のエンジン（段階0の計画03）。
//!
//! エンジンは論理名と物理名の対応を持たない（正本は制御プレーン。仕様書 §3.2）。文ごとに、
//! 制御プレーンから「論理名 → 物理名（と、固定する版）」の束縛を受け取り、その版を固定して実行する。

use std::collections::HashMap;
use std::sync::Arc;

use datafusion::arrow::array::{ArrayRef, Int64Array, RecordBatch, StringArray, new_null_array};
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
use datafusion::sql::sqlparser::ast::{
    Assignment, AssignmentTarget, Delete, FromTable, Insert, ObjectName, ObjectNamePart, Statement,
    TableAlias, TableFactor, TableObject, TableWithJoins, Update,
};
use datafusion::sql::sqlparser::dialect::SnowflakeDialect;
use futures::StreamExt;
use futures::future::BoxFuture;
use iceberg::arrow::schema_to_arrow_schema;
use iceberg::spec::{NestedField, Schema};
use iceberg::spec::{
    NullOrder, SortDirection, SortField, SortOrder, TableMetadata, Transform, Type,
};
use iceberg::table::Table;
use iceberg::{Catalog, CatalogBuilder, NamespaceIdent, TableCreation, TableIdent, TableUpdate};
use iceberg_catalog_rest::{RestCatalog, RestCatalogBuilder};
use iceberg_storage_opendal::OpenDalStorageFactory;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::access::AccessProvider;
use crate::barrier::ShirokumaQueryPlanner;
use crate::context::SecurityContext;
use crate::dml;
use crate::error::{EngineError, ErrorCode, Result};
use crate::numeric::NumericRules;
use crate::physical::Evidence;
use crate::pinned::{PinnedTable, PinnedVersion};
use crate::policy::{
    MaskSpec, Origin, ResolvedPolicies, ResolvedTable, ResolvedView, RowAccessSpec, Scope,
    build_session_mode,
};
use crate::rest::{CommitResponse, RawRest};
use crate::snapshot::{
    BuiltCommit, CommitBody, SnapshotChange, build_commit, build_replace_commit,
};
use crate::types::{iceberg_type, iceberg_type_with_next_id};

/// 接続先の設定。カタログとS3の接続先は設定で切り替える（R2 Data CatalogとR2にも同じ形で向ける）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EngineConfig {
    /// Iceberg RESTカタログのURI（例: `http://localhost:8181/catalog`）。
    pub catalog_uri: String,
    pub catalog_type: Option<String>,
    pub catalog_version: Option<String>,
    pub warehouse: String,
    pub s3_endpoint: Option<String>,
    pub s3_region: String,
    pub s3_access_key_id: Option<String>,
    pub s3_secret_access_key: Option<String>,
    pub s3_path_style: bool,
    /// カタログの認証のトークン（Basin Catalogでは、R2とカタログの権限を持つR2のAPIトークン）。Bearerで送る。
    pub catalog_token: Option<String>,
    /// 真なら、ストレージの資格情報をカタログに払い出させる（`X-Iceberg-Access-Delegation: vended-credentials`）。
    /// Basin Catalogでは、S3のアクセスキーを持たずに、トークンだけで読み書きする。
    pub vended_credentials: bool,
}

impl EngineConfig {
    /// 環境変数から読む（`SHIROKUMA_CATALOG_URI` など）。資格情報はリポジトリに置かない。
    pub fn from_env() -> Result<EngineConfig> {
        let get = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        Ok(EngineConfig {
            catalog_uri: get("SHIROKUMA_CATALOG_URI")
                .ok_or_else(|| EngineError::internal("SHIROKUMA_CATALOG_URI is not set"))?,
            catalog_type: get("SHIROKUMA_CATALOG_TYPE"),
            catalog_version: get("SHIROKUMA_CATALOG_VERSION"),
            warehouse: get("SHIROKUMA_WAREHOUSE").unwrap_or_else(|| "shirokuma".into()),
            s3_endpoint: get("SHIROKUMA_S3_ENDPOINT"),
            s3_region: get("SHIROKUMA_S3_REGION").unwrap_or_else(|| "us-east-1".into()),
            s3_access_key_id: get("SHIROKUMA_S3_ACCESS_KEY_ID"),
            s3_secret_access_key: get("SHIROKUMA_S3_SECRET_ACCESS_KEY"),
            s3_path_style: get("SHIROKUMA_S3_PATH_STYLE").is_none_or(|v| v != "false"),
            catalog_token: get("SHIROKUMA_CATALOG_TOKEN"),
            vended_credentials: get("SHIROKUMA_CATALOG_VENDED_CREDENTIALS")
                .is_some_and(|v| v == "true"),
        })
    }
}

/// 列の構造の変更（制御プレーンが認可して意図を残した後で、エンジンがIcebergにコミットする。仕様書 §4.3の13）。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ColumnChangeSpec {
    Add {
        column: ColumnSpec,
    },
    Drop {
        columns: Vec<String>,
    },
    Rename {
        from: String,
        to: String,
    },
    SetType {
        column: String,
        logical_type: String,
    },
    SetNotNull {
        column: String,
    },
    DropNotNull {
        column: String,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ColumnMode {
    #[serde(skip)]
    Legacy,
    Prepare,
    Commit(String),
    CommitChecked {
        uuid: String,
        snapshot: String,
    },
    Inspect(String),
}

/// 列の変更の結果。`schema_id` はコミット後の現在のschema ID（変えるものがなければ元のまま）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ColumnChangeResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_snapshot: Option<String>,
    pub table_uuid: String,
    pub schema_id: i32,
    pub added_field_id: Option<i32>,
    /// 変更を当てる前の現在のschema ID。記録した証拠から再生したときは分からない（`None`）。
    #[serde(default)]
    pub base_schema_id: Option<i32>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<shirokuma_contracts::scope::HistoricalRead>,
    /// Exact version admitted for a durable read, including an explicitly empty snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen: Option<PinnedVersion>,
    #[serde(default)]
    pub timestamp_zones: Vec<(u32, String)>,
    /// Declared character limits keyed by Iceberg field ID. Iceberg stores only string.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub string_limits: Vec<(u32, u32)>,
    /// Logical semi-structured columns (column name, VARIANT | OBJECT | ARRAY).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variant_columns: Vec<(String, String)>,
    /// All public columns (column name, logical type), in declaration order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub column_types: Vec<(String, String)>,
    /// SQL の中の名前（`DB.SCHEMA.TABLE`、`SCHEMA.TABLE`、`TABLE`）。識別子は正規化済みの値で比べる（制御プレーンが文の識別子を正規化して書き換える。crates/sql の bind）。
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

/// Stream の束縛（仕様書 §9.13.1）。スナップショットIDはJSの数値を通さないよう文字列で直列化する。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StreamBinding {
    pub name: String,
    pub stream_id: String,
    pub source: Box<Binding>,
    pub source_table_uuid: String,
    #[serde(with = "shirokuma_contracts::scope::snapshot_id")]
    pub start_snapshot: Option<i64>,
    #[serde(default)]
    pub end_fixed: bool,
    #[serde(default, with = "shirokuma_contracts::scope::snapshot_id")]
    pub end_snapshot: Option<i64>,
    pub append_only: bool,
    #[serde(default = "default_true")]
    pub from: bool,
}

impl Binding {
    /// ポリシーのない表の束縛。
    pub fn table(
        name: impl Into<String>,
        namespace: impl Into<String>,
        table: impl Into<String>,
    ) -> Binding {
        Binding {
            history: None,
            frozen: None,
            timestamp_zones: vec![],
            string_limits: vec![],
            variant_columns: vec![],
            column_types: vec![],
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved: Option<crate::metadata::SavedInput>,
    /// システムビューの認可済みの行。SQLへの値の埋め込みを避ける。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<shirokuma_contracts::result::ResultSet>,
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
    /// Output columns of this view (column name, logical type).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub column_types: Vec<(String, String)>,
    #[serde(default)]
    pub row_access: Option<RowAccessSpec>,
    /// ビューの行アクセスポリシーの本体が参照するマッピングテーブル。
    #[serde(default)]
    pub row_access_mapping: Vec<Binding>,
}

/// A file selected from a stage for direct stage queries.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StageSource {
    pub file: shirokuma_contracts::command::CopyFile,
    pub url: String,
}

/// Bound stage input for `SELECT ... FROM @stage`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StageBinding {
    pub name: String,
    #[serde(default)]
    pub options: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub min_columns: u32,
    pub sources: Vec<StageSource>,
}

/// 文が参照する表・ビューと、実行者の文脈。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StatementScope {
    #[serde(default)]
    pub bindings: Vec<Binding>,
    #[serde(default)]
    pub streams: Vec<StreamBinding>,
    #[serde(default)]
    pub stages: Vec<StageBinding>,
    #[serde(default)]
    pub views: Vec<ViewBinding>,
    #[serde(default)]
    pub security: SecurityContext,
}

/// 認可に使われたマッピングテーブルの物理名と、実際に読んだ版。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MappingPin {
    pub namespace: String,
    pub table: String,
    pub version: PinnedVersion,
}

/// 文の結果。
#[derive(Debug, Clone)]
pub struct StatementResult {
    pub schema: SchemaRef,
    pub batches: Vec<RecordBatch>,
    /// 束縛ごとに固定した版。
    pub pinned: Vec<(String, PinnedVersion)>,
    pub mapping_pins: Vec<MappingPin>,
    /// 書き込みでコミットしたスナップショット。
    pub committed_snapshot: Option<i64>,
    /// 成功したデータ文が実際に参照・変更したオブジェクトと列（JSON。内部ヘッダー専用）。
    pub access: Option<String>,
}

#[path = "atomic_sql.rs"]
mod atomic_sql;
pub use atomic_sql::{AtomicReply, AtomicSession};
#[path = "copy.rs"]
mod copy;
#[path = "ctas.rs"]
mod ctas;
#[path = "merge.rs"]
mod merge;
#[path = "stage_query.rs"]
mod stage_query;
pub use copy::CopyRead;
pub use ctas::CtasPlan;

pub struct Engine {
    decoded: Option<Arc<crate::decoded::Cache>>,
    staged: dml::staged::Cache,
    preview_slot: tokio::sync::Mutex<()>,
    pub(crate) gc_fence: Arc<tokio::sync::RwLock<()>>,
    pub(crate) recovery: shirokuma_core::operation::CatalogRecovery,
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
        if let Some(t) = &cfg.catalog_token {
            props.insert("token".into(), t.clone());
        }
        if cfg.vended_credentials {
            props.insert(
                "header.X-Iceberg-Access-Delegation".into(),
                "vended-credentials".into(),
            );
        }
        let catalog = RestCatalogBuilder::default()
            // R2 はマルチパートのパートの大きさがそろっていないと断るので、同じ大きさに区切って書く（uniform_parts.rs）。
            .with_storage_factory(Arc::new(crate::uniform_parts::UniformPartsFactory::new(
                Arc::new(OpenDalStorageFactory::S3 {
                    customized_credential_load: None,
                }),
            )))
            .load("shirokuma", props)
            .await?;
        let rest = RawRest::connect(
            &cfg.catalog_uri,
            &cfg.warehouse,
            cfg.catalog_token.as_deref(),
        )
        .await?;
        Ok(Engine {
            decoded: crate::decoded::Cache::local(cfg.vended_credentials),
            staged: Default::default(),
            preview_slot: Default::default(),
            gc_fence: Arc::default(),
            recovery: shirokuma_core::operation::CatalogRecovery::for_catalog(
                cfg.catalog_type.as_deref(),
                cfg.catalog_version.as_deref(),
            ),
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
        self.create_table_with_row_identity(namespace, table, columns, evidence, false)
            .await
    }

    /// Create a new table with an optional engine-owned field. Existing tables are never upgraded here.
    pub async fn create_table_with_row_identity(
        &self,
        namespace: &str,
        table: &str,
        columns: &[ColumnSpec],
        evidence: Evidence,
        row_identity: bool,
    ) -> Result<PinnedVersion> {
        let ns = self.ensure_namespace(namespace).await?;
        let (fields, row_id) = initial_table_fields(columns, row_identity)?;
        let mut properties = HashMap::from([(evidence.key(), "create".to_owned())]);
        if let Some(id) = row_id {
            properties.insert(
                crate::row_identity::FIELD_ID_PROPERTY.to_owned(),
                id.to_string(),
            );
            properties.insert("format-version".into(), "2".into());
        }
        let schema = Schema::builder().with_fields(fields).build()?;
        let creation = TableCreation::builder()
            .name(table.to_string())
            .schema(schema)
            .properties(properties)
            .build();
        let created = self.catalog.create_table(&ns, creation).await?;
        Ok(PinnedTable::pin(created, None, None)?.version())
    }

    /// namespace がなければ作る。
    pub async fn ensure_namespace(&self, namespace: &str) -> Result<NamespaceIdent> {
        let ns = NamespaceIdent::new(namespace.to_string());
        if !self.catalog.namespace_exists(&ns).await? {
            match self.catalog.create_namespace(&ns, HashMap::new()).await {
                Ok(_) => {}
                Err(e) if e.kind() == iceberg::ErrorKind::NamespaceAlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(ns)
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
        let lease = self.gc_fence.clone().read_owned().await;
        let mut pinned = Self::pin_loaded(
            self.load(&binding.namespace, &binding.table).await?,
            binding,
        )?;
        pinned.lease = Some(Arc::new(lease));
        pinned.decoded = self.decoded.clone();
        Ok(pinned)
    }

    pub(crate) fn pin_loaded(table: Table, binding: &Binding) -> Result<PinnedTable> {
        let mut pinned = Self::pin_with_types(table, binding)?;
        if binding.history.is_some() || binding.frozen.is_some() {
            pinned.allow_historical_nulls()?;
        }
        Ok(pinned)
    }

    fn pin_with_types(table: Table, binding: &Binding) -> Result<PinnedTable> {
        let current_schema = table.metadata().current_schema().clone();
        let mut pinned = if let Some(read) = &binding.history {
            // AT/BEFORE selects the data version. The SQL binding supplies
            // the published projection, which may lag physical ALTERs.
            let mut version = crate::time_travel::historical_version(&table, read)?;
            if let Some(published) = binding.schema_id {
                version.schema_id = published;
            }
            PinnedTable::reopen(table, &version)?
        } else if let Some(version) = &binding.frozen {
            PinnedTable::reopen(table, version)?
        } else {
            PinnedTable::pin(table, binding.snapshot_id, binding.schema_id)?
        };
        // 列改名や履歴スキーマでも、論理型の名前を現在のフィールドIDから固定したスキーマへ移す。
        // 固定したスキーマに存在しない現在のフィールドID（履歴より後に追加したVECTOR列など）は
        // 履歴の束縛に含めない。
        if current_schema.schema_id() == pinned.iceberg_schema().schema_id() {
            pinned.attach_vectors(&binding.column_types)?;
            return Ok(pinned);
        }
        let vectors = crate::vector_storage::vectors_from_schema_and_types(
            &current_schema,
            &binding.column_types,
        )?;
        let pinned_schema = pinned.iceberg_schema();
        let mut mapped = Vec::with_capacity(vectors.len());
        let mut mapped_ids = Vec::with_capacity(vectors.len());
        for vector in &vectors {
            if let Some(field) = pinned_schema.field_by_id(vector.field_id) {
                mapped.push((
                    field.name.clone(),
                    format!("VECTOR(FLOAT,{})", vector.dimension),
                ));
                mapped_ids.push(field.id);
            }
        }
        for vector in &vectors {
            if pinned_schema.field_by_id(vector.field_id).is_some() {
                continue;
            }
            if let Some(field) = pinned_schema
                .field_by_name(&vector.name)
                .or_else(|| pinned_schema.field_by_name_case_insensitive(&vector.name))
                && crate::vector_storage::is_vector_iceberg_type(&field.field_type)
                && !mapped_ids.contains(&field.id)
            {
                return Err(EngineError::new(
                    ErrorCode::CatalogVersionChanged,
                    format!(
                        "Column {} refers to a different field in the pinned schema.",
                        vector.name
                    ),
                ));
            }
        }
        pinned.attach_vectors(&mapped)?;
        Ok(pinned)
    }

    /// 現在の版。
    pub async fn current_version(&self, namespace: &str, table: &str) -> Result<PinnedVersion> {
        Ok(PinnedTable::pin(self.load(namespace, table).await?, None, None)?.version())
    }

    /// Stream の元表の現在の版。行識別子を持つ管理テーブルだけを起点にできる。
    pub async fn stream_source_version(
        &self,
        namespace: &str,
        table: &str,
    ) -> Result<PinnedVersion> {
        let table = self.load(namespace, table).await?;
        if crate::row_identity::field_id(table.metadata())?.is_none() {
            return Err(EngineError::unsupported(
                "Streams require a managed table with row identity (the 1A-05 row identifier).",
            ));
        }
        Ok(PinnedTable::pin(table, None, None)?.version())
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
    /// 書き込みは、準備（[`Engine::prepare_scoped`]）の直後にコミットする（台帳を通さない経路）。
    pub fn execute_scoped<'a>(
        &'a self,
        sql: &'a str,
        scope: &'a StatementScope,
        evidence: Option<Evidence>,
    ) -> BoxFuture<'a, Result<StatementResult>> {
        Box::pin(async move {
            match self.prepare_scoped(sql, scope, evidence).await? {
                Prepared::Done(r) => Ok(r),
                Prepared::Write(w) => self.commit_prepared(&w, None).await,
            }
        })
    }

    /// 文を実行の直前まで進める。問い合わせは実行して結果を返す。書き込みはデータファイルとマニフェストを書き、
    /// コミットの本文を作って、送らずに返す（本文を台帳に永続化してから送るため。仕様書 §3.6.2）。
    pub fn prepare_scoped<'a>(
        &'a self,
        sql: &'a str,
        scope: &'a StatementScope,
        evidence: Option<Evidence>,
    ) -> BoxFuture<'a, Result<Prepared>> {
        Box::pin(async move { self.prepare_with_lease(sql, scope, evidence, None).await })
    }

    /// ML の学習・推論。通常の認可 SELECT を実行し、固定版を成果物と照合する。
    /// 学習だけが生の成果物を返し、推論は Arrow の結果を返す。
    pub fn prepare_ml_scoped<'a>(
        &'a self,
        sql: &'a str,
        scope: &'a StatementScope,
        evidence: Option<Evidence>,
        ml: &'a crate::ml::MlAction,
    ) -> BoxFuture<'a, Result<crate::ml::MlOutcome>> {
        Box::pin(async move {
            ml.validate()?;
            let classification = matches!(
                ml,
                crate::ml::MlAction::TrainClassification
                    | crate::ml::MlAction::Classification { .. }
            );
            if classification {
                validate_classification_query(sql)?;
            } else {
                validate_ml_query(sql)?;
            }
            if scope.bindings.len() != 1
                || !scope.views.is_empty()
                || !scope.streams.is_empty()
                || !scope.stages.is_empty()
                || scope.bindings[0].history.is_some()
            {
                return Err(EngineError::unsupported(
                    "ML operations require exactly one directly bound table without time travel.",
                ));
            }
            if classification {
                prepare_classification_with_admission(
                    crate::runtime::admit(),
                    self.prepare_ml_select(sql, scope, evidence),
                    ml,
                    crate::ml::classification::train_artifact,
                )
                .await
            } else {
                prepare_ml_with_admission(
                    crate::runtime::admit(),
                    self.prepare_ml_select(sql, scope, evidence),
                    ml,
                    crate::ml::train_artifact,
                )
                .await
            }
        })
    }

    /// ML の入力 SELECT を、呼び出し側が保持する文の許可の内側で実行する。
    fn prepare_ml_select<'a>(
        &'a self,
        sql: &'a str,
        scope: &'a StatementScope,
        evidence: Option<Evidence>,
    ) -> BoxFuture<'a, Result<Prepared>> {
        Box::pin(async move {
            let (mut result, access) = crate::access::scope(
                self.prepare_admitted_with_lease(sql, scope, evidence, None, None),
            )
            .await;
            attach_access(&mut result, access);
            result
        })
    }

    /// Verify the durable lease against the very table handle used to write the files.
    pub fn prepare_with_lease<'a>(
        &'a self,
        sql: &'a str,
        scope: &'a StatementScope,
        evidence: Option<Evidence>,
        lease: Option<(&'a PinnedVersion, &'a [String])>,
    ) -> BoxFuture<'a, Result<Prepared>> {
        Box::pin(async move {
            let (mut result, access) = crate::access::scope(
                self.prepare_with_lease_inner(sql, scope, evidence, lease, None),
            )
            .await;
            attach_access(&mut result, access);
            result
        })
    }

    /// WAP の WRITE を準備する。監査用ブランチへコミットする本文を作り、main は変えない。
    pub(crate) fn prepare_wap_write<'a>(
        &'a self,
        sql: &'a str,
        scope: &'a StatementScope,
        evidence: Evidence,
        lease: (&'a PinnedVersion, &'a [String]),
        branch: &'a str,
    ) -> BoxFuture<'a, Result<PreparedWrite>> {
        Box::pin(async move {
            let (result, access) = crate::access::scope(self.prepare_with_lease_inner(
                sql,
                scope,
                Some(evidence),
                Some(lease),
                Some(branch),
            ))
            .await;
            match result? {
                Prepared::Write(mut w) => {
                    w.access = access;
                    Ok(w)
                }
                Prepared::Done(_) => Err(EngineError::syntax(
                    "WRITE WAP requires a single INSERT ... VALUES statement",
                )),
            }
        })
    }

    fn prepare_with_lease_inner<'a>(
        &'a self,
        sql: &'a str,
        scope: &'a StatementScope,
        evidence: Option<Evidence>,
        lease: Option<(&'a PinnedVersion, &'a [String])>,
        wap_branch: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Prepared>> {
        Box::pin(async move {
            // 計画と実行（書き込みはデータファイルの書き出しまで）を、文の待ち行列の内側で行う（runtime::admit）。
            let _ticket = crate::runtime::admit().await;
            crate::cancel::admitted();
            self.prepare_admitted_with_lease(sql, scope, evidence, lease, wap_branch)
                .await
        })
    }

    /// 文の許可を保持した呼び出し側から、gc_fence と文の準備を行う。
    fn prepare_admitted_with_lease<'a>(
        &'a self,
        sql: &'a str,
        scope: &'a StatementScope,
        evidence: Option<Evidence>,
        lease: Option<(&'a PinnedVersion, &'a [String])>,
        wap_branch: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Prepared>> {
        Box::pin(async move {
            let _read_lease = self.gc_fence.read().await;
            let maintain = parse_maintain(sql)?;
            if let Some(req) = &maintain {
                if wap_branch.is_some() {
                    return Err(EngineError::unsupported(
                        "WRITE WAP does not support table maintenance",
                    ));
                }
                if lease.is_none() {
                    return Err(EngineError::syntax("Invalid maintenance request."));
                }
                if scope.bindings.len() != 1
                    || !scope.views.is_empty()
                    || !scope.streams.is_empty()
                    || !scope.stages.is_empty()
                {
                    return Err(EngineError::syntax("Invalid maintenance request."));
                }
                let binding = &scope.bindings[0];
                if binding.name != req.table
                    || binding.history.is_some()
                    || binding.frozen.is_some()
                    || binding.snapshot_id.is_some()
                {
                    return Err(EngineError::syntax("Invalid maintenance request."));
                }
            }
            let (stmt, query_types) = match &maintain {
                Some(_) => (None, None),
                None => {
                    let mut stmt = parse_bound(sql, &scope.security)?;
                    crate::vector::rewrite_statement(&mut stmt)?;
                    let types = crate::variant::TypeCatalog::from_scope_with_streams(
                        &scope.bindings,
                        &scope.views,
                        &scope.streams,
                    );
                    crate::variant::rewrite_statement(&mut stmt, &types)?;
                    let ai_types = crate::variant::TypeCatalog::from_scope_with_streams_ai(
                        &scope.bindings,
                        &scope.views,
                        &scope.streams,
                    );
                    let query_types = infer_query_logical_types(&stmt, &ai_types)?;
                    (Some(stmt), query_types)
                }
            };
            if let Some(stmt) = &stmt
                && wap_branch.is_some()
                && !matches!(
                    stmt,
                    DFStatement::Statement(s)
                        if matches!(
                            s.as_ref(),
                            Statement::Insert(i)
                                if !i.overwrite
                                    && i.source.as_ref().is_some_and(|q| matches!(
                                        q.body.as_ref(),
                                        datafusion::sql::sqlparser::ast::SetExpr::Values(_)
                                    ))
                        )
                )
            {
                return Err(EngineError::unsupported(
                    "WRITE WAP requires INSERT INTO ... VALUES (...)",
                ));
            }
            let target_name = match &maintain {
                Some(req) => Some(req.table.clone()),
                None => write_target(
                    stmt.as_ref()
                        .ok_or_else(|| EngineError::internal("missing statement"))?,
                )?,
            };
            if lease.is_some()
                && scope
                    .bindings
                    .first()
                    .is_none_or(|b| target_name.as_deref() != Some(&b.name))
            {
                return Err(EngineError::syntax("Expected a bound write target"));
            }
            let mut tables = Vec::with_capacity(scope.bindings.len());
            let mut target = None;
            // 固定したすべての依存先の版（ビューの中の表とマッピングテーブルを含む）。制御プレーンの照合に使う。
            let report = VersionReport {
                tables: crate::time_travel::capture(self, scope).await?,
                ..Default::default()
            };
            for b in &scope.bindings {
                let t = report.pin(self, b).await?;
                if let Some((version, prefixes)) = lease
                    && target_name.as_deref() == Some(&b.name)
                {
                    let ev =
                        evidence.ok_or_else(|| EngineError::internal("missing INSERT evidence"))?;
                    if t.version() != *version
                        || t.table().metadata().current_snapshot_id() != version.snapshot_id
                        || t.table().metadata().current_schema_id() != version.schema_id
                        || crate::snapshot::write_prefixes(t.table(), &ev) != prefixes
                    {
                        return Err(EngineError::new(
                            ErrorCode::CatalogVersionChanged,
                            "The write target or file lease changed.",
                        ));
                    }
                }
                push_version(&report, b.name.clone(), t.version());
                let resolved = self.resolve_table(b, Arc::new(t.clone()), &report).await?;
                if target_name.as_deref() == Some(b.name.as_str()) && target.is_none() {
                    target = Some(WriteTarget {
                        timestamp_zones: b.timestamp_zones.clone(),
                        string_limits: b.string_limits.clone(),
                        variants: b.variant_columns.clone(),
                        name: b.name.clone(),
                        namespace: b.namespace.clone(),
                        table: b.table.clone(),
                        pinned: t,
                        policies: resolved.policies.clone(),
                        wap_branch: wap_branch.map(str::to_string),
                    });
                }
                tables.push(resolved);
            }
            let mut has_data = std::collections::BTreeMap::new();
            let mut stream_evidence = Vec::new();
            for stream in &scope.streams {
                let t = report.pin(self, &stream.source).await?;
                if t.table().metadata().uuid().to_string() != stream.source_table_uuid {
                    return Err(EngineError::new(
                        ErrorCode::CatalogVersionChanged,
                        "The stream source table was replaced.",
                    ));
                }
                push_version(&report, stream.name.clone(), t.version());
                if !stream.from {
                    has_data.insert(
                        stream.name.clone(),
                        stream.start_snapshot != t.version().snapshot_id,
                    );
                    continue;
                }
                let policy_table = self
                    .resolve_table(&stream.source, Arc::new(t.clone()), &report)
                    .await?;
                let out = crate::stream::evaluate(
                    t.table().clone(),
                    &stream.source,
                    stream,
                    &policy_table.policies,
                    &scope.security,
                )
                .await?;
                has_data.insert(
                    stream.name.clone(),
                    out.end_snapshot != stream.start_snapshot,
                );
                stream_evidence.push(crate::stream::StreamEvidence {
                    stream_id: stream.stream_id.clone(),
                    start: stream.start_snapshot,
                    end: out.end_snapshot,
                });
                let user_columns = out.user_columns;
                let provider = Arc::new(datafusion::datasource::MemTable::try_new(
                    out.schema,
                    vec![out.batches],
                )?);
                tables.push(ResolvedTable {
                    name: stream.name.clone(),
                    provider,
                    policies: ResolvedPolicies::none(),
                    origin: Origin::Stream {
                        source: policy_table.name.clone(),
                        user_columns,
                    },
                });
            }
            let mut views = Vec::with_capacity(scope.views.len());
            for v in &scope.views {
                if let Some(rows) = &v.metadata {
                    if !matches!(
                        stmt.as_ref(),
                        Some(DFStatement::Statement(s)) if matches!(s.as_ref(), Statement::Query(_))
                    ) || !v.sql.is_empty()
                        || v.secure
                        || v.row_access.is_some()
                        || !v.bindings.is_empty()
                        || !v.views.is_empty()
                        || !v.row_access_mapping.is_empty()
                    {
                        return Err(EngineError::unsupported("Invalid system view binding"));
                    }
                    tables.push(match &v.saved {
                        Some(data) => crate::metadata::resolve_saved(v.name.clone(), rows, data)?,
                        None => crate::metadata::resolve(v.name.clone(), rows)?,
                    });
                } else {
                    views.push(self.resolve_view(v, v.name.clone(), &report).await?);
                }
            }
            let report = report
                .reads
                .into_inner()
                .map_err(|_| EngineError::internal("invalid version report"))?;
            for stage in &scope.stages {
                let provider = stage_query::stage_provider(stage).await?;
                tables.push(ResolvedTable {
                    name: stage.name.clone(),
                    provider,
                    policies: ResolvedPolicies::none(),
                    origin: Origin::Internal,
                });
            }
            let resolved = Resolved {
                tables,
                streams: stream_evidence,
                views,
                security: scope.security.clone(),
            };
            let mut prepared = if let Some(req) = maintain {
                let target = target
                    .as_ref()
                    .ok_or_else(|| EngineError::internal("missing maintenance target"))?;
                let evidence =
                    evidence.ok_or_else(|| EngineError::internal("missing INSERT evidence"))?;
                prepare_maintain(target, &req, evidence, report.versions)
                    .await
                    .map(Prepared::Write)?
            } else {
                let mut stmt = stmt.ok_or_else(|| EngineError::internal("missing statement"))?;
                crate::stream::rewrite_has_data(&mut stmt, &has_data)?;
                run_statement(
                    stmt,
                    &resolved,
                    target_name.as_deref(),
                    target.as_ref(),
                    report.versions,
                    evidence,
                    query_types,
                    lease.map(|_| &self.staged),
                )
                .await?
            };
            if let Prepared::Done(result) = &mut prepared {
                result.mapping_pins = report.mappings;
            }
            Ok(prepared)
        })
    }

    /// Publish distinct, nonempty writes in one Iceberg REST transaction.
    /// Never fall back to separate commits. On an ambiguous response inspect
    /// the original evidence before attempting any further writes.
    pub async fn commit_atomic(&self, writes: &[PreparedWrite]) -> Result<Vec<StatementResult>> {
        let mut seen = std::collections::BTreeSet::new();
        if !(2..=16).contains(&writes.len()) {
            return Err(EngineError::unsupported("Expected 2 to 16 writes"));
        }
        let mut changes = Vec::new();
        for w in writes {
            if !seen.insert((&w.namespace, &w.table)) || w.snapshot_id.is_none() {
                return Err(EngineError::unsupported(
                    "Expected one changed snapshot per table",
                ));
            }
            let body = w
                .body
                .as_ref()
                .ok_or_else(|| EngineError::unsupported("Empty atomic write"))?;
            changes.push(
                serde_json::json!({"identifier":{"namespace":[w.namespace],"name":w.table},
                "requirements":body.requirements,"updates":body.updates}),
            );
        }
        let response = self.rest.commit_tables(changes).await.ok();
        check_atomic_response(response)?;
        Ok(writes.iter().map(|w| w.result(w.snapshot_id)).collect())
    }

    /// 準備した書き込みを送り、応答を文の結果にする。`idempotency_key` を省くと、カタログが冪等キーの
    /// 有効期間を広告していれば、証跡から作ったキーを付ける。
    pub async fn commit_prepared(
        &self,
        w: &PreparedWrite,
        idempotency_key: Option<&str>,
    ) -> Result<StatementResult> {
        match self.send_prepared(w, idempotency_key).await? {
            None => Ok(w.result(None)),
            Some(resp) => match commit_outcome(&resp) {
                CommitOutcome::Committed => Ok(w.result(w.snapshot_id)),
                CommitOutcome::Rejected => Err(EngineError::new(
                    ErrorCode::CommitConflict,
                    format!(
                        "the table changed before the statement was committed: {}",
                        resp.body
                    ),
                )),
                CommitOutcome::Unknown => Err(EngineError::new(
                    ErrorCode::OperationOutcomeUnknown,
                    format!(
                        "the commit outcome is unknown ({}): {}",
                        resp.status, resp.body
                    ),
                )),
            },
        }
    }

    /// 準備した書き込みのコミットの本文を送る（成否の判断は呼び出し側）。本文がなければ（変更なし）`None`。
    pub async fn send_prepared(
        &self,
        w: &PreparedWrite,
        idempotency_key: Option<&str>,
    ) -> Result<Option<CommitResponse>> {
        let Some(body) = &w.body else {
            return Ok(None);
        };
        let default_key = self
            .idempotency_key_lifetime()
            .map(|_| w.evidence.idempotency_key());
        let key = idempotency_key.map(String::from).or(default_key);
        Ok(Some(
            self.rest
                .commit(
                    &w.namespace,
                    &w.table,
                    body.requirements.clone(),
                    body.updates.clone(),
                    key.as_deref(),
                )
                .await?,
        ))
    }

    /// 本文をそのまま送る（台帳に保存した不変の要求本文の送信）。
    pub async fn send_body(
        &self,
        namespace: &str,
        table: &str,
        body: &CommitBody,
        idempotency_key: Option<&str>,
    ) -> Result<CommitResponse> {
        self.rest
            .commit(
                namespace,
                table,
                body.requirements.clone(),
                body.updates.clone(),
                idempotency_key,
            )
            .await
    }

    fn resolve_table<'a>(
        &'a self,
        b: &'a Binding,
        provider: Arc<PinnedTable>,
        report: &'a VersionReport,
    ) -> futures::future::BoxFuture<'a, Result<ResolvedTable>> {
        Box::pin(async move {
            let mut column_types = crate::variant::binding_column_types(b);
            if b.history.is_some() {
                let metadata = provider.table().metadata();
                let current = b
                    .schema_id
                    .and_then(|id| metadata.schema_by_id(id))
                    .unwrap_or_else(|| metadata.current_schema());
                let historical = provider.iceberg_schema();
                column_types = column_types
                    .into_iter()
                    .map(|(name, ty)| {
                        let mapped = current
                            .as_struct()
                            .fields()
                            .iter()
                            .find(|f| f.name == name)
                            .and_then(|f| {
                                historical
                                    .as_struct()
                                    .fields()
                                    .iter()
                                    .find(|h| h.id == f.id)
                            })
                            .map(|f| f.name.clone());
                        (mapped.unwrap_or(name), ty)
                    })
                    .collect();
            }
            let policies = match &b.policies {
                None => ResolvedPolicies {
                    column_types,
                    ..ResolvedPolicies::none()
                },
                Some(p) => {
                    let mut policies = ResolvedPolicies {
                        row_access: p.row_access.clone(),
                        masks: p.masks.clone(),
                        mapping: Vec::with_capacity(p.mapping.len()),
                        column_types,
                    };
                    if b.history.is_some() {
                        crate::time_travel::bind_policies(&provider, b, &mut policies)?;
                    }
                    for m in &p.mapping {
                        let t = report.pin(self, m).await?;
                        record_mapping(report, m, t.version())?;
                        push_version(
                            report,
                            format!("{} policy mapping {}", b.name, m.name),
                            t.version(),
                        );
                        policies
                            .mapping
                            .push(self.resolve_table(m, Arc::new(t), report).await?);
                    }
                    policies
                }
            };
            let provider = crate::formats::timestamp_view(provider, &b.timestamp_zones)?;
            Ok(ResolvedTable {
                name: b.name.clone(),
                provider,
                policies,
                origin: binding_origin(b),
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
            if v.metadata.is_some() {
                return Err(EngineError::unsupported("System views cannot be nested"));
            }
            let mut tables = Vec::with_capacity(v.bindings.len());
            for b in &v.bindings {
                let t = report.pin(self, b).await?;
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
            let types = crate::variant::TypeCatalog::from_scope(&v.bindings, &v.views);
            let column_types = crate::variant::view_column_types(&v.sql, &v.column_types, &types);
            let sql = if v.sql.trim().is_empty() {
                v.sql.clone()
            } else {
                crate::variant::rewrite_sql_typed(&v.sql, &types)?
            };
            let row_access = match &v.row_access {
                None => None,
                Some(spec) => {
                    let mut mapping = Vec::with_capacity(v.row_access_mapping.len());
                    for m in &v.row_access_mapping {
                        let t = report.pin(self, m).await?;
                        record_mapping(report, m, t.version())?;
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
            let origin = if v.bindings.iter().any(|b| b.namespace == "__audit__") {
                Origin::Internal
            } else {
                Origin::Managed
            };
            Ok(ResolvedView {
                name: v.name.clone(),
                sql,
                secure: v.secure,
                visible: v.visible,
                tables,
                views,
                row_access,
                column_types,
                origin,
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
        let _ticket = crate::runtime::admit().await;
        let mut stmt = parse_one(sql)?;
        let types = crate::variant::TypeCatalog::empty();
        crate::vector::rewrite_statement(&mut stmt)?;
        crate::variant::rewrite_statement(&mut stmt, &types)?;
        let query_types = infer_query_logical_types(&stmt, &types)?;
        let target_name = write_target(&stmt)?;
        let tables = pinned
            .iter()
            .map(|(n, t)| ResolvedTable {
                name: n.clone(),
                provider: Arc::new(t.clone()),
                policies: ResolvedPolicies::none(),
                origin: Origin::Managed,
            })
            .collect();
        let target = target_name.as_deref().and_then(|name| {
            pinned.iter().find(|(n, _)| n == name).map(|(n, t)| {
                let ident = t.table().identifier();
                WriteTarget {
                    timestamp_zones: vec![],
                    string_limits: vec![],
                    variants: vec![],
                    name: n.clone(),
                    namespace: ident.namespace().as_ref().join("."),
                    table: ident.name().to_string(),
                    pinned: t.clone(),
                    policies: ResolvedPolicies::none(),
                    wap_branch: None,
                }
            })
        });
        let versions = pinned
            .iter()
            .map(|(n, t)| (n.clone(), t.version()))
            .collect();
        let resolved = Resolved {
            tables,
            streams: Vec::new(),
            views: Vec::new(),
            security: SecurityContext::default(),
        };
        match run_statement(
            stmt,
            &resolved,
            target_name.as_deref(),
            target.as_ref(),
            versions,
            evidence,
            query_types,
            None,
        )
        .await?
        {
            Prepared::Done(r) => Ok(r),
            Prepared::Write(w) => self.commit_prepared(&w, None).await,
        }
    }

    /// Merge-on-Readの等値削除をコミットする（`column` の値が `values` の行を消す）。ShirokumaLHの書き込みは
    /// Copy-on-Writeで、削除ファイルを書かない。他のエンジンが書いた削除ファイルのある表を書き換えても、削除済みの
    /// 行が復活しないことを確かめるために使う（仕様書 §8.4）。
    pub async fn commit_equality_deletes(
        &self,
        namespace: &str,
        table: &str,
        column: &str,
        values: ArrayRef,
        evidence: Evidence,
    ) -> Result<i64> {
        use iceberg::arrow::arrow_schema_to_schema;
        use iceberg::spec::DataFileFormat;
        use iceberg::writer::base_writer::equality_delete_writer::{
            EqualityDeleteFileWriterBuilder, EqualityDeleteWriterConfig,
        };
        use iceberg::writer::file_writer::ParquetWriterBuilder;
        use iceberg::writer::file_writer::location_generator::{
            DefaultFileNameGenerator, DefaultLocationGenerator,
        };
        use iceberg::writer::file_writer::rolling_writer::RollingFileWriterBuilder;
        use iceberg::writer::{IcebergWriter, IcebergWriterBuilder};

        let t = self.load(namespace, table).await?;
        let schema = t.metadata().current_schema().clone();
        let hidden = crate::row_identity::field_id(t.metadata())?;
        let field = schema
            .as_struct()
            .fields()
            .iter()
            .find(|f| f.name == column && Some(f.id) != hidden)
            .ok_or_else(|| EngineError::new(ErrorCode::ObjectNotFound, "no such column"))?;
        let config = EqualityDeleteWriterConfig::new(vec![field.id], schema.clone())?;
        let delete_schema = Arc::new(arrow_schema_to_schema(config.projected_arrow_schema_ref())?);
        let parquet = ParquetWriterBuilder::new(Default::default(), delete_schema);
        let rolling = RollingFileWriterBuilder::new_with_default_file_size(
            parquet,
            t.file_io().clone(),
            DefaultLocationGenerator::new(t.metadata())?,
            DefaultFileNameGenerator::new(
                format!("{}-eqdel", crate::snapshot::operation_tag(&evidence)),
                None,
                DataFileFormat::Parquet,
            ),
        );
        let mut writer = EqualityDeleteFileWriterBuilder::new(rolling, config)
            .build(None)
            .await?;
        let arrow = Arc::new(schema_to_arrow_schema(&schema)?);
        let n = values.len();
        let cols: Vec<ArrayRef> = arrow
            .fields()
            .iter()
            .map(|f| {
                if f.name() == column {
                    cast_with_options(&values, f.data_type(), &CastOptions::default())
                        .map_err(EngineError::from)
                } else {
                    Ok(new_null_array(f.data_type(), n))
                }
            })
            .collect::<Result<_>>()?;
        writer.write(RecordBatch::try_new(arrow, cols)?).await?;
        let deletes = writer.close().await?;
        let built = build_commit(
            &t,
            SnapshotChange {
                added_deletes: deletes,
                ..Default::default()
            },
            &evidence,
            "equality-delete",
        )
        .await?;
        let resp = self.send_body(namespace, table, &built.body, None).await?;
        if commit_outcome(&resp) != CommitOutcome::Committed {
            return Err(EngineError::internal(format!(
                "equality delete commit failed ({}): {}",
                resp.status, resp.body
            )));
        }
        Ok(built.snapshot_id)
    }

    /// 書き込みの借用に登録するプレフィックス（データファイルとマニフェスト。仕様書 §7.4）。
    pub async fn write_prefixes(
        &self,
        namespace: &str,
        table: &str,
        evidence: &Evidence,
    ) -> Result<Vec<String>> {
        let t = self.load(namespace, table).await?;
        Ok(crate::snapshot::write_prefixes(&t, evidence))
    }

    /// 証跡を探す（仕様書 §3.6.3、§3.6.4の1）。スナップショットのsummaryか、テーブルのプロパティに証跡があれば、
    /// その子要求が確定した版を返す。版は証跡から決める（後のコミットの版ではない）。
    pub async fn find_evidence(
        &self,
        namespace: &str,
        table: &str,
        evidence: &Evidence,
    ) -> Result<Option<PinnedVersion>> {
        let t = match self.load(namespace, table).await {
            Ok(t) => t,
            Err(e) if e.code == ErrorCode::ObjectNotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let metadata = t.metadata();
        let key = evidence.key();
        let uuid = metadata.uuid().to_string();
        for snap in metadata.snapshots() {
            if snap.summary().additional_properties.contains_key(&key) {
                return Ok(Some(PinnedVersion {
                    table_uuid: uuid,
                    snapshot_id: Some(snap.snapshot_id()),
                    schema_id: snap
                        .schema_id()
                        .unwrap_or_else(|| metadata.current_schema().schema_id()),
                }));
            }
        }
        if let Some(recorded) = metadata.properties().get(&key) {
            return Ok(Some(parse_schema_evidence(recorded, uuid)?));
        }
        Ok(None)
    }

    /// 列の追加の本文を作る（送らない）。追加する列は省略可能（既存の行はNULL）。
    pub async fn prepare_add_column(
        &self,
        namespace: &str,
        table: &str,
        column: &ColumnSpec,
        expected_schema_id: i32,
        evidence: Evidence,
    ) -> Result<PreparedSchemaChange> {
        let current = self.load(namespace, table).await?;
        let metadata = current.metadata();
        let schema = metadata.current_schema();
        if schema.schema_id() != expected_schema_id {
            return Err(EngineError::new(
                ErrorCode::CatalogVersionChanged,
                "the table schema changed after the statement started",
            ));
        }
        if !column.nullable {
            // 既存の行に値がないので、NOT NULL の列は（既定値の指定とともに）段階1で扱う。
            return Err(EngineError::unsupported(
                "adding a NOT NULL column is not supported yet",
            ));
        }
        if schema
            .as_struct()
            .fields()
            .iter()
            .any(|f| f.name == column.name)
        {
            return Err(EngineError::new(
                ErrorCode::ObjectAlreadyExists,
                format!("column {} already exists", column.name),
            ));
        }
        let field_id = metadata.last_column_id() + 1;
        let mut next_element_id = field_id
            .checked_add(1)
            .ok_or_else(|| EngineError::internal("field id overflow"))?;
        let field_type = iceberg_type_with_next_id(&column.logical_type, &mut next_element_id)?;
        let mut fields: Vec<_> = schema.as_struct().fields().to_vec();
        fields.push(Arc::new(NestedField::optional(
            field_id,
            &column.name,
            field_type,
        )));
        self.schema_change(
            namespace,
            table,
            &current,
            fields,
            "add-column",
            evidence,
            Some((field_id, column.name.clone())),
            None,
        )
    }

    /// 列の削除の本文を作る（送らない）。データファイルの値は消さない（古い版で読める）。
    pub async fn prepare_drop_column(
        &self,
        namespace: &str,
        table: &str,
        column: &str,
        expected_schema_id: i32,
        evidence: Evidence,
    ) -> Result<PreparedSchemaChange> {
        let current = self.load(namespace, table).await?;
        let metadata = current.metadata();
        let schema = metadata.current_schema();
        if schema.schema_id() != expected_schema_id {
            return Err(EngineError::new(
                ErrorCode::CatalogVersionChanged,
                "the table schema changed after the statement started",
            ));
        }
        let hidden = crate::row_identity::field_id(metadata)?;
        let field = schema
            .as_struct()
            .fields()
            .iter()
            .find(|f| f.name == column && Some(f.id) != hidden)
            .cloned()
            .ok_or_else(|| {
                EngineError::new(
                    ErrorCode::ObjectNotFound,
                    format!("column {column} does not exist"),
                )
            })?;
        if schema.identifier_field_ids().any(|id| id == field.id) {
            return Err(EngineError::unsupported(
                "an identifier column cannot be dropped",
            ));
        }
        if metadata.default_sort_order().fields.iter().any(|sort| {
            sort.source_id == field.id || clustering_source(&field) == Some(sort.source_id)
        }) {
            return Err(EngineError::unsupported(
                "a clustering key column cannot be dropped; drop the clustering key first",
            ));
        }
        if schema.as_struct().fields().len() == 1 + usize::from(hidden.is_some()) {
            return Err(EngineError::unsupported(
                "the last column cannot be dropped",
            ));
        }
        let fields: Vec<_> = schema
            .as_struct()
            .fields()
            .iter()
            .filter(|f| f.id != field.id)
            .cloned()
            .collect();
        self.schema_change(
            namespace,
            table,
            &current,
            fields,
            "drop-column",
            evidence,
            None,
            Some(field.id),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn schema_change(
        &self,
        namespace: &str,
        table: &str,
        current: &Table,
        fields: Vec<Arc<NestedField>>,
        kind: &str,
        evidence: Evidence,
        added: Option<(i32, String)>,
        dropped: Option<i32>,
    ) -> Result<PreparedSchemaChange> {
        let metadata = current.metadata();
        let schema = metadata.current_schema();
        let new_id = metadata
            .schemas_iter()
            .map(|s| s.schema_id())
            .max()
            .unwrap_or(0)
            + 1;
        let new_schema = Schema::builder()
            .with_schema_id(new_id)
            .with_fields(fields)
            .with_identifier_field_ids(schema.identifier_field_ids())
            .build()?;
        // Reversing nullability can restore an existing schema. Name that exact
        // schema in both the REST update and the evidence, including its field IDs.
        let existing = metadata
            .schemas_iter()
            .filter(|s| {
                matches!(kind, "set-not-null" | "drop-not-null")
                    && s.as_struct() == new_schema.as_struct()
                    && s.identifier_field_ids()
                        .eq(new_schema.identifier_field_ids())
            })
            .map(|s| s.schema_id())
            .min();
        let snapshot = metadata.current_snapshot_id();
        let version = PinnedVersion {
            table_uuid: metadata.uuid().to_string(),
            snapshot_id: snapshot,
            schema_id: existing.unwrap_or(new_id),
        };
        let requirements = json!([
            { "type": "assert-table-uuid", "uuid": metadata.uuid().to_string() },
            { "type": "assert-current-schema-id", "current-schema-id": schema.schema_id() },
            { "type": "assert-last-assigned-field-id", "last-assigned-field-id": metadata.last_column_id() },
            { "type": "assert-ref-snapshot-id", "ref": "main", "snapshot-id": snapshot },
        ]);
        let mut add_schema =
            json!({ "action": "add-schema", "schema": serde_json::to_value(&new_schema)? });
        if let Some((field_id, _)) = &added {
            let highest = metadata
                .last_column_id()
                .max(new_schema.highest_field_id())
                .max(*field_id);
            add_schema["last-column-id"] = json!(highest);
        }
        let mut updates = Vec::new();
        if existing.is_none() {
            updates.push(add_schema);
        }
        updates
            .push(json!({ "action": "set-current-schema", "schema-id": existing.unwrap_or(-1) }));
        updates.push(json!({ "action": "set-properties", "updates": { evidence.key(): schema_evidence(kind, &version) } }));
        let updates = json!(updates);
        Ok(PreparedSchemaChange {
            namespace: namespace.to_string(),
            table: table.to_string(),
            evidence,
            body: CommitBody {
                requirements,
                updates,
            },
            version,
            added,
            dropped,
        })
    }

    /// 確定した証跡（`shirokuma.op.*` のテーブルのプロパティ）を消す（仕様書 §3.6.3の掃除）。`removable` が真を
    /// 返すキーだけを、まとめて1回のメタデータのコミットで消す。掃除は新しい証跡を作らない。消した証跡を返す。
    pub async fn cleanup_evidence(
        &self,
        namespace: &str,
        table: &str,
        removable: &dyn Fn(&Evidence) -> bool,
    ) -> Result<Vec<Evidence>> {
        let current = self.load(namespace, table).await?;
        let metadata = current.metadata();
        let keys: Vec<String> = metadata
            .properties()
            .keys()
            .filter(|k| Evidence::parse_key(k).is_some_and(|e| removable(&e)))
            .cloned()
            .collect();
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let requirements = json!([
            { "type": "assert-table-uuid", "uuid": metadata.uuid().to_string() },
        ]);
        let updates = json!([{ "action": "remove-properties", "removals": keys }]);
        let resp = self
            .rest
            .commit(namespace, table, requirements, updates, None)
            .await?;
        if commit_outcome(&resp) != CommitOutcome::Committed {
            return Err(EngineError::internal(format!(
                "evidence cleanup failed ({}): {}",
                resp.status, resp.body
            )));
        }
        Ok(keys.iter().filter_map(|k| Evidence::parse_key(k)).collect())
    }

    /// テーブルUUIDと、テーブルのプロパティに残っている証跡。
    pub async fn evidence_keys(
        &self,
        namespace: &str,
        table: &str,
    ) -> Result<(String, Vec<Evidence>)> {
        let current = self.load(namespace, table).await?;
        let metadata = current.metadata();
        let keys = metadata
            .properties()
            .keys()
            .filter_map(|k| Evidence::parse_key(k))
            .collect();
        Ok((metadata.uuid().to_string(), keys))
    }

    /// テーブルのプロパティのうち、証跡（`shirokuma.op.*`）の件数とバイト数。
    pub async fn evidence_footprint(&self, namespace: &str, table: &str) -> Result<(usize, usize)> {
        let current = self.load(namespace, table).await?;
        let mut count = 0;
        let mut bytes = 0;
        for (k, v) in current.metadata().properties() {
            if k.starts_with(Evidence::PREFIX) {
                count += 1;
                bytes += k.len() + v.len();
            }
        }
        Ok((count, bytes))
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
        let hidden = crate::row_identity::field_id(metadata)?;
        if schema
            .as_struct()
            .fields()
            .iter()
            .any(|f| Some(f.id) == hidden && (f.name == from || f.name == to))
        {
            return Err(EngineError::new(
                ErrorCode::ObjectNotFound,
                "Invalid column name.",
            ));
        }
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

    /// 列の構造を変える（メタデータだけのコミット）。同じコミットで証跡のプロパティを書き、`Idempotency-Key` を付ける。
    /// `expected_schema_id` を与えれば、Iceberg側の現在のschema IDと違うときに `CATALOG_VERSION_CHANGED`。
    /// 同じ証跡がすでにあれば（応答を失った再試行）、記録した版を返す。
    pub async fn change_columns(
        &self,
        namespace: &str,
        table: &str,
        change: &ColumnChangeSpec,
        expected_schema_id: Option<i32>,
        evidence: Evidence,
    ) -> Result<ColumnChangeResult> {
        self.column_step(
            namespace,
            table,
            change,
            expected_schema_id,
            evidence,
            ColumnMode::Legacy,
        )
        .await
    }

    /// Prepare validates without writing. Inspect only reads the original commit property.
    #[allow(clippy::too_many_arguments)]
    pub async fn column_step(
        &self,
        namespace: &str,
        table: &str,
        change: &ColumnChangeSpec,
        expected_schema_id: Option<i32>,
        evidence: Evidence,
        mode: ColumnMode,
    ) -> Result<ColumnChangeResult> {
        let current = self.load(namespace, table).await?;
        let metadata = current.metadata();
        let table_uuid = metadata.uuid().to_string();
        if let ColumnMode::Commit(uuid)
        | ColumnMode::CommitChecked { uuid, .. }
        | ColumnMode::Inspect(uuid) = &mode
            && uuid != &table_uuid
        {
            return Err(EngineError::new(
                ErrorCode::CatalogVersionChanged,
                "Column target changed",
            ));
        }
        // Keep i64 snapshot IDs out of JavaScript numbers. An empty table is a distinct pin.
        let pin = |snapshot: Option<i64>| {
            matches!(change, ColumnChangeSpec::SetNotNull { .. })
                .then(|| snapshot.map_or_else(|| "empty".into(), |id| id.to_string()))
        };
        let checked_snapshot = pin(metadata.current_snapshot_id());
        let added_id = |schema: &Schema| match change {
            ColumnChangeSpec::Add { column } => schema
                .as_struct()
                .fields()
                .iter()
                .find(|f| f.name == column.name)
                .map(|f| f.id),
            _ => None,
        };
        if let Some(recorded) = metadata.properties().get(&evidence.key()) {
            let version = parse_schema_evidence(recorded, metadata.uuid().to_string())?;
            let added = metadata
                .schema_by_id(version.schema_id)
                .and_then(|s| added_id(s));
            if matches!(mode, ColumnMode::Prepare)
                || (mode != ColumnMode::Legacy
                    && (metadata.current_schema().schema_id() != version.schema_id
                        || (matches!(change, ColumnChangeSpec::Add { .. }) && added.is_none())))
            {
                return Err(EngineError::new(
                    ErrorCode::OperationOutcomeUnknown,
                    "Stale column evidence",
                ));
            }
            return Ok(ColumnChangeResult {
                table_uuid,
                checked_snapshot: pin(version.snapshot_id),
                schema_id: version.schema_id,
                added_field_id: added,
                base_schema_id: None,
            });
        }
        if matches!(mode, ColumnMode::Inspect(_)) {
            return Err(EngineError::new(
                ErrorCode::OperationOutcomeUnknown,
                "No column commit evidence",
            ));
        }
        let schema = metadata.current_schema();
        let base = Some(schema.schema_id());
        if expected_schema_id.is_some_and(|e| e != schema.schema_id()) {
            return Err(EngineError::new(
                ErrorCode::CatalogVersionChanged,
                "the table schema changed after the statement started",
            ));
        }
        let fields = schema.as_struct().fields();
        let hidden = crate::row_identity::field_id(metadata)?;
        let find = |name: &str| {
            fields
                .iter()
                .find(|f| f.name == name && Some(f.id) != hidden)
                .ok_or_else(|| {
                    EngineError::new(
                        ErrorCode::ObjectNotFound,
                        format!("column {name} does not exist"),
                    )
                })
        };
        let absent = |name: &str| {
            if fields.iter().any(|f| f.name == name) {
                Err(EngineError::new(
                    ErrorCode::ObjectAlreadyExists,
                    format!("column {name} already exists"),
                ))
            } else {
                Ok(())
            }
        };
        let mut added = None;
        let (kind, new_fields): (&str, Option<Vec<Arc<NestedField>>>) = match change {
            ColumnChangeSpec::Add { column } => {
                if !column.nullable {
                    return Err(EngineError::unsupported(
                        "adding a NOT NULL column is not supported yet",
                    ));
                }
                absent(&column.name)?;
                let field_id = metadata.last_column_id() + 1;
                added = Some((field_id, column.name.clone()));
                let mut next_element_id = field_id
                    .checked_add(1)
                    .ok_or_else(|| EngineError::internal("field id overflow"))?;
                let field_type =
                    iceberg_type_with_next_id(&column.logical_type, &mut next_element_id)?;
                let mut out = fields.to_vec();
                out.push(Arc::new(NestedField::optional(
                    field_id,
                    &column.name,
                    field_type,
                )));
                ("add-column", Some(out))
            }
            ColumnChangeSpec::Drop { columns } => {
                let mut ids = Vec::new();
                for c in columns {
                    let f = find(c)?;
                    if schema.identifier_field_ids().any(|id| id == f.id) {
                        return Err(EngineError::unsupported(
                            "an identifier column cannot be dropped",
                        ));
                    }
                    if metadata.default_sort_order().fields.iter().any(|sort| {
                        sort.source_id == f.id || clustering_source(f) == Some(sort.source_id)
                    }) {
                        return Err(EngineError::unsupported(
                            "a clustering key column cannot be dropped; drop the clustering key first",
                        ));
                    }
                    ids.push(f.id);
                }
                let out: Vec<_> = fields
                    .iter()
                    .filter(|f| !ids.contains(&f.id))
                    .cloned()
                    .collect();
                if out.iter().all(|f| Some(f.id) == hidden) {
                    return Err(EngineError::unsupported(
                        "the last column cannot be dropped",
                    ));
                }
                ("drop-column", Some(out))
            }
            ColumnChangeSpec::Rename { from, to } => {
                find(from)?;
                absent(to)?;
                let out = fields
                    .iter()
                    .map(|f| {
                        if &f.name == from {
                            let mut g = (**f).clone();
                            g.name = to.clone();
                            Arc::new(g)
                        } else {
                            Arc::clone(f)
                        }
                    })
                    .collect();
                ("rename-column", Some(out))
            }
            ColumnChangeSpec::SetType {
                column,
                logical_type,
            } => {
                let f = find(column)?;
                let new_type = iceberg_type(logical_type)?;
                let same_logical_vector =
                    crate::vector_storage::is_vector_iceberg_type(&f.field_type)
                        && crate::vector_storage::is_vector_iceberg_type(&new_type);
                use iceberg::spec::PrimitiveType;
                let same_offset = logical_type
                    .split('(')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .eq_ignore_ascii_case("TIMESTAMP_TZ")
                    && matches!(f.field_type.as_ref(), Type::Struct(s) if matches!(s.fields(), [utc,offset]
                        if utc.name=="__lh_utc_us" && offset.name=="__lh_offset_minutes"
                        && *utc.field_type==Type::Primitive(PrimitiveType::Timestamptz)
                        && *offset.field_type==Type::Primitive(PrimitiveType::Int)));
                if *f.field_type == new_type || same_logical_vector || same_offset {
                    // 論理型だけの変更（文字列の長さ、VECTORの次元など）。Iceberg側は変えない。
                    ("set-type", None)
                } else {
                    use iceberg::spec::{PrimitiveType, Type};
                    let promotable = matches!(
                        (&*f.field_type, &new_type),
                        (
                            Type::Primitive(PrimitiveType::Decimal { precision: p1, scale: s1 }),
                            Type::Primitive(PrimitiveType::Decimal { precision: p2, scale: s2 }),
                        ) if s1 == s2 && p2 >= p1
                    ) || matches!(
                        (&*f.field_type, &new_type),
                        (
                            Type::Primitive(PrimitiveType::Int),
                            Type::Primitive(PrimitiveType::Long)
                        ) | (
                            Type::Primitive(PrimitiveType::Float),
                            Type::Primitive(PrimitiveType::Double)
                        )
                    );
                    if !promotable {
                        return Err(EngineError::new(
                            ErrorCode::InvalidParameterValue,
                            format!("cannot change the type of column {column} to {logical_type}"),
                        ));
                    }
                    let out = fields
                        .iter()
                        .map(|g| {
                            if g.id == f.id {
                                let mut h = (**g).clone();
                                h.field_type = Box::new(new_type.clone());
                                Arc::new(h)
                            } else {
                                Arc::clone(g)
                            }
                        })
                        .collect();
                    ("set-type", Some(out))
                }
            }
            ColumnChangeSpec::DropNotNull { column } | ColumnChangeSpec::SetNotNull { column } => {
                let f = find(column)?;
                let required = matches!(change, ColumnChangeSpec::SetNotNull { .. });
                let kind = if required {
                    "set-not-null"
                } else {
                    "drop-not-null"
                };
                if required && !f.required {
                    match &mode {
                        ColumnMode::CommitChecked { snapshot, .. }
                            if Some(snapshot) == checked_snapshot.as_ref() => {}
                        ColumnMode::Prepare | ColumnMode::Legacy => {
                            PinnedTable::pin(current.clone(), None, None)?
                                .validate_not_null(column)
                                .await?;
                        }
                        _ => {
                            return Err(EngineError::new(
                                ErrorCode::CatalogVersionChanged,
                                "Table changed after NOT NULL validation",
                            ));
                        }
                    }
                }
                if required == f.required {
                    (kind, None)
                } else {
                    let out = fields
                        .iter()
                        .map(|g| {
                            if g.id == f.id {
                                let mut h = (**g).clone();
                                h.required = required;
                                Arc::new(h)
                            } else {
                                Arc::clone(g)
                            }
                        })
                        .collect();
                    (kind, Some(out))
                }
            }
        };
        let Some(new_fields) = new_fields else {
            return Ok(ColumnChangeResult {
                table_uuid,
                checked_snapshot,
                schema_id: schema.schema_id(),
                added_field_id: None,
                base_schema_id: base,
            });
        };
        let prepared = self.schema_change(
            namespace, table, &current, new_fields, kind, evidence, added, None,
        )?;
        if mode == ColumnMode::Prepare {
            return Ok(ColumnChangeResult {
                table_uuid,
                checked_snapshot,
                schema_id: prepared.version.schema_id,
                added_field_id: prepared.added.map(|(id, _)| id),
                base_schema_id: base,
            });
        }
        let key = prepared.evidence.idempotency_key();
        let resp = self
            .rest
            .commit(
                namespace,
                table,
                prepared.body.requirements.clone(),
                prepared.body.updates.clone(),
                Some(&key),
            )
            .await?;
        if mode != ColumnMode::Legacy {
            match commit_outcome(&resp) {
                CommitOutcome::Rejected => {
                    return Err(EngineError::new(
                        ErrorCode::CatalogVersionChanged,
                        "Column commit rejected",
                    ));
                }
                CommitOutcome::Unknown => {
                    return Err(EngineError::new(
                        ErrorCode::OperationOutcomeUnknown,
                        "Column commit outcome unknown",
                    ));
                }
                CommitOutcome::Committed => {}
            }
        }
        match resp.status {
            200..=299 => {}
            409 => {
                return Err(EngineError::new(
                    ErrorCode::CatalogVersionChanged,
                    format!(
                        "the table changed before the column change was committed: {}",
                        resp.body
                    ),
                ));
            }
            s => {
                return Err(EngineError::internal(format!(
                    "column change commit failed ({s}): {}",
                    resp.body
                )));
            }
        }
        let new_id = prepared.version.schema_id;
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
        Ok(ColumnChangeResult {
            table_uuid,
            checked_snapshot,
            schema_id: new_id,
            added_field_id: prepared.added.map(|(id, _)| id),
            base_schema_id: base,
        })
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

/// 列の変更の証跡の値（`<種類> schema-id=N snapshot-id=S`）。この操作のコミットの版を記録する。
fn schema_evidence(kind: &str, v: &PinnedVersion) -> String {
    match v.snapshot_id {
        Some(s) => format!("{kind} schema-id={} snapshot-id={s}", v.schema_id),
        None => format!("{kind} schema-id={} snapshot-id=none", v.schema_id),
    }
}

fn parse_schema_evidence(value: &str, table_uuid: String) -> Result<PinnedVersion> {
    parse_rename_evidence(value, table_uuid)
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
    if let Some(n) = crate::runtime::target_partitions() {
        config = config.with_target_partitions(n);
    }
    let opts = config.options_mut();
    opts.execution.spill_compression = crate::runtime::spill_compression();
    opts.sql_parser.dialect = datafusion::config::Dialect::Snowflake;
    // 識別子の正規化（引用符なしは大文字。仕様書 §3.4）は計画11の crates/sql で入れる。ここでは書いたまま扱う。
    opts.sql_parser.enable_ident_normalization = false;
    // 小数を含む数値リテラルを浮動小数点に変換せず、十進数として桁を保つ。
    opts.sql_parser.parse_float_as_decimal = true;
    // 数値演算の規則は、DataFusionの型の強制（AVG の引数を浮動小数点にするなど）より前に置く。
    let mut rules = Analyzer::new().rules;
    let at = rules
        .iter()
        .position(|r| r.name() == datafusion::optimizer::AnalyzerRule::name(&TypeCoercion::new()))
        .unwrap_or(rules.len());
    rules.insert(at, Arc::new(NumericRules(security.formats.clone())));
    let mut state = SessionStateBuilder::new()
        .with_config(config)
        .with_runtime_env(crate::runtime::env())
        .with_default_features()
        .with_analyzer_rules(rules)
        .with_type_planner(Arc::new(crate::numeric::SnowflakeTypePlanner))
        .with_query_planner(Arc::new(ShirokumaQueryPlanner));
    state
        .expr_planners()
        .get_or_insert_with(Vec::new)
        .insert(0, Arc::new(crate::numeric::WideProduct));
    let state = state.build();
    let ctx = SessionContext::new_with_state(state);
    crate::visibility::register(&ctx);
    crate::context::register(&ctx, security);
    crate::variant::register(&ctx);
    crate::vector::register(&ctx);
    crate::functions::register(&ctx, security);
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

#[derive(Default)]
struct ReadVersions {
    versions: Vec<(String, PinnedVersion)>,
    mappings: Vec<MappingPin>,
}

#[derive(Default)]
struct VersionReport {
    reads: std::sync::Mutex<ReadVersions>,
    tables: Option<crate::time_travel::Tables>,
}

impl VersionReport {
    async fn pin(&self, engine: &Engine, binding: &Binding) -> Result<PinnedTable> {
        match &self.tables {
            Some(tables) => tables.pin(binding),
            None => engine.pin(binding).await,
        }
    }
}

fn record_mapping(report: &VersionReport, binding: &Binding, version: PinnedVersion) -> Result<()> {
    report
        .reads
        .lock()
        .map_err(|_| EngineError::internal("invalid version report"))?
        .mappings
        .push(MappingPin {
            namespace: binding.namespace.clone(),
            table: binding.table.clone(),
            version,
        });
    Ok(())
}

fn push_version(report: &VersionReport, name: String, version: PinnedVersion) {
    if let Ok(mut r) = report.reads.lock() {
        r.versions.push((name, version));
    }
}

/// 送る前の列の変更（メタデータだけのコミット）。
#[derive(Clone, Debug)]
pub struct PreparedSchemaChange {
    pub namespace: String,
    pub table: String,
    pub evidence: Evidence,
    pub body: CommitBody,
    /// コミットした後の版（新しいschema ID）。
    pub version: PinnedVersion,
    /// 追加した列（field IDと名前）。
    pub added: Option<(i32, String)>,
    /// 削除した列のfield ID。
    pub dropped: Option<i32>,
}

/// 文の準備の結果。
pub enum Prepared {
    /// 問い合わせ・EXPLAINの結果（書き込みなし）。
    Done(StatementResult),
    /// 書き込み。コミットの本文を送る前の状態。
    Write(PreparedWrite),
}

/// 送る前の書き込み。
#[derive(Clone, Debug)]
pub struct PreparedWrite {
    pub namespace: String,
    pub table: String,
    pub table_uuid: String,
    pub evidence: Evidence,
    /// コミットの本文。変更がなければ `None`（コミットしない）。
    pub body: Option<CommitBody>,
    /// コミットするスナップショット。
    pub snapshot_id: Option<i64>,
    /// 書き込みの時点のschema ID。
    pub schema_id: i32,
    /// 結果の列の名前と、変更した行数（`None` なら状態の文字列を返す）。
    pub label: String,
    pub rows: Option<i64>,
    /// MERGE reports inserts, updates and deletes separately.
    pub merge_counts: Option<[i64; 3]>,
    pub pinned: Vec<(String, PinnedVersion)>,
    pub access: Option<String>,
}

impl PreparedWrite {
    /// 文の結果（変更した行数）。
    pub fn result(&self, committed: Option<i64>) -> StatementResult {
        let batch = if let Some(counts) = self.merge_counts {
            let fields = ["inserted", "updated", "deleted"].map(|action| {
                Field::new(format!("number of rows {action}"), DataType::Int64, false)
            });
            let schema = Arc::new(ArrowSchema::new(fields.to_vec()));
            let cols = counts.map(|n| Arc::new(Int64Array::from(vec![n])) as ArrayRef);
            RecordBatch::try_new(schema.clone(), cols.to_vec())
                .unwrap_or_else(|_| RecordBatch::new_empty(schema))
        } else {
            let (schema, column): (SchemaRef, ArrayRef) = match self.rows {
                Some(n) => (
                    Arc::new(ArrowSchema::new(vec![Field::new(
                        self.label.clone(),
                        DataType::Int64,
                        false,
                    )])),
                    Arc::new(Int64Array::from(vec![n])),
                ),
                None => (
                    Arc::new(ArrowSchema::new(vec![Field::new(
                        "status",
                        DataType::Utf8,
                        false,
                    )])),
                    Arc::new(StringArray::from(vec![
                        shirokuma_core::operation::STATEMENT_SUCCEEDED,
                    ])),
                ),
            };
            RecordBatch::try_new(Arc::clone(&schema), vec![column])
                .unwrap_or_else(|_| RecordBatch::new_empty(Arc::clone(&schema)))
        };
        StatementResult {
            schema: batch.schema(),
            batches: vec![batch],
            pinned: self.pinned.clone(),
            mapping_pins: Vec::new(),
            committed_snapshot: committed,
            access: self.access.clone(),
        }
    }
}

/// コミットの応答の解釈（元の要求への直接の応答）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitOutcome {
    Committed,
    /// カタログが要求を拒んだ（要件の不一致、不正な要求、テーブルがない）。何も変わっていない。
    Rejected,
    /// 成否が分からない（5xx、処理中、認証・認可、出所を特定できない応答）。
    Unknown,
}

fn check_atomic_response(response: Option<CommitResponse>) -> Result<()> {
    if let Some(resp) = response {
        match resp.status {
            200 | 204 => return Ok(()),
            409 if matches!(commit_outcome(&resp), CommitOutcome::Rejected) => {
                return Err(EngineError::new(
                    ErrorCode::CommitConflict,
                    "Atomic table requirements changed",
                ));
            }
            400 | 404 | 405 | 501 => {
                return Err(EngineError::unsupported(format!(
                    "Catalog rejected atomic transaction (HTTP {})",
                    resp.status
                )));
            }
            _ => {}
        }
    }
    Err(EngineError::new(
        ErrorCode::OperationOutcomeUnknown,
        "Verify all original transaction snapshots before retrying.",
    ))
}

/// 元の要求への直接の応答を解釈する。`409` は、コミットの要件の不一致だけを拒否とし、
/// 処理中を示す応答などは結果不明とする（仕様書 §3.6.4）。再送の応答の解釈には使わない（計画05b）。
pub fn commit_outcome(resp: &CommitResponse) -> CommitOutcome {
    let error_type = resp
        .body
        .get("error")
        .and_then(|e| e.get("type"))
        .and_then(|t| t.as_str())
        .unwrap_or("");
    match resp.status {
        200..=299 => CommitOutcome::Committed,
        // Iceberg RESTの仕様では `CommitFailedException`。Lakekeeper v0.15.1 は `CatalogCommitConflicts` を返す
        // （docs/measurements/05a-cow-dml.md）。処理中（`RequestInProgress` など）は結果不明のまま。
        409 if matches!(
            error_type,
            "CommitFailedException" | "CatalogCommitConflicts"
        ) =>
        {
            CommitOutcome::Rejected
        }
        400 | 404 => CommitOutcome::Rejected,
        _ => CommitOutcome::Unknown,
    }
}

/// 書き込みの対象（束縛の生の表とポリシー）。
pub struct WriteTarget {
    pub string_limits: Vec<(u32, u32)>,
    pub timestamp_zones: Vec<(u32, String)>,
    pub variants: Vec<(String, String)>,
    pub name: String,
    pub namespace: String,
    pub table: String,
    pub pinned: PinnedTable,
    pub policies: ResolvedPolicies,
    pub wap_branch: Option<String>,
}

impl WriteTarget {
    /// Resolve against the pinned logical schema, including columns added after the hidden row ID.
    fn bounded_strings(&self) -> Result<Vec<(usize, u32)>> {
        if self.string_limits.is_empty() {
            return Ok(vec![]);
        }
        let fields = self.pinned.iceberg_schema().as_struct().fields();
        let positions: HashMap<_, _> = fields
            .iter()
            .enumerate()
            .map(|(pos, f)| (f.id as u32, pos))
            .collect();
        self.string_limits
            .iter()
            .map(|&(id, limit)| {
                let pos = positions.get(&id).ok_or_else(|| {
                    EngineError::new(
                        ErrorCode::CatalogVersionChanged,
                        "The string length constraint no longer matches the target schema.",
                    )
                })?;
                Ok((*pos, limit))
            })
            .collect()
    }
}

/// 監査表だけを内部由来とし、利用者の管理テーブルは名前に依らず追跡する。
fn binding_origin(binding: &Binding) -> Origin {
    if binding.namespace == "__audit__" {
        Origin::Internal
    } else {
        Origin::Managed
    }
}

/// 解決済みの表・ビューと、実行者の文脈。
struct Resolved {
    tables: Vec<ResolvedTable>,
    streams: Vec<crate::stream::StreamEvidence>,
    views: Vec<ResolvedView>,
    security: SecurityContext,
}

impl Resolved {
    async fn session(&self) -> Result<SessionContext> {
        build_session_mode(
            self.security.clone(),
            Scope {
                tables: self.tables.clone(),
                views: self.views.clone(),
            },
            true,
            true,
            true,
        )
        .await
    }

    /// 監査用の参照収集を包まず、ビュー・ポリシーの境界をそのまま DataFusion に見せるセッション。
    /// 実読取のない EXPLAIN で、内部のビュー展開やポリシー境界の表示・秘匿を保つために使う。
    async fn session_untracked(&self) -> Result<SessionContext> {
        build_session_mode(
            self.security.clone(),
            Scope {
                tables: self.tables.clone(),
                views: self.views.clone(),
            },
            false,
            false,
            false,
        )
        .await
    }

    /// 書き込みの対象の生の読み込み（隠れた列付き）を、隠れた名前 `hidden` で足したセッション。ポリシーは対象と
    /// 同じものを掛ける。対象の名前はそのまま通常の包みを指す（利用者の副問い合わせの `*` に隠れた列を出さない）。
    async fn session_with_target(
        &self,
        target: &str,
        hidden: &str,
        provider: Arc<dyn datafusion::catalog::TableProvider>,
    ) -> Result<SessionContext> {
        let mut tables: Vec<ResolvedTable> = self.tables.clone();
        let policies = self
            .tables
            .iter()
            .find(|t| t.name == target)
            .map(|t| t.policies.clone())
            .unwrap_or_else(ResolvedPolicies::none);
        tables.push(ResolvedTable {
            name: hidden.to_string(),
            provider,
            policies,
            origin: Origin::Internal,
        });
        build_session_mode(
            self.security.clone(),
            Scope {
                tables,
                views: self.views.clone(),
            },
            true,
            true,
            true,
        )
        .await
    }
}

/// 計画に渡す前の書き換え（[`ColumnAliases`]）を済ませたSQL。ビューの定義など、文字列のまま計画する箇所で使う。
pub(crate) fn rewrite_sql(sql: &str) -> Result<String> {
    let mut stmt = parse_one(sql)?;
    crate::vector::rewrite_statement(&mut stmt)?;
    crate::variant::rewrite_statement(&mut stmt, &crate::variant::TypeCatalog::empty())?;
    Ok(match stmt {
        DFStatement::Statement(s) => s.to_string(),
        other => other.to_string(),
    })
}

fn attach_access(result: &mut Result<Prepared>, access: Option<String>) {
    if let Some(access) = access {
        match result {
            Ok(Prepared::Done(r)) => r.access = Some(access),
            Ok(Prepared::Write(w)) => w.access = Some(access),
            Err(_) => {}
        }
    }
}

/// ML の入場から入力 SELECT と blocking の学習までを同じ許可で行う。
async fn prepare_ml_with_admission<A, S, F>(
    admission: A,
    select: S,
    ml: &crate::ml::MlAction,
    train: F,
) -> Result<crate::ml::MlOutcome>
where
    A: std::future::Future<Output = crate::runtime::Ticket> + Send,
    S: std::future::Future<Output = Result<Prepared>> + Send,
    F: FnOnce(
            crate::ml::Series,
            usize,
            Vec<crate::ml::ArtifactPin>,
            Vec<crate::ml::ArtifactMappingPin>,
        ) -> Result<Vec<u8>>
        + Send
        + 'static,
{
    let ticket = admission.await;
    crate::cancel::admitted();
    let select = match select.await? {
        Prepared::Done(result) => result,
        Prepared::Write(_) => {
            return Err(EngineError::unsupported(
                "ML operations cannot run a write statement.",
            ));
        }
    };
    match ml {
        crate::ml::MlAction::Train { season_length } => {
            let season_length = usize::try_from(*season_length).map_err(|_| {
                EngineError::new(
                    ErrorCode::InvalidParameterValue,
                    "The ML season_length is out of range.",
                )
            })?;
            let series = crate::ml::extract_series(&select)?;
            let (pinned, mapping_pins) = crate::ml::current_versions(&select);
            let artifact = tokio::task::spawn_blocking(move || {
                let _ticket = ticket;
                train(series, season_length, pinned, mapping_pins)
            })
            .await
            .map_err(|_| {
                EngineError::new(
                    ErrorCode::InvalidParameterValue,
                    "The time series model could not be fitted.",
                )
            })??;
            Ok(crate::ml::MlOutcome::Train { artifact, select })
        }
        crate::ml::MlAction::Forecast { artifact, periods } => {
            let artifact = crate::ml::decode_artifact(artifact)?;
            crate::ml::ensure_versions_match(&artifact, &select)?;
            let _ = crate::ml::extract_series(&select)?;
            let periods = usize::try_from(*periods).map_err(|_| {
                EngineError::new(
                    ErrorCode::InvalidParameterValue,
                    "The ML periods is out of range.",
                )
            })?;
            Ok(crate::ml::MlOutcome::Result(
                crate::ml::build_forecast_result(&artifact, periods, &select)?,
            ))
        }
        crate::ml::MlAction::Anomaly {
            artifact,
            timestamp,
            value,
        } => {
            let artifact = crate::ml::decode_artifact(artifact)?;
            crate::ml::ensure_versions_match(&artifact, &select)?;
            let _ = crate::ml::extract_series(&select)?;
            Ok(crate::ml::MlOutcome::Result(
                crate::ml::build_anomaly_result(&artifact, *timestamp, *value, &select)?,
            ))
        }
        crate::ml::MlAction::TrainClassification | crate::ml::MlAction::Classification { .. } => {
            Err(EngineError::internal(
                "unexpected ML action for time series",
            ))
        }
    }
}

/// 分類の入場から入力 SELECT と blocking の学習までを同じ許可で行う。
async fn prepare_classification_with_admission<A, S, F>(
    admission: A,
    select: S,
    ml: &crate::ml::MlAction,
    train: F,
) -> Result<crate::ml::MlOutcome>
where
    A: std::future::Future<Output = crate::runtime::Ticket> + Send,
    S: std::future::Future<Output = Result<Prepared>> + Send,
    F: FnOnce(
            crate::ml::classification::ClassificationData,
            Vec<crate::ml::ArtifactPin>,
            Vec<crate::ml::ArtifactMappingPin>,
        ) -> Result<Vec<u8>>
        + Send
        + 'static,
{
    let ticket = admission.await;
    crate::cancel::admitted();
    let select = match select.await? {
        Prepared::Done(result) => result,
        Prepared::Write(_) => {
            return Err(EngineError::unsupported(
                "ML operations cannot run a write statement.",
            ));
        }
    };
    match ml {
        crate::ml::MlAction::TrainClassification => {
            let data = crate::ml::classification::extract_classification(&select)?;
            let (pinned, mapping_pins) = crate::ml::current_versions(&select);
            let artifact = tokio::task::spawn_blocking(move || {
                let _ticket = ticket;
                train(data, pinned, mapping_pins)
            })
            .await
            .map_err(|_| {
                EngineError::new(
                    ErrorCode::InvalidParameterValue,
                    "The classification model could not be fitted.",
                )
            })??;
            Ok(crate::ml::MlOutcome::Train { artifact, select })
        }
        crate::ml::MlAction::Classification { artifact, features } => {
            let artifact = crate::ml::classification::decode_artifact(artifact)?;
            crate::ml::classification::ensure_versions_match(&artifact, &select)?;
            let _ = crate::ml::classification::extract_classification(&select)?;
            Ok(crate::ml::MlOutcome::Result(
                crate::ml::classification::build_result(&artifact, features, &select)?,
            ))
        }
        _ => Err(EngineError::internal(
            "unexpected ML action for classification",
        )),
    }
}

/// 時系列 ML の学習・推論で実行する SELECT の形を検査する。通常の認可 SELECT の経路は変えず、
/// 直接2列・単一の完全修飾表・LIMIT 4097 で、書き込みや式・結合・フィルター・時点指定を含まないことだけを求める。
pub(crate) fn validate_ml_query(sql: &str) -> Result<()> {
    validate_ml_select(sql, false)
}

/// 分類 ML の学習・推論で実行する SELECT の形を検査する。先頭から 1〜16 列の数値特徴量と
/// 最後のラベル 1 列の計 2〜17 列の直接列参照に限定する。
pub(crate) fn validate_classification_query(sql: &str) -> Result<()> {
    validate_ml_select(sql, true)
}

fn validate_ml_select(sql: &str, classification: bool) -> Result<()> {
    use datafusion::sql::sqlparser::ast::{
        Expr, GroupByExpr, Ident, LimitClause, SelectFlavor, SelectItem, SetExpr, Statement,
        TableFactor, Value,
    };
    let unsupported = |message: &str| EngineError::unsupported(message);
    let normalize_ident = |ident: &Ident| -> String {
        if ident.quote_style.is_some() {
            ident.value.clone()
        } else {
            ident.value.to_ascii_uppercase()
        }
    };
    let stmt = parse_one(sql)?;
    let DFStatement::Statement(statement) = stmt else {
        return Err(unsupported(
            "ML operations require a single SELECT statement.",
        ));
    };
    let Statement::Query(query) = statement.as_ref() else {
        return Err(unsupported(
            "ML operations require a single SELECT statement.",
        ));
    };
    if query.with.is_some()
        || query.fetch.is_some()
        || !query.locks.is_empty()
        || query.for_clause.is_some()
        || query.settings.is_some()
        || query.format_clause.is_some()
        || !query.pipe_operators.is_empty()
    {
        return Err(unsupported(
            "ML operations support a plain SELECT without additional clauses.",
        ));
    }
    let SetExpr::Select(select) = query.body.as_ref() else {
        return Err(unsupported(
            "ML operations require a single simple SELECT body.",
        ));
    };
    if select.flavor != SelectFlavor::Standard
        || select.distinct.is_some()
        || select.top.is_some()
        || select.select_modifiers.is_some()
        || !select.optimizer_hints.is_empty()
        || select.value_table_mode.is_some()
        || select.into.is_some()
        || select.exclude.is_some()
        || !select.lateral_views.is_empty()
        || select.prewhere.is_some()
        || select.selection.is_some()
        || !select.connect_by.is_empty()
        || !select.cluster_by.is_empty()
        || !select.distribute_by.is_empty()
        || !select.sort_by.is_empty()
        || select.having.is_some()
        || select.qualify.is_some()
        || !select.named_window.is_empty()
    {
        return Err(unsupported(
            "ML operations do not support expressions, filters, joins, grouping, or modifiers.",
        ));
    }
    match &select.group_by {
        GroupByExpr::Expressions(expressions, modifiers)
            if expressions.is_empty() && modifiers.is_empty() => {}
        _ => {
            return Err(unsupported("ML operations do not support GROUP BY."));
        }
    }
    if classification {
        if !(2..=17).contains(&select.projection.len()) {
            return Err(unsupported(
                "ML classification requires between 2 and 17 direct column references.",
            ));
        }
    } else {
        let direct_column = |item: &SelectItem| -> bool {
            let expr = match item {
                SelectItem::UnnamedExpr(expr) => expr,
                SelectItem::ExprWithAlias { expr, .. } => expr,
                _ => return false,
            };
            matches!(expr, Expr::Identifier(_) | Expr::CompoundIdentifier(_))
        };
        if select.projection.len() != 2 || !select.projection.iter().all(direct_column) {
            return Err(unsupported(
                "ML operations require exactly two direct column references.",
            ));
        }
    }
    let [table] = select.from.as_slice() else {
        return Err(unsupported(
            "ML operations require exactly one table in FROM.",
        ));
    };
    if !table.joins.is_empty() {
        return Err(unsupported("ML operations do not support joins."));
    }
    let TableFactor::Table {
        name,
        alias,
        args,
        with_hints,
        version,
        with_ordinality,
        partitions,
        json_path,
        sample,
        index_hints,
        ..
    } = &table.relation
    else {
        return Err(unsupported("ML operations require a directly named table."));
    };
    if args.is_some()
        || !with_hints.is_empty()
        || version.is_some()
        || *with_ordinality
        || !partitions.is_empty()
        || json_path.is_some()
        || sample.is_some()
        || !index_hints.is_empty()
        || name.0.len() != 3
    {
        return Err(unsupported(
            "ML operations require one fully qualified table without table options.",
        ));
    }
    if classification {
        if alias
            .as_ref()
            .is_some_and(|alias| !alias.columns.is_empty())
        {
            return Err(unsupported(
                "ML classification does not support table alias column lists.",
            ));
        }
        if name.0.iter().any(|part| part.as_ident().is_none()) {
            return Err(unsupported(
                "ML classification requires a directly named table.",
            ));
        }
        let mut columns: Vec<String> = Vec::with_capacity(select.projection.len());
        for item in &select.projection {
            let SelectItem::UnnamedExpr(expr) = item else {
                return Err(unsupported(
                    "ML classification requires direct column references without aliases.",
                ));
            };
            let (qualifier, column) = match expr {
                Expr::Identifier(column) => (None, column),
                Expr::CompoundIdentifier(parts) => {
                    let Some((column, qualifier)) = parts.split_last() else {
                        return Err(unsupported(
                            "ML classification requires direct column references without expressions.",
                        ));
                    };
                    if qualifier.is_empty() {
                        return Err(unsupported(
                            "ML classification requires valid column qualifiers.",
                        ));
                    }
                    (Some(qualifier), column)
                }
                _ => {
                    return Err(unsupported(
                        "ML classification requires direct column references without expressions.",
                    ));
                }
            };
            if let Some(qualifier) = qualifier {
                if let Some(alias) = alias {
                    if qualifier.len() != 1
                        || normalize_ident(&qualifier[0]) != normalize_ident(&alias.name)
                    {
                        return Err(unsupported(
                            "ML classification requires column qualifiers to match the table alias.",
                        ));
                    }
                } else {
                    let table_parts: Vec<&Ident> =
                        name.0.iter().filter_map(|part| part.as_ident()).collect();
                    if qualifier.len() > table_parts.len() {
                        return Err(unsupported(
                            "ML classification requires valid column qualifiers.",
                        ));
                    }
                    let suffix = &table_parts[table_parts.len() - qualifier.len()..];
                    if !qualifier
                        .iter()
                        .zip(suffix)
                        .all(|(left, right)| normalize_ident(left) == normalize_ident(right))
                    {
                        return Err(unsupported(
                            "ML classification requires column qualifiers to match the table name.",
                        ));
                    }
                }
            }
            let column = normalize_ident(column);
            if columns.contains(&column) {
                return Err(unsupported("ML classification requires distinct columns."));
            }
            columns.push(column);
        }
    }
    let Some(LimitClause::LimitOffset {
        limit: Some(limit),
        offset: None,
        limit_by,
    }) = &query.limit_clause
    else {
        return Err(unsupported("ML operations require LIMIT 4097."));
    };
    if !limit_by.is_empty() {
        return Err(unsupported("ML operations do not support LIMIT BY."));
    }
    let Expr::Value(value) = limit else {
        return Err(unsupported("ML operations require LIMIT 4097."));
    };
    let Value::Number(number, _) = &value.value else {
        return Err(unsupported("ML operations require LIMIT 4097."));
    };
    if number.parse::<u64>().ok() != Some(4097) {
        return Err(unsupported("ML operations require LIMIT 4097."));
    }
    Ok(())
}

pub(crate) fn parse_bound(sql: &str, security: &SecurityContext) -> Result<DFStatement> {
    let mut stmt = parse_one(sql)?;
    if let DFStatement::Statement(s) = &mut stmt {
        crate::routine::expand(s.as_mut(), security)?;
    }
    Ok(stmt)
}

pub(crate) fn parse_one(sql: &str) -> Result<DFStatement> {
    let mut statements = DFParser::parse_sql_with_dialect(sql, &SnowflakeDialect {})?;
    if statements.len() != 1 {
        return Err(EngineError::syntax("exactly one statement is expected"));
    }
    let mut stmt = statements
        .pop_front()
        .ok_or_else(|| EngineError::syntax("exactly one statement is expected"))?;
    if let DFStatement::Statement(s) = &mut stmt {
        use datafusion::sql::sqlparser::ast::VisitMut;
        shirokuma_sql::query::lower_joined_change(s);
        let _ = s.visit(&mut ColumnAliases);
    }
    Ok(stmt)
}

/// 導出表とCTEの列の別名（`(SELECT ...) AS x (a, b)`、`WITH x (a, b) AS (...)`）を、外側の選択項目の別名に
/// 移す。
///
/// DataFusion 54は、列の別名を当てるときに内側の列名を文字列から作り直し、識別子の正規化（小文字化）を
/// かけてしまう（`enable_ident_normalization = false` でも）。大文字の列名（引用符で囲んだ識別子）が
/// 見つからなくなるので、計画の前に、同じ意味の形に書き換える:
///
/// `(Q) AS x (k1, k2)` → `(SELECT "n1" AS "k1", "n2" AS "k2" FROM (Q') AS "__shirokuma_cols") AS x`
///
/// 内側の問い合わせ `Q` の出力の名前は変えない（内側の `ORDER BY`・`GROUP BY`・`HAVING`、集合演算の
/// `ORDER BY` が参照しているかもしれない）。別名のない列への参照には、その列名を別名として付け（名前は
/// 変わらない）、式など名前を参照できない項目にだけ、どの名前とも重ならない新しい別名（乱数入り）を付ける。
/// 名前で列を揃える集合演算（`UNION BY NAME`）は、揃え方が変わるので書き換えない。選択項目の数が列の別名の数と同じで、ワイルドカードを含まないときだけ
/// 書き換える（それ以外はそのまま）。集合演算では、出力の列名を決める最初の枝に付ける。
struct ColumnAliases;

impl ColumnAliases {
    /// 問い合わせを、出力の列に順に `names` の名前を付ける問い合わせで包む。包めなければ `None`。
    fn wrap(
        query: &datafusion::sql::sqlparser::ast::Query,
        names: &[datafusion::sql::sqlparser::ast::Ident],
    ) -> Option<datafusion::sql::sqlparser::ast::Query> {
        use datafusion::sql::sqlparser::ast::{Ident, SelectItem, SetExpr, Statement};
        fn first_select(
            body: &mut SetExpr,
        ) -> Option<&mut datafusion::sql::sqlparser::ast::Select> {
            match body {
                SetExpr::Select(s) => Some(s),
                SetExpr::SetOperation { left, .. } => first_select(left),
                SetExpr::Query(q) => first_select(&mut q.body),
                _ => None,
            }
        }
        /// 名前で列を揃える集合演算（`UNION BY NAME`）を含むか。最初の枝の名前を変えると揃え方が変わるので、
        /// 書き換えない。
        fn by_name(body: &SetExpr) -> bool {
            use datafusion::sql::sqlparser::ast::SetQuantifier as Q;
            match body {
                SetExpr::SetOperation {
                    left,
                    right,
                    set_quantifier,
                    ..
                } => {
                    matches!(set_quantifier, Q::ByName | Q::AllByName | Q::DistinctByName)
                        || by_name(left)
                        || by_name(right)
                }
                SetExpr::Query(q) => by_name(&q.body),
                _ => false,
            }
        }
        if by_name(&query.body) {
            return None;
        }
        let mut inner = query.clone();
        let select = first_select(&mut inner.body)?;
        if select.projection.len() != names.len() {
            return None;
        }
        // 各選択項目の出力の名前。明示の別名はそのまま。列への参照は、その列名を別名として付ける（暗黙の名前と
        // 同じなので、内側の `ORDER BY` などの参照を変えない）。それ以外（式）と、同じ名前の列の2つ目以降には、
        // 既存の出力の名前と重ならない新しい別名を付ける（暗黙の名前は文字列から参照されない）。
        use datafusion::sql::sqlparser::ast::Expr;
        let implicit = |item: &SelectItem| -> Option<Ident> {
            match item {
                SelectItem::ExprWithAlias { alias, .. } => Some(alias.clone()),
                SelectItem::UnnamedExpr(Expr::Identifier(i)) => Some(i.clone()),
                SelectItem::UnnamedExpr(Expr::CompoundIdentifier(parts)) => parts.last().cloned(),
                _ => None,
            }
        };
        let mut taken: std::collections::HashSet<String> = std::collections::HashSet::new();
        for item in &select.projection {
            if let SelectItem::ExprWithAlias { alias, .. } = item
                && !taken.insert(alias.value.clone())
            {
                // 明示の別名が重なっている: 外側から区別できないので書き換えない。
                return None;
            }
        }
        let mut outputs: Vec<Ident> = Vec::with_capacity(names.len());
        let mut used: std::collections::HashSet<String> = taken.clone();
        for (i, item) in select.projection.iter_mut().enumerate() {
            let name = implicit(item);
            match item {
                SelectItem::ExprWithAlias { alias, .. } => outputs.push(alias.clone()),
                SelectItem::UnnamedExpr(expr) => {
                    let alias = match name {
                        Some(n) if used.insert(n.value.clone()) => n,
                        _ => {
                            // 問い合わせの中で参照されるどの名前（選択していない入力の列を含む）とも重ならないように、
                            // 書き換えごとの乱数を入れる。
                            let mut fresh =
                                format!("__shirokuma_c{i}_{}", uuid::Uuid::now_v7().simple());
                            while !used.insert(fresh.clone()) {
                                fresh.push('_');
                            }
                            Ident::with_quote('"', fresh)
                        }
                    };
                    outputs.push(alias.clone());
                    *item = SelectItem::ExprWithAlias {
                        expr: expr.clone(),
                        alias,
                    };
                }
                _ => return None,
            }
        }
        let projection = outputs
            .iter()
            .zip(names)
            .map(|(from, to)| format!("{from} AS {to}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!("SELECT {projection} FROM ({inner}) AS \"__shirokuma_cols\"");
        let mut parsed = DFParser::parse_sql_with_dialect(&sql, &SnowflakeDialect {}).ok()?;
        match parsed.pop_front()? {
            DFStatement::Statement(s) => match *s {
                Statement::Query(q) => Some(*q),
                _ => None,
            },
            _ => None,
        }
    }
}

impl datafusion::sql::sqlparser::ast::VisitorMut for ColumnAliases {
    type Break = ();

    fn pre_visit_query(
        &mut self,
        q: &mut datafusion::sql::sqlparser::ast::Query,
    ) -> std::ops::ControlFlow<()> {
        if let Some(with) = &mut q.with {
            for cte in &mut with.cte_tables {
                if cte.alias.columns.is_empty() {
                    continue;
                }
                let names: Vec<_> = cte.alias.columns.iter().map(|c| c.name.clone()).collect();
                if let Some(wrapped) = Self::wrap(&cte.query, &names) {
                    *cte.query = wrapped;
                    cte.alias.columns.clear();
                }
            }
        }
        std::ops::ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, t: &mut TableFactor) -> std::ops::ControlFlow<()> {
        if let TableFactor::Derived {
            subquery,
            alias: Some(alias),
            ..
        } = t
            && !alias.columns.is_empty()
        {
            let names: Vec<_> = alias.columns.iter().map(|c| c.name.clone()).collect();
            if let Some(wrapped) = Self::wrap(subquery, &names) {
                **subquery = wrapped;
                alias.columns.clear();
            }
        }
        std::ops::ControlFlow::Continue(())
    }
}

/// 初期スキーマのフィールドを、Icebergがトップレベル列を先に割り当てる順序で作る。
/// VECTORの要素フィールドIDはトップレベル列（行IDを含む）の後ろから一意に割り当てる。
fn initial_table_fields(
    columns: &[ColumnSpec],
    row_identity: bool,
) -> Result<(Vec<Arc<NestedField>>, Option<i32>)> {
    let mut fields = Vec::with_capacity(columns.len() + usize::from(row_identity));
    let mut next_element_id = i32::try_from(columns.len())
        .map_err(|_| EngineError::internal("too many columns"))?
        .checked_add(1)
        .and_then(|id| id.checked_add(i32::from(row_identity)))
        .ok_or_else(|| EngineError::internal("field id overflow"))?;
    for (i, c) in columns.iter().enumerate() {
        let ty = iceberg_type_with_next_id(&c.logical_type, &mut next_element_id)?;
        let id = i as i32 + 1;
        fields.push(Arc::new(if c.nullable {
            NestedField::optional(id, &c.name, ty)
        } else {
            NestedField::required(id, &c.name, ty)
        }));
    }
    let row_id = row_identity.then(|| crate::row_identity::add_field(&mut fields));
    Ok((fields, row_id))
}

/// 名前の各部分の値（引用符を外したもの）を `.` でつないだもの。保護の判定と書き込みで同じ関数を使う。
fn object_name_value(n: &ObjectName) -> Result<String> {
    let mut parts = Vec::with_capacity(n.0.len());
    for p in &n.0 {
        match p {
            ObjectNamePart::Identifier(i) => parts.push(i.value.clone()),
            _ => return Err(EngineError::syntax(format!("invalid table name '{n}'"))),
        }
    }
    Ok(parts.join("."))
}

/// INSERTの対象の名前。引用符を外した各部分の値で作る（`"DB"."S"."T"` は DB.S.T）。
fn insert_target_name(insert: &Insert) -> Result<String> {
    match &insert.table {
        TableObject::TableName(n) => object_name_value(n),
        other => Err(EngineError::unsupported(format!(
            "insert target {other} is not supported"
        ))),
    }
}

/// 単一の表（結合なし）の名前と別名。
fn single_table(t: &TableWithJoins) -> Result<(ObjectName, Option<TableAlias>)> {
    if !t.joins.is_empty() {
        return Err(EngineError::unsupported(
            "a DML statement with joins is not supported yet",
        ));
    }
    match &t.relation {
        TableFactor::Table { name, alias, .. } => Ok((name.clone(), alias.clone())),
        other => Err(EngineError::unsupported(format!(
            "DML target {other} is not supported"
        ))),
    }
}

fn delete_table(d: &Delete) -> Result<(ObjectName, Option<TableAlias>)> {
    if !d.tables.is_empty()
        || d.using.is_some()
        || d.returning.is_some()
        || d.output.is_some()
        || !d.order_by.is_empty()
        || d.limit.is_some()
    {
        return Err(EngineError::unsupported(
            "DELETE supports a single table with an optional WHERE clause",
        ));
    }
    let tables = match &d.from {
        FromTable::WithFromKeyword(t) | FromTable::WithoutKeyword(t) => t,
    };
    match tables.as_slice() {
        [t] => single_table(t),
        _ => Err(EngineError::unsupported(
            "DELETE supports a single table with an optional WHERE clause",
        )),
    }
}

fn update_table(u: &Update) -> Result<(ObjectName, Option<TableAlias>)> {
    if u.from.is_some()
        || u.returning.is_some()
        || u.output.is_some()
        || u.or.is_some()
        || !u.order_by.is_empty()
        || u.limit.is_some()
    {
        return Err(EngineError::unsupported(
            "UPDATE supports a single table with SET and an optional WHERE clause",
        ));
    }
    single_table(&u.table)
}

/// 書き込みの対象の名前（書き込みでなければ `None`）。
fn write_target(stmt: &DFStatement) -> Result<Option<String>> {
    let DFStatement::Statement(s) = stmt else {
        return Ok(None);
    };
    match s.as_ref() {
        Statement::Insert(i) => Ok(Some(insert_target_name(i)?)),
        Statement::Merge(m) => Ok(Some(object_name_value(merge::target_name(m)?)?)),
        Statement::Delete(d) => Ok(Some(object_name_value(&delete_table(d)?.0)?)),
        Statement::Update(u) => Ok(Some(object_name_value(&update_table(u)?.0)?)),
        Statement::Truncate(t) => match t.table_names.as_slice() {
            [one] => Ok(Some(object_name_value(&one.name)?)),
            _ => Err(EngineError::unsupported("TRUNCATE supports a single table")),
        },
        _ => Ok(None),
    }
}

fn not_found(name: &str) -> EngineError {
    EngineError::new(
        ErrorCode::ObjectNotFound,
        format!("Object '{name}' does not exist or not authorized."),
    )
}

/// 書き込みは、文の開始時の現在の版に対して行う。固定した版が現在の版でなければ止める。
fn check_current(target: &WriteTarget) -> Result<()> {
    let metadata = target.pinned.table().metadata();
    let v = target.pinned.version();
    if v.snapshot_id != metadata.current_snapshot_id()
        || v.schema_id != metadata.current_schema().schema_id()
    {
        return Err(EngineError::new(
            ErrorCode::CatalogVersionChanged,
            "the table changed after the statement started",
        ));
    }
    Ok(())
}

fn quote_ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

const LOGICAL_TYPE_METADATA_KEY: &str = "shirokuma.logical_type";

/// Logical output types inferred from the bound SELECT's AST. The engine delivers
/// semi-structured columns as Arrow UTF-8, so callers need this type information
/// to distinguish them from ordinary strings.
fn infer_query_logical_types(
    stmt: &DFStatement,
    types: &crate::variant::TypeCatalog,
) -> Result<Option<Vec<String>>> {
    let DFStatement::Statement(s) = stmt else {
        return Ok(None);
    };
    let Statement::Query(q) = s.as_ref() else {
        return Ok(None);
    };
    let mut query = q.clone();
    let columns = crate::variant::query_columns_for_ai(&mut query, types)?;
    Ok(Some(
        columns
            .into_iter()
            .map(|column| column.logical_type)
            .collect(),
    ))
}

fn annotate_logical_types(
    schema: SchemaRef,
    batches: Vec<RecordBatch>,
    logical_types: Option<&[String]>,
) -> Result<(SchemaRef, Vec<RecordBatch>)> {
    let Some(logical_types) = logical_types else {
        return Ok((schema, batches));
    };
    if logical_types.len() != schema.fields().len() {
        return Ok((schema, batches));
    }
    let mut changed = false;
    let fields: Vec<Arc<Field>> = schema
        .fields()
        .iter()
        .zip(logical_types)
        .map(|(field, logical_type)| {
            let Some(kind) = crate::variant::variant_kind_of(logical_type) else {
                return Arc::clone(field);
            };
            let mut metadata = field.metadata().clone();
            if metadata
                .get(LOGICAL_TYPE_METADATA_KEY)
                .is_some_and(|value| value == kind)
            {
                return Arc::clone(field);
            }
            metadata.insert(LOGICAL_TYPE_METADATA_KEY.to_string(), kind.to_string());
            changed = true;
            Arc::new(field.as_ref().clone().with_metadata(metadata))
        })
        .collect();
    if !changed {
        return Ok((schema, batches));
    }
    let schema = Arc::new(ArrowSchema::new_with_metadata(
        fields,
        schema.metadata().clone(),
    ));
    let batches = batches
        .into_iter()
        .map(|batch| RecordBatch::try_new(Arc::clone(&schema), batch.columns().to_vec()))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok((schema, batches))
}

fn run_query(
    ctx: SessionContext,
    sql: String,
) -> BoxFuture<'static, Result<(SchemaRef, Vec<RecordBatch>)>> {
    Box::pin(async move {
        // 書き換えた文（`parse_one` の列の別名の書き換え）から計画する。
        // 結果のスキーマは実行する物理プランから取る（解析規則で型が変わるため、解析前の論理プランでは古い）。
        let df = ctx.sql(&sql).await?;
        let plan = df.create_physical_plan().await?;
        let schema: SchemaRef = plan.schema();
        let batches = datafusion::physical_plan::collect(Arc::clone(&plan), ctx.task_ctx()).await?;
        crate::profile::record(&plan);
        Ok((schema, batches))
    })
}

fn check_writable_partitioning(table: &Table) -> Result<()> {
    if !table.metadata().default_partition_spec().is_unpartitioned() {
        return Err(EngineError::unsupported(
            "writing to a partitioned table is not supported yet",
        ));
    }
    Ok(())
}

/// 文を実行するか、書き込みをコミットの直前まで進める。
#[allow(clippy::too_many_arguments)]
fn run_statement<'a>(
    stmt: DFStatement,
    resolved: &'a Resolved,
    target_name: Option<&'a str>,
    target: Option<&'a WriteTarget>,
    versions: Vec<(String, PinnedVersion)>,
    evidence: Option<Evidence>,
    query_types: Option<Vec<String>>,
    staged: Option<&'a dml::staged::Cache>,
) -> BoxFuture<'a, Result<Prepared>> {
    Box::pin(async move {
        let is_write = target_name.is_some();
        if is_write && evidence.is_none() {
            return Err(EngineError::internal("a write needs an operation ID"));
        }
        if let Some(target) = target {
            check_writable_partitioning(target.pinned.table())?;
        }
        if !resolved.streams.is_empty()
            && is_write
            && !matches!(
                &stmt,
                DFStatement::Statement(s) if matches!(s.as_ref(), Statement::Insert(_) | Statement::Merge(_))
            )
        {
            return Err(EngineError::unsupported(
                "Streams can only be consumed by INSERT INTO ... SELECT or MERGE.",
            ));
        }
        let need_target = || target.ok_or_else(|| not_found(target_name.unwrap_or("")));
        match stmt {
            DFStatement::Statement(s) => match *s {
                Statement::Query(mut q) => {
                    let ctx = resolved.session().await?;
                    crate::functions::dynamic_pivot(&ctx, &mut q).await?;
                    crate::functions::offset_results(&mut q)?;
                    let (schema, batches) = run_query(ctx, q.to_string()).await?;
                    let (schema, batches) =
                        annotate_logical_types(schema, batches, query_types.as_deref())?;
                    Ok(Prepared::Done(StatementResult {
                        schema,
                        batches,
                        pinned: versions,
                        mapping_pins: Vec::new(),
                        committed_snapshot: None,
                        access: None,
                    }))
                }
                Statement::Insert(insert) => {
                    let target = need_target()?;
                    let ctx = resolved.session().await?;
                    let evidence =
                        evidence.ok_or_else(|| EngineError::internal("no operation ID"))?;
                    prepare_insert(
                        &ctx,
                        target,
                        &insert,
                        evidence,
                        &resolved.security,
                        &resolved.streams,
                        versions,
                    )
                    .await
                    .map(Prepared::Write)
                }
                Statement::Merge(m) => {
                    let evidence =
                        evidence.ok_or_else(|| EngineError::internal("no operation ID"))?;
                    merge::prepare(resolved, need_target()?, m, evidence, versions)
                        .await
                        .map(Prepared::Write)
                }
                Statement::Delete(d) => {
                    let target = need_target()?;
                    let evidence =
                        evidence.ok_or_else(|| EngineError::internal("no operation ID"))?;
                    let (name, alias) = delete_table(&d)?;
                    prepare_rewrite(
                        resolved,
                        target,
                        &name,
                        alias.as_ref(),
                        &[],
                        d.selection.as_ref(),
                        evidence,
                        versions,
                        dml::staged::Mode::Write(staged),
                    )
                    .await
                    .map(Prepared::Write)
                }
                Statement::Update(u) => {
                    let target = need_target()?;
                    let evidence =
                        evidence.ok_or_else(|| EngineError::internal("no operation ID"))?;
                    let (name, alias) = update_table(&u)?;
                    if u.assignments.is_empty() {
                        return Err(EngineError::syntax("UPDATE needs SET"));
                    }
                    prepare_rewrite(
                        resolved,
                        target,
                        &name,
                        alias.as_ref(),
                        &u.assignments,
                        u.selection.as_ref(),
                        evidence,
                        versions,
                        dml::staged::Mode::Write(staged),
                    )
                    .await
                    .map(Prepared::Write)
                }
                Statement::Truncate(_) => {
                    let target = need_target()?;
                    let evidence =
                        evidence.ok_or_else(|| EngineError::internal("no operation ID"))?;
                    prepare_truncate(target, evidence, versions)
                        .await
                        .map(Prepared::Write)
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
            DFStatement::Explain(e) => {
                // EXPLAIN [ANALYZE] の中の文は問い合わせだけ（書き込みや COPY を診断の経路で実行させない）。
                if !matches!(e.statement.as_ref(), DFStatement::Statement(s) if matches!(s.as_ref(), Statement::Query(_)))
                {
                    return Err(EngineError::unsupported("EXPLAIN supports queries only"));
                }
                let ctx = if e.analyze {
                    resolved.session().await?
                } else {
                    resolved.session_untracked().await?
                };
                let (schema, batches) = crate::explain::explain_prepared(
                    &ctx,
                    &e.statement.to_string(),
                    e.analyze,
                    e.format.as_deref(),
                )
                .await?;
                Ok(Prepared::Done(StatementResult {
                    schema,
                    batches,
                    pinned: versions,
                    mapping_pins: Vec::new(),
                    committed_snapshot: None,
                    access: None,
                }))
            }
            _ => Err(EngineError::unsupported(
                "statement is not supported by the engine yet",
            )),
        }
    })
}

fn write_result(
    target: &WriteTarget,
    evidence: Evidence,
    built: Option<BuiltCommit>,
    label: &str,
    rows: Option<i64>,
    pinned: Vec<(String, PinnedVersion)>,
) -> PreparedWrite {
    let metadata = target.pinned.table().metadata();
    PreparedWrite {
        namespace: target.namespace.clone(),
        table: target.table.clone(),
        table_uuid: metadata.uuid().to_string(),
        evidence,
        snapshot_id: built.as_ref().map(|b| b.snapshot_id),
        body: built.map(|b| b.body),
        schema_id: metadata.current_schema().schema_id(),
        label: label.to_string(),
        rows,
        merge_counts: None,
        pinned,
        access: None,
    }
}

/// 外側の式（副問い合わせの外）で、対象の名前で修飾した列を走査の別名で修飾し直す。副問い合わせの中の
/// 修飾は、内側の表を指しうるので変えない。
struct Requalify {
    target: Vec<String>,
    alias: datafusion::sql::sqlparser::ast::Ident,
    depth: usize,
}

impl datafusion::sql::sqlparser::ast::VisitorMut for Requalify {
    type Break = ();

    fn pre_visit_query(
        &mut self,
        _query: &mut datafusion::sql::sqlparser::ast::Query,
    ) -> std::ops::ControlFlow<()> {
        self.depth += 1;
        std::ops::ControlFlow::Continue(())
    }

    fn post_visit_query(
        &mut self,
        _query: &mut datafusion::sql::sqlparser::ast::Query,
    ) -> std::ops::ControlFlow<()> {
        self.depth -= 1;
        std::ops::ControlFlow::Continue(())
    }

    fn pre_visit_expr(
        &mut self,
        expr: &mut datafusion::sql::sqlparser::ast::Expr,
    ) -> std::ops::ControlFlow<()> {
        use datafusion::sql::sqlparser::ast::Expr;
        if self.depth == 0
            && let Expr::CompoundIdentifier(parts) = expr
            && parts.len() >= 3
        {
            let n = parts.len();
            let prefix: Vec<String> = parts[..n - 1].iter().map(|i| i.value.clone()).collect();
            if self.target.ends_with(&prefix) {
                *expr = Expr::CompoundIdentifier(vec![self.alias.clone(), parts[n - 1].clone()]);
            }
        }
        std::ops::ControlFlow::Continue(())
    }
}

/// 手動の表保守（2-09）の信頼された内部の要求。通常のSQLとしては受理しない。
pub const MAINTAIN_PREFIX: &str = "SHIROKUMA_MAINTAIN ";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MaintainWire {
    table: String,
    action: String,
    fields: Vec<i32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MaintainAction {
    Cluster,
    Uncluster,
    Compact,
}

impl MaintainAction {
    fn marker(self) -> &'static str {
        match self {
            MaintainAction::Cluster => "cluster",
            MaintainAction::Uncluster => "uncluster",
            MaintainAction::Compact => "compact",
        }
    }
}

#[derive(Clone, Debug)]
struct MaintainRequest {
    table: String,
    action: MaintainAction,
    fields: Vec<i32>,
}

fn invalid_maintenance() -> EngineError {
    EngineError::syntax("Invalid maintenance request.")
}

fn parse_maintain(sql: &str) -> Result<Option<MaintainRequest>> {
    let Some(payload) = sql.strip_prefix(MAINTAIN_PREFIX) else {
        return Ok(None);
    };
    let wire: MaintainWire = serde_json::from_str(payload).map_err(|_| invalid_maintenance())?;
    let action = match wire.action.as_str() {
        "cluster" => MaintainAction::Cluster,
        "uncluster" => MaintainAction::Uncluster,
        "compact" => MaintainAction::Compact,
        _ => return Err(invalid_maintenance()),
    };
    if wire.table.is_empty() {
        return Err(invalid_maintenance());
    }
    let mut seen = std::collections::BTreeSet::new();
    for &id in &wire.fields {
        if id <= 0 || !seen.insert(id) {
            return Err(invalid_maintenance());
        }
    }
    match action {
        MaintainAction::Cluster if wire.fields.is_empty() => {
            return Err(invalid_maintenance());
        }
        MaintainAction::Uncluster | MaintainAction::Compact if !wire.fields.is_empty() => {
            return Err(invalid_maintenance());
        }
        _ => {}
    }
    Ok(Some(MaintainRequest {
        table: wire.table,
        action,
        fields: wire.fields,
    }))
}

fn arrow_field_id(field: &Field) -> Option<i32> {
    field
        .metadata()
        .get(dml::FIELD_ID_KEY)
        .and_then(|v| v.parse::<i32>().ok())
}

// Iceberg sort orders must point to a primitive leaf. Keep SQL and
// column-drop checks bound to the parent TIMESTAMP_TZ field.
fn clustering_source(field: &NestedField) -> Option<i32> {
    use iceberg::spec::PrimitiveType;
    match field.field_type.as_ref() {
        Type::Primitive(_) => Some(field.id),
        Type::Struct(s) => match s.fields() {
            [utc, offset]
                if utc.name == "__lh_utc_us"
                    && offset.name == "__lh_offset_minutes"
                    && *utc.field_type == Type::Primitive(PrimitiveType::Timestamptz)
                    && *offset.field_type == Type::Primitive(PrimitiveType::Int) =>
            {
                Some(utc.id)
            }
            _ => None,
        },
        _ => None,
    }
}

fn validate_maintain_fields(
    metadata: &TableMetadata,
    variants: &[(String, String)],
    request: &MaintainRequest,
) -> Result<Vec<i32>> {
    if request.action != MaintainAction::Cluster {
        if !request.fields.is_empty() {
            return Err(invalid_maintenance());
        }
        return Ok(Vec::new());
    }
    if request.fields.is_empty() {
        return Err(invalid_maintenance());
    }
    let schema = metadata.current_schema();
    let hidden = crate::row_identity::field_id(metadata)?;
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::with_capacity(request.fields.len());
    for &id in &request.fields {
        if id <= 0 || !seen.insert(id) {
            return Err(invalid_maintenance());
        }
        if Some(id) == hidden {
            return Err(EngineError::unsupported(
                "a hidden column cannot be a clustering key",
            ));
        }
        let field = schema
            .as_struct()
            .fields()
            .iter()
            .find(|f| f.id == id)
            .ok_or_else(invalid_maintenance)?;
        let source = clustering_source(field).ok_or_else(|| {
            EngineError::unsupported(
                "a clustering key column must be a primitive column or TIMESTAMP_TZ",
            )
        })?;
        if variants
            .iter()
            .any(|(name, kind)| name == &field.name && crate::variant::is_variant_type(kind))
        {
            return Err(EngineError::unsupported(
                "a semi-structured column cannot be a clustering key",
            ));
        }
        out.push(source);
    }
    Ok(out)
}

fn cluster_sort_order(
    metadata: &TableMetadata,
    fields: &[i32],
) -> Result<(SortOrder, Vec<TableUpdate>)> {
    let sort_fields: Vec<SortField> = fields
        .iter()
        .map(|&source_id| SortField {
            source_id,
            transform: Transform::Identity,
            direction: SortDirection::Ascending,
            null_order: NullOrder::First,
        })
        .collect();
    let schema = metadata.current_schema();
    if let Some(existing) = metadata
        .sort_orders_iter()
        .find(|order| order.fields == sort_fields)
    {
        let order = SortOrder::builder()
            .with_order_id(existing.order_id)
            .with_fields(sort_fields)
            .build(schema)?;
        let updates = vec![TableUpdate::SetDefaultSortOrder {
            sort_order_id: existing.order_id,
        }];
        return Ok((order, updates));
    }
    let highest = metadata
        .sort_orders_iter()
        .map(|order| order.order_id)
        .max()
        .unwrap_or(0);
    let order_id = highest
        .checked_add(1)
        .ok_or_else(|| EngineError::internal("sort order id overflow"))?;
    let order = SortOrder::builder()
        .with_order_id(order_id)
        .with_fields(sort_fields)
        .build(schema)?;
    let updates = vec![
        TableUpdate::AddSortOrder {
            sort_order: order.clone(),
        },
        TableUpdate::SetDefaultSortOrder { sort_order_id: -1 },
    ];
    Ok((order, updates))
}

fn maintain_read_schema(
    metadata: &TableMetadata,
    vectors: &[crate::vector_storage::VectorColumn],
) -> Result<SchemaRef> {
    let base =
        crate::vector_storage::arrow_schema_with_vectors(metadata.current_schema(), vectors)?;
    let Some(hidden) = crate::row_identity::field_id(metadata)? else {
        return Ok(base);
    };
    let fields: Vec<Arc<Field>> = base
        .fields()
        .iter()
        .map(|field| {
            if arrow_field_id(field) == Some(hidden) {
                Arc::new(field.as_ref().clone().with_nullable(true))
            } else {
                Arc::clone(field)
            }
        })
        .collect();
    Ok(Arc::new(ArrowSchema::new_with_metadata(
        fields,
        base.metadata().clone(),
    )))
}

fn maintain_write_batches(
    metadata: &TableMetadata,
    vectors: &[crate::vector_storage::VectorColumn],
    batches: Vec<RecordBatch>,
) -> Result<(Option<Schema>, Vec<RecordBatch>)> {
    let current = metadata.current_schema();
    let current_arrow = crate::vector_storage::arrow_schema_with_vectors(current, vectors)?;
    let hidden = crate::row_identity::field_id(metadata)?;
    let needs_relax = hidden.is_some_and(|id| {
        batches.iter().any(|batch| {
            batch
                .schema()
                .fields()
                .iter()
                .position(|field| arrow_field_id(field) == Some(id))
                .is_some_and(|pos| batch.column(pos).null_count() > 0)
        })
    });
    if needs_relax {
        let id = hidden.ok_or_else(|| EngineError::internal("missing row identity field"))?;
        let fields: Vec<Arc<NestedField>> = current
            .as_struct()
            .fields()
            .iter()
            .map(|field| {
                if field.id == id {
                    let mut relaxed = (**field).clone();
                    relaxed.required = false;
                    Arc::new(relaxed)
                } else {
                    Arc::clone(field)
                }
            })
            .collect();
        let relaxed = Schema::builder()
            .with_schema_id(current.schema_id())
            .with_fields(fields)
            .with_identifier_field_ids(current.identifier_field_ids())
            .build()?;
        let arrow = crate::vector_storage::arrow_schema_with_vectors(&relaxed, vectors)?;
        let batches = batches
            .into_iter()
            .map(|batch| {
                if batch.schema() == arrow {
                    Ok(batch)
                } else {
                    Ok(RecordBatch::try_new(
                        Arc::clone(&arrow),
                        batch.columns().to_vec(),
                    )?)
                }
            })
            .collect::<Result<Vec<_>>>()?;
        Ok((Some(relaxed), batches))
    } else {
        let batches = batches
            .into_iter()
            .map(|batch| {
                if batch.schema() == current_arrow {
                    Ok(batch)
                } else {
                    Ok(RecordBatch::try_new(
                        Arc::clone(&current_arrow),
                        batch.columns().to_vec(),
                    )?)
                }
            })
            .collect::<Result<Vec<_>>>()?;
        Ok((None, batches))
    }
}

async fn maintain_rewrite(
    table: &Table,
    evidence: &Evidence,
    order_override: Option<&SortOrder>,
    vectors: &[crate::vector_storage::VectorColumn],
) -> Result<Vec<iceberg::spec::DataFile>> {
    maintain_rewrite_with_budget(
        table,
        evidence,
        order_override,
        vectors,
        dml::WRITE_GROUP_TARGET_BYTES,
    )
    .await
}

async fn flush_maintain_group(
    table: &Table,
    evidence: &Evidence,
    order_override: Option<&SortOrder>,
    vectors: &[crate::vector_storage::VectorColumn],
    group: &mut dml::BatchGroup,
    files: &mut Vec<iceberg::spec::DataFile>,
) -> Result<()> {
    let batches = group.take();
    if batches.is_empty() {
        return Ok(());
    }
    let (write_schema, batches) = maintain_write_batches(table.metadata(), vectors, batches)?;
    files.extend(
        dml::write_data_files_ordered(
            table,
            batches,
            evidence,
            order_override,
            write_schema.as_ref(),
        )
        .await?,
    );
    Ok(())
}

async fn maintain_rewrite_with_budget(
    table: &Table,
    evidence: &Evidence,
    order_override: Option<&SortOrder>,
    vectors: &[crate::vector_storage::VectorColumn],
    budget: usize,
) -> Result<Vec<iceberg::spec::DataFile>> {
    let tasks = dml::file_tasks(table).await?;
    if tasks.is_empty() {
        return Ok(Vec::new());
    }
    let read_schema = maintain_read_schema(table.metadata(), vectors)?;
    let mut group = dml::BatchGroup::new();
    let mut files = Vec::new();
    // Overlap opening small Parquet files, preserving scan order and the
    // existing group budget. Never materialize a whole file for prefetch.
    let input_files = tasks.len();
    let input_bytes = tasks.iter().map(|t| t.file_size_in_bytes()).sum::<u64>();
    let io = table.file_io();
    // Prefetched batches sit outside BatchGroup. A compressed file size is
    // only a heuristic, so also bound rows and avoid delete readers.
    let small = order_override.is_none()
        && tasks.iter().all(|task| {
            task.file_size_in_bytes() <= 4 * 1024 * 1024
                && task.record_count().is_some_and(|n| n <= 100_000)
                && task.deletes().is_empty()
        });
    let readers = futures::stream::iter(tasks)
        .map(|task| async move {
            let mut rows = dml::read_task(task, io.clone())?;
            let first = rows.next().await;
            Ok::<_, EngineError>((first, rows))
        })
        .buffered(if small { 4 } else { 1 });
    futures::pin_mut!(readers);
    while let Some(opened) = readers.next().await {
        let (first, rest) = opened?;
        let mut stream = futures::stream::iter(first).chain(rest);
        while let Some(batch) = stream.next().await {
            let batch = dml::align(&batch?, &read_schema)?;
            if batch.num_rows() == 0 {
                continue;
            }
            if group.would_exceed(&batch, budget) {
                flush_maintain_group(
                    table,
                    evidence,
                    order_override,
                    vectors,
                    &mut group,
                    &mut files,
                )
                .await?;
            }
            group.push(batch);
            if group.oversized_single(budget) {
                flush_maintain_group(
                    table,
                    evidence,
                    order_override,
                    vectors,
                    &mut group,
                    &mut files,
                )
                .await?;
            }
        }
    }
    if !group.is_empty() {
        flush_maintain_group(
            table,
            evidence,
            order_override,
            vectors,
            &mut group,
            &mut files,
        )
        .await?;
    }
    if std::env::var_os("SHIROKUMA_TRACE_REWRITES").is_some() {
        eprintln!(
            "maintenance files={} bytes={} output_files={} output_bytes={}",
            input_files,
            input_bytes,
            files.len(),
            files.iter().map(|f| f.file_size_in_bytes()).sum::<u64>()
        );
    }
    Ok(files)
}

fn prepare_maintain<'a>(
    target: &'a WriteTarget,
    request: &'a MaintainRequest,
    evidence: Evidence,
    pinned: Vec<(String, PinnedVersion)>,
) -> BoxFuture<'a, Result<PreparedWrite>> {
    Box::pin(async move {
        check_current(target)?;
        crate::access::record_modified(&target.name, core::iter::empty::<String>());
        let table = target.pinned.table();
        let metadata = table.metadata();
        let fields = validate_maintain_fields(metadata, &target.variants, request)?;
        let (change, extras) = match request.action {
            MaintainAction::Cluster => {
                let (order, extras) = cluster_sort_order(metadata, &fields)?;
                let files =
                    maintain_rewrite(table, &evidence, Some(&order), target.pinned.vectors())
                        .await?;
                (
                    SnapshotChange {
                        remove_all: true,
                        added_data: files,
                        ..Default::default()
                    },
                    extras,
                )
            }
            MaintainAction::Uncluster => (
                SnapshotChange::default(),
                vec![TableUpdate::SetDefaultSortOrder { sort_order_id: 0 }],
            ),
            MaintainAction::Compact => {
                let files =
                    maintain_rewrite(table, &evidence, None, target.pinned.vectors()).await?;
                (
                    SnapshotChange {
                        remove_all: true,
                        added_data: files,
                        ..Default::default()
                    },
                    Vec::new(),
                )
            }
        };
        let built =
            build_replace_commit(table, change, &evidence, request.action.marker(), extras).await?;
        Ok(write_result(
            target,
            evidence,
            Some(built),
            "status",
            None,
            pinned,
        ))
    })
}

/// `TRUNCATE`。行アクセスポリシーのある表では、見えない行まで消すので拒否する（仕様書 §8.4）。
fn prepare_truncate<'a>(
    target: &'a WriteTarget,
    evidence: Evidence,
    pinned: Vec<(String, PinnedVersion)>,
) -> BoxFuture<'a, Result<PreparedWrite>> {
    Box::pin(async move {
        if target.policies.row_access.is_some() {
            return Err(EngineError::unsupported(
                "TRUNCATE is not supported on a table with a row access policy. Use DELETE.",
            ));
        }
        check_current(target)?;
        crate::access::record_modified(&target.name, core::iter::empty::<String>());
        let table = target.pinned.table();
        let built = if table.metadata().current_snapshot().is_some() {
            Some(
                build_commit(
                    table,
                    SnapshotChange {
                        remove_all: true,
                        ..Default::default()
                    },
                    &evidence,
                    "truncate",
                )
                .await?,
            )
        } else {
            None
        };
        Ok(write_result(
            target, evidence, built, "status", None, pinned,
        ))
    })
}

fn physical_projection(target: &WriteTarget) -> Result<Vec<usize>> {
    let table = target.pinned.table();
    // A column added after the internal field has different logical and physical
    // positions. Translate by Iceberg field ID, never by the user's column name.
    let positions: std::collections::HashMap<_, _> = table
        .metadata()
        .current_schema()
        .as_struct()
        .fields()
        .iter()
        .enumerate()
        .map(|(pos, f)| (f.id, pos))
        .collect();
    target
        .pinned
        .iceberg_schema()
        .as_struct()
        .fields()
        .iter()
        .map(|field| {
            positions
                .get(&field.id)
                .copied()
                .ok_or_else(|| EngineError::internal("Missing physical DML column"))
        })
        .collect()
}

impl Engine {
    /// Best effort only. The real lease still plans, authorizes, evaluates the
    /// predicate and assignments and checks constraints on the latest snapshot.
    pub async fn preview_update(
        &self,
        handle: &Table,
        plan: &CtasPlan,
        evidence: Evidence,
    ) -> Result<()> {
        use datafusion::sql::sqlparser::ast::{BinaryOperator, Expr, Value};
        fn number(e: &Expr) -> bool {
            matches!(e, Expr::Value(v) if matches!(v.value, Value::Number(..)))
        }
        fn column(e: &Expr) -> bool {
            matches!(e, Expr::Identifier(_) | Expr::CompoundIdentifier(_))
        }
        let Ok(_slot) = self.preview_slot.try_lock() else {
            return Ok(());
        };
        let scope = &plan.scope;
        let [b] = scope.bindings.as_slice() else {
            return Ok(());
        };
        if !scope.views.is_empty()
            || !scope.stages.is_empty()
            || !scope.streams.is_empty()
            || b.history.is_some()
            || b.policies.is_some()
            || !b.variant_columns.is_empty()
            || !handle.metadata().default_sort_order().fields.is_empty()
            || !handle
                .metadata()
                .default_partition_spec()
                .is_unpartitioned()
        {
            return Ok(());
        }
        let DFStatement::Statement(stmt) = parse_one(&plan.sql)? else {
            return Ok(());
        };
        let Statement::Update(u) = *stmt else {
            return Ok(());
        };
        let (name, alias) = update_table(&u)?;
        let Some(filter) = u.selection.as_ref() else {
            return Ok(());
        };
        fn equality(e: &Expr) -> bool {
            matches!(e, Expr::BinaryOp {left, op: BinaryOperator::Eq, right}
                if column(left) && number(right))
        }
        let point = match filter {
            Expr::BinaryOp {
                left,
                op: BinaryOperator::And,
                right,
            } => {
                equality(left)
                    && equality(right)
                    && matches!(left.as_ref(), Expr::BinaryOp {left,..}
                    if matches!(left.as_ref(), Expr::Identifier(id) if id.value.eq_ignore_ascii_case("id")))
            }
            Expr::BinaryOp {
                left,
                op: BinaryOperator::Eq,
                right,
            } => column(left) && number(right),
            Expr::InList {
                expr,
                list,
                negated: false,
            } => column(expr) && list.len() <= 32 && list.iter().all(number),
            _ => false,
        };
        if !point || !u.assignments.iter().all(|a| number(&a.value) || matches!(&a.value,
            Expr::BinaryOp{left,op:BinaryOperator::Plus|BinaryOperator::Minus,right} if column(left) && number(right)))
        {return Ok(());}
        let pinned = Self::pin_loaded(handle.clone(), b)?;
        if !pinned.vectors().is_empty() {
            return Ok(());
        }
        let table = self
            .resolve_table(b, Arc::new(pinned.clone()), &VersionReport::default())
            .await?;
        let target = WriteTarget {
            string_limits: b.string_limits.clone(),
            timestamp_zones: b.timestamp_zones.clone(),
            variants: vec![],
            name: b.name.clone(),
            namespace: b.namespace.clone(),
            table: b.table.clone(),
            pinned,
            policies: table.policies.clone(),
            wap_branch: None,
        };
        let resolved = Resolved {
            tables: vec![table],
            streams: vec![],
            views: vec![],
            security: scope.security.clone(),
        };
        prepare_rewrite(
            &resolved,
            &target,
            &name,
            alias.as_ref(),
            &u.assignments,
            Some(filter),
            evidence,
            vec![],
            dml::staged::Mode::Preview(&self.staged),
        )
        .await?;
        Ok(())
    }
}

/// `DELETE`・`UPDATE` のCopy-on-Write（[`crate::dml`]）。`assignments` が空なら `DELETE`。
#[allow(clippy::too_many_arguments)]
fn prepare_rewrite<'a>(
    resolved: &'a Resolved,
    target: &'a WriteTarget,
    name: &'a ObjectName,
    alias: Option<&'a TableAlias>,
    assignments: &'a [Assignment],
    selection: Option<&'a datafusion::sql::sqlparser::ast::Expr>,
    evidence: Evidence,
    pinned: Vec<(String, PinnedVersion)>,
    mode: dml::staged::Mode<'a>,
) -> BoxFuture<'a, Result<PreparedWrite>> {
    Box::pin(async move {
        check_current(target)?;
        let table = target.pinned.table();
        let base: SchemaRef = datafusion::catalog::TableProvider::schema(&target.pinned);
        let is_update = !assignments.is_empty();
        // Evaluate predicates, assignments and policies on logical columns only.
        // Rewrite whole physical records so that the original UUID stays with each row.
        let rewrite_schema = if crate::row_identity::field_id(table.metadata())?.is_some() {
            crate::vector_storage::arrow_schema_with_vectors(
                table.metadata().current_schema().as_ref(),
                target.pinned.vectors(),
            )?
        } else {
            Arc::clone(&base)
        };

        // 代入する列（引用符を外した値で比べる）。重複と存在しない列はエラー。
        let mut assign: Vec<usize> = Vec::with_capacity(assignments.len());
        for a in assignments {
            let column = match &a.target {
                AssignmentTarget::ColumnName(n) => match n.0.last() {
                    Some(ObjectNamePart::Identifier(i)) => i.value.clone(),
                    _ => return Err(EngineError::syntax(format!("invalid column name '{n}'"))),
                },
                AssignmentTarget::Tuple(_) => {
                    return Err(EngineError::unsupported(
                        "assigning to a tuple of columns is not supported",
                    ));
                }
            };
            let pos = base
                .fields()
                .iter()
                .position(|f| *f.name() == column)
                .ok_or_else(|| EngineError::syntax(format!("invalid identifier '{column}'")))?;
            if assign.contains(&pos) {
                return Err(EngineError::syntax(format!(
                    "duplicate column name '{column}' in UPDATE"
                )));
            }
            assign.push(pos);
        }

        let hidden = dml::Hidden::choose(&dml::reserved_names(&base, &target.policies));
        let (tasks, mut raw) =
            dml::RawFiles::for_rewrite(&target.pinned, &target.policies, &hidden).await?;
        // 外側の走査だけが隠れた名前の生の読み込みを使い、元の名前（またはその別名）で列を参照できるようにする。
        let mut reserved: std::collections::BTreeSet<String> =
            resolved.tables.iter().map(|t| t.name.clone()).collect();
        reserved.extend(resolved.views.iter().map(|v| v.name.clone()));
        let scan_name = (0..)
            .map(|n| {
                if n == 0 {
                    "__shirokuma_target".to_string()
                } else {
                    format!("__shirokuma_target_{n}")
                }
            })
            .find(|c| !reserved.contains(c))
            .unwrap_or_default();
        // 読み取り元の列はプロバイダの投影で記録する。書き込み先の変更列を記録する。
        let modified: Vec<String> = assignments
            .iter()
            .map(|a| match &a.target {
                AssignmentTarget::ColumnName(n) => match n.0.last() {
                    Some(ObjectNamePart::Identifier(i)) => Ok(i.value.clone()),
                    _ => Err(EngineError::syntax("invalid assignment column")),
                },
                AssignmentTarget::Tuple(_) => Err(EngineError::unsupported(
                    "assigning to a tuple of columns is not supported",
                )),
            })
            .collect::<Result<Vec<_>>>()?;
        crate::access::record_modified(&target.name, modified);
        raw.recent = match mode {
            dml::staged::Mode::Preview(c) | dml::staged::Mode::Write(Some(c)) => {
                Some(c.1.register(
                    table.metadata().uuid(),
                    target.pinned.version().snapshot_id,
                    matches!(mode, dml::staged::Mode::Preview(_)),
                ))
            }
            _ => None,
        };
        raw.preview = matches!(mode, dml::staged::Mode::Preview(_));
        let raw = Arc::new(raw);
        let provider = crate::formats::timestamp_view(raw.clone(), &target.timestamp_zones)?;
        let provider = AccessProvider::with_skip(
            provider,
            "TABLE",
            target.name.clone(),
            true,
            true,
            vec![hidden.file.clone(), hidden.row.clone()],
        );
        let ctx = resolved
            .session_with_target(&target.name, &scan_name, provider)
            .await?;
        let alias_name = match alias {
            Some(a) if !a.columns.is_empty() => {
                return Err(EngineError::unsupported(
                    "a column alias list on a DML target is not supported",
                ));
            }
            Some(a) => a.name.value.clone(),
            None => match name.0.last() {
                Some(ObjectNamePart::Identifier(i)) => i.value.clone(),
                _ => return Err(EngineError::syntax(format!("invalid table name '{name}'"))),
            },
        };
        let alias_sql = format!(" AS {}", quote_ident(&alias_name));
        // 別名がなければ、外側の式の中の対象の名前で修飾した列（`DB.S.T.ID`、`S.T.ID`）を、走査の別名で修飾し直す。
        let requalify = |e: &datafusion::sql::sqlparser::ast::Expr| {
            let mut e = e.clone();
            if alias.is_none() {
                let target: Vec<String> = name
                    .0
                    .iter()
                    .filter_map(|p| match p {
                        ObjectNamePart::Identifier(i) => Some(i.value.clone()),
                        _ => None,
                    })
                    .collect();
                let mut v = Requalify {
                    target,
                    alias: datafusion::sql::sqlparser::ast::Ident::with_quote(
                        '"',
                        alias_name.clone(),
                    ),
                    depth: 0,
                };
                let _ = datafusion::sql::sqlparser::ast::VisitMut::visit(&mut e, &mut v);
            }
            e
        };
        let set_exprs: Vec<String> = assignments
            .iter()
            .zip(&assign)
            .map(|(a, p)| {
                let mut expr = requalify(&a.value);
                if crate::formats::stored_tz(base.field(*p).data_type()) {
                    crate::functions::preserve_offset(&mut expr)?;
                }
                Ok(expr.to_string())
            })
            .collect::<Result<_>>()?;
        let where_sql = selection
            .map(|e| format!(" WHERE {}", requalify(e)))
            .unwrap_or_default();
        let mut select = vec![quote_ident(&hidden.file), quote_ident(&hidden.row)];
        for (k, e) in set_exprs.iter().enumerate() {
            select.push(format!(
                "({e}) AS {}",
                quote_ident(&format!("__shirokuma_set_{k}"))
            ));
        }
        let query = format!(
            "SELECT {} FROM {}{alias_sql}{where_sql}",
            select.join(", "),
            quote_ident(&scan_name)
        );
        let targets: Vec<Arc<Field>> = assign
            .iter()
            .map(|p| Arc::new(base.field(*p).clone()))
            .collect();
        let mut hits = dml::collect_hits(&ctx, &query, &targets).await?;
        // Check all converted assignments before rewriting even the first data file.
        if is_update {
            for (k, &pos) in assign.iter().enumerate() {
                let name = base.field(pos).name();
                if let Some((_, kind)) = target.variants.iter().find(|(n, _)| n == name) {
                    for values in &mut hits.values {
                        values[k] = crate::variant::canonicalize_array(kind, &values[k])?;
                    }
                }
            }
            for (pos, limit) in target.bounded_strings()? {
                if let Some(k) = assign.iter().position(|&p| p == pos) {
                    for values in &hits.values {
                        dml::check_string_length(base.field(pos).name(), &values[k], limit)?;
                    }
                }
            }
        }
        let label = if is_update {
            "number of rows updated"
        } else {
            "number of rows deleted"
        };
        let count = hits.count() as i64;
        if count == 0 {
            return Ok(write_result(target, evidence, None, label, Some(0), pinned));
        }

        let projection = physical_projection(target)?;
        let physical_assign: Vec<_> = assign.iter().map(|&pos| projection[pos]).collect();
        let mut change = SnapshotChange::default();
        // rewrite_file preserves order on UPDATE. Never extrapolate across
        // deleted positions, file boundaries or disjoint predicates.
        if is_update
            && table.metadata().default_sort_order().fields.is_empty()
            && table.metadata().default_partition_spec().is_unpartitioned()
            && hits.rows.len() == 1
            && let Some((&file, positions)) = hits.rows.iter().next()
            && tasks
                .get(file as usize)
                .is_some_and(|t| t.deletes().is_empty())
            && let (Some(&lo), Some(&last)) =
                (positions.keys().next(), positions.keys().next_back())
            && last - lo + 1 == positions.len() as u64
        {
            change.update_range = Some((lo, last + 1));
        }
        let mut updated: Vec<RecordBatch> = Vec::new();
        // Overlap at most two independent file operations. Poll them inside
        // the statement (no detached writers) and consume in original order.
        {
            let mut work = hits.rows.keys().copied().map(|file| {
                let (raw, tasks, schema, hits) = (&raw, &tasks, &rewrite_schema, &hits);
                let (assign, evidence) = (&physical_assign, &evidence);
                async move {
                    let task = tasks
                        .get(file as usize)
                        .ok_or_else(|| EngineError::internal("unknown data file"))?;
                    let batches = raw.rewrite_batches(file, schema).await?;
                    let rewritten = dml::rewrite_file(
                        batches,
                        &hits.rows[&file],
                        &hits.values,
                        is_update.then_some(assign.as_slice()),
                    )?;
                    dml::check_not_null(&rewritten.updated)?;
                    let added = mode.file(table, task, rewritten.kept, evidence).await?;
                    Ok::<_, EngineError>((
                        file,
                        task.data_file_path().to_string(),
                        added,
                        rewritten.updated,
                    ))
                }
            });
            // Finish both in-flight writes even on error before returning
            // the lease. No later pair starts if either operation failed.
            while work.len() > 0 {
                for result in futures::future::join_all(work.by_ref().take(2)).await {
                    let (file, path, added, changed) = result?;
                    let task = &tasks[file as usize];
                    if is_update
                        && (2..=128).contains(&hits.rows.len())
                        && table.metadata().default_sort_order().fields.is_empty()
                        && table.metadata().default_partition_spec().is_unpartitioned()
                        && task.deletes().is_empty()
                        && let [dest] = added.as_slice()
                        && task.record_count() == Some(dest.record_count())
                        && let (Some(&lo), Some(&last)) = (
                            hits.rows[&file].keys().next(),
                            hits.rows[&file].keys().next_back(),
                        )
                    {
                        change.file_ranges.push((
                            path.clone(),
                            dest.file_path().into(),
                            lo,
                            last + 1,
                            dest.record_count(),
                        ));
                    }
                    for batch in changed {
                        updated.push(batch.project(&projection)?);
                    }
                    change.added_data.extend(added);
                    change.removed.insert(path);
                }
            }
        }
        // 書き込み後の検査。満たさない行があれば、何もコミットしない（書いたファイルは借用のプレフィックスの下に
        // 残り、操作の決着の後に回収の手順に渡る）。
        if is_update {
            dml::check_row_access(
                &resolved.security,
                &target.policies,
                &target.timestamp_zones,
                &base,
                updated,
            )
            .await?;
        }
        if matches!(mode, dml::staged::Mode::Preview(_)) {
            // Inspection produces only volatile Parquet bytes. No manifest,
            // file upload or commit is allowed before durable admission.
            return Ok(write_result(
                target,
                evidence,
                None,
                label,
                Some(count),
                pinned,
            ));
        }
        let built = crate::snapshot::build_rewrite_commit(
            table,
            change,
            &evidence,
            if is_update { "update" } else { "delete" },
            &tasks,
        )
        .await?;
        Ok(write_result(
            target,
            evidence,
            Some(built),
            label,
            Some(count),
            pinned,
        ))
    })
}

/// `INSERT INTO t [(cols)] VALUES|SELECT` と `INSERT OVERWRITE`。元の行をDataFusionで作り、Parquetに書いて、
/// コミットの本文を作る。行アクセスポリシーのある表では、入れる行がポリシーを満たすことを確かめる。
fn prepare_insert<'a>(
    ctx: &'a SessionContext,
    target: &'a WriteTarget,
    insert: &'a Insert,
    evidence: Evidence,
    security: &'a SecurityContext,
    streams: &'a [crate::stream::StreamEvidence],
    pinned: Vec<(String, PinnedVersion)>,
) -> BoxFuture<'a, Result<PreparedWrite>> {
    Box::pin(async move {
        if insert.overwrite && target.policies.row_access.is_some() {
            // 見えない行まで消すので拒否する（仕様書 §8.4）。
            return Err(EngineError::unsupported(
                "INSERT OVERWRITE is not supported on a table with a row access policy",
            ));
        }
        if insert.overwrite && target.wap_branch.is_some() {
            return Err(EngineError::unsupported(
                "WRITE WAP supports only INSERT INTO ... VALUES",
            ));
        }
        let source = insert
            .source
            .as_ref()
            .ok_or_else(|| EngineError::syntax("INSERT needs VALUES or SELECT"))?;
        let metadata = target.pinned.table().metadata();
        let identity = crate::row_identity::field_id(metadata)?;
        let pinned_schema = target.pinned.iceberg_schema();
        let mut source = source.clone();
        let indices=pinned_schema.as_struct().fields().iter().enumerate().filter_map(|(i,f)|{
            if !matches!(f.field_type.as_ref(),iceberg::spec::Type::Struct(s) if s.fields().first().is_some_and(|c|c.name=="__lh_utc_us")) {return None}
            if insert.columns.is_empty(){Some(i)}else{insert.columns.iter().position(|c|matches!(c.0.as_slice(),[ObjectNamePart::Identifier(n)] if n.value==f.name))}
        }).collect::<Vec<_>>();
        crate::functions::offset_insert(&mut source, &indices)?;
        let df = ctx.sql(&source.to_string()).await?;
        // 列の数は、行の有無にかかわらず元の問い合わせのスキーマで確かめる（0行でも同じエラーにする）。
        let expected = if insert.columns.is_empty() {
            pinned_schema.as_struct().fields().len()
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
        check_current(target)?;
        let table = target.pinned.table();
        let current_schema = pinned_schema;
        let vectors = target.pinned.vectors().to_vec();
        let arrow_target =
            crate::vector_storage::arrow_schema_with_vectors(current_schema.as_ref(), &vectors)?;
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
        // 書き込み先の変更列（INSERT の列指定がなければ全列）。読み取り元はプロバイダの投影で記録する。
        let written = if insert.columns.is_empty() {
            target_fields
                .iter()
                .map(|f| f.name.clone())
                .collect::<Vec<_>>()
        } else {
            insert
                .columns
                .iter()
                .filter_map(|c| match c.0.last() {
                    Some(ObjectNamePart::Identifier(i)) => Some(i.value.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        crate::access::record_modified(&target.name, written);
        let mut rows: i64 = 0;
        let limits = target.bounded_strings()?;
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
                let vector = vectors.iter().find(|v| v.name == field.name().as_str());
                let mut col = match positions[i] {
                    Some(p) => match vector {
                        Some(_) => crate::vector_storage::coerce_vector_array(b.column(p), field)?,
                        None if crate::formats::stored_tz(field.data_type()) => {
                            crate::formats::store_tz(ctx, b.column(p), field.data_type())?
                        }
                        None => cast_with_options(
                            b.column(p),
                            field.data_type(),
                            &CastOptions {
                                safe: false,
                                ..Default::default()
                            },
                        )?,
                    },
                    None => new_null_array(field.data_type(), b.num_rows()),
                };
                if let Some((_, kind)) = target.variants.iter().find(|(n, _)| n == field.name()) {
                    col = crate::variant::canonicalize_array(kind, &col)?;
                }
                cols.push(col);
            }
            rows += b.num_rows() as i64;
            dml::check_required_fields(&arrow_target, &cols)?;
            for &(pos, limit) in &limits {
                dml::check_string_length(arrow_target.field(pos).name(), &cols[pos], limit)?;
            }
            aligned.push(RecordBatch::try_new(Arc::clone(&arrow_target), cols)?);
        }
        // 書き込み後の検査（ADR-0001 §8）: 入れる行が行アクセスポリシーを満たすこと。ファイルを書く前に確かめる。
        dml::check_row_access(
            security,
            &target.policies,
            &target.timestamp_zones,
            &arrow_target,
            aligned.clone(),
        )
        .await?;

        // 0行なら何も書かず、コミットもしない（OVERWRITE は、0行でも中身を空にする）。
        // ただし Stream を消費した INSERT は、0行でも消費の証拠を出力コミットの summary に残す。
        if rows == 0 && !insert.overwrite && streams.is_empty() {
            return Ok(write_result(
                target,
                evidence,
                None,
                "number of rows inserted",
                Some(0),
                pinned,
            ));
        }
        if let Some(id) = identity {
            aligned = crate::row_identity::assign(metadata.current_schema(), id, aligned)?;
        }
        let data_files = dml::write_data_files(table, aligned, &evidence).await?;
        let change = SnapshotChange {
            added_data: data_files,
            remove_all: insert.overwrite,
            streams: streams.to_vec(),
            ..Default::default()
        };
        let built = if let Some(branch) = target.wap_branch.as_deref() {
            crate::snapshot::build_branch_commit(table, change, &evidence, "wap", branch).await?
        } else {
            build_commit(
                table,
                change,
                &evidence,
                if insert.overwrite {
                    "insert-overwrite"
                } else {
                    "insert"
                },
            )
            .await?
        };
        Ok(write_result(
            target,
            evidence,
            Some(built),
            "number of rows inserted",
            Some(rows),
            pinned,
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_outcomes_fail_closed() {
        let check = |status| {
            check_atomic_response(Some(CommitResponse {
                status,
                body: serde_json::Value::Null,
            }))
        };
        for status in [200, 204] {
            check(status).unwrap();
        }
        for status in [400, 404, 405, 501] {
            assert_eq!(
                check(status).unwrap_err().code,
                ErrorCode::FeatureNotSupported
            );
        }
        for result in [
            check_atomic_response(None),
            check(202),
            check(409),
            check(500),
        ] {
            assert_eq!(result.unwrap_err().code, ErrorCode::OperationOutcomeUnknown);
        }
    }

    #[test]
    fn joined_changes_use_checked_merge() {
        for sql in [
            "UPDATE DB.S.T SET A = 1 FROM DB.S.U WHERE DB.S.T.ID = DB.S.U.ID",
            "DELETE FROM DB.S.T USING DB.S.U WHERE DB.S.T.ID = DB.S.U.ID",
        ] {
            let stmt = parse_one(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
            let DFStatement::Statement(stmt) = stmt else {
                panic!("{sql}: expected statement");
            };
            assert!(matches!(stmt.as_ref(), Statement::Merge(_)));
        }
    }

    #[tokio::test]
    async fn partitioned_table_writes_are_rejected_before_rewriting() {
        use iceberg::spec::{
            FormatVersion, PrimitiveType, SortOrder, TableMetadataBuilder, Transform,
            UnboundPartitionSpec,
        };
        let schema = Schema::builder()
            .with_fields(vec![Arc::new(NestedField::optional(
                1,
                "K",
                Type::Primitive(PrimitiveType::Long),
            ))])
            .build()
            .unwrap();
        let spec = UnboundPartitionSpec::builder()
            .add_partition_field(1, "K_IDENTITY", Transform::Identity)
            .unwrap()
            .build();
        let metadata = TableMetadataBuilder::new(
            schema,
            spec,
            SortOrder::unsorted_order(),
            "memory://partitioned".into(),
            FormatVersion::V2,
            HashMap::new(),
        )
        .unwrap()
        .build()
        .unwrap()
        .metadata;
        let table = Table::builder()
            .metadata(metadata)
            .identifier(TableIdent::new(
                NamespaceIdent::new("ns".into()),
                "t".into(),
            ))
            .file_io(iceberg::io::FileIO::new_with_memory())
            .runtime(iceberg::Runtime::current())
            .build()
            .unwrap();
        let err = check_writable_partitioning(&table).unwrap_err();
        assert_eq!(err.code, ErrorCode::FeatureNotSupported, "{err}");
    }

    fn ml_select_result() -> StatementResult {
        let schema = Arc::new(ArrowSchema::new(vec![
            Field::new("TS", DataType::Int64, true),
            Field::new("Y", DataType::Float64, true),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from((0..16).collect::<Vec<i64>>())) as ArrayRef,
                Arc::new(datafusion::arrow::array::Float64Array::from(vec![1.0; 16])) as ArrayRef,
            ],
        )
        .unwrap();
        StatementResult {
            schema,
            batches: vec![batch],
            pinned: Vec::new(),
            mapping_pins: Vec::new(),
            committed_snapshot: None,
            access: None,
        }
    }

    fn ml_classification_select_result() -> StatementResult {
        let schema = Arc::new(ArrowSchema::new(vec![
            Field::new("F", DataType::Float64, true),
            Field::new("LABEL", DataType::Int64, true),
        ]));
        let features: Vec<f64> = (0..16)
            .map(|index| if index % 2 == 0 { -1.0 } else { 1.0 })
            .collect();
        let labels: Vec<i64> = (0..16).map(|index| (index % 2) as i64).collect();
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(datafusion::arrow::array::Float64Array::from(features)) as ArrayRef,
                Arc::new(Int64Array::from(labels)) as ArrayRef,
            ],
        )
        .unwrap();
        StatementResult {
            schema,
            batches: vec![batch],
            pinned: Vec::new(),
            mapping_pins: Vec::new(),
            committed_snapshot: None,
            access: None,
        }
    }

    async fn wait_for_waiter(queue: &crate::runtime::TestQueue) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while queue.waiting() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the next operation did not wait for admission");
    }

    #[tokio::test]
    async fn ml_admission_spans_select_and_blocking_fit_until_release() {
        let queue = crate::runtime::TestQueue::new(1);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let stop = Arc::new(crate::cancel::Cancel::default());
        let first_queue = queue.clone();
        let first = tokio::spawn(crate::cancel::scope(Arc::clone(&stop), async move {
            let ml = crate::ml::MlAction::Train { season_length: 7 };
            prepare_ml_with_admission(
                first_queue.admit(),
                async { Ok(Prepared::Done(ml_select_result())) },
                &ml,
                move |series, _, _, _| {
                    assert_eq!(series.times.len(), 16);
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok(vec![1])
                },
            )
            .await
        }));
        tokio::time::timeout(std::time::Duration::from_secs(5), started_rx)
            .await
            .expect("training did not start")
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), stop.admitted())
            .await
            .expect("admission was not notified while fit was running");
        assert_eq!(queue.running(), 1);
        assert_eq!(queue.admitted(), 1);

        let second_queue = queue.clone();
        let second_started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let second_flag = Arc::clone(&second_started);
        let second_stop = Arc::new(crate::cancel::Cancel::default());
        let second = tokio::spawn(crate::cancel::scope(Arc::clone(&second_stop), async move {
            let ml = crate::ml::MlAction::Train { season_length: 7 };
            prepare_ml_with_admission(
                second_queue.admit(),
                async move {
                    second_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(Prepared::Done(ml_select_result()))
                },
                &ml,
                |_, _, _, _| Ok(vec![2]),
            )
            .await
        }));
        wait_for_waiter(&queue).await;
        assert_eq!(queue.running(), 1);
        assert_eq!(queue.admitted(), 1);
        assert!(!second_started.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!second.is_finished());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), second_stop.admitted())
                .await
                .is_err(),
            "a waiting ML operation must not be notified as admitted"
        );

        release_tx.send(()).unwrap();
        let first = tokio::time::timeout(std::time::Duration::from_secs(5), first)
            .await
            .expect("the first ML operation did not finish")
            .unwrap()
            .unwrap();
        assert!(matches!(first, crate::ml::MlOutcome::Train { .. }));
        let second = tokio::time::timeout(std::time::Duration::from_secs(5), second)
            .await
            .expect("the second ML operation did not resume")
            .unwrap()
            .unwrap();
        assert!(matches!(second, crate::ml::MlOutcome::Train { .. }));
        assert!(second_started.load(std::sync::atomic::Ordering::SeqCst));
        tokio::time::timeout(std::time::Duration::from_secs(5), second_stop.admitted())
            .await
            .expect("the second admission was not notified");
        assert_eq!(queue.admitted(), 2);
        assert_eq!(queue.running(), 0);
        assert_eq!(queue.waiting(), 0);
    }

    #[tokio::test]
    async fn aborting_ml_future_keeps_admission_until_blocking_fit_ends() {
        let queue = crate::runtime::TestQueue::new(1);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let first_queue = queue.clone();
        let first = tokio::spawn(async move {
            let ml = crate::ml::MlAction::Train { season_length: 7 };
            prepare_ml_with_admission(
                first_queue.admit(),
                async { Ok(Prepared::Done(ml_select_result())) },
                &ml,
                move |_, _, _, _| {
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok(vec![1])
                },
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), started_rx)
            .await
            .expect("training did not start")
            .unwrap();

        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        assert_eq!(
            queue.running(),
            1,
            "the blocking fit must still hold the ticket"
        );
        assert_eq!(queue.admitted(), 1);

        let second_queue = queue.clone();
        let second = tokio::spawn(async move {
            let ml = crate::ml::MlAction::Train { season_length: 7 };
            prepare_ml_with_admission(
                second_queue.admit(),
                async { Ok(Prepared::Done(ml_select_result())) },
                &ml,
                |_, _, _, _| Ok(vec![2]),
            )
            .await
        });
        wait_for_waiter(&queue).await;
        assert!(
            !second.is_finished(),
            "the next ML operation must wait for the aborted fit"
        );
        assert_eq!(queue.running(), 1);
        assert_eq!(queue.admitted(), 1);

        release_tx.send(()).unwrap();
        let second = tokio::time::timeout(std::time::Duration::from_secs(5), second)
            .await
            .expect("the next ML operation did not resume after the fit ended")
            .unwrap()
            .unwrap();
        assert!(matches!(second, crate::ml::MlOutcome::Train { .. }));
        assert_eq!(queue.admitted(), 2);
        assert_eq!(queue.running(), 0);
    }

    #[tokio::test]
    async fn classification_admission_spans_select_and_blocking_fit_until_release() {
        let queue = crate::runtime::TestQueue::new(1);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let stop = Arc::new(crate::cancel::Cancel::default());
        let first_queue = queue.clone();
        let first = tokio::spawn(crate::cancel::scope(Arc::clone(&stop), async move {
            let ml = crate::ml::MlAction::TrainClassification;
            prepare_classification_with_admission(
                first_queue.admit(),
                async { Ok(Prepared::Done(ml_classification_select_result())) },
                &ml,
                move |data, _, _| {
                    assert_eq!(data.features.len(), 1);
                    assert_eq!(data.features[0].len(), 16);
                    assert_eq!(data.labels.len(), 16);
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok(vec![1])
                },
            )
            .await
        }));
        tokio::time::timeout(std::time::Duration::from_secs(5), started_rx)
            .await
            .expect("training did not start")
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), stop.admitted())
            .await
            .expect("admission was not notified while classification fit was running");
        assert_eq!(queue.running(), 1);
        assert_eq!(queue.admitted(), 1);

        let second_queue = queue.clone();
        let second_started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let second_flag = Arc::clone(&second_started);
        let second = tokio::spawn(async move {
            let ml = crate::ml::MlAction::TrainClassification;
            prepare_classification_with_admission(
                second_queue.admit(),
                async move {
                    second_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(Prepared::Done(ml_classification_select_result()))
                },
                &ml,
                |_, _, _| Ok(vec![2]),
            )
            .await
        });
        wait_for_waiter(&queue).await;
        assert!(!second_started.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!second.is_finished());
        assert_eq!(queue.running(), 1);
        assert_eq!(queue.admitted(), 1);

        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        assert_eq!(queue.running(), 1);
        assert_eq!(queue.admitted(), 1);
        assert!(!second.is_finished());

        release_tx.send(()).unwrap();
        let second = tokio::time::timeout(std::time::Duration::from_secs(5), second)
            .await
            .expect("the next classification operation did not resume")
            .unwrap()
            .unwrap();
        assert!(matches!(second, crate::ml::MlOutcome::Train { .. }));
        assert!(second_started.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(queue.admitted(), 2);
        assert_eq!(queue.running(), 0);
        assert_eq!(queue.waiting(), 0);
    }

    #[test]
    fn logical_type_metadata_tracks_inference_without_changing_passed_types() {
        use datafusion::arrow::array::Array;

        let binding = Binding {
            column_types: vec![
                ("PAYLOAD".into(), "VARIANT".into()),
                ("OBJ".into(), "OBJECT".into()),
                ("ARR".into(), "ARRAY".into()),
                ("TEXT".into(), "VARCHAR".into()),
                ("ID".into(), "BIGINT".into()),
            ],
            ..Binding::table("T", "DB", "S")
        };
        let types = crate::variant::TypeCatalog::from_scope(&[binding], &[]);
        let mut stmt = parse_one(
            "SELECT PAYLOAD AS P, PAYLOAD:user.name AS PATH, CAST(PAYLOAD AS VARCHAR) AS V, \
             TO_JSON(OBJ) AS J, NULL AS N, ARR AS A, TEXT AS TXT, ID AS ID FROM T",
        )
        .unwrap();
        crate::variant::rewrite_statement(&mut stmt, &types).unwrap();
        let logical_types = infer_query_logical_types(&stmt, &types).unwrap().unwrap();
        assert_eq!(
            logical_types,
            vec![
                "VARIANT", "VARIANT", "VARCHAR", "VARCHAR", "NULL", "ARRAY", "VARCHAR", "BIGINT"
            ]
        );
        let schema = Arc::new(ArrowSchema::new(vec![
            Field::new("P", DataType::Utf8, true).with_metadata(std::collections::HashMap::from([
                ("PARQUET:field_id".to_string(), "1".to_string()),
            ])),
            Field::new("PATH", DataType::Utf8, true),
            Field::new("V", DataType::Utf8, true),
            Field::new("J", DataType::Utf8, true),
            Field::new("N", DataType::Null, true),
            Field::new("A", DataType::Utf8, true),
            Field::new("TXT", DataType::Utf8, true),
            Field::new("ID", DataType::Int64, true),
        ]));
        let columns: Vec<ArrayRef> = vec![
            Arc::new(StringArray::from(vec!["{\"a\":1}"])),
            Arc::new(StringArray::from(vec!["Ada"])),
            Arc::new(StringArray::from(vec!["{\"a\":1}"])),
            Arc::new(StringArray::from(vec!["{\"a\":1}"])),
            new_null_array(&DataType::Null, 1),
            Arc::new(StringArray::from(vec!["[1,2]"])),
            Arc::new(StringArray::from(vec!["text"])),
            Arc::new(Int64Array::from(vec![7])),
        ];
        let batch = RecordBatch::try_new(Arc::clone(&schema), columns).unwrap();
        let (annotated, batches) =
            annotate_logical_types(Arc::clone(&schema), vec![batch], Some(&logical_types)).unwrap();
        let fields = annotated.fields();
        assert_eq!(
            fields[0]
                .metadata()
                .get(LOGICAL_TYPE_METADATA_KEY)
                .map(String::as_str),
            Some("VARIANT")
        );
        assert_eq!(
            fields[0]
                .metadata()
                .get("PARQUET:field_id")
                .map(String::as_str),
            Some("1")
        );
        assert_eq!(
            fields[1]
                .metadata()
                .get(LOGICAL_TYPE_METADATA_KEY)
                .map(String::as_str),
            Some("VARIANT")
        );
        assert_eq!(fields[2].metadata().get(LOGICAL_TYPE_METADATA_KEY), None);
        assert_eq!(fields[3].metadata().get(LOGICAL_TYPE_METADATA_KEY), None);
        assert_eq!(fields[4].metadata().get(LOGICAL_TYPE_METADATA_KEY), None);
        assert_eq!(
            fields[5]
                .metadata()
                .get(LOGICAL_TYPE_METADATA_KEY)
                .map(String::as_str),
            Some("ARRAY")
        );
        assert_eq!(fields[6].metadata().get(LOGICAL_TYPE_METADATA_KEY), None);
        assert_eq!(fields[7].metadata().get(LOGICAL_TYPE_METADATA_KEY), None);
        assert_eq!(fields[0].data_type(), &DataType::Utf8);
        assert_eq!(fields[4].data_type(), &DataType::Null);
        assert_eq!(fields[7].data_type(), &DataType::Int64);
        assert_eq!(batches[0].schema(), annotated);
        assert_eq!(
            batches[0]
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap()
                .value(0),
            "{\"a\":1}"
        );
        assert_eq!(batches[0].column(4).data_type(), &DataType::Null);
        assert_eq!(
            batches[0]
                .column(7)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .value(0),
            7
        );

        let mut plain = parse_one("SELECT TEXT AS ALIAS FROM T").unwrap();
        crate::variant::rewrite_statement(&mut plain, &types).unwrap();
        let plain_types = infer_query_logical_types(&plain, &types).unwrap().unwrap();
        assert_eq!(plain_types, vec!["VARCHAR"]);
        let plain_schema = Arc::new(ArrowSchema::new(vec![Field::new(
            "ALIAS",
            DataType::Utf8,
            true,
        )]));
        let plain_batch = RecordBatch::try_new(
            Arc::clone(&plain_schema),
            vec![Arc::new(StringArray::from(vec!["text"]))],
        )
        .unwrap();
        let (plain_annotated, plain_batches) = annotate_logical_types(
            Arc::clone(&plain_schema),
            vec![plain_batch],
            Some(&plain_types),
        )
        .unwrap();
        assert!(Arc::ptr_eq(&plain_schema, &plain_annotated));
        assert_eq!(plain_batches[0].schema(), plain_annotated);
        assert!(
            plain_annotated
                .fields()
                .iter()
                .all(|field| field.metadata().is_empty())
        );
    }

    fn maintenance_test_metadata(
        location: &str,
        sort_fields: &[i32],
        hidden: bool,
        nested: bool,
    ) -> TableMetadata {
        use iceberg::spec::{
            FormatVersion, PrimitiveType, StructType, TableMetadataBuilder, UnboundPartitionSpec,
        };
        let mut fields: Vec<Arc<NestedField>> = vec![
            Arc::new(NestedField::optional(
                1,
                "K",
                Type::Primitive(PrimitiveType::Long),
            )),
            Arc::new(NestedField::optional(
                2,
                "S",
                Type::Primitive(PrimitiveType::String),
            )),
            Arc::new(NestedField::optional(
                3,
                "V",
                Type::Primitive(PrimitiveType::Long),
            )),
        ];
        if hidden {
            fields.push(Arc::new(NestedField::required(
                4,
                "HIDDEN",
                Type::Primitive(PrimitiveType::String),
            )));
        }
        if nested {
            fields.push(Arc::new(NestedField::optional(
                5,
                "NEST",
                Type::Struct(StructType::new(vec![])),
            )));
        }
        let schema = Schema::builder().with_fields(fields).build().unwrap();
        let sort_order = if sort_fields.is_empty() {
            SortOrder::unsorted_order()
        } else {
            SortOrder::builder()
                .with_fields(
                    sort_fields
                        .iter()
                        .map(|&source_id| SortField {
                            source_id,
                            transform: Transform::Identity,
                            direction: SortDirection::Ascending,
                            null_order: NullOrder::First,
                        })
                        .collect(),
                )
                .build(&schema)
                .unwrap()
        };
        let mut props = HashMap::new();
        if hidden {
            props.insert(
                crate::row_identity::FIELD_ID_PROPERTY.to_owned(),
                "4".to_owned(),
            );
        }
        TableMetadataBuilder::new(
            schema,
            UnboundPartitionSpec::builder().build(),
            sort_order,
            location.to_owned(),
            FormatVersion::V2,
            props,
        )
        .unwrap()
        .build()
        .unwrap()
        .metadata
    }

    fn maintenance_test_table_on(metadata: TableMetadata, file_io: iceberg::io::FileIO) -> Table {
        Table::builder()
            .metadata(metadata)
            .identifier(TableIdent::new(
                NamespaceIdent::new("ns".to_owned()),
                "t".to_owned(),
            ))
            .file_io(file_io)
            .runtime(iceberg::Runtime::current())
            .build()
            .unwrap()
    }

    fn maintenance_test_table(metadata: TableMetadata) -> Table {
        maintenance_test_table_on(metadata, iceberg::io::FileIO::new_with_memory())
    }

    type MaintenanceRow<'a> = (Option<i64>, Option<&'a str>, Option<i64>, Option<&'a str>);

    fn maintenance_test_batch(schema: &SchemaRef, rows: &[MaintenanceRow<'_>]) -> RecordBatch {
        let fields: Vec<Field> = schema.fields().iter().map(|f| f.as_ref().clone()).collect();
        let mut columns: Vec<ArrayRef> = Vec::with_capacity(fields.len());
        for field in &fields {
            columns.push(match field.name().as_str() {
                "K" => Arc::new(Int64Array::from(
                    rows.iter().map(|row| row.0).collect::<Vec<_>>(),
                )),
                "S" => Arc::new(StringArray::from(
                    rows.iter().map(|row| row.1).collect::<Vec<_>>(),
                )),
                "V" => Arc::new(Int64Array::from(
                    rows.iter().map(|row| row.2).collect::<Vec<_>>(),
                )),
                "HIDDEN" => Arc::new(StringArray::from(
                    rows.iter().map(|row| row.3).collect::<Vec<_>>(),
                )),
                other => panic!("unexpected test column {other}"),
            });
        }
        RecordBatch::try_new(Arc::new(ArrowSchema::new(fields)), columns).unwrap()
    }

    async fn vector_test_fixed(rows: &[Option<&[f32]>], size: usize, target: &Field) -> ArrayRef {
        use datafusion::arrow::array::{FixedSizeListBuilder, Float32Builder};
        let mut builder = FixedSizeListBuilder::new(Float32Builder::new(), size as i32);
        for row in rows {
            match row {
                Some(values) => {
                    for &value in *values {
                        builder.values().append_value(value);
                    }
                    builder.append(true);
                }
                None => {
                    for _ in 0..size {
                        builder.values().append_value(0.0);
                    }
                    builder.append(false);
                }
            }
        }
        let raw: ArrayRef = Arc::new(builder.finish());
        crate::vector_storage::coerce_vector_array(&raw, target).unwrap()
    }

    #[tokio::test]
    async fn vector_iceberg_write_and_fixed_size_read_round_trip() {
        use datafusion::arrow::array::{Array, Float64Array};
        use datafusion::catalog::TableProvider;
        use iceberg::spec::{
            FormatVersion, PrimitiveType, TableMetadataBuilder, UnboundPartitionSpec,
        };
        let location = "/tmp/vector-test-table";
        let schema = Schema::builder()
            .with_fields(vec![
                Arc::new(NestedField::optional(
                    1,
                    "ID",
                    Type::Primitive(PrimitiveType::Long),
                )),
                Arc::new(NestedField::optional(
                    2,
                    "A",
                    crate::types::vector_iceberg_type(3),
                )),
                Arc::new(NestedField::optional(
                    4,
                    "B",
                    crate::types::vector_iceberg_type(5),
                )),
            ])
            .build()
            .unwrap();
        let metadata = TableMetadataBuilder::new(
            schema,
            UnboundPartitionSpec::builder().build(),
            SortOrder::unsorted_order(),
            location.to_owned(),
            FormatVersion::V2,
            HashMap::new(),
        )
        .unwrap()
        .build()
        .unwrap()
        .metadata;
        let file_io = iceberg::io::FileIO::new_with_memory();
        let table = maintenance_test_table_on(metadata, file_io.clone());
        let column_types = vec![
            ("ID".to_string(), "BIGINT".to_string()),
            ("A".to_string(), "VECTOR(FLOAT,3)".to_string()),
            ("B".to_string(), "VECTOR(FLOAT,5)".to_string()),
        ];
        let vectors = crate::vector_storage::vectors_from_schema_and_types(
            table.metadata().current_schema(),
            &column_types,
        )
        .unwrap();
        let arrow = crate::vector_storage::arrow_schema_with_vectors(
            table.metadata().current_schema(),
            &vectors,
        )
        .unwrap();
        let a = vector_test_fixed(
            &[Some(&[1.0, 0.0, 0.0]), Some(&[0.0, 1.0, 0.0])],
            3,
            arrow.field(1),
        )
        .await;
        let b =
            vector_test_fixed(&[Some(&[1.0, 2.0, 3.0, 4.0, 5.0]), None], 5, arrow.field(2)).await;
        let batch =
            RecordBatch::try_new(arrow, vec![Arc::new(Int64Array::from(vec![10, 20])), a, b])
                .unwrap();
        let evidence = Evidence {
            operation: shirokuma_core::id::OperationId(31),
            child: 0,
        };
        let files = dml::write_data_files(&table, vec![batch], &evidence)
            .await
            .unwrap();
        assert_eq!(files.len(), 1);
        let commit = build_commit(
            &table,
            SnapshotChange {
                added_data: files,
                ..Default::default()
            },
            &evidence,
            "insert",
        )
        .await
        .unwrap();
        let updates: Vec<TableUpdate> = serde_json::from_value(commit.body.updates).unwrap();
        let mut builder = TableMetadataBuilder::new_from_metadata(table.metadata().clone(), None);
        for update in updates {
            builder = update.apply(builder).unwrap();
        }
        let published = maintenance_test_table_on(builder.build().unwrap().metadata, file_io);

        let mut pinned = PinnedTable::pin(published, None, None).unwrap();
        pinned.attach_vectors(&column_types).unwrap();
        assert!(matches!(
            pinned.schema().field(1).data_type(),
            DataType::FixedSizeList(_, 3)
        ));
        assert!(matches!(
            pinned.schema().field(2).data_type(),
            DataType::FixedSizeList(_, 5)
        ));
        let ctx = base_session(&SecurityContext::default());
        register_provider(&ctx, "DB.S.T", Arc::new(pinned)).unwrap();
        let mut stmt = parse_one(
            "SELECT ID, A, B, \
             VECTOR_INNER_PRODUCT(A, CAST('[1,0,0]' AS VECTOR(FLOAT,3))) AS DOT \
             FROM DB.S.T ORDER BY ID",
        )
        .unwrap();
        crate::vector::rewrite_statement(&mut stmt).unwrap();
        crate::variant::rewrite_statement(&mut stmt, &crate::variant::TypeCatalog::empty())
            .unwrap();
        let batches = ctx
            .sql(&stmt.to_string())
            .await
            .unwrap()
            .collect()
            .await
            .unwrap();
        assert_eq!(batches.len(), 1);
        let batch = &batches[0];
        assert_eq!(batch.num_rows(), 2);
        assert!(matches!(
            batch.column(1).data_type(),
            DataType::FixedSizeList(child, 3) if child.data_type() == &DataType::Float32
        ));
        assert!(matches!(
            batch.column(2).data_type(),
            DataType::FixedSizeList(_, 5)
        ));
        let a = batch
            .column(1)
            .as_any()
            .downcast_ref::<datafusion::arrow::array::FixedSizeListArray>()
            .unwrap();
        let a_values = a
            .values()
            .as_any()
            .downcast_ref::<datafusion::arrow::array::Float32Array>()
            .unwrap();
        assert_eq!(a_values.values(), &[1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        let b = batch
            .column(2)
            .as_any()
            .downcast_ref::<datafusion::arrow::array::FixedSizeListArray>()
            .unwrap();
        assert!(!b.is_null(0));
        assert!(b.is_null(1));
        let dot = batch
            .column(3)
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        assert_eq!(dot.values(), &[1.0, 0.0]);
    }

    fn vector_row_identity_metadata() -> TableMetadata {
        use iceberg::spec::{FormatVersion, TableMetadataBuilder, UnboundPartitionSpec};
        let columns = vec![
            ColumnSpec {
                name: "ID".into(),
                logical_type: "BIGINT".into(),
                nullable: true,
            },
            ColumnSpec {
                name: "A".into(),
                logical_type: "VECTOR(FLOAT,3)".into(),
                nullable: true,
            },
            ColumnSpec {
                name: "B".into(),
                logical_type: "VECTOR(FLOAT,5)".into(),
                nullable: true,
            },
        ];
        let (fields, row_id) = initial_table_fields(&columns, true).unwrap();
        let row_id = row_id.unwrap();
        let schema = Schema::builder().with_fields(fields).build().unwrap();
        let properties = HashMap::from([(
            crate::row_identity::FIELD_ID_PROPERTY.to_owned(),
            row_id.to_string(),
        )]);
        let metadata = TableMetadataBuilder::new(
            schema,
            UnboundPartitionSpec::builder().build(),
            SortOrder::unsorted_order(),
            "/tmp/vector-insert-table".to_owned(),
            FormatVersion::V2,
            properties,
        )
        .unwrap()
        .build()
        .unwrap()
        .metadata;
        // カタログがトップレベルを先に振り直しても、記録した行IDと一致する。
        assert_eq!(
            crate::row_identity::field_id(&metadata).unwrap(),
            Some(row_id)
        );
        metadata
    }

    #[test]
    fn vector_row_identity_field_ids_match_catalog_reassignment() {
        let columns = vec![
            ColumnSpec {
                name: "ID".into(),
                logical_type: "BIGINT".into(),
                nullable: true,
            },
            ColumnSpec {
                name: "X".into(),
                logical_type: "VECTOR(FLOAT,2)".into(),
                nullable: true,
            },
            ColumnSpec {
                name: "Y".into(),
                logical_type: "VECTOR(FLOAT,3)".into(),
                nullable: true,
            },
        ];
        let (fields, row_id) = initial_table_fields(&columns, true).unwrap();
        let row_id = row_id.unwrap();
        assert_eq!(row_id, 4);
        let ids: Vec<(String, i32, Option<i32>)> = fields
            .iter()
            .map(|field| {
                let element = match field.field_type.as_ref() {
                    Type::List(list) => Some(list.element_field.id),
                    _ => None,
                };
                (field.name.clone(), field.id, element)
            })
            .collect();
        assert_eq!(
            ids,
            vec![
                ("ID".into(), 1, None),
                ("X".into(), 2, Some(5)),
                ("Y".into(), 3, Some(6)),
                ("SHIROKUMA_ROW_ID".into(), 4, None),
            ]
        );
        let schema = Schema::builder().with_fields(fields).build().unwrap();
        let properties = HashMap::from([(
            crate::row_identity::FIELD_ID_PROPERTY.to_owned(),
            row_id.to_string(),
        )]);
        let metadata = iceberg::spec::TableMetadataBuilder::new(
            schema,
            iceberg::spec::UnboundPartitionSpec::builder().build(),
            SortOrder::unsorted_order(),
            "/tmp/vector-id-test-table".to_owned(),
            iceberg::spec::FormatVersion::V2,
            properties,
        )
        .unwrap()
        .build()
        .unwrap()
        .metadata;
        assert_eq!(crate::row_identity::field_id(&metadata).unwrap(), Some(4));
    }

    async fn vector_insert_statement(sql: &str) -> Insert {
        let mut stmt = parse_one(sql).unwrap();
        crate::vector::rewrite_statement(&mut stmt).unwrap();
        match stmt {
            DFStatement::Statement(statement) => match *statement {
                Statement::Insert(insert) => insert,
                other => panic!("expected INSERT, got {other}"),
            },
            other => panic!("expected INSERT, got {other}"),
        }
    }

    #[tokio::test]
    async fn vector_insert_values_and_select_are_validated_before_write() {
        use datafusion::arrow::array::FixedSizeListBuilder;
        let metadata = vector_row_identity_metadata();
        let file_io = iceberg::io::FileIO::new_with_memory();
        let table = maintenance_test_table_on(metadata, file_io);
        let column_types = vec![
            ("ID".to_string(), "BIGINT".to_string()),
            ("A".to_string(), "VECTOR(FLOAT,3)".to_string()),
            ("B".to_string(), "VECTOR(FLOAT,5)".to_string()),
        ];
        let mut pinned = PinnedTable::pin(table, None, None).unwrap();
        pinned.attach_vectors(&column_types).unwrap();
        let target = WriteTarget {
            string_limits: vec![],
            timestamp_zones: vec![],
            variants: vec![],
            name: "DB.S.T".into(),
            namespace: "ns".into(),
            table: "t".into(),
            pinned,
            policies: ResolvedPolicies::none(),
            wap_branch: None,
        };
        let ctx = base_session(&SecurityContext::default());
        let security = SecurityContext::default();
        let insert = vector_insert_statement(
            "INSERT INTO DB.S.T VALUES \
             (1, CAST('[1,0,0]' AS VECTOR(FLOAT,3)), CAST('[1,2,3,4,5]' AS VECTOR(FLOAT,5))), \
             (2, NULL, NULL)",
        )
        .await;
        let prepared = prepare_insert(
            &ctx,
            &target,
            &insert,
            Evidence {
                operation: shirokuma_core::id::OperationId(41),
                child: 0,
            },
            &security,
            &[],
            vec![],
        )
        .await
        .unwrap();
        assert_eq!(prepared.rows, Some(2));
        assert!(prepared.body.is_some());

        // INSERT SELECT: 束縛の次元と違うVECTORは書き込む前に拒否する。
        let source_schema = Arc::new(ArrowSchema::new(vec![
            Field::new("ID", DataType::Int64, true),
            Field::new(
                "A",
                DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, true)), 2),
                true,
            ),
            Field::new(
                "B",
                DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, true)), 5),
                true,
            ),
        ]));
        let mut a_builder =
            FixedSizeListBuilder::new(datafusion::arrow::array::Float32Builder::new(), 2);
        for value in [1.0f32, 0.0] {
            a_builder.values().append_value(value);
        }
        a_builder.append(true);
        let mut b_builder =
            FixedSizeListBuilder::new(datafusion::arrow::array::Float32Builder::new(), 5);
        for value in [1.0f32, 2.0, 3.0, 4.0, 5.0] {
            b_builder.values().append_value(value);
        }
        b_builder.append(true);
        let source_batch = RecordBatch::try_new(
            Arc::clone(&source_schema),
            vec![
                Arc::new(Int64Array::from(vec![3])),
                Arc::new(a_builder.finish()),
                Arc::new(b_builder.finish()),
            ],
        )
        .unwrap();
        ctx.register_table(
            datafusion::sql::TableReference::bare("SRC"),
            Arc::new(
                datafusion::datasource::MemTable::try_new(source_schema, vec![vec![source_batch]])
                    .unwrap(),
            ),
        )
        .unwrap();
        let select_insert =
            vector_insert_statement("INSERT INTO DB.S.T SELECT ID, A, B FROM SRC").await;
        let error = prepare_insert(
            &ctx,
            &target,
            &select_insert,
            Evidence {
                operation: shirokuma_core::id::OperationId(42),
                child: 0,
            },
            &security,
            &[],
            vec![],
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::VectorDimensionMismatch);
    }

    #[test]
    fn maintenance_wire_and_key_validation_is_strict() {
        let valid = parse_maintain(
            r#"SHIROKUMA_MAINTAIN {"table":"DB.S.T","action":"cluster","fields":[1,3]}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(valid.table, "DB.S.T");
        assert_eq!(valid.action, MaintainAction::Cluster);
        assert_eq!(valid.fields, vec![1, 3]);
        for action in ["uncluster", "compact"] {
            let wire = format!(
                r#"SHIROKUMA_MAINTAIN {{"table":"DB.S.T","action":"{action}","fields":[]}}"#
            );
            let request = parse_maintain(&wire).unwrap().unwrap();
            assert_eq!(request.action.marker(), action);
            assert!(request.fields.is_empty());
        }
        assert!(parse_maintain("SELECT 1").unwrap().is_none());
        let prefix = r#"SHIROKUMA_MAINTAIN {"table":"DB.S.T","action":"compact","fields":[]}"#;
        assert!(
            parse_one(prefix).is_err(),
            "public SQL parser must reject the wire"
        );
        let invalid_wires = [
            r#"SHIROKUMA_MAINTAIN {"table":"","action":"compact","fields":[]}"#,
            r#"SHIROKUMA_MAINTAIN {"table":"DB.S.T","action":"cluster","fields":[]}"#,
            r#"SHIROKUMA_MAINTAIN {"table":"DB.S.T","action":"uncluster","fields":[1]}"#,
            r#"SHIROKUMA_MAINTAIN {"table":"DB.S.T","action":"compact","fields":[1]}"#,
            r#"SHIROKUMA_MAINTAIN {"table":"DB.S.T","action":"cluster","fields":[1,1]}"#,
            r#"SHIROKUMA_MAINTAIN {"table":"DB.S.T","action":"cluster","fields":[0]}"#,
            r#"SHIROKUMA_MAINTAIN {"table":"DB.S.T","action":"cluster","fields":[-1]}"#,
            r#"SHIROKUMA_MAINTAIN {"table":"DB.S.T","action":"cluster","fields":[1.0]}"#,
            r#"SHIROKUMA_MAINTAIN {"table":"DB.S.T","action":"cluster","fields":["1"]}"#,
            r#"SHIROKUMA_MAINTAIN {"table":"DB.S.T","action":"unknown","fields":[]}"#,
            r#"SHIROKUMA_MAINTAIN {"table":"DB.S.T","action":"compact","fields":[],"extra":1}"#,
            r#"SHIROKUMA_MAINTAIN {"table":"DB.S.T","action":"compact"}"#,
            r#"SHIROKUMA_MAINTAIN not-json"#,
            r#"SHIROKUMA_MAINTAIN {"table":"DB.S.T","action":"compact","fields":[]} trailing"#,
        ];
        for wire in invalid_wires {
            assert!(parse_maintain(wire).is_err(), "{wire}");
        }

        let metadata = maintenance_test_metadata("/tmp/test-table", &[], true, true);
        let variants = vec![("S".to_owned(), "VARIANT".to_owned())];
        let cluster = |fields: Vec<i32>| MaintainRequest {
            table: "DB.S.T".into(),
            action: MaintainAction::Cluster,
            fields,
        };
        assert_eq!(
            validate_maintain_fields(&metadata, &variants, &cluster(vec![1, 3])).unwrap(),
            vec![1, 3]
        );
        for fields in [
            vec![],
            vec![2],
            vec![4],
            vec![5],
            vec![99],
            vec![1, 1],
            vec![0],
        ] {
            assert!(
                validate_maintain_fields(&metadata, &variants, &cluster(fields.clone())).is_err(),
                "{fields:?}"
            );
        }
        let compact = MaintainRequest {
            table: "DB.S.T".into(),
            action: MaintainAction::Compact,
            fields: vec![1],
        };
        assert!(validate_maintain_fields(&metadata, &variants, &compact).is_err());
        let uncluster = MaintainRequest {
            table: "DB.S.T".into(),
            action: MaintainAction::Uncluster,
            fields: vec![],
        };
        assert!(
            validate_maintain_fields(&metadata, &variants, &uncluster)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn cluster_sort_order_reuses_identical_orders_and_allocates_new_ids() {
        let metadata = maintenance_test_metadata("/tmp/test-table", &[1], false, false);
        let (order, updates) = cluster_sort_order(&metadata, &[1]).unwrap();
        assert_eq!(order.order_id, 1);
        assert_eq!(order.fields.len(), 1);
        let updates = serde_json::to_value(updates).unwrap();
        assert_eq!(updates.as_array().unwrap().len(), 1);
        assert_eq!(updates[0]["action"], "set-default-sort-order");
        assert_eq!(updates[0]["sort-order-id"], 1);

        let (order, updates) = cluster_sort_order(&metadata, &[3, 1]).unwrap();
        assert_eq!(order.order_id, 2);
        assert_eq!(order.fields[0].source_id, 3);
        assert_eq!(order.fields[1].source_id, 1);
        assert!(order.fields.iter().all(|field| {
            field.transform == Transform::Identity
                && field.direction == SortDirection::Ascending
                && field.null_order == NullOrder::First
        }));
        let updates = serde_json::to_value(updates).unwrap();
        assert_eq!(updates.as_array().unwrap().len(), 2);
        assert_eq!(updates[0]["action"], "add-sort-order");
        assert_eq!(updates[0]["sort-order"]["order-id"], 2);
        assert_eq!(updates[1]["action"], "set-default-sort-order");
        assert_eq!(updates[1]["sort-order-id"], -1);
    }

    #[tokio::test]
    async fn replace_commit_has_expected_requirements_updates_and_summary() {
        let dir = tempfile::tempdir().unwrap();
        let location = format!("{}/table", dir.path().display());
        let metadata = maintenance_test_metadata(&location, &[], true, false);
        let table = maintenance_test_table(metadata);
        let evidence = Evidence {
            operation: shirokuma_core::id::OperationId(7),
            child: 0,
        };
        let (_, extras) = cluster_sort_order(table.metadata(), &[1]).unwrap();
        let built = build_replace_commit(
            &table,
            SnapshotChange::default(),
            &evidence,
            "cluster",
            extras,
        )
        .await
        .unwrap();
        let requirements = built.body.requirements.as_array().unwrap();
        assert_eq!(requirements.len(), 3);
        assert!(requirements.iter().any(|r| {
            r["type"] == "assert-table-uuid" && r["uuid"] == table.metadata().uuid().to_string()
        }));
        assert!(requirements.iter().any(|r| {
            r["type"] == "assert-ref-snapshot-id"
                && r["ref"] == "main"
                && r["snapshot-id"].is_null()
        }));
        assert!(requirements.iter().any(|r| {
            r["type"] == "assert-current-schema-id"
                && r["current-schema-id"] == table.metadata().current_schema_id()
        }));
        let updates = built.body.updates.as_array().unwrap();
        let actions: Vec<_> = updates
            .iter()
            .map(|u| u["action"].as_str().unwrap())
            .collect();
        assert_eq!(
            actions,
            vec![
                "add-snapshot",
                "set-snapshot-ref",
                "add-sort-order",
                "set-default-sort-order"
            ]
        );
        assert_eq!(updates[1]["ref-name"], "main");
        assert_eq!(updates[2]["sort-order"]["fields"][0]["source-id"], 1);
        assert_eq!(updates[3]["sort-order-id"], -1);
        let snapshot = &updates[0]["snapshot"];
        assert_eq!(snapshot["summary"]["operation"], "replace");
        assert_eq!(snapshot["summary"][evidence.key()], "cluster");

        let built = build_replace_commit(
            &table,
            SnapshotChange::default(),
            &evidence,
            "uncluster",
            vec![TableUpdate::SetDefaultSortOrder { sort_order_id: 0 }],
        )
        .await
        .unwrap();
        let updates = built.body.updates.as_array().unwrap();
        let actions: Vec<_> = updates
            .iter()
            .map(|u| u["action"].as_str().unwrap())
            .collect();
        assert_eq!(
            actions,
            vec!["add-snapshot", "set-snapshot-ref", "set-default-sort-order"]
        );
        assert_eq!(updates[2]["sort-order-id"], 0);
        assert_eq!(updates[0]["snapshot"]["summary"]["operation"], "replace");
        assert_eq!(
            updates[0]["snapshot"]["summary"][evidence.key()],
            "uncluster"
        );
    }

    #[tokio::test]
    async fn write_data_files_sorts_physically_and_records_sort_order_metadata() {
        use datafusion::arrow::array::Array;
        use datafusion::parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

        let dir = tempfile::tempdir().unwrap();
        let location = format!("{}/table", dir.path().display());
        let metadata = maintenance_test_metadata(&location, &[1], true, false);
        let table = maintenance_test_table(metadata);
        let schema = Arc::new(schema_to_arrow_schema(table.metadata().current_schema()).unwrap());
        let first = maintenance_test_batch(
            &schema,
            &[
                (Some(5), Some("e"), Some(50), Some("id-5")),
                (None, Some("n"), Some(0), Some("id-null")),
            ],
        );
        let second = maintenance_test_batch(
            &schema,
            &[
                (Some(2), Some("b"), Some(20), Some("id-2")),
                (Some(1), Some("a"), Some(10), Some("id-1")),
            ],
        );
        let evidence = Evidence {
            operation: shirokuma_core::id::OperationId(11),
            child: 0,
        };
        let files = dml::write_data_files(&table, vec![first.clone(), second.clone()], &evidence)
            .await
            .unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].sort_order_id(), Some(1));
        assert_eq!(files[0].record_count(), 4);
        let bytes = table
            .file_io()
            .new_input(files[0].file_path())
            .unwrap()
            .read()
            .await
            .unwrap();
        let reader = ParquetRecordBatchReaderBuilder::try_new(bytes)
            .unwrap()
            .build()
            .unwrap();
        let mut keys = Vec::new();
        let mut ids = Vec::new();
        for batch in reader {
            let batch = batch.unwrap();
            let key = batch
                .column_by_name("K")
                .unwrap()
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap();
            let hidden = batch
                .column_by_name("HIDDEN")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            for i in 0..batch.num_rows() {
                keys.push((!key.is_null(i)).then(|| key.value(i)));
                ids.push(hidden.value(i).to_string());
            }
        }
        assert_eq!(keys, vec![None, Some(1), Some(2), Some(5)]);
        assert_eq!(
            ids,
            vec![
                "id-null".to_string(),
                "id-1".to_string(),
                "id-2".to_string(),
                "id-5".to_string()
            ]
        );

        let override_order = SortOrder::builder()
            .with_order_id(7)
            .with_fields(vec![SortField {
                source_id: 3,
                transform: Transform::Identity,
                direction: SortDirection::Ascending,
                null_order: NullOrder::First,
            }])
            .build(table.metadata().current_schema())
            .unwrap();
        let evidence2 = Evidence {
            operation: shirokuma_core::id::OperationId(12),
            child: 0,
        };
        let files = dml::write_data_files_ordered(
            &table,
            vec![first.clone(), second.clone()],
            &evidence2,
            Some(&override_order),
            None,
        )
        .await
        .unwrap();
        assert_eq!(files[0].sort_order_id(), Some(7));
        let bytes = table
            .file_io()
            .new_input(files[0].file_path())
            .unwrap()
            .read()
            .await
            .unwrap();
        let reader = ParquetRecordBatchReaderBuilder::try_new(bytes)
            .unwrap()
            .build()
            .unwrap();
        let mut values = Vec::new();
        for batch in reader {
            let batch = batch.unwrap();
            let value = batch
                .column_by_name("V")
                .unwrap()
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap();
            for i in 0..batch.num_rows() {
                if !value.is_null(i) {
                    values.push(value.value(i));
                }
            }
        }
        assert_eq!(values, vec![0, 10, 20, 50]);

        let unsorted_metadata = maintenance_test_metadata(&location, &[], false, false);
        let unsorted_table = maintenance_test_table(unsorted_metadata);
        let unsorted_schema =
            Arc::new(schema_to_arrow_schema(unsorted_table.metadata().current_schema()).unwrap());
        let batch =
            maintenance_test_batch(&unsorted_schema, &[(Some(2), Some("b"), Some(20), None)]);
        let files = dml::write_data_files(&unsorted_table, vec![batch], &evidence)
            .await
            .unwrap();
        assert_eq!(files[0].sort_order_id(), None);
    }

    async fn maintenance_file_rows(
        table: &Table,
        file: &iceberg::spec::DataFile,
    ) -> Vec<(Option<i64>, String)> {
        use datafusion::arrow::array::Array;
        use datafusion::parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

        let bytes = table
            .file_io()
            .new_input(file.file_path())
            .unwrap()
            .read()
            .await
            .unwrap();
        let reader = ParquetRecordBatchReaderBuilder::try_new(bytes)
            .unwrap()
            .build()
            .unwrap();
        let mut rows = Vec::new();
        for batch in reader {
            let batch = batch.unwrap();
            let key = batch
                .column_by_name("K")
                .unwrap()
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap();
            let hidden = batch
                .column_by_name("HIDDEN")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            for i in 0..batch.num_rows() {
                let key = (!key.is_null(i)).then(|| key.value(i));
                rows.push((key, hidden.value(i).to_string()));
            }
        }
        rows
    }

    fn assert_sorted_keys(rows: &[(Option<i64>, String)]) {
        for pair in rows.windows(2) {
            let ordered = match (pair[0].0, pair[1].0) {
                (None, _) | (Some(_), Some(_)) => true,
                (Some(_), None) => false,
            };
            if let (Some(left), Some(right)) = (pair[0].0, pair[1].0) {
                assert!(left <= right, "keys out of order: {left} > {right}");
            } else {
                assert!(ordered, "NULL keys must sort first");
            }
        }
    }

    async fn all_ids(table: &Table, files: &[iceberg::spec::DataFile]) -> Vec<String> {
        let mut ids = Vec::new();
        for file in files {
            ids.extend(
                maintenance_file_rows(table, file)
                    .await
                    .into_iter()
                    .map(|(_, id)| id),
            );
        }
        ids
    }

    #[tokio::test]
    async fn maintenance_forced_small_budget_flushes_sorted_groups_without_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let location = format!("{}/table", dir.path().display());
        let metadata = maintenance_test_metadata(&location, &[1], true, false);
        let file_io = iceberg::io::FileIO::new_with_memory();
        let table = maintenance_test_table_on(metadata, file_io.clone());
        let schema = Arc::new(schema_to_arrow_schema(table.metadata().current_schema()).unwrap());
        let batches = vec![
            maintenance_test_batch(
                &schema,
                &[
                    (Some(5), Some("e"), Some(50), Some("id-5")),
                    (Some(1), Some("a"), Some(10), Some("id-1")),
                ],
            ),
            maintenance_test_batch(
                &schema,
                &[
                    (Some(4), Some("d"), Some(40), Some("id-4")),
                    (Some(2), Some("b"), Some(20), Some("id-2")),
                ],
            ),
            maintenance_test_batch(
                &schema,
                &[
                    (None, Some("n"), Some(0), Some("id-null")),
                    (Some(3), Some("c"), Some(30), Some("id-3")),
                ],
            ),
        ];
        let source_ids: std::collections::BTreeSet<String> =
            ["id-5", "id-1", "id-4", "id-2", "id-null", "id-3"]
                .into_iter()
                .map(str::to_owned)
                .collect();

        // Sorted DML grouping: forced budget=1 flushes every batch into a separate
        // ordered output writer.
        let dml_evidence = Evidence {
            operation: shirokuma_core::id::OperationId(21),
            child: 0,
        };
        let dml_files = dml::write_data_files_ordered_with_budget(
            &table,
            batches.clone(),
            &dml_evidence,
            None,
            None,
            1,
        )
        .await
        .unwrap();
        assert!(
            dml_files.len() >= 2,
            "small budget must create multiple files"
        );
        for file in &dml_files {
            assert_eq!(file.sort_order_id(), Some(1));
            let rows = maintenance_file_rows(&table, file).await;
            assert_sorted_keys(&rows);
        }
        let dml_ids: std::collections::BTreeSet<String> =
            all_ids(&table, &dml_files).await.into_iter().collect();
        assert_eq!(dml_ids.len(), 6);
        assert_eq!(dml_ids, source_ids);

        // Publish three unsorted source files, then stream-rewrite with a forced
        // small maintenance budget so each stream batch is flushed as its own group.
        let mut source_files = Vec::new();
        let source_evidence = Evidence {
            operation: shirokuma_core::id::OperationId(22),
            child: 0,
        };
        let unsorted = SortOrder::unsorted_order();
        for batch in batches {
            source_files.extend(
                dml::write_data_files_ordered(
                    &table,
                    vec![batch],
                    &source_evidence,
                    Some(&unsorted),
                    None,
                )
                .await
                .unwrap(),
            );
        }
        assert_eq!(source_files.len(), 3);
        let commit = build_commit(
            &table,
            SnapshotChange {
                added_data: source_files,
                ..Default::default()
            },
            &source_evidence,
            "insert",
        )
        .await
        .unwrap();
        let updates: Vec<TableUpdate> = serde_json::from_value(commit.body.updates).unwrap();
        let mut builder =
            iceberg::spec::TableMetadataBuilder::new_from_metadata(table.metadata().clone(), None);
        for update in updates {
            builder = update.apply(builder).unwrap();
        }
        let published = maintenance_test_table_on(builder.build().unwrap().metadata, file_io);

        let rewrite_evidence = Evidence {
            operation: shirokuma_core::id::OperationId(23),
            child: 0,
        };
        let rewritten = maintain_rewrite_with_budget(&published, &rewrite_evidence, None, &[], 1)
            .await
            .unwrap();
        assert!(
            rewritten.len() >= 2,
            "small budget must flush multiple maintenance groups"
        );
        let paths: std::collections::BTreeSet<_> = rewritten
            .iter()
            .map(|file| file.file_path().to_string())
            .collect();
        assert_eq!(
            paths.len(),
            rewritten.len(),
            "output file names must be unique"
        );
        for file in &rewritten {
            assert_eq!(file.sort_order_id(), Some(1));
            let rows = maintenance_file_rows(&published, file).await;
            assert_sorted_keys(&rows);
        }
        let rewritten_ids = all_ids(&published, &rewritten).await;
        assert_eq!(rewritten_ids.len(), 6);
        let unique: std::collections::BTreeSet<String> = rewritten_ids.into_iter().collect();
        assert_eq!(unique.len(), 6, "rows must not be duplicated across groups");
        assert_eq!(unique, source_ids);
    }

    #[tokio::test]
    async fn maintenance_rewrite_preserves_legacy_null_row_ids() {
        use datafusion::arrow::array::Array;
        let dir = tempfile::tempdir().unwrap();
        let location = format!("{}/table", dir.path().display());
        let metadata = maintenance_test_metadata(&location, &[1], true, false);
        let table = maintenance_test_table(metadata);
        let read_schema = maintain_read_schema(table.metadata(), &[]).unwrap();
        assert!(read_schema.field_with_name("HIDDEN").unwrap().is_nullable());
        let batch = maintenance_test_batch(
            &read_schema,
            &[
                (Some(2), Some("b"), Some(20), Some("id-2")),
                (Some(1), Some("a"), Some(10), None),
            ],
        );
        let (write_schema, batches) =
            maintain_write_batches(table.metadata(), &[], vec![batch]).unwrap();
        let write_schema = write_schema.expect("nullable row identity needs a relaxed file schema");
        let hidden = write_schema
            .as_struct()
            .fields()
            .iter()
            .find(|field| field.name == "HIDDEN")
            .unwrap();
        assert!(!hidden.required);
        assert_eq!(
            write_schema.schema_id(),
            table.metadata().current_schema_id()
        );
        let evidence = Evidence {
            operation: shirokuma_core::id::OperationId(13),
            child: 0,
        };
        let files =
            dml::write_data_files_ordered(&table, batches, &evidence, None, Some(&write_schema))
                .await
                .unwrap();
        assert_eq!(files[0].sort_order_id(), Some(1));
        let bytes = table
            .file_io()
            .new_input(files[0].file_path())
            .unwrap()
            .read()
            .await
            .unwrap();
        let reader =
            datafusion::parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(
                bytes,
            )
            .unwrap()
            .build()
            .unwrap();
        let mut ids = Vec::new();
        for batch in reader {
            let batch = batch.unwrap();
            let hidden = batch
                .column_by_name("HIDDEN")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            for i in 0..batch.num_rows() {
                ids.push((!hidden.is_null(i)).then(|| hidden.value(i).to_string()));
            }
        }
        assert_eq!(ids, vec![None, Some("id-2".to_string())]);
    }

    fn vector_history_table(
        old_fields: Vec<Arc<NestedField>>,
        current_fields: Vec<Arc<NestedField>>,
    ) -> Table {
        use iceberg::spec::{FormatVersion, TableMetadataBuilder, UnboundPartitionSpec};
        let old_schema = Schema::builder()
            .with_schema_id(0)
            .with_fields(old_fields)
            .build()
            .unwrap();
        let current_schema = Schema::builder()
            .with_schema_id(1)
            .with_fields(current_fields)
            .build()
            .unwrap();
        let metadata = TableMetadataBuilder::new(
            old_schema,
            UnboundPartitionSpec::builder().build(),
            SortOrder::unsorted_order(),
            "/tmp/vector-history-test".to_owned(),
            FormatVersion::V2,
            HashMap::new(),
        )
        .unwrap()
        .build()
        .unwrap()
        .metadata;
        let metadata = TableMetadataBuilder::new_from_metadata(metadata, None)
            .add_schema(current_schema)
            .unwrap()
            .set_current_schema(-1)
            .unwrap()
            .build()
            .unwrap()
            .metadata;
        maintenance_test_table(metadata)
    }

    fn vector_history_binding(columns: &[(&str, &str)]) -> Binding {
        let mut binding = Binding::table("DB.S.T", "ns", "t");
        binding.column_types = columns
            .iter()
            .map(|(name, ty)| ((*name).to_string(), (*ty).to_string()))
            .collect();
        binding.history = Some(shirokuma_contracts::scope::HistoricalRead {
            started_ms: 1_000,
            earliest_ms: 0,
            created_ms: 0,
            before: false,
            point: shirokuma_contracts::scope::HistoryPoint::Offset { seconds: 0 },
            schema_timeline: vec![(0, 0)],
            snapshot_visibility: vec![],
            pending_snapshots: vec![],
        });
        binding
    }

    #[tokio::test]
    async fn time_travel_vector_binding_follows_rename_and_ignores_reused_new_vector_name() {
        use datafusion::arrow::datatypes::DataType;
        use datafusion::catalog::TableProvider;
        use iceberg::spec::PrimitiveType;
        let long = || Type::Primitive(PrimitiveType::Long);
        let table = vector_history_table(
            vec![
                Arc::new(NestedField::optional(1, "ID", long())),
                Arc::new(NestedField::optional(
                    2,
                    "V",
                    crate::types::vector_iceberg_type(3),
                )),
            ],
            vec![
                Arc::new(NestedField::optional(1, "ID", long())),
                Arc::new(NestedField::optional(
                    2,
                    "W",
                    crate::types::vector_iceberg_type(3),
                )),
                Arc::new(NestedField::optional(
                    4,
                    "V",
                    crate::types::vector_iceberg_type(5),
                )),
            ],
        );
        let binding = vector_history_binding(&[
            ("ID", "BIGINT"),
            ("W", "VECTOR(FLOAT,3)"),
            ("V", "VECTOR(FLOAT,2)"),
        ]);
        let pinned = Engine::pin_loaded(table, &binding).unwrap();
        assert_eq!(pinned.version().schema_id, 0);
        assert_eq!(pinned.vectors().len(), 1);
        assert_eq!(pinned.vectors()[0].name, "V");
        assert_eq!(pinned.vectors()[0].dimension, 3);
        assert_eq!(pinned.schema().fields().len(), 2);
        assert_eq!(pinned.schema().field(1).name(), "V");
        assert!(matches!(
            pinned.schema().field(1).data_type(),
            DataType::FixedSizeList(_, 3)
        ));
    }

    #[tokio::test]
    async fn time_travel_binding_ignores_reused_non_vector_column_name() {
        use iceberg::spec::PrimitiveType;
        let long = || Type::Primitive(PrimitiveType::Long);
        let text = || Type::Primitive(PrimitiveType::String);
        let table = vector_history_table(
            vec![
                Arc::new(NestedField::optional(1, "ID", long())),
                Arc::new(NestedField::optional(2, "NOTE", text())),
            ],
            vec![
                Arc::new(NestedField::optional(1, "ID", long())),
                Arc::new(NestedField::optional(4, "NOTE", text())),
            ],
        );
        let binding = vector_history_binding(&[("ID", "BIGINT"), ("NOTE", "VARCHAR")]);
        let pinned = Engine::pin_loaded(table, &binding).unwrap();
        assert_eq!(pinned.version().schema_id, 0);
        assert!(pinned.vectors().is_empty());
    }

    #[tokio::test]
    async fn time_travel_binding_ignores_new_vectors_after_renaming_historical_plain_column() {
        use datafusion::catalog::TableProvider;
        use iceberg::spec::PrimitiveType;
        let long = || Type::Primitive(PrimitiveType::Long);
        let table = vector_history_table(
            vec![Arc::new(NestedField::optional(1, "ID", long()))],
            vec![
                Arc::new(NestedField::optional(1, "NEW_ID", long())),
                Arc::new(NestedField::optional(
                    2,
                    "ID",
                    crate::types::vector_iceberg_type(3),
                )),
                Arc::new(NestedField::optional(
                    4,
                    "EXTRA",
                    crate::types::vector_iceberg_type(5),
                )),
            ],
        );
        let binding = vector_history_binding(&[
            ("NEW_ID", "BIGINT"),
            ("ID", "VECTOR(FLOAT,3)"),
            ("EXTRA", "VECTOR(FLOAT,2)"),
        ]);
        let pinned = Engine::pin_loaded(table, &binding).unwrap();
        assert_eq!(pinned.version().schema_id, 0);
        assert!(pinned.vectors().is_empty());
        assert_eq!(pinned.schema().fields().len(), 1);
        assert_eq!(pinned.schema().field(0).name(), "ID");
        assert_eq!(pinned.schema().field(0).data_type(), &DataType::Int64);
    }

    #[tokio::test]
    async fn time_travel_vector_binding_rejects_reused_column_name() {
        use iceberg::spec::PrimitiveType;
        let table = vector_history_table(
            vec![
                Arc::new(NestedField::optional(
                    1,
                    "ID",
                    Type::Primitive(PrimitiveType::Long),
                )),
                Arc::new(NestedField::optional(
                    2,
                    "X",
                    crate::types::vector_iceberg_type(3),
                )),
            ],
            vec![
                Arc::new(NestedField::optional(
                    1,
                    "ID",
                    Type::Primitive(PrimitiveType::Long),
                )),
                Arc::new(NestedField::optional(
                    4,
                    "X",
                    crate::types::vector_iceberg_type(5),
                )),
            ],
        );
        let binding = vector_history_binding(&[("ID", "BIGINT"), ("X", "VECTOR(FLOAT,2)")]);
        let err = Engine::pin_loaded(table, &binding).unwrap_err();
        assert_eq!(err.code, ErrorCode::CatalogVersionChanged);
    }

    #[tokio::test]
    async fn time_travel_vector_binding_rejects_current_schema_mismatch() {
        use iceberg::spec::PrimitiveType;
        let long = || Type::Primitive(PrimitiveType::Long);
        let old = || {
            vec![
                Arc::new(NestedField::optional(1, "ID", long())),
                Arc::new(NestedField::optional(
                    2,
                    "A",
                    crate::types::vector_iceberg_type(3),
                )),
            ]
        };
        let binding = vector_history_binding(&[("ID", "BIGINT"), ("A", "VECTOR(FLOAT,3)")]);

        // Current schema dropped A while the historical schema still has it.
        let table = vector_history_table(
            old(),
            vec![Arc::new(NestedField::optional(1, "ID", long()))],
        );
        let err = Engine::pin_loaded(table, &binding).unwrap_err();
        assert_eq!(err.code, ErrorCode::CatalogVersionChanged);

        // Current schema reuses A's field ID for a non-VECTOR column.
        let table = vector_history_table(
            old(),
            vec![
                Arc::new(NestedField::optional(1, "ID", long())),
                Arc::new(NestedField::optional(2, "A", long())),
            ],
        );
        let err = Engine::pin_loaded(table, &binding).unwrap_err();
        assert_eq!(err.code, ErrorCode::CatalogVersionChanged);
    }

    fn decimal_insert_target(dir: &tempfile::TempDir) -> (WriteTarget, iceberg::io::FileIO) {
        use iceberg::spec::{
            FormatVersion, PrimitiveType, TableMetadataBuilder, UnboundPartitionSpec,
        };
        let location = format!("{}/table", dir.path().display());
        let schema = Schema::builder()
            .with_fields(vec![
                Arc::new(NestedField::optional(
                    1,
                    "ID",
                    Type::Primitive(PrimitiveType::Long),
                )),
                Arc::new(NestedField::optional(
                    2,
                    "DEC_VALUE",
                    Type::Primitive(PrimitiveType::Decimal {
                        precision: 38,
                        scale: 10,
                    }),
                )),
            ])
            .build()
            .unwrap();
        let metadata = TableMetadataBuilder::new(
            schema,
            UnboundPartitionSpec::builder().build(),
            SortOrder::unsorted_order(),
            location,
            FormatVersion::V2,
            HashMap::new(),
        )
        .unwrap()
        .build()
        .unwrap()
        .metadata;
        let file_io = iceberg::io::FileIO::new_with_fs();
        let table = Table::builder()
            .metadata(metadata)
            .identifier(TableIdent::new(
                NamespaceIdent::new("ns".to_owned()),
                "t".to_owned(),
            ))
            .file_io(file_io.clone())
            .runtime(iceberg::Runtime::current())
            .build()
            .unwrap();
        let pinned = PinnedTable::pin(table, None, None).unwrap();
        (
            WriteTarget {
                string_limits: vec![],
                timestamp_zones: vec![],
                variants: vec![],
                name: "DB.S.T".into(),
                namespace: "ns".into(),
                table: "t".into(),
                pinned,
                policies: ResolvedPolicies::none(),
                wap_branch: None,
            },
            file_io,
        )
    }

    fn decimal_insert(sql: &str) -> Insert {
        let mut stmt = parse_bound(sql, &SecurityContext::default()).unwrap();
        crate::vector::rewrite_statement(&mut stmt).unwrap();
        crate::variant::rewrite_statement(&mut stmt, &crate::variant::TypeCatalog::empty())
            .unwrap();
        match stmt {
            DFStatement::Statement(statement) => match *statement {
                Statement::Insert(insert) => insert,
                other => panic!("expected INSERT, got {other}"),
            },
            other => panic!("expected INSERT, got {other}"),
        }
    }

    #[tokio::test]
    async fn decimal_insert_literals_casts_and_boundaries_round_trip_in_arrow() {
        use datafusion::arrow::array::{Array, Decimal128Array};
        let dir = tempfile::tempdir().unwrap();
        let (target, file_io) = decimal_insert_target(&dir);
        let security = SecurityContext::default();
        let ctx = base_session(&security);
        let value = "12345678901234567890.1234567890";
        let max = "9999999999999999999999999999.9999999999";
        let sql = format!(
            "INSERT INTO DB.S.T VALUES \
             (1, {value}), (2, CAST('{value}' AS NUMBER(38,10))), \
             (3, -{value}), (4, CAST('-{value}' AS NUMBER(38,10))), \
             (5, {max}), (6, CAST('-{max}' AS NUMBER(38,10)))"
        );
        let insert = decimal_insert(&sql);
        let prepared = prepare_insert(
            &ctx,
            &target,
            &insert,
            Evidence {
                operation: shirokuma_core::id::OperationId(100),
                child: 0,
            },
            &security,
            &[],
            vec![],
        )
        .await
        .unwrap();
        assert_eq!(prepared.rows, Some(6));
        let body = prepared.body.expect("commit body");
        let updates: Vec<TableUpdate> = serde_json::from_value(body.updates).unwrap();
        let mut builder = iceberg::spec::TableMetadataBuilder::new_from_metadata(
            target.pinned.table().metadata().clone(),
            None,
        );
        for update in updates {
            builder = update.apply(builder).unwrap();
        }
        let metadata = builder.build().unwrap().metadata;
        let table = Table::builder()
            .metadata(metadata)
            .identifier(TableIdent::new(
                NamespaceIdent::new("ns".to_owned()),
                "t".to_owned(),
            ))
            .file_io(file_io)
            .runtime(iceberg::Runtime::current())
            .build()
            .unwrap();
        let pinned = PinnedTable::pin(table, None, None).unwrap();
        let read_ctx = crate::policy::build_session(
            security.clone(),
            Scope {
                tables: vec![ResolvedTable {
                    name: "DB.S.T".into(),
                    provider: Arc::new(pinned),
                    policies: ResolvedPolicies::none(),
                    origin: Origin::Managed,
                }],
                views: vec![],
            },
        )
        .await
        .unwrap();
        let batches = read_ctx
            .sql("SELECT ID, DEC_VALUE FROM DB.S.T ORDER BY ID")
            .await
            .unwrap()
            .collect()
            .await
            .unwrap();
        let mut rows = Vec::new();
        for batch in &batches {
            let ids = batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap();
            let decimals = batch
                .column(1)
                .as_any()
                .downcast_ref::<Decimal128Array>()
                .unwrap();
            assert_eq!(decimals.data_type(), &DataType::Decimal128(38, 10));
            for i in 0..batch.num_rows() {
                rows.push((ids.value(i), decimals.value(i)));
            }
        }
        let positive = 123_456_789_012_345_678_901_234_567_890_i128;
        let max_value = 99_999_999_999_999_999_999_999_999_999_999_999_999_i128;
        assert_eq!(
            rows,
            vec![
                (1, positive),
                (2, positive),
                (3, -positive),
                (4, -positive),
                (5, max_value),
                (6, -max_value),
            ]
        );
    }

    #[tokio::test]
    async fn decimal_insert_overflow_is_numeric_out_of_range() {
        let dir = tempfile::tempdir().unwrap();
        let (target, _) = decimal_insert_target(&dir);
        let security = SecurityContext::default();
        let ctx = base_session(&security);
        for (index, sql) in [
            "INSERT INTO DB.S.T VALUES (1, 10000000000000000000000000000.0000000000)",
            "INSERT INTO DB.S.T VALUES (1, -10000000000000000000000000000.0000000000)",
            "INSERT INTO DB.S.T VALUES (1, CAST('10000000000000000000000000000.0000000000' AS NUMBER(38,10)))",
            "INSERT INTO DB.S.T VALUES (1, CAST('-10000000000000000000000000000.0000000000' AS NUMBER(38,10)))",
        ]
        .into_iter()
        .enumerate()
        {
            let insert = decimal_insert(sql);
            let err = prepare_insert(
                &ctx,
                &target,
                &insert,
                Evidence {
                    operation: shirokuma_core::id::OperationId(101 + index as u128),
                    child: 0,
                },
                &security,
                &[],
                vec![],
            )
            .await
            .unwrap_err();
            assert_eq!(err.code, ErrorCode::NumericValueOutOfRange, "{sql}: {err}");
        }
    }
}
