//! `contracts` の型とコアの型の対応。

use shirokuma_contracts::command::{Container, CreateMode, Grantee, Name, ObjectType, Privileges};
use shirokuma_core::catalog::{self, FutureScope, GranteeName, PrivilegeSet};
use shirokuma_core::error::{Error, ErrorCode, Result};
use shirokuma_core::ident::{Ident, ObjectName};
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::privilege::Privilege;

pub fn object_kind(t: ObjectType) -> ObjectKind {
    match t {
        ObjectType::User => ObjectKind::User,
        ObjectType::Role => ObjectKind::Role,
        ObjectType::Warehouse => ObjectKind::Warehouse,
        ObjectType::ResourceMonitor => ObjectKind::ResourceMonitor,
        ObjectType::Database => ObjectKind::Database,
        ObjectType::Schema => ObjectKind::Schema,
        ObjectType::Table => ObjectKind::Table,
        ObjectType::View => ObjectKind::View,
        ObjectType::Stage => ObjectKind::Stage,
        ObjectType::FileFormat => ObjectKind::FileFormat,
        ObjectType::Sequence => ObjectKind::Sequence,
        ObjectType::Function => ObjectKind::Function,
        ObjectType::MaskingPolicy => ObjectKind::MaskingPolicy,
        ObjectType::RowAccessPolicy => ObjectKind::RowAccessPolicy,
        ObjectType::Tag => ObjectKind::Tag,
        ObjectType::Stream => ObjectKind::Stream,
        ObjectType::Task => ObjectKind::Task,
        ObjectType::StorageIntegration => ObjectKind::StorageIntegration,
        ObjectType::Pipe => ObjectKind::Pipe,
        ObjectType::AiModel => ObjectKind::AiModel,
        ObjectType::MlModel => ObjectKind::MlModel,
    }
}

/// 正規化済みの識別子をコアの型にする。
pub fn ident(s: &str) -> Result<Ident> {
    Ident::quoted(s, false)
}

pub fn object_name(n: &Name) -> Result<ObjectName> {
    ObjectName::new(n.0.iter().map(|p| ident(p)).collect::<Result<Vec<_>>>()?)
}

pub fn create_mode(m: CreateMode) -> catalog::CreateMode {
    match m {
        CreateMode::Create => catalog::CreateMode::Create,
        CreateMode::OrReplace => catalog::CreateMode::OrReplace,
        CreateMode::IfNotExists => catalog::CreateMode::IfNotExists,
    }
}

pub fn grantee(g: &Grantee) -> Result<GranteeName> {
    Ok(match g {
        Grantee::Role(r) => GranteeName::Role(ident(r)?),
        Grantee::User(u) => GranteeName::User(ident(u)?),
    })
}

pub fn privileges(p: &Privileges) -> Result<PrivilegeSet> {
    Ok(match p {
        Privileges::All => PrivilegeSet::All,
        Privileges::List(list) => PrivilegeSet::List(
            list.iter()
                .map(|name| {
                    Privilege::from_name(name).ok_or_else(|| {
                        Error::new(
                            ErrorCode::InvalidPrivilege,
                            format!("Unknown privilege {name}."),
                        )
                    })
                })
                .collect::<Result<Vec<_>>>()?,
        ),
    })
}

pub fn future_scope(c: &Container) -> Result<FutureScope> {
    Ok(match c {
        Container::Database(n) => FutureScope::Database(object_name(n)?),
        Container::Schema(n) => FutureScope::Schema(object_name(n)?),
    })
}
