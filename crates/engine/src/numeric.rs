//! 数値演算の規則（仕様書 §10.2）をDataFusionの論理プランに入れる解析規則。
//!
//! - `SUM(整数)` は `NUMBER(38,0)`（`decimal(38,0)`）を返し、64ビットを超える合計でもあふれない。
//! - `AVG(整数)` と整数の除算 `/` は `NUMBER(38,6)` を返す。
//! - 整数の `+`・`-`・`*` のあふれはエラー。DataFusionの物理プランは既定で折り返す（ラップアラウンド）ので、
//!   あふれを検査する関数（Arrowのchecked演算）に置き換える。
//!
//! 書き換えた式は元の名前で別名を付け、上のノードからの参照を保つ。型が変わるので、各ノードのスキーマを作り直す。

use std::sync::Arc;
mod shared;

use datafusion::arrow::compute::kernels::numeric;
use datafusion::arrow::datatypes::{DataType, FieldRef};
use datafusion::common::datatype::DataTypeExt;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{DFSchema, Result};
use datafusion::config::ConfigOptions;
use datafusion::error::DataFusionError;
use datafusion::logical_expr::WindowFunctionDefinition;
use datafusion::logical_expr::expr::AggregateFunction;
use datafusion::logical_expr::planner::TypePlanner;
use datafusion::logical_expr::{
    Aggregate, BinaryExpr, Cast, Expr, ExprSchemable, LogicalPlan, Operator,
};
use datafusion::logical_expr::{
    ColumnarValue, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility,
};
use datafusion::optimizer::AnalyzerRule;
use datafusion::sql::sqlparser::ast::{DataType as SqlDataType, ExactNumberInfo, ObjectNamePart};

use crate::error::EngineError;

pub const SUM_TYPE: DataType = DataType::Decimal128(38, 0);
pub const FRACTION_TYPE: DataType = DataType::Decimal128(38, 6);

/// `AVG(整数)` の引数の型。DataFusionの `AVG(decimal(p,s))` は `decimal(p+4, s+4)` を返すので、
/// `decimal(34,2)` にすると結果がちょうど `decimal(38,6)` になる（外側の型変換が要らず、ウィンドウ関数でも使える）。
/// 64ビット整数は19桁なので、整数部32桁に収まる。
pub const AVG_ARG_TYPE: DataType = DataType::Decimal128(34, 2);

fn invalid_decimal_type(sql_type: &SqlDataType) -> DataFusionError {
    DataFusionError::External(Box::new(EngineError::syntax(format!(
        "invalid precision or scale: {sql_type}"
    ))))
}

fn is_number_name(name: &datafusion::sql::sqlparser::ast::ObjectName) -> bool {
    name.0.len() == 1
        && matches!(
            &name.0[0],
            ObjectNamePart::Identifier(ident) if ident.value.eq_ignore_ascii_case("NUMBER")
        )
}

/// Snowflake の `NUMBER` / `DECIMAL` / `NUMERIC` / `DEC` を本文の規則で
/// `DECIMAL(p,s)` に揃える。既定は `NUMBER(38,0)`、精度は最大38。
fn decimal_type_info(sql_type: &SqlDataType) -> Result<Option<(u8, i8)>> {
    let (precision, scale) = match sql_type {
        SqlDataType::Custom(name, modifiers) if is_number_name(name) => {
            if modifiers.len() > 2 {
                return Err(invalid_decimal_type(sql_type));
            }
            let parse = |text: &str| {
                text.trim()
                    .parse::<i64>()
                    .map_err(|_| invalid_decimal_type(sql_type))
            };
            let precision = modifiers.first().map_or(Ok(38), |text| parse(text))?;
            let scale = modifiers.get(1).map_or(Ok(0), |text| parse(text))?;
            (precision, scale)
        }
        SqlDataType::Numeric(info) | SqlDataType::Decimal(info) | SqlDataType::Dec(info) => {
            match info {
                ExactNumberInfo::None => (38, 0),
                ExactNumberInfo::Precision(precision) => (
                    i64::try_from(*precision).map_err(|_| invalid_decimal_type(sql_type))?,
                    0,
                ),
                ExactNumberInfo::PrecisionAndScale(precision, scale) => (
                    i64::try_from(*precision).map_err(|_| invalid_decimal_type(sql_type))?,
                    *scale,
                ),
            }
        }
        _ => return Ok(None),
    };
    if precision == 0 || precision > 38 || scale < 0 || scale > precision {
        return Err(invalid_decimal_type(sql_type));
    }
    Ok(Some((precision as u8, scale as i8)))
}

/// SQL の型名から DataFusion の型を決める。`NUMBER(p,s)` などの別名を解釈する。
#[derive(Debug, Default)]
pub struct SnowflakeTypePlanner;

impl TypePlanner for SnowflakeTypePlanner {
    fn plan_type_field(&self, sql_type: &SqlDataType) -> Result<Option<FieldRef>> {
        // Match the local Iceberg Long mapping for unqualified integer aliases.
        if matches!(
            sql_type,
            SqlDataType::TinyInt(None)
                | SqlDataType::SmallInt(None)
                | SqlDataType::Int(None)
                | SqlDataType::Integer(None)
        ) {
            return Ok(Some(DataType::Int64.into_nullable_field_ref()));
        }
        if let SqlDataType::Custom(name, modifiers) = sql_type
            && modifiers.is_empty()
            && let [ObjectNamePart::Identifier(ident)] = name.0.as_slice()
            && ident.quote_style.is_none()
            && ident.value.eq_ignore_ascii_case("BYTEINT")
        {
            return Ok(Some(DataType::Int64.into_nullable_field_ref()));
        }
        Ok(decimal_type_info(sql_type)?.map(|(precision, scale)| {
            DataType::Decimal128(precision, scale).into_nullable_field_ref()
        }))
    }
}

#[derive(Debug, Default)]
pub struct NumericRules(pub std::collections::BTreeMap<String, String>);

fn null_round_scale(mut expr: &Expr) -> Result<bool> {
    let mut valid = true;
    loop {
        let (inner, ty) = match expr {
            Expr::Cast(c) => (&c.expr, c.field.data_type()),
            Expr::TryCast(c) => (&c.expr, c.field.data_type()),
            Expr::Literal(v, _) if v.is_null() => {
                if valid && (v.data_type() == DataType::Null || is_integer(&v.data_type())) {
                    return Ok(true);
                }
                return Err(datafusion::arrow::error::ArrowError::CastError(
                    "Expected integer ROUND scale".into(),
                )
                .into());
            }
            _ => return Ok(false),
        };
        valid &= is_integer(ty) || ty == &DataType::Null;
        expr = inner.as_ref();
    }
}

fn is_integer(t: &DataType) -> bool {
    matches!(
        t,
        DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
    )
}

fn cast(e: Expr, t: DataType) -> Expr {
    Expr::Cast(Cast::new(Box::new(e), t))
}

/// あふれを検査する64ビット整数の演算（`+`・`-`・`*`）。
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct CheckedIntegerOp {
    op: Operator,
    name: &'static str,
    signature: Signature,
}

impl CheckedIntegerOp {
    pub fn udf(op: Operator) -> ScalarUDF {
        let name = match op {
            Operator::Plus => "shirokuma_checked_add",
            Operator::Minus => "shirokuma_checked_sub",
            _ => "shirokuma_checked_mul",
        };
        ScalarUDF::new_from_impl(CheckedIntegerOp {
            op,
            name,
            signature: Signature::exact(
                vec![DataType::Int64, DataType::Int64],
                Volatility::Immutable,
            ),
        })
    }
}

