//! ネイティブ版の制御プレーン（段階0の計画11）。
//!
//! SQL文を `crates/sql` でパースして振り分け、制御プレーンの文はコアで実行し、ウェアハウスの文は
//! 名前を解決して認可を確定してからエンジンで実行する。結果はどちらもArrow IPCで返す。
//!
//! 段階0では、カタログとセッションをメモリに置く（再起動で消える）。永続化（SQLite／PostgreSQL）と
//! 認証は後の計画で入れる。`POST /v1/sessions` は利用者の名前だけでセッションを作るので、
//! 開発用の環境（既定は `127.0.0.1` で待ち受け）でだけ使う。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use shirokuma_contracts::capability::{Capabilities, Route};
use shirokuma_contracts::result::ResultSet;
use shirokuma_core::ErrorCode;
use shirokuma_core::catalog::{BootstrapConfig, Catalog, FirstAdmin, SystemRoles};
use shirokuma_core::id::{ExternalId, IdAllocator, ObjectId, OperationId, Timestamp};
use shirokuma_core::ident::Ident;
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::session::Session;
pub use shirokuma_engine::metadata::to_statement_result;
use shirokuma_engine::{
    ColumnChangeSpec, ColumnSpec, Engine, EngineError, Evidence, StatementResult, StatementScope,
};
use shirokuma_sql::bind::{Bound, bind};
use shirokuma_sql::classify::NameScope;
use shirokuma_sql::control::{
    Control, Outcome, PendingColumns, PendingStream, PendingTable, PhysicalColumnChange,
};
use shirokuma_sql::definitions::CatalogDefinitions;
use shirokuma_sql::{Statement, parse};

/// 開発用の初期設定。
#[derive(Clone, Debug)]
pub struct ControlConfig {
    pub account: String,
    /// 最初のACCOUNTADMINの利用者名。
    pub admin_user: String,
}

impl ControlConfig {
    /// 環境変数 `SHIROKUMA_ACCOUNT`（既定 `SHIROKUMA`）と `SHIROKUMA_ADMIN_USER`（既定 `ADMIN`）。
    pub fn from_env() -> ControlConfig {
        ControlConfig {
            account: std::env::var("SHIROKUMA_ACCOUNT").unwrap_or_else(|_| "SHIROKUMA".into()),
            admin_user: std::env::var("SHIROKUMA_ADMIN_USER").unwrap_or_else(|_| "ADMIN".into()),
        }
    }
}

struct UuidIds;

impl IdAllocator for UuidIds {
    fn allocate(&mut self) -> ObjectId {
        ObjectId(uuid::Uuid::now_v7().as_u128())
    }
}

fn now() -> Timestamp {
    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0);
    Timestamp(micros)
}

fn core_err(e: shirokuma_core::Error) -> EngineError {
    EngineError::new(e.code, e.message)
}

/// 制御プレーンの状態。
pub struct ControlPlane {
    catalog: Mutex<Catalog>,
    /// セッションごとの非同期のロック。同じセッションの文は1つずつ実行する（I/Oを待つ間に別の文が
    /// セッションを変えて、古い写しで上書きされないようにする）。
    sessions: Mutex<HashMap<String, Arc<tokio::sync::Mutex<Session>>>>,
}

/// 文の結果と、振り分け・必要な能力。
pub struct SqlResult {
    pub route: Route,
    pub capabilities: Capabilities,
    pub result: StatementResult,
}

impl ControlPlane {
    pub fn bootstrap(cfg: &ControlConfig) -> Result<ControlPlane, EngineError> {
        let mut ids = UuidIds;
        let id = |ids: &mut UuidIds| ids.allocate();
        let system = SystemRoles {
            accountadmin: id(&mut ids),
            securityadmin: id(&mut ids),
            useradmin: id(&mut ids),
            sysadmin: id(&mut ids),
            public: id(&mut ids),
        };
        let admin = Ident::parse(&cfg.admin_user, false).map_err(core_err)?;
        let catalog = Catalog::bootstrap(BootstrapConfig {
            account_name: Ident::parse(&cfg.account, false).map_err(core_err)?,
            system_roles: system,
            first_admin: FirstAdmin::ExternalId {
                user_id: id(&mut ids),
                external_id: ExternalId::new("shirokuma-native-dev", admin.as_str()),
                name: admin,
            },
            registration_limit: 100,
            now: now(),
        })
        .map_err(core_err)?;
        Ok(ControlPlane {
            catalog: Mutex::new(catalog),
            sessions: Mutex::new(HashMap::new()),
        })
    }

