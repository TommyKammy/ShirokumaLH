//! Cloudflare向けのwasmバインディング（段階0の計画07）。
//!
//! コア（権限の判定）とSQL面（パース・振り分け・束縛）を1つのwasm（エッジの `core.wasm`）にまとめ、
//! Durable Objectsから呼ぶ。JSとの受け渡しはJSONの要求と応答だけにする（[`call`]）。wasmの中では時刻・乱数・
//! I/Oを使わない（ADR-0001 §3）。
//!
//! | 要求の `op` | 内容 |
//! |---|---|
//! | `apply` | 記録（[`account::Entry`]）を適用する。応答の `changed` が真のときだけ、呼び出し側が記録を永続化する |
//! | `version` | 権限の版 |
//! | `session` | セッションの文脈（名前） |
//! | `workbench_session` | ワークベンチの文脈・現在の表示権限 |
//! | `analyze` | 振り分け先と必要な能力 |
//! | `bind` | ウェアハウスの文の束縛（名前の解決と認可の確定） |
//! | `session_owner` | セッションの持ち主が今も外部ID `(issuer, subject)` の利用者か |
//! | `session_identity` | セッションの利用者・外部ID・現在のロール（PAT の発行元の確認） |
//! | `session_valid` | 固定ロール・読み取り専用のセッションが今のカタログでも有効か |
//! | `usable_warehouse` | セッションのウェアハウスを使えるなら、そのオブジェクトID（ウェアハウスのDOを引く） |
//! | `warehouse` | オブジェクトIDのウェアハウスの状態と属性（なければ `null`。ウェアハウスのDOが実体を合わせるのに使う） |
//! | `active_warehouses` | 停止中でないウェアハウスのオブジェクトID（ネイティブ版のエッジの再起動の後に、門を作り直す） |
//! | `warehouse_id` | 名前（正規化済み）のウェアハウスのオブジェクトID（なければ `null`。運用とテストで門を引く） |
//! | `classify` | 状態なしで、パースと振り分け先だけ（エッジの早期の振り分けと拒否） |
//! | `instance_renew` | 動いているインスタンスが1日の実行時間の上限の中で続けてよいか（費用の上限） |
//! | `limits` | 記録してある費用の上限（ホストがデプロイの設定と比べる） |

pub mod account;
#[cfg(target_arch = "wasm32")]
mod ffi;

use serde::Deserialize;
use serde_json::{Value as Json, json};
use shirokuma_core::error::{Error, ErrorCode};

use account::{Account, Entry, U128, error_json};

/// 要求。
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Apply {
        entry: Entry,
    },
    Version,
    Session {
        session: String,
    },
    WorkbenchSession {
        session: String,
    },
    Analyze {
        session: String,
        sql: String,
    },
    Bind {
        started_ms: Option<i64>,
        session: String,
        sql: String,
        operation: U128,
        #[serde(default)]
        allowed: Option<shirokuma_contracts::capability::Capabilities>,
        #[serde(default)]
        stage_access: Option<shirokuma_contracts::scope::StageAccess>,
    },
    StagePlan {
        session: String,
        sql: String,
    },
    StageQueryPlan {
        session: String,
        sql: String,
    },
    StageMatch {
        pattern: String,
        keys: Vec<String>,
    },
    PublicationRelations {
        sql: String,
    },
    WideIntegerCasts {
        sql: String,
    },
    SessionBatch {
        statements: Vec<String>,
    },
    ClassifyOperation {
        sql: String,
    },
    Classify {
        sql: String,
    },
    AiContext {
        session: String,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        table: Option<String>,
    },
    MlPlan {
        session: String,
        sql: String,
    },
    UsableWarehouse {
        session: String,
    },
    Warehouse {
        id: String,
    },
    GcLocked,
    GcInventory {
        now: i64,
    },
    ActiveWarehouses,
    QueryTargets {
        session: String,
    },
    WarehouseId {
        name: String,
    },
    InstanceRenew {
        now: i64,
    },
    ResourceDeadline {
        now: i64,
    },
    Limits,
    SessionOwner {
        session: String,
        issuer: String,
        subject: String,
    },
    SessionIdentity {
        session: String,
    },
    SessionValid {
        session: String,
    },
    TaskPending,
    TaskGet {
        run: U128,
    },
    TaskPrepare {
        run: U128,
    },
    TaskRecovery {
        run: U128,
    },
    TaskTiming,
    PipePending,
    PipeGet {
        run: U128,
    },
    PipePrepare {
        run: U128,
    },
    PipeRecovery {
        run: U128,
    },
}

