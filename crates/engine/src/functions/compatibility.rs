//! SQL forms used by analytics queries. Preserve the original expressions and window frame.
use super::*;
use datafusion::arrow::datatypes::FieldRef;
use datafusion::logical_expr::ReturnFieldArgs;

pub(super) fn rewrite(f: &mut Function, name: &str) -> Result<()> {
    let window = if name == "COUNT_IF" {
        f.over.take()
    } else {
        None
    };
    let args = positional_exprs(f)
        .ok_or_else(|| syntax(format!("{name} expects positional arguments")))?;
    match (name, args.as_slice()) {
        ("COUNT_IF", [_]) => {
            // Validate before DataFusion can implicitly coerce the condition.
            // SUM ignores NULLs and yields NULL for empty or all-false groups.
            let mut indicator = f.clone();
            set_name(&mut indicator, "__lh_count_if_value")?;
            set_name(f, "sum")?;
            replace_args(f, vec![Expr::Function(indicator)])?;
            f.over = window;
        }
        ("LAST_DAY", [date] | [date, _]) => {
            let part = args
                .get(1)
                .map(date_part_arg)
                .transpose()?
                .unwrap_or(DatePart::Month);
            if !matches!(part, DatePart::Month | DatePart::Quarter | DatePart::Year) {
                return Err(unsupported("LAST_DAY supports month, quarter and year"));
            }
            set_name(f, &format!("__lh_last_day_{}", part.canonical()))?;
            replace_args(f, vec![date.clone()])?;
        }
        ("SPLIT", [_, _]) => set_name(f, "__lh_split")?,
        ("TRY_TO_NUMBER" | "TRY_TO_DECIMAL", [_, rest @ ..]) if rest.len() <= 3 => {
            // The four-argument form always includes a format model.
            if rest.len() == 3
                || matches!(rest.first(), Some(Expr::Value(v)) if v.clone().into_string().is_some())
            {
                return Err(unsupported("Numeric format models are not supported"));
            }
            set_name(f, "__lh_try_to_number")?;
        }
        _ => return Err(syntax(format!("Invalid arguments for {name}"))),
    }
    Ok(())
}

// Convert the significand directly into a scaled integer. No floating-point
// intermediate, including when rounding carries into a new integer digit.
fn decimal(text: &str, precision: u8, scale: i8) -> Option<i128> {
    let text = text.trim();
    let negative = text.starts_with('-');
    let unsigned = text.strip_prefix(['-', '+']).unwrap_or(text);
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i32>().ok()?),
        None => (unsigned, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if whole.is_empty() && fraction.is_empty() {
        return None;
    }
    let keep = whole.len() as i64 + i64::from(exponent) + i64::from(scale);
    let mut n = 0i128;
    for (i, b) in whole.bytes().chain(fraction.bytes()).enumerate() {
        if !b.is_ascii_digit() {
            return None;
        }
        if (i as i64) < keep {
            n = n.checked_mul(10)?.checked_add(i128::from(b - b'0'))?;
        } else if i as i64 == keep && b >= b'5' {
            n = n.checked_add(1)?;
        }
    }
    let padding = keep - (whole.len() + fraction.len()) as i64;
    if padding > 0 && n != 0 {
        n = n.checked_mul(10i128.checked_pow(u32::try_from(padding).ok()?)?)?;
    }
    (n < 10i128.pow(precision.into())).then_some(if negative { -n } else { n })
}

