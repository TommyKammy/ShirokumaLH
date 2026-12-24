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
    ClassifyOperation {
        sql: String,
    },
    Classify {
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
        Request::UsableWarehouse { session } => account
            .usable_warehouse(&session)
            .map(|w| json!({ "warehouse": w })),
        Request::Warehouse { id } => account.warehouse_info(&id),
        Request::QueryTargets { session } => account.query_targets(&session),
        Request::GcLocked => Ok(json!({"locked": account.gc_locked()})),
        Request::GcInventory {now} => account.gc_inventory(now),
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
        Request::StagePlan{session,sql}=>account.stage_plan(&session,&sql),
        Request::StageQueryPlan { session, sql } => account.stage_query_plan(&session, &sql),
        Request::StageMatch{pattern,keys}=>regex_lite::RegexBuilder::new(&pattern).size_limit(128*1024).build()
            .map(|r|json!(keys.iter().map(|k|r.is_match(k)).collect::<Vec<_>>()))
            .map_err(|_|shirokuma_core::error::Error::new(shirokuma_core::error::ErrorCode::InvalidParameterValue,"Invalid stage pattern.")),
        Request::ClassifyOperation { sql } => {
            Ok(json!({"operation_id_required":account::operation_id_required(&sql)}))
        }
        Request::Classify { sql } => shirokuma_sql::parse(&sql).and_then(|a| {
            use shirokuma_sql::lexer::{Kind, tokenize};
            use shirokuma_contracts::command::Command;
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
            Ok(json!({"route": a.route, "insert_values": a.is_insert_values(), "insert_select": a.is_insert_select(), "simple_delete": a.is_simple_delete(), "simple_update": a.is_simple_update(), "merge":a.is_merge(),"overwrite":a.is_overwrite(),"copy_into":a.is_copy(),"copy_export":a.is_copy_export(),"truncate":a.is_truncate(), "empty_create":a.is_empty_create()}))
        }).or_else(|error| {
            shirokuma_sql::parser::parse_ctas(&sql)
                .map(|_| json!({"route":"warehouse", "ctas":true}))
                .map_err(|_| error)
        }),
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
}
