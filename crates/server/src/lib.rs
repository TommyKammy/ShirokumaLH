//! ネイティブ版のエンジンサーバー（段階0の計画03）。
//!
//! 制御プレーン（計画07・09）から、文と「論理名 → 物理名」の束縛を受け取って実行し、結果をArrow IPCの
//! ストリーム（`application/vnd.apache.arrow.stream`）で返す。エンジンは論理名の正本を持たない。
//!
//! | メソッドとパス | 内容 |
//! |---|---|
//! | `GET /healthz` | 生存確認 |
//! | `GET /v1/catalog` | カタログの設定（冪等キーの有効期間） |
//! | `POST /v1/tables` | 空のテーブルを作る（作成の要求に証跡を含める） |
//! | `GET /v1/tables/{namespace}/{table}` | 現在の版 |
//! | `POST /v1/tables/{namespace}/{table}/rename-column` | 列の改名（メタデータだけのコミット） |
//! | `POST /v1/tables/{namespace}/{table}/columns` | 列の構造の変更（追加・削除・改名・型の拡大・`SET NOT NULL`・`DROP NOT NULL`。メタデータだけのコミット） |
//! | `POST /v1/statements` | 文の実行。結果はArrow IPC。固定した版はヘッダー `x-shirokuma-pinned`。`query_id` を付けると中断でき、`timeout_ms` を過ぎたら中断する |
//! | `POST /v1/statements/{query_id}/cancel` | 文の中断（`ABORT ALL QUERIES`。計画1A-03のステップ2） |
//! | `POST /v1/sessions` | セッションを作る（計画11。開発用で、利用者の名前だけで作る） |
//! | `GET /v1/stats` | 実行の資源（メモリと退避の上限・現在の値・最大値。計画06c） |
//! | `POST /v1/stats/reset` | メモリと退避の最大値を数え直す |
//! | `POST /v1/sql` | SQL文を振り分けて実行する（計画11）。結果はArrow IPC。振り分け先は `x-shirokuma-route`、必要な能力は `x-shirokuma-capabilities` |
//!
//! `/v1/statements` は制御プレーンが束縛を作った後の文を受ける。`/v1/sql` はネイティブ版の制御プレーン
//! （[`control`]）が文をパースし、制御プレーンの文はコアで、ウェアハウスの文はエンジンで実行する。

mod audit;
pub mod control;
mod insert;
pub mod lifecycle;
pub mod running;

use std::sync::Arc;

use axum::extract::{FromRef, Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use datafusion::arrow::ipc::writer::StreamWriter;
use serde::Deserialize;
use serde_json::json;
use shirokuma_core::ErrorCode;
use shirokuma_core::id::OperationId;
use shirokuma_engine::{
    Binding, ColumnChangeSpec, ColumnSpec, Engine, EngineError, Evidence, MappingPin, MlAction,
    MlOutcome, Prepared, SecurityContext, StageBinding, StatementResult, StatementScope,
    StreamBinding, ViewBinding,
};

pub const ARROW_STREAM: &str = "application/vnd.apache.arrow.stream";
pub const OCTET_STREAM: &str = "application/octet-stream";

/// エラーの応答（仕様書 §10.3 の `{ code, sqlstate, message, query_id }`）。
pub struct ApiError(pub EngineError);

impl From<EngineError> for ApiError {
    fn from(e: EngineError) -> Self {
        ApiError(e)
    }
}

/// HTTPステータス（crates/contracts の対応に従う）。
fn status_of(code: ErrorCode) -> StatusCode {
    StatusCode::from_u16(shirokuma_contracts::status::http_status(code))
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = json!({
            "code": self.0.code.as_str(),
            "sqlstate": self.0.code.sqlstate(),
            "message": self.0.message,
            "query_id": null,
        });
        (status_of(self.0.code), Json(body)).into_response()
    }
}

type ApiResult<T> = Result<T, ApiError>;

// Trusted local Edge only. As with /v1/statements, the Edge binds and
// authorizes the statement. The client cannot select the journal directory.
#[derive(serde::Deserialize)]
struct AtomicInput {
    operation: String,
    lines: Vec<String>,
    scope: StatementScope,
}

