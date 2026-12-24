//! VECTOR(FLOAT, n) のIceberg保存とArrowの変換・検証（仕様書 §10.1、docs/spec/vector-search.md）。
//!
//! カタログの論理型は `Binding.column_types` に `VECTOR(FLOAT,n)` として渡される。
//! Iceberg は一意な要素フィールドIDを持つ必須要素の `list<float>` で保存し、
//! SQLへは `FixedSizeList<Float32>` として見せる。読み書きの両方で次元・要素の
//! NULL・有限性を検査し、失敗した行をコミットしない。

use std::fmt;
use std::sync::Arc;

use datafusion::arrow::array::{
    Array, ArrayRef, FixedSizeListArray, Float32Array, ListArray, RecordBatch, new_null_array,
};
use datafusion::arrow::buffer::{NullBuffer, OffsetBuffer};
use datafusion::arrow::datatypes::{DataType, Field, FieldRef, Schema as ArrowSchema, SchemaRef};
use datafusion::common::{DataFusionError, Result as DFResult};
use datafusion::execution::{SendableRecordBatchStream, TaskContext};
use datafusion::physical_expr::EquivalenceProperties;
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{DisplayAs, DisplayFormatType, ExecutionPlan, PlanProperties};
use futures::StreamExt;
use iceberg::arrow::schema_to_arrow_schema;
use iceberg::spec::{PrimitiveType, Schema as IcebergSchema, Type};

use crate::error::{EngineError, ErrorCode, Result};
use crate::types::vector_dimension;

const FIELD_ID_KEY: &str = "PARQUET:field_id";
const VALUE_ERROR: &str = "VECTOR elements must be finite FLOAT values; NULL is not allowed.";

/// 束縛から解決したベクトル列。IcebergのフィールドIDと要素IDを保持する。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VectorColumn {
    pub name: String,
    pub dimension: u32,
    pub field_id: i32,
    pub element_id: i32,
}

impl VectorColumn {
    pub(crate) fn new(
        name: String,
        dimension: u32,
        field_id: i32,
        element_id: i32,
    ) -> VectorColumn {
        VectorColumn {
            name,
            dimension,
            field_id,
            element_id,
        }
    }
}

fn invalid_value(message: impl Into<String>) -> EngineError {
    EngineError::new(ErrorCode::InvalidValueForType, message)
}

fn dimension_mismatch(expected: u32, got: usize) -> EngineError {
    EngineError::new(
        ErrorCode::VectorDimensionMismatch,
        format!("VECTOR(FLOAT, {expected}) expects {expected} elements, got {got}."),
    )
}

fn incompatible(message: impl Into<String>) -> EngineError {
    EngineError::new(ErrorCode::CatalogVersionChanged, message)
}

/// Icebergのフィールドがベクトル保存の形（必須の単精度要素を持つlist）かを判定する。
pub(crate) fn is_vector_iceberg_type(ty: &Type) -> bool {
    let Type::List(list) = ty else {
        return false;
    };
    let element = &list.element_field;
    element.required
        && matches!(
            element.field_type.as_ref(),
            Type::Primitive(PrimitiveType::Float)
        )
}

fn validate_iceberg_vector_field(field: &iceberg::spec::NestedField) -> Result<i32> {
    let Type::List(list) = field.field_type.as_ref() else {
        return Err(incompatible(format!(
            "Column {} is not VECTOR(FLOAT,n) in the table schema.",
            field.name
        )));
    };
    let element = &list.element_field;
    if !element.required
        || !matches!(
            element.field_type.as_ref(),
            Type::Primitive(PrimitiveType::Float)
        )
        || element.id <= 0
        || element.id == field.id
    {
        return Err(incompatible(format!(
            "Column {} is not a valid VECTOR(FLOAT,n) storage field.",
            field.name
        )));
    }
    Ok(element.id)
}

fn find_field<'a>(
    schema: &'a IcebergSchema,
    name: &str,
) -> Option<&'a Arc<iceberg::spec::NestedField>> {
    let fields = schema.as_struct().fields();
    fields.iter().find(|field| field.name == name).or_else(|| {
        let mut matches = fields
            .iter()
            .filter(|field| field.name.eq_ignore_ascii_case(name));
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    })
}

