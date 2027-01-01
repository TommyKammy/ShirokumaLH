//! SQL forms used by analytics queries. Preserve the original expressions and window frame.
use super::*;
use datafusion::arrow::datatypes::FieldRef;
use datafusion::logical_expr::ReturnFieldArgs;

pub(super) fn rewrite(f: &mut Function, name: &str) -> Result<()> {
    let window = if matches!(name, "BOOLAND_AGG" | "BOOLOR_AGG" | "COUNT_IF") {
        f.over.take()
    } else {
        None
    };
    let args = positional_exprs(f)
        .ok_or_else(|| syntax(format!("{name} expects positional arguments")))?;
    match (name, args.as_slice()) {
        (n, [_]) if crate::functions::is_calendar_extractor(n) => {
            set_name(f, &format!("__lh_{}", n.to_ascii_lowercase()))?
        }
        ("BOOLAND" | "BOOLOR" | "BOOLXOR", [_, _]) | ("BOOLNOT", [_]) => {
            set_name(f, &format!("__lh_{}", name.to_ascii_lowercase()))?
        }
        ("BOOLAND_AGG" | "BOOLOR_AGG", [_]) => {
            if let Some(window) = &window
                && !matches!(window, ast::WindowType::WindowSpec(spec)
                if spec.window_name.is_none() && spec.order_by.is_empty() && spec.window_frame.is_none())
            {
                return Err(unsupported(
                    "Boolean aggregate windows support only PARTITION BY",
                ));
            }
            let mut value = f.clone();
            set_name(&mut value, "__lh_aggregate_bool")?;
            set_name(
                f,
                if name == "BOOLAND_AGG" {
                    "bool_and"
                } else {
                    "bool_or"
                },
            )?;
            replace_args(f, vec![Expr::Function(value)])?;
            f.over = window;
        }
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
            if !matches!(
                part,
                DatePart::Month | DatePart::Quarter | DatePart::Year | DatePart::Week
            ) {
                return Err(unsupported(
                    "LAST_DAY supports week, month, quarter and year",
                ));
            }
            set_name(f, &format!("__lh_last_day_{}", part.canonical()))?;
            replace_args(f, vec![date.clone()])?;
        }
        ("ADD_MONTHS" | "NEXT_DAY" | "PREVIOUS_DAY", [_, _]) => {
            set_name(f, &format!("__lh_{}", name.to_ascii_lowercase()))?
        }
        ("BIT_SHIFTLEFT" | "BIT_SHIFTRIGHT" | "BIT_AND" | "BIT_OR" | "BIT_XOR", [_, _])
        | ("BIT_NOT", [_]) => set_name(
            f,
            &format!("__lh_{}", name.replace('_', "").to_ascii_lowercase()),
        )?,
        ("SPLIT", [_, _]) => set_name(f, "__lh_split")?,
        ("BASE64_ENCODE", [_] | [_, _] | [_, _, _])
        | ("BASE64_DECODE_STRING" | "TRY_BASE64_DECODE_STRING", [_] | [_, _])
        | ("INITCAP", [_] | [_, _])
        | ("TRANSLATE", [_, _, _])
        | ("EDITDISTANCE" | "CHARINDEX", [_, _] | [_, _, _])
        | ("INSERT" | "HAVERSINE", [_, _, _, _])
        | ("GETBIT" | "BITSHIFTLEFT" | "BITSHIFTRIGHT" | "BITAND" | "BITOR" | "BITXOR", [_, _])
        | (
            "SOUNDEX" | "SOUNDEX_P123" | "RTRIMMED_LENGTH" | "UNICODE" | "BIT_LENGTH" | "BITNOT"
            | "SPACE" | "SQUARE" | "HOUR" | "MINUTE" | "SECOND",
            [_],
        )
        | ("TIME_FROM_PARTS", [_, _, _] | [_, _, _, _])
        | ("TIMESTAMP_FROM_PARTS", [_, _, _, _, _, _] | [_, _, _, _, _, _, _]) => {
            set_name(f, &format!("__lh_{}", name.to_ascii_lowercase()))?
        }
        ("DATE_FROM_PARTS", [_, _, _]) => set_name(f, "__lh_date_from_parts")?,
        ("SPLIT_PART", [_, _, _]) => set_name(f, "__lh_split_part")?,
        ("STRTOK", [_] | [_, _] | [_, _, _]) => {
            let mut args = args;
            if args.len() == 1 {
                args.push(Expr::Value(
                    Value::SingleQuotedString(" ".into()).with_empty_span(),
                ));
            }
            if args.len() == 2 {
                args.push(Expr::Value(
                    Value::Number("1".into(), false).with_empty_span(),
                ));
            }
            set_name(f, "__lh_strtok")?;
            replace_args(f, args)?;
        }
        ("STARTSWITH", [_, _]) => set_name(f, "starts_with")?,
        ("ENDSWITH", [_, _]) => set_name(f, "ends_with")?,
        ("TRY_TO_BOOLEAN" | "TRY_TO_DOUBLE", [_]) => {
            set_name(f, &format!("__lh_{}", name.to_ascii_lowercase()))?
        }
        ("TRY_TO_DOUBLE", [_, _]) => {
            return Err(unsupported("Numeric format models are not supported"));
        }
        ("DIV0" | "DIV0NULL", [_, _]) => {
            set_name(f, &format!("__lh_{}", name.to_ascii_lowercase()))?
        }
        ("TRY_TO_DATE" | "TRY_TO_TIMESTAMP", [_] | [_, _]) => {
            let model = match args.get(1) {
                None => "AUTO".to_owned(),
                Some(Expr::Value(v)) => v
                    .clone()
                    .into_string()
                    .ok_or_else(|| unsupported("Expected a date format literal"))?
                    .to_ascii_uppercase(),
                _ => return Err(unsupported("Expected a date format literal")),
            };
            let valid = match model.as_str() {
                "AUTO" | "YYYY-MM-DD" | "YYYYMMDD" | "YYYY/MM/DD" | "MM/DD/YYYY" => true,
                "YYYY-MM-DD HH24:MI:SS"
                | "YYYY-MM-DD HH24:MI:SS.FF3"
                | "YYYY-MM-DD HH24:MI:SS.FF6" => name == "TRY_TO_TIMESTAMP",
                _ => false,
            };
            if !valid {
                return Err(unsupported("Unsupported date or timestamp format"));
            }
            set_name(f, &format!("__lh_{}", name.to_ascii_lowercase()))?;
        }
        ("DAYNAME" | "MONTHNAME" | "ZEROIFNULL" | "NULLIFZERO", [_]) => {
            set_name(f, &format!("__lh_{}", name.to_ascii_lowercase()))?;
        }
        ("TRY_TO_NUMBER" | "TRY_TO_DECIMAL" | "TRY_TO_NUMERIC", [_, rest @ ..])
            if rest.len() <= 3 =>
        {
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
pub(crate) fn decimal(text: &str, precision: u8, scale: i8) -> Option<i128> {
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
enum CalendarField {
    Day,
    Ordinal,
    SundayZero,
    MondayOne,
    Week,
    WeekYear,
    Year,
    Month,
    Quarter,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub(super) struct WeekRules {
    start: u32,
    jan1: bool,
}

impl WeekRules {
    pub(super) fn new(params: &std::collections::BTreeMap<String, String>) -> Self {
        Self {
            start: params
                .get("WEEK_START")
                .and_then(|v| v.parse().ok())
                .filter(|n| *n <= 7)
                .unwrap_or(0),
            jan1: params.get("WEEK_OF_YEAR_POLICY").is_some_and(|v| v == "1"),
        }
    }

    pub(super) fn offset(self, date: NaiveDate) -> i64 {
        i64::from((date.weekday().num_days_from_monday() + 7 - self.start.saturating_sub(1)) % 7)
    }

    fn first(self, date: NaiveDate) -> Result<NaiveDate> {
        add_days(date, -self.offset(date))
    }

    fn parts(self, date: NaiveDate) -> Result<(i64, i64)> {
        let first_day = self.first(date)?;
        // Policy 0 assigns the week to the year containing its fourth day.
        let year = if self.jan1 {
            date.year()
        } else {
            add_days(first_day, 3)?.year()
        };
        let anchor = NaiveDate::from_ymd_opt(year, 1, if self.jan1 { 1 } else { 4 })
            .ok_or_else(|| invalid_type("Week year out of range"))?;
        Ok((
            i64::from(year),
            1 + (first_day - self.first(anchor)?).num_days() / 7,
        ))
    }
}

impl CalendarField {
    fn extract(&self, d: NaiveDate) -> i64 {
        match self {
            Self::Day => i64::from(d.day()),
            Self::Ordinal => i64::from(d.ordinal()),
            Self::SundayZero => i64::from(d.weekday().num_days_from_sunday()),
            Self::MondayOne => i64::from(d.weekday().number_from_monday()),
            Self::Week => i64::from(d.iso_week().week()),
            Self::WeekYear => i64::from(d.iso_week().year()),
            Self::Year => i64::from(d.year()),
            Self::Month => i64::from(d.month()),
            Self::Quarter => i64::from(d.month().div_ceil(3)),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
enum Operation {
    Calendar(CalendarField),
    WeekTrunc,
    AggregateBool,
    Logical,
    RtrimmedLength,
    Soundex(bool),
    Unicode,
    BitLength,
    BitInteger,
    IntegerArg,
    GetBit,
    ShiftLeft,
    ShiftRight,
    BitAnd,
    BitOr,
    BitXor,
    BitNot,
    CountIf,
    Number,
    Split,
    LastDay(DatePart),
    DayName,
    MonthName,
    TryDate,
    Clock(DatePart),
    TimeFromParts,
    TimestampFromParts,
    DateFromParts,
    AddMonths,
    NextDay,
    PreviousDay,
    TryTimestamp,
    TryBoolean,
    TryDouble,
    Strtok,
    Initcap,
    Translate,
    EditDistance,
    CharIndex,
    Insert,
    Space,
    Base64Encode,
    Base64Decode { tolerant: bool },
    Square,
    Haversine,
    Divide { null_divisor_zero: bool },
    SplitPart,
    NullIfZero,
    ZeroIfNull,
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Compatible {
    weeks: WeekRules,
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
        let integer = |ty: &DataType| {
            ty.is_integer() || matches!(ty, DataType::Decimal128(_, 0) | DataType::Null)
        };
        match (&self.op, types) {
            (Operation::IntegerArg, [arg]) if integer(arg) => Ok(DataType::Int64),
            (Operation::Initcap | Operation::Translate, args) if args.iter().all(text) => {
                Ok(DataType::Utf8)
            }
            (Operation::EditDistance | Operation::CharIndex, [a, b]) if text(a) && text(b) => {
                Ok(DataType::Int64)
            }
            (Operation::EditDistance | Operation::CharIndex, [a, b, pos])
                if text(a) && text(b) && integer(pos) =>
            {
                Ok(DataType::Int64)
            }
            (Operation::Base64Encode, [a, rest @ ..])
                if (text(a) || is_binary_like(a))
                    && rest.first().is_none_or(integer)
                    && rest.get(1).is_none_or(text) =>
            {
                Ok(DataType::Utf8)
            }
            (Operation::Base64Decode { .. }, args) if args.iter().all(text) => Ok(DataType::Utf8),
            (Operation::Calendar(_) | Operation::Clock(_), [t]) if crate::formats::stored_tz(t) => {
                Ok(DataType::Int64)
            }
            (Operation::WeekTrunc, [t]) if crate::formats::stored_tz(t) => Ok(t.clone()),
            (Operation::AddMonths, [t, n]) if crate::formats::stored_tz(t) && integer(n) => {
                Ok(t.clone())
            }
            (Operation::LastDay(_), [t]) if crate::formats::stored_tz(t) => Ok(DataType::Date32),
            (Operation::NextDay | Operation::PreviousDay, [t, d])
                if crate::formats::stored_tz(t) && text(d) =>
            {
                Ok(DataType::Date32)
            }
            (Operation::DayName | Operation::MonthName, [t]) if crate::formats::stored_tz(t) => {
                Ok(DataType::Utf8)
            }
            (Operation::Space, [n]) if integer(n) => Ok(DataType::Utf8),
            (Operation::Insert, [a, pos, len, b])
                if text(a) && integer(pos) && integer(len) && text(b) =>
            {
                Ok(DataType::Utf8)
            }
            (Operation::Soundex(_), [a]) if text(a) => Ok(DataType::Utf8),
            (Operation::RtrimmedLength | Operation::Unicode, [a]) if text(a) => Ok(DataType::Int64),
            (Operation::BitLength, [a])
                if text(a)
                    || matches!(
                        a,
                        DataType::Binary
                            | DataType::LargeBinary
                            | DataType::BinaryView
                            | DataType::FixedSizeBinary(_)
                    ) =>
            {
                Ok(DataType::Int64)
            }
            (Operation::Haversine, [_, _, _, _])
                if types
                    .iter()
                    .all(|t| is_numeric_type(t) || *t == DataType::Null) =>
            {
                Ok(DataType::Float64)
            }
            (Operation::Square, [a]) if is_numeric_type(a) || *a == DataType::Null => {
                Ok(DataType::Float64)
            }
            (
                Operation::Calendar(_),
                [
                    DataType::Date32
                    | DataType::Date64
                    | DataType::Timestamp(_, _)
                    | DataType::Null,
                ],
            ) => Ok(DataType::Int64),
            (
                Operation::WeekTrunc,
                [
                    ty @ (DataType::Date32
                    | DataType::Date64
                    | DataType::Timestamp(_, _)
                    | DataType::Null),
                ],
            ) => Ok(ty.clone()),
            (
                Operation::GetBit
                | Operation::ShiftLeft
                | Operation::ShiftRight
                | Operation::BitInteger
                | Operation::BitNot
                | Operation::BitAnd
                | Operation::BitOr
                | Operation::BitXor,
                args,
            ) if args
                .iter()
                .all(|ty| is_numeric_type(ty) || is_string_like(ty) || *ty == DataType::Null) =>
            {
                if !matches!(self.op, Operation::GetBit | Operation::BitInteger) {
                    return Ok(DataType::Decimal128(38, 0));
                }
                Ok(DataType::Int64)
            }
            (Operation::Logical, args)
                if args.iter().all(|ty| {
                    matches!(ty, DataType::Boolean | DataType::Null) || is_numeric_type(ty)
                }) =>
            {
                Ok(DataType::Boolean)
            }
            (Operation::AggregateBool, [ty])
                if matches!(ty, DataType::Boolean | DataType::Null) || is_numeric_type(ty) =>
            {
                Ok(DataType::Boolean)
            }
            (Operation::CountIf, [DataType::Boolean | DataType::Null]) => Ok(DataType::Int64),
            (Operation::Number, [_, format, ..]) if is_string_like(format) => Err(engine_error(
                unsupported("Numeric format models are not supported"),
            )),
            (Operation::Number, [first, ..]) if text(first) => Ok(DataType::Decimal128(38, 0)),
            (Operation::Split, [a, b]) if text(a) && text(b) => Ok(DataType::Utf8),
            (Operation::TryBoolean, [a]) if text(a) => Ok(DataType::Boolean),
            (
                Operation::AddMonths,
                [
                    first @ (DataType::Date32 | DataType::Date64 | DataType::Timestamp(_, _)),
                    amount,
                ],
            ) if integer(amount) => Ok(first.clone()),
            (Operation::AddMonths, [DataType::Null, amount]) if integer(amount) => {
                Ok(DataType::Date32)
            }
            (
                Operation::NextDay | Operation::PreviousDay,
                [
                    DataType::Date32
                    | DataType::Date64
                    | DataType::Timestamp(_, _)
                    | DataType::Null,
                    day,
                ],
            ) if text(day) => Ok(DataType::Date32),
            (
                Operation::Clock(_),
                [
                    DataType::Time32(_)
                    | DataType::Time64(_)
                    | DataType::Timestamp(_, _)
                    | DataType::Null,
                ],
            ) => Ok(DataType::Int64),
            (Operation::TimeFromParts, [_, _, _] | [_, _, _, _]) if types.iter().all(integer) => {
                Ok(DataType::Time64(TimeUnit::Microsecond))
            }
            (Operation::TimestampFromParts, [_, _, _, _, _, _] | [_, _, _, _, _, _, _])
                if types.iter().all(integer) =>
            {
                Ok(DataType::Timestamp(TimeUnit::Microsecond, None))
            }
            (Operation::DateFromParts, [_, _, _]) if types.iter().all(integer) => {
                Ok(DataType::Date32)
            }
            (Operation::TryDouble, [a]) if text(a) => Ok(DataType::Float64),
            (Operation::SplitPart | Operation::Strtok, [a, b, pos])
                if text(a) && text(b) && integer(pos) =>
            {
                Ok(DataType::Utf8)
            }
            (Operation::TryDate | Operation::TryTimestamp, [a] | [a, _]) if text(a) => {
                Ok(if self.op == Operation::TryDate {
                    DataType::Date32
                } else {
                    DataType::Timestamp(TimeUnit::Microsecond, None)
                })
            }
            (Operation::Divide { .. }, [a, b]) => division_type(a, b),
            (Operation::NullIfZero | Operation::ZeroIfNull, [DataType::Null]) => {
                Ok(DataType::Int64)
            }
            (Operation::NullIfZero | Operation::ZeroIfNull, [ty]) if is_numeric_type(ty) => {
                Ok(ty.clone())
            }
            (
                Operation::LastDay(_) | Operation::DayName | Operation::MonthName,
                [
                    DataType::Date32
                    | DataType::Date64
                    | DataType::Timestamp(_, _)
                    | DataType::Null,
                ],
            ) => Ok(if matches!(self.op, Operation::LastDay(_)) {
                DataType::Date32
            } else {
                DataType::Utf8
            }),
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
            if p == 0 || s > p || s > 37 {
                return Err(engine_error(syntax(
                    "TRY_TO_NUMBER requires 1 <= precision <= 38 and 0 <= scale <= min(precision, 37)",
                )));
            }
            ty = DataType::Decimal128(p, s as i8);
        }
        Ok(Arc::new(Field::new(self.name, ty, true)))
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DFResult<ColumnarValue> {
        // Keep BIGINT columns on the native vector path. Scale-zero decimals
        // still go through integer_arg for checked narrowing.
        if self.op == Operation::IntegerArg
            && let [input] = args.args.as_slice()
            && input.data_type() == DataType::Int64
        {
            return Ok(input.clone());
        }
        let scalar = all_scalar(&args.args);
        let arrays = ColumnarValue::values_to_arrays(&args.args)?;
        let ty = args.return_field.data_type();
        let mut values = Vec::with_capacity(arrays[0].len());
        let model = match (&self.op, args.args.get(1)) {
            (Operation::TryDate | Operation::TryTimestamp, Some(ColumnarValue::Scalar(v))) => v
                .try_as_str()
                .flatten()
                .ok_or_else(|| engine_error(unsupported("Expected date format literal")))?
                .to_ascii_uppercase(),
            (Operation::TryDate | Operation::TryTimestamp, Some(_)) => {
                return Err(engine_error(unsupported("Expected date format literal")));
            }
            _ => String::new(),
        };
        // Bound generated text before allocating it, even for column arguments.
        let mut remaining = 16 * 1024 * 1024usize;
        for i in 0..arrays[0].len() {
            let input = ScalarValue::try_from_array(&arrays[0], i)?;
            let value = match self.op {
                Operation::Calendar(ref field) => {
                    let value =
                        decode_temporal(&input, arrays[0].data_type()).map_err(engine_error)?;
                    ScalarValue::Int64(
                        value
                            .map(|v| -> Result<i64> {
                                let date = v.date();
                                Ok(match self.name {
                                    "__lh_week" | "__lh_weekofyear" => self.weeks.parts(date)?.1,
                                    "__lh_yearofweek" => self.weeks.parts(date)?.0,
                                    "__lh_dayofweek" if self.weeks.start != 0 => {
                                        self.weeks.offset(date) + 1
                                    }
                                    _ => field.extract(date),
                                })
                            })
                            .transpose()
                            .map_err(engine_error)?,
                    )
                }
                Operation::WeekTrunc => {
                    if let Some(v) = decode_temporal(&input, ty).map_err(engine_error)? {
                        let date = self.weeks.first(v.date()).map_err(engine_error)?;
                        let local = date.and_hms_opt(0, 0, 0).expect("midnight");
                        let value = match v {
                            TemporalValue::Date(_) => TemporalValue::Date(date),
                            TemporalValue::Naive(_) => TemporalValue::Naive(local),
                            TemporalValue::Zoned { tz, .. } => TemporalValue::Zoned {
                                local,
                                tz,
                                epoch: local_to_epoch_nanos(local, Some(tz))
                                    .map_err(engine_error)?,
                            },
                        };
                        encode_temporal(&value, ty).map_err(engine_error)?
                    } else {
                        null_scalar(ty).map_err(engine_error)?
                    }
                }
                Operation::AddMonths | Operation::NextDay | Operation::PreviousDay => {
                    let arg = ScalarValue::try_from_array(&arrays[1], i)?;
                    if input.is_null() || arg.is_null() {
                        null_scalar(ty).map_err(engine_error)?
                    } else {
                        let value = decode_temporal(&input, arrays[0].data_type())
                            .map_err(engine_error)?
                            .ok_or_else(|| {
                                engine_error(invalid_type("Expected a date or timestamp"))
                            })?;
                        let result = if self.op == Operation::AddMonths {
                            let amount = integer_arg(&arg)?;
                            add_calendar_months(value, amount).map_err(engine_error)?
                        } else {
                            let day = arg.try_as_str().flatten().ok_or_else(|| {
                                engine_error(invalid_type("Expected weekday name"))
                            })?;
                            TemporalValue::Date(
                                adjacent_weekday(value.date(), day, self.op == Operation::NextDay)
                                    .map_err(engine_error)?,
                            )
                        };
                        encode_temporal(&result, ty).map_err(engine_error)?
                    }
                }
                Operation::Clock(part) => {
                    let nanos = match &input {
                        ScalarValue::Time32Second(v) => v.map(|n| i128::from(n) * NANOS_PER_SECOND),
                        ScalarValue::Time32Millisecond(v) => {
                            v.map(|n| i128::from(n) * NANOS_PER_MILLI)
                        }
                        ScalarValue::Time64Microsecond(v) => {
                            v.map(|n| i128::from(n) * NANOS_PER_MICRO)
                        }
                        ScalarValue::Time64Nanosecond(v) => v.map(i128::from),
                        _ => decode_temporal(&input, arrays[0].data_type())
                            .map_err(engine_error)?
                            .map(|t| epoch_nanos_from_naive(t.local()).rem_euclid(DAY_NS)),
                    };
                    let modulus = if part == DatePart::Hour { 24 } else { 60 };
                    ScalarValue::Int64(
                        nanos
                            .map(|n| (n / part.unit_nanos().expect("clock unit") % modulus) as i64),
                    )
                }
                Operation::TimeFromParts | Operation::TimestampFromParts => {
                    if arrays
                        .iter()
                        .any(|a| a.data_type() == &DataType::Null || a.is_null(i))
                    {
                        null_scalar(ty).map_err(engine_error)?
                    } else {
                        let mut parts = [0i64; 7];
                        let start = if self.op == Operation::TimeFromParts {
                            3
                        } else {
                            0
                        };
                        for (a, n) in arrays.iter().zip(&mut parts[start..]) {
                            *n = integer_arg(&ScalarValue::try_from_array(a, i)?)?;
                        }
                        clock_from_parts(parts, start == 0).map_err(engine_error)?
                    }
                }
                Operation::DateFromParts => {
                    // An untyped SQL NULL is an Arrow NullArray without a validity bitmap.
                    if arrays
                        .iter()
                        .any(|a| a.data_type() == &DataType::Null || a.is_null(i))
                    {
                        ScalarValue::Date32(None)
                    } else {
                        let part = |a: &ArrayRef| integer_arg(&ScalarValue::try_from_array(a, i)?);
                        let date = date_from_parts(
                            part(&arrays[0])?,
                            part(&arrays[1])?,
                            part(&arrays[2])?,
                        )
                        .ok_or_else(|| {
                            engine_error(EngineError::new(
                                ErrorCode::NumericValueOutOfRange,
                                "DATE_FROM_PARTS out of range",
                            ))
                        })?;
                        ScalarValue::Date32(Some((date - epoch_date()).num_days() as i32))
                    }
                }
                Operation::ZeroIfNull | Operation::NullIfZero => {
                    let zero = ScalarValue::new_zero(ty)?;
                    if self.op == Operation::ZeroIfNull {
                        if input.is_null() { zero } else { input }
                    } else if input.is_null()
                        || input == zero
                        || matches!(input, ScalarValue::Float32(Some(x)) if x == 0.0)
                        || matches!(input, ScalarValue::Float64(Some(x)) if x == 0.0)
                    {
                        ScalarValue::try_from(ty)?
                    } else {
                        input
                    }
                }
                Operation::TryDate | Operation::TryTimestamp => {
                    let us = input.try_as_str().flatten().and_then(|s| {
                        try_temporal(s.trim(), &model, self.op == Operation::TryTimestamp)
                    });
                    if self.op == Operation::TryDate {
                        ScalarValue::Date32(us.map(|v| v.div_euclid(86_400_000_000) as i32))
                    } else {
                        ScalarValue::TimestampMicrosecond(us, None)
                    }
                }
                Operation::Divide { null_divisor_zero } => {
                    let rhs = ScalarValue::try_from_array(&arrays[1], i)?;
                    divide(&input, &rhs, ty, null_divisor_zero)?
                }
                Operation::DayName | Operation::MonthName => {
                    let date =
                        decode_temporal(&input, arrays[0].data_type()).map_err(engine_error)?;
                    let fmt = if self.op == Operation::DayName {
                        "%a"
                    } else {
                        "%b"
                    };
                    ScalarValue::Utf8(date.map(|d| d.date().format(fmt).to_string()))
                }
                Operation::TryBoolean => {
                    ScalarValue::Boolean(input.try_as_str().flatten().and_then(|s| {
                        match s.to_ascii_lowercase().as_str() {
                            "true" | "t" | "yes" | "y" | "on" | "1" => Some(true),
                            "false" | "f" | "no" | "n" | "off" | "0" => Some(false),
                            _ => None,
                        }
                    }))
                }
                Operation::TryDouble => {
                    ScalarValue::Float64(input.try_as_str().flatten().and_then(|s| {
                        let s = s.trim_ascii();
                        let value = s.parse::<f64>().ok()?;
                        if value.is_nan() {
                            return s.eq_ignore_ascii_case("nan").then_some(value);
                        }
                        // An overflowing numeric literal is not explicit infinity.
                        let literal = s.trim_start_matches(['+', '-']);
                        (!value.is_infinite()
                            || literal.eq_ignore_ascii_case("inf")
                            || literal.eq_ignore_ascii_case("infinity"))
                        .then_some(value)
                    }))
                }
                Operation::RtrimmedLength => ScalarValue::Int64(
                    input
                        .try_as_str()
                        .flatten()
                        .map(|s| s.trim_end().chars().count() as i64),
                ),
                Operation::Soundex(p123) => {
                    ScalarValue::Utf8(input.try_as_str().flatten().map(|s| soundex(s, p123)))
                }
                Operation::Unicode => ScalarValue::Int64(
                    input
                        .try_as_str()
                        .flatten()
                        .map(|s| s.chars().next().map_or(0, |v| v as i64)),
                ),
                Operation::BitLength => {
                    let length = match &input {
                        ScalarValue::Binary(Some(v))
                        | ScalarValue::LargeBinary(Some(v))
                        | ScalarValue::BinaryView(Some(v))
                        | ScalarValue::FixedSizeBinary(_, Some(v)) => Some(v.len()),
                        v => v.try_as_str().flatten().map(str::len),
                    };
                    ScalarValue::Int64(length.map(|n| n as i64 * 8))
                }
                Operation::Haversine => {
                    if arrays
                        .iter()
                        .any(|a| a.data_type() == &DataType::Null || a.is_null(i))
                    {
                        ScalarValue::Float64(None)
                    } else {
                        let radians = |j: usize| -> DFResult<f64> {
                            Ok(f64::try_from(
                                ScalarValue::try_from_array(&arrays[j], i)?
                                    .cast_to(&DataType::Float64)?,
                            )?
                            .to_radians())
                        };
                        let (lat, lon, to_lat, to_lon) =
                            (radians(0)?, radians(1)?, radians(2)?, radians(3)?);
                        let h = ((to_lat - lat) / 2.0).sin().powi(2)
                            + lat.cos() * to_lat.cos() * ((to_lon - lon) / 2.0).sin().powi(2);
                        // Radius 6371 km. Clamp roundoff near antipodal points.
                        ScalarValue::Float64(Some(12742.0 * h.clamp(0.0, 1.0).sqrt().asin()))
                    }
                }
                Operation::Square => {
                    let ScalarValue::Float64(v) = input.cast_to(&DataType::Float64)? else {
                        return Err(engine_error(invalid_type("SQUARE expects numeric input")));
                    };
                    ScalarValue::Float64(v.map(|x| x * x))
                }
                Operation::Base64Encode
                | Operation::Base64Decode { .. }
                | Operation::Initcap
                | Operation::Translate
                | Operation::EditDistance
                | Operation::CharIndex
                | Operation::Insert
                | Operation::Space => {
                    if arrays
                        .iter()
                        .any(|a| a.data_type() == &DataType::Null || a.is_null(i))
                    {
                        null_scalar(ty).map_err(engine_error)?
                    } else {
                        let args = arrays
                            .iter()
                            .map(|a| ScalarValue::try_from_array(a, i))
                            .collect::<DFResult<Vec<_>>>()?;
                        text_operation(&self.op, &args, &mut remaining)?
                    }
                }
                Operation::SplitPart | Operation::Strtok => {
                    let sep = ScalarValue::try_from_array(&arrays[1], i)?;
                    let pos = ScalarValue::try_from_array(&arrays[2], i)?;
                    let pair = input.try_as_str().flatten().zip(sep.try_as_str().flatten());
                    let result = match (pair, pos) {
                        (Some((s, delimiter)), pos) if !pos.is_null() => {
                            let n = match pos {
                                ScalarValue::UInt64(Some(n)) => i128::from(n),
                                _ => i128::from(integer_arg(&pos)?),
                            };
                            if self.op == Operation::Strtok {
                                n.checked_sub(1)
                                    .and_then(|idx| usize::try_from(idx).ok())
                                    .and_then(|idx| {
                                        s.split(|c: char| delimiter.contains(c))
                                            .filter(|part| !part.is_empty())
                                            .nth(idx)
                                    })
                                    .map(str::to_owned)
                            } else {
                                Some(split_part(s, delimiter, n).to_owned())
                            }
                        }
                        _ => None,
                    };
                    ScalarValue::Utf8(result)
                }
                Operation::GetBit | Operation::ShiftLeft | Operation::ShiftRight => {
                    let value = wide_integer(input)?;
                    let pos = wide_integer(ScalarValue::try_from_array(&arrays[1], i)?)?;
                    let result = match value.zip(pos) {
                        None => None,
                        Some((n, p @ 0..=127)) => Some(match self.op {
                            Operation::GetBit => (n >> p) & 1,
                            Operation::ShiftLeft => n << p,
                            _ => n >> p,
                        }),
                        _ => {
                            return Err(engine_error(invalid_type("Expected bit position 0..127")));
                        }
                    };
                    if matches!(self.op, Operation::GetBit) {
                        ScalarValue::Int64(result.map(|v| v as i64))
                    } else {
                        bit_result(result)?
                    }
                }
                Operation::BitNot => bit_result(wide_integer(input)?.map(|v| !v))?,
                Operation::BitAnd | Operation::BitOr | Operation::BitXor => {
                    let left = wide_integer(input)?;
                    let right = wide_integer(ScalarValue::try_from_array(&arrays[1], i)?)?;
                    bit_result(left.zip(right).map(|(a, b)| match self.op {
                        Operation::BitAnd => a & b,
                        Operation::BitOr => a | b,
                        _ => a ^ b,
                    }))?
                }
                Operation::IntegerArg => ScalarValue::Int64(if input.is_null() {
                    None
                } else {
                    Some(integer_arg(&input)?)
                }),
                Operation::BitInteger => ScalarValue::Int64(bit_integer(input)?),
                Operation::Logical => {
                    let a = rounded_flag(input)?;
                    let b = if arrays.len() == 2 {
                        rounded_flag(ScalarValue::try_from_array(&arrays[1], i)?)?
                    } else {
                        None
                    };
                    ScalarValue::Boolean(match self.name {
                        "__lh_boolnot" => a.map(|x| !x),
                        "__lh_booland" if a == Some(false) || b == Some(false) => Some(false),
                        "__lh_boolor" if a == Some(true) || b == Some(true) => Some(true),
                        "__lh_booland" => a.zip(b).map(|(x, y)| x && y),
                        "__lh_boolor" => a.zip(b).map(|(x, y)| x || y),
                        _ => a.zip(b).map(|(x, y)| x != y),
                    })
                }
                Operation::AggregateBool => ScalarValue::Boolean(match input {
                    ScalarValue::Boolean(v) => v,
                    ref n if n.is_null() => None,
                    ScalarValue::Float32(Some(x)) => Some(x != 0.0),
                    ScalarValue::Float64(Some(x)) => Some(x != 0.0),
                    n => Some(n != ScalarValue::new_zero(&n.data_type())?),
                }),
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
                        date.map(|d| {
                            if part == DatePart::Week {
                                Ok((add_days(self.weeks.first(d.date())?, 6)? - epoch_date())
                                    .num_days() as i32)
                            } else {
                                last_day(d.date(), part)
                            }
                        })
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

// The optional alphabet replaces positions 62, 63 and padding, in order.
fn base64_symbols(value: Option<&ScalarValue>) -> DFResult<[u8; 3]> {
    let custom = value
        .and_then(|v| v.try_as_str().flatten())
        .unwrap_or("")
        .as_bytes();
    let mut symbols = *b"+/=";
    if custom.len() <= 3
        && custom
            .iter()
            .all(|c| c.is_ascii_graphic() && !c.is_ascii_alphanumeric())
    {
        symbols[..custom.len()].copy_from_slice(custom);
        let [a, b, c] = symbols;
        if a != b && a != c && b != c {
            return Ok(symbols);
        }
    }
    Err(engine_error(invalid_type("Invalid Base64 alphabet")))
}

// English Soundex. H and W do not split a run of like consonants.
fn soundex(text: &str, p123: bool) -> String {
    fn code(letter: u8) -> u8 {
        match letter {
            b'B' | b'F' | b'P' | b'V' => 1,
            b'C' | b'G' | b'J' | b'K' | b'Q' | b'S' | b'X' | b'Z' => 2,
            b'D' | b'T' => 3,
            b'L' => 4,
            b'M' | b'N' => 5,
            b'R' => 6,
            _ => 0,
        }
    }
    let mut letters = text
        .bytes()
        .filter(u8::is_ascii_alphabetic)
        .map(|b| b.to_ascii_uppercase());
    let Some(first) = letters.next() else {
        return String::new();
    };
    let mut result = String::with_capacity(4);
    result.push(first as char);
    let mut last = if p123 { 0 } else { code(first) };
    for letter in letters {
        if matches!(letter, b'H' | b'W') {
            continue;
        }
        let digit = code(letter);
        if digit != 0 && digit != last {
            result.push((b'0' + digit) as char);
            if result.len() == 4 {
                break;
            }
        }
        last = digit;
    }
    while result.len() < 4 {
        result.push('0')
    }
    result
}

fn alphabet(text: &str) -> DFResult<HashSet<char>> {
    if text.len() > 65536 {
        return Err(engine_error(unsupported("Delimiter set too large")));
    }
    Ok(text.chars().collect())
}

// Saturated Levenshtein distance. Only cells whose distance could be
// strictly below the supplied limit need to be computed.
fn edit_distance(left: &str, right: &str, limit: usize) -> DFResult<usize> {
    if limit == 0 || left == right {
        return Ok(0);
    }
    let (m, n) = (left.chars().count(), right.chars().count());
    if m < n {
        return edit_distance(right, left, limit);
    }
    if n == 0 || m - n >= limit {
        return Ok(m.min(limit));
    }
    let cap = limit.min(m);
    if n > 1_000_000 || m.saturating_mul(n.min(cap * 2 - 1)) > 64 * 1024 * 1024 {
        return Err(engine_error(unsupported(
            "EDITDISTANCE work limit exceeded",
        )));
    }
    let short: Vec<_> = right.chars().collect();
    let mut row: Vec<_> = (0..=n).map(|i| i.min(cap)).collect();
    for (i, c) in left.chars().enumerate() {
        let i = i + 1;
        let lo = (i + 1).saturating_sub(cap).max(1);
        let hi = (i + cap - 1).min(n);
        let mut diagonal = row[lo - 1];
        row[lo - 1] = if lo == 1 { i.min(cap) } else { cap };
        let mut best = row[lo - 1];
        for j in lo..=hi {
            let above = row[j];
            row[j] = (diagonal + usize::from(c != short[j - 1]))
                .min(above.min(row[j - 1]) + 1)
                .min(cap);
            diagonal = above;
            best = best.min(row[j]);
        }
        if best >= cap {
            return Ok(cap);
        }
        if hi < n {
            row[hi + 1] = cap;
        }
    }
    Ok(row[n])
}

fn text_operation(
    op: &Operation,
    args: &[ScalarValue],
    remaining: &mut usize,
) -> DFResult<ScalarValue> {
    let invalid = || engine_error(invalid_type("Invalid character position or length"));
    let text = |i: usize| args[i].try_as_str().flatten().ok_or_else(invalid);
    let number = |i: usize| -> DFResult<usize> {
        if let ScalarValue::UInt64(Some(n)) = args[i] {
            // Values above the addressable range also exceed any valid
            // string offset or output budget on this target.
            return Ok(usize::try_from(n).unwrap_or(usize::MAX));
        }
        let n = integer_arg(&args[i])?;
        usize::try_from(n).map_err(|_| invalid())
    };
    let mut reserve = |size: usize| -> DFResult<()> {
        *remaining = remaining
            .checked_sub(size)
            .ok_or_else(|| engine_error(unsupported("Generated text exceeds 16 MiB per batch")))?;
        Ok(())
    };
    let result = match op {
        Operation::EditDistance => {
            let limit = match args.get(2) {
                None => usize::MAX,
                Some(ScalarValue::UInt64(Some(n))) => usize::try_from(*n).unwrap_or(usize::MAX),
                Some(v) => integer_arg(v)?.max(0) as usize,
            };
            return Ok(ScalarValue::Int64(Some(
                edit_distance(text(0)?, text(1)?, limit)? as i64,
            )));
        }
        Operation::Initcap => {
            let extra = if args.len() == 2 {
                Some(alphabet(text(1)?)?)
            } else {
                None
            };
            let mut start = true;
            let mut out = String::new();
            for c in text(0)?.chars() {
                if extra.as_ref().map_or_else(
                    || c.is_whitespace() || "!?@\"^#$&~_,.:;+-*%/|\\[](){}<>".contains(c),
                    |chars| chars.contains(&c),
                ) {
                    reserve(c.len_utf8())?;
                    out.push(c);
                    start = true;
                } else {
                    if start {
                        for x in c.to_uppercase() {
                            reserve(x.len_utf8())?;
                            out.push(x);
                        }
                    } else {
                        for x in c.to_lowercase() {
                            reserve(x.len_utf8())?;
                            out.push(x);
                        }
                    }
                    start = false;
                }
            }
            out
        }
        Operation::Translate => {
            let from = text(1)?;
            let mut to = text(2)?.chars();
            if from.len() > 65536 {
                return Err(engine_error(unsupported("Translation alphabet too large")));
            }
            let mut map = std::collections::HashMap::new();
            for c in from.chars() {
                map.entry(c).or_insert(to.next());
            }
            if to.next().is_some() {
                return Err(engine_error(invalid_type(
                    "TRANSLATE target alphabet is longer than source",
                )));
            }
            let mut out = String::new();
            for c in text(0)?.chars() {
                if let Some(x) = map.get(&c).copied().unwrap_or(Some(c)) {
                    reserve(x.len_utf8())?;
                    out.push(x);
                }
            }
            out
        }
        Operation::CharIndex => {
            let (needle, haystack) = (text(0)?, text(1)?);
            let start = if args.len() == 3 {
                number(2)?.checked_sub(1).ok_or_else(invalid)?
            } else {
                0
            };
            // SQL positions count Unicode scalar values, never UTF-8 bytes.
            let found = if needle.is_empty() {
                1
            } else {
                haystack
                    .char_indices()
                    .nth(start)
                    .and_then(|(offset, _)| {
                        let tail = &haystack[offset..];
                        tail.find(needle)
                            .map(|pos| start + tail[..pos].chars().count() + 1)
                    })
                    .unwrap_or(0)
            };
            return Ok(ScalarValue::Int64(Some(found as i64)));
        }
        Operation::Insert => {
            let (source, replacement) = (text(0)?, text(3)?);
            let start = number(1)?.checked_sub(1).ok_or_else(invalid)?;
            let end = start.checked_add(number(2)?).ok_or_else(invalid)?;
            let boundary = |index| {
                source
                    .char_indices()
                    .map(|(i, _)| i)
                    .chain(std::iter::once(source.len()))
                    .nth(index)
                    .ok_or_else(invalid)
            };
            let (a, b) = (boundary(start)?, boundary(end)?);
            reserve(source.len() - (b - a) + replacement.len())?;
            [&source[..a], replacement, &source[b..]].concat()
        }
        Operation::Base64Encode => {
            use base64::{Engine, engine::general_purpose::STANDARD};
            let bytes = match &args[0] {
                ScalarValue::Binary(Some(v))
                | ScalarValue::BinaryView(Some(v))
                | ScalarValue::LargeBinary(Some(v)) => v.as_slice(),
                _ => text(0)?.as_bytes(),
            };
            let width = if args.len() > 1 { number(1)? } else { 0 };
            let symbols = base64_symbols(args.get(2))?;
            let len = base64::encoded_len(bytes.len(), true)
                .ok_or_else(|| engine_error(unsupported("Base64 output too large")))?;
            let breaks = len.saturating_sub(1).checked_div(width).unwrap_or(0);
            reserve(len.saturating_add(breaks))?;
            let encoded = STANDARD.encode(bytes);
            if breaks == 0 && symbols == *b"+/=" {
                encoded
            } else {
                let mut out = String::with_capacity(len + breaks);
                for (i, c) in encoded.bytes().enumerate() {
                    if breaks > 0 && i > 0 && i % width == 0 {
                        out.push('\n');
                    }
                    out.push(match c {
                        b'+' => symbols[0],
                        b'/' => symbols[1],
                        b'=' => symbols[2],
                        _ => c,
                    } as char);
                }
                out
            }
        }
        Operation::Base64Decode { tolerant } => {
            use base64::{Engine, engine::general_purpose::STANDARD};
            let source = text(0)?;
            let symbols = base64_symbols(args.get(1))?;
            if source.len() > 24 * 1024 * 1024 {
                return Err(engine_error(unsupported("Base64 input too large")));
            }
            let normalized = source
                .bytes()
                .filter(|c| !matches!(c, b'\r' | b'\n'))
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c
                    } else {
                        symbols
                            .iter()
                            .position(|&s| s == c)
                            .map_or(0, |i| b"+/="[i])
                    }
                })
                .collect::<Vec<_>>();
            match STANDARD
                .decode(normalized)
                .ok()
                .and_then(|v| String::from_utf8(v).ok())
            {
                Some(decoded) => {
                    reserve(decoded.len())?;
                    decoded
                }
                None if *tolerant => return Ok(ScalarValue::Utf8(None)),
                None => return Err(engine_error(invalid_type("Invalid Base64 or UTF-8 input"))),
            }
        }
        Operation::Space => {
            let n = number(0)?;
            reserve(n)?;
            " ".repeat(n)
        }
        _ => unreachable!(),
    };
    Ok(ScalarValue::Utf8(Some(result)))
}

fn split_part<'a>(s: &'a str, delimiter: &str, n: i128) -> &'a str {
    if delimiter.is_empty() {
        return if (-1..=1).contains(&n) { s } else { "" };
    }
    // Split from the left even for negative positions: delimiters can overlap.
    let mut parts = s.split(delimiter);
    let index = usize::try_from(n.unsigned_abs()).ok().and_then(|position| {
        if n < 0 {
            parts.clone().count().checked_sub(position)
        } else {
            Some(position.saturating_sub(1))
        }
    });
    index.and_then(|i| parts.nth(i)).unwrap_or("")
}

fn division_type(left: &DataType, right: &DataType) -> DFResult<DataType> {
    let scale = |ty: &DataType| match ty {
        DataType::Decimal128(p, s) if *s >= 0 && (*s as u8) <= *p && *p <= 38 => Ok(*s),
        DataType::Null | DataType::Float32 | DataType::Float64 => Ok(0),
        ty if ty.is_integer() => Ok(0),
        _ => Err(engine_error(invalid_type(
            "Expected numeric arguments for division",
        ))),
    };
    let s = scale(left)?;
    scale(right)?;
    if left.is_floating() || right.is_floating() {
        return Ok(DataType::Float64);
    }
    Ok(DataType::Decimal128(38, s.max((s + 6).min(12))))
}

// Preserve the significant digits of both fixed-point operands. Adding half
// the absolute divisor before division rounds ties away from zero.
pub(crate) fn quotient(a: i128, b: i128, shift: u32) -> Option<i128> {
    use datafusion::arrow::datatypes::i256;
    let left = i256::from_i128(a).checked_abs()?;
    let right = i256::from_i128(b).checked_abs()?;
    let scaled = left.checked_mul(i256::from_i128(10).checked_pow(shift)?)?;
    let half = right.checked_div(i256::from_i128(2))?;
    let value = scaled.checked_add(half)?.checked_div(right)?.to_i128()?;
    (value < 10i128.pow(38)).then_some(if (a < 0) != (b < 0) { -value } else { value })
}

fn divide(
    left: &ScalarValue,
    right: &ScalarValue,
    ty: &DataType,
    null_divisor_zero: bool,
) -> DFResult<ScalarValue> {
    if right.is_null() {
        return if null_divisor_zero {
            ScalarValue::new_zero(ty)
        } else {
            ScalarValue::try_from(ty)
        };
    }
    if *ty == DataType::Float64 {
        let float = |v: &ScalarValue| f64::try_from(v.cast_to(&DataType::Float64)?);
        let b = float(right)?;
        return Ok(ScalarValue::Float64(if b == 0.0 {
            Some(0.0)
        } else if left.is_null() {
            None
        } else {
            Some(float(left)? / b)
        }));
    }
    let fixed = |v: &ScalarValue| -> DFResult<(i128, i8)> {
        if let ScalarValue::Decimal128(Some(n), _, s) = v {
            return Ok((*n, *s));
        }
        let ScalarValue::Decimal128(Some(n), _, _) = v.cast_to(&DataType::Decimal128(38, 0))?
        else {
            return Err(engine_error(invalid_type("Expected integer or decimal")));
        };
        Ok((n, 0))
    };
    let (b, sb) = fixed(right)?;
    if b == 0 {
        return ScalarValue::new_zero(ty);
    }
    if left.is_null() {
        return ScalarValue::try_from(ty);
    }
    let (a, sa) = fixed(left)?;
    let DataType::Decimal128(p, s) = *ty else {
        return Err(engine_error(invalid_type("Expected decimal output")));
    };
    let n = quotient(a, b, (s - sa + sb) as u32).ok_or_else(|| {
        engine_error(EngineError::new(
            ErrorCode::NumericValueOutOfRange,
            "Division result exceeds NUMBER precision",
        ))
    })?;
    Ok(ScalarValue::Decimal128(Some(n), p, s))
}

fn try_temporal(text: &str, model: &str, timestamp: bool) -> Option<i64> {
    let auto = matches!(model, "" | "AUTO");
    if auto && let Ok(epoch) = text.parse::<i128>() {
        let nanos = epoch.checked_mul(match epoch {
            ..31_536_000_000 => 1_000_000_000,
            31_536_000_000..31_536_000_000_000 => 1_000_000,
            31_536_000_000_000..31_536_000_000_000_000 => 1_000,
            _ => 1,
        })?;
        if timestamp && nanos % 1000 != 0 {
            return None;
        }
        let us = i64::try_from(nanos.div_euclid(1000)).ok()?;
        return (1..=9999)
            .contains(&chrono::DateTime::from_timestamp_micros(us)?.year())
            .then_some(us);
    }
    // Chrono accepts short and signed years. Check the exact width and
    // separators first so ambiguous inputs cannot silently change year.
    let shape = |s: &str, pattern: &str| {
        s.len() == pattern.len()
            && s.bytes().zip(pattern.bytes()).all(|(c, p)| {
                if p == b'#' {
                    c.is_ascii_digit()
                } else {
                    c == p
                }
            })
    };
    let day = match model {
        "YYYYMMDD" if shape(text, "########") => NaiveDate::parse_from_str(text, "%Y%m%d").ok()?,
        "YYYY/MM/DD" if shape(text, "####/##/##") => {
            NaiveDate::parse_from_str(text, "%Y/%m/%d").ok()?
        }
        "MM/DD/YYYY" if shape(text, "##/##/####") => {
            NaiveDate::parse_from_str(text, "%m/%d/%Y").ok()?
        }
        _ if auto || model.starts_with("YYYY-MM-DD") => {
            let prefix = text.get(..10)?;
            if !shape(prefix, "####-##-##") {
                return None;
            }
            NaiveDate::parse_from_str(prefix, "%Y-%m-%d").ok()?
        }
        _ => return None,
    };
    if day.year() == 0 {
        return None;
    }
    if text.len() <= 10 {
        if model.contains("HH24") {
            return None;
        }
        return Some(day.and_hms_opt(0, 0, 0)?.and_utc().timestamp_micros());
    }
    if !timestamp || (!auto && !model.contains("HH24")) {
        return None;
    }
    if !(text.as_bytes()[10] == b' ' || (auto && text.as_bytes()[10] == b'T')) {
        return None;
    }
    let clock = text.get(11..19)?;
    if !shape(clock, "##:##:##") || &clock[6..] == "60" {
        return None;
    }
    let tail = &text[19..];
    let digits = if tail.is_empty() {
        0
    } else {
        let s = tail.strip_prefix('.')?;
        if s.is_empty() || s.len() > 6 || !s.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        s.len()
    };
    if !auto
        && digits
            != (if model.ends_with("FF3") {
                3
            } else if model.ends_with("FF6") {
                6
            } else {
                0
            })
    {
        return None;
    }
    crate::formats::parse_timestamp(text, "AUTO", "UTC", true).ok()
}

fn rounded_flag(v: ScalarValue) -> DFResult<Option<bool>> {
    if v.is_null() {
        return Ok(None);
    }
    Ok(Some(match v {
        ScalarValue::Boolean(Some(x)) => x,
        ScalarValue::Decimal128(Some(x), _, s @ 1..=38) => {
            x.unsigned_abs() >= 10u128.pow(s as u32) / 2
        }
        ScalarValue::Decimal256(Some(x), _, s @ 1..=76) => {
            let text = x.to_string();
            let digits = text.trim_start_matches('-');
            digits.len() > s as usize
                || (digits.len() == s as usize && digits.as_bytes()[0] >= b'5')
        }
        ScalarValue::Float32(Some(x)) => x.round() != 0.0,
        ScalarValue::Float64(Some(x)) => x.round() != 0.0,
        n => n != ScalarValue::new_zero(&n.data_type())?,
    }))
}

fn integer_arg(v: &ScalarValue) -> DFResult<i64> {
    if let ScalarValue::Decimal128(Some(n), _, 0) = v {
        return i64::try_from(*n).map_err(|_| {
            engine_error(EngineError::new(
                ErrorCode::NumericValueOutOfRange,
                "Integer argument exceeds BIGINT",
            ))
        });
    }
    i64::try_from(v.cast_to(&DataType::Int64)?)
}

fn bit_result(value: Option<i128>) -> DFResult<ScalarValue> {
    if value.is_some_and(|v| v.unsigned_abs() >= 10u128.pow(38)) {
        return Err(engine_error(EngineError::new(
            ErrorCode::NumericValueOutOfRange,
            "Bit result exceeds NUMBER(38,0)",
        )));
    }
    Ok(ScalarValue::Decimal128(value, 38, 0))
}

fn wide_integer(v: ScalarValue) -> DFResult<Option<i128>> {
    if v.is_null() {
        return Ok(None);
    }
    if let Some(text) = v.try_as_str().flatten() {
        if let Some(n) = decimal(text, 38, 0) {
            return Ok(Some(n));
        }
        // Only classify the failed parse. The exact value never goes through f64.
        let Ok(class) = text.trim().parse::<f64>() else {
            return Ok(None);
        };
        if class == 0.0 {
            return Ok(Some(0));
        }
        if text.bytes().any(|b| b.is_ascii_digit()) {
            return Err(engine_error(EngineError::new(
                ErrorCode::NumericValueOutOfRange,
                "Bit input exceeds NUMBER(38,0)",
            )));
        }
        return Ok(None);
    }
    if let ScalarValue::Decimal128(Some(n), _, scale @ 0..=38) = v {
        let d = 10i128.pow(scale as u32);
        return Ok(Some(
            n / d
                + if d > 1 && (n % d).abs() >= d / 2 {
                    n.signum()
                } else {
                    0
                },
        ));
    }
    match v {
        ScalarValue::UInt64(x) => Ok(x.map(i128::from)),
        ScalarValue::Float32(_) | ScalarValue::Float64(_) => {
            let n = f64::try_from(v.cast_to(&DataType::Float64)?)?.round();
            if !n.is_finite() || (n as i128).unsigned_abs() >= 10u128.pow(38) {
                return Err(engine_error(EngineError::new(
                    ErrorCode::NumericValueOutOfRange,
                    "Bit input exceeds NUMBER(38,0)",
                )));
            }
            Ok(Some(n as i128))
        }
        other => Ok(bit_integer(other)?.map(i128::from)),
    }
}

fn bit_integer(v: ScalarValue) -> DFResult<Option<i64>> {
    if v.is_null() {
        return Ok(None);
    }
    let overflow = || {
        engine_error(EngineError::new(
            ErrorCode::NumericValueOutOfRange,
            "Bit function input exceeds BIGINT",
        ))
    };
    if let ScalarValue::Decimal128(Some(x), _, s @ 0..=38) = v {
        let d = 10i128.pow(s as u32);
        let rounded = x / d
            + if d > 1 && (x % d).abs() >= d / 2 {
                x.signum()
            } else {
                0
            };
        return i64::try_from(rounded).map(Some).map_err(|_| overflow());
    }
    if v.data_type().is_integer() {
        return Ok(Some(i64::try_from(v.cast_to(&DataType::Int64)?)?));
    }
    let number = if let Some(text) = v.try_as_str().flatten() {
        let text = text.trim();
        if let Some(n) = decimal(text, 38, 0) {
            return i64::try_from(n).map(Some).map_err(|_| overflow());
        }
        // Distinguish malformed text from overflow. Never use a float's
        // rounded significand for the resulting bits.
        return match text.parse::<f64>() {
            Err(_) => Ok(None),
            Ok(0.0) => Ok(Some(0)),
            Ok(_) => Err(overflow()),
        };
    } else {
        f64::try_from(v.cast_to(&DataType::Float64)?)?
    };
    let rounded = number.round();
    if !(i64::MIN as f64..-(i64::MIN as f64)).contains(&rounded) {
        return Err(overflow());
    }
    Ok(Some(rounded as i64))
}

// Unlike DATEADD, a month-end input must stay at the end of the destination month.
fn add_calendar_months(value: TemporalValue, amount: i64) -> Result<TemporalValue> {
    let start = value.date();
    let shifted = calendar_add_temporal(DatePart::Month, amount, &value)?;
    if start.day() != days_in_month(start.year(), start.month())? {
        return Ok(shifted);
    }
    let target = shifted.date();
    let delta = days_in_month(target.year(), target.month())? - target.day();
    calendar_add_temporal(DatePart::Day, i64::from(delta), &shifted)
}

fn adjacent_weekday(date: NaiveDate, name: &str, forward: bool) -> Result<NaiveDate> {
    let prefix = name.trim_start().get(..2).unwrap_or_default();
    let target = ["mo", "tu", "we", "th", "fr", "sa", "su"]
        .iter()
        .position(|d| d.eq_ignore_ascii_case(prefix))
        .ok_or_else(|| invalid_type("Invalid weekday name"))? as i64;
    let delta = target - i64::from(date.weekday().num_days_from_monday());
    let days = if forward {
        (delta - 1).rem_euclid(7) + 1
    } else {
        -((-delta - 1).rem_euclid(7) + 1)
    };
    add_days(date, days)
}

const DAY_NS: i128 = 86400 * NANOS_PER_SECOND;

fn clock_from_parts([y, m, d, h, min, sec, ns]: [i64; 7], timestamp: bool) -> Result<ScalarValue> {
    // Normalize signed components together before choosing the calendar date.
    let nanos = ((i128::from(h) * 60 + i128::from(min)) * 60 + i128::from(sec)) * NANOS_PER_SECOND
        + i128::from(ns);
    if nanos % NANOS_PER_MICRO != 0 {
        return Err(unsupported("Sub-microsecond precision is not supported"));
    }
    if !timestamp {
        return Ok(ScalarValue::Time64Microsecond(Some(
            (nanos.rem_euclid(DAY_NS) / NANOS_PER_MICRO) as i64,
        )));
    }
    let range = || {
        EngineError::new(
            ErrorCode::NumericValueOutOfRange,
            "TIMESTAMP_FROM_PARTS out of range",
        )
    };
    let day = i64::try_from(i128::from(d) + nanos.div_euclid(DAY_NS)).map_err(|_| range())?;
    let date = date_from_parts(y, m, day).ok_or_else(range)?;
    let us = (i128::from((date - epoch_date()).num_days()) * DAY_NS + nanos.rem_euclid(DAY_NS))
        / NANOS_PER_MICRO;
    Ok(ScalarValue::TimestampMicrosecond(
        Some(i64::try_from(us).map_err(|_| range())?),
        None,
    ))
}

fn date_from_parts(year: i64, month: i64, day: i64) -> Option<NaiveDate> {
    // Normalize month before applying the (possibly non-positive) day offset.
    let months = i128::from(year) * 12 + i128::from(month) - 1;
    let first = NaiveDate::from_ymd_opt(
        months.div_euclid(12).try_into().ok()?,
        months.rem_euclid(12) as u32 + 1,
        1,
    )?;
    let date = add_days(first, day.checked_sub(1)?).ok()?;
    (1..=9999).contains(&date.year()).then_some(date)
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

pub(super) fn register(ctx: &SessionContext, weeks: WeekRules) {
    for (name, op, arity) in [
        ("__lh_week_trunc", Operation::WeekTrunc, 1),
        ("__lh_last_day_week", Operation::LastDay(DatePart::Week), 1),
        ("__lh_day", Operation::Calendar(CalendarField::Day), 1),
        (
            "__lh_dayofmonth",
            Operation::Calendar(CalendarField::Day),
            1,
        ),
        (
            "__lh_dayofyear",
            Operation::Calendar(CalendarField::Ordinal),
            1,
        ),
        (
            "__lh_dayofweek",
            Operation::Calendar(CalendarField::SundayZero),
            1,
        ),
        (
            "__lh_dayofweekiso",
            Operation::Calendar(CalendarField::MondayOne),
            1,
        ),
        ("__lh_week", Operation::Calendar(CalendarField::Week), 1),
        (
            "__lh_weekofyear",
            Operation::Calendar(CalendarField::Week),
            1,
        ),
        ("__lh_weekiso", Operation::Calendar(CalendarField::Week), 1),
        (
            "__lh_yearofweek",
            Operation::Calendar(CalendarField::WeekYear),
            1,
        ),
        (
            "__lh_yearofweekiso",
            Operation::Calendar(CalendarField::WeekYear),
            1,
        ),
        ("__lh_year", Operation::Calendar(CalendarField::Year), 1),
        ("__lh_month", Operation::Calendar(CalendarField::Month), 1),
        (
            "__lh_quarter",
            Operation::Calendar(CalendarField::Quarter),
            1,
        ),
        ("__lh_getbit", Operation::GetBit, 2),
        ("__lh_bitshiftleft", Operation::ShiftLeft, 2),
        ("__lh_bitshiftright", Operation::ShiftRight, 2),
        ("__lh_bitand", Operation::BitAnd, 2),
        ("__lh_bitor", Operation::BitOr, 2),
        ("__lh_bitxor", Operation::BitXor, 2),
        ("__lh_bitnot", Operation::BitNot, 1),
        ("__lh_integer_arg", Operation::IntegerArg, 1),
        ("__lh_bit_integer", Operation::BitInteger, 1),
        ("__lh_booland", Operation::Logical, 2),
        ("__lh_boolor", Operation::Logical, 2),
        ("__lh_boolxor", Operation::Logical, 2),
        ("__lh_boolnot", Operation::Logical, 1),
        ("__lh_aggregate_bool", Operation::AggregateBool, 1),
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
        ("__lh_charindex", Operation::CharIndex, 2),
        ("__lh_initcap", Operation::Initcap, 1),
        ("__lh_translate", Operation::Translate, 3),
        ("__lh_editdistance", Operation::EditDistance, 2),
        ("__lh_insert", Operation::Insert, 4),
        ("__lh_space", Operation::Space, 1),
        ("__lh_base64_encode", Operation::Base64Encode, 1),
        (
            "__lh_base64_decode_string",
            Operation::Base64Decode { tolerant: false },
            1,
        ),
        (
            "__lh_try_base64_decode_string",
            Operation::Base64Decode { tolerant: true },
            1,
        ),
        ("__lh_soundex", Operation::Soundex(false), 1),
        ("__lh_soundex_p123", Operation::Soundex(true), 1),
        ("__lh_rtrimmed_length", Operation::RtrimmedLength, 1),
        ("__lh_unicode", Operation::Unicode, 1),
        ("__lh_bit_length", Operation::BitLength, 1),
        ("__lh_haversine", Operation::Haversine, 4),
        ("__lh_square", Operation::Square, 1),
        ("__lh_split_part", Operation::SplitPart, 3),
        ("__lh_strtok", Operation::Strtok, 3),
        ("__lh_try_to_boolean", Operation::TryBoolean, 1),
        ("__lh_try_to_double", Operation::TryDouble, 1),
        ("__lh_dayname", Operation::DayName, 1),
        ("__lh_monthname", Operation::MonthName, 1),
        ("__lh_try_to_date", Operation::TryDate, 1),
        ("__lh_add_months", Operation::AddMonths, 2),
        ("__lh_next_day", Operation::NextDay, 2),
        ("__lh_previous_day", Operation::PreviousDay, 2),
        ("__lh_hour", Operation::Clock(DatePart::Hour), 1),
        ("__lh_minute", Operation::Clock(DatePart::Minute), 1),
        ("__lh_second", Operation::Clock(DatePart::Second), 1),
        ("__lh_time_from_parts", Operation::TimeFromParts, 3),
        (
            "__lh_timestamp_from_parts",
            Operation::TimestampFromParts,
            6,
        ),
        ("__lh_date_from_parts", Operation::DateFromParts, 3),
        ("__lh_try_to_timestamp", Operation::TryTimestamp, 1),
        (
            "__lh_div0",
            Operation::Divide {
                null_divisor_zero: false,
            },
            2,
        ),
        (
            "__lh_div0null",
            Operation::Divide {
                null_divisor_zero: true,
            },
            2,
        ),
        ("__lh_nullifzero", Operation::NullIfZero, 1),
        ("__lh_zeroifnull", Operation::ZeroIfNull, 1),
        ("__lh_try_to_number", Operation::Number, 1),
    ] {
        let signature = if matches!(op, Operation::TryDate | Operation::TryTimestamp) {
            Signature::one_of(
                vec![TypeSignature::Any(1), TypeSignature::Any(2)],
                Volatility::Immutable,
            )
        } else if matches!(
            op,
            Operation::Base64Decode { .. }
                | Operation::EditDistance
                | Operation::Initcap
                | Operation::CharIndex
                | Operation::TimeFromParts
                | Operation::TimestampFromParts
        ) {
            Signature::one_of(
                vec![TypeSignature::Any(arity), TypeSignature::Any(arity + 1)],
                Volatility::Immutable,
            )
        } else if matches!(op, Operation::Number | Operation::Base64Encode) {
            Signature::one_of(
                (1..=3).map(TypeSignature::Any).collect(),
                Volatility::Immutable,
            )
        } else {
            Signature::any(arity, Volatility::Immutable)
        };
        ctx.register_udf(ScalarUDF::new_from_impl(Compatible {
            weeks,
            name,
            op,
            signature,
        }));
    }
}

#[test]
fn text_positions_handle_unsigned_limits_and_shared_budget() {
    let large = ScalarValue::UInt64(Some(u64::MAX));
    let string = ScalarValue::Utf8(Some("猫".into()));
    let mut budget = 4;
    assert_eq!(
        text_operation(
            &Operation::CharIndex,
            &[string.clone(), string.clone(), large.clone()],
            &mut budget
        )
        .unwrap(),
        ScalarValue::Int64(Some(0))
    );
    assert!(text_operation(&Operation::Space, &[large], &mut budget).is_err());
    let one = ScalarValue::Int64(Some(1));
    text_operation(&Operation::Space, std::slice::from_ref(&one), &mut budget).unwrap();
    assert!(
        text_operation(
            &Operation::Insert,
            &[string.clone(), one, ScalarValue::Int64(Some(0)), string],
            &mut budget
        )
        .is_err()
    );
    assert_eq!(budget, 3);
}

#[test]
fn distance_band_matches_full_matrix() {
    let words = [
        "",
        "a",
        "aa",
        "ab",
        "ba",
        "bbaa",
        "aabba",
        "bbabb",
        "abab",
        "雪🐻",
        "雪aa🐻",
    ];
    for a in words {
        for b in words {
            let mut matrix = vec![vec![0; b.chars().count() + 1]; a.chars().count() + 1];
            for (i, row) in matrix.iter_mut().enumerate() {
                row[0] = i;
            }
            for (j, x) in matrix[0].iter_mut().enumerate() {
                *x = j;
            }
            for (i, x) in a.chars().enumerate() {
                for (j, y) in b.chars().enumerate() {
                    matrix[i + 1][j + 1] = (matrix[i][j] + usize::from(x != y))
                        .min(matrix[i + 1][j].min(matrix[i][j + 1]) + 1);
                }
            }
            let d = matrix[a.chars().count()][b.chars().count()];
            for k in 0..=7 {
                assert_eq!(edit_distance(a, b, k).unwrap(), d.min(k), "{a},{b},{k}");
            }
        }
    }
}