async fn atomic_sql(
    State(engine): State<Arc<Engine>>,
    Json(input): Json<AtomicInput>,
) -> ApiResult<Json<serde_json::Value>> {
    let dir = std::env::var_os("SHIROKUMA_ATOMIC_DIR")
        .filter(|p| !p.is_empty())
        .ok_or_else(|| ApiError(EngineError::unsupported("Local atomic journal is disabled")))?;
    let op = parse_operation(&input.operation)?;
    let snapshots = engine
        .execute_atomic_sql(&input.lines, &input.scope, op, std::path::Path::new(&dir))
        .await?;
    let changes = Engine::atomic_publication(op, std::path::Path::new(&dir), &snapshots)?;
    Ok(Json(
        json!({"operation":input.operation,"tables":snapshots.len(),"changes":changes}),
    ))
}

fn parse_operation(s: &str) -> ApiResult<OperationId> {
    uuid::Uuid::parse_str(s)
        .map(|u| OperationId(u.as_u128()))
        .map_err(|_| {
            ApiError(EngineError::new(
                ErrorCode::SyntaxError,
                format!("invalid operation_id: {s}"),
            ))
        })
}

#[derive(Deserialize)]
struct CreateTable {
    #[serde(default)]
    row_identity: bool,
    namespace: String,
    table: String,
    columns: Vec<ColumnSpec>,
    operation_id: String,
    #[serde(default)]
    child_id: u32,
}

#[derive(Deserialize)]
struct ChangeColumns {
    change: ColumnChangeSpec,
    #[serde(default)]
    expected_schema_id: Option<i32>,
    operation_id: String,
    #[serde(default)]
    child_id: u32,
}

#[derive(Deserialize)]
struct RenameColumn {
    from: String,
    to: String,
    expected_schema_id: i32,
    operation_id: String,
    #[serde(default)]
    child_id: u32,
}

#[derive(Deserialize)]
struct ExecuteStatement {
    #[serde(default)]
    profile_owners: std::collections::BTreeMap<String, Vec<String>>,
    sql: String,
    #[serde(default)]
    bindings: Vec<Binding>,
    /// Stream の束縛（仕様書 §9.13.1）。
    #[serde(default)]
    streams: Vec<StreamBinding>,
    /// Stage の束縛（直接参照）。
    #[serde(default)]
    stages: Vec<StageBinding>,
    /// ビュー（所有者向けに解決した束縛を含む。計画04）。
    #[serde(default)]
    views: Vec<ViewBinding>,
    /// 実行者の文脈（`CURRENT_ROLE()` などとポリシーの評価に使う）。
    #[serde(default)]
    security: SecurityContext,
    /// 書き込みの文では必須（証跡に使う）。
    #[serde(default)]
    operation_id: Option<String>,
    #[serde(default)]
    child_id: u32,
    /// 中断に使う問い合わせID（ウェアハウスのDOが付ける）。
    #[serde(default)]
    query_id: Option<String>,
    #[serde(default)]
    rows_per_resultset: u64,
    /// 実行の時間の上限（ミリ秒。`STATEMENT_TIMEOUT_IN_SECONDS`。0か省略で無制限）。エンジンの待ち行列を出てから数える。
    #[serde(default)]
    timeout_ms: Option<u64>,
    /// エンジンの待ち行列で待てる時間（ミリ秒。`STATEMENT_QUEUED_TIMEOUT_IN_SECONDS` の残り。0か省略で無制限）。
    #[serde(default)]
    queue_timeout_ms: Option<u64>,
    /// 内部の ML 学習・推論（2-26）。通常の認可 SELECT の束縛と同じ経路で実行する。
    #[serde(default)]
    ml: Option<serde_json::Value>,
}

enum PreparedChoice {
    Normal(Prepared),
    Ml(MlOutcome),
}

/// サーバーの状態。
#[derive(Clone)]
pub struct AppState {
    pub engine: Arc<Engine>,
    pub control: Arc<control::ControlPlane>,
    pub running: Arc<running::Running>,
    pub profiles: Arc<Profiles>,
}

/// 大きすぎて応答ヘッダーに載らない内部プロファイルの一時置き場。
/// エッジが直後に内部エンドポイントから取り出す（通常の応答本文・ヘッダーには出さない）。
#[derive(Default)]
pub struct Profiles {
    entries: std::sync::Mutex<std::collections::VecDeque<(String, String, std::time::Instant)>>,
}

const PROFILE_CACHE_LIMIT: usize = 128;
const PROFILE_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(120);