/// 要求を1つ処理する。応答は `{ "ok": ... }` か `{ "error": { code, sqlstate, message, status } }`。
pub fn call(account: &mut Account, request: &[u8]) -> Json {
    let req: Request = match serde_json::from_slice(request) {
        Ok(r) => r,
        Err(e) => {
            return error_json(&Error::new(
                ErrorCode::InternalError,
                format!("invalid request: {e}"),
            ));
        }
    };
    let result = match req {
        Request::Apply { entry } => account.apply(&entry).map(
            |a| json!({ "changed": a.changed, "version": account.version(), "reply": a.reply }),
        ),
        Request::Version => Ok(json!({ "version": account.version() })),
        Request::Session { session } => account.session_info(&session),
        Request::WorkbenchSession { session } => account.workbench_session(&session),
        Request::Analyze { session, sql } => account
            .analyze(&session, &sql)
            .map(|(route, caps)| json!({ "route": route, "capabilities": caps })),
        Request::AiContext {
            session,
            model,
            table,
        } => account.ai_context(&session, model.as_deref(), table.as_deref()),
        Request::MlPlan { session, sql } => account.ml_plan(&session, &sql),
        Request::Bind {
            started_ms,
            session,
            sql,
            operation,
            allowed,
            stage_access,
        } => account
            .bind_at_stage(
                &session,
                &sql,
                operation,
                allowed,
                started_ms,
                stage_access.as_ref(),
            )
            .map(|b| json!({ "version": account.version(), "bound": b })),
        Request::SessionOwner {
            session,
            issuer,
            subject,
        } => account
            .session_owner(&session, &issuer, &subject)
            .map(|owner| json!({ "owner": owner })),
        Request::SessionIdentity { session } => account.session_identity(&session),
        Request::SessionValid { session } => account.session_valid(&session),
        Request::UsableWarehouse { session } => account
            .usable_warehouse(&session)
            .map(|w| json!({ "warehouse": w })),
        Request::Warehouse { id } => account.warehouse_info(&id),
        Request::QueryTargets { session } => account.query_targets(&session),
        Request::GcLocked => Ok(json!({"locked": account.gc_locked()})),
        Request::GcInventory { now } => account.gc_inventory(now),
        Request::ActiveWarehouses => account.active_warehouses().map(|ids| json!({ "ids": ids })),
        Request::WarehouseId { name } => account
            .warehouse_ids(&[name])
            .map(|ids| json!({ "id": ids.into_iter().next() })),
        Request::InstanceRenew { now } => Ok(account.instance_renew(now)),
        Request::ResourceDeadline { now } => Ok(account.resource_deadline(now)),
        Request::Limits => Ok(account.limits()),
        Request::TaskPending => account.task_pending(),
        Request::TaskGet { run } => account.task_get(&run),
        Request::TaskPrepare { run } => account.task_prepare(&run),
        Request::TaskRecovery { run } => account.task_recovery(&run),
        Request::TaskTiming => account.task_timing(),
        Request::PipePending => account.pipe_pending(),
        Request::PipeGet { run } => account.pipe_get(&run),
        Request::PipePrepare { run } => account.pipe_prepare(&run),
        Request::PipeRecovery { run } => account.pipe_recovery(&run),
        Request::StagePlan { session, sql } => account.stage_plan(&session, &sql),
        Request::StageQueryPlan { session, sql } => account.stage_query_plan(&session, &sql),
        Request::StageMatch { pattern, keys } => regex_lite::RegexBuilder::new(&pattern)
            .size_limit(128 * 1024)
            .build()
            .map(|r| json!(keys.iter().map(|k| r.is_match(k)).collect::<Vec<_>>()))
            .map_err(|_| {
                shirokuma_core::error::Error::new(
                    shirokuma_core::error::ErrorCode::InvalidParameterValue,
                    "Invalid stage pattern.",
                )
            }),
        Request::PublicationRelations { sql } => shirokuma_sql::query::publication_relations(&sql).map(|names| json!({"names":names})),
        Request::WideIntegerCasts { sql } => shirokuma_sql::query::wide_integer_casts(&sql).map(|sql| json!({"sql":sql})),
        Request::SessionBatch { statements } => shirokuma_sql::session_batch::plan(&statements).map(|plan| json!({
            "table":plan.table,"deferred":plan.deferred,"joinTable":plan.join_table,"keys":plan.keys.iter().map(i64::to_string).collect::<Vec<_>>(),"sql":plan.sql,"read":plan.read,"insertCheck":plan.insert_check
        })),
        Request::ClassifyOperation { sql } => {
            Ok(json!({"operation_id_required":account::operation_id_required(&sql)}))
        }
        Request::Classify { sql } => {
            if shirokuma_sql::classify::is_ai_usage_history(&sql) {
                Ok(json!({"route": "control", "ai_history": true}))
            } else {
                shirokuma_sql::parse(&sql).and_then(|a| {
            use shirokuma_contracts::command::Command;
            if let shirokuma_sql::Statement::Command(cmd) = &a.statement
                && matches!(
                    cmd,
                    Command::CreateMlModel { .. } | Command::AlterMlModel { .. }
                )
            {
                return Ok(json!({"route": a.route, "ml": "train"}));
            }
            if let shirokuma_sql::Statement::Query(stmt) = &a.statement
                && shirokuma_sql::ml::inference_statement(stmt)?.is_some()
            {
                return Ok(json!({"route": a.route, "ml": "infer"}));
            }
            if let shirokuma_sql::Statement::Query(stmt) = &a.statement
                && let Some(plan) = shirokuma_sql::ai_sql::plan_statement(stmt)?
            {
                return Ok(json!({"route": a.route, "ai_sql": plan}));
            }
            use shirokuma_sql::lexer::{Kind, tokenize};
            if let shirokuma_sql::Statement::Command(cmd) = &a.statement
                && let Command::CreateAiModel {
                    model_name,
                    purposes,
                    dimension,
                    ..
                } = cmd
            {
                return Ok(json!({
                    "route": a.route,
                    "ai_model": {
                        "name": model_name,
                        "purposes": purposes,
                        "dimension": dimension,
                    },
                }));
            }
            if let shirokuma_sql::Statement::Command(cmd)=&a.statement{
                if let Command::Storage{settings,..}=cmd && let Some(creds)=&settings.credentials{
                    return Ok(json!({"route":a.route,"credentials":{"values":creds.values,"before":&sql[..creds.start],"after":&sql[creds.end..]}}))
                }
                if let Command::StageFiles{action,..}=cmd{
                    return Ok(json!({"route":a.route,"files":action}))
                }
            }
            if let shirokuma_sql::Statement::Command(shirokuma_contracts::command::Command::ReconcileOperation { id }) = &a.statement {
                return Ok(json!({"route":a.route,"reconcile_operation":id}));
            }
            if matches!(&a.statement,shirokuma_sql::Statement::Command(shirokuma_contracts::command::Command::Clone{..})) {
                return Ok(json!({"route":a.route,"clone_object":true}));
            }
            if matches!(&a.statement,shirokuma_sql::Statement::Command(shirokuma_contracts::command::Command::AlterColumns{..})) {
                return Ok(json!({"route":a.route,"alter_columns":true}));
            }
            if matches!(&a.statement,shirokuma_sql::Statement::Command(shirokuma_contracts::command::Command::CreateStream{..})) {
                return Ok(json!({"route":a.route,"stream_create":true}));
            }
            if let shirokuma_sql::Statement::Command(cmd) = &a.statement {
                match cmd {
                    shirokuma_contracts::command::Command::WapWrite { .. } => {
                        return Ok(json!({"route":a.route,"wap_write":true}))
                    }
                    shirokuma_contracts::command::Command::WapAudit { .. } => {
                        return Ok(json!({"route":a.route,"wap_audit":true}))
                    }
                    shirokuma_contracts::command::Command::WapPublish { .. } => {
                        return Ok(json!({"route":a.route,"wap_publish":true}))
                    }
                    shirokuma_contracts::command::Command::WapDiscard { .. } => {
                        return Ok(json!({"route":a.route,"wap_discard":true}))
                    }
                    _ => {}
                }
            }
            if let shirokuma_sql::Statement::Command(cmd) = &a.statement
                && let Some(grant) = grant_audit(cmd)
            {
                return Ok(json!({"route":a.route, "grant":grant}));
            }
            let mut tokens = tokenize(&sql)?;
            if tokens.last().is_some_and(|t| t.is_symbol(";")) {
                tokens.pop();
            }
            if let [select, function, open, value, close] = tokens.as_slice()
                && select.is_word("SELECT")
                && function.is_word("SYSTEM$CANCEL_QUERY")
                && open.is_symbol("(")
                && close.is_symbol(")")
                && let Kind::Str(id) = &value.kind
            {
                return Ok(json!({"route": "control", "cancel_query": id}));
            }
            let stage_select = match &a.statement {
                shirokuma_sql::Statement::Query(stmt) => {
                    shirokuma_sql::stage::inspect_stage_query(stmt)
                        .ok()
                        .flatten()
                        .is_some()
                }
                _ => false,
            };
            if stage_select {
                return Ok(json!({
                    "route": a.route,
                    "stage_select": true,
                    "copy_export": a.is_copy_export(),
                }));
            }
            let joined = if a.is_merge() && tokens.first().is_some_and(|t| t.is_word("UPDATE")) {
                Some("update")
            } else if a.is_merge() && tokens.first().is_some_and(|t| t.is_word("DELETE")) {
                Some("delete")
            } else { None };
            Ok(json!({"write_table":shirokuma_sql::session_batch::direct_name(&tokens),"joined": joined,"route": a.route, "insert_values": a.is_insert_values(), "insert_select": a.is_insert_select(), "simple_delete": a.is_simple_delete(), "simple_update": a.is_simple_update(), "merge":a.is_merge(),"overwrite":a.is_overwrite(),"copy_into":a.is_copy(),"copy_export":a.is_copy_export(),"truncate":a.is_truncate(), "empty_create":a.is_empty_create(), "maintenance": a.is_maintenance()}))
        }).or_else(|error| {
            shirokuma_sql::parser::parse_ctas(&sql)
                .map(|_| json!({"route":"warehouse", "ctas":true}))
                .map_err(|_| error)
        })
            }
        }
    };
    match result {
        Ok(v) => json!({ "ok": v }),
        Err(e) => error_json(&e),
    }
}

