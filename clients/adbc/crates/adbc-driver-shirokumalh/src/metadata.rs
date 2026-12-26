// Copyright 2026 ShirokumaLH contributors
// Licensed under the Apache License, Version 2.0

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use adbc_core::error::Result;
use adbc_core::options::{InfoCode, ObjectDepth};
use adbc_core::schemas::{
    GET_INFO_SCHEMA, GET_OBJECTS_SCHEMA, GET_STATISTIC_NAMES_SCHEMA, GET_STATISTICS_SCHEMA,
    GET_TABLE_TYPES_SCHEMA,
};
use arrow_array::{
    ArrayRef, BooleanArray, Int16Array, Int32Array, Int64Array, ListArray, RecordBatch,
    RecordBatchReader, StringArray, StructArray, UInt32Array, UnionArray, new_empty_array,
    new_null_array,
};
use arrow_buffer::{OffsetBuffer, ScalarBuffer};
use arrow_schema::{DataType, Field, FieldRef, Fields, Schema, SchemaRef};

use crate::control::{TableData, string_values};
use crate::error::{invalid_data, invalid_state};
use crate::http::HttpClient;
use crate::reader::LocalReader;

fn execute_control(client: &HttpClient, sql: &str) -> Result<TableData> {
    let reply = client.post_sql(sql, None)?;
    Ok(reply.table)
}

fn string_column(table: &TableData, name: &str) -> Result<Vec<Option<String>>> {
    if table
        .schema
        .fields()
        .iter()
        .all(|field| field.name() != name)
    {
        return Err(invalid_data(format!(
            "metadata result is missing column '{name}'"
        )));
    }
    string_values(table, name)
}

fn required_strings(table: &TableData, name: &str) -> Result<Vec<String>> {
    string_column(table, name)?
        .into_iter()
        .map(|value| {
            value.ok_or_else(|| invalid_data(format!("metadata column '{name}' contains NULL")))
        })
        .collect()
}

fn reader(
    schema: SchemaRef,
    batches: Vec<RecordBatch>,
) -> Result<Box<dyn RecordBatchReader + Send + 'static>> {
    Ok(Box::new(LocalReader::new(schema, batches)))
}

fn one_batch(
    schema: SchemaRef,
    arrays: Vec<ArrayRef>,
) -> Result<Box<dyn RecordBatchReader + Send + 'static>> {
    if schema.fields().is_empty() {
        return reader(schema, Vec::new());
    }
    let batch = RecordBatch::try_new(Arc::clone(&schema), arrays)
        .map_err(|e| invalid_data(format!("cannot build metadata result: {e}")))?;
    reader(schema, vec![batch])
}