#[derive(Debug, PartialEq, Eq, Hash)]
enum Operation {
    CountIf,
    Number,
    Split,
    LastDay(DatePart),
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Compatible {
    name: &'static str,
    op: Operation,
    signature: Signature,
}

fn decimal_arg(args: &ReturnFieldArgs<'_>, i: usize, default: u8) -> DFResult<u8> {
    match args.scalar_arguments.get(i) {
        None => Ok(default),
        Some(Some(ScalarValue::Int64(Some(v)))) if (0..=38).contains(v) => Ok(*v as u8),
        _ => Err(engine_error(syntax(
            "Expected constant integer precision or scale in 0..38",
        ))),
    }
}

impl ScalarUDFImpl for Compatible {
    fn name(&self) -> &str {
        self.name
    }
    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, types: &[DataType]) -> DFResult<DataType> {
        let text = |ty: &DataType| is_string_like(ty) || *ty == DataType::Null;
        match (&self.op, types) {
            (Operation::CountIf, [DataType::Boolean | DataType::Null]) => Ok(DataType::Int64),
            (Operation::Number, [_, format, ..]) if is_string_like(format) => Err(engine_error(
                unsupported("Numeric format models are not supported"),
            )),
            (Operation::Number, [first, ..]) if text(first) => Ok(DataType::Decimal128(38, 0)),
            (Operation::Split, [a, b]) if text(a) && text(b) => Ok(DataType::Utf8),
            (
                Operation::LastDay(_),
                [
                    DataType::Date32
                    | DataType::Date64
                    | DataType::Timestamp(_, _)
                    | DataType::Null,
                ],
            ) => Ok(DataType::Date32),
            _ => Err(engine_error(invalid_type(format!(
                "Invalid argument types for {}",
                self.name
            )))),
        }
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs<'_>) -> DFResult<FieldRef> {
        let types = args
            .arg_fields
            .iter()
            .map(|f| f.data_type().clone())
            .collect::<Vec<_>>();
        let mut ty = self.return_type(&types)?;
        if self.op == Operation::Number {
            let p = decimal_arg(&args, 1, 38)?;
            let s = decimal_arg(&args, 2, 0)?;
            if p == 0 || s >= p {
                return Err(engine_error(syntax(
                    "TRY_TO_NUMBER requires 1 <= precision <= 38 and 0 <= scale < precision",
                )));
            }
            ty = DataType::Decimal128(p, s as i8);
        }
        Ok(Arc::new(Field::new(self.name, ty, true)))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DFResult<ColumnarValue> {
        let scalar = all_scalar(&args.args);
        let arrays = ColumnarValue::values_to_arrays(&args.args)?;
        let ty = args.return_field.data_type();
        let mut values = Vec::with_capacity(arrays[0].len());
        for i in 0..arrays[0].len() {
            let input = ScalarValue::try_from_array(&arrays[0], i)?;
            let value = match self.op {
                Operation::CountIf => ScalarValue::Int64(
                    matches!(input, ScalarValue::Boolean(Some(true))).then_some(1),
                ),
                Operation::Number => {
                    let DataType::Decimal128(p, s) = *ty else {
                        return Err(DataFusionError::Internal(
                            "Invalid numeric return type".into(),
                        ));
                    };
                    let n = input.try_as_str().flatten().and_then(|v| decimal(v, p, s));
                    ScalarValue::Decimal128(n, p, s)
                }
                Operation::Split => {
                    let sep = ScalarValue::try_from_array(&arrays[1], i)?;
                    let pair = input.try_as_str().flatten().zip(sep.try_as_str().flatten());
                    let json = pair
                        .map(|(s, delimiter)| {
                            let fields = if delimiter.is_empty() {
                                vec![s]
                            } else {
                                s.split(delimiter).collect()
                            };
                            serde_json::to_string(&fields)
                                .map_err(|e| DataFusionError::Execution(e.to_string()))
                        })
                        .transpose()?;
                    ScalarValue::Utf8(json)
                }
                Operation::LastDay(part) => {
                    let date =
                        decode_temporal(&input, arrays[0].data_type()).map_err(engine_error)?;
                    ScalarValue::Date32(
                        date.map(|d| last_day(d.date(), part))
                            .transpose()
                            .map_err(engine_error)?,
                    )
                }
            };
            values.push(value);
        }
        finish_values(values, scalar, ty)
    }
}

fn last_day(date: NaiveDate, part: DatePart) -> Result<i32> {
    let month = match part {
        DatePart::Year => 12,
        DatePart::Quarter => date.month().div_ceil(3) * 3,
        _ => date.month(),
    };
    let day = days_in_month(date.year(), month)?;
    let end = NaiveDate::from_ymd_opt(date.year(), month, day)
        .ok_or_else(|| EngineError::new(ErrorCode::NumericValueOutOfRange, "LAST_DAY overflow"))?;
    Ok((end - epoch_date()).num_days() as i32)
}

pub(super) fn register(ctx: &SessionContext) {
    for (name, op, arity) in [
        ("__lh_count_if_value", Operation::CountIf, 1),
        (
            "__lh_last_day_month",
            Operation::LastDay(DatePart::Month),
            1,
        ),
        (
            "__lh_last_day_quarter",
            Operation::LastDay(DatePart::Quarter),
            1,
        ),
        ("__lh_last_day_year", Operation::LastDay(DatePart::Year), 1),
        ("__lh_split", Operation::Split, 2),
        ("__lh_try_to_number", Operation::Number, 1),
    ] {
        let signature = if op == Operation::Number {
            Signature::one_of(
                (1..=3).map(TypeSignature::Any).collect(),
                Volatility::Immutable,
            )
        } else {
            Signature::any(arity, Volatility::Immutable)
        };
        ctx.register_udf(ScalarUDF::new_from_impl(Compatible {
            name,
            op,
            signature,
        }));
    }
}