/// 監査に必要な DCL の対象だけを渡す。引用符付き識別子を含む SQL をエッジで再解釈しない。
fn grant_audit(cmd: &shirokuma_contracts::command::Command) -> Option<Json> {
    use shirokuma_contracts::command::{Command, Container, GrantOn, Grantee, Privileges};

    let object = |target: &GrantOn| match target {
        GrantOn::Account => String::from("ACCOUNT"),
        GrantOn::Object { name, .. } => name.0.join("."),
        GrantOn::All { container, .. } | GrantOn::Future { container, .. } => {
            let (Container::Database(name) | Container::Schema(name)) = container;
            name.0.join(".")
        }
    };
    let privilege = |p: &Privileges| match p {
        Privileges::All => String::from("ALL"),
        Privileges::List(list) => list.join(", "),
    };
    let (grantee, user, object_name, privilege) = match cmd {
        Command::GrantRole { role, to } | Command::RevokeRole { role, from: to } => {
            let (Grantee::Role(name) | Grantee::User(name)) = to;
            (
                name,
                matches!(to, Grantee::User(_)),
                role.clone(),
                String::from("ROLE"),
            )
        }
        Command::Grant {
            privileges, on, to, ..
        } => (to, false, object(on), privilege(privileges)),
        Command::Revoke {
            privileges,
            on,
            from,
            grant_option_for,
            ..
        } => {
            let mut value = privilege(privileges);
            if *grant_option_for {
                value.insert_str(0, "GRANT OPTION FOR ");
            }
            (from, false, object(on), value)
        }
        Command::GrantOwnership { on, to, .. } => {
            (to, false, object(on), String::from("OWNERSHIP"))
        }
        _ => return None,
    };
    let revoke = matches!(cmd, Command::RevokeRole { .. } | Command::Revoke { .. });
    Some(
        json!({ "revoke": revoke, "user": user, "object_name": object_name, "grantee_name": grantee, "privilege": privilege }),
    )
}

