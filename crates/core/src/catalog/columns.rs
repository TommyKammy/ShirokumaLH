//! テーブルの列の構造の変更（`ALTER TABLE ... ADD | DROP | RENAME COLUMN`、型の拡大、`SET NOT NULL`・`DROP NOT NULL`）。
//!
//! Icebergのメタデータのコミットが要るので、`CREATE TABLE` と同じく「認可して意図を残す」と「公開する」を分ける
//! （仕様書 §4.3の13）。準備では認可と名前を確かめて意図を残し、呼び出し側がIcebergにコミットした後で公開する。
//! 公開では認可とテーブルの版を確かめ直し、変わっていれば公開しない。
//!
//! カタログはテーブルごとに公開済みのIcebergのschema IDを持つ（仕様書 §3.6.5の公開済みの版の組のうちschema ID）。
//! エンジンはこのschema IDで読むので、公開できなかったIceberg側の変更は見えない。そのテーブルの次の列の変更は、
//! Iceberg側の現在のschema IDが公開済みと違うので `CATALOG_VERSION_CHANGED` になる（照合は1A-04）。

use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::{Catalog, Column, Detail, NameContext, Principal};
use crate::error::{Error, ErrorCode, Result};
use crate::id::{ObjectId, OperationId, Timestamp};
use crate::ident::{Ident, ObjectName};
use crate::kind::ObjectKind;
use crate::privilege::Privilege;

/// 宣言したキーの情報（§9.6）。行の検査やクエリの最適化には使わない。
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum KeyKind {
    Primary,
    Unique,
    /// 参照先は宣言した名前と列順を保持する。参照列を省略した場合は空。
    Foreign {
        table: ObjectName,
        columns: Vec<Ident>,
    },
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct KeyDefinition {
    pub name: Option<Ident>,
    pub kind: KeyKind,
}

/// 変更元の表内では列名でなく、宣言順のfield IDで追跡する。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct TableKey {
    pub definition: KeyDefinition,
    pub fields: Vec<u32>,
}

