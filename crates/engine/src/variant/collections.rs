//! Operate on lossless JSON text. SQL NULL is None, JSON null is Some(Json::Null).
use super::*;
use std::collections::HashSet;

pub(super) fn evaluate(name: &str, args: &ScalarFunctionArgs) -> DFResult<ColumnarValue> {
    let cols = utf8_column(args)?;
    let strings = cols
        .iter()
        .map(|a| {
            a.as_any()
                .downcast_ref::<StringArray>()
                .ok_or_else(invalid_json)
        })
        .collect::<DFResult<Vec<_>>>()?;
    let len = strings.first().ok_or_else(invalid_json)?.len();
    let mut result = Vec::with_capacity(len);
    for row in 0..len {
        let cells = strings
            .iter()
            .map(|a| a.is_valid(row).then(|| a.value(row)))
            .collect::<Vec<_>>();
        let value = build(name, &cells)?.map(|v| v.to_text());
        if let Some(text) = &value {
            parse(text).map_err(|_| invalid_json())?;
        }
        result.push(value);
    }
    finish(Arc::new(StringArray::from(result)), all_scalar(&args.args))
}

fn build(name: &str, cells: &[Option<&str>]) -> DFResult<Option<Json>> {
    let decode = |s: &str| parse(s).map_err(|_| invalid_json());
    let v = match name {
        "__lh_strip_null_value" if cells.len() == 1 => match cells[0].map(decode).transpose()? {
            Some(Json::Null) | None => return Ok(None),
            Some(v) => v,
        },
        "__lh_object_construct" | "__lh_object_construct_keep_null"
            if cells.len().is_multiple_of(2) =>
        {
            let mut entries = Vec::new();
            let mut keys = HashSet::new();
            for &[key, raw] in cells.as_chunks::<2>().0 {
                let Some(k) = key else {
                    continue;
                };
                let value = match raw {
                    Some(s) => decode(s)?,
                    None if name == "__lh_object_construct" => continue,
                    None => Json::Null,
                };
                if !keys.insert(k) {
                    return Err(udf_error("Invalid JSON value: duplicate object key"));
                }
                entries.push((k.to_string(), value));
            }
            Json::Object(entries)
        }
        "__lh_array_construct_compact" => Json::Array(
            cells
                .iter()
                .flatten()
                .map(|s| decode(s))
                .collect::<DFResult<_>>()?,
        ),
        "__lh_array_cat" if cells.len() == 2 => {
            let [Some(a), Some(b)] = cells else {
                return Ok(None);
            };
            let (Json::Array(mut a), Json::Array(b)) = (decode(a)?, decode(b)?) else {
                return Err(udf_error("Invalid variant: ARRAY_CAT expects arrays"));
            };
            a.extend(b);
            Json::Array(a)
        }
        "__lh_object_delete" if cells.len() >= 2 => {
            let Some(text) = cells[0] else {
                return Ok(None);
            };
            let Json::Object(mut obj) = decode(text)? else {
                return Err(udf_error("Invalid variant: OBJECT_DELETE expects object"));
            };
            let Some(keys) = cells[1..].iter().copied().collect::<Option<HashSet<_>>>() else {
                return Ok(None);
            };
            obj.retain(|(k, _)| !keys.contains(k.as_str()));
            Json::Object(obj)
        }
        _ => return Err(invalid_json()),
    };
    Ok(Some(v))
}
