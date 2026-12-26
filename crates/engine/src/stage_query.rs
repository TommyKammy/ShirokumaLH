//! Direct `SELECT ... FROM @stage` CSV input loading.

use super::*;
use std::collections::BTreeMap;
use std::io::Read;

/// Direct stage reads materialize the whole CSV file in memory, so their input is bounded.
/// COPY INTO keeps its existing independent 1 GiB transfer path.
const STAGE_QUERY_MAX_BYTES: u64 = 16 * 1024 * 1024;
const STAGE_QUERY_MAX_ROWS: usize = 200_000;
const STAGE_QUERY_MAX_COLUMNS: usize = 1_024;
const STAGE_QUERY_MAX_CELLS: usize = 1_000_000;

fn stage_query_limit(reason: &str) -> EngineError {
    EngineError::new(
        ErrorCode::ResourceLimitExceeded,
        format!(
            "Stage query exceeds the limit ({reason}): at most {} bytes, {} rows, {} columns, {} cells.",
            STAGE_QUERY_MAX_BYTES,
            STAGE_QUERY_MAX_ROWS,
            STAGE_QUERY_MAX_COLUMNS,
            STAGE_QUERY_MAX_CELLS,
        ),
    )
}

fn stage_input_changed() -> EngineError {
    EngineError::new(
        ErrorCode::CatalogVersionChanged,
        "Stage input changed before it was read.",
    )
}

fn stage_read_error() -> EngineError {
    EngineError::internal("Cannot read the staged file.")
}

/// File-format options interpreted by direct stage CSV reads.
/// This is the subset of the engine's COPY validator options that direct stage
/// queries actually implement.
const STAGE_CSV_OPTION_KEYS: &[&str] = &[
    "TYPE",
    "COMPRESSION",
    "SKIP_HEADER",
    "FIELD_DELIMITER",
    "PARSE_HEADER",
    "FIELD_OPTIONALLY_ENCLOSED_BY",
    "TRIM_SPACE",
    "NULL_IF",
    "EMPTY_FIELD_AS_NULL",
    "SKIP_BYTE_ORDER_MARK",
    "SKIP_BLANK_LINES",
];

fn stage_csv_options(effective: &BTreeMap<String, String>) -> Result<crate::csv::CsvOptions> {
    if let Some(key) = effective
        .keys()
        .find(|key| !STAGE_CSV_OPTION_KEYS.contains(&key.as_str()))
    {
        return Err(EngineError::unsupported(format!(
            "Unsupported stage file format options: {key}."
        )));
    }
    if effective.get("TYPE").is_some_and(|t| t != "CSV") {
        return Err(EngineError::unsupported(
            "Stage queries support CSV files only.",
        ));
    }
    if effective
        .get("COMPRESSION")
        .is_some_and(|c| !matches!(c.as_str(), "AUTO" | "NONE" | "GZIP"))
    {
        return Err(EngineError::unsupported(
            "Stage queries support AUTO, NONE, or GZIP compression.",
        ));
    }
    for key in ["SKIP_BYTE_ORDER_MARK", "SKIP_BLANK_LINES"] {
        if let Some(value) = effective.get(key)
            && !matches!(value.as_str(), "TRUE" | "FALSE")
        {
            return Err(EngineError::unsupported(format!(
                "Unsupported stage file format options: {key}."
            )));
        }
    }
    if effective
        .get("SKIP_BLANK_LINES")
        .is_some_and(|v| v == "FALSE")
    {
        return Err(EngineError::unsupported(
            "Stage queries always skip blank lines.",
        ));
    }
    crate::csv::CsvOptions::from_options(effective, true)
        .ok_or_else(|| EngineError::unsupported("Unsupported stage file format options."))
}

struct StageLoad {
    rows: Vec<Vec<Option<String>>>,
    columns: usize,
    records: usize,
    cells: usize,
    loaded_bytes: u64,
    decoded_bytes: u64,
}