/// `Binding.column_types` の VECTOR(FLOAT,n) 宣言を、Icebergスキーマに照合して解決する。
pub(crate) fn vectors_from_schema_and_types(
    schema: &IcebergSchema,
    column_types: &[(String, String)],
) -> Result<Vec<VectorColumn>> {
    let mut vectors = Vec::new();
    for (name, logical) in column_types {
        let Some(dimension) = vector_dimension(logical)? else {
            continue;
        };
        let field = find_field(schema, name).ok_or_else(|| {
            incompatible(format!(
                "The VECTOR column {name} is missing from the table schema."
            ))
        })?;
        let element_id = validate_iceberg_vector_field(field)?;
        if vectors.iter().any(|v: &VectorColumn| v.name == field.name) {
            return Err(EngineError::new(
                ErrorCode::InvalidParameterValue,
                format!("Duplicate VECTOR column declaration for {name}."),
            ));
        }
        vectors.push(VectorColumn::new(
            field.name.clone(),
            dimension,
            field.id,
            element_id,
        ));
    }
    Ok(vectors)
}

/// IcebergスキーマのArrow表現を、ベクトル列だけ `FixedSizeList<Float32>` にしたスキーマにする。
pub(crate) fn arrow_schema_with_vectors(
    schema: &IcebergSchema,
    vectors: &[VectorColumn],
) -> Result<SchemaRef> {
    let base = schema_to_arrow_schema(schema)?;
    if vectors.is_empty() {
        return Ok(Arc::new(base));
    }
    let mut fields = Vec::with_capacity(base.fields().len());
    for field in base.fields() {
        let field_id = field
            .metadata()
            .get(FIELD_ID_KEY)
            .and_then(|id| id.parse::<i32>().ok());
        let vector = field_id.and_then(|id| vectors.iter().find(|v| v.field_id == id));
        let Some(vector) = vector else {
            fields.push(Arc::clone(field));
            continue;
        };
        let DataType::List(child) = field.data_type() else {
            return Err(incompatible(format!(
                "VECTOR column {} is not stored as a list in the table schema.",
                vector.name
            )));
        };
        if child.data_type() != &DataType::Float32 || child.is_nullable() {
            return Err(incompatible(format!(
                "VECTOR column {} is not stored as a required list<float>.",
                vector.name
            )));
        }
        let data_type = DataType::FixedSizeList(
            Arc::clone(child),
            i32::try_from(vector.dimension)
                .map_err(|_| EngineError::internal("VECTOR dimension overflow"))?,
        );
        fields.push(Arc::new(field.as_ref().clone().with_data_type(data_type)));
    }
    Ok(Arc::new(ArrowSchema::new_with_metadata(
        fields,
        base.metadata().clone(),
    )))
}

fn validate_values(values: &Float32Array, start: usize, len: usize) -> Result<()> {
    let end = start
        .checked_add(len)
        .filter(|end| *end <= values.len())
        .ok_or_else(|| invalid_value("Invalid VECTOR list offsets."))?;
    for i in start..end {
        if values.is_null(i) || !values.value(i).is_finite() {
            return Err(invalid_value(VALUE_ERROR));
        }
    }
    Ok(())
}

fn target_vector_parts(target: &Field) -> Result<(FieldRef, u32)> {
    match target.data_type() {
        DataType::FixedSizeList(child, size) if *size > 0 => {
            if child.data_type() != &DataType::Float32 {
                return Err(invalid_value(
                    "VECTOR storage requires FixedSizeList<Float32>.",
                ));
            }
            let dimension = u32::try_from(*size)
                .map_err(|_| EngineError::internal("Invalid VECTOR dimension."))?;
            Ok((Arc::clone(child), dimension))
        }
        _ => Err(EngineError::internal(
            "Expected a VECTOR FixedSizeList target field.",
        )),
    }
}