impl ScalarUDFImpl for CheckedIntegerOp {
    fn name(&self) -> &str {
        self.name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(DataType::Int64)
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let scalar = args
            .args
            .iter()
            .all(|a| matches!(a, ColumnarValue::Scalar(_)));
        let arrays = ColumnarValue::values_to_arrays(&args.args)?;
        let (l, r) = (&arrays[0], &arrays[1]);
        // Arrowの numeric::add/sub/mul は、あふれたら ArithmeticOverflow を返す。
        let out = match self.op {
            Operator::Plus => numeric::add(l, r)?,
            Operator::Minus => numeric::sub(l, r)?,
            _ => numeric::mul(l, r)?,
        };
        if scalar {
            Ok(ColumnarValue::Scalar(
                datafusion::scalar::ScalarValue::try_from_array(&out, 0)?,
            ))
        } else {
            Ok(ColumnarValue::Array(out))
        }
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
enum FixedOp {
    Binary(Operator, i8, i8, u8),
    Round(i64, bool),
    DynamicRound(bool),
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Fixed {
    op: FixedOp,
    signature: Signature,
    scale: i8,
}

fn overflow() -> DataFusionError {
    DataFusionError::Execution("NUMBER(38) overflow".into())
}

use datafusion::arrow::datatypes::i256;
fn power(n: i8) -> i256 {
    // At most 44 digits for division and 38 for multiplication.
    i256::from_i128(10)
        .checked_pow(n as u32)
        .expect("bounded decimal scale")
}
fn rounded_ratio(x: i256, y: i256) -> Option<i128> {
    let q = x.checked_div(y)?;
    let r = x.checked_rem(y)?.checked_abs()?;
    let correction = if r + r >= y.checked_abs()? {
        if (x < i256::ZERO) == (y < i256::ZERO) {
            1
        } else {
            -1
        }
    } else {
        0
    };
    q.to_i128()?.checked_add(correction)
}

// Dynamic scales share one output schema. Restore trailing zeroes exactly.
fn round_fixed(x: i128, scale: i8, places: i64, even: bool, output: i8) -> Option<i128> {
    let digits = i64::from(scale) - places;
    if digits <= 0 {
        return Some(x);
    }
    if digits > 38 {
        return Some(0);
    }
    let divisor = 10i128.pow(digits as u32);
    let remainder = (x % divisor).abs();
    let rounded = x / divisor
        + if remainder > divisor / 2
            || (remainder == divisor / 2 && (!even || (x / divisor) % 2 != 0))
        {
            x.signum()
        } else {
            0
        };
    rounded.checked_mul(10i128.pow((i64::from(output) - places) as u32))
}

impl Fixed {
    fn expr(op: FixedOp, scale: i8, args: Vec<Expr>) -> Expr {
        let signature = Signature::any(args.len(), Volatility::Immutable);
        ScalarUDF::new_from_impl(Self {
            op,
            signature,
            scale,
        })
        .call(args)
    }

    fn apply(&self, x: i128, y: i128) -> Result<i128> {
        let value = match self.op {
            FixedOp::Binary(op, a, b, _) => {
                let x = i256::from_i128(x);
                let y = i256::from_i128(y);
                let scale = self.scale;
                match op {
                    Operator::Plus | Operator::Minus => {
                        let common = a.max(b);
                        let l = x * power(common - a);
                        let r = y * power(common - b);
                        rounded_ratio(
                            if op == Operator::Plus { l + r } else { l - r },
                            power(common - scale),
                        )
                    }
                    Operator::Multiply => rounded_ratio(x * y, power(a + b - scale)),
                    Operator::Divide => {
                        if y == i256::ZERO {
                            return Err(datafusion::arrow::error::ArrowError::DivideByZero.into());
                        }
                        x.checked_mul(power(scale + b - a))
                            .and_then(|v| rounded_ratio(v, y))
                    }
                    _ => unreachable!(),
                }
            }
            FixedOp::DynamicRound(even) => {
                if !(-38..=38).contains(&y) {
                    return Err(DataFusionError::Execution(
                        "ROUND scale overflow: outside -38..38".into(),
                    ));
                }
                round_fixed(x, self.scale, y as i64, even, self.scale)
            }
            FixedOp::Round(places, even) => round_fixed(
                x,
                self.scale,
                places,
                even,
                places.clamp(0, self.scale.into()) as i8,
            ),
        };
        value
            .filter(|n| n.unsigned_abs() < 10u128.pow(38))
            .ok_or_else(overflow)
    }
}

impl ScalarUDFImpl for Fixed {
    fn name(&self) -> &str {
        match self.op {
            FixedOp::Binary(Operator::Plus, ..) => "lh_number_add",
            FixedOp::Binary(Operator::Minus, ..) => "lh_number_sub",
            FixedOp::Binary(Operator::Multiply, ..) => "lh_number_mul",
            FixedOp::Binary(..) => "lh_number_div",
            FixedOp::DynamicRound(true) => "lh_number_dynamic_even",
            FixedOp::DynamicRound(false) => "lh_number_dynamic_away",
            FixedOp::Round(_, true) => "lh_number_round_even",
            FixedOp::Round(_, false) => "lh_number_round",
        }
    }
    fn signature(&self) -> &Signature {
        &self.signature
    }
    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(match self.op {
            FixedOp::DynamicRound(_) => DataType::Decimal128(38, self.scale),
            FixedOp::Round(n, _) => {
                DataType::Decimal128(38, n.clamp(0, i64::from(self.scale)) as i8)
            }
            FixedOp::Binary(_, _, _, p) => DataType::Decimal128(p, self.scale),
        })
    }
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        use datafusion::arrow::array::Decimal128Array;
        let scalar = args
            .args
            .iter()
            .all(|a| matches!(a, ColumnarValue::Scalar(_)));
        let arrays = ColumnarValue::values_to_arrays(&args.args)?;
        let decimal = |i: usize| {
            arrays[i]
                .as_any()
                .downcast_ref::<Decimal128Array>()
                .ok_or_else(|| DataFusionError::Internal("Expected Decimal128".into()))
        };
        let x = decimal(0)?;
        let y = decimal(arrays.len() - 1)?;
        let valid = match self.op {
            FixedOp::Binary(_, a, b, _) => x.scale() == a && y.scale() == b,
            FixedOp::Round(..) => x.scale() == self.scale,
            FixedOp::DynamicRound(_) => x.scale() == self.scale && y.scale() == 0,
        };
        if !valid {
            return Err(DataFusionError::Internal(
                "Decimal operand scales changed after analysis".into(),
            ));
        }
        let mut values = Vec::with_capacity(x.len());
        for (a, b) in x.iter().zip(y.iter()) {
            values.push(a.zip(b).map(|(v, w)| self.apply(v, w)).transpose()?);
        }
        let DataType::Decimal128(p, s) = self.return_type(&[])? else {
            unreachable!()
        };
        let result = Decimal128Array::from(values).with_precision_and_scale(p, s)?;
        if p < 38 {
            result
                .validate_decimal_precision(p)
                .map_err(|_| overflow())?;
        }
        if scalar {
            Ok(ColumnarValue::Scalar(
                datafusion::scalar::ScalarValue::try_from_array(&result, 0)?,
            ))
        } else {
            Ok(ColumnarValue::Array(Arc::new(result)))
        }
    }
}

/// 式の中の整数の演算を書き換える: 除算は `NUMBER(38,6)`、`+`・`-`・`*` はあふれを検査する。
fn instant(expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    let ty = expr.get_type(schema)?;
    if crate::formats::stored_tz(&ty)
        || matches!(ty, DataType::Struct(_)) && ty == crate::formats::offset_type()
    {
        Ok(Transformed::yes(
            datafusion::functions::core::expr_fn::get_field(expr, "__lh_utc_us"),
        ))
    } else {
        Ok(Transformed::no(expr))
    }
}
#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) struct OffsetAware {
    ignore_nulls: bool,
    native: Arc<ScalarUDF>,
    signature: Signature,
}

impl OffsetAware {
    pub(crate) fn wrap(native: Arc<ScalarUDF>, ignore_nulls: bool) -> ScalarUDF {
        ScalarUDF::new_from_impl(Self {
            native,
            ignore_nulls,
            signature: Signature::user_defined(Volatility::Immutable),
        })
    }
}

// NULLIF compares the instants, while its output type and offset come from
// the left operand. Avoid evaluating that operand twice in a CASE rewrite.
fn timestamp_nullif(args: &[ColumnarValue]) -> Result<ColumnarValue> {
    use datafusion::arrow::array::{Array, BooleanArray, StructArray};
    let arrays = ColumnarValue::values_to_arrays(args)?;
    let mut keys = Vec::new();
    for a in &arrays {
        keys.push(
            if let Some(pair) = a.as_any().downcast_ref::<StructArray>() {
                pair.flatten().1[0].clone()
            } else {
                a.clone()
            },
        );
    }
    let [a, b] = keys.as_slice() else {
        return Err(DataFusionError::Internal("NULLIF arity".into()));
    };
    let mut same = Vec::with_capacity(a.len());
    for i in 0..a.len() {
        same.push(
            a.is_valid(i)
                && b.is_valid(i)
                && crate::formats::timestamp_value(&ScalarValue::try_from_array(a, i)?)?
                    == crate::formats::timestamp_value(&ScalarValue::try_from_array(b, i)?)?,
        );
    }
    let out =
        datafusion::arrow::compute::kernels::nullif::nullif(&arrays[0], &BooleanArray::from(same))?;
    if args.iter().all(|x| matches!(x, ColumnarValue::Scalar(_))) {
        Ok(ColumnarValue::Scalar(ScalarValue::try_from_array(&out, 0)?))
    } else {
        Ok(ColumnarValue::Array(out))
    }
}

