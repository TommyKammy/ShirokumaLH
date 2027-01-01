//! Session-aware SQL conversions. Arrow timestamp values stay typed through joins and aliases.
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::format::{Item, Numeric, Parsed, StrftimeItems, parse_and_remainder};
use chrono::{DateTime, NaiveDate, NaiveDateTime, Offset, TimeZone, Utc};
use chrono_tz::Tz;
use datafusion::arrow::array::{Array, new_empty_array};
use datafusion::arrow::datatypes::{DataType, TimeUnit};
use datafusion::catalog::TableProvider;
use datafusion::common::{Column, DataFusionError, Result, ScalarValue};
use datafusion::logical_expr::{
    ColumnarValue, Expr, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, TypeSignature,
    Volatility, cast,
};
use datafusion::prelude::SessionContext;

pub fn timestamp_view(
    provider: Arc<dyn TableProvider>,
    zones: &[(u32, String)],
) -> crate::error::Result<Arc<dyn TableProvider>> {
    if zones.is_empty() {
        return Ok(provider);
    }
    let by_id: HashMap<_, _> = zones.iter().map(|(id, tz)| (id.to_string(), tz)).collect();
    let schema = provider.schema();
    let mut columns = Vec::new();
    for field in schema.fields() {
        let column = Expr::Column(Column::from_name(field.name()));
        let zone = field
            .metadata()
            .get("PARQUET:field_id")
            .and_then(|id| by_id.get(id));
        columns.push(match (field.data_type(), zone) {
            (DataType::Timestamp(unit, _), Some(zone)) => cast(
                column,
                DataType::Timestamp(*unit, Some(zone.as_str().into())),
            )
            .alias(field.name()),
            _ => column,
        });
    }
    Ok(
        SessionContext::new_with_config_rt(Default::default(), crate::runtime::env())
            .read_table(provider)?
            .select(columns)?
            .into_view(),
    )
}

pub(crate) fn timestamp_value(v: &ScalarValue) -> Result<DateTime<Utc>> {
    match v {
        ScalarValue::TimestampSecond(Some(n), _) => DateTime::<Utc>::from_timestamp(*n, 0),
        ScalarValue::TimestampMillisecond(Some(n), _) => DateTime::from_timestamp_millis(*n),
        ScalarValue::TimestampMicrosecond(Some(n), _) => DateTime::from_timestamp_micros(*n),
        ScalarValue::TimestampNanosecond(Some(n), _) => Some(DateTime::from_timestamp_nanos(*n)),
        _ => None,
    }
    .ok_or_else(|| invalid("Timestamp out of range"))
}

fn arrow_zone(zone: &str) -> Result<datafusion::arrow::array::timezone::Tz> {
    zone.parse()
        .map_err(|_| invalid("Unknown timestamp timezone"))
}

fn invalid(message: &str) -> DataFusionError {
    datafusion::arrow::error::ArrowError::CastError(message.to_owned()).into()
}