fn fixed_to_fixed(
    fixed: &FixedSizeListArray,
    child: &FieldRef,
    dimension: u32,
    input_size: i32,
) -> Result<ArrayRef> {
    if input_size <= 0 || input_size as u32 != dimension {
        let got = usize::try_from(input_size).unwrap_or(0);
        return Err(dimension_mismatch(dimension, got));
    }
    let values = fixed
        .values()
        .as_any()
        .downcast_ref::<Float32Array>()
        .ok_or_else(|| invalid_value(VALUE_ERROR))?;
    let width = dimension as usize;
    let expected_len = fixed
        .len()
        .checked_mul(width)
        .ok_or_else(|| invalid_value("VECTOR array is too large."))?;
    if values.len() < expected_len {
        return Err(invalid_value("Invalid VECTOR array length."));
    }
    for i in 0..fixed.len() {
        if !fixed.is_null(i) {
            validate_values(values, i * width, width)?;
        }
    }
    let output = FixedSizeListArray::try_new(
        Arc::clone(child),
        input_size,
        Arc::clone(fixed.values()),
        fixed.nulls().cloned(),
    )?;
    Ok(Arc::new(output))
}

fn list_to_fixed(list: &ListArray, child: &FieldRef, dimension: u32) -> Result<ArrayRef> {
    let values = list
        .values()
        .as_any()
        .downcast_ref::<Float32Array>()
        .ok_or_else(|| invalid_value(VALUE_ERROR))?;
    let offsets = list.value_offsets();
    let width = dimension as usize;
    let capacity = list
        .len()
        .checked_mul(width)
        .ok_or_else(|| invalid_value("VECTOR array is too large."))?;
    let mut out = Vec::with_capacity(capacity);
    let mut valid = Vec::with_capacity(list.len());
    let mut has_null = false;
    for i in 0..list.len() {
        if list.is_null(i) {
            valid.push(false);
            has_null = true;
            out.extend(std::iter::repeat_n(0.0f32, width));
            continue;
        }
        let start = usize::try_from(offsets[i])
            .map_err(|_| invalid_value("Invalid VECTOR list offsets."))?;
        let end = usize::try_from(offsets[i + 1])
            .map_err(|_| invalid_value("Invalid VECTOR list offsets."))?;
        if end < start || end > values.len() {
            return Err(invalid_value("Invalid VECTOR list offsets."));
        }
        let len = end - start;
        if len != width {
            return Err(dimension_mismatch(dimension, len));
        }
        validate_values(values, start, len)?;
        valid.push(true);
        for j in start..end {
            out.push(values.value(j));
        }
    }
    let nulls = has_null.then(|| NullBuffer::from(valid));
    let output = FixedSizeListArray::try_new(
        Arc::clone(child),
        i32::try_from(dimension).map_err(|_| EngineError::internal("VECTOR dimension overflow"))?,
        Arc::new(Float32Array::from(out)),
        nulls,
    )?;
    Ok(Arc::new(output))
}

/// 任意の入力配列を、対象の `FixedSizeList<Float32>` 列に変換して値を検査する。
/// 文字列などからの暗黙変換は行わない。
pub(crate) fn coerce_vector_array(input: &ArrayRef, target: &Field) -> Result<ArrayRef> {
    let (child, dimension) = target_vector_parts(target)?;
    match input.data_type() {
        DataType::Null => Ok(Arc::new(FixedSizeListArray::new_null(
            child,
            i32::try_from(dimension)
                .map_err(|_| EngineError::internal("VECTOR dimension overflow"))?,
            input.len(),
        ))),
        DataType::FixedSizeList(input_child, size) => {
            if input_child.data_type() != &DataType::Float32 {
                return Err(invalid_value(VALUE_ERROR));
            }
            let fixed = input
                .as_any()
                .downcast_ref::<FixedSizeListArray>()
                .ok_or_else(|| invalid_value("Invalid VECTOR array."))?;
            fixed_to_fixed(fixed, &child, dimension, *size)
        }
        DataType::List(input_child) => {
            if input_child.data_type() != &DataType::Float32 {
                return Err(invalid_value(VALUE_ERROR));
            }
            let list = input
                .as_any()
                .downcast_ref::<ListArray>()
                .ok_or_else(|| invalid_value("Invalid VECTOR array."))?;
            list_to_fixed(list, &child, dimension)
        }
        _ => Err(invalid_value(
            "VECTOR requires a FixedSizeList<Float32> value.",
        )),
    }
}