fn timestamp_extreme(
    args: &[ColumnarValue],
    greatest: bool,
    ignore_nulls: bool,
) -> Result<ColumnarValue> {
    use datafusion::arrow::array::{Array, StructArray, TimestampMicrosecondArray};
    let arrays = ColumnarValue::values_to_arrays(args)?;
    let instants = arrays
        .iter()
        .map(|a| {
            a.as_any()
                .downcast_ref::<StructArray>()
                .and_then(|s| {
                    s.column(0)
                        .as_any()
                        .downcast_ref::<TimestampMicrosecondArray>()
                })
                .ok_or_else(|| DataFusionError::Internal("Expected aligned timestamps".into()))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut indices = Vec::with_capacity(arrays[0].len());
    for row in 0..arrays[0].len() {
        let mut best: Option<usize> = None;
        for (i, array) in arrays.iter().enumerate() {
            // Snowflake GREATEST/LEAST propagate NULL and retain the winning offset.
            if array.is_null(row) {
                if ignore_nulls {
                    continue;
                }
                best = Some(i);
                break;
            }
            let Some(prev) = best else {
                best = Some(i);
                continue;
            };
            let order = instants[i].value(row).cmp(&instants[prev].value(row));
            if if greatest {
                order.is_gt()
            } else {
                order.is_lt()
            } {
                best = Some(i);
            }
        }
        indices.push((best.unwrap_or(0), row));
    }
    let inputs = arrays.iter().map(|a| a.as_ref()).collect::<Vec<_>>();
    let out = datafusion::arrow::compute::interleave(&inputs, &indices)?;
    if args.iter().all(|x| matches!(x, ColumnarValue::Scalar(_))) {
        Ok(ColumnarValue::Scalar(ScalarValue::try_from_array(&out, 0)?))
    } else {
        Ok(ColumnarValue::Array(out))
    }
}

// Shift UTC to each row's civil time before calendar operations. A null
// interval can introduce an additional null when shifting the result back.
fn shift_clock(
    pair: &datafusion::arrow::array::StructArray,
    array: &ArrayRef,
    sign: i64,
) -> Result<datafusion::arrow::array::TimestampMicrosecondArray> {
    use datafusion::arrow::array::{Array, Int32Array, TimestampMicrosecondArray};
    let minutes = pair
        .column(1)
        .as_any()
        .downcast_ref::<Int32Array>()
        .ok_or_else(|| DataFusionError::Internal("Expected offset minutes".into()))?;

    let clock = array
        .as_any()
        .downcast_ref::<TimestampMicrosecondArray>()
        .ok_or_else(|| DataFusionError::Internal("Expected microsecond timestamp".into()))?;
    let values = (0..pair.len())
        .map(|i| {
            if pair.is_null(i) || (sign < 0 && clock.is_null(i)) {
                return Ok(None);
            }
            if clock.is_null(i) || minutes.is_null(i) {
                return Err(DataFusionError::Execution("Invalid timestamp pair".into()));
            }
            let delta = i64::from(minutes.value(i)) * 60_000_000 * sign;
            clock
                .value(i)
                .checked_add(delta)
                .map(Some)
                .ok_or_else(overflow)
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(TimestampMicrosecondArray::from(values))
}

fn offset_interval(args: &[ColumnarValue], subtract: bool) -> Result<ColumnarValue> {
    use datafusion::arrow::array::{Array, StructArray};
    let arrays = ColumnarValue::values_to_arrays(args)?;
    let pair = arrays[0]
        .as_any()
        .downcast_ref::<StructArray>()
        .ok_or_else(|| DataFusionError::Internal("Expected timestamp pair".into()))?;
    let local: ArrayRef = Arc::new(shift_clock(pair, pair.column(0), 1)?);
    let adjusted = if subtract {
        numeric::sub(&local, &arrays[1])?
    } else {
        numeric::add(&local, &arrays[1])?
    };
    let utc = shift_clock(pair, &adjusted, -1)?.with_data_type(pair.column(0).data_type().clone());
    let valid = utc.nulls().cloned();
    let result = StructArray::try_new(
        pair.fields().clone(),
        vec![Arc::new(utc), pair.column(1).clone()],
        valid,
    )?;
    if args
        .iter()
        .all(|arg| matches!(arg, ColumnarValue::Scalar(_)))
    {
        Ok(ColumnarValue::Scalar(ScalarValue::try_from_array(
            &result, 0,
        )?))
    } else {
        Ok(ColumnarValue::Array(Arc::new(result)))
    }
}

impl ScalarUDFImpl for OffsetAware {
    fn simplify(
        &self,
        args: Vec<Expr>,
        info: &datafusion::logical_expr::simplify::SimplifyContext,
    ) -> Result<datafusion::logical_expr::simplify::ExprSimplifyResult> {
        if self.name() == "coalesce" {
            self.native.inner().simplify(args, info)
        } else {
            Ok(datafusion::logical_expr::simplify::ExprSimplifyResult::Original(args))
        }
    }
    fn conditional_arguments<'a>(
        &self,
        args: &'a [Expr],
    ) -> Option<(Vec<&'a Expr>, Vec<&'a Expr>)> {
        self.native.inner().conditional_arguments(args)
    }
    fn short_circuits(&self) -> bool {
        self.native.inner().short_circuits()
    }

    fn name(&self) -> &str {
        match (self.native.name(), self.ignore_nulls) {
            ("greatest", true) => "greatest_ignore_nulls",
            ("least", true) => "least_ignore_nulls",
            (name, _) => name,
        }
    }
    fn signature(&self) -> &Signature {
        &self.signature
    }
    fn coerce_types(&self, types: &[DataType]) -> Result<Vec<DataType>> {
        if self.name() == "date_trunc"
            && matches!(
                types,
                [
                    DataType::Utf8 | DataType::Utf8View | DataType::LargeUtf8,
                    DataType::Date32
                ]
            )
        {
            return Ok(vec![DataType::Utf8, DataType::Date32]);
        }
        if self.name() == "coalesce"
            && types
                .iter()
                .any(|t| matches!(t, DataType::Utf8 | DataType::Utf8View | DataType::LargeUtf8))
            && types
                .iter()
                .any(|t| matches!(t, DataType::Decimal128(..)) || t.is_integer())
        {
            // Reserve NUMBER(18,5) for text, keeping the other operands' integral digits.
            let mut whole = 13i16;
            let mut scale = 5i8;
            let mut exact = true;
            for t in types {
                match t {
                    DataType::Decimal128(p, s) => {
                        whole = whole.max(i16::from(*p) - i16::from(*s));
                        scale = scale.max(*s);
                    }
                    DataType::Null | DataType::Utf8 | DataType::Utf8View | DataType::LargeUtf8 => {}
                    DataType::UInt64 => whole = whole.max(20),
                    t if t.is_integer() => whole = whole.max(19),
                    _ => exact = false,
                }
            }
            let precision = whole + i16::from(scale);
            // Keep fractional digits even when the theoretical common range
            // exceeds 38 digits. Out-of-range values must fail the decimal cast.
            if exact {
                return Ok(vec![
                    DataType::Decimal128(precision.min(38) as u8, scale);
                    types.len()
                ]);
            }
        }
        if matches!(self.native.name(), "coalesce" | "greatest" | "least") {
            if self.native.name() != "coalesce"
                && matches!(
                    types.first(),
                    Some(DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View)
                )
                && types.iter().all(|t| {
                    t.is_numeric()
                        || matches!(
                            t,
                            DataType::Date32
                                | DataType::Date64
                                | DataType::Timestamp(..)
                                | DataType::Null
                                | DataType::Utf8
                                | DataType::LargeUtf8
                                | DataType::Utf8View
                        )
                })
            {
                return Ok(vec![DataType::Utf8; types.len()]);
            }
            // Defer heterogeneous timestamp branches until the analyzer can insert PairCast.
            if types.iter().any(crate::formats::stored_tz)
                && types.iter().all(|t| {
                    crate::formats::stored_tz(t)
                        || matches!(t, DataType::Timestamp(..) | DataType::Null)
                })
            {
                return Ok(types.to_vec());
            }
            return self.native.inner().coerce_types(types);
        }
        if self.name() == "nullif"
            && types.len() == 2
            && types.iter().any(crate::formats::stored_tz)
            && types.iter().all(|t| {
                crate::formats::stored_tz(t)
                    || matches!(t, DataType::Timestamp(_, Some(_)) | DataType::Null)
            })
        {
            let target = types.iter().find(|t| crate::formats::stored_tz(t)).unwrap();
            return Ok(types
                .iter()
                .map(|t| {
                    if t == &DataType::Null {
                        target.clone()
                    } else {
                        t.clone()
                    }
                })
                .collect());
        }
        if self.name() != "nullif"
            && let [DataType::Utf8 | DataType::Utf8View, t] = types
            && crate::formats::stored_tz(t)
        {
            return Ok(types.to_vec());
        }
        let fields = types
            .iter()
            .map(|t| {
                Arc::new(datafusion::arrow::datatypes::Field::new(
                    "f",
                    t.clone(),
                    true,
                ))
            })
            .collect::<Vec<_>>();
        Ok(
            datafusion::logical_expr::type_coercion::functions::fields_with_udf(
                &fields,
                self.native.as_ref(),
            )?
            .iter()
            .map(|f| f.data_type().clone())
            .collect(),
        )
    }
    fn return_type(&self, types: &[DataType]) -> Result<DataType> {
        self.native.inner().return_type(types)
    }
    fn return_field_from_args(
        &self,
        args: datafusion::logical_expr::ReturnFieldArgs,
    ) -> Result<FieldRef> {
        self.native.return_field_from_args(args)
    }
    fn invoke_with_args(&self, mut args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        use datafusion::arrow::array::{Array, StructArray};
        use datafusion::arrow::datatypes::TimeUnit;
        if self.name() == "date_trunc" && args.args[1].data_type() == DataType::Date32 {
            let ts = DataType::Timestamp(TimeUnit::Microsecond, None);
            args.args[1] = args.args[1].cast_to(&ts, None)?;
            args.return_field = Arc::new(datafusion::arrow::datatypes::Field::new(
                "midnight", ts, true,
            ));
            args.arg_fields[1] = args.return_field.clone();
            return self
                .native
                .invoke_with_args(args)?
                .cast_to(&DataType::Date32, None);
        }
        if matches!(self.native.name(), "greatest" | "least") {
            if args
                .args
                .iter()
                .any(|a| crate::formats::stored_tz(&a.data_type()))
            {
                return timestamp_extreme(
                    &args.args,
                    self.native.name() == "greatest",
                    self.ignore_nulls,
                );
            }
            if !self.ignore_nulls {
                use datafusion::arrow::compute::{is_null, kernels::nullif::nullif, or};
                let mut mask = None;
                for v in &args.args {
                    match v {
                        ColumnarValue::Scalar(s) if s.is_null() => {
                            let null = ColumnarValue::Scalar(ScalarValue::try_from(
                                args.return_field.data_type(),
                            )?);
                            return Ok(
                                if args
                                    .args
                                    .iter()
                                    .any(|a| matches!(a, ColumnarValue::Array(_)))
                                {
                                    ColumnarValue::Array(null.into_array(args.number_rows)?)
                                } else {
                                    null
                                },
                            );
                        }
                        ColumnarValue::Array(a) if a.null_count() > 0 => {
                            let m = is_null(a.as_ref())?;
                            mask = Some(if let Some(prev) = mask {
                                or(&prev, &m)?
                            } else {
                                m
                            });
                        }
                        _ => (),
                    }
                }
                if let Some(mask) = mask {
                    let a = self.native.invoke_with_args(args)?.into_array(mask.len())?;
                    return Ok(ColumnarValue::Array(nullif(&a, &mask)?));
                }
            }
            return self.native.invoke_with_args(args);
        }
        if self.name() == "nullif" {
            if args
                .args
                .iter()
                .any(|v| crate::formats::stored_tz(&v.data_type()))
            {
                return timestamp_nullif(&args.args);
            }
            return self.native.invoke_with_args(args);
        }
        if self.name() == "coalesce" || !crate::formats::stored_tz(&args.args[1].data_type()) {
            return self.native.invoke_with_args(args);
        }
        let trunc = self.name() == "date_trunc";
        let epoch = matches!(&args.args[0],ColumnarValue::Scalar(v) if v.try_as_str().flatten().is_some_and(|s|s.eq_ignore_ascii_case("epoch")));
        let scalar = matches!(args.args[1], ColumnarValue::Scalar(_));
        let input = args.args[1]
            .clone()
            .into_array(if scalar { 1 } else { args.number_rows })?;
        let pair = input
            .as_any()
            .downcast_ref::<StructArray>()
            .ok_or_else(|| DataFusionError::Internal("Expected timestamp pair".into()))?;
        let shift = |a: &ArrayRef, sign| shift_clock(pair, a, sign);
        let field = Arc::new(datafusion::arrow::datatypes::Field::new(
            "wall_clock",
            DataType::Timestamp(TimeUnit::Microsecond, None),
            true,
        ));
        args.arg_fields[1] = field.clone();
        if trunc {
            args.return_field = field;
        }
        args.args[1] =
            ColumnarValue::Array(Arc::new(shift(pair.column(0), if epoch { 0 } else { 1 })?));
        let mut out = self.native.invoke_with_args(args)?.into_array(pair.len())?;
        if trunc {
            let utc = shift(&out, -1)?.with_data_type(pair.column(0).data_type().clone());
            out = Arc::new(StructArray::try_new(
                pair.fields().clone(),
                vec![Arc::new(utc), pair.column(1).clone()],
                pair.nulls().cloned(),
            )?);
        }
        if scalar {
            Ok(ColumnarValue::Scalar(ScalarValue::try_from_array(&out, 0)?))
        } else {
            Ok(ColumnarValue::Array(out))
        }
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct PairCast(DataType, Signature, String);
impl ScalarUDFImpl for PairCast {
    fn name(&self) -> &str {
        "__lh_pair_cast"
    }
    fn signature(&self) -> &Signature {
        &self.1
    }
    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(self.0.clone())
    }
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let input = &args.args[0];
        let scalar = matches!(input, ColumnarValue::Scalar(_));
        let a = input
            .clone()
            .into_array(if scalar { 1 } else { args.number_rows })?;
        let out = crate::formats::session_pairs(&a, &self.0, &self.2)?;
        if scalar {
            Ok(ColumnarValue::Scalar(ScalarValue::try_from_array(&out, 0)?))
        } else {
            Ok(ColumnarValue::Array(out))
        }
    }
}

fn align_branches(
    branches: Vec<&mut Expr>,
    schema: &DFSchema,
    extreme: bool,
    zone: &str,
) -> Result<bool> {
    let types = branches
        .iter()
        .map(|e| e.get_type(schema))
        .collect::<Result<Vec<_>>>()?;
    let offset_conversion = |branch: &Expr| -> Result<Option<ScalarUDF>> {
        if extreme
            && let Expr::ScalarFunction(f) = branch
            && f.name() == "to_timestamp_tz"
            && let Some(arg) = f.args.first()
            && !matches!(arg, Expr::Literal(..))
            && matches!(
                arg.get_type(schema)?,
                DataType::Timestamp(_, None)
                    | DataType::Utf8
                    | DataType::Utf8View
                    | DataType::LargeUtf8
            )
        {
            return Ok(crate::formats::paired_conversion(&f.func));
        }
        Ok(None)
    };
    let conversions = branches
        .iter()
        .map(|b| offset_conversion(b))
        .collect::<Result<Vec<_>>>()?;
    // A single Arrow timezone cannot represent winners from different offsets.
    let Some(target) = types
        .iter()
        .find(|t| crate::formats::stored_tz(t))
        .cloned()
        .or_else(|| {
            if !extreme
                || !types
                    .iter()
                    .all(|t| matches!(t, DataType::Timestamp(_, Some(_)) | DataType::Null))
            {
                return None;
            }
            if conversions.iter().any(Option::is_some) {
                return Some(crate::formats::pair_type(DataType::Int32));
            }
            let mut zones = types.iter().filter_map(|t| {
                if let DataType::Timestamp(_, Some(zone)) = t {
                    Some(zone)
                } else {
                    None
                }
            });
            let first = zones.next()?;
            zones
                .any(|z| z != first)
                .then(|| crate::formats::pair_type(DataType::Int32))
        })
    else {
        return Ok(false);
    };
    let mut changed = false;
    for ((branch, t), conversion) in branches.into_iter().zip(types).zip(conversions) {
        if let Some(udf) = conversion
            && let Expr::ScalarFunction(f) = branch
        {
            *branch = udf.call(f.args.clone());
        }
        if matches!(t, DataType::Timestamp(..) | DataType::Null)
            || (t != target && crate::formats::stored_tz(&t))
        {
            *branch = ScalarUDF::new_from_impl(PairCast(
                target.clone(),
                Signature::any(1, Volatility::Immutable),
                zone.to_owned(),
            ))
            .call(vec![branch.clone()]);
            changed = true;
        }
    }
    Ok(changed)
}

// Use the same checked significand parser as TO_DECIMAL. Arrow string
// casts can accept an empty mantissa or wrap before the precision check.
// Estimate width without evaluating the branch. An invalid or oversized
// literal must not fail planning when COALESCE never selects it.
fn literal_digits(expr: &Expr) -> Option<(i64, i64)> {
    let Expr::Literal(value, _) = expr else {
        return None;
    };
    let text = value.try_as_str().flatten()?.trim();
    let text = text.strip_prefix(['+', '-']).unwrap_or(text);
    let (mantissa, exp) = text.split_once(['e', 'E']).unwrap_or((text, "0"));
    let exp = exp.parse::<i32>().ok()?;
    let (a, b) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = a.bytes().chain(b.bytes());
    if !digits.clone().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let first = digits.clone().position(|c| c != b'0')?;
    let trailing = digits.rev().take_while(|c| *c == b'0').count();
    let point = a.len() as i64 + i64::from(exp);
    Some((
        (point - first as i64).max(0),
        ((a.len() + b.len() - trailing) as i64 - point).max(0),
    ))
}

fn literal_precision(args: &[Expr], types: &[DataType], precision: u8, scale: i8) -> (u8, i8) {
    let mut fraction = 0i64;
    let mut literal_whole = 0;
    for (arg, ty) in args.iter().zip(types) {
        match ty {
            DataType::Decimal128(_, s) => fraction = fraction.max(i64::from(*s)),
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
                if !matches!(arg, Expr::Literal(..)) =>
            {
                fraction = fraction.max(5)
            }
            _ => {}
        }
        if let Some((whole, places)) = literal_digits(arg)
            && places <= 37
            && whole + places <= 38
        {
            literal_whole = literal_whole.max(whole);
            fraction = fraction.max(places);
        }
    }
    let whole = (i64::from(precision) - i64::from(scale)).max(literal_whole);
    let target_scale = fraction.max(i64::from(scale).min(38 - literal_whole));
    (((whole + target_scale).min(38)) as u8, target_scale as i8)
}

fn checked_text(expr: Expr, source: DataType, p: u8, s: i8, bigint: bool) -> Expr {
    let overflow =
        literal_digits(&expr).is_some_and(|(whole, places)| places > 37 || whole + places > 38);
    let udf = datafusion::logical_expr::create_udf(
        &format!("__lh_numeric_text_{p}_{s}_{bigint}_{overflow}"),
        vec![source],
        DataType::Decimal128(p, s),
        Volatility::Immutable,
        Arc::new(move |args| {
            use datafusion::arrow::array::{Array, Decimal128Array};
            let scalar = matches!(args[0], ColumnarValue::Scalar(_));
            let input = args[0].cast_to(&DataType::Utf8, None)?;
            let arrays = ColumnarValue::values_to_arrays(&[input])?;
            let mut out = Decimal128Array::builder(arrays[0].len());
            use datafusion::arrow::array::AsArray;
            for text in arrays[0].as_string::<i32>().iter() {
                let Some(text) = text else {
                    out.append_null();
                    continue;
                };
                if overflow {
                    return Err(DataFusionError::Execution("Decimal overflow".into()));
                }
                let value = crate::functions::parse_fixed_text(text, p, s).ok_or_else(|| {
                    let t = text.trim();
                    let t = t.strip_prefix(['-', '+']).unwrap_or(t);
                    let (mantissa, exponent) = t.split_once(['e', 'E']).unwrap_or((t, "0"));
                    let (a, b) = mantissa.split_once('.').unwrap_or((mantissa, ""));
                    if (!a.is_empty() || !b.is_empty())
                        && a.bytes().chain(b.bytes()).all(|c| c.is_ascii_digit())
                        && {
                            // A syntactically valid exponent may itself exceed i32.
                            let digits = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
                            !digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit())
                        }
                    {
                        DataFusionError::Execution("Decimal overflow".into())
                    } else {
                        datafusion::arrow::error::ArrowError::CastError(
                            "Invalid numeric text".into(),
                        )
                        .into()
                    }
                })?;
                if bigint && i64::try_from(value).is_err() {
                    return Err(DataFusionError::Execution("BIGINT overflow".into()));
                }
                out.append_value(value);
            }
            let a = out.finish().with_precision_and_scale(p, s)?;
            if scalar {
                Ok(ColumnarValue::Scalar(ScalarValue::try_from_array(&a, 0)?))
            } else {
                Ok(ColumnarValue::Array(Arc::new(a)))
            }
        }),
    );
    udf.call(vec![expr])
}

fn rewrite_with_formats(
    expr: Expr,
    schema: &DFSchema,
    formats: &std::collections::BTreeMap<String, String>,
) -> Result<Transformed<Expr>> {
    let zone = formats.get("TIMEZONE").map_or("UTC", String::as_str);
    expr.transform_up(|e| {
        // SQL planning can see an AVG before the aggregate analyzer replaces
        // it. Recompute wide products using the analyzed child scales.
        let e = if let Expr::ScalarFunction(f) = &e
            && let Some(fixed) = f.func.inner().downcast_ref::<Fixed>()
            && matches!(fixed.op, FixedOp::Binary(Operator::Multiply, ..))
        {
            Expr::BinaryExpr(BinaryExpr::new(
                Box::new(f.args[0].clone()),
                Operator::Multiply,
                Box::new(f.args[1].clone()),
            ))
        } else {
            e
        };
        let mut e = e;
        let mut comparison_changed = false;
        if let Expr::Case(c) = &mut e
            && let Some(base) = &mut c.expr
        {
            for key in std::iter::once(base).chain(c.when_then_expr.iter_mut().map(|(k, _)| k)) {
                let t = instant(*key.clone(), schema)?;
                comparison_changed |= t.transformed;
                **key = t.data;
            }
        }
        if let Expr::InSubquery(q) = &mut e {
            let t = instant(*q.expr.clone(), schema)?;
            comparison_changed |= t.transformed;
            *q.expr = t.data;
            let plan = &q.subquery.subquery;
            if let [col] = plan.schema().columns().as_slice() {
                let inner = instant(Expr::Column(col.clone()), plan.schema())?;
                if inner.transformed {
                    q.subquery.subquery = Arc::new(LogicalPlan::Projection(
                        datafusion::logical_expr::Projection::try_new(
                            vec![inner.data.alias(col.name.clone())],
                            plan.clone(),
                        )?,
                    ));
                    comparison_changed = true;
                }
            }
        }
        // Preserve BIGINT for integral text constants with integer alternatives.
        if let Expr::ScalarFunction(f) = &mut e
            && f.name() == "coalesce"
        {
            let types = f
                .args
                .iter()
                .map(|a| a.get_type(schema))
                .collect::<Result<Vec<_>>>()?;
            // NULLIF can only return its first argument or NULL. Leave
            // that comparison intact and classify all alternatives together.
            let integral = |arg: &Expr| {
                let value = match arg {
                    Expr::ScalarFunction(g) if g.name() == "nullif" => g.args.first(),
                    e => Some(e),
                };
                matches!(value,Some(Expr::Literal(v,_)) if v.try_as_str().flatten().is_some_and(|s|{
                    let digits=s.strip_prefix(['-','+']).unwrap_or(s);
                    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) && s.parse::<i64>().is_ok()
                }))
            };
            if types.contains(&DataType::Int64)
                && f.args
                    .iter()
                    .zip(&types)
                    .all(|(a, t)| matches!(t, DataType::Int64 | DataType::Null) || integral(a))
            {
                for (arg, t) in f.args.iter_mut().zip(types) {
                    if !matches!(t, DataType::Int64 | DataType::Null) {
                        *arg = cast(checked_text(arg.clone(), t, 19, 0, true), DataType::Int64);
                        comparison_changed = true;
                    }
                }
            }
        }
        // MERGE lowers COALESCE to CASE before the normal plan coercion pass.
        if let Expr::ScalarFunction(f) = &mut e
            && f.name() == "coalesce"
        {
            let types = f
                .args
                .iter()
                .map(|a| a.get_type(schema))
                .collect::<Result<Vec<_>>>()?;
            if types
                .iter()
                .any(|t| matches!(t, DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View))
                && let Some(DataType::Decimal128(p, s)) =
                    f.func.inner().coerce_types(&types)?.first().cloned()
            {
                // The 18,5 text rule applies to columns. A numeric literal may
                // need additional digits, including a negative power of ten.
                let (p,s)=literal_precision(&f.args,&types,p,s);
                for (arg, t) in f.args.iter_mut().zip(types) {
                    if matches!(t, DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View) {
                        *arg = checked_text(arg.clone(), t, p, s, false);
                    } else if t != DataType::Decimal128(p, s) {
                        *arg = cast(arg.clone(), DataType::Decimal128(p, s));
                    }
                }
                comparison_changed = true;
            }
        }
        let changed = match &mut e {
            Expr::Case(c) => align_branches(
                c.when_then_expr
                    .iter_mut()
                    .map(|(_, v)| v.as_mut())
                    .chain(c.else_expr.as_deref_mut())
                    .collect(),
                schema,
                false,
                zone,
            )?,
            Expr::ScalarFunction(f)
                if matches!(
                    f.name(),
                    "coalesce"
                        | "greatest"
                        | "least"
                        | "greatest_ignore_nulls"
                        | "least_ignore_nulls"
                ) =>
            {
                let extreme = f.name() != "coalesce";
                align_branches(f.args.iter_mut().collect(), schema, extreme, zone)?
            }
            _ => false,
        };
        // Child alignment can introduce an offset pair after SQL expression planning.
        if let Expr::BinaryExpr(b) = &e
            && matches!(b.op, Operator::Plus | Operator::Minus)
            && (crate::formats::stored_tz(&b.left.get_type(schema)?)
                || crate::formats::stored_tz(&b.right.get_type(schema)?))
        {
            use datafusion::sql::sqlparser::ast::BinaryOperator;
            let raw = RawBinaryExpr {
                op: if b.op == Operator::Plus {
                    BinaryOperator::Plus
                } else {
                    BinaryOperator::Minus
                },
                left: *b.left.clone(),
                right: *b.right.clone(),
            };
            if let PlannerResult::Planned(planned) = WideProduct.plan_binary_op(raw, schema)? {
                return Ok(Transformed::yes(planned));
            }
        }
        if changed || comparison_changed {
            return Ok(Transformed::yes(e));
        }
        if let Expr::Cast(c) = &e
            && crate::formats::stored_tz(c.field.data_type())
            && matches!(c.expr.get_type(schema)?, DataType::Timestamp(_, Some(_)))
        {
            return Ok(Transformed::yes(
                ScalarUDF::new_from_impl(PairCast(
                    c.field.data_type().clone(),
                    Signature::any(1, Volatility::Immutable),
                    zone.to_owned(),
                ))
                .call(vec![*c.expr.clone()]),
            ));
        }
        let cast_parts = match &e {
            Expr::Cast(c) => Some((&c.expr, c.field.data_type(), false)),
            Expr::TryCast(c) => Some((&c.expr, c.field.data_type(), true)),
            _ => None,
        };
        if let Some((expr, target, try_mode)) = cast_parts
            && matches!(
                target,
                DataType::Date32
                    | DataType::Time64(datafusion::arrow::datatypes::TimeUnit::Nanosecond)
                    | DataType::Utf8
                    | DataType::Utf8View
                    | DataType::LargeUtf8
            )
            && crate::formats::stored_tz(&expr.get_type(schema)?)
        {
            return Ok(Transformed::yes(crate::formats::stored_conversion(
                formats,
                if target == &DataType::Date32 {
                    "to_date"
                } else if matches!(target, DataType::Time64(_)) {
                    "__lh_stored_time"
                } else {
                    "to_varchar"
                },
                *expr.clone(),
                try_mode,
            )));
        }
        if let Expr::WindowFunction(mut w) = e {
            let mut changed = false;
            if matches!(w.fun.name(), "lag" | "lead")
                && let [value, _, fallback] = w.params.args.as_mut_slice()
            {
                changed |= align_branches(vec![value, fallback], schema, false, zone)?;
            }
            for key in w
                .params
                .partition_by
                .iter_mut()
                .chain(w.params.order_by.iter_mut().map(|s| &mut s.expr))
            {
                let t = instant(key.clone(), schema)?;
                changed |= t.transformed;
                *key = t.data;
            }
            if w.params.distinct
                && matches!(w.fun.name(), "min" | "max")
                && w.params.args.len() == 1
                && crate::formats::stored_tz(&w.params.args[0].get_type(schema)?)
            {
                w.params.distinct = false;
                changed = true;
            }
            if w.params.distinct
                && w.fun.name() == "array_agg"
                && let [arg] = w.params.args.as_slice()
                && let ty = arg.get_type(schema)?
                && crate::formats::stored_tz(&ty)
            {
                w.fun = WindowFunctionDefinition::AggregateUDF(distinct_times(ty));
                w.params.distinct = false;
                changed = true;
            }
            if (w.params.distinct && w.fun.name() == "count") || w.fun.name() == "approx_distinct" {
                for arg in &mut w.params.args {
                    let t = instant(arg.clone(), schema)?;
                    changed |= t.transformed;
                    *arg = t.data;
                }
            }
            if w.params.distinct && w.fun.name() == "count" && w.params.args.len() > 1 {
                w.params.args = vec![count_tuple(w.params.args)];
                changed = true;
            }
            let e = Expr::WindowFunction(w);
            return Ok(if changed {
                Transformed::yes(e)
            } else {
                Transformed::no(e)
            });
        }
        if matches!(e, Expr::Between(_) | Expr::InList(_)) {
            return e.map_children(|child| instant(child, schema));
        }
        if let Expr::BinaryExpr(b) = &e
            && matches!(
                b.op,
                Operator::Eq
                    | Operator::IsDistinctFrom
                    | Operator::IsNotDistinctFrom
                    | Operator::NotEq
                    | Operator::Gt
                    | Operator::GtEq
                    | Operator::Lt
                    | Operator::LtEq
            )
        {
            let l = instant(*b.left.clone(), schema)?;
            let r = instant(*b.right.clone(), schema)?;
            if l.transformed || r.transformed {
                return Ok(Transformed::yes(Expr::BinaryExpr(BinaryExpr::new(
                    Box::new(l.data),
                    b.op,
                    Box::new(r.data),
                ))));
            }
        }
        if let Expr::ScalarFunction(f) = &e
            && matches!(f.func.name(), "round" | "__lh_round_even" | "__lh_round_away")
            && (1..=2).contains(&f.args.len())
            && let input_type = f.args[0].get_type(schema)?
            && (is_integer(&input_type) || matches!(input_type, DataType::Decimal128(_, 0..=38)))
        {
            use datafusion::scalar::ScalarValue;
            // Never route 64-bit integer ties through Float64.
            let (operand, scale) = match input_type {
                DataType::Decimal128(_, s) => (f.args[0].clone(), s),
                _ => (cast(f.args[0].clone(), DataType::Decimal128(38, 0)), 0),
            };
            let even = f.func.name() == "__lh_round_even";
            let null_scale = f.args.get(1).map(null_round_scale).transpose()?.unwrap_or(false);
            if null_scale {
                // Keep the operand in the plan: a failing cast or division must still fail.
                let null = Expr::Literal(ScalarValue::Decimal128(None, 38, 0), None);
                return Ok(Transformed::yes(Fixed::expr(
                    FixedOp::Round(0, even), scale, vec![operand, null],
                )));
            }
            let places = match f.args.get(1) {
                None => Some(0),
                Some(Expr::Literal(ScalarValue::Int64(n), _)) => *n,
                Some(Expr::Negative(n)) => match n.as_ref() {
                    Expr::Literal(ScalarValue::Int64(Some(n)), _) => n.checked_neg(),
                    _ => None,
                },
                _ => None,
            };
            if let Some(n) = places {
                if !(-38..=38).contains(&n) {
                    return Err(DataFusionError::Execution(
                        "ROUND scale overflow: outside -38..38".into(),
                    ));
                }
                return Ok(Transformed::yes(Fixed::expr(
                    FixedOp::Round(n, even),
                    scale,
                    vec![operand],
                )));
            }
            let ty = f.args[1].get_type(schema)?;
            if is_integer(&ty) || matches!(ty, DataType::Decimal128(_, 0) | DataType::Null) {
                return Ok(Transformed::yes(Fixed::expr(
                    FixedOp::DynamicRound(even), scale,
                    vec![operand, cast(f.args[1].clone(), DataType::Decimal128(38, 0))],
                )));
            }
        }
        if let Expr::ScalarFunction(f) = &e
            && matches!(f.func.name(), "__lh_round_even" | "__lh_round_away")
        {
            let ty=f.args[1].get_type(schema)?;
            if ty!=DataType::Null && !is_integer(&ty) {
                return Err(datafusion::arrow::error::ArrowError::CastError("Expected integer ROUND scale".into()).into());
            }
            return Err(DataFusionError::NotImplemented(
                "ROUND mode requires Decimal128 NUMBER and an integer scale".into(),
            ));
        }
        if let Expr::BinaryExpr(BinaryExpr { left, op, right }) = &e
            && matches!(
                op,
                Operator::Plus | Operator::Minus | Operator::Multiply | Operator::Divide
            )
        {
            let l = left.get_type(schema)?;
            let r = right.get_type(schema)?;
            let fixed = |t: &DataType| match t {
                DataType::Decimal128(_, s) if (0..=38).contains(s) => Some(*s),
                t if is_integer(t) => Some(0),
                _ => None,
            };
            if let (Some(a), Some(b)) = (fixed(&l), fixed(&r))
                && (!(is_integer(&l) && is_integer(&r))
                    || (*op != Operator::Divide
                        && (l == DataType::UInt64 || r == DataType::UInt64)))
            {
                let digits = |t: &DataType| match t {
                    DataType::Decimal128(p, s) => *p as i8 - *s,
                    DataType::UInt64 => 20,
                    _ => 19,
                };
                let (x, y) = (digits(&l), digits(&r));
                let leading = match op {
                    Operator::Multiply => x + y,
                    Operator::Divide => x + b,
                    _ => x.max(y) + 1,
                };
                let scale = match op {
                    Operator::Multiply => (a + b).min(a.max(b).max(12)),
                    Operator::Divide => a.max((a + 6).min(12)),
                    _ => a.max(b),
                };
                let arg = |e: &Expr, t: &DataType| {
                    if is_integer(t) {
                        cast(e.clone(), SUM_TYPE)
                    } else {
                        e.clone()
                    }
                };
                return Ok(Transformed::yes(Fixed::expr(
                    FixedOp::Binary(*op, a, b, (leading + scale).min(38) as u8),
                    scale,
                    vec![arg(left, &l), arg(right, &r)],
                )));
            }
        }
        if let Expr::BinaryExpr(BinaryExpr { left, op, right }) = &e
            && matches!(op, Operator::Plus | Operator::Minus | Operator::Multiply)
        {
            let lt = left.get_type(schema)?;
            let rt = right.get_type(schema)?;
            if is_integer(&lt) && is_integer(&rt) {
                let udf = Arc::new(CheckedIntegerOp::udf(*op));
                return Ok(Transformed::yes(Expr::ScalarFunction(
                    datafusion::logical_expr::expr::ScalarFunction::new_udf(
                        udf,
                        vec![
                            cast((**left).clone(), DataType::Int64),
                            cast((**right).clone(), DataType::Int64),
                        ],
                    ),
                )));
            }
        }
        if let Expr::BinaryExpr(BinaryExpr {
            left,
            op: Operator::Divide,
            right,
        }) = &e
        {
            let lt = left.get_type(schema)?;
            let rt = right.get_type(schema)?;
            if is_integer(&lt) && is_integer(&rt) {
                // Scale once in i256 and round the original ratio directly.
                return Ok(Transformed::yes(Fixed::expr(
                    FixedOp::Binary(Operator::Divide, 0, 0, 38),
                    6,
                    vec![
                        cast((**left).clone(), SUM_TYPE),
                        cast((**right).clone(), SUM_TYPE),
                    ],
                )));
            }
        }
        Ok(Transformed::no(e))
    })
}

/// Apply the integer overflow and division rules to a standalone expression
/// that is not part of a full LogicalPlan (MERGE evaluates assignments as
/// physical expressions directly).
pub(crate) fn rewrite_expr(
    expr: Expr,
    schema: &DFSchema,
    formats: &std::collections::BTreeMap<String, String>,
) -> Result<Expr> {
    Ok(rewrite_with_formats(expr, schema, formats)?.data)
}

// DataFusion accepts one DISTINCT key. Make a typed tuple, with a null
// parent whenever any argument is null. Evaluate each argument just once.
#[derive(Debug, PartialEq, Eq, Hash)]
struct CountTuple(Signature);
impl ScalarUDFImpl for CountTuple {
    fn name(&self) -> &str {
        "__lh_count_tuple"
    }
    fn signature(&self) -> &Signature {
        &self.0
    }
    fn return_type(&self, types: &[DataType]) -> Result<DataType> {
        use datafusion::arrow::datatypes::Field;
        Ok(DataType::Struct(
            types
                .iter()
                .enumerate()
                .map(|(i, t)| Field::new(format!("k{i}"), t.clone(), true))
                .collect(),
        ))
    }
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        use datafusion::arrow::{array::StructArray, buffer::NullBuffer};
        let arrays = ColumnarValue::values_to_arrays(&args.args)?;
        let DataType::Struct(fields) = args.return_field.data_type() else {
            return Err(DataFusionError::Internal("Expected tuple fields".into()));
        };
        let valid = arrays.iter().fold(None, |valid, a| {
            NullBuffer::union(valid.as_ref(), a.logical_nulls().as_ref())
        });
        let out = StructArray::try_new(fields.clone(), arrays, valid)?;
        if args
            .args
            .iter()
            .all(|v| matches!(v, ColumnarValue::Scalar(_)))
        {
            Ok(ColumnarValue::Scalar(ScalarValue::try_from_array(&out, 0)?))
        } else {
            Ok(ColumnarValue::Array(Arc::new(out)))
        }
    }
}
fn count_tuple(args: Vec<Expr>) -> Expr {
    ScalarUDF::new_from_impl(CountTuple(Signature::any(
        args.len(),
        Volatility::Immutable,
    )))
    .call(args)
}