/// ADBC `get_info`. Reports static driver and vendor information.
pub fn get_info(
    codes: Option<HashSet<InfoCode>>,
) -> Result<Box<dyn RecordBatchReader + Send + 'static>> {
    const VERSION: &str = env!("CARGO_PKG_VERSION");
    const ARROW_VERSION: &str = "60.0.0";
    let wanted = |code: InfoCode| match &codes {
        None => true,
        Some(set) => set.contains(&code),
    };
    enum Val {
        Str(&'static str),
        Bool(bool),
        Int(i64),
    }
    let mut rows: Vec<(InfoCode, u32, Val)> = Vec::new();
    let mut add = |code: InfoCode, value: Val| {
        if wanted(code) {
            let raw = u32::from(&code);
            rows.push((code, raw, value));
        }
    };
    add(InfoCode::VendorName, Val::Str("ShirokumaLH"));
    add(InfoCode::VendorVersion, Val::Str(VERSION));
    add(InfoCode::VendorArrowVersion, Val::Str(ARROW_VERSION));
    add(InfoCode::VendorSql, Val::Bool(true));
    add(InfoCode::VendorSubstrait, Val::Bool(false));
    add(InfoCode::DriverName, Val::Str("ShirokumaLH ADBC"));
    add(InfoCode::DriverVersion, Val::Str(VERSION));
    add(InfoCode::DriverArrowVersion, Val::Str(ARROW_VERSION));
    add(InfoCode::DriverAdbcVersion, Val::Int(1_001_000));

    let info_schema = GET_INFO_SCHEMA
        .field_with_name("info_value")
        .map_err(|e| invalid_data(e.to_string()))?
        .data_type()
        .clone();
    let DataType::Union(union_fields, _) = info_schema else {
        return Err(invalid_data("ADBC info schema is not a union"));
    };
    let type_id_for = |name: &str| -> Result<i8> {
        union_fields
            .iter()
            .find(|(_, field)| field.name() == name)
            .map(|(id, _)| id)
            .ok_or_else(|| invalid_data(format!("ADBC info schema has no field '{name}'")))
    };
    let string_id = type_id_for("string_value")?;
    let bool_id = type_id_for("bool_value")?;
    let int64_id = type_id_for("int64_value")?;

    let mut type_ids = Vec::with_capacity(rows.len());
    let mut offsets = Vec::with_capacity(rows.len());
    let mut strings: Vec<Option<String>> = Vec::new();
    let mut bools: Vec<Option<bool>> = Vec::new();
    let mut ints: Vec<Option<i64>> = Vec::new();
    let mut info_codes = Vec::with_capacity(rows.len());
    for (_, raw, value) in rows {
        info_codes.push(raw);
        match value {
            Val::Str(text) => {
                type_ids.push(string_id);
                offsets.push(strings.len() as i32);
                strings.push(Some(text.to_owned()));
            }
            Val::Bool(value) => {
                type_ids.push(bool_id);
                offsets.push(bools.len() as i32);
                bools.push(Some(value));
            }
            Val::Int(value) => {
                type_ids.push(int64_id);
                offsets.push(ints.len() as i32);
                ints.push(Some(value));
            }
        }
    }
    let mut children: Vec<ArrayRef> = Vec::new();
    let mut ids_fields = Vec::new();
    for (id, field) in union_fields.iter() {
        ids_fields.push((id, Arc::clone(field)));
    }
    let string_array: ArrayRef = Arc::new(StringArray::from(strings));
    let bool_array: ArrayRef = Arc::new(BooleanArray::from(bools));
    let int_array: ArrayRef = Arc::new(Int64Array::from(ints));
    for (id, field) in &ids_fields {
        let array: ArrayRef = if *id == string_id {
            Arc::clone(&string_array)
        } else if *id == bool_id {
            Arc::clone(&bool_array)
        } else if *id == int64_id {
            Arc::clone(&int_array)
        } else {
            new_empty_array(field.data_type())
        };
        children.push(array);
    }
    let value_union = UnionArray::try_new(
        union_fields,
        ScalarBuffer::from(type_ids),
        Some(ScalarBuffer::from(offsets)),
        children,
    )
    .map_err(|e| invalid_data(format!("cannot build ADBC info union: {e}")))?;
    one_batch(
        Arc::clone(&GET_INFO_SCHEMA),
        vec![
            Arc::new(UInt32Array::from(info_codes)) as ArrayRef,
            Arc::new(value_union) as ArrayRef,
        ],
    )
}

pub fn get_table_types() -> Result<Box<dyn RecordBatchReader + Send + 'static>> {
    one_batch(
        Arc::clone(&GET_TABLE_TYPES_SCHEMA),
        vec![Arc::new(StringArray::from(vec!["TABLE", "VIEW"])) as ArrayRef],
    )
}

pub fn get_statistic_names() -> Result<Box<dyn RecordBatchReader + Send + 'static>> {
    reader(Arc::clone(&GET_STATISTIC_NAMES_SCHEMA), Vec::new())
}

pub fn get_statistics_empty() -> Result<Box<dyn RecordBatchReader + Send + 'static>> {
    reader(Arc::clone(&GET_STATISTICS_SCHEMA), Vec::new())
}

/// Case-insensitive SQL LIKE matching used by ADBC catalog filters.
pub fn like_match(pattern: &str, text: &str) -> bool {
    enum Token {
        Any,
        One,
        Literal(char),
    }
    let mut tokens = Vec::new();
    let mut chars = pattern
        .to_uppercase()
        .chars()
        .collect::<Vec<_>>()
        .into_iter();
    while let Some(c) = chars.next() {
        tokens.push(match c {
            '%' => Token::Any,
            '_' => Token::One,
            '\\' => match chars.next() {
                Some(next) => Token::Literal(next),
                None => Token::Literal('\\'),
            },
            other => Token::Literal(other),
        });
    }
    let text: Vec<char> = text.to_uppercase().chars().collect();
    let mut prev = vec![false; text.len() + 1];
    prev[0] = true;
    for token in &tokens {
        let mut cur = vec![false; text.len() + 1];
        match token {
            Token::Any => {
                let mut seen = false;
                for j in 0..=text.len() {
                    seen |= prev[j];
                    cur[j] = seen;
                }
            }
            Token::One => {
                cur[1..].copy_from_slice(&prev[..text.len()]);
            }
            Token::Literal(c) => {
                for j in 1..=text.len() {
                    cur[j] = prev[j - 1] && text[j - 1] == *c;
                }
            }
        }
        prev = cur;
    }
    prev[text.len()]
}