fn requested_stage_columns(min_columns: u32) -> Result<usize> {
    let requested = usize::try_from(min_columns).unwrap_or(usize::MAX);
    if requested > STAGE_QUERY_MAX_COLUMNS {
        return Err(stage_query_limit("too many requested columns"));
    }
    Ok(requested)
}

fn check_declared_bytes(sources: &[StageSource]) -> Result<()> {
    let mut declared_bytes = 0u64;
    for source in sources {
        declared_bytes = declared_bytes
            .checked_add(source.file.size)
            .ok_or_else(|| stage_query_limit("total bytes"))?;
        if declared_bytes > STAGE_QUERY_MAX_BYTES {
            return Err(stage_query_limit("total bytes"));
        }
    }
    Ok(())
}

fn stage_http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| stage_read_error())
}

async fn fetch_stage_source(
    client: &reqwest::Client,
    source: &StageSource,
    loaded_bytes: &mut u64,
) -> Result<Vec<u8>> {
    let mut response = client
        .get(&source.url)
        .header("If-Match", &source.file.etag)
        .send()
        .await
        .map_err(|_| stage_read_error())?;
    if response.status() != 200
        || response.headers().get("etag").and_then(|v| v.to_str().ok())
            != Some(source.file.etag.as_str())
    {
        return Err(stage_input_changed());
    }
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| stage_read_error())? {
        if data.len() as u64 + chunk.len() as u64 > source.file.size {
            return Err(stage_input_changed());
        }
        *loaded_bytes = (*loaded_bytes).saturating_add(chunk.len() as u64);
        if *loaded_bytes > STAGE_QUERY_MAX_BYTES {
            return Err(stage_query_limit("total bytes"));
        }
        data.extend_from_slice(&chunk);
    }
    if data.len() as u64 != source.file.size {
        return Err(stage_input_changed());
    }
    Ok(data)
}

fn decode_stage_source(
    data: &[u8],
    options: &BTreeMap<String, String>,
    remaining: u64,
) -> Result<Vec<u8>> {
    let compression = options
        .get("COMPRESSION")
        .map(String::as_str)
        .unwrap_or("AUTO");
    let gzip = data.starts_with(&[31, 139]);
    let decode = match compression {
        "AUTO" if !gzip => return Ok(data.to_vec()),
        "GZIP" | "AUTO" => true,
        "NONE" => false,
        _ => {
            return Err(EngineError::unsupported(
                "Stage queries support AUTO, NONE, or GZIP compression.",
            ));
        }
    };
    if !decode {
        return Ok(data.to_vec());
    }
    let limit = remaining.min(STAGE_QUERY_MAX_BYTES);
    let mut decoded = Vec::new();
    flate2::read::MultiGzDecoder::new(data)
        .take(limit.saturating_add(1))
        .read_to_end(&mut decoded)
        .map_err(|_| stage_read_error())?;
    if decoded.len() as u64 > limit {
        return Err(stage_query_limit("decompressed bytes"));
    }
    Ok(decoded)
}

fn strip_byte_order_mark<'a>(data: &'a [u8], options: &BTreeMap<String, String>) -> &'a [u8] {
    if options
        .get("SKIP_BYTE_ORDER_MARK")
        .is_none_or(|v| v == "TRUE")
    {
        data.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(data)
    } else {
        data
    }
}

