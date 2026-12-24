//! Iceberg field ID of the engine-owned UUID column on managed v2 tables.
use std::sync::Arc;

use crate::error::{EngineError, Result};
use datafusion::arrow::array::{RecordBatch, StringArray};
use datafusion::arrow::datatypes::{Field, Schema as ArrowSchema};
use iceberg::spec::{NestedField, PrimitiveType, Schema, SchemaRef, TableMetadata, Type};

pub const FIELD_ID_PROPERTY: &str = "shirokuma.row-id.field-id";

pub(crate) fn add_field(fields: &mut Vec<Arc<NestedField>>) -> i32 {
    // Icebergはトップレベル列のIDを先に割り当てる。要素IDはトップレベル列
    // （必要なら行ID）の後ろから始まるので、行IDはトップレベルの位置を使う。
    let id = fields.len() as i32 + 1;
    let mut name = "SHIROKUMA_ROW_ID".to_owned();
    while fields.iter().any(|f| f.name.eq_ignore_ascii_case(&name)) {
        name.push('_');
    }
    fields.push(Arc::new(NestedField::required(
        id,
        name,
        Type::Primitive(PrimitiveType::String),
    )));
    id
}

pub(crate) fn field_id(metadata: &TableMetadata) -> Result<Option<i32>> {
    let Some(value) = metadata.properties().get(FIELD_ID_PROPERTY) else {
        return Ok(None);
    };
    let invalid = || EngineError::internal("Invalid Iceberg row identity field metadata");
    let id: i32 = value.parse().map_err(|_| invalid())?;
    if !metadata
        .current_schema()
        .as_struct()
        .fields()
        .iter()
        .any(|f| {
            f.id == id && f.required && *f.field_type == Type::Primitive(PrimitiveType::String)
        })
    {
        return Err(invalid());
    }
    Ok(Some(id))
}

pub(crate) fn logical_schema(metadata: &TableMetadata, schema: SchemaRef) -> Result<SchemaRef> {
    let Some(id) = field_id(metadata)? else {
        return Ok(schema);
    };
    Ok(Arc::new(
        Schema::builder()
            .with_schema_id(schema.schema_id())
            .with_fields(
                schema
                    .as_struct()
                    .fields()
                    .iter()
                    .filter(|f| f.id != id)
                    .cloned(),
            )
            .with_identifier_field_ids(schema.identifier_field_ids().filter(|other| *other != id))
            .build()?,
    ))
}

pub(crate) fn require_legacy_write(metadata: &TableMetadata) -> Result<()> {
    if field_id(metadata)?.is_some() {
        return Err(EngineError::unsupported(
            "This write does not support tables with row identity yet.",
        ));
    }
    Ok(())
}

/// Add the physical field after checking policies against the caller's logical rows.
pub(crate) fn assign(
    schema: &Schema,
    id: i32,
    batches: Vec<RecordBatch>,
) -> Result<Vec<RecordBatch>> {
    let position = schema
        .as_struct()
        .fields()
        .iter()
        .position(|f| f.id == id)
        .ok_or_else(|| EngineError::internal("Missing row identity field"))?;
    let physical = Arc::new(iceberg::arrow::schema_to_arrow_schema(schema)?);
    let hidden_field = Arc::new(physical.field(position).clone());
    batches
        .into_iter()
        .map(|batch| {
            let ids = StringArray::from_iter_values(
                (0..batch.num_rows()).map(|_| uuid::Uuid::now_v7().to_string()),
            );
            // 入力バッチは論理列のArrowスキーマを持つ（VECTORはFixedSizeListのこともある）。
            // 内部行IDだけを物理スキーマから足し、ベクトル列の型とフィールドメタデータを保つ。
            let mut fields: Vec<Arc<Field>> = batch.schema().fields().iter().cloned().collect();
            if fields.len() + 1 != physical.fields().len() {
                return Err(EngineError::internal(
                    "row identity batch has an unexpected schema",
                ));
            }
            fields.insert(position, Arc::clone(&hidden_field));
            let output_schema = Arc::new(ArrowSchema::new_with_metadata(
                fields,
                batch.schema().metadata().clone(),
            ));
            let mut columns = batch.columns().to_vec();
            columns.insert(position, Arc::new(ids));
            Ok(RecordBatch::try_new(output_schema, columns)?)
        })
        .collect()
}