/// 集約の `SUM(整数)` と `AVG(整数)` を書き換える。
fn rewrite_aggregate(expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    expr.transform_up(|e| {
        if let Expr::AggregateFunction(AggregateFunction { func, params }) = &e {
            let name = func.name().to_ascii_lowercase();
            if name == "approx_distinct"
                && let [arg] = params.args.as_slice()
            {
                let key = instant(arg.clone(), schema)?;
                if key.transformed {
                    let mut a = params.clone();
                    a.args = vec![key.data];
                    return Ok(Transformed::yes(Expr::AggregateFunction(
                        AggregateFunction {
                            func: func.clone(),
                            params: a,
                        },
                    )));
                }
            }
            if params.distinct && name == "count" && params.args.len() > 1 {
                let mut a = params.clone();
                let keys = a
                    .args
                    .into_iter()
                    .map(|e| instant(e, schema).map(|t| t.data))
                    .collect::<Result<Vec<_>>>()?;
                a.args = vec![count_tuple(keys)];
                return Ok(Transformed::yes(Expr::AggregateFunction(
                    AggregateFunction {
                        func: func.clone(),
                        params: a,
                    },
                )));
            }
            if params.distinct
                && params.args.len() == 1
                && crate::formats::stored_tz(&params.args[0].get_type(schema)?)
            {
                let mut a = params.clone();
                // Extrema are duplicate insensitive. Arrow compares structs by
                // UTC first, keeping the offset as a tie breaker and as output.
                if name == "array_agg" && a.order_by.is_empty() {
                    a.distinct = false;
                    return Ok(Transformed::yes(Expr::AggregateFunction(
                        AggregateFunction {
                            func: distinct_times(a.args[0].get_type(schema)?),
                            params: a,
                        },
                    )));
                }
                if matches!(name.as_str(), "min" | "max") {
                    a.distinct = false;
                } else if name == "count" {
                    a.args = vec![instant(a.args[0].clone(), schema)?.data];
                } else {
                    return Ok(Transformed::no(e));
                }
                return Ok(Transformed::yes(Expr::AggregateFunction(
                    AggregateFunction {
                        func: func.clone(),
                        params: a,
                    },
                )));
            }
            if (name == "sum" || name == "avg") && params.args.len() == 1 {
                let arg_type = params.args[0].get_type(schema)?;
                if let DataType::Decimal128(_, scale) = arg_type
                    && (0..=38).contains(&scale)
                {
                    let mut params = params.clone();
                    let func = if std::mem::take(&mut params.distinct) {
                        distinct_total(arg_type, scale, name == "avg")
                    } else {
                        decimal_aggregate(arg_type, scale, name == "avg")
                    };
                    return Ok(Transformed::yes(Expr::AggregateFunction(
                        AggregateFunction { func, params },
                    )));
                }
                if is_integer(&arg_type) {
                    let target = if name == "sum" {
                        SUM_TYPE
                    } else {
                        AVG_ARG_TYPE
                    };
                    let mut params = params.clone();
                    params.args = vec![cast(params.args[0].clone(), target)];
                    return Ok(Transformed::yes(Expr::AggregateFunction(
                        AggregateFunction {
                            func: Arc::clone(func),
                            params,
                        },
                    )));
                }
            }
        }
        Ok(Transformed::no(e))
    })
}

