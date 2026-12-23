//! WAP 文の認可と束縛の補助（仕様書 §9.13.4）。
//!
//! 状態の遷移はコアのカタログが持ち、ここでは各文で現在のテーブル OWNERSHIP・
//! 親の利用権限・Warehouse の USAGE を確認し、WRITE の内側の INSERT ... VALUES を
//! 通常の DML と同じ形に束縛する。

use shirokuma_contracts::command::Name;
use shirokuma_contracts::scope::WarehouseRequest;
use shirokuma_core::catalog::{Catalog, Principal};
use shirokuma_core::error::{Error, ErrorCode, Result};
use shirokuma_core::id::{ObjectId, OperationId};
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::privilege::Privilege;
use shirokuma_core::session::Session;

use crate::bind::{Bound, bind_with_history_stage};
use crate::query;

/// 現在のロールで見えるテーブルを解決し、OWNERSHIP と Warehouse の USAGE を確かめる。
pub fn authorize_table(
    catalog: &Catalog,
    session: &Session,
    table: &Name,
) -> Result<(ObjectId, Principal)> {
    let principal = catalog.principal(session);
    let roles = catalog.role_set(&principal)?;
    crate::bind::check_warehouse(catalog, session, &roles)?;
    let ctx = session.name_context();
    let name = crate::names::object_name(table)?;
    let id = catalog.resolve(&principal, ObjectKind::Table, ctx, &name)?;
    catalog.check_privilege(&principal, id, Privilege::Ownership)?;
    Ok((id, principal))
}

/// 行アクセス・マスキングが掛かった表は WRITE/AUDIT/PUBLISH の対象外（初版）。
pub fn check_supported_table(catalog: &Catalog, table: ObjectId) -> Result<()> {
    if catalog.table_has_access_policies(table) {
        return Err(Error::new(
            ErrorCode::FeatureNotSupported,
            "WAP operations are not supported on a table with row access or masking policies.",
        ));
    }
    Ok(())
}

/// WRITE の内側の INSERT ... VALUES を、通常の DML と同じ束縛にする。
pub fn bind_insert(
    catalog: &Catalog,
    session: &Session,
    operation: OperationId,
    insert_sql: &str,
) -> Result<WarehouseRequest> {
    let stmt = query::parse_statement(insert_sql)?;
    if !is_insert_values(&stmt) {
        return Err(Error::new(
            ErrorCode::FeatureNotSupported,
            "WRITE WAP supports only INSERT INTO ... VALUES (...).",
        ));
    }
    let statement = crate::analyze::Statement::Query(Box::new(stmt));
    let history = |_, _| {
        Err(Error::new(
            ErrorCode::FeatureNotSupported,
            "Time Travel is not supported in WRITE WAP.",
        ))
    };
    let bound = bind_with_history_stage(
        catalog,
        session,
        &statement,
        Some(crate::operations::format_operation_id(operation)),
        &|_| Ok(()),
        &history,
        None,
        None,
    )?;
    match bound {
        Bound::Request(req) => Ok(req),
        Bound::Done(_) => Err(Error::internal("WRITE WAP produced no warehouse request")),
    }
}

pub fn is_insert_values(stmt: &sqlparser::ast::Statement) -> bool {
    matches!(
        stmt,
        sqlparser::ast::Statement::Insert(insert)
            if insert.into
                && !insert.overwrite
                && !insert.replace_into
                && insert.on.is_none()
                && insert.multi_table_insert_type.is_none()
                && insert.source.as_ref().is_some_and(|q| {
                    matches!(q.body.as_ref(), sqlparser::ast::SetExpr::Values(_))
                })
    )
}
