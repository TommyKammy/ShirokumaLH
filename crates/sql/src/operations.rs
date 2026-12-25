//! `SHOW OPERATIONS` と、操作の記録に残す文の種類（仕様書 §3.6.7。段階1Aの1A-01）。
//!
//! 操作の台帳（[`Ledger`]）は、制御プレーン（Account DO）が持つ。ここでは台帳を読んで一覧を作るだけで、
//! 台帳を変えない。
//!
//! - 一覧（IDを指定しない）: 本人の操作のうち、未決着のものと、決着から一覧の表示期間（7日）の内のもの。
//!   アカウントの `MONITOR EXECUTION` を持つ主体には、ほかの人の操作も出す。
//! - `ID = '...'`: 一覧の表示期間を過ぎても、記録が残っていれば（重複防止の期間の内）最終的な状態を返す。
//!   ほかの人の操作は、一覧と同じ認可（`MONITOR EXECUTION`）を通す。見えない操作と、ない操作は同じエラー。
//! - 返す列は、操作ID・種類・状態・受付と更新の時刻・次に取れる操作だけ。要求本文や冪等キーは返さない。

use shirokuma_contracts::command::{Command, PolicyType};
use shirokuma_contracts::result::{ColumnType, ResultSet, Value};
use shirokuma_core::catalog::{Catalog, Principal};
use shirokuma_core::error::{Error, ErrorCode, Result};
use shirokuma_core::id::{ObjectId, OperationId, Timestamp};
use shirokuma_core::operation::{Ledger, Operation};
use shirokuma_core::privilege::Privilege;

use crate::control::like;
use crate::parser::kind_keyword;

/// 台帳の実行主体の鍵（利用者のオブジェクトID。名前を付け直しても、消して同じ名前で作り直しても混ざらない）。
pub fn principal_key(user: ObjectId) -> String {
    format!("u{:032x}", user.0)
}