fn list_to_list(
    list: &ListArray,
    target_child: &FieldRef,
    dimension: Option<u32>,
) -> Result<ArrayRef> {
    let values = list
        .values()
        .as_any()
        .downcast_ref::<Float32Array>()
        .ok_or_else(|| invalid_value(VALUE_ERROR))?;
    let offsets = list.value_offsets();
    let mut out = Vec::with_capacity(values.len());
    let mut out_offsets = Vec::with_capacity(list.len() + 1);
    out_offsets.push(0i32);
    let mut valid = Vec::with_capacity(list.len());
    let mut has_null = false;
    let mut offset = 0i32;
    for i in 0..list.len() {
        if list.is_null(i) {
            valid.push(false);
            has_null = true;
            out_offsets.push(offset);
            continue;
        }
        let start = usize::try_from(offsets[i])
            .map_err(|_| invalid_value("Invalid VECTOR list offsets."))?;
        let end = usize::try_from(offsets[i + 1])
            .map_err(|_| invalid_value("Invalid VECTOR list offsets."))?;
        if end < start || end > values.len() {
            return Err(invalid_value("Invalid VECTOR list offsets."));
        }
        let len = end - start;
        if let Some(expected) = dimension
            && len != expected as usize
        {
            return Err(dimension_mismatch(expected, len));
        }
        validate_values(values, start, len)?;
        valid.push(true);
        for j in start..end {
            out.push(values.value(j));
        }
        offset = offset
            .checked_add(
                i32::try_from(len).map_err(|_| EngineError::internal("VECTOR list too long."))?,
            )
            .ok_or_else(|| invalid_value("VECTOR list is too large."))?;
        out_offsets.push(offset);
    }
    let nulls = has_null.then(|| NullBuffer::from(valid));
    let output = ListArray::try_new(
        Arc::clone(target_child),
        OffsetBuffer::new(out_offsets.into()),
        Arc::new(Float32Array::from(out)),
        nulls,
    )?;
    Ok(Arc::new(output))
}

fn fixed_to_list(
    fixed: &FixedSizeListArray,
    target_child: &FieldRef,
    dimension: Option<u32>,
    size: i32,
) -> Result<ArrayRef> {
    if size <= 0 {
        return Err(invalid_value("Invalid VECTOR array length."));
    }
    let width = size as usize;
    if let Some(expected) = dimension
        && expected as usize != width
    {
        return Err(dimension_mismatch(expected, width));
    }
    let mut out = Vec::with_capacity(
        fixed
            .len()
            .checked_mul(width)
            .ok_or_else(|| invalid_value("VECTOR array is too large."))?,
    );
    let mut out_offsets = Vec::with_capacity(fixed.len() + 1);
    out_offsets.push(0i32);
    let mut valid = Vec::with_capacity(fixed.len());
    let mut has_null = false;
    let mut offset = 0i32;
    for i in 0..fixed.len() {
        if fixed.is_null(i) {
            valid.push(false);
            has_null = true;
            out_offsets.push(offset);
            continue;
        }
        let row = fixed.value(i);
        let values = row
            .as_any()
            .downcast_ref::<Float32Array>()
            .ok_or_else(|| invalid_value(VALUE_ERROR))?;
        validate_values(values, 0, values.len())?;
        out.extend_from_slice(values.values());
        valid.push(true);
        offset = offset
            .checked_add(
                i32::try_from(width).map_err(|_| EngineError::internal("VECTOR too wide"))?,
            )
            .ok_or_else(|| invalid_value("VECTOR list is too large."))?;
        out_offsets.push(offset);
    }
    let nulls = has_null.then(|| NullBuffer::from(valid));
    let output = ListArray::try_new(
        Arc::clone(target_child),
        OffsetBuffer::new(out_offsets.into()),
        Arc::new(Float32Array::from(out)),
        nulls,
    )?;
    Ok(Arc::new(output))
}

fn storage_list_field(field: &Field) -> Result<FieldRef> {
    match field.data_type() {
        DataType::List(child)
            if child.data_type() == &DataType::Float32 && !child.is_nullable() =>
        {
            Ok(Arc::clone(child))
        }
        _ => Err(EngineError::internal(
            "Expected a list<float> storage field for VECTOR.",
        )),
    }
}