impl Profiles {
    pub fn insert(&self, profile: String) -> String {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = std::time::Instant::now();
        entries.retain(|(_, _, at)| now.duration_since(*at) < PROFILE_CACHE_TTL);
        while entries.len() >= PROFILE_CACHE_LIMIT {
            entries.pop_front();
        }
        entries.push_back((id.clone(), profile, now));
        id
    }

    pub fn get(&self, id: &str) -> Option<String> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = std::time::Instant::now();
        entries.retain(|(_, _, at)| now.duration_since(*at) < PROFILE_CACHE_TTL);
        entries
            .iter()
            .find(|(entry, _, _)| entry == id)
            .map(|(_, profile, _)| profile.clone())
    }
}

impl FromRef<AppState> for Arc<Engine> {
    fn from_ref(s: &AppState) -> Arc<Engine> {
        Arc::clone(&s.engine)
    }
}

#[derive(Deserialize)]
struct OpenSession {
    user: String,
}

#[derive(Deserialize)]
struct ExecuteSql {
    session_id: String,
    sql: String,
    /// トークンのスコープ（計画08）。与えた場合は、文の必要な能力をすべて含まなければ拒否する。
    #[serde(default)]
    scope: Option<shirokuma_contracts::capability::Capabilities>,
}

async fn open_session(
    State(state): State<AppState>,
    Json(req): Json<OpenSession>,
) -> ApiResult<Response> {
    let id = state.control.open_session(&req.user)?;
    Ok((StatusCode::CREATED, Json(json!({ "session_id": id }))).into_response())
}

async fn execute_sql(
    State(state): State<AppState>,
    Json(req): Json<ExecuteSql>,
) -> ApiResult<Response> {
    let out = state
        .control
        .execute(&state.engine, &req.session_id, &req.sql, req.scope)
        .await?;
    let body = to_ipc(&out.result)?;
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(ARROW_STREAM));
    headers.insert(
        "x-shirokuma-route",
        HeaderValue::from_static(out.route.as_str()),
    );
    if let Ok(v) = HeaderValue::from_str(&out.capabilities.to_string()) {
        headers.insert("x-shirokuma-capabilities", v);
    }
    if let Some(s) = out.result.committed_snapshot {
        headers.insert("x-shirokuma-committed-snapshot", HeaderValue::from(s));
    }
    Ok((StatusCode::OK, headers, body).into_response())
}

async fn runtime_stats() -> Json<shirokuma_engine::runtime::RuntimeStats> {
    Json(shirokuma_engine::runtime::stats())
}

async fn reset_runtime_peaks() -> Json<shirokuma_engine::runtime::RuntimeStats> {
    shirokuma_engine::runtime::reset_peaks();
    Json(shirokuma_engine::runtime::stats())
}

async fn healthz() -> &'static str {
    "ok"
}

async fn catalog_info(State(engine): State<Arc<Engine>>) -> Json<serde_json::Value> {
    Json(json!({ "idempotency_key_lifetime": engine.idempotency_key_lifetime() }))
}

#[derive(Deserialize)]
struct RecoveryRequest {
    #[serde(default)]
    child_id: u32,
    operation: String,
    namespace: String,
    table: String,
    table_uuid: String,
    body: String,
}

async fn reconcile_data(
    State(engine): State<Arc<Engine>>,
    Json(req): Json<RecoveryRequest>,
) -> ApiResult<Response> {
    let evidence = Evidence {
        operation: parse_operation(&req.operation)?,
        child: req.child_id,
    };
    let body = shirokuma_engine::snapshot::CommitBody::from_json(&req.body)?;
    let proof = engine
        .reconcile_data(
            &req.namespace,
            &req.table,
            &req.table_uuid,
            &body,
            &evidence,
        )
        .await?;
    Ok(Json(proof).into_response())
}

async fn clone_step(
    State(engine): State<Arc<Engine>>,
    Json(step): Json<shirokuma_contracts::clone::CloneStep>,
) -> Json<serde_json::Value> {
    Json(engine.clone_reply(step).await)
}

async fn create_table(
    State(engine): State<Arc<Engine>>,
    Json(req): Json<CreateTable>,
) -> ApiResult<Response> {
    let evidence = Evidence {
        operation: parse_operation(&req.operation_id)?,
        child: req.child_id,
    };
    let version = engine
        .create_table_with_row_identity(
            &req.namespace,
            &req.table,
            &req.columns,
            evidence,
            req.row_identity,
        )
        .await?;
    Ok((StatusCode::CREATED, Json(version)).into_response())
}