/// ウィンドウ関数の `SUM(整数)`・`AVG(整数)` を書き換える（`SUM(N) OVER (...)` など）。
fn rewrite_window(expr: Expr, schema: &DFSchema) -> Result<Transformed<Expr>> {
    expr.transform_up(|e| {
        if let Expr::WindowFunction(w) = &e
            && let WindowFunctionDefinition::AggregateUDF(func) = &w.fun
        {
            let name = func.name().to_ascii_lowercase();
            if (name == "sum" || name == "avg") && w.params.args.len() == 1 {
                let arg_type = w.params.args[0].get_type(schema)?;
                if let DataType::Decimal128(_, scale) = arg_type
                    && (0..=38).contains(&scale)
                {
                    let mut w = (**w).clone();
                    let aggregate = if std::mem::take(&mut w.params.distinct) {
                        distinct_total
                    } else {
                        decimal_aggregate
                    };
                    w.fun = WindowFunctionDefinition::AggregateUDF(aggregate(
                        arg_type,
                        scale,
                        name == "avg",
                    ));
                    return Ok(Transformed::yes(Expr::WindowFunction(Box::new(w))));
                }
                if is_integer(&arg_type) {
                    let target = if name == "sum" {
                        SUM_TYPE
                    } else {
                        AVG_ARG_TYPE
                    };
                    let mut w = (**w).clone();
                    w.params.args = vec![cast(w.params.args[0].clone(), target)];
                    return Ok(Transformed::yes(Expr::WindowFunction(Box::new(w))));
                }
            }
        }
        Ok(Transformed::no(e))
    })
}