/// Parse the supported Snowflake format elements. Quoted text is literal and cannot introduce chrono directives.
fn pattern(model: &str) -> Result<String> {
    let elements = [
        ("TZH:TZM", "%:z"),
        ("TZHTZM", "%z"),
        ("HH24", "%H"),
        ("YYYY", "%Y"),
        ("MON", "%b"),
        ("FF9", "%9f"),
        ("FF6", "%6f"),
        ("FF3", "%3f"),
        ("FF", "%f"),
        ("YY", "%y"),
        ("MM", "%m"),
        ("DD", "%d"),
        ("MI", "%M"),
        ("SS", "%S"),
    ];
    let mut rest = model;
    let mut output = String::new();
    while !rest.is_empty() {
        if let Some(quoted) = rest.strip_prefix('"') {
            let (literal, tail) = quoted
                .split_once('"')
                .ok_or_else(|| invalid("Unclosed format literal"))?;
            output.push_str(&literal.replace('%', "%%"));
            rest = tail;
        } else if let Some((key, value)) = elements.iter().find(|(key, _)| {
            rest.get(..key.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(key))
        }) {
            output.push_str(value);
            rest = &rest[key.len()..];
        } else {
            let c = rest.chars().next().expect("nonempty");
            if c.is_alphabetic() {
                return Err(invalid("Unsupported datetime format element"));
            }
            if c == '%' {
                output.push('%');
            }
            output.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    Ok(output)
}

/// Chrono's numeric %f means an integer count of nanoseconds. Snowflake's bare
/// FF instead takes fractional digits, so "01" represents ten milliseconds.
fn parse_timestamp_model(text: &str, model: &str) -> Result<Parsed> {
    let fmt = pattern(model)?;
    let mut parsed = Parsed::new();
    let mut rest = text;
    for item in StrftimeItems::new(&fmt) {
        if matches!(item, Item::Numeric(Numeric::Nanosecond, _)) {
            let digits = rest.bytes().take(9).take_while(u8::is_ascii_digit).count();
            let fraction: u32 = rest[..digits]
                .parse()
                .map_err(|_| invalid("Expected fractional seconds"))?;
            parsed
                .set_nanosecond(i64::from(fraction * 10u32.pow(9 - digits as u32)))
                .map_err(|_| invalid("Invalid fractional seconds"))?;
            rest = &rest[digits..];
        } else {
            rest = parse_and_remainder(&mut parsed, rest, std::iter::once(item))
                .map_err(|_| invalid("Timestamp does not match input format"))?;
        }
    }
    if !rest.is_empty() {
        return Err(invalid("Unexpected trailing timestamp input"));
    }
    Ok(parsed)
}

pub(crate) fn parse_timestamp(text: &str, model: &str, timezone: &str, ntz: bool) -> Result<i64> {
    let micros = |dt: DateTime<chrono::FixedOffset>| {
        if ntz {
            dt.naive_local().and_utc().timestamp_micros()
        } else {
            dt.timestamp_micros()
        }
    };
    let naive = if model.eq_ignore_ascii_case("AUTO") {
        if let Ok(dt) = DateTime::parse_from_rfc3339(text) {
            return Ok(micros(dt));
        }
        if let Ok(dt) = DateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f %z") {
            return Ok(micros(dt));
        }
        ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S%.f"]
            .iter()
            .find_map(|fmt| NaiveDateTime::parse_from_str(text, fmt).ok())
            .or_else(|| {
                NaiveDate::parse_from_str(text, "%Y-%m-%d")
                    .ok()?
                    .and_hms_opt(0, 0, 0)
            })
    } else {
        let parsed = parse_timestamp_model(text, model)?;
        if let Ok(dt) = parsed.to_datetime() {
            return Ok(micros(dt));
        }
        parsed
            .to_naive_datetime_with_offset(0)
            .ok()
            .or_else(|| parsed.to_naive_date().ok()?.and_hms_opt(0, 0, 0))
    }
    .ok_or_else(|| invalid("Timestamp does not match input format"))?;
    if ntz {
        return Ok(naive.and_utc().timestamp_micros());
    }
    timezone
        .parse::<Tz>()
        .map_err(|_| invalid("Invalid session TIMEZONE"))?
        .from_local_datetime(&naive)
        .earliest()
        .map(|d| d.timestamp_micros())
        .ok_or_else(|| invalid("Nonexistent local timestamp"))
}

// Arrow timestamps have one zone per field. At the outer result boundary
// retain each instant and its offset as a typed pair for varying text input.
pub(crate) fn stored_tz(t: &DataType) -> bool {
    matches!(t, DataType::Struct(f) if f.len()==2 && f[0].name()=="__lh_utc_us" && f[1].name()=="__lh_offset_minutes" && matches!(f[0].data_type(),DataType::Timestamp(TimeUnit::Microsecond,Some(_))) && f[1].data_type()==&DataType::Int32)
}

pub(crate) fn store_tz(
    ctx: &SessionContext,
    input: &datafusion::arrow::array::ArrayRef,
    target: &DataType,
) -> Result<datafusion::arrow::array::ArrayRef> {
    let state = ctx.state();
    let conv = state
        .scalar_functions()
        .get("to_timestamp_tz")
        .and_then(|u| u.inner().downcast_ref::<Conversion>())
        .ok_or_else(|| invalid("Missing timestamp conversion"))?;
    store_pairs(conv, input, target)
}

/// Native Arrow timestamps already carry their instant. Zone-less Parquet
/// timestamps use UTC, as in the previous primitive timestamp cast.
pub(crate) fn native_pairs(
    input: &datafusion::arrow::array::ArrayRef,
    target: &DataType,
) -> Result<datafusion::arrow::array::ArrayRef> {
    session_pairs(input, target, "UTC")
}

pub(crate) fn session_pairs(
    input: &datafusion::arrow::array::ArrayRef,
    target: &DataType,
    zone: &str,
) -> Result<datafusion::arrow::array::ArrayRef> {
    let conv = Conversion {
        try_mode: false,
        name: "to_timestamp_tz",
        aliases: vec![],
        params: BTreeMap::from([("TIMEZONE".into(), zone.to_owned())]),
        signature: Signature::any(1, Volatility::Stable),
    };
    store_pairs(&conv, input, target)
}

fn store_pairs(
    conv: &Conversion,
    input: &datafusion::arrow::array::ArrayRef,
    target: &DataType,
) -> Result<datafusion::arrow::array::ArrayRef> {
    use datafusion::arrow::array::{Int32Array, StructArray, TimestampMicrosecondArray};
    let DataType::Struct(fields) = target else {
        return Err(invalid("Expected offset timestamp"));
    };
    let mut times = Vec::with_capacity(input.len());
    let mut offsets = Vec::with_capacity(input.len());
    for i in 0..input.len() {
        // NullArray has no physical validity bitmap.
        if input.data_type() == &DataType::Null || input.is_null(i) {
            times.push(None);
            offsets.push(None);
            continue;
        }
        let v = ScalarValue::try_from_array(input, i)?;
        let (us, seconds) = if let ScalarValue::Struct(s) = &v {
            if !stored_tz(s.data_type()) && s.data_type() != &offset_type() {
                return Err(invalid("Invalid timestamp fields"));
            }
            let instant = timestamp_value(&ScalarValue::try_from_array(s.column(0), 0)?)?;
            let ScalarValue::Int32(Some(m)) =
                ScalarValue::try_from_array(s.column(1), 0)?.cast_to(&DataType::Int32)?
            else {
                return Err(invalid("Invalid offset"));
            };
            if !(-1439..=1439).contains(&m) {
                return Err(invalid("Invalid offset"));
            }
            (instant.timestamp_micros(), m * 60)
        } else {
            let ScalarValue::TimestampMicrosecond(Some(us), _) = conv.convert(v.clone(), None)?
            else {
                return Err(invalid("Invalid timestamp"));
            };
            let utc = DateTime::from_timestamp_micros(us)
                .ok_or_else(|| invalid("Timestamp out of range"))?;
            let seconds = match v.data_type() {
                DataType::Timestamp(_, Some(zone)) => utc
                    .with_timezone(&arrow_zone(&zone)?)
                    .offset()
                    .fix()
                    .local_minus_utc(),
                DataType::Timestamp(_, None) | DataType::Date32 | DataType::Date64 => utc
                    .with_timezone(&conv.zone()?)
                    .offset()
                    .fix()
                    .local_minus_utc(),
                _ => conv
                    .offset(
                        &v.to_string(),
                        conv.setting("TIMESTAMP_INPUT_FORMAT", "AUTO"),
                    )?
                    .local_minus_utc(),
            };
            (us, seconds)
        };
        if seconds % 60 != 0 {
            return Err(invalid("Sub-minute offset is not supported"));
        }
        times.push(Some(us));
        offsets.push(Some(seconds / 60));
    }
    let utc = TimestampMicrosecondArray::from(times).with_data_type(fields[0].data_type().clone());
    let valid = utc.nulls().cloned();
    Ok(Arc::new(StructArray::try_new(
        fields.clone(),
        vec![Arc::new(utc), Arc::new(Int32Array::from(offsets))],
        valid,
    )?))
}

pub(crate) fn offset_type() -> DataType {
    pair_type(DataType::Int16)
}

pub(crate) fn pair_type(minutes: DataType) -> DataType {
    use datafusion::arrow::datatypes::Field;
    DataType::Struct(
        vec![
            Field::new(
                "__lh_utc_us",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                true,
            ),
            Field::new("__lh_offset_minutes", minutes, true),
        ]
        .into(),
    )
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Conversion {
    try_mode: bool,
    name: &'static str,
    aliases: Vec<String>,
    signature: Signature,
    params: BTreeMap<String, String>,
}

// Keep the session format and timezone while parsing text with per-row offsets.
pub(crate) fn paired_conversion(
    udf: &datafusion::logical_expr::ScalarUDF,
) -> Option<datafusion::logical_expr::ScalarUDF> {
    let c = udf.inner().downcast_ref::<Conversion>()?;
    if c.name != "to_timestamp_tz" || c.try_mode {
        return None;
    }
    Some(datafusion::logical_expr::ScalarUDF::new_from_impl(
        Conversion {
            name: "__lh_tz_store",
            aliases: vec![],
            signature: c.signature.clone(),
            params: c.params.clone(),
            try_mode: false,
        },
    ))
}

impl Conversion {
    fn setting(&self, key: &str, fallback: &'static str) -> &str {
        self.params.get(key).map_or(fallback, String::as_str)
    }
    fn zone(&self) -> Result<Tz> {
        self.setting("TIMEZONE", "UTC")
            .parse()
            .map_err(|_| invalid("Invalid session TIMEZONE"))
    }
    fn timestamp(&self, text: &str, model: &str) -> Result<i64> {
        let ntz = matches!(
            self.name,
            "to_timestamp" | "to_timestamp_ntz" | "try_to_timestamp_ntz"
        );
        if matches!(self.name, "to_timestamp_ntz" | "try_to_timestamp_ntz")
            && model.eq_ignore_ascii_case("AUTO")
            && let Ok(n) = text.trim().parse::<i128>()
        {
            // Integer strings use a per-row unit. Arrow NTZ storage is microseconds.
            let us = if n < 31_536_000_000 {
                n.checked_mul(1_000_000)
            } else if n < 31_536_000_000_000 {
                n.checked_mul(1_000)
            } else if n < 31_536_000_000_000_000 {
                Some(n)
            } else {
                Some(n / 1_000)
            };
            return us
                .and_then(|v| i64::try_from(v).ok())
                .filter(|v| {
                    DateTime::from_timestamp_micros(*v)
                        .is_some_and(|dt| (1..=9999).contains(&chrono::Datelike::year(&dt)))
                })
                .ok_or_else(|| invalid("Timestamp out of range"));
        }
        parse_timestamp(text, model, self.setting("TIMEZONE", "UTC"), ntz)
    }
    fn offset(&self, text: &str, model: &str) -> Result<chrono::FixedOffset> {
        if model.eq_ignore_ascii_case("AUTO") {
            if let Ok(dt) = DateTime::parse_from_rfc3339(text)
                .or_else(|_| DateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f %z"))
            {
                return Ok(*dt.offset());
            }
        } else if let Ok(dt) = parse_timestamp_model(text, model)?.to_datetime() {
            return Ok(*dt.offset());
        }
        // Freeze the session offset at this instant, including daylight saving.
        let instant = DateTime::from_timestamp_micros(self.timestamp(text, model)?)
            .ok_or_else(|| invalid("Timestamp out of range"))?;
        Ok(instant.with_timezone(&self.zone()?).offset().fix())
    }
    fn output(&self, v: &ScalarValue, explicit: Option<&str>) -> Result<String> {
        match v.data_type() {
            DataType::Date32 | DataType::Date64 => {
                let ScalarValue::Date32(Some(days)) = v.cast_to(&DataType::Date32)? else {
                    return Err(invalid("Invalid date"));
                };
                let day =
                    NaiveDate::from_epoch_days(days).ok_or_else(|| invalid("Date out of range"))?;
                use std::fmt::Write;
                let fmt =
                    pattern(explicit.unwrap_or(self.setting("DATE_OUTPUT_FORMAT", "YYYY-MM-DD")))?;
                let mut rendered = String::new();
                write!(&mut rendered, "{}", day.format(&fmt))
                    .map_err(|_| invalid("Date format requires time fields"))?;
                Ok(rendered)
            }
            DataType::Timestamp(_, tz) => {
                let utc = timestamp_value(v)?;
                let fmt = pattern(explicit.unwrap_or(self.setting(
                    "TIMESTAMP_OUTPUT_FORMAT",
                    "YYYY-MM-DD HH24:MI:SS.FF3 TZHTZM",
                )))?;
                let zone = arrow_zone(tz.as_deref().unwrap_or("UTC"))?;
                Ok(utc.with_timezone(&zone).format(&fmt).to_string())
            }
            DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
            | DataType::FixedSizeBinary(_) => {
                let ScalarValue::Binary(Some(bytes)) = v.cast_to(&DataType::Binary)? else {
                    return Err(invalid("Invalid binary"));
                };
                match explicit
                    .unwrap_or(self.setting("BINARY_OUTPUT_FORMAT", "HEX"))
                    .to_ascii_uppercase()
                    .as_str()
                {
                    "HEX" => Ok(hex::encode_upper(bytes)),
                    "BASE64" => Ok(STANDARD.encode(bytes)),
                    "UTF-8" | "UTF8" => {
                        String::from_utf8(bytes).map_err(|_| invalid("Invalid UTF-8"))
                    }
                    _ => Err(invalid("Unsupported BINARY_OUTPUT_FORMAT")),
                }
            }
            _ if explicit.is_none() => Ok(v.to_string()),
            _ => Err(invalid("Unsupported formatted value")),
        }
    }
    fn convert(&self, value: ScalarValue, model: Option<&str>) -> Result<ScalarValue> {
        let value = if let ScalarValue::Struct(s) = &value
            && stored_tz(s.data_type())
        {
            let t = timestamp_value(&ScalarValue::try_from_array(s.column(0), 0)?)?;
            let ScalarValue::Int32(Some(m)) = ScalarValue::try_from_array(s.column(1), 0)? else {
                return Err(invalid("Missing timestamp offset"));
            };
            let offset = m
                .checked_mul(60)
                .and_then(chrono::FixedOffset::east_opt)
                .ok_or_else(|| invalid("Invalid timestamp offset"))?;
            if self.name == "__lh_stored_time" {
                use chrono::Timelike;
                let local = t.with_timezone(&offset).time();
                return Ok(ScalarValue::Time64Nanosecond(Some(
                    i64::from(local.num_seconds_from_midnight()) * 1_000_000_000
                        + i64::from(local.nanosecond()),
                )));
            }
            ScalarValue::TimestampMicrosecond(
                Some(t.timestamp_micros()),
                Some(offset.to_string().into()),
            )
        } else {
            value
        };
        if matches!(self.name, "to_char" | "to_varchar") {
            return Ok(ScalarValue::Utf8(Some(self.output(&value, model)?)));
        }
        let text = value.to_string();
        match self.name {
            "to_date" => {
                if matches!(
                    value.data_type(),
                    DataType::Date32 | DataType::Date64 | DataType::Timestamp(_, _)
                ) {
                    return value.cast_to(&DataType::Date32);
                }
                let model = model.unwrap_or(self.setting("DATE_INPUT_FORMAT", "AUTO"));
                let fmt = if model.eq_ignore_ascii_case("AUTO") {
                    "%Y-%m-%d".into()
                } else {
                    pattern(model)?
                };
                let date = NaiveDate::parse_from_str(&text, &fmt)
                    .map_err(|_| invalid("Date does not match input format"))?;
                Ok(ScalarValue::Date32(Some(date.to_epoch_days())))
            }
            "to_binary" => {
                if matches!(
                    value.data_type(),
                    DataType::Binary
                        | DataType::LargeBinary
                        | DataType::BinaryView
                        | DataType::FixedSizeBinary(_)
                ) {
                    return value.cast_to(&DataType::Binary);
                }
                let bytes = match model
                    .unwrap_or(self.setting("BINARY_INPUT_FORMAT", "HEX"))
                    .to_ascii_uppercase()
                    .as_str()
                {
                    "HEX" => hex::decode(text).map_err(|_| invalid("Invalid hex binary input"))?,
                    "BASE64" => STANDARD
                        .decode(text)
                        .map_err(|_| invalid("Invalid base64 binary input"))?,
                    "UTF-8" | "UTF8" => text.into_bytes(),
                    _ => return Err(invalid("Unsupported BINARY_INPUT_FORMAT")),
                };
                Ok(ScalarValue::Binary(Some(bytes)))
            }
            _ => {
                let DataType::Timestamp(_, zone) = self.return_type(&[])? else {
                    unreachable!()
                };
                let value = match value.data_type() {
                    DataType::Date32 | DataType::Date64 => value
                        .cast_to(&DataType::Date32)?
                        .cast_to(&DataType::Timestamp(TimeUnit::Microsecond, None))?,
                    _ => value,
                };
                let us = if let DataType::Timestamp(_, source_zone) = value.data_type() {
                    let utc = timestamp_value(&value)?;
                    match (source_zone, &zone) {
                        (Some(source), None) => utc
                            .with_timezone(&arrow_zone(&source)?)
                            .naive_local()
                            .and_utc()
                            .timestamp_micros(),
                        (None, Some(_)) => self
                            .zone()?
                            .from_local_datetime(&utc.naive_utc())
                            .earliest()
                            .ok_or_else(|| invalid("Nonexistent local timestamp"))?
                            .timestamp_micros(),
                        _ => utc.timestamp_micros(),
                    }
                } else {
                    self.timestamp(
                        &text,
                        model.unwrap_or(self.setting("TIMESTAMP_INPUT_FORMAT", "AUTO")),
                    )?
                };
                Ok(ScalarValue::TimestampMicrosecond(Some(us), zone))
            }
        }
    }
}

impl ScalarUDFImpl for Conversion {
    fn name(&self) -> &str {
        self.name
    }
    fn aliases(&self) -> &[String] {
        &self.aliases
    }
    fn signature(&self) -> &Signature {
        &self.signature
    }
    fn return_type(&self, types: &[DataType]) -> Result<DataType> {
        Ok(match self.name {
            "to_char" | "to_varchar" => DataType::Utf8,
            "to_date" => DataType::Date32,
            "__lh_stored_time" => DataType::Time64(TimeUnit::Nanosecond),
            "to_binary" => DataType::Binary,
            "to_timestamp" if types.first().is_some_and(DataType::is_numeric) => {
                DataType::Timestamp(TimeUnit::Nanosecond, None)
            }
            // convert() requests the underlying timestamp with no argument types.
            "__lh_tz_store" if !types.is_empty() => offset_type(),
            "__lh_tz_store" | "to_timestamp_tz" | "__lh_tz_result" => {
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into()))
            }
            "to_timestamp_ltz" | "try_to_timestamp_ltz" => {
                DataType::Timestamp(TimeUnit::Microsecond, Some(self.zone()?.name().into()))
            }
            _ => DataType::Timestamp(TimeUnit::Microsecond, None),
        })
    }
    // Arrow has one timezone per field. Only specialize a constant input;
    // nonconstant text uses an offset pair only for direct result projections.
    fn return_field_from_args(
        &self,
        args: datafusion::logical_expr::ReturnFieldArgs<'_>,
    ) -> Result<Arc<datafusion::arrow::datatypes::Field>> {
        let types = args
            .arg_fields
            .iter()
            .map(|f| f.data_type().clone())
            .collect::<Vec<_>>();
        let mut ty = self.return_type(&types)?;
        let pair = matches!(self.name, "__lh_tz_result" | "__lh_tz_store");
        if self.name == "to_timestamp_tz" || pair {
            if let Some(t) = types.first()
                && stored_tz(t)
            {
                return Ok(Arc::clone(&args.arg_fields[0]));
            }
            let literal = |i: usize| {
                args.scalar_arguments
                    .get(i)
                    .and_then(|v| *v)
                    .and_then(|v| v.try_as_str().flatten())
            };
            let model = if types.len() == 1 {
                Some(self.setting("TIMESTAMP_INPUT_FORMAT", "AUTO"))
            } else {
                literal(1)
            };
            if self.name == "__lh_tz_store" && ty == offset_type() {
                // VALUES must share one type even when literal offsets differ.
            } else if pair
                && matches!(
                    types.first(),
                    Some(
                        DataType::Utf8
                            | DataType::Utf8View
                            | DataType::LargeUtf8
                            | DataType::Timestamp(_, None)
                    )
                )
            {
                ty = offset_type();
            } else if let (Some(text), Some(model)) = (literal(0), model) {
                if let Ok(offset) = self.offset(text, model) {
                    ty =
                        DataType::Timestamp(TimeUnit::Microsecond, Some(offset.to_string().into()));
                }
            } else if let Some(DataType::Timestamp(_, Some(zone))) = types.first() {
                // A named LTZ zone can have different offsets on different rows.
                ty = if pair && !zone.starts_with(['+', '-']) {
                    offset_type()
                } else {
                    DataType::Timestamp(TimeUnit::Microsecond, Some(zone.clone()))
                };
            }
        }
        Ok(Arc::new(datafusion::arrow::datatypes::Field::new(
            self.name, ty, true,
        )))
    }
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        let input = args.args[0].data_type();
        if stored_tz(&input) && stored_tz(args.return_field.data_type()) {
            return Ok(args.args[0].clone());
        }
        if input.is_numeric() {
            use datafusion::functions::datetime;
            if self.name == "to_date" {
                return datetime::to_date().invoke_with_args(args);
            }
            if self.name.starts_with("to_timestamp")
                || matches!(self.name, "__lh_tz_result" | "__lh_tz_store")
            {
                let native = datetime::to_timestamp(&args.config_options);
                let native_type = native.inner().return_type(std::slice::from_ref(&input))?;
                let output = self.return_type(&[input])?;
                let return_field = Arc::new(
                    args.return_field
                        .as_ref()
                        .clone()
                        .with_data_type(native_type),
                );
                let epoch = native.invoke_with_args(ScalarFunctionArgs {
                    return_field,
                    ..args.clone()
                })?;
                // Epoch numbers are instants even when DataFusion emits a timezone-free timestamp.
                let utc = DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into()));
                let epoch = epoch.cast_to(&utc, None)?;
                if self.name == "__lh_tz_store" {
                    // Share the offset pair representation with text and temporal VALUES.
                    let mut converted = args;
                    converted.args = vec![epoch];
                    return self.invoke_with_args(converted);
                }
                return epoch.cast_to(&output, None);
            }
        }
        let arrays = ColumnarValue::values_to_arrays(&args.args)?;
        let ty = args.return_field.data_type().clone();
        if let DataType::Struct(fields) = &ty {
            use datafusion::arrow::array::{Int16Array, StructArray, TimestampMicrosecondArray};
            let mut instants = Vec::with_capacity(arrays[0].len());
            let mut offsets = Vec::with_capacity(arrays[0].len());
            for i in 0..arrays[0].len() {
                if arrays
                    .iter()
                    .any(|a| a.data_type() == &DataType::Null || a.is_null(i))
                {
                    instants.push(None);
                    offsets.push(None);
                    continue;
                }
                let input = ScalarValue::try_from_array(&arrays[0], i)?;
                if let DataType::Timestamp(_, source) = input.data_type() {
                    let ScalarValue::TimestampMicrosecond(Some(us), _) =
                        self.convert(input, None)?
                    else {
                        return Err(invalid("Invalid timestamp"));
                    };
                    let utc = DateTime::from_timestamp_micros(us)
                        .ok_or_else(|| invalid("Timestamp out of range"))?;
                    let seconds = if let Some(source) = source {
                        utc.with_timezone(&arrow_zone(&source)?)
                            .offset()
                            .fix()
                            .local_minus_utc()
                    } else {
                        utc.with_timezone(&self.zone()?)
                            .offset()
                            .fix()
                            .local_minus_utc()
                    };
                    if seconds % 60 != 0 {
                        return Err(invalid("Sub-minute offset is not supported"));
                    }
                    instants.push(Some(us));
                    offsets.push(Some((seconds / 60) as i16));
                    continue;
                }
                let text = input.to_string();
                let explicit = arrays
                    .get(1)
                    .map(|a| ScalarValue::try_from_array(a, i).map(|v| v.to_string()))
                    .transpose()?;
                let model = explicit
                    .as_deref()
                    .unwrap_or(self.setting("TIMESTAMP_INPUT_FORMAT", "AUTO"));
                instants.push(Some(self.timestamp(&text, model)?));
                let seconds = self.offset(&text, model)?.local_minus_utc();
                if seconds % 60 != 0 {
                    return Err(invalid("Sub-minute offset is not supported"));
                }
                offsets.push(Some((seconds / 60) as i16));
            }
            let utc = TimestampMicrosecondArray::from(instants).with_timezone("UTC");
            let valid = utc.nulls().cloned();
            return Ok(ColumnarValue::Array(Arc::new(StructArray::try_new(
                fields.clone(),
                vec![Arc::new(utc), Arc::new(Int16Array::from(offsets))],
                valid,
            )?)));
        }
        let mut out = Vec::with_capacity(arrays[0].len());
        for i in 0..arrays[0].len() {
            if arrays
                .iter()
                .any(|a| a.data_type() == &DataType::Null || a.is_null(i))
            {
                out.push(ScalarValue::try_from(&ty)?);
                continue;
            }
            let model = arrays
                .get(1)
                .map(|a| ScalarValue::try_from_array(a, i).map(|v| v.to_string()))
                .transpose()?;
            let value = ScalarValue::try_from_array(&arrays[0], i)?;
            let mut converted = match self.convert(value, model.as_deref()) {
                Ok(v) => v,
                Err(_) if self.try_mode => ScalarValue::try_from(&ty)?,
                Err(err) => return Err(err),
            };
            if let (ScalarValue::TimestampMicrosecond(_, zone), DataType::Timestamp(_, output)) =
                (&mut converted, &ty)
            {
                zone.clone_from(output);
            }
            out.push(converted);
        }
        if args
            .args
            .iter()
            .all(|v| matches!(v, ColumnarValue::Scalar(_)))
            && out.len() == 1
        {
            return Ok(ColumnarValue::Scalar(out.remove(0)));
        }
        Ok(ColumnarValue::Array(if out.is_empty() {
            new_empty_array(&ty)
        } else {
            ScalarValue::iter_to_array(out)?
        }))
    }
}

