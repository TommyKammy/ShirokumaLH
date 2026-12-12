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
    Analyze {
        session: String,
        sql: String,
    },
    Bind {
        session: String,
        sql: String,
        operation: U128,
        #[serde(default)]
        allowed: Option<shirokuma_contracts::capability::Capabilities>,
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
    Limits,
    SessionOwner {
        session: String,
        issuer: String,
        subject: String,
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
        Request::Analyze { session, sql } => account
            .analyze(&session, &sql)
            .map(|(route, caps)| json!({ "route": route, "capabilities": caps })),
        Request::Bind {
            session,
            sql,
            operation,
            allowed,
        } => account
            .bind(&session, &sql, operation, allowed)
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
        Request::ActiveWarehouses => account.active_warehouses().map(|ids| json!({ "ids": ids })),
        Request::WarehouseId { name } => account
            .warehouse_ids(&[name])
            .map(|ids| json!({ "id": ids.into_iter().next() })),
        Request::InstanceRenew { now } => Ok(account.instance_renew(now)),
        Request::Limits => Ok(account.limits()),
        Request::Classify { sql } => shirokuma_sql::parse(&sql).and_then(|a| {
            use shirokuma_sql::lexer::{Kind, tokenize};
            if let shirokuma_sql::Statement::Command(shirokuma_contracts::command::Command::ReconcileOperation { id }) = &a.statement {
                return Ok(json!({"route":a.route,"reconcile_operation":id}));
            }
            if matches!(&a.statement,shirokuma_sql::Statement::Command(shirokuma_contracts::command::Command::AlterColumns{..})) {
                return Ok(json!({"route":a.route,"alter_columns":true}));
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
            Ok(json!({"route": a.route, "insert_values": a.is_insert_values(), "insert_select": a.is_insert_select(), "simple_delete": a.is_simple_delete(), "simple_update": a.is_simple_update(), "truncate":a.is_truncate(), "empty_create":a.is_empty_create()}))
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