fn matches_filter(filter: Option<&str>, value: &str) -> bool {
    filter.is_none_or(|pattern| like_match(pattern, value))
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn qualified_name(catalog: Option<&str>, schema: Option<&str>, table: &str) -> String {
    match (catalog, schema) {
        (Some(catalog), Some(schema)) => {
            format!(
                "{}.{}.{}",
                quote_ident(catalog),
                quote_ident(schema),
                quote_ident(table)
            )
        }
        (None, Some(schema)) => format!("{}.{}", quote_ident(schema), quote_ident(table)),
        _ => quote_ident(table),
    }
}

fn parse_type_args(inner: &str) -> Result<Vec<u32>> {
    if inner.trim().is_empty() {
        return Ok(Vec::new());
    }
    inner
        .split(',')
        .map(|part| {
            part.trim()
                .parse::<u32>()
                .map_err(|_| invalid_data(format!("invalid logical type arguments: {inner}")))
        })
        .collect()
}

/// Map ShirokumaLH's logical type name to the Arrow type that the engine
/// produces for that column. VARIANT/OBJECT/ARRAY carry the same
/// `shirokuma.logical_type` field metadata as query results.
pub fn logical_type_to_arrow(
    logical_type: &str,
    session_timezone: &str,
) -> Result<(DataType, HashMap<String, String>)> {
    let upper = logical_type.trim().to_ascii_uppercase();
    let (base, args) = match upper.find('(') {
        Some(index) => {
            let inner = upper[index + 1..]
                .strip_suffix(')')
                .ok_or_else(|| invalid_data(format!("invalid logical type '{logical_type}'")))?;
            (upper[..index].trim().to_owned(), Some(inner.to_owned()))
        }
        None => (upper.trim().to_owned(), None),
    };
    let mut metadata = HashMap::new();
    let data_type = match base.as_str() {
        "NUMBER" | "DECIMAL" | "NUMERIC" | "DEC" => {
            let nums = args
                .as_deref()
                .map(parse_type_args)
                .transpose()?
                .unwrap_or_default();
            let precision = nums.first().copied().unwrap_or(38);
            let scale = nums.get(1).copied().unwrap_or(0);
            if precision == 0 || precision > 38 || scale > precision || nums.len() > 2 {
                return Err(invalid_data(format!(
                    "invalid decimal type '{logical_type}'"
                )));
            }
            DataType::Decimal128(precision as u8, scale as i8)
        }
        "INT" | "INTEGER" | "BIGINT" | "SMALLINT" | "TINYINT" | "BYTEINT" => DataType::Int64,
        "FLOAT" | "FLOAT4" | "FLOAT8" | "DOUBLE" | "DOUBLE PRECISION" | "REAL" => DataType::Float64,
        "VARCHAR" | "STRING" | "TEXT" | "CHAR" | "CHARACTER" | "CHAR VARYING"
        | "CHARACTER VARYING" => DataType::Utf8,
        "VARIANT" | "OBJECT" | "ARRAY" => {
            if args.is_some() {
                return Err(invalid_data(format!("invalid type '{logical_type}'")));
            }
            metadata.insert("shirokuma.logical_type".to_owned(), base.clone());
            DataType::Utf8
        }
        "BINARY" | "VARBINARY" => DataType::Binary,
        "BOOLEAN" => DataType::Boolean,
        "DATE" => DataType::Date32,
        "TIME" => DataType::Time64(arrow_schema::TimeUnit::Microsecond),
        "TIMESTAMP" | "TIMESTAMP_NTZ" | "DATETIME" => {
            DataType::Timestamp(arrow_schema::TimeUnit::Microsecond, None)
        }
        "TIMESTAMP_LTZ" => DataType::Timestamp(
            arrow_schema::TimeUnit::Microsecond,
            Some(session_timezone.into()),
        ),
        "TIMESTAMP_TZ" => {
            DataType::Timestamp(arrow_schema::TimeUnit::Microsecond, Some("UTC".into()))
        }
        "VECTOR" => {
            let inner =
                args.ok_or_else(|| invalid_data(format!("invalid type '{logical_type}'")))?;
            let mut parts = inner.split(',').map(str::trim);
            let element = parts.next();
            let dimension = parts.next();
            if element != Some("FLOAT") || parts.next().is_some() {
                return Err(invalid_data(format!("invalid type '{logical_type}'")));
            }
            let dimension: i32 = dimension
                .and_then(|d| d.parse::<i32>().ok())
                .filter(|d| (1..=4096).contains(d))
                .ok_or_else(|| invalid_data(format!("invalid type '{logical_type}'")))?;
            DataType::FixedSizeList(
                Arc::new(Field::new("item", DataType::Float32, false)),
                dimension,
            )
        }
        "UNKNOWN" => DataType::Utf8,
        _ => {
            return Err(invalid_data(format!(
                "unsupported logical type '{logical_type}'"
            )));
        }
    };
    Ok((data_type, metadata))
}

fn session_timezone(client: &HttpClient) -> Result<String> {
    let table = match execute_control(client, "SHOW PARAMETERS LIKE 'TIMEZONE'") {
        Ok(table) => table,
        Err(error)
            if matches!(
                error.status,
                adbc_core::error::Status::NotFound
                    | adbc_core::error::Status::NotImplemented
                    | adbc_core::error::Status::InvalidArguments
            ) =>
        {
            return Ok("UTC".to_owned());
        }
        Err(error) => return Err(error),
    };
    let keys = string_column(&table, "key")?;
    let values = string_column(&table, "value")?;
    let result = keys
        .iter()
        .zip(values.iter())
        .find(|(key, _)| {
            key.as_deref()
                .is_some_and(|k| k.eq_ignore_ascii_case("TIMEZONE"))
        })
        .and_then(|(_, value)| value.clone())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "UTC".to_owned());
    Ok(result)
}