    fn catalog(&self) -> std::sync::MutexGuard<'_, Catalog> {
        self.catalog.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn sessions(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<String, Arc<tokio::sync::Mutex<Session>>>> {
        self.sessions.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// テーブルのIcebergの物理名（namespace、テーブル名）。大量のデータを直接入れる道具（TPC-Hの取り込みなど）が使う。
    /// 名前は引用符なしの識別子として解釈する（大文字にする）。
    pub fn physical_table(
        &self,
        database: &str,
        schema: &str,
        table: &str,
    ) -> Result<Option<(String, String)>, EngineError> {
        let parse = |s: &str| Ident::parse(s, false).map_err(core_err);
        let (database, schema, table) = (parse(database)?, parse(schema)?, parse(table)?);
        let catalog = self.catalog();
        let Some(db) = catalog.lookup(ObjectKind::Database, None, &database) else {
            return Ok(None);
        };
        let Some(sc) = catalog.lookup(ObjectKind::Schema, Some(db), &schema) else {
            return Ok(None);
        };
        Ok(catalog
            .lookup(ObjectKind::Table, Some(sc), &table)
            .map(|t| {
                (
                    shirokuma_sql::control::physical_namespace(db),
                    shirokuma_sql::control::physical_table(t),
                )
            }))
    }

    /// 利用者の名前でセッションを作る（開発用）。
    pub fn open_session(&self, user: &str) -> Result<String, EngineError> {
        let user = Ident::parse(user, false).map_err(core_err)?;
        let session = {
            let catalog = self.catalog();
            let id = catalog
                .lookup(ObjectKind::User, None, &user)
                .ok_or_else(|| {
                    EngineError::new(ErrorCode::ObjectNotFound, "User does not exist.")
                })?;
            catalog.open_session(id).map_err(core_err)?
        };
        let key = uuid::Uuid::new_v4().to_string();
        self.sessions()
            .insert(key.clone(), Arc::new(tokio::sync::Mutex::new(session)));
        Ok(key)
    }

    fn session(&self, key: &str) -> Result<Arc<tokio::sync::Mutex<Session>>, EngineError> {
        self.sessions()
            .get(key)
            .cloned()
            .ok_or_else(|| EngineError::new(ErrorCode::ObjectNotFound, "Session does not exist."))
    }

    /// 文を1つ実行する。`allowed` はトークンのスコープ（与えられたら、必要な能力をすべて含むこと）。
    pub async fn execute(
        &self,
        engine: &Engine,
        session_key: &str,
        sql: &str,
        allowed: Option<Capabilities>,
    ) -> Result<SqlResult, EngineError> {
        let analysis = parse(sql).map_err(core_err)?;
        let handle = self.session(session_key)?;
        let mut guard = handle.lock().await;
        let session: &mut Session = &mut guard;
        let capabilities = {
            let catalog = self.catalog();
            let scope = name_scope(&catalog, session);
            // 主ロールが取り消された後でも `USE ROLE` で切り替えられるように、ここでは失敗させない
            // （ロールの集合が作れなければ、保護の境界の内側のエラーはすべて伏せる）。
            let roles = catalog.role_set(&catalog.principal(session)).ok();
            analysis
                .capabilities(
                    &CatalogDefinitions {
                        catalog: &catalog,
                        invoker: roles.as_ref().map(|r| r.all()),
                    },
                    &scope,
                )
                .map_err(core_err)?
        };
        if let Some(allowed) = allowed
            && !capabilities.is_subset_of(allowed)
        {
            return Err(EngineError::new(
                ErrorCode::InsufficientPrivileges,
                format!(
                    "The statement requires capabilities ({}) that the token scope does not allow.",
                    capabilities.missing(allowed)
                ),
            ));
        }
        let result = match analysis.route {
            Route::Control => {
                let Statement::Command(cmd) = &analysis.statement else {
                    return Err(EngineError::new(ErrorCode::InternalError, "invalid route"));
                };
                // この開発用の制御プレーンでは、文はウェアハウスのDO（門）を通らず、中断の対象を持たない。
                // 中断はエッジ（Workers版・ネイティブ版）で行う（計画1A-03のステップ2）。
                if matches!(
                    cmd,
                    shirokuma_contracts::command::Command::AlterWarehouse {
                        change: shirokuma_contracts::command::WarehouseChange::AbortAllQueries,
                        ..
                    }
                ) {
                    return Err(EngineError::new(
                        ErrorCode::FeatureNotSupported,
                        "ALTER WAREHOUSE ... ABORT ALL QUERIES is available through the edge, not the engine's development SQL endpoint.",
                    ));
                }
                let op = OperationId(uuid::Uuid::now_v7().as_u128());
                let outcome = {
                    let mut catalog = self.catalog();
                    let mut ids = UuidIds;
                    let mut c = Control {
                        catalog: &mut catalog,
                        session: &mut *session,
                        now: now(),
                        ids: &mut ids,
                    };
                    c.execute(cmd, op).map_err(core_err)?
                };
                let rows = match outcome {
                    Outcome::Done(r) => r,
                    Outcome::CreateTable(pending) => {
                        self.create_table(engine, session, &pending).await?
                    }
                    Outcome::CreateStream(pending) => {
                        self.create_stream(engine, session, &pending).await?
                    }
                    Outcome::AlterColumns(pending) => {
                        self.alter_columns(engine, session, &pending).await?
                    }
                    Outcome::ExecuteTask { rows, .. } => rows,
                };
                to_statement_result(&rows)?
            }
            Route::Warehouse => {
                let write =
                    capabilities.contains(shirokuma_contracts::capability::Capability::Write);
                let op = uuid::Uuid::now_v7();
                let bound = {
                    let catalog = self.catalog();
                    bind(
                        &catalog,
                        session,
                        &analysis.statement,
                        write.then(|| op.to_string()),
                    )
                    .map_err(core_err)?
                };
                match bound {
                    Bound::Done(rows) => to_statement_result(&rows)?,
                    Bound::Request(req) => {
                        let mut scope: StatementScope =
                            serde_json::from_value(serde_json::to_value(&req).map_err(|e| {
                                EngineError::new(ErrorCode::InternalError, e.to_string())
                            })?)
                            .map_err(|e| {
                                EngineError::new(ErrorCode::InternalError, e.to_string())
                            })?;
                        if !scope.security.sequences.is_empty() {
                            let keys = scope
                                .security
                                .sequences
                                .iter()
                                .map(|(id, &v)| {
                                    u128::from_str_radix(id, 16)
                                        .map(|id| (ObjectId(id), v))
                                        .map_err(|_| EngineError::internal("Invalid sequence ID."))
                                })
                                .collect::<Result<Vec<_>, _>>()?;
                            let blocks =
                                self.catalog().reserve_sequences(&keys).map_err(core_err)?;
                            scope.security.ranges = scope
                                .security
                                .sequences
                                .keys()
                                .cloned()
                                .zip(blocks.into_iter().map(|(first, step, count)| {
                                    shirokuma_engine::context::SequenceBlock::new(
                                        first, step, count,
                                    )
                                }))
                                .collect();
                        }
                        let evidence = write.then(|| Evidence {
                            operation: OperationId(op.as_u128()),
                            child: req.child_id,
                        });
                        if write && !scope.streams.is_empty() {
                            let hidden = scope.security.protected_function;
                            self.execute_stream_write(engine, &req.sql, scope, evidence.unwrap())
                                .await
                                .map_err(|e| crate::protected_error(crate::ApiError(e), hidden).0)?
                        } else {
                            engine
                                .execute_scoped(&req.sql, &scope, evidence)
                                .await
                                .map_err(|e| {
                                    crate::protected_error(
                                        crate::ApiError(e),
                                        scope.security.protected_function,
                                    )
                                    .0
                                })?
                        }
                    }
                }
            }
        };
        Ok(SqlResult {
            route: analysis.route,
            capabilities,
            result,
        })
    }

    /// 読み取りの文を束縛まで進め、エンジンに送る要求（`POST /v1/statements` の本文）を返す。実行はしない。
    /// 別の場所のエンジン（Containersなど）で同じ文を流す測定の道具が使う（計画06c）。
    /// ウェアハウスの読み取りの文でなければ誤りにする（制御プレーンの文と書き込みは、ここでは扱わない）。
    pub async fn bind_query(
        &self,
        session_key: &str,
        sql: &str,
    ) -> Result<shirokuma_contracts::scope::WarehouseRequest, EngineError> {
        let analysis = parse(sql).map_err(core_err)?;
        if analysis.route != Route::Warehouse {
            return Err(EngineError::new(
                ErrorCode::InternalError,
                "bind_query takes only warehouse statements",
            ));
        }
        let handle = self.session(session_key)?;
        let guard = handle.lock().await;
        let catalog = self.catalog();
        let scope = name_scope(&catalog, &guard);
        let roles = catalog.role_set(&catalog.principal(&guard)).ok();
        let capabilities = analysis
            .capabilities(
                &CatalogDefinitions {
                    catalog: &catalog,
                    invoker: roles.as_ref().map(|r| r.all()),
                },
                &scope,
            )
            .map_err(core_err)?;
        if capabilities.contains(shirokuma_contracts::capability::Capability::Write) {
            return Err(EngineError::new(
                ErrorCode::InternalError,
                "bind_query takes only reads",
            ));
        }
        match bind(&catalog, &guard, &analysis.statement, None).map_err(core_err)? {
            Bound::Request(req) => Ok(req),
            Bound::Done(_) => Err(EngineError::new(
                ErrorCode::InternalError,
                "the statement was answered without the engine",
            )),
        }
    }

    /// Iceberg側のテーブルを作ってから公開する。失敗したら公開しない（仕様書 §3.3）。
    async fn create_table(
        &self,
        engine: &Engine,
        session: &mut Session,
        pending: &PendingTable,
    ) -> Result<ResultSet, EngineError> {
        let columns: Vec<ColumnSpec> = pending
            .columns
            .iter()
            .map(|c| ColumnSpec {
                name: c.name.clone(),
                logical_type: c.logical_type.clone(),
                nullable: c.nullable,
            })
            .collect();
        let created = async {
            for c in &columns {
                shirokuma_engine::types::iceberg_type(&c.logical_type)?;
            }
            engine
                .create_table_with_row_identity(
                    &pending.namespace,
                    &pending.physical,
                    &columns,
                    Evidence {
                        operation: pending.operation,
                        child: 0,
                    },
                    true,
                )
                .await
        }
        .await;
        let mut catalog = self.catalog();
        let mut ids = UuidIds;
        let mut c = Control {
            catalog: &mut catalog,
            session,
            now: now(),
            ids: &mut ids,
        };
        match created {
            Ok(version) => match c.publish_table(pending, Some(version.schema_id)) {
                Ok(rows) => Ok(rows),
                Err(e) => {
                    // 公開できなかった（名前や認可が変わった）。Iceberg側のテーブルは回収の手順に任せる（仕様書 §7.4）。
                    let _ = c.abandon_table(pending);
                    Err(core_err(e))
                }
            },
            Err(e) => {
                let _ = c.abandon_table(pending);
                Err(e)
            }
        }
    }

    /// ネイティブ版の開発用 SQL 入口でも、Stream を消費する INSERT は区間を予約し、
    /// 出力コミットが成功したときだけオフセットを進める。
    async fn execute_stream_write(
        &self,
        engine: &Engine,
        sql: &str,
        scope: StatementScope,
        evidence: Evidence,
    ) -> Result<StatementResult, EngineError> {
        let first = scope
            .bindings
            .first()
            .ok_or_else(|| EngineError::syntax("Missing DML target"))?;
        let target = engine
            .current_version(&first.namespace, &first.table)
            .await?;
        let plan = engine
            .plan_frozen_dml(sql.to_string(), scope, &target)
            .await?;
        type StreamWrite = (ObjectId, String, bool, Option<i64>, Option<i64>);
        let streams: Vec<StreamWrite> = plan
            .scope
            .streams
            .iter()
            .filter(|s| s.from)
            .map(|s| {
                let id = u128::from_str_radix(&s.stream_id, 16)
                    .map(ObjectId)
                    .map_err(|_| EngineError::internal("Invalid stream identifier"))?;
                Ok((
                    id,
                    s.source_table_uuid.clone(),
                    s.append_only,
                    s.start_snapshot,
                    s.end_snapshot,
                ))
            })
            .collect::<Result<_, EngineError>>()?;
        let reserve = |advance: bool| -> Result<(), shirokuma_core::Error> {
            let mut catalog = self.catalog();
            let mut next = catalog.clone();
            if advance {
                for (id, _, _, _, end) in &streams {
                    next.advance_stream(*id, evidence.operation, *end)?;
                }
            } else {
                for (id, uuid, append_only, start, end) in &streams {
                    let detail = next
                        .stream_detail(*id)
                        .filter(|_| next.is_live(*id))
                        .ok_or_else(|| {
                            shirokuma_core::Error::new(ErrorCode::ObjectNotFound, "STREAM")
                        })?;
                    if &detail.source_table_uuid != uuid || detail.append_only != *append_only {
                        return Err(shirokuma_core::Error::new(
                            ErrorCode::CatalogVersionChanged,
                            "The stream source table was replaced.",
                        ));
                    }
                    next.reserve_stream(*id, evidence.operation, *start, *end)?;
                }
            }
            *catalog = next;
            Ok(())
        };
        let release = || {
            let mut catalog = self.catalog();
            let mut next = catalog.clone();
            for (id, _, _, _, _) in &streams {
                let _ = next.release_stream_reservation(*id, evidence.operation);
            }
            *catalog = next;
        };
        if !streams.is_empty() {
            reserve(false).map_err(core_err)?;
        }
        let prepared = engine
            .prepare_scoped(&plan.sql, &plan.scope, Some(evidence))
            .await;
        let write = match prepared {
            Ok(shirokuma_engine::Prepared::Write(w)) => w,
            Ok(shirokuma_engine::Prepared::Done(_)) => {
                release();
                return Err(EngineError::syntax("Expected a write statement"));
            }
            Err(e) => {
                release();
                return Err(e);
            }
        };
        match engine.commit_prepared(&write, None).await {
            Ok(result) => {
                if !streams.is_empty() {
                    reserve(true).map_err(core_err)?;
                }
                Ok(result)
            }
            Err(e) => {
                if e.code == ErrorCode::CommitConflict {
                    release();
                }
                Err(e)
            }
        }
    }

    /// 元表の確定済みの版を確かめてから Stream を公開する（仕様書 §9.13.1）。
    async fn create_stream(
        &self,
        engine: &Engine,
        session: &mut Session,
        pending: &PendingStream,
    ) -> Result<ResultSet, EngineError> {
        let inspected = async {
            let version = engine
                .stream_source_version(&pending.namespace, &pending.table)
                .await?;
            let mut catalog = self.catalog();
            let mut ids = UuidIds;
            let mut c = Control {
                catalog: &mut catalog,
                session,
                now: now(),
                ids: &mut ids,
            };
            match c.publish_stream(pending, &version.table_uuid, version.snapshot_id) {
                Ok(rows) => Ok(rows),
                Err(e) => {
                    let _ = c.abandon_stream(pending);
                    Err(core_err(e))
                }
            }
        }
        .await;
        match inspected {
            Ok(rows) => Ok(rows),
            Err(e) => {
                let mut catalog = self.catalog();
                let mut ids = UuidIds;
                let mut c = Control {
                    catalog: &mut catalog,
                    session,
                    now: now(),
                    ids: &mut ids,
                };
                let _ = c.abandon_stream(pending);
                Err(e)
            }
        }
    }

    /// 列の変更をIcebergにコミットしてから公開する（仕様書 §4.3の13）。
    async fn alter_columns(
        &self,
        engine: &Engine,
        session: &mut Session,
        pending: &PendingColumns,
    ) -> Result<ResultSet, EngineError> {
        let committed = engine
            .change_columns(
                &pending.namespace,
                &pending.physical,
                &column_change_spec(&pending.change),
                pending.expected_schema,
                Evidence {
                    operation: pending.operation,
                    child: 0,
                },
            )
            .await;
        let mut catalog = self.catalog();
        let mut ids = UuidIds;
        let mut c = Control {
            catalog: &mut catalog,
            session,
            now: now(),
            ids: &mut ids,
        };
        let baseline = committed.as_ref().ok().and_then(|r| r.base_schema_id);
        let result = committed.and_then(|r| {
            let added = r
                .added_field_id
                .map(|f| u32::try_from(f).map_err(|_| EngineError::internal("negative field ID")))
                .transpose()?;
            c.publish_columns(pending, r.schema_id, added)
                .map_err(core_err)
        });
        if result.is_err() {
            // 公開しない（Iceberg側にコミットしていても、公開済みのschema IDで読むので見えない）。
            let _ = c.abandon_columns(pending, baseline);
        }
        result
    }
}

fn name_scope(catalog: &Catalog, session: &Session) -> NameScope {
    let name = |id: Option<ObjectId>| {
        id.and_then(|i| catalog.object(i))
            .map(|o| o.name.as_str().to_string())
    };
    NameScope {
        database: name(session.database),
        schema: name(session.schema),
    }
}

/// 制御プレーンの列の変更を、エンジンの要求の形にする。
pub fn column_change_spec(change: &PhysicalColumnChange) -> ColumnChangeSpec {
    match change {
        PhysicalColumnChange::Add(c) => ColumnChangeSpec::Add {
            column: ColumnSpec {
                name: c.name.clone(),
                logical_type: c.logical_type.clone(),
                nullable: c.nullable,
            },
        },
        PhysicalColumnChange::Drop(columns) => ColumnChangeSpec::Drop {
            columns: columns.clone(),
        },
        PhysicalColumnChange::Rename { from, to } => ColumnChangeSpec::Rename {
            from: from.clone(),
            to: to.clone(),
        },
        PhysicalColumnChange::SetType {
            column,
            logical_type,
        } => ColumnChangeSpec::SetType {
            column: column.clone(),
            logical_type: logical_type.clone(),
        },
        PhysicalColumnChange::DropNotNull(column) => ColumnChangeSpec::DropNotNull {
            column: column.clone(),
        },
        PhysicalColumnChange::SetNotNull(column) => ColumnChangeSpec::SetNotNull {
            column: column.clone(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row_count(result: &StatementResult) -> usize {
        result.batches.iter().map(|b| b.num_rows()).sum()
    }

    #[tokio::test]
    async fn native_stream_write_rejects_a_stale_start() {
        if std::env::var("SHIROKUMA_CATALOG_URI").is_err() {
            return;
        }
        let engine = Engine::connect(&shirokuma_engine::EngineConfig::from_env().unwrap())
            .await
            .unwrap();
        let control = ControlPlane::bootstrap(&ControlConfig {
            account: "TEST".into(),
            admin_user: "ADMIN".into(),
        })
        .unwrap();
        let key = control.open_session("ADMIN").unwrap();
        for sql in [
            "USE ROLE ACCOUNTADMIN",
            "CREATE WAREHOUSE wh",
            "USE WAREHOUSE wh",
            "CREATE DATABASE test_db",
            "CREATE SCHEMA test_db.s",
            "USE SCHEMA test_db.s",
            "CREATE TABLE src (id BIGINT, v VARCHAR)",
            "INSERT INTO src VALUES (1, 'a')",
            "CREATE TABLE dst (id BIGINT, action VARCHAR, is_update BOOLEAN, row_id VARCHAR)",
            "CREATE STREAM s ON TABLE src",
            "INSERT INTO src VALUES (2, 'b')",
        ] {
            control.execute(&engine, &key, sql, None).await.unwrap();
        }
        let sql =
            "INSERT INTO dst SELECT id, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM s";
        let stale_op = uuid::Uuid::now_v7();
        let analysis = parse(sql).unwrap();
        let handle = control.session(&key).unwrap();
        let guard = handle.lock().await;
        let (stale_scope, stale_sql) = {
            let catalog = control.catalog();
            let Bound::Request(req) = bind(
                &catalog,
                &guard,
                &analysis.statement,
                Some(stale_op.to_string()),
            )
            .map_err(core_err)
            .unwrap() else {
                panic!("expected a warehouse request");
            };
            let scope: StatementScope =
                serde_json::from_value(serde_json::to_value(&req).unwrap()).unwrap();
            (scope, req.sql)
        };
        drop(guard);
        // Another write consumes the interval while the old plan is held.
        let consumed = control.execute(&engine, &key, sql, None).await.unwrap();
        assert_eq!(row_count(&consumed.result), 1);
        let stale = Evidence {
            operation: OperationId(stale_op.as_u128()),
            child: 0,
        };
        let error = control
            .execute_stream_write(&engine, &stale_sql, stale_scope, stale)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::CatalogVersionChanged);
        let dst = control
            .execute(&engine, &key, "SELECT id FROM dst", None)
            .await
            .unwrap();
        assert_eq!(row_count(&dst.result), 1);
        let stream = control
            .execute(&engine, &key, "SELECT id FROM s", None)
            .await
            .unwrap();
        assert_eq!(row_count(&stream.result), 0);
    }
}