fn validate_definitions<'a>(keys: impl Iterator<Item = (&'a KeyDefinition, usize)>) -> Result<()> {
    let mut primary = false;
    let mut names = BTreeSet::new();
    for (key, count) in keys {
        if let Some(name) = &key.name
            && !names.insert(name)
        {
            return Err(Error::new(
                ErrorCode::ObjectAlreadyExists,
                format!("Duplicate constraint name '{}'.", name.to_sql()),
            ));
        }
        match &key.kind {
            KeyKind::Primary if primary => {
                return Err(Error::new(
                    ErrorCode::InvalidParameterValue,
                    "A table can only have one primary key.",
                ));
            }
            KeyKind::Primary => primary = true,
            KeyKind::Foreign { columns, .. }
                if !columns.is_empty()
                    && (columns.len() != count
                        || columns.iter().collect::<BTreeSet<_>>().len() != count) =>
            {
                return Err(Error::new(
                    ErrorCode::InvalidParameterValue,
                    "A foreign key needs one distinct referenced column per local column.",
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn validate_keys(columns: &[Column], keys: &[TableKey]) -> Result<()> {
    for key in keys {
        let mut seen = BTreeSet::new();
        if key.fields.is_empty()
            || key.fields.iter().any(|field| {
                !seen.insert(field) || !columns.iter().any(|column| column.field_id == *field)
            })
        {
            return Err(Error::new(
                ErrorCode::InvalidParameterValue,
                "A key must refer to distinct columns of this table.",
            ));
        }
    }
    validate_definitions(keys.iter().map(|key| (&key.definition, key.fields.len())))
}

/// 列の構造の変更。型の拡大が許されるかは呼び出し側（crates/sql）が確かめる。
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ColumnChange {
    /// 追加する列はNULLを許す（既存の行に値がないため）。
    Add {
        name: Ident,
        logical_type: String,
        comment: Option<String>,
        keys: Vec<KeyDefinition>,
    },
    Drop(Vec<Ident>),
    Rename {
        from: Ident,
        to: Ident,
    },
    SetType {
        column: Ident,
        logical_type: String,
    },
    DropNotNull(Ident),
    SetNotNull(Ident),
}

/// 準備した列の変更。呼び出し側はIcebergにコミットしてから [`Catalog::publish_column_change`] を呼ぶ。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PreparedColumnChange {
    pub table: ObjectId,
    /// Iceberg側に期待する現在のschema ID（公開済みのもの。記録がない古いテーブルでは `None`）。
    pub expected_schema: Option<i32>,
    pub change: ColumnChange,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct PendingColumnChange {
    locked: bool,
    principal: Principal,
    table: ObjectId,
    version: u64,
    change: ColumnChange,
}

fn column_error(code: ErrorCode, message: String) -> Error {
    Error::new(code, message)
}

impl Catalog {
    /// 公開済みのIcebergのschema ID（記録がなければ `None`）。
    pub fn published_schema(&self, table: ObjectId) -> Option<i32> {
        self.published_schemas.get(&table).copied()
    }

    /// Include the last definition in force at the retention boundary. A clone
    /// starts with its selected schema, even when its data snapshot is older.
    pub fn schema_timeline(&self, table: ObjectId, earliest_ms: i64) -> Vec<(i64, i32)> {
        if let Some(changes) = self.schema_timeline.get(&table) {
            let start = changes
                .partition_point(|(ms, _)| *ms <= earliest_ms)
                .saturating_sub(1);
            return changes[start..].to_vec();
        }
        match (self.objects.get(&table), self.published_schema(table)) {
            (Some(t), Some(id)) => vec![(t.created_at.0.div_euclid(1000), id)],
            _ => Vec::new(),
        }
    }

    /// テーブルの作成を公開した後で、Iceberg側のschema IDを記録する。
    pub fn record_published_schema(&mut self, table: ObjectId, schema_id: i32) -> Result<()> {
        self.transact(|c| {
            if !c
                .objects
                .get(&table)
                .is_some_and(|o| o.kind == ObjectKind::Table)
            {
                return Err(Error::internal("not a table"));
            }
            c.published_schemas.insert(table, schema_id);
            Ok(())
        })
    }

    /// 列の変更を準備する（認可と名前を確かめて意図を残す）。`OWNERSHIP` が要る。
    pub fn prepare_column_change(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        op: OperationId,
        name: &ObjectName,
        change: ColumnChange,
    ) -> Result<PreparedColumnChange> {
        self.transact(|c| {
            if c.pending_ops.contains_key(&op) || c.pending_columns.contains_key(&op) {
                return Err(Error::new(
                    ErrorCode::OperationIdConflict,
                    "The operation ID is already in use.",
                ));
            }
            let rs = c.role_set(p)?;
            let table = c.resolve_visible(rs.all(), ObjectKind::Table, ctx, name)?;
            c.check_privilege_with(&rs, table, Privilege::Ownership)?;
            c.check_column_change(table, &change)?;
            c.pending_columns.insert(
                op,
                PendingColumnChange {
                    locked: false,
                    principal: p.clone(),
                    table,
                    version: c.objects[&table].version,
                    change: change.clone(),
                },
            );
            Ok(PreparedColumnChange {
                table,
                expected_schema: c.published_schema(table),
                change,
            })
        })
    }

    fn check_column_change(&self, table: ObjectId, change: &ColumnChange) -> Result<()> {
        let columns = self.objects[&table].detail.columns().unwrap_or(&[]);
        let find = |n: &Ident| {
            columns.iter().find(|c| &c.name == n).ok_or_else(|| {
                column_error(
                    ErrorCode::ObjectNotFound,
                    format!("Column '{}' does not exist.", n.to_sql()),
                )
            })
        };
        let absent = |n: &Ident| {
            if columns.iter().any(|c| &c.name == n) {
                Err(column_error(
                    ErrorCode::ObjectAlreadyExists,
                    format!("Column '{}' already exists.", n.to_sql()),
                ))
            } else {
                Ok(())
            }
        };
        match change {
            ColumnChange::Add {
                name, keys: added, ..
            } => {
                absent(name)?;
                let Detail::Table { keys, .. } = &self.objects[&table].detail else {
                    return Err(Error::internal("not a table"));
                };
                validate_definitions(
                    keys.iter()
                        .map(|k| (&k.definition, k.fields.len()))
                        .chain(added.iter().map(|k| (k, 1))),
                )
            }
            ColumnChange::Drop(names) => {
                let mut seen = BTreeSet::new();
                for n in names {
                    let col = find(n)?;
                    if !seen.insert(col.field_id) {
                        return Err(column_error(
                            ErrorCode::SyntaxError,
                            format!("Column '{}' is listed twice.", n.to_sql()),
                        ));
                    }
                    // ポリシーの引数に使っている列は落とせない（先に割り当てを外す）。
                    if let Some(a) = self
                        .assignments_on(table)
                        .find(|a| a.columns.contains(&col.field_id))
                    {
                        return Err(column_error(
                            ErrorCode::InvalidState,
                            format!(
                                "Column '{}' is used by policy {}.",
                                n.to_sql(),
                                self.qualified_name(a.policy)
                            ),
                        ));
                    }
                }
                if seen.len() >= columns.len() {
                    return Err(column_error(
                        ErrorCode::InvalidState,
                        "A table must keep at least one column.".into(),
                    ));
                }
                Ok(())
            }
            ColumnChange::Rename { from, to } => {
                find(from)?;
                absent(to)
            }
            ColumnChange::SetType { column, .. }
            | ColumnChange::DropNotNull(column)
            | ColumnChange::SetNotNull(column) => find(column).map(|_| ()),
        }
    }

    /// Lock from the durable dispatch boundary until publication or a proven rejection.
    pub fn lock_column_send(&mut self, op: OperationId) -> Result<()> {
        self.pending_columns
            .get_mut(&op)
            .ok_or_else(|| Error::internal("Missing column intent"))?
            .locked = true;
        Ok(())
    }

    pub(crate) fn check_column_lock(&self, table: ObjectId) -> Result<()> {
        if self
            .pending_columns
            .values()
            .any(|p| p.locked && p.table == table)
        {
            return Err(Error::new(
                ErrorCode::OperationOutcomeUnknown,
                "A column change is awaiting publication.",
            ));
        }
        Ok(())
    }

    pub(crate) fn check_column_changes(&self, next: &Self) -> Result<()> {
        for (op, p) in &self.pending_columns {
            // Publishing the intent removes it in this same transaction.
            if p.locked
                && next.pending_columns.contains_key(op)
                && (self.objects.get(&p.table) != next.objects.get(&p.table)
                    || !self
                        .assignments_on(p.table)
                        .eq(next.assignments_on(p.table)))
            {
                self.check_column_lock(p.table)?;
            }
        }
        Ok(())
    }

    /// Revalidate the original principal and object version before dispatch.
    pub fn validate_column_send(&self, op: OperationId) -> Result<()> {
        let pending = self
            .pending_columns
            .get(&op)
            .ok_or_else(|| Error::internal("Missing column intent"))?;
        if !self
            .objects
            .get(&pending.table)
            .is_some_and(|t| t.is_active() && t.version == pending.version)
        {
            return Err(Error::new(
                ErrorCode::CatalogVersionChanged,
                "Column target changed",
            ));
        }
        let rs = self.role_set(&pending.principal)?;
        self.check_privilege_with(&rs, pending.table, Privilege::Ownership)
    }

    /// Icebergにコミットした後で公開する。認可とテーブルの版を確かめ直し、変わっていれば公開しない
    /// （エラーを返し、意図は残す。呼び出し側は [`Catalog::abandon_column_change`] で捨てる）。
    /// `added_field` は追加した列にIcebergが付けたfield ID。
    pub fn publish_column_change(
        &mut self,
        op: OperationId,
        schema_id: i32,
        added_field: Option<u32>,
        now: Timestamp,
    ) -> Result<()> {
        self.transact(|c| {
            let pending = c.pending_columns.remove(&op).ok_or_else(|| {
                Error::new(ErrorCode::ObjectNotFound, "Operation does not exist.")
            })?;
            let table = pending.table;
            let changed = || {
                Error::new(
                    ErrorCode::CatalogVersionChanged,
                    "The table changed while its columns were being altered.",
                )
            };
            let current = c.objects.get(&table).ok_or_else(changed)?;
            if !current.is_active() || current.version != pending.version {
                return Err(changed());
            }
            let rs = c.role_set(&pending.principal)?;
            if !c.is_visible(rs.all(), table) {
                return Err(Error::not_found(&c.qualified_name(table)));
            }
            c.check_privilege_with(&rs, table, Privilege::Ownership)?;
            let base = c.published_schema(table).unwrap_or(0);
            c.schema_history
                .insert((table, base), current.detail.clone());
            let created = current.created_at.0.div_euclid(1000);
            let timeline = c
                .schema_timeline
                .entry(table)
                .or_insert_with(|| vec![(created, base)]);
            let ms = now.0.div_euclid(1000).max(timeline.last().unwrap().0);
            timeline.push((ms, schema_id));
            let Detail::Table { columns, keys } = &mut c.object_mut(table)?.detail else {
                return Err(Error::internal("not a table"));
            };
            let before: BTreeSet<u32> = columns.iter().map(|col| col.field_id).collect();
            apply(columns, keys, pending.change, added_field)?;
            let after: BTreeSet<u32> = columns.iter().map(|col| col.field_id).collect();
            c.tag_assignments.retain(|(_, target, column), _| {
                *target != table
                    || column.is_none_or(|field| !before.contains(&field) || after.contains(&field))
            });
            c.validate_tag_masks(table)?;
            c.published_schemas.insert(table, schema_id);
            c.bump_object_version(table);
            Ok(())
        })
    }

    /// 準備した列の変更を捨てる（Iceberg側にコミットしていても、公開しない）。
    ///
    /// `baseline` は変更を当てる前のIceberg側のschema ID（コミットしたときだけ分かる）。公開済みの
    /// schema IDを持たないテーブル（schema IDを記録する前に作ったもの）では、これを公開済みとして
    /// 記録する。記録しないと読み取りがIceberg側の現在のschemaを使い、捨てた変更が見えてしまう。
    pub fn abandon_column_change(&mut self, op: OperationId, baseline: Option<i32>) -> Result<()> {
        self.transact(|c| {
            let pending = c.pending_columns.remove(&op).ok_or_else(|| {
                Error::new(ErrorCode::ObjectNotFound, "Operation does not exist.")
            })?;
            if let Some(b) = baseline
                && c.objects.contains_key(&pending.table)
            {
                c.published_schemas.entry(pending.table).or_insert(b);
            }
            Ok(())
        })
    }
}

fn apply(
    columns: &mut Vec<Column>,
    keys: &mut Vec<TableKey>,
    change: ColumnChange,
    added_field: Option<u32>,
) -> Result<()> {
    let find = |columns: &mut Vec<Column>, n: &Ident| -> Result<usize> {
        columns
            .iter()
            .position(|c| &c.name == n)
            .ok_or_else(|| Error::internal("column disappeared"))
    };
    match change {
        ColumnChange::Add {
            name,
            logical_type,
            comment,
            keys: added,
        } => {
            let field_id =
                added_field.ok_or_else(|| Error::internal("the added column has no field ID"))?;
            keys.extend(added.into_iter().map(|definition| TableKey {
                definition,
                fields: vec![field_id],
            }));
            columns.push(Column {
                field_id,
                name,
                logical_type,
                nullable: true,
                comment,
            });
        }
        ColumnChange::Drop(names) => {
            columns.retain(|c| !names.contains(&c.name));
            // 複合キーは一部を残さず、同名の列を作り直しても引き継がない。
            keys.retain(|k| {
                k.fields
                    .iter()
                    .all(|f| columns.iter().any(|c| c.field_id == *f))
            });
        }
        ColumnChange::Rename { from, to } => {
            let i = find(columns, &from)?;
            columns[i].name = to;
        }
        ColumnChange::SetType {
            column,
            logical_type,
        } => {
            let i = find(columns, &column)?;
            columns[i].logical_type = logical_type;
        }
        ColumnChange::SetNotNull(column) => {
            let i = find(columns, &column)?;
            columns[i].nullable = false;
        }
        ColumnChange::DropNotNull(column) => {
            let i = find(columns, &column)?;
            columns[i].nullable = true;
        }
    }
    Ok(())
}