/// 操作IDの表示（UUIDの形、小文字）。
pub fn format_operation_id(id: OperationId) -> String {
    let h = format!("{:032x}", id.0);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// 操作IDを読む（UUIDの形か、32桁の16進数）。形が違えば `None`。
pub fn parse_operation_id(text: &str) -> Option<OperationId> {
    let hex: String = text.chars().filter(|c| *c != '-').collect();
    let dashed = text.len() == 36
        && text
            .char_indices()
            .all(|(i, c)| matches!(i, 8 | 13 | 18 | 23) == (c == '-'));
    if hex.len() != 32 || !(dashed || text.len() == 32) {
        return None;
    }
    u128::from_str_radix(&hex, 16).ok().map(OperationId)
}

/// 操作の記録に残す文の種類（`SHOW OPERATIONS` の `kind` の列）。
pub fn statement_label(cmd: &Command) -> String {
    let policy = |t: &PolicyType| match t {
        PolicyType::Masking => "MASKING POLICY",
        PolicyType::RowAccess => "ROW ACCESS POLICY",
    };
    match cmd {
        Command::Sequence { mode, .. } => if mode.is_some() {
            "CREATE SEQUENCE"
        } else {
            "ALTER SEQUENCE"
        }
        .into(),
        Command::CreateFunction { .. } => "CREATE FUNCTION".into(),
        Command::Storage {
            object_type, mode, ..
        } => format!(
            "{} {}",
            if mode.is_some() { "CREATE" } else { "ALTER" },
            kind_keyword(*object_type)
        ),
        Command::StageFiles { action, .. } => format!("{action:?}").to_ascii_uppercase(),
        Command::UseRole { .. } => "USE ROLE".into(),
        Command::UseWarehouse { .. } => "USE WAREHOUSE".into(),
        Command::UseDatabase { .. } => "USE DATABASE".into(),
        Command::UseSchema { .. } => "USE SCHEMA".into(),
        Command::UseSecondaryRoles { .. } => "USE SECONDARY ROLES".into(),
        Command::AlterSession { .. } => "ALTER SESSION".into(),
        Command::AlterAccount { .. } => "ALTER ACCOUNT".into(),
        Command::AlterUser { .. } => "ALTER USER".into(),
        Command::ShowParameters { .. } => "SHOW PARAMETERS".into(),
        Command::CreateUserFromRegistration { .. } | Command::CreateUser { .. } => {
            "CREATE USER".into()
        }
        Command::Clone { object_type, .. } => {
            format!("CREATE {} CLONE", kind_keyword(*object_type))
        }
        Command::Undrop { object_type, .. } => format!("UNDROP {}", kind_keyword(*object_type)),
        Command::Swap { object_type, .. } | Command::Rename { object_type, .. } => {
            format!("ALTER {}", kind_keyword(*object_type))
        }
        Command::ShowRegistrations => "SHOW REGISTRATIONS".into(),
        Command::ReconcileOperation { .. } => "ALTER OPERATION".into(),
        Command::ShowLimits => "SHOW LIMITS".into(),
        Command::ShowOperations { .. } => "SHOW OPERATIONS".into(),
        Command::CreateRole { .. } => "CREATE ROLE".into(),
        Command::CreateWarehouse { .. } => "CREATE WAREHOUSE".into(),
        Command::CreateResourceMonitor { .. } => "CREATE RESOURCE MONITOR".into(),
        Command::AlterWarehouse { .. } => "ALTER WAREHOUSE".into(),
        Command::AlterContainer { object_type, .. } => {
            format!("ALTER {}", kind_keyword(*object_type))
        }
        Command::CreateDatabase { .. } => "CREATE DATABASE".into(),
        Command::CreateSchema { .. } => "CREATE SCHEMA".into(),
        Command::CreateTable { .. } | Command::CreateTableLike { .. } => "CREATE TABLE".into(),
        Command::CreateStream { .. } => "CREATE STREAM".into(),
        Command::WapWrite { .. } => "WRITE WAP".into(),
        Command::ShowWaps { .. } => "SHOW WAPS".into(),
        Command::WapAudit { .. } => "AUDIT WAP".into(),
        Command::WapPublish { .. } => "PUBLISH WAP".into(),
        Command::WapDiscard { .. } => "DISCARD WAP".into(),
        Command::CreateTask { .. } => "CREATE TASK".into(),
        Command::AlterTask { .. } => "ALTER TASK".into(),
        Command::ExecuteTask { .. } => "EXECUTE TASK".into(),
        Command::CreateAiModel { .. } => "CREATE AI MODEL".into(),
        Command::CreateMlModel { .. } => "CREATE ML MODEL".into(),
        Command::AlterMlModel { .. } => "ALTER ML MODEL".into(),
        Command::CreateStorageIntegration { .. } => "CREATE INTEGRATION".into(),
        Command::AlterStorageIntegration { .. } => "ALTER INTEGRATION".into(),
        Command::CreatePipe { .. } => "CREATE PIPE".into(),
        Command::AlterPipe { .. } => "ALTER PIPE".into(),
        Command::AlterColumns { .. } => "ALTER TABLE".into(),
        Command::AlterRelation { object_type, .. } => {
            format!("ALTER {}", kind_keyword(*object_type))
        }
        Command::CreateView { .. } => "CREATE VIEW".into(),
        Command::CreatePolicy { policy_type, .. } => format!("CREATE {}", policy(policy_type)),
        Command::CreateTag { .. } => "CREATE TAG".into(),
        Command::AlterTagMasking { .. } => "ALTER TAG".into(),
        Command::AlterPolicyBody { policy_type, .. }
        | Command::AlterPolicyComment { policy_type, .. } => {
            format!("ALTER {}", policy(policy_type))
        }
        Command::AlterColumnMasking { .. }
        | Command::AlterRowAccess { .. }
        | Command::SetTag { .. }
        | Command::UnsetTag { .. } => "ALTER TABLE".into(),
        Command::Drop { object_type, .. } => format!("DROP {}", kind_keyword(*object_type)),
        Command::GrantRole { .. } => "GRANT ROLE".into(),
        Command::RevokeRole { .. } => "REVOKE ROLE".into(),
        Command::Grant { .. } => "GRANT".into(),
        Command::Revoke { .. } => "REVOKE".into(),
        Command::GrantOwnership { .. } => "GRANT OWNERSHIP".into(),
        Command::ShowGrants { .. } => "SHOW GRANTS".into(),
        Command::Show { .. } => "SHOW".into(),
        Command::ShowPolicyReferences { .. } => "SHOW POLICY REFERENCES".into(),
        Command::Describe { .. } => "DESCRIBE".into(),
        Command::CopyInto { .. } => "COPY INTO".into(),
        Command::CopyExport { .. } => "COPY INTO".into(),
        Command::Truncate { .. } => "TRUNCATE".into(),
        Command::ClusterBy { .. } => "CLUSTER BY".into(),
        Command::DropClusteringKey { .. } => "DROP CLUSTERING KEY".into(),
        Command::Compact { .. } => "COMPACT".into(),
        Command::Begin => "BEGIN".into(),
        Command::Commit => "COMMIT".into(),
        Command::Rollback => "ROLLBACK".into(),
    }
}

fn kind_of(op: &Operation) -> String {
    op.statement
        .clone()
        .unwrap_or_else(|| op.kind.name().to_string())
}

/// `SHOW OPERATIONS [LIKE '...'] [ID = '...']`。`LIKE` は種類の列に当てる。
pub fn show_operations(
    catalog: &Catalog,
    p: &Principal,
    ledger: &Ledger,
    pattern: Option<&str>,
    id: Option<&str>,
    now: Timestamp,
) -> Result<ResultSet> {
    let rs = catalog.role_set(p)?;
    let monitor = catalog.has_account_privilege(&rs, Privilege::MonitorExecution);
    let me = p.user.map(principal_key);
    let visible = |op: &Operation| monitor || me.as_deref() == Some(op.principal.as_str());
    let mut ops: Vec<&Operation> = match id {
        Some(text) => {
            let not_found = || Error::new(ErrorCode::ObjectNotFound, "Operation does not exist.");
            let op = parse_operation_id(text)
                .and_then(|id| ledger.operation(id))
                .filter(|op| visible(op))
                .ok_or_else(not_found)?;
            vec![op]
        }
        None => {
            let window = ledger.config().list_days * 86_400_000;
            let millis = |t: Timestamp| t.0.div_euclid(1000);
            ledger
                .operations()
                .filter(|op| visible(op))
                .filter(|op| match op.decided_at {
                    None => true,
                    Some(d) => millis(now) - millis(d) < window,
                })
                .collect()
        }
    };
    if let Some(pattern) = pattern {
        ops.retain(|op| like(pattern, &kind_of(op)));
    }
    ops.sort_by_key(|op| (op.accepted_at, op.id.0));
    let mut r = ResultSet::new(&[
        ("id", ColumnType::Text),
        ("kind", ColumnType::Text),
        ("state", ColumnType::Text),
        ("accepted_on", ColumnType::Timestamp),
        ("updated_on", ColumnType::Timestamp),
        ("next_action", ColumnType::Text),
    ]);
    for op in ops {
        r.push(vec![
            Value::Text(format_operation_id(op.id)),
            Value::Text(kind_of(op)),
            Value::Text(op.state.name().to_string()),
            Value::Int(op.accepted_at.0),
            Value::Int(op.updated_at.0),
            Value::Text(op.state.next_action().to_string()),
        ]);
    }
    Ok(r)
}