/// 書き換えた式に元の名前の別名を付ける。
fn keep_name(original: &Expr, rewritten: Transformed<Expr>) -> Result<Expr> {
    if !rewritten.transformed {
        return Ok(rewritten.data);
    }
    let name = original.schema_name().to_string();
    Ok(match rewritten.data {
        e @ Expr::Alias(_) => e,
        e => e.alias(name),
    })
}

fn rewrite_node(plan: LogicalPlan, rules: &NumericRules) -> Result<Transformed<LogicalPlan>> {
    let rewrite_division = |e, s: &DFSchema| rewrite_with_formats(e, s, &rules.0);
    use datafusion::logical_expr::logical_plan::{Distinct, DistinctOn};
    // Join.on stores equijoin keys separately, without a BinaryExpr.
    let mut plan = plan;
    if let LogicalPlan::Join(join) = &mut plan {
        for (left, right) in &mut join.on {
            *left = instant(left.clone(), join.left.schema())?.data;
            *right = instant(right.clone(), join.right.schema())?.data;
        }
    }
    let plan = match plan {
        LogicalPlan::Distinct(Distinct::On(mut on)) => {
            let schema = on.input.schema();
            // DISTINCT ON requires the ORDER BY prefix to match the keys.
            // Only comparisons use instants; project the complete chosen row.
            for key in on
                .on_expr
                .iter_mut()
                .chain(on.sort_expr.iter_mut().flatten().map(|sort| &mut sort.expr))
            {
                *key = rewrite_division(key.clone(), schema)?
                    .transform_data(|expr| instant(expr, schema))?
                    .data;
            }
            for expr in &mut on.select_expr {
                *expr = keep_name(expr, rewrite_division(expr.clone(), schema)?)?;
            }
            LogicalPlan::Distinct(Distinct::On(DistinctOn::try_new(
                on.on_expr,
                on.select_expr,
                on.sort_expr,
                on.input,
            )?))
        }
        LogicalPlan::Distinct(Distinct::All(input))
            if input.schema().fields().iter().any(|f| {
                crate::formats::stored_tz(f.data_type())
                    || (matches!(f.data_type(), DataType::Struct(_))
                        && f.data_type() == &crate::formats::offset_type())
            }) =>
        {
            // Group by absolute instant while returning one complete original row.
            let selected: Vec<_> = input
                .schema()
                .columns()
                .into_iter()
                .map(Expr::Column)
                .collect();
            let keys = selected
                .iter()
                .map(|e| instant(e.clone(), input.schema()).map(|t| t.data))
                .collect::<Result<Vec<_>>>()?;
            LogicalPlan::Distinct(Distinct::On(DistinctOn::try_new(
                keys, selected, None, input,
            )?))
        }
        LogicalPlan::Union(mut union) => {
            // The loose UNION schema inherits the left type, so inspect every
            // input before choosing the physical timestamp representation.
            let targets: Vec<_> = (0..union.schema.fields().len())
                .map(|i| {
                    union
                        .inputs
                        .iter()
                        .filter_map(|p| p.schema().fields().get(i))
                        .map(|f| f.data_type())
                        .find(|t| crate::formats::stored_tz(t))
                        .cloned()
                })
                .collect();
            for input in &mut union.inputs {
                let mut changed = false;
                let mut exprs = vec![];
                for (i, col) in input.schema().columns().into_iter().enumerate() {
                    let ty = input.schema().field(i).data_type();
                    let e = Expr::Column(col.clone());
                    if let Some(Some(target)) = targets.get(i)
                        && target != ty
                        && (matches!(ty, DataType::Timestamp(_, Some(_)) | DataType::Null)
                            || crate::formats::stored_tz(ty))
                    {
                        changed = true;
                        exprs.push(
                            ScalarUDF::new_from_impl(PairCast(
                                target.clone(),
                                Signature::any(1, Volatility::Immutable),
                                rules
                                    .0
                                    .get("TIMEZONE")
                                    .cloned()
                                    .unwrap_or_else(|| "UTC".into()),
                            ))
                            .call(vec![e])
                            .alias(col.name),
                        );
                    } else {
                        exprs.push(e);
                    }
                }
                if changed {
                    *input = Arc::new(LogicalPlan::Projection(
                        datafusion::logical_expr::Projection::try_new(exprs, input.clone())?,
                    ));
                }
            }
            LogicalPlan::Union(datafusion::logical_expr::Union::try_new_with_loose_types(
                union.inputs,
            )?)
        }
        LogicalPlan::Aggregate(agg) => {
            let input_schema = Arc::clone(agg.input.schema());
            let mut aggr = Vec::with_capacity(agg.aggr_expr.len());
            for e in &agg.aggr_expr {
                let inner = match e {
                    Expr::Alias(a) => {
                        let t = rewrite_division(*a.expr.clone(), &input_schema)?;
                        let t = t.transform_data(|x| rewrite_aggregate(x, &input_schema))?;
                        Expr::Alias(datafusion::logical_expr::expr::Alias::new(
                            t.data,
                            a.relation.clone(),
                            a.name.clone(),
                        ))
                    }
                    other => {
                        let t = rewrite_division(other.clone(), &input_schema)?;
                        let t = t.transform_data(|x| rewrite_aggregate(x, &input_schema))?;
                        keep_name(other, t)?
                    }
                };
                aggr.push(inner);
            }
            // グループ化の式も同じ規則で書き換え、元の名前を保つ（GROUPING SETS 内のキーも含む）。
            let mut group = Vec::with_capacity(agg.group_expr.len());
            for e in &agg.group_expr {
                group.push(match e {
                    Expr::Column(col) if crate::formats::stored_tz(&e.get_type(&input_schema)?) => {
                        instant(e.clone(), &input_schema)?
                            .data
                            .alias_qualified(col.relation.clone(), col.name.clone())
                    }
                    Expr::GroupingSet(_) => {
                        e.clone()
                            .map_children(|key| {
                                let t = rewrite_division(key.clone(), &input_schema)?
                                    .transform_data(|x| instant(x, &input_schema))?;
                                if !t.transformed {
                                    return Ok(t);
                                }
                                Ok(Transformed::yes(match &key {
                                    Expr::Column(c) => {
                                        t.data.alias_qualified(c.relation.clone(), c.name.clone())
                                    }
                                    _ => keep_name(&key, t)?,
                                }))
                            })?
                            .data
                    }
                    Expr::Alias(a) => {
                        let t = rewrite_division(*a.expr.clone(), &input_schema)?
                            .transform_data(|x| instant(x, &input_schema))?;
                        Expr::Alias(datafusion::logical_expr::expr::Alias::new(
                            t.data,
                            a.relation.clone(),
                            a.name.clone(),
                        ))
                    }
                    other => {
                        let t = rewrite_division(other.clone(), &input_schema)?
                            .transform_data(|x| instant(x, &input_schema))?;
                        keep_name(other, t)?
                    }
                });
            }
            // Keep one full value per instant. A rollup subtotal has no key
            // and must not expose the first row's timestamp.
            let mut representatives = vec![];
            for (i, key) in
                datafusion::logical_expr::utils::grouping_set_to_exprlist(&agg.group_expr)?
                    .into_iter()
                    .enumerate()
            {
                let expr = rewrite_division(key.clone(), &input_schema)?.data;
                if instant(expr.clone(), &input_schema)?.transformed {
                    representatives.push(i);
                    aggr.push(
                        datafusion::functions_aggregate::first_last::first_value(expr, vec![])
                            .alias(format!("__lh_group_time_{i}")),
                    );
                }
            }
            let plan = shared::combine(Aggregate::try_new(agg.input, group, aggr)?)?;
            if representatives.is_empty() {
                plan
            } else {
                let mut cols = plan.schema().columns();
                let extra = cols.split_off(cols.len() - representatives.len());
                let mut select = cols.iter().cloned().map(Expr::Column).collect::<Vec<_>>();
                for (i, rep) in representatives.into_iter().zip(extra) {
                    select[i] = datafusion::logical_expr::expr_fn::when(
                        Expr::Column(cols[i].clone()).is_not_null(),
                        Expr::Column(rep),
                    )
                    .end()?
                    .alias_qualified(cols[i].relation.clone(), cols[i].name.clone());
                }
                LogicalPlan::Projection(datafusion::logical_expr::Projection::try_new(
                    select,
                    Arc::new(plan),
                )?)
            }
        }
        LogicalPlan::Window(w) => {
            let input_schema = Arc::clone(w.input.schema());
            let mut exprs = Vec::with_capacity(w.window_expr.len());
            for e in &w.window_expr {
                let t = rewrite_division(e.clone(), &input_schema)?;
                let t = t.transform_data(|x| rewrite_window(x, &input_schema))?;
                exprs.push(keep_name(e, t)?);
            }
            LogicalPlan::Window(datafusion::logical_expr::Window::try_new(exprs, w.input)?)
        }
        // 射影は列名を参照されるので、書き換えた式に元の名前を付ける。
        LogicalPlan::Projection(_) => {
            let input_schema = match plan.inputs().first() {
                Some(i) => Arc::clone(i.schema()),
                None => return Ok(Transformed::no(plan)),
            };
            plan.map_expressions(|e| {
                let original = e.clone();
                let t = rewrite_division(e, &input_schema)?;
                Ok(Transformed::yes(keep_name(&original, t)?))
            })?
            .data
        }
        // INSERT ... VALUES の値の式も同じ規則で書き換え、値の型からスキーマを作り直す。
        LogicalPlan::Values(v) => {
            let empty = DFSchema::empty();
            let mut rows = Vec::with_capacity(v.values.len());
            let mut changed = false;
            for row in v.values {
                let mut out = Vec::with_capacity(row.len());
                for e in row {
                    let t = rewrite_division(e, &empty)?;
                    changed |= t.transformed;
                    out.push(t.data);
                }
                rows.push(out);
            }
            if changed {
                datafusion::logical_expr::LogicalPlanBuilder::values(rows)?.build()?
            } else {
                LogicalPlan::Values(datafusion::logical_expr::Values {
                    schema: v.schema,
                    values: rows,
                })
            }
        }
        // それ以外のノード（Filter、Sort、Join の条件、Limit など）も、入力のスキーマに対して式を書き換える。
        // ノードの種類ごとに漏れが出ないよう、特別な扱いが要るもの（上の4つ）以外は一律に扱う。
        other => {
            let inputs = other.inputs();
            let schema = match inputs.as_slice() {
                [] => None,
                [only] => Some(Arc::clone(only.schema())),
                many => {
                    let mut merged = (*many[0].schema()).as_ref().clone();
                    for i in &many[1..] {
                        merged.merge(i.schema());
                    }
                    Some(Arc::new(merged))
                }
            };
            match schema {
                Some(schema) => {
                    other
                        .map_expressions(|e| rewrite_division(e, &schema))?
                        .data
                }
                None => other,
            }
        }
    };
    Ok(Transformed::yes(plan.recompute_schema()?))
}