/// 書き込み前に、`FixedSizeList` または `List` のベクトル値をIcebergの `list<float>` に変換する。
pub(crate) fn to_storage_list(
    input: &ArrayRef,
    target_field: &Field,
    dimension: Option<u32>,
) -> Result<ArrayRef> {
    let target_child = storage_list_field(target_field)?;
    match input.data_type() {
        DataType::Null => Ok(new_null_array(target_field.data_type(), input.len())),
        DataType::FixedSizeList(child, size) => {
            if child.data_type() != &DataType::Float32 {
                return Err(invalid_value(VALUE_ERROR));
            }
            let fixed = input
                .as_any()
                .downcast_ref::<FixedSizeListArray>()
                .ok_or_else(|| invalid_value("Invalid VECTOR array."))?;
            fixed_to_list(fixed, &target_child, dimension, *size)
        }
        DataType::List(child) => {
            if child.data_type() != &DataType::Float32 {
                return Err(invalid_value(VALUE_ERROR));
            }
            let list = input
                .as_any()
                .downcast_ref::<ListArray>()
                .ok_or_else(|| invalid_value("Invalid VECTOR array."))?;
            list_to_list(list, &target_child, dimension)
        }
        _ => Err(invalid_value(VALUE_ERROR)),
    }
}

/// `dml::align` 用。読み出したIcebergの `List` を、束縛の次元の `FixedSizeList` に変換・検査する。
pub(crate) fn align_read_column(input: &ArrayRef, target: &Field) -> Result<ArrayRef> {
    coerce_vector_array(input, target)
}

/// 書き込みバッチをIcebergの物理スキーマ（`list<float>`）に揃え、要素を検査する。
pub(crate) fn normalize_write_batches(
    schema: &IcebergSchema,
    batches: Vec<RecordBatch>,
) -> Result<Vec<RecordBatch>> {
    let vector_positions: Vec<usize> = schema
        .as_struct()
        .fields()
        .iter()
        .enumerate()
        .filter(|(_, field)| is_vector_iceberg_type(&field.field_type))
        .map(|(pos, _)| pos)
        .collect();
    if vector_positions.is_empty() {
        return Ok(batches);
    }
    let expected = Arc::new(schema_to_arrow_schema(schema)?);
    let mut out = Vec::with_capacity(batches.len());
    for batch in batches {
        if batch.num_columns() != expected.fields().len() {
            return Err(EngineError::internal(
                "data file batch has a different number of columns",
            ));
        }
        let mut cols: Vec<ArrayRef> = Vec::with_capacity(expected.fields().len());
        for (pos, field) in expected.fields().iter().enumerate() {
            if vector_positions.contains(&pos) {
                cols.push(to_storage_list(batch.column(pos), field, None)?);
            } else {
                cols.push(Arc::clone(batch.column(pos)));
            }
        }
        out.push(RecordBatch::try_new(expected.clone(), cols)?);
    }
    Ok(out)
}

/// Icebergから読んだバッチのベクトル列を `FixedSizeList<Float32>` に変換・検査する物理ノード。
#[derive(Debug)]
pub(crate) struct VectorReadExec {
    input: Arc<dyn ExecutionPlan>,
    schema: SchemaRef,
    conversions: Vec<(usize, Field)>,
    properties: Arc<PlanProperties>,
}

impl VectorReadExec {
    pub(crate) fn new(input: Arc<dyn ExecutionPlan>, schema: SchemaRef) -> VectorReadExec {
        let conversions = schema
            .fields()
            .iter()
            .enumerate()
            .filter(|(_, field)| matches!(field.data_type(), DataType::FixedSizeList(_, _)))
            .map(|(i, field)| (i, field.as_ref().clone()))
            .collect();
        let properties = Arc::new(
            input
                .properties()
                .as_ref()
                .clone()
                .with_eq_properties(EquivalenceProperties::new(Arc::clone(&schema))),
        );
        VectorReadExec {
            input,
            schema,
            conversions,
            properties,
        }
    }
}

impl DisplayAs for VectorReadExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("VectorReadExec")
    }
}

impl ExecutionPlan for VectorReadExec {
    fn name(&self) -> &str {
        "VectorReadExec"
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        &self.properties
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        vec![&self.input]
    }

    // 変換の前後で並び順を保証できるとは限らないため、保守的にデフォルトの
    // maintains_input_order=false のままにする（出力の順序情報も持たない）。
    // true にすると物理オプティマイザがソートをこのノードの下へ押し下げるのに、
    // 出力順序を広告しないため、上位の順序要件と矛盾する。

