//! 制御プレーンから渡された結果を、応答とシステムビューのどちらでも同じ型で読む。
use std::sync::Arc;

use crate::error::ErrorCode;
use crate::policy::{ResolvedPolicies, ResolvedTable};
use crate::{EngineError, StatementResult};
use datafusion::arrow::array::{
    ArrayRef, BooleanBuilder, Int64Builder, RecordBatch, StringBuilder, TimestampMicrosecondBuilder,
};
use datafusion::arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use datafusion::datasource::MemTable;
use shirokuma_contracts::result::{ColumnType, ResultSet, Value};

pub(crate) fn resolve(name: String, rows: &ResultSet) -> Result<ResolvedTable, EngineError> {
    let data = to_statement_result(rows)?;
    Ok(ResolvedTable {
        name,
        provider: Arc::new(MemTable::try_new(data.schema, vec![data.batches])?),
        policies: ResolvedPolicies::none(),
        origin: crate::policy::Origin::Internal,
    })
}

/// 制御プレーンの結果セットをArrowにする。
pub fn to_statement_result(rows: &ResultSet) -> Result<StatementResult, EngineError> {
    if rows.rows.iter().any(|row| row.len() != rows.columns.len()) {
        return Err(EngineError::internal(
            "Metadata row length does not match its columns",
        ));
    }
    let fields: Vec<Field> = rows
        .columns
        .iter()
        .map(|c| {
            let ty = match c.column_type {
                ColumnType::Text => DataType::Utf8,
                ColumnType::Int => DataType::Int64,
                ColumnType::Bool => DataType::Boolean,
                ColumnType::Timestamp => {
                    DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into()))
                }
            };
            Field::new(&c.name, ty, true)
        })
        .collect();
    let schema = Arc::new(Schema::new(fields));
    let mut arrays: Vec<ArrayRef> = Vec::with_capacity(rows.columns.len());
    for (i, c) in rows.columns.iter().enumerate() {
        let values = rows.rows.iter().map(|r| &r[i]);
        let mismatch = || {
            EngineError::new(
                ErrorCode::InternalError,
                format!("column {} has a value of another type", c.name),
            )
        };
        let array: ArrayRef = match c.column_type {
            ColumnType::Text => {
                let mut b = StringBuilder::new();
                for v in values {
                    match v {
                        Value::Text(s) => b.append_value(s),
                        Value::Null => b.append_null(),
                        _ => return Err(mismatch()),
                    }
                }
                Arc::new(b.finish())
            }
            ColumnType::Int => {
                let mut b = Int64Builder::new();
                for v in values {
                    match v {
                        Value::Int(n) => b.append_value(*n),
                        // The control plane encodes integers outside JS's exact range as decimal.
                        Value::Text(s) => b.append_value(s.parse::<i64>().map_err(|_| mismatch())?),
                        Value::Null => b.append_null(),
                        _ => return Err(mismatch()),
                    }
                }
                Arc::new(b.finish())
            }
            ColumnType::Bool => {
                let mut b = BooleanBuilder::new();
                for v in values {
                    match v {
                        Value::Bool(x) => b.append_value(*x),
                        Value::Null => b.append_null(),
                        _ => return Err(mismatch()),
                    }
                }
                Arc::new(b.finish())
            }
            ColumnType::Timestamp => {
                let mut b = TimestampMicrosecondBuilder::new().with_timezone("UTC");
                for v in values {
                    match v {
                        Value::Int(n) => b.append_value(*n),
                        Value::Null => b.append_null(),
                        _ => return Err(mismatch()),
                    }
                }
                Arc::new(b.finish())
            }
        };
        arrays.push(array);
    }
    let batch = RecordBatch::try_new(Arc::clone(&schema), arrays)?;
    Ok(StatementResult {
        schema,
        batches: vec![batch],
        pinned: Vec::new(),
        mapping_pins: Vec::new(),
        committed_snapshot: None,
        access: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{Scope, build_session};
    use datafusion::arrow::array::AsArray;

    #[tokio::test]
    async fn metadata_is_typed_even_with_empty_tables_and_sql_like_names() {
        let mut tables = ResultSet::new(&[
            ("TABLE_NAME", ColumnType::Text),
            ("CREATED", ColumnType::Timestamp),
        ]);
        let views = resolve("D.INFORMATION_SCHEMA.VIEWS".into(), &tables).unwrap();
        let unusual = "品名 '); SELECT 42; --\\";
        tables.push(vec![unusual.into(), Value::Int(1_800_000_000_000_000)]);
        let scope = Scope {
            tables: vec![
                views,
                resolve("D.INFORMATION_SCHEMA.TABLES".into(), &tables).unwrap(),
            ],
            views: vec![],
        };
        let ctx = build_session(Default::default(), scope).await.unwrap();
        let batches = ctx
            .sql(
                r#"SELECT T."TABLE_NAME" FROM "D"."INFORMATION_SCHEMA"."TABLES" T
            LEFT JOIN "D"."INFORMATION_SCHEMA"."VIEWS" V ON T."TABLE_NAME" = V."TABLE_NAME"
            WHERE T."CREATED" IS NOT NULL AND V."TABLE_NAME" IS NULL"#,
            )
            .await
            .unwrap()
            .collect()
            .await
            .unwrap();
        assert_eq!(batches.iter().map(RecordBatch::num_rows).sum::<usize>(), 1);
        assert_eq!(batches[0].column(0).as_string::<i32>().value(0), unusual);
        tables.rows[0].pop();
        assert!(to_statement_result(&tables).is_err());
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SavedInput {
    Arrow { pages: Vec<String> },
    Show { proof: String },
    Profile { raw: String, id: String },
}

pub(crate) fn resolve_saved(
    name: String,
    rows: &ResultSet,
    data: &SavedInput,
) -> Result<ResolvedTable, EngineError> {
    use base64::Engine as _;
    use datafusion::arrow::ipc::reader::StreamReader;
    let missing = || EngineError::new(ErrorCode::ObjectNotFound, "Query result not found.");
    match data {
        SavedInput::Profile { raw, id } => resolve(
            name,
            &crate::visibility::operator_stats(raw, rows, id).ok_or_else(missing)?,
        ),
        SavedInput::Show { proof } => {
            let mut values: Vec<serde_json::Value> =
                serde_json::from_str(proof).map_err(|_| missing())?;
            let rows =
                serde_json::from_value(values.pop().ok_or_else(missing)?).map_err(|_| missing())?;
            resolve(name, &rows)
        }
        SavedInput::Arrow { pages } => {
            let mut schema = None;
            let mut batches = Vec::new();
            for page in pages {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(page)
                    .map_err(|_| missing())?;
                let stream = StreamReader::try_new(std::io::Cursor::new(bytes), None)?;
                if schema.as_ref().is_some_and(|s| s != &stream.schema()) {
                    return Err(missing());
                }
                schema = Some(stream.schema());
                for batch in stream {
                    batches.push(batch?)
                }
            }
            Ok(ResolvedTable {
                name,
                provider: Arc::new(MemTable::try_new(
                    schema.ok_or_else(missing)?,
                    vec![batches],
                )?),
                policies: ResolvedPolicies::none(),
                origin: crate::policy::Origin::Internal,
            })
        }
    }
}