impl AnalyzerRule for NumericRules {
    fn analyze(&self, plan: LogicalPlan, _config: &ConfigOptions) -> Result<LogicalPlan> {
        Ok(plan
            .transform_up_with_subqueries(|p| rewrite_node(p, self))?
            .data)
    }

    fn name(&self) -> &str {
        "shirokuma_numeric_rules"
    }
}

use datafusion::arrow::array::{ArrayRef, Decimal128Array, Decimal256Array, UInt64Array};
use datafusion::common::ScalarValue;
use datafusion::logical_expr::{Accumulator, AggregateUDF, create_udaf};

// Carry a wide partial sum across partitions. Narrow only after final division.
#[derive(Debug)]
struct DecimalTotal {
    total: i256,
    count: u64,
    scale: i8,
    average: bool,
}
impl DecimalTotal {
    fn add(&mut self, x: i256, n: u64) -> Result<()> {
        self.total = self.total.checked_add(x).ok_or_else(overflow)?;
        self.count = self.count.checked_add(n).ok_or_else(overflow)?;
        Ok(())
    }
}
impl Accumulator for DecimalTotal {
    fn update_batch(&mut self, v: &[ArrayRef]) -> Result<()> {
        let xs = v[0]
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .ok_or_else(|| DataFusionError::Internal("decimal input".into()))?;
        for x in xs.iter().flatten() {
            self.add(i256::from_i128(x), 1)?;
        }
        Ok(())
    }
    fn supports_retract_batch(&self) -> bool {
        true
    }
    fn retract_batch(&mut self, v: &[ArrayRef]) -> Result<()> {
        let xs = v[0]
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .ok_or_else(|| DataFusionError::Internal("decimal input".into()))?;
        for x in xs.iter().flatten() {
            self.total = self
                .total
                .checked_sub(i256::from_i128(x))
                .ok_or_else(overflow)?;
            self.count = self.count.checked_sub(1).ok_or_else(overflow)?;
        }
        Ok(())
    }
    fn merge_batch(&mut self, v: &[ArrayRef]) -> Result<()> {
        let sums = v[0]
            .as_any()
            .downcast_ref::<Decimal256Array>()
            .ok_or_else(|| DataFusionError::Internal("decimal state".into()))?;
        let counts = v[1]
            .as_any()
            .downcast_ref::<UInt64Array>()
            .ok_or_else(|| DataFusionError::Internal("count state".into()))?;
        for (s, n) in sums.iter().zip(counts.iter()) {
            if let Some((x, count)) = s.zip(n) {
                self.add(x, count)?;
            }
        }
        Ok(())
    }
    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        Ok(vec![
            ScalarValue::Decimal256(Some(self.total), 76, self.scale),
            ScalarValue::UInt64(Some(self.count)),
        ])
    }
    fn evaluate(&mut self) -> Result<ScalarValue> {
        let scale = if self.average {
            self.scale.max(6)
        } else {
            self.scale
        };
        let value = if self.count == 0 {
            None
        } else {
            let n = if self.average {
                rounded_ratio(
                    self.total * power(scale - self.scale),
                    i256::from_i128(self.count.into()),
                )
            } else {
                self.total.to_i128()
            };
            Some(
                n.filter(|v| v.unsigned_abs() < 10u128.pow(38))
                    .ok_or_else(overflow)?,
            )
        };
        Ok(ScalarValue::Decimal128(value, 38, scale))
    }
    fn size(&self) -> usize {
        std::mem::size_of::<Self>()
    }
}
pub(crate) fn decimal_aggregate(input: DataType, scale: i8, average: bool) -> Arc<AggregateUDF> {
    Arc::new(create_udaf(
        if average {
            "lh_decimal_avg"
        } else {
            "lh_decimal_sum"
        },
        vec![input],
        Arc::new(DataType::Decimal128(
            38,
            if average { scale.max(6) } else { scale },
        )),
        Volatility::Immutable,
        Arc::new(move |_| {
            Ok(Box::new(DecimalTotal {
                total: i256::ZERO,
                count: 0,
                scale,
                average,
            }))
        }),
        Arc::new(vec![DataType::Decimal256(76, scale), DataType::UInt64]),
    ))
}

