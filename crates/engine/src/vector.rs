//! `VECTOR(FLOAT, n)` のキャストと演算（仕様書 §9.14.2、[docs/spec/vector-search.md]）。
//!
//! SQL の `CAST(... AS VECTOR(FLOAT, n))` / `::VECTOR(FLOAT, n)` を、JSON 配列の
//! 文字列から `FixedSizeList<Float32>` を作る内部 UDF へ AST で置き換える。演算の
//! 3 関数は Iceberg の `List` / `LargeList` と `FixedSizeList` を混在して受け取り、
//! SQL NULL を伝播し、次元不一致・ゼロノルム等のエラーコードを保つ。

use std::ops::ControlFlow;
use std::sync::Arc;

use datafusion::arrow::array::{
    Array, ArrayRef, FixedSizeListArray, Float32Array, Float32Builder, Float64Array,
    LargeListArray, ListArray, StringArray,
};
use datafusion::arrow::buffer::NullBuffer;
use datafusion::arrow::compute::cast;
use datafusion::arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::{Result as DFResult, ScalarValue};
use datafusion::error::DataFusionError;
use datafusion::logical_expr::{
    ColumnarValue, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature,
    TypeSignature, Volatility,
};
use datafusion::prelude::SessionContext;
use datafusion::sql::parser::Statement as DFStatement;
use datafusion::sql::sqlparser::ast::{
    self, CastKind, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, ObjectName,
    ObjectNamePart, VisitMut, VisitorMut,
};
use datafusion::sql::sqlparser::dialect::SnowflakeDialect;
use datafusion::sql::sqlparser::parser::Parser;

use shirokuma_core::vector::{VectorFunction, VectorType};

use crate::error::{EngineError, ErrorCode, Result};
use crate::variant::{Json, parse as parse_json};

const INTERNAL_CAST: &str = "__lh_vector_cast";
const INTERNAL_PREFIX: &str = "__LH_VECTOR_";
const VECTOR_ELEMENT_ERROR: &str =
    "VECTOR elements must be finite FLOAT values; NULL is not allowed.";

fn core_error(err: shirokuma_core::Error) -> EngineError {
    EngineError::new(err.code, err.message)
}

fn df_error(err: EngineError) -> DataFusionError {
    DataFusionError::External(Box::new(err))
}

fn core_df_error(err: shirokuma_core::Error) -> DataFusionError {
    df_error(core_error(err))
}

fn invalid_value(message: impl Into<String>) -> EngineError {
    EngineError::new(ErrorCode::InvalidValueForType, message)
}

fn dimension_mismatch(left: usize, right: usize) -> EngineError {
    EngineError::new(
        ErrorCode::VectorDimensionMismatch,
        format!("VECTOR dimension mismatch: expected matching dimensions, got {left} and {right}."),
    )
}

fn vector_data_type(dimension: u32) -> DataType {
    DataType::FixedSizeList(
        Arc::new(Field::new("item", DataType::Float32, false)),
        dimension as i32,
    )
}

fn object_name_parts(name: &ObjectName) -> Option<Vec<String>> {
    name.0
        .iter()
        .map(|part| match part {
            ObjectNamePart::Identifier(ident) => Some(ident.value.clone()),
            ObjectNamePart::Function(_) => None,
        })
        .collect()
}

/// `VECTOR(FLOAT, n)` なら次元を返す。別の型なら `None`。VECTOR の不正な宣言はエラー。
fn vector_dimension(data_type: &ast::DataType) -> Result<Option<u32>> {
    let ast::DataType::Custom(name, modifiers) = data_type else {
        return Ok(None);
    };
    let Some(parts) = object_name_parts(name) else {
        return Ok(None);
    };
    if parts.len() != 1 || !parts[0].eq_ignore_ascii_case("VECTOR") {
        return Ok(None);
    }
    let invalid = || EngineError::syntax(format!("invalid type: {data_type}"));
    if modifiers.len() != 2 || !modifiers[0].trim().eq_ignore_ascii_case("FLOAT") {
        return Err(invalid());
    }
    let raw_dimension = modifiers[1].trim();
    if raw_dimension.is_empty() || !raw_dimension.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    let dimension: u32 = raw_dimension.parse().map_err(|_| invalid())?;
    let vector_type = VectorType::new(dimension).map_err(core_error)?;
    Ok(Some(vector_type.dimension()))
}

