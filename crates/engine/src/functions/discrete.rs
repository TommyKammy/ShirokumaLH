use super::*;
use std::collections::HashMap;

#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) struct Discrete {
    pub name: &'static str,
    pub signature: Signature,
}

impl ScalarUDFImpl for Discrete {
    fn name(&self) -> &str {
        self.name
    }
    fn signature(&self) -> &Signature {
        &self.signature
    }
    fn return_type(&self, types: &[DataType]) -> DFResult<DataType> {
        // The fixed-point analyzer replaces these markers before execution.
        if matches!(self.name, "__lh_round_even" | "__lh_round_away") {
            return match types.first() {
                Some(t @ DataType::Decimal128(..)) => Ok(t.clone()),
                Some(t) if t.is_integer() => Ok(DataType::Decimal128(38, 0)),
                _ => Err(DataFusionError::NotImplemented(
                    "ROUND mode requires a fixed-point NUMBER".into(),
                )),
            };
        }
        if self.name == "__lh_convert_timezone" {
            return Ok(DataType::Timestamp(TimeUnit::Microsecond, None));
        }
        if self.name == "__lh_uniform" {
            return Ok(DataType::Int64);
        }
        match types.first() {
            Some(DataType::List(f)) => Ok(f.data_type().clone()),
            _ => Err(DataFusionError::Plan("Expected an array aggregate".into())),
        }
    }
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DFResult<ColumnarValue> {
        if matches!(self.name, "__lh_round_even" | "__lh_round_away") {
            return Err(DataFusionError::NotImplemented(
                "ROUND mode requires NUMBER and constant scale".into(),
            ));
        }
        let scalar = all_scalar(&args.args);
        let a = ColumnarValue::values_to_arrays(&args.args)?;
        let ty = args.return_field.data_type();
        let mut out = Vec::new();
        for row in 0..a[0].len() {
            let mut result = ScalarValue::try_from(ty)?;
            if a.iter().any(|col| col.is_null(row)) {
                out.push(result);
                continue;
            }
            if self.name == "__lh_convert_timezone" {
                let zone = |index: usize| -> DFResult<Tz> {
                    let ScalarValue::Utf8(Some(text)) =
                        ScalarValue::try_from_array(&a[index], row)?
                    else {
                        return Err(DataFusionError::Execution("Expected time zone".into()));
                    };
                    parse_tz(&text).map_err(engine_error)
                };
                let value = ScalarValue::try_from_array(&a[2], row)?;
                let local = decode_temporal(&value, a[2].data_type())
                    .map_err(engine_error)?
                    .ok_or_else(|| DataFusionError::Execution("Missing timestamp".into()))?
                    .local();
                let epoch = local_to_epoch_nanos(local, Some(zone(0)?)).map_err(engine_error)?;
                let utc = naive_from_epoch_nanos(epoch).map_err(engine_error)?;
                let target = Utc
                    .from_utc_datetime(&utc)
                    .with_timezone(&zone(1)?)
                    .naive_local();
                result =
                    encode_temporal(&TemporalValue::Naive(target), ty).map_err(engine_error)?;
            } else if self.name == "__lh_uniform" {
                let mut ints = [0i64; 3];
                for (slot, col) in ints.iter_mut().zip(&a) {
                    let ScalarValue::Int64(Some(v)) = ScalarValue::try_from_array(col, row)? else {
                        return Err(DataFusionError::Execution(
                            "Expected integer bounds and generator".into(),
                        ));
                    };
                    *slot = v;
                }
                let [lo, hi, seed] = ints;
                if hi < lo {
                    return Err(DataFusionError::Execution("Invalid uniform bounds".into()));
                }
                let mut x = (seed as u64).wrapping_add(0x9e3779b97f4a7c15);
                x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
                x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
                x ^= x >> 31;
                let width = (i128::from(hi) - i128::from(lo) + 1) as u128;
                let offset = (u128::from(x) * width) >> 64;
                result = ScalarValue::Int64(Some((i128::from(lo) + offset as i128) as i64));
            } else {
                let list = a[0]
                    .as_any()
                    .downcast_ref::<ListArray>()
                    .ok_or_else(|| DataFusionError::Execution("Expected list".into()))?
                    .value(row);
                // Compare instants but return an original, offset-bearing value.
                let times = if crate::formats::stored_tz(list.data_type())
                    || list.data_type() == &crate::formats::offset_type()
                {
                    Some(
                        list.as_any()
                            .downcast_ref::<datafusion::arrow::array::StructArray>()
                            .ok_or_else(|| {
                                DataFusionError::Internal("Expected timestamp pair".into())
                            })?
                            .column(0),
                    )
                } else {
                    None
                };
                let mut counts = HashMap::new();
                let mut best = 0;
                for i in 0..list.len() {
                    if list.is_null(i) {
                        continue;
                    }
                    let key = ScalarValue::try_from_array(times.unwrap_or(&list), i)?;
                    let n = counts.entry(key).or_insert(0usize);
                    *n += 1;
                    if *n > best {
                        best = *n;
                        result = ScalarValue::try_from_array(&list, i)?;
                    }
                }
            }
            out.push(result);
        }
        finish_values(out, scalar, ty)
    }
}