// Partial sums cannot be added for DISTINCT: a key may occur in several
// partitions. Send the unique unscaled values and union them on merge.
// Sliding windows also need multiplicities when a duplicate leaves the frame.
#[derive(Debug)]
struct UniqueTotal {
    inner: DecimalTotal,
    keys: datafusion::common::HashMap<i128, u64>,
}
impl Accumulator for UniqueTotal {
    fn update_batch(&mut self, v: &[ArrayRef]) -> Result<()> {
        let xs = v[0]
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .ok_or_else(|| DataFusionError::Internal("decimal distinct input".into()))?;
        for x in xs.iter().flatten() {
            let n = self.keys.entry(x).or_default();
            if *n == 0 {
                self.inner.add(i256::from_i128(x), 1)?;
            }
            *n = n.checked_add(1).ok_or_else(overflow)?;
        }
        Ok(())
    }
    fn supports_retract_batch(&self) -> bool {
        true
    }
    fn retract_batch(&mut self, v: &[ArrayRef]) -> Result<()> {
        let xs = v[0]
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .ok_or_else(|| DataFusionError::Internal("decimal distinct input".into()))?;
        for x in xs.iter().flatten() {
            let n = self
                .keys
                .get_mut(&x)
                .ok_or_else(|| DataFusionError::Internal("Unknown decimal leaving frame".into()))?;
            *n -= 1;
            if *n == 0 {
                self.keys.remove(&x);
                self.inner.total = self
                    .inner
                    .total
                    .checked_sub(i256::from_i128(x))
                    .ok_or_else(overflow)?;
                self.inner.count -= 1;
            }
        }
        Ok(())
    }
    fn merge_batch(&mut self, v: &[ArrayRef]) -> Result<()> {
        let lists = v[0]
            .as_any()
            .downcast_ref::<datafusion::arrow::array::ListArray>()
            .ok_or_else(|| DataFusionError::Internal("decimal distinct state".into()))?;
        for list in lists.iter().flatten() {
            self.update_batch(&[list])?;
        }
        Ok(())
    }
    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        let values = Decimal128Array::from_iter_values(self.keys.keys().copied())
            .with_precision_and_scale(38, self.inner.scale)?;
        Ok(vec![
            datafusion::common::utils::SingleRowListArrayBuilder::new(Arc::new(values))
                .build_list_scalar(),
        ])
    }
    fn evaluate(&mut self) -> Result<ScalarValue> {
        self.inner.evaluate()
    }
    fn size(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.keys.capacity() * (std::mem::size_of::<(i128, u64)>() + 1)
    }
}
// Merge full representatives across partitions but key them only by UTC.
#[derive(Debug)]
struct TimeSet {
    ty: DataType,
    // A sliding frame can lose the current representative before its peers.
    values: std::collections::BTreeMap<Option<(i64, i32)>, usize>,
}
impl TimeSet {
    fn change(&mut self, v: &[ArrayRef], remove: bool) -> Result<()> {
        use datafusion::arrow::array::{Array, StructArray, TimestampMicrosecondArray};
        let pair = v[0]
            .as_any()
            .downcast_ref::<StructArray>()
            .ok_or_else(|| DataFusionError::Internal("timestamp array input".into()))?;
        let utc = pair
            .column(0)
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .ok_or_else(|| DataFusionError::Internal("timestamp array instant".into()))?;
        let offsets = pair
            .column(1)
            .as_any()
            .downcast_ref::<datafusion::arrow::array::Int32Array>()
            .ok_or_else(|| DataFusionError::Internal("timestamp array offset".into()))?;
        for i in 0..pair.len() {
            let key = pair.is_valid(i).then(|| (utc.value(i), offsets.value(i)));
            if remove {
                let count = self.values.get_mut(&key).ok_or_else(|| {
                    DataFusionError::Internal("Unknown timestamp leaving frame".into())
                })?;
                *count -= 1;
                if *count == 0 {
                    self.values.remove(&key);
                }
            } else {
                *self.values.entry(key).or_default() += 1;
            }
        }
        Ok(())
    }
}
impl Accumulator for TimeSet {
    fn supports_retract_batch(&self) -> bool {
        true
    }
    fn update_batch(&mut self, v: &[ArrayRef]) -> Result<()> {
        self.change(v, false)
    }
    fn retract_batch(&mut self, v: &[ArrayRef]) -> Result<()> {
        self.change(v, true)
    }
    fn merge_batch(&mut self, v: &[ArrayRef]) -> Result<()> {
        let lists = v[0]
            .as_any()
            .downcast_ref::<datafusion::arrow::array::ListArray>()
            .ok_or_else(|| DataFusionError::Internal("timestamp array state".into()))?;
        for list in lists.iter().flatten() {
            self.update_batch(&[list])?;
        }
        Ok(())
    }
    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        Ok(vec![self.evaluate()?])
    }
    fn evaluate(&mut self) -> Result<ScalarValue> {
        if self.values.is_empty() {
            return ScalarValue::try_from(&DataType::new_list(self.ty.clone(), true));
        }
        use datafusion::arrow::array::{Array, Int32Array, StructArray, TimestampMicrosecondArray};
        let DataType::Struct(fields) = &self.ty else {
            return Err(DataFusionError::Internal("timestamp array fields".into()));
        };
        let mut representatives = self.values.keys().copied().collect::<Vec<_>>();
        representatives.dedup_by_key(|pair| pair.map(|v| v.0));
        let utc = TimestampMicrosecondArray::from_iter(
            representatives.iter().map(|pair| pair.map(|v| v.0)),
        )
        .with_data_type(fields[0].data_type().clone());
        let valid = utc.nulls().cloned();
        let offsets = Int32Array::from_iter(representatives.iter().map(|pair| pair.map(|v| v.1)));
        let values = StructArray::try_new(
            fields.clone(),
            vec![Arc::new(utc), Arc::new(offsets)],
            valid,
        )?;
        Ok(
            datafusion::common::utils::SingleRowListArrayBuilder::new(Arc::new(values))
                .build_list_scalar(),
        )
    }
    fn size(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.values.len() * (std::mem::size_of::<(Option<(i64, i32)>, usize)>() + 32)
    }
}
fn distinct_times(ty: DataType) -> Arc<AggregateUDF> {
    let list = DataType::new_list(ty.clone(), true);
    Arc::new(create_udaf(
        "lh_distinct_times",
        vec![ty.clone()],
        Arc::new(list.clone()),
        Volatility::Immutable,
        Arc::new(move |_| {
            Ok(Box::new(TimeSet {
                ty: ty.clone(),
                values: Default::default(),
            }))
        }),
        Arc::new(vec![list]),
    ))
}

fn distinct_total(input: DataType, scale: i8, average: bool) -> Arc<AggregateUDF> {
    Arc::new(create_udaf(
        if average {
            "lh_unique_avg"
        } else {
            "lh_unique_sum"
        },
        vec![input],
        Arc::new(DataType::Decimal128(
            38,
            if average { scale.max(6) } else { scale },
        )),
        Volatility::Immutable,
        Arc::new(move |_| {
            Ok(Box::new(UniqueTotal {
                keys: Default::default(),
                inner: DecimalTotal {
                    total: i256::ZERO,
                    count: 0,
                    scale,
                    average,
                },
            }))
        }),
        Arc::new(vec![DataType::new_list(
            DataType::Decimal128(38, scale),
            true,
        )]),
    ))
}

// The default SQL planner rejects a scale sum above 38 before analyzer rules run.
#[derive(Debug)]
pub(crate) struct WideProduct;
use datafusion::logical_expr::planner::{ExprPlanner, PlannerResult, RawBinaryExpr};
impl ExprPlanner for WideProduct {
    fn plan_binary_op(
        &self,
        expr: RawBinaryExpr,
        schema: &DFSchema,
    ) -> Result<PlannerResult<RawBinaryExpr>> {
        use datafusion::sql::sqlparser::ast::BinaryOperator;
        if matches!(expr.op, BinaryOperator::Plus | BinaryOperator::Minus)
            && let (Ok(left), Ok(right)) = (expr.left.get_type(schema), expr.right.get_type(schema))
        {
            let subtract = expr.op == BinaryOperator::Minus;
            // Date32 interval arithmetic discards the sub-day component.
            // Dynamic intervals need one result type even when only some rows carry time.
            let subday = |e: &Expr, ty: &DataType| match e {
                Expr::Literal(ScalarValue::IntervalMonthDayNano(Some(v)), _) => v.nanoseconds != 0,
                Expr::Literal(ScalarValue::IntervalDayTime(Some(v)), _) => v.milliseconds != 0,
                _ => matches!(
                    ty,
                    DataType::Interval(
                        datafusion::arrow::datatypes::IntervalUnit::DayTime
                            | datafusion::arrow::datatypes::IntervalUnit::MonthDayNano
                    )
                ),
            };
            let midnight = |e: Expr| {
                Expr::Cast(datafusion::logical_expr::expr::Cast::new(
                    Box::new(e),
                    DataType::Timestamp(datafusion::arrow::datatypes::TimeUnit::Microsecond, None),
                ))
            };
            if left == DataType::Date32 && subday(&expr.right, &right) {
                let date = midnight(expr.left);
                return Ok(PlannerResult::Planned(if subtract {
                    date - expr.right
                } else {
                    date + expr.right
                }));
            }
            if !subtract && right == DataType::Date32 && subday(&expr.left, &left) {
                return Ok(PlannerResult::Planned(midnight(expr.right) + expr.left));
            }
            let reverse = !subtract && matches!(left, DataType::Interval(_));
            let (time, interval) = if reverse {
                (right, left)
            } else {
                (left, right)
            };
            if crate::formats::stored_tz(&time) && matches!(interval, DataType::Interval(_)) {
                let args = if reverse {
                    vec![expr.right, expr.left]
                } else {
                    vec![expr.left, expr.right]
                };
                let udf = datafusion::logical_expr::create_udf(
                    if subtract {
                        "__lh_interval_sub"
                    } else {
                        "__lh_interval_add"
                    },
                    vec![time.clone(), interval],
                    time,
                    Volatility::Immutable,
                    Arc::new(move |args| offset_interval(args, subtract)),
                );
                return Ok(PlannerResult::Planned(udf.call(args)));
            }
        }
        if matches!(
            expr.op,
            datafusion::sql::sqlparser::ast::BinaryOperator::Multiply
        ) && let Ok(DataType::Decimal128(_, a @ 0..=38)) = expr.left.get_type(schema)
            && let Ok(DataType::Decimal128(_, b @ 0..=38)) = expr.right.get_type(schema)
            && a + b > 38
        {
            let binary = Expr::BinaryExpr(BinaryExpr::new(
                Box::new(expr.left),
                Operator::Multiply,
                Box::new(expr.right),
            ));
            return Ok(PlannerResult::Planned(
                rewrite_with_formats(binary, schema, &Default::default())?.data,
            ));
        }
        Ok(PlannerResult::Original(expr))
    }
}