pub fn table_schema(
    client: &HttpClient,
    catalog: Option<&str>,
    db_schema: Option<&str>,
    table_name: &str,
) -> Result<SchemaRef> {
    let table = if catalog.is_some() && db_schema.is_none() {
        // ADBC permits a catalog filter without a schema filter. The SHOW
        // grammar needs a schema for a qualified table, so list account
        // columns and select the matching rows.
        let all = execute_control(client, "SHOW COLUMNS IN ACCOUNT")?;
        filter_columns_table(all, |d, s, t| {
            d.is_some_and(|d| d.eq_ignore_ascii_case(catalog.unwrap_or("")))
                && t.is_some_and(|t| t.eq_ignore_ascii_case(table_name))
                && s.is_some()
        })?
    } else {
        let sql = format!(
            "SHOW COLUMNS IN TABLE {}",
            qualified_name(catalog, db_schema, table_name)
        );
        execute_control(client, &sql)?
    };
    let names = required_strings(&table, "column_name")?;
    let types = required_strings(&table, "data_type")?;
    let nullable = required_strings(&table, "null?")?;
    if names.is_empty() {
        return Err(invalid_data(format!("table '{table_name}' has no columns")));
    }

    let needs_timezone = types.iter().any(|t| {
        t.trim()
            .split('(')
            .next()
            .is_some_and(|base| base.trim().eq_ignore_ascii_case("TIMESTAMP_LTZ"))
    });
    let timezone = if needs_timezone {
        session_timezone(client)?
    } else {
        "UTC".to_owned()
    };

    let mut fields = Vec::with_capacity(names.len());
    for (index, name) in names.iter().enumerate() {
        let logical = &types[index];
        let (data_type, metadata) = logical_type_to_arrow(logical, &timezone)?;
        let nullable = nullable[index].trim().eq_ignore_ascii_case("true");
        let mut field = Field::new(name, data_type, nullable);
        if !metadata.is_empty() {
            field = field.with_metadata(metadata);
        }
        fields.push(field);
    }
    Ok(Arc::new(Schema::new(fields)))
}