#[cfg(test)]
mod audit_tests {
    use super::*;

    #[test]
    fn classify_only_exports_dcl_metadata() {
        let classify = |sql| {
            let input = json!({"op":"classify", "sql":sql}).to_string();
            call(&mut Account::new(), input.as_bytes())["ok"]["grant"].clone()
        };
        assert_eq!(
            classify(r#"REVOKE ROLE "role TO" FROM USER "a""b""#),
            json!({"revoke":true, "user":true, "object_name":"role TO", "grantee_name":"a\"b", "privilege":"ROLE"})
        );
        assert_eq!(
            classify("GRANT SELECT, INSERT ON TABLE db.s.t TO ROLE analyst"),
            json!({"revoke":false, "user":false, "object_name":"DB.S.T", "grantee_name":"ANALYST", "privilege":"SELECT, INSERT"})
        );
        assert_eq!(
            classify("GRANT OWNERSHIP ON ALL TABLES IN SCHEMA db.s TO ROLE owner")["object_name"],
            "DB.S"
        );
        assert_eq!(classify("SELECT 'private'"), Json::Null);
    }

    #[test]
    fn classify_identifies_maintenance_and_rejects_internal_sql() {
        let classify = |sql: &str| {
            let input = json!({"op":"classify", "sql":sql}).to_string();
            call(&mut Account::new(), input.as_bytes())
        };
        let cluster = classify("ALTER TABLE db.s.t CLUSTER BY (id)");
        assert_eq!(cluster["ok"]["route"], "warehouse");
        assert_eq!(cluster["ok"]["maintenance"], true);
        assert!(cluster["ok"].get("cluster_by").is_none());

        let drop = classify("ALTER TABLE t DROP CLUSTERING KEY");
        assert_eq!(drop["ok"]["maintenance"], true);
        let compact = classify("ALTER TABLE t COMPACT");
        assert_eq!(compact["ok"]["maintenance"], true);
        assert_eq!(classify("SELECT 1")["ok"]["maintenance"], false);

        let raw =
            classify(r#"SHIROKUMA_MAINTAIN {"table":"DB.S.T","action":"compact","fields":[]}"#);
        assert_eq!(raw["error"]["code"], "SYNTAX_ERROR");
    }
}

#[cfg(test)]
mod ai_tests {
    use super::*;
    use crate::account::{Account, Entry, LOG_FORMAT, U128};

    struct Primary {
        account: Account,
        n: u128,
    }

    impl Primary {
        fn new() -> Primary {
            let mut p = Primary {
                account: Account::new(),
                n: 1,
            };
            p.apply(Entry::Bootstrap {
                account: "ACME".into(),
                admin_user: "ADMIN".into(),
                issuer: "test".into(),
                seed: U128(0xabc << 64),
                now: 1,
                setup_credential: false,
                format: LOG_FORMAT,
                admin_subject: None,
            })
            .unwrap();
            p.apply(Entry::OpenSession {
                key: "admin".into(),
                user: "ADMIN".into(),
            })
            .unwrap();
            p
        }

        fn next(&mut self) -> U128 {
            self.n += 1;
            U128((self.n << 96) | self.n)
        }

        fn apply(&mut self, entry: Entry) -> Result<Json, String> {
            let applied = self
                .account
                .apply(&entry)
                .map_err(|e| e.code.as_str().to_string())?;
            if let Some(err) = applied.reply.get("error") {
                return Err(err["code"].as_str().unwrap().to_string());
            }
            Ok(applied.reply)
        }

        fn sql(&mut self, session: &str, sql: &str) -> Result<Json, String> {
            let (operation, seed) = (self.next(), self.next());
            let reply = self.apply(Entry::Execute {
                ddl_v2: true,
                session: session.into(),
                sql: sql.into(),
                operation,
                seed,
                now: 10,
                client_operation: false,
            })?;
            if reply["kind"] == "create_table" {
                return self.apply(Entry::PublishTable {
                    session: session.into(),
                    operation,
                    now: 11,
                    schema_id: Some(0),
                });
            }
            Ok(reply)
        }

        fn all(&mut self, session: &str, sql: &str) {
            for statement in sql.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                self.sql(session, statement)
                    .unwrap_or_else(|e| panic!("{statement}: {e}"));
            }
        }

        fn create_user(&mut self, name: &str) {
            let seed = self.next();
            self.apply(Entry::DevCreateUser {
                session: "admin".into(),
                name: name.into(),
                issuer: "test".into(),
                subject: name.to_ascii_lowercase(),
                default_role: None,
                no_secondary_roles: true,
                seed,
                now: 5,
            })
            .unwrap();
        }

        fn open(&mut self, key: &str, user: &str) {
            self.apply(Entry::OpenSession {
                key: key.into(),
                user: user.into(),
            })
            .unwrap();
        }
    }

    fn request(account: &mut Account, value: Json) -> Json {
        crate::call(account, value.to_string().as_bytes())
    }

    #[test]
    fn classify_ai_model_and_exact_ai_history() {
        let classify = |sql: &str| {
            let mut account = Account::new();
            request(&mut account, json!({"op": "classify", "sql": sql}))
        };
        let model = classify(
            "CREATE AI MODEL MY_AI MODEL_NAME = 'org/model@v1' PURPOSES = (COMPLETE, EMBED) DIMENSION = 8",
        );
        assert_eq!(model["ok"]["route"], "control");
        assert_eq!(
            model["ok"]["ai_model"],
            json!({"name": "org/model@v1", "purposes": ["COMPLETE", "EMBED"], "dimension": 8})
        );
        assert!(model["ok"].get("ai_history").is_none());
        let no_dim = classify("CREATE AI MODEL m MODEL_NAME = 'gpt-4' PURPOSES = (COMPLETE)");
        assert_eq!(
            no_dim["ok"]["ai_model"],
            json!({"name": "gpt-4", "purposes": ["COMPLETE"], "dimension": null})
        );
        let show = classify("SHOW AI MODELS");
        assert_eq!(show["ok"]["route"], "control");
        assert!(show["ok"].get("ai_model").is_none());
        assert!(show["ok"].get("ai_history").is_none());

        for sql in [
            "SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.AI_USAGE_HISTORY",
            "select * from shirokuma.account_usage.ai_usage_history;",
            r#"SELECT * FROM "SHIROKUMA"."ACCOUNT_USAGE"."AI_USAGE_HISTORY";"#,
        ] {
            let history = classify(sql);
            assert_eq!(history["ok"]["route"], "control", "{sql}");
            assert_eq!(history["ok"]["ai_history"], true, "{sql}");
            assert!(history["ok"].get("ai_model").is_none(), "{sql}");
        }
        for sql in [
            r#"SELECT * FROM "shirokuma"."ACCOUNT_USAGE"."AI_USAGE_HISTORY""#,
            "SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.AI_USAGE_HISTORY WHERE 1 = 1",
            "SELECT 1 FROM SHIROKUMA.ACCOUNT_USAGE.AI_USAGE_HISTORY",
            "SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.AI_USAGE_HISTORY;;",
            "SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.AI_USAGE_HISTORY; SELECT 1",
        ] {
            let result = classify(sql);
            assert!(
                result.get("error").is_some() || result["ok"].get("ai_history").is_none(),
                "{sql}: {result}"
            );
        }
    }

    #[test]
    fn ai_context_uses_live_roles_params_and_visible_metadata() {
        let mut p = Primary::new();
        p.all(
            "admin",
            "GRANT CREATE AI MODEL ON ACCOUNT TO ROLE ACCOUNTADMIN;
             CREATE AI MODEL MY_AI MODEL_NAME = 'org/model@v1' PURPOSES = (COMPLETE, EMBED) DIMENSION = 8;
             CREATE DATABASE DB;
             CREATE SCHEMA DB.S;
             CREATE TABLE DB.S.T (ID BIGINT, NAME VARCHAR);
             CREATE ROLE ANALYST;
             ALTER ACCOUNT SET AI_ENABLED = TRUE AI_DATA_SCOPE = 'MASKED_DATA'",
        );
        p.create_user("BOB");
        p.all("admin", "GRANT ROLE ANALYST TO USER BOB");
        p.open("bob", "BOB");
        p.all("bob", "USE ROLE ANALYST");

        let missing = request(
            &mut p.account,
            json!({"op":"ai_context","session":"bob","model":"MY_AI","table":"DB.S.T"}),
        );
        assert_eq!(missing["error"]["code"], "OBJECT_NOT_FOUND");

        let missing_table = request(
            &mut p.account,
            json!({"op":"ai_context","session":"bob","table":"DB.S.T"}),
        );
        assert_eq!(missing_table["error"]["code"], "OBJECT_NOT_FOUND");

        p.all(
            "admin",
            "GRANT USAGE ON AI MODEL MY_AI TO ROLE ANALYST;
             GRANT USAGE ON DATABASE DB TO ROLE ANALYST;
             GRANT USAGE ON SCHEMA DB.S TO ROLE ANALYST;
             GRANT SELECT ON TABLE DB.S.T TO ROLE ANALYST",
        );
        let context = request(
            &mut p.account,
            json!({"op":"ai_context","session":"bob","model":"MY_AI","table":"DB.S.T"}),
        );
        assert_eq!(context["ok"]["enabled"], true);
        assert_eq!(context["ok"]["scope"], "MASKED_DATA");
        assert_eq!(context["ok"]["row_error_mode"], "ERROR");
        assert_eq!(context["ok"]["monitor_usage"], false);
        assert_eq!(context["ok"]["name"], "org/model@v1");
        assert_eq!(context["ok"]["purposes"], json!(["COMPLETE", "EMBED"]));
        assert_eq!(context["ok"]["dimension"], 8);
        assert!(
            context["ok"]["model_id"]
                .as_str()
                .is_some_and(|s| s.len() == 32)
        );
        assert_eq!(context["ok"]["metadata"]["objectName"], "DB.S.T");
        assert_eq!(
            context["ok"]["metadata"]["columnNames"],
            json!(["ID", "NAME"])
        );
        assert_eq!(
            context["ok"]["metadata"]["columnTypes"],
            json!(["BIGINT", "VARCHAR"])
        );
        assert!(
            context["ok"]["table_id"]
                .as_str()
                .is_some_and(|s| s.len() == 32)
        );

        let table_only = request(
            &mut p.account,
            json!({"op":"ai_context","session":"bob","table":"DB.S.T"}),
        );
        assert!(table_only["ok"].get("model_id").is_none());
        assert_eq!(
            table_only["ok"]["metadata"]["columnNames"],
            json!(["ID", "NAME"])
        );
        let model_only = request(
            &mut p.account,
            json!({"op":"ai_context","session":"bob","model":"MY_AI"}),
        );
        assert!(model_only["ok"].get("table_id").is_none());
        assert_eq!(model_only["ok"]["name"], "org/model@v1");

        p.all("admin", "GRANT MONITOR USAGE ON ACCOUNT TO ROLE ANALYST");
        let monitored = request(&mut p.account, json!({"op":"ai_context","session":"bob"}));
        assert_eq!(monitored["ok"]["monitor_usage"], true);

        p.all("bob", "ALTER SESSION SET AI_ROW_ERROR_MODE = 'NULL'");
        let row_null = request(
            &mut p.account,
            json!({"op":"ai_context","session":"bob","model":"MY_AI"}),
        );
        assert_eq!(row_null["ok"]["row_error_mode"], "NULL");

        p.all(
            "admin",
            "REVOKE USAGE ON AI MODEL MY_AI FROM ROLE ANALYST;
             REVOKE SELECT ON TABLE DB.S.T FROM ROLE ANALYST",
        );
        let model_hidden = request(
            &mut p.account,
            json!({"op":"ai_context","session":"bob","model":"MY_AI"}),
        );
        assert_eq!(model_hidden["error"]["code"], "OBJECT_NOT_FOUND");
        let table_hidden = request(
            &mut p.account,
            json!({"op":"ai_context","session":"bob","table":"DB.S.T"}),
        );
        assert_eq!(table_hidden["error"]["code"], "OBJECT_NOT_FOUND");

        let analysis = request(
            &mut p.account,
            json!({
                "op": "analyze",
                "session": "admin",
                "sql": "SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.AI_USAGE_HISTORY",
            }),
        );
        assert_eq!(analysis["ok"]["route"], "control");
        assert_eq!(analysis["ok"]["capabilities"], json!(["read"]));
        let created = p.sql("admin", "SHOW AI MODELS").unwrap();
        assert_eq!(created["rows"]["rows"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn classify_ai_sql_plan_only_for_ai_statements() {
        let mut account = Account::new();
        let ai = request(
            &mut account,
            json!({
                "op": "classify",
                "sql": "SELECT id, AI_SUMMARIZE(note) AS summary FROM t WHERE id > 0 ORDER BY id LIMIT 5",
            }),
        );
        assert_eq!(ai["ok"]["route"], "warehouse");
        assert_eq!(
            ai["ok"]["ai_sql"]["columns"],
            json!([
                {"kind": "pass", "index": 0},
                {"kind": "ai", "name": "SUMMARY", "purpose": "SUMMARIZE", "model": null, "args": [1]}
            ])
        );
        let rewritten = ai["ok"]["ai_sql"]["sql"].as_str().unwrap();
        assert!(
            !rewritten.to_uppercase().contains("AI_SUMMARIZE"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("AS \"__SHIROKUMA_ARG_0\""),
            "{rewritten}"
        );

        let normal = request(
            &mut account,
            json!({"op": "classify", "sql": "SELECT id FROM t WHERE id > 0"}),
        );
        assert_eq!(normal["ok"]["route"], "warehouse");
        assert!(normal["ok"].get("ai_sql").is_none());

        let embed = request(
            &mut account,
            json!({"op": "classify", "sql": "SELECT AI_EMBED('my_model', note) AS embedding FROM t"}),
        );
        assert_eq!(embed["ok"]["route"], "warehouse");
        assert_eq!(
            embed["ok"]["ai_sql"]["columns"],
            json!([
                {"kind": "ai", "name": "EMBEDDING", "purpose": "EMBED", "model": "MY_MODEL", "args": [0]}
            ])
        );
        let rewritten = embed["ok"]["ai_sql"]["sql"].as_str().unwrap();
        assert!(
            !rewritten.to_uppercase().contains("AI_EMBED"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("AS \"__SHIROKUMA_ARG_0\""),
            "{rewritten}"
        );
        let vector = request(
            &mut account,
            json!({
                "op": "classify",
                "sql": "CREATE TABLE docs (id BIGINT, embedding VECTOR(FLOAT,3))",
            }),
        );
        assert_eq!(vector["ok"]["route"], "control");
        let bad_vector = request(
            &mut account,
            json!({
                "op": "classify",
                "sql": "CREATE TABLE docs (embedding VECTOR(FLOAT,4097))",
            }),
        );
        assert_eq!(bad_vector["error"]["code"], "INVALID_PARAMETER_VALUE");
        let nested = request(
            &mut account,
            json!({"op": "classify", "sql": "SELECT upper(AI_SUMMARIZE(note)) FROM t"}),
        );
        assert_eq!(nested["error"]["code"], "FEATURE_NOT_SUPPORTED");
        let nested_embed = request(
            &mut account,
            json!({"op": "classify", "sql": "SELECT upper(AI_EMBED('m', note)) FROM t"}),
        );
        assert_eq!(nested_embed["error"]["code"], "FEATURE_NOT_SUPPORTED");
        let dml_embed = request(
            &mut account,
            json!({"op": "classify", "sql": "INSERT INTO t VALUES (AI_EMBED('m', note))"}),
        );
        assert_eq!(dml_embed["error"]["code"], "FEATURE_NOT_SUPPORTED");
    }
}