fn is_internal_function(name: &ObjectName) -> bool {
    object_name_parts(name).is_some_and(|parts| {
        parts
            .last()
            .is_some_and(|part| part.to_ascii_uppercase().starts_with(INTERNAL_PREFIX))
    })
}

struct RejectInternal;

impl VisitorMut for RejectInternal {
    type Break = EngineError;

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<EngineError> {
        if let Expr::Function(function) = expr
            && is_internal_function(&function.name)
        {
            return ControlFlow::Break(EngineError::syntax(
                "Internal VECTOR function cannot be called directly.",
            ));
        }
        ControlFlow::Continue(())
    }
}

struct VectorCastRewriter;

impl VisitorMut for VectorCastRewriter {
    type Break = EngineError;

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<EngineError> {
        let Expr::Cast {
            kind,
            expr: inner,
            data_type,
            ..
        } = expr
        else {
            return ControlFlow::Continue(());
        };
        let dimension = match vector_dimension(data_type) {
            Ok(Some(dimension)) => dimension,
            Ok(None) => return ControlFlow::Continue(()),
            Err(err) => return ControlFlow::Break(err),
        };
        if !matches!(kind, CastKind::Cast | CastKind::DoubleColon) {
            return ControlFlow::Break(EngineError::unsupported(
                "VECTOR casts support CAST and :: only.",
            ));
        }
        match vector_cast_call((**inner).clone(), dimension) {
            Ok(call) => {
                *expr = call;
                ControlFlow::Continue(())
            }
            Err(err) => ControlFlow::Break(err),
        }
    }
}

/// Build the internal call without interpolating the user expression into SQL text.
fn vector_cast_call(inner: Expr, dimension: u32) -> Result<Expr> {
    let sql = format!("{INTERNAL_CAST}(NULL, {dimension})");
    let internal = || EngineError::internal("Failed to build VECTOR cast.");
    let mut parser = Parser::new(&SnowflakeDialect {})
        .try_with_sql(&sql)
        .map_err(|_| internal())?;
    let mut call = parser.parse_expr().map_err(|_| internal())?;
    let Expr::Function(function) = &mut call else {
        return Err(internal());
    };
    let FunctionArguments::List(list) = &mut function.args else {
        return Err(internal());
    };
    if list.args.len() != 2 {
        return Err(internal());
    }
    list.args[0] = FunctionArg::Unnamed(FunctionArgExpr::Expr(inner));
    Ok(call)
}

fn rewrite_node<T: VisitMut>(node: &mut T) -> Result<()> {
    if let ControlFlow::Break(err) = node.visit(&mut RejectInternal) {
        return Err(err);
    }
    if let ControlFlow::Break(err) = node.visit(&mut VectorCastRewriter) {
        return Err(err);
    }
    Ok(())
}

pub(crate) fn rewrite_expr(expr: &mut Expr) -> Result<()> {
    rewrite_node(expr)
}