#[derive(Deserialize)]
struct FindCreated {
    namespace: String,
    table: String,
    operation_id: String,
}

async fn find_created(
    State(engine): State<Arc<Engine>>,
    Json(req): Json<FindCreated>,
) -> ApiResult<Response> {
    let evidence = Evidence {
        operation: parse_operation(&req.operation_id)?,
        child: 0,
    };
    let found = engine
        .find_created(&req.namespace, &req.table, evidence)
        .await?;
    Ok(Json(
        found
            .filter(|v| v.schema_id == 0 && v.snapshot_id.is_none())
            .map(|v| serde_json::json!({"table_uuid":v.table_uuid,"schema_id":v.schema_id})),
    )
    .into_response())
}

async fn table_version(
    State(engine): State<Arc<Engine>>,
    Path((namespace, table)): Path<(String, String)>,
) -> ApiResult<Response> {
    Ok(Json(engine.current_version(&namespace, &table).await?).into_response())
}

#[derive(Deserialize)]
struct StreamInspect {
    namespace: String,
    table: String,
}

async fn inspect_stream_source(
    State(engine): State<Arc<Engine>>,
    Json(req): Json<StreamInspect>,
) -> ApiResult<Response> {
    let version = engine
        .stream_source_version(&req.namespace, &req.table)
        .await?;
    Ok(Json(json!({
        "table_uuid": version.table_uuid,
        "snapshot_id": version.snapshot_id.map(|id| id.to_string()),
        "schema_id": version.schema_id,
    }))
    .into_response())
}

/// 結果ページの再認可。snapshot IDはRust側で64ビットのまま比較する。
async fn check_mapping_pins(
    State(engine): State<Arc<Engine>>,
    Json(pins): Json<Vec<MappingPin>>,
) -> ApiResult<Json<bool>> {
    for pin in pins {
        if engine.current_version(&pin.namespace, &pin.table).await? != pin.version {
            return Ok(Json(false));
        }
    }
    Ok(Json(true))
}

async fn rename_column(
    State(engine): State<Arc<Engine>>,
    Path((namespace, table)): Path<(String, String)>,
    Json(req): Json<RenameColumn>,
) -> ApiResult<Response> {
    let evidence = Evidence {
        operation: parse_operation(&req.operation_id)?,
        child: req.child_id,
    };
    let (_, version) = engine
        .rename_column(
            &namespace,
            &table,
            &req.from,
            &req.to,
            req.expected_schema_id,
            evidence,
        )
        .await?;
    Ok(Json(version).into_response())
}

#[derive(Deserialize)]
struct ColumnStep {
    #[serde(flatten)]
    req: ChangeColumns,
    mode: shirokuma_engine::ColumnMode,
}

async fn column_step(
    State(engine): State<Arc<Engine>>,
    Path((ns, table)): Path<(String, String)>,
    Json(ColumnStep { req, mode }): Json<ColumnStep>,
) -> ApiResult<Response> {
    let evidence = Evidence {
        operation: parse_operation(&req.operation_id)?,
        child: req.child_id,
    };
    Ok(Json(
        engine
            .column_step(
                &ns,
                &table,
                &req.change,
                req.expected_schema_id,
                evidence,
                mode,
            )
            .await?,
    )
    .into_response())
}

async fn change_columns(
    State(engine): State<Arc<Engine>>,
    Path((namespace, table)): Path<(String, String)>,
    Json(req): Json<ChangeColumns>,
) -> ApiResult<Response> {
    let evidence = Evidence {
        operation: parse_operation(&req.operation_id)?,
        child: req.child_id,
    };
    let result = engine
        .change_columns(
            &namespace,
            &table,
            &req.change,
            req.expected_schema_id,
            evidence,
        )
        .await?;
    Ok(Json(result).into_response())
}

/// 結果をArrow IPCのストリームにする。
pub fn to_ipc(result: &StatementResult) -> Result<Vec<u8>, EngineError> {
    to_ipc_with_limit(result, 0)
}