fn filter_columns_table<F>(table: TableData, predicate: F) -> Result<TableData>
where
    F: Fn(Option<&str>, Option<&str>, Option<&str>) -> bool,
{
    let db = string_column(&table, "database_name")?;
    let schema = string_column(&table, "schema_name")?;
    let name = string_column(&table, "table_name")?;
    let keep: Vec<bool> = (0..name.len())
        .map(|i| {
            predicate(
                db.get(i).and_then(|v| v.as_deref()),
                schema.get(i).and_then(|v| v.as_deref()),
                name.get(i).and_then(|v| v.as_deref()),
            )
        })
        .collect();
    let batch = match table.batches.first() {
        Some(batch) => batch,
        None => return Ok(table),
    };
    let indices = UInt32Array::from(
        keep.iter()
            .enumerate()
            .filter_map(|(i, keep)| keep.then_some(i as u32))
            .collect::<Vec<_>>(),
    );
    let arrays: Vec<ArrayRef> = batch
        .columns()
        .iter()
        .map(|column| arrow_select::take::take(column, &indices, None))
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| invalid_data(format!("cannot filter metadata rows: {e}")))?;
    let batch = RecordBatch::try_new(Arc::clone(&table.schema), arrays)
        .map_err(|e| invalid_data(format!("cannot build filtered metadata: {e}")))?;
    Ok(TableData {
        schema: table.schema,
        batches: vec![batch],
    })
}

#[derive(Default)]
struct ColumnInfo {
    name: String,
    data_type: String,
    nullable: bool,
    comment: Option<String>,
}

#[derive(Default)]
struct TableInfo {
    name: String,
    table_type: String,
    columns: Vec<ColumnInfo>,
}

#[derive(Default)]
struct SchemaInfo {
    name: String,
    tables: Vec<TableInfo>,
}

struct CatalogInfo {
    name: String,
    schemas: Vec<SchemaInfo>,
}

fn find_or_push<T, F>(items: &mut Vec<T>, mut matches: F, make: impl FnOnce() -> T) -> &mut T
where
    F: FnMut(&T) -> bool,
{
    if let Some(index) = items.iter().position(&mut matches) {
        &mut items[index]
    } else {
        items.push(make());
        items.last_mut().expect("just pushed")
    }
}

fn catalog_entry<'a>(catalogs: &'a mut Vec<CatalogInfo>, name: &str) -> &'a mut CatalogInfo {
    find_or_push(
        catalogs,
        |c| c.name == name,
        || CatalogInfo {
            name: name.to_owned(),
            schemas: Vec::new(),
        },
    )
}

fn schema_entry<'a>(catalog: &'a mut CatalogInfo, name: &str) -> &'a mut SchemaInfo {
    find_or_push(
        &mut catalog.schemas,
        |s| s.name == name,
        || SchemaInfo {
            name: name.to_owned(),
            tables: Vec::new(),
        },
    )
}

fn table_entry<'a>(schema: &'a mut SchemaInfo, name: &str, table_type: &str) -> &'a mut TableInfo {
    if let Some(index) = schema.tables.iter().position(|t| t.name == name) {
        return &mut schema.tables[index];
    }
    schema.tables.push(TableInfo {
        name: name.to_owned(),
        table_type: table_type.to_owned(),
        columns: Vec::new(),
    });
    schema.tables.last_mut().expect("just pushed")
}

fn struct_fields(data_type: &DataType) -> Result<&Fields> {
    match data_type {
        DataType::Struct(fields) => Ok(fields),
        other => Err(invalid_state(format!(
            "expected struct schema, got {other}"
        ))),
    }
}

fn list_item_type(data_type: &DataType) -> Result<(FieldRef, DataType)> {
    match data_type {
        DataType::List(item) => Ok((Arc::clone(item), item.data_type().clone())),
        other => Err(invalid_state(format!("expected list schema, got {other}"))),
    }
}

fn empty_array(data_type: &DataType) -> ArrayRef {
    new_empty_array(data_type)
}

fn string_list(values: &[Option<String>]) -> ArrayRef {
    Arc::new(StringArray::from(
        values.iter().map(|v| v.as_deref()).collect::<Vec<_>>(),
    ))
}