fn parse_stage_source(
    data: &[u8],
    options: &crate::csv::CsvOptions,
    load: &mut StageLoad,
) -> Result<()> {
    let limits = crate::csv::ParseLimits {
        records: STAGE_QUERY_MAX_ROWS.saturating_sub(load.records),
        columns: STAGE_QUERY_MAX_COLUMNS,
        cells: STAGE_QUERY_MAX_CELLS.saturating_sub(load.cells),
    };
    let records = crate::csv::parse_records_limited(data, options, &limits).map_err(|e| {
        stage_query_limit(match e {
            crate::csv::LimitExceeded::Records => "rows",
            crate::csv::LimitExceeded::Columns => "columns",
            crate::csv::LimitExceeded::Cells => "cells",
        })
    })?;
    load.records = load.records.saturating_add(records.len());
    let mut skipped = options.skip_header;
    let mut header = options.parse_header;
    for record in records {
        if let Ok(fields) = &record {
            load.cells = load.cells.saturating_add(fields.len());
            if load.cells > STAGE_QUERY_MAX_CELLS {
                return Err(stage_query_limit("cells"));
            }
        }
        if skipped > 0 {
            skipped -= 1;
            continue;
        }
        if header {
            header = false;
            continue;
        }
        let record = record.map_err(|_| {
            EngineError::new(
                ErrorCode::InvalidValueForType,
                "Invalid stage input record.",
            )
        })?;
        if record.len() > STAGE_QUERY_MAX_COLUMNS {
            return Err(stage_query_limit("columns"));
        }
        load.columns = load.columns.max(record.len());
        load.rows.push(stage_row(record, options));
    }
    Ok(())
}

fn stage_row(
    record: Vec<crate::csv::Field>,
    options: &crate::csv::CsvOptions,
) -> Vec<Option<String>> {
    let mut row = Vec::with_capacity(record.len());
    for field in record {
        let text = if options.trim_space {
            field.text.trim()
        } else {
            &field.text
        };
        let null = !field.quoted
            && ((text.is_empty() && options.empty_as_null)
                || options.nulls.iter().any(|n| n == text));
        row.push(if null { None } else { Some(text.to_string()) });
    }
    row
}

fn build_stage_provider(
    rows: Vec<Vec<Option<String>>>,
    mut columns: usize,
) -> Result<Arc<dyn datafusion::catalog::TableProvider>> {
    if columns == 0 {
        columns = 1;
    }
    if columns > STAGE_QUERY_MAX_COLUMNS {
        return Err(stage_query_limit("columns"));
    }
    if rows.len().saturating_mul(columns) > STAGE_QUERY_MAX_CELLS {
        return Err(stage_query_limit("cells"));
    }
    let fields = (1..=columns)
        .map(|i| Field::new(format!("${i}"), DataType::Utf8, true))
        .collect::<Vec<_>>();
    let schema = Arc::new(ArrowSchema::new(fields));
    let mut arrays: Vec<ArrayRef> = Vec::with_capacity(columns);
    for c in 0..columns {
        let values: Vec<Option<&str>> = rows
            .iter()
            .map(|row| row.get(c).and_then(|v| v.as_deref()))
            .collect();
        arrays.push(Arc::new(StringArray::from(values)));
    }
    let batches = if rows.is_empty() {
        Vec::new()
    } else {
        vec![RecordBatch::try_new(Arc::clone(&schema), arrays)?]
    };
    let table = datafusion::datasource::MemTable::try_new(schema, vec![batches])?;
    Ok(Arc::new(table))
}

/// Load all files of a bound stage into an in-memory Arrow table with `$1..$N` string columns.
pub(super) async fn stage_provider(
    stage: &StageBinding,
) -> Result<Arc<dyn datafusion::catalog::TableProvider>> {
    let options = stage_csv_options(&stage.options)?;
    let columns = requested_stage_columns(stage.min_columns)?;
    check_declared_bytes(&stage.sources)?;
    let client = stage_http_client()?;
    let mut load = StageLoad {
        rows: Vec::new(),
        columns,
        records: 0,
        cells: 0,
        loaded_bytes: 0,
        decoded_bytes: 0,
    };
    for source in &stage.sources {
        let data = fetch_stage_source(&client, source, &mut load.loaded_bytes).await?;
        let remaining = STAGE_QUERY_MAX_BYTES.saturating_sub(load.decoded_bytes);
        let data = decode_stage_source(&data, &stage.options, remaining)?;
        load.decoded_bytes = load.decoded_bytes.saturating_add(data.len() as u64);
        let data = strip_byte_order_mark(&data, &stage.options);
        parse_stage_source(data, &options, &mut load)?;
    }
    build_stage_provider(load.rows, load.columns)
}

#[cfg(test)]
#[path = "stage_query/tests.rs"]
mod tests;