fn to_ipc_with_limit(result: &StatementResult, limit: u64) -> Result<Vec<u8>, EngineError> {
    let mut remaining = if limit == 0 {
        usize::MAX
    } else {
        usize::try_from(limit).unwrap_or(usize::MAX)
    };
    let mut buf = Vec::new();
    {
        let mut writer = StreamWriter::try_new(&mut buf, &result.schema)?;
        for b in &result.batches {
            if remaining == 0 {
                break;
            }
            if b.num_rows() > remaining {
                writer.write(&b.slice(0, remaining))?;
                break;
            }
            writer.write(b)?;
            remaining -= b.num_rows();
        }
        writer.finish()?;
    }
    Ok(buf)
}

/// 中断の要求（`ABORT ALL QUERIES` または Resource Monitor の `SUSPEND_IMMEDIATE`）。
async fn profile_cache(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    if id.len() != 32
        || !id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    match state.profiles.get(&id) {
        Some(profile) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            profile,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn cancel_statement(
    State(state): State<AppState>,
    Path(query_id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Json<serde_json::Value> {
    let reason = if raw
        .as_deref()
        .is_some_and(|q| q.split('&').any(|p| p == "reason=monitor"))
    {
        running::CancelReason::Monitor
    } else {
        running::CancelReason::Abort
    };
    Json(json!({ "cancelled": state.running.cancel(&query_id, reason) }))
}

/// 中断した文のエラー。
fn cancelled(reason: running::CancelReason) -> EngineError {
    EngineError::new(ErrorCode::QueryCancelled, reason.message().to_string())
}

/// 登録した文を、応答の後に中断の対象から外す。
struct Finish<'a>(&'a running::Running, Option<String>);

impl Drop for Finish<'_> {
    fn drop(&mut self) {
        if let Some(id) = &self.1 {
            self.0.finish(id);
        }
    }
}

async fn prepare_task<T: Send + 'static>(
    work: impl std::future::Future<Output = Result<T, EngineError>> + Send + 'static,
    queue_ms: Option<u64>,
    run_ms: Option<u64>,
    cancel: Option<tokio::sync::oneshot::Receiver<running::CancelReason>>,
) -> ApiResult<T> {
    let stop = Arc::new(shirokuma_engine::cancel::Cancel::default());
    let task =
        running::statements().spawn(shirokuma_engine::cancel::scope(Arc::clone(&stop), work));
    let abort = task.abort_handle();
    let halt = || {
        stop.cancel();
        abort.abort();
    };
    // 時間の上限。エンジンの待ち行列で待つ間はキューの上限（QUEUE_TIMEOUT）で、出てから実行の上限
    // （STATEMENT_TIMEOUT）で数える（待ち行列で待った時間を実行の時間に数えない）。
    let limits = running::limits(Arc::clone(&stop), queue_ms, run_ms);
    let cancelled_by_request = async {
        match cancel {
            Some(rx) => rx.await.unwrap_or(running::CancelReason::Abort),
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        r = task => Ok(r.map_err(|e| EngineError::new(ErrorCode::InternalError, format!("the statement task failed: {e}")))??),
        e = limits => {
            halt();
            Err(ApiError(e))
        }
        reason = cancelled_by_request => {
            halt();
            Err(ApiError(cancelled(reason)))
        }
    }
}

fn protected_error(mut error: ApiError, hidden: bool) -> ApiError {
    if hidden {
        if error.0.code == ErrorCode::SequenceExhausted {
            error.0.code = ErrorCode::PolicyViolation;
        }
        error.0.message = shirokuma_engine::barrier::REDACTED_ERROR.into();
    }
    error
}

async fn execute(
    State(state): State<AppState>,
    Json(req): Json<ExecuteStatement>,
) -> ApiResult<Response> {
    let hidden = req.security.protected_function;
    execute_bound(state, req)
        .await
        .map_err(|e| protected_error(e, hidden))
}

/// JSON を ASCII だけの HTTP ヘッダー値にする。非 ASCII は `\uXXXX` に逃がし、
/// ヘッダーを通る途中のバイト列解釈でオブジェクト名や列名が化けないようにする。
fn ascii_json(value: &serde_json::Value) -> String {
    let text = value.to_string();
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_ascii() && !ch.is_ascii_control() {
            out.push(ch);
        } else {
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{unit:04x}");
            }
        }
    }
    out
}

/// 大きすぎるヘッダーで通常のクエリを失敗させないための基準（ASCII 化後の長さ）。
const PROFILE_HEADER_LIMIT: usize = 6000;