fn build_objects_batch(catalogs: &[CatalogInfo]) -> Result<RecordBatch> {
    let (catalog_db_schemas_item, db_schema_type) =
        list_item_type(GET_OBJECTS_SCHEMA.field(1).data_type())?;
    let db_schema_fields = struct_fields(&db_schema_type)?.clone();
    let db_schema_tables_field = db_schema_fields
        .iter()
        .find(|f| f.name() == "db_schema_tables")
        .ok_or_else(|| invalid_state("missing db_schema_tables schema"))?;
    let (db_schema_tables_item, table_struct_type) =
        list_item_type(db_schema_tables_field.data_type())?;
    let table_fields = struct_fields(&table_struct_type)?.clone();
    let table_columns_field = table_fields
        .iter()
        .find(|f| f.name() == "table_columns")
        .ok_or_else(|| invalid_state("missing table_columns schema"))?;
    let (table_columns_item, column_struct_type) = list_item_type(table_columns_field.data_type())?;
    let column_fields = struct_fields(&column_struct_type)?.clone();
    let table_constraints_field = table_fields
        .iter()
        .find(|f| f.name() == "table_constraints")
        .ok_or_else(|| invalid_state("missing table_constraints schema"))?;
    let (table_constraints_item, constraint_struct_type) =
        list_item_type(table_constraints_field.data_type())?;

    let mut table_flat: Vec<&TableInfo> = Vec::new();
    for catalog in catalogs {
        for schema in &catalog.schemas {
            table_flat.extend(schema.tables.iter());
        }
    }
    let mut column_flat: Vec<&ColumnInfo> = Vec::new();
    let mut table_column_offsets: Vec<i32> = Vec::with_capacity(table_flat.len() + 1);
    table_column_offsets.push(0);
    for table in &table_flat {
        column_flat.extend(table.columns.iter());
        table_column_offsets.push(column_flat.len() as i32);
    }

    let column_count = column_flat.len();
    let mut ordinals = Vec::with_capacity(column_count);
    for table in &table_flat {
        for index in 0..table.columns.len() {
            ordinals.push(Some(index as i32 + 1));
        }
    }
    let mut column_arrays: Vec<ArrayRef> = Vec::with_capacity(column_fields.len());
    for field in column_fields.iter() {
        let array: ArrayRef = match field.name().as_str() {
            "column_name" => string_list(
                &column_flat
                    .iter()
                    .map(|c| Some(c.name.clone()))
                    .collect::<Vec<_>>(),
            ),
            "ordinal_position" => Arc::new(Int32Array::from(ordinals.clone())),
            "remarks" => string_list(
                &column_flat
                    .iter()
                    .map(|c| c.comment.clone())
                    .collect::<Vec<_>>(),
            ),
            "xdbc_type_name" => string_list(
                &column_flat
                    .iter()
                    .map(|c| Some(c.data_type.clone()))
                    .collect::<Vec<_>>(),
            ),
            "xdbc_nullable" => Arc::new(Int16Array::from_iter(
                column_flat
                    .iter()
                    .map(|c| Some(if c.nullable { 1i16 } else { 0i16 })),
            )),
            "xdbc_is_nullable" => string_list(
                &column_flat
                    .iter()
                    .map(|c| {
                        Some(if c.nullable {
                            "YES".to_owned()
                        } else {
                            "NO".to_owned()
                        })
                    })
                    .collect::<Vec<_>>(),
            ),
            _ => new_null_array(field.data_type(), column_count),
        };
        column_arrays.push(array);
    }
    let column_struct = StructArray::try_new(column_fields.clone(), column_arrays, None)
        .map_err(|e| invalid_data(format!("cannot build ADBC column metadata: {e}")))?;
    let table_columns_list = ListArray::try_new(
        table_columns_item,
        OffsetBuffer::new(ScalarBuffer::from(table_column_offsets)),
        Arc::new(column_struct),
        None,
    )
    .map_err(|e| invalid_data(format!("cannot build ADBC table_columns list: {e}")))?;

    let table_count = table_flat.len();
    let table_arrays: Vec<ArrayRef> = vec![
        string_list(
            &table_flat
                .iter()
                .map(|t| Some(t.name.clone()))
                .collect::<Vec<_>>(),
        ),
        string_list(
            &table_flat
                .iter()
                .map(|t| Some(t.table_type.clone()))
                .collect::<Vec<_>>(),
        ),
        Arc::new(table_columns_list),
        Arc::new(
            ListArray::try_new(
                table_constraints_item,
                OffsetBuffer::new(ScalarBuffer::from(vec![0i32; table_count + 1])),
                empty_array(&constraint_struct_type),
                None,
            )
            .map_err(|e| invalid_data(format!("cannot build ADBC constraints list: {e}")))?,
        ),
    ];
    let table_struct = StructArray::try_new(table_fields.clone(), table_arrays, None)
        .map_err(|e| invalid_data(format!("cannot build ADBC table metadata: {e}")))?;

    let mut db_schema_flat: Vec<&SchemaInfo> = Vec::new();
    let mut flat_table_offsets = Vec::new();
    flat_table_offsets.push(0i32);
    for catalog in catalogs {
        for schema in &catalog.schemas {
            db_schema_flat.push(schema);
            let previous = *flat_table_offsets.last().unwrap_or(&0);
            flat_table_offsets.push(previous + schema.tables.len() as i32);
        }
    }
    let tables_list = ListArray::try_new(
        db_schema_tables_item,
        OffsetBuffer::new(ScalarBuffer::from(flat_table_offsets)),
        Arc::new(table_struct),
        None,
    )
    .map_err(|e| invalid_data(format!("cannot build ADBC tables list: {e}")))?;
    let db_schema_arrays: Vec<ArrayRef> = vec![
        string_list(
            &db_schema_flat
                .iter()
                .map(|s| Some(s.name.clone()))
                .collect::<Vec<_>>(),
        ),
        Arc::new(tables_list),
    ];
    let db_schema_struct =
        StructArray::try_new(db_schema_fields.clone(), db_schema_arrays, None)
            .map_err(|e| invalid_data(format!("cannot build ADBC schema metadata: {e}")))?;

    let mut all_catalog_schema_offsets = Vec::with_capacity(catalogs.len() + 1);
    all_catalog_schema_offsets.push(0i32);
    for catalog in catalogs {
        let previous = *all_catalog_schema_offsets.last().unwrap_or(&0);
        all_catalog_schema_offsets.push(previous + catalog.schemas.len() as i32);
    }
    let catalog_schemas_list = ListArray::try_new(
        catalog_db_schemas_item,
        OffsetBuffer::new(ScalarBuffer::from(all_catalog_schema_offsets)),
        Arc::new(db_schema_struct),
        None,
    )
    .map_err(|e| invalid_data(format!("cannot build ADBC catalogs list: {e}")))?;
    let arrays: Vec<ArrayRef> = vec![
        string_list(
            &catalogs
                .iter()
                .map(|c| Some(c.name.clone()))
                .collect::<Vec<_>>(),
        ),
        Arc::new(catalog_schemas_list),
    ];
    RecordBatch::try_new(Arc::clone(&GET_OBJECTS_SCHEMA), arrays)
        .map_err(|e| invalid_data(format!("cannot build ADBC objects result: {e}")))
}