pub(crate) fn stored_conversion(
    params: &BTreeMap<String, String>,
    name: &'static str,
    expr: datafusion::logical_expr::Expr,
    try_mode: bool,
) -> datafusion::logical_expr::Expr {
    ScalarUDF::new_from_impl(Conversion {
        try_mode,
        name,
        aliases: vec![],
        params: params.clone(),
        signature: Signature::any(1, Volatility::Stable),
    })
    .call(vec![expr])
}

pub fn register(ctx: &SessionContext, params: &BTreeMap<String, String>) {
    for name in [
        "to_char",
        "to_varchar",
        "to_date",
        "to_binary",
        "to_timestamp",
        "to_timestamp_ntz",
        "try_to_timestamp_ntz",
        "to_timestamp_tz",
        "__lh_tz_result",
        "__lh_tz_store",
        "to_timestamp_ltz",
        "try_to_timestamp_ltz",
    ] {
        ctx.register_udf(ScalarUDF::new_from_impl(Conversion {
            try_mode: matches!(name, "try_to_timestamp_ntz" | "try_to_timestamp_ltz"),
            name,
            aliases: vec![name.to_uppercase()],
            params: params.clone(),
            signature: Signature::one_of(
                vec![TypeSignature::Any(1), TypeSignature::Any(2)],
                Volatility::Stable,
            ),
        }));
    }
}

#[cfg(test)]
mod local_time_tests {
    use super::*;

    #[test]
    fn fold_uses_first_instant_without_overriding_an_explicit_offset() {
        let parse = |s| parse_timestamp(s, "AUTO", "America/New_York", false);
        let first = parse("2024-11-03 01:30:00").unwrap();
        assert_eq!(first, parse("2024-11-03T05:30:00Z").unwrap());
        assert_eq!(
            parse("2024-11-03T01:30:00-05:00").unwrap() - first,
            3_600_000_000
        );
        assert!(parse("2024-03-10 02:30:00").is_err());
        assert!(parse_timestamp("2024-03-10 02:30:00", "AUTO", "America/New_York", true).is_ok());
    }
}