/// 内部ヘッダーのプロファイルに、データ文の参照・変更情報を加える。
/// `access` が `None` のときは既存のプロファイルを消さずにそのまま返す。
pub(crate) fn access_profile(profile: Option<String>, access: Option<&str>) -> Option<String> {
    let Some(access) = access else {
        return profile;
    };
    let Ok(access_value) = serde_json::from_str::<serde_json::Value>(access) else {
        return profile;
    };
    let mut value = profile
        .and_then(|p| serde_json::from_str::<serde_json::Value>(&p).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({}));
    value["access"] = access_value;
    Some(ascii_json(&value))
}

async fn execute_bound(state: AppState, req: ExecuteStatement) -> ApiResult<Response> {
    let hidden = req.security.protected_function;
    let ml = req.ml.map(MlAction::from_value).transpose()?;
    let rows_limit = req.rows_per_resultset;
    let engine = Arc::clone(&state.engine);
    let evidence = match &req.operation_id {
        Some(op) => Some(Evidence {
            operation: parse_operation(op)?,
            child: req.child_id,
        }),
        None => None,
    };
    // 応答ヘッダーには文が直接参照した表の版だけを出す。ビューの内側やポリシーの
    // マッピング先の版は、再認可用の内部情報としてのみ取り扱う。
    let public_tables: std::collections::BTreeSet<_> =
        req.bindings.iter().map(|b| b.name.clone()).collect();
    let scope = StatementScope {
        bindings: req.bindings,
        streams: req.streams,
        stages: req.stages,
        views: req.views,
        security: req.security,
    };
    let cancel = match &req.query_id {
        Some(id) => Some(
            state
                .running
                .register(id)
                .map_err(|reason| ApiError(cancelled(reason)))?,
        ),
        None => None,
    };
    let _finish = Finish(&state.running, req.query_id.clone());
    // 計画と実行（書き込みはデータファイルの書き出しまで）を文のランタイムで行い、時間の上限か中断の要求で止める
    // （計画のノードが中断の印を確かめる。shirokuma_engine::cancel）。コミット（カタログへの送信）は中断しない
    // （送った書き込みの結果を不明にしないため）。
    let sql = req.sql.clone();
    let prepare_engine = Arc::clone(&engine);
    let (prepared, profile) = prepare_task(
        async move {
            shirokuma_engine::profile::scope(req.profile_owners, async move {
                match ml {
                    Some(ml) => prepare_engine
                        .prepare_ml_scoped(&sql, &scope, evidence, &ml)
                        .await
                        .map(PreparedChoice::Ml),
                    None => prepare_engine
                        .prepare_scoped(&sql, &scope, evidence)
                        .await
                        .map(PreparedChoice::Normal),
                }
            })
            .await
        },
        req.queue_timeout_ms,
        req.timeout_ms,
        cancel,
    )
    .await?;
    let mut added_bytes = None;
    let mut ml_marker = None;
    let (body, content_type, result) = match prepared {
        PreparedChoice::Normal(prepared) => {
            let result = match prepared {
                Prepared::Done(r) => r,
                Prepared::Write(w) => {
                    let r = engine.commit_prepared(&w, None).await?;
                    // コミットしたら、書いたファイルのバイト数をエッジに返す（保存量の上限。仕様書 §6.4）。
                    if r.committed_snapshot.is_some() {
                        added_bytes = w.body.as_ref().map(|b| b.added_files_size());
                    }
                    r
                }
            };
            let body = to_ipc_with_limit(&result, rows_limit)?;
            (body, ARROW_STREAM, result)
        }
        PreparedChoice::Ml(MlOutcome::Result(result)) => {
            ml_marker = Some("infer");
            let body = to_ipc_with_limit(&result, rows_limit)?;
            (body, ARROW_STREAM, result)
        }
        PreparedChoice::Ml(MlOutcome::Train { artifact, select }) => {
            ml_marker = Some("train");
            (artifact, OCTET_STREAM, select)
        }
    };
    let profile = access_profile(profile, result.access.as_deref());
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if let Some(marker) = ml_marker {
        headers.insert("x-shirokuma-internal-ml", HeaderValue::from_static(marker));
    }
    if !hidden && let Some(profile) = profile {
        if profile.len() <= PROFILE_HEADER_LIMIT
            && let Ok(value) = HeaderValue::from_str(&profile)
        {
            headers.insert("x-shirokuma-internal-profile", value);
        } else {
            let id = state.profiles.insert(profile);
            if let Ok(value) = HeaderValue::from_str(&id) {
                headers.insert("x-shirokuma-profile-ref", value);
            }
        }
    }
    let pinned: Vec<_> = result
        .pinned
        .iter()
        .filter(|(name, _)| public_tables.contains(name))
        .map(|(name, v)| json!({ "name": name, "version": v }))
        .collect();
    if let Ok(v) = HeaderValue::from_str(&serde_json::Value::Array(pinned).to_string()) {
        headers.insert("x-shirokuma-pinned", v);
    }
    {
        let pins = serde_json::to_string(&result.mapping_pins)
            .map_err(|_| EngineError::internal("invalid mapping pins"))?;
        let value = HeaderValue::from_str(&pins)
            .map_err(|_| EngineError::internal("invalid mapping pin header"))?;
        headers.insert("x-shirokuma-internal-mapping-pins", value);
    }
    if let Some(s) = result.committed_snapshot {
        headers.insert("x-shirokuma-committed-snapshot", HeaderValue::from(s));
    }
    if let Some(n) = added_bytes {
        headers.insert("x-shirokuma-added-bytes", HeaderValue::from(n));
    }
    Ok((StatusCode::OK, headers, body).into_response())
}