pub fn get_objects(
    client: &HttpClient,
    depth: ObjectDepth,
    catalog_filter: Option<&str>,
    db_schema_filter: Option<&str>,
    table_name_filter: Option<&str>,
    table_types_filter: Option<&[String]>,
    column_name_filter: Option<&str>,
) -> Result<Box<dyn RecordBatchReader + Send + 'static>> {
    let include_schemas = !matches!(depth, ObjectDepth::Catalogs);
    let include_tables = !matches!(depth, ObjectDepth::Catalogs | ObjectDepth::Schemas);
    let include_columns = matches!(depth, ObjectDepth::All | ObjectDepth::Columns);

    let mut catalogs: Vec<CatalogInfo> = Vec::new();
    let databases = execute_control(client, "SHOW DATABASES")?;
    let db_names = required_strings(&databases, "name")?;
    for name in db_names {
        if matches_filter(catalog_filter, &name) {
            catalogs.push(CatalogInfo {
                name,
                schemas: Vec::new(),
            });
        }
    }

    if include_schemas {
        let schemas = execute_control(client, "SHOW SCHEMAS IN ACCOUNT")?;
        let schema_names = required_strings(&schemas, "name")?;
        let schema_dbs = required_strings(&schemas, "database_name")?;
        for (name, db) in schema_names.into_iter().zip(schema_dbs) {
            if !matches_filter(catalog_filter, &db) || !matches_filter(db_schema_filter, &name) {
                continue;
            }
            let catalog = catalog_entry(&mut catalogs, &db);
            if !catalog.schemas.iter().any(|s| s.name == name) {
                catalog.schemas.push(SchemaInfo {
                    name,
                    tables: Vec::new(),
                });
            }
        }
    }

    if include_tables {
        let mut load_tables = |sql: &str, table_type: &str| -> Result<()> {
            let table = execute_control(client, sql)?;
            let names = required_strings(&table, "name")?;
            let dbs = required_strings(&table, "database_name")?;
            let schemas = required_strings(&table, "schema_name")?;
            for ((name, db), schema) in names.into_iter().zip(dbs).zip(schemas) {
                if !matches_filter(catalog_filter, &db)
                    || !matches_filter(db_schema_filter, &schema)
                    || !matches_filter(table_name_filter, &name)
                {
                    continue;
                }
                if let Some(types) = table_types_filter
                    && !types
                        .iter()
                        .any(|wanted| wanted.eq_ignore_ascii_case(table_type))
                {
                    continue;
                }
                let catalog = catalog_entry(&mut catalogs, &db);
                let schema_node = schema_entry(catalog, &schema);
                table_entry(schema_node, &name, table_type);
            }
            Ok(())
        };
        load_tables("SHOW TABLES IN ACCOUNT", "TABLE")?;
        load_tables("SHOW VIEWS IN ACCOUNT", "VIEW")?;
    }

    if include_columns {
        let columns = execute_control(client, "SHOW COLUMNS IN ACCOUNT")?;
        let table_names = required_strings(&columns, "table_name")?;
        let schema_names = required_strings(&columns, "schema_name")?;
        let db_names = required_strings(&columns, "database_name")?;
        let column_names = required_strings(&columns, "column_name")?;
        let data_types = required_strings(&columns, "data_type")?;
        let nullables = required_strings(&columns, "null?")?;
        let comments = string_column(&columns, "comment")?;
        for index in 0..column_names.len() {
            let db = &db_names[index];
            let schema = &schema_names[index];
            let table = &table_names[index];
            let column = &column_names[index];
            if !matches_filter(column_name_filter, column) {
                continue;
            }
            let Some(catalog) = catalogs.iter_mut().find(|c| c.name == *db) else {
                continue;
            };
            let Some(schema) = catalog.schemas.iter_mut().find(|s| s.name == *schema) else {
                continue;
            };
            let Some(table_info) = schema.tables.iter_mut().find(|t| t.name == *table) else {
                continue;
            };
            table_info.columns.push(ColumnInfo {
                name: column.clone(),
                data_type: data_types[index].clone(),
                nullable: nullables[index].trim().eq_ignore_ascii_case("true"),
                comment: comments.get(index).cloned().flatten(),
            });
        }
    }

    let batch = build_objects_batch(&catalogs)?;
    reader(Arc::clone(&GET_OBJECTS_SCHEMA), vec![batch])
}