    fn with_new_children(
        self: Arc<Self>,
        mut children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> DFResult<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(VectorReadExec::new(
            children.swap_remove(0),
            Arc::clone(&self.schema),
        )))
    }

    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> DFResult<SendableRecordBatchStream> {
        let input = self.input.execute(partition, context)?;
        let schema = Arc::clone(&self.schema);
        let conversions = self.conversions.clone();
        let stream = input.map(move |batch| {
            let batch = batch?;
            let mut cols = batch.columns().to_vec();
            for (i, field) in &conversions {
                cols[*i] = align_read_column(batch.column(*i), field)
                    .map_err(|err| DataFusionError::External(Box::new(err)))?;
            }
            RecordBatch::try_new(Arc::clone(&schema), cols).map_err(DataFusionError::from)
        });
        Ok(Box::pin(RecordBatchStreamAdapter::new(
            Arc::clone(&self.schema),
            stream,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::iceberg_type_with_next_id;
    use datafusion::arrow::array::Int64Array;
    use iceberg::arrow::arrow_schema_to_schema;
    use iceberg::spec::{NestedField, Schema as IcebergSchemaBuilder};
    use shirokuma_core::vector::VectorType;

    fn vector_schema() -> IcebergSchema {
        let fields = vec![
            Arc::new(NestedField::optional(
                1,
                "ID",
                Type::Primitive(PrimitiveType::Long),
            )),
            Arc::new(NestedField::optional(
                2,
                "A",
                crate::types::vector_iceberg_type(3),
            )),
            Arc::new(NestedField::optional(
                4,
                "B",
                crate::types::vector_iceberg_type(5),
            )),
        ];
        IcebergSchemaBuilder::builder()
            .with_schema_id(1)
            .with_fields(fields)
            .build()
            .unwrap()
    }

    fn target_field() -> Field {
        let schema = vector_schema();
        let vectors = vectors_from_schema_and_types(
            &schema,
            &[
                ("A".into(), "VECTOR(FLOAT,3)".into()),
                ("B".into(), "VECTOR(FLOAT,5)".into()),
            ],
        )
        .unwrap();
        let arrow = arrow_schema_with_vectors(&schema, &vectors).unwrap();
        arrow.field(1).as_ref().clone()
    }

    fn fixed(values: Vec<Option<Vec<f32>>>, size: i32) -> ArrayRef {
        use datafusion::arrow::array::FixedSizeListBuilder;
        use datafusion::arrow::datatypes::Float32Type;
        let mut builder = FixedSizeListBuilder::new(
            datafusion::arrow::array::PrimitiveBuilder::<Float32Type>::new(),
            size,
        );
        for row in values {
            match row {
                Some(values) => {
                    for value in values {
                        builder.values().append_value(value);
                    }
                    builder.append(true);
                }
                None => {
                    for _ in 0..size {
                        builder.values().append_value(0.0);
                    }
                    builder.append(false);
                }
            }
        }
        Arc::new(builder.finish())
    }

    #[test]
    fn vector_declarations_match_ddl_validation() {
        for valid in [
            "VECTOR(FLOAT,1)",
            "vector(float, 4096)",
            " VECTOR ( FLOAT , 3 ) ",
        ] {
            assert!(crate::types::vector_dimension(valid).unwrap().is_some());
            assert!(crate::types::iceberg_type(valid).is_ok());
        }
        for invalid in [
            "VECTOR",
            "VECTOR()",
            "VECTOR(3)",
            "VECTOR(FLOAT)",
            "VECTOR(FLOAT,3,4)",
            "VECTOR(FLOAT,3.5)",
            "VECTOR(FLOAT,-3)",
        ] {
            assert_eq!(
                crate::types::iceberg_type(invalid).unwrap_err().code,
                ErrorCode::SyntaxError,
                "{invalid}"
            );
        }
        for invalid in ["VECTOR(DOUBLE,3)", "VECTOR(FLOAT,0)", "VECTOR(FLOAT,4097)"] {
            assert_eq!(
                crate::types::iceberg_type(invalid).unwrap_err().code,
                ErrorCode::InvalidParameterValue,
                "{invalid}"
            );
        }
    }

    #[test]
    fn vector_read_exec_does_not_advertise_input_order() {
        let schema = vector_schema();
        let vectors = vectors_from_schema_and_types(
            &schema,
            &[
                ("A".into(), "VECTOR(FLOAT,3)".into()),
                ("B".into(), "VECTOR(FLOAT,5)".into()),
            ],
        )
        .unwrap();
        let arrow = arrow_schema_with_vectors(&schema, &vectors).unwrap();
        let input = Arc::new(datafusion::physical_plan::empty::EmptyExec::new(
            Arc::clone(&arrow),
        )) as Arc<dyn ExecutionPlan>;
        let wrapped = VectorReadExec::new(input, arrow);
        assert_eq!(wrapped.maintains_input_order(), vec![false]);
        assert!(wrapped.properties().output_ordering().is_none());
    }

    #[test]
    fn vector_field_ids_are_unique_with_row_identity() {
        let mut next = 5;
        let mut fields: Vec<Arc<NestedField>> = vec![
            Arc::new(NestedField::optional(
                1,
                "ID",
                Type::Primitive(PrimitiveType::Long),
            )),
            Arc::new(NestedField::optional(
                2,
                "A",
                iceberg_type_with_next_id("VECTOR(FLOAT,3)", &mut next).unwrap(),
            )),
            Arc::new(NestedField::optional(
                3,
                "B",
                iceberg_type_with_next_id("VECTOR(FLOAT,2)", &mut next).unwrap(),
            )),
        ];
        let row_id = crate::row_identity::add_field(&mut fields);
        assert_eq!(row_id, 4);
        let schema = IcebergSchemaBuilder::builder()
            .with_fields(fields)
            .build()
            .unwrap();
        assert_eq!(schema.highest_field_id(), 6);
        let mut ids = vec![];
        for field in schema.as_struct().fields() {
            ids.push(field.id);
            if let Type::List(list) = field.field_type.as_ref() {
                ids.push(list.element_field.id);
            }
        }
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids, vec![1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn binding_validation_rejects_non_vector_or_optional_element_schema() {
        let good = vector_schema();
        assert_eq!(
            vectors_from_schema_and_types(&good, &[("A".into(), "VECTOR(FLOAT,3)".into())])
                .unwrap()[0]
                .dimension,
            3
        );
        assert_eq!(
            vectors_from_schema_and_types(&good, &[("A".into(), "VECTOR(FLOAT,4)".into())])
                .unwrap()[0]
                .dimension,
            4
        );
        assert!(
            vectors_from_schema_and_types(&good, &[("ID".into(), "VECTOR(FLOAT,3)".into())])
                .is_err()
        );

        let optional_element = IcebergSchemaBuilder::builder()
            .with_fields(vec![Arc::new(NestedField::optional(
                1,
                "A",
                Type::List(iceberg::spec::ListType::new(Arc::new(
                    NestedField::optional(2, "element", Type::Primitive(PrimitiveType::Float)),
                ))),
            ))])
            .build()
            .unwrap();
        assert!(
            vectors_from_schema_and_types(
                &optional_element,
                &[("A".into(), "VECTOR(FLOAT,3)".into())]
            )
            .is_err()
        );
    }

    #[test]
    fn write_and_read_conversions_validate_dimension_nulls_and_finite_values() {
        let target = target_field();
        let fixed_values = fixed(
            vec![Some(vec![1.0, 2.0, 3.0]), None, Some(vec![-1.0, 0.5, 0.0])],
            3,
        );
        let coerced = coerce_vector_array(&fixed_values, &target).unwrap();
        let DataType::FixedSizeList(child, 3) = coerced.data_type() else {
            panic!("expected FixedSizeList");
        };
        assert_eq!(
            child.metadata().get(FIELD_ID_KEY).map(String::as_str),
            Some("3")
        );
        let array = coerced
            .as_any()
            .downcast_ref::<FixedSizeListArray>()
            .unwrap();
        assert_eq!(array.len(), 3);
        assert!(!array.is_null(0));
        assert!(array.is_null(1));
        assert!(!array.is_null(2));

        let wrong = fixed(vec![Some(vec![1.0, 2.0])], 2);
        assert_eq!(
            coerce_vector_array(&wrong, &target).unwrap_err().code,
            ErrorCode::VectorDimensionMismatch
        );

        let non_finite = fixed(vec![Some(vec![1.0, f32::NAN, 0.0])], 3);
        assert_eq!(
            coerce_vector_array(&non_finite, &target).unwrap_err().code,
            ErrorCode::InvalidValueForType
        );
        let infinite = fixed(vec![Some(vec![1.0, f32::INFINITY, 0.0])], 3);
        assert_eq!(
            coerce_vector_array(&infinite, &target).unwrap_err().code,
            ErrorCode::InvalidValueForType
        );

        let mut builder = datafusion::arrow::array::ListBuilder::new(
            datafusion::arrow::array::Float32Builder::new(),
        );
        builder.values().append_value(1.0);
        builder.values().append_value(2.0);
        builder.append(true);
        builder.append(false);
        let short = Arc::new(builder.finish()) as ArrayRef;
        assert_eq!(
            coerce_vector_array(&short, &target).unwrap_err().code,
            ErrorCode::VectorDimensionMismatch
        );

        let mut with_null_element = datafusion::arrow::array::ListBuilder::new(
            datafusion::arrow::array::Float32Builder::new(),
        );
        with_null_element.values().append_value(1.0);
        with_null_element.values().append_null();
        with_null_element.values().append_value(3.0);
        with_null_element.append(true);
        let with_null_element = Arc::new(with_null_element.finish()) as ArrayRef;
        assert_eq!(
            coerce_vector_array(&with_null_element, &target)
                .unwrap_err()
                .code,
            ErrorCode::InvalidValueForType
        );

        let text =
            Arc::new(datafusion::arrow::array::StringArray::from(vec!["[1,2,3]"])) as ArrayRef;
        assert_eq!(
            coerce_vector_array(&text, &target).unwrap_err().code,
            ErrorCode::InvalidValueForType
        );
    }

    #[tokio::test]
    async fn iceberg_storage_lists_round_trip_fixed_size_vectors() {
        let schema = vector_schema();
        let vectors = vectors_from_schema_and_types(
            &schema,
            &[
                ("A".into(), "VECTOR(FLOAT,3)".into()),
                ("B".into(), "VECTOR(FLOAT,5)".into()),
            ],
        )
        .unwrap();
        let arrow = arrow_schema_with_vectors(&schema, &vectors).unwrap();
        let id = Arc::new(Int64Array::from(vec![10, 20])) as ArrayRef;
        let raw_a = fixed(
            vec![Some(vec![1.0, 0.0, 0.0]), Some(vec![0.0, 1.0, 0.0])],
            3,
        );
        let a = coerce_vector_array(&raw_a, arrow.field(1)).unwrap();
        let raw_b = fixed(vec![Some(vec![1.0, 2.0, 3.0, 4.0, 5.0]), None], 5);
        let b = coerce_vector_array(&raw_b, arrow.field(2)).unwrap();
        let batch = RecordBatch::try_new(arrow.clone(), vec![id, a, b]).unwrap();

        // Icebergの物理スキーマはlist<float>で保存される。
        let stored = normalize_write_batches(&schema, vec![batch.clone()]).unwrap();
        assert_eq!(stored.len(), 1);
        let stored_arrow = schema_to_arrow_schema(&schema).unwrap();
        assert_eq!(
            stored[0].schema().fields()[1].data_type(),
            stored_arrow.fields()[1].data_type()
        );
        assert!(matches!(stored[0].column(1).data_type(), DataType::List(_)));

        // 読み出しはListを束縛の次元のFixedSizeListへ戻し、値を検証する。
        let read = coerce_vector_array(stored[0].column(1), arrow.field(1)).unwrap();
        let DataType::FixedSizeList(_, 3) = read.data_type() else {
            panic!("expected FixedSizeList");
        };
        let fixed_read = read.as_any().downcast_ref::<FixedSizeListArray>().unwrap();
        let values = fixed_read
            .values()
            .as_any()
            .downcast_ref::<Float32Array>()
            .unwrap();
        assert_eq!(values.values(), &[1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);

        // 物理スキーマからArrowを作り直しても、要素フィールドIDは保持される。
        let rebuilt = arrow_schema_to_schema(&stored[0].schema()).unwrap();
        assert_eq!(rebuilt.highest_field_id(), 5);
        let Type::List(list) = rebuilt.as_struct().fields()[1].field_type.as_ref() else {
            panic!("expected list");
        };
        assert!(list.element_field.required);
        assert!(matches!(
            list.element_field.field_type.as_ref(),
            Type::Primitive(PrimitiveType::Float)
        ));
        assert_eq!(VectorType::new(3).unwrap().dimension(), 3);
    }
}