/// 開発用の制御プレーン（環境変数の設定）付きのルーター。
pub fn router(engine: Arc<Engine>) -> Router {
    let control = control::ControlPlane::bootstrap(&control::ControlConfig::from_env())
        .unwrap_or_else(|e| panic!("cannot bootstrap the control plane: {}", e.message));
    router_with(engine, Arc::new(control))
}

pub fn router_with(engine: Arc<Engine>, control: Arc<control::ControlPlane>) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/v1/catalog", get(catalog_info))
        .route("/v1/stats", get(runtime_stats))
        .route("/v1/stats/reset", post(reset_runtime_peaks))
        .route("/v1/audit", post(audit::append))
        .route("/v1/operations/atomic", post(atomic_sql))
        .route("/v1/operations/insert", post(insert::run))
        .route("/v1/operations/reconcile", post(reconcile_data))
        .route("/v1/tables", post(create_table))
        .route("/v1/clone", post(clone_step))
        .route("/v1/tables/find-created", post(find_created))
        .route("/v1/streams/inspect", post(inspect_stream_source))
        .route("/v1/tables/{namespace}/{table}", get(table_version))
        .route(
            "/v1/tables/{namespace}/{table}/rename-column",
            post(rename_column),
        )
        .route(
            "/v1/tables/{namespace}/{table}/column-step",
            post(column_step),
        )
        .route(
            "/v1/tables/{namespace}/{table}/columns",
            post(change_columns),
        )
        .route("/v1/query-results/check-mappings", post(check_mapping_pins))
        .route("/v1/profiles/{id}", get(profile_cache).post(profile_cache))
        // A 16 MiB RESULT_SCAN input expands to ~22 MiB as base64 inside the
        // internal execution request. Keep the default limit on other routes.
        .route(
            "/v1/statements",
            post(execute).layer(axum::extract::DefaultBodyLimit::max(24 * 1024 * 1024)),
        )
        .route("/v1/statements/{query_id}/cancel", post(cancel_statement))
        .route("/v1/sessions", post(open_session))
        .route("/v1/sql", post(execute_sql))
        .with_state(AppState {
            engine,
            control,
            running: Arc::new(running::Running::default()),
            profiles: Arc::new(Profiles::default()),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_profile_preserves_existing_profile_and_ascii_escapes_unicode() {
        let existing = r#"{"route":"warehouse","nodes":[]}"#.to_string();
        assert_eq!(access_profile(Some(existing.clone()), None), Some(existing));
        let merged = access_profile(
            Some(r#"{"route":"warehouse"}"#.into()),
            Some(
                r#"{"direct":[{"objectDomain":"TABLE","objectName":"DB.S.顧客","columns":[{"columnName":"名"}]}],"base":[],"modified":[]}"#,
            ),
        )
        .unwrap();
        assert!(merged.is_ascii(), "header profile must be ASCII: {merged}");
        let value: serde_json::Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(value["route"], "warehouse");
        assert_eq!(value["access"]["direct"][0]["objectName"], "DB.S.顧客");
        assert_eq!(
            value["access"]["direct"][0]["columns"][0]["columnName"],
            "名"
        );
    }
}