#[cfg(test)]
mod tests {
    use super::*;
    use adbc_core::error::Status;
    use arrow_schema::TimeUnit;

    #[test]
    fn like_filters_are_case_insensitive_and_escaped() {
        assert!(like_match("TYPED%", "TYPED_VIEW"));
        assert!(like_match("typ_d", "TYPED"));
        assert!(like_match("100\\%", "100%"));
        assert!(!like_match("100\\%", "1000"));
        assert!(!like_match("ANALYTICS", "SANDBOX"));
    }

    #[test]
    fn maps_logical_types_for_table_schema() {
        let (decimal, _) = logical_type_to_arrow("NUMBER(38,9)", "UTC").unwrap();
        assert_eq!(decimal, DataType::Decimal128(38, 9));
        let (text, _) = logical_type_to_arrow("VARCHAR(20)", "UTC").unwrap();
        assert_eq!(text, DataType::Utf8);
        let (variant, meta) = logical_type_to_arrow("VARIANT", "UTC").unwrap();
        assert_eq!(variant, DataType::Utf8);
        assert_eq!(
            meta.get("shirokuma.logical_type").map(String::as_str),
            Some("VARIANT")
        );
        let (ltz, _) = logical_type_to_arrow("TIMESTAMP_LTZ", "Asia/Tokyo").unwrap();
        assert_eq!(
            ltz,
            DataType::Timestamp(TimeUnit::Microsecond, Some("Asia/Tokyo".into()))
        );
        let (tstz, _) = logical_type_to_arrow("TIMESTAMP_TZ", "Asia/Tokyo").unwrap();
        assert_eq!(
            tstz,
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into()))
        );
        let (nts, _) = logical_type_to_arrow("TIMESTAMP_NTZ", "UTC").unwrap();
        assert_eq!(nts, DataType::Timestamp(TimeUnit::Microsecond, None));
        let (vector, _) = logical_type_to_arrow("VECTOR(FLOAT,3)", "UTC").unwrap();
        assert_eq!(
            vector,
            DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, false)), 3)
        );
        let (day, _) = logical_type_to_arrow("DATE", "UTC").unwrap();
        assert_eq!(day, DataType::Date32);
        let (time, _) = logical_type_to_arrow("TIME", "UTC").unwrap();
        assert_eq!(time, DataType::Time64(TimeUnit::Microsecond));
        let (raw, _) = logical_type_to_arrow("VARBINARY", "UTC").unwrap();
        assert_eq!(raw, DataType::Binary);
        let unsupported = logical_type_to_arrow("GEOGRAPHY", "UTC").unwrap_err();
        assert_eq!(unsupported.status, Status::InvalidData);
    }
}
