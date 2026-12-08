//! Iceberg field ID of the engine-owned UUID column on opt-in v2 tables.
use std::sync::Arc;

use crate::error::{EngineError, Result};
use iceberg::spec::{NestedField, PrimitiveType, Schema, SchemaRef, TableMetadata, Type};

pub const FIELD_ID_PROPERTY: &str = "shirokuma.row-id.field-id";

pub(crate) fn add_field(fields: &mut Vec<Arc<NestedField>>) -> i32 {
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