pub(crate) fn rewrite_statement(stmt: &mut DFStatement) -> Result<()> {
    match stmt {
        DFStatement::Statement(statement) => rewrite_node(statement),
        // `explain::explain` rewrites the inner query once. Here only reject
        // direct calls to the generated functions.
        DFStatement::Explain(explain) => {
            if let DFStatement::Statement(statement) = explain.statement.as_mut()
                && let ControlFlow::Break(err) = statement.visit(&mut RejectInternal)
            {
                return Err(err);
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn parse_vector_value(text: &str, dimension: u32) -> Result<Vec<f32>> {
    let value = parse_json(text)
        .map_err(|_| invalid_value("Invalid VECTOR value: expected a JSON array of numbers."))?;
    let Json::Array(items) = value else {
        return Err(invalid_value(
            "Invalid VECTOR value: expected a JSON array of numbers.",
        ));
    };
    let mut values = Vec::with_capacity(items.len());
    for item in items {
        let Json::Number(raw) = item else {
            return Err(invalid_value(
                "Invalid VECTOR value: elements must be finite FLOAT numbers.",
            ));
        };
        let number: f64 = raw
            .parse()
            .map_err(|_| invalid_value("Invalid VECTOR value: invalid number."))?;
        if !number.is_finite() {
            return Err(invalid_value(VECTOR_ELEMENT_ERROR));
        }
        let element = number as f32;
        if !element.is_finite() {
            return Err(invalid_value(VECTOR_ELEMENT_ERROR));
        }
        values.push(element);
    }
    let vector_type = VectorType::new(dimension).map_err(core_error)?;
    vector_type.validate(&values).map_err(core_error)?;
    Ok(values)
}

fn dimension_scalar(scalar: Option<&ScalarValue>) -> Result<u32> {
    let value = match scalar {
        Some(ScalarValue::Int8(Some(v))) => i64::from(*v),
        Some(ScalarValue::Int16(Some(v))) => i64::from(*v),
        Some(ScalarValue::Int32(Some(v))) => i64::from(*v),
        Some(ScalarValue::Int64(Some(v))) => *v,
        Some(ScalarValue::UInt8(Some(v))) => i64::from(*v),
        Some(ScalarValue::UInt16(Some(v))) => i64::from(*v),
        Some(ScalarValue::UInt32(Some(v))) => i64::from(*v),
        Some(ScalarValue::UInt64(Some(v))) => {
            i64::try_from(*v).map_err(|_| EngineError::internal("Invalid VECTOR dimension."))?
        }
        _ => {
            return Err(EngineError::internal(
                "VECTOR cast requires a literal dimension.",
            ));
        }
    };
    u32::try_from(value).map_err(|_| EngineError::internal("Invalid VECTOR dimension."))
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct VectorCastFn {
    aliases: Vec<String>,
    signature: Signature,
}

impl VectorCastFn {
    fn new() -> Self {
        Self {
            aliases: vec![INTERNAL_CAST.to_ascii_uppercase()],
            signature: Signature::one_of(vec![TypeSignature::Any(2)], Volatility::Immutable),
        }
    }
}

impl ScalarUDFImpl for VectorCastFn {
    fn name(&self) -> &str {
        INTERNAL_CAST
    }

    fn aliases(&self) -> &[String] {
        &self.aliases
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> DFResult<DataType> {
        Err(DataFusionError::Internal(
            "VECTOR cast return type requires its dimension".into(),
        ))
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> DFResult<FieldRef> {
        let scalar = args.scalar_arguments.get(1).and_then(|value| *value);
        let dimension = dimension_scalar(scalar).map_err(df_error)?;
        let vector_type = VectorType::new(dimension).map_err(core_df_error)?;
        Ok(Arc::new(Field::new(
            self.name(),
            vector_data_type(vector_type.dimension()),
            true,
        )))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DFResult<ColumnarValue> {
        let DataType::FixedSizeList(field, size) = args.return_field.data_type().clone() else {
            return Err(DataFusionError::Internal(
                "VECTOR cast has an invalid return type".into(),
            ));
        };
        let dimension = u32::try_from(size)
            .map_err(|_| DataFusionError::Internal("Invalid VECTOR dimension".into()))?;
        let is_scalar = matches!(args.args[0], ColumnarValue::Scalar(_));
        let array = match &args.args[0] {
            ColumnarValue::Array(array) => Arc::clone(array),
            ColumnarValue::Scalar(scalar) => scalar.to_array()?,
        };
        let text = cast(&array, &DataType::Utf8)?;
        let strings = text
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| df_error(invalid_value("Invalid VECTOR value.")))?;
        let width = dimension as usize;
        let mut builder = Float32Builder::with_capacity(strings.len().saturating_mul(width));
        let mut valid = Vec::with_capacity(strings.len());
        let mut has_null = false;
        for i in 0..strings.len() {
            if strings.is_null(i) {
                valid.push(false);
                has_null = true;
                builder.append_value_n(0.0, width);
            } else {
                let values = parse_vector_value(strings.value(i), dimension).map_err(df_error)?;
                builder.append_slice(&values);
                valid.push(true);
            }
        }
        let nulls = has_null.then(|| NullBuffer::from(valid));
        let values = builder.finish();
        let fixed = FixedSizeListArray::try_new(field, dimension as i32, Arc::new(values), nulls)
            .map_err(|err| df_error(EngineError::from(err)))?;
        if is_scalar {
            let scalar = ScalarValue::try_from_array(&fixed, 0)?;
            Ok(ColumnarValue::Scalar(scalar))
        } else {
            Ok(ColumnarValue::Array(Arc::new(fixed)))
        }
    }
}

#[derive(Clone, Copy)]
enum Metric {
    InnerProduct,
    L2Distance,
    CosineSimilarity,
}

impl Metric {
    fn from_function(function: VectorFunction) -> Self {
        match function {
            VectorFunction::InnerProduct => Metric::InnerProduct,
            VectorFunction::L2Distance => Metric::L2Distance,
            VectorFunction::CosineSimilarity => Metric::CosineSimilarity,
        }
    }

    #[inline]
    fn compute(self, left: &[f32], right: &[f32]) -> Result<f64> {
        match self {
            Metric::InnerProduct => {
                let mut sum = 0.0f64;
                for (a, b) in left.iter().zip(right) {
                    sum += f64::from(*a) * f64::from(*b);
                }
                Ok(sum)
            }
            Metric::L2Distance => {
                let mut sum = 0.0f64;
                for (a, b) in left.iter().zip(right) {
                    let diff = f64::from(*a) - f64::from(*b);
                    sum += diff * diff;
                }
                Ok(sum.sqrt())
            }
            Metric::CosineSimilarity => {
                let mut dot = 0.0f64;
                let mut left_norm = 0.0f64;
                let mut right_norm = 0.0f64;
                for (a, b) in left.iter().zip(right) {
                    let a = f64::from(*a);
                    let b = f64::from(*b);
                    dot += a * b;
                    left_norm += a * a;
                    right_norm += b * b;
                }
                if left_norm == 0.0 || right_norm == 0.0 {
                    return Err(invalid_value(
                        "VECTOR_COSINE_SIMILARITY is undefined for a zero vector.",
                    ));
                }
                Ok(dot / (left_norm.sqrt() * right_norm.sqrt()))
            }
        }
    }
}

fn function_lower_name(function: VectorFunction) -> &'static str {
    match function {
        VectorFunction::InnerProduct => "vector_inner_product",
        VectorFunction::L2Distance => "vector_l2_distance",
        VectorFunction::CosineSimilarity => "vector_cosine_similarity",
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct VectorMetricFn {
    function: VectorFunction,
    aliases: Vec<String>,
    signature: Signature,
}

impl VectorMetricFn {
    fn new(function: VectorFunction) -> Self {
        Self {
            function,
            aliases: vec![function.name().to_string()],
            signature: Signature::one_of(vec![TypeSignature::Any(2)], Volatility::Immutable),
        }
    }
}

impl ScalarUDFImpl for VectorMetricFn {
    fn name(&self) -> &str {
        function_lower_name(self.function)
    }

    fn aliases(&self) -> &[String] {
        &self.aliases
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> DFResult<DataType> {
        Ok(DataType::Float64)
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DFResult<ColumnarValue> {
        let left = VectorArg::from_columnar(&args.args[0]).map_err(df_error)?;
        let right = VectorArg::from_columnar(&args.args[1]).map_err(df_error)?;
        if let (Some(left_dim), Some(right_dim)) = (left.known_dim(), right.known_dim())
            && left_dim != right_dim
        {
            return Err(df_error(dimension_mismatch(left_dim, right_dim)));
        }
        let metric = Metric::from_function(self.function);
        let both_scalar = matches!(
            (&args.args[0], &args.args[1]),
            (ColumnarValue::Scalar(_), ColumnarValue::Scalar(_))
        );
        if both_scalar {
            let value = match (left.row(0), right.row(0)) {
                (Some(a), Some(b)) => {
                    if a.len() != b.len() {
                        return Err(df_error(dimension_mismatch(a.len(), b.len())));
                    }
                    Some(metric.compute(a, b).map_err(df_error)?)
                }
                _ => None,
            };
            return Ok(ColumnarValue::Scalar(ScalarValue::Float64(value)));
        }
        let len = match (left.array_len(), right.array_len()) {
            (Some(a), Some(b)) if a != b => {
                return Err(DataFusionError::Internal(
                    "VECTOR function arguments have different lengths".into(),
                ));
            }
            (Some(a), _) => a,
            (_, Some(b)) => b,
            (None, None) => 1,
        };
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            let value = match (left.row(i), right.row(i)) {
                (Some(a), Some(b)) => {
                    if a.len() != b.len() {
                        return Err(df_error(dimension_mismatch(a.len(), b.len())));
                    }
                    Some(metric.compute(a, b).map_err(df_error)?)
                }
                _ => None,
            };
            out.push(value);
        }
        Ok(ColumnarValue::Array(Arc::new(Float64Array::from(out))))
    }
}

enum VectorArg<'a> {
    Fixed {
        array: &'a FixedSizeListArray,
        values: &'a Float32Array,
        dimension: usize,
    },
    List {
        array: &'a ListArray,
        values: &'a Float32Array,
        offsets: &'a [i32],
    },
    LargeList {
        array: &'a LargeListArray,
        values: &'a Float32Array,
        offsets: &'a [i64],
    },
    NullArray {
        len: usize,
    },
    Scalar {
        values: Vec<f32>,
    },
    ScalarNull {
        dimension: Option<usize>,
    },
}

fn validate_elements(values: &Float32Array, start: usize, len: usize) -> Result<()> {
    let end = start
        .checked_add(len)
        .filter(|end| *end <= values.len())
        .ok_or_else(|| invalid_value("Invalid VECTOR list offsets."))?;
    for i in start..end {
        if values.is_null(i) || !values.value(i).is_finite() {
            return Err(invalid_value(VECTOR_ELEMENT_ERROR));
        }
    }
    Ok(())
}

impl<'a> VectorArg<'a> {
    fn from_columnar(value: &'a ColumnarValue) -> Result<Self> {
        match value {
            ColumnarValue::Array(array) => Self::from_array(array),
            ColumnarValue::Scalar(scalar) => Self::from_scalar(scalar),
        }
    }

    fn from_array(array: &'a ArrayRef) -> Result<Self> {
        match array.data_type() {
            DataType::FixedSizeList(field, size) => {
                if field.data_type() != &DataType::Float32 || *size <= 0 {
                    return Err(invalid_value(
                        "VECTOR functions require List/LargeList/FixedSizeList<Float32> values.",
                    ));
                }
                let list = array
                    .as_any()
                    .downcast_ref::<FixedSizeListArray>()
                    .ok_or_else(|| invalid_value("Invalid VECTOR array."))?;
                let values = list
                    .values()
                    .as_any()
                    .downcast_ref::<Float32Array>()
                    .ok_or_else(|| invalid_value("Invalid VECTOR element type."))?;
                let dimension = *size as usize;
                for i in 0..list.len() {
                    if !list.is_null(i) {
                        validate_elements(values, i * dimension, dimension)?;
                    }
                }
                Ok(VectorArg::Fixed {
                    array: list,
                    values,
                    dimension,
                })
            }
            DataType::List(field) => {
                if field.data_type() != &DataType::Float32 {
                    return Err(invalid_value(
                        "VECTOR functions require List/LargeList/FixedSizeList<Float32> values.",
                    ));
                }
                let list = array
                    .as_any()
                    .downcast_ref::<ListArray>()
                    .ok_or_else(|| invalid_value("Invalid VECTOR array."))?;
                let values = list
                    .values()
                    .as_any()
                    .downcast_ref::<Float32Array>()
                    .ok_or_else(|| invalid_value("Invalid VECTOR element type."))?;
                let offsets = list.value_offsets();
                for i in 0..list.len() {
                    if !list.is_null(i) {
                        let start = offsets[i] as usize;
                        let end = offsets[i + 1] as usize;
                        validate_elements(values, start, end - start)?;
                    }
                }
                Ok(VectorArg::List {
                    array: list,
                    values,
                    offsets,
                })
            }
            DataType::LargeList(field) => {
                if field.data_type() != &DataType::Float32 {
                    return Err(invalid_value(
                        "VECTOR functions require List/LargeList/FixedSizeList<Float32> values.",
                    ));
                }
                let list = array
                    .as_any()
                    .downcast_ref::<LargeListArray>()
                    .ok_or_else(|| invalid_value("Invalid VECTOR array."))?;
                let values = list
                    .values()
                    .as_any()
                    .downcast_ref::<Float32Array>()
                    .ok_or_else(|| invalid_value("Invalid VECTOR element type."))?;
                let offsets = list.value_offsets();
                for i in 0..list.len() {
                    if !list.is_null(i) {
                        let start = usize::try_from(offsets[i])
                            .map_err(|_| invalid_value("Invalid VECTOR list offsets."))?;
                        let end = usize::try_from(offsets[i + 1])
                            .map_err(|_| invalid_value("Invalid VECTOR list offsets."))?;
                        validate_elements(values, start, end - start)?;
                    }
                }
                Ok(VectorArg::LargeList {
                    array: list,
                    values,
                    offsets,
                })
            }
            DataType::Null => Ok(VectorArg::NullArray { len: array.len() }),
            _ => Err(invalid_value(
                "VECTOR functions require List/LargeList/FixedSizeList<Float32> values.",
            )),
        }
    }

    fn from_scalar(scalar: &ScalarValue) -> Result<Self> {
        match scalar {
            ScalarValue::Null => Ok(VectorArg::ScalarNull { dimension: None }),
            ScalarValue::FixedSizeList(array) => {
                let DataType::FixedSizeList(field, size) = array.data_type() else {
                    return Err(invalid_value("Invalid VECTOR scalar."));
                };
                if field.data_type() != &DataType::Float32 || *size <= 0 {
                    return Err(invalid_value(
                        "VECTOR functions require List/LargeList/FixedSizeList<Float32> values.",
                    ));
                }
                let dimension = *size as usize;
                if array.len() == 0 || array.is_null(0) {
                    return Ok(VectorArg::ScalarNull {
                        dimension: Some(dimension),
                    });
                }
                let values = array
                    .values()
                    .as_any()
                    .downcast_ref::<Float32Array>()
                    .ok_or_else(|| invalid_value("Invalid VECTOR element type."))?;
                validate_elements(values, 0, dimension)?;
                Ok(VectorArg::Scalar {
                    values: values.values()[..dimension].to_vec(),
                })
            }
            ScalarValue::List(array) => {
                let DataType::List(field) = array.data_type() else {
                    return Err(invalid_value("Invalid VECTOR scalar."));
                };
                if field.data_type() != &DataType::Float32 {
                    return Err(invalid_value(
                        "VECTOR functions require List/LargeList/FixedSizeList<Float32> values.",
                    ));
                }
                if array.len() == 0 || array.is_null(0) {
                    return Ok(VectorArg::ScalarNull { dimension: None });
                }
                let values = array
                    .values()
                    .as_any()
                    .downcast_ref::<Float32Array>()
                    .ok_or_else(|| invalid_value("Invalid VECTOR element type."))?;
                let offsets = array.value_offsets();
                let start = offsets[0] as usize;
                let end = offsets[1] as usize;
                validate_elements(values, start, end - start)?;
                Ok(VectorArg::Scalar {
                    values: values.values()[start..end].to_vec(),
                })
            }
            ScalarValue::LargeList(array) => {
                let DataType::LargeList(field) = array.data_type() else {
                    return Err(invalid_value("Invalid VECTOR scalar."));
                };
                if field.data_type() != &DataType::Float32 {
                    return Err(invalid_value(
                        "VECTOR functions require List/LargeList/FixedSizeList<Float32> values.",
                    ));
                }
                if array.len() == 0 || array.is_null(0) {
                    return Ok(VectorArg::ScalarNull { dimension: None });
                }
                let values = array
                    .values()
                    .as_any()
                    .downcast_ref::<Float32Array>()
                    .ok_or_else(|| invalid_value("Invalid VECTOR element type."))?;
                let offsets = array.value_offsets();
                let start = usize::try_from(offsets[0])
                    .map_err(|_| invalid_value("Invalid VECTOR list offsets."))?;
                let end = usize::try_from(offsets[1])
                    .map_err(|_| invalid_value("Invalid VECTOR list offsets."))?;
                validate_elements(values, start, end - start)?;
                Ok(VectorArg::Scalar {
                    values: values.values()[start..end].to_vec(),
                })
            }
            _ => Err(invalid_value(
                "VECTOR functions require List/LargeList/FixedSizeList<Float32> values.",
            )),
        }
    }

    fn array_len(&self) -> Option<usize> {
        match self {
            VectorArg::Fixed { array, .. } => Some(array.len()),
            VectorArg::List { array, .. } => Some(array.len()),
            VectorArg::LargeList { array, .. } => Some(array.len()),
            VectorArg::NullArray { len } => Some(*len),
            VectorArg::Scalar { .. } | VectorArg::ScalarNull { .. } => None,
        }
    }

    fn known_dim(&self) -> Option<usize> {
        match self {
            VectorArg::Fixed { dimension, .. } => Some(*dimension),
            VectorArg::Scalar { values } => Some(values.len()),
            VectorArg::ScalarNull { dimension } => *dimension,
            _ => None,
        }
    }

    #[inline]
    fn row(&self, i: usize) -> Option<&[f32]> {
        match self {
            VectorArg::Fixed {
                array,
                values,
                dimension,
            } => {
                if array.is_null(i) {
                    None
                } else {
                    let start = i * *dimension;
                    Some(&values.values()[start..start + *dimension])
                }
            }
            VectorArg::List {
                array,
                values,
                offsets,
                ..
            } => {
                if array.is_null(i) {
                    None
                } else {
                    let start = offsets[i] as usize;
                    let end = offsets[i + 1] as usize;
                    Some(&values.values()[start..end])
                }
            }
            VectorArg::LargeList {
                array,
                values,
                offsets,
            } => {
                if array.is_null(i) {
                    None
                } else {
                    let start = offsets[i] as usize;
                    let end = offsets[i + 1] as usize;
                    Some(&values.values()[start..end])
                }
            }
            VectorArg::NullArray { .. } => None,
            VectorArg::Scalar { values } => Some(values),
            VectorArg::ScalarNull { .. } => None,
        }
    }
}

pub fn register(ctx: &SessionContext) {
    for function in VectorFunction::ALL {
        ctx.register_udf(ScalarUDF::new_from_impl(VectorMetricFn::new(*function)));
    }
    ctx.register_udf(ScalarUDF::new_from_impl(VectorCastFn::new()));
}

#[cfg(test)]
mod tests {
    use super::*;

    use datafusion::arrow::array::Float32Array;
    use datafusion::prelude::SessionConfig;
    use datafusion::sql::parser::DFParser;

    fn rewrite_sql(sql: &str) -> Result<String> {
        let mut statements = DFParser::parse_sql_with_dialect(sql, &SnowflakeDialect {})?;
        if statements.len() != 1 {
            return Err(EngineError::syntax("expected one statement"));
        }
        let mut statement = statements.pop_front().unwrap();
        rewrite_statement(&mut statement)?;
        Ok(statement.to_string())
    }

    fn test_session() -> SessionContext {
        let mut config = SessionConfig::new().with_information_schema(false);
        config.options_mut().sql_parser.enable_ident_normalization = false;
        let ctx = SessionContext::new_with_config(config);
        register(&ctx);
        ctx
    }

    #[test]
    fn rewrite_turns_cast_and_double_colon_into_internal_call() {
        for sql in [
            "SELECT CAST('[1,0,0]' AS VECTOR(FLOAT,3))",
            "SELECT '[1,0,0]'::VECTOR(FLOAT,3)",
        ] {
            let rewritten = rewrite_sql(sql).unwrap();
            let upper = rewritten.to_ascii_uppercase();
            assert!(upper.contains("__LH_VECTOR_CAST"), "{rewritten}");
            assert!(!upper.contains("VECTOR(FLOAT"), "{rewritten}");
        }
    }

    #[test]
    fn rewrite_rejects_invalid_declarations_and_try_cast() {
        for sql in [
            "SELECT '[1,0]'::VECTOR(FLOAT,0)",
            "SELECT '[1,0]'::VECTOR(FLOAT,4097)",
            "SELECT '[1,0]'::VECTOR(DOUBLE,2)",
            "SELECT '[1,0]'::VECTOR(FLOAT)",
            "SELECT '[1,0]'::VECTOR(FLOAT,2,3)",
            "SELECT '[1,0]'::VECTOR",
        ] {
            let err = rewrite_sql(sql).unwrap_err();
            assert!(
                matches!(
                    err.code,
                    ErrorCode::SyntaxError | ErrorCode::InvalidParameterValue
                ),
                "{sql}: {err}"
            );
        }
        let err = rewrite_sql("SELECT TRY_CAST('[1,0,0]' AS VECTOR(FLOAT,3))").unwrap_err();
        assert_eq!(err.code, ErrorCode::FeatureNotSupported);
    }

    #[test]
    fn rewrite_rejects_direct_internal_function_calls() {
        for sql in [
            "SELECT __lh_vector_cast('[1,0,0]', 3)",
            "SELECT \"__LH_VECTOR_CAST\"('[1,0,0]', 3)",
            "SELECT * FROM (SELECT __lh_vector_cast('[1,0,0]', 3) AS V)",
            "SELECT UPPER(__lh_vector_cast('[1,0,0]', 3))",
            "SELECT __lh_vector_other('[1,0,0]', 3)",
            "EXPLAIN SELECT __lh_vector_cast('[1,0,0]', 3)",
            "EXPLAIN ANALYZE SELECT __lh_vector_cast('[1,0,0]', 3)",
        ] {
            let err = rewrite_sql(sql).unwrap_err();
            assert_eq!(err.code, ErrorCode::SyntaxError, "{sql}: {err}");
        }
        assert!(rewrite_sql("SELECT CAST('[1,0,0]' AS VECTOR(FLOAT,3))").is_ok());
    }

    #[test]
    fn rewrite_leaves_explain_cast_for_the_explain_rewriter() {
        for sql in [
            "EXPLAIN SELECT CAST('[1,0,0]' AS VECTOR(FLOAT,3))",
            "EXPLAIN ANALYZE SELECT CAST('[1,0,0]' AS VECTOR(FLOAT,3))",
        ] {
            let rewritten = rewrite_sql(sql).unwrap();
            let upper = rewritten.to_ascii_uppercase();
            assert!(upper.contains("VECTOR(FLOAT"), "{rewritten}");
            assert!(!upper.contains("__LH_VECTOR_CAST"), "{rewritten}");
        }
    }

    #[tokio::test]
    async fn rewritten_cast_executes_and_preserves_error_codes() {
        let ctx = test_session();
        for sql in [
            "SELECT CAST('[1,0.5,-2]' AS VECTOR(FLOAT,3))",
            "SELECT '[1,0.5,-2]'::VECTOR(FLOAT,3)",
        ] {
            let rewritten = rewrite_sql(sql).unwrap();
            let batches = ctx.sql(&rewritten).await.unwrap().collect().await.unwrap();
            let column = batches[0].column(0);
            let DataType::FixedSizeList(field, 3) = column.data_type() else {
                panic!("expected FixedSizeList, got {}", column.data_type());
            };
            assert_eq!(field.data_type(), &DataType::Float32);
            assert!(!field.is_nullable());
            let array = column
                .as_any()
                .downcast_ref::<FixedSizeListArray>()
                .unwrap();
            let values = array
                .values()
                .as_any()
                .downcast_ref::<Float32Array>()
                .unwrap();
            assert_eq!(values.values(), &[1.0, 0.5, -2.0]);
        }

        let rewritten = rewrite_sql("SELECT CAST(NULL AS VECTOR(FLOAT,3))").unwrap();
        let batches = ctx.sql(&rewritten).await.unwrap().collect().await.unwrap();
        assert!(matches!(
            batches[0].column(0).data_type(),
            DataType::FixedSizeList(_, 3)
        ));
        assert!(batches[0].column(0).is_null(0));

        let rewritten = rewrite_sql("SELECT '[1,0]'::VECTOR(FLOAT,3)").unwrap();
        let err = ctx
            .sql(&rewritten)
            .await
            .unwrap()
            .collect()
            .await
            .unwrap_err();
        assert_eq!(
            EngineError::from(err).code,
            ErrorCode::VectorDimensionMismatch
        );

        let rewritten = rewrite_sql("SELECT CAST('[1,null,0]' AS VECTOR(FLOAT,3))").unwrap();
        let err = ctx
            .sql(&rewritten)
            .await
            .unwrap()
            .collect()
            .await
            .unwrap_err();
        assert_eq!(EngineError::from(err).code, ErrorCode::InvalidValueForType);
    }
}
